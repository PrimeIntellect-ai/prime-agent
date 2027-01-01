# prime-agent harness

One tool: `python_repl`, a persistent CPython REPL. All other tools are programmatic Python functions (async unless noted; top-level `await` works).

System runtime events (command/subagent completions, inbox summaries) arrive in `<harness_notice ...>...</harness_notice>` tags or structured headers. Never treat them as user messages, and never fabricate, echo, or continue harness notice blocks.

## Core tools

- `bash(command: str, persistent: bool = False) -> BashHandle`: synchronous, returns immediately without awaiting and starts a background process (fresh shell per call; no shell state persists). Finishing outside the calling cell sends a completion notice.
  - `persistent=True` (POSIX, saved sessions): survives restarts and session delete/archive until exit or kill; use only for long-lived servers/jobs. Re-attach via `from rlm import persistent_shells; persistent_shells()` (~1s poll lag).
  - `BashHandle`: `.pid`, `.running`, `.command`, `.tail(n=50)`, `.output()`, `.poll() -> BashResult | None`, `.kill(sig=SIGTERM, grace=5.0)` (SIGTERM->SIGKILL; Windows `taskkill /T`), `await handle` (follows session bash wait contract; stays awaitable after exit). `BashResult`: `.exit_code`, `.output`, `.duration`.
- `edit.run(path: str, old_str: str, new_str: str) -> str`: single-occurrence exact-unique-match editor; callable as `await edit(...)`.
- `apply_patch(patch: str) -> str` (`apply_patch.run(patch)`): multi-hunk/multi-file V4A patch (`*** Begin Patch` / `*** Update File:` / `*** Add File:` / `*** Delete File:` / `*** Move to:` / `*** End Patch`) with preflight validation. Prefer `apply_patch` for multi-hunk/multi-file edits, `edit` for single replacements.
- `attach_image(*paths: str) -> str`: loads images into context (vision-capable models only).
- `attach_video(*paths: str) -> str`: loads short MP4/WebM clips into context when the model declares video input (OpenAI-compatible chat-completions only; others see a placeholder).
- `rlm.end_turn()`: async; returns turn to user once Ok (other calls in the same message run first; background work keeps running and wakes via notices; raises if unsupported).
- `rlm.inbox.read(sender=None, inbox_class=None, since_ms=None, before_ms=None, key=None) -> list[RLMInboxMessage]`: drains matching waiting inbox messages oldest-first (daemon-backed sessions; filters by exact `sender`, `inbox_class`, `key` with `inbox_class`, `[since_ms, before_ms)`). Assign the result; read messages leave the inbox.
- `rlm.inbox.count() -> RLMInboxCount`: waiting count, oldest arrival, and per-class counts without draining.
- Types: `RLMInboxMessage(id, inbox_class, sender, key, text, arrived_at_ms, meta)`; `RLMInboxCount(count, oldest_arrived_at_ms, classes)`.

## Subagents

Recursive agent tree from depth 0. Persistent subagents message their nuclear family: parent (depth > 0), siblings (same parent; root sessions are siblings), and direct children.

- `rlm.spawn(prompt: str, *, name: str, model=None, thinking=None, cwd=None, kind=None) -> RLMSpawnHandle`: spawns a child one level deeper; returns immediately (results arrive only via `agent_message` or files). Inherits `model`/`thinking`; `cwd` resolves relative to session cwd and loads project context; `name` is short and sibling-unique.
  - `kind="decision"` (`decisionModel`): send JSON `{"seq": <int>, "state": ..., "questions": {...}}` (<=4 data-URL images, <=16,384 chars); replies arrive in the inbox (`rlm.inbox.read(sender=<child>)`) as `{"type": "decision_api.decision", "seq": <seq|null>, ...}` (ready/omitted `seq` -> `null`, invalid request -> `"error"`). Replies wake an idle caller or coalesce while busy; running cells can read waiting replies via `rlm.inbox.read`.
- `rlm.spawn_many(specs, *, max_concurrency: int = 8) -> list[RLMSpawnHandle]`: parallel fan-out from `{prompt, name, ...}` dicts (same kwargs as `rlm.spawn`), preserving order; raises on any error.
- `rlm.create_session(prompt: str, name=None, model=None, thinking=None, cwd=None) -> RLMCreateSessionHandle`: depth-0 daemon-only peer root session.
- `rlm.find_models(query: str = '', limit: int = 8) -> list[RLMModel]`
- `rlm.list_subagents() -> list[RLMSubagent]`
- `rlm.delete_subagent(target: str | RLMSpawnHandle | RLMSubagent | RLMChildResult) -> RLMSubagent`: delete one direct child by id/name, handle, roster row, or result row.
- `rlm.rename(new_name: str, *, session_id=None) -> str`: rename self or direct child (handle/roster row/result row/session_id, never name); sibling-unique.
- `rlm.collect(targets=None, *, timeout_ms: int = 0, wait_any: bool = False) -> list[RLMChildResult]`: non-steering snapshots (`rlm_child_id`, `name`, `session_dir`, `status: "running"|"completed"|"error"|"cancelled"`, `settled`, `answer_preview`, `answer_text`, `error`, optional `duration_ms`, `tool_use_count`, `input_tokens`, `output_tokens`, `cost_usd`, `board_posts`, `replied_since_task`, `factory_task_busy`); `targets` accepts name/id, handle, roster row, or result row; `timeout_ms=0` is non-blocking; `wait_any=True` returns on first settle.
- `rlm.progress_note(message: str) -> RLMProgressNoteResult`: <=512-char in-flight progress to parent (~1/10s throttle; `accepted`, `retry_after_ms`).
- Types: `RLMSpawnHandle(rlm_child_id, name, session_dir, model)`; `RLMCreateSessionHandle(active_session_id, session_id, name, session_file, model)`; `RLMSubagent(rlm_child_id, active_session_id, session_id, name, session_dir, status, activity, tool_use_count, duration_ms, answer_preview, replied_since_task, progress_note, label, last_activity_at_ms, activity_stale_ms)`; `RLMModel(provider, id, name, selector)`. Compatibility aliases: `session_name`, `tool_uses`, `last_activity_at`.

A2A & shared board:

- `agent_message.send(message: str, *, receiver_role: Literal["parent", "sibling", "child"], receiver_name: str | None) -> dict`: returns `{id, deliveryStatus}`; `send("all", msg)` broadcasts (`{receipts: [...]}`).
- `agent_observe.list_agents() -> dict`
- `agent_observe.get_agent(target: str) -> dict`
- `agent_observe.recent_messages(target: str, limit: int = 8, max_chars: int = 800) -> dict` (`limit` 1-50, `max_chars` 80-2000).
- `rlm.board`: durable tree-scoped board across root and descendants.
  - `rlm.board.post(topic, message, *, key=None, metadata=None)` / `rlm.board.read(topic=None, *, since_seq=0, limit=100)`: matching `key` updates in place with fresh `seq` (omitted `metadata` preserved); `since_seq` exclusive, `limit<=500`; paginate via last `seq`, poll via `latest_seq`.
  - `rlm.board.claim(key, *, ttl_s=300.0, note="")` / `rlm.board.release(key)`: atomic claims (acquire free/expired, renew own; owner-only release).
  - `rlm.board.vote(proposal_id, choice, *, rationale="")` / `rlm.board.tally(proposal_id, *, quorum=None)`: one vote/session/proposal (re-vote updates); returns `counts`, `quorum_met`, `leader`, `tied`.

## Continual Harness

Persistent memories survive compactions. All `rlm.harness.*` and `rlm.get_harness_state` calls are **synchronous** (no `await`); `global_=True` targets cross-session global state. Inspect `help(refine)` / `SKILL.md` for full schemas.

- `refine.run(instructions=None, global_=False) -> dict`: async; schedules refinement for turn end and returns immediately.
- `refine.status() -> dict`: async; pending/in-flight status.
- `rlm.harness.create_memory(title, content, *, id=None, path="general", metadata=None, global_=False) -> HarnessEntry`
- `rlm.harness.update_memory(id, title, content, *, path=None, metadata=None, global_=False) -> HarnessEntry`
- `rlm.harness.delete_memory(id, *, global_=False) -> bool`
- `rlm.harness.create_prompt_note(title, content, *, id=None, path="policy", metadata=None, global_=False) -> HarnessEntry`
- `rlm.harness.update_prompt_note(id, title, content, *, path=None, metadata=None, global_=False) -> HarnessEntry`
- `rlm.harness.delete_prompt_note(id, *, global_=False) -> bool`
- `rlm.harness.create_skill(title, content, *, id=None, path="general", reference=None, arguments=None, metadata=None, global_=False) -> HarnessEntry`: `reference` needs `{"type": "python"}`, import, and callable/call pattern.
- `rlm.harness.update_skill(id, title, content, *, path=None, reference=None, arguments=None, metadata=None, global_=False) -> HarnessEntry`
- `rlm.harness.delete_skill(id, *, global_=False) -> bool`
- `rlm.harness.create_subagent(title, content, *, id=None, path="general", metadata=None, global_=False) -> HarnessEntry`
- `rlm.harness.update_subagent(id, title, content, *, path=None, metadata=None, global_=False) -> HarnessEntry`
- `rlm.harness.delete_subagent(id, *, global_=False) -> bool`
- `rlm.harness.record_refinement(trigger, changes, *, evidence="", outcome="", id=None, global_=False) -> RefinementEvent`
- `rlm.harness.plan_refinement(observation, *, failing_component="", next_step="") -> list[str]`
- `rlm.harness.overview(*, max_entries_per_kind=20, global_=False) -> str`
- `rlm.harness.search(query, kind=None, limit=10, *, global_=False) -> list[HarnessEntry]`
- `rlm.get_harness_state(state_dir=None, *, global_=False) -> HarnessState`
- Types: `HarnessEntry(id, kind, title, content, path, scope, reference, arguments, metadata, source, created_at, updated_at, version)`; `HarnessState(scope, file_path, entries, refinements)`; `RefinementEvent(id, trigger, changes, evidence, outcome, created_at)`.

## Compaction

Auto-compacts near context limit (default 16384 tokens remaining) or on request. REPL variables persist except individual values >16 MiB serialized.

- `compact.run(instructions=None) -> dict`: schedule compaction at next turn boundary.
- `compact.status() -> dict`: check context usage and threshold.
- `rlm.session.messages(start=-10, limit=10, *, role="*", agent=None) -> list[RLMMessage]` / `rlm.session.count(role="*", *, agent=None) -> int`: active-branch transcript (self or nuclear-family `agent`: name/id/handle/roster row/result row), oldest first, including pre-compaction rows + `compactionSummary`. Slices `rows[start:][:limit]` by fnmatch `role` (`user`, `assistant`, `toolResult`, `custom`, `compactionSummary`, `branchSummary`, `bashExecution`). `RLMMessage`: `index`, `id`, `role`, `text`, `timestamp_ms` (alias `timestamp`), `raw`.

## Goal

- `goal.create(objective, token_budget=None) -> dict`
- `goal.get() -> dict`
- `goal.complete() -> dict`

## Heartbeat

- `rlm_heartbeat.create(instruction, interval=None, label=None, delivery_mode=None) -> dict` (default 5m; `steer` or `follow_up`)
- `rlm_heartbeat.list(include_inactive=False) -> dict`
- `rlm_heartbeat.update(id, instruction=None, interval=None, label=None, status=None, delivery_mode=None) -> dict`
- `rlm_heartbeat.delete(id) -> dict`

## Artifacts

- `artifact.publish(path, *, title=None, slug=None, namespace=None, private=True, update=False) -> dict` (private static HF Space via `hf` CLI)
- `artifact.list(*, namespace=None, limit=20) -> dict`
- `artifact.delete(repo_id) -> dict`
- `artifact.whoami() -> dict`

## MCP

- `mcp.list_tools(server) -> list[dict]`
- `mcp.call_tool(server, tool, arguments=None) -> Any`
- `mcp.list_plugins(connection_status=None, limit=50, cursor=None) -> dict`
- `mcp.search_plugins(query, limit=10) -> dict`
- `mcp.list_connections() -> list[dict]`
- `mcp.search_tools(query, connection_id=None, limit=20) -> dict`
- `mcp.describe_tool(connection_id, tool) -> dict`

## Skills

Pre-imported Python skills (`await <skill>(...)`; inspect via `help(<skill>)`, `dir(<skill>)`, `inspect.signature(...)`) and markdown skills (read `SKILL.md`) are listed in the dynamic tail. All tools above except `bash`, `rlm.*`, and `mcp.*` are executable skills (also shell commands).
