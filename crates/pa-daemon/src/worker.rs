//! Session worker runtime: one process, one session.
//! The worker owns the session - the append-only store, the queue lanes, event sequencing, and turn
//! execution.

mod config;
pub(crate) mod env;
mod session_core;

pub(crate) use config::WorkerConfig;
// KillCloseReason is read only by the commands module (via `use super::*`), so allow the unused
// import.
#[allow(unused_imports)]
use env::KillCloseReason;
mod core_usage_store;
mod input;
mod lifecycle;
mod refinement;
mod sender_edges;
mod summary;
mod wiring;

mod connection;

pub(crate) use connection::{AuthOutcome, ConnectionSink, EventPump, OutboundFrame};
pub(crate) use summary::emit_action_update_fresh;

mod inbox_router;
mod queue;

#[cfg(test)]
use core_usage_store::CoreUsageStore;
#[cfg(test)]
use queue::is_goal_context_item;
pub(crate) use queue::{inbox_notice_intake_error, is_inbox_notice_custom_type};
use queue::{is_inbox_notice_item, is_injected_prompt_item, is_rlm_child_status_item};
use refinement::emit_refinement_event_for_session;
pub(crate) use refinement::{
    emit_refinement_event_for_generation, emit_refinement_row_for_generation, refine_complete_event,
};
use sender_edges::sender_is_child_of;
#[cfg(test)]
use sender_edges::sender_parent_edge_is;

pub(crate) use queue::admit_inbox_notice_locked_with_route;
#[cfg(test)]
pub(crate) use queue::deliver_inbox_arrival_row_locked;
pub use queue::Lane;
pub use queue::QueuePriority;
#[cfg(test)]
pub(crate) use queue::{
    admit_autonomous_follow_up, admit_kernel_notice, row_wakes_a_cell,
    withdraw_bash_completion_notice, withdraw_drained_inbox_notice,
};
pub(crate) use queue::{
    admit_inbox_notice, admit_inbox_reminder, checkpoint_queue_recovery,
    clear_withdrawn_progress_note, consume_shown_inbox_items_locked, continues_session_work,
    deliver_inbox_arrival_row_for_route_locked, enqueue_priority, gather_delivery_batch,
    inbox_wake_delivers_agent_message, parse_custom_message, parse_prompt_images, priority_index,
    queue_lanes, queued_completion_delivery_rows, refresh_inbox_wake_rows_locked,
    restore_queue_snapshot, restored_turn_policy, steering_cuts_run, QueueCheckpoint, QueueLanes,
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
#[cfg(test)]
use turn::TurnRunner;

pub(crate) use work_notify::WorkNotify;

use create::{active_session_id_of, worker_server_capabilities};
// session_summary/SummaryInputs serve the in-crate test modules only, so allow the unused import.
#[allow(unused_imports)]
pub(crate) use summary::{
    broadcast_custom_row_locked, compact_action_label, emit_worker_event_locked,
    emit_worker_event_with, persist_and_emit_goal_update, persist_custom_row, push_roster_delta,
    session_snapshot, session_summary, RosterPushContext, SummaryInputs,
};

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
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use pa_core::session_engine::agent_messaging::{
    AgentFamilyRelationship, AgentMessagePromptPayload, AGENT_MESSAGE_SOURCE,
    DEFAULT_AGENT_MESSAGE_MAX_PENDING_PER_SESSION,
};
use pa_types::platform::transport::{bind_transport, TransportStream};
use serde_json::{json, Value};
use tokio::sync::{oneshot, Notify};

#[cfg(test)]
use crate::agent_engine::AgentEngineConfig;
use crate::agent_engine::AgentSessionEngine;
use crate::autonomous_continuation::AUTONOMOUS_QUEUE_KEY;
#[cfg(test)]
use crate::engine::{EngineEvent, ScriptedEngine};
use crate::engine::{EngineModelSelection, PromptRequest, RlmSessionIdentity, SessionEngine};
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

impl Worker {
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
