//! The real agent-session engine for daemon workers: a pa-core session
//! over the shared provider adapter, driven through the daemon's
//! `SessionEngine` contract. Assistant updates forward to the emit
//! callback as they arrive — never buffered until the turn settles.

use std::sync::Arc;

use serde_json::{json, Value};

use crate::agent_messaging::{LinkAgentMessageController, LinkAgentObserveController};
use crate::model_allowlist::DaemonAllowlist;
use crate::overflow_compaction::{OverflowArmRun, OverflowRecovery};
use pa_agent::abort::AbortController;
use pa_agent::types::StopReason;
use pa_core::kernel::shared::HostRequestHandlers;
use pa_core::session_engine::agent_messaging::{
    register_agent_message_host_handlers, register_agent_observe_host_handlers,
};
use pa_core::session_engine::engine::{SessionEngine as CoreSessionEngine, SessionEngineConfig};
use pa_core::session_engine::provider_adapter::{
    json_round_trip, map_thinking_level, switchable_stream_fn_with_live_auth, ProviderTarget,
};
use pa_core::session_engine::session_commands::{
    execute_session_command, SessionCommandExecution, SessionCommandParams,
};
use pa_types::ai::Model;

use crate::auto_compaction::{AutoCompactionRun, EmptyReplyCompactionRun};
use crate::engine::{
    BranchSummaryOutcome, BranchSummaryRequest, BranchSummaryRun, CompactionOutcome,
    CompactionRequest, CompactionRun, EngineEvent, EngineModelSelection, PromptRequest,
    SessionEngine, SideQuestionOutcome, SideQuestionRequest,
};
use crate::goal_continuation::GoalBoundary;
use crate::image_route::ImageRoute;
use crate::rlm_children::{ParentIdentity, SupervisorChildSessions, DEFAULT_RLM_MAX_DEPTH};

// The test mass (the faux harness and the in-file unit battery) moved to
// the child module at the same tree position (agent_engine::tests); the
// FAUX_TEST_LOCK re-export keeps the facade's FAUX_TEST_LOCK paths stable
// for the sibling test modules (overflow_compaction, compact_autorefine,
// session_navigation).
#[cfg(test)]
pub(crate) mod tests;

#[cfg(test)]
pub(crate) use tests::FAUX_TEST_LOCK;

mod goalcore;
mod lifecycle;
mod turn_types;

pub(crate) use goalcore::GoalWakeKind;

use turn_types::{
    aborted_message, drop_trailing_assistant, retry_event_to_engine_event, BoundaryRun,
    TurnAdmission, TurnOnce, TurnPrompt, TurnResult,
};

mod model;

pub(crate) use model::saved_session_context_from_parts;

mod config;
mod core_state;

mod artifacts;

pub(crate) use artifacts::artifact_reference;

pub use config::AgentEngineConfig;
pub(crate) use config::AutonomousAdmission;
pub(crate) use config::CreateSessionResources;
pub use config::SupervisorLinkConfig;
use config::{GoalRuntimeHandles, ModelResolutionWarning, RestoredSessionModel};

mod reload;
mod session_engine_impl;

mod turn;

/// The live quota park: parked on a provider-reported usage reset, resumed
/// by a durable one-shot wake; while parked, no model calls run.
#[derive(Debug, Clone)]
pub(crate) struct QuotaParkState {
    /// Parks consumed in this quota episode; bounded by `max_parks`.
    pub(crate) park_count: u32,
    /// Wall-clock wake time for the current park (epoch ms).
    pub(crate) resume_at_ms: u64,
    pub(crate) job_id: Option<String>,
    /// Wake re-arms without a resume; bounded by
    /// [`QUOTA_WAKE_MAX_RETRIES`].
    pub(crate) wake_retries: u32,
}

pub(crate) const QUOTA_WAKE_RETRY_DELAY_MS: u64 = 60_000;

/// A park that can never wake is dropped instead of parked forever.
pub(crate) const QUOTA_WAKE_MAX_RETRIES: u32 = 3;

/// The session's snapshot-flushing kernel stop as a boxed-future factory.
pub(crate) type SettledKernelRelease =
    std::sync::Arc<dyn Fn() -> futures::future::BoxFuture<'static, ()> + Send + Sync>;

/// A captured prompt boundary: an empty transcript or a stable durable leaf.
/// The owning slot's None means no worker boundary has been supplied.
#[derive(Clone, PartialEq, Eq)]
enum PromptContextBoundary {
    Empty,
    Leaf(String),
}

/// A [`SessionEngine`] running real agent turns.
pub struct AgentSessionEngine {
    pub(crate) runtime: crate::async_safe_runtime::AsyncSafeRuntime,
    pub(crate) config: AgentEngineConfig,
    /// The session-scoped ACP MCP store, shared with the core engine's prompt gating.
    pub(crate) mcp: std::sync::Arc<std::sync::Mutex<pa_core::mcp::McpManager>>,
    /// The last turn error and when it was recorded (operator directive
    /// 2026-12-06): set when a turn settles with `StopReason::Error`,
    /// cleared by the next clean assistant reply; the summary surfaces it
    /// so an inspecting sibling sees why an errored session dropped to
    /// idle.
    pub(crate) last_turn_error: std::sync::Mutex<Option<(String, i64)>>,
    pub(crate) late_agent_message_sink:
        std::sync::Mutex<Option<pa_core::LateSentAgentMessageHandler>>,
    /// Whether this run's usage crossed the goal's token budget: the boundary
    /// mints the budget-limit wrap-up steer. Shared with the agent-loop
    /// subscription (a plain field cannot cross the 'static handler).
    pub(crate) goal_budget_crossed: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// The session-input probe: the goal continuation mint defers while it reports queued work.
    pub(crate) goal_input_probe: std::sync::Mutex<Option<crate::engine::SessionInputProbe>>,
    /// Minted goal follow-ups admit through the turn runner's queue lanes
    /// (steering for the budget steer, follow-up for the continuation).
    pub(crate) goal_admission_sink: std::sync::Mutex<Option<crate::engine::GoalAdmissionSink>>,
    /// The queued-goal-context purge (TS `_clearQueuedGoalContexts`):
    /// invoked by pause/clear/start and `goal.complete`.
    pub(crate) goal_queue_purge: std::sync::Mutex<Option<std::sync::Arc<dyn Fn() + Send + Sync>>>,
    /// `true` once the current goal deferral armed its one background-skip
    /// fallback wake (the wake may have fired since); retiring the goal wakes
    /// (`cancel_goal_wake`: the mint, the goal's transitions, a new arming)
    /// clears it.
    pub(crate) background_skip_wake_armed: std::sync::atomic::AtomicBool,
    /// The stale-row guard's DURABLE terminal row, deferred until after the
    /// context adoption; `Some` between the seed and the flush.
    pub(crate) stale_goal_terminal_pending: std::sync::Mutex<Option<pa_core::goals::GoalState>>,
    /// The kernel-notice queue seams: `bash.completed` and `factory.progress`
    /// admit through the steering lane, `bash.consumed` withdraws a completion
    /// row. `None` outside a daemon worker.
    pub(crate) kernel_notice_sink: std::sync::Mutex<Option<crate::engine::KernelNoticeSink>>,
    /// The session's shared cell wake (stable across session rebuilds): a user
    /// message or inbox arrival fires it so a running cell's wait ends early
    /// and the work auto-backgrounds.
    pub(crate) cell_wake: std::sync::Arc<pa_core::kernel::cell_wake::CellWake>,
    pub(crate) bash_consumed_sink: std::sync::Mutex<Option<crate::engine::BashConsumedSink>>,
    /// The worker's background-work settle seam: wakes the turn runner.
    pub(crate) background_work_settled_sink:
        std::sync::Mutex<Option<pa_core::kernel::shared::BackgroundWorkSettledCallback>>,
    /// The current session's agent inbox store (the notice sink routes
    /// `bash.completed`/`factory.progress` messages into it); set at
    /// every session build.
    pub(crate) inbox:
        std::sync::Mutex<Option<std::sync::Arc<pa_core::session_engine::inbox::SessionInbox>>>,
    /// The worker's post-drain inbox seam (see `set_inbox_read_hook`).
    pub(crate) inbox_read_hook:
        std::sync::Mutex<Option<pa_core::session_engine::inbox::InboxReadHook>>,
    /// Wakes `run_turn_once` when `abort_in_flight_turn` fires so aborts
    /// arriving during `<pickup, AgentStart>` or silent provider waits are
    /// never dropped even before `Agent::inner.run` is installed.
    pub(crate) turn_abort_notify: std::sync::Arc<tokio::sync::Notify>,
    /// Per-session frequency-based inbox router (inline vs pull-mode).
    pub(crate) inbox_router: std::sync::Arc<pa_core::session_engine::inbox::InboxRouter>,
    /// The routing settings the latest arrival read; the wake row's delivery
    /// check reuses them instead of reading settings again.
    pub(crate) inbox_routing: std::sync::Mutex<pa_core::session_engine::inbox::InboxRoutingConfig>,
    pub(crate) quota_park: std::sync::Arc<std::sync::Mutex<Option<QuotaParkState>>>,
    /// Whether the settled turn parked: the park's pause, not the goal's death.
    pub(crate) quota_parked_this_run: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// The queue delivery modes: seeded from the start config, switched live;
    /// `None` keeps the default ("one-at-a-time").
    queue_modes: std::sync::Mutex<(Option<String>, Option<String>)>,
    /// `true` while this session still owns an active or paused scheduled job
    /// (must not lose its kernel). `None` keeps the release open.
    pub(crate) registered_jobs_probe:
        std::sync::Mutex<Option<std::sync::Arc<dyn Fn() -> bool + Send + Sync>>>,
    /// The worker-owned session file (conversation-log path), set at create.
    session_file: std::sync::Mutex<Option<std::path::PathBuf>>,
    /// Tree-scoped ephemeral swarm board path for `--no-session` trees.
    pub(crate) board_path: std::sync::Mutex<Option<std::path::PathBuf>>,
    /// The authoritative model selection: the process fallback, re-bound when
    /// a create carries explicit wire flags.
    selection: std::sync::RwLock<EngineModelSelection>,
    /// The restored-from-session decision, scoped to the file it was computed
    /// for: a revived session's saved model (or the fallback message); an
    /// explicit flag wins.
    restored_model: std::sync::Mutex<Option<RestoredSessionModel>>,
    model_resolution_warning: std::sync::Mutex<ModelResolutionWarning>,
    /// Whether the create continued an existing session file: a continuing
    /// session keeps its own model, so the startup chain records no default fallback.
    startup_is_continuing: std::sync::atomic::AtomicBool,
    /// The session runtime config the reset returns to at every restore: the
    /// create's flags survive every replacement; a mid-session `/model` switch
    /// belongs to the session it switched.
    initial_selection: std::sync::RwLock<EngineModelSelection>,
    /// The resolved effective thinking level, computed once at create so
    /// summary/state polls during a live turn stay side-effect-free.
    effective_thinking: std::sync::RwLock<Option<pa_types::ai::ModelThinkingLevel>>,
    /// The session's resolved delegation effort (the create flag or the
    /// settings default): the prompt layer's input and the spawn
    /// step-down seed. `None` is a session without the knob.
    subagent_effort: std::sync::RwLock<Option<pa_types::ai::SubagentEffort>>,
    pub(crate) service_tier: std::sync::RwLock<Option<pa_types::ai::ServiceTier>>,
    /// The `transport` setting, read by the built session's stream on every
    /// request that did not pin a transport: seeded from settings at build,
    /// replaced live by `set_transport`.
    pub(crate) transport: Arc<std::sync::RwLock<pa_core::settings::TransportSetting>>,
    /// Built once on the first prompt, reused across prompts: long-running
    /// arms clone the Arc and release this mutex before their awaits, so
    /// every read seam answers while a turn streams.
    pub(crate) session: Arc<tokio::sync::Mutex<Option<Arc<CoreSessionEngine>>>>,
    core_state: std::sync::Mutex<core_state::CoreSessionState>,
    threshold_yielded: Arc<std::sync::atomic::AtomicBool>,
    threshold_checks_enabled: Arc<std::sync::atomic::AtomicBool>,
    /// Snapshot `(leaf_id, live_message_count)` recorded when an automatic
    /// threshold check skipped as `TooShort`; suppresses duplicate checks while
    /// history is unchanged and clears automatically once the transcript grows.
    pub(crate) too_short_skip_snapshot: std::sync::Mutex<Option<(Option<String>, usize)>>,
    /// The build gate: at most one `build_session` in flight; the eager build
    /// and the first demand seam meet at one build.
    pub(crate) session_build: tokio::sync::Mutex<()>,
    /// A branch move that landed before the first turn: consumed at build so
    /// the session starts on the moved branch.
    pending_branch: std::sync::Mutex<Option<Vec<pa_types::session::FileEntry>>>,
    /// The worker's captured pre-admission boundary; None means unset.
    prompt_context_boundary: std::sync::Mutex<Option<PromptContextBoundary>>,
    /// The `goal_update` payload a branch rebuild's goal reload stashed,
    /// taken by the worker that announces it. `None` when it changed nothing.
    reloaded_goal_update: std::sync::Mutex<Option<Value>>,
    /// The provider target the stream reads per call; `set_model` swaps the
    /// slot so the live session follows without a rebuild.
    pub(crate) provider_target: std::sync::Arc<
        std::sync::RwLock<Option<pa_core::session_engine::provider_adapter::ProviderTarget>>,
    >,
    /// The OAuth integration the request-auth resolution refreshes expired
    /// credentials through: production uses the built-in
    /// [`pa_core::auth::ProviderOAuth`] (TS delegates to the oauth
    /// registry on every auth-storage instance), set once at
    /// construction; tests swap a scripted integration in before the
    /// engine is shared. Read once per resolution.
    pub(crate) request_auth_oauth: std::sync::Arc<dyn pa_core::auth::OAuthIntegration>,
    /// The engine's long-lived request-auth registry and the store it owns
    /// (TS's single `ModelRegistry`/`AuthStorage` instance): built over a
    /// store from `request_auth_oauth`, rebuilt at the session build and a
    /// model switch, and reused for every provider call in between, so a
    /// failed `reload()` keeps the last read's data — a transiently-held
    /// document lock or a corrupt auth.json is not a logout.
    pub(crate) request_auth_registry: std::sync::Mutex<Option<pa_core::models::ModelRegistry>>,
    /// The provider the selection's explicit key was configured for: the
    /// key serves that provider only (see
    /// [`Self::selection_api_key_for`]).
    pub(crate) selection_api_key_provider: std::sync::RwLock<Option<String>>,
    /// One shared supervisor-link client: agent messaging and RLM children
    /// multiplex the same connection.
    link: Arc<crate::supervisor_link::SupervisorLink>,
    /// Supervisor-backed RLM children; `None` for standalone workers.
    pub(crate) children: Option<Arc<SupervisorChildSessions>>,
    /// The in-flight refinement children, keyed by the child's stable
    /// `rlm_child_id` for the settle's terminal hook.
    pub(crate) refine_flights: std::sync::Mutex<
        std::collections::HashMap<String, crate::refine_children::RefineChildFlight>,
    >,
    /// The settled refinement children's outcomes, oldest first: each waits
    /// for the session's idle boundary, where it applies, so the apply
    /// never interleaves with a running turn's rows.
    pub(crate) pending_refine_outcomes:
        std::sync::Mutex<Vec<crate::refine_children::PendingRefineOutcome>>,
    /// Count of settled refinement outcomes still owed to the session (parked
    /// or currently applying/emitting). Incremented when a child parks its
    /// outcome and decremented only after the runner emits its rows and event
    /// (or when `abandon_refine_children` drops parked outcomes). The worker's
    /// idle and quiescence barriers hold while non-zero so a headless run
    /// never finishes with an unapplied refinement outcome.
    pub(crate) refine_outcomes_owed: std::sync::atomic::AtomicUsize,
    /// Worker idle notifier wired alongside `work_notify` so abandoning parked
    /// refine outcomes wakes quiescence waiters waiting on `refine_outcome_owed`.
    pub(crate) refine_idle_notify: std::sync::Mutex<Option<std::sync::Arc<tokio::sync::Notify>>>,
    /// Orders refinement-child admissions (prepare, spawn, flight record,
    /// prompt release) against an abandon.
    pub(crate) refine_spawn_lock: tokio::sync::Mutex<()>,
    /// The worker-installed summary-delta sink, adopted onto every built
    /// session. `None` without a worker pump.
    compaction_summary_sink:
        std::sync::Mutex<Option<pa_core::session_engine::compaction_exec::SummaryDeltaSink>>,
    /// The worker's accepted-note announcer, threaded into every session
    /// build; `None` without a worker pump.
    progress_note_emit:
        std::sync::Mutex<Option<pa_core::session_engine::rlm_host::RlmProgressNoteEmit>>,
    /// The worker's roster push queue, fired when background work settles
    /// so the roster refreshes without waiting for a wake turn.
    roster_push_hook: std::sync::Mutex<Option<std::sync::Arc<dyn Fn() + Send + Sync>>>,
    usage_store: std::sync::Mutex<
        Option<std::sync::Arc<dyn pa_core::session_engine::usage_store::UsageStore>>,
    >,
    own_summary: std::sync::Arc<std::sync::Mutex<Option<Value>>>,
    pub(crate) create_resources: std::sync::RwLock<CreateSessionResources>,
    pub(crate) autonomous:
        std::sync::Arc<tokio::sync::Mutex<pa_core::autonomous::AutonomousRuntimeState>>,
    /// The continuation policy the turn loop consults after every settled
    /// turn. Product default: the shell-gate driver in the session cwd;
    /// harnesses replace it via
    /// [`AgentSessionEngine::set_autonomous_driver`].
    pub(crate) autonomous_driver:
        std::sync::RwLock<std::sync::Arc<dyn pa_core::autonomous::AutonomousDriver>>,
    /// Whether `autonomous_driver` still holds the product default: a cwd
    /// rebind swaps the default but must keep an injected one.
    autonomous_driver_default: std::sync::atomic::AtomicBool,
    /// The continuation the threshold arm minted ahead of the boundary's
    /// compaction, held for the queued `followUp` admission.
    pub(crate) held_autonomous_continuation: std::sync::Mutex<Option<String>>,
    pub(crate) autonomous_admission: std::sync::Mutex<Option<AutonomousAdmission>>,
    /// Whether the in-run hook deferred the continuation behind unsettled
    /// RLM descendant work: the settle hook delivers it.
    pub(crate) autonomous_awaits_rlm_work: std::sync::atomic::AtomicBool,
    /// The engine's own arc: the in-run continuation hook upgrades the weak so the agent's loop
    /// never pins the engine.
    pub(crate) self_weak: std::sync::Mutex<Option<std::sync::Weak<AgentSessionEngine>>>,
    pub(crate) autonomous_queue_purge:
        std::sync::Mutex<Option<std::sync::Arc<dyn Fn() + Send + Sync>>>,
    /// The session's live working directory, shared with the MCP user-servers
    /// closure so a [`SessionEngine::set_cwd`] rebind is visible to it.
    cwd: std::sync::Arc<std::sync::RwLock<std::path::PathBuf>>,
    /// This session's RLM recursion depth (0 for top-level): gates the kernel `refine.*` host
    /// requests.
    rlm_depth: std::sync::atomic::AtomicU32,
    /// Whether this session runs a factory state (its create carried a
    /// factory run tag): selects the child prompt's factory line.
    factory_child: std::sync::atomic::AtomicBool,
    /// The factory state's output contract from the create, which the
    /// engine registers as the child's `factory.emit` and `factory.inputs`.
    factory_contract: std::sync::Mutex<Option<serde_json::Value>>,
    /// Whether this session is a refinement child (its create's
    /// runtimeMetadata kind is `refine`): its final message is the proposal
    /// its parent applies, and it neither writes harness entries nor spawns.
    refine_child: std::sync::atomic::AtomicBool,
    /// The depth bound's source stamp (`default` | `env` | `global` |
    /// `inherited` | `chat`).
    rlm_max_depth_source: std::sync::Mutex<&'static str>,
    /// A `set_rlm_max_depth` that landed before the first turn: the durable
    /// entry parks here and flushes at build.
    pending_max_depth: std::sync::Mutex<Option<u64>>,
    /// The resolved faux model, registered once per engine so scripts span
    /// turns. Verification harness only; never set by the product.
    faux_model: std::sync::OnceLock<Model>,
    /// One compact-and-retry attempt per context overflow.
    pub(crate) overflow_recovery: std::sync::Mutex<OverflowRecovery>,
    /// The image-model route armed for the dispatched episode, re-applied at
    /// every model-turn attempt so retries keep serving it; cleared when the
    /// episode settles.
    pub(crate) image_route: std::sync::Mutex<Option<ImageRoute>>,
    /// The model-state writers' fence (`set_model`, the build, the
    /// failover switch and restore, the image-route apply/clear): serializes
    /// `model_switch_generation` checks with `provider_target`, live agent
    /// model/thinking, turn-boundary model facts, and in-memory persistence
    /// writes so the last writer leaves the newest target standing.
    pub(crate) reload_lock: std::sync::Arc<tokio::sync::Mutex<()>>,
    /// Monotonic counter bumped on every explicit `switch_model` call:
    /// provider-failover restore skips when a mid-turn user switch moved
    /// the session model after the failover snapshot.
    pub(crate) model_switch_generation: std::sync::Arc<std::sync::atomic::AtomicU64>,

    /// Turn-boundary runs and the prompt-route `/compact` register their controller here;
    /// [`SessionEngine::abort_auto_compaction`] aborts whatever holds it.
    pub(crate) auto_compaction_abort: std::sync::Mutex<Option<std::sync::Arc<AbortController>>>,
    /// The model-allowlist refusal telemetry, shared with the RLM children
    /// host (one lazily-built client per worker).
    pub(crate) model_refusal_telemetry:
        std::sync::Arc<crate::model_allowlist::ModelRefusalTelemetry>,
    /// This session's semantic-edge identity (TS
    /// `semanticEdgeLedgerPath`/`semanticParentSessionId`/
    /// `semanticSpawnedByRequestId`): stamped by `configure_rlm_identity`
    /// from the create's semantic spawn origin and read once per session
    /// build, so every build's recorder reopens the same ledger and
    /// re-registration stays idempotent.
    pub(crate) semantic_identity:
        std::sync::Mutex<Option<pa_core::session_engine::semantic_edges::SemanticEdgeIdentity>>,
}
