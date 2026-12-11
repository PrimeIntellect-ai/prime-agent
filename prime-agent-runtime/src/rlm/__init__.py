"""Tiny rlm-compatible kernel shim for Prime Agent."""

from __future__ import annotations

import asyncio
import sys
import types
from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from datetime import datetime
from pathlib import Path
from typing import Any

from .bash import BashHandle, BashResult, BashSnapshot, bash, persistent_shells, _set_completion_notices_wired
from .factory import (
    FACTORY_HELP,
    FactoryEmitError,
    emit_factory_outputs,
    factory_inputs,
    graph_factory,
    resume_factory,
    run_factory,
    status_factory,
    stop_factory,
    watch_factory,
)
from .board import board
from .harness import HarnessEntry, HarnessScope, HarnessState, RefinementEvent, get_harness_state

_NOT_CALLABLE_MESSAGE = "'rlm' is not callable; spawn a child with: handle = await rlm.spawn('sub-task', name='worker')"
_RENAMED_RUN_MESSAGE = "rlm.run was renamed; spawn a child with: handle = await rlm.spawn('sub-task', name='worker')"


@dataclass(frozen=True)
class RLMSpawnHandle:
    rlm_child_id: str
    name: str
    session_dir: Path
    model: str
    notice: str | None = None


@dataclass(frozen=True)
class RLMCreateSessionHandle:
    active_session_id: str
    session_id: str
    name: str
    session_file: Path
    model: str


@dataclass(frozen=True)
class RLMModel:
    provider: str
    id: str
    name: str
    selector: str


@dataclass(frozen=True)
class RLMSubagentActivity:
    kind: str
    tool_name: str | None = None


@dataclass(frozen=True)
class RLMSubagent:
    """One direct child row: `status` is `running` | `paused` (a bot) |
    `completed` | `error` | `cancelled` (a cancelled child keeps its status
    verbatim in the registry row, the TS-era semantics)."""

    rlm_child_id: str
    active_session_id: str | None
    session_id: str | None
    session_name: str
    session_dir: Path
    status: str
    activity: RLMSubagentActivity | None = None
    tool_use_count: int | None = None
    duration_ms: int | None = None
    answer_preview: str | None = None
    replied_since_task: bool | None = None
    progress_note: str | None = None
    label: str | None = None
    last_activity_at: float | None = None
    activity_stale_ms: float | None = None


@dataclass(frozen=True)
class RLMProgressNoteResult:
    accepted: bool
    retry_after_ms: int | None = None


@dataclass(frozen=True)
class RLMMessage:
    """One message of this session's transcript, from `rlm.session.messages()`.

    `index` is the message's position among the messages the same `role` filter
    keeps. `raw` is the stored message (tool calls, thinking, tool-result details).
    """

    index: int
    id: str
    role: str
    text: str
    timestamp: int | None
    raw: dict[str, Any]


@dataclass(frozen=True)
class RLMChildResult:
    """Terminal or in-progress state of one direct child, from `collect()`.

    `answer_text` is the child's full final answer (the settle-binding
    lane, host-bounded); `answer_preview` is the compact roster preview.
    `factory_task_busy` reports factory-only background work separately from
    turn settlement: `None` means the activity was not observed.

    The telemetry fields (`tool_uses`, `duration_ms`, `input_tokens`,
    `output_tokens`, `cost_usd`, `board_posts`) are per-child usage and
    contribution signals for credit assignment and idle-worker pruning;
    each is `None` until the host observed it.
    """

    rlm_child_id: str
    session_name: str | None
    session_dir: Path | None
    status: str
    settled: bool
    answer_preview: str | None
    answer_text: str | None = None
    error: str | None = None
    duration_ms: int | None = None
    tool_uses: int | None = None
    input_tokens: int | None = None
    output_tokens: int | None = None
    cost_usd: float | None = None
    board_posts: int | None = None
    replied_since_task: bool | None = None
    factory_task_busy: bool | None = None


@dataclass(frozen=True)
class RLMInboxMessage:
    """One machine-generated notice waiting in the session inbox.

    `inbox_class` is `bash-done`, `factory-progress`, `agent-message`,
    `child-exited`, `child-failed`, or `heartbeat`; `arrived_at_ms` is
    the epoch-ms arrival time; `sender` is the command for a bash
    completion, the run id for a factory milestone, the agent name for
    an agent message, the child's session name for a child lifecycle
    notice, or the job id for a heartbeat fire; `meta` carries the
    notice's metadata (pid/command/exitCode/exitClass, the run's
    fields, the message id, sender and family relationship, the child's
    status and ids, or the fired heartbeat's job fields).
    """

    id: str
    inbox_class: str
    arrived_at_ms: int
    sender: str | None
    text: str
    meta: dict[str, Any]


@dataclass(frozen=True)
class RLMInboxCount:
    """The inbox snapshot `count()` returns: the waiting count, the oldest
    arrival time, and the per-class breakdown."""

    count: int
    oldest_arrived_at_ms: int | None
    classes: dict[str, int]


def _spawn_handle_from_payload(payload: Any) -> RLMSpawnHandle:
    if not isinstance(payload, dict):
        raise RuntimeError("rlm.spawn returned an invalid spawn handle")
    child_id = payload.get("rlm_child_id")
    name = payload.get("name")
    session_dir = payload.get("session_dir")
    model = payload.get("model")
    if not all(isinstance(value, str) and value for value in (child_id, name, session_dir, model)):
        raise RuntimeError("rlm.spawn returned an invalid spawn handle")
    return RLMSpawnHandle(
        rlm_child_id=child_id,
        name=name,
        session_dir=Path(session_dir),
        model=model,
        notice=payload.get("notice"),
    )


def _create_session_handle_from_payload(payload: Any) -> RLMCreateSessionHandle:
    if not isinstance(payload, dict):
        raise RuntimeError("rlm.create_session returned an invalid payload")
    active_session_id = payload.get("active_session_id")
    session_id = payload.get("session_id")
    name = payload.get("name")
    session_file = payload.get("session_file")
    model = payload.get("model")
    if not all(isinstance(value, str) and value for value in (active_session_id, session_id, name, session_file, model)):
        raise RuntimeError("rlm.create_session returned an invalid payload structure")
    return RLMCreateSessionHandle(
        active_session_id=active_session_id,
        session_id=session_id,
        name=name,
        session_file=Path(session_file),
        model=model,
    )


def _parse_host_reply(request_type: str, reply: dict[str, Any]) -> dict[str, Any]:
    status = reply.get("status")
    if status == "ok":
        return reply["result"]
    if status == "error":
        raise RuntimeError(str(reply.get("error") or f"host request {request_type} failed"))
    raise RuntimeError(f"host request {request_type} returned unexpected status: {status!r}")


async def host_request(request_type: str, payload: dict[str, Any] | None = None) -> dict[str, Any]:
    """Send a typed request to the Prime Agent host and await its reply.

    This is the kernel side of the generic host bridge: Python skills call
    ``await host_request("<type>", {...})`` and the TypeScript host dispatches
    on the type. Raises RuntimeError when the host reports an error or when no
    handler for the type is registered in this session.
    """
    if not isinstance(request_type, str) or not request_type:
        raise TypeError("request_type must be a non-empty str")
    if payload is not None and not isinstance(payload, dict):
        raise TypeError(f"payload must be a dict or None, got {type(payload).__name__}")
    from . import repl

    # request_type goes last so a payload "type" key cannot reroute the request.
    reply = await repl.host_request({**(payload or {}), "type": request_type})
    return _parse_host_reply(request_type, reply)


def host_request_sync(request_type: str, payload: dict[str, Any] | None = None) -> dict[str, Any]:
    """``host_request`` for synchronous callers (harness writes): blocks the
    calling thread until the host replies. Raises RuntimeError when the host
    reports an error or no host is serving."""
    from . import repl

    reply = repl.host_request_sync({**(payload or {}), "type": request_type})
    return _parse_host_reply(request_type, reply)


def emit(data: dict[str, Any]) -> None:
    """Ship one display event (dict of MIME type -> JSON payload) to the host."""
    from . import repl

    repl.emit(data)


async def end_turn() -> dict[str, Any]:
    """End the turn: the sanctioned terminal programmatic call.

    The host marks the calling cell (a task the cell started counts as that
    cell, also when another cell runs beside it), the cell's tool result
    confirms the turn ended, and no further assistant response is streamed
    for the run. A call from a backgrounded cell, or after the calling cell
    finished, raises: its turn already returned. Other tool calls in the
    same message still execute first; the turn ends when the batch's
    end-turn call finishes Ok (one is enough). The turn returns to the user
    while background work keeps running: the remaining jobs keep running
    and their completion notices collect the results. Raises where the host
    does not support the call (a foreign harness): it never silently no-ops.
    """
    from . import repl

    return await host_request("rlm.end_turn", {"cell": repl.current_cell_id()})


async def spawn(
    prompt: str,
    *,
    name: str,
    model: str | None = None,
    thinking: str | None = None,
    subagent_effort: str | None = None,
    cwd: str | None = None,
    kind: str | None = None,
    target: str | None = None,
    github: bool | None = None,
    bots: bool | None = None,
    cpu: int | None = None,
    memory_gb: int | None = None,
) -> RLMSpawnHandle:
    """Spawn a recursive Prime Agent child and return once its task is admitted.

    ``name`` is required and must be unique among siblings.
    ``model`` selects a child with an exact ``provider/model`` selector.
    ``thinking`` sets the child reasoning level (e.g. 'off', 'low', 'medium', 'high');
    defaults to the parent level; levels invalid for the resolved model fail the spawn.
    ``subagent_effort`` ('off' | 'low' | 'medium' | 'high') sets the child's delegation
    effort; when omitted the child inherits the parent's effort stepped down one rung
    (high -> medium -> low -> off).
    ``cwd`` starts the child in that directory (relative to the session cwd); defaults
    to the session cwd.
    ``kind`` selects a dedicated child kind; ``"decision"`` spawns the Decision API
    child (the model comes from the ``decisionModel`` setting).
    ``target`` sets the child placement: 'local' (the default when omitted) or
    'sandbox'. A sandbox target starts a bot: a child in its own Prime sandbox,
    managed by the daemon. It requires the global ``bots.enabled`` opt-in
    (default off): while the setting is off, the daemon refuses the spawn
    before provisioning and tells you to ask the user to run ``/bots on`` or
    set ``bots.enabled`` in the daemon settings.json. Do not change this
    setting yourself. The kwarg is forwarded only when passed, so an omitted
    ``target`` sends the byte-identical wire payload.
    ``github`` (sandbox targets only) turns the bot's GitHub access on or off;
    when omitted, the ``bots.github`` setting decides (default on).
    ``bots`` (sandbox targets only, default false) lets the bot spawn its own
    bots; the owner's daemon injects its sandbox API key through a platform
    header rule, and the bots nest two levels deep.
    ``cpu`` and ``memory_gb`` (sandbox targets only) size the bot's sandbox:
    the vCPU count and the memory in GB. Omitted sizes keep the small safe
    defaults (2 vCPU, 4 GB). The daemon refuses a size above the owner's
    ``bots.maxCpu`` (default 16) or ``bots.maxMemoryGb`` (default 32) caps,
    and a restored bot keeps its recorded size.
    """
    return await _spawn(
        prompt,
        name=name,
        model=model,
        thinking=thinking,
        subagent_effort=subagent_effort,
        cwd=cwd,
        kind=kind,
        target=target,
        github=github,
        bots=bots,
        cpu=cpu,
        memory_gb=memory_gb,
    )


async def _spawn(
    prompt: str,
    *,
    name: str,
    model: str | None = None,
    thinking: str | None = None,
    subagent_effort: str | None = None,
    cwd: str | None = None,
    target: str | None = None,
    factory: dict[str, str] | None = None,
    factory_contract: dict[str, Any] | None = None,
    kind: str | None = None,
    github: bool | None = None,
    bots: bool | None = None,
    cpu: int | None = None,
    memory_gb: int | None = None,
) -> RLMSpawnHandle:
    """``spawn`` plus the factory executor's run tag (``{runId, specId,
    stateId}``), which the host records on the child's ledger spawn edge,
    and the state's output contract, which the child's ``factory.emit``
    checks against."""
    if not isinstance(prompt, str):
        raise TypeError(f"prompt must be str, got {type(prompt).__name__}")
    if target is not None and not isinstance(target, str):
        raise TypeError(f"target must be str, got {type(target).__name__}")
    if github is not None and not isinstance(github, bool):
        raise TypeError(f"github must be bool, got {type(github).__name__}")
    if bots is not None and not isinstance(bots, bool):
        raise TypeError(f"bots must be bool, got {type(bots).__name__}")
    for kwarg, value in (("cpu", cpu), ("memory_gb", memory_gb)):
        if value is not None and (not isinstance(value, int) or isinstance(value, bool)):
            raise TypeError(f"{kwarg} must be int, got {type(value).__name__}")
    kwargs: dict[str, Any] = {"name": name}
    if model is not None:
        kwargs["model"] = model
    if thinking is not None:
        kwargs["thinking"] = thinking
    if subagent_effort is not None:
        kwargs["subagentEffort"] = subagent_effort
    if cwd is not None:
        kwargs["cwd"] = cwd
    if target is not None:
        kwargs["target"] = target
    if factory is not None:
        kwargs["factory"] = factory
    if factory_contract is not None:
        kwargs["factoryContract"] = factory_contract
    if kind is not None:
        kwargs["kind"] = kind
    if github is not None:
        kwargs["github"] = github
    if bots is not None:
        kwargs["bots"] = bots
    if cpu is not None:
        kwargs["cpu"] = cpu
    if memory_gb is not None:
        kwargs["memoryGb"] = memory_gb
    # Wire type stays "rlm.run" so kernels and hosts of different versions stay compatible.
    payload = await host_request("rlm.run", {"prompt": prompt, "kwargs": kwargs})
    handle = _spawn_handle_from_payload(payload)
    if handle.notice:
        print(f"rlm.spawn: {handle.notice}")
    return handle


# The spawn kwargs `spawn_many` specs accept (everything `spawn` takes).
_SPAWN_MANY_KWARGS = frozenset(
    {
        "prompt",
        "name",
        "model",
        "thinking",
        "subagent_effort",
        "cwd",
        "kind",
    }
)

def _validate_spawn_spec(index: int, spec: Mapping[str, Any]) -> None:
    """Preflight one ``spawn_many`` spec's optional kwargs.

    Shape checks only (every optional kwarg is a string when given), so
    an invalid spec fails the whole batch before the first spawn runs.
    Policy stays in the host: thinking levels, name limits, the decision
    child's model, and anything needing the daemon surface from
    ``spawn`` itself.
    """
    for kwarg in ("model", "thinking", "subagent_effort", "cwd", "kind"):
        value = spec.get(kwarg)
        if value is not None and not isinstance(value, str):
            raise TypeError(f"specs[{index}] {kwarg} must be a str")


async def spawn_many(
    specs: Sequence[Mapping[str, Any]],
    *,
    max_concurrency: int = 8,
) -> list[RLMSpawnHandle]:
    """Spawn a fan-out of children from ``specs`` and await every admission.

    Each spec is a mapping with the required ``prompt`` and ``name`` plus
    any ``spawn`` keyword (``model``, ``thinking``, ``cwd``, ``kind``).
    Each spec's shape is validated before the first spawn runs (a
    sequence of mappings, known keys, string fields, and names unique
    within the batch); everything else — thinking levels, name policy,
    model allowlists, live sibling collisions — is validated by the host
    and surfaces from the individual ``spawn`` calls. At most
    ``max_concurrency`` spawns are in flight at once, the returned handles
    keep the input order, and a failed spawn raises (errors are never
    swallowed) after the still-pending spawns are cancelled, so a failure
    never admits further children without returned handles.
    """
    if isinstance(specs, (str, bytes)) or not isinstance(specs, Sequence):
        raise TypeError(f"specs must be a sequence of mappings, got {type(specs).__name__}")
    if (
        not isinstance(max_concurrency, int)
        or isinstance(max_concurrency, bool)
        or max_concurrency < 1
    ):
        raise TypeError("max_concurrency must be an int of at least 1")
    specs = list(specs)
    if not specs:
        raise ValueError("specs must not be empty")
    names: set[str] = set()
    for index, spec in enumerate(specs):
        if not isinstance(spec, Mapping):
            raise TypeError(f"specs[{index}] must be a mapping, got {type(spec).__name__}")
        unknown = set(spec) - _SPAWN_MANY_KWARGS
        if unknown:
            raise TypeError(f"specs[{index}] has unknown spawn kwargs: {sorted(unknown)}")
        if not isinstance(spec.get("prompt"), str):
            raise TypeError(f"specs[{index}] prompt must be str")
        if not isinstance(spec.get("name"), str) or not spec["name"].strip():
            raise TypeError(f"specs[{index}] name must be a non-empty str")
        name = spec["name"].strip()
        _validate_spawn_spec(index, spec)
        if name in names:
            raise ValueError(
                f"specs[{index}] duplicates the spawn name {name!r}; names must be unique within the batch"
            )
        names.add(name)
    semaphore = asyncio.Semaphore(max_concurrency)
    failed = False

    async def spawn_one(spec: Mapping[str, Any]) -> RLMSpawnHandle:
        nonlocal failed
        # The gate reads before and after the semaphore: once one spawn
        # failed, a coroutine still waiting on a slot must not admit
        # another child, and one that just acquired it must not either.
        if failed:
            raise RuntimeError("spawn_many stopped: an earlier spawn failed")
        async with semaphore:
            if failed:
                raise RuntimeError("spawn_many stopped: an earlier spawn failed")
            try:
                return await spawn(**spec)
            except BaseException:
                failed = True
                raise

    tasks = [asyncio.ensure_future(spawn_one(spec)) for spec in specs]
    try:
        # gather keeps the input order and raises the first failure; the
        # spawns already admitted keep running as ordinary children.
        return list(await asyncio.gather(*tasks))
    except BaseException:
        # The first failure stops the batch: every remaining task —
        # semaphore waiters included — is cancelled and awaited, so a
        # failed spawn never leaves later coroutines admitting more
        # `rlm.run` requests without returned handles.
        failed = True
        for task in tasks:
            task.cancel()
        await asyncio.gather(*tasks, return_exceptions=True)
        raise


def _model_from_payload(payload: Any) -> RLMModel:
    if not isinstance(payload, dict):
        raise RuntimeError("rlm.find_models returned an invalid model entry")
    provider = payload.get("provider")
    model_id = payload.get("id")
    name = payload.get("name")
    selector = payload.get("selector")
    if not all(isinstance(value, str) and value for value in (provider, model_id, name, selector)):
        raise RuntimeError("rlm.find_models returned an invalid model entry")
    return RLMModel(provider=provider, id=model_id, name=name, selector=selector)


async def create_session(
    prompt: str,
    name: str | None = None,
    model: str | None = None,
    thinking: str | None = None,
    cwd: str | None = None,
) -> RLMCreateSessionHandle:
    """Create and prompt a resident depth-0 daemon session.

    Only daemon-backed depth-0 sessions support this operation. The optional
    arguments set the session name, model, thinking level, and working directory.
    """
    if not isinstance(prompt, str):
        raise TypeError(f"prompt must be str, got {type(prompt).__name__}")
    kwargs: dict[str, Any] = {}
    if name is not None:
        kwargs["name"] = name
    if model is not None:
        kwargs["model"] = model
    if thinking is not None:
        kwargs["thinking"] = thinking
    if cwd is not None:
        kwargs["cwd"] = cwd
    payload = await host_request("rlm.create_session", {"prompt": prompt, "kwargs": kwargs})
    return _create_session_handle_from_payload(payload)


async def find_models(query: str = "", limit: int = 8) -> list[RLMModel]:
    """Search a bounded list of models backed by active user credentials."""
    if not isinstance(query, str):
        raise TypeError(f"query must be str, got {type(query).__name__}")
    if not isinstance(limit, int):
        raise TypeError(f"limit must be int, got {type(limit).__name__}")
    payload = await host_request("rlm.find_models", {"query": query, "limit": limit})
    models = payload.get("models")
    if not isinstance(models, list):
        raise RuntimeError("rlm.find_models returned an invalid models list")
    return [_model_from_payload(model) for model in models]


def _optional_str_field(payload: dict[str, Any], field: str, operation: str) -> str | None:
    value = payload.get(field)
    if value is None:
        return None
    if not isinstance(value, str):
        raise RuntimeError(f"{operation} entry has invalid {field}")
    return value


def _optional_int_field(payload: dict[str, Any], field: str, operation: str) -> int | None:
    value = payload.get(field)
    if value is None:
        return None
    if not isinstance(value, int) or isinstance(value, bool):
        raise RuntimeError(f"{operation} entry has invalid {field}")
    return value


def _optional_bool_field(payload: dict[str, Any], field: str, operation: str) -> bool | None:
    value = payload.get(field)
    if value is None:
        return None
    if not isinstance(value, bool):
        raise RuntimeError(f"{operation} entry has invalid {field}")
    return value


def _optional_activity_field(payload: dict[str, Any], operation: str) -> RLMSubagentActivity | None:
    value = payload.get("activity")
    if value is None:
        return None
    if not isinstance(value, dict):
        raise RuntimeError(f"{operation} entry has invalid activity")
    kind = value.get("kind")
    if kind not in {"waiting", "writing", "executing"}:
        raise RuntimeError(f"{operation} entry has invalid activity kind")
    tool_name = value.get("tool_name")
    if tool_name is not None and not isinstance(tool_name, str):
        raise RuntimeError(f"{operation} entry has invalid activity tool_name")
    return RLMSubagentActivity(kind=kind, tool_name=tool_name)


def _subagent_from_payload(payload: Any, operation: str = "rlm.list_subagents") -> RLMSubagent:
    if not isinstance(payload, dict):
        raise RuntimeError(f"{operation} returned an invalid subagent entry")
    child_id = payload.get("rlm_child_id")
    active_session_id = payload.get("active_session_id")
    session_id = payload.get("session_id")
    session_name = payload.get("session_name")
    session_dir = payload.get("session_dir")
    status = payload.get("status")
    if not isinstance(child_id, str) or not child_id:
        raise RuntimeError(f"{operation} entry is missing rlm_child_id")
    if active_session_id is not None and not isinstance(active_session_id, str):
        raise RuntimeError(f"{operation} entry has invalid active_session_id")
    if session_id is not None and not isinstance(session_id, str):
        raise RuntimeError(f"{operation} entry has invalid session_id")
    if not isinstance(session_name, str) or not session_name:
        raise RuntimeError(f"{operation} entry is missing session_name")
    if not isinstance(session_dir, str) or not session_dir:
        raise RuntimeError(f"{operation} entry is missing session_dir")
    if status not in {"running", "paused", "completed", "error", "cancelled"}:
        raise RuntimeError(f"{operation} entry has invalid status")
    return RLMSubagent(
        rlm_child_id=child_id,
        active_session_id=active_session_id,
        session_id=session_id,
        session_name=session_name,
        session_dir=Path(session_dir),
        status=status,
        activity=_optional_activity_field(payload, operation),
        tool_use_count=_optional_int_field(payload, "tool_use_count", operation),
        duration_ms=_optional_int_field(payload, "duration_ms", operation),
        answer_preview=_optional_str_field(payload, "answer_preview", operation),
        replied_since_task=_optional_bool_field(payload, "replied_since_task", operation),
        progress_note=_optional_str_field(payload, "progress_note", operation),
        label=_optional_str_field(payload, "label", operation),
        last_activity_at=_optional_int_field(payload, "last_activity_at", operation),
        activity_stale_ms=_optional_int_field(payload, "activity_stale_ms", operation),
    )


async def list_subagents() -> list[RLMSubagent]:
    """List direct RLM children retained by the current parent session."""
    payload = await host_request("rlm.list_subagents")
    entries = payload.get("subagents")
    if not isinstance(entries, list):
        raise RuntimeError("rlm.list_subagents returned an invalid subagents registry")
    return [_subagent_from_payload(entry) for entry in entries]


def _collect_target_selector(target: Any, what: str = "collect target") -> str:
    """Normalize a child selector: spawn handle, subagent row, or a name/id string."""
    if isinstance(target, RLMSpawnHandle):
        return target.rlm_child_id
    if isinstance(target, RLMSubagent):
        return target.rlm_child_id
    if isinstance(target, str) and target.strip():
        return target.strip()
    raise TypeError(
        f"{what} must be RLMSpawnHandle, RLMSubagent, or non-empty str, got {type(target).__name__}"
    )


def _child_result_from_payload(payload: Any) -> RLMChildResult:
    if not isinstance(payload, dict):
        raise RuntimeError("rlm.collect returned an invalid result entry")
    child_id = payload.get("rlm_child_id")
    if not isinstance(child_id, str) or not child_id:
        raise RuntimeError("rlm.collect entry is missing rlm_child_id")
    status = payload.get("status")
    if status not in {"queued", "running", "done", "error", "cancelled"}:
        raise RuntimeError("rlm.collect entry has invalid status")
    settled = payload.get("settled")
    if not isinstance(settled, bool):
        raise RuntimeError("rlm.collect entry has invalid settled flag")

    def _optional_str(field: str) -> str | None:
        value = payload.get(field)
        if value is None:
            return None
        if not isinstance(value, str):
            raise RuntimeError(f"rlm.collect entry has invalid {field}")
        return value

    def _optional_int(field: str) -> int | None:
        value = payload.get(field)
        if value is None:
            return None
        if not isinstance(value, int) or isinstance(value, bool):
            raise RuntimeError(f"rlm.collect entry has invalid {field}")
        return value

    def _optional_float(field: str) -> float | None:
        value = payload.get(field)
        if value is None:
            return None
        if isinstance(value, bool) or not isinstance(value, (int, float)):
            raise RuntimeError(f"rlm.collect entry has invalid {field}")
        return float(value)

    session_dir = _optional_str("session_dir")
    replied = payload.get("replied_since_task")
    if replied is not None and not isinstance(replied, bool):
        raise RuntimeError("rlm.collect entry has invalid replied_since_task")
    factory_task_busy = payload.get("factory_task_busy")
    if factory_task_busy is not None and not isinstance(factory_task_busy, bool):
        raise RuntimeError("rlm.collect entry has invalid factory_task_busy")
    # `tool_uses` renamed the collect envelope's older `tool_use_count`
    # key: a payload from an older host still parses through it.
    tool_uses = _optional_int("tool_uses")
    if tool_uses is None and "tool_uses" not in payload:
        tool_uses = _optional_int("tool_use_count")
    return RLMChildResult(
        rlm_child_id=child_id,
        session_name=_optional_str("session_name"),
        session_dir=Path(session_dir) if session_dir else None,
        status=status,
        settled=settled,
        answer_preview=_optional_str("answer_preview"),
        answer_text=_optional_str("answer_text"),
        error=_optional_str("error"),
        duration_ms=_optional_int("duration_ms"),
        tool_uses=tool_uses,
        input_tokens=_optional_int("input_tokens"),
        output_tokens=_optional_int("output_tokens"),
        cost_usd=_optional_float("cost_usd"),
        board_posts=_optional_int("board_posts"),
        replied_since_task=replied,
        factory_task_busy=factory_task_busy,
    )


async def collect(
    targets: Any = None,
    *,
    timeout_ms: int = 0,
    wait_any: bool = False,
) -> list[RLMChildResult]:
    """Collect typed results from direct RLM children.

    ``targets`` selects children: spawn handles, subagent rows, name strings,
    or a list mixing all three. ``None`` (or an empty list) selects every
    direct child that is not being deleted.

    ``timeout_ms`` bounds the wait for the selected children to settle:
    0 returns a non-blocking snapshot immediately; a positive value blocks
    only this kernel call until the runs settle or the timeout elapses —
    a timeout returns current snapshots, never an error, and the parent
    session is never steered. Completed children keep their result until
    deleted, so a later ``collect`` re-reads them without waiting.

    ``wait_any`` (default False) turns a positive-timeout wait into a
    first-settlement wait: the call returns as soon as ANY selected child
    settles, with the still-running children as live snapshots. It is sent
    to the host only when True, so older hosts stay compatible.
    """
    if not isinstance(timeout_ms, int) or isinstance(timeout_ms, bool) or timeout_ms < 0:
        raise TypeError("timeout_ms must be a non-negative int")
    if not isinstance(wait_any, bool):
        raise TypeError("wait_any must be bool")
    if targets is None:
        selectors: list[str] = []
    elif isinstance(targets, (RLMSpawnHandle, RLMSubagent, str)):
        selectors = [_collect_target_selector(targets)]
    elif isinstance(targets, (list, tuple)):
        selectors = [_collect_target_selector(target) for target in targets]
    else:
        raise TypeError(
            f"targets must be None, a target, or a list of targets, got {type(targets).__name__}"
        )
    request: dict[str, Any] = {"targets": selectors, "timeout_ms": timeout_ms}
    if wait_any:
        request["wait_any"] = True
    payload = await host_request("rlm.collect", request)
    results = payload.get("results")
    if not isinstance(results, list):
        raise RuntimeError("rlm.collect returned an invalid results list")
    return [_child_result_from_payload(entry) for entry in results]


RLM_PROGRESS_NOTE_MAX_LENGTH = 512


async def progress_note(message: str) -> RLMProgressNoteResult:
    """Report brief in-flight progress to the parent orchestrator.

    The note (at most 512 UTF-16 code units, about one per 10 seconds) reaches the
    parent's child snapshots and roster entries without steering the parent
    or requiring an explicit reply. A throttled note returns
    ``accepted=False`` with a ``retry_after_ms`` hint instead of raising.
    """
    if not isinstance(message, str):
        raise TypeError(f"message must be str, got {type(message).__name__}")
    stripped = message.strip()
    if not stripped:
        raise ValueError("message must not be empty")
    # The host measures message.length in UTF-16 code units, so 512 astral
    # characters are 1024 units there and would fail its check after Python
    # accepted them. Measure the stripped message the same way; surrogatepass
    # counts a lone surrogate as one unit, matching the host's length.
    if len(stripped.encode("utf-16-le", "surrogatepass")) // 2 > RLM_PROGRESS_NOTE_MAX_LENGTH:
        raise ValueError(f"message must be at most {RLM_PROGRESS_NOTE_MAX_LENGTH} characters")
    payload = await host_request("rlm.progress.note", {"message": stripped})
    accepted = payload.get("accepted")
    if not isinstance(accepted, bool):
        raise RuntimeError("rlm.progress.note returned an invalid accepted flag")
    retry_after_ms = payload.get("retry_after_ms")
    if retry_after_ms is not None and (not isinstance(retry_after_ms, int) or isinstance(retry_after_ms, bool)):
        raise RuntimeError("rlm.progress.note returned an invalid retry_after_ms")
    return RLMProgressNoteResult(accepted=accepted, retry_after_ms=retry_after_ms)


# Display MIME the host collects into the cell card: one per message a read returned.
_INBOX_MESSAGE_MIME = "application/vnd.prime-agent.inbox-message+json"


def _inbox_message_from_payload(payload: Any) -> RLMInboxMessage:
    if not isinstance(payload, dict):
        raise RuntimeError("rlm.inbox.read returned an invalid message entry")
    message_id = payload.get("id")
    inbox_class = payload.get("class")
    arrived_at_ms = payload.get("arrivedAtMs")
    text = payload.get("text")
    if not isinstance(message_id, str) or not message_id:
        raise RuntimeError("rlm.inbox.read entry is missing id")
    if not isinstance(inbox_class, str) or not inbox_class:
        raise RuntimeError("rlm.inbox.read entry has invalid class")
    if not isinstance(arrived_at_ms, int) or isinstance(arrived_at_ms, bool):
        raise RuntimeError("rlm.inbox.read entry has invalid arrivedAtMs")
    if not isinstance(text, str):
        raise RuntimeError("rlm.inbox.read entry has invalid text")
    sender = payload.get("sender")
    if sender is not None and not isinstance(sender, str):
        raise RuntimeError("rlm.inbox.read entry has invalid sender")
    meta = payload.get("meta")
    if not isinstance(meta, dict):
        raise RuntimeError("rlm.inbox.read entry has invalid meta")
    return RLMInboxMessage(
        id=message_id,
        inbox_class=inbox_class,
        arrived_at_ms=arrived_at_ms,
        sender=sender,
        text=text,
        meta=meta,
    )


async def inbox_read(
    sender: str | None = None,
    inbox_class: str | None = None,
    since_ms: int | None = None,
    before_ms: int | None = None,
) -> list[RLMInboxMessage]:
    """Read and drain the session inbox: the waiting machine-generated
    notices (bash completions, factory milestones, agent messages,
    child lifecycle terminals, heartbeat fires) return in arrival order
    with their arrival time, and the inbox empties. Read messages are gone,
    so assign the result: ``msgs = await rlm.inbox.read()``.

    Every argument narrows the read (ANDed); no argument drains
    everything. ``sender`` matches exactly (a command, a run id, an
    agent name, a child's session name, or a heartbeat job id);
    ``inbox_class`` matches the message class (``bash-done``,
    ``factory-progress``, ``agent-message``, ``child-exited``,
    ``child-failed``, ``heartbeat``); ``since_ms`` is the inclusive
    arrival lower bound and ``before_ms`` the exclusive upper bound
    (epoch milliseconds). Only the matching messages leave the inbox.

    Machine notices accumulate in the daemon-owned inbox instead of
    steering their full rows; a short steering notice announces their
    arrival, and this call is how the agent reads them.
    """
    if sender is not None and (not isinstance(sender, str) or not sender):
        raise TypeError("sender must be a non-empty str or None")
    if inbox_class is not None and (not isinstance(inbox_class, str) or not inbox_class):
        raise TypeError("inbox_class must be a non-empty str or None")
    if since_ms is not None and (not isinstance(since_ms, int) or isinstance(since_ms, bool)):
        raise TypeError("since_ms must be an int or None")
    if before_ms is not None and (not isinstance(before_ms, int) or isinstance(before_ms, bool)):
        raise TypeError("before_ms must be an int or None")
    filter_payload: dict[str, Any] = {}
    if sender is not None:
        filter_payload["sender"] = sender
    if inbox_class is not None:
        filter_payload["class"] = inbox_class
    if since_ms is not None:
        filter_payload["sinceMs"] = since_ms
    if before_ms is not None:
        filter_payload["beforeMs"] = before_ms
    payload = await host_request("rlm.inbox.read", filter_payload)
    messages = payload.get("messages")
    if not isinstance(messages, list):
        raise RuntimeError("rlm.inbox.read returned an invalid messages list")
    read = [_inbox_message_from_payload(entry) for entry in messages]
    for entry in messages:
        emit({_INBOX_MESSAGE_MIME: entry})
    return read


async def inbox_count() -> RLMInboxCount:
    """Count the session inbox's waiting messages without draining them:
    the total, the oldest arrival's epoch-ms time, and the per-class
    breakdown (`bash-done`, `factory-progress`, ...)."""
    payload = await host_request("rlm.inbox.count")
    count = payload.get("count")
    if not isinstance(count, int) or isinstance(count, bool):
        raise RuntimeError("rlm.inbox.count returned an invalid count")
    oldest_arrived_at_ms = payload.get("oldestArrivedAtMs")
    if oldest_arrived_at_ms is not None and (
        not isinstance(oldest_arrived_at_ms, int) or isinstance(oldest_arrived_at_ms, bool)
    ):
        raise RuntimeError("rlm.inbox.count returned an invalid oldestArrivedAtMs")
    classes = payload.get("classes")
    if not isinstance(classes, dict) or not all(
        isinstance(value, int) and not isinstance(value, bool) for value in classes.values()
    ):
        raise RuntimeError("rlm.inbox.count returned an invalid classes breakdown")
    return RLMInboxCount(
        count=count,
        oldest_arrived_at_ms=oldest_arrived_at_ms,
        classes=classes,
    )


async def delete_subagent(target: str | RLMSubagent | RLMSpawnHandle) -> RLMSubagent:
    """Delete one running or retained direct child from the current parent session.

    ``target`` selects the child: the spawn handle returned by ``rlm.spawn``, a
    subagent row from ``list_subagents()``, or a child id/session name string.
    """
    if isinstance(target, RLMSpawnHandle):
        selector = target.rlm_child_id
    elif isinstance(target, RLMSubagent):
        selector = target.rlm_child_id
    elif isinstance(target, str):
        selector = target.strip()
        if not selector:
            raise ValueError("target must not be empty")
    else:
        raise TypeError(
            f"target must be RLMSpawnHandle, RLMSubagent, or str, got {type(target).__name__}"
        )
    payload = await host_request("rlm.delete_subagent", {"target": selector})
    return _subagent_from_payload(payload.get("subagent"), "rlm.delete_subagent")


async def pull_bot_files(
    bot: str | RLMSubagent | RLMSpawnHandle, path: str, dest: str = "."
) -> list[str]:
    """Copy one file or directory out of a bot into ``dest``.

    ``path`` is in the bot (relative paths start in its home directory).
    ``dest`` is a directory inside this session's working directory. Returns
    the written file paths. A path over 256 MiB fails; it is never cut.
    """
    if isinstance(bot, (RLMSpawnHandle, RLMSubagent)):
        bot = bot.rlm_child_id
    payload = await host_request("rlm.pull_bot_files", {"bot": bot, "path": path, "dest": dest})
    return list(payload.get("files") or [])


async def rename(new_name: str, *, session_id: str | RLMSpawnHandle | RLMSubagent | None = None) -> str:
    """Rename this session or one of its direct children.

    Omitting ``session_id`` renames the current session. A spawn handle, a
    ``list_subagents()`` row, or a session id string renames a direct child;
    child names are rejected. Names follow spawn rules, must be unique among
    siblings, and the renamed session sees a transcript notice.
    """
    if not isinstance(new_name, str):
        raise TypeError(f"new_name must be str, got {type(new_name).__name__}")
    payload: dict[str, Any] = {"name": new_name}
    if session_id is not None:
        payload["session_id"] = _collect_target_selector(session_id, "session_id")
    reply = await host_request("rlm.rename", payload)
    name = reply.get("name")
    if not isinstance(name, str):
        raise RuntimeError("rlm.rename returned an invalid name")
    return name


class _HarnessProxy:
    """Resolve the harness state against the current environment on every access.

    Session env vars may be applied after import, so a state bound at import
    time could freeze an env-less resolution. Resolution must never raise (a
    failure inside the kernel namespace would take down the kernel). When the
    local store is genuinely unconfigured (no session env, e.g. --no-session)
    reads see an empty view but local writes raise instructively instead of
    vanishing on kernel exit; any other resolution failure degrades to a shared
    in-memory store until local resolution starts succeeding.
    """

    _fallback: HarnessState | None = None
    _unpersisted: HarnessState | None = None

    def _resolve(self) -> HarnessState:
        try:
            return get_harness_state()
        except RuntimeError as exc:
            if "Local harness state requires" in str(exc):
                if _HarnessProxy._unpersisted is None:
                    _HarnessProxy._unpersisted = HarnessState(
                        in_memory=True,
                        local_write_error=(
                            f"{exc} This session has no persistent local harness store; "
                            "pass global_=True to persist across sessions."
                        ),
                    )
                return _HarnessProxy._unpersisted
            return self._degraded()
        except Exception:  # pragma: no cover - harness access must never raise
            return self._degraded()

    @staticmethod
    def _degraded() -> HarnessState:
        if _HarnessProxy._fallback is None:
            _HarnessProxy._fallback = HarnessState(in_memory=True)
        return _HarnessProxy._fallback

    def __getattr__(self, name: str) -> Any:
        return getattr(self._resolve(), name)

    def __dir__(self) -> list[str]:
        return sorted({*super().__dir__(), *(name for name in dir(self._resolve()) if not name.startswith("_"))})

    def __repr__(self) -> str:
        return repr(self._resolve())


_harness_state = _HarnessProxy()


class _RLMInboxNamespace:
    """The session inbox of machine-generated notices:
    ``msgs = await rlm.inbox.read()`` drains and returns the waiting messages
    (optionally narrowed by sender, inbox_class, and arrival window); read
    messages are gone, so assign the result; ``await rlm.inbox.count()``
    counts them without draining.
    """

    async def read(
        self,
        sender: str | None = None,
        inbox_class: str | None = None,
        since_ms: int | None = None,
        before_ms: int | None = None,
    ) -> list[RLMInboxMessage]:
        return await inbox_read(
            sender=sender,
            inbox_class=inbox_class,
            since_ms=since_ms,
            before_ms=before_ms,
        )

    async def count(self) -> RLMInboxCount:
        return await inbox_count()


class _RLMFactoryNamespace:
    """Run stored state-machine factories: rlm.factory.run/status/stop/resume,
    plus graph/watch for live monitoring.

    ``run('<spec_id>')`` validates a stored factory entry (machine form, or
    dag sugar that compiles to one), enters the entry states up to the
    spec's max_parallel, and returns immediately; a kernel asyncio task
    continues the run (nonblocking control loop). Runs live in kernel
    memory only; children stay supervisor-owned. Every call is async, so
    always await it: ``await rlm.factory.run('<id>')``.

    When no stored entry carries the id, ``run`` falls back to the machine
    library: the bundled seeds ship inside the runtime (the personal
    library lives under the agent dir), and the template runs directly
    without creating a harness entry:
    ``await rlm.factory.run('review-sweep')``.
    ``prime-agent factory list | import | export`` manages the library (a
    broken machine names its exact errors; a missing one lists what the
    library has).

    ``graph()`` returns the machine structure fused with live runtime state
    (``status()``'s data plus the static graph): pass a live run id for one
    run's snapshot, a stored spec id for the static structure, or nothing
    for every live run. ``watch('<run_id>', timeout)`` blocks until the
    run's state/instance shape changes or the timeout elapses (bounded),
    then returns the same snapshot with ``changed`` — an agent can stream
    progress and drive orchestration programmatically, and the emitted
    graph model renders as ASCII or genuine Mermaid from one shape.

    The factory is opt-in: while the ``factory.enabled`` setting is off (the
    default; the user turns it on with ``/factory on``), every call above
    refuses with one clean message and only ``help()`` answers, so the
    guide stays readable before opting in.

    ``help()`` returns the full embedded authoring reference and API guide
    (states, ports, guards, joins, foreach, budgets, the machine library,
    and the API with worked examples): ``rlm.factory.help()``.
    """

    async def run(
        self, spec_id: str, *, name: str | None = None, params: dict[str, Any] | None = None
    ) -> dict[str, Any]:
        return await run_factory(spec_id, name=name, params=params)

    async def status(self, run_id: str) -> dict[str, Any]:
        return await status_factory(run_id)

    async def stop(self, run_id: str) -> dict[str, Any]:
        return await stop_factory(run_id)

    async def resume(self, run_id: str) -> dict[str, Any]:
        return await resume_factory(run_id)

    async def graph(self, ref: str | None = None) -> dict[str, Any]:
        return graph_factory(ref)

    async def watch(self, run_id: str, timeout: float = 0.0) -> dict[str, Any]:
        return await watch_factory(run_id, timeout)

    async def emit(self, /, **outputs: Any) -> dict[str, Any]:
        """Hand this factory child's outputs back: ``await
        rlm.factory.emit(verdict={...})``. A wrong value raises
        ``FactoryEmitError`` naming the field; fix it and call again."""
        return await emit_factory_outputs(outputs)

    async def inputs(self) -> dict[str, Any]:
        """This factory child's bound inputs (and the machine's params) as values."""
        return await factory_inputs()

    def help(self) -> str:
        """Return the embedded factory authoring reference and API guide."""
        return FACTORY_HELP


# Display MIME the host collects into the cell card's transcript row: one per read.
_TRANSCRIPT_READ_MIME = "application/vnd.prime-agent.transcript-read+json"


def _message_text(message: dict[str, Any]) -> str:
    role = message["role"]
    if role in ("compactionSummary", "branchSummary"):
        return message.get("summary", "")
    if role == "bashExecution":
        return "\n".join(part for part in (message.get("command"), message.get("output")) if part)
    content = message.get("content")
    if isinstance(content, str):
        return content
    return "\n".join(block["text"] for block in content or [] if block.get("type") == "text")


def _message_timestamp(message: dict[str, Any]) -> int | None:
    value = message.get("timestamp")
    if isinstance(value, str):
        # Custom rows carry their row's ISO time; every other row carries epoch ms.
        return round(datetime.fromisoformat(value).timestamp() * 1000)
    return None if value is None else int(value)


def _roles(role: str | tuple[str, ...]) -> list[str]:
    return [role] if isinstance(role, str) else list(role)


class _RLMSessionNamespace:
    """A session's transcript as data: ``await rlm.session.messages()``."""

    async def messages(
        self,
        start: int = -10,
        limit: int = 10,
        *,
        role: str | tuple[str, ...] = "*",
        agent: str | RLMSpawnHandle | RLMSubagent | None = None,
    ) -> list[RLMMessage]:
        """Return ``rows[start:][:limit]`` of a session's transcript on the active branch.

        ``rows`` are the messages whose role matches ``role`` (an fnmatch glob or a
        tuple of globs), oldest first, including the messages compaction summarized
        away (each compaction appears in place as a ``compactionSummary`` message).
        ``start`` counts from the end when negative. Each message's ``index`` is its
        position in ``rows``. ``agent`` reads a nuclear-family member's transcript
        instead of this session's: a name, child id, session id, spawn handle, or
        ``list_subagents()`` row.
        """
        if limit < 0:
            raise ValueError("limit must not be negative")
        roles = _roles(role)
        reply = await _read_transcript(start, limit, roles, agent)
        messages = [
            RLMMessage(
                index=row["index"],
                id=row["id"],
                role=row["message"]["role"],
                text=_message_text(row["message"]),
                timestamp=_message_timestamp(row["message"]),
                raw=row["message"],
            )
            for row in reply["messages"]
        ]
        first = messages[0].index if messages else None
        read = {"returned": len(messages), "first": first, "total": reply["total"], "roles": roles}
        if agent is not None:
            read["agent"] = reply["agent"]
        emit({_TRANSCRIPT_READ_MIME: read})
        return messages

    async def count(
        self,
        role: str | tuple[str, ...] = "*",
        *,
        agent: str | RLMSpawnHandle | RLMSubagent | None = None,
    ) -> int:
        """Return how many messages of the transcript match ``role`` (``agent`` as in ``messages``)."""
        reply = await _read_transcript(0, 0, _roles(role), agent)
        return reply["total"]


async def _read_transcript(
    start: int, limit: int, roles: list[str], agent: str | RLMSpawnHandle | RLMSubagent | None
) -> dict[str, Any]:
    request = {"start": start, "limit": limit, "roles": roles}
    if agent is None:
        return await host_request("rlm.session.messages", request)
    target = _collect_target_selector(agent, "agent")
    return await host_request("agent_observe.session_messages", {**request, "target": target})


class _RLMNamespace:
    harness = _harness_state
    session = _RLMSessionNamespace()
    get_harness_state = staticmethod(get_harness_state)

    async def spawn(
        self,
        prompt: str,
        *,
        name: str,
        model: str | None = None,
        thinking: str | None = None,
        cwd: str | None = None,
        kind: str | None = None,
        target: str | None = None,
        github: bool | None = None,
        bots: bool | None = None,
        cpu: int | None = None,
        memory_gb: int | None = None,
    ) -> RLMSpawnHandle:
        return await spawn(
            prompt,
            name=name,
            model=model,
            thinking=thinking,
            cwd=cwd,
            kind=kind,
            target=target,
            github=github,
            bots=bots,
            cpu=cpu,
            memory_gb=memory_gb,
        )

    async def create_session(
        self,
        prompt: str,
        name: str | None = None,
        model: str | None = None,
        thinking: str | None = None,
        cwd: str | None = None,
    ) -> RLMCreateSessionHandle:
        return await create_session(prompt, name=name, model=model, thinking=thinking, cwd=cwd)

    async def find_models(self, query: str = "", limit: int = 8) -> list[RLMModel]:
        return await find_models(query, limit)

    async def list_subagents(self) -> list[RLMSubagent]:
        return await list_subagents()

    async def progress_note(self, message: str) -> RLMProgressNoteResult:
        return await progress_note(message)

    async def delete_subagent(self, target: str | RLMSubagent | RLMSpawnHandle) -> RLMSubagent:
        return await delete_subagent(target)

    async def pull_bot_files(
        self, bot: str | RLMSubagent | RLMSpawnHandle, path: str, dest: str = "."
    ) -> list[str]:
        return await pull_bot_files(bot, path, dest)

    async def rename(
        self,
        new_name: str,
        *,
        session_id: str | RLMSpawnHandle | RLMSubagent | None = None,
    ) -> str:
        return await rename(new_name, session_id=session_id)

    async def collect(
        self, targets: Any = None, *, timeout_ms: int = 0, wait_any: bool = False
    ) -> list[RLMChildResult]:
        return await collect(targets, timeout_ms=timeout_ms, wait_any=wait_any)

    async def spawn_many(
        self, specs: Sequence[Mapping[str, Any]], *, max_concurrency: int = 8
    ) -> list[RLMSpawnHandle]:
        return await spawn_many(specs, max_concurrency=max_concurrency)

    async def end_turn(self) -> dict[str, Any]:
        return await end_turn()

    factory = _RLMFactoryNamespace()
    inbox = _RLMInboxNamespace()
    board = board

    def __call__(self, *args: Any, **kwargs: Any) -> Any:
        raise TypeError(_NOT_CALLABLE_MESSAGE)

    # AttributeError keeps hasattr() semantics intact while still naming the replacement.
    def __getattr__(self, name: str) -> Any:
        if name == "run":
            raise AttributeError(_RENAMED_RUN_MESSAGE)
        raise AttributeError(f"'rlm' object has no attribute {name!r}")


rlm = _RLMNamespace()
harness = _harness_state
factory = rlm.factory


class _NotCallableModule(types.ModuleType):
    def __call__(self, *args: Any, **kwargs: Any) -> Any:
        raise TypeError(_NOT_CALLABLE_MESSAGE)


sys.modules[__name__].__class__ = _NotCallableModule

__all__ = [
    "BashHandle",
    "BashResult",
    "HarnessEntry",
    "HarnessScope",
    "HarnessState",
    "McpIntegration",
    "McpToolError",
    "NotEnabled",
    "RLMCreateSessionHandle",
    "RLMInboxCount",
    "RLMInboxMessage",
    "RLMMessage",
    "RLMModel",
    "RLMProgressNoteResult",
    "RLMSpawnHandle",
    "RLMSubagent",
    "RLMSubagentActivity",
    "create_session",
    "RefinementEvent",
    "bash",
    "board",
    "delete_subagent",
    "emit",
    "end_turn",
    "find_models",
    "get_harness_state",
    "harness",
    "host_request",
    "inbox_count",
    "inbox_read",
    "list_subagents",
    "persistent_shells",
    "progress_note",
    "pull_bot_files",
    "rename",
    "rlm",
    "spawn",
    "spawn_many",
]

# Lazily re-export the MCP base class. Kept lazy so `import rlm` never requires
# the optional `mcp` SDK — only integration packages that subclass it do.
_LAZY_MCP = {"McpIntegration", "McpToolError", "NotEnabled"}


def __getattr__(name: str) -> Any:  # noqa: D401 - module-level lazy attr hook
    if name in _LAZY_MCP:
        from . import mcp_base

        return getattr(mcp_base, name)
    return getattr(rlm, name)
