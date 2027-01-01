from __future__ import annotations

import _thread
import ast
import asyncio
import inspect
import linecache
import os
import sys
import threading
import time
import traceback
import types
from typing import Any

from .. import file_guard
from . import protocol, state

# The host truncates results at a smaller per-execution maxChars, so this only
# bounds a pathological repr or exception text in transit.
_RESULT_TEXT_CAP = 1_048_576
_RESULT_TRUNCATION_MARKER = f"\n[... result truncated at {_RESULT_TEXT_CAP} characters ...]"

# How long a new cell waits for a running cell's synchronous code to reach
# an await point before the kernel refuses it.
_SYNC_CELL_ADMISSION_WAIT_S = 5.0
_KERNEL_BUSY_SYNC_CELL = (
    "cell '{holder}' is running blocking code and holds the kernel, so this cell did not run. "
    'Retry with `stop_cell: "{holder}"` to stop it and run this cell.'
)
_KERNEL_BUSY_UNKNOWN_CELL = (
    "a backgrounded cell is running blocking code and holds the kernel, so this cell did not run. "
    "Retry with `stop_cell` set to the cell id from its auto-background notice to stop it and run this cell."
)

def _loop_cell_files() -> list[str]:
    """The `<cell-N>` code files on the loop thread's stack, innermost first.

    A cell waiting at an await point has no frame on the main thread's
    stack; a cell running synchronous code (or blocked in a sync call) does.
    Read from the reader thread, so the answer is a snapshot.
    """
    files: list[str] = []
    frame = sys._current_frames().get(threading.main_thread().ident)  # noqa: SLF001
    while frame is not None:
        if frame.f_code.co_filename.startswith("<cell-"):
            files.append(frame.f_code.co_filename)
        frame = frame.f_back
    return files


def _beside_sync_cell() -> bool:
    """Whether a cell is running and the loop thread is inside cell code."""
    with state._interrupt_lock:
        if not state._active:
            return False
    return bool(_loop_cell_files())


def _kernel_busy_message() -> str:
    """The refusal naming the cell whose code holds the loop thread.

    The outermost running cell's frame names it: inner frames can belong to
    functions defined by earlier cells, finished or still running.
    """
    files = _loop_cell_files()
    with state._interrupt_lock:
        holders = [state._cell_files[name] for name in files if name in state._cell_files]
    if not holders:
        return _KERNEL_BUSY_UNKNOWN_CELL
    return _KERNEL_BUSY_SYNC_CELL.format(holder=holders[-1])


def _admit_beside_sync_cell(req: dict[str, Any], queue: asyncio.Queue[dict[str, Any]]) -> None:
    """The one guard on concurrent cells, on its own thread.

    The loop thread is inside a running cell's synchronous code, so a new
    cell cannot start until that code reaches an await point. Wait a bounded
    time for it, then refuse instead of queueing behind code that may never
    yield. An interrupt for the waiting cell ends the wait at once.
    """
    assert state._loop is not None
    rid = req["id"]
    deadline = time.monotonic() + _SYNC_CELL_ADMISSION_WAIT_S
    while _beside_sync_cell():
        with state._interrupt_lock:
            interrupted = rid in state._pending_interrupts["ids"]
        if interrupted or time.monotonic() >= deadline:
            _finish_request(rid)
            if interrupted:
                protocol._send({"event": "error", "id": rid, "ename": "KeyboardInterrupt", "evalue": "", "traceback": ["KeyboardInterrupt\n"]})
            else:
                protocol._send({"event": "error", "id": rid, "ename": "KernelBusy", "evalue": _kernel_busy_message(), "traceback": []})
            protocol._send({"event": "done", "id": rid, "status": "error"})
            return
        time.sleep(0.02)
    state._loop.call_soon_threadsafe(queue.put_nowait, req)

def _consume_task_exception(task: asyncio.Task[Any]) -> None:
    """Retrieve a killed task's exception so no never-retrieved noise is logged."""
    if not task.cancelled():
        task.exception()


def _sigint_handler(signum: int, frame: types.FrameType | None) -> None:
    # Handler runs in the main (loop) thread: current_task is whose step the signal interrupted.
    running = asyncio.current_task(state._loop) if state._loop is not None else None
    raise_now = False
    # No lock (the main thread may hold it): the lookup by target id drops a
    # SIGINT delayed past its request's finish, so it cannot hit a later cell.
    for target in tuple(state._sigint_targets):
        task = state._active.get(target)
        if task is None or task.done():
            if task is not None:
                # Handoff: the task is done but _run_guarded's finally has not run
                # yet, so the main thread may be inside loop internals where raising
                # would kill the serve loop. Record it; the finishing phase consumes it.
                state._handoff_interrupted.add(target)
            elif target == state._finishing_rid:
                # Post-run repr/drain is synchronous main-thread work: raise into it.
                raise_now = True
            continue
        state._interrupted.add(target)
        if running is task:
            # The active request's own step (sync bytecode or an EINTR-woken syscall): raise into it.
            raise_now = True
            continue
        # Loop idle in select() or another task mid-step: cancel the active task (same thread, safe).
        task.cancel()
        if (
            running is not None
            and running is not state._serve_task
            and running not in state._cell_tasks
            and running not in state._active.values()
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
    with state._interrupt_lock:
        rid = next(reversed(state._active), None) if target is None else target
        task = state._active.get(rid) if rid is not None else None
        if task is not None:
            # Active, or in the done-task handoff before _run_guarded's finally:
            # either way the rid still owns the interrupt (parking here would
            # leak it onto the next request); the handler decides delivery.
            state._sigint_targets.add(rid)
        elif state._finishing_rid is not None and (target is None or target == state._finishing_rid):
            state._sigint_targets.add(state._finishing_rid)
        elif target is not None:
            if target in state._inflight:
                state._pending_interrupts["ids"].add(target)
            return
        elif state._inflight:
            state._pending_interrupts["any"] = True
            return
        else:
            return
    # SIGINT must land on the main thread, where cells execute. POSIX sends it
    # via signal.pthread_kill; Windows lacks pthread_kill, so _thread.interrupt_main
    # trips the same main-thread _sigint_handler (breaking pure-Python sync cells
    # and the finishing repr/drain while preserving _sigint_targets revalidation
    # and snapshot/restore SIGINT parking). It only sets the pending flag, so a
    # blocking call such as time.sleep breaks only once it returns.
    if hasattr(state.signal, "pthread_kill"):
        state.signal.pthread_kill(threading.main_thread().ident, state.signal.SIGINT)
    else:
        _thread.interrupt_main()
    if state._loop is not None:
        # Wake the selector so a cancel scheduled by the handler runs promptly.
        state._loop.call_soon_threadsafe(lambda: None)


def _consume_pending_interrupt(rid: str) -> bool:
    """Check-and-clear any interrupt parked for this request."""
    pending = state._pending_interrupts["any"] or rid in state._pending_interrupts["ids"]
    state._pending_interrupts["any"] = False
    state._pending_interrupts["ids"].discard(rid)
    return pending


def _consume_handoff_interrupt(rid: str) -> bool:
    """Check-and-clear an interrupt that landed in the done-task handoff."""
    with state._interrupt_lock:
        pending = rid in state._handoff_interrupted
        state._handoff_interrupted.discard(rid)
        return pending


def _finish_locked(rid: str) -> None:
    """Drop a finished request; a parked untargeted interrupt survives while others are inflight."""
    if state._finishing_rid == rid:
        state._finishing_rid = None
    # An unconsumed handoff interrupt dies with its request (state requests
    # have no cancellable post-run work); it must never hit the next request.
    state._handoff_interrupted.discard(rid)
    state._interrupted.discard(rid)
    # The target dies with its request: a later request reusing this id must
    # not match a stale target when a delayed/external SIGINT arrives.
    state._sigint_targets.discard(rid)
    state._inflight.discard(rid)
    state._pending_interrupts["ids"].discard(rid)
    if not state._inflight:
        state._pending_interrupts["any"] = False


def _finish_request(rid: str) -> None:
    with state._interrupt_lock:
        _finish_locked(rid)


_RUNTIME_FILES = frozenset(
    os.path.join(os.path.dirname(__file__), filename)
    for filename in (
        "__init__.py",
        "__main__.py",
        "state.py",
        "protocol.py",
        "execute.py",
        "snapshot.py",
        "host.py",
        "loop.py",
    )
)


def _cell_stack(stack: traceback.StackSummary) -> traceback.StackSummary | None:
    """Frames from the first cell frame on, minus runtime-internal frames.

    Returns None when no cell frame exists (e.g. a compile-time SyntaxError).
    """
    start = next((i for i, f in enumerate(stack) if f.filename.startswith("<cell-")), None)
    if start is None:
        return None
    return traceback.StackSummary.from_list([f for f in stack[start:] if f.filename not in _RUNTIME_FILES])


def _filter_runtime_exception(te: traceback.TracebackException, seen: set[int]) -> None:
    pending = [te]
    while pending:
        current = pending.pop()
        if id(current) in seen:
            continue
        seen.add(id(current))
        if current.stack is not None:
            current.stack = traceback.StackSummary.from_list(
                [frame for frame in current.stack if frame.filename not in _RUNTIME_FILES]
            )
        pending.extend(reversed(current.exceptions or ()))
        if current.__context__ is not None:
            pending.append(current.__context__)
        if current.__cause__ is not None:
            pending.append(current.__cause__)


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
    """Bound the aggregate, not just each entry: an exception chain can carry
    thousands of entries, and per-entry caps alone would still let one error
    event exceed the host's protocol line limit. Keep the newest entries — the
    outermost exception carries the actionable failure — and lead with a
    truncation marker."""
    total = sum(len(line) for line in lines)
    if total <= _RESULT_TEXT_CAP:
        return lines
    kept: list[str] = []
    remaining = _RESULT_TEXT_CAP
    for line in reversed(lines):
        if len(line) > remaining:
            if not kept:
                # Never drop the newest entry: it names the raised exception.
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
    # No cell frame (e.g. SyntaxError): exception-only keeps filename, source, and caret.
    te = traceback.TracebackException.from_exception(exc)
    _filter_runtime_exception(te, set())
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
    """Report a cancelled await-suspended cell as a KeyboardInterrupt."""
    stack = _cell_stack(traceback.extract_tb(exc.__traceback__))
    lines = []
    if stack:
        lines = ["Traceback (most recent call last):\n"]
        lines.extend(stack.format())
    lines.append("KeyboardInterrupt\n")
    return {"event": "error", "id": cell_id, "ename": "KeyboardInterrupt", "evalue": "", "traceback": lines}


def _compile_cell(code: str, filename: str) -> tuple[list[types.CodeType], bool]:
    """Compile a cell; a trailing expression compiles separately in eval mode."""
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
    """Await a request task; returns (status, value, error event or None)."""
    with state._interrupt_lock:
        state._interrupted.discard(rid)
        state._active[rid] = task
        if _consume_pending_interrupt(rid):
            # Interrupt parked before activation: cancel before the first step.
            state._interrupted.add(rid)
            task.cancel()
    try:
        value = await task
        return "ok", value, None
    except asyncio.CancelledError as exc:
        if rid in state._interrupted:
            return "error", None, _interrupt_event(rid, exc)
        return "error", None, _error_event(rid, exc)
    except BaseException as exc:  # noqa: BLE001 - every cell failure becomes an error event
        return "error", None, _error_event(rid, exc)
    finally:
        with state._interrupt_lock:
            # The rid stays inflight and interrupt-targetable through the
            # post-run repr/drain; the handler closes the window via _finish_request.
            # Set before clearing _active: the lock-free handler must always see
            # the rid in one of the two slots, never a torn in-between state.
            state._finishing_rid = rid
            state._active.pop(rid, None)


async def _handle_execute(req: dict[str, Any], ns: dict[str, Any]) -> None:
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
        from ..factory import boot_arm_persisted_runs

        boot_arm_persisted_runs()
    cell_id = req["id"]
    state._cell_counter += 1
    filename = f"<cell-{state._cell_counter}>"
    with state._interrupt_lock:
        state._cell_files[filename] = cell_id
    execution = state._CellExecution()
    cell_token = state._current_cell.set(cell_id)
    execution_token = state._current_cell_execution.set(execution)
    suppress_token = file_guard.enter_suppress() if runtime_bootstrap else None
    try:
        codes, has_trailing = _compile_cell(req["code"], filename)
        assert state._loop is not None
        task = state._loop.create_task(_run_codes(codes, ns))
        execution.owner = task
        status, value, error = await _run_guarded(task, cell_id)
        result_text: str | None = None
        try:
            if _consume_handoff_interrupt(cell_id) and status == "ok":
                # SIGINT landed between the task's completion and the finishing
                # phase: it targeted this request, so cancel its remaining work.
                status, error = "error", _error_event(cell_id, KeyboardInterrupt())
            if status == "ok" and has_trailing and value is not None:
                try:
                    ns["_"] = value
                    result_text = repr(value)
                except BaseException as exc:  # noqa: BLE001 - a broken __repr__ is a cell error
                    status, error = "error", _error_event(cell_id, exc)
            if result_text is not None:
                result_text = _cap_text(result_text)
            protocol._drain_output()
        finally:
            # Close the interrupt window before the protocol sends so a
            # handler-raised KeyboardInterrupt can never tear a frame mid-_send.
            _finish_request(cell_id)
        if result_text is not None:
            protocol._send({"event": "result", "id": cell_id, "text": result_text})
        if error is not None:
            protocol._send(error)
        protocol._send({"event": "done", "id": cell_id, "status": status})
    finally:
        if suppress_token is not None:
            file_guard.exit_suppress(suppress_token)
        execution.owner = None
        execution.finished.set()
        with state._interrupt_lock:
            del state._cell_files[filename]
        state._current_cell_execution.reset(execution_token)
        state._current_cell.reset(cell_token)
