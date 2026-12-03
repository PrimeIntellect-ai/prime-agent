//! The once-runner: one model-turn attempt with its retry/failover
//! selection and the wire-shape serializers for stream events, tool
//! results, and agent messages.
use crate::engine::{session_wire_value, AssistantSnapshot};

use super::{
    json, json_round_trip, AgentSessionEngine, DaemonAllowlist, EngineEvent, TurnOnce, TurnPrompt,
    Value,
};

impl AgentSessionEngine {
    pub(super) fn retry_policy(
        &self,
    ) -> pa_core::session_engine::provider_retry::ProviderRetryPolicy {
        pa_core::settings::SettingsManager::create(self.cwd(), &self.config.agent_dir)
            .get_provider_retry_policy()
    }

    /// The provider-failover policy from settings (`retry.failover`).
    pub(super) fn failover_policy(
        &self,
    ) -> pa_core::session_engine::provider_failover::ProviderFailoverPolicy {
        pa_core::settings::SettingsManager::create(self.cwd(), &self.config.agent_dir)
            .get_provider_failover_policy()
    }

    /// The failover chain for `model`: the other auth-configured providers
    /// serving the same model id, in catalog order after the current one,
    /// filtered by the daemon model allowlist. Faux-script sessions never
    /// fail over.
    pub(super) fn failover_candidates(
        &self,
        model: &pa_types::ai::Model,
    ) -> Vec<pa_types::ai::Model> {
        if self.config.faux_script.is_some() {
            return Vec::new();
        }
        let auth = pa_core::auth::AuthStorage::create(&self.config.agent_dir);
        let registry =
            pa_core::models::ModelRegistry::create(auth, self.config.agent_dir.join("models.json"));
        let available: Vec<pa_types::ai::Model> =
            registry.get_available().into_iter().cloned().collect();
        let candidates = pa_core::models::failover_candidates(model, &available);
        match crate::model_allowlist::load(&self.cwd(), &self.config.agent_dir) {
            DaemonAllowlist::Unrestricted => candidates,
            DaemonAllowlist::Allowed(patterns) => candidates
                .into_iter()
                .filter(|candidate| {
                    pa_core::models::model_allowed(
                        &format!("{}/{}", candidate.provider, candidate.id),
                        &patterns,
                    )
                })
                .collect(),
            // Fail closed on an unreadable policy.
            DaemonAllowlist::Unreadable(_) => Vec::new(),
        }
    }

    /// Run one turn, streaming assistant updates through `emit` as they
    /// arrive. The first attempt prompts the session; retries continue the
    /// parked turn. Returns the final assistant message, `None` when none
    /// was produced, or `Aborted` when the emit cancelled or the cancel flag
    /// raced the admission.
    // The model-change queue preserves the separate engine and worker stores
    // at this run boundary; keep it alongside the existing delivery arguments.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn run_turn_once(
        &self,
        agent: &std::sync::Arc<pa_agent::agent::Agent>,
        prompt: &TurnPrompt,
        first_attempt: bool,
        boundary_passed: &std::sync::Arc<std::sync::atomic::AtomicBool>,
        pending_model_changes: &std::sync::Arc<
            std::sync::Mutex<Vec<(u64, pa_types::session::ModelChangeEntry)>>,
        >,
        aborted: &dyn Fn() -> bool,
        emit: &mut dyn FnMut(EngineEvent) -> bool,
    ) -> anyhow::Result<TurnOnce> {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<EngineEvent>();
        // Goal usage accounting at the message_end hook: each settled non-error
        // assistant message records its token delta, from the engine mirror.
        let goal_runtime = self.live_handles().map(|live| live.goal.clone());
        let goal_budget_crossed = std::sync::Arc::clone(&self.goal_budget_crossed);
        // The run-opening boundary frames are the worker's own for the
        // item's first run; this subscription forwards them only once a
        // boundary frame already passed.
        let boundary_passed = std::sync::Arc::clone(boundary_passed);
        let live = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        // Shared with the subscriber so an abort that raced `<pickup, AgentStart>`
        // (before `Agent::inner.run` was installed) immediately cancels the
        // newly-installed run the moment `AgentStart` fires, before any
        // provider stream call begins.
        let abort_armed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(aborted()));
        let subscription_abort_armed = std::sync::Arc::clone(&abort_armed);
        let subscription_agent = std::sync::Arc::clone(agent);
        let subscription = {
            let live = std::sync::Arc::clone(&live);
            let tx = tx.clone();
            let pending_model_changes = pending_model_changes.clone();
            let model_switch_generation = std::sync::Arc::clone(&self.model_switch_generation);
            let boundary_passed = std::sync::Arc::clone(&boundary_passed);
            let autonomous_state = std::sync::Arc::clone(&self.autonomous);
            let autonomous_driver = std::sync::Arc::clone(
                &*self
                    .autonomous_driver
                    .read()
                    .expect("autonomous driver lock"),
            );
            agent
                .subscribe(move |event, _signal| {
                    let live = live.load(std::sync::atomic::Ordering::SeqCst);
                    let tx = tx.clone();
                    let pending_model_changes = pending_model_changes.clone();
                    let model_switch_generation = std::sync::Arc::clone(&model_switch_generation);
                    let boundary_passed = std::sync::Arc::clone(&boundary_passed);
                    let autonomous_state = std::sync::Arc::clone(&autonomous_state);
                    let autonomous_driver = std::sync::Arc::clone(&autonomous_driver);
                    let goal_runtime = goal_runtime.clone();
                    let goal_budget_crossed = goal_budget_crossed.clone();
                    let abort_armed = std::sync::Arc::clone(&subscription_abort_armed);
                    let subscription_agent = std::sync::Arc::clone(&subscription_agent);
                    Box::pin(async move {
                        use pa_agent::types::AgentEvent;
                        if !live {
                            return Ok(());
                        }
                        if abort_armed.load(std::sync::atomic::Ordering::SeqCst) {
                            subscription_agent.abort();
                        }
                        if let AgentEvent::MessageEnd {
                            message:
                                pa_agent::types::AgentMessage::Standard(
                                    pa_agent::types::Message::Assistant(assistant),
                                ),
                        } = &event
                        {
                            if let Some(message) =
                                json_round_trip::<_, pa_types::ai::AssistantMessage>(assistant)
                            {
                                let mut state = autonomous_state.lock().await;
                                autonomous_driver.account_message(&mut state, &message);
                                // Goal accounting: only turns neither errors
                                // nor aborted spend the budget, only while
                                // active.
                                if let Some(handles) = goal_runtime.as_ref() {
                                    if !matches!(
                                        message.stop_reason,
                                        pa_types::ai::StopReason::Error
                                            | pa_types::ai::StopReason::Aborted
                                    ) {
                                        let mut driver = handles.driver.lock().await;
                                        let mut session = handles.session.lock().await;
                                // The timestamp is the double-counting guard identity (no
                                // in-process ids).
                                        let message_id = format!("a-{}", message.timestamp);
                                        // A budget crossing moves the goal to
                                        // `budget_limited` (the wrapper publishes
                                        // the `goal_update`; the boundary mints
                                        // the wrap-up steer); a failed persist
                                        // only warns.
                                        match driver
                                            .record_assistant_usage(&mut session, &message_id, &message.usage)
                                        {
                                            Ok(
                                                pa_core::session_engine::goal_driver::UsageOutcome::BudgetReached,
                                            ) => {
                                                goal_budget_crossed
                                                    .store(true, std::sync::atomic::Ordering::SeqCst);
                                            }
                                            Ok(_) => {}
                                            Err(error) => {
                                                eprintln!(
                                                    "pa-daemon: goal usage accounting persist failed: {error:#}"
                                                );
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        match &event {
                            AgentEvent::MessageStart {
                                message: agent_message,
                            } => {
                                if matches!(
                                    agent_message,
                                    pa_agent::types::AgentMessage::Standard(
                                        pa_agent::types::Message::Assistant(_)
                                    )
                                ) {
                                    if let Some(value) = session_wire_value(agent_message) {
                                        let _ = tx.send(EngineEvent::AssistantUpdate {
                                            message: AssistantSnapshot::Wire(value),
                                            stream_event: Some(json!({ "type": "start" })),
                                        });
                                    }
                                }
                            }
                            AgentEvent::MessageUpdate {
                                message: agent_message,
                                assistant_message_event: stream_event,
                            } => {
                                if matches!(
                                    agent_message.as_ref(),
                                    pa_agent::types::AgentMessage::Standard(
                                        pa_agent::types::Message::Assistant(_)
                                    )
                                ) {
                                    let _ = tx.send(EngineEvent::AssistantUpdate {
                                        message: AssistantSnapshot::Loop(std::sync::Arc::clone(
                                            agent_message,
                                        )),
                                        stream_event: stream_event_value(stream_event),
                                    });
                                }
                            }
                            AgentEvent::MessageEnd {
                                message: agent_message,
                            } => {
                                // Settled messages persist as entries and reach
                                // clients: every assistant and tool-result
                                // message.
                                match agent_message {
                                    pa_agent::types::AgentMessage::Standard(
                                        pa_agent::types::Message::Assistant(_)
                                            | pa_agent::types::Message::ToolResult(_),
                                    ) => {
                                        if let Some(value) = session_wire_value(agent_message) {
                                            let event = if matches!(
                                                agent_message,
                                                pa_agent::types::AgentMessage::Standard(
                                                    pa_agent::types::Message::ToolResult(_)
                                                )
                                            ) {
                                                EngineEvent::ToolResultMessage(value)
                                            } else {
                                                EngineEvent::AssistantMessage(value)
                                            };
                                            let _ = tx.send(event);
                                            for (change_generation, change) in pending_model_changes
                                                .lock()
                                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                                .drain(..)
                                            {
                                                if model_switch_generation
                                                    .load(std::sync::atomic::Ordering::SeqCst)
                                                    == change_generation
                                                {
                                                    let _ = tx.send(EngineEvent::ModelChange(change));
                                                }
                                            }
                                        }
                                    }
                                    // Every admitted user row, including the initial
                                    // batch and later queued/continuation rows. The
                                    // core emits these only after admission succeeds.
                                    pa_agent::types::AgentMessage::Standard(
                                        pa_agent::types::Message::User(_),
                                    ) => {
                                        if let Some(value) = session_wire_value(agent_message) {
                                            let _ = tx.send(EngineEvent::UserMessage(value));
                                        }
                                    }
                                    _ => {}
                                }
                            }
                            // The loop-boundary frames: the run-opening frames stay with the
                            // worker's first run (the `boundary_passed` gate); `turn_end` carries
                            // the terminal message plus tool results, `agent_end` the whole set.
                            AgentEvent::TurnStart => {
                                if boundary_passed.load(std::sync::atomic::Ordering::SeqCst) {
                                    let _ = tx.send(EngineEvent::TurnStart);
                                }
                            }
                            AgentEvent::AgentStart => {
                                if boundary_passed.load(std::sync::atomic::Ordering::SeqCst) {
                                    let _ = tx.send(EngineEvent::AgentStart);
                                }
                            }
                            AgentEvent::AgentEnd { messages, aborted } => {
                                let messages = messages
                                    .iter()
                                    .filter_map(session_wire_value)
                                    .collect::<Vec<Value>>();
                                boundary_passed.store(true, std::sync::atomic::Ordering::SeqCst);
                                let _ = tx.send(EngineEvent::AgentEnd {
                                    messages,
                                    aborted: *aborted,
                                });
                            }
                            AgentEvent::TurnEnd {
                                message,
                                tool_results,
                            } => {
                                if let Some(message) = session_wire_value(message) {
                                    let tool_results = tool_results
                                        .iter()
                                        .filter_map(|result| {
                                            session_wire_value(&pa_agent::types::AgentMessage::from(
                                                result.clone(),
                                            ))
                                        })
                                        .collect::<Vec<Value>>();
                                    boundary_passed
                                        .store(true, std::sync::atomic::Ordering::SeqCst);
                                    let _ = tx.send(EngineEvent::TurnEnd {
                                        message,
                                        tool_results,
                                    });
                                }
                            }
                            AgentEvent::ToolExecutionStart {
                                tool_call_id,
                                tool_name,
                                args,
                            } => {
                                let _ = tx.send(EngineEvent::ToolExecutionStart {
                                    tool_call_id: tool_call_id.clone(),
                                    tool_name: tool_name.clone(),
                                    args: args.clone(),
                                });
                            }
                            AgentEvent::ToolExecutionProgress { .. } => {}
                            AgentEvent::ToolExecutionUpdate {
                                tool_call_id,
                                partial_result,
                                ..
                            } => {
                                let _ = tx.send(EngineEvent::ToolExecutionUpdate {
                                    tool_call_id: tool_call_id.clone(),
                                    partial_result: tool_result_wire_value(partial_result),
                                });
                            }
                            AgentEvent::ToolExecutionEnd {
                                tool_call_id,
                                result,
                                is_error,
                                ..
                            } => {
                                let _ = tx.send(EngineEvent::ToolExecutionEnd {
                                    tool_call_id: tool_call_id.clone(),
                                    result: tool_result_wire_value(result),
                                    is_error: *is_error,
                                });
                            }
                        }
                        Ok(())
                    })
                })
                .await
        };
        let subscription = TurnSubscription {
            subscription: Some(subscription),
            live,
        };
        // Admit the turn without blocking the forwarding loop: the admission
        // future settles only when the whole turn settles, while the loop
        // hands each streamed event to `emit` the moment it arrives (buffering
        // made clients render a turn as one final batch).
        let prompt = prompt.clone();
        // The same admission consult as [`Self::run_model_turn`]'s, at the
        // admission future's head: the whole [pickup, registration] window
        // honours the delivery's cancel flag.
        let abort_raced_admission = std::sync::atomic::AtomicBool::new(false);
        let mut admitted = std::pin::pin!(async {
            if aborted() {
                abort_raced_admission.store(true, std::sync::atomic::Ordering::SeqCst);
                return Ok(());
            }
            if first_attempt {
                // The session lock covers the clone only: holding it across
                // the turn serialized every client read seam (the 2026-09-22
                // dogfood failure); the Arc clone keeps reads free.
                let session = self.session.lock().await.clone();
                if aborted() {
                    abort_raced_admission.store(true, std::sync::atomic::Ordering::SeqCst);
                    return Ok(());
                }
                let engine = session.expect("session built");
                if std::env::var_os("PA_COMPACTION_TRACE").is_some() {
                    let state = engine.session.agent().state().await;
                    pa_core::session_engine::compaction_trace::trace(
                        "daemon.before_prompt_admission",
                        &json!({
                            "liveUserRows": state.messages.iter().filter(|message|
                                matches!(message, pa_agent::types::AgentMessage::Standard(
                                    pa_agent::types::Message::User(_)))).count(),
                        }),
                    );
                }
                match &prompt {
                    // A plain turn admits a user prompt; an injected turn admits the
                    // custom row itself — ONE representation.
                    TurnPrompt::User {
                        text,
                        images,
                        batch,
                    } => {
                        // The batched co-delivery rows ride the same admission: one run over
                        // the primary plus every batched row.
                        let options = pa_core::session_engine::PromptOptions {
                            batch: batch
                                .iter()
                                .map(|row| pa_core::session_engine::PromptBatchRow {
                                    text: row.text.clone(),
                                    images: row.images.clone(),
                                })
                                .collect(),
                            ..Default::default()
                        };
                        engine
                            .session
                            .prompt_with_images(text, images.clone(), options)
                            .await
                            .map(|_| ())
                    }
                    TurnPrompt::Injected(message) => engine
                        .session
                        .prompt_injected_message(message)
                        .await
                        .map(|_| ()),
                }
            } else {
                agent.continue_run().await
            }
        });
        let mut aborted_turn = false;
        let mut admission_error: Option<anyhow::Error> = None;
        let mut settled = false;
        loop {
            // Register the abort-notify permit BEFORE checking `aborted()` so
            // an `abort_in_flight_turn` firing between the check and `select!`
            // still wakes this loop immediately.
            let abort_wake = self.turn_abort_notify.notified();
            tokio::pin!(abort_wake);
            abort_wake.as_mut().enable();
            if aborted() {
                abort_armed.store(true, std::sync::atomic::Ordering::SeqCst);
                aborted_turn = true;
                break;
            }
            tokio::select! {
                () = &mut abort_wake => {
                    if aborted() {
                        abort_armed.store(true, std::sync::atomic::Ordering::SeqCst);
                        aborted_turn = true;
                    }
                }
                event = rx.recv() => {
                    match event {
                        Some(event) => {
                            if !emit(event) {
                                abort_armed.store(true, std::sync::atomic::Ordering::SeqCst);
                                aborted_turn = true;
                            }
                        }
                        None => break,
                    }
                }
                outcome = &mut admitted => {
                    settled = true;
                    match outcome {
                        Ok(()) => {}
                        Err(error) => admission_error = Some(error),
                    }
                    while let Ok(event) = rx.try_recv() {
                        if !emit(event) {
                            abort_armed.store(true, std::sync::atomic::Ordering::SeqCst);
                            aborted_turn = true;
                            break;
                        }
                    }
                }
            }
            if aborted_turn || settled {
                break;
            }
        }
        if aborted_turn && !settled {
            // The emit callback or an eager turn abort cancelled the turn:
            // arm the subscriber guard (in case `AgentStart` has not run yet),
            // stop any already-active run, and wait out its abort path. A
            // settled admission must not be re-polled (pinned futures panic
            // after completion).
            abort_armed.store(true, std::sync::atomic::Ordering::SeqCst);
            agent.abort();
            let _ = (&mut admitted).await;
        }
        // The settled run's tail still holds the aborted assistant row: drain
        // every queued event.
        while let Ok(event) = rx.try_recv() {
            let _ = emit(event);
        }
        let () = subscription.unsubscribe().await;
        if aborted_turn {
            return Ok(TurnOnce::Aborted);
        }
        // The admission consult fired: the turn never started — the aborted
        // outcome, never an admission error the retry driver would re-issue.
        if abort_raced_admission.load(std::sync::atomic::Ordering::SeqCst) {
            return Ok(TurnOnce::Aborted);
        }
        if let Some(error) = admission_error {
            // An abort that lands before the provider stream starts fails the
            // run with the typed abort error, after the run's failure path
            // already settled the aborted row: the turn was aborted.
            if pa_agent::abort::is_abort_error(&error) {
                return Ok(TurnOnce::Aborted);
            }
            return Err(anyhow::anyhow!("{error:#}"));
        }
        let state = agent.state().await;
        for message in state.messages.iter().rev() {
            if let pa_agent::types::AgentMessage::Standard(pa_agent::types::Message::Assistant(
                assistant,
            )) = message
            {
                // A round-trip failure means no usable outcome.
                if json_round_trip::<_, pa_types::ai::AssistantMessage>(assistant).is_none() {
                    return Ok(TurnOnce::None);
                }
                return Ok(TurnOnce::Message {
                    assistant: Box::new(assistant.clone()),
                });
            }
        }
        Ok(TurnOnce::None)
    }
}

/// The turn's listener, inert on every exit path: an `emit` panic unwinds
/// past the awaited unsubscribe, and a listener left behind would forward and
/// account (`account_message`, goal usage) every later run's events again.
/// Drop silences it at once; the removal it spawns is only cleanup.
struct TurnSubscription {
    subscription: Option<pa_agent::agent::Subscription>,
    live: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl TurnSubscription {
    async fn unsubscribe(mut self) {
        if let Some(subscription) = self.subscription.take() {
            subscription.unsubscribe().await;
        }
    }
}

impl Drop for TurnSubscription {
    fn drop(&mut self) {
        self.live.store(false, std::sync::atomic::Ordering::SeqCst);
        if let (Some(subscription), Ok(runtime)) = (
            self.subscription.take(),
            tokio::runtime::Handle::try_current(),
        ) {
            runtime.spawn(subscription.unsubscribe());
        }
    }
}

/// Wire form of one provider stream event: the event `type` plus the
/// `delta` when the event carries one.
fn stream_event_value(event: &pa_agent::stream::AssistantMessageEvent) -> Option<Value> {
    use pa_agent::stream::AssistantMessageEvent;
    let (kind, delta) = match event {
        AssistantMessageEvent::Start { .. } => ("start", None),
        AssistantMessageEvent::TextStart { .. } => ("text_start", None),
        AssistantMessageEvent::TextDelta { delta, .. } => ("text_delta", Some(delta.as_str())),
        AssistantMessageEvent::TextEnd { .. } => ("text_end", None),
        AssistantMessageEvent::ThinkingStart { .. } => ("thinking_start", None),
        AssistantMessageEvent::ThinkingDelta { delta, .. } => {
            ("thinking_delta", Some(delta.as_str()))
        }
        AssistantMessageEvent::ThinkingEnd { .. } => ("thinking_end", None),
        AssistantMessageEvent::ToolCallStart { .. } => ("toolcall_start", None),
        AssistantMessageEvent::ToolCallDelta { delta, .. } => {
            ("toolcall_delta", Some(delta.as_str()))
        }
        AssistantMessageEvent::ToolCallEnd { .. } => ("toolcall_end", None),
        AssistantMessageEvent::Done { .. } | AssistantMessageEvent::Error { .. } => return None,
    };
    match delta {
        Some(delta) => Some(json!({ "type": kind, "delta": delta })),
        None => Some(json!({ "type": kind })),
    }
}

/// Wire form of one tool result (the TS tool-execution event payload).
fn tool_result_wire_value(result: &pa_agent::types::AgentToolResult) -> Value {
    let content: Vec<Value> = result
        .content
        .iter()
        .map(|block| serde_json::to_value(block).unwrap_or(Value::Null))
        .collect();
    json!({ "content": content, "details": result.details })
}
