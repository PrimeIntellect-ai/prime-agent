use super::{
    json, queue_lanes, queued_bash_completion_notices, queued_cell_completion_deliveries,
    response_failure, response_success, session_snapshot, AgentSessionEngine, DaemonResponse,
    QueueCheckpoint, QueuePriority, QueuedItem, SessionCore, SessionFile, TurnPolicy, Value,
    Worker, SIDE_QUESTION_SETTLE_TIMEOUT,
};

/// How long the shutdown waits for the connections' fan-outs to flush.
const SHUTDOWN_FLUSH_BUDGET: std::time::Duration = std::time::Duration::from_secs(2);

impl Worker {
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

    pub(crate) async fn handle_shutdown(&self, payload: &Value) -> DaemonResponse {
        let daemon_wide = payload.get("daemonShutdown").and_then(Value::as_bool) == Some(true);
        if let Some(agent_engine) = &self.agent_engine {
            agent_engine.mark_session_closed();
        }
        self.side_questions
            .abort_all_and_settle(SIDE_QUESTION_SETTLE_TIMEOUT)
            .await;
        let interrupted_turn = {
            let mut core = self.core.lock().unwrap();
            let interrupted_turn = core.busy && !core.abort_requested && !core.turn_completed;
            core.shutdown_requested = true;
            core.abort_requested = true;
            interrupted_turn
        };
        self.user_bash.abort_and_settle().await;
        self.engine.abort_in_flight_turn();
        self.work_notify.notify_one();
        self.compaction.abort();
        self.tree_navigation.abort();
        self.await_session_work_settled().await;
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
        if let Err(error) = self
            .close_rlm_children(crate::rlm_children::ChildCloseReason::Shutdown)
            .await
        {
            eprintln!("pa-daemon: RLM child close at shutdown failed: {error:#}");
        }
        if let Some(agent_engine) = &self.agent_engine {
            agent_engine.dispose_kernel().await;
        }
        self.engine.end_telemetry().await;
        self.release_session_lease();
        let reporter = self.herdr.lock().unwrap().clone();
        reporter.release().await;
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

    pub(crate) async fn await_session_work_settled(&self) {
        loop {
            let notified = self.idle_notify.notified();
            {
                let core = self.core.lock().unwrap();
                if !core.busy && !core.compacting {
                    return;
                }
            }
            notified.await;
        }
    }

    pub(crate) async fn teardown_for_replacement(&self) -> anyhow::Result<()> {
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
        self.close_rlm_children(crate::rlm_children::ChildCloseReason::Replaced)
            .await
    }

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

    pub(crate) async fn reseed_rlm_children(&self) {
        if let Some(children) = self
            .agent_engine
            .as_ref()
            .and_then(|engine| engine.children.clone())
        {
            children.reseed_from_ledger().await;
        }
    }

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
            self.engine.abort_in_flight_turn();
            let _ = tokio::time::timeout(
                std::time::Duration::from_millis(50),
                self.idle_notify.notified(),
            )
            .await;
        }
    }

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

    pub(crate) async fn refresh_replaced_session_state(&self) {
        if let Some(agent_engine) = &self.agent_engine {
            agent_engine.clear_session_closed();
        }
        let (rlm_depth, summary, child_script) = {
            let (mut core, inputs) = self.summary_inputs();
            let rlm_depth = core
                .store
                .as_ref()
                .and_then(SessionFile::rlm_depth)
                .unwrap_or(0);
            core.rlm_depth = rlm_depth;
            let child_script = core.child_script.clone();
            (rlm_depth, self.summary_locked(&core, inputs), child_script)
        };
        match self
            .engine
            .configure_rlm_identity(crate::engine::RlmSessionIdentity {
                rlm_depth,
                rlm_max_depth: None,
                cwd: Some(summary.cwd.clone()),
                session_id: Some(summary.session_id.clone()),
                session_file: summary.session_file.clone(),
                thinking: None,
                child_script,
                semantic_spawn: None,
                factory_child: false,
                refine_child: false,
                factory_contract: None,
            }) {
            Ok(()) => self.reseed_rlm_children().await,
            Err(error) => eprintln!("pa-daemon: replacement identity rebind failed: {error:#}"),
        }
        if let Ok(summary_value) = serde_json::to_value(&summary) {
            self.engine.set_session_summary(summary_value);
        }
    }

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

    pub(crate) fn handle_resume_queue(&self) -> DaemonResponse {
        if let Err(response) = self.require_created("resume_queue") {
            return response;
        }
        let (queued_at_transition, was_suspended) = {
            let mut recovery = self.recovery.lock().unwrap();
            let mut core = self.core.lock().unwrap();
            let has_queued_work = !core.steering.is_empty() || !core.follow_up.is_empty();
            let checkpoint_idle_resume = core.queued_input_suspended && !core.busy;
            if let (true, Some(journal)) = (checkpoint_idle_resume, recovery.as_mut()) {
                let lanes = crate::worker::queue_lanes(&core);
                let store = core.store.as_ref();
                let session_file = store.map(|store| store.path.to_string_lossy().to_string());
                if let Err(error) = journal.record_queue_checkpoint(
                    &core.active_session_id,
                    store.map_or("", crate::session_store::SessionFile::session_id),
                    session_file.as_deref(),
                    has_queued_work,
                    "queue_resumed",
                    &lanes.steering,
                    &lanes.follow_up,
                    false,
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
            let was_suspended = core.queued_input_suspended;
            core.queued_input_suspended = false;
            (has_queued_work, was_suspended)
        };
        if was_suspended {
            let _ = crate::worker::summary::emit_action_update_fresh(&self.core, &self.events);
        }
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

    pub(crate) fn resume_queued_input(&self) {
        let cleared = {
            let mut core = self.core.lock().unwrap();
            let was = core.queued_input_suspended;
            if was {
                core.queued_input_suspended = false;
            }
            was
        };
        if cleared {
            let _ = crate::worker::summary::emit_action_update_fresh(&self.core, &self.events);
        }
        self.wake_queued_input();
    }

    pub(crate) fn wake_queued_input(&self) {
        self.work_notify.notify_one();
        if let Some(engine) = self.agent_engine.as_ref() {
            engine.retry_owed_goal_continuation();
        }
    }

    pub(crate) async fn handle_compaction(&self, payload: &Value) -> DaemonResponse {
        if let Err(response) = self.require_created("compact") {
            return response;
        }
        let custom_instructions = payload
            .get("customInstructions")
            .and_then(Value::as_str)
            .map(str::to_string);
        {
            let mut core = self.core.lock().unwrap();
            core.queued_input_suspended = true;
        }
        let _ = crate::worker::summary::emit_action_update_fresh(&self.core, &self.events);
        let outcome = self
            .compaction
            .run(custom_instructions, &self.idle_notify)
            .await;
        self.work_notify.notify_one();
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
                    let engine = std::sync::Arc::clone(&self.engine);
                    let mint_pending_handle = engine.goal_pending_handle();
                    let continuation = tokio::task::spawn_blocking(move || {
                        engine.mint_post_compaction_goal_continuation()
                    })
                    .await
                    .unwrap_or_else(|error| {
                        eprintln!(
                            "pa-daemon: post-compaction goal continuation mint failed: {error}"
                        );
                        AgentSessionEngine::release_goal_continuation_handle(
                            mint_pending_handle.as_ref(),
                        );
                        None
                    });
                    if let Some(continuation) = continuation {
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
                        self.checkpoint_queue(QueueCheckpoint::Admitted {
                            operation: "follow_up_queued",
                        });
                        AgentSessionEngine::release_goal_continuation_handle(
                            continuation.pending_handle.as_ref(),
                        );
                    }
                }
                self.resume_queued_input();
                goal_continue_scheduled = true;
            }
        }
        match outcome {
            crate::engine::CompactionOutcome::Compacted { run } => {
                let run = *run;
                let engine = std::sync::Arc::clone(&self.engine);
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
    /// same count the parent's busy check reads from `get_state`. An owed
    /// completion ends in a queued notice turn, whose end notifies idle, so
    /// the re-check needs no poll. `wait_for_headless_completion` keeps the
    /// plain barrier: ACP reports background work instead of waiting on it.
    async fn wait_until_child_idle(&self, payload: &Value) {
        let holds_background =
            payload.get("waitForRlmQuiescence").and_then(Value::as_bool) == Some(true);
        loop {
            // Register the permit before the count read: a completion that
            // lands between the read and the await still wakes this waiter.
            let idle = self.idle_notify.notified();
            tokio::pin!(idle);
            idle.as_mut().enable();
            self.wait_until_quiescent(payload).await;
            if !holds_background {
                return;
            }
            // The detached count first: a cell queues its notice before it
            // leaves the count. Then the queued rows and the idle state under
            // one core lock: a notice the turn runner picks after the
            // quiescent wait has left the queue but made the session busy.
            let detached = self.pending_detached_completions();
            {
                let core = self.core.lock().unwrap();
                if detached + queued_completion_deliveries(&core) == 0 && self.is_idle(&core) {
                    return;
                }
            }
            idle.await;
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

    /// Detached cells whose terminal notice is not yet admitted.
    pub(crate) fn pending_detached_completions(&self) -> usize {
        self.agent_engine
            .as_ref()
            .and_then(|engine| engine.live_handles())
            .and_then(|handles| handles.kernel_provisioner.upgrade())
            .map_or(0, |provisioner| provisioner.pending_detached_completions())
    }

    /// `wait_for_headless_completion` (TS daemon command): settle the
    /// headless run first (same idle wait as `wait_for_idle`), then answer
    /// the autonomous-run accounting snapshot (`DaemonAutonomousStatus`).
    pub(crate) async fn handle_wait_for_headless_completion(
        &self,
        payload: &Value,
    ) -> DaemonResponse {
        if let Err(response) = self.require_created("wait_for_headless_completion") {
            return response;
        }
        self.wait_until_quiescent(payload).await;
        let status = self
            .engine
            .autonomous_status()
            .await
            .unwrap_or_else(pa_core::autonomous::disabled_autonomous_status);
        let last_turn_error = self.core.lock().unwrap().last_turn_error.clone();
        let mut data = serde_json::to_value(&status).unwrap_or(Value::Null);
        if let Some(object) = data.as_object_mut() {
            object.insert(
                "outstandingBackgroundJobs".to_string(),
                json!(self.outstanding_background_jobs()),
            );
            if let Some(error) = last_turn_error {
                object.insert("lastTurnError".to_string(), json!(error));
            }
        }
        response_success(None, "wait_for_headless_completion", Some(data))
    }
}
pub(super) fn active_lifecycle(runtime_kind: &str, messageless: bool, busy: bool) -> &'static str {
    if runtime_kind == "subagent" || !messageless || busy {
        "live"
    } else {
        "draft"
    }
}

/// The completion notices still queued for delivery: `[bash-done]` rows and
/// pending cell deliveries (a full `[cell-done]` row or the coalesced inbox
/// arrival that covers one).
fn queued_completion_deliveries(core: &SessionCore) -> usize {
    queued_bash_completion_notices(core) + queued_cell_completion_deliveries(core)
}
