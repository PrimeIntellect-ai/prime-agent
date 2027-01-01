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

mod adoption;
mod build;
mod commands;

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
}
