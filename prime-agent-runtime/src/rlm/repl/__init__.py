from __future__ import annotations

from importlib.machinery import PathFinder as _PathFinder
import sys as _sys
import types as _types

from . import execute, host, loop, protocol, snapshot, state

_main_spec = _PathFinder.find_spec(f"{__name__}.__main__", __path__)
if _main_spec is None or _main_spec.loader is None:
    raise ImportError(f"{__name__} package has no executable __main__ module")
del _main_spec
del _PathFinder

_OWNERS = {
    '_thread': execute,
    'ast': execute,
    'asyncio': state,
    'codecs': protocol,
    'contextvars': state,
    'ctypes': loop,
    'functools': loop,
    'inspect': execute,
    'io': protocol,
    'json': protocol,
    'linecache': execute,
    'os': protocol,
    'pickle': snapshot,
    'platform': loop,
    'select': loop,
    'signal': state,
    'sys': loop,
    'tempfile': snapshot,
    'threading': state,
    'time': execute,
    'traceback': execute,
    'types': execute,
    'uuid': protocol,
    'Awaitable': loop,
    'Callable': loop,
    'Any': execute,
    'file_guard': snapshot,
    'schedule_activity': host,
    '_kill_live_handles': loop,
    '_rehydrate_persistent_shells': loop,
    'PROTOCOL_VERSION': protocol,
    'DEFAULT_SNAPSHOT_MAX_BYTES': snapshot,
    'DEFAULT_SNAPSHOT_MAX_VARIABLE_BYTES': snapshot,
    '_SNAPSHOT_MAGIC': snapshot,
    '_STREAM_FRAME_TEXT_CAP': protocol,
    '_RESULT_TEXT_CAP': execute,
    '_RESULT_TRUNCATION_MARKER': execute,
    '_PAYLOAD_CAP': protocol,
    '_ALWAYS_SKIP': snapshot,
    '_RESTORE_SKIP': snapshot,
    '_last_snapshot_target': state,
    '_protocol_fd': state,
    '_host_stderr_fd': state,
    '_write_lock': state,
    '_loop': state,
    '_serve_task': state,
    '_CellExecution': state,
    '_current_cell': state,
    '_current_cell_execution': state,
    '_active': state,
    '_interrupted': state,
    '_cell_counter': state,
    '_pending_host': state,
    '_pending_host_sync': state,
    '_host_sync_closed': state,
    '_host_closed': state,
    '_mcp_status_tasks': state,
    '_interrupt_lock': state,
    '_inflight': state,
    '_pending_interrupts': state,
    '_sigint_targets': state,
    '_finishing_rid': state,
    '_handoff_interrupted': state,
    '_cell_tasks': state,
    '_cell_files': state,
    '_SYNC_CELL_ADMISSION_WAIT_S': execute,
    '_KERNEL_BUSY_SYNC_CELL': execute,
    '_KERNEL_BUSY_UNKNOWN_CELL': execute,
    '_send': protocol,
    '_check_payload': protocol,
    'emit': protocol,
    'is_active': state,
    'current_cell_id': state,
    'current_cell_completion_context': state,
    'active_cell_task': state,
    '_loop_cell_files': execute,
    '_beside_sync_cell': execute,
    '_kernel_busy_message': execute,
    '_admit_beside_sync_cell': execute,
    'host_request': host,
    'host_request_sync': host,
    '_fail_pending_sync_host_requests': host,
    '_fail_pending_host_requests': host,
    'teardown_started': host,
    '_resolve_host_reply': host,
    '_Pump': protocol,
    '_TaggedBuffer': protocol,
    '_TaggedWriter': protocol,
    '_consume_task_exception': execute,
    '_sigint_handler': execute,
    '_request_interrupt': execute,
    '_consume_pending_interrupt': execute,
    '_consume_handoff_interrupt': execute,
    '_finish_locked': execute,
    '_finish_request': execute,
    '_cell_stack': execute,
    '_safe_str': execute,
    '_cap_text': execute,
    '_cap_traceback_lines': execute,
    '_error_event': execute,
    '_interrupt_event': execute,
    '_compile_cell': execute,
    '_run_codes': execute,
    '_run_guarded': execute,
    '_handle_execute': execute,
    '_drain_output': protocol,
    '_SnapshotSizeLimitExceeded': snapshot,
    '_CappedWriter': snapshot,
    '_read_snapshot_records': snapshot,
    '_snapshot_state': snapshot,
    '_revive_with_live_globals': snapshot,
    '_RestoredFileStub': snapshot,
    '_snapshot_unpickler': snapshot,
    '_restore_state': snapshot,
    '_handle_state': snapshot,
    '_flush_final_snapshot': snapshot,
    '_list_names': snapshot,
    '_handle_list_names': snapshot,
    '_handle_mcp_status': loop,
    '_handle_request': loop,
    '_mcp_status_lane': loop,
    '_spawn_mcp_status_lane': loop,
    '_serve': loop,
    '_handle_bash_activity': host,
    '_cap_bash_activity_frame': host,
    '_REQUIRED_FIELDS': host,
    '_protocol_error': host,
    '_handle_request_line': host,
    '_read_requests': host,
    '_resolve_owner_pid': loop,
    '_owner_alive_posix': loop,
    '_wait_owner_posix': loop,
    '_wait_owner_windows': loop,
    '_owner_watchdog': loop,
    '_start_owner_watchdog': loop,
    '_pump_out': state,
    '_pump_err': state,
    '_setup_fds': protocol,
    'main': loop,
}



class _ReplModule(_types.ModuleType):
    def __getattr__(self, name: str):
        owner = _OWNERS.get(name)
        if owner is None:
            raise AttributeError(f"module {self.__name__!r} has no attribute {name!r}")
        return getattr(owner, name)

    def __setattr__(self, name: str, value):
        owner = _OWNERS.get(name)
        if owner is None:
            _types.ModuleType.__setattr__(self, name, value)
        else:
            setattr(owner, name, value)

    def __delattr__(self, name: str):
        owner = _OWNERS.get(name)
        if owner is None:
            _types.ModuleType.__delattr__(self, name)
        else:
            delattr(owner, name)

    def __dir__(self):
        return sorted(set(_types.ModuleType.__dir__(self)) | set(_OWNERS))


__all__ = tuple(name for name in _OWNERS if not name.startswith("_"))
_sys.modules[__name__].__class__ = _ReplModule
