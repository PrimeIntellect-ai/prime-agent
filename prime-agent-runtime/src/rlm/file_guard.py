"""Read-before-edit and external-change guard for the Python REPL kernel.

Installs a lightweight ``sys.addaudithook`` observer on ``open`` events so that
``edit.run`` can refuse to modify an existing file that has never been read in
the current REPL session or whose ``(st_mtime_ns, st_size)`` changed on disk
since the last recorded read or edit.
"""

from __future__ import annotations

import contextlib
import contextvars
import os
import stat
import sys
import sysconfig
import threading
from collections.abc import Iterator
from typing import Any

_O_ACCMODE = getattr(os, "O_ACCMODE", os.O_RDONLY | os.O_WRONLY | os.O_RDWR)
_O_TRUNC = getattr(os, "O_TRUNC", 0)
_IGNORED_POSIX_PREFIXES = ("/dev/", "/proc/", "/sys/")
_IGNORED_SEGMENTS = (
    f"{os.sep}site-packages{os.sep}",
    f"{os.sep}dist-packages{os.sep}",
    f"{os.sep}__pycache__{os.sep}",
)

_lock = threading.Lock()
_hook_registered = False
_enabled = False
_read_snapshots: dict[str, tuple[int, int]] = {}
_suppress_depth: contextvars.ContextVar[int] = contextvars.ContextVar(
    "_rlm_file_guard_suppress_depth",
    default=0,
)
_ignored_prefixes: tuple[str, ...] | None = None


def _canonical_key(path: str | os.PathLike[str]) -> str:
    return os.path.normcase(os.path.realpath(path))


def _get_ignored_prefixes() -> tuple[str, ...]:
    global _ignored_prefixes
    if _ignored_prefixes is not None:
        return _ignored_prefixes
    prefixes: set[str] = set()
    candidates: list[str] = []
    try:
        paths = sysconfig.get_paths()
        for key in ("stdlib", "platstdlib", "purelib", "platlib"):
            val = paths.get(key)
            if val:
                candidates.append(val)
    except Exception:
        pass
    os_file = getattr(os, "__file__", None)
    if os_file:
        candidates.append(os.path.dirname(os_file))
    for candidate in candidates:
        for variant in (candidate, os.path.realpath(candidate)):
            norm = os.path.normcase(variant).rstrip(os.sep)
            if norm:
                prefixes.add(norm + os.sep)
    _ignored_prefixes = tuple(sorted(prefixes))
    return _ignored_prefixes


def _is_read_open(mode: Any, flags: Any) -> bool:
    if isinstance(mode, str):
        return "r" in mode
    if mode is None and isinstance(flags, int):
        if flags & _O_TRUNC:
            return False
        access = flags & _O_ACCMODE
        return access in (os.O_RDONLY, os.O_RDWR)
    return False


def _is_fast_ignored(path_str: str) -> bool:
    lower = path_str.lower()
    if lower.endswith((".pyc", ".pyo")):
        return True
    if os.name == "posix" and path_str.startswith(_IGNORED_POSIX_PREFIXES):
        return True
    return False


def _is_ignored_canonical(canonical: str) -> bool:
    if canonical.lower().endswith((".pyc", ".pyo")):
        return True
    if os.name == "posix" and canonical.startswith(_IGNORED_POSIX_PREFIXES):
        return True
    for seg in _IGNORED_SEGMENTS:
        if seg in canonical:
            return True
    return canonical.startswith(_get_ignored_prefixes())


def _stat_snapshot(canonical: str) -> tuple[int, int] | None:
    try:
        st = os.stat(canonical)
    except OSError:
        return None
    if not stat.S_ISREG(st.st_mode):
        return None
    return (st.st_mtime_ns, st.st_size)


def _audit_hook(event: str, args: tuple[Any, ...]) -> None:
    if event != "open" or not _enabled or _suppress_depth.get() > 0:
        return
    if len(args) < 3:
        return
    path, mode, flags = args[0], args[1], args[2]
    if isinstance(path, int) or not _is_read_open(mode, flags):
        return
    try:
        path_str = os.fsdecode(path)
    except (TypeError, ValueError):
        return
    if not path_str or _is_fast_ignored(path_str):
        return
    try:
        canonical = _canonical_key(path_str)
    except (OSError, ValueError):
        return
    if _is_ignored_canonical(canonical):
        return
    snapshot = _stat_snapshot(canonical)
    if snapshot is None:
        return
    with _lock:
        _read_snapshots[canonical] = snapshot


def install() -> None:
    """Enable the read-before-edit tracker and register the audit hook once."""
    global _hook_registered, _enabled
    _get_ignored_prefixes()
    with _lock:
        if not _hook_registered:
            sys.addaudithook(_audit_hook)
            _hook_registered = True
        _enabled = True


def disable(*, clear: bool = True) -> None:
    """Disable tracking (primarily for test isolation)."""
    global _enabled
    with _lock:
        _enabled = False
        if clear:
            _read_snapshots.clear()


def reset() -> None:
    """Clear all recorded read snapshots while keeping the guard state."""
    with _lock:
        _read_snapshots.clear()


def enter_suppress() -> contextvars.Token[int]:
    """Increment the per-context suppression depth (for bootstrap/snapshot I/O)."""
    return _suppress_depth.set(_suppress_depth.get() + 1)


def exit_suppress(token: contextvars.Token[int]) -> None:
    """Restore the per-context suppression depth."""
    _suppress_depth.reset(token)


@contextlib.contextmanager
def suppress() -> Iterator[None]:
    """Suppress read tracking for internal kernel I/O within this context."""
    token = enter_suppress()
    try:
        yield
    finally:
        exit_suppress(token)


def check_before_edit(
    path: str | os.PathLike[str],
    *,
    display_path: str | None = None,
) -> None:
    """Verify ``path`` was read in this REPL session and is unchanged on disk.

    No-op when the guard is not active (e.g., standalone CLI invocations of
    ``edit`` outside the REPL kernel).
    """
    if not _enabled:
        return
    label = display_path if display_path is not None else os.fspath(path)
    canonical = _canonical_key(path)
    if _is_ignored_canonical(canonical):
        return
    current = _stat_snapshot(canonical)
    if current is None:
        return
    with _lock:
        recorded = _read_snapshots.get(canonical)
    if recorded is None:
        raise RuntimeError(
            f"Read {label} before editing it so you edit current contents. Only reads in"
            " this Python kernel count (e.g. Path(p).read_text()); shell reads such as"
            " bash('cat ...') do not."
        )
    if current != recorded:
        raise RuntimeError(
            f"{label} changed on disk since it was last read; re-read it in the Python"
            " kernel before editing. Writes outside edit, including this kernel's own,"
            " count as changes."
        )


def record_written(path: str | os.PathLike[str]) -> None:
    """Refresh the recorded ``(mtime_ns, size)`` snapshot after ``edit.run``."""
    if not _enabled:
        return
    canonical = _canonical_key(path)
    if _is_ignored_canonical(canonical):
        return
    current = _stat_snapshot(canonical)
    if current is None:
        return
    with _lock:
        _read_snapshots[canonical] = current
