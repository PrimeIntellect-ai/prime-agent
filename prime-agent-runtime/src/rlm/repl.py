
from __future__ import annotations

import _thread
import ast
import asyncio
import codecs
import contextvars
import ctypes
import functools
import inspect
import io
import json
import linecache
import os
import pickle
import platform
import select
import signal
import sys
import tempfile
import threading
import time
import traceback
import types
import uuid
from collections.abc import Awaitable, Callable
from typing import Any

from . import file_guard
from .factory import schedule_activity
from .bash import _kill_live_handles, _rehydrate_persistent_shells

PROTOCOL_VERSION = 3

DEFAULT_SNAPSHOT_MAX_BYTES = 256 * 1024 * 1024
DEFAULT_SNAPSHOT_MAX_VARIABLE_BYTES = 16 * 1024 * 1024

_SNAPSHOT_MAGIC = b"PRIME-AGENT-KERNEL-SNAPSHOT-V2\n"

# Stream writes must fit one protocol frame: the host buffers whole lines
# before its per-execution truncation, and raw fd writes already arrive as
# 64 KiB pump chunks.
_STREAM_FRAME_TEXT_CAP = 64 * 1024
# The host truncates results at a smaller per-execution maxChars, so this only
# bounds a pathological repr or exception text in transit.
_RESULT_TEXT_CAP = 1_048_576
_RESULT_TRUNCATION_MARKER = f"\n[... result truncated at {_RESULT_TEXT_CAP} characters ...]"
# Oversized display and host_request payloads fail the cell instead of wedging host memory.
_PAYLOAD_CAP = 16 * 1024 * 1024

# Names the session bootstrap re-creates on every start; never snapshotted.
_ALWAYS_SKIP = {"rlm", "mcp", "bash", "asyncio", "In", "Out", "get_ipython", "exit", "quit", "open"}
# IPython-injected names that may appear in a snapshot payload; never restored.
_RESTORE_SKIP = {"In", "Out", "get_ipython"}
# The target of the last successful snapshot, remembered so an EOF shutdown
# (the host process died without a graceful dispose) can flush the final
# namespace before exit. `None` until this process has committed a snapshot:
# an EOF before that must not overwrite the on-disk payload with a namespace
# the host never considered durable.
_last_snapshot_target: dict[str, Any] | None = None

_protocol_fd: int = -1
# The host's stderr before _setup_fds captures fd 2: the only channel that can
# report a dropped protocol frame without feeding it back into the protocol.
_host_stderr_fd: int = -1
_write_lock = threading.Lock()
_loop: asyncio.AbstractEventLoop | None = None
_serve_task: asyncio.Task[Any] | None = None


class _CellExecution:
    def __init__(self) -> None:
        self.finished = asyncio.Event()
        self.owner: asyncio.Task[Any] | None = None


# Asyncio tasks copy cell context at creation, so detached tasks retain their
# output attribution and completion barrier. Threads start with a fresh context.
_current_cell: contextvars.ContextVar[str | None] = contextvars.ContextVar("_current_cell", default=None)
_current_cell_execution: contextvars.ContextVar[_CellExecution | None] = contextvars.ContextVar(
    "_current_cell_execution", default=None
)
_active: dict[str, asyncio.Task[Any]] = {}
_interrupted: set[str] = set()
_cell_counter = 0
_pending_host: dict[str, "asyncio.Future[dict[str, Any]]"] = {}
_pending_host_sync: dict[str, list[Any]] = {}
_host_sync_closed = False
_host_closed = False

_mcp_status_tasks: "set[asyncio.Task[None]]" = set()

_interrupt_lock = threading.Lock()
_inflight: set[str] = set()
_pending_interrupts: dict[str, Any] = {"ids": set(), "any": False}
# Requests whose interrupt the SIGINT handler delivers. A set, not one slot:
# the host stops every running cell at once, and SIGINTs sent before the
# handler runs coalesce into one handler call.
_sigint_targets: set[str] = set()
_finishing_rid: str | None = None
_handoff_interrupted: set[str] = set()
_cell_tasks: "set[asyncio.Task[None]]" = set()
_cell_files: dict[str, str] = {}
_SYNC_CELL_ADMISSION_WAIT_S = 5.0
_KERNEL_BUSY_SYNC_CELL = (
    "cell '{holder}' is running blocking code and holds the kernel, so this cell did not run. "
    'Retry with `stop_cell: "{holder}"` to stop it and run this cell.'
)
_KERNEL_BUSY_UNKNOWN_CELL = (
    "a backgrounded cell is running blocking code and holds the kernel, so this cell did not run. "
    "Retry with `stop_cell` set to the cell id from its auto-background notice to stop it and run this cell."
)


def _send(event: dict[str, Any]) -> None:
    data = (json.dumps(event, separators=(",", ":")) + "\n").encode()
    on_main = threading.current_thread() is threading.main_thread()
    mask_sigint = on_main and hasattr(signal, "pthread_sigmask")
    defer_sigint = (
        on_main
        and not mask_sigint
        and hasattr(signal, "signal")
        and hasattr(signal, "SIGINT")
    )
    deferred = False
    deferred_frame: types.FrameType | None = None
    previous_handler: Any = None
    with _write_lock:
        view = memoryview(data)
        previous_mask = (
            signal.pthread_sigmask(signal.SIG_BLOCK, {signal.SIGINT}) if mask_sigint else None
        )
        if defer_sigint:

            def _defer_sigint(signum: int, frame: types.FrameType | None) -> None:
                nonlocal deferred, deferred_frame
                deferred = True
                deferred_frame = frame

            previous_handler = signal.signal(signal.SIGINT, _defer_sigint)
        try:
            while view:
                view = view[os.write(_protocol_fd, view) :]
        except OSError as err:
            try:
                os.write(_host_stderr_fd, f"rlm.repl: dropped protocol frame: {err}\n".encode())
            except OSError:
                pass
        finally:
            if previous_mask is not None:
                signal.pthread_sigmask(signal.SIG_SETMASK, previous_mask)
            if defer_sigint and previous_handler is not None:
                signal.signal(signal.SIGINT, previous_handler)
    if deferred:
        if callable(previous_handler):
            previous_handler(signal.SIGINT, deferred_frame)
        elif previous_handler is not getattr(signal, "SIG_IGN", None):
            _thread.interrupt_main()


def _check_payload(event: str, data: dict[str, Any]) -> None:
    if len(json.dumps(data, allow_nan=False)) > _PAYLOAD_CAP:
        raise ValueError(f"{event} payload exceeds the {_PAYLOAD_CAP}-character frame cap")


def emit(data: dict[str, Any]) -> None:
    """Ship one display event carrying a dict of MIME type -> JSON payload.

    Thread-safe; the event is tagged with the cell running at call time.
    """
    if not isinstance(data, dict) or not data or not all(isinstance(k, str) for k in data):
        raise TypeError("emit() requires a non-empty dict keyed by MIME type strings")
    _check_payload("display", data)
    _send({"event": "display", "id": _current_cell.get(), "data": data})


def is_active() -> bool:
    """True when this process serves the repl protocol (not merely imported)."""
    return _protocol_fd >= 0


def current_cell_id() -> str | None:
    """The id of the cell whose code (or a task it started) is running here."""
    return _current_cell.get()


def current_cell_completion_context() -> tuple[asyncio.Event, asyncio.Task[Any] | None] | None:
    """Return the calling cell's completion barrier and owning execution task."""
    execution = _current_cell_execution.get()
    if execution is None:
        return None
    return execution.finished, execution.owner


def active_cell_task() -> asyncio.Task[Any] | None:
    """A live cell body task, the newest when cells run side by side, or None
    between cells (global state, not the cell contextvar — detached tasks keep
    stale context copies)."""
    with _interrupt_lock:
        tasks = list(_active.values())
    return next((task for task in reversed(tasks) if not task.done()), None)


def _loop_cell_files() -> list[str]:
    files: list[str] = []
    frame = sys._current_frames().get(threading.main_thread().ident)  # noqa: SLF001
    while frame is not None:
        if frame.f_code.co_filename.startswith("<cell-"):
            files.append(frame.f_code.co_filename)
        frame = frame.f_back
    return files


def _beside_sync_cell() -> bool:
    """Whether a cell is running and the loop thread is inside cell code."""
    with _interrupt_lock:
        if not _active:
            return False
    return bool(_loop_cell_files())


def _kernel_busy_message() -> str:
    files = _loop_cell_files()
    with _interrupt_lock:
        holders = [_cell_files[name] for name in files if name in _cell_files]
    if not holders:
        return _KERNEL_BUSY_UNKNOWN_CELL
    return _KERNEL_BUSY_SYNC_CELL.format(holder=holders[-1])


def _admit_beside_sync_cell(req: dict[str, Any], queue: asyncio.Queue[dict[str, Any]]) -> None:
    assert _loop is not None
    rid = req["id"]
    deadline = time.monotonic() + _SYNC_CELL_ADMISSION_WAIT_S
    while _beside_sync_cell():
        with _interrupt_lock:
            interrupted = rid in _pending_interrupts["ids"]
        if interrupted or time.monotonic() >= deadline:
            _finish_request(rid)
            if interrupted:
                _send({"event": "error", "id": rid, "ename": "KeyboardInterrupt", "evalue": "", "traceback": ["KeyboardInterrupt\n"]})
            else:
                _send({"event": "error", "id": rid, "ename": "KernelBusy", "evalue": _kernel_busy_message(), "traceback": []})
            _send({"event": "done", "id": rid, "status": "error"})
            return
        time.sleep(0.02)
    _loop.call_soon_threadsafe(queue.put_nowait, req)


async def host_request(data: dict[str, Any]) -> dict[str, Any]:
    """Send one typed request to the host and await its raw reply dict."""
    if _loop is None:
        raise RuntimeError("repl runtime is not serving")
    if _host_closed:
        raise RuntimeError("host connection closed; host_request cannot be answered")
    _check_payload("host_request", data)
    rid = uuid.uuid4().hex
    future: asyncio.Future[dict[str, Any]] = _loop.create_future()
    _pending_host[rid] = future
    try:
        _send({"event": "host_request", "id": rid, "data": data})
        return await future
    finally:
        _pending_host.pop(rid, None)


def host_request_sync(data: dict[str, Any]) -> dict[str, Any]:
    """Send one typed request to the host and block until its raw reply.

    For synchronous APIs (a harness write in a cell): the reader thread
    resolves the reply without the event loop, so blocking the loop thread
    here cannot deadlock."""
    if _loop is None:
        raise RuntimeError("repl runtime is not serving")
    if _host_closed:
        raise RuntimeError("host connection closed; host_request cannot be answered")
    _check_payload("host_request", data)
    rid = uuid.uuid4().hex
    slot: list[Any] = [threading.Event(), None]
    _pending_host_sync[rid] = slot
    try:
        if _host_sync_closed:
            raise RuntimeError("host connection closed; host_request cannot be answered")
        _send({"event": "host_request", "id": rid, "data": data})
        slot[0].wait()
        return slot[1]
    finally:
        _pending_host_sync.pop(rid, None)


def _fail_pending_sync_host_requests() -> None:
    global _host_sync_closed
    _host_sync_closed = True
    for slot in list(_pending_host_sync.values()):
        if slot[0].is_set():
            continue
        slot[1] = {"status": "error", "error": "host connection closed; host_request cannot be answered"}
        slot[0].set()


def _fail_pending_host_requests() -> None:
    global _host_closed
    _host_closed = True
    for future in _pending_host.values():
        if not future.done():
            future.set_exception(RuntimeError("host connection closed; host_request cannot be answered"))


def teardown_started() -> bool:
    """Whether the kernel's shutdown teardown already began: an explicit
    shutdown request or a host EOF, both of which set the flag BEFORE any
    pending host request is failed (the loop thread's teardown half), so a
    transport failure that arrives after it is host loss, not a business
    verdict. The flag is set only on the kernel's real shutdown path, never
    by an exception handler."""
    return _host_closed


def _resolve_host_reply(rid: str, data: dict[str, Any]) -> None:
    assert _loop is not None
    slot = _pending_host_sync.get(rid)
    if slot is not None:
        slot[1] = data
        slot[0].set()
        return

    def deliver() -> None:
        future = _pending_host.get(rid)
        if future is not None and not future.done():
            future.set_result(data)

    _loop.call_soon_threadsafe(deliver)


class _Pump:

    def __init__(self, read_fd: int, write_fd: int, stream: str) -> None:
        self._read_fd = read_fd
        self._token_fd = os.dup(write_fd)
        self._stream = stream
        self._decoder = codecs.getincrementaldecoder("utf-8")("replace")
        self._lock = threading.Lock()
        self._watch: tuple[bytes, threading.Event] | None = None
        self._buf = b""
        self._thread = threading.Thread(target=self._run, daemon=True)
        self._thread.start()

    def drain(self) -> None:
        token = b"\xff<drain:" + uuid.uuid4().hex.encode() + b">\xff"
        seen = threading.Event()
        with self._lock:
            self._watch = (token, seen)
        try:
            os.write(self._token_fd, token)
            while not seen.wait(0.1):
                if not self._thread.is_alive():
                    return
        except OSError:
            return
        finally:
            with self._lock:
                self._watch = None

    def _run(self) -> None:
        while True:
            try:
                chunk = os.read(self._read_fd, 65536)
            except OSError:
                break
            if not chunk:
                break
            self._feed(chunk)

    def _feed(self, chunk: bytes) -> None:
        data = self._buf + chunk
        self._buf = b""
        with self._lock:
            watch = self._watch
        if watch is None:
            self._emit(data)
            return
        token, seen = watch
        while True:
            i = data.find(token)
            if i == -1:
                break
            self._emit(data[:i])
            self._finish_decode()
            seen.set()
            data = data[i + len(token) :]
        hold = 0
        for k in range(min(len(data), len(token) - 1), 0, -1):
            if data.endswith(token[:k]):
                hold = k
                break
        if hold:
            self._buf = data[len(data) - hold :]
            data = data[: len(data) - hold]
        self._emit(data)

    def _emit(self, data: bytes) -> None:
        if not data:
            return
        text = self._decoder.decode(data)
        if text:
            _send({"event": self._stream, "id": None, "text": text})

    def _finish_decode(self) -> None:
        text = self._decoder.decode(b"", final=True)
        self._decoder = codecs.getincrementaldecoder("utf-8")("replace")
        if text:
            _send({"event": self._stream, "id": None, "text": text})


class _TaggedBuffer(io.RawIOBase):

    def __init__(self, fallback_fd: int) -> None:
        self._fallback_fd = fallback_fd

    def write(self, data: Any) -> int:
        # memoryview (unlike bytes()) rejects int, matching a real buffer's TypeError.
        view = memoryview(data).cast("B")
        total = len(view)
        # Pipe writes can be short for payloads above the pipe capacity.
        while view:
            view = view[os.write(self._fallback_fd, view) :]
        return total

    def flush(self) -> None:
        pass

    def fileno(self) -> int:
        return self._fallback_fd

    def writable(self) -> bool:
        return True


class _TaggedWriter(io.TextIOBase):

    def __init__(self, stream: str, fallback_fd: int) -> None:
        self._stream = stream
        self._fallback_fd = fallback_fd
        self._frame_lock = threading.Lock()
        self._buffer = _TaggedBuffer(fallback_fd)

    def write(self, text: str) -> int:
        if not isinstance(text, str):
            raise TypeError(f"write() argument must be str, not {type(text).__name__}")
        if text:
            cell_id = _current_cell.get()
            with self._frame_lock:
                for start in range(0, len(text), _STREAM_FRAME_TEXT_CAP):
                    _send(
                        {
                            "event": self._stream,
                            "id": cell_id,
                            "text": text[start : start + _STREAM_FRAME_TEXT_CAP],
                        }
                    )
        return len(text)

    def flush(self) -> None:
        pass

    def fileno(self) -> int:
        return self._fallback_fd

    def writable(self) -> bool:
        return True

    @property
    def buffer(self) -> _TaggedBuffer:
        return self._buffer

    @property
    def encoding(self) -> str:
        return "utf-8"

    @property
    def errors(self) -> str:
        return "replace"


def _consume_task_exception(task: asyncio.Task[Any]) -> None:
    """Retrieve a killed task's exception so no never-retrieved noise is logged."""
    if not task.cancelled():
        task.exception()


def _sigint_handler(signum: int, frame: types.FrameType | None) -> None:
    # Handler runs in the main (loop) thread: current_task is whose step the signal interrupted.
    running = asyncio.current_task(_loop) if _loop is not None else None
    raise_now = False
    # No lock (the main thread may hold it): the lookup by target id drops a
    # SIGINT delayed past its request's finish, so it cannot hit a later cell.
    for target in tuple(_sigint_targets):
        task = _active.get(target)
        if task is None or task.done():
            if task is not None:
                # Handoff: the task is done but _run_guarded's finally has not run
                # yet, so the main thread may be inside loop internals where raising
                # would kill the serve loop. Record it; the finishing phase consumes it.
                _handoff_interrupted.add(target)
            elif target == _finishing_rid:
                # Post-run repr/drain is synchronous main-thread work: raise into it.
                raise_now = True
            continue
        _interrupted.add(target)
        if running is task:
            # The active request's own step (sync bytecode or an EINTR-woken syscall): raise into it.
            raise_now = True
            continue
        # Loop idle in select() or another task mid-step: cancel the active task (same thread, safe).
        task.cancel()
        if (
            running is not None
            and running is not _serve_task
            and running not in _cell_tasks
            and running not in _active.values()
        ):
            # A background task blocked in sync code occupies the only thread and would keep the
            # cancel from ever running: raise into it to unwind its step; it dies with the KI.
            # Another cell's body is never such a task: the cancel runs when that cell yields.
            running.add_done_callback(_consume_task_exception)
            raise_now = True
    if raise_now:
        raise KeyboardInterrupt


def _request_interrupt(target: str | None) -> None:
    """Deliver an interrupt now, or park it for the request it targets.

    Runs on the reader thread. Without a target id the interrupt applies to
    the newest running request, else to the next queued one; with a target id
    it applies to that request only. A request finishing its post-run repr/drain
    is still interrupted (never parked: parking would hit the NEXT request).
    Interrupts for finished or unknown requests are dropped.
    """
    with _interrupt_lock:
        rid = next(reversed(_active), None) if target is None else target
        task = _active.get(rid) if rid is not None else None
        if task is not None:
            # Active, or in the done-task handoff before _run_guarded's finally:
            # either way the rid still owns the interrupt (parking here would
            # leak it onto the next request); the handler decides delivery.
            _sigint_targets.add(rid)
        elif _finishing_rid is not None and (target is None or target == _finishing_rid):
            _sigint_targets.add(_finishing_rid)
        elif target is not None:
            if target in _inflight:
                _pending_interrupts["ids"].add(target)
            return
        elif _inflight:
            _pending_interrupts["any"] = True
            return
        else:
            return
    # SIGINT must land on the main thread, where cells execute. POSIX sends it
    # via signal.pthread_kill; Windows lacks pthread_kill, so _thread.interrupt_main
    # trips the same main-thread _sigint_handler (breaking pure-Python sync cells,
    # Windows time.sleep, and the finishing repr/drain while preserving
    # _sigint_targets revalidation and snapshot/restore SIGINT parking).
    if hasattr(signal, "pthread_kill"):
        signal.pthread_kill(threading.main_thread().ident, signal.SIGINT)
    else:
        _thread.interrupt_main()
    if _loop is not None:
        _loop.call_soon_threadsafe(lambda: None)


def _consume_pending_interrupt(rid: str) -> bool:
    pending = _pending_interrupts["any"] or rid in _pending_interrupts["ids"]
    _pending_interrupts["any"] = False
    _pending_interrupts["ids"].discard(rid)
    return pending


def _consume_handoff_interrupt(rid: str) -> bool:
    with _interrupt_lock:
        pending = rid in _handoff_interrupted
        _handoff_interrupted.discard(rid)
        return pending


def _finish_locked(rid: str) -> None:
    """Drop a finished request; a parked untargeted interrupt survives while others are inflight."""
    global _finishing_rid
    if _finishing_rid == rid:
        _finishing_rid = None
    # An unconsumed handoff interrupt dies with its request (state requests
    # have no cancellable post-run work); it must never hit the next request.
    _handoff_interrupted.discard(rid)
    _interrupted.discard(rid)
    # The target dies with its request: a later request reusing this id must
    # not match a stale target when a delayed/external SIGINT arrives.
    _sigint_targets.discard(rid)
    _inflight.discard(rid)
    _pending_interrupts["ids"].discard(rid)
    if not _inflight:
        _pending_interrupts["any"] = False


def _finish_request(rid: str) -> None:
    with _interrupt_lock:
        _finish_locked(rid)


_RUNTIME_FILE = __file__


def _cell_stack(stack: traceback.StackSummary) -> traceback.StackSummary | None:
    start = next((i for i, f in enumerate(stack) if f.filename.startswith("<cell-")), None)
    if start is None:
        return None
    return traceback.StackSummary.from_list([f for f in stack[start:] if f.filename != _RUNTIME_FILE])


def _safe_str(exc: BaseException) -> str:
    try:
        return str(exc)
    except BaseException:  # noqa: BLE001 - a broken __str__ must not kill the runtime
        return "<exception str() failed>"


def _cap_text(text: str) -> str:
    if len(text) > _RESULT_TEXT_CAP:
        return text[:_RESULT_TEXT_CAP] + _RESULT_TRUNCATION_MARKER
    return text


def _cap_traceback_lines(lines: list[str]) -> list[str]:
    total = sum(len(line) for line in lines)
    if total <= _RESULT_TEXT_CAP:
        return lines
    kept: list[str] = []
    remaining = _RESULT_TEXT_CAP
    for line in reversed(lines):
        if len(line) > remaining:
            if not kept:
                kept.append(line)
            break
        kept.append(line)
        remaining -= len(line)
    kept.reverse()
    kept.insert(
        0,
        f"[... traceback truncated: kept the newest {len(kept)} of {len(lines)} entries "
        f"to fit {_RESULT_TEXT_CAP} characters ...]\n",
    )
    return kept


def _error_event(cell_id: str, exc: BaseException) -> dict[str, Any]:
    te = traceback.TracebackException.from_exception(exc)
    stack = _cell_stack(te.stack)
    if stack is None:
        lines = traceback.format_exception_only(type(exc), exc)
    else:
        te.stack = stack
        lines = list(te.format())
    return {
        "event": "error",
        "id": cell_id,
        "ename": type(exc).__name__,
        "evalue": _cap_text(_safe_str(exc)),
        "traceback": _cap_traceback_lines([_cap_text(line) for line in lines]),
    }


def _interrupt_event(cell_id: str, exc: BaseException) -> dict[str, Any]:
    stack = _cell_stack(traceback.extract_tb(exc.__traceback__))
    lines = []
    if stack:
        lines = ["Traceback (most recent call last):\n"]
        lines.extend(stack.format())
    lines.append("KeyboardInterrupt\n")
    return {"event": "error", "id": cell_id, "ename": "KeyboardInterrupt", "evalue": "", "traceback": lines}


def _compile_cell(code: str, filename: str) -> tuple[list[types.CodeType], bool]:
    linecache.cache[filename] = (len(code), None, code.splitlines(keepends=True), filename)
    tree = ast.parse(code, filename)
    trailing: ast.Expression | None = None
    if tree.body and isinstance(tree.body[-1], ast.Expr):
        trailing = ast.Expression(tree.body.pop().value)
    flags = ast.PyCF_ALLOW_TOP_LEVEL_AWAIT
    codes: list[types.CodeType] = []
    if tree.body:
        codes.append(compile(tree, filename, "exec", flags=flags, dont_inherit=True))
    if trailing is not None:
        codes.append(compile(trailing, filename, "eval", flags=flags, dont_inherit=True))
    return codes, trailing is not None


async def _run_codes(codes: list[types.CodeType], ns: dict[str, Any]) -> Any:
    value: Any = None
    for code_obj in codes:
        value = eval(code_obj, ns)  # noqa: S307 - executing the model's cell is the runtime's job
        if code_obj.co_flags & inspect.CO_COROUTINE:
            value = await value
    return value


async def _run_guarded(task: asyncio.Task[Any], rid: str) -> tuple[str, Any, dict[str, Any] | None]:
    with _interrupt_lock:
        _interrupted.discard(rid)
        _active[rid] = task
        if _consume_pending_interrupt(rid):
            _interrupted.add(rid)
            task.cancel()
    try:
        value = await task
        return "ok", value, None
    except asyncio.CancelledError as exc:
        if rid in _interrupted:
            return "error", None, _interrupt_event(rid, exc)
        return "error", None, _error_event(rid, exc)
    except BaseException as exc:  # noqa: BLE001 - every cell failure becomes an error event
        return "error", None, _error_event(rid, exc)
    finally:
        with _interrupt_lock:
            global _finishing_rid
            # The rid stays inflight and interrupt-targetable through the
            # post-run repr/drain; the handler closes the window via _finish_request.
            # Set before clearing _active: the lock-free handler must always see
            # the rid in one of the two slots, never a torn in-between state.
            _finishing_rid = rid
            _active.pop(rid, None)


async def _handle_execute(req: dict[str, Any], ns: dict[str, Any]) -> None:
    global _cell_counter
    # The runtime's OWN bootstrap execute never counts as the host's
    # release: the provisioner sends it after every restore attempt
    # (a refused restore included), so arming on it would collect
    # persisted runs before the host's gates permitted any command.
    runtime_bootstrap = bool(req.get("runtime_bootstrap"))
    if not runtime_bootstrap:
        # The first executed command the host dispatches is the
        # factory arm's release: no restore ran (a fresh namespace)
        # or the restore already proved itself, and the host only
        # dispatches past the gates it owns — the persisted runs may
        # arm now that execution is permitted. This replaces the
        # boot-time arm (a reader boot that never executes must never
        # collect runs).
        from .factory import boot_arm_persisted_runs

        boot_arm_persisted_runs()
    cell_id = req["id"]
    _cell_counter += 1
    filename = f"<cell-{_cell_counter}>"
    with _interrupt_lock:
        _cell_files[filename] = cell_id
    execution = _CellExecution()
    cell_token = _current_cell.set(cell_id)
    execution_token = _current_cell_execution.set(execution)
    suppress_token = file_guard.enter_suppress() if runtime_bootstrap else None
    try:
        codes, has_trailing = _compile_cell(req["code"], filename)
        assert _loop is not None
        task = _loop.create_task(_run_codes(codes, ns))
        execution.owner = task
        status, value, error = await _run_guarded(task, cell_id)
        result_text: str | None = None
        try:
            if _consume_handoff_interrupt(cell_id) and status == "ok":
                status, error = "error", _error_event(cell_id, KeyboardInterrupt())
            if status == "ok" and has_trailing and value is not None:
                try:
                    ns["_"] = value
                    result_text = repr(value)
                except BaseException as exc:  # noqa: BLE001 - a broken __repr__ is a cell error
                    status, error = "error", _error_event(cell_id, exc)
            if result_text is not None:
                result_text = _cap_text(result_text)
            _drain_output()
        finally:
            _finish_request(cell_id)
        if result_text is not None:
            _send({"event": "result", "id": cell_id, "text": result_text})
        if error is not None:
            _send(error)
        _send({"event": "done", "id": cell_id, "status": status})
    finally:
        if suppress_token is not None:
            file_guard.exit_suppress(suppress_token)
        execution.owner = None
        execution.finished.set()
        with _interrupt_lock:
            del _cell_files[filename]
        _current_cell_execution.reset(execution_token)
        _current_cell.reset(cell_token)


def _drain_output() -> None:
    # Per-stream, and ValueError too: a cell may close sys.stdout/sys.stderr, and
    # flushing a closed file raises ValueError, or rebind them to a flush-less
    # object (AttributeError); neither may kill the serve loop nor skip flushing
    # the other stream.
    for stream in (sys.stdout, sys.stderr):
        try:
            stream.flush()
        except (OSError, ValueError, AttributeError):
            pass
    _pump_out.drain()
    _pump_err.drain()


class _SnapshotSizeLimitExceeded(Exception):
    pass


class _CappedWriter:
    def __init__(self, sink: Any, limit: int) -> None:
        self._sink = sink
        self._limit = limit
        self.written = 0

    def write(self, chunk: Any) -> int:
        size = len(chunk)
        if self.written + size > self._limit:
            raise _SnapshotSizeLimitExceeded()
        self._sink.write(chunk)
        self.written += size
        return size


def _read_snapshot_records(fh: Any, max_bytes: int, max_variable_bytes: int) -> dict[str, bytes]:
    fh.seek(0, os.SEEK_END)
    size = fh.tell()
    fh.seek(len(_SNAPSHOT_MAGIC))
    records: dict[str, bytes] = {}
    total = 0
    while fh.tell() < size:
        header = fh.read(4)
        if len(header) < 4:
            raise ValueError("truncated snapshot record")
        name_len = int.from_bytes(header, "little")
        if fh.tell() + name_len + 8 > size:
            raise ValueError("truncated snapshot record")
        if name_len > max_bytes:
            raise ValueError("snapshot record name exceeds the aggregate byte cap")
        name = fh.read(name_len)
        raw_len = fh.read(8)
        blob_len = int.from_bytes(raw_len, "little")
        if len(raw_len) < 8 or fh.tell() + blob_len > size:
            raise ValueError("truncated snapshot record")
        if blob_len > max_variable_bytes:
            raise ValueError("snapshot record exceeds the per-variable byte cap")
        total += blob_len
        if total > max_bytes:
            raise ValueError("snapshot payload exceeds the aggregate byte cap")
        blob = fh.read(blob_len)
        if len(blob) < blob_len:
            raise ValueError("truncated snapshot record")
        records[name.decode("utf-8")] = blob
    return records


def _snapshot_state(
    ns: dict[str, Any],
    path: str,
    manifest_path: str,
    max_bytes: int,
    max_variable_bytes: int,
    prune_oversized: bool,
    committed: list[dict[str, Any]] | None = None,
) -> dict[str, Any]:
    import datetime

    try:
        import dill
    except Exception as err:  # noqa: BLE001 - dill is provisioned by the host, not a hard dep
        return {"error": f"dill unavailable: {err}"}
    dill.settings["recurse"] = True

    saved: list[str] = []
    skipped: list[dict[str, str]] = []
    oversized: list[str] = []
    missing = object()

    os.makedirs(os.path.dirname(path) or ".", exist_ok=True)
    temps: list[str] = []

    def stage_temp(target: str, mode: str):
        # Unique same-directory temps: a fixed '.tmp' name could alias the other
        # final path (clobbering it) or collide with a concurrent snapshot.
        fd, name = tempfile.mkstemp(
            dir=os.path.dirname(target) or ".", prefix=os.path.basename(target) + ".", suffix=".tmp"
        )
        temps.append(name)
        try:
            return os.fdopen(fd, mode), name
        except BaseException:
            os.close(fd)
            raise

    def discard_temps() -> None:
        for stale in temps:
            try:
                os.remove(stale)
            except OSError:
                pass

    stage = "write"
    parked: list[int] = []
    handler_installed = False
    previous = None
    try:
        try:
            if max_bytes < len(_SNAPSHOT_MAGIC):
                # Even the header alone busts the cap: keep the committed-payload <= cap invariant.
                return {"error": "write failed: snapshot exceeds aggregate snapshot size cap"}
            fh, tmp = stage_temp(path, "wb")
            with fh:
                # Single pass: each variable is dill-serialized exactly once, streamed
                # into the staged temp. The record header is charged against the aggregate
                # cap up front, so a completed record can never overflow it (no prefix re-dump).
                total = fh.write(_SNAPSHOT_MAGIC)
                for name in list(ns.keys()):
                    if name.startswith("_") or name in _ALWAYS_SKIP:
                        continue
                    value = ns.get(name, missing)
                    if value is missing:
                        skipped.append({"name": name, "reason": "deleted during snapshot"})
                        continue
                    try:
                        encoded = name.encode("utf-8")
                    except UnicodeEncodeError as err:
                        # A lone-surrogate name (e.g. "\ud800") cannot ride the
                        # v2 record header; skip it like any other unserializable
                        # name instead of failing the whole snapshot.
                        skipped.append({"name": name, "reason": f"{type(err).__name__}: {_safe_str(err)[:200]}"})
                        continue
                    # Record header: 4-byte name length + 8-byte blob length, plus the name itself.
                    budget = max_bytes - total - 12 - len(encoded)
                    # Prune mode measures at the full per-variable cap: only that cap decides
                    # pruned-ness, and the write always re-measures — in-place mutation
                    # defeats any name-based size tracking from an earlier dump.
                    limit = max_variable_bytes if prune_oversized else min(max_variable_bytes, budget)
                    buffer = io.BytesIO()
                    try:
                        dill.dump(value, _CappedWriter(buffer, limit))
                        blob = buffer.getvalue()
                    except _SnapshotSizeLimitExceeded:
                        if not prune_oversized and budget < max_variable_bytes:
                            skipped.append({"name": name, "reason": "exceeds aggregate snapshot size cap"})
                        else:
                            skipped.append({"name": name, "reason": "exceeds per-variable snapshot size cap"})
                            oversized.append(name)
                        continue
                    except Exception as err:  # noqa: BLE001 - one unpicklable name must not abort the snapshot
                        skipped.append({"name": name, "reason": f"{type(err).__name__}: {_safe_str(err)[:200]}"})
                        continue
                    if total + 12 + len(encoded) + len(blob) > max_bytes:
                        skipped.append({"name": name, "reason": "exceeds aggregate snapshot size cap"})
                        continue
                    fh.write(len(encoded).to_bytes(4, "little"))
                    fh.write(encoded)
                    fh.write(len(blob).to_bytes(8, "little"))
                    fh.write(blob)
                    total += 12 + len(encoded) + len(blob)
                    saved.append(name)
                saved.sort()
                pruned = sorted(name for name in oversized if name in ns) if prune_oversized else []
                manifest = {
                    "version": 1,
                    "savedNames": saved,
                    "skipped": skipped,
                    "pruned": pruned,
                    "bytes": total,
                    "pythonVersion": sys.version.split()[0],
                    "timestamp": datetime.datetime.now(datetime.timezone.utc).isoformat(),
                }
                stage = "manifest write"
                fh, manifest_tmp = stage_temp(manifest_path, "w")
                with fh:
                    json.dump(manifest, fh)
        except BaseException as err:  # noqa: BLE001 - Exception -> error dict, rest propagates
            if not isinstance(err, Exception):
                raise
            return {"error": f"{stage} failed: {err}"}

        previous = signal.signal(signal.SIGINT, lambda signum, frame: parked.append(signum))
        handler_installed = True
        try:
            os.replace(tmp, path)
        except OSError as err:
            return {"error": f"write failed: {err}"}
        try:
            os.replace(manifest_tmp, manifest_path)
        except OSError as err:
            return {"error": f"manifest write failed: {err}"}
        for name in pruned:
            ns.pop(name, None)
        result = {"saved": saved, "skipped": skipped, "pruned": pruned, "bytes": total}
        if committed is not None:
            committed.append(result)
    finally:
        try:
            discard_temps()
        finally:
            if handler_installed:
                signal.signal(signal.SIGINT, previous)
    return result


def _revive_with_live_globals(
    value: Any,
    ns: dict[str, Any],
    backfill: list[tuple[str, Any]] | None = None,
    memo: dict[int, Any] | None = None,
) -> Any:
    import functools

    if memo is None:
        memo = {}
    if id(value) in memo:
        return memo[id(value)]

    def revive(dep: Any) -> Any:
        return _revive_with_live_globals(dep, ns, backfill, memo)

    if isinstance(value, functools.partial):
        rebuilt = revive(value.func)
        changed = rebuilt is not value.func
        args = []
        keywords = {}
        for arg in value.args:
            revived = revive(arg)
            changed = changed or revived is not arg
            args.append(revived)
        for key, arg in value.keywords.items():
            revived = revive(arg)
            changed = changed or revived is not arg
            keywords[key] = revived
        if not changed:
            memo[id(value)] = value
            value.__dict__.update({key: revive(attr) for key, attr in value.__dict__.items()})
            return value
        rebuilt_partial = functools.partial(rebuilt, *args, **keywords)
        memo[id(value)] = rebuilt_partial
        rebuilt_partial.__dict__.update({key: revive(attr) for key, attr in value.__dict__.items()})
        return rebuilt_partial
    atoms = (int, float, str, bytes, bool, type(None))
    # dill loads __main__.__dict__ by reference, so a saved globals() IS the live ns: never walk it.
    if value is ns:
        return value
    if isinstance(value, (list, dict, set)):
        memo[id(value)] = value
        if isinstance(value, set):
            # Iterate a snapshot: discard+add during iteration would skip members.
            for item in list(value):
                revived = item if type(item) in atoms else revive(item)
                if revived is not item:
                    value.discard(item)
                    value.add(revived)
        elif isinstance(value, list):
            for key, item in enumerate(value):
                revived = item if type(item) in atoms else revive(item)
                if revived is not item:
                    value[key] = revived
        else:
            for key, item in list(value.items()):
                revived = item if type(item) in atoms else revive(item)
                revived_key = key if type(key) in atoms else revive(key)
                if revived_key is not key:
                    del value[key]
                    value[revived_key] = revived
                elif revived is not item:
                    value[key] = revived
        return value
    if type(value) is tuple:
        items = tuple(item if type(item) in atoms else revive(item) for item in value)
        if all(new is old for new, old in zip(items, value)):
            items = value
        return memo.setdefault(id(value), items)
    if type(value) is frozenset:
        # Immutable: rebuild when any member revived (identity equality makes
        # the comparison exact — a rebuilt function never equals the original).
        items = frozenset(item if type(item) in atoms else revive(item) for item in value)
        if items == value:
            items = value
        return memo.setdefault(id(value), items)
    if not isinstance(value, types.FunctionType) or value.__module__ != "__main__":
        return value
    # Defaults and cell contents are revived only after the rebound function is memoized, so a
    # function reachable from its own defaults or closure resolves to it. Cells are revived in
    # place: holders this walk never sees (attribute-held siblings) must keep sharing them.
    rebound = types.FunctionType(value.__code__, ns, value.__name__, None, value.__closure__)
    memo[id(value)] = rebound
    if backfill is not None:
        for name, dep in value.__globals__.items():
            # Snapshots never save _-prefixed or skip-listed names; backfill must not smuggle them past that policy.
            if name in ns or name.startswith("_") or name in _ALWAYS_SKIP or name in _RESTORE_SKIP:
                continue
            backfill.append((name, revive(dep)))
    if value.__defaults__:
        rebound.__defaults__ = tuple(revive(dep) for dep in value.__defaults__)
    if value.__kwdefaults__:
        rebound.__kwdefaults__ = {key: revive(dep) for key, dep in value.__kwdefaults__.items()}
    for cell in value.__closure__ or ():
        if id(cell) in memo:
            continue
        memo[id(cell)] = cell
        try:
            contents = cell.cell_contents
        except ValueError:
            continue
        cell.cell_contents = revive(contents)
    rebound.__doc__ = value.__doc__
    rebound.__dict__.update({key: revive(attr) for key, attr in value.__dict__.items()})
    rebound.__annotations__ = value.__annotations__
    rebound.__qualname__ = value.__qualname__
    rebound.__module__ = value.__module__
    # PEP 695 generics carry their type params here on 3.12+; plain 3.11
    # functions lack the attribute entirely, hence the getattr guard.
    params = getattr(value, "__type_params__", None)
    if params is not None:
        rebound.__type_params__ = params
    return rebound


class _RestoredFileStub(io.IOBase):

    def __init__(self, name: Any, mode: Any) -> None:
        super().__init__()
        self.name = name
        self.mode = mode
        self.close()

    def read(self, size: int = -1) -> Any:
        self._checkClosed()

    def write(self, data: Any) -> Any:
        self._checkClosed()

    def __repr__(self) -> str:
        return f"<closed file {self.name!r} mode={self.mode!r} (restored from snapshot)>"


def _snapshot_unpickler(dill: Any) -> type:
    create_filehandle = dill._dill._create_filehandle

    def stub_filehandle(name: Any, mode: Any, *args: Any) -> Any:
        if isinstance(name, int):
            raise pickle.UnpicklingError(
                f"refusing to reopen raw file descriptor {name} from a snapshot"
            )
        return _RestoredFileStub(name, mode)

    class GuardedUnpickler(dill.Unpickler):
        def find_class(self, module: str, name: str) -> Any:
            target = super().find_class(module, name)
            return stub_filehandle if target is create_filehandle else target

    return GuardedUnpickler


def _restore_state(
    ns: dict[str, Any],
    path: str,
    committed: list[dict[str, Any]] | None = None,
    max_bytes: int | None = None,
    max_variable_bytes: int | None = None,
) -> dict[str, Any]:
    if not os.path.exists(path):
        return {"restored": [], "failed": [], "reason": "snapshot not found"}
    try:
        import dill
    except Exception as err:  # noqa: BLE001
        return {"error": f"dill unavailable: {err}"}
    unpickler = _snapshot_unpickler(dill)
    try:
        with open(path, "rb") as fh:
            if fh.read(len(_SNAPSHOT_MAGIC)) == _SNAPSHOT_MAGIC:
                payload = _read_snapshot_records(
                    fh,
                    max_bytes if max_bytes is not None else DEFAULT_SNAPSHOT_MAX_BYTES,
                    (
                        max_variable_bytes
                        if max_variable_bytes is not None
                        else DEFAULT_SNAPSHOT_MAX_VARIABLE_BYTES
                    ),
                )
            else:
                # Legacy: one dill-pickled dict; old snapshot files must keep restoring.
                fh.seek(0)
                payload = unpickler(fh).load()
    except Exception as err:  # noqa: BLE001 - a corrupt snapshot yields an empty restore
        return {"error": f"load failed: {_safe_str(err)}"}
    if not isinstance(payload, dict):
        return {"error": "corrupt snapshot: not a dict"}

    staged: dict[str, Any] = {}
    failed: list[dict[str, str]] = []
    for name, blob in payload.items():
        if name in _RESTORE_SKIP:
            continue
        try:
            staged[name] = unpickler(io.BytesIO(blob)).load()
        except Exception as err:  # noqa: BLE001 - revive every other name regardless
            failed.append({"name": name, "reason": f"{type(err).__name__}: {_safe_str(err)[:200]}"})
    prepared: dict[str, Any] = {}
    backfill: list[tuple[str, Any]] = []
    revive_failed: list[dict[str, str]] = []
    for name, value in staged.items():
        name_backfill: list[tuple[str, Any]] = []
        try:
            prepared[name] = _revive_with_live_globals(value, ns, name_backfill)
        except Exception as err:  # noqa: BLE001 - one broken revival must not abort the restore
            revive_failed.append({"name": name, "reason": f"{type(err).__name__}: {_safe_str(err)[:200]}"})
            continue
        backfill.extend(name_backfill)
    result = {"restored": sorted(prepared), "failed": failed + revive_failed}
    previous = signal.signal(signal.SIGINT, lambda signum, frame: None)
    try:
        for name, value in prepared.items():
            ns[name] = value
        for name, value in backfill:
            if name not in ns:
                ns[name] = value
        if committed is not None:
            committed.append(result)
    finally:
        signal.signal(signal.SIGINT, previous)
    return result


async def _handle_state(req: dict[str, Any], ns: dict[str, Any]) -> None:
    rid = req["id"]
    committed: list[dict[str, Any]] = []

    async def run() -> dict[str, Any]:
        if req["type"] == "snapshot":
            prune = req.get("prune_oversized", False)
            if not isinstance(prune, bool):
                return {"error": "prune_oversized must be a boolean"}
            for field in ("max_bytes", "max_variable_bytes"):
                if field in req and (
                    isinstance(req[field], bool) or not isinstance(req[field], int) or req[field] < 0
                ):
                    return {"error": f"{field} must be a non-negative integer"}
            # realpath resolves symlinks, so aliased paths cannot silently clobber the payload.
            if os.path.realpath(req["path"]) == os.path.realpath(req["manifest_path"]):
                return {"error": "path and manifest_path must differ"}
            with file_guard.suppress():
                return _snapshot_state(
                    ns,
                    req["path"],
                    req["manifest_path"],
                    req.get("max_bytes", DEFAULT_SNAPSHOT_MAX_BYTES),
                    req.get("max_variable_bytes", DEFAULT_SNAPSHOT_MAX_VARIABLE_BYTES),
                    prune,
                    committed,
                )
        with file_guard.suppress():
            return _restore_state(
                ns,
                req["path"],
                committed,
                req.get("max_bytes", DEFAULT_SNAPSHOT_MAX_BYTES),
                req.get("max_variable_bytes", DEFAULT_SNAPSHOT_MAX_VARIABLE_BYTES),
            )

    assert _loop is not None
    task = _loop.create_task(run())
    outcome: tuple[str, Any, dict[str, Any] | None] | None = None
    try:
        outcome = await _run_guarded(task, rid)
        interrupted = rid in _interrupted
        _finish_request(rid)
    except KeyboardInterrupt:
        interrupted = rid in _interrupted
        _finish_request(rid)
        if outcome is None:
            try:
                outcome = ("ok", task.result(), None)
            except asyncio.CancelledError as exc:
                event = _interrupt_event(rid, exc) if interrupted else _error_event(rid, exc)
                outcome = ("error", None, event)
            except BaseException as exc:  # noqa: BLE001 - every request failure becomes an error event
                outcome = ("error", None, _error_event(rid, exc))
    status, result, error = outcome
    if (
        committed
        and interrupted
        and error is not None
        and error.get("ename") == "KeyboardInterrupt"
    ):
        status, result, error = "ok", committed[0], None
    if status != "ok":
        reason = "interrupted" if error and error.get("ename") == "KeyboardInterrupt" else (
            f"{error.get('ename')}: {error.get('evalue')}" if error else "failed"
        )
        _send({"event": "done", "id": rid, "status": "error", "reason": reason})
        return
    if "error" in result:
        _send({"event": "done", "id": rid, "status": "error", "reason": result["error"]})
        return
    if req["type"] == "snapshot":
        global _last_snapshot_target
        _last_snapshot_target = {
            "path": req["path"],
            "manifest_path": req["manifest_path"],
            "max_bytes": req.get("max_bytes", DEFAULT_SNAPSHOT_MAX_BYTES),
            "max_variable_bytes": req.get("max_variable_bytes", DEFAULT_SNAPSHOT_MAX_VARIABLE_BYTES),
        }
    elif not result.get("failed"):
        from .factory import boot_arm_persisted_runs

        boot_arm_persisted_runs()
    _send({"event": "done", "id": rid, "status": "ok", **result})


def _flush_final_snapshot(ns: dict[str, Any]) -> None:
    target = _last_snapshot_target
    if target is None:
        return
    try:
        with file_guard.suppress():
            _snapshot_state(
                ns,
                target["path"],
                target["manifest_path"],
                target["max_bytes"],
                target["max_variable_bytes"],
                False,
                None,
            )
    except BaseException:  # noqa: BLE001 - never block or crash the shutdown path
        pass


def _list_names(ns: dict[str, Any]) -> list[str]:
    """User-defined top-level names, filtered like the snapshot."""
    # Non-string keys (globals()[1] = 1) are not user-listable names.
    return sorted(
        name for name in ns if isinstance(name, str) and not name.startswith("_") and name not in _ALWAYS_SKIP
    )


async def _handle_list_names(req: dict[str, Any], ns: dict[str, Any]) -> None:
    _send({"event": "done", "id": req["id"], "status": "ok", "names": _list_names(ns)})


async def _handle_mcp_status(req: dict[str, Any], ns: dict[str, Any]) -> None:
    from . import mcp as mcp_mod

    servers = req.get("servers")
    if not isinstance(servers, list) or not all(isinstance(name, str) for name in servers):
        raise ValueError("mcp_status requires a list of server names")
    timeout_ms = req.get("timeout_ms", 10_000)
    if isinstance(timeout_ms, bool) or not isinstance(timeout_ms, (int, float)) or timeout_ms <= 0:
        raise ValueError("mcp_status timeout_ms must be a positive number")
    connections = await mcp_mod.status(servers, float(timeout_ms))
    _send({"event": "done", "id": req["id"], "status": "ok", "connections": connections})


async def _handle_request(
    handler: Callable[[dict[str, Any], dict[str, Any]], Awaitable[None]],
    req: dict[str, Any],
    ns: dict[str, Any],
) -> None:
    try:
        await handler(req, ns)
    except BaseException as exc:  # noqa: BLE001 - any per-request failure becomes error+done
        rid = req["id"]
        with _interrupt_lock:
            if rid in _inflight:
                _consume_pending_interrupt(rid)
            _finish_locked(rid)
        _send(_error_event(rid, exc))
        _send({"event": "done", "id": rid, "status": "error"})


async def _mcp_status_lane(req: dict[str, Any], ns: dict[str, Any]) -> None:
    try:
        await _handle_mcp_status(req, ns)
    except asyncio.CancelledError:
        raise
    except BaseException as exc:  # noqa: BLE001 - one broken lane request fails alone
        rid = req["id"]
        try:
            _send(_error_event(rid, exc))
            _send({"event": "done", "id": rid, "status": "error"})
        except BaseException:
            pass


def _spawn_mcp_status_lane(req: dict[str, Any], ns: dict[str, Any]) -> None:
    task = asyncio.get_running_loop().create_task(_mcp_status_lane(req, ns))
    _mcp_status_tasks.add(task)
    task.add_done_callback(_mcp_status_tasks.discard)


async def _serve(queue: asyncio.Queue[dict[str, Any]], ns: dict[str, Any]) -> None:
    while True:
        req = await queue.get()
        signal.signal(signal.SIGINT, _sigint_handler)
        rtype = req.get("type")
        if rtype == "shutdown":
            rid = req.get("id")
            cells = set(_cell_tasks)
            if req.get("eof"):
                _flush_final_snapshot(ns)
            if _mcp_status_tasks:
                for task in list(_mcp_status_tasks):
                    task.cancel()
                await asyncio.wait(set(_mcp_status_tasks), timeout=1.0)
                _mcp_status_tasks.clear()
            if cells:
                await asyncio.wait(cells, timeout=0.5)
                if _cell_tasks:
                    for task in list(_cell_tasks):
                        task.cancel()
                    await asyncio.wait(set(_cell_tasks), timeout=0.5)
                if req.get("eof"):
                    _flush_final_snapshot(ns)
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
                _send({"event": "done", "id": rid, "status": "ok"})
            return
        if rtype == "execute":
            task = asyncio.get_running_loop().create_task(_handle_request(_handle_execute, req, ns))
            _cell_tasks.add(task)
            task.add_done_callback(_cell_tasks.discard)
        elif rtype in ("snapshot", "restore"):
            await _handle_request(_handle_state, req, ns)
        elif rtype == "list_names":
            await _handle_request(_handle_list_names, req, ns)
        elif rtype == "mcp_status":
            _spawn_mcp_status_lane(req, ns)


def _handle_bash_activity(req: dict[str, Any]) -> None:
    from .bash import activity_request

    rid = req["id"]
    try:
        response = activity_request(req["action"], req.get("activityId"), req.get("lines", 50))
        frame = {"event": "done", "id": rid, "status": "ok", **response}
        _cap_bash_activity_frame(frame)
        _send(frame)
    except (KeyError, ValueError) as exc:
        _send({"event": "done", "id": rid, "status": "error", "reason": str(exc)})


def _cap_bash_activity_frame(frame: dict[str, Any]) -> None:
    from .bash import _cap_activity_rows, _cap_tail_text

    tail = frame.get("tail")
    if isinstance(tail, str):
        frame["tail"] = _cap_tail_text(frame, tail, min_keep=0)
        return
    rows = frame.get("activities")
    if isinstance(rows, list):
        _cap_activity_rows(frame, rows)



_REQUIRED_FIELDS = {
    "execute": ("id", "code"),
    "snapshot": ("id", "path", "manifest_path"),
    "restore": ("id", "path"),
    "list_names": ("id",),
    "mcp_status": ("id",),
    "bash_activity": ("id", "action"),
    "factory_activity": ("id", "action"),
    "shutdown": (),
}


def _protocol_error(message: str) -> None:
    _send({"event": "error", "id": None, "ename": "ProtocolError", "evalue": message, "traceback": []})


def _handle_request_line(raw: bytes, queue: asyncio.Queue[dict[str, Any]]) -> None:
    assert _loop is not None
    req = json.loads(raw)
    if not isinstance(req, dict):
        raise ValueError("request is not a JSON object")
    rtype = req.get("type")
    if rtype == "interrupt":
        if "id" in req and not isinstance(req["id"], str):
            _protocol_error("interrupt request id must be a string")
            return
        _request_interrupt(req.get("id"))
        return
    if rtype == "host_reply":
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
            _protocol_error("bash activity ids must stay under 256 characters")
            return
        _handle_bash_activity(req)
        return
    if rtype == "factory_activity":
        from .factory import ACTIVITY_ACTIONS, ACTIVITY_TIMEOUT_MS_CAP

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
        _loop.call_soon_threadsafe(schedule_activity, req)
        return
    if rtype in ("execute", "snapshot", "restore"):
        with _interrupt_lock:
            duplicate = req["id"] in _inflight
            if not duplicate:
                _inflight.add(req["id"])
        if duplicate:
            _protocol_error(f"duplicate in-flight request id: {req['id']!r}")
            return
    if rtype == "execute" and _beside_sync_cell():
        threading.Thread(target=_admit_beside_sync_cell, args=(req, queue), daemon=True).start()
        return
    if rtype == "shutdown":
        _fail_pending_sync_host_requests()
        _loop.call_soon_threadsafe(_fail_pending_host_requests)
    _loop.call_soon_threadsafe(queue.put_nowait, req)


def _read_requests(stdin_fd: int, queue: asyncio.Queue[dict[str, Any]]) -> None:
    assert _loop is not None
    with os.fdopen(stdin_fd, "rb") as stream:
        for raw in stream:
            raw = raw.strip()
            if not raw:
                continue
            try:
                _handle_request_line(raw, queue)
            except BaseException as err:  # noqa: BLE001
                _protocol_error(f"{type(err).__name__}: {_safe_str(err)}")
    _fail_pending_sync_host_requests()
    _loop.call_soon_threadsafe(_fail_pending_host_requests)
    _loop.call_soon_threadsafe(queue.put_nowait, {"type": "shutdown", "eof": True})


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
        pass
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
        return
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
        return
    try:
        k32.WaitForSingleObject(handle, INFINITE)
    finally:
        k32.CloseHandle(handle)


def _owner_watchdog(owner: int, initial_ppid: int) -> None:
    if os.name == "nt":
        _wait_owner_windows(owner)
    else:
        _wait_owner_posix(owner, initial_ppid)
    try:
        _kill_live_handles()
    except BaseException:  # noqa: BLE001
        pass
    os._exit(1)


def _start_owner_watchdog() -> None:
    threading.Thread(
        target=_owner_watchdog, args=(_resolve_owner_pid(), os.getppid()), daemon=True
    ).start()


_pump_out: _Pump
_pump_err: _Pump


def _setup_fds() -> int:
    global _protocol_fd, _pump_out, _pump_err, _host_stderr_fd
    _protocol_fd = os.dup(1)
    os.set_inheritable(_protocol_fd, False)
    _host_stderr_fd = os.dup(2)
    os.set_inheritable(_host_stderr_fd, False)
    out_r, out_w = os.pipe()
    err_r, err_w = os.pipe()
    os.dup2(out_w, 1)
    os.dup2(err_w, 2)
    os.close(out_w)
    os.close(err_w)
    sys.stdout = _TaggedWriter("stdout", fallback_fd=os.dup(1))
    sys.stderr = _TaggedWriter("stderr", fallback_fd=os.dup(2))
    stdin_fd = os.dup(0)
    devnull = os.open(os.devnull, os.O_RDONLY)
    os.dup2(devnull, 0)
    os.close(devnull)
    sys.stdin = open(os.devnull, "r")
    _pump_out = _Pump(out_r, 1, "stdout")
    _pump_err = _Pump(err_r, 2, "stderr")
    return stdin_fd


def main() -> None:
    global _loop, _serve_task
    stdin_fd = _setup_fds()
    _start_owner_watchdog()

    # Alias the executing module so an in-cell `from rlm.repl import emit`
    # binds the live module, not a second copy.
    sys.modules.setdefault("rlm.repl", sys.modules[__name__])
    # A real __main__ module makes dill pickle user functions/classes by value.
    user_module = types.ModuleType("__main__")
    user_module.__dict__["__builtins__"] = __builtins__
    sys.modules["__main__"] = user_module

    _loop = asyncio.new_event_loop()
    asyncio.set_event_loop(_loop)
    queue: asyncio.Queue[dict[str, Any]] = asyncio.Queue()
    # The kernel owns its signal mask. A host that blocks SIGINT on the
    # spawning thread (tokio-style signal handling) leaks that mask through
    # fork+exec — an inherited-blocked SIGINT silences the whole interrupt
    # machinery: a user interrupt raises a signal that never delivers, and a
    # stuck cell wedges the session until the agent clock. Unblock before
    # arming the handler.
    if hasattr(signal, "pthread_sigmask"):
        signal.pthread_sigmask(signal.SIG_UNBLOCK, {signal.SIGINT})
    signal.signal(signal.SIGINT, _sigint_handler)
    file_guard.install()
    threading.Thread(target=_read_requests, args=(stdin_fd, queue), daemon=True).start()

    _send({"event": "ready", "protocol": PROTOCOL_VERSION, "python": platform.python_version()})

    _serve_task = _loop.create_task(_serve(queue, user_module.__dict__))
    # On the loop, so re-attached shells can deliver their completion notices.
    _loop.call_soon(_rehydrate_persistent_shells)
    # A KeyboardInterrupt escaping a cell or background task stops
    # run_until_complete; the interrupt is already recorded, so resume serving.
    while not _serve_task.done():
        try:
            _loop.run_until_complete(_serve_task)
        except KeyboardInterrupt:
            continue
    _loop.close()


if __name__ == "__main__":
    main()
