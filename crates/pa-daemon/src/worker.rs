//! Session worker runtime: one process, one session.
//! The worker owns the session - the append-only store, the queue lanes, event sequencing, and turn
//! execution.

mod config;
mod env;
mod session_core;

pub(crate) use config::WorkerConfig;
// KillCloseReason is read only by the commands module (via `use super::*`), so allow the unused
// import.
#[allow(unused_imports)]
use env::KillCloseReason;
mod input;
mod lifecycle;
mod refinement;
mod summary;

mod connection;

pub(crate) use connection::{AuthOutcome, ConnectionSink, EventPump, OutboundFrame};
pub(crate) use summary::emit_action_update_fresh;

mod inbox_router;
mod queue;

pub(crate) use queue::admit_inbox_notice_locked_with_route;
#[cfg(test)]
pub(crate) use queue::deliver_inbox_arrival_row_locked;
pub use queue::Lane;
pub use queue::QueuePriority;
pub(crate) use queue::{
    admit_autonomous_follow_up, admit_goal_follow_up, admit_inbox_notice, admit_inbox_reminder,
    admit_kernel_notice, checkpoint_queue_recovery, clear_withdrawn_progress_note,
    consume_shown_inbox_items_locked, continues_session_work,
    deliver_inbox_arrival_row_for_route_locked, enqueue_priority, gather_delivery_batch,
    inbox_wake_delivers_agent_message, parse_custom_message, parse_prompt_images, priority_index,
    queue_lanes, queued_completion_delivery_rows, refresh_inbox_wake_rows_locked,
    restore_queue_snapshot, restored_turn_policy, row_wakes_a_cell, steering_cuts_run,
    withdraw_bash_completion_notice, withdraw_drained_inbox_notice, QueueCheckpoint, QueueLanes,
    QueuedItem, TurnPolicy, TurnSettle, TurnWaiter, ABORTED_TURN_SETTLE_ERROR,
    INBOX_ARRIVAL_QUEUE_KEY, INBOX_REMINDER_QUEUE_KEY, PROMPT_ABORTED_BEFORE_DELIVERY,
    QUEUED_INPUT_SUSPENDED, QUEUED_PROMPT_DELETED, SIDE_QUESTION_SETTLE_TIMEOUT,
};
// The turn-stop rule's unit test reads the kernel-notice marker directly.
#[cfg(test)]
pub(crate) use queue::KERNEL_NOTICE_QUEUE_KEY;

mod create;
mod turn;
mod work_notify;

pub(crate) use work_notify::WorkNotify;

use create::{active_session_id_of, worker_server_capabilities};
// session_summary/SummaryInputs serve the in-crate test modules only, so allow the unused import.
#[allow(unused_imports)]
pub(crate) use summary::{
    broadcast_custom_row_locked, compact_action_label, emit_worker_event_locked,
    emit_worker_event_with, persist_and_emit_goal_update, persist_custom_row, push_roster_delta,
    session_snapshot, session_summary, RosterPushContext, SummaryInputs,
};
use turn::TurnRunner;

mod commands;

pub use env::{
    strip_inherited_worker_env, WORKER_ACTIVE_SESSION_ID_ENV, WORKER_CWD_ENV,
    WORKER_DECISION_CHILD_ENV, WORKER_INSTANCE_ID_ENV, WORKER_RECOVERY_JOURNAL_ENV,
    WORKER_ROLE_ENV, WORKER_SCRIPT_ENV, WORKER_SOCKET_ENV, WORKER_SUPERVISOR_LOST_EXIT_MS_ENV,
    WORKER_SUPERVISOR_SOCKET_ENV, WORKER_TELEMETRY_DISABLED_ENV, WORKER_TOKEN_ENV,
};
use serde_json::Map;
pub(crate) use session_core::SessionCore;
use std::collections::VecDeque;
// PathBuf is read only by this facade's in-file test modules (via `use super::*`).
#[allow(unused_imports)]
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use pa_core::session_engine::agent_messaging::{
    AgentFamilyRelationship, AgentMessagePromptPayload, AGENT_MESSAGE_SOURCE,
    DEFAULT_AGENT_MESSAGE_MAX_PENDING_PER_SESSION,
};
use pa_types::platform::transport::{bind_transport, TransportStream};
use serde_json::{json, Value};
use tokio::sync::{broadcast, oneshot, Notify};

use crate::agent_engine::{AgentEngineConfig, AgentSessionEngine, SupervisorLinkConfig};
use crate::autonomous_continuation::AUTONOMOUS_QUEUE_KEY;
use crate::engine::{
    AssistantSnapshot, EngineEvent, EngineModelSelection, PromptRequest, RlmSessionIdentity,
    ScriptedEngine, SessionEngine,
};
use crate::framing::{write_frame, write_frame_segments, DEFAULT_PRIVATE_FRAME_LIMITS};
use crate::journal::WorkerRecoveryJournal;
use crate::paths;
use crate::peer::{
    peer_command_allowed, worker_peer_command_allowed, ConnectionRole, PeerGrantStore,
    PEER_COMMAND_NOT_ALLOWED,
};
use crate::protocol::{
    app_version, create_daemon_event_meta, create_daemon_replay_info, current_protocol_info,
    default_client_capabilities, normalize_client_capabilities, response_failure, response_success,
    DaemonOutbound, DaemonResponse, DaemonResumeCursor, DaemonSessionClosedReason,
    DAEMON_SCHEMA_ID, DAEMON_SCHEMA_REVISION,
};
use crate::registration::RegistrationHandle;
use crate::session_store::{session_file_name, SessionFile};

use crate::types::{AgentConnectionState, SessionActionSnapshot};

pub struct Worker {
    pub(crate) config: WorkerConfig,
    /// The bind-time filesystem identity of this worker's own socket file
    /// (TS daemon-mode captures `socketIdentity` in the listen callback,
    /// daemon-mode.ts:718): the exit cleanups pass it as the unlink's
    /// expected identity, so a file REPLACED at the path after this bind -
    /// a successor worker the supervisor relaunches on the same
    /// deterministic path - is never unlinked by this process (the
    /// D-state-survivor late-exit edge). `None` until `serve` binds
    /// (named pipes keep `None`: there is no file to stat).
    pub(crate) bound_socket_identity: std::sync::Mutex<Option<crate::socket::SocketIdentity>>,
    /// The bound-listener close handshake (the TS graceful-shutdown
    /// sequence, daemon-mode.ts:8011-8018: `server.close()` is awaited
    /// FIRST, the socket cleanup runs after): an exiting path requests
    /// the close, the accept loop drops the listener it owns, and the
    /// exit proceeds only once the bind is provably released - which is
    /// what makes the exit cleanup's liveness probe sound (a live
    /// listener at the path afterwards can only be a successor's).
    pub(crate) listener_close_requested: tokio::sync::Notify,
    /// The accept loop's confirmation that it dropped the bound
    /// listener; see [`Worker::listener_close_requested`].
    pub(crate) listener_closed: tokio::sync::Notify,
    /// Supervisor self-registration handle; `None` for standalone workers.
    registration: Option<RegistrationHandle>,
    /// Live connections authenticated as the supervisor role; a non-zero
    /// count disarms the supervisor-lost exit monitor.
    pub(crate) supervisor_claims: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    pub(crate) core: Arc<Mutex<SessionCore>>,
    pub(crate) engine: std::sync::Arc<dyn SessionEngine>,
    /// The concrete agent engine behind `engine` for the create command's
    /// eager session build (the kernel prewarm).
    pub(crate) agent_engine: Option<std::sync::Arc<crate::agent_engine::AgentSessionEngine>>,
    /// The worker's supervisor link (roster pushes, passivation asks, bounces).
    pub(crate) roster_link: std::sync::Arc<crate::supervisor_link::SupervisorLink>,
    /// The monotonic roster-delta counter the roster pushes stamp and the
    /// authoritative pulls embed: a push can race a fresher pull, so the
    /// supervisor's gate drops the stale snapshot.
    roster_delta_sequence: std::sync::Arc<std::sync::atomic::AtomicU64>,
    pub(crate) work_notify: Arc<WorkNotify>,
    pub(crate) idle_notify: Arc<Notify>,
    /// The per-connection session-attach registry (the fresh bots'
    /// release findings): connection tokens -> the client ids their
    /// `attach` retained. The release is connection-scoped on EVERY
    /// return path (the guard's Drop), and a shared client id leaves the
    /// core only when the LAST live connection holding it goes (the
    /// reconnect shape).
    pub(crate) session_attachments:
        std::sync::Mutex<std::collections::HashMap<String, Vec<String>>>,
    /// Tokens whose attach guard already released: a late registration
    /// racing the close is rejected, not recreated as unowned.
    pub(crate) released_attach_tokens: std::sync::Mutex<std::collections::HashSet<String>>,
    /// Every live connection's outbound sink (dead entries pruned at each
    /// registration): the shutdown drains them before its reply unlocks
    /// the process exit.
    pub(crate) connection_sinks: std::sync::Mutex<Vec<std::sync::Weak<ConnectionSink>>>,
    pub(crate) events: Arc<EventPump>,
    /// The `/model` catalog background-refresh coalescing gate: at most
    /// one refresh plus one queued re-arm per burst.
    pub(crate) model_catalog_refresh_gate: std::sync::Arc<crate::model_catalog::RefreshGate>,
    recovery: Arc<Mutex<Option<WorkerRecoveryJournal>>>,
    side_questions: crate::side_question::SideQuestionManager,
    /// Single-use peer-transport grants (worker memory only).
    pub(crate) peer_grants: PeerGrantStore,
    pub(crate) compaction: crate::compaction::CompactionManager,
    pub(crate) tree_navigation: crate::branch_navigation::TreeNavigation,
    /// The `get_context_tree` children cache: the artifact-tree walk is a
    /// multi-second disk read, so requests serve the cached snapshot.
    pub(crate) context_tree: std::sync::Arc<crate::context_tree_cache::ContextTreeCache>,
    exports: crate::session_export::ExportCommands,
    /// Session-scoped ACP MCP servers for engines without their own
    /// store; the real engine's manager serves the product path.
    acp_mcp: std::sync::Arc<std::sync::Mutex<pa_core::mcp::McpManager>>,
    /// The user-bash slot (`execute_bash` / `execute_bash_and_wait` /
    /// `abort_bash`): one command runs at a time, killed on abort.
    pub(crate) user_bash: std::sync::Arc<crate::user_bash::UserBash>,
    /// The coalescing roster push queue shared with the turn runner: the
    /// awaited bash handler enqueues the run-settle flush.
    pub(crate) roster_pushes: crate::roster_activity::RosterPushQueue,
    /// Agent-message ingestion state: the pause flag the delivery gate checks.
    pub(crate) agent_messages: crate::agent_message_ingest::AgentMessageIngest,
    /// Session input-pause leases: the admission gate the turn runner consults.
    pub(crate) input_pauses: crate::session_input_pause::InputPauseTable,
    /// The inbox arrival batch the queued short notice covers: shared by
    /// the kernel-notice sink and the agent-message delivery route.
    pub(crate) inbox_arrivals: pa_core::session_engine::inbox::InboxArrivals,
    /// Session navigation: `new_session` / `switch_session` / `import_jsonl`,
    /// the shared replacement flow.
    pub(crate) navigation: crate::session_navigation::SessionNavigation,
    /// Worker-side prompt admissions: the registry the supervisor's
    /// forwarded `cancel_prompt_admission` reads.
    pub(crate) prompt_admissions: crate::prompt_admission::WorkerAdmissions,
    /// The scheduling surface: the session's cron/heartbeat store plus the
    /// scheduler firing due jobs into the queue (jobs rebind on replacement).
    pub(crate) scheduled: std::sync::Arc<crate::scheduled_jobs::ScheduledJobs>,
    /// The session's Herdr reporter (the built-in connector): starts
    /// disabled and is (re)bound at `create` from the create payload's
    /// client env — the session's own pane identity, never this
    /// process's boot context. Replacing it silences the old task
    /// exactly like the TS session-shutdown arm (no release; a successor
    /// re-reports), because the task ends when its last handle drops.
    pub(crate) herdr: std::sync::Arc<std::sync::Mutex<crate::herdr::HerdrReporter>>,
    /// The reporter epoch (bumped on every (re)bind): a replaced
    /// reporter's task drops its queued boundary events instead of
    /// flushing them over the successor's pane state.
    pub(crate) herdr_generation: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// Session creation is one serialized critical section (TS
    /// `openingSessions`: a concurrent open for the same session JOINS
    /// the in-flight one instead of racing it). Commands run on spawned
    /// tasks, so without the gate two concurrent `create` requests could
    /// both pass the `core.created` check while the first still awaits
    /// its session-model restore — duplicating creation-prefix rows and
    /// overwriting the initialized core state.
    create_gate: tokio::sync::Mutex<()>,
    /// Whole-session replacements are one serialized critical section:
    /// the swap must move the worker onto the replacement as one unit.
    pub(crate) replacement_gate: tokio::sync::Mutex<()>,
}

/// The kernel cron wiring the worker hands its session engine: the shared
/// store, durable binding, and mutation hook for `rlm_heartbeat.*`.
fn kernel_cron_wiring(
    scheduled: &std::sync::Arc<crate::scheduled_jobs::ScheduledJobs>,
) -> pa_core::session_engine::runtime_wiring::KernelCronWiring {
    pa_core::session_engine::runtime_wiring::KernelCronWiring {
        store: std::sync::Arc::clone(scheduled.store()),
        binding: None,
        mutation_hook: Some(scheduled.mutation_hook()),
    }
}

fn supervisor_link_config(config: &WorkerConfig) -> SupervisorLinkConfig {
    SupervisorLinkConfig {
        socket_path: config.supervisor_socket_path.clone(),
        active_session_id: config.active_session_id.clone(),
        worker_token: config.token.clone(),
    }
}

/// Whether a delivery's sender is one of THIS session's children, by the
/// sender's recorded durable parent edge; runtime kind alone never decides.
fn sender_is_child_of(sender: &Value, core: &SessionCore) -> bool {
    let store = core.store.as_ref();
    sender_parent_edge_is(
        sender,
        store.map(SessionFile::session_id),
        core.active_session_id.as_str(),
        store
            .filter(|store| !store.path.as_os_str().is_empty())
            .map(|store| store.path.as_path()),
    )
}

/// The edge test behind [`sender_is_child_of`], pure over the recipient's
/// durable identity: the sender's parent edge must point back at this session.
fn sender_parent_edge_is(
    sender: &Value,
    own_session_id: Option<&str>,
    own_active_session_id: &str,
    own_session_file: Option<&std::path::Path>,
) -> bool {
    let sender_parent = |key: &str| {
        sender
            .get(key)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
    };
    if let Some(parent) = sender_parent("parentSessionId") {
        if own_session_id.is_some_and(|id| id == parent) {
            return true;
        }
    }
    if let Some(parent) = sender_parent("parentActiveSessionId") {
        if parent == own_active_session_id {
            return true;
        }
    }
    if let (Some(parent), Some(file)) = (sender_parent("parentSessionPath"), own_session_file) {
        if crate::agent_messaging::same_session_file(parent, &file.to_string_lossy()) {
            return true;
        }
    }
    false
}

impl Worker {
    /// Build the worker: core, engine, and the sink/hook wiring between them.
    ///
    /// # Panics
    ///
    /// The wired closures panic on a poisoned session-core mutex.
    #[must_use]
    pub fn new(config: WorkerConfig, registration: Option<RegistrationHandle>) -> Self {
        let events = Arc::new(EventPump::new());
        let supervisor_claims = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let core = SessionCore {
            active_session_id: config.active_session_id.clone(),
            generation: crate::util::new_display_id(),
            last_event_sequence: 0,
            store: None,
            cwd: String::new(),
            steering: VecDeque::new(),
            follow_up: VecDeque::new(),
            busy: false,
            created: false,
            attached_client_ids: Vec::new(),
            abort_requested: false,
            turn_cancelled: false,
            turn_completed: false,
            last_turn_error: None,
            last_user_refine_error: None,
            suppress_aborted_row: false,
            shutdown_requested: false,
            supervisor_lost: false,
            last_activity_ms: 0,
            compacting: false,
            auto_compaction_enabled: true,
            // TS seeds `_lastSessionActionSnapshot` with the empty projection:
            // the first empty snapshot is not an update.
            last_action_snapshot: Some(SessionActionSnapshot::default()),
            rlm_depth: 0,
            runtime_kind: "top-level".to_string(),
            decision_child: false,
            minted_board_path: None,
            subagent_effort: None,
            rlm_child_id: None,
            parent_active_session_id: None,
            parent_session_id: None,
            child_script: None,
            service_tier: None,
            active_service_tier: None,
            steering_mode: "all".to_string(),
            follow_up_mode: "one-at-a-time".to_string(),
            forced_all_steering: false,
            retry_abort_requested: false,
            queued_input_suspended: false,
            abort_suspended_queue: false,
            pending_next_turn: Vec::new(),
            active_action: None,
            inbox_wake_due: None,
            inbox_batch_allow_inline: true,
            inbox_shown_unaccepted: std::collections::BTreeSet::new(),
            run_cut_at_tool_boundary: false,
            running_tool_calls: std::collections::HashSet::new(),
            running_admission_ids: std::collections::HashSet::new(),
            tool_use_count: 0,
        };
        let active_session_id = config.active_session_id.clone();
        let script = config.script.clone();
        let core = Arc::new(Mutex::new(core));
        let inbox_arrivals = pa_core::session_engine::inbox::InboxArrivals::default();
        // TS `_steeringStopPending`: a queued steer stops the running turn
        // at its next boundary — the follow-up lane never stops the run.
        // A background wake row never stops a running turn; it delivers
        // at the turn's natural end instead.
        // The probe's inbox seam: the engine that owns the live inbox is
        // built after the probe (the probe rides the engine's own
        // config), so the slot below takes the engine's weak handle
        // once it exists.
        let inbox_engine_slot: Arc<
            Mutex<Option<std::sync::Weak<crate::agent_engine::AgentSessionEngine>>>,
        > = Arc::new(Mutex::new(None));
        let queued_steering_probe: Option<std::sync::Arc<dyn Fn() -> bool + Send + Sync>> = Some({
            let core = Arc::clone(&core);
            let probe_inbox = Arc::clone(&inbox_engine_slot);
            std::sync::Arc::new(move || {
                let inbox = probe_inbox
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .as_ref()
                    .and_then(std::sync::Weak::upgrade)
                    .and_then(|engine| engine.inbox());
                steering_cuts_run(
                    &core
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner),
                    inbox.as_ref(),
                )
            })
        });
        // Shared worker recovery journal: the turn runner persists queue
        // snapshots, `serve` opens the file, commands record busy state.
        let recovery = Arc::new(Mutex::new(None));
        // The worker's queue-backed cell wake: the pending predicate
        // reads the live steering lane (wakeable rows only — a cell-done
        // row never detaches a later cell), so an arrival that lands while
        // the model is still streaming the tool call ends the cell's wait
        // at once instead of waiting out the budget. Every work wake
        // requests it; the agent engine installs it before it is shared.
        let wake_core = Arc::clone(&core);
        let cell_wake_pending: pa_core::kernel::cell_wake::CellWakePending =
            std::sync::Arc::new(move || {
                let core = wake_core
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                core.steering.iter().any(row_wakes_a_cell)
            });
        let worker_cell_wake = std::sync::Arc::new(
            pa_core::kernel::cell_wake::CellWake::with_pending(cell_wake_pending),
        );
        let work_notify = Arc::new(WorkNotify::new(std::sync::Arc::clone(&worker_cell_wake)));
        let idle_notify = Arc::new(Notify::new());
        // The supervisor link and worker token for roster pushes: one
        // construction shared by the turn runner and the command arms
        // (identical dial path). The config field is the one supervisor-
        // socket source.
        let roster_link = std::sync::Arc::new(crate::supervisor_link::SupervisorLink::new(
            config.supervisor_socket_path.clone(),
        ));
        let worker_token = std::env::var(WORKER_TOKEN_ENV).unwrap_or_default();
        let roster_delta_sequence = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let input_pauses = crate::session_input_pause::InputPauseTable::new();
        // The shared pane-reporter slot: the worker binds it at create and
        // the turn runner reads it at every boundary (a slot, not a
        // snapshot, so a create-time rebind reaches the runner too).
        let herdr_slot =
            std::sync::Arc::new(std::sync::Mutex::new(crate::herdr::HerdrReporter::default()));
        // The reporter epoch shared with every reporter the worker
        // starts: a rebind bumps it so the replaced task drops its
        // queued boundary events instead of flushing them.
        let herdr_generation = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        // The worker's prompt-admission registry: shared with the turn
        // runner (the commit happens at turn start).
        let prompt_admissions = crate::prompt_admission::WorkerAdmissions::new();
        // Created before the session engine: `rlm_heartbeat.*` requests
        // write the shared cron store.
        let user_bash = std::sync::Arc::new(crate::user_bash::UserBash::new());
        let scheduled = std::sync::Arc::new(crate::scheduled_jobs::ScheduledJobs::new(
            Arc::clone(&core),
            Arc::clone(&work_notify),
            std::sync::Arc::clone(&user_bash),
            Arc::clone(&events),
            Arc::clone(&recovery),
        ));
        // The coalescing arrival batch the queued short notice covers:
        // shared by the kernel-notice sink and the agent-message
        // delivery route, so both classes extend the same batch.
        // The turn runner's passivation context: shared by both engine
        // branches below (the roster context after them moves the worker
        // token into its queue; the decision engine takes a clone).
        let passivation = crate::worker::turn::PassivationContext {
            agent_dir: config.agent_dir.clone(),
            link: Arc::clone(&roster_link),
            worker_token: worker_token.clone(),
        };
        // The Decision API child flag rides the worker's launch env (the
        // durable create command's `decisionChild`): the worker runs the
        // decision engine instead of the agent engine.
        let decision_child =
            std::env::var_os(WORKER_DECISION_CHILD_ENV).is_some_and(|value| value == "1");
        // The flag reaches the summary (`decisionChild`): the agents view
        // hides System 1 children from the user; costs still roll up.
        if decision_child {
            core.lock().unwrap().decision_child = true;
        }
        let (engine, agent_engine): (
            std::sync::Arc<dyn SessionEngine>,
            Option<std::sync::Arc<crate::agent_engine::AgentSessionEngine>>,
        ) = if decision_child {
            // The Decision API child runs the decision engine; every other
            // session (scripted or not) runs the agent engine family.
            let engine: std::sync::Arc<dyn SessionEngine> =
                std::sync::Arc::new(crate::decision_engine::DecisionEngine::new(
                    &std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from(".")),
                    &config.agent_dir,
                    std::sync::Arc::clone(&roster_link),
                    config.active_session_id.clone(),
                    worker_token.clone(),
                ));
            (engine, None)
        } else {
            // Scripted sessions serve the integration harness; sessions
            // without a script run the real agent engine.
            let mut agent_engine: Option<std::sync::Arc<crate::agent_engine::AgentSessionEngine>> =
                None;
            let engine: std::sync::Arc<dyn SessionEngine> = match &script {
                // A `{"engine": "faux", ...}` script drives the real agent
                // engine over the scripted faux provider (verification only).
                Some(script) if script.get("engine") == Some(&serde_json::json!("faux")) => {
                    let cwd =
                        std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
                    match AgentSessionEngine::new(AgentEngineConfig {
                        cwd,
                        agent_dir: config.agent_dir.clone(),
                        provider: None,
                        model: None,
                        api_key: None,
                        thinking: None,
                        session_dir: None,
                        session_file: None,
                        faux_script: Some(script.to_string()),
                        supervisor_link: Some(supervisor_link_config(&config)),
                        telemetry_disabled: config.telemetry_disabled,
                        cron_store: Some(kernel_cron_wiring(&scheduled)),
                        queued_steering_probe: queued_steering_probe.clone(),
                    }) {
                        Ok(mut engine) => {
                            // The queue-backed wake installs before the
                            // engine is shared: its session builds then
                            // hand the same wake to every provisioner.
                            engine.set_worker_cell_wake(std::sync::Arc::clone(&worker_cell_wake));
                            let concrete = std::sync::Arc::new(engine);
                            agent_engine = Some(std::sync::Arc::clone(&concrete));
                            concrete
                        }
                        // Runtime construction failed: degrade to the echo engine.
                        Err(_) => std::sync::Arc::new(ScriptedEngine::default()),
                    }
                }
                Some(script) => {
                    std::sync::Arc::new(ScriptedEngine::from_value(script).unwrap_or_default())
                }
                None => {
                    let cwd =
                        std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
                    match AgentSessionEngine::new(AgentEngineConfig {
                        cwd,
                        agent_dir: config.agent_dir.clone(),
                        provider: std::env::var("PRIME_AGENT_MODEL_PROVIDER").ok(),
                        model: std::env::var("PRIME_AGENT_MODEL").ok(),
                        api_key: None,
                        thinking: None,
                        session_dir: None,
                        session_file: None,
                        faux_script: None,
                        supervisor_link: Some(supervisor_link_config(&config)),
                        telemetry_disabled: config.telemetry_disabled,
                        cron_store: Some(kernel_cron_wiring(&scheduled)),
                        queued_steering_probe: queued_steering_probe.clone(),
                    }) {
                        Ok(mut engine) => {
                            engine.set_worker_cell_wake(std::sync::Arc::clone(&worker_cell_wake));
                            let concrete = std::sync::Arc::new(engine);
                            agent_engine = Some(std::sync::Arc::clone(&concrete));
                            concrete
                        }
                        // Runtime construction failed: degrade to the echo engine.
                        Err(_) => std::sync::Arc::new(ScriptedEngine::default()),
                    }
                }
            };
            // The turn-stop probe's inbox seam: the live inbox the
            // background-wake rule reads hangs on the agent engine, so
            // the slot built with the probe takes it here.
            *inbox_engine_slot.lock().unwrap() =
                agent_engine.as_ref().map(std::sync::Arc::downgrade);
            // The goal continuation seam (TS `getContinuationMessages`):
            // the worker owns the queue and gates, the engine owns the mint.
            if let Some(concrete) = agent_engine.as_ref() {
                // The in-run autonomous continuation seam: the hook holds
                // itself weakly through the registered arc.
                concrete.register_arc();
                let sink_core = Arc::clone(&core);
                let sink_notify = Arc::clone(&work_notify);
                let autonomous_sink: crate::agent_engine::AutonomousAdmission = {
                    let sink_core = Arc::clone(&sink_core);
                    let sink_notify = Arc::clone(&sink_notify);
                    let sink_recovery = Arc::clone(&recovery);
                    std::sync::Arc::new(move |text| {
                        admit_autonomous_follow_up(&sink_recovery, &sink_core, &sink_notify, text);
                    })
                };
                concrete.set_autonomous_admission(autonomous_sink);
                let purge_core = Arc::clone(&core);
                let purge_recovery = Arc::clone(&recovery);
                let purge_engine = Arc::downgrade(concrete);
                let autonomous_purge: std::sync::Arc<dyn Fn() + Send + Sync> =
                    std::sync::Arc::new(move || {
                        {
                            let mut core = purge_core.lock().unwrap();
                            core.follow_up.retain(|item| {
                                item.queue_key.as_deref() != Some(AUTONOMOUS_QUEUE_KEY)
                            });
                            core.steering.retain(|item| {
                                item.queue_key.as_deref() != Some(AUTONOMOUS_QUEUE_KEY)
                            });
                            if let Some(engine) = purge_engine.upgrade() {
                                clear_withdrawn_progress_note(&core, engine.as_ref());
                            }
                        }
                        // The withdraw settles the rows: dropping the last
                        // queued row must not leave busy=true promising a
                        // revive (mid-turn stays busy until its own `turn_end`).
                        checkpoint_queue_recovery(
                            &purge_recovery,
                            &purge_core,
                            QueueCheckpoint::Settle {
                                operation: "queue_purged",
                            },
                        );
                    });
                concrete.set_autonomous_queue_purge(autonomous_purge);
                let probe_core = Arc::clone(&core);
                let probe: crate::engine::SessionInputProbe = Arc::new(move || {
                    let core = probe_core.lock().unwrap();
                    core.queued_input_suspended
                        || !core.steering.is_empty()
                        || !core.follow_up.is_empty()
                });
                let sink_core = Arc::clone(&core);
                let sink_events = events.clone();
                let sink_notify = Arc::clone(&work_notify);
                let sink_recovery = Arc::clone(&recovery);
                // Weak engine reference: the engine holds this sink, so a
                // strong one would pin it forever.
                let sink_engine = std::sync::Arc::downgrade(concrete);
                let sink: crate::engine::GoalAdmissionSink = Arc::new(move |work| {
                    // The item's OWN pending handle, cloned before the
                    // admission: the release touches exactly this mint's
                    // guard, never the mutable mirror a rebuilt core re-swaps.
                    let pending_handle = match &work {
                        crate::engine::GoalTurnEndWork::Continuation(item)
                        | crate::engine::GoalTurnEndWork::BudgetLimitSteer(item) => {
                            item.pending_handle.clone()
                        }
                    };
                    admit_goal_follow_up(
                        &sink_recovery,
                        &sink_core,
                        &sink_events,
                        &sink_notify,
                        work,
                    );
                    if sink_engine.upgrade().is_none() {
                        return;
                    }
                    // The queue admitted the minted continuation: the guard
                    // releases now, so the next boundary may mint again.
                    AgentSessionEngine::release_goal_continuation_handle(pending_handle.as_ref());
                });
                // TS `_clearQueuedGoalContexts`: withdraw queued minted
                // goal-context turns.
                let purge_core = Arc::clone(&core);
                let purge_recovery = Arc::clone(&recovery);
                let purge_engine = Arc::downgrade(concrete);
                let queue_purge: std::sync::Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
                    {
                        let mut core = purge_core.lock().unwrap();
                        core.steering.retain(|item| !is_goal_context_item(item));
                        core.follow_up.retain(|item| !is_goal_context_item(item));
                        if let Some(engine) = purge_engine.upgrade() {
                            clear_withdrawn_progress_note(&core, engine.as_ref());
                        }
                    }
                    // Same settle as the autonomous withdraw: a pause/clear
                    // cannot leave busy=true.
                    checkpoint_queue_recovery(
                        &purge_recovery,
                        &purge_core,
                        QueueCheckpoint::Settle {
                            operation: "queue_purged",
                        },
                    );
                });
                concrete.set_goal_admission(probe, sink, queue_purge);
                concrete
                    .wire_refine_child_terminal(Arc::clone(&work_notify), Arc::clone(&idle_notify));
                let late_core = Arc::clone(&core);
                let late_events = Arc::clone(&events);
                concrete.set_late_agent_message_sink(std::sync::Arc::new(
                    move |tool_call_id, message| {
                        let wire = pa_core::sent_agent_message_json(&message);
                        crate::user_bash::emit_session_event_frame(
                            &late_core,
                            &late_events,
                            serde_json::json!({
                                "type": "ipython_sent_agent_message",
                                "toolCallId": tool_call_id,
                                "message": wire,
                            }),
                        );
                    },
                ));
                // The settled-child kernel release's registered-jobs gate
                // (TS #2483's `canPassivateSettledSession`
                // `hasRegisteredCronJob`): the release defers while this
                // session still owns an active or paused scheduled job
                // (a cron or heartbeat run must not lose its kernel).
                let jobs_core = Arc::clone(&core);
                let jobs_store = std::sync::Arc::clone(scheduled.store());
                concrete.set_registered_jobs_probe(std::sync::Arc::new(move || {
                    let active_session_id = {
                        jobs_core
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .active_session_id
                            .clone()
                    };
                    match jobs_store.try_list() {
                        Ok(jobs) => jobs.into_iter().any(|job| {
                            job.active_session_id == active_session_id
                                && matches!(
                                    job.status,
                                    pa_core::cron::JobStatus::Active
                                        | pa_core::cron::JobStatus::Paused
                                )
                        }),
                        Err(error) => {
                            eprintln!(
                                "pa-daemon: failed to read cron store for registered-jobs probe; deferring passivation: {error}"
                            );
                            true
                        }
                    }
                }));
                // The live compaction summary-delta sink: every summarizer
                // text delta reaches clients as one ephemeral frame (never
                // persisted, never a roster trigger).
                let summary_core = Arc::clone(&core);
                let summary_events = events.clone();
                let summary_sink: pa_core::session_engine::compaction_exec::SummaryDeltaSink =
                    Arc::new(move |delta| {
                        emit_worker_event_with(
                            &summary_core,
                            &summary_events,
                            crate::compaction::compaction_summary_delta_event(delta),
                        );
                    });
                concrete.set_compaction_summary_sink(summary_sink);
                let reset_core = Arc::clone(&core);
                let reset_events = events.clone();
                let reset_sink: pa_core::session_engine::compaction_exec::SummaryResetSink =
                    Arc::new(move || {
                        emit_worker_event_with(
                            &reset_core,
                            &reset_events,
                            crate::compaction::compaction_summary_reset_event(),
                        );
                    });
                concrete.set_compaction_summary_reset_sink(reset_sink);
                // The kernel-notice wake seam (TS `_promptInjectedMessage`
                // for `bash.completed` and `factory.progress`): the handlers
                // validate, the sinks admit/withdraw through the queue lanes.
                // With the agent inbox enabled (default), the notice's message
                // lands in the session's durable inbox and ONE coalesced wake
                // row announces it (inlining 1-2 items when quiet, or summary-only
                // under bursts/swarms/`mode: "pull"`).
                let notice_engine = std::sync::Arc::downgrade(concrete);
                let notice_core = Arc::clone(&core);
                let notice_notify = Arc::clone(&work_notify);
                let notice_recovery = Arc::clone(&recovery);
                let notice_agent_dir = config.agent_dir.clone();
                // The coalescing batch the queued notice row covers (routing
                // state, reset when the row delivers or clears). The
                // consumed-bash withdrawal shares it: a collected handle
                // trims the same batch its arrival grew. The worker field
                // keeps the batch shared with the agent-message route too.
                let arrivals_for_sink = std::sync::Arc::clone(&inbox_arrivals);
                let arrivals_for_consumed = std::sync::Arc::clone(&arrivals_for_sink);
                let notice_sink: crate::engine::KernelNoticeSink = Arc::new(move |mut notice| {
                    let Some(engine) = notice_engine.upgrade() else {
                        return;
                    };
                    if engine.session_is_closed() {
                        return;
                    }
                    // An orphaned worker runs no turn nobody watches: the
                    // notice waits in the durable inbox for the next open.
                    // The inbox holds text, so a rich notice keeps its text.
                    if notice_core.lock().unwrap().supervisor_lost {
                        notice.row.content =
                            pa_types::ai::UserContent::Text(notice.row.content.text());
                        if let (Some(inbox), Some(fields)) = (
                            engine.inbox(),
                            pa_core::session_engine::inbox::inbox_notice_fields(&notice),
                        ) {
                            let now = pa_core::autonomous::now_millis();
                            let _ = engine.push_to_live_inbox_unbounded(&inbox, fields, now);
                        }
                        return;
                    }
                    // Revalidated inside the admission's lock section: the
                    // close paths mark the session BEFORE clearing the lanes.
                    let closed = || engine.session_is_closed();
                    if crate::agent_inbox::inbox_enabled(&engine.cwd(), &notice_agent_dir) {
                        if let (Some(inbox), Some(fields)) = (
                            engine.inbox(),
                            pa_core::session_engine::inbox::inbox_notice_fields(&notice),
                        ) {
                            let admitted = admit_inbox_notice(
                                &notice_recovery,
                                &notice_core,
                                &notice_notify,
                                &inbox,
                                &arrivals_for_sink,
                                fields,
                                Lane::Steering,
                                closed,
                                Some(engine.as_ref()),
                            );
                            if admitted.is_ok() {
                                return;
                            }
                            // The store moved on between the capture and
                            // the identity-checked push (a replacement
                            // retired it): the notice must never vanish —
                            // steer the full row like the inbox-off lane.
                        }
                    }
                    admit_kernel_notice(
                        &notice_recovery,
                        &notice_core,
                        &notice_notify,
                        notice,
                        closed,
                    );
                });
                crate::agent_inbox::spawn_inbox_reminder(
                    std::sync::Arc::downgrade(concrete),
                    &core,
                    &work_notify,
                    &recovery,
                    &config.agent_dir,
                );
                let withdraw_core = Arc::clone(&core);
                let withdraw_recovery = Arc::clone(&recovery);
                let withdraw_engine = Arc::downgrade(concrete);
                let consumed: crate::engine::BashConsumedSink = Arc::new(move |notice| {
                    let engine = withdraw_engine.upgrade();
                    // The consumed collection drains the pushed inbox
                    // message too (the auto-read-on-collection parity):
                    // a handle collected through its result leaves no
                    // waiting bash-done.
                    let inbox = engine.as_ref().and_then(|engine| engine.inbox());
                    withdraw_bash_completion_notice(
                        &withdraw_recovery,
                        &withdraw_core,
                        inbox.as_ref().map(|store| (store, &arrivals_for_consumed)),
                        &notice,
                        engine.as_deref().map(|engine| engine as &dyn SessionEngine),
                    );
                });
                concrete.set_kernel_notice_sinks(notice_sink, consumed);
                // The accepted note frames as a session event on the pump.
                let note_core = Arc::clone(&core);
                let note_events = events.clone();
                let note_emit: pa_core::session_engine::rlm_host::RlmProgressNoteEmit =
                    Arc::new(move |message, timestamp| {
                        emit_worker_event_with(
                            &note_core,
                            &note_events,
                            json!({
                                "type": "rlm_progress_note",
                                "message": message,
                                "timestamp": timestamp,
                            }),
                        );
                    });
                concrete.set_progress_note_emit(note_emit);
            }
            (engine, agent_engine)
        };
        if let Some(concrete) = agent_engine.as_ref() {
            concrete.set_usage_store(std::sync::Arc::new(CoreUsageStore {
                core: Arc::clone(&core),
                usage_reports: crate::usage_report::UsageReports::spawn(
                    Arc::clone(&roster_link),
                    worker_token.clone(),
                ),
            }));
        }
        // The live roster activity feed (TS `observeRosterEvent`): busy
        // flips and trigger events coalesce into `worker_roster_delta`
        // pushes. Every engine family runs it — a decision child's busy
        // and completion transitions publish to roster subscribers like
        // any other session's.
        let roster_pushes =
            crate::roster_activity::RosterPushQueue::spawn(crate::worker::RosterPushContext {
                core: Arc::clone(&core),
                engine: std::sync::Arc::clone(&engine),
                user_bash: std::sync::Arc::clone(&user_bash),
                roster_link: Arc::clone(&roster_link),
                worker_token,
                worker_instance_id: config.worker_instance_id.clone(),
                roster_delta_sequence: std::sync::Arc::clone(&roster_delta_sequence),
            });
        crate::roster_activity::spawn_roster_activity_watch(&events, roster_pushes.clone());
        if let Some(concrete) = agent_engine.as_ref() {
            let queue = roster_pushes.clone();
            concrete.set_roster_push_hook(std::sync::Arc::new(move || queue.push()));
        }
        if let Some(children) = agent_engine
            .as_ref()
            .and_then(|engine| engine.children.as_ref())
        {
            crate::roster_activity::spawn_running_children_watch(children, roster_pushes.clone());
            if let Some(registration) = registration.as_ref() {
                crate::roster_activity::spawn_child_outcome_republish_watch(registration, children);
            }
        }
        // The turn runner drives the engine's queued prompts; every engine
        // needs it — a refinement or decision child without a runner never
        // dequeues its first prompt.
        let runner = TurnRunner {
            recovery: Arc::clone(&recovery),
            core: Arc::clone(&core),
            input_pauses: input_pauses.clone(),
            prompt_admissions: prompt_admissions.clone(),
            work_notify: Arc::clone(&work_notify),
            idle_notify: Arc::clone(&idle_notify),
            events: events.clone(),
            engine: std::sync::Arc::clone(&engine),
            active_session_id,
            roster_pushes: roster_pushes.clone(),
            user_bash: std::sync::Arc::clone(&user_bash),
            passivation,
            herdr: std::sync::Arc::clone(&herdr_slot),
            inbox_arrivals: std::sync::Arc::clone(&inbox_arrivals),
            inbox_engine: agent_engine.as_ref().map(std::sync::Arc::downgrade),
        };
        tokio::spawn(async move {
            runner.run().await;
        });
        let side_questions = crate::side_question::SideQuestionManager::new(
            std::sync::Arc::clone(&engine),
            events.clone(),
            config.active_session_id.clone(),
        );
        let compaction = crate::compaction::CompactionManager::new(
            std::sync::Arc::clone(&engine),
            events.clone(),
            Arc::clone(&core),
            config.active_session_id.clone(),
            config.agent_dir.clone(),
        );
        let tree_navigation = crate::branch_navigation::TreeNavigation::new(
            std::sync::Arc::clone(&engine),
            Arc::clone(&core),
            idle_notify.clone(),
        );
        let exports = crate::session_export::ExportCommands::new(
            std::sync::Arc::clone(&engine),
            Arc::clone(&core),
            config.agent_dir.clone(),
        );
        // The session-scoped ACP MCP manager: auth storage construction is
        // blocking, so the builder runs off the async runtime.
        let agent_dir = config.agent_dir.clone();
        let acp_mcp = pa_core::mcp::McpManager::new(pa_core::mcp::McpManagerOptions {
            auth_storage: pa_core::auth::AuthStorage::create(&agent_dir),
            get_user_servers: Box::new(|| None),
            begin_login: None,
            agent_dir: Some(agent_dir),
            get_catalog_sources: None,
            remote_source: None,
            probe_override: None,
        });
        let navigation = crate::session_navigation::SessionNavigation::new(
            std::sync::Arc::clone(&engine),
            Arc::clone(&core),
        );
        // The scheduling seam: heartbeat fires route into the session's
        // durable inbox (class `heartbeat`) instead of injecting the full
        // delivery row, once the worker's engine exists.
        if let Some(engine) = &agent_engine {
            scheduled.set_inbox_seam(
                std::sync::Arc::downgrade(engine),
                std::sync::Arc::clone(&inbox_arrivals),
                config.agent_dir.clone(),
            );
        }
        // The worker's post-drain inbox seam: every session build copies
        // it onto the freshly opened store, and the kernel's read handler
        // runs it so drained wake rows retract or re-render (the drain
        // sweep: the batch trim, the reminder re-render, the twin
        // re-sync, the progress-note clear, the settled checkpoint) —
        // and the queue strip refreshes for subscribed clients.
        let hook_engine = std::sync::Arc::clone(&engine);
        if let Some(engine) = &agent_engine {
            let hook_core = Arc::clone(&core);
            let hook_arrivals = std::sync::Arc::clone(&inbox_arrivals);
            let hook_events = Arc::clone(&events);
            let hook_recovery = Arc::clone(&recovery);
            engine.set_inbox_read_hook(std::sync::Arc::new(
                move |inbox: &std::sync::Arc<pa_core::session_engine::inbox::SessionInbox>| {
                    if withdraw_drained_inbox_notice(
                        &hook_recovery,
                        &hook_core,
                        &hook_arrivals,
                        inbox,
                        hook_engine.as_ref(),
                    ) {
                        // The projection recomputes under the emission
                        // lock, so a concurrent admission's strip state
                        // is never overwritten by a stale copy.
                        let _ = crate::worker::summary::emit_action_update_fresh(
                            &hook_core,
                            &hook_events,
                        );
                    }
                },
            ));
        }
        Worker {
            config,
            bound_socket_identity: std::sync::Mutex::new(None),
            listener_close_requested: tokio::sync::Notify::new(),
            listener_closed: tokio::sync::Notify::new(),
            registration,
            supervisor_claims,
            core,
            engine,
            agent_engine,
            roster_link: Arc::clone(&roster_link),
            roster_delta_sequence,
            work_notify,
            idle_notify,
            session_attachments: std::sync::Mutex::new(std::collections::HashMap::new()),
            released_attach_tokens: std::sync::Mutex::new(std::collections::HashSet::new()),
            connection_sinks: std::sync::Mutex::new(Vec::new()),
            events,
            model_catalog_refresh_gate: std::sync::Arc::new(
                crate::model_catalog::RefreshGate::default(),
            ),
            recovery,
            side_questions,
            peer_grants: PeerGrantStore::new(),
            compaction,
            tree_navigation,
            context_tree: std::sync::Arc::new(crate::context_tree_cache::ContextTreeCache::new()),
            exports,
            acp_mcp: std::sync::Arc::new(std::sync::Mutex::new(acp_mcp)),
            user_bash,
            roster_pushes,
            agent_messages: crate::agent_message_ingest::AgentMessageIngest::new(),
            input_pauses,
            inbox_arrivals,
            navigation,
            prompt_admissions,
            scheduled,
            herdr: std::sync::Arc::clone(&herdr_slot),
            herdr_generation: std::sync::Arc::clone(&herdr_generation),
            create_gate: tokio::sync::Mutex::new(()),
            replacement_gate: tokio::sync::Mutex::new(()),
        }
    }

    /// The Herdr session reference the reports carry (TS
    /// `agent_session_path` / `agent_session_id`): the session file when
    /// the session has one, otherwise the session id.
    pub(crate) fn herdr_session_ref(core: &SessionCore) -> crate::herdr::HerdrSessionRef {
        let store = core.store.as_ref();
        crate::herdr::HerdrSessionRef::new(
            store
                .filter(|store| !store.path.as_os_str().is_empty())
                .map(|store| store.path.to_string_lossy().to_string()),
            store.map(|store| store.session_id().to_string()),
        )
    }

    /// Close the bound listener, then clean up the socket path: the TS
    /// graceful-shutdown sequence (daemon-mode.ts:8011-8018 awaits
    /// `server.close()` FIRST and runs `cleanupSocketPath()` after). The
    /// accept loop drops the listener it owns on the close request and
    /// confirms, so the cleanup below probes the path with the owner's
    /// listener provably closed - a live listener at the path can only
    /// be a successor's, and even a poisoned bind-time capture (a
    /// replacement landing in the bind->capture window) never unlinks
    /// the successor's live socket. The still-ours direction is
    /// unchanged: the worker's own closed file passes the probe dead and
    /// the identity gate unlinks exactly what it captured, so a respawn
    /// does not wait out the stale-socket path.
    ///
    /// The close confirmation is awaited UNCONDITIONALLY: a bound-flag
    /// check cannot close the check-then-act window between `serve`'s
    /// bind and the flag store (an exit landing exactly there would
    /// skip the wait and leave this worker's own dead socket behind -
    /// the refusal-exit variant of the stale-file bug). `serve` instead
    /// confirms exactly once on every path: after the accept loop drops
    /// the listener, or - with no listener - on the prepare/bind error
    /// returns. An exit that fires before the bind therefore waits out
    /// the whole setup and then unlinks only what the identity gate
    /// still owns, and a booting `serve` never strands a waiting exit
    /// path on a handshake that will not come. The parked confirmation
    /// also orders the identity read for the exits that fire inside
    /// `serve`'s setup (the registration-refusal exit racing the
    /// bind->capture gap): the capture precedes the accept loop's arm,
    /// which precedes this confirmation, so a bound listener's own
    /// cleanup always reads a captured identity, never the gap's
    /// `None`.
    pub(crate) async fn close_listener_then_cleanup_socket(&self) {
        self.listener_close_requested.notify_one();
        self.listener_closed.notified().await;
        let expected_identity = self.bound_socket_identity.lock().unwrap().clone();
        crate::socket::cleanup_socket_path_after_close(&self.config.socket_path, expected_identity);
    }

    /// listener close and the worker's own socket cleanup, and the
    /// process exit. The routed `shutdown` arm and the
    /// registration-retirement path share it (`std::process::exit` runs
    /// no destructors, so the caller must have settled the close first).
    async fn exit_after_close(&self) -> ! {
        // Shutdown keeps the resume entry and exits the process (TS
        // `closeKeepsResumeEntry("shutdown")`); `handle_shutdown` already
        // recorded the recovery verdict.
        self.close_listener_then_cleanup_socket().await;
        std::process::exit(0)
    }

    /// The refused-registration self-heal: the supervisor definitively rejected this worker's
    /// identity. Retire with the graceful close, releasing the session lease.
    pub(crate) async fn exit_refused_registration(&self) {
        eprintln!(
            "pa-daemon worker {}: registration refused (the supervisor no longer owns this identity); retiring",
            std::process::id()
        );
        let _ = self.handle_shutdown(&json!({})).await;
        self.exit_after_close().await;
    }
}

/// The turn runner: drains the queue one turn at a time, running the session
/// engine and emitting the agent-loop event lifecycle.
/// Sequence and broadcast one `session_event` frame at the worker
/// level: sequence + meta under the core lock, then one broadcast (the
/// free-standing form of `Worker::emit_worker_event`, shared with the
/// goal admission sink).
pub(crate) fn refine_complete_event(
    result: &pa_core::refinement::RefinementResult,
) -> serde_json::Value {
    json!({
        "type": "refine_complete",
        "result": serde_json::to_value(result).unwrap_or(Value::Null),
    })
}

/// Send a background refinement result only if the session that started
/// the review is still current. Hold the core lock through the broadcast so
/// navigation cannot move the event onto a different session.
fn emit_refinement_event_for_session(
    core: &Arc<Mutex<SessionCore>>,
    events: &Arc<EventPump>,
    review_session_id: &str,
    event: Value,
) -> bool {
    emit_refinement_event_for_generation(
        core,
        events,
        review_session_id,
        /*expected_generation*/ None,
        event,
    )
}

pub(crate) fn emit_refinement_event_for_generation(
    core: &Arc<Mutex<SessionCore>>,
    events: &Arc<EventPump>,
    review_session_id: &str,
    expected_generation: Option<&str>,
    event: Value,
) -> bool {
    let mut core = core.lock().unwrap();
    if expected_generation.is_some_and(|generation| core.generation != generation) {
        return false;
    }
    if core.store.as_ref().map(SessionFile::session_id) != Some(review_session_id) {
        return false;
    }
    let sequence = core.last_event_sequence + 1;
    core.last_event_sequence = sequence;
    let meta = crate::protocol::create_daemon_event_meta(
        &core.active_session_id,
        sequence,
        None,
        Some(&core.generation),
    );
    let outbound = crate::protocol::DaemonOutbound::SessionEvent {
        active_session_id: core.active_session_id.clone(),
        event,
        meta: Some(meta),
        rest: Map::default(),
    };
    let payload = serde_json::to_vec(&outbound).unwrap_or_default();
    events.send(OutboundFrame::session_event(payload));
    true
}

pub(crate) fn emit_refinement_row_for_generation(
    core: &Arc<Mutex<SessionCore>>,
    events: &Arc<EventPump>,
    review_session_id: &str,
    expected_generation: Option<&str>,
    message: &Value,
) -> bool {
    let mut core = core.lock().unwrap();
    if expected_generation.is_some_and(|generation| core.generation != generation) {
        return false;
    }
    {
        let Some(store) = core.store.as_mut() else {
            return false;
        };
        if store.session_id() != review_session_id {
            pa_core::session_engine::compaction_trace::trace(
                "autorefine.rows_dropped_session_moved",
                &serde_json::Value::Null,
            );
            return false;
        }
        let _ = store.persist_entry(
            "custom_message",
            json!({
                "customType": message.get("customType").cloned().unwrap_or(Value::Null),
                "content": message.get("content").cloned().unwrap_or(Value::Null),
                "display": message.get("display").cloned().unwrap_or(Value::Bool(true)),
                "details": message.get("details").cloned().unwrap_or(Value::Null),
            }),
        );
    }
    #[cfg(test)]
    tests::BEFORE_REFINEMENT_ROW_BROADCAST.with(|hook| {
        if let Some(hook) = hook.borrow_mut().take() {
            hook();
        }
    });
    // Persistence and both frames belong to the same session generation. A
    // navigation cannot replace the store between the check and either send.
    broadcast_custom_row_locked(&mut core, events, message);
    true
}

/// The worker's session transcript as the engine's usage boundary: the
/// engine's billed rows land in it, and every appended row that carries
/// usage is reported to the supervisor's usage ledger.
struct CoreUsageStore {
    core: Arc<Mutex<SessionCore>>,
    usage_reports: crate::usage_report::UsageReports,
}

impl pa_core::session_engine::usage_store::UsageStore for CoreUsageStore {
    /// The worker swaps `core.store` on a session replace, so a bill made
    /// before the swap lands only if its session is still the open one
    /// (the fence `emit_refinement_event_for_session` applies to events).
    fn append_model_usage(
        &self,
        session_id: String,
        usage: pa_core::session_engine::model_usage::ModelUsage,
    ) -> pa_core::session_engine::usage_store::UsageStoreFuture<'_, std::io::Result<()>> {
        let core = Arc::clone(&self.core);
        Box::pin(async move {
            let data = serde_json::to_value(&usage)?;
            let mut core = core.lock().unwrap();
            let Some(store) = core.store.as_mut() else {
                return Err(std::io::Error::other("session store not created"));
            };
            // A pathless store's id is not the engine's (lifecycle.rs keeps the in-memory
            // manager's own id), so only path-backed sessions are fenced.
            if !store.path.as_os_str().is_empty() && store.session_id() != session_id {
                return Err(std::io::Error::other(format!(
                    "bill for session {session_id} dropped: the worker moved to session {}",
                    store.session_id()
                )));
            }
            store
                .persist_entry(
                    "custom",
                    json!({
                        "customType": pa_core::session_engine::model_usage::MODEL_USAGE_CUSTOM_TYPE,
                        "data": data,
                    }),
                )
                .map(|_| ())
                .map_err(|error| std::io::Error::other(format!("{error:#}")))
        })
    }

    /// The engine builds on the store a create or a replacement installed;
    /// a replacement retires the engine, so the rebuild re-observes. The
    /// store's one row sink hands billed rows to the engine and reports
    /// every usage row.
    fn observe_billed_rows(
        &self,
        sink: pa_core::session::billed_row::BilledRowSink,
    ) -> pa_core::session_engine::usage_store::UsageStoreFuture<'_, ()> {
        let core = Arc::clone(&self.core);
        let usage_reports = self.usage_reports.clone();
        Box::pin(async move {
            if let Some(store) = core.lock().unwrap().store.as_mut() {
                store.usage_row_sink = crate::session_store::UsageRowSinkSlot(Some(Arc::new(
                    move |row: &crate::session_store::UsageRow<'_>| {
                        if let Some(billed) = &row.billed {
                            sink(billed);
                        }
                        usage_reports.report(row);
                    },
                )));
            }
        })
    }
}

/// Whether one queued item is a minted goal-context turn (TS's
/// `_clearQueuedGoalContexts` predicate on the injected custom row).
fn is_goal_context_item(item: &QueuedItem) -> bool {
    item.custom_message.as_ref().is_some_and(|row| {
        row.get("customType").and_then(Value::as_str)
            == Some(pa_core::goals::GOAL_CONTEXT_CUSTOM_TYPE)
    })
}

/// Entry point for the worker process.
///
/// # Errors
///
/// Errors when the worker role env is missing, the worker env pair cannot be
/// read, or the serve loop fails.
pub async fn run_worker() -> Result<()> {
    if std::env::var(WORKER_ROLE_ENV).unwrap_or_default() != "1" {
        return Err(anyhow!("worker mode requires {WORKER_ROLE_ENV}=1"));
    }
    // Structured logs land in the worker's captured stderr log.
    pa_ai::utils::log::install_stderr_log_sink();
    let config = WorkerConfig::from_env()?;
    // Self-registration: the supervisor's roster survives its own restarts
    // because workers re-present their identity (liveness watch + backoff).
    let registration = crate::registration::start(&config);
    let worker = Arc::new(Worker::new(config, registration));
    // The refused-registration self-heal: retire instead of remaining an
    // invisible lease-holder.
    if let Some(handle) = worker.registration.clone() {
        let worker = Arc::clone(&worker);
        tokio::spawn(async move {
            handle.retired().await;
            worker.exit_refused_registration().await;
        });
    }
    worker.serve().await
}

/// Whether one parked queue item is an RLM child status notice: the
/// injected custom row's kind proves it (clients reject claimed kinds).
fn is_rlm_child_status_item(item: &QueuedItem) -> bool {
    let Some(row) = item.custom_message.as_ref() else {
        return false;
    };
    // One reserved-kind predicate, owned by the intake module: every
    // reader shares the same exact match.
    crate::child_status_notices::is_reserved_child_status_custom_type(row)
}

/// One parked item's inbox-notice provenance: the daemon-authored arrival
/// and reminder twins carry the inbox customType (a user-typed row never
/// does), so the queue strip folds them — typed provenance, never a
/// preview-prefix match.
fn is_inbox_notice_item(item: &QueuedItem) -> bool {
    item.custom_message
        .as_ref()
        .is_some_and(is_inbox_notice_custom_type)
}

/// One custom row's inbox-notice provenance: the customType exact match
/// (the same wire vocabulary the daemon's own admission writes). A
/// caller-supplied row claiming it is a spoof of the inbox system's
/// identity — the intakes refuse it loudly (the queue-fold anti-spoof
/// rule, like the reserved child-status kinds: unrefused, the spoof
/// parks, folds itself out of the strip's browsable rows, and delivers
/// under the inbox system's identity as an "Agent inbox" row the inbox
/// never sent).
pub(crate) fn is_inbox_notice_custom_type(custom_message: &Value) -> bool {
    custom_message.get("customType").and_then(Value::as_str)
        == Some(pa_types::inbox_notice::INBOX_NOTICE_CUSTOM_TYPE)
}

/// The loud intake rejection for a caller-supplied row claiming the
/// inbox notice kind.
pub(crate) fn inbox_notice_intake_error() -> String {
    format!(
        "Invalid customMessage: the {} custom type is reserved for daemon-authored agent-inbox notices",
        pa_types::inbox_notice::INBOX_NOTICE_CUSTOM_TYPE
    )
}

/// One parked item's engine-minted internal-prompt provenance: the turn
/// policy marks the admission class and `queue_visible` the invisible shape.
/// The typed notice rows (child status, inbox notices) carry their OWN
/// riders instead — one row, one internal class, never both.
fn is_injected_prompt_item(item: &QueuedItem) -> bool {
    item.policy == TurnPolicy::Injected
        && !item.queue_visible
        && !is_rlm_child_status_item(item)
        && !is_inbox_notice_item(item)
}

#[cfg(test)]
#[path = "worker_resume_settings_tests.rs"]
mod worker_resume_settings_tests;

#[cfg(test)]
mod agent_message_tests;

#[cfg(test)]
mod prompt_image_tests;

#[cfg(test)]
mod abort_scope_tests;
#[cfg(test)]
mod compaction_admission_tests;
#[cfg(test)]
mod inbox_queue_tests;
#[cfg(test)]
mod inbox_wake_policy_tests;
#[cfg(test)]
mod recovery_verdict_tests;
#[cfg(test)]
mod replacement_gate_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod turn_stream_tests;
#[cfg(test)]
mod update_snapshot_tests;
