from __future__ import annotations

import asyncio
import json
import os
import threading
import uuid
from typing import Any

from ..factory import schedule_activity
from . import execute, protocol, state

async def host_request(data: dict[str, Any]) -> dict[str, Any]:
    """Send one typed request to the host and await its raw reply dict."""
    if state._loop is None:
        raise RuntimeError("repl runtime is not serving")
    if state._host_closed:
        raise RuntimeError("host connection closed; host_request cannot be answered")
    protocol._check_payload("host_request", data)
    rid = uuid.uuid4().hex
    future: asyncio.Future[dict[str, Any]] = state._loop.create_future()
    state._pending_host[rid] = future
    try:
        protocol._send({"event": "host_request", "id": rid, "data": data})
        return await future
    finally:
        state._pending_host.pop(rid, None)


def host_request_sync(data: dict[str, Any]) -> dict[str, Any]:
    """Send one typed request to the host and block until its raw reply.

    For synchronous APIs (a harness write in a cell): the reader thread
    resolves the reply without the event loop, so blocking the loop thread
    here cannot deadlock."""
    if state._loop is None:
        raise RuntimeError("repl runtime is not serving")
    if state._host_closed:
        raise RuntimeError("host connection closed; host_request cannot be answered")
    protocol._check_payload("host_request", data)
    rid = uuid.uuid4().hex
    slot: list[Any] = [threading.Event(), None]
    state._pending_host_sync[rid] = slot
    try:
        if state._host_sync_closed:
            raise RuntimeError("host connection closed; host_request cannot be answered")
        protocol._send({"event": "host_request", "id": rid, "data": data})
        slot[0].wait()
        return slot[1]
    finally:
        state._pending_host_sync.pop(rid, None)


def _fail_pending_sync_host_requests() -> None:
    """Reader-thread half of teardown for synchronous waiters: no reply can
    arrive anymore, and their thread may be the loop thread itself."""
    state._host_sync_closed = True
    for slot in list(state._pending_host_sync.values()):
        if slot[0].is_set():
            continue  # its reply already arrived
        slot[1] = {"status": "error", "error": "host connection closed; host_request cannot be answered"}
        slot[0].set()


def _fail_pending_host_requests() -> None:
    """Loop-thread half of teardown: no host reply can arrive anymore, so every
    awaiting cell must unblock or the queued shutdown would never be served."""
    state._host_closed = True
    for future in state._pending_host.values():
        if not future.done():
            future.set_exception(RuntimeError("host connection closed; host_request cannot be answered"))


def teardown_started() -> bool:
    """Whether the kernel's shutdown teardown already began: an explicit
    shutdown request or a host EOF, both of which set the flag BEFORE any
    pending host request is failed (the loop thread's teardown half), so a
    transport failure that arrives after it is host loss, not a business
    verdict. The flag is set only on the kernel's real shutdown path, never
    by an exception handler."""
    return state._host_closed


def _resolve_host_reply(rid: str, data: dict[str, Any]) -> None:
    """Reader-thread half of the host bridge; late/unknown replies are dropped."""
    assert state._loop is not None
    slot = state._pending_host_sync.get(rid)
    if slot is not None:
        slot[1] = data
        slot[0].set()
        return

    def deliver() -> None:
        future = state._pending_host.get(rid)
        if future is not None and not future.done():
            future.set_result(data)

    state._loop.call_soon_threadsafe(deliver)

def _handle_bash_activity(req: dict[str, Any]) -> None:
    """Out-of-band: a running cell must not block inspection or cancellation."""
    from ..bash import activity_request

    rid = req["id"]
    try:
        response = activity_request(req["action"], req.get("activityId"), req.get("lines", 50))
        frame = {"event": "done", "id": rid, "status": "ok", **response}
        _cap_bash_activity_frame(frame)
        protocol._send(frame)
    except (KeyError, ValueError) as exc:
        protocol._send({"event": "done", "id": rid, "status": "error", "reason": str(exc)})


def _cap_bash_activity_frame(frame: dict[str, Any]) -> None:
    """Keep the serialized response under the 16 KiB wire cap.

    json escaping can expand one character to six bytes (uXXXX-style), so
    the byte slices in `activity_request` cannot bound the frame alone. Trim
    from the oldest end: a tail keeps its newest lines, a list keeps its
    newest rows.
    """
    from ..bash import _cap_activity_rows, _cap_tail_text

    tail = frame.get("tail")
    if isinstance(tail, str):
        frame["tail"] = _cap_tail_text(frame, tail)
        return
    rows = frame.get("activities")
    if isinstance(rows, list):
        _cap_activity_rows(frame, rows)



_REQUIRED_FIELDS = {
    "execute": ("id", "code"),
    "snapshot": ("id", "path", "manifest_path"),
    "restore": ("id", "path"),
    "list_names": ("id",),
    # mcp_status's server list is a JSON array, so only its id is a
    # string-required field; the handler validates the list itself.
    "mcp_status": ("id",),
    "bash_activity": ("id", "action"),
    "factory_activity": ("id", "action"),
    "shutdown": (),
}


def _protocol_error(message: str) -> None:
    protocol._send({"event": "error", "id": None, "ename": "ProtocolError", "evalue": message, "traceback": []})


def _handle_request_line(raw: bytes, queue: asyncio.Queue[dict[str, Any]]) -> None:
    assert state._loop is not None
    req = json.loads(raw)
    if not isinstance(req, dict):
        raise ValueError("request is not a JSON object")
    rtype = req.get("type")
    if rtype == "interrupt":
        if "id" in req and not isinstance(req["id"], str):
            _protocol_error("interrupt request id must be a string")
            return
        execute._request_interrupt(req.get("id"))
        return
    if rtype == "host_reply":
        # Bypass the FIFO queue: the awaiting cell IS the in-flight
        # execute, so a queued reply would deadlock behind it.
        rid = req.get("id")
        data = req.get("data")
        if isinstance(rid, str) and isinstance(data, dict):
            _resolve_host_reply(rid, data)
        else:
            _protocol_error("host_reply request needs string id and dict data")
        return
    if not isinstance(rtype, str) or rtype not in _REQUIRED_FIELDS:
        _protocol_error(f"unknown request type: {rtype!r}")
        return
    missing = [f for f in _REQUIRED_FIELDS[rtype] if not isinstance(req.get(f), str)]
    if missing:
        _protocol_error(f"{rtype} request needs string fields: {', '.join(missing)}")
        return
    if rtype == "bash_activity":
        if req["action"] not in ("list", "tail", "kill"):
            _protocol_error("unknown bash activity action")
            return
        if req["action"] != "list" and not isinstance(req.get("activityId"), str):
            _protocol_error("bash activity tail/kill requires string activityId")
            return
        if len(req["id"]) > 256 or len(req.get("activityId") or "") > 256:
            # Frame metadata rides every response: an unbounded id would
            # leave no room for the capped payload.
            _protocol_error("bash activity ids must stay under 256 characters")
            return
        # Like host_reply, this bypasses the cell FIFO. Handles remain owned
        # by the runtime, not by an arbitrary PID supplied by the client.
        _handle_bash_activity(req)
        return
    if rtype == "factory_activity":
        from ..factory import ACTIVITY_ACTIONS, ACTIVITY_TIMEOUT_MS_CAP

        if req["action"] not in ACTIVITY_ACTIONS:
            _protocol_error(f"unknown factory activity action: {req['action']!r}")
            return
        for field in ("runId", "specId"):
            value = req.get(field)
            if value is not None and not isinstance(value, str):
                _protocol_error(f"factory activity {field} must be a string when provided")
                return
        timeout_ms = req.get("timeoutMs")
        if timeout_ms is not None and (
            not isinstance(timeout_ms, int) or isinstance(timeout_ms, bool)
            or not 0 <= timeout_ms <= ACTIVITY_TIMEOUT_MS_CAP
        ):
            _protocol_error(
                f"factory activity timeoutMs must be an integer between 0 and {ACTIVITY_TIMEOUT_MS_CAP}"
            )
            return
        if len(req["id"]) > 256:
            _protocol_error("factory activity ids must stay under 256 characters")
            return
        # Like bash_activity, this bypasses the cell FIFO: the factory view
        # must answer while a cell runs. The handler schedules the async
        # activity on this loop and replies when it settles.
        state._loop.call_soon_threadsafe(schedule_activity, req)
        return
    if rtype in ("execute", "snapshot", "restore"):
        with state._interrupt_lock:
            # A reused in-flight id would corrupt interrupt/finish bookkeeping.
            duplicate = req["id"] in state._inflight
            if not duplicate:
                state._inflight.add(req["id"])
        # The protocol write can block on backpressure: never send under the lock.
        if duplicate:
            _protocol_error(f"duplicate in-flight request id: {req['id']!r}")
            return
    if rtype == "execute" and execute._beside_sync_cell():
        threading.Thread(target=execute._admit_beside_sync_cell, args=(req, queue), daemon=True).start()
        return
    if rtype == "shutdown":
        # No host reply follows a shutdown; a cell awaiting host_request
        # must fail now or it would block _serve from ever consuming this.
        _fail_pending_sync_host_requests()
        state._loop.call_soon_threadsafe(_fail_pending_host_requests)
    state._loop.call_soon_threadsafe(queue.put_nowait, req)


def _read_requests(stdin_fd: int, queue: asyncio.Queue[dict[str, Any]]) -> None:
    assert state._loop is not None
    with os.fdopen(stdin_fd, "rb") as stream:
        for raw in stream:
            raw = raw.strip()
            if not raw:
                continue
            try:
                # The whole per-line handling sits inside the backstop: hostile
                # input (RecursionError from pathological nesting, unhashable
                # field types, ...) must never kill the reader thread.
                _handle_request_line(raw, queue)
            except BaseException as err:  # noqa: BLE001
                _protocol_error(f"{type(err).__name__}: {execute._safe_str(err)}")
    # Host closed stdin: shut the runtime down. The marker distinguishes
    # this from the host's explicit shutdown request (which runs after the
    # host flushed its own final snapshot, so no runtime-side flush runs).
    _fail_pending_sync_host_requests()
    state._loop.call_soon_threadsafe(_fail_pending_host_requests)
    state._loop.call_soon_threadsafe(queue.put_nowait, {"type": "shutdown", "eof": True})
