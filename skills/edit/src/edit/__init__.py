"""Exact single-occurrence string replacement for existing files."""

from __future__ import annotations

import ctypes
import errno
import os
import stat
import sys
import tempfile
from pathlib import Path


async def run(path: str, old_str: str, new_str: str) -> str:
    """Replace a unique string in a file.

    ``old_str`` must appear exactly once in the file at ``path``; that match is
    replaced with ``new_str`` and the file is written back in place. Prefer this
    over rewriting a whole file for targeted edits.

    Args:
        path: File to edit, relative to the working directory, absolute, or
            `~`-prefixed (the leading `~`/`~user` is expanded to the home dir).
        old_str: Exact text to find. Must occur exactly once in the file.
        new_str: Replacement text.

    Returns:
        A short confirmation message.

    Raises:
        FileNotFoundError: If ``path`` does not exist.
        RuntimeError: In a REPL session, if ``path`` has not been read yet or
            changed on disk since it was last read.
        ValueError: If ``old_str`` is absent or matches more than once.
    """
    filepath = Path(path).expanduser()
    if not filepath.exists():
        raise FileNotFoundError(f"{path} not found")
    _check_before_edit(filepath, path)
    content = filepath.read_text(encoding="utf-8")
    count = content.count(old_str)
    if count == 0:
        raise ValueError(f"string not found in {path}")
    if count > 1:
        raise ValueError(
            f"found {count} occurrences in {path}, need exactly 1 — "
            "widen the snippet to make it unique"
        )
    match_index = content.index(old_str)
    start_line = content.count("\n", 0, match_index) + 1
    _atomic_write_text(filepath, content.replace(old_str, new_str, 1), encoding="utf-8")
    _record_written(filepath)
    resolved_path = str(filepath.resolve())
    _emit_diff(resolved_path, old_str, new_str, start_line)
    return f"Edited {resolved_path}"


def _new_file_mode() -> int:
    umask = os.umask(0)
    os.umask(umask)
    return 0o666 & ~umask


def _resolve_write_target(filepath: Path) -> Path:
    """Follow an existing symlink so atomic replace updates its target, not the link."""
    if filepath.is_symlink():
        return filepath.resolve()
    return filepath


def _has_macos_acl(target: str) -> bool:
    if sys.platform != "darwin":
        return False
    try:
        libc = ctypes.CDLL(None)
        libc.acl_get_file.argtypes = [ctypes.c_char_p, ctypes.c_int]
        libc.acl_get_file.restype = ctypes.c_void_p
        libc.acl_free.argtypes = [ctypes.c_void_p]
        libc.acl_free.restype = ctypes.c_int
        acl = libc.acl_get_file(os.fsencode(target), 0x00000100)  # ACL_TYPE_EXTENDED
        if acl:
            libc.acl_free(acl)
            return True
    except OSError:
        return True
    return False


def _has_unpreserved_metadata(target: Path, parent: Path, st: os.stat_result) -> bool:
    if os.name == "nt":
        return False
    if st.st_uid != os.geteuid() or st.st_gid != os.getegid():
        return True
    listxattr = getattr(os, "listxattr", None)
    if listxattr is not None:
        try:
            if listxattr(target):
                return True
            if any("acl" in attr.lower() for attr in listxattr(parent)):
                return True
        except OSError as exc:
            if exc.errno not in (errno.ENOTSUP, errno.EOPNOTSUPP, errno.ENOSYS):
                return True
    return _has_macos_acl(str(target)) or _has_macos_acl(str(parent))


def _replace_file(temp_name: str, target: Path, *, target_exists: bool) -> None:
    if os.name == "nt" and target_exists:
        kernel32 = ctypes.windll.kernel32
        ok = kernel32.ReplaceFileW(str(target), temp_name, None, 0, None, None)
        if not ok:
            raise ctypes.WinError()
        return
    os.replace(temp_name, target)


def _write_in_place(target: Path, content: str, encoding: str) -> None:
    with open(target, "w", encoding=encoding) as stream:
        stream.write(content)
        stream.flush()
        try:
            os.fsync(stream.fileno())
        except OSError as exc:
            if exc.errno not in (errno.EINVAL, errno.ENOTSUP, errno.EOPNOTSUPP):
                raise


def _atomic_write_text(filepath: Path, content: str, encoding: str = "utf-8") -> None:
    """Write ``content`` to a sibling temp file and atomically replace ``filepath``."""
    content.encode(encoding)
    target = _resolve_write_target(filepath)
    parent = target.parent
    target_exists = False
    try:
        st = os.stat(target)
    except FileNotFoundError:
        mode = _new_file_mode()
    else:
        target_exists = True
        if not os.access(target, os.W_OK):
            raise PermissionError(errno.EACCES, os.strerror(errno.EACCES), str(target))
        if (
            not stat.S_ISREG(st.st_mode)
            or st.st_nlink > 1
            or _has_unpreserved_metadata(target, parent, st)
            or not os.access(parent, os.W_OK)
        ):
            _write_in_place(target, content, encoding)
            return
        mode = stat.S_IMODE(st.st_mode)
    fd, temp_name = tempfile.mkstemp(
        prefix=f".edit-{os.getpid()}-",
        suffix=".tmp",
        dir=str(parent),
    )
    fd_owned = True
    try:
        with os.fdopen(fd, "w", encoding=encoding) as stream:
            fd_owned = False
            stream.write(content)
            stream.flush()
            os.fsync(stream.fileno())
        os.chmod(temp_name, mode)
        _replace_file(temp_name, target, target_exists=target_exists)
    except BaseException as exc:
        if fd_owned:
            try:
                os.close(fd)
            except OSError:
                pass
        # Windows ReplaceFileW errors 1176/1177 can leave the original path
        # removed while the new contents survive only in temp_name; keep it.
        if getattr(exc, "winerror", None) not in (1176, 1177):
            try:
                os.unlink(temp_name)
            except OSError:
                pass
        raise


def _check_before_edit(filepath: Path, display_path: str) -> None:
    """Enforce read-before-edit and external-change guard inside the REPL."""
    try:
        from rlm.file_guard import check_before_edit
    except ImportError:
        return
    check_before_edit(filepath, display_path=display_path)


def _record_written(filepath: Path) -> None:
    """Refresh the REPL read snapshot after a successful edit."""
    try:
        from rlm.file_guard import record_written
    except ImportError:
        return
    record_written(filepath)


# Keep in sync with DIFF_DISPLAY_MIME in src/core/kernel/index.ts.
_DIFF_DISPLAY_MIME = "application/vnd.prime-agent.diff+json"


def _emit_diff(path: str, old_str: str, new_str: str, start_line: int) -> None:
    """Stream a diff to the host as a display event; best-effort outside the kernel."""
    try:
        from rlm import emit

        emit(
            {
                _DIFF_DISPLAY_MIME: {
                    "path": path,
                    "old_str": old_str,
                    "new_str": new_str,
                    "start_line": start_line,
                },
                "text/plain": f"Edited {path}",
            }
        )
    except Exception:
        pass
