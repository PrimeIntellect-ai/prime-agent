# Daemon v7 Frontend and Platform Gateway Contract

This document defines the versioned, stable subset of the Prime Agent Daemon v7 wire protocol for frontend clients and platform gateways (`T-0285`).

All command names, outbound frame types, and field names match the Rust source of truth in `crates/pa-types/src/daemon/{mod.rs,command.rs,outbound.rs}` and `crates/pa-daemon/src/`.

## 1. Protocol identity and framing

Constants from `crates/pa-types/src/daemon/mod.rs`:

- `DAEMON_PROTOCOL_NAME`: `"prime-agent.daemon"`
- `DAEMON_PROTOCOL_VERSION`: `7`
- `DAEMON_SCHEMA_REVISION`: `31`
- `DAEMON_SCHEMA_ID`: `"protocol-7-schema-31-680b13bbeade"`

Every frame is one UTF-8 JSON object terminated by `
` (JSONL).

### Inbound command wire format (`DaemonCommandWire`)

Clients may send either a bare command object or a `DaemonCommandEnvelope`:

```json
{
  "type": "command",
  "id": "cmd-1",
  "protocol": { "name": "prime-agent.daemon", "version": 7 },
  "clientId": "client-1",
  "command": {
    "type": "prompt",
    "activeSessionId": "sess-1",
    "message": "Summarize the test failures."
  }
}
```

- `DaemonCommand` uses `#[serde(tag = "type", rename_all = "snake_case", rename_all_fields = "camelCase")]`.
- Bare commands include `id` directly on the command object.
- Responses correlate by `id` and `command` inside `DaemonResponse`:
  `{ "type": "response", "id"?, "command", "success", "data"?, "error"?, "errorInfo"? }`.

### Outbound frame format (`DaemonOutbound`)

Outbound frames use `#[serde(tag = "type", rename_all = "snake_case", rename_all_fields = "camelCase")]`.
On connect, the daemon sends `daemon_hello` containing `socketPath`, `protocol`, `schemaId`, `schemaRevision`, `appVersion`, `runtime`, `clientId`, and `serverCapabilities`.

## 2. Consumer topology: local IPC vs. Platform gateway

1. **Local desktop apps, TUI, and CLI:** Connect directly to the local daemon Unix domain socket (or Windows named pipe) using Daemon v7 JSONL.
2. **Web UI, Platform, and PrimeBots:** Connect through a thin authenticated BFF or relay (`bots.relay.url` / sandbox relay) that terminates user authentication, enforces workspace and tenant authorization, and proxies this same Daemon v7 JSONL subset over WebSocket or SSE. Do not invent a second session protocol in the BFF.

## 3. Stable frontend command subset

### Sessions and roster

| Command `type` | Required fields | Optional fields | Purpose |
|---|---|---|---|
| `list` | — | `id`, `all`, `cwd`, `sessionDir`, `includeClientOwned` | List active daemon sessions. |
| `list_saved_sessions` | — | `id`, `activeSessionId`, `cwd`, `sessionDir`, `scope`, `limit`, `cursor` | Page saved session files (streams `session_list_item` + `session_list_progress`). |
| `create` | — | `id`, `sessionPath`, `continueRecent`, `noSession`, `name`, `config`, `telemetryDisabled`, `runtimeMetadata`, `lifecycle`, `env`, `launchEnv` | Create or open a session (`lifecycle`: `"resident"` or `"client_owned"`). |
| `attach` | `activeSessionId` | `id`, `clientId`, `capabilities`, `resumeCursor`, `telemetryDisabled`, `recoveryConfig`, `env`, `launchEnv` | Attach to a session and receive snapshot/replay. |
| `reattach` | `activeSessionId`, `targetActiveSessionId` | `id`, `clientId`, `capabilities`, `resumeCursor`, `telemetryDisabled`, `recoveryConfig`, `env`, `launchEnv` | Switch attachment to another session atomically. |
| `detach` | — | `id`, `activeSessionId` | Detach from the current or named session. |
| `kill` | `activeSessionId` | `id` | Terminate a live session worker. |
| `rename` | `activeSessionId`, `name` | `id`, `renamedBy` | Rename a session. |
| `roster_subscribe` | — | `id` | Subscribe to live `roster_update` pushes. |
| `roster_unsubscribe` | — | `id` | Stop live `roster_update` pushes. |

### Prompts, steering, and queue

`prompt`, `prompt_and_wait`, `steer`, and `follow_up` share `PromptInput` optional fields:
`content`, `images`, `streamingBehavior` (`"steer"` or `"followUp"`), `queueIfBusy`, `expandPromptTemplates`, `source`, `agentMessageId`, `customMessage`, `queueKey`, `prefixMessages`, `admissionId`.

| Command `type` | Required fields | Optional fields | Purpose |
|---|---|---|---|
| `prompt` | `activeSessionId`, `message` | `id`, `PromptInput` fields | Submit a user prompt (returns on admission). |
| `prompt_and_wait` | `activeSessionId`, `message` | `id`, `PromptInput` fields | Submit a prompt and wait for turn settlement. |
| `steer` | `activeSessionId`, `message` | `id`, `PromptInput` fields | Enqueue a steering message for an active run. |
| `follow_up` | `activeSessionId`, `message` | `id`, `PromptInput` fields | Enqueue a follow-up message after the active run settles. |
| `abort` | `activeSessionId` | `id`, `scope` | Abort the active turn or scoped background work. |
| `get_queue` | `activeSessionId` | `id` | Inspect queued steering and follow-up messages. |
| `clear_queue` | `activeSessionId` | `id` | Clear queued steering and follow-up messages. |
| `resume_queue` | `activeSessionId` | `id` | Resume a suspended queue after abort or compaction. |

### Transcript, traces, subagents, and semantic edges

| Command `type` | Required fields | Optional fields | Purpose |
|---|---|---|---|
| `get_state` | `activeSessionId` | `id` | Read current session state summary. |
| `get_messages` | `activeSessionId` | `id`, `page`, `capabilities` | Read display transcript. `page` (`TranscriptPage`) is `{"from":"end","before"?,"limit"}` or `{"from":"start","after"?,"until"?,"limit"}`. |
| `get_session_messages` | `activeSessionId`, `start`, `limit`, `roles` | `id`, `sessionFile` | Slice persisted branch rows by role glob (`start`, `limit`, `roles`). |
| `get_session_stats` | `activeSessionId` | `id` | Read token usage, cost, and context-window stats. |
| `get_rlm_children` | `activeSessionId` | `id` | List direct RLM child subagents and live activity. |
| `get_semantic_edges` | `activeSessionId` | `id` | Export Verifiers semantic edges (`data.edges[]` with `source_request_id`, `target_request_id`, `type`). |

### Interactive choices, bash, heartbeats/cron, and controls

| Command `type` | Required fields | Optional fields | Purpose |
|---|---|---|---|
| `answer_user_choice` | `activeSessionId`, `choiceId` | `id`, `index`, `cancel` | Answer or cancel a pending `rlm.ask_user_choice` prompt (first answer wins). |
| `execute_bash` | `activeSessionId`, `command` | `id`, `excludeFromContext`, `transient`, `runId` | Run an interactive user bash command in the session cwd. |
| `abort_bash` | `activeSessionId` | `id` | Abort the active interactive bash command. |
| `list_kernel_bash` | `activeSessionId` | `id` | List background `bash()` jobs owned by the session's `python_repl` kernel. |
| `tail_kernel_bash` | `activeSessionId`, `activityId` | `id`, `lines` | Tail output of one kernel background bash job. |
| `kill_kernel_bash` | `activeSessionId`, `activityId` | `id` | Terminate one kernel background bash job. |
| `list_persistent_shells` | — | `id` | List persistent background shells across sessions. |
| `cron_list` | — | `id`, `activeSessionId`, `includeInactive` | List scheduled cron jobs. |
| `cron_add` | `activeSessionId`, `schedule`, `prompt` | `id`, `promoteOwnedSession` | Create a scheduled cron job. |
| `cron_cancel` | `jobId` | `id`, `activeSessionId` | Cancel a cron job by id. |
| `heartbeats_list` | — | `id`, `activeSessionId` | List recurring heartbeat jobs. |
| `heartbeat_set` | `activeSessionId`, `schedule`, `prompt` | `id`, `deliveryMode`, `promoteOwnedSession` | Configure a session heartbeat. |
| `heartbeat_update` | `activeSessionId`, `action` | `id` | Pause, resume, or update a session heartbeat. |
| `heartbeat_manage` | `activeSessionId`, `jobId`, `action` | `id` | Manage one heartbeat job by id. |
| `set_model` | `activeSessionId`, `provider`, `modelId` | `id` | Switch the session's active model. |
| `set_thinking_level` | `activeSessionId` | `id`, `level` | Set the session's reasoning/thinking level. |
| `compact` | `activeSessionId` | `id`, `customInstructions` | Trigger manual compaction. |
| `refine` | `activeSessionId` | `id`, `instructions`, `rollbackId`, `global` | Trigger continual harness refinement or rollback. |

## 4. Stable outbound frame and event subset

### Top-level `DaemonOutbound` frames

| Outbound `type` | Key fields | Meaning |
|---|---|---|
| `daemon_hello` | `socketPath`, `protocol`, `schemaId`, `schemaRevision`, `clientId`, `serverCapabilities` | Handshake sent on socket connect. |
| `daemon_closing` | `reason` | Daemon is shutting down or restarting for update. |
| `response` | `id`, `command`, `success`, `data`, `error`, `errorInfo` | Command reply. |
| `roster_update` | `changed`, `removed`, `resync` | Live delta for subscribed session rosters. |
| `heartbeats_changed` | — | Heartbeat or cron schedule changed; re-fetch list. |
| `model_catalog_changed` | — | Model catalog refreshed; re-fetch available models. |
| `session_attached` | `activeSessionId`, `state`, `messages`, `snapshot`, `replay`, `lastEventSequence` | Session attached with snapshot and replay status. |
| `session_snapshot_begin` | `activeSessionId`, `snapshotId`, `messageCount`, `targetChunkBytes`, `purpose` | Starts a chunked snapshot (`purpose`: `"attach"` or `"resync"`). |
| `session_snapshot_chunk` | `activeSessionId`, `snapshotId`, `index`, `messages` | One message chunk of an in-flight snapshot. |
| `session_snapshot_end` | `activeSessionId`, `snapshotId`, `chunkCount`, `lastEventSequence`, `lastEventCursor` | Completes a chunked snapshot and establishes the cursor. |
| `session_snapshot_failed` | `activeSessionId`, `snapshotId`, `error` | Chunked snapshot aborted; retry attach. |
| `session_resynced` | `activeSessionId`, `snapshot`, `meta` | Full `DaemonSessionSnapshot` resync after history rewrite. |
| `session_replaced` | `activeSessionId`, `state`, `messages`, `snapshotFollows`, `meta` | Session transcript replaced (for example after fork/switch). |
| `session_binding` | `previousActiveSessionId`, `activeSessionId`, `sessionId`, `sessionFile` | Worker replacement rebound `activeSessionId`; re-attach to new id. |
| `session_detached` | `activeSessionId` | Client detached from session. |
| `session_closed` | `activeSessionId`, `reason`, `meta` | Session closed. |
| `session_event` | `activeSessionId`, `event`, `meta` | Live session stream event (see inner `event.type` below). |

### Inner `session_event.event.type` values

Frontends render streaming chat, reasoning blocks (`content[].type == "thinking"`), `python_repl` cells, bash streams, subagent updates, and interactive choices from `session_event.event`:

- **Turns & messages (text + reasoning):** `agent_start`, `agent_end`, `turn_start`, `turn_end`, `message_start`, `message_update`, `message_end`, `session_action_update`.
- **Tool calls (`python_repl` and built-ins):** `tool_execution_start`, `tool_execution_update`, `tool_execution_end`.
- **Interactive bash:** `bash_start`, `bash_output`, `bash_end`.
- **Interactive user choices (`rlm.ask_user_choice`):** `user_choice_requested`, `user_choice_settled` (also rehydrated on attach/resync via `DaemonSessionSnapshot.pendingUserChoices`).
- **Compaction, retries, and refinement:** `compaction_start`, `compaction_summary_delta`, `compaction_end`, `auto_retry_start`, `auto_retry_end`, `refine_complete`, `refine_failed`.

## 5. Replay cursors and reconnect contract

Every `session_event` carries `meta: DaemonEventMeta`:

- `id`: unique event id
- `protocol`: `{ "name": "prime-agent.daemon", "version": 7 }`
- `activeSessionId`, `sequence` (`u64`), `cursor`: `{ "generation": string, "sequence": u64 }` (`DaemonEventCursor`)
- `emittedAt`: RFC 3339 timestamp
- `replayed`: `true` when emitted from the replay buffer

### Reconnect flow

1. Track the latest `meta.cursor` (`generation`, `sequence`) per attached `activeSessionId` (also initialized from `DaemonSessionSnapshot.lastEventCursor` or `session_snapshot_end.lastEventCursor`).
2. On reconnect, send `attach` with `resumeCursor: { "activeSessionId": "...", "generation": "...", "sequence": 42 }` (`DaemonResumeCursor`).
3. Inspect `session_attached.replay` (`DaemonReplayInfo`: `status` is `"complete"`, `"partial"`, or `"unavailable"`, plus `fromSequence`, `toSequence`, `fromCursor`, `toCursor`, `reason`):
   - `"complete"`: keep local transcript state and apply incoming `replayed: true` events in sequence order.
   - `"partial"` or `"unavailable"`: replace local state from `session_attached.snapshot` (or wait for `session_snapshot_begin` through `session_snapshot_end`) and render any `pendingUserChoices`.
4. If `session_binding` arrives, update `activeSessionId` from `previousActiveSessionId` to `activeSessionId` and re-attach.

## 6. Compatibility and versioning rules

- Clients must ignore unknown JSON fields and unknown `session_event.event.type` values.
- Additive commands, events, and optional fields keep `DAEMON_PROTOCOL_VERSION = 7` and bump `DAEMON_SCHEMA_REVISION` and `DAEMON_SCHEMA_ID`.
- Removing or changing the semantics of any field in this contract requires bumping `DAEMON_PROTOCOL_VERSION`.
