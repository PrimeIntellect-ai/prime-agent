from __future__ import annotations

import asyncio
import ctypes
import functools
import os
import platform
import select
import sys
import threading
import time
import types
from typing import Any, Awaitable, Callable

from .. import file_guard
from ..bash import _kill_live_handles, _rehydrate_persistent_shells
from . import execute, host, protocol, snapshot, state

async def _handle_mcp_status(req: dict[str, Any], ns: dict[str, Any]) -> None:
    from .. import mcp as mcp_mod

    servers = req.get("servers")
    if not isinstance(servers, list) or not all(isinstance(name, str) for name in servers):
        raise ValueError("mcp_status requires a list of server names")
    timeout_ms = req.get("timeout_ms", 10_000)
    if isinstance(timeout_ms, bool) or not isinstance(timeout_ms, (int, float)) or timeout_ms <= 0:
        raise ValueError("mcp_status timeout_ms must be a positive number")
    connections = await mcp_mod.status(servers, float(timeout_ms))
    protocol._send({"event": "done", "id": req["id"], "status": "ok", "connections": connections})


async def _handle_request(
    handler: Callable[[dict[str, Any], dict[str, Any]], Awaitable[None]],
    req: dict[str, Any],
    ns: dict[str, Any],
) -> None:
    # Backstop: one broken request (e.g. RecursionError in compile) fails alone, never the serve loop.
    try:
        await handler(req, ns)
    except BaseException as exc:  # noqa: BLE001 - any per-request failure becomes error+done
        rid = req["id"]
        with state._interrupt_lock:
            # Only a still-inflight request (never reached _run_guarded, e.g. compile
            # failure) owns a parked interrupt; after _run_guarded finished it, a parked
            # "any" belongs to the next request and must survive.
            if rid in state._inflight:
                execute._consume_pending_interrupt(rid)
            execute._finish_locked(rid)
        protocol._send(execute._error_event(rid, exc))
        protocol._send({"event": "done", "id": rid, "status": "error"})


async def _mcp_status_lane(req: dict[str, Any], ns: dict[str, Any]) -> None:
    """One dedicated-lane `mcp_status` request.

    The failure shape mirrors `_handle_request`'s backstop (one broken
    request fails alone, never the lane, never the serve loop); a
    shutdown cancellation is silent by design — the host is already
    tearing the kernel down and owns the deadline.
    """
    try:
        await _handle_mcp_status(req, ns)
    except asyncio.CancelledError:
        raise
    except BaseException as exc:  # noqa: BLE001 - one broken lane request fails alone
        rid = req["id"]
        try:
            protocol._send(execute._error_event(rid, exc))
            protocol._send({"event": "done", "id": rid, "status": "error"})
        except BaseException:
            pass


def _spawn_mcp_status_lane(req: dict[str, Any], ns: dict[str, Any]) -> None:
    """Hand one `mcp_status` request to the dedicated lane.

    `mcp_status` opens and lists the configured generic servers (the eager
    background settle and the connections view both ride it), and a slow or
    unreachable server can hold it for the whole per-server timeout. Awaiting
    it inline on the execution queue would park the user's first python cell
    behind a server handshake that no cell asked for (finding: the eager
    settle must never contend with the user's first-turn path; the join point
    stays at first use through the registry's per-server locks). The lane task
    runs on the same loop (the registry dispatch joins concurrent listings
    and an early user call onto the same in-flight open), so ordering between
    cells is untouched — only status work stops occupying the cell queue.
    """
    task = asyncio.get_running_loop().create_task(_mcp_status_lane(req, ns))
    state._mcp_status_tasks.add(task)
    task.add_done_callback(state._mcp_status_tasks.discard)


async def _serve(queue: asyncio.Queue[dict[str, Any]], ns: dict[str, Any]) -> None:
    while True:
        req = await queue.get()
        # A cell (or a snapshot-restored prior handler) may have rebound SIGINT; the
        # protocol handler must own it before each request. Mid-cell rebinds remain
        # that cell's own problem for that cell only.
        state.signal.signal(state.signal.SIGINT, execute._sigint_handler)
        rtype = req.get("type")
        if rtype == "shutdown":
            rid = req.get("id")
            # Captured before any await: a cell that settles during the waits
            # below leaves `_cell_tasks` but still needs the second flush.
            cells = set(state._cell_tasks)
            if req.get("eof"):
                # Host stdin closed without a shutdown request: the host
                # process is gone, so this is the last chance to persist.
                snapshot._flush_final_snapshot(ns)
            # The dedicated MCP status lane goes first: a still-listing
            # server is cancelled (bounded, silent) so the registry close
            # below cannot race an in-flight open under the host's 5s
            # shutdown deadline.
            if state._mcp_status_tasks:
                for task in list(state._mcp_status_tasks):
                    task.cancel()
                await asyncio.wait(set(state._mcp_status_tasks), timeout=1.0)
                state._mcp_status_tasks.clear()
            # A cell still running at shutdown gets a short grace (a cell
            # whose host request just failed finishes with that error), then
            # its handler reports the cancellation as its error and done.
            if cells:
                await asyncio.wait(cells, timeout=0.5)
                if state._cell_tasks:
                    for task in list(state._cell_tasks):
                        task.cancel()
                    await asyncio.wait(set(state._cell_tasks), timeout=0.5)
                if req.get("eof"):
                    # The first flush ran before these cells settled; it stays
                    # first because the owner watchdog may exit at any moment.
                    # Persist the settled cells' last writes too.
                    snapshot._flush_final_snapshot(ns)
            # MCP children must close before the loop dies; close() is internally bounded under the host's 5s deadline.
            mcp_mod = sys.modules.get("rlm.mcp")
            if mcp_mod is not None:
                try:
                    await mcp_mod.close()
                except BaseException as exc:
                    print(f"MCP shutdown failed: {type(exc).__name__}: {exc}", file=sys.stderr)
            # Kill live bash children now; atexit would wait on parked executor threads.
            _kill_live_handles()
            if isinstance(rid, str):
                protocol._send({"event": "done", "id": rid, "status": "ok"})
            return
        if rtype == "execute":
            # A task, not an inline await: a new cell may start while a
            # backgrounded one waits at an await point. The host admits a
            # second execute only beside a backgrounded cell.
            task = asyncio.get_running_loop().create_task(_handle_request(execute._handle_execute, req, ns))
            state._cell_tasks.add(task)
            task.add_done_callback(state._cell_tasks.discard)
        elif rtype in ("snapshot", "restore"):
            await _handle_request(snapshot._handle_state, req, ns)
        elif rtype == "list_names":
            await _handle_request(snapshot._handle_list_names, req, ns)
        elif rtype == "mcp_status":
            # The dedicated lane (see `_spawn_mcp_status_lane`): status/open
            # work never occupies the execution queue.
            _spawn_mcp_status_lane(req, ns)


def _resolve_owner_pid() -> int:
    raw = os.environ.get("PRIME_AGENT_KERNEL_OWNER_PID", "")
    try:
        owner = int(raw)
    except ValueError:
        owner = 0
    return owner if owner > 0 else os.getppid()


def _owner_alive_posix(owner: int, initial_ppid: int) -> bool:
    # Reparenting is the race-free parent-death signal when the owner is the
    # parent; the kill-0 probe covers an env-designated non-parent owner.
    if initial_ppid == owner and os.getppid() != initial_ppid:
        return False
    try:
        os.kill(owner, 0)
    except ProcessLookupError:
        return False
    except OSError:
        pass  # EPERM etc.: alive but unprobeable
    return True


def _wait_owner_posix(owner: int, initial_ppid: int) -> None:
    # Blocks until the owner exits: the OS exit notification (kqueue NOTE_EXIT
    # on macOS/BSD, a pidfd on Linux) wakes this thread once, with no polling.
    # Registration binds whichever process holds the pid right now, so the
    # liveness check after it catches a parent owner that died (and whose pid
    # may be reused) before the watch existed.
    try:
        if hasattr(select, "kqueue"):
            kq = select.kqueue()
            # max_events=0 makes a registration error raise (ESRCH for a gone
            # owner) instead of arriving as an EV_ERROR event.
            kq.control(
                [select.kevent(owner, select.KQ_FILTER_PROC, select.KQ_EV_ADD, select.KQ_NOTE_EXIT)],
                0,
                0,
            )
            wait_for_exit = functools.partial(kq.control, None, 1)
        else:
            poller = select.poll()
            poller.register(os.pidfd_open(owner), select.POLLIN)
            wait_for_exit = poller.poll
    except ProcessLookupError:
        return  # already gone
    except (AttributeError, OSError):
        # Slow fallback, only where exit notification is unavailable: Linux
        # before 5.3, a seccomp filter denying pidfd_open, a CPython built
        # without os.pidfd_open.
        while _owner_alive_posix(owner, initial_ppid):
            time.sleep(30.0)
        return
    if _owner_alive_posix(owner, initial_ppid):
        wait_for_exit()


def _wait_owner_windows(owner: int) -> None:
    # Blocks until the owner exits. os.kill(pid, 0) on Windows TERMINATES the
    # target, so a SYNCHRONIZE handle wait is the only sound probe.
    from ctypes import wintypes

    SYNCHRONIZE = 0x00100000
    INFINITE = 0xFFFFFFFF
    k32 = ctypes.WinDLL("kernel32", use_last_error=True)
    k32.OpenProcess.argtypes = [wintypes.DWORD, wintypes.BOOL, wintypes.DWORD]
    k32.OpenProcess.restype = wintypes.HANDLE
    k32.WaitForSingleObject.argtypes = [wintypes.HANDLE, wintypes.DWORD]
    k32.WaitForSingleObject.restype = wintypes.DWORD
    k32.CloseHandle.argtypes = [wintypes.HANDLE]
    k32.CloseHandle.restype = wintypes.BOOL
    handle = k32.OpenProcess(SYNCHRONIZE, False, owner)
    if not handle:
        return  # already gone (or unprobeable): exit rather than run ownerless
    try:
        k32.WaitForSingleObject(handle, INFINITE)
    finally:
        k32.CloseHandle(handle)


def _owner_watchdog(owner: int, initial_ppid: int) -> None:
    if os.name == "nt":
        _wait_owner_windows(owner)
    else:
        _wait_owner_posix(owner, initial_ppid)
    # Event-loop-independent by design: a synchronous cell monopolizes the
    # loop, so the queued EOF shutdown can never run; hard-exit from here.
    try:
        _kill_live_handles()
    except BaseException:  # noqa: BLE001
        pass
    os._exit(1)


def _start_owner_watchdog() -> None:
    threading.Thread(
        target=_owner_watchdog, args=(_resolve_owner_pid(), os.getppid()), daemon=True
    ).start()

def main() -> None:
    stdin_fd = protocol._setup_fds()
    _start_owner_watchdog()

    # A real __main__ module makes dill pickle user functions/classes by value.
    user_module = types.ModuleType("__main__")
    user_module.__dict__["__builtins__"] = __builtins__
    sys.modules["__main__"] = user_module

    state._loop = asyncio.new_event_loop()
    asyncio.set_event_loop(state._loop)
    queue: asyncio.Queue[dict[str, Any]] = asyncio.Queue()
    # The kernel owns its signal mask. A host that blocks SIGINT on the
    # spawning thread (tokio-style signal handling) leaks that mask through
    # fork+exec — an inherited-blocked SIGINT silences the whole interrupt
    # machinery: a user interrupt raises a signal that never delivers, and a
    # stuck cell wedges the session until the agent clock. Unblock before
    # arming the handler.
    if hasattr(state.signal, "pthread_sigmask"):
        state.signal.pthread_sigmask(state.signal.SIG_UNBLOCK, {state.signal.SIGINT})
    state.signal.signal(state.signal.SIGINT, execute._sigint_handler)
    file_guard.install()
    threading.Thread(target=host._read_requests, args=(stdin_fd, queue), daemon=True).start()

    protocol._send({"event": "ready", "protocol": protocol.PROTOCOL_VERSION, "python": platform.python_version()})

    state._serve_task = state._loop.create_task(_serve(queue, user_module.__dict__))
    # On the loop, so re-attached shells can deliver their completion notices.
    state._loop.call_soon(_rehydrate_persistent_shells)
    # A KeyboardInterrupt escaping a cell or background task stops
    # run_until_complete; the interrupt is already recorded, so resume serving.
    while not state._serve_task.done():
        try:
            state._loop.run_until_complete(state._serve_task)
        except KeyboardInterrupt:
            continue
    state._loop.close()
