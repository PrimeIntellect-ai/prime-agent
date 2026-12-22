"""Prime Agent tasks skill: the persistent task register.

The register is global to the agent directory; these functions are thin
typed wrappers over the generic host bridge (`rlm.host_request`). They
only work inside the Prime Agent Python kernel.
"""

from __future__ import annotations

from typing import Any, Literal, get_args

from rlm import host_request

Status = Literal["inbox", "queued", "active", "waiting", "paused", "done", "cancelled"]
_STATUSES = frozenset(get_args(Status))


def _require_string(value: Any, name: str) -> str:
    if not isinstance(value, str):
        raise TypeError(f"{name} must be str, got {type(value).__name__}")
    return value


def _optional_string(value: Any, name: str) -> str | None:
    if value is None or isinstance(value, str):
        return value
    raise TypeError(f"{name} must be str or None, got {type(value).__name__}")


async def create(
    title: str,
    description: str = "",
    area: str = "",
    owner_session_id: str | None = None,
    worker_session_id: str | None = None,
    next_action: str = "",
) -> dict[str, Any]:
    """Append one task to the register. It starts in the `inbox` status.

    When `owner_session_id` is omitted the creating session owns the task;
    pass another session's durable ID to assign it elsewhere, or `""` to
    leave it unowned.
    """
    payload: dict[str, Any] = {"title": _require_string(title, "title")}
    payload["description"] = _require_string(description, "description")
    payload["area"] = _require_string(area, "area")
    payload["next_action"] = _require_string(next_action, "next_action")
    for name, value in (
        ("owner_session_id", owner_session_id),
        ("worker_session_id", worker_session_id),
    ):
        normalized = _optional_string(value, name)
        if normalized is not None:
            payload[name] = normalized
    return await host_request("tasks.create", payload)


async def list(include_completed: bool = False) -> dict[str, Any]:
    """List the register in creation order.

    The default excludes only `done` and `cancelled` tasks; `waiting` and
    `paused` stay. `include_completed=True` returns the full history.
    """
    if not isinstance(include_completed, bool):
        raise TypeError(
            f"include_completed must be bool, got {type(include_completed).__name__}"
        )
    return await host_request("tasks.list", {"include_completed": include_completed})


async def get(id: str) -> dict[str, Any]:
    """Read one task by its ID, including terminal ones."""
    if not isinstance(id, str):
        raise TypeError(f"id must be str, got {type(id).__name__}")
    return await host_request("tasks.get", {"id": id})


async def update(
    id: str,
    title: str | None = None,
    description: str | None = None,
    area: str | None = None,
    status: Status | None = None,
    owner_session_id: str | None = None,
    worker_session_id: str | None = None,
    next_action: str | None = None,
    blocker: str | None = None,
    completion_note: str | None = None,
    expected_revision: int | None = None,
) -> dict[str, Any]:
    """Patch one task; omitted arguments stay unchanged.

    `owner_session_id=""` or `worker_session_id=""` clears the assignment.
    Marking a task `done` requires a fresh nonblank `completion_note` in
    the same update, recording the verified outcome; reopening a terminal
    task clears its note. Pass `expected_revision=task["revision"]` to
    reject an edit based on an outdated read; on any failed update,
    re-fetch and retry.
    """
    if not isinstance(id, str):
        raise TypeError(f"id must be str, got {type(id).__name__}")
    payload: dict[str, Any] = {"id": id}
    for name, value in (
        ("title", title),
        ("description", description),
        ("area", area),
        ("owner_session_id", owner_session_id),
        ("worker_session_id", worker_session_id),
        ("next_action", next_action),
        ("blocker", blocker),
        ("completion_note", completion_note),
    ):
        normalized = _optional_string(value, name)
        if normalized is not None:
            payload[name] = normalized
    if status is not None:
        if not isinstance(status, str):
            raise TypeError(f"status must be str or None, got {type(status).__name__}")
        if status not in _STATUSES:
            raise ValueError(f"status must be one of {sorted(_STATUSES)}, got {status!r}")
        payload["status"] = status
    if expected_revision is not None:
        if not isinstance(expected_revision, int) or isinstance(expected_revision, bool):
            raise TypeError(
                f"expected_revision must be int or None, got {type(expected_revision).__name__}"
            )
        payload["expected_revision"] = expected_revision
    return await host_request("tasks.update", payload)
