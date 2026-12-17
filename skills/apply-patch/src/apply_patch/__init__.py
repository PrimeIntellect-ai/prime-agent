"""Multi-file V4A patch application (Codex / DeepSeek grammar) with preflight."""

from __future__ import annotations

import os
import stat
import tempfile
import unicodedata
from collections.abc import Callable
from dataclasses import dataclass, field
from pathlib import Path

_UNICODE_PUNCT_MAP = str.maketrans(
    {
        "‐": "-",
        "‑": "-",
        "‒": "-",
        "–": "-",
        "—": "-",
        "―": "-",
        "−": "-",
        "‘": "'",
        "’": "'",
        "‚": "'",
        "‛": "'",
        "“": '"',
        "”": '"',
        "„": '"',
        "‟": '"',
        " ": " ",
        " ": " ",
        " ": " ",
        " ": " ",
        " ": " ",
        " ": " ",
        " ": " ",
        " ": " ",
        " ": " ",
        " ": " ",
        " ": " ",
        " ": " ",
        "　": " ",
    }
)


def _normalize_unicode(line: str) -> str:
    return unicodedata.normalize("NFKC", line).translate(_UNICODE_PUNCT_MAP).strip()


_MATCH_TIERS: tuple[tuple[str, Callable[[str], str]], ...] = (
    ("", lambda line: line),
    (" ignoring trailing whitespace", str.rstrip),
    (" ignoring leading/trailing whitespace", str.strip),
    (" after Unicode normalization", _normalize_unicode),
)

_BEGIN_MARKER = "*** Begin Patch"
_END_MARKER = "*** End Patch"
_ADD_FILE_MARKER = "*** Add File: "
_DELETE_FILE_MARKER = "*** Delete File: "
_UPDATE_FILE_MARKER = "*** Update File: "
_MOVE_TO_MARKER = "*** Move to: "
_ENVIRONMENT_ID_MARKER = "*** Environment ID:"
_END_OF_FILE_MARKER = "*** End of File"
_HUNK_MARKER = "@@"
_HUNK_CONTEXT_MARKER = "@@ "


@dataclass
class _HunkLine:
    op: str  # " " context, "-" delete, "+" add
    text: str


@dataclass
class _Chunk:
    """One @@ hunk of an Update File section."""

    context: str | None = None
    lines: list[_HunkLine] = field(default_factory=list)
    eof_anchor: bool = False

    @property
    def old_texts(self) -> list[str]:
        """Context + delete lines: the text that must exist in the file."""
        return [line.text for line in self.lines if line.op in (" ", "-")]

    @property
    def replacement(self) -> list[_HunkLine]:
        """Context + add lines: the text that replaces the old lines."""
        return [line for line in self.lines if line.op in (" ", "+")]

    def context_old_indices(self) -> list[int]:
        """Positions of the context lines within ``old_texts``, in order."""
        indices: list[int] = []
        old_pos = 0
        for line in self.lines:
            if line.op == " ":
                indices.append(old_pos)
            if line.op in (" ", "-"):
                old_pos += 1
        return indices

    @property
    def added(self) -> int:
        return sum(1 for line in self.lines if line.op == "+")

    @property
    def removed(self) -> int:
        return sum(1 for line in self.lines if line.op == "-")


@dataclass
class _Update:
    path: str
    move_to: str | None = None
    chunks: list[_Chunk] = field(default_factory=list)


@dataclass
class _Add:
    path: str
    lines: list[str] = field(default_factory=list)


@dataclass
class _Delete:
    path: str


@dataclass
class _FileLines:
    """A decoded file split into texts and their original line endings."""

    texts: list[str]
    endings: list[str]
    preferred_ending: str


@dataclass
class _Write:
    target: Path
    content: str
    summary: str
    added: int
    removed: int
    mode: int | None = None


@dataclass
class _Removal:
    target: Path
    summary: str
    removed: int
    moved_source: bool = False


def _split_lines(content: str) -> tuple[list[str], list[str], str]:
    """Split into lines keeping each ending; the first ending is preferred.

    ``\\r\\n``, lone ``\\r``, and ``\\n`` all terminate lines (the Codex
    SourceFile rules), so files with mixed endings keep their exact bytes.
    """
    texts: list[str] = []
    endings: list[str] = []
    preferred = "\n"
    line_start = 0
    cursor = 0
    length = len(content)
    while cursor < length:
        char = content[cursor]
        if char == "\r" and content[cursor + 1 : cursor + 2] == "\n":
            ending, width = "\r\n", 2
        elif char in "\r\n":
            ending, width = char, 1
        else:
            cursor += 1
            continue
        if not texts:
            preferred = ending
        texts.append(content[line_start:cursor])
        endings.append(ending)
        cursor += width
        line_start = cursor
    if line_start < length:
        texts.append(content[line_start:])
        endings.append("")
    return texts, endings, preferred


def _require_path(raw: str, line_index: int) -> str:
    path = raw.strip()
    if not path:
        raise ValueError(f"line {line_index}: file marker is missing a path")
    if path != raw:
        raise ValueError(f"line {line_index}: path {raw!r} has leading/trailing whitespace")
    if "\x00" in path:
        raise ValueError(f"line {line_index}: path contains a NUL byte")
    if path.endswith(("/", os.sep)):
        raise ValueError(f"line {line_index}: path {path!r} looks like a directory")
    expanded = os.path.expanduser(path)
    if any(part == ".." for part in Path(expanded).parts):
        raise ValueError(f"line {line_index}: path {path!r} may not contain '..' components")
    return path


def _parse_patch(patch: str) -> list[_Update | _Add | _Delete]:
    if not isinstance(patch, str):
        raise ValueError("patch must be a string")
    text = patch.strip()
    if not text:
        raise ValueError("patch is empty")
    # Codex streams lines split on LF with one trailing CR stripped, so a
    # CRLF-authored patch matches files regardless of their line endings.
    raw_lines = [line[:-1] if line.endswith("\r") else line for line in text.split("\n")]
    if raw_lines[0].strip() != _BEGIN_MARKER:
        raise ValueError(
            f'patch must start with "{_BEGIN_MARKER}" (got {raw_lines[0]!r}); '
            "pass the whole patch verbatim, not a fragment or a fenced block"
        )
    sections: list[_Update | _Add | _Delete] = []
    update: _Update | None = None
    chunk: _Chunk | None = None
    add: _Add | None = None
    chunk_closed = False  # the open chunk saw *** End of File
    environment_id_seen = False
    seen_end = False
    for index, line in enumerate(raw_lines[1:], start=2):
        if seen_end:
            if line.strip():
                raise ValueError(f"line {index}: unexpected content after {_END_MARKER}")
            continue
        # Inside an Update body only trailing whitespace is tolerated on
        # marker lines (leading whitespace would be a context line); between
        # sections markers tolerate whitespace on both sides.
        probe = line.rstrip() if update is not None else line.strip()
        is_last = index == len(raw_lines)
        if probe == _END_MARKER or (is_last and line.strip() == _END_MARKER):
            _close_update(update, index)
            seen_end = True
            update = None
            chunk = None
            add = None
            continue
        if probe.startswith(_ADD_FILE_MARKER):
            _close_update(update, index)
            add = _Add(_require_path(probe[len(_ADD_FILE_MARKER) :], index))
            sections.append(add)
            update = None
            chunk = None
            chunk_closed = False
        elif probe.startswith(_DELETE_FILE_MARKER):
            _close_update(update, index)
            sections.append(_Delete(_require_path(probe[len(_DELETE_FILE_MARKER) :], index)))
            update = None
            chunk = None
            add = None
            chunk_closed = False
        elif probe.startswith(_UPDATE_FILE_MARKER):
            _close_update(update, index)
            update = _Update(_require_path(probe[len(_UPDATE_FILE_MARKER) :], index))
            sections.append(update)
            chunk = None
            add = None
            chunk_closed = False
        elif probe.startswith(_ENVIRONMENT_ID_MARKER):
            if update is not None or add is not None or sections:
                raise ValueError(
                    f"line {index}: {_ENVIRONMENT_ID_MARKER} may only appear "
                    f"right after {_BEGIN_MARKER}"
                )
            if environment_id_seen:
                raise ValueError(
                    f"line {index}: {_ENVIRONMENT_ID_MARKER} may only appear once"
                )
            if not probe[len(_ENVIRONMENT_ID_MARKER) :].strip():
                raise ValueError(f"line {index}: {_ENVIRONMENT_ID_MARKER} cannot be empty")
            environment_id_seen = True
        elif probe.startswith(_MOVE_TO_MARKER):
            if update is None or update.chunks:
                raise ValueError(
                    f"line {index}: {_MOVE_TO_MARKER} must directly follow "
                    f"{_UPDATE_FILE_MARKER} for the file being moved"
                )
            update.move_to = _require_path(probe[len(_MOVE_TO_MARKER) :], index)
        elif probe == _HUNK_MARKER or probe.startswith(_HUNK_CONTEXT_MARKER):
            if add is not None:
                raise ValueError(
                    f"line {index}: hunk marker inside an Add File section "
                    "(Add File bodies take only '+' lines)"
                )
            if update is None:
                raise ValueError(f"line {index}: hunk marker outside an Update File section")
            chunk = _Chunk()
            context = probe[len(_HUNK_MARKER) :]
            if context.startswith(" "):
                # Everything after "@@ " is a seek hint, not a matched line.
                chunk.context = context[1:]
            elif context:
                raise ValueError(
                    f"line {index}: malformed hunk header {line!r} "
                    f'(expected "{_HUNK_MARKER}" or "{_HUNK_MARKER} <context hint>")'
                )
            update.chunks.append(chunk)
            chunk_closed = False
        elif probe == _END_OF_FILE_MARKER:
            if chunk is None:
                raise ValueError(f"line {index}: {_END_OF_FILE_MARKER} outside a hunk")
            chunk.eof_anchor = True
            chunk = None
            chunk_closed = True
        elif add is not None:
            if line.startswith("+"):
                add.lines.append(line[1:])
            elif line == "":
                add.lines.append("")
            else:
                raise ValueError(
                    f"line {index}: Add File body lines must start with '+' (got {line!r})"
                )
        elif update is not None:
            if chunk_closed:
                if not line.strip():
                    continue
                raise ValueError(
                    f"line {index}: unexpected line after {_END_OF_FILE_MARKER} "
                    f"(got {line!r}); start a new @@ hunk or a new section"
                )
            if line == "":
                if chunk is None:
                    continue
                chunk.lines.append(_HunkLine(" ", ""))
            elif line[0] in " +-":
                if chunk is None:
                    chunk = _Chunk()
                    update.chunks.append(chunk)
                chunk.lines.append(_HunkLine(line[0], line[1:]))
            else:
                raise ValueError(
                    f"line {index}: hunk body lines must start with ' ', '-', or '+' "
                    f"(got {line!r})"
                )
        elif line.strip():
            raise ValueError(f"line {index}: unexpected line {line!r}")
    if not seen_end:
        raise ValueError(f'patch is missing its "{_END_MARKER}" trailer')
    if not sections:
        raise ValueError("patch contains no file sections; nothing to apply")
    return sections


def _close_update(update: _Update | None, line_index: int) -> None:
    if update is not None and not update.chunks and update.move_to is None:
        raise ValueError(
            f'line {line_index}: Update File "{update.path}" is empty; every Update '
            "File section needs at least one @@ hunk"
        )


def _validate_updates(sections: list[_Update | _Add | _Delete]) -> None:
    for section in sections:
        if not isinstance(section, _Update):
            continue
        if section.move_to is not None and section.move_to == section.path:
            raise ValueError(f'Update File "{section.path}" moves to itself')


def _target(path: str) -> Path:
    return Path(os.path.expanduser(path))


def _record_written(target: Path) -> None:
    try:
        from rlm.file_guard import record_written
    except ImportError:
        return
    record_written(target)


def _is_protected_settings(target: Path) -> bool:
    try:
        from rlm.file_guard import is_protected_settings_path
    except ImportError:
        return False
    return is_protected_settings_path(str(target))


def _check_protected_settings_write(target: Path, new_content: str, display: str) -> None:
    if not _is_protected_settings(target):
        return
    from rlm.file_guard import check_settings_edit, suppress

    try:
        with suppress():
            current_content = target.read_text(encoding="utf-8")
    except FileNotFoundError:
        current_content = "{}"
    check_settings_edit(str(target), current_content, new_content, display_path=display)


def _check_protected_settings_delete(target: Path, display: str) -> None:
    if _is_protected_settings(target):
        raise PermissionError(f"Refused to delete protected settings file {display}.")


def _read_file_lines(target: Path, display: str) -> _FileLines:
    try:
        raw = target.read_bytes()
    except OSError as error:
        raise ValueError(f"{display}: cannot read file ({error})") from None
    try:
        content = raw.decode("utf-8")
    except UnicodeDecodeError:
        raise ValueError(f"{display}: file is not valid UTF-8") from None
    texts, endings, preferred = _split_lines(content)
    return _FileLines(texts, endings, preferred)


def _seek_context(texts: list[str], context: str, start: int) -> int | None:
    for _, normalize in _MATCH_TIERS:
        needle = normalize(context)
        for pos in range(start, len(texts)):
            if normalize(texts[pos]) == needle:
                return pos
    return None


def _positions(
    texts: list[str],
    pattern: list[str],
    start: int,
    eof_anchor: bool,
    *,
    normalize: Callable[[str], str],
) -> list[int]:
    if len(pattern) > len(texts):
        return []
    expected = [normalize(line) for line in pattern]
    limit = len(texts) - len(pattern)
    positions = []
    for pos in range(start, limit + 1):
        window = [normalize(line) for line in texts[pos : pos + len(pattern)]]
        if window == expected:
            positions.append(pos)
    if eof_anchor:
        positions = [pos for pos in positions if pos + len(pattern) == len(texts)]
    return positions


def _locate(
    file: _FileLines, pattern: list[str], start: int, eof_anchor: bool
) -> tuple[int, int, bool] | None:
    for label, normalize in _MATCH_TIERS:
        positions = _positions(file.texts, pattern, start, eof_anchor, normalize=normalize)
        if len(positions) == 1:
            return positions[0], len(pattern), False
        if len(positions) > 1:
            raise ValueError(
                f"context matches {len(positions)} places{label}; add more surrounding "
                "context lines to make the hunk unambiguous"
            )
    if pattern[-1] == "":
        trimmed = pattern[:-1]
        if not trimmed:
            return None
        for label, normalize in _MATCH_TIERS:
            positions = _positions(file.texts, trimmed, start, eof_anchor, normalize=normalize)
            if len(positions) == 1:
                return positions[0], len(trimmed), True
            if len(positions) > 1:
                raise ValueError(
                    f"context matches {len(positions)} places{label} after dropping the "
                    "trailing empty line; add more surrounding context lines to make "
                    "the hunk unambiguous"
                )
    return None


def _match_chunk(
    file: _FileLines, chunk: _Chunk, start: int, display: str, chunk_index: int
) -> tuple[int, int, bool]:
    hint_position = None
    cursor = start
    if chunk.context is not None:
        hint_position = _seek_context(file.texts, chunk.context, cursor)
        if hint_position is None:
            raise ValueError(
                f"{display} hunk {chunk_index}: context hint {chunk.context!r} not found "
                "in the file"
            )
        cursor = hint_position + 1
    if not chunk.lines:
        return cursor, 0, False
    old = chunk.old_texts
    if not old:
        return len(file.texts), 0, False
    if (
        hint_position is not None
        and _normalize_unicode(old[0]) == _normalize_unicode(chunk.context)
    ):
        # The hunk repeats the hint as its first context line, so the
        # intended occurrence starts on the hint line itself. Searching
        # from there (instead of after it) keeps a repeated hint from
        # silently selecting, or ambiguity-failing on, a later duplicate
        # block.
        cursor = hint_position
    try:
        located = _locate(file, old, cursor, chunk.eof_anchor)
    except ValueError as error:
        raise ValueError(f"{display} hunk {chunk_index}: {error}") from None
    if located is None:
        raise ValueError(
            f"{display} hunk {chunk_index}: context lines not found in the file. "
            "Failing search lines:\n"
            + "\n".join(f"  {i}: {line!r}" for i, line in enumerate(old, start=1))
            + "\nRe-read the file and copy the surrounding lines exactly."
        )
    return located


def _apply_chunks(file: _FileLines, plan: list[tuple[_Chunk, int, int, bool]]) -> str:
    out: list[list[str]] = []
    cursor = 0
    for chunk, position, old_len, dropped in plan:
        for index in range(cursor, position):
            out.append([file.texts[index], file.endings[index]])
        if not chunk.lines or (chunk.added == 0 and chunk.removed == 0):
            for index in range(position, position + old_len):
                out.append([file.texts[index], file.endings[index]])
            cursor = position + old_len
            continue
        context_indices = chunk.context_old_indices()
        context_seen = 0
        emitted: list[list[str]] = []
        sentinel_at: int | None = None
        for line in chunk.replacement:
            old_pos = (
                context_indices[context_seen] if line.op == " " else None
            )
            if line.op == " ":
                context_seen += 1
            if line.op == " " and old_pos is not None and old_pos < old_len:
                emitted.append([file.texts[position + old_pos], file.endings[position + old_pos]])
            else:
                if dropped and line.op == " " and old_pos == old_len:
                    # The trimmed trailing empty context line is the
                    # final-newline sentinel; remember where it lands so only
                    # that entry (never an explicitly added blank line) can
                    # be dropped when nothing follows it.
                    sentinel_at = len(emitted)
                # Added lines (and a context line past the matched old lines,
                # the dropped trailing-newline sentinel) use the preferred one.
                emitted.append([line.text, file.preferred_ending])
        if sentinel_at is not None and sentinel_at == len(emitted) - 1:
            emitted.pop()
        out.extend(emitted)
        cursor = position + old_len
    for index in range(cursor, len(file.texts)):
        out.append([file.texts[index], file.endings[index]])
    # Updates terminate a previously-unterminated last line (Codex behavior),
    # but a change-free update (a pure move, or only no-op hunks) keeps the
    # file byte-identical instead of gaining a terminator.
    if any(chunk.added or chunk.removed for chunk, *_ in plan):
        for line in out:
            if line[1] == "":
                line[1] = file.preferred_ending
    return "".join(text + ending for text, ending in out)


def _is_writable_dir(parent: Path) -> bool:
    try:
        return parent.is_dir() and os.access(parent, os.W_OK)
    except OSError:
        return False


def _parent_of(target: Path) -> Path:
    parent = target.parent
    return parent if str(parent) else Path(".")


def _check_parent_symlinks(parent: Path, display: str) -> None:
    """Refuse symlinked parent components below the working directory.

    Components at or above the working directory are trusted: absolute
    targets legitimately cross OS-level symlinks such as macOS
    ``/tmp -> /private/tmp`` or ``/var -> /private/var``, and a destination
    must behave the same whether it is spelled relatively or absolutely.
    The whole lexical path is walked so an absolute spelling that enters
    the workspace through a trusted alias still has its below-workspace
    components checked. A symlink that resolves into or below the
    workspace is a traversal to refuse; one that resolves to the working
    directory itself merely names it.
    """
    absolute = Path(os.path.abspath(str(parent)))
    anchor = Path(os.path.realpath(os.getcwd()))
    entered = False
    prefix = Path(absolute.parts[0])
    for part in absolute.parts[1:]:
        prefix = prefix / part
        resolved = Path(os.path.realpath(prefix))
        inside = resolved.is_relative_to(anchor)
        if prefix.is_symlink() and (entered or (inside and resolved != anchor)):
            raise ValueError(
                f"{display}: parent {prefix} is a symlink; refusing to patch through symlinks"
            )
        if inside:
            entered = True


def _check_existing_target(target: Path, display: str) -> int:
    if target.is_symlink():
        raise ValueError(f"{display}: target is a symlink; refusing to patch through symlinks")
    _check_parent_symlinks(_parent_of(target), display)
    if not target.exists():
        raise ValueError(f"{display}: file does not exist")
    if not target.is_file():
        raise ValueError(f"{display}: not a regular file")
    parent = _parent_of(target)
    if not _is_writable_dir(parent):
        raise ValueError(f"{display}: parent directory {parent} is not writable")
    try:
        return stat.S_IMODE(target.stat().st_mode)
    except OSError as error:
        raise ValueError(f"{display}: cannot stat file ({error})") from None


def _check_parent_chain(parent: Path, display: str) -> None:
    _check_parent_symlinks(parent, display)
    existing = parent
    while not os.path.lexists(existing):
        next_parent = existing.parent
        if next_parent == existing:
            break
        existing = next_parent
    if not existing.is_dir():
        raise ValueError(f"{display}: parent {existing} is not a directory")
    if not _is_writable_dir(existing):
        raise ValueError(f"{display}: parent directory {existing} is not writable")


def _check_new_target(target: Path, display: str) -> None:
    if os.path.lexists(target):
        raise ValueError(f"{display}: file already exists")
    _check_parent_chain(_parent_of(target), display)


def _new_file_mode() -> int:
    umask = os.umask(0)
    os.umask(umask)
    return 0o666 & ~umask


def _atomic_write(target: Path, content: str, mode: int | None = None) -> None:
    parent = _parent_of(target)
    parent.mkdir(parents=True, exist_ok=True)
    if _is_protected_settings(target):
        from rlm.file_guard import write_checked_text

        write_checked_text(target, content, display_path=str(target))
        return
    data = content.encode("utf-8")
    directory = str(parent)
    # A short, target-independent temp name keeps writes to valid long
    # filenames under the filesystem's NAME_MAX (a prefix built from the
    # target name could push a 255-byte name over the limit).
    handle, temp_name = tempfile.mkstemp(
        prefix=f".ap-{os.getpid()}-", suffix=".tmp", dir=directory
    )
    try:
        with os.fdopen(handle, "wb") as stream:
            stream.write(data)
        os.chmod(temp_name, mode if mode is not None else _new_file_mode())
        os.replace(temp_name, target)
    except BaseException:
        try:
            os.unlink(temp_name)
        except OSError:
            pass
        raise


def _is_ancestor_path(ancestor: str, path: str) -> bool:
    """True when the normalized ``ancestor`` key is a parent of ``path``."""
    if ancestor == path:
        return False
    prefix = ancestor if ancestor.endswith(os.sep) else ancestor + os.sep
    return path.startswith(prefix)


def _collect_plan(sections: list[_Update | _Add | _Delete]) -> None:
    """Refuse patches that touch any path through two sections, or that
    plan two destinations where one is a parent directory of the other."""
    plan: dict[str, tuple[str, str]] = {}
    existing: dict[tuple[int, int], tuple[str, str]] = {}

    def twice(path: str, role: str, other_role: str) -> ValueError:
        return ValueError(
            f'patch touches "{path}" twice ({other_role} and {role}); '
            "use one section per file"
        )

    def claim(path: str, role: str) -> None:
        # realpath canonicalizes symlinked prefixes (an aliased absolute
        # spelling and the real one are the same file), so two sections
        # cannot claim one file through two spellings.
        target = _target(path)
        key = os.path.normcase(os.path.realpath(target))
        for other_key, (other_path, other_role) in plan.items():
            if _is_ancestor_path(other_key, key) or _is_ancestor_path(key, other_key):
                raise ValueError(
                    f'patch touches "{path}" ({role}) and "{other_path}" '
                    f"({other_role}); one path is a parent directory of the "
                    "other, so both cannot be files"
                )
        if key in plan:
            raise twice(path, role, plan[key][1])
        plan[key] = (path, role)
        # Spellings realpath keeps apart can still name one existing file
        # (case variants on a case-insensitive filesystem, hard links).
        try:
            info = target.stat()
        except OSError:
            return
        if not info.st_ino:
            # A zero st_ino means the filesystem reports no file identity.
            return
        identity = (info.st_dev, info.st_ino)
        if identity in existing:
            raise twice(path, role, existing[identity][1])
        existing[identity] = (path, role)

    for section in sections:
        if isinstance(section, _Update):
            claim(section.path, "Update File")
            if section.move_to is not None:
                claim(section.move_to, "Move to")
        elif isinstance(section, _Add):
            claim(section.path, "Add File")
        else:
            claim(section.path, "Delete File")


async def run(patch: str) -> str:
    """Apply a V4A patch (Codex / DeepSeek grammar) with whole-patch preflight.

    The whole patch is parsed and validated — path safety, Add targets
    absent, Update/Delete targets present, and every hunk matching its file
    at exactly one place — before the first byte reaches disk. Hunks are
    matched in four tiers: exact, ignoring trailing whitespace, ignoring
    leading/trailing whitespace, then after Unicode punctuation/space
    normalization; the first tier with any match decides, and more than one
    match there is an ambiguity error. A preflight failure raises
    ``ValueError`` naming the file, hunk index, and failing context lines,
    leaving every file untouched. Each file is then written atomically, but
    a commit-time failure (an OS error while writing) can leave earlier
    files written, so inspect the repository state after it.

    Args:
        patch: The full patch text, starting with ``*** Begin Patch`` and
            ending with ``*** End Patch``. Sections: ``*** Add File:`` (body
            of ``+`` lines), ``*** Delete File:``, and ``*** Update File:``
            with an optional ``*** Move to:`` and one or more ``@@`` hunks
            of `` ``/``-``/``+`` lines (the first hunk may omit ``@@``).
            Text after ``@@ `` is a seek hint, not a matched line. A hunk of
            only ``+`` lines appends at the end of the file;
            ``*** End of File`` anchors a hunk to the file's last line.
            Paths are relative to the working directory (or absolute/``~``),
            must not contain ``..``, and may not be symlinks; missing
            parent directories of Add and Move targets are created.

    Returns:
        A compact summary listing added/updated/moved/deleted files with
        ``+N/-M`` line counts.

    Raises:
        ValueError: On any syntax, path-safety, existence, or hunk-match
            error — during preflight, before anything is written.
    """
    sections = _parse_patch(patch)
    _validate_updates(sections)
    _collect_plan(sections)

    writes: list[_Write] = []
    removals: list[_Removal] = []

    for section in sections:
        if isinstance(section, _Add):
            target = _target(section.path)
            _check_new_target(target, section.path)
            content = "".join(line + "\n" for line in section.lines)
            _check_protected_settings_write(target, content, section.path)
            writes.append(
                _Write(
                    target,
                    content,
                    f"added {section.path} (+{len(section.lines)})",
                    len(section.lines),
                    0,
                )
            )
        elif isinstance(section, _Delete):
            target = _target(section.path)
            _check_protected_settings_delete(target, section.path)
            _check_existing_target(target, section.path)
            try:
                # Count lines from raw bytes so binary and non-UTF-8 files
                # can be deleted; bytes.splitlines splits on the same
                # \r\n / \r / \n endings as _split_lines.
                line_count = len(target.read_bytes().splitlines())
            except OSError as error:
                raise ValueError(f"{section.path}: cannot read file ({error})") from None
            removals.append(
                _Removal(target, f"deleted {section.path} (-{line_count})", line_count)
            )
        else:
            target = _target(section.path)
            mode = _check_existing_target(target, section.path)
            file = _read_file_lines(target, section.path)
            display = f'Update File "{section.path}"'
            plan: list[tuple[_Chunk, int, int, bool]] = []
            cursor = 0
            for chunk_index, chunk in enumerate(section.chunks, start=1):
                position, old_len, dropped = _match_chunk(
                    file, chunk, cursor, display, chunk_index
                )
                plan.append((chunk, position, old_len, dropped))
                cursor = position + old_len
            content = _apply_chunks(file, plan)
            added = sum(chunk.added for chunk in section.chunks)
            removed = sum(chunk.removed for chunk in section.chunks)
            counts = f"(+{added}/-{removed})"
            if section.move_to is None:
                _check_protected_settings_write(target, content, section.path)
                writes.append(
                    _Write(
                        target, content, f"updated {section.path} {counts}", added, removed, mode
                    )
                )
            else:
                _check_protected_settings_delete(target, section.path)
                move_target = _target(section.move_to)
                _check_new_target(move_target, section.move_to)
                _check_protected_settings_write(move_target, content, section.move_to)
                writes.append(
                    _Write(
                        move_target,
                        content,
                        f"moved {section.path} -> {section.move_to} {counts}",
                        added,
                        removed,
                        mode,
                    )
                )
                removals.append(
                    _Removal(target, f"moved away {section.path}", 0, moved_source=True)
                )

    for write in writes:
        _atomic_write(write.target, write.content, write.mode)
        _record_written(write.target)
    for removal in removals:
        os.unlink(removal.target)

    total_files = len(writes) + sum(1 for removal in removals if not removal.moved_source)
    total_added = sum(write.added for write in writes)
    total_removed = sum(write.removed for write in writes) + sum(
        removal.removed for removal in removals
    )
    entries = [write.summary for write in writes] + [
        removal.summary for removal in removals if not removal.moved_source
    ]
    header = (
        f"Applied patch: {total_files} file(s) touched, "
        f"+{total_added}/-{total_removed} lines"
    )
    return "\n".join([header] + [f"  {entry}" for entry in entries])
