from __future__ import annotations

import asyncio
import io
import json
import os
import pickle
import sys
import tempfile
import types
from typing import Any

from .. import file_guard
from . import execute, protocol, state

DEFAULT_SNAPSHOT_MAX_BYTES = 256 * 1024 * 1024
DEFAULT_SNAPSHOT_MAX_VARIABLE_BYTES = 16 * 1024 * 1024

# Plain ASCII, never a pickle start: _restore_state sniffs it to tell v2 framed
# payloads from legacy (single dill-pickled dict) ones.
_SNAPSHOT_MAGIC = b"PRIME-AGENT-KERNEL-SNAPSHOT-V2\n"

# Names the session bootstrap re-creates on every start; never snapshotted.
_ALWAYS_SKIP = {"rlm", "mcp", "bash", "asyncio", "In", "Out", "get_ipython", "exit", "quit", "open"}
# IPython-injected names that may appear in a snapshot payload; never restored.
_RESTORE_SKIP = {"In", "Out", "get_ipython"}

class _SnapshotSizeLimitExceeded(Exception):
    pass


class _CappedWriter:
    def __init__(self, sink: Any, limit: int) -> None:
        self._sink = sink
        self._limit = limit
        self.written = 0

    def write(self, chunk: Any) -> int:
        size = len(chunk)
        if self.written + size > self._limit:
            raise _SnapshotSizeLimitExceeded()
        self._sink.write(chunk)
        self.written += size
        return size


def _read_snapshot_records(fh: Any, max_bytes: int, max_variable_bytes: int) -> dict[str, bytes]:
    """Framing damage is a corrupt snapshot: a restore error, never a partial namespace.
    Length fields are bounds-checked before their reads, so a corrupt header cannot force a huge
    allocation; the writer's own per-record and aggregate caps bound every blob read, so a
    sparse multi-gigabyte file cannot OOM the process either."""
    fh.seek(0, os.SEEK_END)
    size = fh.tell()
    fh.seek(len(_SNAPSHOT_MAGIC))
    records: dict[str, bytes] = {}
    total = 0
    while fh.tell() < size:
        header = fh.read(4)
        if len(header) < 4:
            raise ValueError("truncated snapshot record")
        name_len = int.from_bytes(header, "little")
        if fh.tell() + name_len + 8 > size:
            raise ValueError("truncated snapshot record")
        # The name is bounded by the same aggregate cap as the blobs: a
        # corrupt or sparse snapshot declaring a multi-gigabyte name must
        # fail the cap BEFORE the read allocates it (the same OOM class
        # the blob caps close).
        if name_len > max_bytes:
            raise ValueError("snapshot record name exceeds the aggregate byte cap")
        name = fh.read(name_len)
        raw_len = fh.read(8)
        blob_len = int.from_bytes(raw_len, "little")
        if len(raw_len) < 8 or fh.tell() + blob_len > size:
            raise ValueError("truncated snapshot record")
        if blob_len > max_variable_bytes:
            raise ValueError("snapshot record exceeds the per-variable byte cap")
        total += blob_len
        if total > max_bytes:
            raise ValueError("snapshot payload exceeds the aggregate byte cap")
        blob = fh.read(blob_len)
        if len(blob) < blob_len:
            raise ValueError("truncated snapshot record")
        records[name.decode("utf-8")] = blob
    return records


def _snapshot_state(
    ns: dict[str, Any],
    path: str,
    manifest_path: str,
    max_bytes: int,
    max_variable_bytes: int,
    prune_oversized: bool,
    committed: list[dict[str, Any]] | None = None,
) -> dict[str, Any]:
    import datetime

    try:
        import dill
    except Exception as err:  # noqa: BLE001 - dill is provisioned by the host, not a hard dep
        return {"error": f"dill unavailable: {err}"}
    dill.settings["recurse"] = True

    saved: list[str] = []
    skipped: list[dict[str, str]] = []
    oversized: list[str] = []
    missing = object()

    os.makedirs(os.path.dirname(path) or ".", exist_ok=True)
    temps: list[str] = []

    def stage_temp(target: str, mode: str):
        # Unique same-directory temps: a fixed '.tmp' name could alias the other
        # final path (clobbering it) or collide with a concurrent snapshot.
        fd, name = tempfile.mkstemp(
            dir=os.path.dirname(target) or ".", prefix=os.path.basename(target) + ".", suffix=".tmp"
        )
        temps.append(name)
        try:
            return os.fdopen(fd, mode), name
        except BaseException:
            os.close(fd)  # fdopen never took ownership: the raw fd would leak
            raise

    def discard_temps() -> None:
        for stale in temps:
            try:
                os.remove(stale)
            except OSError:
                pass

    # Stage both temps before replacing anything: any failure up to the first
    # replace leaves the previous payload+manifest pair fully intact.
    stage = "write"
    parked: list[int] = []
    handler_installed = False
    previous = None
    try:
        try:
            if max_bytes < len(_SNAPSHOT_MAGIC):
                # Even the header alone busts the cap: keep the committed-payload <= cap invariant.
                return {"error": "write failed: snapshot exceeds aggregate snapshot size cap"}
            fh, tmp = stage_temp(path, "wb")
            with fh:
                # Single pass: each variable is dill-serialized exactly once, streamed
                # into the staged temp. The record header is charged against the aggregate
                # cap up front, so a completed record can never overflow it (no prefix re-dump).
                total = fh.write(_SNAPSHOT_MAGIC)
                for name in list(ns.keys()):
                    if name.startswith("_") or name in _ALWAYS_SKIP:
                        continue
                    value = ns.get(name, missing)
                    if value is missing:
                        # A background thread deleted the name after the key listing.
                        skipped.append({"name": name, "reason": "deleted during snapshot"})
                        continue
                    try:
                        encoded = name.encode("utf-8")
                    except UnicodeEncodeError as err:
                        # A lone-surrogate name (e.g. "\ud800") cannot ride the
                        # v2 record header; skip it like any other unserializable
                        # name instead of failing the whole snapshot.
                        skipped.append({"name": name, "reason": f"{type(err).__name__}: {execute._safe_str(err)[:200]}"})
                        continue
                    # Record header: 4-byte name length + 8-byte blob length, plus the name itself.
                    budget = max_bytes - total - 12 - len(encoded)
                    # Prune mode measures at the full per-variable cap: only that cap decides
                    # pruned-ness, and the write always re-measures — in-place mutation
                    # defeats any name-based size tracking from an earlier dump.
                    limit = max_variable_bytes if prune_oversized else min(max_variable_bytes, budget)
                    buffer = io.BytesIO()
                    try:
                        dill.dump(value, _CappedWriter(buffer, limit))
                        blob = buffer.getvalue()
                    except _SnapshotSizeLimitExceeded:
                        if not prune_oversized and budget < max_variable_bytes:
                            skipped.append({"name": name, "reason": "exceeds aggregate snapshot size cap"})
                        else:
                            skipped.append({"name": name, "reason": "exceeds per-variable snapshot size cap"})
                            oversized.append(name)
                        continue
                    except Exception as err:  # noqa: BLE001 - one unpicklable name must not abort the snapshot
                        skipped.append({"name": name, "reason": f"{type(err).__name__}: {execute._safe_str(err)[:200]}"})
                        continue
                    if total + 12 + len(encoded) + len(blob) > max_bytes:
                        # Only reachable in prune mode, where the measurement cap ignores the budget.
                        skipped.append({"name": name, "reason": "exceeds aggregate snapshot size cap"})
                        continue
                    fh.write(len(encoded).to_bytes(4, "little"))
                    fh.write(encoded)
                    fh.write(len(blob).to_bytes(8, "little"))
                    fh.write(blob)
                    total += 12 + len(encoded) + len(blob)
                    saved.append(name)
                saved.sort()
                pruned = sorted(name for name in oversized if name in ns) if prune_oversized else []
                manifest = {
                    "version": 1,
                    "savedNames": saved,
                    "skipped": skipped,
                    "pruned": pruned,
                    "bytes": total,
                    "pythonVersion": sys.version.split()[0],
                    "timestamp": datetime.datetime.now(datetime.timezone.utc).isoformat(),
                }
                stage = "manifest write"
                fh, manifest_tmp = stage_temp(manifest_path, "w")
                with fh:
                    json.dump(manifest, fh)
        except BaseException as err:  # noqa: BLE001 - Exception -> error dict, rest propagates
            if not isinstance(err, Exception):
                raise  # e.g. KeyboardInterrupt: clean up (outer finally), then propagate
            return {"error": f"{stage} failed: {err}"}

        # A SIGINT-raised KeyboardInterrupt anywhere from the first commit through the
        # last cleanup removal would desync payload/manifest/namespace or misreport a
        # committed snapshot: park SIGINT until the end; it is consumed, see below.
        previous = state.signal.signal(state.signal.SIGINT, lambda signum, frame: parked.append(signum))
        handler_installed = True
        try:
            os.replace(tmp, path)
        except OSError as err:
            return {"error": f"write failed: {err}"}
        try:
            os.replace(manifest_tmp, manifest_path)
        except OSError as err:
            # Fail before the prune deletions so a bad manifest path never destroys state.
            return {"error": f"manifest write failed: {err}"}
        for name in pruned:
            ns.pop(name, None)
        result = {"saved": saved, "skipped": skipped, "pruned": pruned, "bytes": total}
        # Publish while still parked: a later KeyboardInterrupt into this task finds the committed result (see _handle_state).
        if committed is not None:
            committed.append(result)
    finally:
        # The one guaranteed cleanup point (unique owned names: after a successful
        # commit the renamed temps no longer exist, so this is a no-op). It runs with
        # SIGINT still parked; the nested finally makes the restore the guaranteed
        # last action even when cleanup itself fails.
        try:
            discard_temps()
        finally:
            if handler_installed:
                state.signal.signal(state.signal.SIGINT, previous)
                # The parked SIGINT is consumed, not re-raised: with the manifest committed and
                # the namespace pruned, the destructive snapshot has succeeded, and re-raising
                # would misreport it as failed and risk the host discarding the only copy of
                # the pruned variables. The interrupt targeted this now-complete request.
    return result


def _revive_with_live_globals(
    value: Any,
    ns: dict[str, Any],
    backfill: list[tuple[str, Any]] | None = None,
    memo: dict[int, Any] | None = None,
) -> Any:
    """Rebind restored __main__ callables onto the live namespace, collecting
    names their saved globals carry but ns lacks as backfill for the caller
    to apply at commit (live ns values always win)."""
    import functools

    if memo is None:
        memo = {}
    if id(value) in memo:
        return memo[id(value)]

    def revive(dep: Any) -> Any:
        return _revive_with_live_globals(dep, ns, backfill, memo)

    if isinstance(value, functools.partial):
        # No placeholder memo entry: a partial is immutable, so it could never be patched;
        # every cycle passes through a function, which is memoized before recursing.
        rebuilt = revive(value.func)
        changed = rebuilt is not value.func
        args = []
        keywords = {}
        for arg in value.args:
            revived = revive(arg)
            changed = changed or revived is not arg
            args.append(revived)
        for key, arg in value.keywords.items():
            revived = revive(arg)
            changed = changed or revived is not arg
            keywords[key] = revived
        if not changed:
            # An unchanged partial still carries its original attributes:
            # __main__ callables there would keep frozen snapshot globals, so
            # revive them in place. Memoize first — an attribute can cycle
            # back to this partial.
            memo[id(value)] = value
            value.__dict__.update({key: revive(attr) for key, attr in value.__dict__.items()})
            return value
        rebuilt_partial = functools.partial(rebuilt, *args, **keywords)
        # Memoize before the attribute walk: attributes can hold the partial
        # itself (a self-cycle or mutual partials), and unlike the function
        # branch below there is no outer memo entry yet. Once set, the
        # not-changed fast path also returns the rebuilt one.
        memo[id(value)] = rebuilt_partial
        rebuilt_partial.__dict__.update({key: revive(attr) for key, attr in value.__dict__.items()})
        return rebuilt_partial
    atoms = (int, float, str, bytes, bool, type(None))
    # dill loads __main__.__dict__ by reference, so a saved globals() IS the live ns: never walk it.
    if value is ns:
        return value
    if isinstance(value, (list, dict, set)):
        # Memoized before recursing and revived in place: cycles and identity come for free.
        # Skipping atoms keeps the walk over million-element containers near dill.loads cost.
        memo[id(value)] = value
        if isinstance(value, set):
            # Iterate a snapshot: discard+add during iteration would skip members.
            for item in list(value):
                revived = item if type(item) in atoms else revive(item)
                if revived is not item:
                    value.discard(item)
                    value.add(revived)
        elif isinstance(value, list):
            for key, item in enumerate(value):
                revived = item if type(item) in atoms else revive(item)
                if revived is not item:
                    value[key] = revived
        else:
            # Keys can be __main__ callables too: revive them, or lookups
            # through the dict keep observing frozen globals. The snapshot
            # tolerates the delete+reinsert a rebuilt key needs.
            for key, item in list(value.items()):
                revived = item if type(item) in atoms else revive(item)
                revived_key = key if type(key) in atoms else revive(key)
                if revived_key is not key:
                    del value[key]
                    value[revived_key] = revived
                elif revived is not item:
                    value[key] = revived
        return value
    if type(value) is tuple:
        items = tuple(item if type(item) in atoms else revive(item) for item in value)
        if all(new is old for new, old in zip(items, value)):
            items = value
        return memo.setdefault(id(value), items)
    if type(value) is frozenset:
        # Immutable: rebuild when any member revived (identity equality makes
        # the comparison exact — a rebuilt function never equals the original).
        items = frozenset(item if type(item) in atoms else revive(item) for item in value)
        if items == value:
            items = value
        return memo.setdefault(id(value), items)
    if not isinstance(value, types.FunctionType) or value.__module__ != "__main__":
        return value
    # Defaults and cell contents are revived only after the rebound function is memoized, so a
    # function reachable from its own defaults or closure resolves to it. Cells are revived in
    # place: holders this walk never sees (attribute-held siblings) must keep sharing them.
    rebound = types.FunctionType(value.__code__, ns, value.__name__, None, value.__closure__)
    memo[id(value)] = rebound
    if backfill is not None:
        for name, dep in value.__globals__.items():
            # Snapshots never save _-prefixed or skip-listed names; backfill must not smuggle them past that policy.
            if name in ns or name.startswith("_") or name in _ALWAYS_SKIP or name in _RESTORE_SKIP:
                continue
            backfill.append((name, revive(dep)))
    if value.__defaults__:
        rebound.__defaults__ = tuple(revive(dep) for dep in value.__defaults__)
    if value.__kwdefaults__:
        rebound.__kwdefaults__ = {key: revive(dep) for key, dep in value.__kwdefaults__.items()}
    for cell in value.__closure__ or ():
        if id(cell) in memo:
            continue
        memo[id(cell)] = cell
        try:
            contents = cell.cell_contents
        except ValueError:
            continue
        cell.cell_contents = revive(contents)
    rebound.__doc__ = value.__doc__
    rebound.__dict__.update({key: revive(attr) for key, attr in value.__dict__.items()})
    rebound.__annotations__ = value.__annotations__
    rebound.__qualname__ = value.__qualname__
    rebound.__module__ = value.__module__
    # PEP 695 generics carry their type params here on 3.12+; plain 3.11
    # functions lack the attribute entirely, hence the getattr guard.
    params = getattr(value, "__type_params__", None)
    if params is not None:
        rebound.__type_params__ = params
    return rebound


class _RestoredFileStub(io.IOBase):
    """Closed placeholder for a file handle that a snapshot restore revived.

    Keeps the saved name and mode for inspection; read, write and the other
    I/O calls raise ValueError("I/O operation on closed file.") like any
    closed file. It never touches the path it names.
    """

    def __init__(self, name: Any, mode: Any) -> None:
        super().__init__()
        self.name = name
        self.mode = mode
        self.close()

    def read(self, size: int = -1) -> Any:
        self._checkClosed()

    def write(self, data: Any) -> Any:
        self._checkClosed()

    def __repr__(self) -> str:
        return f"<closed file {self.name!r} mode={self.mode!r} (restored from snapshot)>"


def _snapshot_unpickler(dill: Any) -> type:
    """Unpickler that never reopens a pickled file handle in this kernel.

    dill saves a file object as _create_filehandle(name, mode, ...), and its
    revival reopens name with the saved mode: "w"/"w+" truncate the user's
    file (even for a handle that was closed when saved), "x" fails the name
    when the file exists and creates it when it does not, and a pipe/socket-backed
    file comes back as its raw fd NUMBER, which reopening and closing kills
    for whatever owns that fd now (e.g. the event loop's self-pipe). Raw fd
    records fail just that name; path records revive as a closed stub.
    """
    create_filehandle = dill._dill._create_filehandle

    def stub_filehandle(name: Any, mode: Any, *args: Any) -> Any:
        if isinstance(name, int):
            raise pickle.UnpicklingError(
                f"refusing to reopen raw file descriptor {name} from a snapshot"
            )
        return _RestoredFileStub(name, mode)

    class GuardedUnpickler(dill.Unpickler):
        def find_class(self, module: str, name: str) -> Any:
            target = super().find_class(module, name)
            return stub_filehandle if target is create_filehandle else target

    return GuardedUnpickler


def _restore_state(
    ns: dict[str, Any],
    path: str,
    committed: list[dict[str, Any]] | None = None,
    max_bytes: int | None = None,
    max_variable_bytes: int | None = None,
) -> dict[str, Any]:
    if not os.path.exists(path):
        return {"restored": [], "failed": [], "reason": "snapshot not found"}
    try:
        import dill
    except Exception as err:  # noqa: BLE001
        return {"error": f"dill unavailable: {err}"}
    unpickler = _snapshot_unpickler(dill)
    try:
        with open(path, "rb") as fh:
            if fh.read(len(_SNAPSHOT_MAGIC)) == _SNAPSHOT_MAGIC:
                payload = _read_snapshot_records(
                    fh,
                    max_bytes if max_bytes is not None else DEFAULT_SNAPSHOT_MAX_BYTES,
                    (
                        max_variable_bytes
                        if max_variable_bytes is not None
                        else DEFAULT_SNAPSHOT_MAX_VARIABLE_BYTES
                    ),
                )
            else:
                # Legacy: one dill-pickled dict; old snapshot files must keep restoring.
                fh.seek(0)
                payload = unpickler(fh).load()
    except Exception as err:  # noqa: BLE001 - a corrupt snapshot yields an empty restore
        return {"error": f"load failed: {execute._safe_str(err)}"}
    if not isinstance(payload, dict):
        return {"error": "corrupt snapshot: not a dict"}

    staged: dict[str, Any] = {}
    failed: list[dict[str, str]] = []
    for name, blob in payload.items():
        if name in _RESTORE_SKIP:
            continue
        try:
            staged[name] = unpickler(io.BytesIO(blob)).load()
        except Exception as err:  # noqa: BLE001 - revive every other name regardless
            failed.append({"name": name, "reason": f"{type(err).__name__}: {execute._safe_str(err)[:200]}"})
    # Revive every staged name before parking: a failure must never abort the
    # apply halfway and leave the namespace half old, half new.
    prepared: dict[str, Any] = {}
    backfill: list[tuple[str, Any]] = []
    revive_failed: list[dict[str, str]] = []
    for name, value in staged.items():
        # The backfill entries a name's revival produced merge only if THAT
        # name revives: a failed revival adds nothing (its saved globals
        # would partially restore state the failure report says failed).
        name_backfill: list[tuple[str, Any]] = []
        try:
            prepared[name] = _revive_with_live_globals(value, ns, name_backfill)
        except Exception as err:  # noqa: BLE001 - one broken revival must not abort the restore
            revive_failed.append({"name": name, "reason": f"{type(err).__name__}: {execute._safe_str(err)[:200]}"})
            continue
        backfill.extend(name_backfill)
    result = {"restored": sorted(prepared), "failed": failed + revive_failed}
    # Park SIGINT across the whole apply so it is all-or-nothing; the parked interrupt is consumed by the commit (as in snapshot).
    previous = state.signal.signal(state.signal.SIGINT, lambda signum, frame: None)
    try:
        for name, value in prepared.items():
            ns[name] = value
        for name, value in backfill:
            # prepared names already sit in ns here: a restored value always beats backfill.
            if name not in ns:
                ns[name] = value
        # Publish while still parked: a later KeyboardInterrupt into this task finds the committed result (see _handle_state).
        if committed is not None:
            committed.append(result)
    finally:
        state.signal.signal(state.signal.SIGINT, previous)
    return result


async def _handle_state(req: dict[str, Any], ns: dict[str, Any]) -> None:
    """Run snapshot/restore as an interruptible task and reply in the done event."""
    rid = req["id"]
    committed: list[dict[str, Any]] = []

    async def run() -> dict[str, Any]:
        if req["type"] == "snapshot":
            prune = req.get("prune_oversized", False)
            if not isinstance(prune, bool):
                return {"error": "prune_oversized must be a boolean"}
            for field in ("max_bytes", "max_variable_bytes"):
                # Any present value must be a non-negative int; a JSON null is not a valid way to ask
                # for the default, and a negative cap would prune every user variable from ns.
                if field in req and (
                    isinstance(req[field], bool) or not isinstance(req[field], int) or req[field] < 0
                ):
                    return {"error": f"{field} must be a non-negative integer"}
            # realpath resolves symlinks, so aliased paths cannot silently clobber the payload.
            if os.path.realpath(req["path"]) == os.path.realpath(req["manifest_path"]):
                return {"error": "path and manifest_path must differ"}
            with file_guard.suppress():
                return _snapshot_state(
                    ns,
                    req["path"],
                    req["manifest_path"],
                    req.get("max_bytes", DEFAULT_SNAPSHOT_MAX_BYTES),
                    req.get("max_variable_bytes", DEFAULT_SNAPSHOT_MAX_VARIABLE_BYTES),
                    prune,
                    committed,
                )
        with file_guard.suppress():
            return _restore_state(
                ns,
                req["path"],
                committed,
                req.get("max_bytes", DEFAULT_SNAPSHOT_MAX_BYTES),
                req.get("max_variable_bytes", DEFAULT_SNAPSHOT_MAX_VARIABLE_BYTES),
            )

    assert state._loop is not None
    task = state._loop.create_task(run())
    outcome: tuple[str, Any, dict[str, Any] | None] | None = None
    try:
        outcome = await execute._run_guarded(task, rid)
        interrupted = rid in state._interrupted
        execute._finish_request(rid)  # no post-run repr/drain: close the interrupt window now
    except KeyboardInterrupt:
        # A finishing-targeted SIGINT can raise anywhere between _run_guarded's
        # finally publishing _finishing_rid and _finish_request clearing it; the
        # handler only raises once _finishing_rid is set, so the task is already
        # complete (destructively so for a pruning snapshot). Consume the
        # interrupt and report the task's real outcome; escaping to the backstop
        # would misreport a committed snapshot as failed.
        interrupted = rid in state._interrupted
        execute._finish_request(rid)
        if outcome is None:
            # The KeyboardInterrupt pre-empted _run_guarded's return: recover
            # the completed task's outcome with _run_guarded's failure mapping.
            try:
                outcome = ("ok", task.result(), None)
            except asyncio.CancelledError as exc:
                event = execute._interrupt_event(rid, exc) if interrupted else execute._error_event(rid, exc)
                outcome = ("error", None, event)
            except BaseException as exc:  # noqa: BLE001 - every request failure becomes an error event
                outcome = ("error", None, execute._error_event(rid, exc))
    status, result, error = outcome
    if (
        committed
        and interrupted
        and error is not None
        and error.get("ename") == "KeyboardInterrupt"
    ):
        # Recover only a protocol interrupt that landed after the commit; a user KeyboardInterrupt keeps interrupted reporting.
        status, result, error = "ok", committed[0], None
    if status != "ok":
        reason = "interrupted" if error and error.get("ename") == "KeyboardInterrupt" else (
            f"{error.get('ename')}: {error.get('evalue')}" if error else "failed"
        )
        protocol._send({"event": "done", "id": rid, "status": "error", "reason": reason})
        return
    if "error" in result:
        protocol._send({"event": "done", "id": rid, "status": "error", "reason": result["error"]})
        return
    if req["type"] == "snapshot":
        state._last_snapshot_target = {
            "path": req["path"],
            "manifest_path": req["manifest_path"],
            "max_bytes": req.get("max_bytes", DEFAULT_SNAPSHOT_MAX_BYTES),
            "max_variable_bytes": req.get("max_variable_bytes", DEFAULT_SNAPSHOT_MAX_VARIABLE_BYTES),
        }
    elif not result.get("failed"):
        # A clean restore completion is the factory arm's FIRST release:
        # every saved name revived, so the persisted runs may arm. A
        # partial restore (lost names) leaves them frozen — the resumed
        # namespace is degraded and the runs wait for an explicit
        # command. This replaces the boot-time arm (a kernel booted to
        # read a payload must never collect runs before the read is
        # proven; the first execute below is the other release).
        from ..factory import boot_arm_persisted_runs

        boot_arm_persisted_runs()
    protocol._send({"event": "done", "id": rid, "status": "ok", **result})


def _flush_final_snapshot(ns: dict[str, Any]) -> None:
    """EOF-only best-effort final snapshot before exit.

    The host died without a graceful dispose (crash, SIGKILL, worker exit
    path that skipped `shutdown`), so its debounced snapshots stop at the
    last one. Flush the current namespace to the last-known target so a
    resume revives state up to the EOF instead of up to the debounce.
    Atomic staging (temp + rename) means an interrupted flush leaves the
    previous payload intact, never a torn one.
    """
    target = state._last_snapshot_target
    if target is None:
        return
    try:
        with file_guard.suppress():
            _snapshot_state(
                ns,
                target["path"],
                target["manifest_path"],
                target["max_bytes"],
                target["max_variable_bytes"],
                False,
                None,
            )
    except BaseException:  # noqa: BLE001 - never block or crash the shutdown path
        pass


def _list_names(ns: dict[str, Any]) -> list[str]:
    """User-defined top-level names, filtered like the snapshot."""
    # Non-string keys (globals()[1] = 1) are not user-listable names.
    return sorted(
        name for name in ns if isinstance(name, str) and not name.startswith("_") and name not in _ALWAYS_SKIP
    )


async def _handle_list_names(req: dict[str, Any], ns: dict[str, Any]) -> None:
    protocol._send({"event": "done", "id": req["id"], "status": "ok", "names": _list_names(ns)})
