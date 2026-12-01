"""Persistent harness-state helpers for Prime Agent's RLM kernel.

The state model is intentionally small: it records prompt notes, memory,
skills, subagent specs, and refinement events in the session-local harness
store by default; pass ``global_=True`` for the cross-session global store.
Execution still belongs to Prime Agent's TypeScript host and the existing
``rlm.spawn`` recursion bridge.
"""

from __future__ import annotations

import contextlib
import copy
import json
import math
import os
import re
import stat
import sys
import time
import unicodedata
from collections.abc import Iterator
from dataclasses import asdict, dataclass, field, fields
from datetime import datetime, timezone
from pathlib import Path
from uuid import uuid4
from typing import Any, Literal

from .factory import check_factory_spec, require_factory_enabled

if sys.platform == "darwin":
    import fcntl

HarnessKind = Literal["prompt", "memory", "skill", "subagent", "factory"]
HarnessScope = Literal["local", "global"]

_DEFAULT_FILE_NAME = "harness_state.json"
_DEFAULT_HARNESS_DIR_NAME = "harness"
_KINDS: tuple[HarnessKind, ...] = ("prompt", "memory", "skill", "subagent", "factory")
_state_cache: dict[tuple[Path, HarnessScope], "HarnessState"] = {}
_LOCK_STALE_AFTER = 10.0
_LOCK_ATTEMPTS = 50
_LOCK_RETRY_INTERVAL = 0.02
_PROCESS_TOKEN = uuid4().hex


def _now() -> str:
    return datetime.now(timezone.utc).isoformat()


def _slug(raw: str, fallback: str) -> str:
    normalized = "".join(ch.lower() if ch.isalnum() else "_" for ch in raw.strip())
    normalized = "_".join(part for part in normalized.split("_") if part)
    return (normalized or fallback)[:80]


_CJK_TERM_CHARS = re.compile(
    r"[\u3040-\u30ff\u3400-\u4dbf\u4e00-\u9fff\uf900-\ufaff\uac00-\ud7af"
    r"\U00020000-\U0002a6df\U0002a700-\U0002b73f\U0002b740-\U0002b81f"
    r"\U0002b820-\U0002ceaf\U0002ceb0-\U0002ebef\U0002ebf0-\U0002ee5f"
    r"\U0002f800-\U0002fa1f\U00030000-\U0003134f\U00031350-\U000323af"
    r"\U000323b0-\U0003347f]"
)


def _harness_query_runs(text: str) -> list[str]:
    """Split lowercase text into word runs.

    Letters, digits, and combining marks of any script share a run;
    punctuation and symbols end it. Runs break only at CJK boundaries:
    accented Latin stays whole (naïve) while spacing-free CJK is cut
    apart from adjacent words it would otherwise swallow (修复login).
    """
    runs: list[str] = []
    run: list[str] = []
    run_is_cjk = False
    for ch in text:
        if unicodedata.category(ch).startswith("M") or ch.isalnum():
            ch_is_cjk = bool(_CJK_TERM_CHARS.match(ch))
            if run and ch_is_cjk != run_is_cjk:
                runs.append("".join(run))
                run = []
            run_is_cjk = ch_is_cjk
            run.append(ch)
        elif run:
            runs.append("".join(run))
            run = []
    if run:
        runs.append("".join(run))
    return runs


def _harness_query_terms(query: str) -> list[str]:
    """Tokenize a search query into lowercase substring terms.

    Letters and digits of every script form terms; punctuation and symbols
    only separate them, so ``worktree?`` never ranks entries by question
    marks. CJK runs carry no spaces between words, so each run becomes
    overlapping bigrams: ``修复登录`` yields ``修复``/``复登``/``登录`` and
    still matches an entry containing ``登录故障``. Each term counts once.
    Minimum lengths stay below the digest builder's four-character cut
    because ``search`` tokenizes explicit queries, not mined conversation:
    three ASCII characters keep real terms (rlm, api, cli), two characters
    keep short words of other scripts (мир), and single characters are
    terms only for CJK, where one character is a word.
    """
    terms: list[str] = []
    seen: set[str] = set()
    for run in _harness_query_runs(query.lower()):
        if _CJK_TERM_CHARS.search(run):
            # Bigrams keep whitespace-free CJK findable without single
            # characters matching too loosely.
            candidates = [run[i : i + 2] for i in range(len(run) - 1)] or [run]
        elif run.isascii():
            candidates = [run] if len(run) >= 3 else []
        else:
            # Other scripts space out words: lone characters match too
            # broadly, so two characters is the floor.
            candidates = [run] if len(run) >= 2 else []
        for term in candidates:
            if term not in seen:
                seen.add(term)
                terms.append(term)
    return terms


def _agent_dir() -> Path:
    raw = (
        os.environ.get("PRIME_AGENT_CODING_AGENT_DIR")
        or os.environ.get("PI_CODING_AGENT_DIR")
        or str(Path.home() / ".prime" / "agent")
    )
    return Path(raw).expanduser().resolve()


def _require_refinements_enabled() -> None:
    """Read the host's global-only master switch, without caching it."""
    try:
        document = json.loads((_agent_dir() / "settings.json").read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return
    value = document.get("harnessRefinements") if isinstance(document, dict) else None
    if value is False:
        raise RuntimeError("Harness refinements are disabled in /settings")


def _require_harness_writable() -> None:
    # A refinement child proposes harness edits in its final message; only its
    # parent commits them, so every store refuses writes in the child's kernel.
    if os.environ.get("RLM_HARNESS_READ_ONLY") == "1":
        raise RuntimeError(
            "Harness writes are refused in a refinement child: put the edits in your "
            "final JSON proposal; your parent applies them."
        )


def _resolve_global_flag(global_: bool = False, extra: dict[str, Any] | None = None) -> bool:
    extra = dict(extra or {})
    if "global" in extra:
        value = extra.pop("global")
        if not isinstance(value, bool):
            raise TypeError(f"global must be a bool, got {type(value).__name__}")
        global_ = value
    if extra:
        unexpected = next(iter(extra))
        raise TypeError(f"unexpected keyword argument {unexpected!r}")
    return bool(global_)


def _strip_scope_prefix(id: str | None, global_: bool) -> tuple[str | None, bool]:
    # overview() displays entries as [local:id]/[global:id]; accept those ids
    # verbatim. A global: prefix routes to the global store unless the caller
    # already forced a scope via global_.
    if isinstance(id, str):
        scope, sep, rest = id.partition(":")
        if sep and rest and scope in ("local", "global"):
            return rest, global_ or scope == "global"
    return id, global_


def _env_dir(name: str) -> str | None:
    # Set-but-empty env values must behave as unset; a bare "" would skip the
    # session-dir fallback and land local writes in the global agent-dir default.
    value = (os.environ.get(name) or "").strip()
    return value or None


def _state_file(state_dir: str | Path | None = None, *, global_: bool = False) -> Path:
    root: str | Path | None = state_dir
    if root is None:
        root = _env_dir("RLM_GLOBAL_HARNESS_STATE_DIR") if global_ else _env_dir("RLM_HARNESS_STATE_DIR")
    if root is None and not global_ and (session_dir := _env_dir("RLM_SESSION_DIR")):
        root = Path(session_dir) / _DEFAULT_HARNESS_DIR_NAME
    if root is None and not global_:
        raise RuntimeError(
            "Local harness state requires RLM_HARNESS_STATE_DIR or RLM_SESSION_DIR. "
            "Use get_harness_state(global_=True) for global state."
        )
    if root:
        return Path(root).expanduser().resolve() / _DEFAULT_FILE_NAME
    return _agent_dir() / _DEFAULT_HARNESS_DIR_NAME / _DEFAULT_FILE_NAME


@dataclass
class HarnessEntry:
    """A reusable prompt, memory, skill, or subagent record."""

    id: str
    kind: HarnessKind
    title: str
    content: str
    path: str = "general"
    scope: HarnessScope = "local"
    reference: dict[str, Any] = field(default_factory=dict)
    arguments: dict[str, Any] = field(default_factory=dict)
    metadata: dict[str, Any] = field(default_factory=dict)
    source: str = "agent"
    created_at: str = field(default_factory=_now)
    updated_at: str = field(default_factory=_now)
    version: int = 1


@dataclass
class RefinementEvent:
    """A recorded online harness-refinement pass."""

    id: str
    trigger: str
    changes: list[str]
    evidence: str = ""
    outcome: str = ""
    created_at: str = field(default_factory=_now)


_ENTRY_FIELDS = {field.name for field in fields(HarnessEntry)}
_REFINEMENT_FIELDS = {field.name for field in fields(RefinementEvent)}


def _validate_python_skill_reference(reference: dict[str, Any] | None, entry_name: str = "") -> dict[str, Any]:
    # Rejections name the entry so the caller can repair the right skill; the
    # suffix keeps the historical message text greppable.
    prefix = f"skill entry {entry_name!r} rejected: " if entry_name else ""

    def reject(message: str) -> None:
        raise ValueError(f"{prefix}{message}")

    if not isinstance(reference, dict):
        reject("skill entries require a Python reference")
    normalized = dict(reference)
    if normalized.get("type") != "python":
        reject("skill reference.type must be 'python'")
    if not any(isinstance(normalized.get(key), str) and normalized[key] for key in ("import", "python_import")):
        reject("skill reference requires a Python import")
    if not any(isinstance(normalized.get(key), str) and normalized[key] for key in ("callable", "call_pattern")):
        reject("skill reference requires a callable or call_pattern")
    return normalized


def _type_name(value: Any) -> str:
    if isinstance(value, list):
        return "a list"
    if value == "":
        return "an empty string"
    return type(value).__name__


def _describe_entry(id: Any, title: Any) -> str:
    """Best available entry name for rejection messages."""
    if isinstance(id, str) and id:
        return id
    if isinstance(title, str) and title:
        return title
    return "<unnamed>"


def _require_text(kind: str, entry_name: str, field: str, value: Any) -> None:
    if not isinstance(value, str) or not value:
        raise ValueError(
            f"{kind} entry {entry_name!r} rejected: {field} must be a non-empty string, got {_type_name(value)}"
        )


def _require_optional_text(kind: str, entry_name: str, field: str, value: Any) -> None:
    if value is not None:
        _require_text(kind, entry_name, field, value)


def _require_optional_record(kind: str, entry_name: str, field: str, value: Any) -> None:
    if value is not None and not isinstance(value, dict):
        raise ValueError(
            f"{kind} entry {entry_name!r} rejected: {field} must be a dict when provided, got {_type_name(value)}"
        )


def _factory_spec_argument(
    dag: Any, machine: Any
) -> "tuple[Any, Literal['dag', 'machine']]":
    """Pick the factory spec payload and its arguments key from the call.

    Supplying both forms at once is an error. A bare ``dag=None,
    machine=None`` passes ``None`` through in the dag slot so the write-time
    validation rejects it with the standard wording.
    """
    if dag is not None and machine is not None:
        raise ValueError("pass either dag or machine, not both")
    if machine is not None:
        return machine, "machine"
    return dag, "dag"


def _validate_factory_arguments(entry_name: str, arguments: dict[str, Any]) -> None:
    """Shared-path dry run for every factory write.

    ``create_factory``/``update_factory`` validate their own spec, but a
    generic ``create``/``update`` (or a refinement edit) writes
    ``arguments`` directly; an invalid spec must never reach the store
    through any writer, so the spec found in ``arguments`` is validated
    here too.
    """
    dag, machine = arguments.get("dag"), arguments.get("machine")
    if dag is not None and machine is not None:
        raise ValueError(f"factory entry {entry_name!r} rejected: pass either dag or machine, not both")
    spec = machine if machine is not None else dag
    if not isinstance(spec, dict):
        raise ValueError(
            f"factory entry {entry_name!r} rejected: factory entries require a dag or machine object in arguments"
        )
    errors = check_factory_spec(spec)
    if errors:
        raise ValueError(f"factory entry {entry_name!r} rejected: {'; '.join(errors)}")


def _validate_entry_shape(
    kind: str,
    entry_id: Any,
    title: Any,
    content: Any,
    *,
    path: Any,
    reference: Any,
    arguments: Any,
    metadata: Any,
    source: Any,
    existing: "HarnessEntry | None",
) -> None:
    """Reject an invalid harness entry before anything is persisted.

    Every create/update/upsert write funnels through here, so a malformed
    entry (content as a list, title as a number) fails with an actionable
    error naming the entry and the field instead of being saved and later
    crashing the host digest that renders every session's system prompt.
    """
    entry_name = _describe_entry(entry_id, title)
    _require_text(kind, entry_name, "id", entry_id)
    _require_text(kind, entry_name, "title", title)
    _require_text(kind, entry_name, "content", content)
    _require_optional_text(kind, entry_name, "path", path)
    _require_optional_record(kind, entry_name, "reference", reference)
    _require_optional_record(kind, entry_name, "arguments", arguments)
    _require_optional_record(kind, entry_name, "metadata", metadata)
    _require_text(kind, entry_name, "source", source)
    if kind == "skill":
        if reference is None:
            # A new skill without a Python reference is invalid; an update that
            # omits it preserves the existing reference instead.
            if existing is None:
                raise ValueError(f"skill entry {entry_name!r} rejected: skill entries require a Python reference")
        else:
            _validate_python_skill_reference(reference, entry_name)
    if kind == "factory":
        # Every factory writer funnels through here, so the opt-in gate and
        # the spec dry run cover them all: create_factory validates, and the
        # generic create/update path (a refinement edit) gets the same
        # treatment. The gate comes first: while `factory.enabled` is off
        # (the default) every factory write refuses with the one disabled
        # message, before any spec work. A
        # NEW factory requires its spec (an arguments-less factory would
        # store an unusable entry that run() later rejects); an update that
        # omits arguments (None) preserves the stored spec and skips
        # validation, exactly like update_skill treats reference.
        require_factory_enabled()
        if arguments is None and existing is None:
            raise ValueError(
                f"factory entry {entry_name!r} rejected: factory entries require a dag or machine object in arguments"
            )
        if arguments is not None:
            _validate_factory_arguments(entry_name, arguments)


def _validate_refinement_event(trigger: Any, changes: Any, *, evidence: Any, outcome: Any) -> None:
    """Reject a refinement event whose persisted shape would break the digest."""
    if not isinstance(trigger, str) or not trigger:
        raise ValueError(f"refinement event rejected: trigger must be a non-empty string, got {_type_name(trigger)}")
    if isinstance(changes, str):
        if not changes:
            raise ValueError("refinement event rejected: changes must be a non-empty string or a list of strings")
    elif isinstance(changes, list):
        if not all(isinstance(change, str) and change for change in changes):
            raise ValueError("refinement event rejected: changes must be a list of non-empty strings")
    else:
        raise ValueError(
            f"refinement event rejected: changes must be a string or a list of strings, got {_type_name(changes)}"
        )
    if not isinstance(evidence, str):
        raise ValueError(f"refinement event rejected: evidence must be a string when provided, got {_type_name(evidence)}")
    if not isinstance(outcome, str):
        raise ValueError(f"refinement event rejected: outcome must be a string when provided, got {_type_name(outcome)}")


class HarnessState:
    """CRUD store for reset-free harness refinement state."""

    def __init__(
        self,
        file_path: str | Path | None = None,
        *,
        in_memory: bool = False,
        scope: HarnessScope = "local",
        local_write_error: str | None = None,
    ):
        # in_memory mode never resolves or touches a path. It is the safe fallback when
        # path resolution itself fails, so constructing it cannot re-raise that error.
        if in_memory:
            self.file_path: Path | None = None
        else:
            self.file_path = (
                Path(file_path).expanduser().resolve()
                if file_path
                else _state_file(global_=(scope == "global"))
            )
        self.scope: HarnessScope = scope
        # When set, local mutations raise instead of vanishing into a volatile
        # store; reads and global_=True delegation keep working.
        self._local_write_error = local_write_error
        self.entries: dict[HarnessKind, dict[str, HarnessEntry]] = {kind: {} for kind in _KINDS}
        self.refinements: list[RefinementEvent] = []
        self._global_target_state_dir: Path | None = None
        # (mtime, size) of the file as of the last load/save, used to detect
        # out-of-process writes (e.g. the host `/refine` command) and avoid
        # clobbering them.
        self._loaded_signature: tuple[int, int] | None = None
        self._held_lock: tuple[Path, str] | None = None
        # The proxy's empty fallback must remain constructible for kernel API
        # introspection while disabled; every actual read/write still checks the gate.
        if not in_memory:
            self.load()

    def _ensure_local_writable(self) -> None:
        _require_refinements_enabled()
        _require_harness_writable()
        if self._local_write_error is not None:
            raise RuntimeError(self._local_write_error)

    def _disk_signature(self) -> tuple[int, int] | None:
        """Cheap on-disk change marker: (mtime_ns, size) of the state file.

        Size joins the mtime so a same-tick rewrite on a coarse-resolution
        filesystem is still noticed when its length differs.
        """
        if self.file_path is None:
            return None
        try:
            info = self.file_path.stat()
        except OSError:
            return None
        return (info.st_mtime_ns, info.st_size)

    def _sync_from_disk(self) -> None:
        """Reload if another process rewrote the state file since we last touched it.

        The kernel keeps a long-lived ``HarnessState`` in memory while the host
        ``/refine`` command rewrites the same file from a separate process. Without
        this guard the next in-kernel ``save()`` would overwrite host edits with a
        stale snapshot. We re-read whenever the on-disk signature (mtime and size)
        no longer matches the one recorded at our last load/save.
        """
        _require_refinements_enabled()
        if self._disk_signature() != self._loaded_signature:
            self.load()

    @staticmethod
    def _owner_dead(recorded: str) -> bool:
        parts = recorded.strip().split(" ")
        if len(parts) != 2 or not parts[1]:
            return True
        try:
            pid = int(parts[0])
        except ValueError:
            return True
        if pid <= 0:
            return True
        try:
            os.kill(pid, 0)
        except ProcessLookupError:
            return True
        except (PermissionError, OSError):
            return False
        return False

    @staticmethod
    def _owner_matches(lock_path: Path, owner: str) -> bool:
        try:
            return (lock_path / "owner").read_text(encoding="utf-8").strip() == owner
        except OSError:
            return False

    def _acquire_lock_dir(self, lock_path: Path) -> str:
        owner = f"{os.getpid()} {_PROCESS_TOKEN}.{uuid4().hex}"
        owner_path = lock_path / "owner"
        for _ in range(_LOCK_ATTEMPTS):
            try:
                os.mkdir(lock_path)
                try:
                    os.chmod(lock_path, 0o700)
                    owner_path.write_text(f"{owner}\n", encoding="utf-8")
                    os.chmod(owner_path, 0o600)
                except OSError:
                    lock_path.rmdir()
                    raise
                return owner
            except FileExistsError:
                try:
                    stale = time.time() - lock_path.stat().st_mtime > _LOCK_STALE_AFTER
                except FileNotFoundError:
                    continue
                if stale:
                    try:
                        recorded = owner_path.read_text(encoding="utf-8")
                    except (OSError, UnicodeError):
                        recorded = None
                    if recorded is None or self._owner_dead(recorded):
                        with contextlib.suppress(FileNotFoundError):
                            owner_path.unlink()
                        with contextlib.suppress(FileNotFoundError):
                            lock_path.rmdir()
                        continue
                time.sleep(_LOCK_RETRY_INTERVAL)
        raise RuntimeError(f"harness state lock not acquired: {lock_path}")

    @contextlib.contextmanager
    def _locked(self) -> Iterator[None]:
        if self.file_path is not None:
            target = Path(os.path.realpath(self.file_path))
            target.parent.mkdir(parents=True, exist_ok=True)
            lock_path = target.with_name(f"{target.name}.lock")
            self._held_lock = (lock_path, self._acquire_lock_dir(lock_path))
        try:
            self._sync_from_disk()
            yield
        finally:
            if self._held_lock is not None:
                lock_path, owner = self._held_lock
                if self._owner_matches(lock_path, owner):
                    (lock_path / "owner").unlink()
                    lock_path.rmdir()
                self._held_lock = None

    def load(self) -> "HarnessState":
        _require_refinements_enabled()
        if self.file_path is None or not self.file_path.exists():
            self._loaded_signature = None
            return self
        signature = self._disk_signature()
        try:
            with self.file_path.open("r", encoding="utf-8") as f:
                data = json.load(f)
        except (OSError, ValueError):
            # A corrupt or unreadable state file must not crash the kernel or block
            # refinement. Treat it as empty; the next save() rewrites it cleanly.
            data = {}
        # json.load returns non-dict types for valid JSON like `null`, `[]`, or a bare
        # string; coerce those to an empty object before attribute access.
        if not isinstance(data, dict):
            data = {}

        entries: dict[HarnessKind, dict[str, HarnessEntry]] = {kind: {} for kind in _KINDS}
        raw_entries = data.get("entries", {})
        if isinstance(raw_entries, dict):
            for kind in _KINDS:
                raw_kind_entries = raw_entries.get(kind, {})
                if not isinstance(raw_kind_entries, dict):
                    continue
                for entry_id, raw_entry in raw_kind_entries.items():
                    if isinstance(raw_entry, dict):
                        entry_data = {key: value for key, value in raw_entry.items() if key in _ENTRY_FIELDS}
                        entry_data["id"] = str(entry_id)
                        entry_data["kind"] = kind
                        if not isinstance(entry_data.get("title"), str) or not isinstance(
                            entry_data.get("content"), str
                        ):
                            continue
                        if not isinstance(entry_data.get("path"), str):
                            entry_data["path"] = "general"
                        if entry_data.get("scope") not in ("local", "global"):
                            entry_data["scope"] = self.scope
                        if not isinstance(entry_data.get("source"), str):
                            entry_data["source"] = "agent"
                        version = entry_data.get("version", 1)
                        if isinstance(version, str):
                            try:
                                version = int(version)
                            except ValueError:
                                version = 1
                        if not isinstance(version, int):
                            version = 1
                        entry_data["version"] = version
                        if not isinstance(entry_data.get("reference"), dict):
                            entry_data["reference"] = {}
                        if not isinstance(entry_data.get("arguments"), dict):
                            entry_data["arguments"] = {}
                        if not isinstance(entry_data.get("metadata"), dict):
                            entry_data["metadata"] = {}
                        entries[kind][str(entry_id)] = HarnessEntry(**entry_data)
        self.entries = entries

        self.refinements = []
        raw_refinements = data.get("refinements", [])
        if isinstance(raw_refinements, list):
            for raw_event in raw_refinements:
                if isinstance(raw_event, dict):
                    event_data = {key: value for key, value in raw_event.items() if key in _REFINEMENT_FIELDS}
                    if not isinstance(event_data.get("id"), str) or not isinstance(
                        event_data.get("trigger"), str
                    ):
                        continue
                    changes = event_data.get("changes")
                    if isinstance(changes, str):
                        event_data["changes"] = [changes]
                    elif isinstance(changes, list):
                        event_data["changes"] = [str(change) for change in changes]
                    elif not isinstance(changes, list):
                        continue
                    self.refinements.append(RefinementEvent(**event_data))
        self._loaded_signature = signature
        return self

    def _global_target(self, global_: bool, extra: dict[str, Any] | None = None) -> "HarnessState | None":
        if not _resolve_global_flag(global_, extra):
            return None
        target = get_harness_state(state_dir=self._global_target_state_dir, global_=True)
        if self.file_path is not None and target.file_path == self.file_path and target.scope == self.scope:
            return None
        return target

    def save(self) -> "HarnessState":
        _require_refinements_enabled()
        if self.file_path is None:
            # in_memory fallback: nothing to persist.
            return self
        if self._held_lock is None:
            raise RuntimeError("harness state lock not acquired")
        self.file_path.parent.mkdir(parents=True, exist_ok=True)
        data = {
            "schema": 1,
            "entries": {
                kind: {entry_id: asdict(entry) for entry_id, entry in records.items()}
                for kind, records in self.entries.items()
            },
            "refinements": [asdict(event) for event in self.refinements],
        }
        # Atomic replace on the real file: aliases survive, readers never see a torn file.
        target_path = Path(os.path.realpath(self.file_path))
        temp_path = target_path.with_name(f"{target_path.name}.{os.getpid()}.{uuid4().hex}.tmp")
        try:
            existing_mode = stat.S_IMODE(os.stat(target_path).st_mode)
        except FileNotFoundError:
            existing_mode = None
        mode = existing_mode if existing_mode is not None else 0o600
        try:
            # Create no looser than the destination; retain the umask for new files.
            descriptor = os.open(temp_path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, mode)
            with os.fdopen(descriptor, "w", encoding="utf-8") as f:
                json.dump(data, f, indent=2, ensure_ascii=False)
                f.flush()
                if sys.platform == "darwin":
                    fcntl.fcntl(descriptor, fcntl.F_FULLFSYNC)
                else:
                    os.fsync(descriptor)
            if existing_mode is not None:
                os.chmod(temp_path, existing_mode)
            lock_path, owner = self._held_lock
            if not self._owner_matches(lock_path, owner):
                raise RuntimeError(f"harness state lock lost: {lock_path}")
            os.replace(temp_path, target_path)
            if os.name == "posix":
                directory_fd = os.open(target_path.parent, os.O_RDONLY)
                try:
                    os.fsync(directory_fd)
                finally:
                    os.close(directory_fd)
        finally:
            temp_path.unlink(missing_ok=True)
        self._loaded_signature = self._disk_signature()
        return self

    def upsert(
        self,
        kind: HarnessKind,
        title: str,
        content: str,
        *,
        id: str | None = None,
        path: str = "general",
        reference: dict[str, Any] | None = None,
        arguments: dict[str, Any] | None = None,
        metadata: dict[str, Any] | None = None,
        source: str = "agent",
        global_: bool = False,
        **kwargs: Any,
    ) -> HarnessEntry:
        id, global_ = _strip_scope_prefix(id, global_)
        if target := self._global_target(global_, kwargs):
            return target.upsert(
                kind,
                title,
                content,
                id=id,
                path=path,
                reference=reference,
                arguments=arguments,
                metadata=metadata,
                source=source,
            )
        self._ensure_local_writable()
        with self._locked():
            return self._upsert(
                kind,
                title,
                content,
                id=id,
                path=path,
                reference=reference,
                arguments=arguments,
                metadata=metadata,
                source=source,
            )

    def _upsert(
        self,
        kind: HarnessKind,
        title: str,
        content: str,
        *,
        id: str | None = None,
        path: str | None = None,
        reference: dict[str, Any] | None = None,
        arguments: dict[str, Any] | None = None,
        metadata: dict[str, Any] | None = None,
        source: str = "agent",
    ) -> HarnessEntry:
        # Caller is responsible for syncing from disk first. create()/update() sync
        # once and then call this directly so their existence check and the write are
        # not separated by a second reload (which could turn create-or-fail into a
        # silent update).
        if kind not in self.entries:
            raise ValueError(f"unknown harness kind {kind!r}; expected one of {_KINDS}")

        # Guard before the id slug and the dict lookup: a non-string title or a
        # non-string id (falsy ids included, which the slug fallback would
        # silently collapse) must fail with a clear rejection, not an
        # AttributeError inside slug normalization or a TypeError from the lookup.
        _require_text(kind, _describe_entry(id, title), "title", title)
        if id is not None:
            _require_text(kind, _describe_entry(id, title), "id", id)
        entry_id = id or _slug(title, kind)
        existing = self.entries[kind].get(entry_id)
        _validate_entry_shape(
            kind,
            entry_id,
            title,
            content,
            path=path,
            reference=reference,
            arguments=arguments,
            metadata=metadata,
            source=source,
            existing=existing,
        )
        if existing:
            existing.title = title
            existing.content = content
            # Preserve path/reference/arguments/metadata when the caller omits them
            # (None) so updating only an entry's title or content does not reset its
            # grouping path or wipe a skill's reference/argument contract. An explicit
            # value (including {}) still overwrites.
            if path is not None:
                existing.path = path
            if reference is not None:
                existing.reference = dict(reference)
            if arguments is not None:
                # Factory specs are deep-copied: the nested dag/machine object
                # is caller-owned, and a later mutation must never change the
                # stored (validated) spec without a write-time dry run.
                existing.arguments = copy.deepcopy(arguments) if kind == "factory" else dict(arguments)
            if metadata is not None:
                existing.metadata = dict(metadata)
            existing.source = source
            existing.updated_at = _now()
            existing.version += 1
            entry = existing
        else:
            entry = HarnessEntry(
                id=entry_id,
                kind=kind,
                title=title,
                content=content,
                path=path if path is not None else "general",
                scope=self.scope,
                reference=dict(reference or {}),
                arguments=copy.deepcopy(arguments or {}) if kind == "factory" else dict(arguments or {}),
                metadata=dict(metadata or {}),
                source=source,
            )
            self.entries[kind][entry_id] = entry
        self.save()
        return entry

    def get(self, kind: HarnessKind, id: str, *, global_: bool = False, **kwargs: Any) -> HarnessEntry | None:
        id, global_ = _strip_scope_prefix(id, global_)
        if target := self._global_target(global_, kwargs):
            return target.get(kind, id)
        self._sync_from_disk()
        if kind not in self.entries:
            raise ValueError(f"unknown harness kind {kind!r}; expected one of {_KINDS}")
        return self.entries[kind].get(id)

    def delete(self, kind: HarnessKind, id: str, *, global_: bool = False, **kwargs: Any) -> bool:
        id, global_ = _strip_scope_prefix(id, global_)
        if target := self._global_target(global_, kwargs):
            return target.delete(kind, id)
        self._ensure_local_writable()
        with self._locked():
            if kind not in self.entries:
                raise ValueError(f"unknown harness kind {kind!r}; expected one of {_KINDS}")
            if id not in self.entries[kind]:
                return False
            del self.entries[kind][id]
            self.save()
            return True

    def list(self, kind: HarnessKind | None = None, *, global_: bool = False, **kwargs: Any) -> list[HarnessEntry]:
        if target := self._global_target(global_, kwargs):
            return target.list(kind)
        self._sync_from_disk()
        kinds = [kind] if kind else list(_KINDS)
        records: list[HarnessEntry] = []
        for current_kind in kinds:
            if current_kind not in self.entries:
                raise ValueError(f"unknown harness kind {current_kind!r}; expected one of {_KINDS}")
            records.extend(self.entries[current_kind].values())
        return sorted(records, key=lambda entry: (entry.kind, entry.path, entry.title, entry.id))

    def create(
        self,
        kind: HarnessKind,
        title: str,
        content: str,
        *,
        id: str | None = None,
        path: str = "general",
        reference: dict[str, Any] | None = None,
        arguments: dict[str, Any] | None = None,
        metadata: dict[str, Any] | None = None,
        source: str = "agent",
        global_: bool = False,
        **kwargs: Any,
    ) -> HarnessEntry:
        id, global_ = _strip_scope_prefix(id, global_)
        if target := self._global_target(global_, kwargs):
            return target.create(
                kind,
                title,
                content,
                id=id,
                path=path,
                reference=reference,
                arguments=arguments,
                metadata=metadata,
                source=source,
            )
        self._ensure_local_writable()
        with self._locked():
            if kind not in self.entries:
                raise ValueError(f"unknown harness kind {kind!r}; expected one of {_KINDS}")
            _require_text(kind, _describe_entry(id, title), "title", title)
            if id is not None:
                _require_text(kind, _describe_entry(id, title), "id", id)
            entry_id = id or _slug(title, kind)
            if entry_id in self.entries[kind]:
                raise ValueError(f"{kind} entry {entry_id!r} already exists")
            return self._upsert(
                kind,
                title,
                content,
                id=entry_id,
                path=path,
                reference=reference,
                arguments=arguments,
                metadata=metadata,
                source=source,
            )

    def update(
        self,
        kind: HarnessKind,
        id: str,
        title: str,
        content: str,
        *,
        path: str | None = None,
        reference: dict[str, Any] | None = None,
        arguments: dict[str, Any] | None = None,
        metadata: dict[str, Any] | None = None,
        source: str = "agent",
        global_: bool = False,
        **kwargs: Any,
    ) -> HarnessEntry:
        id, global_ = _strip_scope_prefix(id, global_)
        if target := self._global_target(global_, kwargs):
            return target.update(
                kind,
                id,
                title,
                content,
                path=path,
                reference=reference,
                arguments=arguments,
                metadata=metadata,
                source=source,
            )
        self._ensure_local_writable()
        with self._locked():
            if kind not in self.entries:
                raise ValueError(f"unknown harness kind {kind!r}; expected one of {_KINDS}")
            _require_text(kind, _describe_entry(id, title), "id", id)
            if id not in self.entries[kind]:
                raise ValueError(f"{kind} entry {id!r} does not exist")
            return self._upsert(
                kind,
                title,
                content,
                id=id,
                path=path,
                reference=reference,
                arguments=arguments,
                metadata=metadata,
                source=source,
            )

    def create_memory(
        self,
        title: str,
        content: str,
        *,
        id: str | None = None,
        path: str = "general",
        metadata: dict[str, Any] | None = None,
        global_: bool = False,
        **kwargs: Any,
    ) -> HarnessEntry:
        return self.create("memory", title, content, id=id, path=path, metadata=metadata, global_=global_, **kwargs)

    def update_memory(
        self,
        id: str,
        title: str,
        content: str,
        *,
        path: str | None = None,
        metadata: dict[str, Any] | None = None,
        global_: bool = False,
        **kwargs: Any,
    ) -> HarnessEntry:
        return self.update("memory", id, title, content, path=path, metadata=metadata, global_=global_, **kwargs)

    def delete_memory(self, id: str, *, global_: bool = False, **kwargs: Any) -> bool:
        return self.delete("memory", id, global_=global_, **kwargs)

    def create_prompt_note(
        self,
        title: str,
        content: str,
        *,
        id: str | None = None,
        path: str = "policy",
        metadata: dict[str, Any] | None = None,
        global_: bool = False,
        **kwargs: Any,
    ) -> HarnessEntry:
        return self.create("prompt", title, content, id=id, path=path, metadata=metadata, global_=global_, **kwargs)

    def update_prompt_note(
        self,
        id: str,
        title: str,
        content: str,
        *,
        path: str | None = None,
        metadata: dict[str, Any] | None = None,
        global_: bool = False,
        **kwargs: Any,
    ) -> HarnessEntry:
        return self.update("prompt", id, title, content, path=path, metadata=metadata, global_=global_, **kwargs)

    def delete_prompt_note(self, id: str, *, global_: bool = False, **kwargs: Any) -> bool:
        return self.delete("prompt", id, global_=global_, **kwargs)

    def create_skill(
        self,
        title: str,
        content: str,
        *,
        id: str | None = None,
        path: str = "general",
        reference: dict[str, Any] | None = None,
        arguments: dict[str, Any] | None = None,
        metadata: dict[str, Any] | None = None,
        global_: bool = False,
        **kwargs: Any,
    ) -> HarnessEntry:
        return self.create(
            "skill",
            title,
            content,
            id=id,
            path=path,
            reference=_validate_python_skill_reference(reference, _describe_entry(id, title)),
            arguments=arguments,
            metadata=metadata,
            global_=global_,
            **kwargs,
        )

    def update_skill(
        self,
        id: str,
        title: str,
        content: str,
        *,
        path: str | None = None,
        reference: dict[str, Any] | None = None,
        arguments: dict[str, Any] | None = None,
        metadata: dict[str, Any] | None = None,
        global_: bool = False,
        **kwargs: Any,
    ) -> HarnessEntry:
        # Only validate a reference when one is supplied; omitting it preserves the
        # existing reference (see _upsert) rather than forcing every title/content-only
        # update to re-send the full Python reference.
        validated_reference = (
            _validate_python_skill_reference(reference, _describe_entry(id, title)) if reference is not None else None
        )
        return self.update(
            "skill",
            id,
            title,
            content,
            path=path,
            reference=validated_reference,
            arguments=arguments,
            metadata=metadata,
            global_=global_,
            **kwargs,
        )

    def delete_skill(self, id: str, *, global_: bool = False, **kwargs: Any) -> bool:
        return self.delete("skill", id, global_=global_, **kwargs)

    def create_subagent(
        self,
        title: str,
        content: str,
        *,
        id: str | None = None,
        path: str = "general",
        metadata: dict[str, Any] | None = None,
        global_: bool = False,
        **kwargs: Any,
    ) -> HarnessEntry:
        return self.create("subagent", title, content, id=id, path=path, metadata=metadata, global_=global_, **kwargs)

    def update_subagent(
        self,
        id: str,
        title: str,
        content: str,
        *,
        path: str | None = None,
        metadata: dict[str, Any] | None = None,
        global_: bool = False,
        **kwargs: Any,
    ) -> HarnessEntry:
        return self.update("subagent", id, title, content, path=path, metadata=metadata, global_=global_, **kwargs)

    def delete_subagent(self, id: str, *, global_: bool = False, **kwargs: Any) -> bool:
        return self.delete("subagent", id, global_=global_, **kwargs)

    def create_factory(
        self,
        title: str,
        content: str,
        *,
        id: str | None = None,
        path: str = "general",
        dag: dict[str, Any] | None = None,
        machine: dict[str, Any] | None = None,
        metadata: dict[str, Any] | None = None,
        global_: bool = False,
        **kwargs: Any,
    ) -> HarnessEntry:
        # The opt-in gate precedes the dry run, so a disabled factory
        # refuses with the one disabled message whatever the spec looks like.
        require_factory_enabled()
        # Write-time dry run: an invalid spec (either form) never reaches the
        # store. The spec is deep-copied before storing: mutating the caller's
        # dict after creation must not change the live entry (a later update
        # that omits both forms would preserve the mutated, unvalidated spec).
        spec, key = _factory_spec_argument(dag, machine)
        errors = check_factory_spec(spec)
        if errors:
            raise ValueError("; ".join(errors))
        return self.create(
            "factory",
            title,
            content,
            id=id,
            path=path,
            arguments={key: copy.deepcopy(spec)},
            metadata=metadata,
            global_=global_,
            **kwargs,
        )

    def update_factory(
        self,
        id: str,
        title: str,
        content: str,
        *,
        path: str | None = None,
        dag: dict[str, Any] | None = None,
        machine: dict[str, Any] | None = None,
        metadata: dict[str, Any] | None = None,
        global_: bool = False,
        **kwargs: Any,
    ) -> HarnessEntry:
        # The opt-in gate precedes the spec and existence checks, so a
        # disabled factory refuses with the one disabled message whatever the
        # update carries.
        require_factory_enabled()
        # Only validate a spec when one is supplied; omitting both preserves the
        # stored arguments (see _upsert) rather than forcing every title/content
        # update to re-send the full spec, exactly like update_skill treats reference.
        if dag is not None or machine is not None:
            spec, key = _factory_spec_argument(dag, machine)
            errors = check_factory_spec(spec)
            if errors:
                raise ValueError("; ".join(errors))
            arguments = {key: copy.deepcopy(spec)}
        else:
            arguments = None
        return self.update(
            "factory",
            id,
            title,
            content,
            path=path,
            arguments=arguments,
            metadata=metadata,
            global_=global_,
            **kwargs,
        )

    def delete_factory(self, id: str, *, global_: bool = False, **kwargs: Any) -> bool:
        return self.delete("factory", id, global_=global_, **kwargs)

    def record_refinement(
        self,
        trigger: str,
        changes: list[str] | str,
        *,
        evidence: str = "",
        outcome: str = "",
        id: str | None = None,
        global_: bool = False,
        **kwargs: Any,
    ) -> RefinementEvent:
        if target := self._global_target(global_, kwargs):
            return target.record_refinement(trigger, changes, evidence=evidence, outcome=outcome, id=id)
        self._ensure_local_writable()
        with self._locked():
            _validate_refinement_event(trigger, changes, evidence=evidence, outcome=outcome)
            if id is not None and (not isinstance(id, str) or not id):
                raise ValueError(
                    f"refinement event rejected: id must be a non-empty string when provided, got {_type_name(id)}"
                )
            event_id = id or f"refine_{len(self.refinements) + 1:04d}"
            normalized_changes = [changes] if isinstance(changes, str) else list(changes)
            event = RefinementEvent(
                id=event_id,
                trigger=trigger,
                changes=normalized_changes,
                evidence=evidence,
                outcome=outcome,
            )
            self.refinements.append(event)
            self.save()
            return event

    def plan_refinement(
        self,
        observation: str,
        *,
        failing_component: str = "",
        next_step: str = "",
    ) -> list[str]:
        target = f" for {failing_component}" if failing_component else ""
        plan = [
            f"Diagnose the repeated failure or opportunity{target}: {observation}",
            "Update the smallest useful prompt note, memory item, skill, or subagent spec.",
            "Run the next action with the changed harness state, then record the outcome.",
        ]
        if next_step:
            plan.append(f"Immediate validation step: {next_step}")
        return plan

    def overview(self, *, max_entries_per_kind: int = 20, global_: bool = False, **kwargs: Any) -> str:
        if target := self._global_target(global_, kwargs):
            return target.overview(max_entries_per_kind=max_entries_per_kind)
        self._sync_from_disk()
        lines = [
            f"Harness state ({self.scope}): {self.file_path}",
            "Call contract: installed Python skills use await <skill_import>(...) or a matching shell CLI; "
            "harness skill entries are Python REPL skills and must include a Python reference plus arguments. "
            "Spawn a subagent spec by composing a concise task prompt and calling "
            "handle = await rlm.spawn('sub-task', name='worker'); admission returns immediately with rlm_child_id, name, session_dir, "
            "and model, never the child's answer. Results arrive only through explicit agent_message replies or "
            "files; children reply with await agent_message.send(message, receiver_role='parent'). Use "
            "await rlm.list_subagents() to recover direct child handles and await agent_message.send(..., "
            "receiver_role='child', receiver_name=handle.name) for follow-ups.",
            "Factory entries declare validated state-machine workflows of subagent states in arguments['machine'] "
            "(the original DAG sugar in arguments['dag'] compiles to machine form): manage them with "
            "create_factory/update_factory/delete_factory (create_factory validates either form at write time); run "
            "them with await rlm.factory.run(\"<id>\"), watch with await rlm.factory.status(run_id), stop with "
            "await rlm.factory.stop(run_id), and resume an escalate-paused run with "
            "await rlm.factory.resume(run_id).",
        ]
        for kind in _KINDS:
            records = self.list(kind)[:max_entries_per_kind]
            lines.append(f"{kind}: {len(self.entries[kind])}")
            for entry in records:
                summary = entry.content.strip().replace("\n", " ")
                if len(summary) > 120:
                    summary = f"{summary[:117]}..."
                argument_summary = ""
                if entry.kind == "skill" and entry.arguments:
                    argument_text = json.dumps(entry.arguments, ensure_ascii=False, sort_keys=True)
                    if len(argument_text) > 120:
                        argument_text = f"{argument_text[:117]}..."
                    argument_summary = f" args={argument_text}"
                reference_summary = ""
                if entry.kind == "skill" and entry.reference:
                    reference_text = json.dumps(entry.reference, ensure_ascii=False, sort_keys=True)
                    if len(reference_text) > 120:
                        reference_text = f"{reference_text[:117]}..."
                    reference_summary = f" ref={reference_text}"
                lines.append(
                    f"  - [{entry.scope}:{entry.id}] {entry.title} ({entry.path}, v{entry.version})"
                    f"{reference_summary}{argument_summary}: {summary}"
                )
            overflow = len(self.entries[kind]) - len(records)
            if overflow > 0:
                lines.append(f"  - +{overflow} more")
        if self.refinements:
            lines.append(f"refinements: {len(self.refinements)}")
            for event in self.refinements[-5:]:
                lines.append(f"  - [{event.id}] {event.trigger}: {', '.join(event.changes)}")
        else:
            lines.append("refinements: 0")
        return "\n".join(lines)

    def search(
        self,
        query: str,
        kind: HarnessKind | None = None,
        limit: int = 10,
        *,
        global_: bool = False,
        **kwargs: Any,
    ) -> list[HarnessEntry]:
        """Return harness entries ranked by weighted term overlap with *query*.

        Terms are scored against an entry's title, content, path, and id;
        matches in more distinct fields count more. Each matched term is
        discounted by its document frequency across the ranked corpus
        (tf-idf style, ``weight * log(1 + N / df)``), so a rare,
        distinctive term outranks terms present in most entries.
        """
        if target := self._global_target(global_, kwargs):
            return target.search(query, kind=kind, limit=limit)
        self._sync_from_disk()
        if not isinstance(query, str):
            raise TypeError(f"query must be str, got {type(query).__name__}")
        if not isinstance(limit, int) or isinstance(limit, bool) or limit < 1:
            raise TypeError("limit must be a positive int")
        terms = _harness_query_terms(query)
        if not terms:
            return []

        entries = self.list(kind, **kwargs) if kind is not None else self.list(None, **kwargs)

        # Document frequency per term over the ranked corpus: a term in
        # every entry weighs log(2), a term in one entry of N weighs
        # log(1 + N), so rare distinctive terms outrank ubiquitous ones.
        matches: dict[str, int] = {term: 0 for term in terms}
        for entry in entries:
            title = entry.title.lower()
            content = entry.content.lower()
            path_and_id = f"{entry.path} {entry.id}".lower()
            for term in terms:
                if term in title or term in content or term in path_and_id:
                    matches[term] += 1
        term_idf = {
            term: math.log(1 + len(entries) / count)
            for term, count in matches.items()
            if count > 0
        }

        def score(entry: HarnessEntry) -> float:
            title = entry.title.lower()
            content = entry.content.lower()
            path_and_id = f"{entry.path} {entry.id}".lower()
            total = 0.0
            for term, idf in term_idf.items():
                fields = (1 if term in title else 0) + (1 if term in content else 0) + (
                    1 if term in path_and_id else 0
                )
                if fields:
                    total += idf * (1 + (fields - 1) * 0.5)
            return total

        def recency(entry: HarnessEntry) -> str:
            return entry.updated_at if isinstance(entry.updated_at, str) else ""

        ranked = sorted(entries, key=lambda e: (score(e), recency(e)), reverse=True)
        ranked = [e for e in ranked if score(e) > 0]
        return ranked[:limit]

    def snapshot(self, *, global_: bool = False, **kwargs: Any) -> dict[str, Any]:
        if target := self._global_target(global_, kwargs):
            return target.snapshot()
        self._sync_from_disk()
        return {
            "file_path": str(self.file_path),
            "scope": self.scope,
            "entries": {
                kind: {entry_id: asdict(entry) for entry_id, entry in records.items()}
                for kind, records in self.entries.items()
            },
            "refinements": [asdict(event) for event in self.refinements],
        }


def get_harness_state(
    state_dir: str | Path | None = None, *, global_: bool = False, **kwargs: Any
) -> HarnessState:
    """Return the cached local harness state, or global when requested."""
    _require_refinements_enabled()
    global_ = _resolve_global_flag(global_, kwargs)
    file_path = _state_file(state_dir, global_=global_)
    scope: HarnessScope = "global" if global_ else "local"
    cache_key = (file_path, scope)
    state = _state_cache.get(cache_key)
    if state is None:
        state = HarnessState(file_path, scope=scope)
        # Recorded at construction only: an instance created from env defaults must
        # keep targeting RLM_GLOBAL_HARNESS_STATE_DIR even when a later explicit
        # state_dir call aliases the same local file. An explicit dir that merely
        # aliases the env resolution must not sandbox later global_=True writes
        # either, so pin only when the explicit dir actually diverges.
        if state_dir is not None:
            try:
                env_file: Path | None = _state_file(global_=global_)
            except RuntimeError:
                env_file = None
            if file_path != env_file:
                state._global_target_state_dir = Path(state_dir).expanduser().resolve()
        _state_cache[cache_key] = state
    # Reacquiring a cached store must observe another process's write to the same
    # file (e.g. the host `/refine` command). The returned object keeps its identity;
    # only its loaded contents refresh, and only when the file actually changed.
    state._sync_from_disk()
    return state


__all__ = [
    "HarnessEntry",
    "HarnessKind",
    "HarnessScope",
    "HarnessState",
    "RefinementEvent",
    "get_harness_state",
]
