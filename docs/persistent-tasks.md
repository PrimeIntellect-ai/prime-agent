# Persistent tasks

Tasks track requested outcomes independently of agent turns and sessions. An idle,
stopped, or completed worker does not close its tasks. The register is shared by
sessions using the same agent directory; separate agent directories have separate
registers. It stays local and does not depend on Linear or Discord history.

## Tasks page

Open the Tasks view from the Agents view's top navigation, or press `Alt+T`
(`Option+T` on macOS).
It fills the page and does not attach or create a session. Esc returns to Agents.
When editing a title or completion note, Esc cancels that edit first. In the list,
Esc leaves the filter field, clears a retained query, then closes the page.
`/tasks` in an attached session and the session's Tasks dock remain shortcuts.
The default Open view includes inbox, queued, active, waiting, and paused tasks.
Press `o` to switch to All, which also shows completed and cancelled tasks.
Terminal records are retained; there is no delete or automatic expiry action.

Press `n` to add a title, `/` to search, and Enter to open a task. The detail page
has status, completion, reopen, and linked-session actions. Description, area,
assignments, next action, and blocker are editable through the agent API. The open
page refreshes in the background every two seconds. The closed page's dock count
refreshes on attach or a local task action; it is not a live task notification.

Each task has a stable ID, title, description, area, status, manager and worker
session IDs, next action, blocker, completion note, and update timestamp. The
session IDs refer to durable sessions, so assignments remain recorded after a
worker stops. A timestamp describes the last task update, not agent liveness.

Areas are free text. Examples include Secretarial, Brainstorming, Evals, Features,
and Reviews. Only create a task when there is a requested outcome to track;
brainstorming conversation does not automatically create commitments.

## Interface examples

These examples use sample tasks, not the live register. The native TUI at
`c167206ed9796eda616c0ab4e4ef0a492ea28191` ran against an isolated daemon in
a detached 120-column by 36-row terminal. Its captured ANSI frames were replayed
in UTF-8 xterm on an Xvfb virtual desktop. Each image shows the full terminal,
including the top navigation. The task text, layout, and ANSI styles are unchanged.
No session was created or attached. The font is chosen for these examples.

### Agents navigation

The top navigation opens Tasks without entering a session.

![Agents with Tasks navigation](assets/persistent-tasks/agents.png)

### Open tasks

Open Tasks from Agents. Use the arrow keys to select a task, Enter to open it,
`n` to add one, and `/` to filter the list.

![Open tasks with active, waiting, and inbox examples](assets/persistent-tasks/open.png)

### Task detail

Select a status action, or choose "Complete with a note" to record the outcome.
Additional metadata is editable through the agent API.

![Active task detail with next action and completion action](assets/persistent-tasks/detail.png)

### Retained history

Press `o` in the list to switch between Open and All. Done and cancelled tasks
stay in All and do not count as open.

![All tasks, including a completed task](assets/persistent-tasks/all.png)

A completed task retains its completion note. Reopening clears that note, so the
next completion needs fresh evidence.

![Completed task detail with completion note and Reopen action](assets/persistent-tasks/done.png)

## Completion

Mark a task `done` only after its requested outcome has happened. Completing a
task requires a nonblank completion note in that update. For a task whose outcome
is a merged PR, record the verified merge, not just a successful CI run, a ready
PR, or a worker's final reply. This version does not poll GitHub or verify merges
automatically. The person or agent completing the task is responsible for checking
the outcome. Reopening a task clears its old completion note and requires fresh
evidence the next time it is completed.

Cancellation is an explicit separate status, not successful completion. Cancelled
tasks leave the Open view but remain in All.

## Storage and concurrent updates

The register lives at `<agent-dir>/tasks.json` (normally
`~/.prime/agent/tasks.json`). Reads and mutations use the same task types across
the TUI, daemon, and agent API. Writes take a cross-process owned lock, reread the
latest document, then atomically replace and sync it before reporting success.
On Unix, the task file is owner-readable/writable only. Windows inherits the
parent directory's ACLs. Invalid or unsupported documents return an error rather
than being reset to an empty list.

An update patches only supplied fields. `expected_revision` in the agent API
(`expectedRevision` on the daemon wire) rejects a stale edit. Reload the task and
retry intentionally instead of overwriting a newer update. Completed and
cancelled records can be reopened.

## API

Two surfaces read and write the same register: the daemon control commands
(the TUI's transport) and the kernel skill (the agent's Python REPL). Both use
the same task types; the daemon wire is camelCase (`ownerSessionId`,
`createdAt`), the Python rows are snake_case (`owner_session_id`,
`created_at`), matching the goal and rlm-heartbeat skills.

### Daemon control commands

Global control-plane commands; they carry no session selector and the
supervisor answers them itself. `tasks_list` and `tasks_get` are read-only and
pass the update-restart admission fence; `tasks_create` and `tasks_update`
mutate. The daemon hello advertises the `tasks` server capability while the
surface is served.

```json
{"type": "tasks_list", "includeCompleted": false}   -> {"tasks": [<task>, ...]}
{"type": "tasks_get", "taskId": "T-0001"}           -> {"task": <task>}
{"type": "tasks_create", "input": <createInput>}    -> {"task": <task>}
{"type": "tasks_update", "taskId": "T-0001",
 "input": <updateInput>}                             -> {"task": <task>}
```

`input` nests the shared create/update types: `title`, `description`, `area`,
`ownerSessionId`, `workerSessionId`, `nextAction` on create; any subset plus
`blocker`, `completionNote`, `status`, and `expectedRevision` on update.
Omitted fields stay unchanged; an empty session ID string clears the
assignment. Failures answer plain `error` strings (unknown id, stale
revision, blank title, missing completion note); the recommended flow on a
failed mutation is to surface the error, re-fetch, and retry.

### Agent kernel API

The bundled `tasks` skill wraps `tasks.list`/`tasks.get`/`tasks.create`/
`tasks.update` host requests in every session kernel. No new tool is exposed;
the skill is model-visible only where its host requests are registered.

```python
row = (await tasks.get("T-0001"))["task"]
rows = (await tasks.list(include_completed=True))["tasks"]
await tasks.create("Ship the release notes", area="release")
await tasks.update(
    "T-0001",
    status="done",
    completion_note="PR #21 merged",
    expected_revision=row["revision"],
)
```

A task created without an `owner_session_id` is owned by the durable session
that created it; an explicit `""` leaves it unowned. See the skill's SKILL.md
for the full field and validation rules.

## Scope

This page is a commitment register, separate from the software factory's machine
runs. It does not spawn managers, schedule follow-ups, monitor PRs, or infer task
status from session activity. Existing managers and persistent workers can use
it to record their assignments and progress.
