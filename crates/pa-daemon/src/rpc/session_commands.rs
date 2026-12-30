//! The RPC command surface, part two: session-level commands (fork, tree
//! messages, name, export, stats, commands listing) and the scheduling
//! and agent-messaging surfaces with their TS in-process semantics. The
//! daemon-attached transport serves the gap-set commands' backends.

use std::path::Path;
use std::sync::Arc;

use serde_json::{json, Value};

use pa_types::session::FileEntry;
use pa_types::usage::{calculate_context_tokens, estimate_tokens, valid_assistant_usage};

use super::commands::RpcState;
use super::protocol::ResponseData;
use super::session::RpcEngineRequest;

/// The TS in-process error texts for the daemon-mode surfaces
/// (`InProcessAgentConnection`'s throws, verbatim).
const CRON_REQUIRES_DAEMON: &str = "Cron jobs require daemon mode";
const HEARTBEATS_REQUIRE_DAEMON: &str = "Heartbeats require daemon mode";
const AGENT_MESSAGING_REQUIRES_DAEMON: &str = "Agent messaging requires daemon mode";
/// The in-process bash executor is not ported to the Rust session engine
/// yet; the daemon-attached transport serves the command.
const BASH_BACKEND_GAP: &str = "Bash execution requires the session bash executor, which is not linked into the in-process RPC transport yet; the daemon-attached RPC transport serves it";

/// Handle one session-level command.
///
/// # Errors
/// Returns the TS in-process error text for the daemon-mode surfaces and the session-level
/// handlers' own errors.
pub async fn handle(
    state: &Arc<RpcState>,
    name: &str,
    payload: &Value,
) -> Result<ResponseData, String> {
    match name {
        "switch_session" => switch_session(state, payload).await,
        "fork" => fork(state, payload).await,
        "clone" => clone(state).await,
        "get_fork_messages" => get_fork_messages(state).await,
        "get_last_assistant_text" => get_last_assistant_text(state).await,
        "set_session_name" => set_session_name(state, payload).await,
        "get_messages" => get_messages(state).await,
        "export_html" => export_html(state, payload).await,
        "get_session_stats" => get_session_stats(state).await,
        "get_commands" => get_commands(state).await,
        // The TS in-process scheduling surface: list/get answers empty;
        // the mutating commands answer their daemon-mode errors.
        "list_schedules" => Ok(ResponseData::Present(json!({ "jobs": [] }))),
        "list_heartbeats" => Ok(ResponseData::Present(json!({ "heartbeats": [] }))),
        "get_heartbeat" => Ok(ResponseData::Present(json!({ "heartbeat": Value::Null }))),
        "add_schedule" | "cancel_schedule" => Err(CRON_REQUIRES_DAEMON.to_string()),
        "set_heartbeat" | "update_heartbeat" | "manage_heartbeat" => {
            Err(HEARTBEATS_REQUIRE_DAEMON.to_string())
        }
        "send_message"
        | "agent_messages_status"
        | "agent_messages_pause"
        | "agent_messages_resume"
        | "agent_messages_clear" => Err(AGENT_MESSAGING_REQUIRES_DAEMON.to_string()),
        // The in-process session hosts no family: the unknown-child miss
        // is the exact answer here.
        "observe" => {
            let id = payload
                .get("activeSessionId")
                .and_then(Value::as_str)
                .unwrap_or_default();
            Err(format!("Unknown active session: {id}"))
        }
        // A no-op success: this connection never observed, and no bash
        // slot exists to abort.
        "unobserve" | "abort_bash" => Ok(ResponseData::Absent),
        "bash" => Err(BASH_BACKEND_GAP.to_string()),
        unknown => Err(format!("Unknown command: {unknown}")),
    }
}

/// `switch_session`: open the session file as the connection's replacement session.
async fn switch_session(state: &Arc<RpcState>, payload: &Value) -> Result<ResponseData, String> {
    let session_path = payload
        .get("sessionPath")
        .and_then(Value::as_str)
        .ok_or_else(|| "switch_session requires a sessionPath".to_string())?;
    let outcome = state
        .session
        .replace(RpcEngineRequest::Open {
            session_path: std::path::PathBuf::from(session_path),
            reuse_lease: false,
            ready_gate: None,
        })
        .await;
    if let Err(error) = outcome {
        super::commands::restart_queue_pump(state).await;
        return Err(error);
    }
    super::commands::resume_pump(state);
    Ok(ResponseData::Present(json!({ "cancelled": false })))
}

/// `fork` (position "before" the user entry): branch the session file at
/// the entry's parent leaf and move the connection onto the fork.
async fn fork(state: &Arc<RpcState>, payload: &Value) -> Result<ResponseData, String> {
    let entry_id = payload
        .get("entryId")
        .and_then(Value::as_str)
        .ok_or_else(|| "fork requires an entryId".to_string())?;
    // One replacement lease across the leaf resolution AND the branch:
    // a switch between them would branch the retired session.
    let lease = state.session.replacement_lease().await;
    // Position "before": the entry must be a user message; the branch
    // moves to its PARENT leaf (the user row is dropped) and the
    // selected text rides the response.
    let (target_leaf, selected_text) = {
        let handle = state.session.handle().await;
        let persistence = handle.engine.session.shared_persistence();
        let mut manager = persistence.lock().await;
        // The entry lookup walks the full history: hydrate a windowed
        // session first (the plain lookup asserts on the window).
        manager
            .ensure_full_history()
            .await
            .map_err(|error| format!("Cannot hydrate the session history: {error:#}"))?;
        let Some(entry) = manager.get_entry_by_id(entry_id) else {
            return Err("Invalid entry ID for forking".to_string());
        };
        let FileEntry::Message {
            message: pa_types::session::AgentMessage::User(user),
            ..
        } = entry
        else {
            return Err("Invalid entry ID for forking".to_string());
        };
        (entry.parent_id().map(str::to_string), user.content.text())
    };
    fork_at(state, target_leaf, Some(selected_text), lease).await
}

/// `clone`: the branch moves to the CURRENT leaf (kept inclusive) with
/// no text; a session without a current entry answers the error.
async fn clone(state: &Arc<RpcState>) -> Result<ResponseData, String> {
    // One replacement lease across the leaf read AND the branch: the
    // clone branches the session its leaf was read from.
    let lease = state.session.replacement_lease().await;
    let leaf = {
        let handle = state.session.handle().await;
        let persistence = handle.engine.session.shared_persistence();
        let manager = persistence.lock().await;
        manager.get_leaf_id().map(str::to_string)
    };
    let Some(leaf_id) = leaf else {
        return Err("Cannot clone session: no current entry selected".to_string());
    };
    let response = fork_at(state, Some(leaf_id), None, lease).await?;
    // The clone response drops the fork's text.
    match response {
        ResponseData::Present(mut value) => {
            if let Some(object) = value.as_object_mut() {
                object.remove("text");
            }
            Ok(ResponseData::Present(value))
        }
        ResponseData::Absent => Ok(ResponseData::Absent),
    }
}

/// The shared fork tail: persisted sessions branch into a new file the
/// connection switches onto (a `None` leaf forks at the root into a
/// fresh session under the source); in-memory sessions rebuild in place.
async fn fork_at(
    state: &Arc<RpcState>,
    target_leaf: Option<String>,
    selected_text: Option<String>,
    lease: tokio::sync::MutexGuard<'_, ()>,
) -> Result<ResponseData, String> {
    // The caller holds the replacement lease and hands it in: reads,
    // branch, and swap serialize against a concurrent replacement.
    let persisted = {
        let handle = state.session.handle().await;
        let persistence = handle.engine.session.shared_persistence();
        let manager = persistence.lock().await;
        manager.is_persisted() && manager.get_session_file().is_some()
    };
    if !persisted {
        // The snapshot and the rebuild serialize with the other context
        // rebuilders through session_ops: a snapshot beside a concurrent
        // compaction would carry the stale branch rows.
        let _ops = state.session_ops.lock().await;
        let (branch_entries, engine) = {
            let handle = state.session.handle().await;
            let persistence = handle.engine.session.shared_persistence();
            let manager = persistence.lock().await;
            let branch_entries = branch_entries_to_leaf(&manager, target_leaf.as_deref());
            (branch_entries, handle.engine.clone())
        };
        // Settle any streaming turn before the rebuild: a turn still
        // appending would land its later messages on the new branch.
        engine.session.agent().wait_for_idle().await;
        engine.session.discard_compact_auto_refine();
        engine
            .session
            .rebuild_branch_context(branch_entries)
            .await
            .map_err(|error| format!("{error:#}"))?;
        let mut data = json!({ "cancelled": false });
        if let Some(text) = selected_text {
            data["text"] = json!(text);
        }
        return Ok(ResponseData::Present(data));
    }
    let forked_path = {
        let handle = state.session.handle().await;
        let persistence = handle.engine.session.shared_persistence();
        let manager = persistence.lock().await;
        let session_file = manager
            .get_session_file()
            .ok_or_else(|| "Persisted session is missing a session file".to_string())?
            .to_path_buf();
        let session_dir = manager.get_session_dir().to_path_buf();
        // The source session's own cwd: the fresh fork records the
        // source's, not the CLI startup cwd.
        let source_cwd = manager.get_cwd().display().to_string();
        drop(manager);
        drop(handle);
        let store = crate::session_store::SessionFile::open(&session_file)
            .map_err(|error| format!("{error:#}"))?;
        if let Some(leaf) = target_leaf.as_deref() {
            store
                .create_branched_file(leaf, &session_dir)
                .map_err(|error| format!("{error:#}"))?
                .path
        } else {
            // Fork at the root: a fresh session under the source, carrying
            // the source's RLM depth (a depth-N session's children stay
            // depth-N, so depth-0-only behavior follows the fork).
            let mut forked = crate::session_store::SessionFile::create(
                &source_cwd,
                session_file.to_str(),
                store.rlm_depth().unwrap_or(0),
            );
            let file =
                session_dir.join(crate::session_store::session_file_name(forked.session_id()));
            forked.set_path(file);
            if forked.rewrite().is_err() {
                return Err("Failed to create forked session".to_string());
            }
            forked.path
        }
    };
    let outcome = state
        .session
        .replace_locked(RpcEngineRequest::Open {
            session_path: forked_path,
            reuse_lease: false,
            ready_gate: None,
        })
        .await;
    drop(lease);
    if let Err(error) = outcome {
        super::commands::restart_queue_pump(state).await;
        return Err(error);
    }
    super::commands::resume_pump(state);
    let mut data = json!({ "cancelled": false });
    if let Some(text) = selected_text {
        data["text"] = json!(text);
    }
    Ok(ResponseData::Present(data))
}

/// The active-branch entries from the root down to `leaf` (a `None` leaf
/// is the root fork's empty branch); cycle-protected parent-chain walk.
fn branch_entries_to_leaf(
    manager: &pa_core::session::manager::SessionManager,
    leaf: Option<&str>,
) -> Vec<FileEntry> {
    let Some(leaf_id) = leaf else {
        return Vec::new();
    };
    let entries = manager.get_all_entries();
    let by_id: std::collections::HashMap<&str, &FileEntry> = entries
        .iter()
        .filter_map(|entry| entry.id().map(|id| (id, entry)))
        .collect();
    let mut path = Vec::new();
    let mut visited = std::collections::HashSet::new();
    let mut current = by_id.get(leaf_id).copied();
    while let Some(entry) = current {
        if !visited.insert(entry.id().unwrap_or_default()) {
            break;
        }
        path.push(entry.clone());
        current = entry
            .parent_id()
            .and_then(|parent| by_id.get(parent).copied());
    }
    path.reverse();
    path
}

/// `get_fork_messages`: the user messages with text, in file order.
async fn get_fork_messages(state: &Arc<RpcState>) -> Result<ResponseData, String> {
    let handle = state.session.handle().await;
    let persistence = handle.engine.session.shared_persistence();
    let mut manager = persistence.lock().await;
    // The forking list walks the full history: hydrate a windowed
    // session first.
    manager
        .ensure_full_history()
        .await
        .map_err(|error| format!("Cannot hydrate the session history: {error:#}"))?;
    let mut messages = Vec::new();
    for entry in manager.get_all_entries() {
        let FileEntry::Message {
            message: pa_types::session::AgentMessage::User(user),
            base,
            ..
        } = entry
        else {
            continue;
        };
        let text = user.content.text();
        if text.is_empty() {
            continue;
        }
        messages.push(json!({
            "entryId": base.id.clone().unwrap_or_default(),
            "text": text,
        }));
    }
    Ok(ResponseData::Present(json!({ "messages": messages })))
}

/// `get_last_assistant_text`: the last assistant message's concatenated text.
async fn get_last_assistant_text(state: &Arc<RpcState>) -> Result<ResponseData, String> {
    let handle = state.session.handle().await;
    let message = handle.engine.session.last_assistant_message().await;
    let text = message.as_ref().and_then(assistant_text);
    Ok(ResponseData::Present(json!({ "text": text })))
}

/// `set_session_name`: the durable session-info row plus the `session_info_changed` event.
async fn set_session_name(state: &Arc<RpcState>, payload: &Value) -> Result<ResponseData, String> {
    let name = payload
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .ok_or_else(|| "set_session_name requires a name".to_string())?;
    if name.is_empty() {
        return Err("Session name cannot be empty".to_string());
    }
    // Serialize the rename with any whole-session replacement (the lease
    // spans the durable write AND the event publication).
    let _lease = state.session.replacement_lease().await;
    {
        let handle = state.session.handle().await;
        let persistence = handle.engine.session.shared_persistence();
        let mut manager = persistence.lock().await;
        // The durable row owns the name: a persistence failure must
        // answer the error, not emit the change event.
        manager
            .append_session_info(name)
            .map_err(|error| format!("{error:#}"))?;
    }
    state
        .session
        .write_connection_output(json!({ "type": "session_info_changed", "name": name }))
        .await;
    Ok(ResponseData::Absent)
}

async fn get_messages(state: &Arc<RpcState>) -> Result<ResponseData, String> {
    let handle = state.session.handle().await;
    let agent = handle.engine.session.agent();
    let agent_state = agent.state().await;
    let messages: Vec<Value> = agent_state
        .messages
        .iter()
        .map(|message| serde_json::to_value(message).unwrap_or(Value::Null))
        .collect();
    Ok(ResponseData::Present(json!({ "messages": messages })))
}

/// `export_html`: the standalone viewer file over the live session; the
/// response carries the written path.
async fn export_html(state: &Arc<RpcState>, payload: &Value) -> Result<ResponseData, String> {
    let output_path = payload
        .get("outputPath")
        .and_then(Value::as_str)
        .map(str::to_string);
    let handle = state.session.handle().await;
    let persistence = handle.engine.session.shared_persistence();
    let mut manager = persistence.lock().await;
    let Some(session_file) = manager.get_session_file().map(Path::to_path_buf) else {
        return Err("Cannot export an in-memory session".to_string());
    };
    // The full-history export reads every entry: hydrate a windowed
    // session first (a plain get_all_entries asserts on the window).
    manager
        .ensure_full_history()
        .await
        .map_err(|error| format!("Cannot hydrate the session history: {error:#}"))?;
    // A relative export lands next to the SESSION's project, not the
    // CLI startup directory (a switched session's cwd owns its files).
    let output_path = match output_path {
        Some(path) => {
            let path = Path::new(&path);
            if path.is_absolute() {
                Some(path.to_path_buf())
            } else {
                Some(manager.get_cwd().join(path))
            }
        }
        None => None,
    };
    let mut entries: Vec<Value> = Vec::new();
    let mut header = Value::Null;
    for entry in manager.get_all_entries() {
        let value = serde_json::to_value(entry).unwrap_or(Value::Null);
        if matches!(entry, FileEntry::Header { .. }) {
            header = value;
            continue;
        }
        entries.push(value);
    }
    drop(manager);
    let agent = handle.engine.session.agent();
    let tools: Vec<Value> = agent
        .state()
        .await
        .tools
        .iter()
        .map(|tool| {
            json!({
                "name": tool.name(),
                "description": tool.description(),
                "parameters": tool.parameters(),
            })
        })
        .collect();
    let data = pa_core::export_html::SessionExportData {
        header,
        entries,
        leaf_id: {
            let persistence = handle.engine.session.shared_persistence();
            let manager = persistence.lock().await;
            manager.get_leaf_id().map(str::to_string)
        },
        system_prompt: Some(handle.engine.system_prompt().await),
        tools: Some(tools),
        rendered_tools: None,
    };
    drop(handle);
    let path = pa_core::export_html::export_session_to_html(
        &data,
        None,
        &state.agent_dir,
        &session_file,
        output_path
            .as_deref()
            .map(|path| path.display().to_string())
            .as_deref(),
    )
    .map_err(|error| format!("{error:#}"))?;
    Ok(ResponseData::Present(json!({ "path": path })))
}

/// `get_session_stats` (TS `getSessionStats` over `state.messages`): the
/// counts read the live context. `tokens`/`cost` are the branch's spend
/// across every compaction, as the daemon's `get_session_stats` reports it:
/// assistant rows plus the rows that bill a model call outside the loop.
async fn get_session_stats(state: &Arc<RpcState>) -> Result<ResponseData, String> {
    let handle = state.session.handle().await;
    let engine = &handle.engine;
    let agent = engine.session.agent();
    let agent_state = agent.state().await;
    let messages: Vec<Value> = agent_state
        .messages
        .iter()
        .map(|message| serde_json::to_value(message).unwrap_or(Value::Null))
        .collect();
    let persistence = engine.session.shared_persistence();
    let manager = persistence.lock().await;

    let mut user_messages = 0u64;
    let mut assistant_messages = 0u64;
    let mut tool_calls = 0u64;
    let mut tool_results = 0u64;
    for message in &messages {
        match message.get("role").and_then(Value::as_str) {
            Some("user") => user_messages += 1,
            Some("assistant") => {
                assistant_messages += 1;
                if let Some(blocks) = message.get("content").and_then(Value::as_array) {
                    tool_calls += blocks
                        .iter()
                        .filter(|block| {
                            block.get("type").and_then(Value::as_str) == Some("toolCall")
                        })
                        .count() as u64;
                }
            }
            Some("toolResult") => tool_results += 1,
            _ => {}
        }
    }
    let mut spend = pa_types::ai::Usage::default();
    for entry in manager.get_branch(None) {
        let usage = match entry {
            FileEntry::Message {
                message: pa_types::session::AgentMessage::Assistant(assistant),
                ..
            } => Some(assistant.usage),
            _ => pa_core::session::billed_row::billed_file_entry(entry).map(|row| row.usage),
        };
        if let Some(usage) = usage {
            pa_core::session_engine::compaction_exec::add_assistant_usage(&mut spend, &usage);
        }
    }
    let pa_types::ai::Usage {
        input,
        output,
        cache_read,
        cache_write,
        ..
    } = spend;
    let cost = spend.cost.total.as_f64();
    let mut session_stats = json!({
        "sessionFile": manager
            .get_session_file()
            .map(|file| file.display().to_string()),
        "sessionId": manager.get_session_id(),
        "userMessages": user_messages,
        "assistantMessages": assistant_messages,
        "toolCalls": tool_calls,
        "toolResults": tool_results,
        // `totalMessages` counts the role rows (user + assistant); the
        // port's in-context digest is a custom row and must not inflate it.
        "totalMessages": user_messages + assistant_messages,
        "tokens": {
            "input": input,
            "output": output,
            "cacheRead": cache_read,
            "cacheWrite": cache_write,
            "total": input + output + cache_read + cache_write,
        },
        "cost": cost,
    });
    let context_window = handle.model.context_window;
    if context_window > 0 {
        // The last valid assistant usage anchors the estimate; messages
        // after it add their char/4 estimates; no anchor estimates every message.
        let tokens = match messages
            .iter()
            .rposition(|message| valid_assistant_usage(message).is_some())
        {
            Some(anchor_index) => {
                let usage =
                    valid_assistant_usage(&messages[anchor_index]).expect("checked by rposition");
                calculate_context_tokens(&usage)
                    + messages[anchor_index + 1..]
                        .iter()
                        .map(estimate_tokens)
                        .sum::<u64>()
            }
            None => messages.iter().map(estimate_tokens).sum(),
        };
        session_stats["contextUsage"] = json!({
            "tokens": tokens,
            "contextWindow": context_window,
            "percent": tokens as f64 / context_window as f64 * 100.0,
        });
    }
    Ok(ResponseData::Present(session_stats))
}

/// `get_commands`: prompt templates, then skills.
async fn get_commands(state: &Arc<RpcState>) -> Result<ResponseData, String> {
    let handle = state.session.handle().await;
    let engine = &handle.engine;
    let mut commands: Vec<Value> = Vec::new();
    for template in &engine.prompt_templates {
        let mut entry = json!({
            "name": template.name,
            "source": "prompt",
            "sourceInfo": template.source_info,
        });
        if let Some(hint) = &template.argument_hint {
            entry["argumentHint"] = json!(hint);
        }
        if !template.description.is_empty() {
            entry["description"] = json!(template.description);
        }
        commands.push(entry);
    }
    for skill in &engine.skills {
        let mut entry = json!({
            "name": format!("skill:{}", skill.name),
            "source": "skill",
            "sourceInfo": skill.source_info,
        });
        if !skill.description.is_empty() {
            entry["description"] = json!(skill.description);
        }
        commands.push(entry);
    }
    Ok(ResponseData::Present(json!({ "commands": commands })))
}

/// The concatenated text blocks of one assistant message.
fn assistant_text(message: &pa_types::session::AgentMessage) -> Option<String> {
    match message {
        pa_types::session::AgentMessage::Assistant(assistant) => {
            Some(pa_types::ai::assistant_message_text(assistant))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn assistant_text_keeps_empty_selected_assistant_distinct_from_no_assistant() {
        let empty_assistant = serde_json::from_value(json!({
            "role": "assistant",
            "content": [],
            "api": "openai-completions",
            "provider": "openai",
            "model": "model",
            "usage": {
                "input": 0,
                "output": 0,
                "cacheRead": 0,
                "cacheWrite": 0,
                "totalTokens": 0,
                "cost": {
                    "input": 0,
                    "output": 0,
                    "cacheRead": 0,
                    "cacheWrite": 0,
                    "total": 0,
                },
            },
            "stopReason": "stop",
            "timestamp": 0,
        }))
        .expect("empty assistant message parses");
        assert_eq!(assistant_text(&empty_assistant), Some(String::new()));

        let custom = serde_json::from_value(json!({
            "role": "custom",
            "customType": "notice",
            "content": "text",
            "display": false,
            "timestamp": 0,
        }))
        .expect("custom message parses");
        assert_eq!(assistant_text(&custom), None);
    }
}
