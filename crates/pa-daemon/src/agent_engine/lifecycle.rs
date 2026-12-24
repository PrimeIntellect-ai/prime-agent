//! The engine's lifecycle surface: the constructor and the session
//! build/adopt/retire cycle, the closed-state markers, the skill
//! expansion and session-command funnels, and the kernel host wiring.
use std::sync::atomic::Ordering;

use super::{
    execute_session_command, json_round_trip, map_thinking_level,
    register_agent_message_host_handlers, register_agent_observe_host_handlers,
    switchable_stream_fn_with_live_auth, AgentEngineConfig, AgentSessionEngine, Arc,
    CoreSessionEngine, EngineModelSelection, HostRequestHandlers, LinkAgentMessageController,
    LinkAgentObserveController, Model, OverflowRecovery, PromptContextBoundary, ProviderTarget,
    QuotaParkState, SessionCommandExecution, SessionCommandParams, SessionEngineConfig,
    SupervisorChildSessions, Value,
};
use crate::engine::SessionEngine as _;

/// The instruction the floor appends to a bare skill invocation: ask what
/// the user wants first, never an imperative to execute.
pub(crate) const BARE_SKILL_INVOCATION_INSTRUCTION: &str = "The user invoked this skill with no task text - ask what they want before executing any protocol inside it.";

impl AgentSessionEngine {
    /// Build the engine: the shared async runtime, the model selection
    /// (create config), the supervisor link, the children registry, and the
    /// MCP store.
    ///
    /// # Errors
    ///
    /// Returns an error when the multi-thread runtime cannot be built.
    ///
    /// # Panics
    ///
    /// The MCP closures here panic on a poisoned engine cwd lock.
    pub fn new(config: AgentEngineConfig) -> anyhow::Result<Self> {
        let runtime = crate::async_safe_runtime::AsyncSafeRuntime::new_multi_thread()?;
        let session_file = std::sync::Mutex::new(config.session_file.clone());
        let selection = EngineModelSelection {
            provider: config.provider.clone(),
            model: config.model.clone(),
            api_key: config.api_key.clone(),
            thinking: config.thinking,
        };
        let link = Arc::new(crate::supervisor_link::SupervisorLink::new(
            config
                .supervisor_link
                .as_ref()
                .map(|link_config| link_config.socket_path.clone())
                .unwrap_or_default(),
        ));
        let model_refusal_telemetry =
            std::sync::Arc::new(crate::model_allowlist::ModelRefusalTelemetry::new(
                config.agent_dir.clone(),
                config.telemetry_disabled == Some(true),
            ));
        let children = config.supervisor_link.as_ref().map(|link_config| {
            Arc::new(SupervisorChildSessions::new(
                Arc::clone(&link),
                config.agent_dir.clone(),
                link_config.active_session_id.clone(),
                std::sync::Arc::clone(&model_refusal_telemetry),
                link_config.worker_token.clone(),
            ))
        });
        let autonomous_driver = std::sync::RwLock::new(std::sync::Arc::new(
            pa_core::autonomous::ShellAutonomousDriver::new(config.cwd.clone()),
        )
            as std::sync::Arc<dyn pa_core::autonomous::AutonomousDriver>);
        let cwd = std::sync::Arc::new(std::sync::RwLock::new(config.cwd.clone()));
        // The ACP MCP store (auth storage construction is blocking, off the hot async paths).
        let agent_dir = config.agent_dir.clone();
        // Executable MCP settings and catalog sources are user/global only.
        // Re-read per resolve so refresh sees user changes without project overrides.
        let mcp_cwd = std::sync::Arc::clone(&cwd);
        let mcp_agent_dir = agent_dir.clone();
        let catalog_cwd = std::sync::Arc::clone(&cwd);
        let catalog_agent_dir = agent_dir.clone();
        let user_servers: pa_core::mcp::UserServersFn = std::sync::Arc::new(move || {
            // The live cwd slot, not the construction-time cwd: the rebind must reach the MCP
            // settings discovery.
            let mcp_cwd = mcp_cwd.read().expect("engine cwd lock").clone();
            let settings = pa_core::settings::SettingsManager::create(&mcp_cwd, &mcp_agent_dir);
            Some(
                settings
                    .global_settings()
                    .mcp_servers
                    .clone()
                    .unwrap_or_default()
                    .into_iter()
                    .filter_map(|(server, server_config)| {
                        serde_json::from_value(server_config)
                            .ok()
                            .map(|parsed| (server, parsed))
                    })
                    .collect::<std::collections::HashMap<String, pa_core::mcp::McpServerConfig>>(),
            )
        });
        let oauth_user_servers = std::sync::Arc::clone(&user_servers);
        let mcp = pa_core::mcp::McpManager::new(pa_core::mcp::McpManagerOptions {
            auth_storage: pa_core::auth::AuthStorage::create_with_oauth(
                &agent_dir,
                std::sync::Arc::new(pa_core::mcp::McpOAuth::new(oauth_user_servers)),
            ),
            get_user_servers: Box::new(move || user_servers()),
            begin_login: None,
            agent_dir: Some(agent_dir),
            get_catalog_sources: Some(Box::new(move || {
                // Declared local service-catalog sources, re-read per resolve.
                let catalog_cwd = catalog_cwd.read().expect("engine cwd lock").clone();
                let settings =
                    pa_core::settings::SettingsManager::create(&catalog_cwd, &catalog_agent_dir);
                settings
                    .global_settings()
                    .mcp_catalog_sources
                    .clone()
                    .unwrap_or_default()
            })),
            remote_source: None,
            probe_override: None,
        });
        // The kernel's `mcp.begin_login` host request: the worker runs the
        // OAuth login; wired before any session registers host handlers.
        let mcp = std::sync::Arc::new(std::sync::Mutex::new(mcp));
        crate::mcp_login::wire_worker_mcp_login(
            &mcp,
            std::sync::Arc::new(crate::mcp_login::WorkerMcpLoginUi::from_env()),
            std::sync::Arc::new(pa_core::mcp::ReqwestOAuthHttp::new()),
        );
        // Queue delivery modes arrive at create, so the engine starts
        // unseeded (None keeps the TS default "one-at-a-time").
        let queue_modes = std::sync::Mutex::new((None, None));
        let engine = Self {
            runtime,
            config,
            mcp,
            last_turn_error: std::sync::Mutex::new(None),
            late_agent_message_sink: std::sync::Mutex::new(None),
            goal_budget_crossed: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            goal_input_probe: std::sync::Mutex::new(None),
            goal_admission_sink: std::sync::Mutex::new(None),
            kernel_notice_sink: std::sync::Mutex::new(None),
            cell_wake: std::sync::Arc::new(pa_core::kernel::cell_wake::CellWake::new()),
            bash_consumed_sink: std::sync::Mutex::new(None),
            inbox: std::sync::Mutex::new(None),
            inbox_read_hook: std::sync::Mutex::new(None),
            inbox_router: std::sync::Arc::new(
                pa_core::session_engine::inbox::InboxRouter::default(),
            ),
            inbox_routing: std::sync::Mutex::default(),
            goal_queue_purge: std::sync::Mutex::new(None),
            background_skip_wake_armed: std::sync::atomic::AtomicBool::new(false),
            stale_goal_terminal_pending: std::sync::Mutex::new(None),
            turn_abort_notify: std::sync::Arc::new(tokio::sync::Notify::new()),
            queue_modes,
            registered_jobs_probe: std::sync::Mutex::new(None),
            session_file,
            board_path: std::sync::Mutex::new(None),
            selection: std::sync::RwLock::new(selection.clone()),
            restored_model: std::sync::Mutex::new(None),
            model_resolution_warning: std::sync::Mutex::default(),
            startup_is_continuing: std::sync::atomic::AtomicBool::new(false),
            initial_selection: std::sync::RwLock::new(selection),
            effective_thinking: std::sync::RwLock::new(None),
            subagent_effort: std::sync::RwLock::new(None),
            service_tier: std::sync::RwLock::new(None),
            transport: std::sync::Arc::new(std::sync::RwLock::new(
                pa_core::settings::TransportSetting::Auto,
            )),
            session: std::sync::Arc::new(tokio::sync::Mutex::new(None)),
            core_state: std::sync::Mutex::new(super::core_state::CoreSessionState::Unbuilt),
            threshold_yielded: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            threshold_checks_enabled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(
                false,
            )),
            too_short_skip_snapshot: std::sync::Mutex::new(None),
            session_build: tokio::sync::Mutex::new(()),
            pending_branch: std::sync::Mutex::new(None),
            prompt_context_boundary: std::sync::Mutex::new(None),
            provider_target: std::sync::Arc::new(std::sync::RwLock::new(None)),
            request_auth_oauth: std::sync::Arc::new(pa_core::auth::ProviderOAuth::new()),
            request_auth_registry: std::sync::Mutex::new(None),
            selection_api_key_provider: std::sync::RwLock::new(None),
            image_route: std::sync::Mutex::new(None),
            reload_lock: std::sync::Arc::new(tokio::sync::Mutex::new(())),
            model_switch_generation: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            own_summary: std::sync::Arc::new(std::sync::Mutex::new(None)),
            create_resources: std::sync::RwLock::default(),
            autonomous: std::sync::Arc::new(tokio::sync::Mutex::new(
                pa_core::autonomous::create_autonomous_runtime_state(None, None),
            )),
            link,
            children,
            refine_flights: std::sync::Mutex::default(),
            pending_refine_outcomes: std::sync::Mutex::default(),
            refine_outcomes_owed: std::sync::atomic::AtomicUsize::new(0),
            refine_idle_notify: std::sync::Mutex::new(None),
            refine_spawn_lock: tokio::sync::Mutex::new(()),
            usage_store: std::sync::Mutex::new(None),
            quota_park: std::sync::Arc::new(std::sync::Mutex::new(None)),
            quota_parked_this_run: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            autonomous_driver,
            autonomous_driver_default: std::sync::atomic::AtomicBool::new(true),
            held_autonomous_continuation: std::sync::Mutex::new(None),
            autonomous_admission: std::sync::Mutex::new(None),
            autonomous_awaits_rlm_work: std::sync::atomic::AtomicBool::new(false),
            self_weak: std::sync::Mutex::new(None),
            autonomous_queue_purge: std::sync::Mutex::new(None),
            cwd,
            rlm_depth: std::sync::atomic::AtomicU32::new(0),
            factory_child: std::sync::atomic::AtomicBool::new(false),
            factory_contract: std::sync::Mutex::new(None),
            refine_child: std::sync::atomic::AtomicBool::new(false),
            rlm_max_depth_source: std::sync::Mutex::new("default"),
            pending_max_depth: std::sync::Mutex::new(None),
            reloaded_goal_update: std::sync::Mutex::new(None),
            faux_model: std::sync::OnceLock::new(),
            overflow_recovery: std::sync::Mutex::new(OverflowRecovery::default()),
            auto_compaction_abort: std::sync::Mutex::new(None),
            compaction_summary_sink: std::sync::Mutex::new(None),
            compaction_summary_reset_sink: std::sync::Mutex::new(None),
            progress_note_emit: std::sync::Mutex::new(None),
            roster_push_hook: std::sync::Mutex::new(None),
            model_refusal_telemetry,
            semantic_identity: std::sync::Mutex::new(None),
        };
        if engine.current_selection().api_key.is_some() {
            engine.bind_selection_api_key();
        }
        Ok(engine)
    }

    /// Install the worker's queue-backed cell wake (the pending predicate
    /// reads the live steering lane, so an arrival that predates a cell's
    /// subscription still ends its wait). Runs once at construction, before
    /// the engine is shared and before the first session build hands the
    /// wake to a kernel provisioner.
    pub fn set_worker_cell_wake(
        &mut self,
        wake: std::sync::Arc<pa_core::kernel::cell_wake::CellWake>,
    ) {
        self.cell_wake = wake;
    }

    /// Replace the autonomous continuation policy. Call before the first admitted turn.
    ///
    /// # Panics
    ///
    /// Panics when the autonomous-driver lock is poisoned.
    pub fn set_autonomous_driver(
        &self,
        driver: std::sync::Arc<dyn pa_core::autonomous::AutonomousDriver>,
    ) {
        self.autonomous_driver_default
            .store(false, std::sync::atomic::Ordering::Relaxed);
        *self
            .autonomous_driver
            .write()
            .expect("autonomous driver lock") = driver;
    }

    pub(crate) fn cwd(&self) -> std::path::PathBuf {
        self.cwd.read().expect("engine cwd lock").clone()
    }

    /// Expand a `/skill:<name>` submission against the core session
    /// (built here when needed); non-skill inputs and build failures
    /// pass through unchanged.
    pub(crate) fn expand_skill_submission(&self, text: &str) -> String {
        // The floor keys on the ORIGINAL invocation's shape, not the
        // expanded parse: a skill body can contain a close tag plus a
        // `\n\n` tail that parses as a trailing user message.
        let bare_invocation = pa_types::slash_commands::parse_slash_command(text)
            .is_some_and(|(name, args)| name.starts_with("skill:") && args.trim().is_empty());
        let Ok(model) = self.resolve_model() else {
            return text.to_string();
        };
        if let Err(error) = self.ensure_core_session(&model) {
            eprintln!("skill submission expansion skipped: session build failed: {error:#}");
            return text.to_string();
        }
        let expanded = self.runtime.block_on(async {
            let guard = self.session.lock().await;
            match guard.as_deref() {
                Some(engine) => engine.expand_skill_submission(text),
                None => text.to_string(),
            }
        });
        if bare_invocation && pa_types::skill_blocks::parse_skill_block(&expanded).is_some() {
            return format!("{expanded}\n\n{BARE_SKILL_INVOCATION_INSTRUCTION}");
        }
        expanded
    }

    /// The async build of the core session, awaited on the caller's
    /// runtime: unbuilt read seams build here.
    pub(crate) async fn ensure_core_session_async(&self, model: &Model) -> anyhow::Result<()> {
        let _build = self.session_build.lock().await;
        {
            let guard = self.session.lock().await;
            if guard.is_some() {
                return Ok(());
            }
        }
        let built = Arc::new(self.build_session(model).await?);
        if let Err(error) = self.adopt_built_session(&built).await {
            self.retire_handles();
            return Err(error);
        }
        self.session.lock().await.replace(built);
        Ok(())
    }

    /// Install the worker's live compaction summary-delta sink: every built session adopts it.
    ///
    /// # Panics
    ///
    /// Panics when the sink slot's mutex is poisoned.
    pub fn set_compaction_summary_sink(
        &self,
        sink: pa_core::session_engine::compaction_exec::SummaryDeltaSink,
    ) {
        *self
            .compaction_summary_sink
            .lock()
            .expect("compaction summary sink lock") = Some(sink);
    }

    /// # Panics
    ///
    /// Panics when the reset sink slot's mutex is poisoned.
    pub fn set_compaction_summary_reset_sink(
        &self,
        sink: pa_core::session_engine::compaction_exec::SummaryResetSink,
    ) {
        *self
            .compaction_summary_reset_sink
            .lock()
            .expect("compaction summary reset sink lock") = Some(sink);
    }

    /// Bind the worker's session transcript: the engine's billed rows land in it.
    pub(crate) fn set_usage_store(
        &self,
        store: std::sync::Arc<dyn pa_core::session_engine::usage_store::UsageStore>,
    ) {
        *self.usage_store.lock().expect("usage store lock") = Some(store);
    }

    /// Installs the worker's accepted-note announcer, threaded into every
    /// session build.
    ///
    /// # Panics
    ///
    /// Panics when the announcer slot's mutex is poisoned.
    pub fn set_progress_note_emit(
        &self,
        emit: pa_core::session_engine::rlm_host::RlmProgressNoteEmit,
    ) {
        *self
            .progress_note_emit
            .lock()
            .expect("progress note emit lock") = Some(emit);
    }

    /// Installs the worker's roster push hook (the queue collapses
    /// bursts, so the callback may fire freely).
    ///
    /// # Panics
    ///
    /// Panics when the hook slot's mutex is poisoned.
    pub fn set_roster_push_hook(&self, hook: std::sync::Arc<dyn Fn() + Send + Sync>) {
        *self.roster_push_hook.lock().expect("roster push hook lock") = Some(hook);
    }

    /// Fire the installed roster push hook (a no-op when unset).
    pub(crate) fn fire_roster_push_hook(&self) {
        let hook = self
            .roster_push_hook
            .lock()
            .expect("roster push hook lock")
            .clone();
        if let Some(hook) = hook {
            hook();
        }
    }

    /// The stale-row guard's deferred durable write: the terminal row
    /// lands AFTER the context adoption, so the active row stops being
    /// rediscovered.
    pub(crate) async fn flush_pending_stale_goal_terminal(&self) {
        let terminal = self
            .stale_goal_terminal_pending
            .lock()
            .expect("stale terminal pending lock")
            .take();
        let Some(terminal) = terminal else {
            return;
        };
        let Some(handles) = self.built_handles() else {
            return;
        };
        let mut session = handles.goal.session.lock().await;
        let normalized = pa_core::goals::normalize_goal_state(terminal);
        match serde_json::to_value(&normalized) {
            Ok(value) => {
                let appended = session
                    .append_custom_entry(pa_core::goals::GOAL_STATE_CUSTOM_TYPE, Some(value))
                    .map(|_| ())
                    .and_then(|()| session.flush_now());
                if let Err(persist_error) = appended {
                    eprintln!("pa-daemon: stale goal terminal persist failed: {persist_error:#}");
                }
            }
            Err(serialize_error) => {
                eprintln!("pa-daemon: stale goal terminal serialize failed: {serialize_error:#}");
            }
        }
    }

    async fn adopt_built_session(&self, built: &Arc<CoreSessionEngine>) -> anyhow::Result<()> {
        self.adopt_handles(Arc::new(super::core_state::BuiltHandles::of(built).await));
        if let Some(sink) = self
            .compaction_summary_sink
            .lock()
            .expect("compaction summary sink lock")
            .clone()
        {
            built.session.set_compaction_summary_sink(sink);
        }
        if let Some(sink) = self
            .compaction_summary_reset_sink
            .lock()
            .expect("compaction summary reset sink lock")
            .clone()
        {
            built.session.set_compaction_summary_reset_sink(sink);
        }
        // The in-run autonomous continuation hook (the goal seam keeps its own boundary mint).
        self.install_autonomous_continuation_hook_on(built.session.agent());
        if let Some(children) = &self.children {
            // The per-build semantic-edge handoff: the settle watcher
            // records a returned child's last committed request into this
            // recorder.
            children.set_semantic_edges(built.session.semantic_edges());
        }
        if let Some(handles) = self.built_handles() {
            let mut manager = handles.goal.session.lock().await;
            self.flush_pending_max_depth(&mut manager);
        }
        let pending_branch = self
            .pending_branch
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        // Rehydrate the goal driver from the durable store (a moved
        // branch's latest entry wins), seeding the published baseline so
        // it never announces itself.
        let seed;
        let mut shared_window = None;
        let mut shared_branch = None;
        {
            let path = self
                .session_file
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if let Some(entries) = &pending_branch {
                seed = crate::goal_state_persist::goal_state_in_branch(entries);
            } else {
                let (goal, window, branch) = tokio::task::spawn_blocking(move || {
                    // Window present -> snapshot goal + adopt; the full reader's branch entries
                    // otherwise.
                    let Some(path) = path else {
                        return (None, None, None);
                    };
                    if let Ok(Some(window)) =
                        pa_core::session::window::WindowedSessionStore::open(&path)
                    {
                        let goal = window.goal_state().cloned();
                        (goal, Some(window), None)
                    } else {
                        let store = crate::session_store::SessionFile::open(&path).ok();
                        let goal = store
                            .as_ref()
                            .and_then(crate::goal_state_persist::goal_state_in_session_file);
                        let branch = store.map(|store| store.branch_file_entries());
                        (goal, None, branch)
                    }
                })
                .await?;
                seed = goal;
                shared_window = window;
                shared_branch = branch;
            }
        }
        // Keep the worker's whole durable window, but seed the loop only
        // through the stable pre-admission leaf: rows the worker persisted
        // after sampling it are not this prompt's history.
        let prompt_context_boundary = self
            .prompt_context_boundary
            .lock()
            .expect("prompt context boundary lock")
            .clone();
        let entries = pending_branch
            .as_deref()
            .or_else(|| {
                shared_window
                    .as_ref()
                    .map(pa_core::session::window::WindowedSessionStore::entries)
            })
            .or(shared_branch.as_deref());
        if std::env::var_os("PA_COMPACTION_TRACE").is_some() {
            pa_core::session_engine::compaction_trace::trace(
                "daemon.lazy_restore_boundary",
                &serde_json::json!({
                    "kind": match &prompt_context_boundary {
                        Some(PromptContextBoundary::Empty) => "empty",
                        Some(PromptContextBoundary::Leaf(_)) => "leaf",
                        None => "unset",
                    },
                    "retainedUserRows": entries.map_or(0, |entries| entries.iter().filter(|entry|
                        matches!(entry, pa_types::session::FileEntry::Message {
                            message: pa_types::session::AgentMessage::User(_), ..
                        })).count()),
                }),
            );
        }
        let prompt_context = match prompt_context_boundary.as_ref() {
            Some(PromptContextBoundary::Leaf(leaf)) => {
                let entries = entries
                    .filter(|entries| {
                        entries
                            .iter()
                            .any(|entry| entry.id() == Some(leaf.as_str()))
                    })
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "prompt context boundary {leaf} is absent from the retained transcript"
                        )
                    })?;
                Some(pa_core::session::build_session_context(entries, Some(leaf)).messages)
            }
            Some(PromptContextBoundary::Empty) => Some(Vec::new()),
            None => None,
        };
        if std::env::var_os("PA_COMPACTION_TRACE").is_some() {
            pa_core::session_engine::compaction_trace::trace(
                "daemon.lazy_restore_context",
                &serde_json::json!({
                    "priorUserRows": prompt_context.as_ref().map(|messages| messages.iter().filter(|message|
                        matches!(message, pa_types::session::AgentMessage::User(_))).count()),
                }),
            );
        }
        if let Some(state) = seed {
            // The restore-resurrection guard: an active seed whose
            // trailing turn settled as a terminal provider failure adopts
            // the failure (the active row cannot resurrect the goal).
            let mut stale_error = None;
            if state.status == pa_core::goals::GoalStatus::Active {
                let scan: Option<Vec<pa_types::session::FileEntry>> = pending_branch
                    .clone()
                    .or_else(|| shared_branch.clone())
                    .or_else(|| {
                        shared_window
                            .as_ref()
                            .map(|window| window.entries().to_vec())
                    });
                if let Some(entries) = scan {
                    if let Some(error) = pa_core::goals::stale_active_goal_failure(&entries) {
                        stale_error = Some(error);
                    }
                }
            }
            if let Some(error) = stale_error {
                // The stale-row guard's adoption: the IN-MEMORY driver
                // takes the verdict directly; the DURABLE row is DEFERRED
                // to the post-adoption flush (a write here would be replaced).
                let terminal = pa_core::goals::GoalState {
                    active: false,
                    status: pa_core::goals::GoalStatus::Error,
                    last_reason: Some(error.clone()),
                    last_error: Some(error),
                    ..state.clone()
                };
                if let Some(handles) = self.built_handles() {
                    let mut driver = handles.goal.driver.lock().await;
                    driver.restore_from_persisted(terminal.clone());
                    drop(driver);
                    // The published baseline keeps the RAW row: the first
                    // `goal_update_if_changed` EMITS — the worker's durable
                    // mirror is the ONE path the terminal row reaches the file.
                    *handles.published_goal.lock().expect("published goal lock") = Some(state);
                }
                *self
                    .stale_goal_terminal_pending
                    .lock()
                    .expect("stale terminal pending lock") = Some(terminal);
            } else if let Some(handles) = self.built_handles() {
                let mut driver = handles.goal.driver.lock().await;
                driver.restore_from_persisted(state.clone());
                drop(driver);
                *handles.published_goal.lock().expect("published goal lock") = Some(state);
            }
        }
        if let Some(entries) = pending_branch {
            built.session.rebuild_branch_context(entries).await?;
            if let Some(messages) = prompt_context {
                built
                    .session
                    .agent()
                    .set_messages(messages.iter().filter_map(json_round_trip).collect())
                    .await;
            }
            // A moved branch restores its own park (the early return would leave the previous
            // branch's park armed).
            self.restore_quota_park(built).await;
            self.flush_pending_stale_goal_terminal().await;
            self.finish_prompt_context_adoption(prompt_context_boundary.as_ref());
            return Ok(());
        }
        // Restore the retained context and certified metadata without loading discarded bodies.
        if let Some(window) = shared_window {
            built.session.restore_windowed_context(window).await;
            // This worker holds the runtime lease: exactly one writer per
            // lease certifies the window cache; the release flushes the
            // snapshot.
            built
                .session
                .shared_persistence()
                .lock()
                .await
                .set_append_ownership(pa_core::session::window::AppendOwnership::SessionLeaseHeld);
            self.flush_pending_stale_goal_terminal().await;
        } else if let Some(entries) = shared_branch.take().filter(|entries| !entries.is_empty()) {
            built.session.rebuild_branch_context(entries).await?;
            self.flush_pending_stale_goal_terminal().await;
        }
        if let Some(messages) = prompt_context {
            built
                .session
                .agent()
                .set_messages(messages.iter().filter_map(json_round_trip).collect())
                .await;
        }
        self.restore_quota_park(built).await;
        // The walk allocated transient trees several times the
        // retained size: release the freed heap.
        pa_types::memory_release::trim_freed_heap();
        self.finish_prompt_context_adoption(prompt_context_boundary.as_ref());
        Ok(())
    }

    /// Clear only the boundary this completed adoption observed. A failed
    /// build keeps it for the demand retry, and a newer captured leaf survives.
    fn finish_prompt_context_adoption(&self, adopted: Option<&PromptContextBoundary>) {
        let mut current = self
            .prompt_context_boundary
            .lock()
            .expect("prompt context boundary lock");
        if current.as_ref() == adopted {
            *current = None;
        }
    }

    /// Scan the branch entries for the park this branch ended on and re-arm the live park state.
    /// A previous build's park is cleared first, so it never survives onto a
    /// branch that did not park.
    async fn restore_quota_park(&self, built: &CoreSessionEngine) {
        *self
            .quota_park
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        let persistence = built.session.shared_persistence();
        let manager = persistence.lock().await;
        let Some(persisted) = manager.latest_quota_park() else {
            return;
        };
        drop(manager);
        if !self.park_policy().pause_until_reset {
            // Opt-out overrides any persisted park: cancel a still-pending wake
            // (leaving already-fired jobs intact) and only record the clear once
            // no active wake remains.
            let wake_cleared = persisted
                .job_id
                .as_deref()
                .is_none_or(|job_id| self.cancel_quota_resume_job(job_id));
            if wake_cleared {
                self.append_quota_resume_entry_for(Some(persistence), "disabled")
                    .await;
            }
            return;
        }
        let now_ms = crate::util::now_ms();
        if persisted.resume_at_ms <= now_ms {
            // The wake time passed: the durable wake job owns the resume.
            return;
        }
        // A missing wake job is rebuilt and recorded for the next restart;
        // a user-cancelled one is honored by leaving the session unparked.
        let job_id = match &persisted.job_id {
            Some(job_id) => match self.cron_wiring() {
                Some(wiring) => match wiring.store.try_list() {
                    Ok(jobs) => match jobs.iter().find(|job| &job.id == job_id) {
                        Some(job) if job.status == pa_core::cron::JobStatus::Active => {
                            persisted.job_id.clone()
                        }
                        Some(_) => return,
                        None => self.create_quota_resume_job(persisted.resume_at_ms).await,
                    },
                    Err(error) => {
                        eprintln!(
                            "pa-daemon: failed to read cron store during quota park restore; keeping persisted wake job: {error}"
                        );
                        persisted.job_id.clone()
                    }
                },
                None => self.create_quota_resume_job(persisted.resume_at_ms).await,
            },
            None => self.create_quota_resume_job(persisted.resume_at_ms).await,
        };
        if job_id != persisted.job_id {
            // Write through the BUILT session (the installed slot is
            // still empty). A failed write only logs.
            if let Err(write_error) = self
                .append_quota_park_entry(
                    Some(built.session.shared_persistence()),
                    persisted.resume_at_ms,
                    persisted.park_count,
                    job_id.as_deref(),
                    None,
                )
                .await
            {
                eprintln!("pa-daemon: restored quota park entry write failed: {write_error}");
            }
        }
        *self
            .quota_park
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(QuotaParkState {
            park_count: persisted.park_count,
            resume_at_ms: persisted.resume_at_ms,
            job_id,
            wake_retries: 0,
        });
    }

    /// Retire the live runtime so the next demand seam rebuilds a fresh
    /// session against the moved file. The kernel disposes first — it
    /// must not carry the old session's namespace — and the build gate
    /// is held across the teardown.
    pub(crate) async fn retire_session_runtime(&self) {
        let _build = self.session_build.lock().await;
        let built = self.session.lock().await.take();
        self.retire_handles();
        *self
            .prompt_context_boundary
            .lock()
            .expect("prompt context boundary lock") = None;
        *self
            .quota_park
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        // The retired session's recorded turn error goes with it: a
        // replacement session's summary must not keep reporting the
        // previous session's `lastError` until its first turn settles.
        *self
            .last_turn_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        // The retired session's inbox goes with it: a replacement's
        // build installs the next session's store, so a retired store
        // can never serve reads or take appends across the swap.
        self.clear_inbox();
        // The retired session's provider target goes with it: a pre-build demand seam resolves the
        // CURRENT model.
        *self.provider_target.write().expect("provider target lock") = None;
        if let Some(engine) = built {
            // The teardown drops the compact-trigger state with a version bump: an in-flight
            // review round never applies its edits.
            engine.session.discard_compact_auto_refine();
            if let Some(telemetry) = &engine.telemetry {
                let _ = telemetry.end().await;
            }
            engine.dispose_kernel().await;
        }
    }

    /// Tear the built session's kernel down. The engine object survives
    /// the call (the worker process outlives its session): the explicit
    /// seam the worker invokes at every session end — the kernel never
    /// outlives the session that owns it.
    pub async fn dispose_kernel(&self) {
        let guard = self.session.lock().await;
        if let Some(engine) = guard.as_deref() {
            engine.dispose_kernel().await;
        }
    }

    /// Session-scoped kernel shell activity; never builds a new session/kernel.
    ///
    /// # Errors
    ///
    /// Returns an error when no session kernel is running or its own
    /// shell-activity call fails.
    pub async fn bash_activity(
        &self,
        action: &str,
        activity_id: Option<&str>,
        lines: usize,
    ) -> anyhow::Result<Value> {
        let engine = self
            .session
            .lock()
            .await
            .clone()
            .ok_or_else(|| anyhow::anyhow!("Kernel is not running"))?;
        engine.bash_activity(action, activity_id, lines).await
    }

    /// One factory activity over this session's kernel (the `/factory`
    /// view's lane). Only the machines page's drill-in (`library` with a
    /// machine name; the worker answers the list itself) builds the core
    /// session (like a prompt read), so the session can start its kernel;
    /// every other action never builds one.
    ///
    /// # Errors
    ///
    /// Returns an error when the `library` read cannot build the session,
    /// no session kernel is running ("Kernel is not running"), the
    /// preflight fails, or the kernel's own factory activity call fails.
    pub async fn factory_activity(
        &self,
        action: &str,
        run_id: Option<&str>,
        spec_id: Option<&str>,
        timeout_ms: Option<u64>,
        entry: Option<&Value>,
        instance: Option<&Value>,
    ) -> anyhow::Result<Value> {
        if action == "library" {
            let model = self.resolve_model()?;
            self.ensure_core_session_async(&model).await?;
        }
        let engine = self
            .session
            .lock()
            .await
            .clone()
            .ok_or_else(|| anyhow::anyhow!(pa_types::daemon::KERNEL_NOT_RUNNING_MESSAGE))?;
        engine
            .factory_activity(action, run_id, spec_id, timeout_ms, entry, instance)
            .await
    }

    /// Build the core session once (same once-only rule as `session_agent`),
    /// through the same guarded funnel.
    pub(crate) fn ensure_core_session(&self, model: &Model) -> anyhow::Result<()> {
        self.runtime
            .block_on(async { self.ensure_core_session_async(model).await })
    }

    /// Execute one session slash command against the built session:
    /// resolve the model, build on first use, then run the pa-core
    /// executor.
    pub(crate) fn execute_session_command(
        &self,
        command: &pa_core::session_engine::slash_commands::SessionSlashCommand,
        images: &[pa_agent::types::ImageContent],
        compaction_abort: Option<&pa_agent::abort::AbortSignal>,
    ) -> anyhow::Result<SessionCommandExecution> {
        // `/refine` is the refinement child's command (fire-and-wake): the
        // planning spawn returns immediately and the child's proposal applies
        // when it settles. Only the mechanical rollback runs inline
        // through the base executor.
        if command.name == "refine" {
            let options = pa_core::session_engine::slash_commands::parse_refine_command_options(
                &command.args,
            )
            .map_err(|error| anyhow::anyhow!(error))?;
            if options.rollback_id.is_none() {
                return self.execute_refine_session_command(command);
            }
        }
        let model = self.session_model()?;
        self.ensure_core_session(&model)?;
        let (model, api_key) = self.resolve_request_target(model);
        let mut autonomous = self.autonomous.blocking_lock();
        let mut params = SessionCommandParams {
            model: &model,
            compaction_abort,
            api_key,
            autonomous: &mut autonomous,
        };
        // The lock covers the clone only: the command below can run a summarizer call, so the
        // mutex must not ride it.
        let core = self
            .session
            .blocking_lock()
            .clone()
            .expect("session built by ensure_core_session");
        Ok(self
            .runtime
            .block_on(async { execute_session_command(&core, &mut params, command, images).await }))
    }

    /// `/refine` without a rollback: spawn the refinement child and return
    /// immediately — the child's proposal applies when it settles, and the
    /// apply emits the durable rows and the completion event.
    fn execute_refine_session_command(
        &self,
        command: &pa_core::session_engine::slash_commands::SessionSlashCommand,
    ) -> anyhow::Result<SessionCommandExecution> {
        use pa_core::session_engine::refine::RefinementSource;
        use pa_core::session_engine::session_commands::{
            session_command_echo_row, slash_command_result,
        };

        let options =
            pa_core::session_engine::slash_commands::parse_refine_command_options(&command.args)
                .map_err(|error| anyhow::anyhow!(error))?;
        let refine_options = pa_core::session_engine::refine::RefineOptions {
            global: options.global,
            instructions: options.instructions,
            rollback_id: options.rollback_id,
        };
        let child_id = self.spawn_refinement_child(refine_options, RefinementSource::User)?;
        let content =
            format!("Refinement child spawned ({child_id}); its reply applies on arrival.");
        let row = slash_command_result(command, content, true, "info", None, false);
        Ok(SessionCommandExecution {
            // The host skips the first row as the echo it already emitted:
            // the spawn result rides after it.
            messages: vec![session_command_echo_row(command), row],
            compaction: None,
            compaction_skipped: None,
            compaction_aborted: false,
            continuation_message: None,
            error: None,
            pending_refinement: None,
        })
    }

    /// The current explicit selection (create-config flags over the
    /// process fallback). `pub(crate)`: the image-route probe reads the
    /// create-config key pin.
    pub(crate) fn current_selection(&self) -> EngineModelSelection {
        self.selection.read().expect("model selection lock").clone()
    }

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
    pub(super) fn cron_wiring(
        &self,
    ) -> Option<pa_core::session_engine::runtime_wiring::KernelCronWiring> {
        self.config.cron_store.clone()
    }

    /// The kernel cron binding: the live active session id plus the
    /// durable id + file from the header. `None` outside a daemon worker.
    pub(super) fn kernel_cron_binding(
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

    async fn build_session(&self, model: &Model) -> anyhow::Result<CoreSessionEngine> {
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
