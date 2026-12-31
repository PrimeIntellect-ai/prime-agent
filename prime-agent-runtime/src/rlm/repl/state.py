from __future__ import annotations

import asyncio
import contextvars
import signal
import threading
from typing import Any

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
# Running cell body tasks by request id. A backgrounded cell keeps its entry
# while a newer cell runs beside it; both share the loop at await points.
_active: dict[str, asyncio.Task[Any]] = {}
_interrupted: set[str] = set()
_cell_counter = 0
_pending_host: dict[str, "asyncio.Future[dict[str, Any]]"] = {}
# Synchronous host requests by id: [reply-ready event, reply]. The reader
# thread fills them directly, so a blocked loop thread is no obstacle.
_pending_host_sync: dict[str, list[Any]] = {}
_host_sync_closed = False
# Set on the loop thread once stdin hits EOF or a shutdown request arrives; no
# host reply can arrive after that, so waiting (and future) host_request calls fail.
_host_closed = False

# In-flight dedicated-lane MCP status requests (the eager settle and the
# connections view ride this lane): the serve loop hands them off instead of
# awaiting them inline, so a hanging server bounds its own request while the
# execution queue stays free for the user's cells. Shutdown cancels the set
# before closing the MCP registry.
_mcp_status_tasks: "set[asyncio.Task[None]]" = set()

# Interrupt bookkeeping shared between the reader thread and the loop thread.
_interrupt_lock = threading.Lock()
_inflight: set[str] = set()
_pending_interrupts: dict[str, Any] = {"ids": set(), "any": False}
# Requests whose interrupt the SIGINT handler delivers. A set, not one slot:
# the host stops every running cell at once, and SIGINTs sent before the
# handler runs coalesce into one handler call.
_sigint_targets: set[str] = set()
_finishing_rid: str | None = None
_handoff_interrupted: set[str] = set()
# Execute handlers run as tasks so a new cell can start while a backgrounded
# one waits at an await point; shutdown cancels the set.
_cell_tasks: "set[asyncio.Task[None]]" = set()
# The request behind each running cell's `<cell-N>` code file: names the cell
# that holds the kernel in a KernelBusy refusal.
_cell_files: dict[str, str] = {}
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
_pump_out: _Pump
_pump_err: _Pump
