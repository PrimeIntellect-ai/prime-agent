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

/// The goal frame kinds, in order (`goal_update` statuses and the session-action phases).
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

/// The transcript's custom rows in order: (customType, content head).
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

/// The wake-marker user rows the goal arm's backoff wake admitted, in any turn.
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

/// The transcript's assistant turn texts in order.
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
                Some(pa_types::ai::AssistantContentBlock::Text(text)) => Some(text.text.clone()),
                _ => None,
            },
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn a_queued_goal_turn_retries_a_transient_provider_failure() {
    let bed = goal_bed(
        json!({ "responses": [
                { "text": "", "stopReason": "error", "errorMessage": "429 Too Many Requests" },
                "recovered",
            ] }),
        json!({ "retry": { "enabled": true, "maxRetries": 2, "baseDelayMs": 1 } }),
        None,
    )
    .await;
    let auto_retry = crate::print_auto_retry::PrintAutoRetry::from_settings(
        bed.dir.path(),
        &bed.dir.path().join("agent"),
        &bed.model,
        false,
    );
    let mut boundary = crate::print_boundary::TurnBoundary::new(false).with_auto_retry(
        auto_retry,
        Arc::new(crate::print_auto_retry::PrintRetryCancel::new()),
    );
    let message = CustomMessage {
        custom_type: "goal_continuation".to_string(),
        content: pa_types::ai::UserContent::Text("Continue the goal.".to_string()),
        display: true,
        details: None,
        timestamp: 0,
        rest: serde_json::Map::default(),
    };
    bed.surface
        .run_queued_turn(&bed.engine, &mut boundary, &bed.model, None, &message)
        .await
        .unwrap();
    assert_eq!(
        assistant_texts(&bed.engine)
            .await
            .last()
            .map(String::as_str),
        Some("recovered"),
        "the 429 retries instead of settling the goal turn on the error"
    );
}

/// Count the agent runs (`agent_end` events) a live subscription observes.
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

/// The faux engine bed: engine, tempdir, model, wired surface (accounting +
/// hook), and captured frames. The `--goal` seed runs BEFORE the surface wires.
async fn goal_bed(script: Value, settings: Value, seed: Option<(&str, Option<u64>)>) -> GoalBed {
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
    let stream_fn = pa_core::session_engine::provider_adapter::real_stream_fn(None, model.clone());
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
                board_post_hook: None,
                semantic_edges: None,
                cron_store: None,
                telemetry: None,
                cwd: dir.path().to_path_buf(),
                agent_dir,
                mcp_manager: None,
                model: Some(agent_model),
                thinking_level: None,
                subagent_effort: None,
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
        /*root_node*/ None,
    );
    GoalBed {
        engine,
        model,
        surface,
        frames,
        _accounting: accounting,
        _autonomous_run: autonomous_run,
        dir,
    }
}

struct GoalBed {
    engine: Arc<SessionEngine>,
    model: pa_types::ai::Model,
    surface: Arc<PrintGoalSurface>,
    frames: Frames,
    _accounting: pa_agent::agent::Subscription,
    /// Keeps the composed hook's autonomous arm alive for the bed's lifetime (the hook holds it
    /// weakly).
    _autonomous_run: Arc<crate::headless_autonomous::HeadlessAutonomous>,
    dir: tempfile::TempDir,
}

impl GoalBed {
    /// Admit one prompt through the same driver path the print runtime uses
    /// (the in-loop hook runs the natural continuations inside the one run).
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

/// The context row lands ahead of the user row (its slot still zero), and the
/// seed never announces.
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
    // The active goal mints past the one scripted reply; the second turn
    // overruns the faux queue and fails the goal (the terminal-error arm).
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

/// An unseeded branch reports no seed; a branched (already-seeded) session does not reseed.
#[tokio::test]
async fn seeding_respects_the_branch() {
    let bed = goal_bed(
        script(&json!(["first reply", "second reply"]), 128_000),
        no_compaction(),
        None,
    )
    .await;
    // A prompt first: the branch gains a message, blocking the seed.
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

/// An unbounded-budget goal mints one continuation context per settled turn INSIDE
/// the one agent run.
#[tokio::test]
async fn natural_loop_mints_continuations_inside_one_run() {
    let bed = goal_bed(
        script(&json!(["turn one reply", "turn two reply"]), 128_000),
        no_compaction(),
        Some(("finish the work", Some(1_000_000))),
    )
    .await;
    let (counter, subscription) = agent_run_counter(&bed.engine).await;
    // The third turn overruns the faux queue: its error ends the run and fails the goal.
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
    // The stream: each turn's usage bump, each mint's bump, and the terminal
    // error — no queue frames (the natural mints never queue).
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

/// An empty goal turn arms the backoff window: the wake marker runs as the next turn at
/// the deadline, the recovered reply lands, and the in-loop continuation resumes inside
/// the wake run.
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

/// Three consecutive empty turns end the goal at the cap after exactly three model
/// calls — the third wake never runs.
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

/// A non-goal empty turn never wakes: no marker turn, the boundary returns at once.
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

/// The crossing turn's usage flips the goal to `budget_limited`, the run ends, and the
/// steer drains as its own run.
#[tokio::test]
async fn budget_steer_drains_as_its_own_run() {
    let bed = goal_bed(
        script(&json!(["goal turn reply", "wrap-up reply"]), 128_000),
        no_compaction(),
        Some(("finish the work", Some(3))),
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
        Some("Reached 3 token goal budget")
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
        .filter(|(kind, text)| kind == "goal_context" && text.starts_with("[goal: budget-limit]"))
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
    let crossing = format!("crossing turn {}", "x".repeat(28_000));
    let owns = bed.prompt(&crossing).await;
    subscription.unsubscribe().await;
    let runs = counter.load(Ordering::SeqCst);
    // The crossing turn and the held continuation: two runs (the held turn's
    // own natural mint stays inside its run; faux-queue exhaustion fails the goal).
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
            // The goal-state rows are `Custom` entries (`data` carries the state);
            // the context rows are `CustomMessage` entries (`details` carries the slot).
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
    // The live CompactionSummary prevents a second threshold check from
    // writing a spurious skipped `compaction_outcome` before this turn.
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

/// The threshold bed: a RESUMED session carrying one history turn and an
/// active goal (the persisted goal state the driver loads at construction).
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
    let stream_fn = pa_core::session_engine::provider_adapter::real_stream_fn(None, model.clone());
    let agent_model: pa_agent::types::Model =
        json_round_trip(&model).expect("the faux model crosses the loop boundary");
    // The resumed session: one history turn (a user row and a settled assistant reply), then
    // the active goal state.
    let mut session_manager = pa_core::session::manager::SessionManager::persisted(
        dir.path(),
        &dir.path().join("sessions"),
    );
    session_manager.materialize_session_file(Some(dir.path().join("sessions")));
    session_manager
        .append_message(pa_types::session::AgentMessage::User(
            pa_types::ai::UserMessage {
                content: pa_types::ai::UserContent::Text(
                    // A large history turn: it crosses the reserve headroom on the crossing
                    // turn's request estimate, and the compaction summarizes it away.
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
                board_post_hook: None,
                semantic_edges: None,
                cron_store: None,
                telemetry: None,
                cwd: dir.path().to_path_buf(),
                agent_dir,
                mcp_manager: None,
                model: Some(agent_model),
                thinking_level: None,
                subagent_effort: None,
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
        /*root_node*/ None,
    );
    GoalBed {
        engine,
        model,
        surface,
        frames,
        _accounting: accounting,
        _autonomous_run: autonomous_run,
        dir,
    }
}
