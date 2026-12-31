use super::*;

impl AgentSessionEngine {
    fn board_post_hook(&self) -> Option<pa_core::session_engine::swarm_board::BoardPostHook> {
        let config = self.config.supervisor_link.as_ref()?;
        let controller = Arc::new(LinkAgentMessageController::new(
            Arc::clone(&self.link),
            config.active_session_id.clone(),
            config.worker_token.clone(),
            Arc::clone(&self.own_summary),
            self.children.clone(),
        ));
        Some(crate::board_mentions::worker_board_post_hook(
            controller,
            Arc::clone(&self.own_summary),
            config.active_session_id.clone(),
        ))
    }

    /// Kernel host-request handlers for messaging and observation,
    /// routed through the supervisor link. `None` outside a daemon worker.
    fn extra_host_handlers(&self) -> Option<HostRequestHandlers> {
        let config = self.config.supervisor_link.as_ref()?;
        let sender = Arc::new(LinkAgentMessageController::new(
            Arc::clone(&self.link),
            config.active_session_id.clone(),
            config.worker_token.clone(),
            Arc::clone(&self.own_summary),
            self.children.clone(),
        ));
        let observer = Arc::new(LinkAgentObserveController::new(
            Arc::clone(&self.link),
            config.active_session_id.clone(),
            Arc::clone(&self.own_summary),
            self.children.clone(),
        ));
        let mut handlers = HostRequestHandlers::default();
        register_agent_message_host_handlers(sender, &mut handlers);
        register_agent_observe_host_handlers(observer, &mut handlers);
        self.register_kernel_notice_host_handlers(&mut handlers);
        Some(handlers)
    }

    /// The configured kernel cron wiring (the worker's shared store).
    pub(in crate::agent_engine) fn cron_wiring(
        &self,
    ) -> Option<pa_core::session_engine::runtime_wiring::KernelCronWiring> {
        self.config.cron_store.clone()
    }

    /// The kernel cron binding: the live active session id plus the
    /// durable id + file from the header. `None` outside a daemon worker.
    pub(in crate::agent_engine) fn kernel_cron_binding(
        &self,
    ) -> Option<pa_core::session_engine::runtime_wiring::KernelCronBinding> {
        let active_session_id = self
            .config
            .supervisor_link
            .as_ref()?
            .active_session_id
            .clone();
        let file = self
            .session_file
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()?;
        let header = pa_core::session::manager::read_session_header(&file)?;
        Some(pa_core::session_engine::runtime_wiring::KernelCronBinding {
            active_session_id,
            session_id: header.id,
            session_file: file.display().to_string(),
            cwd: self.cwd().display().to_string(),
        })
    }

    pub(super) async fn build_session(&self, model: &Model) -> anyhow::Result<CoreSessionEngine> {
        let agent_model =
            json_round_trip(model).ok_or_else(|| anyhow::anyhow!("model conversion failed"))?;
        // The live queue-delivery modes: read under a scoped lock (a std
        // guard must never ride the awaits below).
        let (steering_mode, follow_up_mode) = {
            let delivery_modes = self.queue_modes.lock().expect("queue modes");
            (
                delivery_modes.0.as_deref().and_then(Self::queue_mode),
                delivery_modes.1.as_deref().and_then(Self::queue_mode),
            )
        };
        let create_resources = self
            .create_resources
            .read()
            .expect("create resources lock")
            .clone();

        // The session's stream reads its target from the live slot:
        // `set_model` swaps it so the built session follows without a
        // rebuild, and the live-auth resolver overlays fresh request auth
        // from the credential store on every provider call (the TS
        // streamFn's per-call `getApiKeyAndHeaders`): a `/login` from
        // another process or an OAuth refresh at expiry serves the next
        // request without a restart. A resolution for a dead engine (the
        // session torn down) fails the call with the resolution error —
        // no stale captured pair ever streams.
        self.rebuild_request_auth_registry();
        let live_auth = {
            let weak = self
                .self_weak
                .lock()
                .expect("engine self-weak lock")
                .clone();
            std::sync::Arc::new(move |model: &Model| {
                let Some(engine) = weak.as_ref().and_then(std::sync::Weak::upgrade) else {
                    return pa_core::models::ResolvedRequestAuth::default();
                };
                engine.resolve_request_auth(model)
            })
        };
        // The `transport` setting reaches every request that did not pin one:
        // side questions choose SSE explicitly and keep it, and `Auto` leaves
        // the choice to the provider. Compaction and summaries never reach
        // this stream; they call the provider directly over SSE.
        *self.transport.write().expect("transport lock") =
            pa_core::settings::SettingsManager::create(self.cwd(), &self.config.agent_dir)
                .get_transport();
        let inner_stream_fn = switchable_stream_fn_with_live_auth(
            std::sync::Arc::clone(&self.provider_target),
            live_auth,
        );
        let transport = std::sync::Arc::clone(&self.transport);
        let stream_fn: pa_agent::stream::StreamFn =
            std::sync::Arc::new(move |model, context, mut options| {
                let setting = transport
                    .read()
                    .expect("transport lock")
                    .provider_transport();
                if options.transport.is_none() && setting != pa_agent::types::Transport::Auto {
                    options.transport = Some(setting);
                }
                inner_stream_fn(model, context, options)
            });
        {
            // The build's slot install serializes with the other model-state
            // writers' fence (`set_model`, the failover switch and restore,
            // the image-route apply/clear).
            let _reload_serialized = self.reload_lock.lock().await;
            let mut target = self.provider_target.write().expect("provider target lock");
            // The daemon's only stream is the live-auth seam, which
            // re-resolves request auth on every provider call; the
            // slot's auth half is write-only here, so the build
            // installs the model and the service tier only.
            *target = Some(ProviderTarget {
                service_tier: *self.service_tier.read().expect("service tier lock"),
                api_key: None,
                model: model.clone(),
                headers: None,
            });
        }
        if let Some(session_dir) = &self.config.session_dir {
            std::fs::create_dir_all(session_dir)?;
        }
        let cwd = self.cwd();
        let session_file = self
            .session_file
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        // The session's agent inbox (the worker's notice sink routes
        // `bash.completed`/`factory.progress` into it; the kernel reads
        // it through `rlm.inbox.*`): the journal lives in the session's
        // own artifact dir — the same per-session dir the kernel state
        // and the harness state use — so a restart replays.
        let inbox_dir = session_file
            .as_deref()
            .and_then(pa_core::session_engine::harness_digest::session_artifact_dir_for_log);
        // A failed build leaves its published store behind: the next
        // attempt over the same journal reuses it instead of racing a
        // fresh open's compaction against its appends.
        let inbox = pa_core::session_engine::inbox::SessionInbox::open_or_reuse(
            self.inbox().as_ref(),
            inbox_dir.as_deref(),
        );
        if let Some(hook) = self.inbox_read_hook() {
            inbox.set_read_hook(hook);
        }
        self.set_inbox(std::sync::Arc::clone(&inbox));
        // The engine session stays non-persisted (the worker owns the
        // durable file); the configured session dir leads, the file's
        // parent is the fallback.
        let mut session_manager = match self
            .config
            .session_dir
            .as_deref()
            .or_else(|| session_file.as_deref().and_then(std::path::Path::parent))
        {
            Some(session_dir) => {
                pa_core::session::manager::SessionManager::in_memory_in_session_dir(
                    &cwd,
                    session_dir,
                )
            }
            None => pa_core::session::manager::SessionManager::in_memory(&cwd),
        };
        // The in-memory manager takes the durable file's header id, as TS's engine opened the
        // durable file: provider requests key prompt caching, Codex socket reuse, and session
        // headers on it, so it must survive a resume in a new worker, a replacement build, and
        // a daemon restart. A pathless session keeps the manager's own id.
        if let Some(header) = session_file
            .as_deref()
            .and_then(pa_core::session::manager::read_session_header)
        {
            session_manager.new_session(&pa_core::session::manager::NewSessionOptions {
                id: Some(header.id),
                ..Default::default()
            });
        }
        if let Some(board_path) = self
            .board_path
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        {
            session_manager.set_ephemeral_board_path(board_path);
        }
        if let Some(children) = &self.children {
            children.set_model(format!("{}/{}", model.provider, model.id));
        }
        // Session telemetry: the composition root is this worker; the
        // create's opt-out rides the engine config. Sinks resolve in
        // `build_client`.
        let telemetry = (self.config.telemetry_disabled != Some(true)).then(|| {
            let settings =
                pa_core::settings::SettingsManager::create(self.cwd(), &self.config.agent_dir);
            pa_core::session_engine::telemetry::TelemetryWiring {
                client: pa_core::session_engine::telemetry::build_client(
                    &settings,
                    &self.config.agent_dir,
                ),
                execution_mode: create_resources.execution_mode.clone(),
                now: None,
                telemetry_enabled: Some(
                    pa_core::session_engine::telemetry::telemetry_enabled_switch(
                        &self.cwd(),
                        &self.config.agent_dir,
                    ),
                ),
            }
        });
        // Bound before the awaited build: the purge-clone must not hold the lock guard across the
        // await.
        let queued_goal_context_purge = self
            .goal_queue_purge
            .lock()
            .expect("goal queue purge lock")
            .clone();
        let usage_store = self.usage_store.lock().expect("usage store lock").clone();
        let progress_note_emit = self
            .progress_note_emit
            .lock()
            .expect("progress note emit lock")
            .clone();
        // The kernel's last live background `bash()` handle settling
        // (or a mid-run teardown) retries the owed continuations. No
        // registered arc wires nothing.
        let on_background_work_settled = self
            .self_weak
            .lock()
            .expect("engine self weak lock")
            .clone()
            .map(|weak| {
                std::sync::Arc::new(move || {
                    if let Some(engine) = weak.upgrade() {
                        engine.retry_owed_goal_continuation();
                        engine.retry_owed_autonomous_continuation();
                        // The settle also changed the roster-visible
                        // background-work state (a bash job or detached
                        // cell finished): push a fresh summary so the
                        // TUI drops a stale "working" status when no
                        // wake turn follows the completion.
                        engine.fire_roster_push_hook();
                    }
                }) as pa_core::kernel::shared::BackgroundWorkSettledCallback
            });
        // The semantic-edge identity stamped by `configure_rlm_identity`
        // (the create's provenance): every build's recorder reopens the
        // same ledger, so a rebuild replays instead of re-registering.
        let semantic_edges = self
            .semantic_identity
            .lock()
            .expect("semantic identity lock")
            .clone();
        let on_late_sent_agent_message = self
            .late_agent_message_sink
            .lock()
            .expect("late agent message sink lock")
            .clone();
        let factory_contract = self
            .factory_contract
            .lock()
            .expect("factory contract lock")
            .clone();
        let subagent_effort = *self.subagent_effort.read().expect("subagent effort lock");
        pa_core::session_engine::engine::create_session(SessionEngineConfig {
            cell_wake: Some(std::sync::Arc::clone(&self.cell_wake)),
            on_background_cell: {
                let weak = self
                    .self_weak
                    .lock()
                    .expect("engine self weak lock")
                    .clone();
                weak.map(|weak| {
                    std::sync::Arc::new(
                        move |outcome: pa_core::kernel::shared::BackgroundCellOutcome| {
                            if let Some(engine) = weak.upgrade() {
                                engine.admit_background_cell_outcome(&outcome);
                            }
                        },
                    ) as pa_core::kernel::shared::BackgroundCellCallback
                })
            },
            on_late_sent_agent_message,
            semantic_edges,
            telemetry,
            cwd,
            // TS settings.imageModel routing: the daemon owns the routing;
            // the headless surfaces pass `None` to keep their own.
            image_model_router: None,
            agent_dir: self.config.agent_dir.clone(),
            mcp_manager: Some(std::sync::Arc::clone(&self.mcp)),
            model: Some(agent_model),
            thinking_level: Some(map_thinking_level(self.effective_thinking())),
            subagent_effort,
            stream_fn: Some(stream_fn),
            // Model tools: `python_repl` only; the engine adds the kernel-backed `python_repl` tool itself.
            tools: vec![],
            custom_system_prompt: create_resources.system_prompt,
            prompt_guidelines: create_resources.append_system_prompt,
            session_manager: Some(session_manager),
            extra_host_handlers: self.extra_host_handlers(),
            conversation_log_path: session_file,
            additional_skill_paths: create_resources.skills,
            additional_prompt_paths: create_resources.prompt_templates,
            extra_builtin_skill_overrides: vec![],
            rlm_subagent_host: self.children.clone().map(|children| {
                children as Arc<dyn pa_core::session_engine::rlm_host::RlmSubagentHost>
            }),
            inbox: Some(inbox),
            usage_store,
            progress_note_emit,
            board_post_hook: self.board_post_hook(),
            rlm_depth: Some(self.rlm_depth.load(std::sync::atomic::Ordering::Relaxed)),
            factory_child: self
                .factory_child
                .load(std::sync::atomic::Ordering::Relaxed),
            factory_contract,
            refine_child: self.refine_child.load(std::sync::atomic::Ordering::Relaxed),
            // The worker session runs under the daemon scheduler and its wake-ups.
            daemonless: false,
            model_info: Some(model.clone()),
            // Prewarm; the depth gate keeps subagent workers lazy.
            kernel_ready_gate: None,
            prewarm_ipython_kernel: Some(true),
            on_background_work_settled,
            bash_notice_wake: None,
            // The worker-installed purge withdraws queued minted continuations.
            queued_goal_context_purge,
            // The steering lane owns the stop hooks (a queued steer cuts the next turn).
            queued_steering_probe: self.config.queued_steering_probe.clone(),
            should_stop_after_turn: Some({
                let session = Arc::downgrade(&self.session);
                let target = Arc::clone(&self.provider_target);
                let yielded = Arc::clone(&self.threshold_yielded);
                let enabled = Arc::clone(&self.threshold_checks_enabled);
                Arc::new(move |context| {
                    let session = session.clone();
                    let target = Arc::clone(&target);
                    let yielded = Arc::clone(&yielded);
                    let enabled = Arc::clone(&enabled);
                    Box::pin(async move {
                        if context.tool_results.is_empty() || !enabled.load(Ordering::SeqCst) {
                            return Ok(false);
                        }
                        let Some(session) = session.upgrade() else {
                            return Ok(false);
                        };
                        let engine = session.lock().await.clone();
                        let Some(engine) = engine else {
                            return Ok(false);
                        };
                        // Capture the actual serving model before AgentEnd clears a routed override.
                        let model = target
                            .read()
                            .expect("provider target lock")
                            .as_ref()
                            .map(|target| target.model.clone());
                        let Some(model) = model else { return Ok(false) };
                        let agent = engine.session.agent();
                        let thinking = match agent.model_override() {
                            Some(route) => route.thinking_level,
                            None => agent.state().await.thinking_level,
                        };
                        let messages = context
                            .context
                            .messages
                            .iter()
                            .filter_map(|message| serde_json::to_value(message).ok())
                            .filter_map(|value| serde_json::from_value(value).ok())
                            .collect::<Vec<_>>();
                        let due = pa_core::session_engine::compaction::threshold_compaction_due(
                            &messages,
                            model.context_window,
                            pa_core::session_engine::compaction::request_output_budget(
                                &model,
                                pa_core::session_engine::provider_adapter::model_thinking_level(
                                    thinking,
                                ),
                            ),
                            &engine.session.compaction_settings(),
                        );
                        if due {
                            yielded.store(true, Ordering::SeqCst);
                        }
                        Ok(due)
                    })
                })
            }),
            // Seeded from settings at create; the live switch updates the slot ahead of any later
            // build.
            steering_mode,
            follow_up_mode,
            // The shared scheduled-jobs store with the identity the kernel binding needs; enriched
            // per build.
            cron_store: self.cron_wiring().map(|mut wiring| {
                wiring.binding = self.kernel_cron_binding().or(wiring.binding);
                wiring
            }),
        })
        .await
        .inspect(|engine| {
            // A queue-mode switch that landed mid-build wrote only the live slot: re-apply the
            // modes so the first build never serves a stale one.
            let (steering_mode, follow_up_mode) = {
                let delivery_modes = self.queue_modes.lock().expect("queue modes");
                (
                    delivery_modes.0.as_deref().and_then(Self::queue_mode),
                    delivery_modes.1.as_deref().and_then(Self::queue_mode),
                )
            };
            if let Some(mode) = steering_mode {
                engine.session.agent().set_steering_mode(mode);
            }
            if let Some(mode) = follow_up_mode {
                engine.session.agent().set_follow_up_mode(mode);
            }
        })
    }
}
