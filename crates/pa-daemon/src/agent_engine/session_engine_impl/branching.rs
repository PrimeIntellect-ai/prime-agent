macro_rules! branching {
    () => {
        /// The `compact` command path: the compact-trigger auto-refine round
        /// runs after the compaction answered (the same gated body as the
        /// boundaries).
        fn consume_compact_auto_refine(&self) -> anyhow::Result<()> {
            self.consume_compact_auto_refine_round()
        }

        /// The oldest parked refinement outcome's idle-boundary apply, through the
        /// shared refinement commit.
        fn apply_pending_refine_outcome(&self) -> crate::engine::PendingRefineApply<'_> {
            // The fully-qualified call names the inherent (async) apply over
            // this same-named trait method.
            Box::pin(async move { AgentSessionEngine::apply_pending_refine_outcome(self).await })
        }

        fn refine_outcome_owed(&self) -> bool {
            AgentSessionEngine::refine_outcome_owed(self)
        }

        fn clear_refine_outcome_owed(&self) {
            AgentSessionEngine::clear_refine_outcome_owed(self);
        }

        /// `compact` over the hosted pa-core session: the session summarizes
        /// its own branch, persists the entry on its in-memory store, and
        /// rebuilds the loop context; the worker persists the durable entry.
        /// The abort races the run: the summarizer call is cancelled by
        /// dropping the future (the entry write happens inside it).
        fn abort_auto_compaction(&self) {
            // Aborts the controller in flight; only its own controller clears the slot.
            let controller = self
                .auto_compaction_abort
                .lock()
                .expect("auto compaction abort lock")
                .clone();
            if let Some(controller) = controller {
                controller.abort();
            }
        }

        fn set_auto_compaction_enabled(&self, enabled: bool) {
            if let Some(core) = self.session.blocking_lock().as_deref() {
                core.session.set_auto_compaction_enabled(enabled);
            }
        }

        fn run_compaction(
            &self,
            request: CompactionRequest,
            signal: &pa_agent::abort::AbortSignal,
        ) -> CompactionOutcome {
            let model = match self.session_model() {
                Ok(model) => model,
                Err(error) => {
                    return CompactionOutcome::Failed {
                        error: error.to_string(),
                    }
                }
            };
            if let Err(error) = self.session_agent(&model) {
                return CompactionOutcome::Failed {
                    error: error.to_string(),
                };
            }
            let custom_instructions = request.custom_instructions;
            // The live target's key: the config key is the startup snapshot and
            // goes stale with provider switches.
            let (model, api_key) = self.resolve_request_target(model);
            let run = async {
                // The lock covers the clone only; the summarizer call below must not ride it.
                let session = self.session.lock().await.clone();
                let Some(engine) = session else {
                    anyhow::bail!("session not built");
                };
                engine
                    .session
                    .compact(
                        custom_instructions.as_deref(),
                        &model,
                        api_key,
                        // The run's own signal cancels it up to the commit
                        // (TS `_performCompaction`); a committed run finishes.
                        Some(signal),
                    )
                    .await
            };
            let compaction = match self.runtime.block_on(run) {
                Ok(outcome) => outcome,
                Err(error) => {
                    // Abort-marked errors surface as the TS "Compaction cancelled" outcome.
                    if pa_agent::abort::is_abort_error(&error) {
                        return CompactionOutcome::Aborted;
                    }
                    return CompactionOutcome::Failed {
                        error: format!("{error:#}"),
                    };
                }
            };
            match compaction {
                pa_core::session_engine::compact_session::CompactOutcome::Skipped(skip) => {
                    CompactionOutcome::Skipped {
                        message: skip.user_message().to_string(),
                    }
                }
                pa_core::session_engine::compact_session::CompactOutcome::Ran(run) => {
                    {
                        let guard = self.session.blocking_lock();
                        if let Some(telemetry) = guard
                            .as_deref()
                            .and_then(|engine| engine.telemetry.as_ref())
                        {
                            telemetry.note_compaction(Some(run.duration_ms));
                        }
                    }
                    // The compact-trigger auto-refine review runs after every successful compaction.
                    self.mark_compact_auto_refine_pending();
                    CompactionOutcome::Compacted {
                        run: Box::new(CompactionRun {
                            // The wire result is the TS `CompactionResult` shape;
                            // usage and the digest snapshot live on the entry.
                            result: crate::compaction::compaction_result_value(&run.result, &run.entry),
                            usage: run
                                .result
                                .usage
                                .and_then(|usage| serde_json::to_value(usage).ok()),
                            entry: serde_json::to_value(&run.entry).unwrap_or(Value::Null),
                            ipython_state: run
                                .ipython_state
                                .as_ref()
                                .map(crate::session_commands::custom_message_value),
                        }),
                    }
                }
            }
        }

        fn run_branch_summary(
            &self,
            request: BranchSummaryRequest,
            signal: &pa_agent::abort::AbortSignal,
        ) -> BranchSummaryOutcome {
            let model = match self.session_model() {
                Ok(model) => model,
                Err(error) => {
                    return BranchSummaryOutcome::Failed {
                        error: error.to_string(),
                    }
                }
            };
            let (model, api_key) = self.resolve_request_target(model);
            let settings =
                pa_core::settings::SettingsManager::create(self.cwd(), &self.config.agent_dir);
            let reserve_tokens = settings
                .settings()
                .branch_summary
                .as_ref()
                .and_then(|branch_summary| branch_summary.reserve_tokens)
                .unwrap_or(
                    pa_core::session_engine::branch_summarization::DEFAULT_BRANCH_RESERVE_TOKENS,
                );
            let entries = request.entries;
            let custom_instructions = request.custom_instructions;
            let replace_instructions = request.replace_instructions;
            let session_id = request.session_id;
            // TS #2411: the branch summary resolves its model through the
            // `auxiliaryModel` setting, keeping its one-off prompt off the
            // prompt-cache prefix.
            let auxiliary = pa_core::session_engine::auxiliary_model::AuxiliaryModelContext {
                cwd: self.cwd(),
                agent_dir: self.config.agent_dir.clone(),
            };
            let run = async {
                pa_core::session_engine::branch_summarization::generate_branch_summary(
                    &entries,
                    pa_core::session_engine::branch_summarization::GenerateBranchSummaryOptions {
                        model: &model,
                        api_key,
                        custom_instructions: custom_instructions.as_deref(),
                        replace_instructions,
                        reserve_tokens,
                        auxiliary: Some(&auxiliary),
                        session_id: Some(&session_id),
                    },
                )
                .await
            };
            match self
                .runtime
                .block_on(pa_agent::abort::race_with_abort(run, signal))
            {
                Ok(result) => {
                    if result.aborted {
                        return BranchSummaryOutcome::Aborted;
                    }
                    if let Some(error) = result.error {
                        return BranchSummaryOutcome::Failed { error };
                    }
                    let summary = result
                        .summary
                        .unwrap_or_else(|| "No summary generated".to_string());
                    BranchSummaryOutcome::Complete {
                        run: BranchSummaryRun {
                            summary,
                            usage: result
                                .usage
                                .and_then(|usage| serde_json::to_value(usage).ok()),
                            details: Some(json!({
                                "readFiles": result.read_files,
                                "modifiedFiles": result.modified_files,
                            })),
                            model: result.model,
                        },
                    }
                }
                Err(_) => BranchSummaryOutcome::Aborted,
            }
        }

        fn rebuild_session_context(
            &self,
            branch_entries: Vec<pa_types::session::FileEntry>,
            goal_reload: pa_core::session_engine::goal_driver::GoalBranchReload,
        ) -> anyhow::Result<()> {
            // The caller parks this call on a blocking thread, so `blocking_lock` is legal here.
            let built = self.session.blocking_lock().is_some();
            if !built {
                // The session builds lazily; park the branch so the build consumes it.
                *self
                    .pending_branch
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(branch_entries);
                return Ok(());
            }
            self.runtime.block_on(async move {
                // The moved branch abandons the refinement children that plan on
                // the conversation it leaves.
                self.abandon_refine_children().await;
                let guard = self.session.lock().await;
                let Some(engine) = guard.as_deref() else {
                    return Ok(());
                };
                // The moved branch invalidates an armed review.
                engine.session.discard_compact_auto_refine();
                engine
                    .session
                    .rebuild_branch_context(branch_entries)
                    .await?;
                // The rebuilt context reads the moved branch's own latest goal
                // entry; the announcement publishes while the driver lock is held.
                let mut driver = engine.goal_driver.lock().await;
                let session = engine.session.shared_persistence();
                let manager = session.lock().await;
                driver.reload_from_branch(&manager, goal_reload);
                let announcement = self
                    .built_handles()
                    .and_then(|handles| handles.publish_goal(&driver.state_with_creation_elapsed()));
                *self
                    .reloaded_goal_update
                    .lock()
                    .expect("reloaded goal update lock") = announcement;
                Ok(())
            })
        }

        fn goal_update_after_rebuild(&self) -> Option<Value> {
            // The on-change announcement: already published through the dedupe; taken exactly once.
            self.reloaded_goal_update
                .lock()
                .expect("reloaded goal update lock")
                .take()
        }

        fn run_rollback_refinement(
            &self,
            options: pa_core::session_engine::refine::RefineOptions,
        ) -> anyhow::Result<Value> {
            // The rollback plans without a model call; the commit waits for
            // the session to go idle.
            let model = self.resolve_model()?;
            self.ensure_core_session(&model)?;
            let (model, api_key) = self.resolve_request_target(model);
            // The lock covers the clone only; the commit below must not ride it.
            let core = self
                .session
                .blocking_lock()
                .clone()
                .expect("session built by ensure_core_session");
            let committed = self.runtime.block_on(async {
                let pending = core.session.start_refinement(
                    options,
                    pa_core::session_engine::refine::RefinementSource::User,
                    model,
                    api_key,
                );
                drop(core);
                pending
                    .await
                    .map_err(|error| anyhow::anyhow!("refinement task failed: {error}"))?
            })?;
            serde_json::to_value(&committed.result)
                .map_err(|error| anyhow::anyhow!("refinement result conversion failed: {error}"))
        }

        fn spawn_refinement_child(
            &self,
            options: pa_core::session_engine::refine::RefineOptions,
            source: pa_core::session_engine::refine::RefinementSource,
        ) -> anyhow::Result<String> {
            // Fire-and-wake: the spawn returns once the child is admitted; the
            // child's proposal applies when it settles.
            self.runtime
                .block_on(async { self.spawn_refine_child(&options, source).await })
        }
    };
}

pub(super) use branching;
