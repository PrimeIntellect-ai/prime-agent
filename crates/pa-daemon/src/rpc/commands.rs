use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use serde_json::{json, Value};

use pa_core::autonomous::AutonomousRuntimeState;
use pa_core::session_engine::provider_adapter::json_round_trip;

use pa_types::goal::GoalState;

use super::model_commands;
use super::prompt_commands;
use super::protocol::{self, ResponseData};
use super::session::{RpcEngineRequest, RpcSession};
use super::session_commands;
use super::LineWriter;
use super::COMPACT_FRAME_FLUSH_BUDGET;

pub struct RpcState {
    pub session: Arc<RpcSession>,
    pub writer: LineWriter,
    pub cwd: std::path::PathBuf,
    pub agent_dir: std::path::PathBuf,
    pub compacting: Arc<AtomicUsize>,
    pub autonomous: Arc<tokio::sync::Mutex<AutonomousRuntimeState>>,
    pub last_goal: Arc<tokio::sync::Mutex<GoalState>>,
    pub queue_pump: Arc<tokio::sync::Mutex<()>>,
    pub pump_suspended: Arc<std::sync::atomic::AtomicBool>,
    pub model_ops: Arc<tokio::sync::Mutex<()>>,
    pub session_ops: Arc<tokio::sync::Mutex<()>>,
}

impl RpcState {
    pub async fn publish_goal_update(&self) {
        let handle = self.session.handle().await;
        let goal = handle.engine.goal_state().await;
        drop(handle);
        self.publish_goal_update_for(&goal).await;
    }

    pub async fn publish_goal_update_for(&self, goal: &pa_core::goals::GoalState) {
        let goal = goal.clone();
        let changed = {
            let mut last = self.last_goal.lock().await;
            if *last == goal {
                false
            } else {
                *last = goal.clone();
                true
            }
        };
        if changed {
            self.session
                .write_connection_output(json!({
                    "type": "goal_update",
                    "goal": serde_json::to_value(&goal).unwrap_or(Value::Null),
                }))
                .await;
        }
    }
}

impl RpcState {
    pub async fn settings_cwd(&self) -> std::path::PathBuf {
        let handle = self.session.handle().await;
        let persistence = handle.engine.session.shared_persistence();
        let manager = persistence.lock().await;
        manager.get_cwd().to_path_buf()
    }
}

pub fn resume_pump(state: &Arc<RpcState>) {
    state
        .pump_suspended
        .store(false, std::sync::atomic::Ordering::SeqCst);
}

pub async fn restart_queue_pump(state: &Arc<RpcState>) {
    if state.session.shutdown_fired() {
        return;
    }
    resume_pump(state);
    let engine = state.session.handle().await.engine.clone();
    kick_queue_pump(state, &engine);
}

pub fn kick_queue_pump(
    state: &Arc<RpcState>,
    engine: &Arc<pa_core::session_engine::engine::SessionEngine>,
) {
    let state = Arc::clone(state);
    let engine = Arc::clone(engine);
    let generation = state.session.pump_generation();
    tokio::spawn(async move {
        let _lane = state.queue_pump.lock().await;
        if state.session.pump_generation() != generation
            || state.session.shutdown_fired()
            || !state.session.engine_is_live(&engine).await
            || state.session.is_replacing()
        {
            return;
        }
        let agent = engine.session.agent();
        loop {
            if state.session.pump_generation() != generation
                || state.session.shutdown_fired()
                || !state.session.engine_is_live(&engine).await
                || state.session.is_replacing()
            {
                return;
            }
            if state
                .pump_suspended
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                break;
            }
            if state.compacting.load(std::sync::atomic::Ordering::SeqCst) > 0 {
                break;
            }
            agent.wait_for_idle().await;
            if state.compacting.load(std::sync::atomic::Ordering::SeqCst) > 0 {
                break;
            }
            if state.session.pump_generation() != generation
                || !state.session.engine_is_live(&engine).await
                || state.session.is_replacing()
            {
                return;
            }
            if !agent.has_queued_messages() {
                break;
            }
            if state
                .pump_suspended
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                break;
            }
            if agent.continue_run().await.is_err() {
                break;
            }
        }
    });
}

pub fn serve_background_bash_wakes(state: &Arc<RpcState>) {
    let state = Arc::clone(state);
    tokio::spawn(async move {
        loop {
            let (bash_wake, engine) = {
                let handle = state.session.handle().await;
                (Arc::clone(&handle.bash_wake), Arc::clone(&handle.engine))
            };
            let notified = bash_wake.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if engine.session.agent().has_queued_messages() {
                kick_queue_pump(&state, &engine);
            }
            notified.await;
            kick_queue_pump(&state, &engine);
        }
    });
}

pub async fn handle_command(state: &Arc<RpcState>, command: protocol::RpcCommand) -> Value {
    let id = command.id.clone();
    let payload = command.payload.clone();
    let name = command.command.as_str();
    let outcome: Result<ResponseData, String> = match name {
        "prompt" => prompt_commands::prompt(state, &payload).await,
        "steer" | "follow_up" => prompt_commands::steer_or_follow_up(state, &payload, name).await,
        "abort" => {
            state.session.handle().await.engine.session.agent().abort();
            state.pump_suspended.store(true, Ordering::SeqCst);
            Ok(ResponseData::Absent)
        }
        "new_session" => new_session(state, &payload).await,
        "get_state" => get_state(state).await,
        "set_model" => model_commands::set_model(state, &payload).await,
        "cycle_model" => model_commands::cycle_model(state).await,
        "get_available_models" => model_commands::get_available_models(state).await,
        "set_thinking_level" => model_commands::set_thinking_level(state, &payload).await,
        "cycle_thinking_level" => model_commands::cycle_thinking_level(state).await,
        "set_steering_mode" | "set_follow_up_mode" => {
            model_commands::set_queue_mode(state, &payload, name).await
        }
        "compact" => compact(state, &payload).await,
        "refine" => refine(state, &payload).await,
        "set_auto_compaction" => set_auto_compaction(state, &payload).await,
        "set_auto_retry" => set_auto_retry(state, &payload).await,
        "abort_retry" => Ok(ResponseData::Absent),
        other => session_commands::handle(state, other, &payload).await,
    };
    match outcome {
        Ok(data) => protocol::success(id.as_ref(), name, data),
        Err(message) => protocol::error(id.as_ref(), name, &message),
    }
}

async fn new_session(state: &Arc<RpcState>, payload: &Value) -> Result<ResponseData, String> {
    let parent = payload
        .get("parentSession")
        .and_then(Value::as_str)
        .map(str::to_string);
    let lease = state.session.replacement_lease().await;
    let cwd = {
        let handle = state.session.handle().await;
        let persistence = handle.engine.session.shared_persistence();
        let manager = persistence.lock().await;
        manager.get_cwd().to_path_buf()
    };
    let outcome = state
        .session
        .replace_locked(RpcEngineRequest::New {
            parent_session: parent,
            cwd: Some(cwd),
        })
        .await;
    drop(lease);
    if let Err(error) = outcome {
        restart_queue_pump(state).await;
        return Err(error);
    }
    resume_pump(state);
    Ok(ResponseData::Present(json!({ "cancelled": false })))
}

async fn get_state(state: &Arc<RpcState>) -> Result<ResponseData, String> {
    let handle = state.session.handle().await;
    let engine = &handle.engine;
    let agent = engine.session.agent();
    let agent_state = agent.state().await;
    let persistence = engine.session.shared_persistence();
    let manager = persistence.lock().await;

    let mut object = serde_json::Map::new();
    if let Some(model) = json_round_trip(&agent_state.model) {
        object.insert("model".to_string(), model);
    }
    object.insert(
        "thinkingLevel".to_string(),
        serde_json::to_value(agent_state.thinking_level).unwrap_or(json!("off")),
    );
    object.insert("isStreaming".to_string(), json!(agent_state.is_streaming));
    object.insert(
        "isCompacting".to_string(),
        json!(state.compacting.load(Ordering::SeqCst) > 0),
    );
    object.insert(
        "steeringMode".to_string(),
        json!(queue_mode_wire_name(agent.steering_mode())),
    );
    object.insert(
        "followUpMode".to_string(),
        json!(queue_mode_wire_name(agent.follow_up_mode())),
    );
    if let Some(file) = manager.get_session_file() {
        object.insert("sessionFile".to_string(), json!(file.display().to_string()));
    }
    object.insert("sessionId".to_string(), json!(manager.get_session_id()));
    if let Some(name) = manager.get_session_name() {
        object.insert("sessionName".to_string(), json!(name));
    }
    object.insert(
        "autoCompactionEnabled".to_string(),
        json!(engine.session.auto_compaction_enabled()),
    );
    object.insert(
        "messageCount".to_string(),
        json!(agent_state.messages.len()),
    );
    object.insert(
        "sessionActions".to_string(),
        session_actions_snapshot(agent.as_ref(), &agent_state),
    );
    drop(manager);
    let goal_driver = engine.goal_driver.lock().await;
    object.insert(
        "goal".to_string(),
        serde_json::to_value(goal_driver.state_with_creation_elapsed()).unwrap_or(Value::Null),
    );
    Ok(ResponseData::Present(Value::Object(object)))
}

fn session_actions_snapshot(
    agent: &pa_agent::agent::Agent,
    state: &pa_agent::agent::AgentStateSnapshot,
) -> Value {
    let steering = agent.steering_previews();
    let follow_ups = agent.follow_up_previews();
    let mut snapshot = json!({
        "queuedCount": steering.len() + follow_ups.len(),
        "steering": steering,
        "followUps": follow_ups,
    });
    if state.is_streaming {
        snapshot["active"] = json!({ "kind": "turn", "phase": "running" });
    }
    snapshot
}

fn queue_mode_wire_name(mode: pa_agent::agent::QueueMode) -> &'static str {
    match mode {
        pa_agent::agent::QueueMode::All => "all",
        pa_agent::agent::QueueMode::OneAtATime => "one-at-a-time",
    }
}

async fn compact(state: &Arc<RpcState>, payload: &Value) -> Result<ResponseData, String> {
    let instructions = payload
        .get("customInstructions")
        .and_then(Value::as_str)
        .map(str::to_string);
    let handle = state.session.handle().await;
    let model = handle.model.clone();
    let api_key = handle.api_key.clone();
    let engine = handle.engine.clone();
    state.compacting.fetch_add(1, Ordering::SeqCst);
    engine.session.agent().abort();
    engine.session.agent().wait_for_idle().await;
    let _ops = state.session_ops.lock().await;
    state
        .session
        .write_connection_output(compaction_frame(
            "compaction_start",
            instructions.as_deref(),
            None,
        ))
        .await;
    state.writer.drain_within(COMPACT_FRAME_FLUSH_BUDGET).await;
    let outcome = engine
        .session
        .compact(instructions.as_deref(), &model, api_key, None)
        .await;
    state.compacting.fetch_sub(1, Ordering::SeqCst);
    resume_pump(state);
    kick_queue_pump(state, &engine);
    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(error) => {
            state
                .session
                .write_connection_output(compaction_frame(
                    "compaction_end",
                    instructions.as_deref(),
                    None,
                ))
                .await;
            return Err(format!("{error:#}"));
        }
    };
    let outcome_value = match &outcome {
        pa_core::session_engine::compact_session::CompactOutcome::Ran(run) => {
            let result = crate::compaction::compaction_result_value(&run.result, &run.entry);
            state
                .session
                .write_connection_output(compaction_frame(
                    "compaction_end",
                    instructions.as_deref(),
                    Some(&result),
                ))
                .await;
            ResponseData::Present(result)
        }
        pa_core::session_engine::compact_session::CompactOutcome::Skipped(message) => {
            state
                .session
                .write_connection_output(compaction_frame(
                    "compaction_end",
                    instructions.as_deref(),
                    None,
                ))
                .await;
            return Err(message.to_string());
        }
    };
    Ok(outcome_value)
}

#[must_use]
pub fn compaction_frame(kind: &str, instructions: Option<&str>, result: Option<&Value>) -> Value {
    if kind == "compaction_start" {
        let mut frame = json!({ "type": kind, "reason": "requested" });
        if let Some(instructions) = instructions {
            frame["customInstructions"] = json!(instructions);
        }
        frame
    } else {
        let mut frame = json!({ "type": kind, "reason": "requested" });
        if let Some(result) = result {
            frame["result"] = result.clone();
        }
        frame["aborted"] = json!(false);
        frame["willRetry"] = json!(false);
        if let Some(instructions) = instructions {
            frame["customInstructions"] = json!(instructions);
        }
        frame
    }
}

async fn refine(state: &Arc<RpcState>, payload: &Value) -> Result<ResponseData, String> {
    let options = pa_core::session_engine::refine::RefineOptions {
        global: payload
            .get("global")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        instructions: payload
            .get("instructions")
            .and_then(Value::as_str)
            .map(str::to_string),
        rollback_id: payload
            .get("rollbackId")
            .and_then(Value::as_str)
            .map(str::to_string),
    };
    let handle = state.session.handle().await;
    let model = handle.model.clone();
    let api_key = handle.api_key.clone();
    let engine = handle.engine.clone();
    // Register the job against this session, then release the lease before
    // waiting. Other prompts and session replacement must not await planning.
    let pending = engine.session.start_refinement(
        options,
        pa_core::session_engine::refine::RefinementSource::User,
        model,
        api_key,
    );
    drop(handle);
    drop(engine);
    let committed = pending
        .await
        .map_err(|error| format!("refinement task failed: {error}"))?
        .map_err(|error| format!("{error:#}"))?;
    Ok(ResponseData::Present(
        serde_json::to_value(committed.result).unwrap_or(Value::Null),
    ))
}

async fn set_auto_compaction(
    state: &Arc<RpcState>,
    payload: &Value,
) -> Result<ResponseData, String> {
    let enabled = payload
        .get("enabled")
        .and_then(Value::as_bool)
        .ok_or_else(|| "set_auto_compaction requires enabled".to_string())?;
    let mut settings =
        pa_core::settings::SettingsManager::create(&state.settings_cwd().await, &state.agent_dir);
    settings
        .set_compaction_enabled(enabled)
        .map_err(|error| error.to_string())?;
    let handle = state.session.handle().await;
    handle.engine.session.set_auto_compaction_enabled(enabled);
    Ok(ResponseData::Absent)
}

async fn set_auto_retry(state: &Arc<RpcState>, payload: &Value) -> Result<ResponseData, String> {
    let enabled = payload
        .get("enabled")
        .and_then(Value::as_bool)
        .ok_or_else(|| "set_auto_retry requires enabled".to_string())?;
    let mut settings =
        pa_core::settings::SettingsManager::create(&state.settings_cwd().await, &state.agent_dir);
    settings
        .set_retry_enabled(enabled)
        .map_err(|error| error.to_string())?;
    Ok(ResponseData::Absent)
}
