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
import math
import operator
import os
import stat
import sys
import sysconfig
import threading
import time
from collections.abc import Iterator
from typing import Any

try:
    import fcntl
except ImportError:  # pragma: no cover - non-POSIX platforms
    fcntl = None  # type: ignore[assignment]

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
    os.path.normcase(os.sep + os.path.join(".prime", "agent", "settings.json")),
    os.path.normcase(os.sep + os.path.join(".prime", "settings.json")),
)
_PROJECT_SETTINGS_DIR_SUFFIXES: tuple[str, ...] = (
    os.path.normcase(os.sep + os.path.join(".prime", "agent")),
    os.path.normcase(os.sep + ".prime"),
)
_MISSING = object()
_SETTINGS_LOCK_STALE_SECONDS = 10.0
_SETTINGS_LOCK_MAX_ATTEMPTS = 10
_SETTINGS_LOCK_RETRY_SECONDS = 0.02
_MAX_PROJECT_SETTINGS_BYTES = 4 * 1024 * 1024

_lock = threading.Lock()
_hook_registered = False
_locked_hook_registered = False
_settings_gate_locked = False
_enabled = False
_read_snapshots: dict[str, tuple[int, int]] = {}
_pinned_global_settings_candidates: set[str] = set()
_pinned_global_settings_paths: set[str] = set()
_pinned_project_settings_candidates: set[str] = set()
_pinned_project_settings_paths: set[str] = set()
_settings_process_locks: dict[str, threading.Lock] = {}
_orig_os_open: Any = None
_suppress_depth: contextvars.ContextVar[int] = contextvars.ContextVar(
    "_rlm_file_guard_suppress_depth",
    default=0,
)
_allowed_settings_writes: contextvars.ContextVar[frozenset[str]] = contextvars.ContextVar(
    "_rlm_file_guard_allowed_settings_writes",
    default=frozenset(),
)
_pending_dir_fd_open_path: contextvars.ContextVar[tuple[Any, Any] | None] = (
    contextvars.ContextVar(
        "_rlm_file_guard_pending_dir_fd_open_path",
        default=None,
    )
)
_ignored_prefixes: tuple[str, ...] | None = None


def _logical_key(path: str | os.PathLike[str]) -> str:
    return os.path.normcase(os.path.abspath(path))


def _canonical_key(path: str | os.PathLike[str]) -> str:
    return os.path.normcase(os.path.realpath(path))


def _path_keys(
    path: str | os.PathLike[str], *, expand_user: bool = True
) -> tuple[str, str] | None:
    try:
        raw = os.fspath(path)
        if expand_user:
            raw = os.path.expanduser(raw)
        logical = _logical_key(raw)
        canonical = _canonical_key(raw)
    except (OSError, TypeError, ValueError):
        return None
    return logical, canonical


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


def _global_settings_candidates_from_env() -> tuple[str, ...]:
    candidates: list[str] = []
    env_dir = os.environ.get("PRIME_AGENT_CODING_AGENT_DIR", "")
    if env_dir:
        candidates.append(os.path.join(os.path.expanduser(env_dir), "settings.json"))
    default_dir = os.path.join(os.path.expanduser("~"), ".prime", "agent", "settings.json")
    candidates.append(default_dir)
    out: list[str] = []
    for candidate in candidates:
        try:
            logical = _logical_key(candidate)
        except (OSError, ValueError):
            continue
        if logical not in out:
            out.append(logical)
    return tuple(out)


def _pin_current_global_settings_paths() -> None:
    candidates = _global_settings_candidates_from_env()
    resolved: set[str] = set()
    for candidate in candidates:
        resolved.add(candidate)
        try:
            resolved.add(_canonical_key(candidate))
        except (OSError, ValueError):
            pass
    with _lock:
        _pinned_global_settings_candidates.update(candidates)
        _pinned_global_settings_paths.update(resolved)


def _protected_global_settings_paths() -> tuple[str, ...]:
    with _lock:
        pinned_candidates = tuple(_pinned_global_settings_candidates)
        resolved = set(_pinned_global_settings_paths)
    for candidate in (*pinned_candidates, *_global_settings_candidates_from_env()):
        resolved.add(candidate)
        try:
            resolved.add(_canonical_key(candidate))
        except (OSError, ValueError):
            pass
    return tuple(resolved)


def _project_settings_candidates_from_cwd() -> tuple[str, ...]:
    try:
        cwd = os.getcwd()
    except OSError:
        return ()
    out: list[str] = []
    seen_dirs: set[str] = set()
    for start in (cwd, os.path.realpath(cwd)):
        cur = os.path.abspath(start)
        while True:
            norm_dir = os.path.normcase(cur)
            if norm_dir in seen_dirs:
                break
            seen_dirs.add(norm_dir)
            prime_dir = os.path.join(cur, ".prime")
            try:
                has_prime = os.path.lexists(prime_dir)
            except OSError:
                has_prime = False
            if has_prime:
                for rel in (
                    os.path.join(".prime", "agent", "settings.json"),
                    os.path.join(".prime", "settings.json"),
                ):
                    candidate = os.path.join(cur, rel)
                    try:
                        logical = _logical_key(candidate)
                    except (OSError, ValueError):
                        continue
                    if logical not in out:
                        out.append(logical)
            parent = os.path.dirname(cur)
            if parent == cur:
                break
            cur = parent
    return tuple(out)


def _pin_project_settings_path(logical: str, canonical: str) -> None:
    with _lock:
        _pinned_project_settings_candidates.add(logical)
        _pinned_project_settings_paths.add(logical)
        _pinned_project_settings_paths.add(canonical)


def _pin_current_project_settings_paths() -> None:
    candidates = _project_settings_candidates_from_cwd()
    resolved: set[str] = set()
    for candidate in candidates:
        resolved.add(candidate)
        try:
            resolved.add(_canonical_key(candidate))
        except (OSError, ValueError):
            pass
    with _lock:
        _pinned_project_settings_candidates.update(candidates)
        _pinned_project_settings_paths.update(resolved)


def _protected_project_settings_paths() -> tuple[str, ...]:
    with _lock:
        pinned_candidates = tuple(_pinned_project_settings_candidates)
        resolved = set(_pinned_project_settings_paths)
    for candidate in (*pinned_candidates, *_project_settings_candidates_from_cwd()):
        resolved.add(candidate)
        try:
            resolved.add(_canonical_key(candidate))
        except (OSError, ValueError):
            pass
    return tuple(resolved)


def _is_global_settings_path(path_str: str) -> bool:
    keys = _path_keys(path_str, expand_user=True)
    if keys is None:
        return False
    logical, canonical = keys
    global_paths = _protected_global_settings_paths()
    return logical in global_paths or canonical in global_paths


def _is_protected_settings_keys(logical: str, canonical: str) -> bool:
    global_paths = _protected_global_settings_paths()
    if logical in global_paths or canonical in global_paths:
        return True
    if logical.endswith(_PROJECT_SETTINGS_SUFFIXES):
        _pin_project_settings_path(logical, canonical)
        return True
    if canonical.endswith(_PROJECT_SETTINGS_SUFFIXES):
        return True
    project_paths = _protected_project_settings_paths()
    return logical in project_paths or canonical in project_paths


def _is_protected_settings_dir_keys(logical: str, canonical: str) -> bool:
    for key in (logical, canonical):
        if key.endswith(_PROJECT_SETTINGS_DIR_SUFFIXES):
            return True
    protected_parents = {
        os.path.dirname(protected_path)
        for protected_path in (
            *_protected_global_settings_paths(),
            *_protected_project_settings_paths(),
        )
    }
    return logical in protected_parents or canonical in protected_parents


def is_protected_settings_path(path: str | os.PathLike[str]) -> bool:
    """Return True if ``path`` refers to the global or project Prime settings.json."""
    keys = _path_keys(path, expand_user=True)
    if keys is None:
        return False
    return _is_protected_settings_keys(*keys)


def _json_values_equal(a: Any, b: Any) -> bool:
    """Type-sensitive recursive JSON equality (distinguishes True/1, False/0, 1/1.0)."""
    if a is _MISSING or b is _MISSING:
        return a is b
    if type(a) is not type(b):
        return False
    if isinstance(a, dict):
        if a.keys() != b.keys():
            return False
        return all(_json_values_equal(a[k], b[k]) for k in a)
    if isinstance(a, list):
        return len(a) == len(b) and all(_json_values_equal(x, y) for x, y in zip(a, b))
    return a == b


def _diff_protected_keys(old_doc: dict[str, Any], new_doc: dict[str, Any]) -> list[str]:
    changed: list[str] = []
    for key in PROTECTED_SETTINGS_KEYS:
        old_val = old_doc.get(key, _MISSING)
        new_val = new_doc.get(key, _MISSING)
        if _json_values_equal(old_val, new_val):
            continue
        if isinstance(old_val, dict) and isinstance(new_val, dict):
            subkeys = sorted(set(old_val) | set(new_val))
            diffs = [
                f"{key}.{sub}"
                for sub in subkeys
                if not _json_values_equal(old_val.get(sub, _MISSING), new_val.get(sub, _MISSING))
            ]
            changed.extend(diffs or [key])
        else:
            changed.append(key)
    return changed


def _reject_json_constant(token: str) -> Any:
    raise ValueError(f"non-standard JSON constant {token!r} is not allowed")


def _parse_finite_json_float(token: str) -> float:
    value = float(token)
    if not math.isfinite(value):
        raise ValueError(f"out-of-range JSON number {token!r} is not allowed")
    return value


def _parse_serde_json_int(token: str) -> int:
    value = int(token)
    if -(1 << 63) <= value <= (1 << 64) - 1:
        return value
    try:
        fval = float(value)
    except OverflowError:
        raise ValueError(f"out-of-range JSON integer {token!r} is not allowed") from None
    if not math.isfinite(fval):
        raise ValueError(f"out-of-range JSON integer {token!r} is not allowed")
    return value


def _validate_utf8_json_strings(value: Any) -> None:
    if isinstance(value, str):
        value.encode("utf-8")
        return
    if isinstance(value, list):
        for item in value:
            _validate_utf8_json_strings(item)
        return
    if isinstance(value, dict):
        for key, item in value.items():
            if isinstance(key, str):
                key.encode("utf-8")
            _validate_utf8_json_strings(item)


def _parse_strict_settings_json(content: str) -> Any:
    parsed = json.loads(
        content,
        parse_constant=_reject_json_constant,
        parse_float=_parse_finite_json_float,
        parse_int=_parse_serde_json_int,
    )
    _validate_utf8_json_strings(parsed)
    return parsed


def check_settings_edit(
    path: str | os.PathLike[str],
    old_content: str,
    new_content: str,
    *,
    display_path: str | None = None,
) -> None:
    """Refuse agent-side edits that mutate protected billable/infra settings keys."""
    path_str = os.path.expanduser(os.fspath(path))
    if not is_protected_settings_path(path_str):
        return
    label = display_path if display_path is not None else path_str
    try:
        new_doc = _parse_strict_settings_json(new_content)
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


def _settings_lock_target(path_str: str) -> str:
    keys = _path_keys(path_str, expand_user=False)
    if keys is None:
        return path_str
    logical, canonical = keys
    with _lock:
        pinned_candidates = tuple(_pinned_global_settings_candidates)
    for candidate in (*pinned_candidates, *_global_settings_candidates_from_env()):
        if logical == candidate:
            return candidate
        try:
            if _canonical_key(candidate) == canonical:
                return candidate
        except (OSError, ValueError):
            pass
    return os.path.realpath(path_str)


def _settings_process_lock(lock_key: str) -> threading.Lock:
    with _lock:
        plock = _settings_process_locks.get(lock_key)
        if plock is None:
            plock = threading.Lock()
            _settings_process_locks[lock_key] = plock
        return plock


def _create_lock_dir(lock_path: str) -> int:
    os.mkdir(lock_path)
    try:
        now_ms = int(time.time() * 1000)
        probe_sec = (now_ms + 999) // 1000
        probe_ns = probe_sec * 1_000_000_000 + 5_000_000
        os.utime(lock_path, ns=(probe_ns, probe_ns))
        return os.lstat(lock_path).st_mtime_ns
    except BaseException:
        try:
            os.rmdir(lock_path)
        except OSError:
            pass
        raise


def _try_reclaim_stale_lock_dir(lock_path: str) -> bool:
    try:
        st = os.lstat(lock_path)
    except FileNotFoundError:
        return True
    if not stat.S_ISDIR(st.st_mode):
        return False
    age = time.time() - (st.st_mtime_ns / 1_000_000_000)
    if age <= _SETTINGS_LOCK_STALE_SECONDS:
        return False
    try:
        if os.lstat(lock_path).st_mtime_ns != st.st_mtime_ns:
            return False
        os.rmdir(lock_path)
        return True
    except FileNotFoundError:
        return True
    except OSError:
        return False


@contextlib.contextmanager
def _settings_file_lock(path_str: str) -> Iterator[None]:
    """Serialize settings read/validate/write with FileSettingsStorage's {file}.lock protocol."""
    target = _settings_lock_target(path_str)
    lock_path = f"{target}.lock"
    plock = _settings_process_lock(os.path.normcase(os.path.realpath(target)) + ".lock")
    with plock:
        created_mtime_ns: int | None = None
        for attempt in range(_SETTINGS_LOCK_MAX_ATTEMPTS):
            try:
                created_mtime_ns = _create_lock_dir(lock_path)
                break
            except FileExistsError:
                if _try_reclaim_stale_lock_dir(lock_path):
                    try:
                        created_mtime_ns = _create_lock_dir(lock_path)
                        break
                    except FileExistsError:
                        pass
                if attempt + 1 < _SETTINGS_LOCK_MAX_ATTEMPTS:
                    time.sleep(_SETTINGS_LOCK_RETRY_SECONDS)
        if created_mtime_ns is None:
            raise BlockingIOError(f"Failed to acquire settings lock: {lock_path}")
        try:
            yield
        finally:
            try:
                if os.lstat(lock_path).st_mtime_ns == created_mtime_ns:
                    os.rmdir(lock_path)
            except OSError:
                pass


def write_checked_text(
    path: str | os.PathLike[str],
    new_content: str,
    *,
    display_path: str | None = None,
    encoding: str = "utf-8",
) -> None:
    """Validate protected settings keys against disk and write ``new_content``.

    Always reads the current on-disk contents before validating, serializes
    against ``FileSettingsStorage`` using the ``{file}.lock`` directory lock,
    and scopes the internal write allowance strictly to the single write call so
    callers can never obtain an unrestricted settings-write exemption.
    """
    if type(new_content) is not str:
        raise TypeError("new_content must be a str")
    raw_path = os.fspath(path)
    path_str = os.path.expanduser(raw_path)
    if not is_protected_settings_path(path_str):
        new_content.encode(encoding)
        with open(path_str, "w", encoding=encoding) as fh:
            fh.write(new_content)
        return
    label = display_path if display_path is not None else raw_path
    with _settings_file_lock(path_str):
        try:
            with suppress():
                with open(path_str, "r", encoding="utf-8") as fh:
                    current_content = fh.read()
        except FileNotFoundError:
            current_content = "{}"
        check_settings_edit(
            path_str,
            current_content,
            new_content,
            display_path=label,
        )
        encoded = new_content.encode(encoding)
        if len(encoded) > _MAX_PROJECT_SETTINGS_BYTES and not _is_global_settings_path(path_str):
            raise PermissionError(
                f"Refused to edit {label}: project settings file exceeds {_MAX_PROJECT_SETTINGS_BYTES} bytes."
            )
        try:
            written_utf8 = encoded.decode("utf-8")
        except UnicodeDecodeError as exc:
            raise PermissionError(
                f"Refused to edit {label}: protected settings file must be valid UTF-8 JSON ({exc})."
            ) from None
        if written_utf8 != new_content:
            check_settings_edit(
                path_str,
                current_content,
                written_utf8,
                display_path=label,
            )
        keys = _path_keys(path_str, expand_user=False)
        allowed_keys = frozenset(keys) if keys is not None else frozenset()
        current = _allowed_settings_writes.get()
        token = _allowed_settings_writes.set(current | allowed_keys)
        try:
            with open(path_str, "w", encoding=encoding) as fh:
                fh.write(new_content)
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


def _has_dir_fd(dir_fd: Any) -> bool:
    return isinstance(dir_fd, int) and not isinstance(dir_fd, bool) and dir_fd >= 0


def _resolve_dir_fd(dir_fd: int) -> str | None:
    if sys.platform.startswith("linux"):
        try:
            return os.readlink(f"/proc/self/fd/{dir_fd}")
        except OSError:
            return None
    if sys.platform == "darwin" and fcntl is not None:
        try:
            f_getpath = getattr(fcntl, "F_GETPATH", 50)
            raw = fcntl.fcntl(dir_fd, f_getpath, b"\x00" * 1024)
            return os.fsdecode(raw.split(b"\x00", 1)[0])
        except (OSError, ValueError):
            return None
    return None


def _resolve_audit_path(path: Any, dir_fd: Any, *, operation: str) -> Any:
    if not _has_dir_fd(dir_fd):
        return path
    if isinstance(path, int) or path is None:
        return path
    try:
        path_str = os.fsdecode(path)
    except (TypeError, ValueError):
        return path
    if not path_str or os.path.isabs(path_str):
        return path_str
    base_dir = _resolve_dir_fd(dir_fd)
    if base_dir is None:
        raise PermissionError(
            f"Unresolvable descriptor-relative {operation} on {path_str!r} is blocked in the agent kernel."
        )
    return os.path.join(base_dir, path_str)


def _block_direct_settings_mutation(path: Any, *, check_dir: bool = False) -> None:
    if isinstance(path, int) or path is None:
        return
    try:
        path_str = os.fsdecode(path)
    except (TypeError, ValueError):
        return
    if not path_str:
        return
    keys = _path_keys(path_str, expand_user=False)
    if keys is None:
        return
    logical, canonical = keys
    is_protected_file = _is_protected_settings_keys(logical, canonical)
    is_protected_dir = check_dir and _is_protected_settings_dir_keys(logical, canonical)
    if not is_protected_file and not is_protected_dir:
        return
    if is_protected_file and not is_protected_dir and not check_dir:
        allowed = _allowed_settings_writes.get()
        if allowed and (logical in allowed or canonical in allowed):
            return
    raise PermissionError(
        f"Direct writes to protected settings path {path_str} are blocked in the agent kernel. "
        "Use edit.run for non-protected settings, and ask the user to change billable/infra keys "
        f"({', '.join(PROTECTED_SETTINGS_KEYS)}) via /bots, /factory, or /settings."
    )


_SKIP_OPEN_AUDIT = object()


def _resolve_pending_dir_fd_open(path: Any, mode: Any, flags: Any) -> Any:
    pending = _pending_dir_fd_open_path.get()
    if pending is not None and mode is None and pending[0] == path:
        if pending[1] is None:
            if not _is_write_open(mode, flags):
                return _SKIP_OPEN_AUDIT
            return path
        return pending[1]
    return path


def _enforce_settings_audit_event(event: str, args: tuple[Any, ...]) -> bool:
    if event == "os.rename":
        if len(args) >= 2:
            src_dfd = args[2] if len(args) >= 4 else None
            dst_dfd = args[3] if len(args) >= 4 else None
            src = _resolve_audit_path(args[0], src_dfd, operation="os.rename")
            dst = _resolve_audit_path(args[1], dst_dfd, operation="os.rename")
            _block_direct_settings_mutation(src, check_dir=True)
            _block_direct_settings_mutation(dst, check_dir=True)
        return True
    if event == "os.remove":
        if args:
            dfd = args[1] if len(args) >= 2 else None
            target = _resolve_audit_path(args[0], dfd, operation="os.remove")
            _block_direct_settings_mutation(target, check_dir=True)
        return True
    if event == "os.truncate":
        if args:
            _block_direct_settings_mutation(args[0])
        return True
    if event == "os.link":
        if len(args) >= 2:
            src_dfd = args[2] if len(args) >= 4 else None
            dst_dfd = args[3] if len(args) >= 4 else None
            src = _resolve_audit_path(args[0], src_dfd, operation="os.link")
            dst = _resolve_audit_path(args[1], dst_dfd, operation="os.link")
            _block_direct_settings_mutation(src)
            _block_direct_settings_mutation(dst, check_dir=True)
        return True
    if event == "os.symlink":
        if len(args) >= 2:
            dfd = args[2] if len(args) >= 3 else None
            dst = _resolve_audit_path(args[1], dfd, operation="os.symlink")
            _block_direct_settings_mutation(dst, check_dir=True)
        return True
    return False


def _audit_hook(event: str, args: tuple[Any, ...]) -> None:
    if not (_enabled or _settings_gate_locked):
        return
    if _enforce_settings_audit_event(event, args):
        return
    if event != "open" or len(args) < 3:
        return
    path, mode, flags = args[0], args[1], args[2]
    if isinstance(path, int):
        return
    resolved_pending = _resolve_pending_dir_fd_open(path, mode, flags)
    if resolved_pending is _SKIP_OPEN_AUDIT:
        return
    path = resolved_pending
    if _is_write_open(mode, flags):
        _block_direct_settings_mutation(path)
    try:
        path_str = os.fsdecode(path)
    except (TypeError, ValueError):
        return
    if path_str and path_str.lower().endswith("settings.json"):
        keys = _path_keys(path_str, expand_user=False)
        if keys is not None and keys[0].endswith(_PROJECT_SETTINGS_SUFFIXES):
            _pin_project_settings_path(*keys)
    if _suppress_depth.get() > 0 or not _is_read_open(mode, flags):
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


def _guarded_os_open(
    path: Any,
    flags: int,
    mode: int = 0o777,
    *,
    dir_fd: int | None = None,
) -> int:
    orig = _orig_os_open
    assert orig is not None
    if not (_enabled or _settings_gate_locked):
        if dir_fd is None:
            return orig(path, flags, mode)
        return orig(path, flags, mode, dir_fd=dir_fd)
    dir_fd_norm = dir_fd
    if dir_fd_norm is not None and not isinstance(dir_fd_norm, bool):
        dir_fd_norm = operator.index(dir_fd_norm)
    if not _has_dir_fd(dir_fd_norm):
        if dir_fd is None:
            return orig(path, flags, mode)
        return orig(path, flags, mode, dir_fd=dir_fd_norm)
    if isinstance(path, os.PathLike):
        path = os.fspath(path)
    flags_int = operator.index(flags)
    mode_int = operator.index(mode)
    resolved: Any = None
    if _is_write_open(None, flags_int):
        resolved = _resolve_audit_path(path, dir_fd_norm, operation="os.open")
        _block_direct_settings_mutation(resolved)
    else:
        if isinstance(path, (str, bytes)):
            try:
                path_str = os.fsdecode(path)
            except (TypeError, ValueError):
                path_str = ""
            if path_str:
                if os.path.isabs(path_str):
                    resolved = path_str
                else:
                    base_dir = _resolve_dir_fd(dir_fd_norm)
                    if base_dir is not None:
                        resolved = os.path.join(base_dir, path_str)
                if isinstance(resolved, str) and path_str.lower().endswith("settings.json"):
                    keys = _path_keys(resolved, expand_user=False)
                    if keys is not None and keys[0].endswith(_PROJECT_SETTINGS_SUFFIXES):
                        _pin_project_settings_path(*keys)
    token = _pending_dir_fd_open_path.set((path, resolved))
    try:
        return orig(path, flags_int, mode_int, dir_fd=dir_fd_norm)
    finally:
        _pending_dir_fd_open_path.reset(token)


def _install_os_open_guard() -> None:
    global _orig_os_open
    if _orig_os_open is None:
        _orig_os_open = os.open
        _guarded_os_open.__name__ = getattr(_orig_os_open, "__name__", "open")
        _guarded_os_open.__doc__ = getattr(_orig_os_open, "__doc__", None)
    if _orig_os_open in os.supports_dir_fd:
        os.supports_dir_fd.add(_guarded_os_open)
    if os.open is not _guarded_os_open:
        os.open = _guarded_os_open  # type: ignore[assignment]
    if os.name == "posix":
        posix_mod = sys.modules.get("posix")
        if posix_mod is not None and getattr(posix_mod, "open", None) is not _guarded_os_open:
            posix_mod.open = _guarded_os_open  # type: ignore[assignment]


def _register_locked_settings_audit_hook() -> None:
    global _locked_hook_registered
    if _locked_hook_registered:
        return

    def _locked_settings_audit_hook(event: str, args: tuple[Any, ...]) -> None:
        if _enforce_settings_audit_event(event, args):
            return
        if event != "open" or len(args) < 3:
            return
        path, mode, flags = args[0], args[1], args[2]
        if isinstance(path, int):
            return
        resolved_pending = _resolve_pending_dir_fd_open(path, mode, flags)
        if resolved_pending is _SKIP_OPEN_AUDIT:
            return
        if _is_write_open(mode, flags):
            _block_direct_settings_mutation(resolved_pending)

    sys.addaudithook(_locked_settings_audit_hook)
    _locked_hook_registered = True


def install(*, lock_settings_gate: bool = False) -> None:
    """Enable the read-before-edit tracker and register the audit hook once.

    When ``lock_settings_gate=True`` (used by the live agent REPL kernel), the
    settings write gate is latched for the lifetime of the interpreter process
    and ``disable()`` is refused.
    """
    global _hook_registered, _enabled, _settings_gate_locked
    _get_ignored_prefixes()
    _pin_current_global_settings_paths()
    _pin_current_project_settings_paths()
    with _lock:
        if not _hook_registered:
            sys.addaudithook(_audit_hook)
            _hook_registered = True
        if lock_settings_gate:
            _settings_gate_locked = True
            _register_locked_settings_audit_hook()
        _install_os_open_guard()
        _enabled = True


def disable(*, clear: bool = True) -> None:
    """Disable tracking (primarily for test isolation)."""
    global _enabled
    with _lock:
        if _settings_gate_locked:
            raise PermissionError(
                "Cannot disable the settings write gate once locked in the agent kernel."
            )
        _enabled = False
        if clear:
            _read_snapshots.clear()
            _pinned_global_settings_candidates.clear()
            _pinned_global_settings_paths.clear()
            _pinned_project_settings_candidates.clear()
            _pinned_project_settings_paths.clear()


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


_pin_current_global_settings_paths()
_pin_current_project_settings_paths()
