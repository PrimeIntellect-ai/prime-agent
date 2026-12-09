use std::path::PathBuf;
use std::sync::Arc;

use pa_core::autonomous::{
    autonomous_limit_reason, autonomous_limit_reason_of_status, autonomous_status,
    create_autonomous_runtime_state, describe_autonomous_limit, latest_autonomous_gate_attempt,
    now_millis, AgentAutonomousConfig, AgentAutonomousStatus, AutonomousDriver, AutonomousFollowUp,
    AutonomousRuntimeState, ShellAutonomousDriver,
};
use pa_core::session_engine::engine::SessionEngine;
use pa_core::session_engine::provider_adapter::json_round_trip;
use pa_types::ai::Model;
use pa_types::session::CustomMessage;

use crate::args::AutonomousConfig;

pub fn autonomous_runtime_config(config: &AutonomousConfig) -> AgentAutonomousConfig {
    AgentAutonomousConfig {
        enabled: Some(true),
        max_continuations: config.max_continuations.map(u64::from),
        max_turns: config.max_turns.map(u64::from),
        max_tokens: config.max_tokens,
        timeout_ms: config.timeout_ms,
        continuation_prompt: None,
        gates: config
            .gates
            .as_ref()
            .map(|gates| pa_core::autonomous::AgentAutonomousGateConfig {
                commands: Some(gates.commands.clone()),
                max_retries: gates.max_retries.map(u64::from),
                timeout_ms: gates.timeout_ms,
            }),
        subagent_keep_alive_ms: None,
    }
}

pub struct HeadlessAutonomous {
    state: Arc<tokio::sync::Mutex<AutonomousRuntimeState>>,
    driver: ShellAutonomousDriver,
    held: tokio::sync::Mutex<Option<String>>,
    awaits_rlm_work: std::sync::atomic::AtomicBool,
}

impl HeadlessAutonomous {
    pub fn from_cli(config: &AutonomousConfig, cwd: impl Into<PathBuf>) -> Self {
        let runtime_config = autonomous_runtime_config(config);
        let state = create_autonomous_runtime_state(Some(&runtime_config), None);
        Self::from_state(state, cwd)
    }

    pub fn disabled(cwd: impl Into<PathBuf>) -> Self {
        let state = create_autonomous_runtime_state(None, None);
        Self::from_state(state, cwd)
    }

    fn from_state(state: AutonomousRuntimeState, cwd: impl Into<PathBuf>) -> Self {
        Self {
            state: Arc::new(tokio::sync::Mutex::new(state)),
            driver: ShellAutonomousDriver::new(cwd),
            held: tokio::sync::Mutex::new(None),
            awaits_rlm_work: std::sync::atomic::AtomicBool::new(false),
        }
    }

    pub(crate) fn state_handle(&self) -> Arc<tokio::sync::Mutex<AutonomousRuntimeState>> {
        Arc::clone(&self.state)
    }

    pub async fn wire_accounting(
        &self,
        agent: &Arc<pa_agent::agent::Agent>,
    ) -> pa_agent::agent::Subscription {
        let state = Arc::clone(&self.state);
        let driver = self.driver.clone();
        agent
            .subscribe(move |event, _signal| {
                let state = Arc::clone(&state);
                let driver = driver.clone();
                Box::pin(async move {
                    if let pa_agent::types::AgentEvent::MessageEnd {
                        message:
                            pa_agent::types::AgentMessage::Standard(
                                pa_agent::types::Message::Assistant(assistant),
                            ),
                    } = &event
                    {
                        if let Some(message) =
                            json_round_trip::<_, pa_types::ai::AssistantMessage>(assistant)
                        {
                            let mut state = state.lock().await;
                            driver.account_message(&mut state, &message);
                        }
                    }
                    Ok(())
                })
            })
            .await
    }

    pub(crate) async fn follow_up_text(
        &self,
        message: &pa_agent::types::AssistantMessage,
    ) -> Option<String> {
        let message = json_round_trip::<_, pa_types::ai::AssistantMessage>(message)?;
        let follow_up = {
            let mut state = self.state.lock().await;
            self.driver.after_turn(&mut state, &message).await
        };
        match follow_up {
            AutonomousFollowUp::Continue { text } => Some(text),
            AutonomousFollowUp::Inactive | AutonomousFollowUp::Stop { .. } => None,
        }
    }

    pub(crate) async fn hold_threshold_continuation(&self, text: String) {
        *self.held.lock().await = Some(text);
    }

    pub(crate) async fn hold_rlm_continuation(&self) -> bool {
        let state = self.state.lock().await;
        if !state.enabled || autonomous_limit_reason(&state, now_millis()).is_some() {
            return false;
        }
        self.awaits_rlm_work
            .store(true, std::sync::atomic::Ordering::SeqCst);
        true
    }

    pub(crate) async fn deliver_rlm_continuation(
        &self,
        engine: &SessionEngine,
        boundary: &mut crate::print_boundary::TurnBoundary,
        model: &Model,
        api_key: Option<String>,
    ) -> Result<bool, String> {
        if !self
            .awaits_rlm_work
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            return Ok(false);
        }
        if engine.goal_owns_continuation_wakeup().await {
            return Ok(true);
        }
        let Some(message) = engine.latest_settled_assistant().await else {
            return Ok(true);
        };
        if boundary.retry_cancel().is_cancelled() {
            return Ok(false);
        }
        if let Some(text) = self.follow_up_text(&message).await {
            let continued = boundary
                .admit_continuation(engine, model, api_key, &text)
                .await?;
            return Ok(continued);
        }
        Ok(true)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn drive_boundary(
        &self,
        engine: &SessionEngine,
        boundary: &mut crate::print_boundary::TurnBoundary,
        model: &Model,
        api_key: Option<String>,
    ) -> Result<bool, String> {
        let mut ran = false;
        while !boundary.retry_cancel().is_cancelled() {
            let Some(text) = self.held.lock().await.take() else {
                break;
            };
            if !boundary
                .admit_continuation(engine, model, api_key.clone(), &text)
                .await?
            {
                break;
            }
            ran = true;
        }
        Ok(ran)
    }

    pub async fn exit_stderr(&self) -> Option<String> {
        let state = self.state.lock().await;
        autonomous_exit_stderr(&autonomous_status(&state), now_millis())
    }
}

pub(crate) fn autonomous_exit_stderr(status: &AgentAutonomousStatus, now: u64) -> Option<String> {
    let limit = autonomous_limit_reason_of_status(status, now);
    if let Some(failure) = status
        .last_gate_failure
        .as_ref()
        .filter(|_| status.enabled && !status.gates.commands.is_empty())
    {
        let limit_text = limit
            .map(|reason| {
                format!(
                    "; autonomous limit reached: {}",
                    describe_autonomous_limit(status, reason, now)
                )
            })
            .unwrap_or_default();
        return Some(format!(
            "Autonomous quality gate still failing after attempt {}/{}: {}{}",
            latest_autonomous_gate_attempt(status),
            status.gates.max_retries,
            failure.exit_text,
            limit_text
        ));
    }
    if status.enabled && status.gates.commands.is_empty() {
        if let Some(reason) = limit {
            return Some(format!(
                "Autonomous run stopped before terminal evidence; {}",
                describe_autonomous_limit(status, reason, now)
            ));
        }
    }
    None
}

async fn latest_assistant(engine: &SessionEngine) -> Option<pa_types::ai::AssistantMessage> {
    let state = engine.session.agent().state().await;
    state
        .messages
        .iter()
        .rev()
        .find_map(|message| match message {
            pa_agent::types::AgentMessage::Standard(pa_agent::types::Message::Assistant(
                assistant,
            )) => json_round_trip(assistant),
            _ => None,
        })
}

pub(crate) async fn latest_assistant_error(engine: &SessionEngine) -> Option<Option<String>> {
    latest_assistant(engine).await.and_then(|message| {
        (message.stop_reason == pa_types::ai::StopReason::Error)
            .then(|| message.error_message.clone())
    })
}

pub fn custom_row_wire_value(row: &CustomMessage) -> serde_json::Value {
    serde_json::to_value(pa_types::session::AgentMessage::Custom(row.clone()))
        .unwrap_or(serde_json::Value::Null)
}
