use std::path::Path;
use std::sync::Arc;

use serde_json::{json, Value};

use pa_types::session::FileEntry;
use pa_types::usage::{calculate_context_tokens, estimate_tokens, valid_assistant_usage};

use super::commands::RpcState;
use super::protocol::ResponseData;
use super::session::RpcEngineRequest;

const CRON_REQUIRES_DAEMON: &str = "Cron jobs require daemon mode";
const HEARTBEATS_REQUIRE_DAEMON: &str = "Heartbeats require daemon mode";
const AGENT_MESSAGING_REQUIRES_DAEMON: &str = "Agent messaging requires daemon mode";
const BASH_BACKEND_GAP: &str = "Bash execution requires the session bash executor, which is not linked into the in-process RPC transport yet; the daemon-attached RPC transport serves it";

/// # Errors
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
        "observe" => {
            let id = payload
                .get("activeSessionId")
                .and_then(Value::as_str)
                .unwrap_or_default();
            Err(format!("Unknown active session: {id}"))
        }
        "unobserve" | "abort_bash" => Ok(ResponseData::Absent),
        "bash" => Err(BASH_BACKEND_GAP.to_string()),
        unknown => Err(format!("Unknown command: {unknown}")),
    }
}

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

async fn fork(state: &Arc<RpcState>, payload: &Value) -> Result<ResponseData, String> {
    let entry_id = payload
        .get("entryId")
        .and_then(Value::as_str)
        .ok_or_else(|| "fork requires an entryId".to_string())?;
    let lease = state.session.replacement_lease().await;
    let (target_leaf, selected_text) = {
        let handle = state.session.handle().await;
        let persistence = handle.engine.session.shared_persistence();
        let mut manager = persistence.lock().await;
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

async fn clone(state: &Arc<RpcState>) -> Result<ResponseData, String> {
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

async fn fork_at(
    state: &Arc<RpcState>,
    target_leaf: Option<String>,
    selected_text: Option<String>,
    lease: tokio::sync::MutexGuard<'_, ()>,
) -> Result<ResponseData, String> {
    let persisted = {
        let handle = state.session.handle().await;
        let persistence = handle.engine.session.shared_persistence();
        let manager = persistence.lock().await;
        manager.is_persisted() && manager.get_session_file().is_some()
    };
    if !persisted {
        let _ops = state.session_ops.lock().await;
        let (branch_entries, engine) = {
            let handle = state.session.handle().await;
            let persistence = handle.engine.session.shared_persistence();
            let manager = persistence.lock().await;
            let branch_entries = branch_entries_to_leaf(&manager, target_leaf.as_deref());
            (branch_entries, handle.engine.clone())
        };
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

async fn get_fork_messages(state: &Arc<RpcState>) -> Result<ResponseData, String> {
    let handle = state.session.handle().await;
    let persistence = handle.engine.session.shared_persistence();
    let mut manager = persistence.lock().await;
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

async fn get_last_assistant_text(state: &Arc<RpcState>) -> Result<ResponseData, String> {
    let handle = state.session.handle().await;
    let message = handle.engine.session.last_assistant_message().await;
    let text = message.as_ref().and_then(assistant_text);
    Ok(ResponseData::Present(json!({ "text": text })))
}

async fn set_session_name(state: &Arc<RpcState>, payload: &Value) -> Result<ResponseData, String> {
    let name = payload
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .ok_or_else(|| "set_session_name requires a name".to_string())?;
    if name.is_empty() {
        return Err("Session name cannot be empty".to_string());
    }
    let _lease = state.session.replacement_lease().await;
    {
        let handle = state.session.handle().await;
        let persistence = handle.engine.session.shared_persistence();
        let mut manager = persistence.lock().await;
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
    manager
        .ensure_full_history()
        .await
        .map_err(|error| format!("Cannot hydrate the session history: {error:#}"))?;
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

fn assistant_text(message: &pa_types::session::AgentMessage) -> Option<String> {
    match message {
        pa_types::session::AgentMessage::Assistant(assistant) => Some(
            assistant
                .content
                .iter()
                .filter_map(|block| match block {
                    pa_types::ai::AssistantContentBlock::Text(text) => Some(text.text.clone()),
                    _ => None,
                })
                .collect::<String>(),
        ),
        _ => None,
    }
}
