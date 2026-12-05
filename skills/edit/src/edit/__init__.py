"""Exact single-occurrence string replacement for existing files."""

from __future__ import annotations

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
    updated = content.replace(old_str, new_str, 1)
    _write_checked_text(filepath, updated, path)
    _record_written(filepath)
    resolved_path = str(filepath.resolve())
    _emit_diff(resolved_path, old_str, new_str, start_line)
    return f"Edited {resolved_path}"


def _check_before_edit(filepath: Path, display_path: str) -> None:
    """Enforce read-before-edit and external-change guard inside the REPL."""
    try:
        from rlm.file_guard import check_before_edit
    except ImportError:
        return
    check_before_edit(filepath, display_path=display_path)


def _write_checked_text(filepath: Path, updated: str, display_path: str) -> None:
    """Validate protected settings keys against disk and write ``updated``."""
    try:
        from rlm.file_guard import write_checked_text
    except ImportError:
        filepath.write_text(updated, encoding="utf-8")
        return
    write_checked_text(filepath, updated, display_path=display_path)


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
