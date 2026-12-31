macro_rules! controls {
    () => {
        /// Withdraw the queued minted goal-context turns so a state change leaves nothing stale to run.
        fn purge_queued_goal_contexts(&self) {
            let purge = self
                .goal_queue_purge
                .lock()
                .expect("goal queue purge lock")
                .clone();
            if let Some(purge) = purge {
                purge();
            }
        }

        /// The whole-worker idle passivation gate: the settled gates plus an empty RLM
        /// child registry (rationale on the trait method). The kernel release does NOT
        /// carry the registry rule: releasing a kernel keeps the worker (and its registry)
        /// resident.
        fn can_passivate_worker(
            &self,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + '_>> {
            Box::pin(async move {
                if !self.settled_passivation_gates_pass().await {
                    return false;
                }
                match self.children.clone() {
                    Some(children) => children.child_identities().await.is_empty(),
                    None => true,
                }
            })
        }

        fn release_settled_child_kernel(
            &self,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
            Box::pin(async move {
                if !self.settled_passivation_gates_pass().await {
                    return;
                }
                // The release itself: best-effort; a retired runtime releases
                // nothing. The probe lock drops before the await (`Send`).
                let release = self
                    .live_handles()
                    .map(|live| Arc::clone(&live.kernel_release));
                if let Some(release) = release {
                    release().await;
                }
            })
        }

        fn goal_state_value(&self) -> Value {
            if let Some(goal) = self.current_goal_state() {
                return serde_json::to_value(&goal).unwrap_or(Value::Null);
            }
            // The driver is mid-mutation or the session is unbuilt: fall back to the published state,
            // then empty.
            self.built_handles()
                .and_then(|handles| {
                    handles
                        .published_goal
                        .lock()
                        .expect("published goal lock")
                        .clone()
                })
                .as_ref()
                .and_then(|goal| serde_json::to_value(goal).ok())
                .or_else(|| serde_json::to_value(pa_core::goals::empty_goal_state()).ok())
                .unwrap_or(Value::Null)
        }

        fn mint_post_compaction_goal_continuation(&self) -> Option<crate::engine::GoalContinuation> {
            // The mirrored locks are async, so the mint runs on the engine runtime.
            let live = self.live_handles()?;
            let handles = &live.goal;
            // The progress check's input, read before the driver lock. The
            // failed pair's DROP happens INSIDE the quiescence gate (an early
            // drop would remint).
            let last_turn = self.last_loop_assistant_message();
            let continuation = self.runtime.block_on(async {
                let mut driver = handles.driver.lock().await;
                // The quiescence arm: unsettled work defers the mint (owed, not
                // consumed). Live background work also arms the fallback wake
                // (once per deferral): its completion notice is the normal retry,
                // and work that never completes gets one marker turn after one
                // window.
                let background_work = self.background_work_count() > 0;
                if self.has_unsettled_rlm_work().await || background_work {
                    driver.mark_continuation_owed();
                    if background_work {
                        drop(driver);
                        self.arm_background_skip_wake().await;
                    }
                    return None;
                }
                // Now the failed pair can leave the loop (`last_turn` still
                // carries the corpse's verdict).
                if last_turn
                    .as_ref()
                    .is_some_and(|turn: &pa_agent::types::AssistantMessage| {
                        turn.stop_reason == pa_agent::types::StopReason::Error
                            || pa_core::session_engine::goal_driver::turn_produced_no_output(turn)
                    })
                {
                    drop(driver);
                    self.drop_failed_goal_continuation_pair().await;
                    driver = handles.driver.lock().await;
                }
                let mut session = handles.session.lock().await;
                // The OWED delivery, not a fresh mint: arming then taking keeps
                // one continuation per owed boundary (an inactive goal or a
                // failed persist ends the boundary without minting).
                driver.mark_continuation_owed();
                let message = match driver.take_owed_continuation(&mut session, last_turn.as_ref()) {
                    Ok(message) => message,
                    Err(error) => {
                        eprintln!("pa-daemon: goal continuation mint persist failed: {error:#}");
                        None
                    }
                };
                if message.is_none() {
                    // A refused mint still changed the state: publish it and arm the backoff wake.
                    let state = driver.state_with_creation_elapsed();
                    let wake_at = driver.backoff_wake_at();
                    drop(driver);
                    live.publish_goal(&state);
                    if let Some(wake_at) = wake_at {
                        self.schedule_goal_wake(GoalWakeKind::Backoff, wake_at)
                            .await;
                    }
                    return None;
                }
                let message = message?;
                // This mint's own guard handle: the admission sink releases
                // exactly it, never the mirror.
                let pending_handle = Some(driver.pending_continuation_handle());
                let goal_update = live.publish_goal(&driver.state_with_creation_elapsed());
                drop(driver);
                self.cancel_goal_wake();
                Some((
                    crate::engine::PromptRequest {
                        batch: Vec::new(),
                        message: message.content.text(),
                        images: Vec::new(),
                        source: "user".to_string(),
                        agent_message_id: None,
                        custom_message: Some(crate::session_commands::custom_message_value(&message)),
                    },
                    goal_update,
                    pending_handle,
                ))
            })?;
            let (request, goal_update, pending_handle) = continuation;
            Some(crate::engine::GoalContinuation {
                request,
                goal_update,
                pending_handle,
            })
        }

        fn clear_pending_goal_continuation(&self) {
            AgentSessionEngine::clear_pending_goal_continuation(self);
        }

        fn goal_pending_handle(&self) -> Option<std::sync::Arc<std::sync::atomic::AtomicBool>> {
            AgentSessionEngine::goal_pending_handle(self)
        }

        fn release_goal_continuation_handle(
            &self,
            handle: &Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
        ) {
            AgentSessionEngine::release_goal_continuation_handle(handle.as_ref());
        }

        fn autonomous_status(
            &self,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Option<pa_core::autonomous::AgentAutonomousStatus>>
                    + Send
                    + '_,
            >,
        > {
            // The turn loop's accounting holds the state lock across awaits, so
            // the snapshot takes the async lock.
            let autonomous = std::sync::Arc::clone(&self.autonomous);
            Box::pin(async move {
                let state = autonomous.lock().await;
                Some(pa_core::autonomous::autonomous_status(&state))
            })
        }

        /// Finalize telemetry on the live session: `agent session ended` + one flush; best-effort.
        fn end_telemetry(
            &self,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
            Box::pin(async move {
                let session = self.session.lock().await;
                let Some(engine) = session.as_deref() else {
                    return;
                };
                let Some(telemetry) = &engine.telemetry else {
                    return;
                };
                let _ = telemetry.end().await;
            })
        }

        /// The replacement teardown (see
        /// [`Self::retire_session_runtime`]): the moved-to session rebuilds cold.
        fn teardown_for_replacement(
            &self,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
            Box::pin(async move {
                // The replaced conversation's refinement children go with it.
                // This runs before the retire takes the build gate: a spawn
                // admission takes the build gate under the spawn lock.
                self.abandon_refine_children().await;
                self.retire_session_runtime().await;
            })
        }

        /// The daemon `kill` path: report `session archived`, then finalize
        /// (`SessionTelemetry::end` is idempotent).
        fn archive_session_telemetry(
            &self,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
            Box::pin(async move {
                let session = self.session.lock().await;
                let Some(engine) = session.as_deref() else {
                    return;
                };
                let Some(telemetry) = &engine.telemetry else {
                    return;
                };
                telemetry.note_archived();
                let _ = telemetry.end().await;
            })
        }

        fn set_session_file(&self, path: std::path::PathBuf) {
            *self
                .session_file
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(path);
        }

        fn set_board_path(&self, path: Option<std::path::PathBuf>) {
            self.board_path
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone_from(&path);
            if let Some(children) = &self.children {
                children.set_board_path(path);
            }
        }

        fn set_prompt_context_boundary(&self, leaf_id: Option<String>) {
            let boundary = match leaf_id {
                Some(leaf) => PromptContextBoundary::Leaf(leaf),
                None => PromptContextBoundary::Empty,
            };
            if std::env::var_os("PA_COMPACTION_TRACE").is_some() {
                pa_core::session_engine::compaction_trace::trace(
                    "daemon.prompt_boundary",
                    &json!({
                        "kind": match &boundary {
                            PromptContextBoundary::Empty => "empty",
                            PromptContextBoundary::Leaf(_) => "leaf",
                        },
                    }),
                );
            }
            *self
                .prompt_context_boundary
                .lock()
                .expect("prompt context boundary lock") = Some(boundary);
        }

        /// The worker's live session summary, rendered into the sender identity block.
        fn set_session_summary(&self, summary: Value) {
            *self
                .own_summary
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(summary.clone());
            if let Some(children) = &self.children {
                children.set_parent_session_name(
                    summary
                        .get("sessionName")
                        .and_then(Value::as_str)
                        .filter(|name| !name.is_empty())
                        .map(str::to_string),
                );
            }
        }

        /// The session's newest accepted progress note; `None` before the
        /// first build and after a run boundary cleared it.
        fn progress_note(&self) -> Option<String> {
            self.built_handles()
                .and_then(|handles| handles.progress_notes.latest_note())
                .map(|(note, _)| note)
        }

        /// Clears the stored note at the run boundary; the throttle clock stays.
        fn clear_progress_note(&self) {
            if let Some(handles) = self.built_handles() {
                handles.progress_notes.clear();
            }
        }

        /// The live-slot identity check: the store a replacement retired is
        /// not the session's published inbox (the consumed withdrawal's
        /// re-check consults this under the core lock).
        fn inbox_is_live(
            &self,
            inbox: &std::sync::Arc<pa_core::session_engine::inbox::SessionInbox>,
        ) -> bool {
            self.is_live_inbox(inbox)
        }

        /// The last turn error and its epoch-ms recording time (operator
        /// directive 2026-12-06): set when a turn settles with an error,
        /// cleared by the next clean assistant reply.
        fn last_turn_error(&self) -> Option<(String, i64)> {
            self.last_turn_error
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        }

        fn has_running_subagents(&self) -> bool {
            self.children
                .as_ref()
                .is_some_and(|children| children.has_running_children())
        }

        fn has_background_wake_work(&self) -> bool {
            self.background_work_count() > 0
        }

        /// Rebind the session cwd: the rebuilt session's kernel-resident tools
        /// run in the moved-to cwd; the default driver follows, an injected
        /// driver stays.
        fn set_cwd(&self, cwd: std::path::PathBuf) {
            {
                let mut slot = self.cwd.write().expect("engine cwd lock");
                if *slot == cwd {
                    return;
                }
                (*slot).clone_from(&cwd);
            }
            if self
                .autonomous_driver_default
                .load(std::sync::atomic::Ordering::Relaxed)
            {
                *self
                    .autonomous_driver
                    .write()
                    .expect("autonomous driver lock") =
                    std::sync::Arc::new(pa_core::autonomous::ShellAutonomousDriver::new(cwd))
                        as std::sync::Arc<dyn pa_core::autonomous::AutonomousDriver>;
            }
        }
    };
}

pub(super) use controls;
