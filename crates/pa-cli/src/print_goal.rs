use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use pa_agent::agent::Agent;
use pa_agent::types::{AgentEvent, AgentMessage, Message};
use pa_core::session_engine::engine::SessionEngine;
use pa_core::session_engine::goal_boundary::custom_message_to_loop_row;
use pa_core::session_engine::goal_continuation::{ContinuationTrigger, GoalContinuationDecision};
use pa_core::session_engine::goal_driver::UsageOutcome;
use pa_core::session_engine::provider_adapter::json_round_trip;
use pa_types::session::CustomMessage;
use serde_json::{json, Value};
use tokio::sync::Mutex;

pub(crate) type EventSink = std::sync::Arc<dyn Fn(&Value) + Send + Sync>;

fn compact_rlm_text(text: &str, max_length: usize) -> String {
    let compact: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.len() <= max_length {
        return compact;
    }
    let keep = max_length.saturating_sub(3).min(compact.len());
    let mut head = compact[..keep].to_string();
    while head.ends_with(char::is_whitespace) {
        head.pop();
    }
    format!("{head}...")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QueueLane {
    Steering,
    FollowUp,
}

pub(crate) enum NaturalContinuation {
    QueuedInput,
    RequestedCompaction,
    ThresholdDue,
    HeldForRlmWork,
    GoalRow(Box<pa_agent::types::AgentMessage>),
    FallThrough,
}

struct QueuedGoalTurn {
    message: CustomMessage,
    lane: QueueLane,
}

impl QueuedGoalTurn {
    fn preview_text(&self) -> String {
        custom_message_text(&self.message)
    }
}

fn custom_message_text(message: &CustomMessage) -> String {
    match &message.content {
        pa_types::ai::UserContent::Text(text) => text.clone(),
        pa_types::ai::UserContent::Blocks(blocks) => blocks
            .iter()
            .map(|block| match block {
                pa_types::ai::UserContentBlock::Text(text) => text.text.clone(),
                _ => String::new(),
            })
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

pub(crate) struct PrintGoalSurface {
    json_mode: bool,
    sink: EventSink,
    budget_crossed: AtomicBool,
    queued: Mutex<Option<QueuedGoalTurn>>,
    active_label: Mutex<Option<String>>,
    running_frame_at_turn_start: AtomicBool,
    last_action_snapshot: Mutex<Value>,
    last_published_goal: Mutex<pa_types::goal::GoalState>,
}

impl PrintGoalSurface {
    pub(crate) fn new(json_mode: bool) -> Self {
        Self {
            json_mode,
            sink: Arc::new(|event| println!("{event}")),
            budget_crossed: AtomicBool::new(false),
            queued: Mutex::new(None),
            active_label: Mutex::new(None),
            running_frame_at_turn_start: AtomicBool::new(false),
            last_action_snapshot: Mutex::new(Value::Null),
            last_published_goal: Mutex::new(pa_types::goal::empty_goal_state()),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_sink(json_mode: bool, sink: EventSink) -> Self {
        Self {
            json_mode,
            sink,
            budget_crossed: AtomicBool::new(false),
            queued: Mutex::new(None),
            active_label: Mutex::new(None),
            running_frame_at_turn_start: AtomicBool::new(false),
            last_action_snapshot: Mutex::new(Value::Null),
            last_published_goal: Mutex::new(pa_types::goal::empty_goal_state()),
        }
    }

    fn emit(&self, event: &Value) {
        if self.json_mode {
            (self.sink)(event);
        }
    }

    pub(crate) async fn seed_publish_baseline(&self, engine: &SessionEngine) {
        *self.last_published_goal.lock().await = engine.goal_state().await;
    }

    pub(crate) async fn publish_goal_update(&self, engine: &SessionEngine) {
        let goal = engine.goal_state().await;
        let changed = {
            let mut last = self.last_published_goal.lock().await;
            if pa_core::goals::goal_update_dedupe_projection(&last)
                == pa_core::goals::goal_update_dedupe_projection(&goal)
            {
                false
            } else {
                *last = goal.clone();
                true
            }
        };
        if changed {
            self.emit(&json!({
                "type": "goal_update",
                "goal": serde_json::to_value(&goal).unwrap_or(Value::Null),
            }));
        }
    }

    async fn emit_action_snapshot(&self, snapshot: Value) {
        let mut last = self.last_action_snapshot.lock().await;
        if *last == snapshot {
            return;
        }
        *last = snapshot.clone();
        drop(last);
        self.emit(&json!({ "type": "session_action_update", "actions": snapshot }));
    }

    fn queued_snapshot(turn: &QueuedGoalTurn) -> Value {
        let preview = turn.preview_text();
        match turn.lane {
            QueueLane::Steering => json!({
                "queuedCount": 1,
                "steering": [preview],
                "followUps": [],
            }),
            QueueLane::FollowUp => json!({
                "queuedCount": 1,
                "steering": [],
                "followUps": [preview],
            }),
        }
    }

    async fn queue_turn(&self, turn: QueuedGoalTurn) {
        let snapshot = Self::queued_snapshot(&turn);
        *self.queued.lock().await = Some(turn);
        self.emit_action_snapshot(snapshot).await;
    }

    async fn arm_budget_steer(&self, message: CustomMessage) {
        self.budget_crossed.store(true, Ordering::SeqCst);
        self.queue_turn(QueuedGoalTurn {
            message,
            lane: QueueLane::Steering,
        })
        .await;
    }

    async fn hold_threshold_continuation(&self, message: CustomMessage) {
        self.queue_turn(QueuedGoalTurn {
            message,
            lane: QueueLane::FollowUp,
        })
        .await;
    }

    pub(crate) async fn take_budget_steer(&self) -> Option<CustomMessage> {
        if !self.budget_crossed.swap(false, Ordering::SeqCst) {
            return None;
        }
        let mut queued = self.queued.lock().await;
        match queued.as_ref().map(|turn| turn.lane) {
            Some(QueueLane::Steering) => queued.take().map(|turn| turn.message),
            _ => None,
        }
    }

    pub(crate) async fn take_threshold_continuation(&self) -> Option<CustomMessage> {
        let mut queued = self.queued.lock().await;
        match queued.as_ref().map(|turn| turn.lane) {
            Some(QueueLane::FollowUp) => queued.take().map(|turn| turn.message),
            _ => None,
        }
    }

    async fn emit_action_preparing(&self, label: &str) {
        self.emit_action_phase("preparing", label).await;
    }

    async fn emit_action_committing(&self, label: &str) {
        self.emit_action_phase("committing", label).await;
    }

    async fn emit_action_phase(&self, phase: &str, label: &str) {
        *self.active_label.lock().await = Some(label.to_string());
        self.emit_action_snapshot(json!({
            "queuedCount": 0,
            "steering": [],
            "followUps": [],
            "active": { "kind": "turn", "phase": phase, "label": label },
        }))
        .await;
    }

    async fn emit_action_running_if_armed(&self) {
        let mut active = self.active_label.lock().await;
        let Some(label) = active.take() else {
            return;
        };
        self.emit_action_snapshot(json!({
            "queuedCount": 0,
            "steering": [],
            "followUps": [],
            "active": { "kind": "turn", "phase": "running", "label": label },
        }))
        .await;
    }

    pub(crate) async fn emit_command_phase(&self, phase: &str, label: &str) {
        self.emit_action_snapshot(json!({
            "queuedCount": 0,
            "steering": [],
            "followUps": [],
            "active": { "kind": "session_command", "phase": phase, "label": label },
        }))
        .await;
    }

    pub(crate) async fn emit_command_queue_hold(
        &self,
        command_label: &str,
        continuation: &CustomMessage,
    ) {
        let preview = custom_message_text(continuation);
        self.emit_action_snapshot(json!({
            "queuedCount": 1,
            "steering": [],
            "followUps": [preview],
            "active": {
                "kind": "session_command",
                "phase": "running",
                "label": command_label,
            },
        }))
        .await;
    }

    pub(crate) async fn emit_command_queue_drain(&self, continuation: &CustomMessage) {
        let preview = custom_message_text(continuation);
        self.emit_action_snapshot(json!({
            "queuedCount": 1,
            "steering": [],
            "followUps": [preview],
        }))
        .await;
    }

    pub(crate) async fn emit_queue_idle(&self) {
        self.emit_action_snapshot(json!({
            "queuedCount": 0,
            "steering": [],
            "followUps": [],
        }))
        .await;
    }

    pub(crate) fn emit_row_pair(&self, row: &CustomMessage) {
        let value = crate::headless_autonomous::custom_row_wire_value(row);
        for event_type in ["message_start", "message_end"] {
            self.emit(&json!({ "type": event_type, "message": value }));
        }
    }

    pub(crate) fn emit_stream_event(&self, event: &Value) {
        self.emit(event);
    }

    pub(crate) async fn publish_goal_update_forced(&self, engine: &SessionEngine) {
        let goal = engine.goal_state().await;
        *self.last_published_goal.lock().await = goal.clone();
        self.emit(&json!({
            "type": "goal_update",
            "goal": serde_json::to_value(&goal).unwrap_or(Value::Null),
        }));
    }

    pub(crate) fn arm_running_frame_at_turn_start(&self) {
        self.running_frame_at_turn_start
            .store(true, Ordering::SeqCst);
    }

    async fn emit_action_drained(&self) {
        *self.active_label.lock().await = None;
        self.emit_action_snapshot(json!({
            "queuedCount": 0,
            "steering": [],
            "followUps": [],
        }))
        .await;
    }

    pub(crate) async fn wire_accounting(
        self: &Arc<Self>,
        engine: &Arc<SessionEngine>,
        agent: &Arc<Agent>,
    ) -> pa_agent::agent::Subscription {
        let engine = Arc::clone(engine);
        let surface = Arc::clone(self);
        agent
            .subscribe(move |event, _signal| {
                let engine = Arc::clone(&engine);
                let surface = Arc::clone(&surface);
                Box::pin(async move {
                    if let AgentEvent::MessageEnd {
                        message: AgentMessage::Standard(Message::Assistant(assistant)),
                    } = &event
                    {
                        if let Some(wire) =
                            json_round_trip::<_, pa_types::ai::AssistantMessage>(assistant)
                        {
                            if !matches!(
                                wire.stop_reason,
                                pa_types::ai::StopReason::Error | pa_types::ai::StopReason::Aborted
                            ) {
                                let message_id = format!("a-{}", wire.timestamp);
                                let outcome =
                                    engine.record_goal_usage(&message_id, &wire.usage).await;
                                surface.publish_goal_update(&engine).await;
                                match outcome {
                                    Ok(UsageOutcome::BudgetReached) => {
                                        if let Some(steer) = engine.goal_budget_limit_steer().await
                                        {
                                            surface.arm_budget_steer(steer).await;
                                        }
                                    }
                                    Ok(_) => {}
                                    Err(error) => {
                                        eprintln!(
                                            "pa-cli: goal usage accounting persist failed: {error:#}"
                                        );
                                    }
                                }
                            }
                        }
                    }
                    if matches!(event, AgentEvent::AgentStart)
                        && !surface.running_frame_at_turn_start.load(Ordering::SeqCst)
                    {
                        surface.emit_action_running_if_armed().await;
                    }
                    if matches!(event, AgentEvent::TurnStart)
                        && surface
                            .running_frame_at_turn_start
                            .swap(false, Ordering::SeqCst)
                    {
                        surface.emit_action_running_if_armed().await;
                    }
                    surface.publish_goal_update(&engine).await;
                    Ok(())
                })
            })
            .await
    }

    /// The goal arm of the natural-turn-end consult: queued input (the
    /// armed steer) and a compaction due gate the mint; an owning goal
    /// defers behind unsettled descendant work, an ownerless boundary
    /// drops its deferral; the threshold arm mints ahead of the
    /// compaction and holds it; an active goal mints its next
    /// continuation turn inside the same agent run.
    pub(crate) async fn natural_continuation(
        &self,
        engine: &Arc<SessionEngine>,
        model: &pa_types::ai::Model,
        unsettled_rlm_work: bool,
    ) -> NaturalContinuation {
        // Queued session input owns the boundary before any goal work — the armed budget steer ends
        // the run so the queue drains it.
        if self.queued.lock().await.is_some() {
            return NaturalContinuation::QueuedInput;
        }
        if engine.turn_boundary.compaction_scheduled().await {
            return NaturalContinuation::RequestedCompaction;
        }
        // The threshold arm reads the crossing before the consult: a crossing turn
        // mints BEFORE the loop stops; the boundary compacts, and the driver runs
        // the held turn post-compaction.
        let threshold_due = engine.session.auto_compaction_due(model).await;
        match engine
            .consult_goal_continuation(ContinuationTrigger::TurnEnd, unsettled_rlm_work)
            .await
        {
            GoalContinuationDecision::Owed => NaturalContinuation::HeldForRlmWork,
            GoalContinuationDecision::Minted { message, .. } => {
                self.publish_goal_update(engine).await;
                if threshold_due {
                    self.hold_threshold_continuation(*message).await;
                    return NaturalContinuation::ThresholdDue;
                }
                // The natural continuation: the goal's context turn runs as the next
                // turn of the same run; a row that cannot convert drops the mint.
                engine.clear_pending_goal_continuation().await;
                match custom_message_to_loop_row(&message) {
                    Some(row) => NaturalContinuation::GoalRow(Box::new(row)),
                    None => NaturalContinuation::FallThrough,
                }
            }
            GoalContinuationDecision::NotOwned
            | GoalContinuationDecision::NothingOwed
            | GoalContinuationDecision::NotMinted { .. } => {
                if threshold_due {
                    NaturalContinuation::ThresholdDue
                } else {
                    NaturalContinuation::FallThrough
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn drive_boundary(
        &self,
        engine: &SessionEngine,
        boundary: &mut crate::print_boundary::TurnBoundary,
        model: &pa_types::ai::Model,
        api_key: Option<String>,
    ) -> Result<bool, String> {
        let mut ran = false;
        loop {
            if boundary.retry_cancel().is_cancelled() {
                return Ok(ran);
            }
            if let Some(message) = self.take_threshold_continuation().await {
                if engine.goal_state().await.status == pa_types::goal::GoalStatus::Active {
                    self.run_queued_turn(engine, boundary, model, api_key.clone(), &message)
                        .await?;
                    ran = true;
                    continue;
                }
            }
            if let Some(steer) = self.take_budget_steer().await {
                self.run_queued_turn(engine, boundary, model, api_key.clone(), &steer)
                    .await?;
                ran = true;
                continue;
            }
            if let Some(message) = crate::headless_autonomous::latest_assistant_error(engine).await
            {
                engine
                    .fail_goal_for_terminal_error(message.as_deref())
                    .await
                    .map_err(|error| format!("{error:#}"))?;
                self.publish_goal_update(engine).await;
            }
            if let Some(wake_at) = engine.take_goal_backoff_wake_at().await {
                tokio::time::sleep(std::time::Duration::from_millis(
                    wake_at.saturating_sub(pa_core::autonomous::now_millis()),
                ))
                .await;
                if !boundary
                    .admit_continuation(
                        engine,
                        model,
                        api_key.clone(),
                        pa_core::session_engine::goal_driver::GOAL_BACKOFF_WAKE_MARKER_TEXT,
                    )
                    .await?
                {
                    return Ok(ran);
                }
                ran = true;
                continue;
            }
            return Ok(ran);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn run_session_command_continuation(
        &self,
        engine: &SessionEngine,
        boundary: &mut crate::print_boundary::TurnBoundary,
        model: &pa_types::ai::Model,
        api_key: Option<String>,
        message: &CustomMessage,
    ) -> Result<(), String> {
        let label = compact_rlm_text(&custom_message_text(message), 160);
        self.arm_running_frame_at_turn_start();
        self.emit_action_preparing(&label).await;
        self.emit_action_committing(&label).await;
        boundary
            .run_pre_turn(engine, model, api_key.clone())
            .await?;
        engine
            .session
            .prompt_injected_message(message)
            .await
            .map_err(|error| format!("{error:#}"))?;
        engine.session.agent().wait_for_idle().await;
        boundary
            .run_at_settled_turn(engine, model, api_key.clone())
            .await?;
        if let Some(error_message) =
            crate::headless_autonomous::latest_assistant_error(engine).await
        {
            engine
                .fail_goal_for_terminal_error(error_message.as_deref())
                .await
                .map_err(|error| format!("{error:#}"))?;
            self.publish_goal_update(engine).await;
        }
        self.emit_action_drained().await;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn run_queued_turn(
        &self,
        engine: &SessionEngine,
        boundary: &mut crate::print_boundary::TurnBoundary,
        model: &pa_types::ai::Model,
        api_key: Option<String>,
        message: &CustomMessage,
    ) -> Result<(), String> {
        engine.clear_pending_goal_continuation().await;
        let label = compact_rlm_text(&custom_message_text(message), 160);
        self.emit_action_preparing(&label).await;
        self.emit_action_committing(&label).await;
        boundary
            .run_pre_turn(engine, model, api_key.clone())
            .await?;
        engine
            .session
            .prompt_injected_message(message)
            .await
            .map_err(|error| format!("{error:#}"))?;
        engine.session.agent().wait_for_idle().await;
        self.emit_action_drained().await;
        boundary.run_at_settled_turn(engine, model, api_key).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pa_core::session_engine::provider_adapter::json_round_trip;
    use serde_json::json;

    /// One captured event line (the sink's frames, in order).
    type Frames = std::sync::Arc<std::sync::Mutex<Vec<Value>>>;

    fn capture_sink() -> (Frames, EventSink) {
        let frames: Frames = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink: EventSink = {
            let frames = Arc::clone(&frames);
            Arc::new(move |event: &Value| {
                frames.lock().unwrap().push(event.clone());
            })
        };
        (frames, sink)
    }

    fn frame_kinds(frames: &Frames) -> Vec<String> {
        frames
            .lock()
            .unwrap()
            .iter()
            .map(|event| {
                let kind = event["type"].as_str().unwrap_or_default().to_string();
                if kind == "goal_update" {
                    format!(
                        "goal_update:{}",
                        event["goal"]["status"].as_str().unwrap_or_default()
                    )
                } else if kind == "session_action_update" {
                    let actions = &event["actions"];
                    let queued = actions["queuedCount"].as_u64().unwrap_or_default();
                    let active = actions["active"]["phase"].as_str().unwrap_or_default();
                    format!("action:{queued}:{active}")
                } else {
                    kind
                }
            })
            .collect()
    }

    async fn custom_rows(engine: &SessionEngine) -> Vec<(String, String)> {
        engine
            .session
            .entries()
            .await
            .into_iter()
            .filter_map(|entry| match entry {
                pa_types::session::FileEntry::CustomMessage { payload, .. } => Some((
                    payload.custom_type.clone(),
                    match &payload.content {
                        pa_types::ai::UserContent::Text(text) => text.clone(),
                        pa_types::ai::UserContent::Blocks(_) => String::new(),
                    },
                )),
                _ => None,
            })
            .collect()
    }

    async fn wake_marker_rows(engine: &SessionEngine) -> usize {
        engine
            .session
            .entries()
            .await
            .into_iter()
            .filter(|entry| {
                let pa_types::session::FileEntry::Message {
                    message: pa_types::session::AgentMessage::User(user),
                    ..
                } = entry
                else {
                    return false;
                };
                user.content.text()
                    == pa_core::session_engine::goal_driver::GOAL_BACKOFF_WAKE_MARKER_TEXT
            })
            .count()
    }

    async fn assistant_texts(engine: &SessionEngine) -> Vec<String> {
        engine
            .session
            .entries()
            .await
            .into_iter()
            .filter_map(|entry| match entry {
                pa_types::session::FileEntry::Message {
                    message: pa_types::session::AgentMessage::Assistant(assistant),
                    ..
                } => match assistant.content.first() {
                    Some(pa_types::ai::AssistantContentBlock::Text(text)) => {
                        Some(text.text.clone())
                    }
                    _ => None,
                },
                _ => None,
            })
            .collect()
    }

    async fn agent_run_counter(
        engine: &Arc<SessionEngine>,
    ) -> (
        Arc<std::sync::atomic::AtomicU64>,
        pa_agent::agent::Subscription,
    ) {
        let counter = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let counter_clone = Arc::clone(&counter);
        let agent = engine.session.agent().clone();
        let subscription = agent
            .subscribe(move |event, _signal| {
                let counter = Arc::clone(&counter_clone);
                Box::pin(async move {
                    if matches!(event, AgentEvent::AgentEnd { .. }) {
                        counter.fetch_add(1, Ordering::SeqCst);
                    }
                    Ok(())
                })
            })
            .await;
        (counter, subscription)
    }

    async fn goal_bed(
        script: Value,
        settings: Value,
        seed: Option<(&str, Option<u64>)>,
    ) -> GoalBed {
        let dir = tempfile::TempDir::new().unwrap();
        let agent_dir = dir.path().join("agent");
        std::fs::create_dir_all(&agent_dir).unwrap();
        std::fs::write(agent_dir.join("settings.json"), settings.to_string()).unwrap();
        let parsed = pa_ai::faux::script::parse_faux_script(&script).unwrap();
        let registration =
            pa_ai::faux::register_faux_provider(pa_ai::faux::RegisterFauxProviderOptions {
                models: Some(vec![parsed.model]),
                ..Default::default()
            });
        registration.set_responses(parsed.responses);
        registration.set_repeat_last_response(parsed.repeat_last_response);
        let model = registration.get_model();
        let stream_fn =
            pa_core::session_engine::provider_adapter::real_stream_fn(None, model.clone());
        let agent_model: pa_agent::types::Model =
            json_round_trip(&model).expect("the faux model crosses the loop boundary");
        let session_manager = pa_core::session::manager::SessionManager::persisted(
            dir.path(),
            &dir.path().join("sessions"),
        );
        let engine = Arc::new(
            pa_core::session_engine::engine::create_session(
                pa_core::session_engine::engine::SessionEngineConfig {
                    cell_wake: None,
                    on_background_cell: None,
                    on_late_sent_agent_message: None,
                    semantic_edges: None,
                    cron_store: None,
                    telemetry: None,
                    cwd: dir.path().to_path_buf(),
                    agent_dir,
                    mcp_manager: None,
                    model: Some(agent_model),
                    thinking_level: None,
                    stream_fn: Some(stream_fn),
                    tools: Vec::new(),
                    custom_system_prompt: None,
                    prompt_guidelines: Vec::new(),
                    session_manager: Some(session_manager),
                    extra_host_handlers: None,
                    conversation_log_path: None,
                    additional_skill_paths: Vec::new(),
                    additional_prompt_paths: Vec::new(),
                    extra_builtin_skill_overrides: Vec::new(),
                    rlm_subagent_host: None,
                    usage_store: None,

                    inbox: None,
                    progress_note_emit: None,
                    factory_child: false,
                    refine_child: false,
                    factory_contract: None,
                    daemonless: true,
                    rlm_depth: None,
                    model_info: Some(model.clone()),
                    kernel_ready_gate: None,
                    prewarm_ipython_kernel: None,
                    on_background_work_settled: None,
                    bash_notice_wake: None,
                    queued_goal_context_purge: None,
                    queued_steering_probe: None,
                    should_stop_after_turn: None,
                    image_model_router: None,
                    steering_mode: None,
                    follow_up_mode: None,
                },
            )
            .await
            .unwrap(),
        );
        if let Some((objective, budget)) = seed {
            engine
                .seed_initial_goal(objective, budget)
                .await
                .expect("the seed validates");
        }
        let (frames, sink) = capture_sink();
        let surface = Arc::new(PrintGoalSurface::with_sink(true, sink));
        surface.seed_publish_baseline(&engine).await;
        let accounting = surface
            .wire_accounting(&engine, engine.session.agent())
            .await;
        let autonomous_run = std::sync::Arc::new(
            crate::headless_autonomous::HeadlessAutonomous::disabled(dir.path()),
        );
        crate::print_autonomous::wire_continuation_hook(
            &engine,
            engine.session.agent(),
            &model,
            &surface,
            &autonomous_run,
            None,
        );
        GoalBed {
            engine,
            model,
            surface,
            frames,
            _accounting: accounting,
            _autonomous_run: autonomous_run,
            _dir: dir,
        }
    }

    struct GoalBed {
        engine: Arc<SessionEngine>,
        model: pa_types::ai::Model,
        surface: Arc<PrintGoalSurface>,
        frames: Frames,
        _accounting: pa_agent::agent::Subscription,
        _autonomous_run: Arc<crate::headless_autonomous::HeadlessAutonomous>,
        _dir: tempfile::TempDir,
    }

    impl GoalBed {
        async fn prompt(&self, text: &str) -> bool {
            let mut boundary = crate::print_boundary::TurnBoundary::new(false);
            boundary
                .run_pre_turn(&self.engine, &self.model, None)
                .await
                .unwrap();
            self.engine
                .session
                .prompt(text, pa_core::session_engine::PromptOptions::default())
                .await
                .unwrap();
            self.engine.session.agent().wait_for_idle().await;
            boundary
                .run_at_settled_turn(&self.engine, &self.model, None)
                .await
                .unwrap();
            self.surface
                .drive_boundary(&self.engine, &mut boundary, &self.model, None)
                .await
                .unwrap();
            self.engine.goal_owns_continuation_wakeup().await
        }
    }

    fn script(responses: &Value, context_window: u64) -> Value {
        json!({
            "engine": "faux",
            "modelId": "faux-1",
            "modelName": "Faux Model",
            "reasoning": false,
            "contextWindow": context_window,
            "responses": responses,
        })
    }

    fn no_compaction() -> Value {
        json!({ "compaction": { "enabled": false } })
    }

    #[tokio::test]
    async fn seed_rides_the_first_turn_and_stays_silent() {
        let bed = goal_bed(
            script(&json!(["first reply"]), 128_000),
            no_compaction(),
            Some(("finish the work", Some(1_000_000))),
        )
        .await;
        let (counter, subscription) = agent_run_counter(&bed.engine).await;
        let owns = bed.prompt("work").await;
        subscription.unsubscribe().await;
        let runs = counter.load(Ordering::SeqCst);
        assert_eq!(runs, 1, "the continuation turn shares the one run");
        assert!(!owns, "the failed goal no longer owns the boundary");
        let goal = bed.engine.goal_state().await;
        assert_eq!(goal.status, pa_types::goal::GoalStatus::Error);
        assert_eq!(goal.continuations_used, 1, "the seed itself mints nothing");
        let rows = custom_rows(&bed.engine).await;
        assert_eq!(
            rows.iter()
                .filter(|(kind, _)| kind == "goal_context")
                .count(),
            2,
            "the seeded row plus the first turn's minted context"
        );
        let entries = bed.engine.session.entries().await;
        let mut kinds: Vec<String> = Vec::new();
        for entry in &entries {
            match entry {
                pa_types::session::FileEntry::CustomMessage { payload, .. }
                    if payload.custom_type == pa_core::goals::GOAL_CONTEXT_CUSTOM_TYPE =>
                {
                    let details = payload.details.as_ref().unwrap();
                    kinds.push(format!(
                        "goal_context:{}",
                        details["continuationsUsed"].as_u64().unwrap_or_default()
                    ));
                }
                pa_types::session::FileEntry::Message { .. } => {
                    kinds.push("message".to_string());
                }
                _ => {}
            }
        }
        assert_eq!(
            kinds.first().map(String::as_str),
            Some("goal_context:0"),
            "the seeded context row leads the turn"
        );
        assert_eq!(
            kinds.get(1).map(String::as_str),
            Some("message"),
            "the user prompt follows the seeded row"
        );
        assert_eq!(
            kinds.get(2).map(String::as_str),
            Some("message"),
            "the turn's assistant reply closes the turn"
        );
        assert_eq!(
            kinds.get(3).map(String::as_str),
            Some("goal_context:1"),
            "the first turn's mint leads the next turn"
        );
        let texts = assistant_texts(&bed.engine).await;
        assert_eq!(texts, vec!["first reply".to_string()]);
        assert_eq!(
            frame_kinds(&bed.frames),
            vec![
                "goal_update:active",
                "goal_update:active",
                "goal_update:error"
            ]
        );
    }

    #[tokio::test]
    async fn seeding_respects_the_branch() {
        let bed = goal_bed(
            script(&json!(["first reply", "second reply"]), 128_000),
            no_compaction(),
            None,
        )
        .await;
        bed.prompt("work").await;
        assert!(
            !bed.engine
                .seed_initial_goal("finish the work", None)
                .await
                .unwrap(),
            "a branched session never reseeds"
        );
        assert_eq!(
            bed.engine.goal_state().await.status,
            pa_types::goal::GoalStatus::Idle
        );
    }

    #[tokio::test]
    async fn natural_loop_mints_continuations_inside_one_run() {
        let bed = goal_bed(
            script(&json!(["turn one reply", "turn two reply"]), 128_000),
            no_compaction(),
            Some(("finish the work", Some(1_000_000))),
        )
        .await;
        let (counter, subscription) = agent_run_counter(&bed.engine).await;
        let owns = bed.prompt("work").await;
        subscription.unsubscribe().await;
        let runs = counter.load(Ordering::SeqCst);
        assert_eq!(runs, 1, "the continuation turns share the one run");
        assert!(!owns, "the failed goal no longer owns the boundary");
        let texts = assistant_texts(&bed.engine).await;
        assert_eq!(
            texts,
            vec!["turn one reply".to_string(), "turn two reply".to_string()],
            "one assistant reply per continuation turn"
        );
        let rows = custom_rows(&bed.engine).await;
        let contexts = rows
            .iter()
            .filter(|(kind, _)| kind == "goal_context")
            .count();
        assert_eq!(
            contexts, 3,
            "the seed context plus one minted context per turn"
        );
        let goal = bed.engine.goal_state().await;
        assert_eq!(goal.status, pa_types::goal::GoalStatus::Error);
        assert_eq!(goal.continuations_used, 2);
        assert_eq!(
            frame_kinds(&bed.frames),
            vec![
                "goal_update:active",
                "goal_update:active",
                "goal_update:active",
                "goal_update:active",
                "goal_update:error",
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn backoff_wake_runs_the_marker_turn_and_recovers_the_reply() {
        let bed = goal_bed(
            script(&json!([{}, "recovered reply"]), 128_000),
            no_compaction(),
            Some(("finish the work", None)),
        )
        .await;
        let (counter, subscription) = agent_run_counter(&bed.engine).await;
        let owns = bed.prompt("work").await;
        subscription.unsubscribe().await;
        assert_eq!(
            counter.load(Ordering::SeqCst),
            2,
            "the initial run plus the wake turn's run"
        );
        assert!(!owns, "the exhausted faux queue fails the resumed goal");
        assert_eq!(
            wake_marker_rows(&bed.engine).await,
            1,
            "exactly one wake marker turn ran"
        );
        assert_eq!(
            assistant_texts(&bed.engine).await,
            [String::new(), "recovered reply".to_string()],
            "the empty turn, then the wake turn's recovered reply"
        );
        assert_eq!(
            bed.engine.goal_state().await.status,
            pa_types::goal::GoalStatus::Error
        );
    }

    #[tokio::test(start_paused = true)]
    async fn three_empty_turns_hit_the_cap_with_exactly_three_model_calls() {
        let bed = goal_bed(
            script(&json!([{}, {}, {}]), 128_000),
            no_compaction(),
            Some(("finish the work", None)),
        )
        .await;
        let (counter, subscription) = agent_run_counter(&bed.engine).await;
        let owns = bed.prompt("work").await;
        subscription.unsubscribe().await;
        assert_eq!(
            counter.load(Ordering::SeqCst),
            3,
            "the prompt turn plus the two wake turns"
        );
        assert!(!owns, "the capped goal no longer owns the boundary");
        assert_eq!(wake_marker_rows(&bed.engine).await, 2);
        let goal = bed.engine.goal_state().await;
        assert_eq!(goal.status, pa_types::goal::GoalStatus::Error);
        assert_eq!(
            goal.last_error.as_deref(),
            Some(pa_core::session_engine::goal_driver::CONTINUATION_NO_PROGRESS_CAP_REASON)
        );
        assert_eq!(goal.no_progress_streak, Some(3));
    }

    #[tokio::test(start_paused = true)]
    async fn non_goal_empty_turn_returns_without_a_wake() {
        let bed = goal_bed(script(&json!([{}]), 128_000), no_compaction(), None).await;
        let (counter, subscription) = agent_run_counter(&bed.engine).await;
        let owns = bed.prompt("work").await;
        subscription.unsubscribe().await;
        assert!(!owns, "no goal owns the boundary");
        assert_eq!(counter.load(Ordering::SeqCst), 1, "no wake turn ran");
        assert_eq!(wake_marker_rows(&bed.engine).await, 0);
        assert_eq!(
            bed.engine.goal_state().await.status,
            pa_types::goal::GoalStatus::Idle
        );
    }

    #[tokio::test]
    async fn budget_steer_drains_as_its_own_run() {
        let bed = goal_bed(
            script(&json!(["goal turn reply", "wrap-up reply"]), 128_000),
            no_compaction(),
            Some(("finish the work", Some(5))),
        )
        .await;
        let (counter, subscription) = agent_run_counter(&bed.engine).await;
        let owns = bed.prompt("work").await;
        subscription.unsubscribe().await;
        let runs = counter.load(Ordering::SeqCst);
        assert_eq!(runs, 2, "the crossing turn and the steer run");
        assert!(!owns, "the budget-limited goal no longer owns the boundary");
        let goal = bed.engine.goal_state().await;
        assert_eq!(goal.status, pa_types::goal::GoalStatus::BudgetLimited);
        assert_eq!(
            goal.last_reason.as_deref(),
            Some("Reached 5 token goal budget")
        );
        assert_eq!(goal.continuations_used, 0, "the steer consumes no slot");
        let texts = assistant_texts(&bed.engine).await;
        assert_eq!(
            texts,
            vec!["goal turn reply".to_string(), "wrap-up reply".to_string()]
        );
        let rows = custom_rows(&bed.engine).await;
        let budget_rows = rows
            .iter()
            .filter(|(kind, text)| {
                kind == "goal_context" && text.starts_with("[goal: budget-limit]")
            })
            .count();
        assert_eq!(budget_rows, 1, "the wrap-up steer's context row ran");
        assert_eq!(
            frame_kinds(&bed.frames),
            vec![
                "goal_update:budget_limited",
                "action:1:",
                "action:0:preparing",
                "action:0:committing",
                "action:0:running",
                "action:0:",
            ]
        );
    }

    /// The threshold arm's held continuation (the print `-c` shape): the hook mints BEFORE the
    /// run stops, the boundary compacts, and the held turn runs as the post-compaction turn.
    #[tokio::test]
    async fn threshold_hold_mints_before_the_compaction_and_runs_after() {
        // Include faux cache-write usage in the threshold: the resumed history
        // crosses the 25_904 ceiling (32k - 2_000 output - 4_096 headroom),
        // while the compacted continuation stays below it.
        let mut model_script = script(
            &json!([
                "crossing reply",
                "the compaction summary",
                "continuation reply",
            ]),
            32_000,
        );
        model_script["maxTokens"] = json!(2_000);
        let bed = goal_bed_with_resumed_goal(
            model_script,
            json!({
                "compaction": {
                    "enabled": true,
                    "reserveTokens": 1,
                    "keepRecentTokens": 10,
                },
                "autoRefine": { "enabled": false },
            }),
        )
        .await;
        let (counter, subscription) = agent_run_counter(&bed.engine).await;
        let owns = bed.prompt("crossing turn").await;
        subscription.unsubscribe().await;
        let runs = counter.load(Ordering::SeqCst);
        assert_eq!(runs, 2, "the crossing run and the held-turn run");
        assert!(!owns, "the failed goal no longer owns the boundary");
        let texts = assistant_texts(&bed.engine).await;
        assert_eq!(
            texts,
            vec![
                "resumed history reply".to_string(),
                "crossing reply".to_string(),
                "continuation reply".to_string(),
            ],
            "the held continuation ran as the post-compaction turn"
        );
        let entries = bed.engine.session.entries().await;
        let mut marks: Vec<(String, u64)> = Vec::new();
        for entry in &entries {
            match entry {
                pa_types::session::FileEntry::Custom { payload, .. }
                    if payload.custom_type == pa_core::goals::GOAL_STATE_CUSTOM_TYPE =>
                {
                    let slot = payload
                        .data
                        .as_ref()
                        .and_then(|data| data["continuationsUsed"].as_u64())
                        .unwrap_or_default();
                    marks.push((payload.custom_type.clone(), slot));
                }
                pa_types::session::FileEntry::CustomMessage { payload, .. } => {
                    let slot = payload
                        .details
                        .as_ref()
                        .and_then(|details| details["continuationsUsed"].as_u64())
                        .unwrap_or_default();
                    marks.push((payload.custom_type.clone(), slot));
                }
                pa_types::session::FileEntry::Compaction { .. } => {
                    marks.push(("compaction".to_string(), 0));
                }
                _ => {}
            }
        }
        let compaction = marks
            .iter()
            .position(|(kind, _)| kind == "compaction")
            .expect("the threshold arm compacted");
        assert_eq!(
            marks[compaction - 1],
            (pa_core::goals::GOAL_STATE_CUSTOM_TYPE.to_string(), 1),
            "the mint's slot bump immediately precedes the compaction"
        );
        assert_eq!(
            marks[compaction + 1],
            (pa_core::goals::GOAL_CONTEXT_CUSTOM_TYPE.to_string(), 1),
            "the held context row follows the compaction as the next turn"
        );
        assert!(
            marks[compaction + 1..]
                .iter()
                .all(|(kind, _)| kind != "compaction_outcome"),
            "no repeat compaction outcome follows the live summary boundary"
        );
        assert_eq!(
            frame_kinds(&bed.frames),
            vec![
                "goal_update:active",
                "goal_update:active",
                "action:1:",
                "action:0:preparing",
                "action:0:committing",
                "action:0:running",
                "goal_update:active",
                "goal_update:active",
                "action:0:",
                "goal_update:error",
            ]
        );
        let goal = bed.engine.goal_state().await;
        assert_eq!(goal.status, pa_types::goal::GoalStatus::Error);
        assert_eq!(
            goal.continuations_used, 2,
            "the held mint plus the held turn's own natural mint"
        );
    }

    async fn goal_bed_with_resumed_goal(script: Value, settings: Value) -> GoalBed {
        let dir = tempfile::TempDir::new().unwrap();
        let agent_dir = dir.path().join("agent");
        std::fs::create_dir_all(&agent_dir).unwrap();
        std::fs::write(agent_dir.join("settings.json"), settings.to_string()).unwrap();
        let parsed = pa_ai::faux::script::parse_faux_script(&script).unwrap();
        let registration =
            pa_ai::faux::register_faux_provider(pa_ai::faux::RegisterFauxProviderOptions {
                models: Some(vec![parsed.model]),
                ..Default::default()
            });
        registration.set_responses(parsed.responses);
        registration.set_repeat_last_response(parsed.repeat_last_response);
        let model = registration.get_model();
        let stream_fn =
            pa_core::session_engine::provider_adapter::real_stream_fn(None, model.clone());
        let agent_model: pa_agent::types::Model =
            json_round_trip(&model).expect("the faux model crosses the loop boundary");
        let mut session_manager = pa_core::session::manager::SessionManager::persisted(
            dir.path(),
            &dir.path().join("sessions"),
        );
        session_manager.materialize_session_file(Some(dir.path().join("sessions")));
        session_manager
            .append_message(pa_types::session::AgentMessage::User(
                pa_types::ai::UserMessage {
                    content: pa_types::ai::UserContent::Text(
                        String::from("a resumed history turn ") + &"x".repeat(60000),
                    ),
                    timestamp: 1,
                    rest: serde_json::Map::default(),
                },
            ))
            .expect("the resumed user turn appends");
        session_manager
            .append_message(pa_types::session::AgentMessage::Assistant(
            serde_json::from_value(json!({
                "role": "assistant",
                "content": [{ "type": "text", "text": "resumed history reply" }],
                "api": "faux",
                "provider": "faux",
                "model": "faux-1",
                "usage": {
                    "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0,
                    "totalTokens": 0,
                    "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0 }
                },
                "stopReason": "stop",
                "timestamp": 2,
            }))
            .expect("the history reply deserializes"),
        ))
            .expect("the resumed history reply appends");
        {
            let mut driver = pa_core::session_engine::goal_driver::GoalDriver::new();
            driver
                .start(&mut session_manager, "finish the work", Some(1_000_000))
                .unwrap();
        }
        let engine = Arc::new(
            pa_core::session_engine::engine::create_session(
                pa_core::session_engine::engine::SessionEngineConfig {
                    cell_wake: None,
                    on_background_cell: None,
                    on_late_sent_agent_message: None,
                    semantic_edges: None,
                    cron_store: None,
                    telemetry: None,
                    cwd: dir.path().to_path_buf(),
                    agent_dir,
                    mcp_manager: None,
                    model: Some(agent_model),
                    thinking_level: None,
                    stream_fn: Some(stream_fn),
                    tools: Vec::new(),
                    custom_system_prompt: None,
                    prompt_guidelines: Vec::new(),
                    session_manager: Some(session_manager),
                    extra_host_handlers: None,
                    conversation_log_path: None,
                    additional_skill_paths: Vec::new(),
                    additional_prompt_paths: Vec::new(),
                    extra_builtin_skill_overrides: Vec::new(),
                    rlm_subagent_host: None,
                    usage_store: None,

                    inbox: None,
                    progress_note_emit: None,
                    factory_child: false,
                    refine_child: false,
                    factory_contract: None,
                    daemonless: true,
                    rlm_depth: None,
                    model_info: Some(model.clone()),
                    kernel_ready_gate: None,
                    prewarm_ipython_kernel: None,
                    on_background_work_settled: None,
                    bash_notice_wake: None,
                    queued_goal_context_purge: None,
                    queued_steering_probe: None,
                    should_stop_after_turn: None,
                    image_model_router: None,
                    steering_mode: None,
                    follow_up_mode: None,
                },
            )
            .await
            .unwrap(),
        );
        assert_eq!(
            engine.goal_state().await.status,
            pa_types::goal::GoalStatus::Active,
            "the persisted goal state loads at construction"
        );
        let (frames, sink) = capture_sink();
        let surface = Arc::new(PrintGoalSurface::with_sink(true, sink));
        surface.seed_publish_baseline(&engine).await;
        let accounting = surface
            .wire_accounting(&engine, engine.session.agent())
            .await;
        let autonomous_run = std::sync::Arc::new(
            crate::headless_autonomous::HeadlessAutonomous::disabled(dir.path()),
        );
        crate::print_autonomous::wire_continuation_hook(
            &engine,
            engine.session.agent(),
            &model,
            &surface,
            &autonomous_run,
            None,
        );
        GoalBed {
            engine,
            model,
            surface,
            frames,
            _accounting: accounting,
            _autonomous_run: autonomous_run,
            _dir: dir,
        }
    }
}
