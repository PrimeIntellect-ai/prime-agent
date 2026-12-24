//! Supervisor-backed RLM child sessions: the daemon's [`RlmSubagentHost`]
//! seam. `rlm.spawn`/`rlm.create_session` create real daemon sessions and
//! keep the parent-side roster the kernel reads. Unlike TS, each child runs
//! in its own supervised worker process; the kernel surface stays TS parity.

use serde_json::Map;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use pa_core::kernel::rlm_runtime::create_default_rlm_subagent_session_name;
use pa_core::session_engine::rlm_host::{
    RlmChildResult, RlmCreateSessionHandle, RlmCreateSessionRequest, RlmDeleteSubagentResult,
    RlmHostFuture, RlmSpawnHandle, RlmSpawnRequest, RlmSubagentActivity, RlmSubagentEntry,
    RlmSubagentHost,
};
use pa_core::session_engine::rlm_notices::{
    create_rlm_child_failure_message, create_rlm_child_terminal_notice, RlmChildTerminalNotice,
};
use pa_types::daemon::{DaemonCommand, DaemonSessionLifecycle, PromptInput};
use pa_types::session::CustomMessage;
use serde_json::{json, Value};
use tokio::sync::Mutex;

use pa_core::session_engine::rlm_host::{
    rlm_child_session_dir, rlm_depth_limit_error, spawn_name_unavailable_error,
};

use retirement::Retirement;
use run_state::{RunEvent, RunState, RunVerdict};

use crate::rlm_child_model::{
    assert_thinking_supported, cap_text, compact_rlm_text, resolve_child_cwd, resolve_child_model,
    rlm_child_label, ANSWER_TEXT_MAX_CHARS,
};
use crate::supervisor_link::SupervisorLink;
use crate::util::now_ms;

pub use pa_core::session_engine::rlm_host::DEFAULT_RLM_MAX_DEPTH;

/// Close reasons: `Killed` — jobs cancel, the session file archives;
/// `Shutdown` — the resume entry survives, so a later scheduled wake can
/// fire the jobs; `Replaced` — cron jobs survive, RLM heartbeats cancel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChildCloseReason {
    Killed,
    Shutdown,
    Replaced,
}

impl ChildCloseReason {
    /// The `rlmCloseReason` rest marker routed to the child worker; the
    /// plain client kill carries none and stays `Killed`.
    fn wire_marker(self) -> Option<&'static str> {
        match self {
            Self::Killed => None,
            Self::Shutdown => Some("shutdown"),
            Self::Replaced => Some("replaced"),
        }
    }
}

/// How long a detached child prompt waits for its spawning parent turn
/// before prompting anyway; a stuck turn must not orphan the child's task.
const TURN_DONE_WAIT_SECS: u64 = 60;

/// Grace between the first idle observation and the settle decision.
const WATCH_SETTLE_GRACE_MS: u64 = 250;
const CREATE_TIMEOUT_MS: u64 = 120_000;
const PROMPT_TIMEOUT_MS: u64 = 30_000;
const STATE_TIMEOUT_MS: u64 = 30_000;
const KILL_TIMEOUT_MS: u64 = 30_000;
/// Budget for one session rename over the supervisor route (TS uses 30s).
const RENAME_TIMEOUT_MS: u64 = 30_000;
/// Grace added to explicit `wait_for_idle` budgets at the caller link and supervisor route.
pub(crate) const IDLE_WAIT_GRACE_MS: u64 = 5_000;
const NOTICE_DELIVERY_TIMEOUT_MS: u64 = 30_000;
/// Prompts longer than this are not mirrored into create runtime metadata.
const RUNTIME_METADATA_PROMPT_MAX: usize = 4096;
/// One wait slice of the settle watcher; longer runs re-slice.
const WATCH_WAIT_SLICE_MS: u64 = 60_000;
const WATCH_POLL_INTERVAL_MS: u64 = 2_000;
/// Failed worker polls before settling an unreachable child as errored;
/// roster reads never run their own worker recovery.
const WATCH_MAX_UNREACHABLE_POLLS: u32 = 150;

#[derive(Debug, Clone, Default)]
pub struct ParentIdentity {
    pub rlm_depth: u32,
    pub rlm_max_depth: u32,
    /// Parent model selector (`provider/id`); children inherit it.
    pub model: Option<String>,
    pub cwd: Option<String>,
    /// Persisted parent session id (keys the session-artifacts tree).
    pub session_id: Option<String>,
    pub session_file: Option<String>,
    pub thinking: Option<String>,
    /// The parent session's resolved delegation effort; spawned children
    /// inherit it stepped down one rung.
    pub subagent_effort: Option<pa_types::ai::SubagentEffort>,
    /// Verification seam: create children with a scripted engine file.
    pub child_script: Option<String>,
    /// This session is a refinement child: it spawns no children (they
    /// would be ordinary sessions that can write the harness).
    pub refine_child: bool,
}

impl ParentIdentity {
    #[must_use]
    pub fn with_default_depth() -> Self {
        Self {
            rlm_max_depth: DEFAULT_RLM_MAX_DEPTH,
            ..Default::default()
        }
    }
}

/// One child's family-addressing identity, snapshotted without a worker
/// refresh; only the agent-message family view reads children through this shape.
#[derive(Debug, Clone)]
pub struct RlmChildIdentity {
    pub rlm_child_id: String,
    pub active_session_id: String,
    pub session_id: Option<String>,
    pub session_name: String,
}

/// The selector that reaches a child whether or not its worker is
/// resident: the persisted session id (the session-file stem the
/// supervisor's ledger wake resolves), else the RLM child id. The
/// spawn-time live id stops resolving once the worker passivates.
pub(crate) fn durable_child_selector(session_id: Option<&str>, rlm_child_id: &str) -> String {
    session_id.unwrap_or(rlm_child_id).to_string()
}

/// Peer rows can contain pushed snapshots or older supervisor pulls.
/// At equal embedded counters retain a direct observation conservatively;
/// a greater counter refreshes either source normally.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum ChildObservationSource {
    Roster,
    Direct,
}

#[derive(Debug)]
struct ChildObservation {
    request_order: u64,
    worker_instance_id: Option<String>,
    sequence: Option<u64>,
    source: ChildObservationSource,
}

/// One tracked child session.
#[derive(Debug)]
struct ChildRecord {
    rlm_child_id: String,
    session_name: String,
    active_session_id: String,
    session_id: Option<String>,
    session_dir: String,
    model: String,
    label: String,
    started_at_ms: u64,
    run: RunState,
    /// The Decision API child (`rlm.spawn kind="decision"`): its spawn
    /// task is a readiness handshake, never its whole run — the settle
    /// watcher's terminal handling (the ledger display's completed flip)
    /// is withheld for it.
    decision_child: bool,
    answer_preview: Option<String>,
    /// The full final-answer text (bounded by
    /// [`ANSWER_TEXT_MAX_CHARS`]), the collect envelope's binding lane:
    /// a consumer that extracts outputs (the factory's ports) needs the
    /// whole fenced JSON, while the roster rows keep the compact preview.
    answer_text: Option<String>,
    answer_captured: bool,
    /// A child agent message arrived since its task was admitted; the
    /// no-reply terminal notice is withheld once set.
    replied_since_task: bool,
    /// The latest progress note the parent observed on the child's live
    /// summary (the supervisor roster join, a refresh's `get_state`); a
    /// settled row keeps it — the child clears its own note at its run
    /// boundaries, so only what a read saw survives one.
    progress_note: Option<String>,
    /// The child's tool-call count as last observed live; `None` until a
    /// read saw one (the wire omits a zero count, TS parity).
    tool_use_count: Option<u64>,
    /// The child's own token usage as last observed live (the session
    /// summary's usage fold); `None` until a read saw one (the summary
    /// omits the object before any billable work).
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cost_usd: Option<f64>,
    /// Freshness of the last live summary, shared by roster and direct reads.
    live_observation: Option<ChildObservation>,
    /// Direct reads establish process generations in capture order.
    direct_observation: Arc<Mutex<()>>,
    /// The terminal notice was claimed: exactly one of the settle watcher,
    /// the delete path, or a late natural settle delivers it.
    notice_delivered: bool,
    /// A factory state's child: the factory reads its settle through
    /// collect, so no terminal notice reaches the parent conversation.
    factory: bool,
    /// The latest opt-in task-work observation, separate from the assistant
    /// turn's terminal status so resident child sessions remain resident.
    factory_task_busy: Option<bool>,
    /// The refinement child (the daemon's `refine_child` spawn): a
    /// one-shot refinement run whose record the registry retires at its
    /// own settle — no engine-side teardown — and whose terminal outcome
    /// goes to the engine's refine terminal hook, never the parent
    /// conversation.
    refine_child: bool,
    /// The delete or close of this child, kept apart from `run` so a live run
    /// is never faked settled during a delete's kill.
    retirement: Retirement,
    /// The child's durable session file.
    session_file: Option<String>,
    last_emitted_status: Option<&'static str>,
    /// Last projected outcome acknowledged by the supervisor roster for a
    /// registration epoch (deduplicates identical updates within an epoch while
    /// republishing whenever registration epoch, identity, verdict, reply,
    /// preview, or error changes, and retrying after failures).
    last_published_outcome: Option<PublishedChildOutcome>,
    /// Serializes outcome snapshot -> supervisor RPC -> dedup commit per child
    /// so concurrent transitions cannot reach the roster out of order.
    outcome_publish_lock: std::sync::Arc<tokio::sync::Mutex<()>>,
    /// Serializes kickoff admission, rename, and retirement for this child.
    rename_lock: std::sync::Arc<tokio::sync::Mutex<()>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PublishedChildOutcome {
    epoch: u64,
    active_session_id: String,
    session_file: Option<String>,
    session_id: Option<String>,
    outcome: pa_types::daemon::agent_roster::ChildOutcomeSummary,
}

impl ChildRecord {
    fn snapshot_value(&self) -> Value {
        let mut snapshot = json!({
            "id": self.rlm_child_id,
            "activeSessionId": self.active_session_id,
            "sessionName": self.session_name,
            "label": self.label,
            "status": self.run.status(),
            "durationMs": now_ms().saturating_sub(self.started_at_ms),
            "sessionDir": self.session_dir,
        });
        if !self.model.is_empty() {
            snapshot["model"] = json!(self.model);
        }
        if let Some(answer) = &self.answer_preview {
            snapshot["answerPreview"] = json!(answer);
        }
        if let Some(error) = self.run.error() {
            snapshot["error"] = json!(error);
        }
        snapshot
    }

    /// Kernel-roster status: `running` | `completed` | `error` |
    /// `cancelled` (TS keeps a cancelled run's status verbatim in the
    /// registry row).
    fn roster_status(&self) -> &'static str {
        match self.run.verdict() {
            None => "running",
            Some(RunVerdict::Done) => "completed",
            Some(RunVerdict::Error(_)) => "error",
            Some(RunVerdict::Cancelled(_)) => "cancelled",
        }
    }

    /// Project the child registry's tracked outcome onto the canonical
    /// camelCase wire summary carried on the child's supervisor roster row.
    fn outcome_summary(&self) -> pa_types::daemon::agent_roster::ChildOutcomeSummary {
        pa_types::daemon::agent_roster::ChildOutcomeSummary {
            task_state: self.roster_status().to_string(),
            replied_since_task: self.replied_since_task,
            answer_preview: self.answer_preview.clone(),
            error: self.run.error().map(str::to_string),
        }
    }

    fn matches(&self, target: &str) -> bool {
        self.matches_id(target) || self.session_name == target
    }

    /// The id selectors (the rename target resolution): every field a
    /// child handle or full session id can carry — never the name.
    fn matches_id(&self, target: &str) -> bool {
        self.rlm_child_id == target
            || self.active_session_id == target
            || self.session_id.as_deref() == Some(target)
    }
}

/// Count how many tracked child runs have not settled yet.
async fn count_unsettled(children: &[Arc<Mutex<ChildRecord>>]) -> usize {
    let mut active = 0;
    for record in children {
        if !record.lock().await.run.funnel_fired() {
            active += 1;
        }
    }
    active
}

/// Whether any record's settle funnel has not fired yet.
async fn any_unsettled(children: &[Arc<Mutex<ChildRecord>>]) -> bool {
    count_unsettled(children).await > 0
}

/// A deleted child's retained identity (TS `_deletedRlmChildRuns`
/// tombstone, #2388): the delete receipt promised a collectable cancelled
/// envelope, and only the fields that envelope reads survive the registry
/// removal, so a long-lived parent's deletions stay bounded (TS keeps the
/// label and the last progress note for the same reason).
#[derive(Debug, Clone)]
struct DeletedChild {
    rlm_child_id: String,
    active_session_id: String,
    session_id: Option<String>,
    session_name: String,
    session_dir: String,
    started_at_ms: u64,
    /// The roster status the row carried at its delete (the idempotent
    /// re-delete receipt reports it verbatim, so a repeated retire reads
    /// the same verdict as the first).
    status: &'static str,
    factory: bool,
    answer_preview: Option<String>,
    /// The envelope's error: the child's own terminal error when one was
    /// recorded, else the delete reason.
    error: String,
}

impl DeletedChild {
    /// The registry identity stands in for the session selectors a
    /// mid-teardown run still answered to (no session object is left).
    fn matches(&self, target: &str) -> bool {
        self.rlm_child_id == target
            || self.active_session_id == target
            || self.session_name == target
            || self.session_id.as_deref() == Some(target)
    }
}

/// RAII release of a spawn-name reservation: the name frees on settle,
/// failure, and cancellation of the admission future alike.
struct SpawnNameReservationGuard {
    inner: std::sync::Arc<SupervisorChildSessionsInner>,
    name: String,
}

impl Drop for SpawnNameReservationGuard {
    fn drop(&mut self) {
        self.inner.release_spawn_name(&self.name);
    }
}

/// RLM children as supervisor-managed daemon sessions. A cheap shared handle:
/// the daemon hands the same children registry to every kernel handler call.
pub struct SupervisorChildSessions {
    inner: Arc<SupervisorChildSessionsInner>,
}

/// The `delete_subagent` completion hook (context-tree cache
/// invalidation): once per completed delete with the deleted child's id.
pub type DeleteNotifier = std::sync::Arc<dyn Fn(&str) + Send + Sync>;

pub(crate) type ChildUpdateSink = std::sync::Arc<dyn Fn(Value) + Send + Sync>;

/// How a refinement child's run ended, as its parent applies it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RefineChildOutcome {
    /// The run finished: its final message is the proposal.
    Answered(String),
    /// The run ended without a proposal: its error or cancel reason, `None`
    /// for a run that ended without one or without a final message.
    Failed(Option<String>),
}

/// The parent engine's refinement-child terminal hook: the child's stable
/// `rlm_child_id` and how its run ended.
pub(crate) type RefineTerminalHook = std::sync::Arc<dyn Fn(&str, RefineChildOutcome) + Send + Sync>;

/// The parent worker's turn state as the detached child prompt tasks read it.
#[derive(Debug, Clone, Copy, Default)]
struct ParentTurn {
    completed: u64,
    running: bool,
}

struct SupervisorChildSessionsInner {
    link: Arc<SupervisorLink>,
    agent_dir: PathBuf,
    parent_active_session_id: String,
    /// The worker's supervisor token: the roster read that joins the
    /// children's live summaries authenticates with it.
    worker_token: String,
    /// Request-start order for independent roster and child-state connections.
    observation_requests: std::sync::atomic::AtomicU64,
    /// The parent session's live name (the worker's summary, the TS
    /// `sessionName` of every spawn row's `from` endpoint): `None` until
    /// the worker publishes a summary, and refreshed by every rename.
    parent_session_name: std::sync::Mutex<Option<String>>,
    // Std mutex: the identity lock is only a data swap, never held across
    // an await, so sync engine paths can set it without a runtime `block_on`.
    identity: std::sync::Mutex<ParentIdentity>,
    /// Shared ephemeral swarm board path inherited by children of `--no-session` trees.
    board_path: std::sync::Mutex<Option<std::path::PathBuf>>,
    children: Arc<Mutex<Vec<Arc<Mutex<ChildRecord>>>>>,
    /// Monotonic worker-registration epoch: incremented whenever the parent
    /// worker (re-)registers with the supervisor so a restarted supervisor's
    /// fresh `AgentRoster` receives every tracked child's current outcome.
    outcome_epoch: Arc<std::sync::atomic::AtomicU64>,
    /// Single coalescing background consumer for `worker_child_outcome` RPCs
    /// (mirrors `RosterPushQueue`, keeping 5s RPC timeouts off the settle tail
    /// and user-cancel abort paths).
    outcome_queue: OutcomePublishQueue,
    /// Spawn-name reservations held until admission is durable, so
    /// parallel same-name spawns cannot both admit (default names never reserve).
    pending_spawn_names: std::sync::Mutex<std::collections::HashSet<String>>,
    /// Delete-receipt tombstones: a deleted child's identity stays behind
    /// the registry so `collect` answers a just-deleted selector.
    deleted_children: std::sync::Mutex<std::collections::HashMap<String, DeletedChild>>,
    /// The parent worker's turn boundary: prompts spawned mid-turn wait for
    /// this boundary unless a positive collect releases that selected child.
    parent_turn: tokio::sync::watch::Sender<ParentTurn>,
    /// The parent engine's child-settle hook (goal continuation resume).
    settle_hook: std::sync::Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    /// Where a refinement child's terminal outcome goes instead of the
    /// parent conversation (the engine fails the refinement it never
    /// answered).
    refine_terminal_hook: std::sync::Mutex<Option<RefineTerminalHook>>,
    /// Whether any tracked child run is unsettled (the `any_running`
    /// verdict, re-read at every registry change): a sync read for the
    /// worker's session summary, and a change feed the worker turns into
    /// roster pushes.
    running: tokio::sync::watch::Sender<bool>,
    active_count: std::sync::atomic::AtomicUsize,
    /// The quiescence barrier's wake (TS `waitForRlmQuiescence`,
    /// agent-session.ts): `notify_waiters` fires once per settled child
    /// run - every settle site funnels through the settle hook below -
    /// and once per close walk, so a barrier parked behind descendant
    /// work re-reads the registry when the descendants settle.
    settle_notify: tokio::sync::Notify,
    /// The model-allowlist refusal telemetry: `spawn`/`create_session`
    /// refusals emit through the engine's shared lazily-built client.
    model_refusal_telemetry: std::sync::Arc<crate::model_allowlist::ModelRefusalTelemetry>,
    /// The delete notification hook: a deleted child must leave the cached
    /// `/context` children immediately, not wait for the next refresh.
    delete_notifier: std::sync::Mutex<Option<DeleteNotifier>>,
    child_update_sink: std::sync::Mutex<Option<ChildUpdateSink>>,
    /// The parent session's semantic-edge recorder (wired once the session
    /// engine is built; the settle watcher records a returned child's last
    /// committed request into it). `None` until the build or for sessions
    /// without a semantic identity.
    semantic_edges: std::sync::Mutex<
        Option<std::sync::Arc<pa_core::session_engine::semantic_edges::SemanticEdgeRecorder>>,
    >,
}

impl Drop for SupervisorChildSessionsInner {
    fn drop(&mut self) {
        self.outcome_queue.close();
    }
}

/// Coalescing background publisher for `worker_child_outcome` RPCs (mirrors
/// `RosterPushQueue` so 5s supervisor RPC timeouts never block the settle tail
/// or user-cancel abort path, and bursts coalesce in order).
struct OutcomePublishQueue {
    link: Arc<SupervisorLink>,
    worker_token: String,
    children: std::sync::Weak<Mutex<Vec<Arc<Mutex<ChildRecord>>>>>,
    outcome_epoch: Arc<std::sync::atomic::AtomicU64>,
    notify: Arc<tokio::sync::Notify>,
    pending: Arc<std::sync::atomic::AtomicBool>,
    closed: Arc<std::sync::atomic::AtomicBool>,
    consumer_started: std::sync::atomic::AtomicBool,
}

impl OutcomePublishQueue {
    fn new(
        link: Arc<SupervisorLink>,
        worker_token: String,
        children: std::sync::Weak<Mutex<Vec<Arc<Mutex<ChildRecord>>>>>,
        outcome_epoch: Arc<std::sync::atomic::AtomicU64>,
    ) -> Self {
        Self {
            link,
            worker_token,
            children,
            outcome_epoch,
            notify: Arc::new(tokio::sync::Notify::new()),
            pending: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            closed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            consumer_started: std::sync::atomic::AtomicBool::new(false),
        }
    }

    fn push(&self) {
        if self.worker_token.is_empty()
            || self.link.socket_path().as_os_str().is_empty()
            || self.closed.load(std::sync::atomic::Ordering::SeqCst)
        {
            return;
        }
        if !self
            .consumer_started
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let link = Arc::clone(&self.link);
                let worker_token = self.worker_token.clone();
                let children = self.children.clone();
                let outcome_epoch = Arc::clone(&self.outcome_epoch);
                let notify = Arc::clone(&self.notify);
                let pending = Arc::clone(&self.pending);
                let closed = Arc::clone(&self.closed);
                handle.spawn(async move {
                    loop {
                        notify.notified().await;
                        if closed.load(std::sync::atomic::Ordering::SeqCst) {
                            return;
                        }
                        pending.store(false, std::sync::atomic::Ordering::SeqCst);
                        let Some(children) = children.upgrade() else {
                            return;
                        };
                        let records = children.lock().await.clone();
                        for record in records {
                            if closed.load(std::sync::atomic::Ordering::SeqCst) {
                                return;
                            }
                            let _ = publish_child_outcome_once_with(
                                &link,
                                &worker_token,
                                &outcome_epoch,
                                &record,
                            )
                            .await;
                        }
                    }
                });
            } else {
                self.consumer_started
                    .store(false, std::sync::atomic::Ordering::SeqCst);
                return;
            }
        }
        if !self.pending.swap(true, std::sync::atomic::Ordering::SeqCst) {
            self.notify.notify_one();
        }
    }

    fn close(&self) {
        self.closed.store(true, std::sync::atomic::Ordering::SeqCst);
        self.notify.notify_one();
    }
}

async fn publish_child_outcome_once_with(
    link: &SupervisorLink,
    worker_token: &str,
    outcome_epoch: &std::sync::atomic::AtomicU64,
    record: &Arc<Mutex<ChildRecord>>,
) -> bool {
    let publish_lock = {
        let record = record.lock().await;
        Arc::clone(&record.outcome_publish_lock)
    };
    let _publish_guard = publish_lock.lock().await;
    let epoch = outcome_epoch.load(std::sync::atomic::Ordering::SeqCst);
    let snapshot = {
        let record = record.lock().await;
        let snapshot = PublishedChildOutcome {
            epoch,
            active_session_id: record.active_session_id.clone(),
            session_file: record.session_file.clone(),
            session_id: record.session_id.clone(),
            outcome: record.outcome_summary(),
        };
        if record.last_published_outcome.as_ref() == Some(&snapshot) {
            return true;
        }
        snapshot
    };
    let mut wire = json!({
        "type": "worker_child_outcome",
        "workerToken": worker_token,
        "childActiveSessionId": snapshot.active_session_id,
        "outcome": snapshot.outcome,
    });
    if let Some(session_file) = &snapshot.session_file {
        wire["childSessionFile"] = json!(session_file);
    }
    if let Some(session_id) = &snapshot.session_id {
        wire["childSessionId"] = json!(session_id);
    }
    if link
        .request_success(wire, Duration::from_secs(5))
        .await
        .is_ok()
    {
        let mut record = record.lock().await;
        record.last_published_outcome = Some(snapshot);
        true
    } else {
        // An ambiguous failure may still have been applied by the supervisor;
        // clear the cached acknowledgement so a rollback to a previously
        // acknowledged state still sends a corrective update.
        let mut record = record.lock().await;
        record.last_published_outcome = None;
        false
    }
}

impl Clone for SupervisorChildSessions {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl SupervisorChildSessions {
    /// Children registry bound to one parent session worker. The worker's
    /// supervisor token is known at construction (the daemon hands the same
    /// config to the message controllers) and rides the registry from the
    /// start: a roster read that joins the children's live summaries
    /// authenticates with it.
    pub fn new(
        link: Arc<SupervisorLink>,
        agent_dir: PathBuf,
        parent_active_session_id: String,
        model_refusal_telemetry: std::sync::Arc<crate::model_allowlist::ModelRefusalTelemetry>,
        worker_token: String,
    ) -> Self {
        let children = Arc::new(Mutex::new(Vec::new()));
        let outcome_epoch = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let outcome_queue = OutcomePublishQueue::new(
            Arc::clone(&link),
            worker_token.clone(),
            Arc::downgrade(&children),
            Arc::clone(&outcome_epoch),
        );
        Self {
            inner: Arc::new(SupervisorChildSessionsInner {
                link,
                agent_dir,
                parent_active_session_id,
                worker_token,
                observation_requests: std::sync::atomic::AtomicU64::new(0),
                parent_session_name: std::sync::Mutex::new(None),
                identity: std::sync::Mutex::new(ParentIdentity::with_default_depth()),
                board_path: std::sync::Mutex::new(None),
                children,
                outcome_epoch,
                outcome_queue,
                pending_spawn_names: std::sync::Mutex::new(std::collections::HashSet::new()),
                deleted_children: std::sync::Mutex::new(std::collections::HashMap::new()),
                parent_turn: tokio::sync::watch::Sender::new(ParentTurn::default()),
                settle_hook: std::sync::Mutex::new(None),
                refine_terminal_hook: std::sync::Mutex::new(None),
                running: tokio::sync::watch::Sender::new(false),
                active_count: std::sync::atomic::AtomicUsize::new(0),
                settle_notify: tokio::sync::Notify::new(),
                model_refusal_telemetry,
                delete_notifier: std::sync::Mutex::new(None),
                child_update_sink: std::sync::Mutex::new(None),
                semantic_edges: std::sync::Mutex::new(None),
            }),
        }
    }

    /// Invalidate cached child outcome acknowledgements after a supervisor
    /// (re-)registration and enqueue a republish of every tracked child's
    /// current outcome so a restarted supervisor's fresh `AgentRoster` keeps
    /// settled child states.
    pub(crate) fn republish_outcomes_after_registration(&self) {
        self.inner
            .outcome_epoch
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.inner.outcome_queue.push();
    }

    /// Test seam: synchronously drain every tracked child's pending outcome
    /// through `publish_child_outcome_once` (serialized with the background
    /// consumer via each child's `outcome_publish_lock`).
    #[cfg(test)]
    pub(crate) async fn flush_child_outcomes(&self) {
        let records = self.inner.children.lock().await.clone();
        for record in records {
            let _ = self.inner.publish_child_outcome_once(&record).await;
        }
    }

    /// Wire the delete notification hook (context-tree cache invalidation).
    ///
    /// # Panics
    ///
    /// Panics when the delete-notifier mutex is poisoned.
    pub fn set_delete_notifier(&self, notifier: DeleteNotifier) {
        *self
            .inner
            .delete_notifier
            .lock()
            .expect("delete notifier lock") = Some(notifier);
    }

    pub(crate) fn set_child_update_sink(&self, sink: ChildUpdateSink) {
        *self
            .inner
            .child_update_sink
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(sink);
    }

    /// The worker started a parent turn: spawns admitted from here on hold
    /// their task prompt until the boundary, unless a positive collect releases it.
    pub fn notify_turn_started(&self) {
        self.inner
            .parent_turn
            .send_modify(|turn| turn.running = true);
    }

    /// The worker saw the parent's turn end: release prompts still waiting
    /// on the boundary (called once per `EngineEvent::Done`).
    pub fn notify_turn_done(&self) {
        self.inner.parent_turn.send_modify(|turn| {
            turn.completed += 1;
            turn.running = false;
        });
    }

    /// Register the child-settle hook: fired once per settled child run
    /// so an owed goal continuation re-evaluates.
    ///
    /// # Panics
    ///
    /// Panics when the settle-hook mutex is poisoned.
    pub fn set_settle_hook(&self, hook: Arc<dyn Fn() + Send + Sync>) {
        *self.inner.settle_hook.lock().expect("settle hook lock") = Some(hook);
    }

    /// Register the refinement-child terminal hook: a refine child's
    /// terminal outcome reaches it instead of the parent conversation.
    pub(crate) fn set_refine_terminal_hook(&self, hook: RefineTerminalHook) {
        *self
            .inner
            .refine_terminal_hook
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(hook);
    }

    /// Wire the parent session's semantic-edge recorder (the per-build
    /// handoff): the settle watcher records a
    /// returned child's last committed request into it.
    ///
    /// # Panics
    ///
    /// Panics when the semantic-edges mutex is poisoned.
    pub fn set_semantic_edges(
        &self,
        recorder: Option<
            std::sync::Arc<pa_core::session_engine::semantic_edges::SemanticEdgeRecorder>,
        >,
    ) {
        *self
            .inner
            .semantic_edges
            .lock()
            .expect("semantic edges lock") = recorder;
    }

    /// Whether a spawn-name reservation currently holds `name` (the TS
    /// test peeks `_pendingRlmSubagentSessionNames`; the reservation must
    /// span the whole admission and release at its settle).
    #[cfg(test)]
    pub fn spawn_name_reserved(&self, name: &str) -> bool {
        self.inner
            .pending_spawn_names
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(name)
    }

    /// The barrier's wake permit (semantics on the `settle_notify` field).
    pub(crate) fn settle_notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.inner.settle_notify.notified()
    }

    /// Whether any tracked child run is still unsettled (one whose settle funnel has
    /// not fired).
    pub async fn any_running(&self) -> bool {
        self.inner.any_running().await
    }

    /// The last [`Self::any_running`] verdict, without awaiting the
    /// registry: the session summary counts this session as working
    /// while any of its children still runs.
    #[must_use]
    pub fn has_running_children(&self) -> bool {
        *self.inner.running.borrow()
    }

    /// Last observed count of active (unsettled) direct children, lock-free.
    #[must_use]
    pub fn active_child_count(&self) -> usize {
        self.inner
            .active_count
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// A feed that changes whenever [`Self::has_running_children`] flips.
    #[must_use]
    pub fn subscribe_running(&self) -> tokio::sync::watch::Receiver<bool> {
        self.inner.running.subscribe()
    }

    /// Close every tracked child session with the parent (TS
    /// `closeChildSessions`): a plain stop, not a delete; no terminal notice.
    ///
    /// # Errors
    ///
    /// Returns the first close failure after walking every child (kept tracked for retry).
    pub async fn close_children(&self, reason: ChildCloseReason) -> Result<()> {
        self.inner.close_children_inner(reason).await
    }

    /// Replace the parent identity (set once the worker session exists).
    ///
    /// # Panics
    ///
    /// Panics when the identity mutex is poisoned.
    pub fn set_identity(&self, identity: ParentIdentity) {
        *self.inner.identity.lock().expect("identity lock") = identity;
    }

    /// Set the tree-scoped ephemeral swarm board path inherited by spawned
    /// descendants of a `--no-session` session.
    pub fn set_board_path(&self, path: Option<std::path::PathBuf>) {
        *self
            .inner
            .board_path
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = path;
    }

    /// Replace the parent session's live name (the worker's summary — the
    /// `sessionName` of the spawn kickoff's `from` endpoint); `None` when
    /// the summary carries none.
    ///
    /// # Panics
    ///
    /// Panics when the name mutex is poisoned (a holder panicked while
    /// holding the lock).
    pub fn set_parent_session_name(&self, name: Option<String>) {
        *self
            .inner
            .parent_session_name
            .lock()
            .expect("parent session name lock") = name;
    }

    /// Rebuild the children registry from the spawn ledger (a restarted
    /// parent lists its ledger children again).
    pub async fn reseed_from_ledger(&self) {
        self.inner.reseed_from_ledger().await;
    }

    /// The inherited RLM depth bound (TS `getRlmMaxDepthStatus().maxDepth`
    /// before any chat override).
    ///
    /// # Panics
    ///
    /// Panics when the identity mutex is poisoned.
    #[must_use]
    pub fn rlm_max_depth(&self) -> u32 {
        self.inner
            .identity
            .lock()
            .expect("identity lock")
            .rlm_max_depth
    }

    /// Test-only read of the identity's model selector (for the regression test).
    #[cfg(test)]
    pub(crate) fn parent_model(&self) -> Option<String> {
        self.inner
            .identity
            .lock()
            .expect("identity lock")
            .model
            .clone()
    }

    /// Wire snapshots of the tracked children (TS
    /// `RlmChildAgentSnapshot`, the `get_rlm_children` response and the
    /// context-tree children): the child id, its live identity, label,
    /// run status, elapsed duration, answer preview, and session dir.
    /// `parent_id` (the parent's own RLM node id) is overlaid by the
    /// worker, which owns that identity.
    pub async fn child_snapshots(&self) -> Vec<Value> {
        let children = self.inner.children.lock().await;
        let mut snapshots = Vec::new();
        for record in children.iter() {
            let record = record.lock().await;
            snapshots.push(record.snapshot_value());
        }
        snapshots
    }

    /// Session directories and optional durable session ids for every tracked
    /// child — both live and deleted — so cumulative semantic-edge exports
    /// retain retired children's ledgers and resolve `subagent_cancel` edges.
    pub async fn semantic_edge_child_roots(&self) -> Vec<(PathBuf, Option<String>)> {
        let mut seen = std::collections::HashSet::new();
        let mut roots = Vec::new();
        {
            let children = self.inner.children.lock().await;
            for record in children.iter() {
                let record = record.lock().await;
                if !record.session_dir.is_empty() {
                    let dir = PathBuf::from(&record.session_dir);
                    if seen.insert(dir.clone()) {
                        roots.push((dir, record.session_id.clone()));
                    }
                }
            }
        }
        let mut deleted: Vec<(String, PathBuf, Option<String>)> = self
            .inner
            .deleted_children
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .filter(|child| !child.session_dir.is_empty())
            .map(|child| {
                (
                    child.rlm_child_id.clone(),
                    PathBuf::from(&child.session_dir),
                    child.session_id.clone(),
                )
            })
            .collect();
        deleted.sort_by(|left, right| left.0.cmp(&right.0));
        for (_, dir, session_id) in deleted {
            if seen.insert(dir.clone()) {
                roots.push((dir, session_id));
            }
        }
        roots
    }

    /// Registry snapshot for the `agent_message` family view: no
    /// per-child worker refresh, so addressing never blocks.
    pub async fn child_identities(&self) -> Vec<RlmChildIdentity> {
        let children = self.inner.children.lock().await;
        let mut identities = Vec::with_capacity(children.len());
        for record in children.iter() {
            let record = record.lock().await;
            identities.push(RlmChildIdentity {
                rlm_child_id: record.rlm_child_id.clone(),
                active_session_id: record.active_session_id.clone(),
                session_id: record.session_id.clone(),
                session_name: record.session_name.clone(),
            });
        }
        identities
    }

    /// Release a direct non-refine child's held mid-turn `[task from parent]` kickoff
    /// prompt and wait until the kickoff is admitted, so `agent_message.send` never
    /// arrives before the child's task prompt.
    ///
    /// # Errors
    ///
    /// Returns an error if the child's kickoff prompt was not admitted before the
    /// admission deadline or the child stopped before admission.
    pub async fn ensure_child_kickoff_admitted(&self, target: &str) -> Result<()> {
        let children = self.inner.children.lock().await.clone();
        let mut matched: Option<Arc<Mutex<ChildRecord>>> = None;
        for record in &children {
            let guard = record.lock().await;
            if guard.matches(target) {
                matched = Some(Arc::clone(record));
                break;
            }
        }
        if matched.is_none() && !children.is_empty() {
            if let Some(peers) = self.inner.child_roster_rows(&children).await {
                if let Some(live) = peers
                    .iter()
                    .find(|row| row.get("activeSessionId").and_then(Value::as_str) == Some(target))
                {
                    let live_child_id = live.get("rlmChildId").and_then(Value::as_str);
                    let live_session_id = live.get("sessionId").and_then(Value::as_str);
                    for record in &children {
                        let guard = record.lock().await;
                        if live_child_id.is_some_and(|id| guard.rlm_child_id == id)
                            || live_session_id
                                .is_some_and(|id| guard.session_id.as_deref() == Some(id))
                        {
                            matched = Some(Arc::clone(record));
                            break;
                        }
                    }
                }
            }
        }
        let Some(record) = matched else {
            return Ok(());
        };
        let needs_wait = {
            let mut guard = record.lock().await;
            if guard.refine_child || guard.run.prompt_admitted() {
                false
            } else {
                guard.run.apply(RunEvent::ReleasePrompt);
                true
            }
        };
        if !needs_wait {
            return Ok(());
        }
        let deadline = Instant::now() + Duration::from_secs(30);
        if !host::wait_for_prompt_state(&record, host::PromptWait::Admission, Some(deadline)).await
        {
            anyhow::bail!(
                "Child kickoff prompt for target \"{target}\" was not admitted before delivering agent_message"
            );
        }
        Ok(())
    }

    /// Release a refine child's held task prompt: its parent calls this once
    /// the child's flight is recorded, so the child's settle always finds it.
    pub async fn release_child_prompt(&self, rlm_child_id: &str) {
        let children = self.inner.children.lock().await;
        for record in children.iter() {
            let mut record = record.lock().await;
            if record.rlm_child_id == rlm_child_id {
                record.run.apply(RunEvent::ReleasePrompt);
                return;
            }
        }
    }

    /// Record that this child replied since its task was admitted; the
    /// settle watcher reads the flag before a no-reply notice.
    pub async fn mark_replied(&self, child_active_session_id: &str) {
        self.mark_replied_with_session(child_active_session_id, None)
            .await;
    }

    /// Record a child reply matched by `activeSessionId` or durable `sessionId`.
    /// Only updates `replied_since_task`: `observe_live_state` remains the sole
    /// writer of `record.active_session_id`.
    pub async fn mark_replied_with_session(
        &self,
        child_active_session_id: &str,
        child_session_id: Option<&str>,
    ) {
        let durable_id = child_session_id.filter(|id| !id.is_empty());
        let matched = {
            let children = self.inner.children.lock().await;
            let mut found = None;
            for record in children.iter() {
                let mut guard = record.lock().await;
                let matches_active = !child_active_session_id.is_empty()
                    && guard.active_session_id == child_active_session_id;
                let matches_durable =
                    durable_id.is_some_and(|sid| guard.session_id.as_deref() == Some(sid));
                if matches_active || matches_durable {
                    guard.replied_since_task = true;
                    found = Some(Arc::clone(record));
                    break;
                }
            }
            found
        };
        if matched.is_some() {
            self.inner.outcome_queue.push();
        }
    }

    /// Test seam: settle a pushed child record (the gate tests need a settled-only
    /// registry).
    #[cfg(test)]
    pub(crate) async fn settle_test_child(&self, child_active_session_id: &str) {
        let children = self.inner.children.lock().await.clone();
        for record in children {
            let matched = {
                let mut record = record.lock().await;
                let matched = record.active_session_id == child_active_session_id;
                if matched {
                    record.run.apply(RunEvent::IdleRead {
                        final_turn_error: None,
                    });
                }
                matched
            };
            if matched {
                self.inner.outcome_queue.push();
                // The settle funnel marks the run settled and fires the hook
                // that releases the goal continuation, as a real settle does.
                self.inner.fire_settle_hook(&record).await;
            }
        }
    }

    /// Test seam: settle a pushed child record as completed (with optional
    /// `answer_preview`) through `emit_child_update` -> `worker_child_outcome`.
    #[cfg(test)]
    pub(crate) async fn settle_test_child_done(
        &self,
        child_active_session_id: &str,
        answer_preview: Option<String>,
    ) {
        self.settle_test_child_inner(
            child_active_session_id,
            RunEvent::IdleRead {
                final_turn_error: None,
            },
            answer_preview,
        )
        .await;
    }

    /// Test seam: settle a pushed child record as failed through
    /// `emit_child_update` -> `worker_child_outcome`.
    #[cfg(test)]
    pub(crate) async fn settle_test_child_failed(
        &self,
        child_active_session_id: &str,
        error: String,
    ) {
        self.settle_test_child_inner(child_active_session_id, RunEvent::Failed(error), None)
            .await;
    }

    #[cfg(test)]
    async fn settle_test_child_inner(
        &self,
        child_active_session_id: &str,
        event: RunEvent,
        answer_preview: Option<String>,
    ) {
        let children = self.inner.children.lock().await.clone();
        let mut target = None;
        for record in children {
            if record.lock().await.active_session_id == child_active_session_id {
                target = Some(record);
                break;
            }
        }
        if let Some(record) = target {
            {
                let mut guard = record.lock().await;
                guard.answer_preview = answer_preview;
                guard.run.apply(event);
            }
            self.inner.emit_child_update(&record).await;
            self.flush_child_outcomes().await;
            self.inner.fire_settle_hook(&record).await;
        }
    }

    /// Test seam: admit one child record without the supervisor round trip
    /// (the controller tests exercise the family join on registry state).
    #[cfg(test)]
    pub(crate) async fn push_test_child(&self, identity: RlmChildIdentity) {
        self.inner
            .children
            .lock()
            .await
            .push(Arc::new(Mutex::new(ChildRecord {
                rlm_child_id: identity.rlm_child_id,
                session_name: identity.session_name,
                active_session_id: identity.active_session_id,
                session_id: identity.session_id,
                session_dir: String::new(),
                model: String::new(),
                label: String::new(),
                started_at_ms: 0,
                run: RunState::admitted(),
                decision_child: false,
                answer_preview: None,
                answer_text: None,
                answer_captured: false,
                replied_since_task: false,
                progress_note: None,
                tool_use_count: None,
                input_tokens: None,
                output_tokens: None,
                cost_usd: None,
                live_observation: None,
                direct_observation: Arc::new(Mutex::new(())),
                notice_delivered: false,
                factory: false,
                factory_task_busy: None,
                refine_child: false,
                retirement: Retirement::live(),
                session_file: None,
                last_emitted_status: None,
                last_published_outcome: None,
                outcome_publish_lock: std::sync::Arc::new(tokio::sync::Mutex::new(())),
                rename_lock: std::sync::Arc::new(tokio::sync::Mutex::new(())),
            })));
    }

    /// Set only the inherited model selector (the engine resolves its
    /// model when it builds the session).
    ///
    /// # Panics
    ///
    /// Panics when the identity mutex is poisoned.
    pub fn set_model(&self, model: String) {
        self.inner.identity.lock().expect("identity lock").model = Some(model);
    }

    /// Set the session's RLM depth bound: the registry is the bound every
    /// spawn checks, so children respect it immediately.
    ///
    /// # Panics
    ///
    /// Panics when the identity mutex is poisoned.
    pub fn set_rlm_max_depth(&self, max_depth: u32) {
        self.inner
            .identity
            .lock()
            .expect("identity lock")
            .rlm_max_depth = max_depth;
    }

    /// Cancel one live child run: abort the worker's in-flight turn and
    /// claim the terminal notice. `false` for an unknown or settled id.
    pub async fn cancel_child_run(&self, child_id: &str) -> bool {
        self.inner.cancel_child_run(child_id).await
    }

    /// Delete one inactive child by id: `"running"` while work is in flight,
    /// `"deleted"` once torn down, `"not_found"` for an unknown id.
    ///
    /// # Errors
    ///
    /// Returns an error when the child teardown fails (the kill times out or errors).
    pub async fn delete_inactive_subagent(&self, child_id: &str) -> Result<&'static str> {
        self.inner.delete_inactive_subagent(child_id).await
    }

    fn entry(record: &ChildRecord) -> RlmSubagentEntry {
        let running = record.run.is_running();
        RlmSubagentEntry {
            rlm_child_id: record.rlm_child_id.clone(),
            active_session_id: Some(record.active_session_id.clone()),
            session_id: record.session_id.clone(),
            session_name: record.session_name.clone(),
            session_dir: record.session_dir.clone(),
            status: record.roster_status(),
            // Live tool introspection across worker processes is a follow-up;
            // a running child reports `executing`.
            activity: running.then_some(RlmSubagentActivity {
                kind: "executing",
                tool_name: None,
            }),
            tool_use_count: record.tool_use_count,
            duration_ms: Some(now_ms().saturating_sub(record.started_at_ms)),
            answer_preview: record.answer_preview.clone(),
            replied_since_task: Some(record.replied_since_task),
            progress_note: record.progress_note.clone(),
            label: (!record.label.is_empty()).then(|| record.label.clone()),
            last_activity_at: Some(record.started_at_ms),
            activity_stale_ms: None,
        }
    }

    /// The collect envelope of one live record. `board_posts` is the
    /// child's contribution count on the tree's swarm board, read once
    /// per collect call by the caller (the inner registry's
    /// `board_contributions`).
    fn collect_result(record: &ChildRecord, board_posts: Option<u64>) -> RlmChildResult {
        RlmChildResult {
            rlm_child_id: record.rlm_child_id.clone(),
            session_name: Some(record.session_name.clone()),
            session_dir: Some(record.session_dir.clone()),
            status: record.run.status(),
            settled: !record.run.is_running(),
            factory_task_busy: if record.factory {
                record.factory_task_busy
            } else {
                None
            },
            answer_preview: record.answer_preview.clone(),
            answer_text: record.answer_text.clone(),
            error: record.run.error().map(str::to_string),
            // A settled child's own run time: a parent that collects it late
            // (a paused factory run) does not count the wait.
            duration_ms: Some(
                record
                    .run
                    .ended_at_ms()
                    .unwrap_or_else(now_ms)
                    .saturating_sub(record.started_at_ms),
            ),
            tool_uses: record.tool_use_count,
            input_tokens: record.input_tokens,
            output_tokens: record.output_tokens,
            cost_usd: record.cost_usd,
            board_posts,
            replied_since_task: Some(record.replied_since_task),
        }
    }

    /// The envelope for a target whose delete receipt already returned:
    /// a settled answer, not a snapshot that invites re-polling.
    fn deleted_collect_result(deleted: &DeletedChild) -> RlmChildResult {
        RlmChildResult {
            rlm_child_id: deleted.rlm_child_id.clone(),
            session_name: Some(deleted.session_name.clone()),
            session_dir: Some(deleted.session_dir.clone()),
            status: "cancelled",
            settled: true,
            factory_task_busy: deleted.factory.then_some(false),
            answer_preview: deleted.answer_preview.clone(),
            answer_text: None,
            error: Some(deleted.error.clone()),
            duration_ms: Some(now_ms().saturating_sub(deleted.started_at_ms)),
            tool_uses: None,
            input_tokens: None,
            output_tokens: None,
            cost_usd: None,
            board_posts: None,
            replied_since_task: None,
        }
    }
}

/// Update `record.active_session_id` when a live worker summary (returned via
/// `get_state` or the session roster after a worker replacement) reports a new
/// active session ID for the same durable session.
fn reconcile_child_active_session_id(record: &mut ChildRecord, summary: &Value) {
    let Some(live_id) = summary
        .get("activeSessionId")
        .or_else(|| summary.get("id"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
    else {
        return;
    };
    if let (Some(expected_session_id), Some(observed_session_id)) = (
        record.session_id.as_deref(),
        summary
            .get("sessionId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty()),
    ) {
        if expected_session_id != observed_session_id {
            return;
        }
    }
    if record.active_session_id != live_id {
        record.active_session_id = live_id.to_string();
    }
}

impl SupervisorChildSessionsInner {
    /// Fire the settle hook off-thread (the settle sites run inside
    /// watcher tasks; the hook owns its own scheduling). The funnel marks
    /// the record settled and wakes the barrier only after the terminal
    /// notice is delivered. Returns whether the run is settled: a run that a
    /// refused cancel rolled back to running fires nothing.
    pub(crate) async fn fire_settle_hook(&self, record: &Arc<Mutex<ChildRecord>>) -> bool {
        {
            let mut record = record.lock().await;
            record.run.apply(RunEvent::Funnel);
            if !record.run.funnel_fired() {
                return false;
            }
        }
        self.refresh_running().await;
        self.settle_notify.notify_waiters();
        let hook = self
            .settle_hook
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(hook) = hook {
            std::thread::spawn(move || hook());
        }
        true
    }

    /// Whether any tracked child run's settle funnel has not fired yet.
    pub(crate) async fn any_running(&self) -> bool {
        let children = self.children.lock().await;
        any_unsettled(&children).await
    }

    /// Re-read [`Self::any_running`] into the `running` feed after a
    /// registry change (a registration, a settle, a close walk). The read
    /// and the publish share one hold of the children lock, so racing
    /// refreshes publish in order and the last one always reflects the
    /// registry after every change that preceded it.
    pub(crate) async fn refresh_running(&self) {
        let children = self.children.lock().await;
        let active = count_unsettled(&children).await;
        self.active_count
            .store(active, std::sync::atomic::Ordering::Relaxed);
        let running = active > 0;
        self.running.send_if_modified(|current| {
            let changed = *current != running;
            *current = running;
            changed
        });
    }

    /// The supervisor's pushed worker roster (`list_agent_peers`): one
    /// in-memory read per roster call, no child-worker round trip. `None`
    /// when no child is live (settled rows keep their cached values), or
    /// when the supervisor is unreachable: the rows keep the last observed
    /// values instead of failing the read.
    pub(super) async fn child_roster_rows(
        &self,
        records: &[Arc<Mutex<ChildRecord>>],
    ) -> Option<Vec<Value>> {
        let running = async {
            for record in records {
                if record.lock().await.run.is_running() {
                    return true;
                }
            }
            false
        }
        .await;
        if !running {
            return None;
        }
        let data = self
            .link
            .request_success(
                json!({ "type": "list_agent_peers", "workerToken": self.worker_token }),
                Duration::from_secs(5),
            )
            .await
            .ok()?;
        Some(
            data.get("peers")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
        )
    }

    /// The tree's swarm-board contribution counts for one `rlm.collect`:
    /// the board file read once off-thread, each authoring session's
    /// posts-plus-votes total keyed by durable session id, so the
    /// per-child lookup stays O(1). `None` when the parent session file
    /// resolves no board (no durable file, or the tree never wrote one).
    pub(super) async fn board_contributions(
        &self,
    ) -> Option<std::collections::HashMap<String, u64>> {
        let explicit_board = self
            .board_path
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let session_file = self
            .identity
            .lock()
            .expect("identity lock")
            .session_file
            .clone();
        if explicit_board.is_none() && session_file.is_none() {
            return None;
        }
        tokio::task::spawn_blocking(move || {
            let board = explicit_board.or_else(|| {
                session_file.as_deref().and_then(|file| {
                    pa_core::session_engine::swarm_board::swarm_board_path(Some(
                        std::path::Path::new(file),
                    ))
                })
            })?;
            pa_core::session_engine::swarm_board::board_contribution_counts(&board)
        })
        .await
        .ok()
        .flatten()
    }

    /// Merge both read paths by the worker's captured counter, not response
    /// arrival. Request order breaks ties within one process generation.
    pub(super) async fn observe_live_state(
        &self,
        record: &Arc<Mutex<ChildRecord>>,
        summary: &Value,
        request_order: u64,
        source: ChildObservationSource,
    ) {
        let observation = ChildObservation {
            request_order,
            worker_instance_id: summary
                .get("workerInstanceId")
                .and_then(Value::as_str)
                .filter(|instance| !instance.is_empty())
                .map(str::to_string),
            sequence: summary.get("rosterDeltaSequence").and_then(Value::as_u64),
            source,
        };
        let direct_observation = {
            let record = record.lock().await;
            Arc::clone(&record.direct_observation)
        };
        // A roster read must not initialize a generation while an older
        // direct request is in flight, and must never wait behind that request.
        let _roster_guard = match source {
            ChildObservationSource::Roster => match direct_observation.try_lock() {
                Ok(guard) => Some(guard),
                Err(_) => return,
            },
            ChildObservationSource::Direct => None,
        };
        let mut record = record.lock().await;
        if let Some(previous) = &record.live_observation {
            let fresh = if observation.worker_instance_id == previous.worker_instance_id {
                match (observation.sequence, previous.sequence) {
                    (Some(sequence), Some(previous_sequence)) => {
                        (sequence, source, request_order)
                            > (previous_sequence, previous.source, previous.request_order)
                    }
                    _ => request_order > previous.request_order,
                }
            } else {
                // Only serialized direct reads establish a replacement.
                source == ChildObservationSource::Direct
            };
            if !fresh {
                return;
            }
            if observation.worker_instance_id != previous.worker_instance_id {
                record.progress_note = None;
                record.tool_use_count = None;
                record.input_tokens = None;
                record.output_tokens = None;
                record.cost_usd = None;
            }
        }
        reconcile_child_active_session_id(&mut record, summary);
        if let Some(note) = summary.get("progressNote").and_then(Value::as_str) {
            record.progress_note = Some(note.to_string());
        }
        // An omitted count is zero, including after a session replacement.
        record.tool_use_count = summary.get("toolUseCount").and_then(Value::as_u64);
        // The summary's own-usage fold (`inputTokens`/`outputTokens`/`cost`)
        // is the per-child token telemetry the collect envelope serves; an
        // omitted object means no billable work was observed yet.
        let usage = summary.get("usage").filter(|usage| !usage.is_null());
        record.input_tokens = usage
            .and_then(|usage| usage.get("inputTokens"))
            .and_then(Value::as_u64);
        record.output_tokens = usage
            .and_then(|usage| usage.get("outputTokens"))
            .and_then(Value::as_u64);
        record.cost_usd = usage
            .and_then(|usage| usage.get("cost"))
            .and_then(Value::as_f64);
        record.live_observation = Some(observation);
    }

    /// Attempt a single serialized `worker_child_outcome` delivery for one child.
    /// Returns `true` when the latest outcome for the current registration epoch
    /// is acknowledged (either already published or just delivered) and `false`
    /// when the RPC failed.
    #[cfg(test)]
    pub(crate) async fn publish_child_outcome_once(
        &self,
        record: &Arc<Mutex<ChildRecord>>,
    ) -> bool {
        if self.worker_token.is_empty() || self.link.socket_path().as_os_str().is_empty() {
            return true;
        }
        publish_child_outcome_once_with(&self.link, &self.worker_token, &self.outcome_epoch, record)
            .await
    }

    pub(crate) async fn emit_child_update(&self, record: &Arc<Mutex<ChildRecord>>) {
        self.outcome_queue.push();
        let sink = self
            .child_update_sink
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let Some(sink) = sink else {
            return;
        };
        let row = {
            let mut record = record.lock().await;
            let status = record.run.status();
            if record.last_emitted_status == Some(status) {
                return;
            }
            record.last_emitted_status = Some(status);
            record.snapshot_value()
        };
        sink(row);
    }

    /// Wait for the parent turn that spawned a task to complete (generation
    /// strictly greater than the one captured at spawn admission). Bounded:
    /// a turn that never settles releases the child anyway.
    pub async fn wait_turn_done(&self, generation: u64) {
        let mut receiver = self.parent_turn.subscribe();
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(TURN_DONE_WAIT_SECS),
            receiver.wait_for(|turn| turn.completed > generation),
        )
        .await;
    }

    /// Send one daemon command over the link; the link owns timeouts/reconnects.
    async fn command(&self, command: &DaemonCommand, timeout_ms: u64) -> Result<Value> {
        let wire = serde_json::to_value(command).context("serialize supervisor link command")?;
        self.link
            .request_success(wire, Duration::from_millis(timeout_ms))
            .await
    }

    /// A name conflicts when any retained or live child already holds it
    /// (the parent-side half of the check).
    async fn assert_name_available(&self, name: &str, depth: u32) -> Result<()> {
        let children = self.children.lock().await;
        for record in children.iter() {
            if record.lock().await.session_name == name {
                return Err(spawn_name_unavailable_error(name, depth));
            }
        }
        Ok(())
    }

    /// Reserve a requested spawn name: `false` when another admission already holds it.
    fn reserve_spawn_name(&self, name: &str) -> bool {
        self.pending_spawn_names
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(name.to_string())
    }

    /// Release one spawn-name reservation: the registration made the
    /// name durable, or the admission failed and the name is free again.
    fn release_spawn_name(&self, name: &str) {
        self.pending_spawn_names
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(name);
    }

    /// The per-child session directory under the parent's artifacts tree.
    fn child_session_dir(&self, child_id: &str, identity: &ParentIdentity) -> Result<PathBuf> {
        rlm_child_session_dir(&self.agent_dir, identity.session_id.as_deref(), child_id)
            .with_context(|| format!("spawn RLM child session dir {child_id}"))
    }
}

mod host;
mod lifecycle;
mod registry;
mod retirement;
mod run_state;
#[cfg(test)]
mod watch_tests;

/// A gated fake supervisor parks each `create` until the test answers,
/// so the reservation's lifecycle is observable.
#[cfg(test)]
mod spawn_name_reservation_tests;

#[cfg(test)]
mod subagent_effort_tests;
