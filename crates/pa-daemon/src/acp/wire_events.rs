//! Daemon session-event mapping: the TS `acpUpdatesForSessionEvent` port
//! for the wire shapes a daemon worker streams (`message_start/update/end`,
//! `tool_execution_*`, `bash_*`, `compaction_end`, `goal_update`, ...): the
//! ACP frames the daemon worker's session events produce.
//!
//! Events with no ACP counterpart (`turn_end`, `auto_retry_*`,
//! `agent_begin/end`, `session_action_update`) map to nothing, exactly like
//! the TS switch's default arm.

use serde::Deserialize as _;
use serde_json::{json, Value};

use super::meta::{prime_agent_meta, PrimeAgentCompactionMeta, PrimeAgentSessionMeta};
use super::types::{AcpCost, AcpSessionUpdate, AcpToolKind, AcpToolStatus, TextBlock};

/// Correlates streamed chunks with their owning assistant message (the
/// daemon stream carries the delta on `assistantMessageEvent`), bash
/// output chunks with the run that produced them, and session-level
/// context-window / cumulative cost accounting for `usage_update` frames.
#[derive(Debug, Default)]
pub struct WireMappingState {
    next_assistant_message_sequence: u64,
    active_assistant_message_id: Option<String>,
    active_bash_run_id: Option<String>,
    context_window: u64,
    cumulative_cost_usd: f64,
    has_cost: bool,
}

impl WireMappingState {
    /// Update the live model context window used as `size` in `usage_update`
    /// notifications.
    pub fn set_context_window(&mut self, context_window: u64) {
        self.context_window = context_window;
    }

    fn start_assistant_message(&mut self) -> String {
        self.next_assistant_message_sequence += 1;
        let id = format!(
            "prime-agent-assistant-{}",
            self.next_assistant_message_sequence
        );
        self.active_assistant_message_id = Some(id.clone());
        id
    }

    fn message_started(&mut self) -> String {
        self.active_assistant_message_id
            .clone()
            .unwrap_or_else(|| self.start_assistant_message())
    }
}

/// The assistant stop reason carried by one `message_end` event: the
/// transport keeps the newest one and reads it after the turn for the
/// stop-reason response.
pub struct AssistantStop {
    pub stop_reason: Option<pa_types::ai::StopReason>,
    pub error_message: Option<String>,
}

/// Extract the assistant stop reason from one wire event, when the event
/// settles an assistant message.
pub fn assistant_stop(event: &Value) -> Option<AssistantStop> {
    if event.get("type").and_then(Value::as_str) != Some("message_end") {
        return None;
    }
    let message = event.get("message")?;
    if message.get("role").and_then(Value::as_str) != Some("assistant") {
        return None;
    }
    Some(AssistantStop {
        stop_reason: message
            .get("stopReason")
            .and_then(|value| pa_types::ai::StopReason::deserialize(value).ok()),
        error_message: message
            .get("errorMessage")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .map(str::to_string),
    })
}

/// Token usage from one settled assistant `message_end` event.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AssistantUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_read_tokens: Option<u64>,
    pub cached_write_tokens: Option<u64>,
    pub total_tokens: u64,
}

/// Extract token usage from a valid assistant `message_end` event
/// (skipping aborted and error stops, matching `pa_types::usage`).
pub fn assistant_usage(event: &Value) -> Option<AssistantUsage> {
    if event.get("type").and_then(Value::as_str) != Some("message_end") {
        return None;
    }
    let message = event.get("message")?;
    let usage = pa_types::usage::valid_assistant_usage(message)?;
    let input_tokens = usage.get("input").and_then(Value::as_u64).unwrap_or(0);
    let output_tokens = usage.get("output").and_then(Value::as_u64).unwrap_or(0);
    let cached_read_tokens = usage.get("cacheRead").and_then(Value::as_u64);
    let cached_write_tokens = usage.get("cacheWrite").and_then(Value::as_u64);
    let total_tokens = pa_types::usage::calculate_context_tokens(&usage);
    Some(AssistantUsage {
        input_tokens,
        output_tokens,
        cached_read_tokens,
        cached_write_tokens,
        total_tokens,
    })
}

/// Map one daemon session event to zero or more ACP updates.
pub fn wire_updates(event: &Value, state: &mut WireMappingState) -> Vec<AcpSessionUpdate> {
    let event_type = event
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    match event_type {
        "message_start" => {
            if event
                .get("message")
                .and_then(|message| message.get("role"))
                .and_then(Value::as_str)
                == Some("assistant")
            {
                state.start_assistant_message();
            }
            Vec::new()
        }
        "message_update" => {
            let message = event.get("message");
            if message
                .and_then(|message| message.get("role"))
                .and_then(Value::as_str)
                != Some("assistant")
            {
                return Vec::new();
            }
            let stream = event.get("assistantMessageEvent");
            let delta = stream
                .and_then(|stream| stream.get("delta"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            if delta.is_empty() {
                return Vec::new();
            }
            let message_id = state.message_started();
            match stream
                .and_then(|stream| stream.get("type"))
                .and_then(Value::as_str)
            {
                Some("thinking_delta") => vec![AcpSessionUpdate::AgentThoughtChunk {
                    message_id,
                    content: TextBlock::new(delta),
                }],
                Some("text_delta") => vec![AcpSessionUpdate::AgentMessageChunk {
                    message_id,
                    content: TextBlock::new(delta),
                }],
                _ => Vec::new(),
            }
        }
        "message_end" => {
            let mut updates = Vec::new();
            if let Some(message) = event.get("message") {
                if message.get("role").and_then(Value::as_str) == Some("assistant") {
                    state.active_assistant_message_id = None;
                    if let Some(usage) = pa_types::usage::valid_assistant_usage(message) {
                        let used = pa_types::usage::calculate_context_tokens(&usage);
                        let cost_delta = usage
                            .get("cost")
                            .and_then(|cost| cost.get("total"))
                            .and_then(Value::as_f64)
                            .filter(|amount| amount.is_finite() && *amount >= 0.0);
                        if let Some(delta) = cost_delta {
                            state.cumulative_cost_usd += delta;
                            state.has_cost = true;
                        }
                        let cost = state.has_cost.then(|| AcpCost {
                            amount: state.cumulative_cost_usd,
                            currency: "USD".to_string(),
                        });
                        updates.push(AcpSessionUpdate::UsageUpdate {
                            used,
                            size: state.context_window,
                            cost,
                        });
                    }
                }
            }
            updates
        }
        "tool_execution_start" => {
            let tool_call_id = event
                .get("toolCallId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let tool_name = event
                .get("toolName")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let args = event.get("args").cloned().unwrap_or(Value::Null);
            let cell = if pa_types::ai::is_python_tool_name(&tool_name) {
                args.get("code").and_then(Value::as_str).map(str::to_string)
            } else {
                None
            };
            let title = if pa_types::ai::is_python_tool_name(&tool_name) {
                "Python cell".to_string()
            } else {
                tool_name.clone()
            };
            vec![AcpSessionUpdate::ToolCall {
                tool_call_id,
                title,
                kind: AcpToolKind::of_tool(&tool_name),
                status: AcpToolStatus::InProgress,
                raw_input: match cell {
                    Some(code) => json!({ "code": code }),
                    None => args,
                },
            }]
        }
        "tool_execution_update" => {
            let tool_call_id = event
                .get("toolCallId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let Some(text) = tool_result_text(event.get("partialResult")) else {
                return Vec::new();
            };
            vec![AcpSessionUpdate::ToolCallUpdate {
                tool_call_id,
                status: Some(AcpToolStatus::InProgress),
                content: Some(vec![super::types::ToolCallContent::new(text)]),
                meta: None,
            }]
        }
        "tool_execution_end" => {
            let tool_call_id = event
                .get("toolCallId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let is_error = event
                .get("isError")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let result = event.get("result");
            let mut content_blocks = Vec::new();
            if let Some(text) = tool_result_text(result) {
                content_blocks.push(super::types::ToolCallContent::new(text));
            }
            content_blocks.extend(tool_result_images(result));
            let rich = ipython_rich_output(result);
            let update = AcpSessionUpdate::ToolCallUpdate {
                tool_call_id,
                status: Some(if is_error {
                    AcpToolStatus::Failed
                } else {
                    AcpToolStatus::Completed
                }),
                content: (!content_blocks.is_empty()).then_some(content_blocks),
                meta: rich.map(|rich| {
                    prime_agent_meta(&PrimeAgentSessionMeta {
                        ipython: Some(rich),
                        ..Default::default()
                    })
                }),
            };
            vec![update]
        }
        // User-level bash runs outside the tool-call lifecycle: a synthetic
        // tool call keyed by run id keeps the streamed chunks addressable.
        "bash_start" => {
            let command = event
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let run_id = event
                .get("runId")
                .and_then(Value::as_str)
                .map(str::to_string);
            state.active_bash_run_id.clone_from(&run_id);
            vec![AcpSessionUpdate::ToolCall {
                tool_call_id: bash_tool_call_id(run_id),
                title: command.clone(),
                kind: AcpToolKind::Execute,
                status: AcpToolStatus::InProgress,
                raw_input: json!({ "command": command }),
            }]
        }
        "bash_output" => {
            let chunk = event
                .get("chunk")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            vec![AcpSessionUpdate::ToolCallUpdate {
                tool_call_id: bash_tool_call_id(state.active_bash_run_id.clone()),
                status: Some(AcpToolStatus::InProgress),
                content: Some(vec![super::types::ToolCallContent::new(chunk)]),
                meta: None,
            }]
        }
        "bash_end" => {
            let run_id = event
                .get("runId")
                .and_then(Value::as_str)
                .map(str::to_string);
            if state.active_bash_run_id == run_id {
                state.active_bash_run_id = None;
            }
            let completed = event.get("exitCode").and_then(Value::as_i64) == Some(0)
                && !event
                    .get("cancelled")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
            vec![AcpSessionUpdate::ToolCallUpdate {
                tool_call_id: bash_tool_call_id(run_id),
                status: Some(if completed {
                    AcpToolStatus::Completed
                } else {
                    AcpToolStatus::Failed
                }),
                content: None,
                meta: None,
            }]
        }
        "goal_update" => {
            let goal = event.get("goal");
            vec![AcpSessionUpdate::SessionInfoUpdate {
                meta: prime_agent_meta(&PrimeAgentSessionMeta {
                    goal: Some(super::meta::PrimeAgentGoalMeta {
                        status: goal
                            .and_then(|goal| goal.get("status"))
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        objective: goal
                            .and_then(|goal| goal.get("objective"))
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        token_budget: goal
                            .and_then(|goal| goal.get("tokenBudget"))
                            .and_then(Value::as_u64),
                        tokens_used: goal
                            .and_then(|goal| goal.get("tokensUsed"))
                            .and_then(Value::as_u64),
                    }),
                    ..Default::default()
                }),
            }]
        }
        "compaction_end" => {
            let result = event.get("result");
            vec![AcpSessionUpdate::SessionInfoUpdate {
                meta: prime_agent_meta(&PrimeAgentSessionMeta {
                    compaction: Some(PrimeAgentCompactionMeta {
                        tokens_before: result
                            .and_then(|result| result.get("tokensBefore"))
                            .and_then(Value::as_u64),
                        summary: result
                            .and_then(|result| result.get("summary"))
                            .and_then(Value::as_str)
                            .map(str::to_string),
                    }),
                    ..Default::default()
                }),
            }]
        }
        "rlm_child_update" => {
            let child = event.get("child");
            vec![AcpSessionUpdate::SessionInfoUpdate {
                meta: prime_agent_meta(&PrimeAgentSessionMeta {
                    subagents: Some(vec![super::meta::PrimeAgentSubagentMeta {
                        id: child
                            .and_then(|child| child.get("id"))
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        session_name: child
                            .and_then(|child| child.get("sessionName"))
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        status: child
                            .and_then(|child| child.get("status"))
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        model: child
                            .and_then(|child| child.get("model"))
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        depth: None,
                        token_count: child
                            .and_then(|child| child.get("tokenCount"))
                            .and_then(Value::as_u64),
                        error: child
                            .and_then(|child| child.get("error"))
                            .and_then(Value::as_str)
                            .map(str::to_string),
                    }]),
                    ..Default::default()
                }),
            }]
        }
        "refine_complete" => {
            let result = event.get("result");
            let changes = result
                .and_then(|result| result.get("appliedEdits"))
                .and_then(Value::as_array)
                .map(|edits| {
                    edits
                        .iter()
                        .filter(|edit| edit.get("applied") == Some(&json!(true)))
                        .filter_map(|edit| {
                            let action = edit.get("action").and_then(Value::as_str)?;
                            let kind = edit.get("kind").and_then(Value::as_str)?;
                            let id = edit.get("id").and_then(Value::as_str)?;
                            Some(format!("{action} {kind}:{id}"))
                        })
                        .collect::<Vec<String>>()
                });
            vec![AcpSessionUpdate::SessionInfoUpdate {
                meta: prime_agent_meta(&PrimeAgentSessionMeta {
                    refinement: Some(super::meta::PrimeAgentRefinementMeta {
                        status: "complete".to_string(),
                        summary: result
                            .and_then(|result| result.get("summary"))
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        changes,
                        error: None,
                    }),
                    ..Default::default()
                }),
            }]
        }
        "refine_failed" => {
            vec![AcpSessionUpdate::SessionInfoUpdate {
                meta: prime_agent_meta(&PrimeAgentSessionMeta {
                    refinement: Some(super::meta::PrimeAgentRefinementMeta {
                        status: "failed".to_string(),
                        summary: None,
                        changes: None,
                        error: event
                            .get("error")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                    }),
                    ..Default::default()
                }),
            }]
        }
        "ipython_sent_agent_message" => {
            let message = event.get("message");
            vec![AcpSessionUpdate::SessionInfoUpdate {
                meta: prime_agent_meta(&PrimeAgentSessionMeta {
                    agent_message: Some(super::meta::PrimeAgentAgentMessageMeta {
                        tool_call_id: event
                            .get("toolCallId")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        target: message
                            .and_then(|message| message.get("target"))
                            .and_then(|target| {
                                target
                                    .get("sessionName")
                                    .or_else(|| target.get("sessionId"))
                            })
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        delivery_status: message
                            .and_then(|message| message.get("deliveryStatus"))
                            .and_then(Value::as_str)
                            .map(str::to_string),
                    }),
                    ..Default::default()
                }),
            }]
        }
        _ => Vec::new(),
    }
}

/// The synthetic tool-call id of a user-level bash run:
/// `prime-agent-bash-<runId>`; a run without an id keys the bare prefix
/// (TS `bashToolCallId`).
fn bash_tool_call_id(run_id: Option<String>) -> String {
    match run_id {
        Some(run_id) => format!("prime-agent-bash-{run_id}"),
        None => "prime-agent-bash".to_string(),
    }
}

/// TS `toolResultText`: the text of a tool result, wherever the engine
/// carries it. Empty text blocks drop out before the join and an empty
/// text yields `None`, so no update carries empty content (the TS call
/// site's `text ? { content } : {}`).
fn tool_result_text(result: Option<&Value>) -> Option<String> {
    let result = result?;
    if let Some(text) = result.as_str() {
        return (!text.is_empty()).then(|| text.to_string());
    }
    if let Some(output) = result.get("output").and_then(Value::as_str) {
        return (!output.is_empty()).then(|| output.to_string());
    }
    let content = result.get("content")?.as_array()?;
    let parts: Vec<String> = content
        .iter()
        .filter_map(|block| {
            (block.get("type").and_then(Value::as_str) == Some("text"))
                .then(|| {
                    block
                        .get("text")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .flatten()
        })
        .filter(|text| !text.is_empty())
        .collect();
    (!parts.is_empty()).then(|| parts.join("\n"))
}

/// Extract image content blocks from a tool result for ACP `tool_call_update` content.
fn tool_result_images(result: Option<&Value>) -> Vec<super::types::ToolCallContent> {
    let Some(content) = result
        .and_then(|result| result.get("content"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    content
        .iter()
        .filter_map(|block| {
            if block.get("type").and_then(Value::as_str) != Some("image") {
                return None;
            }
            let data = block.get("data").and_then(Value::as_str)?;
            let mime_type = block.get("mimeType").and_then(Value::as_str)?;
            Some(super::types::ToolCallContent::image(data, mime_type))
        })
        .collect()
}

/// Decoded byte length of a base64 payload, without materializing it.
fn base64_byte_length(data: &str) -> u64 {
    let padding = if data.ends_with("==") {
        2
    } else {
        u64::from(data.ends_with('='))
    };
    (data.len() as u64 * 3 / 4).saturating_sub(padding)
}

/// Media and diffs ride the namespaced meta.
fn ipython_rich_output(result: Option<&Value>) -> Option<Value> {
    let details = result?.get("details")?;
    let attachments = details
        .get("attachments")
        .and_then(Value::as_array)
        .map(|attachments| {
            attachments
                .iter()
                .map(|attachment| {
                    let mut row = serde_json::Map::new();
                    if let Some(mime_type) = attachment.get("mimeType").and_then(Value::as_str) {
                        row.insert("mimeType".to_string(), json!(mime_type));
                    }
                    if let Some(path) = attachment.get("path").and_then(Value::as_str) {
                        row.insert("path".to_string(), json!(path));
                    }
                    if let Some(bytes) =
                        attachment.get("bytes").and_then(Value::as_u64).or_else(|| {
                            attachment
                                .get("data")
                                .and_then(Value::as_str)
                                .map(base64_byte_length)
                        })
                    {
                        row.insert("bytes".to_string(), json!(bytes));
                    }
                    Value::Object(row)
                })
                .collect::<Vec<_>>()
        })
        .filter(|attachments| !attachments.is_empty());
    let diff_count = details
        .get("diffs")
        .and_then(Value::as_array)
        .map(|diffs| diffs.len() as u64);
    if attachments.is_none() && diff_count.is_none() {
        return None;
    }
    let mut meta = serde_json::Map::new();
    if let Some(attachments) = attachments {
        meta.insert("attachments".to_string(), Value::Array(attachments));
    }
    if let Some(diff_count) = diff_count {
        meta.insert("diffCount".to_string(), json!(diff_count));
    }
    Some(Value::Object(meta))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assistant_deltas_map_to_chunks() {
        let mut state = WireMappingState::default();
        let updates = wire_updates(
            &json!({
                "type": "message_update",
                "message": { "role": "assistant" },
                "assistantMessageEvent": { "type": "thinking_delta", "delta": "think" },
            }),
            &mut state,
        );
        assert_eq!(updates.len(), 1);
        assert_eq!(
            serde_json::to_value(&updates[0]).unwrap()["sessionUpdate"],
            "agent_thought_chunk"
        );
        let updates = wire_updates(
            &json!({
                "type": "message_update",
                "message": { "role": "assistant" },
                "assistantMessageEvent": { "type": "text_delta", "delta": "answer" },
            }),
            &mut state,
        );
        assert_eq!(updates.len(), 1);
        assert_eq!(
            serde_json::to_value(&updates[0]).unwrap()["sessionUpdate"],
            "agent_message_chunk"
        );
    }

    #[test]
    fn goal_update_maps_to_the_namespaced_goal_meta() {
        // The GoalState fields the meta carries,
        // nothing else.
        let mut state = WireMappingState::default();
        let updates = wire_updates(
            &json!({
                "type": "goal_update",
                "goal": {
                    "active": true,
                    "status": "active",
                    "goalId": "g1",
                    "objective": "Name a river",
                    "tokenBudget": 500,
                    "tokensUsed": 0,
                    "timeUsedSeconds": 0,
                    "continuationsUsed": 0,
                },
            }),
            &mut state,
        );
        assert_eq!(updates.len(), 1);
        let value = serde_json::to_value(&updates[0]).unwrap();
        assert_eq!(value["sessionUpdate"], "session_info_update");
        assert_eq!(
            value["_meta"]["ai.primeintellect.prime-agent"]["goal"],
            json!({
                "status": "active",
                "objective": "Name a river",
                "tokenBudget": 500,
                "tokensUsed": 0,
            })
        );
    }

    #[test]
    fn user_messages_and_lifecycle_events_map_to_nothing() {
        let mut state = WireMappingState::default();
        for event_type in [
            "message_start",
            "message_end",
            "turn_end",
            "agent_begin",
            "session_action_update",
            "auto_retry_start",
        ] {
            let updates = wire_updates(
                &json!({ "type": event_type, "message": { "role": "user" } }),
                &mut state,
            );
            assert!(updates.is_empty(), "{event_type} maps to nothing");
        }
    }

    #[test]
    fn tool_calls_and_completions_map_like_the_ts_adapter() {
        let mut state = WireMappingState::default();
        let updates = wire_updates(
            &json!({
                "type": "tool_execution_start",
                "toolCallId": "call-1",
                "toolName": "ipython",
                "args": { "code": "print(1)" },
            }),
            &mut state,
        );
        let value = serde_json::to_value(&updates[0]).unwrap();
        assert_eq!(value["sessionUpdate"], "tool_call");
        assert_eq!(value["title"], "Python cell");
        assert_eq!(value["rawInput"], json!({ "code": "print(1)" }));
        let updates = wire_updates(
            &json!({
                "type": "tool_execution_end",
                "toolCallId": "call-1",
                "result": { "output": "1\n" },
                "isError": false,
            }),
            &mut state,
        );
        let value = serde_json::to_value(&updates[0]).unwrap();
        assert_eq!(value["sessionUpdate"], "tool_call_update");
        assert_eq!(value["status"], "completed");
        assert_eq!(value["content"][0]["content"]["text"], "1\n");
    }

    #[test]
    fn compaction_end_publishes_the_meta_payload() {
        let mut state = WireMappingState::default();
        let updates = wire_updates(
            &json!({
                "type": "compaction_end",
                "result": { "tokensBefore": 4200, "summary": "a summary" },
            }),
            &mut state,
        );
        let value = serde_json::to_value(&updates[0]).unwrap();
        assert_eq!(value["sessionUpdate"], "session_info_update");
        assert_eq!(
            value["_meta"]["ai.primeintellect.prime-agent"]["compaction"],
            json!({ "tokensBefore": 4200, "summary": "a summary" })
        );
    }

    #[test]
    fn assistant_stop_reason_is_captured_from_message_end() {
        let stop = assistant_stop(&json!({
            "type": "message_end",
            "message": { "role": "assistant", "stopReason": "length" },
        }))
        .expect("assistant message_end");
        assert_eq!(stop.stop_reason, Some(pa_types::ai::StopReason::Length));
        assert!(assistant_stop(&json!({
            "type": "message_end",
            "message": { "role": "user" },
        }))
        .is_none());
    }

    #[test]
    fn empty_tool_results_carry_no_content() {
        let mut state = WireMappingState::default();
        let updates = wire_updates(
            &json!({
                "type": "tool_execution_end",
                "toolCallId": "t1",
                "result": { "output": "" },
                "isError": false,
            }),
            &mut state,
        );
        let value = serde_json::to_value(&updates[0]).unwrap();
        assert_eq!(value["sessionUpdate"], "tool_call_update");
        assert_eq!(value["status"], "completed");
        assert!(value.get("content").is_none(), "no empty content: {value}");
    }

    #[test]
    fn empty_text_blocks_drop_out_of_the_joined_result() {
        let mut state = WireMappingState::default();
        let updates = wire_updates(
            &json!({
                "type": "tool_execution_end",
                "toolCallId": "t1",
                "result": { "content": [
                    { "type": "text", "text": "" },
                    { "type": "text", "text": "a" },
                ] },
                "isError": false,
            }),
            &mut state,
        );
        let value = serde_json::to_value(&updates[0]).unwrap();
        assert_eq!(value["content"][0]["content"]["text"], "a");
    }

    fn namespaced(update: &AcpSessionUpdate) -> Value {
        update.to_bare_value()["_meta"]["ai.primeintellect.prime-agent"].clone()
    }

    #[test]
    fn rlm_child_update_maps_to_the_subagents_meta() {
        let mut state = WireMappingState::default();
        let updates = wire_updates(
            &json!({
                "type": "rlm_child_update",
                "child": {
                    "id": "child-1",
                    "parentId": "node-1",
                    "activeSessionId": "child-live",
                    "sessionName": "worker-a",
                    "model": "z-ai/glm-5.3-flash",
                    "label": "run the lane task",
                    "status": "running",
                    "durationMs": 500,
                    "sessionDir": "/sessions/child-1",
                },
            }),
            &mut state,
        );
        let value = updates[0].to_bare_value();
        assert_eq!(value["sessionUpdate"], "session_info_update");
        assert_eq!(
            namespaced(&updates[0])["subagents"],
            json!([{
                "id": "child-1",
                "sessionName": "worker-a",
                "status": "running",
                "model": "z-ai/glm-5.3-flash",
            }])
        );
        let updates = wire_updates(
            &json!({
                "type": "rlm_child_update",
                "child": {
                    "id": "child-2",
                    "status": "cancelled",
                    "error": "Deleted by parent orchestrator",
                },
            }),
            &mut state,
        );
        assert_eq!(
            namespaced(&updates[0])["subagents"],
            json!([{
                "id": "child-2",
                "status": "cancelled",
                "error": "Deleted by parent orchestrator",
            }])
        );
    }

    #[test]
    fn refine_complete_maps_the_applied_edits_changes() {
        let mut state = WireMappingState::default();
        let updates = wire_updates(
            &json!({
                "type": "refine_complete",
                "result": {
                    "id": "ref-1",
                    "summary": "applied 2 edits",
                    "appliedEdits": [
                        { "action": "create", "kind": "memory", "id": "x", "applied": true },
                        { "action": "update", "kind": "skill", "id": "y", "applied": true },
                        { "action": "delete", "kind": "prompt", "id": "z", "applied": false },
                    ],
                },
            }),
            &mut state,
        );
        assert_eq!(
            namespaced(&updates[0])["refinement"],
            json!({
                "status": "complete",
                "summary": "applied 2 edits",
                "changes": ["create memory:x", "update skill:y"],
            })
        );
        let updates = wire_updates(
            &json!({
                "type": "refine_complete",
                "result": { "id": "ref-2", "summary": "no edits" },
            }),
            &mut state,
        );
        assert_eq!(
            namespaced(&updates[0])["refinement"],
            json!({ "status": "complete", "summary": "no edits" })
        );
    }

    #[test]
    fn refine_failed_maps_the_error_meta() {
        let mut state = WireMappingState::default();
        let updates = wire_updates(
            &json!({ "type": "refine_failed", "error": "Summarization failed: no responses" }),
            &mut state,
        );
        assert_eq!(
            namespaced(&updates[0])["refinement"],
            json!({ "status": "failed", "error": "Summarization failed: no responses" })
        );
    }

    #[test]
    fn ipython_sent_agent_message_maps_the_target_fallback() {
        let mut state = WireMappingState::default();
        let updates = wire_updates(
            &json!({
                "type": "ipython_sent_agent_message",
                "toolCallId": "t7",
                "message": {
                    "id": "agentmsg_1",
                    "message": "Ping.",
                    "deliveryStatus": "delivered",
                    "target": {
                        "activeSessionId": "peer-live",
                        "sessionId": "peer-session",
                        "sessionName": "Worker",
                    },
                },
            }),
            &mut state,
        );
        assert_eq!(
            namespaced(&updates[0])["agentMessage"],
            json!({
                "toolCallId": "t7",
                "target": "Worker",
                "deliveryStatus": "delivered",
            })
        );
        let updates = wire_updates(
            &json!({
                "type": "ipython_sent_agent_message",
                "toolCallId": "t8",
                "message": {
                    "id": "agentmsg_2",
                    "message": "Ping.",
                    "deliveryStatus": "queued",
                    "target": {
                        "activeSessionId": "peer-live",
                        "sessionId": "peer-session",
                    },
                },
            }),
            &mut state,
        );
        assert_eq!(
            namespaced(&updates[0])["agentMessage"],
            json!({
                "toolCallId": "t8",
                "target": "peer-session",
                "deliveryStatus": "queued",
            })
        );
    }

    #[test]
    fn assistant_message_end_emits_usage_update_and_accumulates_cost() {
        let mut state = WireMappingState::default();
        state.set_context_window(128_000);
        let first = json!({
            "type": "message_end",
            "message": {
                "role": "assistant",
                "stopReason": "toolUse",
                "usage": {
                    "input": 100,
                    "output": 40,
                    "cacheRead": 20,
                    "cacheWrite": 10,
                    "totalTokens": 170,
                    "cost": { "total": 0.0025 },
                },
            },
        });
        let updates = wire_updates(&first, &mut state);
        assert_eq!(updates.len(), 1);
        assert_eq!(
            updates[0].to_bare_value(),
            json!({
                "sessionUpdate": "usage_update",
                "used": 170,
                "size": 128_000,
                "cost": { "amount": 0.0025, "currency": "USD" },
            })
        );
        assert_eq!(
            assistant_usage(&first),
            Some(AssistantUsage {
                input_tokens: 100,
                output_tokens: 40,
                cached_read_tokens: Some(20),
                cached_write_tokens: Some(10),
                total_tokens: 170,
            })
        );

        let second = json!({
            "type": "message_end",
            "message": {
                "role": "assistant",
                "stopReason": "stop",
                "usage": {
                    "input": 200,
                    "output": 50,
                    "cacheRead": 0,
                    "cacheWrite": 0,
                    "totalTokens": 250,
                    "cost": { "total": 0.005 },
                },
            },
        });
        let updates = wire_updates(&second, &mut state);
        assert_eq!(updates.len(), 1);
        let value = updates[0].to_bare_value();
        assert_eq!(value["sessionUpdate"], "usage_update");
        assert_eq!(value["used"], 250);
        assert_eq!(value["size"], 128_000);
        let amount = value["cost"]["amount"].as_f64().unwrap();
        assert!((amount - 0.0075).abs() < 1e-12, "cumulative cost: {amount}");
        assert_eq!(value["cost"]["currency"], "USD");

        // Error and aborted stops emit no usage_update and return no usage.
        for stop_reason in ["error", "aborted"] {
            let skipped = json!({
                "type": "message_end",
                "message": {
                    "role": "assistant",
                    "stopReason": stop_reason,
                    "usage": { "input": 10, "output": 5, "totalTokens": 15, "cost": { "total": 1.0 } },
                },
            });
            assert!(wire_updates(&skipped, &mut state).is_empty());
            assert_eq!(assistant_usage(&skipped), None);
        }
    }

    #[test]
    fn tool_execution_update_maps_live_python_chunks() {
        let mut state = WireMappingState::default();
        let updates = wire_updates(
            &json!({
                "type": "tool_execution_update",
                "toolCallId": "py-1",
                "partialResult": {
                    "content": [{ "type": "text", "text": "hello stdout\n" }],
                    "details": { "status": "ok" },
                },
            }),
            &mut state,
        );
        assert_eq!(updates.len(), 1);
        let value = updates[0].to_bare_value();
        assert_eq!(value["sessionUpdate"], "tool_call_update");
        assert_eq!(value["toolCallId"], "py-1");
        assert_eq!(value["status"], "in_progress");
        assert_eq!(
            value["content"],
            json!([{ "type": "content", "content": { "type": "text", "text": "hello stdout\n" } }])
        );

        let empty = wire_updates(
            &json!({
                "type": "tool_execution_update",
                "toolCallId": "py-1",
                "partialResult": { "content": [{ "type": "text", "text": "" }] },
            }),
            &mut state,
        );
        assert!(empty.is_empty(), "empty partial updates emit no frame");
    }

    #[test]
    fn tool_execution_end_maps_acp_image_content_and_ipython_attachments() {
        let mut state = WireMappingState::default();
        let updates = wire_updates(
            &json!({
                "type": "tool_execution_end",
                "toolCallId": "py-2",
                "isError": false,
                "result": {
                    "content": [
                        { "type": "text", "text": "rendered" },
                        { "type": "image", "data": "iVBORw==", "mimeType": "image/png" },
                    ],
                    "details": {
                        "attachments": [
                            { "mimeType": "image/png", "path": "/tmp/a.png", "bytes": 4 },
                            { "mimeType": "video/mp4", "path": "/tmp/clip.mp4", "data": "QUJDRA==" },
                        ],
                    },
                },
            }),
            &mut state,
        );
        assert_eq!(updates.len(), 1);
        let value = updates[0].to_bare_value();
        assert_eq!(value["sessionUpdate"], "tool_call_update");
        assert_eq!(value["status"], "completed");
        assert_eq!(
            value["content"],
            json!([
                { "type": "content", "content": { "type": "text", "text": "rendered" } },
                { "type": "content", "content": { "type": "image", "data": "iVBORw==", "mimeType": "image/png" } },
            ])
        );
        assert_eq!(
            namespaced(&updates[0])["ipython"]["attachments"],
            json!([
                { "mimeType": "image/png", "path": "/tmp/a.png", "bytes": 4 },
                { "mimeType": "video/mp4", "path": "/tmp/clip.mp4", "bytes": 4 },
            ])
        );
    }

    #[test]
    fn assistant_stop_captures_error_message() {
        let stop = assistant_stop(&json!({
            "type": "message_end",
            "message": {
                "role": "assistant",
                "stopReason": "error",
                "errorMessage": "401 unauthorized",
            },
        }))
        .expect("assistant message_end");
        assert_eq!(stop.stop_reason, Some(pa_types::ai::StopReason::Error));
        assert_eq!(stop.error_message.as_deref(), Some("401 unauthorized"));
    }
}
