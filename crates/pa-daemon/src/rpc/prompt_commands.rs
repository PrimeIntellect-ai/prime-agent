use std::sync::atomic::Ordering;
use std::sync::Arc;

use serde_json::Value;

use pa_agent::types::AgentEvent;
use pa_agent::types::AgentMessage;
use pa_core::session_engine::session_commands::{
    execute_session_command, session_command_echo_row, SessionCommandParams,
};
use pa_core::session_engine::session_events::agent_event_json;
use pa_core::session_engine::{PromptOptions, PromptOutcome};
use pa_types::session::CustomMessage;

use super::commands::{compaction_frame, kick_queue_pump, resume_pump, RpcState};
use super::protocol::{self, ResponseData};

/// # Errors
pub async fn prompt(state: &Arc<RpcState>, payload: &Value) -> Result<ResponseData, String> {
    let message = payload
        .get("message")
        .and_then(Value::as_str)
        .ok_or_else(|| "prompt requires a message".to_string())?;
    let images = protocol::command_images(payload);
    let behavior = protocol::command_streaming_behavior(payload);
    let handle = state.session.handle().await;
    let engine = handle.engine.clone();
    let admission = engine
        .session
        .prompt_with_images(
            message,
            images.clone(),
            PromptOptions {
                streaming_behavior: behavior,
                return_after_accepted: true,
                ..PromptOptions::default()
            },
        )
        .await
        .map_err(|error| format!("{error:#}"))?;
    resume_pump(state);
    let PromptOutcome::SessionCommand(command) = admission else {
        kick_queue_pump(state, &engine);
        return Ok(ResponseData::Absent);
    };
    let model = handle.model.clone();
    let api_key = handle.api_key.clone();
    let command_result =
        run_session_command(state, engine.clone(), &command, model, api_key, &images).await;
    drop(handle);
    kick_queue_pump(state, &engine);
    command_result?;
    Ok(ResponseData::Absent)
}

async fn write_command_row(state: &RpcState, message: &CustomMessage) {
    let custom = pa_agent::types::CustomAgentMessage {
        role: "custom".to_string(),
        payload: serde_json::to_value(message).unwrap_or(serde_json::Value::Null),
    };
    for event in [
        AgentEvent::MessageStart {
            message: AgentMessage::Custom(custom.clone()),
        },
        AgentEvent::MessageEnd {
            message: AgentMessage::Custom(custom),
        },
    ] {
        if let Some(event) = agent_event_json(&event) {
            state.session.write_connection_output(event).await;
        }
    }
}

async fn run_session_command(
    state: &Arc<RpcState>,
    engine: Arc<pa_core::session_engine::engine::SessionEngine>,
    command: &pa_core::session_engine::slash_commands::SessionSlashCommand,
    model: pa_types::ai::Model,
    api_key: Option<String>,
    images: &[pa_agent::types::ImageContent],
) -> Result<(), String> {
    let is_compact = command.name == "compact";
    let frame_instructions = if is_compact && !command.args.is_empty() {
        Some(command.args.as_str())
    } else {
        None
    };
    write_command_row(state, &session_command_echo_row(command)).await;
    if is_compact {
        state.compacting.fetch_add(1, Ordering::SeqCst);
        engine.session.agent().abort();
        engine.session.agent().wait_for_idle().await;
        state
            .session
            .write_connection_output(compaction_frame(
                "compaction_start",
                frame_instructions,
                None,
            ))
            .await;
    }
    let mut execution = {
        let _ops = state.session_ops.lock().await;
        let mut autonomous = state.autonomous.lock().await;
        let mut params = SessionCommandParams {
            model: &model,
            compaction_abort: None,
            api_key: api_key.clone(),
            autonomous: &mut autonomous,
        };
        // The executor never errors out of the call: failures ride
        // `execution.error` and the session events.
        execute_session_command(&engine, &mut params, command, images).await
    };
    if let Some(pending) = execution.pending_refinement.take() {
        let state = Arc::clone(state);
        let engine = Arc::clone(&engine);
        tokio::spawn(async move {
            let result = pending
                .await
                .unwrap_or_else(|error| Err(anyhow::anyhow!("refinement task failed: {error}")));
            // Hold a read lease only while emitting the completed result; a
            // replaced session must not receive the old job's rows or events.
            let current = state.session.handle().await;
            if !Arc::ptr_eq(&current.engine, &engine) {
                return;
            }
            match result {
                Ok(committed) => {
                    for row in committed.rows {
                        write_command_row(&state, &row).await;
                    }
                    state
                        .session
                        .write_connection_output(serde_json::json!({
                            "type": "refine_complete",
                            "result": committed.result,
                        }))
                        .await;
                }
                Err(error) => {
                    state.session.write_connection_output(serde_json::json!({ "type": "refine_failed", "error": format!("{error:#}") })).await;
                }
            }
        });
    }
    if is_compact {
        // The post-compaction kernel notice rides between the start and
        // the settled end (the ACP seam's order).
        if let Some(message) = execution
            .compaction
            .as_ref()
            .and_then(|compaction| compaction.ipython_state.as_ref())
        {
            write_command_row(state, message).await;
        }
        state.compacting.fetch_sub(1, Ordering::SeqCst);
        let result = execution.compaction.as_ref().map(|compaction| {
            crate::compaction::compaction_result_value(&compaction.result, &compaction.entry)
        });
        state
            .session
            .write_connection_output(compaction_frame(
                "compaction_end",
                frame_instructions,
                result.as_ref(),
            ))
            .await;
    }
    for message in execution.messages.iter().skip(1) {
        write_command_row(state, message).await;
    }
    let goal = engine.goal_state().await;
    state.publish_goal_update_for(&goal).await;
    if let Some(error) = &execution.error {
        return Err(error.clone());
    }
    if let Some(continuation) = execution.continuation_message {
        engine
            .session
            .prompt_injected_message_with_behavior(
                &continuation,
                pa_core::session_engine::StreamingBehavior::Steer,
            )
            .await
            .map_err(|error| format!("{error:#}"))?;
        // A continuation queued behind a running turn is the queue pump's to
        // deliver: `prompt` kicks it once this command settles.
        engine.session.agent().wait_for_idle().await;
    }
    Ok(())
}

/// # Errors
pub async fn steer_or_follow_up(
    state: &Arc<RpcState>,
    payload: &Value,
    name: &str,
) -> Result<ResponseData, String> {
    let message = payload
        .get("message")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("{name} requires a message"))?;
    let images = protocol::command_images(payload);
    let handle = state.session.handle().await;
    let engine = handle.engine.clone();
    let agent = engine.session.agent();
    let batch = user_prompt_message(message, &images);
    if name == "steer" {
        agent.steer(batch);
    } else {
        agent.follow_up(batch);
    }
    resume_pump(state);
    kick_queue_pump(state, &engine);
    Ok(ResponseData::Absent)
}

fn user_prompt_message(text: &str, images: &[pa_agent::types::ImageContent]) -> AgentMessage {
    let mut parts = vec![pa_agent::types::UserPart::Text(
        pa_agent::types::TextContent {
            text: text.to_string(),
            text_signature: None,
        },
    )];
    for image in images {
        parts.push(pa_agent::types::UserPart::Image(image.clone()));
    }
    AgentMessage::Standard(pa_agent::types::Message::User(
        pa_agent::types::UserMessage {
            content: pa_agent::types::UserContent::Parts(parts),
            timestamp: now_millis() as i64,
        },
    ))
}
fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64)
}
