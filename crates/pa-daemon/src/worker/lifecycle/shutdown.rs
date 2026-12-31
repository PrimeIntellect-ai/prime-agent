use super::super::{
    json, queue_lanes, response_success, session_snapshot, DaemonResponse, QueueCheckpoint,
    QueuePriority, QueuedItem, SessionFile, TurnPolicy, Value, Worker,
    SIDE_QUESTION_SETTLE_TIMEOUT,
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
            let pending_notices = children.reseed_from_ledger().await;
            for (child_dir, child_id, notice) in pending_notices {
                if self.admit_internal_child_status_notice(notice, true) {
                    let _ = tokio::task::spawn_blocking(move || {
                        let _ = crate::rlm_ledger::clear_rlm_subagent_pending_parent_notice(
                            &child_dir, &child_id,
                        );
                    })
                    .await;
                }
            }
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
}
