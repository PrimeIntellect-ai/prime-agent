use super::super::{
    json, response_failure, response_success, AgentSessionEngine, DaemonResponse, QueueCheckpoint,
    QueuePriority, QueuedItem, TurnPolicy, Value, Worker,
};

impl Worker {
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
                            super::super::persist_and_emit_goal_update(
                                &self.core,
                                &self.events,
                                &goal,
                            );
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
}
