//! The model-turn runner: the streaming run over the built session agent,
//! the retry/failover policy application, and the quota-park mid-run arm.
use super::{
    aborted_message, drop_trailing_assistant, json_round_trip, map_thinking_level,
    retry_event_to_engine_event, AgentSessionEngine, EmptyReplyCompactionRun, EngineEvent,
    ProviderTarget, StopReason, TurnAdmission, TurnOnce, TurnPrompt, TurnResult,
};

impl AgentSessionEngine {
    /// Drive one admitted prompt through the retry-driver model loop and
    /// emit the turn outcome (provider-failure retries + final-row
    /// surfacing). The trailing `Done` is owned by the caller.
    pub(super) fn run_model_turn(
        &self,
        admission: TurnAdmission,
        prompt: &TurnPrompt,
        boundary_passed: &std::sync::Arc<std::sync::atomic::AtomicBool>,
        aborted: &dyn Fn() -> bool,
        emit: &mut dyn FnMut(EngineEvent) -> bool,
    ) -> TurnResult {
        /// What a failover episode restores on settle: the armed image route
        /// (re-read from its slot), or the captured session model.
        #[derive(Clone)]
        enum FailoverPrimary {
            Routed,
            Session(Box<SessionPrimary>),
        }
        #[derive(Clone)]
        struct SessionPrimary {
            model: pa_types::ai::Model,
            thinking_level: pa_agent::types::ThinkingLevel,
            generation: u64,
            session_restored: bool,
        }
        let turn_model_generation = self
            .model_switch_generation
            .load(std::sync::atomic::Ordering::SeqCst);
        let model = match self.resolve_model() {
            Ok(model) => model,
            Err(error) => {
                return TurnResult::Error {
                    error: error.to_string(),
                    assistant: None,
                };
            }
        };
        if let Some(warning) = self.unshown_model_resolution_warning() {
            let row = pa_core::session_engine::model_resolution_notice::notice_message(&warning);
            if !emit(EngineEvent::CustomMessage(
                crate::session_commands::custom_message_value(&row),
            )) {
                return TurnResult::Aborted;
            }
            self.mark_model_resolution_warning_shown(warning);
        }
        // The preflight validates the model SERVING the run: a model whose
        // provider has no configured credential fails the run before the
        // provider request, with the login-guidance message — a routed
        // image-model episode authenticates its own image model.
        let preflight_model = self
            .armed_image_route()
            .map_or_else(|| model.clone(), |route| route.target.model);
        if self.config.faux_script.is_none()
            && self
                .selection_api_key_for(&preflight_model.provider)
                .is_none()
        {
            let auth = pa_core::auth::AuthStorage::create(&self.config.agent_dir);
            let registry = pa_core::models::ModelRegistry::create(
                auth,
                self.config.agent_dir.join("models.json"),
            );
            if !registry.has_configured_auth(&preflight_model) {
                let uses_oauth = registry
                    .auth
                    .get_all()
                    .credential(&preflight_model.provider)
                    .is_some_and(|credential| {
                        matches!(credential, pa_core::auth::AuthCredential::Oauth { .. })
                    });
                let message = if uses_oauth {
                    format!(
                        "Authentication failed for \"{}\". Credentials may have expired or network is unavailable.\n\nRun /login to update credentials.",
                        preflight_model.provider
                    )
                } else {
                    format!(
                        "No API key found for {}.\n\nUse /login to log into a provider via OAuth or API key. See:\n  {}",
                        preflight_model.provider,
                        pa_core::packages::readme_path().display(),
                    )
                };
                return TurnResult::Error {
                    error: message,
                    assistant: None,
                };
            }
        }
        let agent = match self.session_agent(&model) {
            Ok(agent) => agent,
            Err(error) => {
                return TurnResult::Error {
                    error: format!("{error:#}"),
                    assistant: None,
                };
            }
        };
        // The delivery's cancel flag is consulted at the admission, before
        // the agent run registers: an abort landing in the [pickup,
        // registration] window is otherwise lost. Delivery-scoped by
        // construction.
        if aborted() {
            return TurnResult::Aborted;
        }
        // A routed image-model episode applies its override BEFORE the
        // first provider call: the serving target swaps to the image
        // model (the agent state itself never swaps — per-run, like TS).
        self.apply_armed_image_route(&agent);
        let policy = self.retry_policy();
        let failover_policy = self.failover_policy();
        // A routed episode serves (and fails over within) the ROUTED
        // model: the candidate chain derives from the serving model and keeps
        // only image-capable provider entries.
        let candidates = match self.armed_image_route() {
            Some(route) => self
                .failover_candidates(&route.target.model)
                .into_iter()
                .filter(|candidate| candidate.input.contains(&pa_types::ai::ModelInput::Image))
                .collect(),
            None => self.failover_candidates(&model),
        };
        // The pa-core retry driver owns the attempt loop; this engine
        // owns one turn. The single `emit` reference is handed through
        // a RefCell slot to whichever closure is currently running.
        let emit_cell = std::cell::RefCell::new(emit);
        // The overflow compact-and-retry re-issues the loop without a new
        // user message, so its turn starts as a continuation (TS
        // `agent.continue()`); ordinary turns start fresh.
        let first_attempt = std::cell::Cell::new(matches!(admission, TurnAdmission::FreshPrompt));
        // Failover switch/restore re-bind the live agent's model, append
        // the model-change row, and re-bind the turn-boundary model facts
        // (`model.info` follows the session model). The first successful
        // backup response restores session state before tools, like TS; the
        // captured run still serves backup traffic until it settles.
        let core = {
            let guard = self.session.blocking_lock();
            guard.as_ref().cloned()
        };
        let persistence = core.as_ref().map(|core| core.session.shared_persistence());
        // Retry/failover adoption telemetry (TS `auto_retry_start` counting):
        // retries increment `retry_count`, provider switches `failover_count`.
        // The semantic-edge recorder rides the same snapshot (TS
        // `prepareTurnRetry` / `clearTurnRetry` ride the retry events: the
        // parked id makes the retried call reuse the failed attempt's
        // idempotency key).
        let (telemetry, semantic_edges) = {
            let guard = self.session.blocking_lock();
            (
                guard.as_deref().and_then(|engine| engine.telemetry.clone()),
                guard
                    .as_deref()
                    .and_then(|engine| engine.session.semantic_edges()),
            )
        };
        // The failover-captured primary target state (TS `_backupModel`):
        // Session state restores at successful message_end; request auth
        // stays on the backup until the active run settles.
        let primary_state = std::sync::Arc::new(std::sync::Mutex::new(None::<FailoverPrimary>));
        let pending_model_changes = std::sync::Arc::new(std::sync::Mutex::new(Vec::<(
            u64,
            pa_types::session::ModelChangeEntry,
        )>::new()));
        // The quota-park seam (TS #2375): the retry chain consults the
        // engine at its give-up; a quota failure whose reset exceeds
        // the wait cap parks the session. The weak self keeps the
        // callback `'static`.
        let quota_parked_flag = std::sync::Arc::clone(&self.quota_parked_this_run);
        let engine_weak = self
            .self_weak
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        // The auth-retry seam: refresh the rejected credential before the retry.
        let recovery_engine = engine_weak.clone();
        let auth_recovery: Option<pa_core::session_engine::auto_retry::AuthRecoveryCallback> =
            Some(&mut move |message| {
                let engine = recovery_engine.as_ref().and_then(std::sync::Weak::upgrade);
                let provider = message.provider.clone();
                let error = message.error_message.clone().unwrap_or_default();
                Box::pin(async move {
                    use pa_core::session_engine::auto_retry::AuthRecovery;
                    let Some(engine) = engine else {
                        return AuthRecovery::Retry;
                    };
                    tokio::task::spawn_blocking(move || {
                        engine.recover_rejected_request_auth(&provider, &error)
                    })
                    .await
                    .unwrap_or(AuthRecovery::Retry)
                })
            });
        let park: Option<pa_core::session_engine::provider_park::ParkDecisionCallback> =
            Some(&mut move |message, abort| {
                let engine_weak = engine_weak.clone();
                let abort = abort.to_string();
                let quota_parked_flag = std::sync::Arc::clone(&quota_parked_flag);
                Box::pin(async move {
                    let engine = engine_weak.as_ref().and_then(std::sync::Weak::upgrade)?;
                    let outcome = engine.park_for_quota_reset(&message, &abort).await;
                    if outcome.is_some() {
                        quota_parked_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                    outcome
                })
            });
        let overflow_window = match self.armed_image_route() {
            Some(route) => route.target.model.context_window,
            None => model.context_window,
        };
        // A final clean-stop reply with no visible text where an answer is
        // owed becomes a retryable failure for the retry driver. Replies cut
        // off at the output limit (`StopReason::Length`) settle cleanly with
        // their own stop reason. Custom-row turns (harness notices, agent
        // messages) owe no answer: silence acknowledges them.
        let owes_answer = matches!(prompt, TurnPrompt::User { .. });
        // The empty-reply recovery state (operator directive 2026-12-06):
        // the context size of the latest reply when it was an empty one
        // (the compaction arm below reads it before the retry re-issues
        // the turn), and whether this turn's retry cycle already spent
        // its one compaction pass. Shared with the retry driver's
        // re-invoked attempt closure on this single thread, hence the Rc.
        let empty_reply_context = std::rc::Rc::new(std::cell::Cell::new(None::<u64>));
        let empty_reply_compacted = std::rc::Rc::new(std::cell::Cell::new(false));
        let settle_context_slot = std::rc::Rc::clone(&empty_reply_context);
        let settle = std::rc::Rc::new(move |assistant: pa_agent::types::AssistantMessage| {
            use pa_core::session_engine::provider_retry::{
                incomplete_reply_failure, incomplete_reply_reason,
            };
            if let Some(reason) = incomplete_reply_reason(&assistant, owes_answer, overflow_window)
            {
                // The failed reply's context size decides the empty-reply
                // compaction pass below (TS `calculateContextTokens` over
                // the reply's usage).
                settle_context_slot.set(Some(pa_types::usage::calculate_context_tokens(
                    &serde_json::to_value(&assistant.usage).unwrap_or_default(),
                )));
                incomplete_reply_failure(assistant, reason)
            } else {
                settle_context_slot.set(None);
                assistant
            }
        });
        let restore_subscription = self.runtime.block_on(async {
            // Awaited before tool execution. The agent loop has already
            // captured its serving model, so restoring session state here
            // does not redirect the remaining backup provider requests.
            let primary_state = primary_state.clone();
            let pending_model_changes = pending_model_changes.clone();
            let model_switch_generation = std::sync::Arc::clone(&self.model_switch_generation);
            let reload_lock = std::sync::Arc::clone(&self.reload_lock);
            let agent_weak = std::sync::Arc::downgrade(&agent);
            let core = core.clone();
            let persistence = persistence.clone();
            agent
                .subscribe(move |event, _signal| {
                    let primary_state = primary_state.clone();
                    let pending_model_changes = pending_model_changes.clone();
                    let model_switch_generation = std::sync::Arc::clone(&model_switch_generation);
                    let reload_lock = std::sync::Arc::clone(&reload_lock);
                    let agent_weak = agent_weak.clone();
                    let core = core.clone();
                    let persistence = persistence.clone();
                    Box::pin(async move {
                        let pa_agent::types::AgentEvent::MessageEnd {
                            message:
                                pa_agent::types::AgentMessage::Standard(
                                    pa_agent::types::Message::Assistant(assistant),
                                ),
                        } = event
                        else {
                            return Ok(());
                        };
                        if matches!(
                            assistant.stop_reason,
                            StopReason::Error | StopReason::Aborted
                        ) {
                            return Ok(());
                        }
                        let needs_restore = primary_state
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .as_ref()
                            .is_some_and(|primary| match primary {
                                FailoverPrimary::Session(session) => !session.session_restored,
                                FailoverPrimary::Routed => false,
                            });
                        if !needs_restore {
                            return Ok(());
                        }
                        // Hold `reload_lock` across the generation check and
                        // every session-model write so a concurrent
                        // `switch_model` cannot race past the fence.
                        let _reload_serialized = reload_lock.lock().await;
                        let primary = primary_state
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .clone();
                        let Some(FailoverPrimary::Session(primary)) = primary else {
                            return Ok(());
                        };
                        if primary.session_restored
                            || model_switch_generation.load(std::sync::atomic::Ordering::SeqCst)
                                != primary.generation
                        {
                            return Ok(());
                        }
                        let Some(agent) = agent_weak.upgrade() else {
                            return Ok(());
                        };
                        let model = json_round_trip(&primary.model)
                            .ok_or_else(|| anyhow::anyhow!("model conversion failed"))?;
                        agent
                            .set_model_and_thinking_level(model, primary.thinking_level)
                            .await;
                        if let Some(core) = core {
                            core.update_model_facts(&primary.model).await;
                        }
                        if let Some(persistence) = persistence {
                            persistence
                                .lock()
                                .await
                                .append_model_change(&primary.model.provider, &primary.model.id)?;
                        }
                        // The later run_once subscriber forwards this after the
                        // assistant row and before tool execution, matching TS.
                        pending_model_changes
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .push((
                                primary.generation,
                                pa_types::session::ModelChangeEntry {
                                    provider: primary.model.provider.clone(),
                                    model_id: primary.model.id.clone(),
                                },
                            ));
                        if let Some(FailoverPrimary::Session(primary)) = primary_state
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .as_mut()
                        {
                            primary.session_restored = true;
                        }
                        Ok(())
                    })
                })
                .await
        });
        let restore_primary = || {
            let emit_cell = &emit_cell;
            let primary_state = primary_state.clone();
            let agent = agent.clone();
            let persistence = persistence.clone();
            let core = core.clone();
            async move {
                if primary_state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .is_none()
                {
                    return Ok(None);
                }
                let (restored, emit_entry) = {
                    // Serialize the generation check and every session-model
                    // restore write (`provider_target`, live agent model and
                    // thinking level, turn-boundary model facts, and in-memory
                    // persistence) under `reload_lock` with `switch_model`,
                    // failover `switch`, and image-route swaps.
                    let _reload_serialized = self.reload_lock.lock().await;
                    let primary = primary_state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone();
                    let SessionPrimary {
                        model: primary_model,
                        thinking_level,
                        generation,
                        session_restored,
                    } = match primary {
                        None => return Ok(None),
                        Some(FailoverPrimary::Routed) => {
                            let restored_route = self.restore_armed_route_target(&agent);
                            return Ok(restored_route.map(|route| {
                                format!("{}/{}", route.target.model.provider, route.target.model.id)
                            }));
                        }
                        Some(FailoverPrimary::Session(primary)) => *primary,
                    };
                    // A user `set_model` after the failover snapshot owns the
                    // session model: do not overwrite their selection on settle.
                    if self
                        .model_switch_generation
                        .load(std::sync::atomic::Ordering::SeqCst)
                        != generation
                    {
                        return Ok(None);
                    }
                    let agent_model = if session_restored {
                        None
                    } else {
                        Some(
                            json_round_trip(&primary_model)
                                .ok_or_else(|| anyhow::anyhow!("model conversion failed"))?,
                        )
                    };
                    // The restored target carries the model and the tier: the
                    // daemon's stream re-resolves request auth per provider
                    // call, so the slot's auth half is write-only here.
                    let target = self.restored_primary_target(&primary_model);
                    *self.provider_target.write().expect("provider target lock") = Some(target);
                    if let Some(agent_model) = agent_model {
                        agent
                            .set_model_and_thinking_level(agent_model, thinking_level)
                            .await;
                        if let Some(core) = &core {
                            core.update_model_facts(&primary_model).await;
                        }
                        if let Some(persistence) = persistence {
                            persistence
                                .lock()
                                .await
                                .append_model_change(&primary_model.provider, &primary_model.id)?;
                        }
                        if let Some(FailoverPrimary::Session(primary)) = primary_state
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .as_mut()
                        {
                            primary.session_restored = true;
                        }
                    }
                    let emit_entry = (!session_restored).then(|| {
                        (
                            generation,
                            pa_types::session::ModelChangeEntry {
                                provider: primary_model.provider.clone(),
                                model_id: primary_model.id.clone(),
                            },
                        )
                    });
                    (
                        format!("{}/{}", primary_model.provider, primary_model.id),
                        emit_entry,
                    )
                };
                if let Some((emit_generation, entry)) = emit_entry {
                    if self
                        .model_switch_generation
                        .load(std::sync::atomic::Ordering::SeqCst)
                        == emit_generation
                        && !(emit_cell.borrow_mut())(EngineEvent::ModelChange(entry))
                    {
                        anyhow::bail!("Model restoration persistence was cancelled");
                    }
                }
                Ok(Some(restored))
            }
        };
        let result = self.runtime.block_on(
            pa_core::session_engine::provider_failover::run_turn_with_provider_failover(
                &policy,
                &failover_policy,
                &candidates,
                overflow_window,
                None,
                || {
                    let mut emit = emit_cell.borrow_mut();
                    let first = first_attempt.get();
                    first_attempt.set(false);
                    let agent = agent.clone();
                    let prompt = prompt.clone();
                    let model = model.clone();
                    let settle = std::rc::Rc::clone(&settle);
                    let empty_reply_context = std::rc::Rc::clone(&empty_reply_context);
                    let empty_reply_compacted = std::rc::Rc::clone(&empty_reply_compacted);
                    let pending_model_changes = pending_model_changes.clone();
                    async move {
                        // A retry re-issues the failed turn: the failed
                        // assistant message leaves the loop context first
                        // (TS `messages.slice(0, -1)`), then `continue`.
                        if !first {
                            drop_trailing_assistant(&agent).await;
                            // An empty reply on a heavily loaded context
                            // gets ONE compaction pass before the retry
                            // re-issues the turn (operator directive
                            // 2026-12-06): a bloated session recovers
                            // instead of silently dropping to idle. A skip
                            // or failure falls through to the ordinary
                            // retry; at most one pass per turn.
                            if let Some(context_tokens) = empty_reply_context.take() {
                                if !empty_reply_compacted.get()
                                    && pa_core::session_engine::provider_retry::empty_reply_compaction_due(context_tokens, overflow_window)
                                {
                                    empty_reply_compacted.set(true);
                                    let outcome = tokio::task::block_in_place(|| {
                                        self.run_empty_reply_compaction(&mut **emit)
                                    });
                                    if matches!(outcome, EmptyReplyCompactionRun::Cancelled) {
                                        return Ok(aborted_message(&model));
                                    }
                                }
                            }
                        }
                        let mut admit_prompt = first;
                        loop {
                            let assistant = match self
                                .run_turn_once(
                                    &agent,
                                    &prompt,
                                    admit_prompt,
                                    boundary_passed,
                                    &pending_model_changes,
                                    aborted,
                                    &mut **emit,
                                )
                                .await
                            {
                                Ok(TurnOnce::Message { assistant }) => *assistant,
                                Ok(TurnOnce::None) => {
                                    return Err(anyhow::anyhow!("No response produced."));
                                }
                                Ok(TurnOnce::Aborted) => return Ok(aborted_message(&model)),
                                Err(error) => return Err(error),
                            };
                            if !self
                                .threshold_yielded
                                .swap(false, std::sync::atomic::Ordering::SeqCst)
                            {
                                return Ok(settle(assistant));
                            }
                            // Requested boundaries stay owned by run_turns; consuming one here
                            // would lose its explicit stop and goal-continuation semantics.
                            let core = self.session.lock().await.clone();
                            let pending = match core {
                                Some(core) => {
                                    core.turn_boundary.compaction_scheduled().await
                                        || core.turn_boundary.refine_pending().await
                                }
                                None => false,
                            };
                            if aborted() {
                                return Ok(aborted_message(&model));
                            }
                            if pending
                                || self
                                    .config
                                    .queued_steering_probe
                                    .as_ref()
                                    .is_some_and(|probe| probe())
                            {
                                return Ok(settle(assistant));
                            }
                            if aborted() {
                                return Ok(aborted_message(&model));
                            }
                            // Keep the retry/failover episode alive across this artificial
                            // yield. The engine owns a multi-thread runtime; the synchronous
                            // compaction boundary may re-enter it without holding async locks.
                            let outcome = tokio::task::block_in_place(|| {
                                self.run_auto_compaction(&mut **emit)
                            });
                            self.threshold_checks_enabled.store(
                                outcome.continues_threshold_checks(),
                                std::sync::atomic::Ordering::SeqCst,
                            );
                            if outcome == crate::auto_compaction::AutoCompactionRun::Cancelled
                                || aborted()
                            {
                                return Ok(aborted_message(&model));
                            }
                            if self
                                .config
                                .queued_steering_probe
                                .as_ref()
                                .is_some_and(|probe| probe())
                            {
                                return Ok(settle(assistant));
                            }
                            // Continue the tool run without dropping its successful assistant
                            // or inserting another copy of the admitted user prompt.
                            admit_prompt = false;
                        }
                    }
                },
                |event| {
                    let mut emit = emit_cell.borrow_mut();
                    let telemetry = telemetry.clone();
                    let semantic_edges = semantic_edges.clone();
                    async move {
                        // TS parks the id at `auto_retry_start` and clears
                        // it at the settle (`_resolveRetry`), so a
                        // body-identical retry reuses the failed
                        // attempt's id; the parked id lives until the
                        // next turn mints over it otherwise.
                        if let Some(recorder) = &semantic_edges {
                            match &event {
                                pa_core::session_engine::auto_retry::AutoRetryEvent::Start {
                                    ..
                                } => recorder.prepare_turn_retry(),
                                pa_core::session_engine::auto_retry::AutoRetryEvent::End {
                                    ..
                                } => {
                                    recorder.clear_turn_retry();
                                }
                            }
                        }
                        if let Some(telemetry) = &telemetry {
                            // One retry event in, one telemetry seam out.
                            telemetry.note_auto_retry_event(&event);
                        }
                        let engine_event = retry_event_to_engine_event(event);
                        if !emit(engine_event) {
                            anyhow::bail!("emit cancelled");
                        }
                        Ok(())
                    }
                },
                |delay| {
                    async move {
                        // Abort-aware wait: the cancel flag stops the retry sleep early (TS
                        // `_retryAbortController`).
                        let deadline = tokio::time::Instant::now() + delay;
                        loop {
                            if aborted() {
                                return false;
                            }
                            if tokio::time::Instant::now() >= deadline {
                                return true;
                            }
                            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                        }
                    }
                },
                |next: &pa_types::ai::Model| {
                    let emit_cell = &emit_cell;
                    let agent = agent.clone();
                    let persistence = persistence.clone();
                    let core = core.clone();
                    let primary_state = primary_state.clone();
                    let turn_start_model = model.clone();
                    let next = next.clone();
                    async move {
                        // The stream's provider target and session model follow
                        // the switch under `reload_lock`, serialized with
                        // `switch_model` and failover restore.
                        let switch_generation = {
                            let _reload_serialized = self.reload_lock.lock().await;
                            // Clamp the level to the switched-to model (TS
                            // `clampThinkingLevel`); the primary restores with
                            // the primary.
                            let effective_thinking = self.effective_thinking();
                            let clamped =
                                pa_ai::models::clamp_thinking_level(&next, effective_thinking);
                            let current_generation = self
                                .model_switch_generation
                                .load(std::sync::atomic::Ordering::SeqCst);
                            if self.install_armed_route_failover_target(&next, &agent, clamped)? {
                                primary_state
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                                    .get_or_insert(FailoverPrimary::Routed);
                                None
                            } else {
                                let agent_model = json_round_trip(&next)
                                    .ok_or_else(|| anyhow::anyhow!("model conversion failed"))?;
                                {
                                    let mut primary = primary_state
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                                    // Capture the primary state once (TS `_backupModel`),
                                    // or refresh it if the user ran `set_model` since the
                                    // last snapshot.
                                    let needs_capture = !matches!(
                                        primary.as_ref(),
                                        Some(FailoverPrimary::Session(existing))
                                            if existing.generation == current_generation
                                    );
                                    if needs_capture {
                                        let captured_model =
                                            if current_generation == turn_model_generation {
                                                turn_start_model.clone()
                                            } else {
                                                self.resolve_model()
                                                    .unwrap_or_else(|_| turn_start_model.clone())
                                            };
                                        *primary = Some(FailoverPrimary::Session(Box::new(
                                            SessionPrimary {
                                                model: captured_model,
                                                thinking_level: map_thinking_level(
                                                    effective_thinking,
                                                ),
                                                generation: current_generation,
                                                session_restored: false,
                                            },
                                        )));
                                    } else if let Some(FailoverPrimary::Session(primary)) =
                                        primary.as_mut()
                                    {
                                        primary.session_restored = false;
                                    }
                                }
                                // The daemon's stream re-resolves
                                // request auth per provider call: the
                                // slot's auth half is write-only here.
                                *self.provider_target.write().expect("provider target lock") =
                                    Some(ProviderTarget {
                                        service_tier: *self
                                            .service_tier
                                            .read()
                                            .expect("service tier lock"),
                                        api_key: None,
                                        model: next.clone(),
                                        headers: None,
                                    });
                                agent
                                    .set_model_and_thinking_level(
                                        agent_model,
                                        map_thinking_level(clamped),
                                    )
                                    .await;
                                if let Some(core) = &core {
                                    core.update_model_facts(&next).await;
                                }
                                if let Some(persistence) = persistence {
                                    let mut session = persistence.lock().await;
                                    session.append_model_change(&next.provider, &next.id)?;
                                }
                                Some(current_generation)
                            }
                        };
                        let Some(switch_generation) = switch_generation else {
                            return Ok(());
                        };
                        if self
                            .model_switch_generation
                            .load(std::sync::atomic::Ordering::SeqCst)
                            == switch_generation
                            && !(emit_cell.borrow_mut())(EngineEvent::ModelChange(
                                pa_types::session::ModelChangeEntry {
                                    provider: next.provider.clone(),
                                    model_id: next.id.clone(),
                                },
                            ))
                        {
                            anyhow::bail!("Model switch persistence was cancelled");
                        }
                        Ok(())
                    }
                },
                &restore_primary,
                park,
                auth_recovery,
            ),
        );
        self.runtime.block_on(restore_subscription.unsubscribe());
        // A failing awaited listener (including a failed model-change
        // append) exits the retry driver before its normal restore callback.
        // Always restore the transport as well, while preserving both errors.
        let result = match result {
            Err(error) => match self.runtime.block_on(restore_primary()) {
                Ok(_) => Err(error),
                Err(cleanup) => Err(anyhow::anyhow!(
                    "{error:#}; primary restoration also failed: {cleanup:#}"
                )),
            },
            Ok(message) => Ok(message),
        };
        match result {
            Ok(message) => match message.stop_reason {
                // The failure already reached the transcript as the final
                // assistant message; the turn error still travels to
                // headless callers through the turn result.
                StopReason::Error => TurnResult::Error {
                    error: message
                        .error_message
                        .clone()
                        .filter(|error| !error.is_empty())
                        .unwrap_or_else(|| "Assistant response failed".to_string()),
                    assistant: Some(Box::new(message)),
                },
                StopReason::Aborted => TurnResult::Aborted,
                _ => TurnResult::Message(Box::new(message)),
            },
            Err(error) => TurnResult::Error {
                error: error.to_string(),
                assistant: None,
            },
        }
    }
}
