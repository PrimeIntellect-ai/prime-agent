"""Read-before-edit and external-change guard for the Python REPL kernel.

Installs a lightweight ``sys.addaudithook`` observer on ``open`` events so that
``edit.run`` can refuse to modify an existing file that has never been read in
the current REPL session or whose ``(st_mtime_ns, st_size)`` changed on disk
since the last recorded read or edit.
"""

from __future__ import annotations

import contextlib
import contextvars
import json
import os
import stat
import sys
import sysconfig
import threading
from collections.abc import Iterator
from typing import Any

_O_ACCMODE = getattr(os, "O_ACCMODE", os.O_RDONLY | os.O_WRONLY | os.O_RDWR)
_O_TRUNC = getattr(os, "O_TRUNC", 0)
_O_CREAT = getattr(os, "O_CREAT", 0)
_O_APPEND = getattr(os, "O_APPEND", 0)
_WRITE_FLAGS = _O_TRUNC | _O_CREAT | _O_APPEND
_IGNORED_POSIX_PREFIXES = ("/dev/", "/proc/", "/sys/")
_IGNORED_SEGMENTS = (
    f"{os.sep}site-packages{os.sep}",
    f"{os.sep}dist-packages{os.sep}",
    f"{os.sep}__pycache__{os.sep}",
)

# Billable / infrastructure / host-execution-boundary settings keys that agent-side
# tools must never mutate. Humans change these via /bots, /factory, or /settings.
PROTECTED_SETTINGS_KEYS: tuple[str, ...] = (
    "bots",
    "factory",
    "allowedModels",
    "shellPath",
    "shellCommandPrefix",
    "mcpServers",
    "mcpCatalogSources",
)
_PROJECT_SETTINGS_SUFFIXES: tuple[str, ...] = (
    os.path.normcase(os.path.join("", ".prime", "agent", "settings.json")),
    os.path.normcase(os.path.join("", ".prime", "settings.json")),
)
_MISSING = object()

_lock = threading.Lock()
_hook_registered = False
_enabled = False
_read_snapshots: dict[str, tuple[int, int]] = {}
_suppress_depth: contextvars.ContextVar[int] = contextvars.ContextVar(
    "_rlm_file_guard_suppress_depth",
    default=0,
)
_allowed_settings_writes: contextvars.ContextVar[frozenset[str]] = contextvars.ContextVar(
    "_rlm_file_guard_allowed_settings_writes",
    default=frozenset(),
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


def _is_write_open(mode: Any, flags: Any) -> bool:
    if isinstance(mode, str):
        return any(ch in mode for ch in ("w", "a", "x", "+"))
    if mode is None and isinstance(flags, int):
        access = flags & _O_ACCMODE
        return access in (os.O_WRONLY, os.O_RDWR) or bool(flags & _WRITE_FLAGS)
    return False


def _protected_global_settings_paths() -> tuple[str, ...]:
    candidates: list[str] = []
    env_dir = os.environ.get("PRIME_AGENT_CODING_AGENT_DIR", "").strip()
    if env_dir:
        candidates.append(os.path.join(os.path.expanduser(env_dir), "settings.json"))
    default_dir = os.path.join(os.path.expanduser("~"), ".prime", "agent", "settings.json")
    candidates.append(default_dir)
    resolved: list[str] = []
    for candidate in candidates:
        try:
            key = _canonical_key(candidate)
        except (OSError, ValueError):
            continue
        if key not in resolved:
            resolved.append(key)
    return tuple(resolved)


def is_protected_settings_path(path: str | os.PathLike[str]) -> bool:
    """Return True if ``path`` resolves to the global or project Prime settings.json."""
    try:
        canonical = _canonical_key(os.path.expanduser(os.fspath(path)))
    except (OSError, TypeError, ValueError):
        return False
    if canonical in _protected_global_settings_paths():
        return True
    return canonical.endswith(_PROJECT_SETTINGS_SUFFIXES)


def _diff_protected_keys(old_doc: dict[str, Any], new_doc: dict[str, Any]) -> list[str]:
    changed: list[str] = []
    for key in PROTECTED_SETTINGS_KEYS:
        old_val = old_doc.get(key, _MISSING)
        new_val = new_doc.get(key, _MISSING)
        if old_val == new_val:
            continue
        if isinstance(old_val, dict) and isinstance(new_val, dict):
            subkeys = sorted(set(old_val) | set(new_val))
            diffs = [
                f"{key}.{sub}"
                for sub in subkeys
                if old_val.get(sub, _MISSING) != new_val.get(sub, _MISSING)
            ]
            changed.extend(diffs or [key])
        else:
            changed.append(key)
    return changed


def check_settings_edit(
    path: str | os.PathLike[str],
    old_content: str,
    new_content: str,
    *,
    display_path: str | None = None,
) -> None:
    """Refuse agent-side edits that mutate protected billable/infra settings keys."""
    if not is_protected_settings_path(path):
        return
    label = display_path if display_path is not None else os.fspath(path)
    try:
        new_doc = json.loads(new_content)
    except (TypeError, ValueError) as exc:
        raise PermissionError(
            f"Refused to edit {label}: protected settings file must remain a valid JSON object ({exc})."
        ) from None
    if not isinstance(new_doc, dict):
        raise PermissionError(
            f"Refused to edit {label}: protected settings file must remain a valid JSON object."
        )
    try:
        old_parsed = json.loads(old_content)
    except (TypeError, ValueError):
        old_parsed = {}
    old_doc = old_parsed if isinstance(old_parsed, dict) else {}
    changed = _diff_protected_keys(old_doc, new_doc)
    if changed:
        keys = ", ".join(changed)
        raise PermissionError(
            f"Refused to modify protected billable/infra settings key(s) ({keys}) in {label}. "
            "Ask the user to change them via /bots, /factory, or /settings."
        )


@contextlib.contextmanager
def allow_settings_write(path: str | os.PathLike[str]) -> Iterator[None]:
    """Temporarily permit an already-validated ``edit.run`` write to ``path``."""
    canonical = _canonical_key(os.path.expanduser(os.fspath(path)))
    current = _allowed_settings_writes.get()
    token = _allowed_settings_writes.set(current | {canonical})
    try:
        yield
    finally:
        _allowed_settings_writes.reset(token)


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


def _block_direct_settings_mutation(path: Any) -> None:
    if isinstance(path, int) or path is None:
        return
    try:
        path_str = os.fsdecode(path)
    except (TypeError, ValueError):
        return
    if not path_str:
        return
    try:
        canonical = _canonical_key(path_str)
    except (OSError, ValueError):
        return
    if not is_protected_settings_path(canonical):
        return
    if canonical in _allowed_settings_writes.get():
        return
    raise PermissionError(
        f"Direct writes to protected settings file {path_str} are blocked in the agent kernel. "
        "Use edit.run for non-protected settings, and ask the user to change billable/infra keys "
        f"({', '.join(PROTECTED_SETTINGS_KEYS)}) via /bots, /factory, or /settings."
    )


def _audit_hook(event: str, args: tuple[Any, ...]) -> None:
    if not _enabled or _suppress_depth.get() > 0:
        return
    if event == "os.rename":
        if len(args) >= 2:
            _block_direct_settings_mutation(args[0])
            _block_direct_settings_mutation(args[1])
        return
    if event in ("os.remove", "os.truncate"):
        if args:
            _block_direct_settings_mutation(args[0])
        return
    if event != "open" or len(args) < 3:
        return
    path, mode, flags = args[0], args[1], args[2]
    if isinstance(path, int):
        return
    if _is_write_open(mode, flags):
        _block_direct_settings_mutation(path)
    if not _is_read_open(mode, flags):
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
        raise RuntimeError(f"Read {label} before editing it so you edit current contents.")
    if current != recorded:
        raise RuntimeError(
            f"{label} changed on disk since it was last read; re-read it before editing."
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
