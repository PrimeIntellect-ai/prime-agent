//! The `SessionEngine` trait impl for [`AgentSessionEngine`]: the
//! worker-facing engine contract - model and goal config surfaces, the
//! turn state machine, and the export/telemetry reads.

use super::{
    artifact_reference, json, map_thinking_level, AgentSessionEngine, Arc, BranchSummaryOutcome,
    BranchSummaryRequest, BranchSummaryRun, CompactionOutcome, CompactionRequest, CompactionRun,
    EngineEvent, EngineModelSelection, GoalWakeKind, ParentIdentity, PromptContextBoundary,
    PromptRequest, ProviderTarget, SessionEngine, SideQuestionOutcome, SideQuestionRequest,
    TurnPrompt, Value, DEFAULT_RLM_MAX_DEPTH,
};

impl AgentSessionEngine {
    async fn switch_subagent_effort_async(&self, effort: pa_types::ai::SubagentEffort) -> bool {
        if self.refine_child.load(std::sync::atomic::Ordering::Relaxed) {
            return false;
        }
        let _build = self.session_build.lock().await;
        let _reload_serialized = self.reload_lock.lock().await;
        *self.subagent_effort.write().expect("subagent effort lock") = Some(effort);
        if let Some(children) = &self.children {
            children.set_subagent_effort(Some(effort));
        }
        let core = self.session.lock().await.clone();
        if let Some(core) = core {
            core.set_subagent_effort(Some(effort)).await;
        }
        true
    }
}

impl SessionEngine for AgentSessionEngine {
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

    fn acp_mcp_manager(
        &self,
    ) -> Option<std::sync::Arc<std::sync::Mutex<pa_core::mcp::McpManager>>> {
        Some(std::sync::Arc::clone(&self.mcp))
    }

    fn model_context_window(&self) -> Option<u64> {
        self.resolve_model().ok().map(|model| model.context_window)
    }

    fn creation_model(&self) -> Option<(String, String)> {
        let model = self.resolve_registry_model().ok()?;
        Some((model.provider.clone(), model.id))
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

    /// Restore through the bounded readiness wait. An explicit create flag
    /// wins; a failed restore is never silent
    /// ([`Self::model_fallback_message`]).
    fn restore_session_model(
        &self,
        session_path: &std::path::Path,
        saved: Option<crate::engine::SavedSessionContext>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        let path = session_path.to_path_buf();
        Box::pin(async move {
            self.restore_session_model_at(&path, saved).await;
        })
    }

    /// The non-silent record of a revived session's model falling back.
    fn model_fallback_message(&self) -> Option<String> {
        // An explicit model selection (a /model switch or a create flag)
        // supersedes the startup fallback: the user has moved on.
        if self.current_selection().model.is_some() {
            return None;
        }
        let decision = self
            .restored_model
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()?;
        let current = self
            .session_file
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .unwrap_or_default();
        if decision.session_file != current {
            return None;
        }
        decision.fallback_message
    }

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

    fn configure_service_tier(&self, tier: Option<pa_types::ai::ServiceTier>) {
        *self.service_tier.write().expect("service tier lock") = tier;
        if let Some(target) = self
            .provider_target
            .write()
            .expect("provider target lock")
            .as_mut()
        {
            target.service_tier = tier;
        }
    }

    fn configure_transport(&self, transport: pa_core::settings::TransportSetting) {
        *self.transport.write().expect("transport lock") = transport;
    }

    fn configure_model(&self, selection: EngineModelSelection) {
        // Merge like the TS runtime config: explicit wire flags replace; absent fields keep.
        let replaces_key = selection.api_key.is_some();
        {
            let mut current = self.selection.write().expect("model selection lock");
            if selection.provider.is_some() {
                current.provider = selection.provider;
            }
            if selection.model.is_some() {
                current.model = selection.model;
            }
            if selection.api_key.is_some() {
                current.api_key = selection.api_key;
            }
            if selection.thinking.is_some() {
                current.thinking = selection.thinking;
            }
        }
        if replaces_key {
            self.bind_selection_api_key();
        }
        // The merge may have changed the selection: drop the cached level;
        // later summary/state calls stay side-effect-free.
        *self
            .effective_thinking
            .write()
            .expect("effective thinking lock") = None;
        let _ = self.effective_thinking();
    }

    fn configure_create_model(&self, selection: EngineModelSelection) {
        // The create's explicit flags fold into the runtime config (TS
        // `mergeAgentSessionRuntimeConfig`) and must survive the restore reset.
        {
            let mut initial = self
                .initial_selection
                .write()
                .expect("initial selection lock");
            if selection.provider.is_some() {
                initial.provider.clone_from(&selection.provider);
            }
            if selection.model.is_some() {
                initial.model.clone_from(&selection.model);
            }
            if selection.api_key.is_some() {
                initial.api_key.clone_from(&selection.api_key);
            }
            if selection.thinking.is_some() {
                initial.thinking = selection.thinking;
            }
        }
        self.configure_model(selection);
    }

    fn switch_model(&self, selection: EngineModelSelection) -> bool {
        if let (Some(provider), Some(model)) =
            (selection.provider.as_deref(), selection.model.as_deref())
        {
            let selector = format!("{provider}/{model}");
            let allowlist = crate::model_allowlist::load(&self.cwd(), &self.config.agent_dir);
            if crate::model_allowlist::assert_allowed(&allowlist, &selector).is_err() {
                return false;
            }
        }
        self.rebuild_request_auth_registry();
        let model = {
            // Serialize the generation bump and every session-model write
            // (`selection`, `provider_target`, live agent model/thinking,
            // in-memory persistence, and turn-boundary model facts) under
            // `reload_lock` with the failover callbacks and image-route
            // swaps, so a concurrent failover switch or restore can never
            // overtake or overwrite the user's selected model.
            let _reload_serialized = self.reload_lock.blocking_lock();
            self.configure_model(selection);
            let Ok(model) = self.resolve_model() else {
                return false;
            };
            self.model_switch_generation
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            // When an image-model route is armed for an in-flight batch, keep
            // the routed serving target active for this turn; `clear_image_route`
            // installs the new session model as soon as the episode settles.
            let image_route_armed = self
                .image_route
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_some();
            if !image_route_armed {
                let mut target = self.provider_target.write().expect("provider target lock");
                // The daemon's stream re-resolves request auth per provider
                // call; the slot's auth half is write-only here.
                *target = Some(ProviderTarget {
                    service_tier: *self.service_tier.read().expect("service tier lock"),
                    api_key: None,
                    model: model.clone(),
                    headers: None,
                });
            }
            let core = self.session.blocking_lock().clone();
            if let Some(core) = core {
                let provider = model.provider.clone();
                let model_id = model.id.clone();
                // ONE agent-lock acquisition updates model and level together
                // (a mid-switch turn never sees a mismatch). No durable
                // `thinking_level_change` row — `/thinking` owns it.
                let level = map_thinking_level(self.effective_thinking());
                self.runtime.block_on(async {
                    let _ = core
                        .session
                        .set_model_and_thinking_level(&model, &provider, &model_id, level)
                        .await;
                    // The turn-boundary model facts and the system prompt follow the
                    // switch. A core that is not built yet builds for the new model.
                    core.update_model_facts(&model).await;
                });
            }
            model
        };
        if let Some(children) = &self.children {
            children.set_model(format!("{}/{}", model.provider, model.id));
        }
        true
    }

    fn supported_thinking_levels(&self) -> Option<Vec<String>> {
        self.resolve_model().ok().as_ref().map(thinking_level_names)
    }

    fn switch_thinking_level(&self, level: pa_types::ai::ModelThinkingLevel) -> bool {
        self.configure_model(EngineModelSelection {
            thinking: Some(level),
            ..Default::default()
        });
        // The effective level is the request clamped to the model's support;
        // the agent follows next turn.
        let effective = self.effective_thinking();
        let session = self.session.blocking_lock();
        if let Some(core) = session.as_deref() {
            let _ = self.runtime.block_on(
                core.session
                    .set_thinking_level(map_thinking_level(effective)),
            );
        }
        true
    }

    fn effective_thinking_level(&self) -> Option<String> {
        Some(self.effective_thinking().wire_name().to_string())
    }

    fn switch_subagent_effort(&self, effort: pa_types::ai::SubagentEffort) -> bool {
        self.runtime
            .block_on(self.switch_subagent_effort_async(effort))
    }

    fn effective_subagent_effort(&self) -> Option<pa_types::ai::SubagentEffort> {
        *self.subagent_effort.read().expect("subagent effort lock")
    }

    /// The built session's assembled prompt (the export embeds it).
    fn export_system_prompt(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<String>> + Send + '_>> {
        Box::pin(async move {
            let session = self.session.lock().await.clone()?;
            Some(session.system_prompt().await)
        })
    }

    /// The built session's live tool registry mapped to the export's tools
    /// section (TS `state.tools`).
    fn export_tools(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<Vec<Value>>> + Send + '_>> {
        Box::pin(async move {
            let model = self.resolve_model().ok()?;
            self.ensure_core_session_async(&model).await.ok()?;
            let session = self.session.lock().await.clone()?;
            let state = session.session.agent().state().await;
            Some(pa_core::export_html::tools_section(&state.tools))
        })
    }

    /// The export's custom-tool pre-render, against the same registry as [`Self::export_tools`].
    fn export_rendered_tools(
        &self,
        entries: &[Value],
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<Value>> + Send + '_>> {
        let entries = entries.to_vec();
        Box::pin(async move {
            let model = self.resolve_model().ok()?;
            self.ensure_core_session_async(&model).await.ok()?;
            let session = self.session.lock().await.clone()?;
            let state = session.session.agent().state().await;
            let renderer = crate::session_export::ExportToolRenderer {
                tools: &state.tools,
            };
            pa_core::export_html::pre_render_custom_tools(&entries, &renderer)
        })
    }

    fn configure_startup(&self, is_continuing: bool) {
        self.startup_is_continuing
            .store(is_continuing, std::sync::atomic::Ordering::Relaxed);
        // The create's model selection is complete (the saved-model restore):
        // bind an explicit key to the model it selected.
        if self.current_selection().api_key.is_some() {
            self.bind_selection_api_key();
        }
    }

    fn model_identity(&self) -> (Option<String>, Option<String>) {
        let selection = self.current_selection();
        (selection.provider, selection.model)
    }

    fn model_metadata(&self) -> Option<Value> {
        self.resolve_model().ok().as_ref().map(model_metadata_value)
    }

    fn model_details(
        &self,
        thinking_levels: bool,
    ) -> (Option<Value>, Option<u64>, Option<Vec<String>>) {
        let Ok(model) = self.resolve_model() else {
            return (None, None, None);
        };
        (
            Some(model_metadata_value(&model)),
            Some(model.context_window),
            thinking_levels.then(|| thinking_level_names(&model)),
        )
    }

    fn is_quota_parked(&self) -> bool {
        AgentSessionEngine::is_quota_parked(self)
    }

    fn has_running_subagents(&self) -> bool {
        self.children
            .as_ref()
            .is_some_and(|children| children.has_running_children())
    }

    fn has_background_wake_work(&self) -> bool {
        self.background_work_count() > 0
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

    fn configure_rlm_identity(
        &self,
        identity: crate::engine::RlmSessionIdentity,
    ) -> anyhow::Result<()> {
        // This session's own depth gates the kernel `refine.*` host requests (depth-0 only).
        self.rlm_depth
            .store(identity.rlm_depth, std::sync::atomic::Ordering::Relaxed);
        self.factory_child
            .store(identity.factory_child, std::sync::atomic::Ordering::Relaxed);
        identity
            .factory_contract
            .clone_into(&mut self.factory_contract.lock().expect("factory contract lock"));
        self.refine_child
            .store(identity.refine_child, std::sync::atomic::Ordering::Relaxed);
        if let Some(thinking) = &identity.thinking {
            pa_ai::models::thinking_level_from_str(thinking)
                .ok_or_else(|| anyhow::anyhow!("unknown thinking level \"{thinking}\""))?;
        }
        // The session's delegation effort: the create flag or a spawn's
        // stepped-down inheritance, else the settings default. Refinement
        // children run a fixed prompt with no delegation machinery, so a
        // configured default must not inject effort instructions there.
        let subagent_effort = resolve_session_subagent_effort(
            identity.subagent_effort,
            identity.refine_child,
            &pa_core::settings::SettingsManager::create(self.cwd(), &self.config.agent_dir),
        );
        *self.subagent_effort.write().expect("subagent effort lock") = subagent_effort;
        // The depth bound's precedence: chat override > inherited > global
        // setting > env > default (the shared resolver).
        let (max_depth, source) = pa_core::session_engine::rlm_host::resolve_rlm_max_depth(
            identity.session_file.as_deref(),
            identity.rlm_max_depth,
            &self.cwd(),
            &self.config.agent_dir,
        );
        *self.rlm_max_depth_source.lock().expect("depth source lock") = source;
        // The semantic-edge identity (TS `semanticEdgeLedgerPath` +
        // provenance): a spawned child's ledger lives in its rlm session
        // dir (the session file's parent), a top-level session's in its
        // artifact dir; the durable session id is the ledger identity
        // (the in-memory engine manager's id is per-build). A session
        // without a durable id records nothing.
        let semantic_identity = identity.session_id.clone().map(|session_id| {
            let rlm_session_dir = match &identity.semantic_spawn {
                Some(_) => identity
                    .session_file
                    .as_deref()
                    .map(std::path::Path::new)
                    .and_then(std::path::Path::parent),
                None => None,
            };
            let artifact_dir = identity
                .session_file
                .as_deref()
                .map(std::path::Path::new)
                .and_then(pa_core::session_engine::harness_digest::session_artifact_dir_for_log);
            pa_core::session_engine::semantic_edges::SemanticEdgeIdentity {
                session_id,
                ledger_path: pa_core::session_engine::semantic_edges::semantic_edge_ledger_path(
                    rlm_session_dir,
                    artifact_dir.as_deref(),
                ),
                parent_session_id: identity
                    .semantic_spawn
                    .as_ref()
                    .and_then(|spawn| spawn.parent_session_id.clone()),
                spawned_by_request_id: identity
                    .semantic_spawn
                    .as_ref()
                    .and_then(|spawn| spawn.spawned_by_request_id.clone()),
            }
        });
        *self
            .semantic_identity
            .lock()
            .expect("semantic identity lock") = semantic_identity;
        if let Some(children) = &self.children {
            let parent = ParentIdentity {
                rlm_depth: identity.rlm_depth,
                rlm_max_depth: max_depth.min(u64::from(u32::MAX)) as u32,
                model: None,
                cwd: identity.cwd.clone(),
                session_id: identity.session_id.clone(),
                session_file: identity.session_file.clone(),
                thinking: identity.thinking.clone(),
                subagent_effort,
                child_script: identity.child_script,
                refine_child: identity.refine_child,
            };
            children.set_identity(parent);
        }
        Ok(())
    }

    /// An agent message from one of this session's children arrived: the
    /// registry records it so the child's no-reply notice is withheld.
    fn mark_child_reply(&self, child_active_session_id: &str, child_session_id: Option<&str>) {
        if let Some(children) = &self.children {
            let children = Arc::clone(children);
            let child = child_active_session_id.to_string();
            let durable = child_session_id.map(str::to_string);
            self.runtime.spawn(async move {
                children
                    .mark_replied_with_session(&child, durable.as_deref())
                    .await;
            });
        }
    }

    fn on_turn_start(&self) {
        if let Some(children) = &self.children {
            children.notify_turn_started();
        }
    }

    /// The worker's turn completed: release child prompt tasks waiting on the boundary.
    fn on_turn_done(&self) {
        *self
            .prompt_context_boundary
            .lock()
            .expect("prompt context boundary lock") = None;
        if let Some(children) = &self.children {
            children.notify_turn_done();
        }
    }

    fn run_side_question(
        &self,
        request: SideQuestionRequest,
        signal: &pa_agent::abort::AbortSignal,
        sink: &pa_core::session_engine::side_question::SideQuestionSink,
    ) -> SideQuestionOutcome {
        let model = match self.session_model() {
            Ok(model) => model,
            Err(error) => {
                return SideQuestionOutcome::Failed {
                    answer: String::new(),
                    error: error.to_string(),
                }
            }
        };
        let agent = match self.session_agent(&model) {
            Ok(agent) => agent,
            Err(error) => {
                return SideQuestionOutcome::Failed {
                    answer: String::new(),
                    error: error.to_string(),
                }
            }
        };
        let question = request.question.clone();
        let previous_turns = request.previous_turns;
        let retry_policy = pa_core::session_engine::provider_retry::DEFAULT_PROVIDER_RETRY_POLICY;
        // TS `unwrapSemanticEdgeStreamFn`: the side call runs on the
        // session's pre-semantic stream fn, so it carries no request id
        // and the ledger records nothing. The engine build always wires
        // it; no fallback to the agent's own fn, which would leak the
        // id-carrying wrapper into the side call.
        // The run bills the engine it started on: a replace during the run must
        // not move the bill to the replacement.
        let built = self.session.blocking_lock().clone();
        let side_stream_fn = built
            .as_deref()
            .and_then(|engine| engine.session.side_question_stream_fn());
        let (Some(built), Some(side_stream_fn)) = (built, side_stream_fn) else {
            return SideQuestionOutcome::Failed {
                answer: String::new(),
                error: "Select a model before asking a side question".to_string(),
            };
        };
        let result =
            self.runtime
                .block_on(pa_core::session_engine::side_question::run_side_question(
                    &agent,
                    side_stream_fn,
                    &question,
                    &previous_turns,
                    &retry_policy,
                    signal,
                    sink,
                ));
        // The answer never enters the history, but the run's model calls bill the session.
        self.runtime
            .block_on(built.session.record_model_usage(result.usage.clone()));
        match result.status {
            pa_core::session_engine::side_question::SideQuestionStatus::Complete => {
                SideQuestionOutcome::Complete {
                    answer: result.answer,
                }
            }
            pa_core::session_engine::side_question::SideQuestionStatus::Cancelled => {
                SideQuestionOutcome::Aborted {
                    answer: result.answer,
                }
            }
            pa_core::session_engine::side_question::SideQuestionStatus::Error => {
                SideQuestionOutcome::Failed {
                    answer: result.answer,
                    error: result
                        .error_message
                        .unwrap_or_else(|| "Side question failed".to_string()),
                }
            }
        }
    }

    fn rlm_child_snapshots(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Vec<Value>> + Send + '_>> {
        let children = self.children.clone();
        Box::pin(async move {
            let Some(children) = children else {
                return Vec::new();
            };
            children.child_snapshots().await
        })
    }

    fn semantic_edges_export(
        &self,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = pa_core::session_engine::semantic_edges::SemanticEdgeSet,
                > + Send
                + '_,
        >,
    > {
        let children = self.children.clone();
        let (fallback_session_id, fallback_ledger_path) = {
            let guard = self
                .semantic_identity
                .lock()
                .expect("semantic identity lock");
            (
                guard.as_ref().map(|identity| identity.session_id.clone()),
                guard
                    .as_ref()
                    .and_then(|identity| identity.ledger_path.clone()),
            )
        };
        let artifacts_root =
            crate::context_tree_children::session_artifacts_dir(&self.config.agent_dir);
        Box::pin(async move {
            let root_recorder = {
                let guard = self.session.lock().await;
                guard
                    .as_deref()
                    .and_then(|engine| engine.session.semantic_edges())
            };
            let root_session_id = root_recorder
                .as_ref()
                .map(|recorder| recorder.session_id().to_string())
                .or(fallback_session_id);
            let root_events = root_recorder.map(|recorder| recorder.events());
            let child_roots = match children {
                Some(children) => children.semantic_edge_child_roots().await,
                None => Vec::new(),
            };
            tokio::task::spawn_blocking(move || {
                collect_and_fold_semantic_edges(
                    root_events,
                    fallback_ledger_path.as_deref(),
                    root_session_id,
                    &artifacts_root,
                    child_roots,
                )
            })
            .await
            .unwrap_or_default()
        })
    }

    fn connection_commands(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Vec<Value>> + Send + '_>> {
        Box::pin(async move {
            // This port builds the core session lazily; a read before any turn builds it now.
            if let Ok(model) = self.resolve_model() {
                if let Err(error) = self.ensure_core_session_async(&model).await {
                    eprintln!("get_commands session build failed: {error:#}");
                    return Vec::new();
                }
            }
            let guard = self.session.lock().await;
            let Some(engine) = guard.as_deref() else {
                return Vec::new();
            };
            // Order: prompt templates, then skills.
            let mut commands = Vec::new();
            for template in &engine.prompt_templates {
                let mut entry = json!({
                    "name": template.name,
                    "source": "prompt",
                    "sourceInfo": template.source_info,
                });
                if let Some(hint) = &template.argument_hint {
                    entry["argumentHint"] = json!(hint);
                }
                if !template.description.is_empty() {
                    entry["description"] = json!(template.description);
                }
                commands.push(entry);
            }
            for skill in &engine.skills {
                let mut entry = json!({
                    "name": format!("skill:{}", skill.name),
                    "source": "skill",
                    "sourceInfo": skill.source_info,
                });
                if !skill.description.is_empty() {
                    entry["description"] = json!(skill.description);
                }
                commands.push(entry);
            }
            commands
        })
    }

    fn resource_snapshot(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Value> + Send + '_>> {
        Box::pin(async move {
            let session_id = {
                let guard = self.session.lock().await;
                match guard.as_deref() {
                    Some(engine) => engine.session.session_id().await,
                    None => {
                        return crate::engine::empty_resource_snapshot();
                    }
                }
            };
            let guard = self.session.lock().await;
            let Some(engine) = guard.as_deref() else {
                return crate::engine::empty_resource_snapshot();
            };
            let cwd = self.cwd().display().to_string();
            let mut skills = Vec::new();
            for skill in &engine.skills {
                let mut entry = json!({
                    "name": skill.name,
                    "filePath": skill.file_path.display().to_string(),
                    "sourceInfo": skill.source_info,
                });
                if !skill.description.is_empty() {
                    entry["description"] = json!(skill.description);
                }
                if let Some(artifact) = artifact_reference(
                    &session_id,
                    &cwd,
                    "skill",
                    &skill.file_path.display().to_string(),
                ) {
                    entry["artifact"] = artifact;
                }
                skills.push(entry);
            }
            let mut prompts = Vec::new();
            for template in &engine.prompt_templates {
                let mut entry = json!({
                    "name": template.name,
                    "filePath": template.file_path,
                    "sourceInfo": template.source_info,
                });
                if !template.description.is_empty() {
                    entry["description"] = json!(template.description);
                }
                if let Some(hint) = &template.argument_hint {
                    entry["argumentHint"] = json!(hint);
                }
                if let Some(artifact) =
                    artifact_reference(&session_id, &cwd, "prompt", &template.file_path)
                {
                    entry["artifact"] = artifact;
                }
                prompts.push(entry);
            }
            let mut context_files = Vec::new();
            for file in &engine.agents_files {
                let mut entry = json!({ "path": file.path.display().to_string() });
                if let Some(artifact) = artifact_reference(
                    &session_id,
                    &cwd,
                    "context_file",
                    &file.path.display().to_string(),
                ) {
                    entry["artifact"] = artifact;
                }
                context_files.push(entry);
            }
            json!({
                "contextFiles": context_files,
                "skills": skills,
                "prompts": prompts,
                "themes": [],
                "diagnostics": {
                    "skills": engine.skill_diagnostics,
                    "prompts": [],
                    "themes": [],
                },
            })
        })
    }

    fn system_prompt(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<String>> + Send + '_>>
    {
        Box::pin(async move {
            // The core session builds lazily; a prompt read before any turn
            // builds it on the async path (the caller's runtime).
            let model = self.resolve_model()?;
            self.ensure_core_session_async(&model).await?;
            let engine = self
                .session
                .lock()
                .await
                .clone()
                .expect("session built above");
            Ok(engine.system_prompt().await)
        })
    }

    fn tool_definition(
        &self,
        name: &str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<Value>> + Send + '_>> {
        let name = name.to_string();
        Box::pin(async move {
            let guard = self.session.lock().await;
            let engine = guard.as_deref()?;
            let state = engine.session.agent().state().await;
            let tool = state.tools.iter().find(|tool| tool.name() == name)?;
            Some(json!({
                "name": tool.name(),
                "label": tool.label(),
                "description": tool.description(),
                "parameters": tool.parameters(),
            }))
        })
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

    fn rlm_max_depth_status(&self) -> Value {
        let source = *self.rlm_max_depth_source.lock().expect("depth source lock");
        let max_depth = match &self.children {
            Some(children) => children.rlm_max_depth(),
            None => DEFAULT_RLM_MAX_DEPTH,
        };
        json!({ "maxDepth": max_depth, "source": source })
    }

    fn cancel_rlm_child<'a>(
        &'a self,
        child_id: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + 'a>> {
        Box::pin(async move {
            match &self.children {
                Some(children) => children.cancel_child_run(child_id).await,
                None => false,
            }
        })
    }

    fn delete_rlm_subagent<'a>(
        &'a self,
        child_id: &'a str,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = anyhow::Result<&'static str>> + Send + 'a>,
    > {
        Box::pin(async move {
            match &self.children {
                Some(children) => children.delete_inactive_subagent(child_id).await,
                None => Ok("not_found"),
            }
        })
    }

    fn set_rlm_max_depth(&self, max_depth: u64, global: bool) -> anyhow::Result<Value> {
        if let Some(children) = &self.children {
            children.set_rlm_max_depth(max_depth.min(u64::from(u32::MAX)) as u32);
        }
        *self.rlm_max_depth_source.lock().expect("depth source lock") = "chat";
        // The durable `rlm_max_depth_state` entry: a resumed session
        // re-seeds from it; an unbuilt session parks it (the
        // `pending_branch` pattern).
        self.persist_max_depth_state(max_depth);
        // The global settings write: errors join the `globalError` field,
        // they do not fail the command.
        let mut result = json!({
            "maxDepth": max_depth,
            "source": "chat",
            "globalSaved": false,
        });
        if global {
            if let Some(error) = self.write_global_rlm_max_depth(max_depth) {
                result["globalError"] = json!(error);
            } else {
                result["globalSaved"] = json!(true);
            }
        }
        Ok(result)
    }

    fn run_prompt(
        &self,
        _prompt_index: usize,
        mut request: PromptRequest,
        aborted: &dyn Fn() -> bool,
        emit: &mut dyn FnMut(EngineEvent) -> bool,
    ) {
        let mut emit = self.goal_tracking_emit(emit);
        // The admitted user row carries the skill-expanded text (the
        // transcript renders the skill card).
        if request.message.starts_with("/skill:") {
            request.message = self.expand_skill_submission(&request.message);
        }
        // The batched rows expand in place before admission: the core's
        // batch admission re-expands each row itself, so the raw command must
        // never reach it.
        for row in &mut request.batch {
            if row.text.starts_with("/skill:") {
                row.text = self.expand_skill_submission(&row.text);
            }
        }
        // Session commands never admit a model turn or record a user row
        // (the durable echo row replaces it). Execute before admission so
        // the idle-wait loop stays reachable only for real turns.
        if let Some(command) =
            crate::session_commands::parse_prompt_session_command(&request.message)
        {
            let Some(execution) = crate::session_commands::run_session_command(
                self,
                &command,
                &request.images,
                &mut emit,
            ) else {
                return;
            };
            if let Some(error) = &execution.error {
                emit(EngineEvent::Done(Err(error.clone())));
                return;
            }
            // A goal start/resume schedules its continuation context as the
            // turn (an injected custom row): the durable pair precedes the
            // turn it drives — one representation (unchanged `/goal` stays
            // silent).
            if let Some(message) = execution.continuation_message {
                if !emit(EngineEvent::CustomMessage(
                    crate::session_commands::custom_message_value(&message),
                )) {
                    return;
                }
                self.run_turns(TurnPrompt::Injected(message), aborted, &mut emit);
            } else {
                emit(EngineEvent::Done(Ok(())));
            }
            return;
        }
        // The injected custom row parses to its session shape first: an
        // unparseable row fails the turn, not double-represents it.
        let injected = match &request.custom_message {
            Some(custom) => {
                // A missing `timestamp` fills from the type's own serde
                // default at this parse, so the accepted row below can BE
                // the parsed row: the frames and the model context carry
                // one normalized representation.
                match serde_json::from_value::<pa_types::session::AgentMessage>(custom.clone()) {
                    Ok(pa_types::session::AgentMessage::Custom(parsed)) => Some(parsed),
                    Ok(_) => {
                        emit(EngineEvent::Done(Err(
                            "injected custom message must carry role \"custom\"".to_string(),
                        )));
                        return;
                    }
                    Err(error) => {
                        // The row failed to parse: log the requesting turn's
                        // identity (source, agent message id, session file)
                        // plus a summary of the row — never the raw payload,
                        // which can carry base64 image blocks and private
                        // prompt text. The row never reached the transcript,
                        // so this line is the only evidence the sender
                        // leaves; the summary identifies it.
                        let session_file = self
                            .session_file
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .as_deref()
                            .map_or_else(|| "unset".to_string(), |path| path.display().to_string());
                        eprintln!(
                            "{}",
                            injected_custom_parse_failed_log_line(
                                &request.source,
                                request.agent_message_id.as_deref(),
                                &session_file,
                                custom,
                                &error,
                            )
                        );
                        emit(EngineEvent::Done(Err(format!(
                            "injected custom message parse failed: {error}"
                        ))));
                        return;
                    }
                }
            }
            None => None,
        };
        // An injected custom row is host-emitted here. User rows come from the
        // core's MessageEnd after admission (`run_turn_once`), so a prompt that
        // fails before admission leaves no row.
        if let Some(parsed) = &injected {
            if !emit(EngineEvent::CustomMessage(
                crate::session_commands::custom_message_value(parsed),
            )) {
                return;
            }
        }
        let turn_prompt = match injected {
            Some(custom) => TurnPrompt::Injected(custom),
            None => TurnPrompt::User {
                text: request.message.clone(),
                images: request.images.clone(),
                batch: request.batch,
            },
        };
        // A batch with image blocks routes to `settings.imageModel` when the
        // session model cannot serve them, or the turn fails with the
        // actionable refusal naming the setting.
        let carries_images = match &turn_prompt {
            TurnPrompt::User { images, batch, .. } => {
                !images.is_empty() || batch.iter().any(|row| !row.images.is_empty())
            }
            TurnPrompt::Injected(message) => Self::custom_message_carries_images(message),
        };
        if let Err(refusal) = self.arm_image_turn_route(carries_images) {
            emit(EngineEvent::Done(Err(refusal)));
            return;
        }
        self.run_turns(turn_prompt, aborted, &mut emit);
        self.clear_image_route();
    }

    fn abort_in_flight_turn(&self) {
        // The active run aborts and the in-flight fetch cancels; none in flight: nothing.
        let agent = self
            .built_handles()
            .map(|handles| Arc::clone(&handles.turn_agent));
        if let Some(agent) = agent {
            agent.abort();
        }
        self.turn_abort_notify.notify_waiters();
        // The session's kernel stops its current user cell too (attached or
        // detached): the run's own signal cannot reach a cell the run left
        // behind (an auto-backgrounded one), so the abort path targets the
        // execution directly. The interrupt is nonblocking; the kernel's
        // watcher owns the grace and any retirement.
        self.abort_kernel_user_execution();
    }

    /// The scoped idle cancel: stop ONLY a detached (backgrounded) kernel
    /// cell. The queues, the running turn, and attached work stay exactly as
    /// they are; a session without a detached cell answers `false` and
    /// changes nothing.
    fn abort_background_cell(&self) -> bool {
        self.kernel_manager()
            .is_some_and(|manager| manager.abort_detached_execution())
    }

    /// `set_steering_mode` / `set_follow_up_mode`: the queue delivery modes
    /// switch live — the slot feeds any later build, and the agent drains
    /// by the new mode from the next boundary.
    fn set_queue_modes(&self, steering: Option<&str>, follow_up: Option<&str>) {
        {
            let mut modes = self.queue_modes.lock().expect("queue modes");
            if let Some(mode) = steering {
                modes.0 = Some(mode.to_string());
            }
            if let Some(mode) = follow_up {
                modes.1 = Some(mode.to_string());
            }
        }
        let agent = self
            .built_handles()
            .map(|handles| Arc::clone(&handles.turn_agent));
        if let Some(agent) = agent {
            if let Some(mode) = steering.and_then(Self::queue_mode) {
                agent.set_steering_mode(mode);
            }
            if let Some(mode) = follow_up.and_then(Self::queue_mode) {
                agent.set_follow_up_mode(mode);
            }
        }
    }
}

/// The connection-state wire data of a resolved model (`{ id, provider, reasoning }`, ...).
fn model_metadata_value(model: &pa_types::ai::Model) -> Value {
    json!({
        "id": model.id,
        "name": model.name,
        "api": model.api,
        "provider": model.provider,
        "reasoning": model.reasoning,
    })
}

/// A resolved model's supported thinking levels as wire names.
fn thinking_level_names(model: &pa_types::ai::Model) -> Vec<String> {
    pa_ai::models::get_supported_thinking_levels(model)
        .into_iter()
        .map(|level| level.wire_name().to_string())
        .collect()
}

/// The daemon-log line for an injected custom row that failed to parse:
/// the requesting turn's identity (source, agent message id, session file)
/// plus a summary of the row — its `customType`, its top-level keys, and
/// its byte length. Never the raw payload: it can carry base64 image
/// blocks and private prompt text, and the summary is enough to identify
/// the sender. Unit-tested in isolation; the parse site prints it with
/// `eprintln!` (the daemon log captures stderr).
pub(crate) fn injected_custom_parse_failed_log_line(
    source: &str,
    agent_message_id: Option<&str>,
    session_file: &str,
    raw_payload: &Value,
    error: &serde_json::Error,
) -> String {
    let custom_type = raw_payload
        .get("customType")
        .and_then(Value::as_str)
        .unwrap_or("<none>");
    let mut keys: Vec<&str> = Vec::new();
    if let Some(object) = raw_payload.as_object() {
        keys.extend(object.keys().map(String::as_str));
    }
    let bytes = serde_json::to_vec(raw_payload).map_or(0, |payload| payload.len());
    format!(
        "pa-daemon: injected custom message parse failed: {error}; source={source:?} \
         agent_message_id={agent_message_id:?} session_file={session_file:?} \
         customType={custom_type:?} keys={keys:?} bytes={bytes}"
    )
}

/// Collect the root session's ledger and every descendant child/grandchild
/// ledger (including deleted children and multi-level descendants stored under
/// `session-artifacts/<parent_session_id>/<child_id>`), then fold into a
/// Verifiers [`pa_core::session_engine::semantic_edges::SemanticEdgeSet`].
fn collect_and_fold_semantic_edges(
    root_events: Option<Vec<pa_core::session_engine::semantic_edges::SemanticEdgeLedgerEvent>>,
    fallback_ledger_path: Option<&std::path::Path>,
    root_session_id: Option<String>,
    artifacts_root: &std::path::Path,
    child_roots: Vec<(std::path::PathBuf, Option<String>)>,
) -> pa_core::session_engine::semantic_edges::SemanticEdgeSet {
    use std::collections::{HashSet, VecDeque};
    use std::path::{Path, PathBuf};

    use pa_core::session_engine::semantic_edges::{
        fold_semantic_edges, read_ledger_events, semantic_edge_ledger_path, SemanticEdgeLedgerEvent,
    };

    fn canonical_or_raw(path: &Path) -> PathBuf {
        std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
    }

    fn enqueue_registered_session_ids(
        events: &[SemanticEdgeLedgerEvent],
        pending_session_ids: &mut VecDeque<String>,
    ) {
        for event in events {
            if let SemanticEdgeLedgerEvent::SessionRegistered { session_id, .. } = event {
                pending_session_ids.push_back(session_id.clone());
            }
        }
    }

    let mut ledgers = Vec::new();
    let mut seen_paths: HashSet<PathBuf> = HashSet::new();
    let mut visited_session_ids: HashSet<String> = HashSet::new();
    let mut pending_session_ids: VecDeque<String> = VecDeque::new();
    let mut pending_dirs: VecDeque<PathBuf> = VecDeque::new();

    if let Some(path) = fallback_ledger_path {
        seen_paths.insert(canonical_or_raw(path));
    }
    if let Some(events) = root_events {
        enqueue_registered_session_ids(&events, &mut pending_session_ids);
        if !events.is_empty() {
            ledgers.push(events);
        }
    } else if let Some(path) = fallback_ledger_path {
        let events = read_ledger_events(path);
        enqueue_registered_session_ids(&events, &mut pending_session_ids);
        if !events.is_empty() {
            ledgers.push(events);
        }
    }
    if let Some(session_id) = root_session_id {
        pending_session_ids.push_back(session_id);
    }

    for (dir, session_id) in child_roots {
        pending_dirs.push_back(dir);
        if let Some(session_id) = session_id {
            pending_session_ids.push_back(session_id);
        }
    }

    while !pending_dirs.is_empty() || !pending_session_ids.is_empty() {
        while let Some(dir) = pending_dirs.pop_front() {
            if let Some(ledger_path) = semantic_edge_ledger_path(Some(&dir), None) {
                if seen_paths.insert(canonical_or_raw(&ledger_path)) {
                    let events = read_ledger_events(&ledger_path);
                    if !events.is_empty() {
                        enqueue_registered_session_ids(&events, &mut pending_session_ids);
                        ledgers.push(events);
                    }
                }
            }
        }
        while let Some(session_id) = pending_session_ids.pop_front() {
            if visited_session_ids.insert(session_id.clone()) {
                pending_dirs.extend(crate::context_tree_children::child_session_dirs(
                    &artifacts_root.join(&session_id),
                ));
            }
        }
    }

    fold_semantic_edges(&ledgers)
}

/// The session's delegation effort: the create flag or a spawn's
/// stepped-down inheritance, else the settings default. Refinement
/// children run a fixed prompt with no delegation machinery, so a
/// configured default (`defaultSubagentEffort`) must not inject effort
/// instructions there.
fn resolve_session_subagent_effort(
    subagent_effort: Option<pa_types::ai::SubagentEffort>,
    refine_child: bool,
    settings: &pa_core::settings::SettingsManager,
) -> Option<pa_types::ai::SubagentEffort> {
    if refine_child {
        None
    } else {
        subagent_effort.or_else(|| settings.get_default_subagent_effort())
    }
}

#[cfg(test)]
mod semantic_edges_export_tests {
    use super::collect_and_fold_semantic_edges;
    use pa_core::session_engine::semantic_edges::{
        ChildCancelledReason, SemanticEdge, SemanticEdgeLedgerEvent, SEMANTIC_EDGES_LEDGER_FILENAME,
    };

    fn write_ledger(dir: &std::path::Path, events: &[SemanticEdgeLedgerEvent]) {
        std::fs::create_dir_all(dir).expect("create ledger dir");
        let body = events
            .iter()
            .map(|event| serde_json::to_string(event).expect("serialize ledger event"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(
            dir.join(SEMANTIC_EDGES_LEDGER_FILENAME),
            format!("{body}\n"),
        )
        .expect("write ledger");
    }

    #[test]
    fn export_walks_grandchildren_under_session_artifacts_and_retains_deleted_children() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let artifacts_root = tmp.path().join("session-artifacts");
        let root_dir = artifacts_root.join("root-sess");
        let child_live_dir = artifacts_root.join("root-sess").join("sub-live");
        let child_deleted_dir = artifacts_root.join("root-sess").join("sub-deleted");
        let grandchild_dir = artifacts_root
            .join("child-live-sess")
            .join("sub-grandchild");
        let great_grandchild_dir = artifacts_root
            .join("grandchild-sess")
            .join("sub-great-grandchild");
        // Non-child sibling artifact directory must be ignored cleanly.
        std::fs::create_dir_all(root_dir.join("harness")).expect("harness dir");

        let root_events = vec![
            SemanticEdgeLedgerEvent::SessionRegistered {
                session_id: "root-sess".to_string(),
                parent_session_id: None,
                spawned_by_request_id: None,
            },
            SemanticEdgeLedgerEvent::RequestStarted {
                request_id: "r1".to_string(),
                session_id: "root-sess".to_string(),
                compaction_id: None,
            },
            SemanticEdgeLedgerEvent::RequestFinished {
                request_id: "r1".to_string(),
            },
            SemanticEdgeLedgerEvent::RequestStarted {
                request_id: "r2".to_string(),
                session_id: "root-sess".to_string(),
                compaction_id: None,
            },
            SemanticEdgeLedgerEvent::RequestFinished {
                request_id: "r2".to_string(),
            },
            SemanticEdgeLedgerEvent::ChildCancelled {
                session_id: "root-sess".to_string(),
                child_session_id: "child-deleted-sess".to_string(),
                request_id: "r2".to_string(),
                reason: ChildCancelledReason::ParentDelete,
            },
        ];
        write_ledger(&root_dir, &root_events);

        write_ledger(
            &child_live_dir,
            &[
                SemanticEdgeLedgerEvent::SessionRegistered {
                    session_id: "child-live-sess".to_string(),
                    parent_session_id: Some("root-sess".to_string()),
                    spawned_by_request_id: Some("r1".to_string()),
                },
                SemanticEdgeLedgerEvent::RequestStarted {
                    request_id: "c1".to_string(),
                    session_id: "child-live-sess".to_string(),
                    compaction_id: None,
                },
                SemanticEdgeLedgerEvent::RequestFinished {
                    request_id: "c1".to_string(),
                },
            ],
        );

        write_ledger(
            &child_deleted_dir,
            &[
                SemanticEdgeLedgerEvent::SessionRegistered {
                    session_id: "child-deleted-sess".to_string(),
                    parent_session_id: Some("root-sess".to_string()),
                    spawned_by_request_id: Some("r1".to_string()),
                },
                SemanticEdgeLedgerEvent::RequestStarted {
                    request_id: "d1".to_string(),
                    session_id: "child-deleted-sess".to_string(),
                    compaction_id: None,
                },
                SemanticEdgeLedgerEvent::RequestFinished {
                    request_id: "d1".to_string(),
                },
                SemanticEdgeLedgerEvent::RequestStarted {
                    request_id: "d2".to_string(),
                    session_id: "child-deleted-sess".to_string(),
                    compaction_id: None,
                },
                SemanticEdgeLedgerEvent::RequestFinished {
                    request_id: "d2".to_string(),
                },
            ],
        );

        write_ledger(
            &grandchild_dir,
            &[
                SemanticEdgeLedgerEvent::SessionRegistered {
                    session_id: "grandchild-sess".to_string(),
                    parent_session_id: Some("child-live-sess".to_string()),
                    spawned_by_request_id: Some("c1".to_string()),
                },
                SemanticEdgeLedgerEvent::RequestStarted {
                    request_id: "g1".to_string(),
                    session_id: "grandchild-sess".to_string(),
                    compaction_id: None,
                },
                SemanticEdgeLedgerEvent::RequestFinished {
                    request_id: "g1".to_string(),
                },
            ],
        );

        write_ledger(
            &great_grandchild_dir,
            &[
                SemanticEdgeLedgerEvent::SessionRegistered {
                    session_id: "great-grandchild-sess".to_string(),
                    parent_session_id: Some("grandchild-sess".to_string()),
                    spawned_by_request_id: Some("g1".to_string()),
                },
                SemanticEdgeLedgerEvent::RequestStarted {
                    request_id: "gg1".to_string(),
                    session_id: "great-grandchild-sess".to_string(),
                    compaction_id: None,
                },
                SemanticEdgeLedgerEvent::RequestFinished {
                    request_id: "gg1".to_string(),
                },
            ],
        );

        // Pass only the live child via `child_roots` to prove both deleted
        // sibling discovery and multi-level grandchild discovery via
        // `session-artifacts/<session_id>/<child_id>`.
        let root_ledger = root_dir.join(SEMANTIC_EDGES_LEDGER_FILENAME);
        let edge_set = collect_and_fold_semantic_edges(
            Some(root_events),
            Some(root_ledger.as_path()),
            Some("root-sess".to_string()),
            &artifacts_root,
            vec![(child_live_dir, Some("child-live-sess".to_string()))],
        );

        for expected in [
            SemanticEdge {
                source_request_id: "r1".to_string(),
                target_request_id: "r2".to_string(),
                edge_type: "continuation".to_string(),
            },
            SemanticEdge {
                source_request_id: "r1".to_string(),
                target_request_id: "c1".to_string(),
                edge_type: "subagent_call".to_string(),
            },
            SemanticEdge {
                source_request_id: "r1".to_string(),
                target_request_id: "d1".to_string(),
                edge_type: "subagent_call".to_string(),
            },
            SemanticEdge {
                source_request_id: "d1".to_string(),
                target_request_id: "d2".to_string(),
                edge_type: "continuation".to_string(),
            },
            SemanticEdge {
                source_request_id: "r2".to_string(),
                target_request_id: "d2".to_string(),
                edge_type: "subagent_cancel".to_string(),
            },
            SemanticEdge {
                source_request_id: "c1".to_string(),
                target_request_id: "g1".to_string(),
                edge_type: "subagent_call".to_string(),
            },
            SemanticEdge {
                source_request_id: "g1".to_string(),
                target_request_id: "gg1".to_string(),
                edge_type: "subagent_call".to_string(),
            },
        ] {
            assert!(
                edge_set.edges.contains(&expected),
                "missing expected edge {expected:?} in {:?}",
                edge_set.edges
            );
        }
    }

    #[test]
    fn export_retains_deleted_no_session_temp_child_and_its_grandchildren() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let artifacts_root = tmp.path().join("session-artifacts");
        // In `--no-session` mode, a direct child lives outside `session-artifacts/<root>`
        // (e.g. a temp dir) and is only reachable via `child_roots` (live + deleted).
        let deleted_temp_child_dir = tmp.path().join("prime-agent-rlm-sub-temp");
        let grandchild_dir = artifacts_root.join("temp-child-sess").join("sub-gc");

        let root_events = vec![
            SemanticEdgeLedgerEvent::SessionRegistered {
                session_id: "ephemeral-root".to_string(),
                parent_session_id: None,
                spawned_by_request_id: None,
            },
            SemanticEdgeLedgerEvent::RequestStarted {
                request_id: "r1".to_string(),
                session_id: "ephemeral-root".to_string(),
                compaction_id: None,
            },
            SemanticEdgeLedgerEvent::RequestFinished {
                request_id: "r1".to_string(),
            },
            SemanticEdgeLedgerEvent::ChildCancelled {
                session_id: "ephemeral-root".to_string(),
                child_session_id: "temp-child-sess".to_string(),
                request_id: "r1".to_string(),
                reason: ChildCancelledReason::ParentDelete,
            },
        ];

        write_ledger(
            &deleted_temp_child_dir,
            &[
                SemanticEdgeLedgerEvent::SessionRegistered {
                    session_id: "temp-child-sess".to_string(),
                    parent_session_id: Some("ephemeral-root".to_string()),
                    spawned_by_request_id: Some("r1".to_string()),
                },
                SemanticEdgeLedgerEvent::RequestStarted {
                    request_id: "tc1".to_string(),
                    session_id: "temp-child-sess".to_string(),
                    compaction_id: None,
                },
                SemanticEdgeLedgerEvent::RequestFinished {
                    request_id: "tc1".to_string(),
                },
            ],
        );

        write_ledger(
            &grandchild_dir,
            &[
                SemanticEdgeLedgerEvent::SessionRegistered {
                    session_id: "gc-sess".to_string(),
                    parent_session_id: Some("temp-child-sess".to_string()),
                    spawned_by_request_id: Some("tc1".to_string()),
                },
                SemanticEdgeLedgerEvent::RequestStarted {
                    request_id: "gc1".to_string(),
                    session_id: "gc-sess".to_string(),
                    compaction_id: None,
                },
                SemanticEdgeLedgerEvent::RequestFinished {
                    request_id: "gc1".to_string(),
                },
            ],
        );

        let edge_set = collect_and_fold_semantic_edges(
            Some(root_events),
            None,
            Some("ephemeral-root".to_string()),
            &artifacts_root,
            vec![(deleted_temp_child_dir, Some("temp-child-sess".to_string()))],
        );

        for expected in [
            SemanticEdge {
                source_request_id: "r1".to_string(),
                target_request_id: "tc1".to_string(),
                edge_type: "subagent_call".to_string(),
            },
            SemanticEdge {
                source_request_id: "r1".to_string(),
                target_request_id: "tc1".to_string(),
                edge_type: "subagent_cancel".to_string(),
            },
            SemanticEdge {
                source_request_id: "tc1".to_string(),
                target_request_id: "gc1".to_string(),
                edge_type: "subagent_call".to_string(),
            },
        ] {
            assert!(
                edge_set.edges.contains(&expected),
                "missing expected edge {expected:?} in {:?}",
                edge_set.edges
            );
        }
    }
}

#[cfg(test)]
mod subagent_effort_resolution_tests {
    use super::resolve_session_subagent_effort;
    use crate::agent_engine::{AgentEngineConfig, AgentSessionEngine};
    use crate::engine::SessionEngine as _;
    use pa_core::settings::{Settings, SettingsManager};
    use pa_types::ai::SubagentEffort;
    use std::future::Future;
    use std::pin::Pin;
    use std::task::{Context, Poll, Waker};

    fn settings_with_default(effort: Option<SubagentEffort>) -> SettingsManager {
        SettingsManager::in_memory(&Settings {
            default_subagent_effort: effort,
            ..Settings::default()
        })
    }

    fn poll_once<F: Future + Unpin>(fut: &mut F) -> Poll<F::Output> {
        Pin::new(fut).poll(&mut Context::from_waker(Waker::noop()))
    }

    #[test]
    fn an_ordinary_session_falls_back_to_the_settings_default() {
        let settings = settings_with_default(Some(SubagentEffort::High));
        assert_eq!(
            resolve_session_subagent_effort(None, false, &settings),
            Some(SubagentEffort::High)
        );
        assert_eq!(
            resolve_session_subagent_effort(Some(SubagentEffort::Low), false, &settings),
            Some(SubagentEffort::Low)
        );
    }

    #[test]
    fn a_refinement_child_never_receives_the_settings_default() {
        let settings = settings_with_default(Some(SubagentEffort::High));
        assert_eq!(resolve_session_subagent_effort(None, true, &settings), None);
        // Even an explicitly carried effort is dropped: the refinement
        // prompt has no delegation layer.
        assert_eq!(
            resolve_session_subagent_effort(Some(SubagentEffort::High), true, &settings),
            None
        );
    }

    #[test]
    fn switch_subagent_effort_serializes_with_session_build_and_reload_lock() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent_dir = dir.path().join("agent");
        std::fs::create_dir_all(&agent_dir).unwrap();
        let engine = AgentSessionEngine::new(AgentEngineConfig {
            cwd: dir.path().to_path_buf(),
            agent_dir,
            provider: None,
            model: None,
            api_key: None,
            thinking: None,
            session_dir: None,
            session_file: None,
            faux_script: None,
            supervisor_link: None,
            telemetry_disabled: Some(true),
            cron_store: None,
            queued_steering_probe: None,
        })
        .expect("engine");

        let build_guard = engine.session_build.try_lock().unwrap();
        let mut switch = Box::pin(engine.switch_subagent_effort_async(SubagentEffort::High));
        assert!(
            poll_once(&mut switch).is_pending(),
            "switch_subagent_effort must wait for session_build"
        );
        assert_eq!(
            engine.effective_subagent_effort(),
            None,
            "switch_subagent_effort must wait for session_build before updating effort"
        );
        drop(build_guard);
        assert_eq!(poll_once(&mut switch), Poll::Ready(true));
        assert_eq!(
            engine.effective_subagent_effort(),
            Some(SubagentEffort::High)
        );

        let reload_guard = engine.reload_lock.try_lock().unwrap();
        let mut switch = Box::pin(engine.switch_subagent_effort_async(SubagentEffort::Low));
        assert!(
            poll_once(&mut switch).is_pending(),
            "switch_subagent_effort must wait for reload_lock"
        );
        assert!(
            engine.session_build.try_lock().is_err(),
            "session_build must be held while waiting on reload_lock"
        );
        assert_eq!(
            engine.effective_subagent_effort(),
            Some(SubagentEffort::High),
            "switch_subagent_effort must wait for reload_lock before updating effort"
        );
        drop(reload_guard);
        assert_eq!(poll_once(&mut switch), Poll::Ready(true));
        assert_eq!(
            engine.effective_subagent_effort(),
            Some(SubagentEffort::Low)
        );

        let session_guard = engine.session.try_lock().unwrap();
        let mut switch = Box::pin(engine.switch_subagent_effort_async(SubagentEffort::Medium));
        assert!(
            poll_once(&mut switch).is_pending(),
            "switch_subagent_effort must wait for session lookup"
        );
        assert_eq!(
            engine.effective_subagent_effort(),
            Some(SubagentEffort::Medium)
        );
        assert!(
            engine.session_build.try_lock().is_err(),
            "session_build must remain held across live-core lookup"
        );
        assert!(
            engine.reload_lock.try_lock().is_err(),
            "reload_lock must remain held across live-core lookup"
        );
        drop(session_guard);
        assert_eq!(poll_once(&mut switch), Poll::Ready(true));

        assert!(engine.switch_subagent_effort(SubagentEffort::Off));
        assert_eq!(
            engine.effective_subagent_effort(),
            Some(SubagentEffort::Off)
        );
    }
}
