//! `SessionEngine` assembly: build a running agent session from a config.
//! The session subscribes persistence listeners on the caller's reactor, so
//! `create_session` is async.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use pa_agent::agent::{Agent, AgentInitialState, AgentOptions};
use pa_agent::stream::StreamFn;
use pa_agent::types::{Model, ThinkingLevel};
use pa_types::ai::PYTHON_TOOL_NAME;

use crate::resources::{load_resources, ResourceLoaderOptions};
use crate::session::manager::SessionManager;
use crate::skills::PromptTemplate;

use super::{AgentSession, PromptOptions, PromptOutcome};

/// The background MCP settle's per-server open bound (the kernel's
/// `mcp_status` listing opens each not-yet-connected server bounded per
/// server; the settle is off every user-visible path, so the bound only
/// keeps the background task from outliving a wedged server forever).
const MCP_SETTLE_PER_SERVER_TIMEOUT_MS: u64 = 10_000;

/// Everything needed to assemble a session.
#[derive(Default)]
pub struct SessionEngineConfig {
    pub cwd: PathBuf,
    pub agent_dir: PathBuf,
    pub model: Option<Model>,
    pub thinking_level: Option<ThinkingLevel>,
    /// Explicit delegation effort: the prompt layer and the spawn
    /// inheritance seed. `None` keeps the session without the knob.
    pub subagent_effort: Option<pa_types::ai::SubagentEffort>,
    pub stream_fn: Option<StreamFn>,
    pub tools: Vec<Arc<dyn pa_agent::types::AgentTool>>,
    pub custom_system_prompt: Option<String>,
    /// Explicit append-system-prompt sources from the host; overrides file discovery.
    pub prompt_guidelines: Vec<String>,
    /// In-memory when None.
    pub session_manager: Option<SessionManager>,
    /// Merged over the built-in goal/heartbeat registrations.
    pub extra_host_handlers: Option<crate::kernel::shared::HostRequestHandlers>,
    /// Conversation-log path for the system prompt when the caller owns
    /// persistence outside the session manager.
    pub conversation_log_path: Option<PathBuf>,
    pub additional_skill_paths: Vec<String>,
    pub additional_prompt_paths: Vec<String>,
    pub extra_builtin_skill_overrides: Vec<String>,
    pub rlm_subagent_host: Option<Arc<dyn super::rlm_host::RlmSubagentHost>>,
    pub usage_store: Option<Arc<dyn super::usage_store::UsageStore>>,
    /// The daemon-owned agent inbox whose `rlm.inbox.read`/`rlm.inbox.count`
    /// host requests register when supplied; daemonless embeddings pass
    /// `None` and keep their direct notice-row steering.
    pub inbox: Option<Arc<super::inbox::SessionInbox>>,
    /// Announces every accepted `rlm.progress.note`; `None` keeps the store
    /// the only surface.
    pub progress_note_emit: Option<super::rlm_host::RlmProgressNoteEmit>,
    /// The session's depth in the RLM recursion tree (0 for top-level
    /// sessions); gates the `refine.*` host requests.
    pub rlm_depth: Option<u32>,
    /// Whether this session is a factory state's child (its spawn carried a
    /// factory run tag); selects the child prompt's factory line.
    pub factory_child: bool,
    /// A factory child's output contract (its spawn's `factoryContract`):
    /// registers the child's `factory.emit` and `factory.inputs`, and
    /// selects the child prompt's emit line when it declares outputs.
    pub factory_contract: Option<serde_json::Value>,
    /// Whether this session is a refinement child: its final message is the
    /// proposal its parent applies, and its kernel refuses harness writes.
    pub refine_child: bool,
    /// Whether the session runs without a daemon: nothing outside the
    /// session itself (no scheduler, no bash-completion wake) starts a
    /// turn. Set explicitly by the embedding; print sessions are
    /// daemonless with or without an inline-subagent host, daemon
    /// workers are not.
    pub daemonless: bool,
    /// The full registry model (input modalities for `model.info`); the
    /// engine derives minimal facts from `model` when absent.
    pub model_info: Option<pa_types::ai::Model>,
    /// Session telemetry wiring (the telemetry client + execution mode). `None`
    /// (opt-out) installs nothing; non-depth-0 sessions never install.
    pub telemetry: Option<super::telemetry::TelemetryWiring>,
    /// Invoked at the goal pause/clear/start command sites and after a
    /// kernel `goal.complete` settles the goal.
    pub queued_goal_context_purge: Option<super::runtime::QueuedGoalContextPurge>,
    /// `true` while a steering-lane action is queued or mid-selection: the
    /// running turn stops at the next boundary and the queued steer delivers.
    pub queued_steering_probe: Option<std::sync::Arc<dyn Fn() -> bool + Send + Sync>>,
    /// Embedding-owned turn boundary, consulted after queued steering.
    /// Returning true yields the run; the embedding owns any continuation.
    pub should_stop_after_turn: Option<pa_agent::agent_loop::ShouldStopAfterTurnFn>,
    /// `None` keeps the TS default ("one-at-a-time").
    pub steering_mode: Option<pa_agent::agent::QueueMode>,
    pub follow_up_mode: Option<pa_agent::agent::QueueMode>,
    /// Boot the kernel in the background at creation, depth-0 gated; boot
    /// failures surface on the next `ensure()`.
    pub prewarm_ipython_kernel: Option<bool>,
    /// The kernel restores its snapshot only after this resolves: a replaced engine
    /// sharing the session's artifact dir flushes its final snapshot first.
    pub kernel_ready_gate: Option<crate::kernel::provisioner::KernelReadyGate>,
    /// Fires when the kernel's last live background `bash()` handle
    /// settles; `None` installs nothing.
    pub on_background_work_settled: Option<crate::kernel::shared::BackgroundWorkSettledCallback>,
    /// The session's shared cell wake: the embedding fires it to end a
    /// running cell's wait early when a user message or inbox arrival must
    /// reach the session. `None` creates a private, never-fired one (cells
    /// still auto-background at their wait budget).
    pub cell_wake: Option<Arc<crate::kernel::cell_wake::CellWake>>,
    /// Receives the late completion of an auto-backgrounded cell; the
    /// embedding lands it as a notice. `None` drops the outcome (the cell
    /// still runs on).
    pub on_background_cell: Option<crate::kernel::shared::BackgroundCellCallback>,
    /// The daemonless kernel-notice wake (TS `resumeIfIdle`): with it
    /// the engine registers the `bash.completed`/`bash.consumed`/
    /// `factory.progress` handlers whose in-process sinks steer the notice
    /// row onto the session's agent and fire the wake. `None` installs nothing —
    /// the daemon keeps its worker-lane sinks via the extra handlers.
    pub bash_notice_wake: Option<super::bash_notices::BashNoticeWake>,
    /// An externally owned MCP manager: the engine adopts it instead of
    /// building its own, so ACP-admitted servers reach the prompt's MCP gating.
    pub mcp_manager: Option<std::sync::Arc<std::sync::Mutex<crate::mcp::McpManager>>>,
    /// The kernel's `rlm_heartbeat.*` host requests write and read this
    /// embedding-owned store instead of the engine-private `cron-jobs.json`.
    pub cron_store: Option<super::runtime_wiring::KernelCronWiring>,
    /// The image-model routing host seam: the headless surfaces install
    /// theirs; the daemon worker stays `None` (its dispatch owns routing).
    pub image_model_router: Option<super::image_model_routing::ImageModelRouter>,
    /// The session's semantic-edge identity (TS
    /// `semanticEdgeLedgerPath` + `semanticParentSessionId` +
    /// `semanticSpawnedByRequestId`): the recorder's ledger location and
    /// spawn provenance. `None` keeps the session off the ledger (no
    /// request ids on the wire).
    pub semantic_edges: Option<super::semantic_edges::SemanticEdgeIdentity>,
    pub on_late_sent_agent_message: Option<crate::tools::ipython::LateSentAgentMessageHandler>,
    /// Invoked after every successful local `rlm.board.post` to wake `@mentioned` resident children.
    pub board_post_hook: Option<super::swarm_board::BoardPostHook>,
}

struct ResourceReloadConfig {
    cwd: PathBuf,
    agent_dir: PathBuf,
    explicit_builtin_skill_overrides: Vec<String>,
    additional_skill_paths: Vec<String>,
    additional_prompt_paths: Vec<String>,
    hidden_controller_skills: Vec<&'static str>,
}

pub struct ReloadedResources {
    pub skills: Vec<crate::skills::Skill>,
    pub model_visible_skills: Vec<crate::skills::Skill>,
    pub skill_diagnostics: Vec<crate::skills::ResourceDiagnostic>,
    pub prompt_templates: Vec<PromptTemplate>,
    pub generic_mcp_servers: Vec<String>,
    pub settings: crate::settings::SettingsManager,
}

pub struct SessionEngine {
    pub session: AgentSession,
    pub skills: Vec<crate::skills::Skill>,
    live_skills: std::sync::RwLock<Vec<crate::skills::Skill>>,
    /// Skill-loading diagnostics; the connection resource snapshot
    /// surfaces them.
    pub skill_diagnostics: Vec<crate::skills::ResourceDiagnostic>,
    live_skill_diagnostics: std::sync::RwLock<Vec<crate::skills::ResourceDiagnostic>>,
    pub prompt_templates: Vec<PromptTemplate>,
    live_prompt_templates: std::sync::RwLock<Vec<PromptTemplate>>,
    pub agents_files: Vec<crate::resources::ContextFile>,
    system_prompt_inputs: tokio::sync::Mutex<SystemPromptInputs>,
    current_model_info: std::sync::RwLock<super::turn_boundary::ModelInfo>,
    reload_config: ResourceReloadConfig,
    /// The same instance the kernel `goal.*` host handlers reach, so `/goal`
    /// and `goal.complete()` observe one state machine.
    pub goal_driver: std::sync::Arc<tokio::sync::Mutex<super::goal_driver::GoalDriver>>,
    /// `/goal` pause/clear/start and the kernel's `goal.complete` withdraw
    /// queued goal-context turns through it; `None` when no queue.
    pub queued_goal_context_purge: Option<super::runtime::QueuedGoalContextPurge>,
    /// Auth gating and the source the `mcp.*` kernel host handlers resolve
    /// against; `replace_acp_mcp_servers` reaches it through this handle.
    pub mcp_manager: std::sync::Arc<std::sync::Mutex<crate::mcp::McpManager>>,
    pub turn_boundary: std::sync::Arc<super::turn_boundary::TurnBoundaryRequests>,
    /// `None` when telemetry is disabled or the session is not depth 0.
    pub telemetry: Option<std::sync::Arc<super::telemetry::SessionTelemetry>>,
    /// The session's durable usage store.
    pub usage_store: std::sync::Arc<dyn super::usage_store::UsageStore>,
    /// The factory host bridge (`/factory` view lane): the daemon/TUI
    /// request surface over the kernel's factory runs, built from the
    /// session facts captured in `create_session` (the #3184 capture
    /// pattern) and reached through [`SessionEngine::factory_activity`].
    pub factory_host: super::factory_host::FactoryHost,
    /// The progress-note store the `rlm.progress.note` handler throttles
    /// into; the embedding mirrors the Arc for sync reads.
    pub rlm_progress_notes: std::sync::Arc<super::rlm_host::RlmProgressNotes>,
    /// The session's kernel provisioner. The engine is the STRONG owner on
    /// purpose: the `ipython` tool on the agent and the compaction
    /// kernel-state probe on the session hold weak references, because the
    /// kernel's host handlers reach back into the session (goal state,
    /// turn-boundary requests) — a strong edge anywhere on that return path
    /// loops the graph and keeps a dropped session's kernel process alive
    /// until the process exits.
    pub(crate) provisioner: std::sync::Arc<crate::kernel::provisioner::IpythonKernelProvisioner>,
}

/// Everything the session's system prompt is built from except the
/// model, captured at creation: the creation and every model switch build
/// through [`SystemPromptInputs::build`], so only the model-dependent parts
/// (the image-input line, the per-model prompt extras) change.
#[allow(clippy::struct_excessive_bools)] // the session-kind flags mirror the prompt options
struct SystemPromptInputs {
    settings: crate::settings::SettingsManager,
    /// Only the prompt fields: the replacement prompt, the appended
    /// prompt, and the AGENTS.md context files.
    resources: crate::resources::LoadedResources,
    skills: Vec<crate::skills::Skill>,
    selected_tools: Vec<String>,
    cwd: String,
    messages_path: Option<String>,
    generic_mcp_servers: Vec<String>,
    rlm_depth: u32,
    factory_child: Option<crate::prompts::FactoryChild>,
    refine_child: bool,
    daemonless: bool,
    /// Whether the `python_repl` cell wait budget is armed for this session
    /// (a completion lane exists): over-budget cells auto-background and
    /// their completion notice wakes the session.
    cell_wait_budget: bool,
    can_spawn: bool,
    /// Explicit delegation effort (`subagentEffort`): the prompt layer that
    /// states how readily this session spawns subagents. `None` adds no
    /// layer at all.
    subagent_effort: Option<pa_types::ai::SubagentEffort>,
    agent_dir: PathBuf,
}

impl SystemPromptInputs {
    /// The prompt for `model`, plus the model-prompt map's errors.
    fn build(&self, model: &super::turn_boundary::ModelInfo) -> (String, Vec<String>) {
        let model_prompts = crate::prompts::model_prompts::load_model_prompts(
            Some(&format!("{}/{}", model.provider, model.id)),
            &self.agent_dir,
        );
        let system_prompt = crate::prompts::system_prompt::build_system_prompt(
            &crate::prompts::system_prompt::BuildSystemPromptOptions {
                settings: &self.settings,
                resources: &self.resources,
                skills: &self.skills,
                selected_tools: self.selected_tools.iter().map(String::as_str).collect(),
                model_prompt_extras: model_prompts.extras.as_deref(),
                model_input: &model.input,
                cwd: self.cwd.clone(),
                messages_path: self.messages_path.clone(),
                generic_mcp_servers: self.generic_mcp_servers.clone(),
                rlm_depth: self.rlm_depth,
                factory_child: self.factory_child,
                refine_child: self.refine_child,
                daemonless: self.daemonless,
                cell_wait_budget: self.cell_wait_budget,
                can_spawn: self.can_spawn,
                subagent_effort: self.subagent_effort,
            },
        );
        (system_prompt, model_prompts.errors)
    }
}

/// Skill overrides for built-in integrations the user is not logged into,
/// plus the enabled persistent generic servers.
async fn mcp_gating(
    settings: &crate::settings::SettingsManager,
    agent_dir: std::path::PathBuf,
) -> anyhow::Result<(Vec<String>, Vec<String>, crate::mcp::McpManager)> {
    let global_settings = settings.global_settings().clone();
    // The MCP manager snapshots auth with a blocking lock; run it off the
    // async runtime.
    tokio::task::spawn_blocking(move || crate::resources::mcp_gating(&global_settings, &agent_dir))
        .await
        .map_err(|error| anyhow::anyhow!("MCP gating task failed: {error}"))
}

/// Assemble a session: load resources, build the system prompt, and start the
/// loop with persistence wiring.
///
/// # Errors
///
/// Returns an error when the MCP gating task fails, when session resources
/// cannot be loaded, or when the runtime bootstrap fails.
///
/// # Panics
///
/// Panics if the MCP manager mutex is poisoned while wiring telemetry
/// reporting.
pub async fn create_session(mut config: SessionEngineConfig) -> anyhow::Result<SessionEngine> {
    let cwd = config.cwd.clone();
    // Session persistence first: the conversation-log path and the resume
    // context both come from the session manager.
    let mut session_manager = config
        .session_manager
        .unwrap_or_else(|| SessionManager::in_memory(&cwd));
    let active_conversation_log = session_manager
        .get_session_file()
        .map(std::path::Path::to_path_buf)
        .or_else(|| config.conversation_log_path.clone());
    let prompt_conversation_log_path = active_conversation_log.as_deref().map(|active| {
        crate::session::manager::resolve_fork_origin_log_path(active, session_manager.get_header())
    });
    let conversation_log = prompt_conversation_log_path
        .as_ref()
        .map(|path| path.display().to_string());
    let (settings, trace_consent) =
        crate::agent_traces::ContinuousTraceUpload::load_settings(&cwd, &config.agent_dir);
    // Resolve the kernel shell once, before any side effects: an invalid
    // `shellPath` must fail session creation with a clear config error
    // naming the setting, not every kernel `bash()` call later.
    let kernel_shell_path = crate::platform::shell::resolve_kernel_bash_shell(
        settings.settings().shell_path.as_deref(),
    )?
    .map(std::path::PathBuf::from);
    // TS injects the prefix only when truthy (an empty string stays unset).
    let kernel_command_prefix = settings
        .settings()
        .shell_command_prefix
        .clone()
        .filter(|prefix| !prefix.is_empty());
    let traces = session_manager
        .is_persisted()
        .then(|| {
            crate::agent_traces::ContinuousTraceUpload::install(
                &cwd,
                &config.agent_dir,
                session_manager.get_session_file(),
                trace_consent,
            )
        })
        .flatten();
    if let Some(traces) = traces {
        session_manager.on_persist(Box::new(move |path| traces.persisted(path)));
    }
    // A factory child's accepted outputs live beside its session file,
    // where the parent's executor reads them. A daemon worker's engine
    // session is not persisted (the worker owns the durable file), so the
    // conversation-log path gives the directory there. A `--no-session`
    // print child has neither; its in-memory manager is pinned to the
    // child's own directory, the spawn handle's `session_dir`.
    let factory_outputs_dir = session_manager
        .get_session_file()
        .or(config.conversation_log_path.as_deref())
        .and_then(Path::parent)
        .unwrap_or_else(|| session_manager.get_session_dir())
        .to_path_buf();
    let mut wiring = super::runtime_wiring::wire_session_runtime(
        session_manager,
        &config.agent_dir,
        super::runtime_wiring::RlmWiring {
            model_registry: None,
            subagent_host: config.rlm_subagent_host.clone(),
            usage_store: config.usage_store.clone(),
            progress_note_emit: config.progress_note_emit.clone(),
            inbox: config.inbox.clone(),
            board_log_path: config.conversation_log_path.clone(),
            board_post_hook: config.board_post_hook.clone(),
        },
        config.queued_goal_context_purge.clone(),
        config.cron_store.clone(),
    );
    if let Some(contract) = config.factory_contract.clone() {
        super::factory_host::register_factory_emit_host_handlers(
            contract,
            factory_outputs_dir,
            config.cwd.clone(),
            &mut wiring.handlers,
        );
    }

    // A handle that outlives the move into the resource loader: the
    // refinement gate and the system prompt read it.
    let refinement_settings = settings.reopen();
    let service_tier_preference = settings.get_default_service_tier();
    // Captured before `settings` moves into the resource loader: the
    // compaction budget and the auto-refine gates.
    let compaction_settings = settings.settings().compaction.clone().unwrap_or_default();
    let compaction_threshold_percent = settings.get_compaction_threshold_percent();
    let auto_refine_gates =
        super::refine::AutoRefineGates::from_settings(settings.settings().auto_refine.as_ref());
    // Request timing: the settings half of the flag is read once here
    // (`settings` moves into the loader); the `PI_REQUEST_TIMING` half stays live.
    let request_timing_settings = settings.get_request_timing();
    // Captured before `settings` moves into the resource loader: the
    // factory host bridge's preflight facts (the daemon `allowedModels`
    // pin), like the request-timing snapshot above.
    let factory_allowed_models = settings.get_allowed_models();
    // Captured before `settings` moves into the resource loader: the
    // default cell time limit (default 60s, `0` disables).
    let python_cell_timeout_ms = settings.get_python_cell_timeout_ms();
    let bash_await_timeout_ms = settings.get_bash_await_timeout_ms();
    let web_search_provider = settings.get_web_search_provider();
    let (mcp_skill_overrides, generic_mcp_servers, built_manager) =
        mcp_gating(&settings, config.agent_dir.clone()).await?;
    let mcp_manager = config
        .mcp_manager
        .take()
        .unwrap_or_else(|| std::sync::Arc::new(std::sync::Mutex::new(built_manager)));
    let explicit_builtin_skill_overrides = config.extra_builtin_skill_overrides.clone();
    let mut extra_builtin_skill_overrides = explicit_builtin_skill_overrides.clone();
    extra_builtin_skill_overrides.extend(mcp_skill_overrides);
    let resources = load_resources(ResourceLoaderOptions {
        cwd: cwd.clone(),
        agent_dir: config.agent_dir.clone(),
        settings: Some(settings),
        extra_builtin_skill_overrides,
        additional_skill_paths: config.additional_skill_paths.clone(),
        additional_prompt_paths: config.additional_prompt_paths.clone(),
        no_skills: false,
        no_prompt_templates: false,
        no_context_files: false,
        system_prompt: config.custom_system_prompt.clone(),
        append_system_prompt: config.prompt_guidelines.clone(),
        ..Default::default()
    })?;

    let skill_problems: Vec<crate::resources::SkillStatus> = resources
        .skill_statuses
        .iter()
        .filter(|status| status.state.is_problem())
        .cloned()
        .collect();

    let model = config
        .model
        .ok_or_else(|| anyhow::anyhow!("a resolved model is required"))?;
    let stream_fn = config
        .stream_fn
        .ok_or_else(|| anyhow::anyhow!("a provider stream_fn is required"))?;
    // `model.info` facts, captured before the model moves into the loop.
    let model_info = match config.model_info.clone() {
        Some(full) => super::turn_boundary::ModelInfo {
            id: full.id,
            provider: full.provider,
            input: full.input,
        },
        None => super::turn_boundary::ModelInfo {
            id: model.id.clone(),
            provider: model.provider.clone(),
            input: Vec::new(),
        },
    };
    let model_context_window = model.context_window;

    let session_id = wiring.session.lock().await.get_session_id().to_string();
    let mut handlers = wiring.handlers.clone();
    if let Some(extra) = config.extra_host_handlers.clone() {
        handlers.merge(extra);
    }
    // Per-session counters (MCP connector use, kernel boots, skills, RLM
    // child usage, feature outcomes) ride `agent session ended`; the seams
    // below count into them instead of emitting their own events.
    let session_counters = std::sync::Arc::new(super::telemetry::SessionCounters::default());
    // The counters gate from the very creation: the MCP and kernel setup
    // below starts counting (prewarm boots, connector use) long before
    // the first turn installs the session telemetry, so an off switch
    // must already be live — otherwise the pre-install window records
    // what a later enable would send.
    if let Some(telemetry_switch) = config
        .telemetry
        .as_ref()
        .and_then(|telemetry| telemetry.telemetry_enabled.as_ref())
    {
        session_counters.set_telemetry_enabled(telemetry_switch.enabled.clone());
    }
    // The `mcp.*` host requests (config/refresh/begin_login) the kernel's
    // generic MCP registry sends while listing or calling generic servers.
    // Telemetry counts connector use (never the server name) when the
    // session is telemetry-enabled; set before the handlers register so
    // their closures capture the reporter.
    if config.telemetry.is_some() {
        let counters = std::sync::Arc::clone(&session_counters);
        mcp_manager
            .lock()
            .unwrap()
            .set_usage_report(Some(std::sync::Arc::new(move |_action, _server| {
                counters.note_mcp_connector_use();
            })));
    }
    // The registration takes the shared manager: the inventory handlers
    // serve live views per request.
    crate::mcp::McpManager::register_host_handlers(&mcp_manager, &mut handlers);
    let turn_boundary = Arc::new(super::turn_boundary::TurnBoundaryRequests::new());
    let _ = turn_boundary
        .refinement_settings
        .set(refinement_settings.reopen());
    turn_boundary.register_model_info_handler(&mut handlers, model_info.clone());
    let keep_recent_tokens = compaction_settings
        .keep_recent_tokens
        .unwrap_or(super::compaction::DEFAULT_KEEP_RECENT_TOKENS);
    if compaction_settings.agent_callable.unwrap_or(true) {
        turn_boundary.register_compact_handlers(&mut handlers, keep_recent_tokens);
    }
    // The daemon worker owns persistence outside the session manager, so
    // its conversation-log path implies the same artifact tree.
    let session_artifact_dir: Option<PathBuf> = wiring
        .session
        .lock()
        .await
        .get_session_artifact_dir()
        .or_else(|| {
            config
                .conversation_log_path
                .as_deref()
                .and_then(super::harness_digest::session_artifact_dir_for_log)
        });
    let local_harness_dir =
        crate::refinement::get_local_harness_state_dir(session_artifact_dir.as_deref());
    // The only sessions whose `refine.*` host requests register and the
    // compact-trigger auto-refine may run for.
    let auto_refine_allowed = config.rlm_depth.unwrap_or(0) == 0 && local_harness_dir.is_some();
    if auto_refine_allowed {
        turn_boundary.register_refine_handlers(&mut handlers);
    }
    // Kernel boots (duration, cold/revived, outcome) count into the
    // session counters.
    let on_bootstrap_result = config.telemetry.as_ref().map(|_| {
        let counters = std::sync::Arc::clone(&session_counters);
        std::sync::Arc::new(
            move |stats: crate::kernel::provisioner::KernelBootstrapStats| {
                counters.note_kernel_bootstrap(
                    stats.cold,
                    matches!(
                        stats.outcome,
                        crate::kernel::provisioner::KernelBootstrapOutcome::Ready
                    ),
                    stats.duration_ms,
                );
            },
        ) as crate::kernel::provisioner::KernelBootstrapResultHandler
    });
    // A snapshot in the artifact dir revives the namespace on the next boot
    // of the same session; `has_snapshot` drives the resume prewarm below.
    let has_snapshot = session_artifact_dir
        .as_ref()
        .is_some_and(|dir| crate::kernel::state_snapshot::snapshot_path_in(dir).exists());
    // A boot's `onRestore`/`onUnavailableSkills` can settle before the AgentSession
    // exists, so the rows park in a mailbox it adopts once constructed.
    let boot_notice_rows = std::sync::Arc::new(std::sync::Mutex::new(Vec::<
        pa_types::session::CustomMessage,
    >::new()));
    let on_restore = {
        let boot_notice_rows = std::sync::Arc::clone(&boot_notice_rows);
        Some(std::sync::Arc::new(
            move |result: &crate::kernel::state_snapshot::RestoreResult| {
                // Only a genuine revive fires the notice (the provisioner
                // suppresses the callback when no snapshot existed).
                let row = super::state_restore_notice::notice_message(result);
                boot_notice_rows
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(row);
            },
        ) as crate::kernel::provisioner::RestoreCallback)
    };
    let on_unavailable_skills = {
        let boot_notice_rows = std::sync::Arc::clone(&boot_notice_rows);
        Some(std::sync::Arc::new(
            move |errors: &crate::kernel::bootstrap::UnavailablePythonSkills| {
                // The broken skills and their import errors ride the next
                // admitted turn, so the model learns before its first call.
                let row = super::skills_unavailable_notice::notice_message(errors);
                boot_notice_rows
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(row);
            },
        )
            as crate::kernel::provisioner::UnavailableSkillsCallback)
    };
    // The daemonless bash-completion lane (TS registers the handlers in
    // every mode): the in-process sinks steer the notice row onto this
    // session's agent and fire the embedding's wake once the agent
    // exists (the slot binds below).
    let bash_notice_agent = super::bash_notices::BashNoticeAgentSlot::default();
    if let Some(wake) = config.bash_notice_wake.clone() {
        super::bash_notices::register_in_process_kernel_notice_handlers(
            &wake,
            &bash_notice_agent,
            &mut handlers,
        );
    }
    // One model-visible skill list, computed now that the host-handler
    // registry is final (every registration, the refine handlers, and
    // the in-process bash notices are in): a controller-backed bundled
    // skill whose host request never registered drops out (TS
    // `_modelVisibleSkills`).
    let hidden_controller_skills = super::runtime_wiring::hidden_controller_skills(&handlers);
    let model_visible_skills =
        super::runtime_wiring::model_visible_skills(resources.skills.clone(), &handlers);
    let python_skills = super::runtime_wiring::kernel_python_skills(&model_visible_skills);
    // TS resolves the web-search credential on the host: `!command` key refs
    // cannot run in-kernel (the websearch skill's auth.json fallback reads
    // literals and env-var names, not commands). The selected provider's
    // credential is read under the auth lock, then resolved off the async
    // runtime (a `!command` key can block).
    let websearch_env = {
        let credential = {
            let auth = mcp_manager.lock().unwrap().auth_storage_handle();
            let guard = auth.lock().await;
            guard.get_all().credential(web_search_provider.id())
        };
        let skills = resources.skills.clone();
        tokio::task::spawn_blocking(move || {
            super::runtime_wiring::websearch_env(&skills, web_search_provider, credential)
        })
        .await
        .map_err(|join| anyhow::anyhow!("websearch key resolve join failed: {join}"))?
    };
    // The background-cell lane: the embedding's own sink (the daemon worker
    // admits the completion through its notice seam), or — for a daemonless
    // embedding that registered the in-process notice lane (the print host's
    // wake) — the same steering sink the bash completions ride, defaulted
    // here (T-0328) so an auto-backgrounded cell's [cell-done] notice
    // reaches the model instead of vanishing with no worker to admit it.
    let on_background_cell = config.on_background_cell.clone().or_else(|| {
        config.bash_notice_wake.as_ref().map(|wake| {
            super::bash_notices::in_process_background_cell_sink(wake, &bash_notice_agent)
        })
    });
    // The cell wait budget arms exactly when that lane exists: a cell that
    // outlives it auto-backgrounds (it keeps running; its completion lands
    // in the inbox or as a steered notice row). Daemonless embeddings with
    // no lane at all keep #3523's unbounded cell — detaching there would
    // drop the completion.
    let cell_timeout_ms = super::runtime_wiring::arm_cell_timeout_ms(
        on_background_cell.as_ref(),
        python_cell_timeout_ms,
    );
    // The session's cell wake: an embedding-supplied one (the daemon worker
    // fires it on user/inbox arrivals), else a private never-fired one.
    let cell_wake = config.cell_wake.clone().unwrap_or_default();
    let provisioner = super::runtime_wiring::kernel_provisioner(
        session_id.clone(),
        handlers,
        python_skills.clone(),
        cwd.clone(),
        &config.agent_dir,
        kernel_shell_path,
        kernel_command_prefix,
        websearch_env,
        session_artifact_dir,
        cell_timeout_ms,
        bash_await_timeout_ms,
        cell_wake.clone(),
        on_background_cell,
        on_restore,
        config.on_background_work_settled.clone(),
        on_unavailable_skills,
        on_bootstrap_result,
        config.kernel_ready_gate.clone(),
        config.daemonless,
        config.refine_child,
    );
    let spin_detector: crate::tools::busy_wait::BusyWaitSpinDetectorHandle = std::sync::Arc::new(
        std::sync::Mutex::new(crate::tools::busy_wait::BusyWaitSpinDetector::new()),
    );
    let mut tools = config.tools.clone();
    if !tools.iter().any(|tool| tool.name() == PYTHON_TOOL_NAME) {
        let definition = crate::tools::ipython::create_ipython_tool_definition(
            &cwd.to_string_lossy(),
            super::runtime_wiring::ipython_tool_options(
                provisioner.clone(),
                config.on_late_sent_agent_message.clone(),
                Some(std::sync::Arc::clone(&spin_detector)),
            ),
        );
        tools.push(Arc::new(
            crate::session_engine::tool_bridge::ToolDefinitionBridge::new(definition),
        ));
    }
    let active_tool_names: Vec<String> = tools.iter().map(|tool| tool.name().to_string()).collect();

    // The snapshot arm is not depth-gated: a resumed session prewarms even
    // when the config flag is off, so its namespace revives before the first turn.
    let prewarm_configured =
        config.prewarm_ipython_kernel.unwrap_or(false) && config.rlm_depth.unwrap_or(0) == 0;
    if (prewarm_configured || has_snapshot)
        && active_tool_names
            .iter()
            .any(|name| name == PYTHON_TOOL_NAME)
    {
        provisioner.prewarm();
        // The MCP settle rides the same background posture (the
        // parallel-startup rule: nothing user-visible waits on the MCP
        // spawn/settle; the join point is first use): once the kernel is
        // up, the configured generic servers open in the background via
        // the bounded `mcp_status` listing the connections view uses, so
        // tool discovery is warm by the first turn. A tool call or
        // listing that arrives first is never raced to an error — the
        // runtime's registry serializes per-server opens on its lock and
        // then reuses the open connection, so the earliest user of a
        // server joins the settle's in-flight open and succeeds.
        let settle_servers = generic_mcp_servers.clone();
        let settle_provisioner = provisioner.clone();
        tokio::spawn(async move {
            if settle_provisioner.ensure(None, None).await.is_ok() {
                if let Some(manager) = settle_provisioner.manager() {
                    let _ = manager
                        .mcp_tool_listing(&settle_servers, MCP_SETTLE_PER_SERVER_TIMEOUT_MS)
                        .await;
                }
            }
        });
    }

    let system_prompt_inputs = SystemPromptInputs {
        settings: refinement_settings.reopen(),
        resources: crate::resources::LoadedResources {
            agents_files: resources.agents_files.clone(),
            system_prompt: resources.system_prompt.clone(),
            append_system_prompt: resources.append_system_prompt.clone(),
            ..Default::default()
        },
        skills: model_visible_skills.clone(),
        selected_tools: active_tool_names.clone(),
        cwd: cwd.display().to_string(),
        messages_path: conversation_log.clone(),
        generic_mcp_servers,
        // A spawned child's prompt must read "depth: N (not root)" with
        // the child-agent reply doctrine, never the root identity.
        rlm_depth: config.rlm_depth.unwrap_or(0),
        // An empty contract (a state with no outputs) has nothing to emit.
        factory_child: config.factory_child.then_some(
            if config.factory_contract.as_ref().is_some_and(|contract| {
                pa_factory::Contract::from_json(contract)
                    .is_ok_and(|contract| !contract.outputs.is_empty())
            }) {
                crate::prompts::FactoryChild::Emit
            } else {
                crate::prompts::FactoryChild::FinalMessage
            },
        ),
        refine_child: config.refine_child,
        daemonless: config.daemonless,
        // The daemonless cell-wait line must match the wiring: the
        // budget arms only where a completion lane exists.
        cell_wait_budget: cell_timeout_ms.is_some_and(|ms| ms > 0),
        can_spawn: config.rlm_subagent_host.is_some(),
        subagent_effort: config.subagent_effort,
        agent_dir: config.agent_dir.clone(),
    };
    let (system_prompt, model_prompt_errors) = system_prompt_inputs.build(&model_info);
    if !model_prompt_errors.is_empty() {
        boot_notice_rows
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(crate::prompts::model_prompts::model_prompt_error_message(
                &model_prompt_errors,
            ));
    }

    // Captured before the digest context moves the local harness dir and
    // the loop wiring moves the session model: the factory host bridge's
    // config (the #3184 capture pattern).
    let factory_local_harness_dir = local_harness_dir.clone();
    let factory_session_model = Some(model.clone());
    // Harness digest inputs: global state from the agent dir, local state
    // from the session artifacts (or the daemon-owned conversation log), and
    // the interfaces the digest may reference.
    let digest_context = super::harness_digest::HarnessDigestContext {
        global_dir: crate::refinement::get_global_harness_state_dir(&config.agent_dir),
        local_dir: local_harness_dir,
        include_ipython: active_tool_names
            .iter()
            .any(|name| name == PYTHON_TOOL_NAME),
        include_shell_examples: active_tool_names.iter().any(|name| name == "bash"),
        include_refine: model_visible_skills.iter().any(|skill| {
            !skill.disable_model_invocation
                && skill.name == crate::prompts::system_prompt::REFINE_SKILL_NAME
        }),
    };
    let (existing_messages, has_thinking_entry, has_service_tier_entry) = {
        let session = wiring.session.lock().await;
        let messages = super::compact_session::rebuilt_context_after_compaction(&session);
        let messages = if super::refinement_gate::enabled(Some(&refinement_settings)) {
            messages
        } else {
            super::refinement_gate::without_refinements(messages)
        };
        let has_thinking_entry = session.has_thinking_level();
        let has_service_tier_entry = session.has_service_tier();
        (messages, has_thinking_entry, has_service_tier_entry)
    };
    if let (Some(active_log), Some(origin_log)) = (
        active_conversation_log.as_deref(),
        prompt_conversation_log_path.as_deref(),
    ) {
        if active_log != origin_log {
            let has_notice = {
                let session = wiring.session.lock().await;
                super::fork_notice::has_notice_on_active_branch(&session, active_log)
            };
            if !has_notice {
                boot_notice_rows
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(super::fork_notice::notice_message(active_log, origin_log));
            }
        }
    }
    // Skill problems report once, when a root session starts fresh: a
    // revived session or a child of the same cwd would repeat them.
    if !skill_problems.is_empty()
        && existing_messages.is_empty()
        && config.rlm_depth.unwrap_or(0) == 0
    {
        // No tracing subscriber is installed; the daemon's per-worker log
        // captures stderr.
        for problem in &skill_problems {
            eprintln!(
                "Warning: skill {} ({}): {}",
                problem.name,
                problem.path,
                problem.describe()
            );
        }
        boot_notice_rows
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(super::skill_problems_notice::notice_message(
                &skill_problems,
            ));
    }
    let thinking_level = config.thinking_level.unwrap_or(ThinkingLevel::Off);
    {
        let mut session = wiring.session.lock().await;
        if existing_messages.is_empty() {
            session.append_model_change(&model.provider, &model.id)?;
            session.append_thinking_level_change(&format!("{thinking_level:?}").to_lowercase())?;
        } else if !has_thinking_entry {
            session.append_thinking_level_change(&format!("{thinking_level:?}").to_lowercase())?;
        }
        if existing_messages.is_empty() || !has_service_tier_entry {
            session.append_service_tier_change(Some(service_tier_preference))?;
        }
    }
    // Session entries cross through the shared wire shape (same conversion
    // the compaction rebuild uses).
    let initial_messages = if existing_messages.is_empty() {
        None
    } else {
        Some(
            existing_messages
                .into_iter()
                .filter_map(|message| {
                    let value = serde_json::to_value(&message).ok()?;
                    serde_json::from_value(value).ok()
                })
                .collect(),
        )
    };

    // One wiring per session owns the flag probe, the JSONL log, and the prompt-build
    // correlation state; the wrappers pass straight through while the flag is off.
    let request_timing_wiring = std::sync::Arc::new(
        super::request_timing::RequestTimingWiring::new(
            std::sync::Arc::new(move || {
                super::request_timing::is_request_timing_enabled(request_timing_settings)
            }),
            super::request_timing::RequestTimingLog::new(&config.agent_dir),
        )
        .with_payload_capture(super::request_timing::RequestPayloadCapture::new(
            &config.agent_dir,
        )),
    );
    // Semantic edges (TS `semantic-edges.ts`): the recorder opens this
    // session's request-id ledger, and its stream wrapper goes OUTERMOST
    // over the timing-instrumented fn (TS `sdk.ts` instruments first, the
    // `AgentSession` constructor wraps semantic edges over it). The side
    // question keeps the pre-semantic fn, so its calls carry no id.
    let timing_stream_fn = super::request_timing::instrument_stream_fn(
        std::sync::Arc::clone(&request_timing_wiring),
        stream_fn,
    );
    // The side question's agent converts with the loop default, not the
    // session's `convert_to_llm`, so the image gate rides its stream fn.
    let side_question_stream_fn = super::image_gate::gate_stream_fn(
        refinement_settings.reopen(),
        std::sync::Arc::clone(&timing_stream_fn),
    );
    let semantic_recorder = config.semantic_edges.take().map(|identity| {
        std::sync::Arc::new(super::semantic_edges::SemanticEdgeRecorder::open(identity))
    });
    let agent_stream_fn = match &semantic_recorder {
        Some(recorder) => {
            super::semantic_edges::wrap_stream_fn(std::sync::Arc::clone(recorder), timing_stream_fn)
        }
        None => timing_stream_fn,
    };
    let agent = Agent::new(AgentOptions {
        // Every request in the session carries this identity: providers key prompt caching
        // (`prompt_cache_key`), session headers, and WebSocket/`previous_response_id` reuse on it
        // (TS `sdk.ts` passes `sessionManager.getSessionId()`).
        session_id: Some(session_id),
        initial_state: AgentInitialState {
            system_prompt: Some(system_prompt),
            model: Some(model),
            thinking_level: Some(thinking_level),
            tools: Some(tools),
            messages: initial_messages,
        },
        stream_fn: Some(agent_stream_fn),
        // The session conversion rules apply at the loop's LLM boundary
        // (TS `convertToLlm`): bookkeeping custom rows drop, everything
        // else (the harness digest included) becomes a user turn.
        convert_to_llm: Some(super::request_timing::instrument_convert_to_llm(
            std::sync::Arc::clone(&request_timing_wiring),
            super::refinement_gate::convert_to_llm(refinement_settings.reopen()),
        )),
        // The Rust engine wires no transform, so the instrumented seam
        // wraps a pass-through that marks the turn's dispatch moment.
        transform_context: Some(super::request_timing::instrument_transform_context(
            std::sync::Arc::clone(&request_timing_wiring),
            super::request_timing::pass_through_transform(),
        )),
        should_stop_after_turn: {
            let steering = config.queued_steering_probe.take();
            let boundary = config.should_stop_after_turn.take();
            Some(std::sync::Arc::new(move |context| {
                let steering = steering.clone();
                let boundary = boundary.clone();
                Box::pin(async move {
                    if steering.as_ref().is_some_and(|probe| probe()) {
                        return Ok(true);
                    }
                    match boundary {
                        Some(hook) => hook(context).await,
                        None => Ok(false),
                    }
                })
            }))
        },
        should_stop_before_turn: config.queued_steering_probe.clone(),
        steering_mode: config.steering_mode,
        follow_up_mode: config.follow_up_mode,
        on_run_start: {
            let spin_detector = std::sync::Arc::clone(&spin_detector);
            Some(std::sync::Arc::new(move || {
                spin_detector
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .reset();
            }))
        },
        ..Default::default()
    });

    let agent = Arc::new(agent);
    {
        let spin_detector = std::sync::Arc::clone(&spin_detector);
        agent
            .subscribe(move |event, _signal| {
                let spin_detector = std::sync::Arc::clone(&spin_detector);
                Box::pin(async move {
                    if crate::tools::busy_wait::should_reset_spin_detector(&event) {
                        spin_detector
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .reset();
                    }
                    Ok(())
                })
            })
            .await;
    }
    // The in-process bash-notice sinks bind their agent late: their
    // handlers registered before the agent existed.
    *bash_notice_agent
        .lock()
        .expect("bash notice agent slot lock") = Some(Arc::downgrade(&agent));
    // TS `_startRlmChildRun`'s spawn anchor: the `rlm.spawn` host handler
    // names the parent's in-flight turn through this weak seam (the
    // bridge is built before the agent exists, and a strong edge would
    // cycle the bridge -> agent -> kernel -> bridge graph).
    if let Some(recorder) = &semantic_recorder {
        let _ = wiring
            .rlm
            .semantic_spawn
            .set(super::rlm_host::SemanticSpawnAnchor {
                agent: Arc::downgrade(&agent),
                recorder: std::sync::Arc::clone(recorder),
            });
    }
    let telemetry_agent = std::sync::Arc::clone(&agent);
    let mut session = AgentSession::from_session_arc(
        agent.clone(),
        wiring.session.clone(),
        resources.prompts.clone(),
        super::refinement_gate::enabled(Some(&refinement_settings))
            .then_some(digest_context.clone()),
    )
    .await?;
    // Receipts that landed after their cell's tool result persist as
    // custom entries; the build patches them onto the rebuilt tool
    // results (TS `_restoreLateIpythonSentAgentMessages`).
    super::late_sent_messages::restore(&wiring.session, &agent).await;
    // Receipts that record while their cell's row has not landed yet
    // apply as the row lands (TS `_applyLateIpythonSentAgentMessages`):
    // the landing seam runs under the same lock as the state push, so
    // the live row and the persisted one both carry the receipt.
    agent.set_message_end_transform(Some(super::late_sent_messages::landing_transform(
        &wiring.session,
    )));
    session.set_auto_refine(auto_refine_allowed, auto_refine_gates);
    session.set_agent_dir(config.agent_dir.clone());
    session.set_usage_store(std::sync::Arc::clone(&wiring.usage_store));
    // Keep the context descriptor even while disabled, so re-enabling can load it.
    session.harness_digest = Some(digest_context);
    session.refinement_settings = Some(refinement_settings);
    // A disabled startup has never delivered its filtered digest. Defer that
    // first delivery without re-arming digests already consumed in a live session.
    if !session.harness_refinements_enabled() {
        session
            .digest_pending
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }
    // Every compaction path reads the session's resolved compaction
    // settings (TS `getCompactionSettings`): `/compact` matches the
    // `compact.*` turn-boundary tool's `keepRecentTokens`/`reserveTokens`.
    session.set_compaction_settings(crate::session_engine::compaction::CompactionSettings {
        threshold_percent: compaction_threshold_percent,
        enabled: compaction_settings.enabled.unwrap_or(true),
        reserve_tokens: compaction_settings
            .reserve_tokens
            .unwrap_or(crate::session_engine::compaction::DEFAULT_RESERVE_TOKENS),
        keep_recent_tokens: compaction_settings
            .keep_recent_tokens
            .unwrap_or(crate::session_engine::compaction::DEFAULT_KEEP_RECENT_TOKENS),
    });
    // Summarizer passes resolve their model through the `auxiliaryModel` setting
    // with the session model as fallback, so one-off prompts stay off the prompt-cache prefix.
    session.set_auxiliary_model_context(
        crate::session_engine::auxiliary_model::AuxiliaryModelContext {
            cwd,
            agent_dir: config.agent_dir.clone(),
        },
    );
    // The probe holds a WEAK reference: the engine owns the provisioner,
    // and a strong edge here would loop the graph.
    let kernel_state_probe: std::sync::Arc<
        dyn crate::session_engine::ipython_state::CompactionKernelProbe,
    > = std::sync::Arc::new(crate::session_engine::ipython_state::EngineOwnedProbe::new(
        std::sync::Arc::downgrade(&provisioner),
    ));
    session.set_kernel_state_probe(Some(kernel_state_probe));
    // The admission path's `/skill:` expansion reads the FULL loader
    // inventory (TS `_expandSkillCommand` expands from the loader); the
    // model-visible list only shapes the prompt, pre-import, and counts.
    session.set_skills(resources.skills.clone());
    session.set_image_model_router(config.image_model_router.clone());
    // The semantic-edge handoff: the daemon's child registry and retry
    // park read the recorder; the side question keeps the pre-semantic
    // fn so its calls carry no id.
    session.set_semantic_edges(semantic_recorder);
    session.set_side_question_stream_fn(side_question_stream_fn);
    // The armed image route never outlives the run that armed it (TS
    // `_clearModelOverrideWhenIdle`: the override drops once the turn is
    // idle, so a picker switch between turns is live immediately — the
    // settle's still-routed guard leaves the switched slot). The settle
    // here is idempotent: an un-armed episode's swap restores the slot
    // it already holds, and the next admission's own settle re-reads
    // fresh state either way.
    if let Some(router) = config.image_model_router.clone() {
        // A weak agent reference: the listener lives ON the agent, so a
        // strong edge would cycle and pin a dropped session's agent.
        let agent_at_end = std::sync::Arc::downgrade(&agent);
        agent
            .subscribe(move |event, _signal| {
                let router = router.clone();
                let agent_at_end = agent_at_end.clone();
                Box::pin(async move {
                    if matches!(event, pa_agent::types::AgentEvent::AgentEnd { .. }) {
                        (router.swap_target)(None);
                        // A leftover override would leak into a later
                        // `continue_run`'s loop config.
                        if let Some(agent) = agent_at_end.upgrade() {
                            agent.set_model_override(None);
                        }
                    }
                    Ok(())
                })
            })
            .await;
    }
    // Rows parked by a boot that settled mid-build merge in; later boots
    // push straight into the live session's queue.
    session.adopt_next_turn_rows(boot_notice_rows);

    // `refine.status` answers from the session's own flight counter: the
    // same Arc every refinement run holds its flight guard on.
    turn_boundary.bind_refinements_in_flight(session.refinements_in_flight.clone());
    turn_boundary.bind(super::turn_boundary::TurnBoundaryRuntime {
        agent,
        session: wiring.session.clone(),
        context_window: (model_context_window > 0).then_some(model_context_window),
        model_info: model_info.clone(),
    });

    // Installed only for depth-0 sessions: subagents never double-report.
    let telemetry = match (config.telemetry.take(), config.rlm_depth.unwrap_or(0)) {
        (Some(wiring), 0) => {
            let skill_counts = super::telemetry::SkillCounts {
                skill_count: model_visible_skills.len(),
                python_skill_count: python_skills.len(),
            };
            let installed = super::telemetry::install_session_telemetry(
                &telemetry_agent,
                &wiring,
                Some(skill_counts),
                std::sync::Arc::clone(&session_counters),
            )
            .await?;
            Some(std::sync::Arc::new(installed))
        }
        _ => None,
    };

    // The `skill_use_count` session counter counts through the session's
    // telemetry handle (installed once the telemetry composition decided
    // whether this session reports at all).
    if let Some(telemetry) = telemetry.as_ref() {
        session.set_skill_telemetry(telemetry.clone());
    }
    let goal_driver = wiring.runtime.goal_driver().clone();
    // Each row the session's durable store appends that bills a model call
    // outside the agent loop charges the running goal and telemetry run.
    let charge_goal = goal_driver.lock().await.billed_row_recorder();
    let charge_run = telemetry.clone();
    wiring
        .usage_store
        .observe_billed_rows(std::sync::Arc::new(
            move |row: &crate::session::billed_row::BilledRow| {
                charge_goal(&row.usage);
                if let Some(telemetry) = &charge_run {
                    telemetry.note_billed_call(&row.usage);
                }
            },
        ))
        .await;
    // The factory host bridge: registered from `create_session` (the #3184
    // pattern), so the daemon/TUI factory surface resolves against this
    // session's harness dirs, model registry, and the allowlist pin. The
    // kernel owns the runs; the bridge prefights and tunnels. Captured
    // before the loop wiring moves the session model and the digest moves
    // the local harness dir.
    let factory_host =
        super::factory_host::FactoryHost::new(super::factory_host::FactoryHostConfig {
            agent_dir: config.agent_dir.clone(),
            global_harness_dir: crate::refinement::get_global_harness_state_dir(&config.agent_dir),
            local_harness_dir: factory_local_harness_dir,
            session_model: factory_session_model,
            allowed_models: factory_allowed_models,
        });
    Ok(SessionEngine {
        session,
        live_skills: std::sync::RwLock::new(resources.skills.clone()),
        skills: resources.skills,
        live_skill_diagnostics: std::sync::RwLock::new(resources.skill_diagnostics.clone()),
        skill_diagnostics: resources.skill_diagnostics,
        live_prompt_templates: std::sync::RwLock::new(resources.prompts.clone()),
        prompt_templates: resources.prompts,
        agents_files: resources.agents_files,
        system_prompt_inputs: tokio::sync::Mutex::new(system_prompt_inputs),
        current_model_info: std::sync::RwLock::new(model_info),
        reload_config: ResourceReloadConfig {
            cwd: config.cwd,
            agent_dir: config.agent_dir,
            explicit_builtin_skill_overrides,
            additional_skill_paths: config.additional_skill_paths,
            additional_prompt_paths: config.additional_prompt_paths,
            hidden_controller_skills,
        },
        goal_driver,
        queued_goal_context_purge: config.queued_goal_context_purge.clone(),
        mcp_manager,
        turn_boundary,
        telemetry,
        usage_store: wiring.usage_store,
        factory_host,
        rlm_progress_notes: Arc::clone(&wiring.rlm.notes),
        provisioner,
    })
}

impl SessionEngine {
    /// After a model switch, the `model.info` handler, the usage
    /// estimate's context window, and the system prompt follow the model
    /// the session now runs. The agent loop reads the prompt when a run
    /// starts, so a run in flight keeps its prompt and the next run reads
    /// the new one. Model-prompt map errors were reported at creation.
    pub async fn update_model_facts(&self, model: &pa_types::ai::Model) {
        let model_info = super::turn_boundary::ModelInfo {
            id: model.id.clone(),
            provider: model.provider.clone(),
            input: model.input.clone(),
        };
        self.current_model_info
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone_from(&model_info);
        let (system_prompt, _) = {
            let inputs = self.system_prompt_inputs.lock().await;
            inputs.build(&model_info)
        };
        self.session.agent().set_system_prompt(system_prompt).await;
        super::turn_boundary::TurnBoundaryRequests::rebind_model_facts(
            &self.turn_boundary,
            model_info,
            (model.context_window > 0).then_some(model.context_window),
        );
    }

    /// The system prompt the session's next run sends.
    pub async fn system_prompt(&self) -> String {
        self.session.agent().system_prompt().await
    }

    /// A weak reference for lock-free kernel liveness probes without
    /// joining the strong ownership graph.
    pub fn kernel_provisioner_weak(
        &self,
    ) -> std::sync::Weak<crate::kernel::provisioner::IpythonKernelProvisioner> {
        std::sync::Arc::downgrade(&self.provisioner)
    }

    /// Whether the session's kernel has live background `bash()` work
    /// (TS `isSessionActive`'s `hasBackgroundWork`; the same read the
    /// daemon's liveness probe uses).
    #[must_use]
    pub fn has_background_bash(&self) -> bool {
        self.kernel_provisioner_weak()
            .upgrade()
            .and_then(|provisioner| provisioner.manager())
            .is_some_and(|manager| manager.has_background_work())
    }

    /// Whether the session's kernel has live backgrounded Python cells:
    /// detached cells whose terminal outcome is not yet admitted (the
    /// provisioner-level count, so a replacement manager cannot hide an
    /// older pending notice). Unlike [`Self::has_background_bash`],
    /// lingering background `bash()` handles do not count — the
    /// daemonless print drive must not stay open for a detached process
    /// the model left behind when it finished, while a cell that is
    /// still running keeps holding it.
    #[must_use]
    pub fn has_background_cells(&self) -> bool {
        self.kernel_provisioner_weak()
            .upgrade()
            .is_some_and(|provisioner| provisioner.pending_detached_completions() > 0)
    }

    #[must_use]
    pub fn has_awaited_bash_snapshots(&self) -> bool {
        self.kernel_provisioner_weak()
            .upgrade()
            .is_some_and(|provisioner| provisioner.pending_awaited_bash_snapshots() > 0)
    }

    /// Expand a `/skill:<name>` submission into its `<skill>` block for
    /// the accepted-turn row (TS `_expandSkillCommand`; the row the daemon
    /// emits before admission must match the text the model turn
    /// receives). Non-skill inputs pass through unchanged; the admitted
    /// turn's own expansion is idempotent over the block. The
    /// `skill_use_count` counter counts at the admission, not here.
    #[must_use]
    pub fn skills_snapshot(&self) -> Vec<crate::skills::Skill> {
        self.live_skills
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    #[must_use]
    pub fn skill_diagnostics_snapshot(&self) -> Vec<crate::skills::ResourceDiagnostic> {
        self.live_skill_diagnostics
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    #[must_use]
    pub fn prompt_templates_snapshot(&self) -> Vec<PromptTemplate> {
        self.live_prompt_templates
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Re-discover skills, diagnostics, MCP gating, and prompt templates from
    /// disk using the session's original explicit loader options and fresh
    /// settings. Synchronous so callers can run it off the async runtime.
    ///
    /// # Errors
    ///
    /// Returns any error produced by resource discovery.
    pub fn discover_reloaded_skills_and_prompts(&self) -> anyhow::Result<ReloadedResources> {
        let settings = crate::settings::SettingsManager::create(
            &self.reload_config.cwd,
            &self.reload_config.agent_dir,
        );
        let prompt_settings = settings.reopen();
        let (mcp_skill_overrides, mcp_generic_servers, _) = if tokio::runtime::Handle::try_current()
            .is_ok()
        {
            let global_settings = settings.global_settings().clone();
            let agent_dir = self.reload_config.agent_dir.clone();
            std::thread::scope(|scope| {
                scope
                    .spawn(move || crate::resources::mcp_gating(&global_settings, &agent_dir))
                    .join()
                    .map_err(|_| anyhow::anyhow!("MCP gating thread panicked"))
            })?
        } else {
            crate::resources::mcp_gating(settings.global_settings(), &self.reload_config.agent_dir)
        };
        let mut extra_builtin_skill_overrides =
            self.reload_config.explicit_builtin_skill_overrides.clone();
        extra_builtin_skill_overrides.extend(mcp_skill_overrides);
        let generic_mcp_servers = mcp_generic_servers;
        let resources = load_resources(ResourceLoaderOptions {
            cwd: self.reload_config.cwd.clone(),
            agent_dir: self.reload_config.agent_dir.clone(),
            settings: Some(settings),
            extra_builtin_skill_overrides,
            additional_skill_paths: self.reload_config.additional_skill_paths.clone(),
            additional_prompt_paths: self.reload_config.additional_prompt_paths.clone(),
            no_skills: false,
            no_prompt_templates: false,
            no_context_files: true,
            ..Default::default()
        })?;
        let model_visible_skills = resources
            .skills
            .iter()
            .filter(|skill| {
                !self
                    .reload_config
                    .hidden_controller_skills
                    .contains(&skill.name.as_str())
            })
            .cloned()
            .collect();
        Ok(ReloadedResources {
            skills: resources.skills,
            model_visible_skills,
            skill_diagnostics: resources.skill_diagnostics,
            prompt_templates: resources.prompts,
            generic_mcp_servers,
            settings: prompt_settings,
        })
    }

    /// Apply freshly discovered skills, diagnostics, kernel Python skills, and
    /// prompt templates to the live engine, `AgentSession`, provisioner, and
    /// system prompt (`<available_skills>`).
    pub async fn apply_reloaded_skills_and_prompts(&self, reloaded: ReloadedResources) {
        self.live_skills
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone_from(&reloaded.skills);
        self.live_skill_diagnostics
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone_from(&reloaded.skill_diagnostics);
        self.live_prompt_templates
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone_from(&reloaded.prompt_templates);
        self.session.replace_skills(reloaded.skills);
        self.session
            .replace_prompt_templates(reloaded.prompt_templates);
        self.provisioner
            .replace_python_skills(super::runtime_wiring::kernel_python_skills(
                &reloaded.model_visible_skills,
            ));

        let model_info = self
            .current_model_info
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let (system_prompt, _) = {
            let mut inputs = self.system_prompt_inputs.lock().await;
            inputs.skills = reloaded.model_visible_skills;
            inputs.generic_mcp_servers = reloaded.generic_mcp_servers;
            inputs.settings = reloaded.settings;
            inputs.build(&model_info)
        };
        self.session.agent().set_system_prompt(system_prompt).await;
    }

    pub fn expand_skill_submission(&self, text: &str) -> String {
        let skills = self
            .live_skills
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::skills::expand_skill_command(text, &skills).0
    }

    /// Record one late (fire-and-forget) `agent_message.send` receipt (TS
    /// `_recordLateIpythonSentAgentMessage`): the receipt persists as a
    /// custom entry and the newest matching `python_repl` tool result
    /// carries it in its `sentAgentMessages` details.
    ///
    /// # Errors
    ///
    /// Returns the persistence failure so the embedding cannot report successful quiescence.
    pub async fn record_late_sent_agent_message(
        &self,
        tool_call_id: &str,
        message: crate::kernel::shared::KernelSentAgentMessage,
    ) -> anyhow::Result<()> {
        super::late_sent_messages::record(
            self.session.session_handle(),
            self.session.agent(),
            tool_call_id,
            &message,
        )
        .await
    }

    /// Withdraw the queued goal-context turns: a minted continuation waiting
    /// in the embedding's queue never runs behind a paused/cleared/replaced goal.
    pub fn purge_queued_goal_contexts(&self) {
        if let Some(purge) = &self.queued_goal_context_purge {
            purge();
        }
    }

    /// Prompt the session (delegates to `AgentSession::prompt`).
    ///
    /// # Errors
    ///
    /// Returns the underlying turn admission error: an invalid prompt, an
    /// already-busy session under its admission rule, or the turn's own failure.
    pub async fn prompt(
        &self,
        text: &str,
        options: PromptOptions,
    ) -> anyhow::Result<PromptOutcome> {
        self.session.prompt(text, options).await
    }

    /// Tear the kernel down now with a final namespace snapshot, for a host that
    /// ends the session but keeps the engine alive; dropping the engine tears the kernel down too.
    /// The session's cached Codex WebSocket closes with it (TS `cleanupSessionResources` on
    /// dispose), so a worker that replaces its session does not hold the old socket until the
    /// idle expiry.
    ///
    /// # Panics
    ///
    /// Panics if the refinement-cancellation mutex is poisoned.
    pub async fn dispose_kernel(&self) {
        self.session
            .refinement_cancel
            .lock()
            .expect("refinement cancellation lock")
            .abort();
        if let Some(session_id) = self.session.agent().session_id() {
            pa_ai::codex_debug::close_websocket_sessions(Some(session_id));
        }
        self.provisioner.dispose(None).await;
    }

    /// Release the kernel with a final namespace snapshot, revivable: the next
    /// kernel use boots a fresh kernel and revives the flushed snapshot.
    pub async fn stop_kernel_snapshot(&self) {
        self.provisioner
            .stop_kernel(Some(crate::kernel::shared::KernelShutdownOptions {
                snapshot: true,
                drain_host_requests: true,
            }))
            .await;
    }

    /// One factory activity over this session's live kernel: the `/factory`
    /// view's bridge lane (graph/status/watch/run/stop/resume, plus the
    /// machine library's list/graph reads, and the arming-free `peek`
    /// the all-session overview polls through). A `run` prefights the spec's
    /// declared models first (allowlist pin, request auth) so a doomed run
    /// fails before any child spawns; then the out-of-band frame carries
    /// the request into the kernel's executor, which owns the run registry.
    ///
    /// # Errors
    ///
    /// Returns an error when the arguments are invalid, the preflight
    /// fails, the session has no running kernel, or the kernel request
    /// fails or does not settle.
    pub async fn factory_activity(
        &self,
        action: &str,
        run_id: Option<&str>,
        spec_id: Option<&str>,
        timeout_ms: Option<u64>,
        entry: Option<&serde_json::Value>,
        instance: Option<&serde_json::Value>,
    ) -> anyhow::Result<serde_json::Value> {
        let request = super::factory_host::FactoryActivityRequest::parse(
            action, run_id, spec_id, timeout_ms, entry, instance,
        )?;
        if request.action == "run" {
            let spec_id = request
                .spec_id
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("factory activity run requires specId"))?;
            // The preflight reads the harness states, the model catalog,
            // and the auth caches from disk — blocking work off the
            // executor (the daemon's established settings-read posture:
            // `spawn_blocking`, never the async lane), so a stalled
            // filesystem can never stall the worker's other activity.
            let host = self.factory_host.clone();
            let spec_id = spec_id.to_string();
            let preflight = tokio::task::spawn_blocking(move || host.preflight_run(&spec_id))
                .await
                .map_err(|join| anyhow::anyhow!("factory run preflight join failed: {join}"))?;
            preflight?;
        }
        // The machines page's drill-in (`library` with a machine name) is an
        // explicit open: it starts the kernel that builds the machine's
        // graph. Every other action (the dock's run polling among them)
        // never builds one.
        let manager = if request.action == "library" {
            self.provisioner.ensure(None, None).await?
        } else {
            self.provisioner
                .manager()
                .ok_or_else(|| anyhow::anyhow!("Kernel is not running"))?
        };
        manager
            .factory_activity(
                request.action,
                request.run_id.as_deref(),
                request.spec_id.as_deref(),
                request.timeout_ms,
                request.selector,
            )
            .await
    }

    /// Out-of-band kernel bash activity, scoped to this session's live kernel.
    ///
    /// # Errors
    ///
    /// Returns an error when the session has no running kernel, or the
    /// kernel's bash-activity validation or request fails.
    pub async fn bash_activity(
        &self,
        action: &str,
        activity_id: Option<&str>,
        lines: usize,
    ) -> anyhow::Result<serde_json::Value> {
        let manager = self
            .provisioner
            .manager()
            .ok_or_else(|| anyhow::anyhow!("Kernel is not running"))?;
        manager.bash_activity(action, activity_id, lines).await
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod append_system_tests;

#[cfg(test)]
mod billed_row_tests;
