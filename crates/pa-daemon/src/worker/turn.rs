use super::{
    checkpoint_queue_recovery, compact_action_label, consume_shown_inbox_items_locked,
    create_daemon_event_meta, deliver_inbox_arrival_row_for_route_locked,
    emit_refinement_event_for_session, gather_delivery_batch, json, oneshot, session_snapshot,
    AssistantSnapshot, DaemonOutbound, EngineEvent, EventPump, Lane, Map, Notify, OutboundFrame,
    PromptRequest, QueueCheckpoint, QueuedItem, Result, SessionActionSnapshot, SessionCore,
    SessionEngine, TurnSettle, Value, WorkerRecoveryJournal, ABORTED_TURN_SETTLE_ERROR,
    INBOX_ARRIVAL_QUEUE_KEY,
};

use std::sync::{Arc, Mutex};

pub(super) struct TurnRunner {
    pub(crate) core: Arc<Mutex<SessionCore>>,
    pub(super) input_pauses: crate::session_input_pause::InputPauseTable,
    pub(super) prompt_admissions: crate::prompt_admission::WorkerAdmissions,
    pub(super) work_notify: Arc<super::WorkNotify>,
    pub(super) idle_notify: Arc<Notify>,
    pub(crate) events: Arc<EventPump>,
    pub(super) engine: std::sync::Arc<dyn SessionEngine>,
    pub(super) recovery: Arc<Mutex<Option<WorkerRecoveryJournal>>>,
    pub(super) active_session_id: String,
    pub(super) roster_pushes: crate::roster_activity::RosterPushQueue,
    /// The idle passivation's live-bash gate.
    pub(super) user_bash: std::sync::Arc<crate::user_bash::UserBash>,
    pub(super) passivation: PassivationContext,
    /// The shared pane-reporter slot (the Worker's `herdr` field): the
    /// runner reads it at every boundary so a create-time rebind is always
    /// current.
    pub(super) herdr: std::sync::Arc<std::sync::Mutex<crate::herdr::HerdrReporter>>,
    /// The batch the queued inbox arrival row covers (the worker's
    /// `inbox_arrivals`) and the engine whose live inbox it consumes from.
    pub(super) inbox_arrivals: pa_core::session_engine::inbox::InboxArrivals,
    pub(super) inbox_engine: Option<std::sync::Weak<crate::agent_engine::AgentSessionEngine>>,
}

/// The idle-passivation context on the turn runner: the worker token
/// for the graceful-stop request.
pub(super) struct PassivationContext {
    pub(super) agent_dir: std::path::PathBuf,
    pub(super) link: std::sync::Arc<crate::supervisor_link::SupervisorLink>,
    pub(super) worker_token: String,
}

impl TurnRunner {
    pub(super) async fn run(self) {
        loop {
            let engine = self.engine.clone();
            // The live inbox store and routing policy, fetched before the core
            // lock (settings lookup touches disk and the inbox slot has its own
            // mutex): a picked arrival row consumes from it.
            let inbox_engine = self
                .inbox_engine
                .as_ref()
                .and_then(std::sync::Weak::upgrade);
            let inbox = inbox_engine
                .as_deref()
                .and_then(crate::agent_engine::AgentSessionEngine::inbox);
            let allow_inline = inbox_engine
                .as_deref()
                .is_none_or(crate::agent_inbox::allow_inline_delivery);
            let mut inbox_hold = None;
            let item: Option<(Lane, Vec<QueuedItem>)> = {
                let mut core = self.core.lock().unwrap();
                if core.shutdown_requested {
                    drop(core);
                    self.idle_notify.notify_waiters();
                    return;
                }
                if core.queued_input_parked(&self.input_pauses) {
                    core.busy = false;
                    None
                } else if let Some(due) = core.inbox_wake_hold(tokio::time::Instant::now()) {
                    core.busy = false;
                    inbox_hold = Some(due);
                    None
                } else if core.steering.front().is_some() {
                    Some((
                        Lane::Steering,
                        self.pick(&mut core, Lane::Steering, inbox.as_ref(), allow_inline),
                    ))
                } else if core.follow_up.front().is_some() {
                    Some((
                        Lane::FollowUp,
                        self.pick(&mut core, Lane::FollowUp, inbox.as_ref(), allow_inline),
                    ))
                } else {
                    core.busy = false;
                    None
                }
            };
            if let Some((lane, items)) = item {
                let visible_index = items.iter().position(|item| item.queue_visible);
                let anchor = visible_index.map(|index| &items[index]);
                {
                    let mut core = self.core.lock().unwrap();
                    if let Some(anchor) = anchor {
                        core.active_action = Some(crate::types::SessionActionActive {
                            kind: "turn".to_string(),
                            phase: "preparing".to_string(),
                            label: Some(compact_action_label(
                                anchor.preview.as_deref().unwrap_or(&anchor.message),
                            )),
                        });
                    }
                    let snapshot = Self::snapshot_from(&core);
                    drop(core);
                    let _ = self.emit_action_update(&snapshot);
                }
                self.push_roster_delta();
                self.run_turn(engine, lane, items).await;
                // Refine replies that parked during the turn apply at
                // this park boundary, before any queued turn starts: the
                // next turn must see the applied harness.
                self.apply_parked_refine_replies().await;
            } else {
                // Parked refine child replies apply at this idle
                // boundary: the runner owns turn admission, so the apply's
                // context push can never interleave with a running turn's
                // history (a notice between an assistant tool call and its
                // tool result drops the real result). The apply runs before
                // the idle notify, so a waiter never sees a session whose
                // refinement is still parked.
                self.apply_parked_refine_replies().await;
                // Entering the idle park can make a previously-armed
                // `queued_input_suspended` gate observable (suppressed while
                // `core.busy` was true so follow-ups are only prompted once
                // `handle_prompt` can actually resume admission).
                let _ = crate::worker::summary::emit_action_update_fresh(&self.core, &self.events);
                self.idle_notify.notify_waiters();
                // A held inbox row (`SessionCore::inbox_wake_hold`) is not
                // idle: no activity stamp, no kernel release. It wakes the
                // runner at its due time; any queued work wakes it sooner.
                if let Some(due) = inbox_hold {
                    tokio::select! {
                        () = self.work_notify.notified() => {}
                        () = tokio::time::sleep_until(due) => {}
                    }
                    continue;
                }
                // Every park re-stamps the activity end: the idle-eviction
                // window measures from the TRUE last activity.
                {
                    let mut core = self.core.lock().unwrap();
                    core.last_activity_ms = crate::util::now_ms();
                }
                // A parked parent-owned child releases its kernel with
                // a snapshot flush; the next kernel use revives it.
                self.maybe_release_settled_child_kernel().await;
                // The whole-worker idle passivation (TS's
                // `idleEvictionMinutes` tier, worker-driven): the same park
                // state the kernel release proved, plus the idle clock. The
                // window arms for any idle unattached session under a live
                // threshold; the select's notified arm is the wake path — a
                // queued delivery wins the race and the next park re-arms.
                match self.idle_passivation_window() {
                    Some(remaining) => {
                        tokio::select! {
                            () = self.work_notify.notified() => {}
                            () = tokio::time::sleep(remaining) => {
                                self.maybe_request_idle_passivation().await;
                            }
                        }
                    }
                    None => {
                        self.work_notify.notified().await;
                    }
                }
            }
        }
    }

    /// Apply the parked refinement outcomes at the idle boundary through
    /// the engine's shared commit, then emit each one's durable rows and
    /// event here — sequenced by this runner so they never interleave with
    /// a turn's rows.
    async fn apply_parked_refine_replies(&self) {
        while let Some((source, outcome)) = self.engine.apply_pending_refine_outcome().await {
            let origin = {
                let core = self.core.lock().unwrap();
                core.store
                    .as_ref()
                    .map(|store| (store.session_id().to_string(), core.generation.clone()))
            };
            if let Some((session_id, generation)) = origin {
                super::refinement::emit_refinement_outcome(
                    &self.core,
                    &self.events,
                    &session_id,
                    &generation,
                    source,
                    outcome,
                );
            }
            // The outcome's rows and event are out: release this outcome's
            // debt. A quiescence waiter holds on this debt, so the clear comes
            // after the emission, never at the apply's take.
            self.engine.clear_refine_outcome_owed();
            self.idle_notify.notify_waiters();
        }
    }

    /// Take the next delivery from `lane` and mark the session busy with
    /// it. An inbox arrival row delivers through
    /// [`deliver_inbox_arrival_row_locked`]; its accepted row consumes what
    /// it shows.
    fn pick(
        &self,
        core: &mut SessionCore,
        lane: Lane,
        inbox: Option<&std::sync::Arc<pa_core::session_engine::inbox::SessionInbox>>,
        allow_inline: bool,
    ) -> Vec<QueuedItem> {
        let mut items = gather_delivery_batch(core, lane);
        if let Some(inbox) = inbox {
            for item in items
                .iter_mut()
                .filter(|item| item.queue_key.as_deref() == Some(INBOX_ARRIVAL_QUEUE_KEY))
            {
                deliver_inbox_arrival_row_for_route_locked(
                    core,
                    item,
                    &self.inbox_arrivals,
                    inbox,
                    allow_inline,
                );
            }
        }
        core.running_admission_ids = items
            .iter()
            .filter_map(|item| item.admission_id.clone())
            .collect();
        core.busy = true;
        core.abort_requested = false;
        core.retry_abort_requested = false;
        core.run_cut_at_tool_boundary = false;
        core.running_tool_calls.clear();
        items
    }

    /// Release a parked parent-owned child's kernel; the engine owns the
    /// remaining gates. Failure leaves the kernel resident.
    async fn maybe_release_settled_child_kernel(&self) {
        let release = {
            let core = self.core.lock().unwrap();
            core.rlm_depth > 0
                && core.attached_client_ids.is_empty()
                && !core.compacting
                && !core.shutdown_requested
        };
        if release {
            self.engine.release_settled_child_kernel().await;
        }
    }

    pub(super) fn idle_passivation_window(&self) -> Option<std::time::Duration> {
        let (attached, compacting, shutdown, queued, last_activity, cwd) = {
            let core = self.core.lock().unwrap();
            (
                core.attached_client_ids.is_empty(),
                core.compacting,
                core.shutdown_requested,
                !core.steering.is_empty()
                    || !core.follow_up.is_empty()
                    || !core.pending_next_turn.is_empty()
                    || core.queued_input_suspended
                    || self.input_pauses.paused(),
                core.last_activity_ms,
                core.cwd.clone(),
            )
        };
        if !attached || compacting || shutdown || queued {
            return None;
        }
        if self.user_bash.is_running() {
            return None;
        }
        let settings =
            pa_core::settings::SettingsManager::create(&cwd, &self.passivation.agent_dir);
        let minutes = match settings.get_idle_eviction() {
            pa_core::settings::IdleEviction::Off => return None,
            pa_core::settings::IdleEviction::Minutes(minutes) => minutes,
        };
        let now = crate::util::now_ms();
        let idle_ms = now.saturating_sub(last_activity);
        let threshold_ms = minutes.saturating_mul(60_000);
        Some(std::time::Duration::from_millis(
            threshold_ms.saturating_sub(idle_ms),
        ))
    }

    pub(super) async fn maybe_request_idle_passivation(&self) {
        let (attached, compacting, shutdown, queued, last_activity, cwd) = {
            let core = self.core.lock().unwrap();
            (
                core.attached_client_ids.is_empty(),
                core.compacting,
                core.shutdown_requested,
                !core.steering.is_empty()
                    || !core.follow_up.is_empty()
                    || !core.pending_next_turn.is_empty()
                    || core.queued_input_suspended
                    || self.input_pauses.paused(),
                core.last_activity_ms,
                core.cwd.clone(),
            )
        };
        if !attached || compacting || shutdown || queued {
            return;
        }
        if self.user_bash.is_running() {
            return;
        }
        let settings =
            pa_core::settings::SettingsManager::create(&cwd, &self.passivation.agent_dir);
        let minutes = match settings.get_idle_eviction() {
            pa_core::settings::IdleEviction::Off => return,
            pa_core::settings::IdleEviction::Minutes(minutes) => minutes,
        };
        if crate::util::now_ms().saturating_sub(last_activity) < minutes.saturating_mul(60_000) {
            return;
        }
        if !self.engine.can_passivate_worker().await {
            return;
        }
        {
            let core = self.core.lock().unwrap();
            if core.compacting
                || core.shutdown_requested
                || core.queued_input_suspended
                || !core.attached_client_ids.is_empty()
                || !core.steering.is_empty()
                || !core.follow_up.is_empty()
                || !core.pending_next_turn.is_empty()
            {
                return;
            }
        }
        if self.input_pauses.paused() {
            return;
        }
        if self.user_bash.is_running() {
            return;
        }
        let command = serde_json::json!({
            "type": "worker_idle_passivation",
            "workerToken": self.passivation.worker_token,
            "idleMinutes": minutes,
        });
        let _ = self
            .passivation
            .link
            .request(command, std::time::Duration::from_secs(30))
            .await;
    }

    pub(crate) fn push_roster_delta(&self) {
        self.roster_pushes.push();
    }

    fn agent_start_frame(&self, first: &QueuedItem) -> Value {
        let mut frame = json!({ "type": "agent_start" });
        let inbox = self
            .inbox_engine
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
            .and_then(|engine| engine.inbox());
        if let Some(client_id) = first
            .admission_id
            .as_deref()
            .and_then(|id| self.prompt_admissions.client_id(id))
        {
            frame["clientAdmissionId"] = json!(client_id);
        } else if super::continues_session_work(first)
            && !super::inbox_wake_delivers_agent_message(first, inbox.as_ref())
        {
            frame["continuation"] = json!(true);
        }
        frame
    }

    pub(super) async fn run_turn(
        &self,
        engine: std::sync::Arc<dyn SessionEngine>,
        lane: Lane,
        mut items: Vec<QueuedItem>,
    ) {
        let Some((first, batched)) = items.split_first() else {
            return;
        };
        let agent_start = self.agent_start_frame(first);
        self.emit_turn_event(agent_start.clone());
        self.emit_turn_event(json!({ "type": "turn_start" }));
        self.herdr.lock().unwrap().run_started();
        engine.on_turn_start();

        let prompt_index = {
            let core = self.core.lock().unwrap();
            core.store
                .as_ref()
                .map_or(0, crate::session_store::SessionFile::message_count)
                / 2
        };
        let request = PromptRequest {
            batch: batched
                .iter()
                .map(|item| crate::engine::PromptBatchRow {
                    text: item.message.clone(),
                    images: item.images.clone(),
                })
                .collect(),
            message: first.message.clone(),
            images: first.images.clone(),
            source: "user".to_string(),
            agent_message_id: None,
            custom_message: first.custom_message.clone(),
        };
        // `message_update` frames park in a single slot; other frames go
        // out direct, flushing the parked update first (wire order matches
        // event-sequence order).
        let coalescer = {
            let core = self.core.lock().unwrap();
            Arc::new(crate::streaming::TurnStreamCoalescer::new(
                core.active_session_id.clone(),
                core.generation.clone(),
            ))
        };
        let flusher = {
            let coalescer = Arc::clone(&coalescer);
            let events = self.events.clone();
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(crate::streaming::UPDATE_FLUSH_INTERVAL).await;
                    if !coalescer.flush_pending(&events) {
                        break;
                    }
                }
            })
        };
        let engine = engine.clone();
        let core = Arc::clone(&self.core);
        let events = self.events.clone();
        let turn_coalescer = Arc::clone(&coalescer);
        let herdr = std::sync::Arc::clone(&self.herdr);
        let agent_dir = crate::paths::agent_dir().unwrap_or_default();
        let review_engine = std::sync::Arc::clone(&engine);
        let settle_engine = std::sync::Arc::clone(&engine);
        let review_session_id = {
            let core = self.core.lock().unwrap();
            core.store
                .as_ref()
                .map(|store| store.session_id().to_string())
                .unwrap_or_default()
        };
        // The settled outcome reaches the waiting prompt only at full
        // settle: resolving at `Done` queued a follow-up behind the
        // indefinite suspension.
        let settled_admissions: Vec<String> = items
            .iter()
            .filter_map(|item| item.admission_id.clone())
            .collect();
        // The done senders leave the items behind (done = None): on
        // shutdown, the batch's unaccepted tail returns to its lane below.
        let items_done: Vec<oneshot::Sender<TurnSettle>> = items
            .iter_mut()
            .filter_map(|item| item.done.take())
            .collect();
        let turn_outcome = Arc::new(std::sync::Mutex::new(None::<TurnSettle>));
        let turn_outcome_slot = Arc::clone(&turn_outcome);
        // Whether the last `agent_start` on the wire is still unclosed: the
        // delivery's own opens it, an engine `agent_start` that passes the
        // abort gate re-opens it, an engine `agent_end` that passes closes it.
        let run_open = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let run_open_seen = Arc::clone(&run_open);
        // The pane reporter's settle hold: a run that FAILED without the
        // engine's `agent_end` (a provider error before any terminal
        // assistant row) still parks its error here, so the settle's
        // fallback report can block the pane with the message instead
        // of a false idle.
        let herdr_settle_error = Arc::new(std::sync::Mutex::new(None::<String>));
        let herdr_settle_error_seen = Arc::clone(&herdr_settle_error);
        // Whether the PANE REPORTER already received this run's end —
        // set only where `run_ended` is actually called (a later run of the
        // same turn re-opens it, so it is not the wire flag above).
        let herdr_run_end = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let herdr_run_end_seen = Arc::clone(&herdr_run_end);
        let batch_len = items.len();
        // A plain prompt's accepted rows are the core's admitted user rows, so
        // a notice row emitted before admission must not take a slot. An
        // injected row or a session command's echo row is a host custom row.
        let custom_accepted_row = request.custom_message.is_some()
            || crate::session_commands::parse_prompt_session_command(&request.message).is_some();
        // The arrival row's accepted transcript row consumes what it shows.
        let arrival_row = items
            .iter()
            .position(|item| item.queue_key.as_deref() == Some(INBOX_ARRIVAL_QUEUE_KEY));
        let inbox_arrivals = self.inbox_arrivals.clone();
        let inbox = self
            .inbox_engine
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
            .and_then(|engine| engine.inbox());
        // The accepted prefix must survive an engine panic after persistence.
        let accepted_prefix = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let accepted_prefix_seen = Arc::clone(&accepted_prefix);
        let turn = tokio::task::spawn_blocking(move || {
            // The engine's own terminal `turn_end` frame keeps the
            // trailing `Done` fallback silent.
            let mut engine_turn_ended = false;
            // The picked batch's accepted rows (primary, then one per
            // batched item) that passed the abort gate and persisted.
            let mut accepted_rows = 0usize;
            let mut active_running = false;
            // Restored next-turn rows are PREFIX rows: the "Starting" row
            // drops at the accepted row. The flip closure reads the flag
            // while the prefix loop writes it, hence the Cell.
            let emitting_prefix_rows = std::cell::Cell::new(false);
            // The outcome row names the last `auto_retry_start` error on
            // success too: one row replaces TS's per-attempt error rows
            // (operator ruling 2026-09-23).
            let mut last_retry_error: Option<String> = None;
            // A failed run's `agent_end` frame, held for the frame after it.
            let mut held_run_end: Option<Value> = None;
            // Whether the run's latest `turn_end` ran tools.
            let mut last_turn_ran_tools = false;
            let mut emit = |mut event: EngineEvent| -> bool {
                // A cancelled turn stops consuming its own events, except the frames
                // TS still broadcasts for an interrupted turn: aborted row/tool settle
                // frames and the trailing `Done` (a dropped Done hung `prompt_and_wait`
                // forever).
                if matches!(event, EngineEvent::TurnEnd { .. }) {
                    engine_turn_ended = true;
                }
                let aborted_row = matches!(
                    &event,
                    EngineEvent::AssistantMessage(message)
                        | EngineEvent::AssistantUpdate { message: AssistantSnapshot::Wire(message), .. }
                        | EngineEvent::TurnEnd { message, .. }
                        if message.get("stopReason").and_then(Value::as_str) == Some("aborted")
                ) || matches!(
                    &event,
                    EngineEvent::AssistantUpdate { message: AssistantSnapshot::Loop(message), .. }
                        if matches!(
                            &**message,
                            pa_agent::types::AgentMessage::Standard(pa_agent::types::Message::Assistant(
                                assistant,
                            )) if assistant.stop_reason == pa_agent::types::StopReason::Aborted
                        )
                ) || matches!(
                    &event,
                    EngineEvent::AgentEnd { messages, .. }
                        if messages.iter().any(|message| {
                            message.get("stopReason").and_then(Value::as_str) == Some("aborted")
                        })
                ) || matches!(
                    &event,
                    EngineEvent::AutoRetryEnd { aborted: true, .. }
                );
                let abort_settle = matches!(
                    &event,
                    EngineEvent::ModelChange(_)
                        | EngineEvent::ToolExecutionEnd { .. }
                        | EngineEvent::ToolResultMessage(_)
                        | EngineEvent::TurnEnd { .. }
                        | EngineEvent::AgentEnd { .. }
                        | EngineEvent::Done(_)
                        | EngineEvent::DoneAborted
                );
                let mut core = core.lock().unwrap();
                // The run's TRUE end — an `agent_end` with no queued work
                // taking the next turn — keys both the note clear here and
                // the pane's idle debounce below. An internal boundary that
                // hands the next turn to queued work (the async bash
                // completion that cut this run) keeps the note for the work
                // continuing in the next delivery. Clear before the frame:
                // its roster flush must not publish the stale note.
                if let EngineEvent::TurnEnd { tool_results, .. } = &event {
                    last_turn_ran_tools = !tool_results.is_empty();
                }
                let agent_end = matches!(event, EngineEvent::AgentEnd { .. });
                // A queued steer cuts a run only at a tool boundary, and the
                // row that cut it stays queued until the runner takes it.
                if agent_end {
                    core.run_cut_at_tool_boundary =
                        last_turn_ran_tools && super::steering_cuts_run(&core, inbox.as_ref());
                }
                let more_queued =
                    agent_end && (!core.steering.is_empty() || !core.follow_up.is_empty());
                if agent_end && !more_queued {
                    engine.clear_progress_note();
                }
                // The turn boundary releases RLM child prompt tasks waiting on
                // it, also when the abort gate below swallows the frame.
                if matches!(event, EngineEvent::Done(_) | EngineEvent::DoneAborted) {
                    engine.on_turn_done();
                }
                // Durable model cleanup is independent of visual abort-row
                // suppression and emits no client-facing frame. An admitted user
                // row passes too: the core put it in the live context, so the
                // transcript must keep it.
                if core.abort_requested
                    && !matches!(
                        &event,
                        EngineEvent::ModelChange(_) | EngineEvent::UserMessage(_)
                    )
                    && (core.suppress_aborted_row || !(abort_settle || aborted_row))
                {
                    return false;
                }
                match &event {
                    EngineEvent::AgentStart => {
                        run_open_seen.store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                    EngineEvent::AgentEnd { .. } => {
                        run_open_seen.store(false, std::sync::atomic::Ordering::SeqCst);
                    }
                    _ => {}
                }
                match &event {
                    EngineEvent::AgentStart => {
                        herdr.lock().unwrap().run_started();
                        herdr_run_end_seen.store(false, std::sync::atomic::Ordering::SeqCst);
                    }
                    EngineEvent::AgentEnd { messages, .. } => {
                        herdr
                            .lock()
                            .unwrap()
                            .run_ended(crate::herdr::error_hold_message(messages), more_queued);
                        herdr_run_end_seen.store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                    EngineEvent::AutoRetryStart { .. } => {
                        herdr.lock().unwrap().retry_started();
                        herdr_run_end_seen.store(false, std::sync::atomic::Ordering::SeqCst);
                    }
                    _ => {}
                }
                if let EngineEvent::Compaction {
                    ref mut entry,
                    event: ref mut payload,
                } = event
                {
                    if !entry.is_null() {
                        let repin_started = std::time::Instant::now();
                        let durable_entries = core
                            .store
                            .as_ref()
                            .and_then(|store| store.branch().len().checked_sub(1))
                            .unwrap_or(0);
                        if let Some(id) = core.store.as_ref().and_then(|store| {
                            store.durable_first_kept_entry_id(keep_recent_tokens(
                                &core.cwd, &agent_dir,
                            ))
                        }) {
                            entry["firstKeptEntryId"] = json!(id);
                            if let Some(result) =
                                payload.get_mut("result").and_then(Value::as_object_mut)
                            {
                                result.insert("firstKeptEntryId".to_string(), json!(id));
                            }
                        }
                        pa_core::session_engine::compaction_trace::trace(
                            "emit.compaction_repin",
                            &serde_json::json!({
                                "durableEntries": durable_entries,
                                "micros": repin_started.elapsed().as_micros(),
                            }),
                        );
                    }
                }
                match &event {
                    EngineEvent::ModelChange(change) => {
                        if let Some(Err(error)) = core.store.as_mut().map(|store| {
                            store.persist_entry(
                                "model_change",
                                json!({
                                    "provider": change.provider, "modelId": change.model_id,
                                }),
                            )
                        }) {
                            eprintln!("pa-daemon: model-change persistence failed: {error:#}");
                            return false;
                        }
                    }
                    EngineEvent::UserMessage(message)
                    | EngineEvent::AssistantMessage(message)
                    | EngineEvent::ToolResultMessage(message) => {
                        if let Some(store) = core.store.as_mut() {
                            let _ = store.persist_entry("message", json!({ "message": message }));
                        }
                    }
                    EngineEvent::ToolExecutionStart { tool_call_id, .. } => {
                        core.running_tool_calls.insert(tool_call_id.clone());
                        core.tool_use_count += 1;
                    }
                    EngineEvent::ToolExecutionEnd { tool_call_id, .. } => {
                        core.running_tool_calls.remove(tool_call_id);
                    }
                    EngineEvent::CustomMessage(message) => {
                        if let Some(store) = core.store.as_mut() {
                            let _ = store.persist_entry(
                                "custom_message",
                                json!({
                                    "customType": message.get("customType").cloned().unwrap_or(Value::Null),
                                    "content": message.get("content").cloned().unwrap_or(Value::Null),
                                    "display": message.get("display").cloned().unwrap_or(Value::Bool(true)),
                                    "details": message.get("details").cloned().unwrap_or(Value::Null),
                                }),
                            );
                        }
                    }
                    EngineEvent::Compaction { entry, .. } => {
                        if let Some(store) = core.store.as_mut().filter(|_| !entry.is_null()) {
                            let persist_started = std::time::Instant::now();
                            let _ = store.persist_entry("compaction", entry.clone());
                            pa_core::session_engine::compaction_trace::trace(
                                "emit.compaction_persist",
                                &serde_json::json!({
                                    "micros": persist_started.elapsed().as_micros(),
                                }),
                            );
                        }
                    }
                    EngineEvent::GoalUpdate { goal } => {
                        if let Some(store) = core.store.as_mut() {
                            let _ = store.persist_entry(
                                "custom",
                                json!({
                                    "customType": pa_core::goals::GOAL_STATE_CUSTOM_TYPE,
                                    "data": goal,
                                }),
                            );
                        }
                    }
                    _ => {}
                }
                let mut action_frame: Option<SessionActionSnapshot> = None;
                if !emitting_prefix_rows.get()
                    && accepted_rows < batch_len
                    && (matches!(event, EngineEvent::UserMessage(_))
                        || (custom_accepted_row && matches!(event, EngineEvent::CustomMessage(_))))
                {
                    accepted_rows += 1;
                    accepted_prefix_seen.store(accepted_rows, std::sync::atomic::Ordering::SeqCst);
                    if let Some(inbox) = inbox
                        .as_ref()
                        .filter(|_| arrival_row == Some(accepted_rows - 1))
                    {
                        consume_shown_inbox_items_locked(&mut core, &inbox_arrivals, inbox);
                    }
                    if accepted_rows == 1 {
                        if let Some(active) = core.active_action.as_mut() {
                            active.phase = "committing".to_string();
                        }
                        action_frame = Some(session_snapshot(&core));
                    }
                } else if !active_running
                    && matches!(
                        event,
                        EngineEvent::AssistantUpdate { .. } | EngineEvent::AssistantMessage(_)
                    )
                {
                    active_running = true;
                    if let Some(active) = core.active_action.as_mut() {
                        active.phase = "running".to_string();
                    }
                    action_frame = Some(session_snapshot(&core));
                }
                let done_result = match &event {
                    EngineEvent::Done(result) => {
                        match result {
                            Ok(()) => {
                                core.turn_completed = true;
                                core.last_turn_error = None;
                            }
                            Err(error) => {
                                core.last_turn_error = Some(error.clone());
                            }
                        }
                        pa_core::session_engine::compaction_trace::trace(
                            "turn.done_emitted",
                            &serde_json::json!({
                                "ok": matches!(result, Ok(())),
                            }),
                        );
                        Some(match result {
                            Ok(()) => TurnSettle::Completed,
                            Err(error) => TurnSettle::Failed(error.clone()),
                        })
                    }
                    EngineEvent::DoneAborted => {
                        core.last_turn_error = None;
                        Some(TurnSettle::Aborted)
                    }
                    _ => None,
                };
                // The retry loop decides only after a failed run ended, so
                // that run's `agent_end` goes out after the next event's
                // frames (or at the join): a client sees the pending retry
                // (`auto_retry_start`) before the end of the attempt it
                // retries.
                let failed_run_end = matches!(
                    &event,
                    EngineEvent::AgentEnd { messages, aborted: false }
                        if crate::herdr::error_hold_message(messages).is_some()
                );
                let mut frames: Vec<Value> = match event {
                    EngineEvent::UserMessage(message) => {
                        vec![
                            json!({ "type": "message_start", "message": message }),
                            json!({ "type": "message_end", "message": message }),
                        ]
                    }
                    EngineEvent::AssistantUpdate {
                        message,
                        stream_event,
                    } => {
                        let stream_kind = stream_event
                            .as_ref()
                            .and_then(|event| event.get("type"))
                            .and_then(Value::as_str);
                        let starts_message = stream_kind == Some("start");
                        let settles_run = matches!(
                            stream_kind,
                            Some("text_end" | "thinking_end" | "toolcall_end")
                        );
                        if !starts_message && !settles_run {
                            if let Ok(path) = std::env::var("PA_DAEMON_EVENT_LOG") {
                                use std::io::Write;
                                if let Some(value) = message.clone().into_wire() {
                                    if let Ok(mut file) = std::fs::OpenOptions::new()
                                        .create(true)
                                        .append(true)
                                        .open(&path)
                                    {
                                        let mut event = json!({
                                            "type": "message_update",
                                            "message": value,
                                        });
                                        if let Some(stream_event) = &stream_event {
                                            event["assistantMessageEvent"] = stream_event.clone();
                                        }
                                        let _ = writeln!(file, "{event}");
                                    }
                                }
                            }
                            let sequence = core.last_event_sequence + 1;
                            core.last_event_sequence = sequence;
                            let delta = stream_event
                                .as_ref()
                                .and_then(|event| event.get("delta"))
                                .and_then(Value::as_str)
                                .unwrap_or_default();
                            if !turn_coalescer.park_update(
                                message,
                                stream_kind.unwrap_or_default(),
                                delta,
                                sequence,
                                &events,
                            ) {
                                return false;
                            }
                            Vec::new()
                        } else {
                            match message.into_wire() {
                                Some(value) => {
                                    let mut event = json!({
                                        "type": if starts_message { "message_start" } else { "message_update" },
                                        "message": value,
                                    });
                                    if let Some(stream_event) = stream_event {
                                        event["assistantMessageEvent"] = stream_event;
                                    }
                                    vec![event]
                                }
                                None => Vec::new(),
                            }
                        }
                    }
                    EngineEvent::AssistantMessage(message) => {
                        vec![json!({ "type": "message_end", "message": message })]
                    }
                    EngineEvent::ToolExecutionStart {
                        tool_call_id,
                        tool_name,
                        args,
                    } => vec![json!({
                        "type": "tool_execution_start",
                        "toolCallId": tool_call_id,
                        "toolName": tool_name,
                        "args": args,
                    })],
                    EngineEvent::ToolExecutionUpdate {
                        tool_call_id,
                        partial_result,
                    } => vec![json!({
                        "type": "tool_execution_update",
                        "toolCallId": tool_call_id,
                        "partialResult": partial_result,
                    })],
                    EngineEvent::ToolExecutionEnd {
                        tool_call_id,
                        result,
                        is_error,
                    } => vec![json!({
                        "type": "tool_execution_end",
                        "toolCallId": tool_call_id,
                        "result": result,
                        "isError": is_error,
                    })],
                    EngineEvent::ToolResultMessage(message)
                    | EngineEvent::CustomMessage(message) => vec![
                        json!({ "type": "message_start", "message": message }),
                        json!({ "type": "message_end", "message": message }),
                    ],
                    EngineEvent::CompactionStart { event }
                    | EngineEvent::Compaction { event, .. } => vec![event],
                    EngineEvent::GoalUpdate { goal } => vec![json!({
                        "type": "goal_update",
                        "goal": goal,
                    })],
                    EngineEvent::RefineComplete { result } => vec![json!({
                        "type": "refine_complete",
                        "result": result,
                    })],
                    EngineEvent::RefineFailed { error, source } => vec![json!({
                        "type": "refine_failed",
                        "error": error,
                        "source": source.as_str(),
                    })],
                    // The loop's run-boundary frames (TS `agent_start`/
                    // `agent_end`): the run's whole message set rides
                    // `agent_end` (one frame per agent run — retried and
                    // continued runs included); the rows themselves
                    // already went out through their own events, so no
                    // persist here. A run ending under an abort carries the
                    // marker: between steps and tools the abort keeps the
                    // original `toolUse` turn_end, so the marker is the one
                    // wire fact that separates the aborted settle from a
                    // normal one.
                    EngineEvent::AgentStart => vec![agent_start.clone()],
                    EngineEvent::AgentEnd { messages, aborted } => {
                        let mut frame = json!({
                            "type": "agent_end",
                            "messages": messages,
                        });
                        if aborted {
                            frame["aborted"] = json!(true);
                        }
                        vec![frame]
                    }
                    // Turn-boundary frames: the terminal message and tool
                    // results ride `turn_end`; no persist here.
                    EngineEvent::TurnStart => vec![json!({ "type": "turn_start" })],
                    EngineEvent::TurnEnd {
                        message,
                        tool_results,
                    } => vec![json!({
                        "type": "turn_end",
                        "message": message,
                        "toolResults": tool_results,
                    })],
                    EngineEvent::Done(Ok(())) if !engine_turn_ended => {
                        vec![json!({ "type": "turn_end" })]
                    }
                    EngineEvent::Done(Err(error)) if !engine_turn_ended => {
                        herdr_settle_error_seen
                            .lock()
                            .unwrap()
                            .replace(error.clone());
                        vec![json!({ "type": "turn_end", "error": error })]
                    }
                    EngineEvent::DoneAborted if !engine_turn_ended => vec![json!({
                        "type": "turn_end",
                        "error": ABORTED_TURN_SETTLE_ERROR,
                        "aborted": true,
                    })],
                    EngineEvent::ModelChange(_)
                    | EngineEvent::Done(Ok(()) | Err(_))
                    | EngineEvent::DoneAborted => Vec::new(),
                    EngineEvent::AutoRetryStart {
                        attempt,
                        max_attempts,
                        delay_ms,
                        error_message,
                        reason,
                    } => {
                        last_retry_error = Some(error_message.clone());
                        let mut event = json!({
                            "type": "auto_retry_start",
                            "attempt": attempt,
                            "maxAttempts": max_attempts,
                            "delayMs": delay_ms,
                            "errorMessage": error_message,
                        });
                        match reason {
                            pa_core::session_engine::auto_retry::RetryStartReason::Quick => {}
                            pa_core::session_engine::auto_retry::RetryStartReason::Backup {
                                backup_model,
                            } => {
                                event["reason"] = json!("backup");
                                event["backupModel"] = json!(backup_model);
                            }
                        }
                        vec![event]
                    }
                    EngineEvent::AutoRetryEnd {
                        aborted,
                        success,
                        attempt,
                        final_error,
                        restored_model,
                    } => {
                        let mut event = json!({
                            "type": "auto_retry_end",
                            "success": success,
                            "attempt": attempt,
                        });
                        if aborted {
                            event["aborted"] = json!(true);
                        }
                        if let Some(final_error) = &final_error {
                            event["finalError"] = json!(final_error);
                        }
                        if let Some(restored_model) = restored_model {
                            event["restoredModel"] = json!(restored_model);
                        }
                        let error = final_error
                            .or_else(|| last_retry_error.take())
                            .unwrap_or_else(|| "Unknown error".to_string());
                        last_retry_error = None;
                        let outcome = pa_core::session_engine::messages::
                            create_provider_retry_outcome_message(success, attempt, &error);
                        let outcome = crate::session_commands::custom_message_value(&outcome);
                        if outcome.is_object() {
                            if let Some(store) = core.store.as_mut() {
                                let _ = store.persist_entry(
                                    "custom_message",
                                    json!({
                                        "customType": outcome.get("customType").cloned().unwrap_or(Value::Null),
                                        "content": outcome.get("content").cloned().unwrap_or(Value::Null),
                                        "display": outcome.get("display").cloned().unwrap_or(Value::Bool(true)),
                                        "details": outcome.get("details").cloned().unwrap_or(Value::Null),
                                    }),
                                );
                            }
                        }
                        vec![
                            event,
                            json!({ "type": "message_start", "message": outcome }),
                            json!({ "type": "message_end", "message": outcome }),
                        ]
                    }
                };
                if let Some(snapshot) = action_frame {
                    if core.last_action_snapshot.as_ref() != Some(&snapshot) {
                        core.last_action_snapshot = Some(snapshot.clone());
                        frames.push(json!({
                            "type": "session_action_update",
                            "actions": snapshot,
                        }));
                    }
                }
                if !frames.is_empty() {
                    frames.extend(held_run_end.take());
                }
                if failed_run_end {
                    held_run_end = frames
                        .iter()
                        .position(|frame| frame["type"] == "agent_end")
                        .map(|index| frames.remove(index));
                }
                if let Ok(path) = std::env::var("PA_DAEMON_EVENT_LOG") {
                    use std::io::Write;
                    if let Ok(mut file) = std::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(&path)
                    {
                        for frame in &frames {
                            let _ = writeln!(file, "{frame}");
                        }
                    }
                }
                let mut direct_payloads: Vec<Vec<u8>> = Vec::new();
                for event_json in frames {
                    let sequence = core.last_event_sequence + 1;
                    core.last_event_sequence = sequence;
                    let meta = create_daemon_event_meta(
                        &core.active_session_id,
                        sequence,
                        None,
                        Some(&core.generation),
                    );
                    let outbound = DaemonOutbound::SessionEvent {
                        active_session_id: core.active_session_id.clone(),
                        event: event_json,
                        meta: Some(meta),
                        rest: Map::default(),
                    };
                    let payload = serde_json::to_vec(&outbound).unwrap_or_default();
                    direct_payloads.push(payload);
                }
                if !direct_payloads.is_empty() {
                    turn_coalescer.send_direct(&direct_payloads, &events);
                }
                drop(core);
                if let Some(result) = done_result {
                    *turn_outcome_slot.lock().unwrap() = Some(result);
                }
                true
            };
            let aborted_probe = {
                let core = Arc::clone(&core);
                move || {
                    core.lock().unwrap().abort_requested
                        || core.lock().unwrap().retry_abort_requested
                }
            };
            let parked = {
                let mut core = core.lock().unwrap();
                std::mem::take(&mut core.pending_next_turn)
            };
            emitting_prefix_rows.set(!parked.is_empty());
            for row in parked {
                if !emit(EngineEvent::CustomMessage(row)) {
                    break;
                }
            }
            emitting_prefix_rows.set(false);
            // Sample the worker-owned leaf in memory before the turn runs: the
            // lazy engine restores context through it. Accepted user rows
            // persist only after core admission, inside the run.
            let (file_backed, prompt_context_leaf) = {
                let core = core.lock().unwrap();
                core.store.as_ref().map_or((false, None), |store| {
                    (
                        !store.path.as_os_str().is_empty(),
                        store.leaf_id().map(str::to_string),
                    )
                })
            };
            if file_backed {
                engine.set_prompt_context_boundary(prompt_context_leaf);
            }
            engine.run_prompt(prompt_index, request, &aborted_probe, &mut emit);
            held_run_end
        });
        let held_run_end = turn.await.ok().flatten();
        let accepted_rows = accepted_prefix.load(std::sync::atomic::Ordering::SeqCst);
        let flush_on_close = {
            let core = self.core.lock().unwrap();
            !core.abort_requested && !core.turn_cancelled && !core.suppress_aborted_row
        };
        coalescer.close(&self.events, flush_on_close);
        flusher.abort();
        if let Some(frame) = held_run_end {
            self.emit_turn_event(frame);
        }

        let more_queued = {
            let mut core = self.core.lock().unwrap();
            if core.shutdown_requested && !core.turn_cancelled {
                let lane_items = match lane {
                    Lane::Steering => &mut core.steering,
                    Lane::FollowUp => &mut core.follow_up,
                };
                for item in items.into_iter().skip(accepted_rows).rev() {
                    lane_items.push_front(item);
                }
            }
            // An arrival row the turn never accepted leaves its shown items waiting.
            let inbox_for_clear = self
                .inbox_engine
                .as_ref()
                .and_then(std::sync::Weak::upgrade)
                .and_then(|engine| engine.inbox());
            crate::worker::queue::clear_unaccepted_shown_inbox_items_locked(
                &mut core,
                inbox_for_clear.as_ref(),
            );
            let more_queued = !core.steering.is_empty() || !core.follow_up.is_empty();
            if !more_queued {
                settle_engine.clear_progress_note();
            }
            core.busy = false;
            core.active_action = None;
            core.running_admission_ids.clear();
            more_queued
        };
        self.push_roster_delta();
        // The fallback `agent_end` closes the last `agent_start` on the wire
        // when no engine `agent_end` did: session commands, pre-model
        // failures, the admission consult's pre-run abort (no run
        // registered), and a run a compaction or tree move detached (its
        // frames were swallowed above) — also a later retried or continued
        // run of the same delivery. The engine's per-run frames (one per
        // agent run — the TS `agent_end` `messages` payload) are the real
        // frames.
        if run_open.load(std::sync::atomic::Ordering::SeqCst) {
            self.emit_turn_event(json!({ "type": "agent_end" }));
        }
        {
            // The settle's boundary state: the run's own `agent_end`
            // already reported (inside the emit closure) — the pane
            // flag, not the engine's sight flag, so an `agent_end` the
            // abort gate swallowed still settles here too; a run that
            // ended without one reports here — the TS fallback arm.
            // This includes the aborted settle: the run's `agent_start`
            // already flipped the pane working, so suppressing the end
            // would strand the pane working forever (the wire emit's
            // abort-gate suppression is about the TUI's frames, not the
            // pane). A failed run (Done(Err) with no `agent_end`) parks
            // its error in the settle cell and blocks like the TS
            // error-hold arm instead of reporting a false idle.
            // `core.busy` flipped to false above; queued lanes still
            // holding items keep the settle debounced so the next pickup
            // cancels the idle flip.
            let error_hold = herdr_settle_error.lock().unwrap().take();
            if !herdr_run_end.load(std::sync::atomic::Ordering::SeqCst) {
                self.herdr
                    .lock()
                    .unwrap()
                    .run_ended(error_hold, more_queued);
            }
        }
        let snapshot = {
            let core = self.core.lock().unwrap();
            Self::snapshot_from(&core)
        };
        checkpoint_queue_recovery(
            &self.recovery,
            &self.core,
            QueueCheckpoint::Settle {
                operation: "turn_end",
            },
        );
        let session_path = {
            let core = self.core.lock().unwrap();
            core.store.as_ref().map(|store| store.path.clone())
        };
        if let Some(path) = session_path {
            let _ =
                tokio::task::spawn_blocking(move || std::fs::File::open(&path)?.sync_all()).await;
        }
        let _ = self.emit_action_update(&snapshot);
        self.idle_notify.notify_waiters();
        for admission_id in settled_admissions {
            self.prompt_admissions.clear(&admission_id);
        }
        let settled_outcome = turn_outcome.lock().unwrap().take();
        if let Some(result) = settled_outcome {
            for done in items_done {
                let _ = done.send(result.clone());
            }
        }
        {
            let engine = review_engine;
            let core = Arc::clone(&self.core);
            let events = self.events.clone();
            let review_session_id = review_session_id.clone();
            tokio::spawn(async move {
                let spawned = tokio::task::spawn_blocking(move || {
                    pa_core::session_engine::compaction_trace::trace(
                        "autorefine.round_started",
                        &serde_json::Value::Null,
                    );
                    let outcome = engine.consume_compact_auto_refine();
                    pa_core::session_engine::compaction_trace::trace(
                        "autorefine.round_done",
                        &serde_json::json!({ "ran": outcome.is_ok() }),
                    );
                    outcome
                })
                .await
                .unwrap_or_else(|error| {
                    Err(anyhow::anyhow!("auto-refinement task failed: {error}"))
                });
                if let Err(error) = spawned {
                    eprintln!("pa-daemon: auto-refinement after compaction failed: {error:#}");
                    emit_refinement_event_for_session(
                        &core,
                        &events,
                        &review_session_id,
                        json!({ "type": "refine_failed", "error": format!("{error:#}") }),
                    );
                }
            });
        }
    }

    fn emit_action_update(&self, snapshot: &SessionActionSnapshot) -> Result<()> {
        let mut core = self.core.lock().unwrap();
        if core.last_action_snapshot.as_ref() == Some(snapshot) {
            return Ok(());
        }
        core.last_action_snapshot = Some(snapshot.clone());
        let sequence = core.last_event_sequence + 1;
        core.last_event_sequence = sequence;
        let meta = create_daemon_event_meta(
            &core.active_session_id,
            sequence,
            None,
            Some(&core.generation),
        );
        let outbound = DaemonOutbound::SessionEvent {
            active_session_id: core.active_session_id.clone(),
            event: json!({ "type": "session_action_update", "actions": snapshot }),
            meta: Some(meta),
            rest: Map::default(),
        };
        let payload = serde_json::to_vec(&outbound)?;
        drop(core);
        self.events.send(OutboundFrame::session_event(payload));
        Ok(())
    }

    fn snapshot_from(core: &SessionCore) -> SessionActionSnapshot {
        session_snapshot(core)
    }

    fn emit_turn_event(&self, event: Value) {
        let mut core = self.core.lock().unwrap();
        let sequence = core.last_event_sequence + 1;
        core.last_event_sequence = sequence;
        let meta = create_daemon_event_meta(
            &core.active_session_id,
            sequence,
            None,
            Some(&core.generation),
        );
        let outbound = DaemonOutbound::SessionEvent {
            active_session_id: self.active_session_id.clone(),
            event,
            meta: Some(meta),
            rest: Map::default(),
        };
        let payload = serde_json::to_vec(&outbound).unwrap_or_default();
        drop(core);
        self.events.send(OutboundFrame::session_event(payload));
    }
}

fn keep_recent_tokens(cwd: &str, agent_dir: &std::path::Path) -> u64 {
    pa_core::settings::SettingsManager::create(cwd, agent_dir)
        .settings()
        .compaction
        .clone()
        .unwrap_or_default()
        .keep_recent_tokens
        .unwrap_or(pa_core::session_engine::compaction::DEFAULT_KEEP_RECENT_TOKENS)
}
