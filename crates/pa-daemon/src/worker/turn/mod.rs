//! One agent turn: the runner that admits queued input, drives the
//! engine, and settles the result.
mod engine;
mod events;
mod passivation;
mod pick;

use super::{
    checkpoint_queue_recovery, compact_action_label, emit_refinement_event_for_session, json,
    oneshot, EventPump, Lane, Notify, PromptRequest, QueueCheckpoint, QueuedItem, SessionCore,
    SessionEngine, TurnSettle, TurnWaiter, Value, WorkerRecoveryJournal, INBOX_ARRIVAL_QUEUE_KEY,
};
use engine::{drive_engine_events, EngineTurnInputs};
pub(super) use passivation::PassivationContext;
use std::sync::{Arc, Mutex};

pub(super) struct TurnRunner {
    pub(crate) core: Arc<Mutex<SessionCore>>,
    pub(super) input_pauses: crate::session_input_pause::InputPauseTable,
    /// The prompt-admission registry: an admitted prompt clears when its
    /// turn settles.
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

impl TurnRunner {
    pub(super) async fn run(self) {
        loop {
            let engine = self.engine.clone();
            // The live inbox store and routing policy, fetched before the core
            // lock (the inbox slot and the router have their own mutexes): a
            // picked arrival row consumes from it.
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
                    // A stopping runner starts nothing either.
                    super::queue::release_start_waiters(&mut core);
                    drop(core);
                    // The shutdown handler waits on the idle notify before
                    // disposing the kernel; the runner's last chance to fire it.
                    self.idle_notify.notify_waiters();
                    return;
                }
                // A cleared suspension alone must not admit: a manual
                // compaction is a busy state the resume sites do NOT clear.
                if core.queued_input_parked(&self.input_pauses) {
                    core.busy = false;
                    // A parked runner starts nothing: a prompt waiting on its
                    // run's start answers now, like an admission while parked.
                    super::queue::release_start_waiters(&mut core);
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
                // No pickup checkpoint: admission recorded its busy evidence; the
                // settle's `turn_end` verdict parks the session later. The item leaves
                // the queue projection BEFORE its turn starts (a stale row would
                // reject a browse edit).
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
    /// One delivery: the first item anchors the turn and the rest ride
    /// as co-delivered user rows of the same run.
    pub(super) async fn run_turn(
        &self,
        engine: std::sync::Arc<dyn SessionEngine>,
        lane: Lane,
        mut items: Vec<QueuedItem>,
    ) {
        let Some((first, batched)) = items.split_first() else {
            return;
        };
        let (agent_start, prompt_index, request) = self.run_turn_setup(&engine, first, batched);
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
        // Own engine clone, fenced on the session identity it serviced:
        // a branch move or replacement swaps the store mid-review.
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
        // The waiters leave the items behind (done = None): on shutdown,
        // the batch's unaccepted tail returns to its lane below. A start
        // waiter answers now, after this run's `agent_start` went out.
        let mut items_done: Vec<oneshot::Sender<TurnSettle>> = Vec::new();
        for waiter in items.iter_mut().filter_map(|item| item.done.take()) {
            match waiter {
                TurnWaiter::Settled(done) => items_done.push(done),
                TurnWaiter::Started(started) => {
                    let _ = started.send(());
                }
            }
        }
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
        let persist_failed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let persist_failed_seen = Arc::clone(&persist_failed);
        let persist_failed_probe = Arc::clone(&persist_failed);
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
            drive_engine_events(
                prompt_index,
                request,
                EngineTurnInputs {
                    engine: &engine,
                    core: &core,
                    events: &events,
                    turn_coalescer: &turn_coalescer,
                    herdr: &herdr,
                    agent_dir: &agent_dir,
                    agent_start: &agent_start,
                    turn_outcome_slot: &turn_outcome_slot,
                    run_open_seen: &run_open_seen,
                    herdr_settle_error_seen: &herdr_settle_error_seen,
                    herdr_run_end_seen: &herdr_run_end_seen,
                    persist_failed_seen: &persist_failed_seen,
                    persist_failed_probe: &persist_failed_probe,
                    batch_len,
                    custom_accepted_row,
                    arrival_row,
                    inbox_arrivals: &inbox_arrivals,
                    inbox: &inbox,
                    accepted_prefix_seen: &accepted_prefix_seen,
                },
            )
        });
        let held_run_end = turn.await.ok().flatten();
        let accepted_rows = accepted_prefix.load(std::sync::atomic::Ordering::SeqCst);
        // The emit path is joined: a stale parked partial must not
        // surface after the settle events.
        coalescer.close();
        flusher.abort();
        if let Some(frame) = held_run_end {
            self.emit_turn_event(frame);
        }

        let more_queued = {
            let mut core = self.core.lock().unwrap();
            // A shutdown never loses admitted input: the batch items whose
            // transcript row never persisted exist nowhere else, so they
            // return to the front of their lane, in order.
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
            Self::settle_turn(&mut core, settle_engine.as_ref())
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
        // The settle checkpoint: the idle flip precedes it, so an unclean
        // kill from here on must NOT read as interrupted work; undelivered
        // lanes stay busy (admitted work a revive must redeliver).
        checkpoint_queue_recovery(
            &self.recovery,
            &self.core,
            QueueCheckpoint::Settle {
                operation: "turn_end",
            },
        );
        let session_path = {
            let core = self.core.lock().unwrap();
            core.store
                .as_ref()
                .map(|store| store.path.clone())
                .filter(|path| !path.as_os_str().is_empty())
        };
        let existing_outcome = turn_outcome.lock().unwrap().take();
        let can_surface_sync_error = matches!(existing_outcome, None | Some(TurnSettle::Completed));
        let mut sync_error: Option<String> = None;
        if !persist_failed.load(std::sync::atomic::Ordering::SeqCst) {
            if let Some(path) = session_path {
                match tokio::task::spawn_blocking(move || {
                    std::fs::OpenOptions::new()
                        .write(true)
                        .open(&path)?
                        .sync_all()
                })
                .await
                {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => {
                        let message = format!("Failed to sync session transcript: {error:#}");
                        eprintln!("pa-daemon: {message}");
                        if can_surface_sync_error {
                            sync_error = Some(message);
                        }
                    }
                    Err(error) => {
                        let message = format!("Failed to sync session transcript: {error}");
                        eprintln!("pa-daemon: {message}");
                        if can_surface_sync_error {
                            sync_error = Some(message);
                        }
                    }
                }
            }
        }
        if let Some(error) = sync_error.clone() {
            {
                let mut core = self.core.lock().unwrap();
                core.turn_completed = false;
                core.last_turn_error = Some(error.clone());
            }
            self.herdr
                .lock()
                .unwrap()
                .run_ended(Some(error.clone()), more_queued);
            self.emit_turn_event(json!({ "type": "turn_end", "error": error }));
        }
        let _ = self.emit_action_update(&snapshot);
        self.idle_notify.notify_waiters();
        for admission_id in settled_admissions {
            self.prompt_admissions.clear(&admission_id);
        }
        // The turn is fully unwound: the waiting prompt now resolves, so
        // a client's next request always observes the idle session.
        let settled_outcome = match sync_error {
            Some(error) => Some(TurnSettle::Failed(error)),
            None => existing_outcome,
        };
        if let Some(result) = settled_outcome {
            for done in items_done {
                let _ = done.send(result.clone());
            }
        }
        // The compact-trigger round services off the settle as a
        // background task: the queued next prompt's admission never waits
        // on it. The round is the refinement child's spawn — fire-and-wake;
        // the child's proposal applies when it settles (the apply emits the
        // outcome rows and the `refine_complete` event).
        {
            let engine = review_engine;
            let core = Arc::clone(&self.core);
            let events = self.events.clone();
            let review_session_id = review_session_id.clone();
            tokio::spawn(async move {
                // The round takes the engine's session mutex on the blocking
                // pool, never on this async task: a `blocking_lock` from the
                // runtime thread deadlocks.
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

    fn run_turn_setup(
        &self,
        engine: &Arc<dyn SessionEngine>,
        first: &QueuedItem,
        batched: &[QueuedItem],
    ) -> (Value, usize, PromptRequest) {
        let agent_start = self.agent_start_frame(first);
        self.emit_turn_event(agent_start.clone());
        self.emit_turn_event(json!({ "type": "turn_start" }));
        // The pane reporter's run boundary (TS `agent_start`): working.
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
        (agent_start, prompt_index, request)
    }

    fn settle_turn(core: &mut SessionCore, settle_engine: &dyn SessionEngine) -> bool {
        let more_queued = !core.steering.is_empty() || !core.follow_up.is_empty();
        // Publish the note clear and idle transition atomically to
        // roster readers, which capture core then the engine note.
        // An abort-gated run may emit no later event to repair a
        // roster push that observes idle with its old note.
        // AgentEnd may have retained the note for work withdrawn before
        // this settle. Recheck the lanes even when that frame was observed.
        if !more_queued {
            settle_engine.clear_progress_note();
        }
        core.busy = false;
        core.active_action = None;
        core.running_admission_ids.clear();
        more_queued
    }
}
