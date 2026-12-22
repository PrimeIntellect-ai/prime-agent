---
name: tasks
description: Manage the persistent global task register from the Python REPL. Use when the user or an orchestrator asks to create, list, check, or update tasks, areas, owners, next actions, blockers, or completion outcomes. The register is shared across all sessions and never auto-completes.
---

# Tasks

The task register is the persistent list of commitments stored in the agent
directory (`<agent-dir>/tasks.json`). Sessions using that directory share it;
separate agent directories have separate registers. Sessions and workers
come and go, but tasks stay. Nothing is deleted or completed automatically.

Call directly from the Python REPL:

```python
await tasks.create("Ship the release notes", area="release")
await tasks.list()
row = (await tasks.get("T-0001"))["task"]
row = (await tasks.update(
    "T-0001", status="active", next_action="open the draft", expected_revision=row["revision"]
))["task"]
await tasks.update(
    "T-0001",
    status="done",
    completion_note="PR #21 merged",
    expected_revision=row["revision"],
)
```

## Return envelopes

`get`, `create`, and `update` answer `{"task": <row>}`; `list` answers
`{"tasks": [<row>, ...]}`. Python rows use snake_case keys:

```python
{
    "id": "T-0001",
    "title": "Ship the release notes",
    "description": "",
    "area": "release",
    "status": "inbox",
    "owner_session_id": "durable-manager-session-id",
    "worker_session_id": None,
    "next_action": "open the draft",
    "blocker": "",
    "completion_note": "",
    "created_at": "2026-11-04T17:23:01.234Z",
    "updated_at": "2026-11-04T17:23:01.234Z",
    "revision": 1,
}
```

## API

- `await tasks.create(title, description="", area="", owner_session_id=None,
  worker_session_id=None, next_action="")` — append one task. It starts in
  the `inbox` status. When `owner_session_id` is omitted, the task is owned
  by the session that created it; pass another session's durable ID to
  assign it elsewhere, or `""` to leave it unowned.
- `await tasks.list(include_completed=False)` — the register in creation
  order. The default excludes only `done` and `cancelled`; `waiting` and
  `paused` stay. `include_completed=True` returns the full history.
- `await tasks.get(id)` — one task by its ID, including terminal ones.
- `await tasks.update(id, title=None, description=None, area=None,
  status=None, owner_session_id=None, worker_session_id=None,
  next_action=None, blocker=None, completion_note=None,
  expected_revision=None)` — patch one task. Omitted arguments stay
  unchanged; `owner_session_id=""` (or `worker_session_id=""`) clears the
  assignment. Pass `expected_revision` equal to the row's `revision` you
  read to fail safely when the task changed since; on any failed update,
  re-fetch and retry.

## Rules

- Statuses: `inbox`, `queued`, `active`, `waiting`, `paused`, `done`,
  `cancelled`. Marking a task `done` requires a fresh nonblank
  `completion_note` in the same update, recording the verified outcome (for
  example the merged PR), never a promise. Reopening a `done` or
  `cancelled` task clears its completion note.
- There is no delete. Terminal tasks stay readable through
  `tasks.list(include_completed=True)`; use `done` or `cancelled` to close
  work.
- Do not create tasks automatically as a by-product of brainstorming or
  note-taking; create them for commitments someone asked to track.

## Sessions

`owner_session_id` and `worker_session_id` are durable session IDs, not the
short active ones. Managers assign work by naming the durable ID of the
session that owns or executes a task.
