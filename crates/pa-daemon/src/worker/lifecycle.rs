//! Session lifecycle on the worker: shutdown, replacement handoff,
//! resume, compaction triggers, and the wait-for-settled arms.
use super::{
    json, queue_lanes, queued_completion_delivery_rows, response_failure, response_success,
    session_snapshot, AgentSessionEngine, DaemonResponse, QueueCheckpoint, QueuePriority,
    QueuedItem, SessionCore, SessionFile, TurnPolicy, Value, Worker, SIDE_QUESTION_SETTLE_TIMEOUT,
};

/// How long the shutdown waits for the connections' fan-outs to flush.
const SHUTDOWN_FLUSH_BUDGET: std::time::Duration = std::time::Duration::from_secs(2);

impl Worker {
    /// `update_snapshot` (supervisor plane, update flow spec §8): a read-only
    /// capture; the queue lanes persist BEFORE replying, so the reported queue
    /// and the durable respawn state agree (`busy` is the continuation signal).
    pub(crate) fn handle_update_snapshot(&self) -> DaemonResponse {
        let (core_data, lanes, suspended) = {
            let core = self.core.lock().unwrap();
            let store = core.store.as_ref();
            let data = json!({
                "activeSessionId": core.active_session_id,
                "sessionId": store.map(crate::session_store::SessionFile::session_id).unwrap_or_default(),
                "sessionFile": core
                    .store
                    .as_ref()
                    .map(|s| s.path.to_string_lossy().to_string()),
                "cwd": core.cwd,
                "generation": core.generation,
                "runtimeMetadata": {
                    "kind": core.runtime_kind,
                    "rlmChildId": core.rlm_child_id,
                    "parentSessionId": core.parent_session_id,
                    "rlmDepth": core.rlm_depth,
                },
                "queue": {
                    "actions": serde_json::to_value(session_snapshot(&core)).ok(),
                    "steering": core.steering.iter().map(|item| item.message.clone()).collect::<Vec<_>>(),
                    "followUps": core.follow_up.iter().map(|item| item.message.clone()).collect::<Vec<_>>(),
                },
                "busy": core.busy,
                "compacting": core.compacting,
            });
            (data, queue_lanes(&core), core.queued_input_suspended)
        };
        // Journal the lanes after releasing the core lock (record paths take
        // the locks in the opposite order).
        self.persist_queue_snapshot(
            core_data["activeSessionId"].as_str().unwrap_or_default(),
            suspended,
            &lanes,
        );
        response_success(None, "update_snapshot", Some(core_data))
    }

    pub(crate) fn release_session_lease(&self) {
        let lease = self
            .core
            .lock()
            .unwrap()
            .store
            .as_mut()
            .and_then(|store| store.lease.take());
        drop(lease);
    }

    /// Graceful stop: the connection loop exits the process after
    /// replying. The session's telemetry finalizes first.
    pub(crate) async fn handle_shutdown(&self, payload: &Value) -> DaemonResponse {
        let daemon_wide = payload.get("daemonShutdown").and_then(Value::as_bool) == Some(true);
        // The session is closing: the continuation mint sites and their
        // settle-hook retries bail, but unlike a kill the close KEEPS the
        // resume entry — the scheduled jobs survive for the later wake.
        if let Some(agent_engine) = &self.agent_engine {
            agent_engine.mark_session_closed();
        }
        // Abort the side questions before anything else closes: otherwise the
        // reattached client's pane wedges on a turn no event will ever settle.
        self.side_questions
            .abort_all_and_settle(SIDE_QUESTION_SETTLE_TIMEOUT)
            .await;
        let interrupted_turn = {
            let mut core = self.core.lock().unwrap();
            // Every explicit cancellation also sets `abort_requested`.
            let interrupted_turn = core.busy && !core.abort_requested && !core.turn_completed;
            // The shutdown gate closes FIRST: a racing execute_bash must see the
            // stop before the abort runs — a claim that slipped in after the
            // abort would register a controller nothing later cancels, and the
            // exit leaves its child running.
            core.shutdown_requested = true;
            core.abort_requested = true;
            interrupted_turn
        };
        // The running user bash goes with the stop: the passivation stop must
        // never leave the user's process running after the worker exits. Each
        // run kills its tree in its own task, so the stop waits (bounded) for
        // the runs to settle (TS `abortBashForClose`).
        self.user_bash.abort_and_settle().await;
        // TS `shutdown` closes through `session.abort()` -> `requestAbort()`:
        // the in-flight turn's fetch cancels now, not at its next event.
        self.engine.abort_in_flight_turn();
        self.work_notify.notify_one();
        // The settle + teardown must happen before the exit this reply unlocks:
        // `std::process` exit runs no destructors, so an undisposed kernel
        // would be orphaned (the #235 leak class).
        self.compaction.abort();
        self.tree_navigation.abort();
        self.await_session_work_settled().await;
        // A daemon-wide shutdown that interrupted a running turn queues the
        // continuation prompt so the next boot resumes the turn.
        let continue_turn = daemon_wide && interrupted_turn && {
            let mut core = self.core.lock().unwrap();
            let still_interrupted = !core.turn_cancelled && !core.turn_completed;
            if still_interrupted {
                core.steering.push_front(QueuedItem {
                    priority: QueuePriority::Human,
                    preview: None,
                    message: crate::update_restore::UPDATE_RESTART_CONTINUATION_PROMPT.to_string(),
                    custom_message: None,
                    agent_message: None,
                    queue_key: None,
                    admission_id: None,
                    images: Vec::new(),
                    done: None,
                    queue_visible: false,
                    policy: TurnPolicy::Direct,
                    forced_batch: false,
                });
            }
            still_interrupted
        };
        if continue_turn {
            self.checkpoint_queue(QueueCheckpoint::Admitted {
                operation: "prompt_accepted",
            });
        }
        // The children close before the exit (an unreachable child must not
        // block the worker's own exit); their resume entries and scheduled
        // jobs survive.
        let children_closed = match self
            .close_rlm_children(crate::rlm_children::ChildCloseReason::Shutdown)
            .await
        {
            Ok(()) => true,
            Err(error) => {
                eprintln!("pa-daemon: RLM child close at shutdown failed: {error:#}");
                false
            }
        };
        if let Some(agent_engine) = &self.agent_engine {
            agent_engine.dispose_kernel().await;
        }
        if children_closed {
            self.remove_minted_board();
        }
        self.engine.end_telemetry().await;
        self.release_session_lease();
        // The worker's quit (TS `session_shutdown` reason `quit`): the
        // pane reporter releases its pane as the last write on the wire
        // — awaited here so the release lands before this reply unlocks
        // the process exit, and no late report reclaims the pane.
        let reporter = self.herdr.lock().unwrap().clone();
        reporter.release().await;
        // The verdict is durable BEFORE the reply: the supervisor may escalate
        // the stop as soon as the reply lands. Parked (suspended) lanes are not
        // busy: they wait for an explicit resume.
        let busy = {
            let core = self.core.lock().unwrap();
            !core.queued_input_suspended
                && (!core.steering.is_empty() || !core.follow_up.is_empty())
        };
        let _ = self.record_recovery(busy, "shutdown");
        // The reply unlocks the process exit (and the supervisor's stop
        // escalation), so every connection's fan-out first writes the
        // frames broadcast so far - the kill's `session_closed` among them:
        // an exit mid-write tears the frame an attached client is reading.
        // Bounded: a client that stopped reading must not hold the stop.
        let gate = self.events.current_seq();
        let sinks: Vec<_> = self
            .connection_sinks
            .lock()
            .unwrap()
            .iter()
            .filter_map(std::sync::Weak::upgrade)
            .collect();
        let flushed = futures::future::join_all(sinks.iter().map(|sink| sink.wait_flushed(gate)));
        if tokio::time::timeout(SHUTDOWN_FLUSH_BUDGET, flushed)
            .await
            .is_err()
        {
            eprintln!(
                "pa-daemon: shutdown proceeds with a client's frames unflushed after {SHUTDOWN_FLUSH_BUDGET:?}"
            );
        }
        response_success(None, "shutdown", None)
    }

    /// Wait until no turn or compaction run is in flight: the kernel dispose
    /// must never race a live run. The caller requests the aborts first.
    pub(crate) async fn await_session_work_settled(&self) {
        loop {
            // Register the permit before the flag check: a run settling between
            // the two still wakes this waiter (`notify_waiters` reaches
            // registered futures).
            let notified = self.idle_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let core = self.core.lock().unwrap();
                if !core.busy && !core.compacting {
                    return;
                }
            }
            notified.await;
        }
    }

    /// The whole-runtime replacement flows retire the live session before
    /// swapping onto the replacement file: the queued actions cancel, the runs
    /// abort and settle, then the runtime retires and the RLM children close.
    /// Tree moves never run this (the kernel stays warm).
    pub(crate) async fn teardown_for_replacement(&self) -> anyhow::Result<()> {
        // Mark the session closed before the children close: the marker keeps
        // settle retries from minting continuations into the retiring session.
        if let Some(agent_engine) = &self.agent_engine {
            agent_engine.mark_session_closed();
        }
        {
            let mut core = self.core.lock().unwrap();
            core.steering.clear();
            core.follow_up.clear();
        }
        self.compaction.abort();
        self.tree_navigation.abort();
        self.await_replacement_settled().await;
        self.engine.teardown_for_replacement().await;
        // A close failure rethrows out of the teardown: the
        // replacement fails with the old runtime already retired.
        self.close_rlm_children(crate::rlm_children::ChildCloseReason::Replaced)
            .await
    }

    /// Remove the `--no-session` tree board directory this session minted at
    /// create, when the session closes (kill or shutdown) after its RLM
    /// children closed. Descendants only inherit the path, so no live session
    /// of the tree still uses it; a failed child close keeps the directory.
    pub(crate) fn remove_minted_board(&self) {
        let minted = self.core.lock().unwrap().minted_board_path.take();
        if let Some(board_path) = minted {
            pa_core::session_engine::swarm_board::remove_ephemeral_board_dir(&board_path);
        }
    }

    /// Close this session's supervisor-backed RLM children: every runtime
    /// teardown that ends the session runs it, cascading to grandchildren
    /// through each child worker's own close with the same reason.
    pub(crate) async fn close_rlm_children(
        &self,
        reason: crate::rlm_children::ChildCloseReason,
    ) -> anyhow::Result<()> {
        let children = self
            .agent_engine
            .as_ref()
            .and_then(|engine| engine.children.clone());
        match children {
            Some(children) => children.close_children(reason).await,
            None => Ok(()),
        }
    }

    /// Relist the bound session's ledger children (TS
    /// `listPassiveRlmSubagents`): awaited where the identity is bound -
    /// create, and the replacement rebind inside the gate - so the scan is
    /// ordered with the close walk that follows a later replacement.
    pub(crate) async fn reseed_rlm_children(&self) {
        if let Some(children) = self
            .agent_engine
            .as_ref()
            .and_then(|engine| engine.children.clone())
        {
            children.reseed_from_ledger().await;
        }
    }

    /// Wait until the replacement teardown can retire the runtime: no
    /// turn and no compaction in flight. Like the navigation settle, the
    /// park rides a timeout backstop - the turn runner notifies the idle
    /// notify when a run settles, but a compaction settle does not, so a
    /// missed wake must not hang the replacement.
    async fn await_replacement_settled(&self) {
        loop {
            let busy = {
                let mut core = self.core.lock().unwrap();
                let busy = core.busy || core.compacting;
                if busy {
                    core.abort_requested = true;
                    core.turn_cancelled = true;
                }
                busy
            };
            if !busy {
                return;
            }
            // The engine abort cancels the in-flight fetch, so the
            // settle does not wait out a pending provider response.
            self.engine.abort_in_flight_turn();
            let _ = tokio::time::timeout(
                std::time::Duration::from_millis(50),
                self.idle_notify.notified(),
            )
            .await;
        }
    }

    /// The fresh session builds in the background, so the replacement session's
    /// kernel prewarm fires at the replacement, not at the first turn; the
    /// build gate deduplicates it against any racing demand seam.
    pub(crate) fn prewarm_replacement_session(&self) {
        if let Some(agent_engine) = &self.agent_engine {
            let engine = std::sync::Arc::clone(agent_engine);
            tokio::spawn(async move {
                let Ok(model) = engine.resolve_model() else {
                    return;
                };
                let _ = engine.ensure_core_session_async(&model).await;
            });
        }
    }

    /// Rebind the worker onto the replacement session's cwd: the core's cwd
    /// and the engine's cwd slot move onto the target's recorded directory
    /// (nothing old observes the move).
    pub(crate) fn rebind_worker_cwd(&self, cwd: &str) {
        {
            let mut core = self
                .core
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            core.cwd = cwd.to_string();
        }
        self.engine.set_cwd(std::path::PathBuf::from(cwd));
    }

    /// Refresh the replacement session's derived state (TS
    /// `refreshReplacedSessionState` on the `sessionReplaced` event): the
    /// moved-to session's depth re-seeds the worker core and the engine's
    /// RLM identity (a resumed subagent keeps its persisted depth). The schedule
    /// catalog rebind runs separately (`bind_scheduled_jobs`), like the
    /// TS dispatch handlers that call `rebindCronJobsToState` after the
    /// runtime call.
    pub(crate) async fn refresh_replaced_session_state(&self) {
        // The teardown closed the retired session; its successor starts live.
        if let Some(agent_engine) = &self.agent_engine {
            agent_engine.clear_session_closed();
        }
        let (rlm_depth, summary, child_script) = {
            let (mut core, inputs) = self.summary_inputs();
            // The moved-to file's persisted depth wins (the replacement
            // carries no create-config depth).
            let rlm_depth = core
                .store
                .as_ref()
                .and_then(SessionFile::rlm_depth)
                .unwrap_or(0);
            core.rlm_depth = rlm_depth;
            let child_script = core.child_script.clone();
            (rlm_depth, self.summary_locked(&core, inputs), child_script)
        };
        // No thinking flag rides the rebind (the create command's level is
        // already resolved on the engine), and the TS replacement runtime
        // carries no inherited max-depth: the moved-to session's persisted
        // chat override, the global setting, the env, or the default
        // resolve it (`_resolveRlmMaxDepth` precedence). The delegation
        // effort rides the rebind like the thinking level: the create flag
        // or spawn inheritance already resolved on the engine, and `None`
        // would reset an explicit `--subagent-effort` to the settings
        // default. The harness's child engine file rides along: TS children
        // inherit the replacement runtime's `sessionConfig`, which the
        // runtime keeps across its swaps.
        let subagent_effort = self
            .agent_engine
            .as_ref()
            .and_then(|engine| engine.subagent_effort());
        // The refinement-child lane rides the rebind too: a replaced
        // refinement session still refuses spawns, so its identity must
        // keep skipping the settings-default effort fallback.
        let refine_child = self
            .agent_engine
            .as_ref()
            .is_some_and(|engine| engine.refine_child());
        match self
            .engine
            .configure_rlm_identity(crate::engine::RlmSessionIdentity {
                rlm_depth,
                rlm_max_depth: None,
                cwd: Some(summary.cwd.clone()),
                session_id: Some(summary.session_id.clone()),
                session_file: summary.session_file.clone(),
                thinking: None,
                subagent_effort,
                child_script,
                // A TS replacement runtime has no semantic spawn.
                semantic_spawn: None,
                factory_child: false,
                refine_child,
                factory_contract: None,
            }) {
            Ok(()) => self.reseed_rlm_children().await,
            Err(error) => eprintln!("pa-daemon: replacement identity rebind failed: {error:#}"),
        }
        if let Ok(summary_value) = serde_json::to_value(&summary) {
            self.engine.set_session_summary(summary_value);
        }
    }

    /// Bind the live session's schedule catalog: register the artifact
    /// partition, rebind the stored jobs onto the live ids, and start (or
    /// wake) the scheduler. Runs at create and after every replacement swap.
    pub(crate) async fn bind_scheduled_jobs(&self) -> anyhow::Result<()> {
        let binding = {
            let core = self
                .core
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            crate::scheduled_jobs::live_binding(&core)
        };
        if let Some((binding, artifact_dir)) = binding {
            self.scheduled.bind_session(binding, artifact_dir).await?;
        }
        Ok(())
    }

    /// `resume_queue`: the queue's queued work resumes (the turn runner
    /// drains the lanes when idle); the failure string is TS-verbatim for the empty queue.
    pub(crate) fn handle_resume_queue(&self) -> DaemonResponse {
        if let Err(response) = self.require_created("resume_queue") {
            return response;
        }
        let (queued_at_transition, was_suspended) = {
            let mut recovery = self.recovery.lock().unwrap();
            let mut core = self.core.lock().unwrap();
            let has_queued_work = !core.steering.is_empty() || !core.follow_up.is_empty();
            // Persist only the idle parked transition. Active turns have already
            // picked their inputs out of these lanes; rewriting that snapshot
            // could erase their original recovery evidence. An idle compaction
            // picks nothing, so it checkpoints like any idle resume.
            let checkpoint_idle_resume = core.queued_input_suspended && !core.busy;
            if let (true, Some(journal)) = (checkpoint_idle_resume, recovery.as_mut()) {
                let lanes = crate::worker::queue_lanes(&core);
                let store = core.store.as_ref();
                let session_file = store.map(|store| store.path.to_string_lossy().to_string());
                // Keep pickup and cancellation blocked until this transition
                // is durable; failure leaves the live suspension unchanged.
                if let Err(error) = journal.record_queue_checkpoint(
                    &core.active_session_id,
                    store.map_or("", crate::session_store::SessionFile::session_id),
                    session_file.as_deref(),
                    has_queued_work,
                    "queue_resumed",
                    &lanes.steering,
                    &lanes.follow_up,
                    /*suspended*/ false,
                ) {
                    eprintln!("pa-daemon: queue resume checkpoint failed: {error:#}");
                    return response_failure(
                        None,
                        "resume_queue",
                        "Could not persist queue resume state",
                        None,
                    );
                }
            }
            // Busy and already-resumed calls retain legacy behavior
            // without replacing the saved admission snapshot.
            let was_suspended = core.queued_input_suspended;
            core.queued_input_suspended = false;
            core.abort_suspended_queue = false;
            if !core.busy {
                core.abort_requested = false;
            }
            (has_queued_work, was_suspended)
        };
        if was_suspended {
            let _ = crate::worker::summary::emit_action_update_fresh(&self.core, &self.events);
        }
        // Only effects run after unlock; a concurrent later abort must not have
        // its suspension cleared again here.
        self.wake_queued_input();
        let has_queued_work = queued_at_transition || {
            let core = self.core.lock().unwrap();
            !core.steering.is_empty() || !core.follow_up.is_empty()
        };
        if !has_queued_work {
            return response_failure(None, "resume_queue", "No queued work to resume", None);
        }
        response_success(None, "resume_queue", None)
    }

    /// Clear the queued-input suspension and wake the turn runner so parked
    /// lanes drain; an owed continuation re-evaluates here too.
    pub(crate) fn resume_queued_input(&self) {
        let cleared = {
            let mut core = self.core.lock().unwrap();
            let was = core.queued_input_suspended;
            if was {
                core.queued_input_suspended = false;
                core.abort_suspended_queue = false;
                if !core.busy {
                    core.abort_requested = false;
                }
            }
            was
        };
        if cleared {
            let _ = crate::worker::summary::emit_action_update_fresh(&self.core, &self.events);
        }
        self.wake_queued_input();
    }

    /// Wake queued work and re-evaluate owed continuations without changing
    /// the suspension gate.
    pub(crate) fn wake_queued_input(&self) {
        self.work_notify.notify_one();
        if let Some(engine) = self.agent_engine.as_ref() {
            engine.retry_owed_goal_continuation();
        }
    }

    /// Run one compaction and answer with the TS `CompactionResult` wire shape;
    /// skips, aborts, and failures answer with the session's error message.
    pub(crate) async fn handle_compaction(&self, payload: &Value) -> DaemonResponse {
        if let Err(response) = self.require_created("compact") {
            return response;
        }
        let custom_instructions = payload
            .get("customInstructions")
            .and_then(Value::as_str)
            .map(str::to_string);
        {
            // `compact()` aborts first, which suspends queued-input admission: the
            // suspension outlives skip/failure/abort outcomes and is cleared below
            // only for the didCompact + active-goal branch.
            let mut core = self.core.lock().unwrap();
            core.queued_input_suspended = true;
        }
        let _ = crate::worker::summary::emit_action_update_fresh(&self.core, &self.events);
        let outcome = self
            .compaction
            .run(custom_instructions, &self.idle_notify)
            .await;
        // The pump re-schedules on every outcome: a resume site that cleared the
        // suspension MID-window left its item parked behind the compacting gate;
        // without this wake the parked steer would strand forever.
        self.work_notify.notify_one();
        // Mint the owed goal continuation only when nothing is queued;
        // the resume site below clears the suspension gate and wakes
        // the runner (TS `compact()` goal branch).
        let mut goal_continue_scheduled = false;
        if let crate::engine::CompactionOutcome::Compacted { .. } = &outcome {
            let goal_active = self
                .engine
                .goal_state_value()
                .get("status")
                .and_then(Value::as_str)
                == Some("active");
            if goal_active {
                let has_queued = {
                    let core = self.core.lock().unwrap();
                    !core.steering.is_empty() || !core.follow_up.is_empty()
                };
                if !has_queued {
                    // The engine call blocks, so it runs on a blocking thread; a join
                    // failure leaves the continuation un-minted (logged, never silent).
                    let engine = std::sync::Arc::clone(&self.engine);
                    // The mint task's OWN handle, captured at the spawn: a join failure
                    // releases exactly this handle — never the mutable mirror, which a
                    // core rebuild may have re-swapped.
                    let mint_pending_handle = engine.goal_pending_handle();
                    let continuation = tokio::task::spawn_blocking(move || {
                        engine.mint_post_compaction_goal_continuation()
                    })
                    .await
                    .unwrap_or_else(|error| {
                        eprintln!(
                            "pa-daemon: post-compaction goal continuation mint failed: {error}"
                        );
                        // A join failure releases the mint's own captured
                        // handle, so a later boundary may mint.
                        AgentSessionEngine::release_goal_continuation_handle(
                            mint_pending_handle.as_ref(),
                        );
                        None
                    });
                    if let Some(continuation) = continuation {
                        // The state change is durable before the announcement: the mint runs
                        // outside a turn, so the store write rides here, not the emit closure.
                        if let Some(goal) = continuation.goal_update {
                            super::persist_and_emit_goal_update(&self.core, &self.events, &goal);
                        }
                        {
                            let mut core = self.core.lock().unwrap();
                            core.follow_up.push_back(QueuedItem {
                                priority: QueuePriority::Background,
                                preview: None,
                                message: continuation.request.message,
                                custom_message: continuation.request.custom_message,
                                agent_message: None,
                                queue_key: None,
                                admission_id: None,
                                images: continuation.request.images,
                                done: None,
                                queue_visible: false,
                                policy: TurnPolicy::Injected,
                                forced_batch: false,
                            });
                        }
                        // The admission checkpoint: the continuation is admitted while the
                        // session is idle, so without this record a kill before the turn's
                        // settle would park it on a plain boot.
                        self.checkpoint_queue(QueueCheckpoint::Admitted {
                            operation: "follow_up_queued",
                        });
                        // The item's OWN handle releases at the
                        // admission, never the mutable mirror.
                        AgentSessionEngine::release_goal_continuation_handle(
                            continuation.pending_handle.as_ref(),
                        );
                    }
                }
                // The resume site: clears the suspension and wakes the
                // runner.
                self.resume_queued_input();
                goal_continue_scheduled = true;
            }
        }
        match outcome {
            crate::engine::CompactionOutcome::Compacted { run } => {
                let run = *run;
                // The compact-trigger review consumes here while the session is idle;
                // the goal-continue branch defers to that turn's boundary instead of
                // interleaving before it.
                let engine = std::sync::Arc::clone(&self.engine);
                // The round is the refinement child's spawn — fire-and-wake;
                // the child's proposal applies when it settles (the apply
                // emits the outcome rows and the `refine_complete` event).
                let spawned = if goal_continue_scheduled {
                    Ok(())
                } else {
                    tokio::task::spawn_blocking(move || engine.consume_compact_auto_refine())
                        .await
                        .unwrap_or_else(|error| {
                            Err(anyhow::anyhow!("auto-refinement task failed: {error}"))
                        })
                };
                if let Err(error) = spawned {
                    eprintln!("pa-daemon: auto-refinement after compaction failed: {error:#}");
                    self.emit_worker_event(json!({
                        "type": "refine_failed",
                        "error": format!("{error:#}"),
                    }));
                }
                response_success(None, "compact", Some(run.result))
            }
            crate::engine::CompactionOutcome::Skipped { message } => {
                response_failure(None, "compact", &message, None)
            }
            crate::engine::CompactionOutcome::Aborted => {
                response_failure(None, "compact", "Compaction cancelled", None)
            }
            crate::engine::CompactionOutcome::Failed { error } => {
                response_failure(None, "compact", &error, None)
            }
        }
    }

    /// The idle park shared by `wait_for_idle` and the headless barrier:
    /// register the permit before the flag check, or a turn that settles
    /// between the check and the await loses its wake
    /// (`notify_waiters` only reaches registered futures).
    pub(crate) async fn wait_until_idle(&self) {
        loop {
            let idle = self.idle_notify.notified();
            tokio::pin!(idle);
            idle.as_mut().enable();
            if self.is_idle(&self.core.lock().unwrap()) {
                return;
            }
            idle.await;
        }
    }

    /// The idle predicate: no turn running, no owed refinement outcome
    /// pending emission (unless shutdown is requested), and no queued input
    /// left to run (or input paused).
    fn is_idle(&self, core: &SessionCore) -> bool {
        !core.busy
            && (!self.engine.refine_outcome_owed() || core.shutdown_requested)
            && (core.steering.is_empty() && core.follow_up.is_empty() || self.input_pauses.paused())
    }

    /// The idle wait, plus `waitForRlmQuiescence` (TS
    /// `waitForHeadlessCompletion`'s strong arm over `agent-session.ts`
    /// `waitForRlmQuiescence`): the barrier also owns descendant work - it
    /// holds past the session's idle until every tracked child run's
    /// settle funnel fires (after the terminal notice is delivered), and
    /// the settle loop re-runs the idle wait, so a settled child's
    /// terminal notice (a queued turn) drains inside the barrier exactly
    /// like TS's "work may start at the child-settlement boundary"
    /// re-check.
    async fn wait_until_quiescent(&self, payload: &Value) {
        let children = if payload.get("waitForRlmQuiescence").and_then(Value::as_bool) == Some(true)
        {
            self.agent_engine
                .as_ref()
                .and_then(|engine| engine.children.clone())
        } else {
            None
        };
        loop {
            self.wait_until_idle().await;
            let Some(children) = children.as_ref() else {
                return;
            };
            // Register the permit before the unsettled-work read: a run
            // that settles between the read and the await still wakes
            // this waiter.
            let settled = children.settle_notified();
            tokio::pin!(settled);
            settled.as_mut().enable();
            if !children.any_running().await {
                // A settle funnel queues its terminal-notice follow-up BEFORE it
                // marks the run settled, so one more idle wait drains the owed
                // notices (and any parked refinement outcomes) before the
                // barrier answers.
                self.wait_until_idle().await;
                // A notice can start new child work during that drain (a settle
                // hook spawning a descendant): re-read before answering, so the
                // barrier holds for the new work too. The same verdict reads
                // the owed debt: a refinement child parks its outcome BEFORE
                // the settle funnel marks it settled, so this read order
                // (settled, then owed) cannot miss a park whose settle this
                // verdict observed.
                if !children.any_running().await
                    && (!self.engine.refine_outcome_owed()
                        || self.core.lock().unwrap().shutdown_requested)
                {
                    return;
                }
                continue;
            }
            settled.await;
        }
    }

    /// The parent's child wait (`wait_for_idle` with `waitForRlmQuiescence`,
    /// sent by the settle watcher and `collect`): the quiescence barrier,
    /// held while [`Self::pending_background_completions`] is non-zero, the
    /// same count the parent's busy check reads from `get_state`.
    async fn wait_until_child_idle(&self, payload: &Value) {
        if payload.get("waitForRlmQuiescence").and_then(Value::as_bool) != Some(true) {
            self.wait_until_quiescent(payload).await;
            return;
        }
        self.hold_for_background_completions(
            || self.wait_until_quiescent(payload),
            |core, detached| {
                detached + queued_completion_deliveries(core) > 0 || !self.is_idle(core)
            },
        )
        .await;
    }

    /// Re-run `settle` until `held` reads false over the detached-cell count
    /// and the session core. An owed completion ends in a queued notice turn,
    /// whose end notifies idle, and a detached cell leaving the count wakes
    /// the release notify, so the re-check needs no poll.
    async fn hold_for_background_completions<F: std::future::Future<Output = ()>>(
        &self,
        mut settle: impl FnMut() -> F,
        held: impl Fn(&SessionCore, usize) -> bool,
    ) {
        loop {
            // Register both permits before the reads: a completion or a
            // release that lands between the read and the await still wakes
            // this waiter. A cell queues its notice before it drops its hold,
            // so the notice turn's final idle can fire while the count is
            // still non-zero; the release notify covers that wake.
            let idle = self.idle_notify.notified();
            tokio::pin!(idle);
            idle.as_mut().enable();
            settle().await;
            // The handle is read after the settle wait: it is absent while
            // the core session builds.
            let detached_handle = self.pending_detached_completions_handle();
            let released = detached_handle.as_ref().map(|pending| pending.notified());
            tokio::pin!(released);
            if let Some(released) = released.as_mut().as_pin_mut() {
                released.enable();
            }
            // The detached count first: a cell queues its notice before it
            // leaves the count. Then the queued rows and the idle state under
            // one core lock: a notice the turn runner picks after the settle
            // wait has left the queue but made the session busy.
            let detached = detached_handle
                .as_ref()
                .map_or(0, |pending| pending.count());
            if !held(&self.core.lock().unwrap(), detached) {
                return;
            }
            match released.as_pin_mut() {
                Some(released) => tokio::select! {
                    () = idle => {}
                    () = released => {}
                },
                None => idle.await,
            }
        }
    }

    /// `wait_for_idle`: park until the session is idle or `timeoutMs` expires;
    /// expiry returns `timedOut: true` without stopping the session.
    /// `waitForRlmQuiescence` also holds until its RLM children settled and
    /// its owed background completions delivered (the parent-side settle
    /// watcher and `collect` wait out a child's whole subtree this way).
    pub(crate) async fn handle_wait_for_idle(&self, payload: &Value) -> DaemonResponse {
        let timed_out = if let Some(timeout_ms) = payload.get("timeoutMs").and_then(Value::as_u64) {
            tokio::select! {
                biased;
                () = self.wait_until_child_idle(payload) => false,
                () = tokio::time::sleep(std::time::Duration::from_millis(timeout_ms)) => true,
            }
        } else {
            self.wait_until_child_idle(payload).await;
            false
        };
        let data = timed_out.then(|| json!({"timedOut": true}));
        response_success(None, "wait_for_idle", data)
    }

    /// The background lanes' outstanding work at a quiescence observation:
    /// live background work ([`AgentSessionEngine::background_work_count`]:
    /// detached cells and live `bash()` handles) plus
    /// [`queued_completion_deliveries`]. Zero when nothing will wake the
    /// session. The ACP quiescence frames report it; the child-idle decision
    /// reads the narrower [`Self::pending_background_completions`], so a child
    /// that leaves a server running still settles.
    ///
    /// # Panics
    ///
    /// Panics when the session-core mutex is poisoned.
    pub(crate) fn outstanding_background_jobs(&self) -> u64 {
        let core = self.core.lock().unwrap();
        self.outstanding_background_jobs_locked(&core)
    }

    /// The same count over a held session-core guard: a caller that also reads
    /// the session summary takes both from one snapshot, so a completion
    /// notice cannot be dequeued into a new turn between the two reads. A
    /// finished handle's notice is admitted before the handle leaves the live
    /// set, so reading the live count first cannot miss a delivery.
    pub(crate) fn outstanding_background_jobs_locked(&self, core: &SessionCore) -> u64 {
        let live = self
            .agent_engine
            .as_ref()
            .map_or(0, |engine| engine.background_work_count());
        (live + queued_completion_deliveries(core)) as u64
    }

    /// The background completions still owed to this run: detached cells
    /// whose terminal notice is not yet admitted, plus
    /// [`queued_completion_deliveries`]. `get_state` reports it as
    /// `pendingBackgroundCompletions`, and the child wait holds on it
    /// ([`Self::wait_until_child_idle`]). The one intentional difference
    /// from [`AgentSessionEngine::background_work_count`]: a live `bash()`
    /// handle alone does not count, since it may never end (a child that
    /// leaves a server running still settles).
    ///
    /// # Panics
    ///
    /// Panics when the session-core mutex is poisoned.
    pub(crate) fn pending_background_completions(&self) -> u64 {
        let detached = self.pending_detached_completions();
        (detached + queued_completion_deliveries(&self.core.lock().unwrap())) as u64
    }

    fn pending_detached_completions_handle(
        &self,
    ) -> Option<std::sync::Arc<pa_core::kernel::shared::PendingDetachedCompletions>> {
        self.agent_engine
            .as_ref()
            .and_then(|engine| engine.live_handles())
            .and_then(|handles| handles.kernel_provisioner.upgrade())
            .map(|provisioner| provisioner.pending_detached_completions_handle())
    }

    /// Detached cells whose terminal notice is not yet admitted.
    pub(crate) fn pending_detached_completions(&self) -> usize {
        self.pending_detached_completions_handle()
            .map_or(0, |pending| pending.count())
    }

    /// The abort state the headless barrier treats as terminal: an abort
    /// that still owns the queue suspension. Compaction also sets
    /// `queued_input_suspended` (and `abort_requested` while interrupting a
    /// turn), so `abort_suspended_queue` tracks abort-owned suspension
    /// separately and clears on every queue resume or new turn admission.
    fn headless_abort_terminal(core: &SessionCore) -> bool {
        core.shutdown_requested || (core.abort_suspended_queue && core.queued_input_suspended)
    }

    fn headless_aborted_and_idle(&self) -> bool {
        let core = self.core.lock().unwrap();
        !core.busy && Self::headless_abort_terminal(&core)
    }

    async fn wait_until_idle_or_aborted(&self) {
        loop {
            let idle = self.idle_notify.notified();
            tokio::pin!(idle);
            idle.as_mut().enable();
            {
                let core = self.core.lock().unwrap();
                if self.is_idle(&core) || (!core.busy && Self::headless_abort_terminal(&core)) {
                    return;
                }
            }
            idle.await;
        }
    }

    async fn wait_until_quiescent_or_aborted(&self, payload: &Value) {
        let children = if payload.get("waitForRlmQuiescence").and_then(Value::as_bool) == Some(true)
        {
            self.agent_engine
                .as_ref()
                .and_then(|engine| engine.children.clone())
        } else {
            None
        };
        loop {
            self.wait_until_idle_or_aborted().await;
            let Some(children) = children.as_ref() else {
                // Without the quiescence arm an abort that owns the session
                // is terminal: the parked queue will not run.
                return;
            };
            let settled = children.settle_notified();
            tokio::pin!(settled);
            settled.as_mut().enable();
            let idle = self.idle_notify.notified();
            tokio::pin!(idle);
            idle.as_mut().enable();
            // The quiescence arm defers the abort shortcut until every
            // tracked child settled: A2A cancellation aborts first and then
            // waits here, so the wait must not finish while cancelled
            // children are still settling.
            if self.headless_aborted_and_idle() && !children.any_running().await {
                return;
            }
            if !children.any_running().await {
                self.wait_until_idle_or_aborted().await;
                if self.headless_aborted_and_idle() && !children.any_running().await {
                    return;
                }
                if !children.any_running().await
                    && (!self.engine.refine_outcome_owed()
                        || self.core.lock().unwrap().shutdown_requested)
                {
                    return;
                }
                continue;
            }
            tokio::select! {
                () = settled => {}
                () = idle => {}
            }
        }
    }

    fn headless_background_hold_locked(&self, core: &SessionCore, detached: usize) -> bool {
        if Self::headless_abort_terminal(core) {
            return false;
        }
        let awaited = self.pending_awaited_bash_snapshots();
        let queued = if self.input_pauses.paused() {
            0
        } else {
            queued_completion_deliveries(core)
        };
        core.busy || detached > 0 || awaited > 0 || queued > 0
    }

    #[cfg(test)]
    fn headless_background_hold(&self) -> bool {
        let detached = self.pending_detached_completions();
        let core = self.core.lock().unwrap();
        self.headless_background_hold_locked(&core, detached)
    }

    fn pending_awaited_bash_snapshots(&self) -> usize {
        self.agent_engine
            .as_ref()
            .map_or(0, |engine| engine.pending_awaited_bash_snapshots())
    }

    pub(crate) async fn handle_wait_for_headless_completion(
        &self,
        payload: &Value,
    ) -> DaemonResponse {
        if let Err(response) = self.require_created("wait_for_headless_completion") {
            return response;
        }
        // The quiescence arm owns the abort exit inside
        // `wait_until_quiescent_or_aborted`: the barrier must not answer on
        // the abort alone while cancelled children are still settling. Past
        // that wait, an abort-owned suspension ends the hold.
        self.hold_for_background_completions(
            || self.wait_until_quiescent_or_aborted(payload),
            |core, detached| self.headless_background_hold_locked(core, detached),
        )
        .await;
        // The idle wait finished, so no turn holds the accounting state;
        // the snapshot read cannot interleave with a running turn.
        let status = self
            .engine
            .autonomous_status()
            .await
            .unwrap_or_else(pa_core::autonomous::disabled_autonomous_status);
        // The bash quiescence count and any terminal turn error ride the
        // status data as additive keys (the ACP settlement reads them; a
        // degraded status still answers).
        let (last_turn_error, last_user_refine_error) = {
            let core = self.core.lock().unwrap();
            (
                core.last_turn_error.clone(),
                core.last_user_refine_error.clone(),
            )
        };
        let mut data = serde_json::to_value(&status).unwrap_or(Value::Null);
        if let Some(object) = data.as_object_mut() {
            object.insert(
                "outstandingBackgroundJobs".to_string(),
                json!(self.outstanding_background_jobs()),
            );
            if let Some(error) = last_turn_error {
                object.insert("lastTurnError".to_string(), json!(error));
            }
            if let Some(error) = last_user_refine_error {
                object.insert("lastUserRefineError".to_string(), json!(error));
            }
        }
        response_success(None, "wait_for_headless_completion", Some(data))
    }
}
/// Agents-view visibility is message-based: a resident subagent is visible
/// before its first message; a message-less top-level session is a draft the
/// view hides. A busy turn is live, so a mid-turn roster delta must never
/// classify the running session as a draft.
pub(super) fn active_lifecycle(runtime_kind: &str, messageless: bool, busy: bool) -> &'static str {
    if runtime_kind == "subagent" || !messageless || busy {
        "live"
    } else {
        "draft"
    }
}

/// The completion notices still queued for delivery: `[bash-done]` rows,
/// pending cell deliveries (a full `[cell-done]` row or the coalesced inbox
/// arrival that covers one), and the coalesced inbox arrival rows that
/// cover a bash completion — a coalesced row covering both a cell and a
/// bash completion is one pending delivery, so it counts once.
fn queued_completion_deliveries(core: &SessionCore) -> usize {
    queued_completion_delivery_rows(core)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worker::WorkerConfig;

    /// The session events streamed since `mark` (wire order).
    fn session_events_since(
        subscription: &mut tokio::sync::broadcast::Receiver<
            std::sync::Arc<crate::worker::OutboundFrame>,
        >,
    ) -> Vec<Value> {
        let mut events = Vec::new();
        while let Ok(frame) = subscription.try_recv() {
            if frame.outbound_type == "session_event" {
                if let Ok(outbound) = serde_json::from_slice::<Value>(&frame.payload) {
                    events.push(outbound["event"].clone());
                }
            }
        }
        events
    }

    /// T-0388: a fire-and-forget background `bash(...)` job outlives the
    /// turn that started it. When the job settles, the engine must fire
    /// its roster push hook so the supervisor roster refreshes the
    /// session's summary — dropping the "working" status the in-flight
    /// job justified — even when no wake turn follows the completion.
    #[allow(clippy::await_holding_lock)] // the faux registry is process-global: the guard must span the async flow
    #[tokio::test]
    async fn background_bash_settling_fires_the_roster_push_hook() {
        let _faux = crate::agent_engine::tests::FAUX_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let dir =
            std::env::temp_dir().join(format!("pa-worker-roster-hook-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("agent")).unwrap();
        let config = WorkerConfig {
            socket_path: dir.join("worker.sock"),
            supervisor_socket_path: std::path::PathBuf::new(),
            token: "token".to_string(),
            worker_instance_id: String::new(),
            active_session_id: "roster-hook-session".to_string(),
            agent_dir: dir.join("agent"),
            recovery_journal_path: dir.join("recovery.jsonl"),
            telemetry_disabled: None,
            script: Some(json!({
                "engine": "faux",
                "responses": [
                    { "content": [
                        { "type": "toolCall", "name": "python_repl", "id": "toolu_hook01",
                          "arguments": { "code":
                            "from rlm import bash\nh = bash('sleep 2; echo HOOK_JOB_DONE')\nprint('JOB_STARTED', h.pid)" } },
                    ] },
                    { "text": "job parked, ending the turn" },
                ],
            })),
        };
        let worker = std::sync::Arc::new(Worker::new(config, None));
        let created = worker
            .dispatch(
                "create",
                &json!({ "noSession": true, "cwd": "/tmp", "name": "roster-hook" }),
            )
            .await;
        assert!(created.success, "create failed: {created:?}");
        let mut subscription = worker.events.subscribe();
        let fired = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = std::sync::Arc::clone(&fired);
        worker
            .agent_engine
            .as_ref()
            .expect("the worker owns a concrete engine")
            .set_roster_push_hook(std::sync::Arc::new(move || {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }));
        let start = worker
            .dispatch(
                "prompt_and_wait",
                &json!({
                    "activeSessionId": "roster-hook-session",
                    "message": "run the job",
                }),
            )
            .await;
        assert!(start.success, "the parking turn failed: {start:?}");
        // A gate run without the kernel environment fails the cell instead
        // of parking a job: fail with the diagnosis instead of a silent
        // hook mismatch.
        let events = session_events_since(&mut subscription);
        if let Some(failure) = events.iter().find(|event| {
            event.get("type").and_then(Value::as_str) == Some("message_end")
                && event["message"]["role"] == "toolResult"
                && event["message"]["isError"] == json!(true)
        }) {
            panic!(
                "the cell failed — this test needs the kernel environment \
                 (a bootstrapped kernel venv, or uv on PATH to build it): {failure:?}"
            );
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while fired.load(std::sync::atomic::Ordering::SeqCst) == 0
            && std::time::Instant::now() < deadline
        {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert!(
            fired.load(std::sync::atomic::Ordering::SeqCst) > 0,
            "the background bash settle never fired the roster push hook"
        );
    }

    /// T-0342: the headless barrier holds for an auto-backgrounded Python
    /// cell — `wait_for_headless_completion` answers only after the
    /// detached cell settled AND the continuation turn its terminal notice
    /// woke ran (the `-p` print parity, `has_background_cells`), never
    /// `end_turn`-early while the cell still runs.
    #[allow(clippy::await_holding_lock)] // the faux registry is process-global: the guard must span the async flow
    #[tokio::test]
    async fn wait_for_headless_completion_holds_for_an_auto_backgrounded_cell() {
        let _faux = crate::agent_engine::tests::FAUX_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let dir =
            std::env::temp_dir().join(format!("pa-worker-cell-hold-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("agent")).unwrap();
        // A short cell wait budget so the sleeping cell auto-backgrounds
        // instead of holding the turn.
        std::fs::write(
            dir.join("agent").join("settings.json"),
            json!({ "pythonCellTimeoutMs": 300 }).to_string(),
        )
        .unwrap();
        let config = WorkerConfig {
            socket_path: dir.join("worker.sock"),
            supervisor_socket_path: std::path::PathBuf::new(),
            token: "token".to_string(),
            worker_instance_id: String::new(),
            active_session_id: "cell-hold-session".to_string(),
            agent_dir: dir.join("agent"),
            recovery_journal_path: dir.join("recovery.jsonl"),
            telemetry_disabled: None,
            script: Some(json!({
                "engine": "faux",
                "responses": [
                    { "content": [
                        { "type": "toolCall", "name": "python_repl", "id": "toolu_cell01",
                          "arguments": { "code":
                            "import time\ntime.sleep(3)\nprint('CELL_DONE')" } },
                    ] },
                    { "text": "cell parked, ending the turn" },
                    { "text": "notice seen" },
                ],
            })),
        };
        let worker = std::sync::Arc::new(Worker::new(config, None));
        let created = worker
            .dispatch(
                "create",
                &json!({ "noSession": true, "cwd": "/tmp", "name": "cell-hold" }),
            )
            .await;
        assert!(created.success, "create failed: {created:?}");
        let mut subscription = worker.events.subscribe();
        let start = worker
            .dispatch(
                "prompt_and_wait",
                &json!({
                    "activeSessionId": "cell-hold-session",
                    "message": "start the cell",
                }),
            )
            .await;
        assert!(start.success, "the cell turn failed: {start:?}");
        // A gate run without the kernel environment fails the cell instead
        // of detaching it: fail with the diagnosis instead of a misleading
        // hold mismatch.
        let events = session_events_since(&mut subscription);
        if let Some(failure) = events.iter().find(|event| {
            event.get("type").and_then(Value::as_str) == Some("message_end")
                && event["message"]["role"] == "toolResult"
                && event["message"]["isError"] == json!(true)
        }) {
            panic!(
                "the cell failed — this test needs the kernel environment \
                 (a bootstrapped kernel venv, or uv on PATH to build it): {failure:?}"
            );
        }
        // The barrier: it must hold for the detached cell (3s sleep,
        // detached at 300ms) and answer only after the cell's terminal
        // notice drove its continuation turn.
        let started = std::time::Instant::now();
        let waited = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            worker.dispatch(
                "wait_for_headless_completion",
                &json!({ "activeSessionId": "cell-hold-session" }),
            ),
        )
        .await
        .expect("the headless barrier never settled (the cell hold wedged)");
        assert!(waited.success, "the barrier failed: {waited:?}");
        assert!(
            started.elapsed() >= std::time::Duration::from_secs(1),
            "the barrier answered before the detached cell settled ({:?})",
            started.elapsed()
        );
        assert_eq!(
            waited.data.as_ref().unwrap()["outstandingBackgroundJobs"],
            0,
            "the barrier answered with cell work still outstanding: {waited:?}"
        );
        // The cell's completion notice drove its continuation turn inside
        // the barrier: the "notice seen" answer landed before the response.
        let events = session_events_since(&mut subscription);
        assert!(
            events.iter().any(|event| {
                event.get("type").and_then(Value::as_str) == Some("message_end")
                    && event["message"]["role"] == "assistant"
                    && event["message"]["content"]
                        .to_string()
                        .contains("notice seen")
            }),
            "the cell completion's continuation turn never drained inside the barrier: {events:?}"
        );
    }

    /// T-0342 (Macroscope): the abort shortcut is terminal only while the
    /// abort's queue suspension still holds. A resume clears the
    /// suspension but not the stale `abort_requested` flag (only the next
    /// turn's admission resets it), so the barrier must keep holding for
    /// the runnable queued work instead of answering on the stale flag.
    #[tokio::test]
    async fn wait_for_headless_completion_holds_for_a_queue_resumed_after_an_abort() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("agent")).unwrap();
        let config = WorkerConfig {
            socket_path: dir.path().join("worker.sock"),
            supervisor_socket_path: std::path::PathBuf::new(),
            token: "token".to_string(),
            worker_instance_id: String::new(),
            active_session_id: "resume-hold-session".to_string(),
            agent_dir: dir.path().join("agent"),
            recovery_journal_path: dir.path().join("recovery.jsonl"),
            telemetry_disabled: None,
            script: None,
        };
        let worker = std::sync::Arc::new(Worker::new(config, None));
        let created = worker
            .dispatch(
                "create",
                &json!({ "noSession": true, "cwd": "/tmp", "name": "resume-hold" }),
            )
            .await;
        assert!(created.success, "create failed: {created:?}");
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        // A queue-visible row parks behind the abort's suspension.
        {
            let mut core = worker.core.lock().unwrap();
            core.steering.push_back(crate::worker::queue::QueuedItem {
                message: "queued work".to_string(),
                priority: crate::worker::QueuePriority::Human,
                preview: None,
                custom_message: None,
                agent_message: None,
                queue_key: None,
                admission_id: None,
                images: Vec::new(),
                done: None,
                queue_visible: true,
                policy: crate::worker::queue::TurnPolicy::Queued,
                forced_batch: false,
            });
        }
        let aborted = worker
            .dispatch(
                "abort",
                &json!({ "activeSessionId": "resume-hold-session" }),
            )
            .await;
        assert!(aborted.success, "abort failed: {aborted:?}");
        // The resume site's core effect: the suspension clears while the
        // abort flag stays stale until the next turn's admission.
        worker.core.lock().unwrap().queued_input_suspended = false;

        let waiting_worker = std::sync::Arc::clone(&worker);
        let waiting = tokio::spawn(async move {
            waiting_worker
                .dispatch(
                    "wait_for_headless_completion",
                    &json!({ "activeSessionId": "resume-hold-session" }),
                )
                .await
        });
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        assert!(
            !waiting.is_finished(),
            "the barrier must hold for the resumed queue despite the stale abort flag"
        );

        // The resumed work drains: the barrier answers once the queue empties.
        {
            let mut core = worker.core.lock().unwrap();
            core.steering.clear();
            core.follow_up.clear();
        }
        worker.idle_notify.notify_waiters();
        let response = tokio::time::timeout(std::time::Duration::from_secs(2), waiting)
            .await
            .expect("the barrier must answer once the resumed queue drains")
            .expect("waiter join");
        assert!(response.success, "barrier failed: {response:?}");
    }

    /// T-0342 (Cursor): with `waitForRlmQuiescence` the abort shortcut
    /// defers to the children — A2A cancellation aborts first and then
    /// waits here, so the barrier must hold while a cancelled child is
    /// still settling and answer once the last child settles.
    #[tokio::test]
    async fn wait_for_headless_completion_with_quiescence_waits_out_children_under_abort() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("agent")).unwrap();
        let config = WorkerConfig {
            socket_path: dir.path().join("worker.sock"),
            supervisor_socket_path: std::path::PathBuf::new(),
            token: "token".to_string(),
            worker_instance_id: String::new(),
            active_session_id: "abort-child-session".to_string(),
            agent_dir: dir.path().join("agent"),
            recovery_journal_path: dir.path().join("recovery.jsonl"),
            telemetry_disabled: None,
            script: None,
        };
        let worker = std::sync::Arc::new(Worker::new(config, None));
        let created = worker
            .dispatch(
                "create",
                &json!({ "noSession": true, "cwd": "/tmp", "name": "abort-child" }),
            )
            .await;
        assert!(created.success, "create failed: {created:?}");
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        // One tracked child run, still unsettled (a cancelled child that
        // has not settled yet).
        let children = worker
            .agent_engine
            .as_ref()
            .and_then(|engine| engine.children.clone())
            .expect("the engine owns a child registry");
        children
            .push_test_child(crate::rlm_children::RlmChildIdentity {
                rlm_child_id: "child-1".to_string(),
                active_session_id: "child-1-session".to_string(),
                session_id: None,
                session_name: "child-1".to_string(),
            })
            .await;
        assert!(
            children.any_running().await,
            "the test child must read as running"
        );

        // The A2A cancel's abort: the queue parks and the flag is set.
        let aborted = worker
            .dispatch(
                "abort",
                &json!({ "activeSessionId": "abort-child-session" }),
            )
            .await;
        assert!(aborted.success, "abort failed: {aborted:?}");

        let waiting_worker = std::sync::Arc::clone(&worker);
        let waiting = tokio::spawn(async move {
            waiting_worker
                .dispatch(
                    "wait_for_headless_completion",
                    &json!({
                        "activeSessionId": "abort-child-session",
                        "waitForRlmQuiescence": true,
                    }),
                )
                .await
        });
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        assert!(
            !waiting.is_finished(),
            "the barrier must hold for the unsettled child despite the abort"
        );

        // The cancelled child settles: the barrier answers after it.
        children.settle_test_child("child-1-session").await;
        let response = tokio::time::timeout(std::time::Duration::from_secs(2), waiting)
            .await
            .expect("the barrier must answer once the cancelled child settles")
            .expect("waiter join");
        assert!(response.success, "barrier failed: {response:?}");
    }

    #[tokio::test]
    async fn wait_for_headless_completion_exits_when_abort_suspends_queued_cell_notice() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("agent")).unwrap();
        let config = WorkerConfig {
            socket_path: dir.path().join("worker.sock"),
            supervisor_socket_path: std::path::PathBuf::new(),
            token: "token".to_string(),
            worker_instance_id: String::new(),
            active_session_id: "abort-notice-session".to_string(),
            agent_dir: dir.path().join("agent"),
            recovery_journal_path: dir.path().join("recovery.jsonl"),
            telemetry_disabled: None,
            script: None,
        };
        let worker = std::sync::Arc::new(Worker::new(config, None));
        let created = worker
            .dispatch(
                "create",
                &json!({ "noSession": true, "cwd": "/tmp", "name": "abort-notice" }),
            )
            .await;
        assert!(created.success, "create failed: {created:?}");

        // Park a visible cell completion notice on `core.steering` and abort:
        // `abort_requested` and `queued_input_suspended` are set while the queue
        // stays non-empty and no input pause is held.
        {
            let mut core = worker.core.lock().unwrap();
            core.steering.push_back(crate::worker::queue::QueuedItem {
                message: "<cell-done>".to_string(),
                priority: crate::worker::QueuePriority::Background,
                preview: None,
                custom_message: Some(json!({
                    "role": "custom",
                    "customType": pa_core::session_engine::messages::ASYNC_BACKGROUND_CELL_COMPLETION_CUSTOM_TYPE,
                    "content": "<cell-done>",
                    "display": true,
                })),
                agent_message: None,
                queue_key: None,
                admission_id: None,
                images: Vec::new(),
                done: None,
                queue_visible: true,
                policy: crate::worker::queue::TurnPolicy::Queued,
                forced_batch: false,
            });
        }
        let aborted = worker
            .dispatch(
                "abort",
                &json!({ "activeSessionId": "abort-notice-session" }),
            )
            .await;
        assert!(aborted.success, "abort failed: {aborted:?}");

        let response = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            worker.dispatch(
                "wait_for_headless_completion",
                &json!({ "activeSessionId": "abort-notice-session" }),
            ),
        )
        .await
        .expect("barrier must not deadlock on queued cell notice after abort");
        assert!(response.success, "barrier failed: {response:?}");
    }

    /// A bare worker config for the headless-hold predicate tests: no
    /// engine script, so nothing runs turns and the pushed rows stay
    /// queued (the runner only wakes on `work_notify`, which these tests
    /// never fire).
    fn hold_predicate_worker(name: &str) -> std::sync::Arc<Worker> {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("agent")).unwrap();
        let config = WorkerConfig {
            socket_path: dir.path().join("worker.sock"),
            supervisor_socket_path: std::path::PathBuf::new(),
            token: "token".to_string(),
            worker_instance_id: String::new(),
            active_session_id: format!("{name}-session"),
            agent_dir: dir.path().join("agent"),
            recovery_journal_path: dir.path().join("recovery.jsonl"),
            telemetry_disabled: None,
            script: None,
        };
        std::sync::Arc::new(Worker::new(config, None))
    }

    fn queued_row(custom_message: serde_json::Value) -> crate::worker::queue::QueuedItem {
        crate::worker::queue::QueuedItem {
            message: "row".to_string(),
            priority: crate::worker::QueuePriority::Background,
            preview: None,
            custom_message: Some(custom_message),
            agent_message: None,
            queue_key: None,
            admission_id: None,
            images: Vec::new(),
            done: None,
            queue_visible: true,
            policy: crate::worker::queue::TurnPolicy::Queued,
            forced_batch: false,
        }
    }

    /// The headless hold counts a bash completion routed through the
    /// default inbox: the awaited command's `active: false` already
    /// cleared the awaited count, so the coalesced arrival row carrying
    /// its `coversBashDone` bit is the only pending-work signal left —
    /// the barrier must hold until the row delivers, not answer while
    /// the result is still queued.
    #[tokio::test]
    async fn the_headless_hold_counts_an_inbox_routed_bash_completion() {
        let worker = hold_predicate_worker("inbox-bash-hold");
        let covering = queued_row(pa_core::session_engine::inbox::create_inbox_notice_row(
            "[inbox 12:00 UTC] 1 new message (bash-done)",
            pa_types::inbox_notice::INBOX_NOTICE_CLASS_ARRIVAL,
            1,
            true,
            false,
            true,
            false,
            1_730_000_000_000,
        ));
        {
            let mut core = worker.core.lock().unwrap();
            core.steering.push_back(covering);
        }
        assert!(
            worker.headless_background_hold(),
            "the inbox-routed bash completion must hold the barrier"
        );
        // The same row without the bit (an agent-message-only batch)
        // holds nothing on its own.
        let uncovered = queued_row(pa_core::session_engine::inbox::create_inbox_notice_row(
            "[inbox 12:00 UTC] 1 new message (agent-message)",
            pa_types::inbox_notice::INBOX_NOTICE_CLASS_ARRIVAL,
            1,
            true,
            false,
            false,
            false,
            1_730_000_000_000,
        ));
        {
            let mut core = worker.core.lock().unwrap();
            core.steering.clear();
            core.steering.push_back(uncovered);
        }
        assert!(
            !worker.headless_background_hold(),
            "an arrival row without a bash completion must not hold the barrier"
        );
        let mut core = worker.core.lock().unwrap();
        core.steering.clear();
    }

    /// A coalesced inbox arrival that covers both a cell and a bash
    /// completion is one pending delivery row: the outstanding-background
    /// counts must not double it (the headless hold and the status keys
    /// read the union of rows, one count per row).
    #[tokio::test]
    async fn a_coalesced_row_covering_cell_and_bash_counts_once() {
        let worker = hold_predicate_worker("coalesced-once");
        let covering = queued_row(pa_core::session_engine::inbox::create_inbox_notice_row(
            "[inbox 12:00 UTC] 2 new messages (cell-done, bash-done)",
            pa_types::inbox_notice::INBOX_NOTICE_CLASS_ARRIVAL,
            2,
            true,
            true,
            true,
            false,
            1_730_000_000_000,
        ));
        {
            let mut core = worker.core.lock().unwrap();
            core.steering.push_back(covering);
        }
        let core = worker.core.lock().unwrap();
        assert_eq!(
            queued_completion_deliveries(&core),
            1,
            "one coalesced row covering both a cell and a bash completion is one delivery"
        );
        assert_eq!(worker.outstanding_background_jobs_locked(&core), 1);
        drop(core);
        let mut core = worker.core.lock().unwrap();
        core.steering.clear();
    }

    /// While an input-pause lease holds the queue, the turn runner parks
    /// and a queued completion row can never drain: the headless hold
    /// must not count it, so the barrier answers the paused session's
    /// status instead of spinning on the row.
    #[tokio::test]
    async fn the_headless_hold_ignores_undrainable_rows_while_an_input_pause_is_held() {
        let worker = hold_predicate_worker("pause-bash-hold");
        let notice = queued_row(json!({
            "role": "custom",
            "customType": pa_core::session_engine::messages::ASYNC_BASH_COMPLETION_CUSTOM_TYPE,
            "content": "[bash-done pid:4321 exit:0]",
            "display": true,
        }));
        {
            let mut core = worker.core.lock().unwrap();
            core.steering.push_back(notice);
        }
        assert!(
            worker.headless_background_hold(),
            "the queued bash completion must hold the barrier"
        );
        let pause = worker.hold_queued_work_pause("headless-hold-test");
        assert!(
            !worker.headless_background_hold(),
            "a paused queue's undrainable row must not hold the barrier"
        );
        drop(pause);
        assert!(
            worker.headless_background_hold(),
            "releasing the pause restores the hold"
        );
        let mut core = worker.core.lock().unwrap();
        core.steering.clear();
    }

    #[tokio::test]
    async fn compaction_after_resumed_abort_does_not_trigger_headless_abort_terminal() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("agent")).unwrap();
        let config = WorkerConfig {
            socket_path: dir.path().join("worker.sock"),
            supervisor_socket_path: std::path::PathBuf::new(),
            token: "token".to_string(),
            worker_instance_id: String::new(),
            active_session_id: "compact-after-abort-session".to_string(),
            agent_dir: dir.path().join("agent"),
            recovery_journal_path: dir.path().join("recovery.jsonl"),
            telemetry_disabled: None,
            script: None,
        };
        let worker = std::sync::Arc::new(Worker::new(config, None));
        let created = worker
            .dispatch(
                "create",
                &json!({ "noSession": true, "cwd": "/tmp", "name": "compact-after-abort" }),
            )
            .await;
        assert!(created.success, "create failed: {created:?}");

        let aborted = worker
            .dispatch(
                "abort",
                &json!({ "activeSessionId": "compact-after-abort-session" }),
            )
            .await;
        assert!(aborted.success, "abort failed: {aborted:?}");
        {
            let core = worker.core.lock().unwrap();
            assert!(Worker::headless_abort_terminal(&core));
        }

        worker.resume_queued_input();
        {
            let core = worker.core.lock().unwrap();
            assert!(!core.abort_requested);
            assert!(!core.abort_suspended_queue);
            assert!(!core.queued_input_suspended);
            assert!(!Worker::headless_abort_terminal(&core));
        }

        {
            let mut core = worker.core.lock().unwrap();
            core.queued_input_suspended = true;
            core.abort_requested = true;
            assert!(
                !Worker::headless_abort_terminal(&core),
                "compaction pause after resumed abort must not look like terminal abort"
            );
            core.steering.push_back(crate::worker::queue::QueuedItem {
                message: "queued work".to_string(),
                priority: crate::worker::QueuePriority::Human,
                preview: None,
                custom_message: None,
                agent_message: None,
                queue_key: None,
                admission_id: None,
                images: Vec::new(),
                done: None,
                queue_visible: true,
                policy: crate::worker::queue::TurnPolicy::Queued,
                forced_batch: false,
            });
        }

        let waiting_worker = std::sync::Arc::clone(&worker);
        let waiting = tokio::spawn(async move {
            waiting_worker
                .dispatch(
                    "wait_for_headless_completion",
                    &json!({ "activeSessionId": "compact-after-abort-session" }),
                )
                .await
        });
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        assert!(
            !waiting.is_finished(),
            "headless barrier must hold during compaction pause after resumed abort"
        );

        {
            let mut core = worker.core.lock().unwrap();
            core.queued_input_suspended = false;
            core.abort_requested = false;
            core.steering.clear();
        }
        worker.idle_notify.notify_waiters();
        let response = tokio::time::timeout(std::time::Duration::from_secs(2), waiting)
            .await
            .expect("barrier must answer once compaction pause and queued work clear")
            .expect("waiter join");
        assert!(response.success, "barrier failed: {response:?}");
    }
    /// T-0338: a whole-session replacement rebinds the RLM identity with
    /// the delegation effort the create flag configured — `None` on the
    /// rebind would reset an explicit `--subagent-effort` to the settings
    /// default (or drop the prompt layer entirely).
    #[tokio::test]
    async fn a_replaced_session_keeps_the_configured_subagent_effort() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("agent")).unwrap();
        let config = WorkerConfig {
            socket_path: dir.path().join("worker.sock"),
            supervisor_socket_path: std::path::PathBuf::new(),
            token: "token".to_string(),
            worker_instance_id: String::new(),
            active_session_id: "effort-replace-session".to_string(),
            agent_dir: dir.path().join("agent"),
            recovery_journal_path: dir.path().join("recovery.jsonl"),
            telemetry_disabled: None,
            script: None,
        };
        let worker = std::sync::Arc::new(Worker::new(config, None));
        let created = worker
            .dispatch(
                "create",
                &json!({
                    "noSession": true,
                    "cwd": "/tmp",
                    "name": "effort-replace",
                    "subagentEffort": "off",
                }),
            )
            .await;
        assert!(created.success, "create failed: {created:?}");
        let engine = worker.agent_engine.as_ref().expect("the engine");
        assert_eq!(
            engine.subagent_effort(),
            Some(pa_types::ai::SubagentEffort::Off),
            "the create flag must configure the effort"
        );

        // The replacement rebind (the `/new`-class swap): the create flag
        // must survive it.
        worker.refresh_replaced_session_state().await;
        assert_eq!(
            engine.subagent_effort(),
            Some(pa_types::ai::SubagentEffort::Off),
            "the replacement rebind dropped the configured subagent effort"
        );
    }

    /// T-0338: a refinement session stays effort-less across a whole-session
    /// replacement — the rebind carries the refinement-child lane, so the
    /// settings default (`defaultSubagentEffort`) cannot re-apply the
    /// fan-out layer to a session that still refuses every spawn.
    #[tokio::test]
    async fn a_replaced_refinement_session_stays_without_the_effort_layer() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("agent")).unwrap();
        // The settings default the ordinary fallback would apply.
        std::fs::write(
            dir.path().join("agent").join("settings.json"),
            serde_json::json!({ "defaultSubagentEffort": "high" }).to_string(),
        )
        .unwrap();
        let config = WorkerConfig {
            socket_path: dir.path().join("worker.sock"),
            supervisor_socket_path: std::path::PathBuf::new(),
            token: "token".to_string(),
            worker_instance_id: String::new(),
            active_session_id: "refine-replace-session".to_string(),
            agent_dir: dir.path().join("agent"),
            recovery_journal_path: dir.path().join("recovery.jsonl"),
            telemetry_disabled: None,
            script: None,
        };
        let worker = std::sync::Arc::new(Worker::new(config, None));
        let created = worker
            .dispatch(
                "create",
                &json!({
                    "noSession": true,
                    "cwd": "/tmp",
                    "name": "refine-replace",
                    "runtimeMetadata": { "kind": "refine" },
                }),
            )
            .await;
        assert!(created.success, "create failed: {created:?}");
        let engine = worker.agent_engine.as_ref().expect("the engine");
        assert_eq!(
            engine.subagent_effort(),
            None,
            "the refinement child resolves no effort layer despite the settings default"
        );

        // The replacement rebind (the `/new`-class swap): the refinement
        // lane must survive it.
        worker.refresh_replaced_session_state().await;
        assert_eq!(
            engine.subagent_effort(),
            None,
            "the replacement rebind re-applied the settings default to a refinement session"
        );
        assert!(
            engine.refine_child(),
            "the replacement rebind dropped the refinement-child lane"
        );
    }

    #[tokio::test]
    async fn wait_until_quiescent_preserves_settle_wakeup_fired_during_any_running() {
        use std::future::Future;
        use std::pin::Pin;
        use std::task::{Context, Poll, Waker};

        let dir = tempfile::TempDir::new().unwrap();
        let supervisor_socket = dir.path().join("supervisor.sock");
        let config = WorkerConfig {
            socket_path: dir.path().join("w.sock"),
            supervisor_socket_path: supervisor_socket,
            token: "t".to_string(),
            worker_instance_id: String::new(),
            active_session_id: "settled-wakeup".to_string(),
            agent_dir: dir.path().join("agent"),
            recovery_journal_path: dir.path().join("recovery.jsonl"),
            telemetry_disabled: Some(true),
            script: None,
        };
        let worker = Worker::new(config, None);
        let children = worker
            .agent_engine
            .as_ref()
            .and_then(|engine| engine.children.clone())
            .expect("worker owns child registry");

        // Hold the children mutex with one running child so the first poll
        // executes `settled.as_mut().enable()` and then suspends inside
        // `children.any_running().await` BEFORE `settled.await` is ever polled.
        let guard = children.test_lock_and_seed_running_child();
        let payload = json!({ "waitForRlmQuiescence": true });
        let mut wait = Box::pin(worker.wait_until_quiescent(&payload));
        let mut cx = Context::from_waker(Waker::noop());
        assert_eq!(
            Pin::new(&mut wait).poll(&mut cx),
            Poll::Pending,
            "first poll suspends at children.any_running().await before settled.await is polled"
        );

        // Fire settle_notify while suspended at any_running().await and mark
        // the session busy so the next loop iteration parks on idle_notify
        // instead of returning early. Without `settled.as_mut().enable()`,
        // this notify_waiters() is lost and `wait` remains stuck on settled.await.
        children.test_notify_settled();
        worker.core.lock().unwrap().busy = true;
        drop(guard);

        assert_eq!(
            Pin::new(&mut wait).poll(&mut cx),
            Poll::Pending,
            "second poll consumes the enabled settle wakeup and parks on idle_notify"
        );

        // Clear the child and wake ONLY idle_notify (never settle_notify again):
        // succeeds only if the prior settle wakeup was preserved by enable().
        children.test_clear_children();
        worker.core.lock().unwrap().busy = false;
        worker.idle_notify.notify_waiters();

        assert_eq!(
            Pin::new(&mut wait).poll(&mut cx),
            Poll::Ready(()),
            "enabled settle waiter must preserve notify_waiters() fired before settled.await"
        );
    }
}
