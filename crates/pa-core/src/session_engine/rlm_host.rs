//! The `rlm.*` kernel host-request bridge: wire validation, the child-session
//! host seam, and handler registration for `rlm.spawn` (`rlm.run`),
//! `rlm.create_session`, `rlm.find_models`, `rlm.list_subagents`,
//! `rlm.collect`, `rlm.progress.note`, `rlm.delete_subagent`,
//! `rlm.rename`, `rlm.session.messages`, and `rlm.pull_bot_files`.
//!
//! Wire contract: the Python side (`rlm/__init__.py`) sends typed requests and
//! parses strict `snake_case` replies. Pure normalization lives in
//! `kernel/rlm_runtime`; this module owns payload validation and the split
//! between what pa-core decides locally (shape checks, model search, note
//! throttling) and what the child-session host owns (spawn, roster, collect).

use std::future::Future;
use std::sync::Arc;
use std::time::Instant;

use serde_json::{json, Map, Value};

/// The typed spawn placement [`RlmSpawnRequest::target`] carries. Re-exported
/// from the pure RLM-surface module (which owns the placement normalizer and
/// the placement design note) so the request vocabulary imports from one
/// place.
pub use crate::kernel::rlm_runtime::RlmSpawnTarget;
use crate::kernel::rlm_runtime::{
    find_rlm_model_matches, kwargs_from_payload, normalize_requested_rlm_spawn_target,
    normalize_requested_rlm_subagent_effort,
    normalize_requested_rlm_subagent_model, normalize_requested_rlm_subagent_session_name,
    normalize_requested_rlm_subagent_thinking_level, RlmModelInfo, DEFAULT_RLM_MODEL_SEARCH_LIMIT,
    MAX_RLM_MODEL_SEARCH_LIMIT,
};
use crate::kernel::shared::{host_handler, HostRequestHandlers};
use crate::models::registry::ModelRegistry;

use super::agent_messaging::assert_direct_agent_message_target;

/// Hard bound for one progress note; the throttle interval lives here too.
pub const RLM_PROGRESS_NOTE_MAX_LENGTH: usize = 512;
pub const RLM_PROGRESS_NOTE_MIN_INTERVAL_MS: u64 = 10_000;
const RLM_COLLECT_MAX_TIMEOUT_MS: u64 = 2_147_483_647;

// Wire shapes (strict snake_case, parsed by the Python rlm module)

/// `rlm.spawn` handle returned once the child task is admitted.
#[derive(Debug, Clone, serde::Serialize)]
pub struct RlmSpawnHandle {
    pub rlm_child_id: String,
    pub name: String,
    pub session_dir: String,
    pub model: String,
    /// Why the child runs on another model than the one it inherited.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notice: Option<String>,
}

/// `rlm.create_session` handle: one resident depth-0 daemon session.
#[derive(Debug, Clone, serde::Serialize)]
pub struct RlmCreateSessionHandle {
    pub active_session_id: String,
    pub session_id: String,
    pub name: String,
    pub session_file: String,
    pub model: String,
}

/// One roster row of `rlm.list_subagents`.
#[derive(Debug, Clone, serde::Serialize)]
pub struct RlmSubagentEntry {
    pub rlm_child_id: String,
    pub active_session_id: Option<String>,
    pub session_id: Option<String>,
    pub session_name: String,
    pub session_dir: String,
    /// `running` | `completed` | `error` | `cancelled` (a cancelled run
    /// keeps its status verbatim in the registry row).
    pub status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activity: Option<RlmSubagentActivity>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_use_count: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub answer_preview: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replied_since_task: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress_note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_activity_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activity_stale_ms: Option<u64>,
}

/// Live child activity projected onto the roster row.
#[derive(Debug, Clone, serde::Serialize)]
pub struct RlmSubagentActivity {
    /// `waiting` | `writing` | `executing`.
    pub kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
}

/// `rlm.delete_subagent` reply: the deleted row plus the outcome.
#[derive(Debug, Clone, serde::Serialize)]
pub struct RlmDeleteSubagentResult {
    pub subagent: RlmSubagentEntry,
    /// `deleted` | `skipped_running`; absent when the host reports neither.
    /// A re-delete of an already-deleted selector is idempotent and reports
    /// `deleted` with the tombstone row (retirement never errors on the
    /// second call).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome: Option<&'static str>,
}

/// One `rlm.collect` result envelope.
#[derive(Debug, Clone, serde::Serialize)]
pub struct RlmChildResult {
    pub rlm_child_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_dir: Option<String>,
    /// `queued` | `running` | `done` | `error` | `cancelled`.
    pub status: &'static str,
    pub settled: bool,
    /// Optional factory task-background observation: true means busy, false
    /// confirms idle, and absent means unobserved (or an ordinary child).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub factory_task_busy: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub answer_preview: Option<String>,
    /// The full final-answer text (the settle-binding lane; the roster
    /// preview stays compact), bounded by the host.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub answer_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_uses: Option<u64>,
    /// The child's own token usage as last observed live (the session
    /// summary's usage fold): input tokens fold cache reads and writes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    /// The provider-billed cost of the child's own usage, in USD.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    /// The child's posts and votes on the tree's swarm board; `None`
    /// when the tree has no board file (or the child has no durable
    /// session id to attribute yet).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub board_posts: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replied_since_task: Option<bool>,
}

// Requests into the host

/// The child kind a spawn selects.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RlmSpawnKind {
    /// An ordinary agent subagent (the default).
    #[default]
    Subagent,
    /// The Decision API child (`kind="decision"`): the settings
    /// `decisionModel` serves it, and its intake answers every message
    /// with one decision.
    Decision,
    /// The refinement child: the daemon's refine command spawns it to
    /// run one planning pass instead of the agent engine. The kernel
    /// surface never selects it.
    Refine,
}

/// Validated `rlm.spawn` request handed to the child-session host.
#[derive(Debug, Clone)]
pub struct RlmSpawnRequest {
    pub prompt: String,
    /// Explicit session name; the host derives a default when absent.
    pub name: Option<String>,
    /// Model reference (selector or short form); the host resolves it.
    pub model: Option<String>,
    /// Validated thinking level; the host checks model support.
    pub thinking: Option<String>,
    /// Explicit delegation effort for the child; `None` inherits the
    /// parent's effort stepped down one rung.
    pub subagent_effort: Option<pa_types::ai::SubagentEffort>,
    /// The child kind the spawn selects: the default subagent or a
    /// dedicated child engine. One enum field, not a bool per kind.
    pub kind: RlmSpawnKind,
    /// Working directory; the host resolves relative paths against the session cwd.
    pub cwd: Option<String>,
    /// The parent's in-flight turn request the spawn anchors to (TS
    /// `spawnedByRequestId`): `None` for a spawn outside an active run.
    pub spawned_by_request_id: Option<String>,
    /// The factory run that spawned the child; the daemon records it on
    /// the child's ledger spawn edge.
    pub factory: Option<RlmFactoryTag>,
    /// Typed placement (`target` kwarg; see [`RlmSpawnTarget`] for the
    /// placement contract). `Local` when the kwarg is omitted; a
    /// `Sandbox` target routes to the daemon's bot manager.
    pub target: RlmSpawnTarget,
    /// A bot's GitHub access (`github` kwarg, sandbox targets only):
    /// `None` follows the `bots.github` setting.
    pub github: Option<bool>,
    /// The `bots` kwarg (sandbox targets only): the bot may spawn its own
    /// bots. `None` and `false` are the same: a bot spawns bots only when
    /// asked to.
    pub bots: bool,
    /// The `cpu` kwarg (sandbox targets only): the bot sandbox's vCPU
    /// count. `None` keeps the small default.
    pub cpu: Option<u32>,
    /// The `memory_gb` kwarg (sandbox targets only): the bot sandbox's
    /// memory in GB. `None` keeps the small default.
    pub memory_gb: Option<u32>,
}

/// The factory executor's run tag on a spawned child (`rlm.spawn`'s
/// private `factory` kwarg, wire shape `{runId, specId, stateId}`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RlmFactoryTag {
    pub run_id: String,
    pub spec_id: String,
    pub state_id: String,
    /// The state's output contract (a `pa_factory::Contract` plus the
    /// bound `inputs`), handed to the child's `factory.emit` through its
    /// create's runtime metadata. It is never part of the ledger's spawn
    /// edge.
    #[serde(skip)]
    pub contract: Option<Value>,
}

/// Validated `rlm.create_session` request handed to the host.
#[derive(Debug, Clone)]
pub struct RlmCreateSessionRequest {
    pub prompt: String,
    pub name: Option<String>,
    pub model: Option<String>,
    pub thinking: Option<String>,
    pub cwd: Option<String>,
}

/// One pending host call. Boxed (not RPITIT): the host crosses the pa-core/pa-daemon boundary
/// as a dyn object — the daemon supplies the implementation, pa-core owns the contract.
pub type RlmHostFuture<T> = std::pin::Pin<Box<dyn Future<Output = anyhow::Result<T>> + Send>>;

/// The child-session machinery the daemon supplies. Sessions without a
/// host answer with the no-children behavior: empty rosters, explicit
/// spawn failures, no selector matches.
pub trait RlmSubagentHost: Send + Sync {
    fn spawn(&self, request: RlmSpawnRequest) -> RlmHostFuture<RlmSpawnHandle>;
    fn create_session(
        &self,
        request: RlmCreateSessionRequest,
    ) -> RlmHostFuture<RlmCreateSessionHandle>;
    fn list_subagents(&self) -> RlmHostFuture<Vec<RlmSubagentEntry>>;
    /// Current count of active (unsettled/running) direct subagents.
    fn active_subagent_count(&self) -> RlmHostFuture<usize> {
        let list = self.list_subagents();
        Box::pin(async move {
            Ok(list
                .await?
                .into_iter()
                .filter(|entry| entry.status == "running")
                .count())
        })
    }
    fn delete_subagent(&self, target: String) -> RlmHostFuture<RlmDeleteSubagentResult>;
    /// A timeout returns snapshots, never errors. `wait_any` returns on the
    /// FIRST selected settlement instead of waiting for every target (the
    /// default wait-for-all behavior); it only matters with a positive
    /// timeout.
    fn collect(
        &self,
        targets: Vec<String>,
        timeout_ms: u64,
        wait_any: bool,
    ) -> RlmHostFuture<Vec<RlmChildResult>>;
    /// Rename the current session (`session_id` absent) or one direct
    /// child (TS `rlm.rename`); answers the applied name.
    fn rename(&self, name: String, session_id: Option<String>) -> RlmHostFuture<String>;
    /// One slice of the current session's display transcript
    /// (`rlm.session.messages`): `rows[start:][:limit]` over the rows whose role
    /// matches a `roles` glob, as `{messages: [{index, id, message}], total}`.
    /// Only the daemon keeps that transcript.
    fn session_messages(
        &self,
        _start: i64,
        _limit: u64,
        _roles: Vec<String>,
    ) -> RlmHostFuture<Value> {
        Box::pin(async { anyhow::bail!("rlm.session.messages requires a daemon-backed session") })
    }
    /// Copy `path` out of the owned bot `bot` into the local directory
    /// `dest` (`rlm.pull_bot_files`); answers the written file paths.
    fn pull_bot_files(
        &self,
        _bot: String,
        _path: String,
        _dest: String,
    ) -> RlmHostFuture<Vec<String>> {
        Box::pin(async { anyhow::bail!("rlm.pull_bot_files requires a daemon-backed session") })
    }
}

/// Host behavior for sessions with no child runtime: truthful empties and the
/// TS selector errors, so the kernel surface never silently invents children.
/// A self-rename still lands locally (TS `setSessionName`): the session's own
/// `session_info` name row.
pub struct NoRlmChildren {
    /// The session whose name a self-rename appends.
    session: Arc<tokio::sync::Mutex<crate::session::manager::SessionManager>>,
}

impl NoRlmChildren {
    /// The no-children host over one session's persistence.
    #[must_use]
    pub fn new(session: Arc<tokio::sync::Mutex<crate::session::manager::SessionManager>>) -> Self {
        Self { session }
    }
}

impl RlmSubagentHost for NoRlmChildren {
    fn spawn(&self, _request: RlmSpawnRequest) -> RlmHostFuture<RlmSpawnHandle> {
        Box::pin(async {
            anyhow::bail!(
                "rlm.spawn requires a daemon-backed session: this session has no RLM child runtime"
            );
        })
    }
    fn create_session(
        &self,
        _request: RlmCreateSessionRequest,
    ) -> RlmHostFuture<RlmCreateSessionHandle> {
        Box::pin(async { Err(rlm_create_session_daemonless_error()) })
    }
    fn list_subagents(&self) -> RlmHostFuture<Vec<RlmSubagentEntry>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    fn active_subagent_count(&self) -> RlmHostFuture<usize> {
        Box::pin(async { Ok(0) })
    }
    fn delete_subagent(&self, target: String) -> RlmHostFuture<RlmDeleteSubagentResult> {
        Box::pin(async move {
            anyhow::bail!(
                "No direct RLM subagent matches \"{target}\" in the current parent session"
            );
        })
    }
    fn collect(
        &self,
        targets: Vec<String>,
        _timeout_ms: u64,
        _wait_any: bool,
    ) -> RlmHostFuture<Vec<RlmChildResult>> {
        Box::pin(async move { no_children_collect(&targets) })
    }
    fn rename(&self, name: String, session_id: Option<String>) -> RlmHostFuture<String> {
        // The alias boxes a `'static` future, so the session handle moves
        // in by value — nothing here borrows `self`.
        let session = Arc::clone(&self.session);
        Box::pin(async move {
            if session_id.is_some() {
                anyhow::bail!("rlm.rename with session_id requires a daemon-backed session");
            }
            let mut session = session.lock().await;
            session
                .append_session_info(&name)
                .map_err(anyhow::Error::from)?;
            Ok(name)
        })
    }
}

/// `collect` against an empty roster: every target is a miss.
///
/// # Errors
///
/// Returns an error naming the first requested target when any targets are
/// requested; an empty target list collects to an empty result.
pub fn no_children_collect(targets: &[String]) -> anyhow::Result<Vec<RlmChildResult>> {
    if let Some(target) = targets.first() {
        anyhow::bail!("No direct RLM child matches \"{target}\" in the current parent session");
    }
    Ok(Vec::new())
}

// Shared spawn-site extractions (the daemon's supervisor host and the
// daemonless inline host answer with the same text and the same layout).

/// The workspace's default recursion bound (TS `DEFAULT_RLM_MAX_DEPTH`).
pub const DEFAULT_RLM_MAX_DEPTH: u32 = 2;

/// The spawn refusal at the recursion bound.
#[must_use]
pub fn rlm_depth_limit_error(depth: u32, max_depth: u32) -> anyhow::Error {
    anyhow::anyhow!(
        "RLM recursion depth limit reached (RLM_DEPTH={depth}, RLM_MAX_DEPTH={max_depth})"
    )
}

/// The spawn-name refusal: one source keeps the reservation check and the
/// availability check byte-identical across hosts.
#[must_use]
pub fn spawn_name_unavailable_error(name: &str, depth: u32) -> anyhow::Error {
    anyhow::anyhow!(
        "Agent name \"{name}\" is unavailable: an agent of that name already exists at depth {depth} under this parent"
    )
}

/// The `rlm.create_session` refusal for daemonless sessions (the
/// [`NoRlmChildren`] text, shared by every host that cannot create
/// resident sessions).
#[must_use]
pub fn rlm_create_session_daemonless_error() -> anyhow::Error {
    anyhow::anyhow!("rlm.create_session requires a daemon-backed depth-0 session")
}

/// The per-child session directory under the parent's artifacts tree (an
/// ephemeral temp dir when the parent has no durable session id).
///
/// # Errors
///
/// Error when the directory cannot be created.
pub fn rlm_child_session_dir(
    agent_dir: &std::path::Path,
    parent_session_id: Option<&str>,
    child_id: &str,
) -> anyhow::Result<std::path::PathBuf> {
    let base = match parent_session_id {
        Some(session_id) => agent_dir
            .join("session-artifacts")
            .join(session_id)
            .join(child_id),
        None => std::env::temp_dir().join(format!("prime-agent-rlm-{child_id}")),
    };
    std::fs::create_dir_all(&base).map_err(|error| {
        anyhow::anyhow!("create RLM child session dir {}: {error}", base.display())
    })?;
    Ok(base)
}

/// The last persisted `rlm_max_depth_state` custom entry in a session
/// file (TS `_loadPersistedRlmMaxDepthState`): the chat override a
/// resumed session re-seeds its depth bound from. `None` when absent or
/// unreadable.
pub fn persisted_rlm_max_depth(path: Option<&str>) -> Option<u64> {
    let path = std::path::Path::new(path?);
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(
        &mut std::io::BufReader::new(std::fs::File::open(path).ok()?),
        &mut bytes,
    )
    .ok()?;
    let content = std::str::from_utf8(&bytes).ok()?;
    content
        .lines()
        .rev()
        // The exact union gate: a matching row's raw text carries either the
        // `customType` literal or a `\u`-escape (serde never letter-escapes),
        // so the union admits every line the reference could match;
        // `rlm_max_depth_row` judges the candidates by the decoded fields.
        .filter(|line| line.contains("rlm_max_depth_state") || line.contains("\\u"))
        .find_map(rlm_max_depth_row)
}

/// One candidate line's depth bound: `Some(depth)` for a matching custom
/// row with a parseable `data.maxDepth`, `None` otherwise.
fn rlm_max_depth_row(line: &str) -> Option<u64> {
    let value: serde_json::Value = serde_json::from_str(line.trim()).ok()?;
    if value.get("type").and_then(serde_json::Value::as_str) != Some("custom") {
        return None;
    }
    if value.get("customType").and_then(serde_json::Value::as_str) != Some("rlm_max_depth_state") {
        return None;
    }
    value
        .get("data")
        .and_then(|data| data.get("maxDepth"))
        .and_then(serde_json::Value::as_u64)
}

/// The depth-bound resolution and its precedence: chat override >
/// inherited > global setting > env > default. Returns the bound with its
/// source label (the daemon surfaces the label as `rlm_max_depth_source`).
#[must_use]
pub fn resolve_rlm_max_depth(
    session_file: Option<&str>,
    inherited: Option<u32>,
    cwd: &std::path::Path,
    agent_dir: &std::path::Path,
) -> (u64, &'static str) {
    persisted_rlm_max_depth(session_file)
        .map(|depth| (depth, "chat"))
        .or_else(|| inherited.map(|depth| (u64::from(depth), "inherited")))
        .or_else(|| {
            crate::settings::SettingsManager::create(cwd, agent_dir)
                .get_rlm_max_depth()
                .map(|depth| (depth, "global"))
        })
        .or_else(|| {
            std::env::var("RLM_MAX_DEPTH")
                .ok()
                .filter(|value| !value.is_empty())
                .and_then(|value| value.parse::<u64>().ok())
                .filter(|value| *value >= 1)
                .map(|depth| (depth, "env"))
        })
        .unwrap_or((u64::from(DEFAULT_RLM_MAX_DEPTH), "default"))
}

// Progress notes

/// Outcome of one `rlm.progress.note`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RlmProgressNoteResult {
    pub accepted: bool,
    /// Present only when throttled; ms until the next note is accepted.
    pub retry_after_ms: Option<u64>,
}

/// Latest-note store with the 10-second throttle; the sync roster-summary
/// composer reads it, so the lock is a std mutex.
#[derive(Debug, Default)]
pub struct RlmProgressNotes {
    state: std::sync::Mutex<RlmProgressNoteState>,
}

#[derive(Debug, Default)]
struct RlmProgressNoteState {
    last_at: Option<Instant>,
    latest: Option<(String, u64)>,
}

impl RlmProgressNotes {
    /// Accept or throttle one note. The message is already validated.
    pub fn note(&self, message: &str, now_ms: u64) -> RlmProgressNoteResult {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(last_at) = state.last_at {
            let elapsed_ms = last_at.elapsed().as_millis() as u64;
            if elapsed_ms < RLM_PROGRESS_NOTE_MIN_INTERVAL_MS {
                return RlmProgressNoteResult {
                    accepted: false,
                    retry_after_ms: Some(RLM_PROGRESS_NOTE_MIN_INTERVAL_MS - elapsed_ms),
                };
            }
        }
        state.last_at = Some(Instant::now());
        state.latest = Some((message.to_string(), now_ms));
        RlmProgressNoteResult {
            accepted: true,
            retry_after_ms: None,
        }
    }

    /// The newest accepted note with its wall-clock timestamp.
    pub fn latest_note(&self) -> Option<(String, u64)> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .latest
            .clone()
    }

    /// Drops the stored note at a run boundary; the throttle clock stays.
    pub fn clear(&self) {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .latest = None;
    }
}

/// Announces one accepted note (message, wall-clock ms) as the
/// `rlm_progress_note` session event.
pub type RlmProgressNoteEmit = Arc<dyn Fn(&str, u64) + Send + Sync>;

/// Message length in UTF-16 code units, matching the host-side bound.
pub fn utf16_length(message: &str) -> usize {
    message.chars().map(char::len_utf16).sum()
}

// Handler registration

/// The parent-side spawn anchor (TS `_startRlmChildRun`'s
/// `spawnedByRequestId` snapshot): the in-flight turn's request id a
/// mid-turn `rlm.spawn` names. The bridge is built before the session's
/// agent exists, so the engine sets this once the agent is built.
pub(crate) struct SemanticSpawnAnchor {
    pub(crate) agent: std::sync::Weak<pa_agent::agent::Agent>,
    pub(crate) recorder: Arc<super::semantic_edges::SemanticEdgeRecorder>,
}

/// Session-scoped RLM state the handlers share.
pub struct RlmHostBridge {
    registry: Arc<std::sync::RwLock<Arc<ModelRegistry>>>,
    pub notes: Arc<RlmProgressNotes>,
    /// Fires on every accepted note; `None` keeps the store the only surface.
    note_emit: Option<RlmProgressNoteEmit>,
    host: Arc<dyn RlmSubagentHost>,
    /// The spawn anchor [`register_run`] reads the in-flight turn from
    /// (`None` until the engine built the session's agent).
    pub(crate) semantic_spawn: std::sync::OnceLock<SemanticSpawnAnchor>,
}

impl RlmHostBridge {
    /// Build the bridge over one child-session host: the daemon supplies
    /// [`SupervisorChildSessions`]; session embeddings without one pass
    /// [`NoRlmChildren`] (built against the session's own persistence).
    pub fn new(
        registry: Arc<ModelRegistry>,
        host: Arc<dyn RlmSubagentHost>,
        note_emit: Option<RlmProgressNoteEmit>,
    ) -> Self {
        Self {
            registry: Arc::new(std::sync::RwLock::new(registry)),
            notes: Arc::new(RlmProgressNotes::default()),
            note_emit,
            host,
            semantic_spawn: std::sync::OnceLock::new(),
        }
    }

    /// Replace the model registry `rlm.find_models` searches (called after
    /// `/reload` or a catalog refresh so live sessions immediately see newly
    /// published models without restarting).
    pub fn replace_model_registry(&self, registry: Arc<ModelRegistry>) {
        *self
            .registry
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = registry;
    }
}

/// Register every `rlm.*` host handler onto the handler map.
pub fn register_rlm_host_handlers(handlers: &mut HostRequestHandlers, bridge: &Arc<RlmHostBridge>) {
    register_find_models(handlers, bridge);
    register_progress_note(handlers, bridge);
    register_run(handlers, bridge);
    register_create_session(handlers, bridge);
    register_list_subagents(handlers, bridge);
    register_active_subagent_count(handlers, bridge);
    register_delete_subagent(handlers, bridge);
    register_pull_bot_files(handlers, bridge);
    register_collect(handlers, bridge);
    register_rename(handlers, bridge);
    register_session_messages(handlers, bridge);
}

fn register_find_models(handlers: &mut HostRequestHandlers, bridge: &Arc<RlmHostBridge>) {
    let registry = Arc::clone(&bridge.registry);
    handlers.register(
        "rlm.find_models",
        host_handler(move |payload| {
            let registry = Arc::clone(&registry);
            Box::pin(async move {
                let data = &payload.data;
                let Some(query) = data.get("query").and_then(Value::as_str) else {
                    anyhow::bail!("rlm.find_models query must be a string");
                };
                let limit = match data.get("limit") {
                    None | Some(Value::Null) => Some(DEFAULT_RLM_MODEL_SEARCH_LIMIT as u64),
                    Some(value) => value.as_u64().filter(|limit| {
                        (1..=MAX_RLM_MODEL_SEARCH_LIMIT as u64).contains(limit)
                    }),
                };
                let Some(limit) = limit else {
                    anyhow::bail!(
                        "rlm.find_models limit must be an integer from 1 to {MAX_RLM_MODEL_SEARCH_LIMIT}"
                    );
                };
                let current_registry = Arc::clone(
                    &*registry
                        .read()
                        .unwrap_or_else(std::sync::PoisonError::into_inner),
                );
                let models: Vec<RlmModelInfo> = current_registry
                    .get_rlm_searchable_models()
                    .into_iter()
                    .map(|model| RlmModelInfo {
                        provider: model.provider.clone(),
                        id: model.id.clone(),
                        name: if model.name.is_empty() {
                            model.id.clone()
                        } else {
                            model.name.clone()
                        },
                    })
                    .collect();
                let matches = find_rlm_model_matches(query, &models, limit as usize);
                Ok(json!({ "models": matches }))
            })
        }),
    );
}

fn register_progress_note(handlers: &mut HostRequestHandlers, bridge: &Arc<RlmHostBridge>) {
    let notes = Arc::clone(&bridge.notes);
    let note_emit = bridge.note_emit.clone();
    handlers.register(
        "rlm.progress.note",
        host_handler(move |payload| {
            let notes = Arc::clone(&notes);
            let note_emit = note_emit.clone();
            Box::pin(async move {
                let Some(raw) = payload.data.get("message").and_then(Value::as_str) else {
                    anyhow::bail!("rlm.progress.note message must be a non-empty string");
                };
                let message = raw.trim();
                if message.is_empty() {
                    anyhow::bail!("rlm.progress.note message must be a non-empty string");
                }
                if utf16_length(message) > RLM_PROGRESS_NOTE_MAX_LENGTH {
                    anyhow::bail!(
                        "rlm.progress.note message must be at most {RLM_PROGRESS_NOTE_MAX_LENGTH} characters"
                    );
                }
                let now_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|duration| duration.as_millis() as u64)
                    .unwrap_or_default();
                let outcome = notes.note(message, now_ms);
                if let (true, Some(emit)) = (outcome.accepted, note_emit.as_deref()) {
                    emit(message, now_ms);
                }
                Ok(match outcome.retry_after_ms {
                    None => json!({ "accepted": true }),
                    Some(retry_after_ms) => json!({
                        "accepted": false,
                        "retry_after_ms": retry_after_ms
                    }),
                })
            })
        }),
    );
}

fn register_run(handlers: &mut HostRequestHandlers, bridge: &Arc<RlmHostBridge>) {
    let bridge = Arc::clone(bridge);
    handlers.register(
        "rlm.run",
        host_handler(move |payload| {
            let bridge = Arc::clone(&bridge);
            Box::pin(async move {
                let data = &payload.data;
                let Some(prompt) = data.get("prompt").and_then(Value::as_str) else {
                    anyhow::bail!("rlm.spawn prompt must be a string");
                };
                let mut request = spawn_request_from_payload(prompt, data)?;
                // TS `_startRlmChildRun`: the spawning request is the turn
                // whose tool call is executing now (the anchor is computed
                // before the spawn admission's first await); a spawn
                // outside an active run has no such turn, and an absent
                // edge beats a wrong one.
                request.spawned_by_request_id = match bridge.semantic_spawn.get() {
                    Some(anchor) => {
                        let agent = anchor.agent.upgrade();
                        match agent {
                            Some(agent) if agent.state().await.is_streaming => {
                                anchor.recorder.last_turn_request_id()
                            }
                            _ => None,
                        }
                    }
                    None => None,
                };
                let handle = bridge.host.spawn(request).await?;
                serde_json::to_value(&handle).map_err(anyhow::Error::new)
            })
        }),
    );
}

/// Shared kwargs validation for `rlm.run`: unsupported keys are rejected
/// with the sorted key list.
fn spawn_request_from_payload(prompt: &str, data: &Value) -> anyhow::Result<RlmSpawnRequest> {
    const OPERATION: &str = "rlm.spawn";
    let kwargs = kwargs_from_payload(data);
    reject_unsupported_kwargs(
        &kwargs,
        OPERATION,
        &[
            "name",
            "model",
            "thinking",
            "cwd",
            "factory",
            "factoryContract",
            "kind",
            "subagentEffort",
            "target",
            "github",
            "bots",
            "cpu",
            "memoryGb",
        ],
    )?;
    let kind = match optional_string_kwarg(&kwargs, "kind", OPERATION)? {
        None => RlmSpawnKind::Subagent,
        Some("decision") => RlmSpawnKind::Decision,
        Some(other) => {
            anyhow::bail!(
                "rlm.spawn kind must be \"decision\" when given, not {other:?}. Only the Decision \
                 API child has a kind."
            )
        }
    };
    let target = optional_string_kwarg(&kwargs, "target", OPERATION)?;
    let target = normalize_requested_rlm_spawn_target(target, OPERATION)?.unwrap_or_default();
    if kind == RlmSpawnKind::Decision && target == RlmSpawnTarget::Sandbox {
        anyhow::bail!(
            "The decision child runs locally; rlm.spawn kind=\"decision\" takes no sandbox target."
        );
    }
    let github = match kwargs.get("github") {
        None | Some(Value::Null) => None,
        Some(Value::Bool(github)) => Some(*github),
        Some(_) => anyhow::bail!("{OPERATION} github must be a bool"),
    };
    if github.is_some() && target != RlmSpawnTarget::Sandbox {
        anyhow::bail!("{OPERATION} github applies only to target=\"sandbox\" (a bot).");
    }
    let bots = match kwargs.get("bots") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(bots)) => *bots,
        Some(_) => anyhow::bail!("{OPERATION} bots must be a bool"),
    };
    if bots && target != RlmSpawnTarget::Sandbox {
        anyhow::bail!("{OPERATION} bots applies only to target=\"sandbox\" (a bot).");
    }
    let cpu = spawn_size_kwarg(&kwargs, "cpu", target, OPERATION)?;
    let memory_gb = spawn_size_kwarg(&kwargs, "memoryGb", target, OPERATION)?;
    let name = optional_string_kwarg(&kwargs, "name", OPERATION)?;
    let name = normalize_requested_rlm_subagent_session_name(name, OPERATION)?;
    if let Some(name) = &name {
        assert_direct_agent_message_target(name)?;
    }
    let model = optional_string_kwarg(&kwargs, "model", OPERATION)?;
    // A decision child's model comes from the `decisionModel` setting —
    // the same refusal the decision request path serves — so the pair is
    // refused here instead of silently dropping the model.
    if model.is_some() && kind == RlmSpawnKind::Decision {
        anyhow::bail!(
            "The decision child's model comes from the decisionModel setting; the spawn carries no \
             model (got {model:?})."
        );
    }
    let model = normalize_requested_rlm_subagent_model(model, OPERATION)?;
    let thinking = optional_string_kwarg(&kwargs, "thinking", OPERATION)?;
    let thinking =
        normalize_requested_rlm_subagent_thinking_level(thinking, OPERATION)?.map(String::from);
    let subagent_effort = optional_string_kwarg(&kwargs, "subagentEffort", OPERATION)?;
    let subagent_effort = normalize_requested_rlm_subagent_effort(subagent_effort, OPERATION)?
        .and_then(pa_types::ai::subagent_effort_from_str);
    let cwd = cwd_kwarg(&kwargs, OPERATION)?;
    let mut factory: Option<RlmFactoryTag> = match kwargs.get("factory") {
        None | Some(Value::Null) => None,
        Some(tag) => Some(serde_json::from_value(tag.clone()).map_err(|_| {
            anyhow::anyhow!(
                "{OPERATION} factory must be an object with string runId, specId, and stateId"
            )
        })?),
    };
    match (kwargs.get("factoryContract"), factory.as_mut()) {
        (None | Some(Value::Null), _) => {}
        (Some(contract @ Value::Object(_)), Some(tag)) => tag.contract = Some(contract.clone()),
        (Some(Value::Object(_)), None) => {
            anyhow::bail!("{OPERATION} factoryContract needs the factory run tag")
        }
        (Some(_), _) => anyhow::bail!("{OPERATION} factoryContract must be an object"),
    }
    Ok(RlmSpawnRequest {
        cpu,
        memory_gb,
        prompt: prompt.to_string(),
        name,
        model,
        thinking,
        subagent_effort,
        kind,
        cwd,
        github,
        bots,
        spawned_by_request_id: None,
        factory,
        target,
    })
}

/// One sandbox-size kwarg (`cpu` / `memoryGb`): a positive whole number
/// that applies only to a sandbox target. `None` and JSON `null` read
/// as the default size.
fn spawn_size_kwarg(
    kwargs: &Map<String, Value>,
    key: &str,
    target: RlmSpawnTarget,
    operation: &str,
) -> anyhow::Result<Option<u32>> {
    let Some(value) = kwargs.get(key) else {
        return Ok(None);
    };
    if value == &Value::Null {
        return Ok(None);
    }
    // Zero, negative, fractional, and non-number shapes all fail here:
    // the sandbox API sizes are whole units.
    let Some(size) = value
        .as_u64()
        .and_then(|size| u32::try_from(size).ok())
        .filter(|size| *size > 0)
    else {
        anyhow::bail!("{operation} {key} must be a positive whole number");
    };
    if target != RlmSpawnTarget::Sandbox {
        anyhow::bail!("{operation} {key} applies only to target=\"sandbox\" (a bot).");
    }
    Ok(Some(size))
}

fn register_create_session(handlers: &mut HostRequestHandlers, bridge: &Arc<RlmHostBridge>) {
    let host = Arc::clone(&bridge.host);
    handlers.register(
        "rlm.create_session",
        host_handler(move |payload| {
            let host = Arc::clone(&host);
            Box::pin(async move {
                const OPERATION: &str = "rlm.create_session";
                let data = &payload.data;
                let Some(prompt) = data.get("prompt").and_then(Value::as_str) else {
                    anyhow::bail!("rlm.create_session prompt must be a string");
                };
                if prompt.trim().is_empty() {
                    anyhow::bail!("rlm.create_session prompt must not be empty");
                }
                let kwargs = kwargs_from_payload(data);
                reject_unsupported_kwargs(
                    &kwargs,
                    OPERATION,
                    &["name", "model", "thinking", "cwd"],
                )?;
                let name = optional_string_kwarg(&kwargs, "name", OPERATION)?;
                let name = normalize_requested_rlm_subagent_session_name(name, OPERATION)?;
                if let Some(name) = &name {
                    assert_direct_agent_message_target(name)?;
                }
                let model = optional_string_kwarg(&kwargs, "model", OPERATION)?;
                let model = normalize_requested_rlm_subagent_model(model, OPERATION)?;
                let thinking = optional_string_kwarg(&kwargs, "thinking", OPERATION)?;
                let thinking =
                    normalize_requested_rlm_subagent_thinking_level(thinking, OPERATION)?
                        .map(String::from);
                let cwd = cwd_kwarg(&kwargs, OPERATION)?;
                let handle = host
                    .create_session(RlmCreateSessionRequest {
                        prompt: prompt.to_string(),
                        name,
                        model,
                        thinking,
                        cwd,
                    })
                    .await?;
                serde_json::to_value(&handle).map_err(anyhow::Error::new)
            })
        }),
    );
}

fn register_list_subagents(handlers: &mut HostRequestHandlers, bridge: &Arc<RlmHostBridge>) {
    let host = Arc::clone(&bridge.host);
    handlers.register(
        "rlm.list_subagents",
        host_handler(move |_payload| {
            let host = Arc::clone(&host);
            Box::pin(async move {
                let subagents = host.list_subagents().await?;
                Ok(json!({ "subagents": subagents }))
            })
        }),
    );
}

fn register_active_subagent_count(handlers: &mut HostRequestHandlers, bridge: &Arc<RlmHostBridge>) {
    let host = Arc::clone(&bridge.host);
    handlers.register(
        "rlm.active_subagent_count",
        host_handler(move |_payload| {
            let host = Arc::clone(&host);
            Box::pin(async move {
                let count = host.active_subagent_count().await?;
                Ok(json!({ "count": count }))
            })
        }),
    );
}

fn register_delete_subagent(handlers: &mut HostRequestHandlers, bridge: &Arc<RlmHostBridge>) {
    let host = Arc::clone(&bridge.host);
    handlers.register(
        "rlm.delete_subagent",
        host_handler(move |payload| {
            let host = Arc::clone(&host);
            Box::pin(async move {
                let Some(target) = payload
                    .data
                    .get("target")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|target| !target.is_empty())
                else {
                    anyhow::bail!("rlm.delete_subagent target must be a non-empty string");
                };
                let result = host.delete_subagent(target.to_string()).await?;
                serde_json::to_value(&result).map_err(anyhow::Error::new)
            })
        }),
    );
}

fn register_pull_bot_files(handlers: &mut HostRequestHandlers, bridge: &Arc<RlmHostBridge>) {
    let host = Arc::clone(&bridge.host);
    handlers.register(
        "rlm.pull_bot_files",
        host_handler(move |payload| {
            let host = Arc::clone(&host);
            Box::pin(async move {
                let field = |name: &str| {
                    payload
                        .data
                        .get(name)
                        .and_then(Value::as_str)
                        .filter(|value| !value.trim().is_empty())
                        .map(str::to_string)
                        .ok_or_else(|| {
                            anyhow::anyhow!("rlm.pull_bot_files {name} must be a non-empty string")
                        })
                };
                // Paths keep their exact text; only the bot selector is trimmed.
                let files = host
                    .pull_bot_files(
                        field("bot")?.trim().to_string(),
                        field("path")?,
                        field("dest")?,
                    )
                    .await?;
                Ok(json!({ "files": files }))
            })
        }),
    );
}

fn register_collect(handlers: &mut HostRequestHandlers, bridge: &Arc<RlmHostBridge>) {
    let host = Arc::clone(&bridge.host);
    handlers.register(
        "rlm.collect",
        host_handler(move |payload| {
            let host = Arc::clone(&host);
            Box::pin(async move {
                let data = &payload.data;
                let targets = match data.get("targets") {
                    None | Some(Value::Null) => Vec::new(),
                    Some(Value::Array(items)) => {
                        let mut targets = Vec::with_capacity(items.len());
                        for item in items {
                            let Some(target) = item.as_str().map(str::trim) else {
                                anyhow::bail!("rlm.collect targets must be non-empty strings");
                            };
                            if target.is_empty() {
                                anyhow::bail!("rlm.collect targets must be non-empty strings");
                            }
                            targets.push(target.to_string());
                        }
                        targets
                    }
                    Some(_) => {
                        anyhow::bail!("rlm.collect targets must be an array of child ids or names")
                    }
                };
                let timeout_ms = match data.get("timeout_ms") {
                    None | Some(Value::Null) => Some(0),
                    Some(value) => value
                        .as_u64()
                        .filter(|timeout| *timeout <= RLM_COLLECT_MAX_TIMEOUT_MS),
                };
                let Some(timeout_ms) = timeout_ms else {
                    anyhow::bail!(
                        "rlm.collect timeout_ms must be a non-negative integer up to {RLM_COLLECT_MAX_TIMEOUT_MS}"
                    );
                };
                let wait_any = match data.get("wait_any") {
                    None | Some(Value::Null) => false,
                    Some(Value::Bool(wait_any)) => *wait_any,
                    Some(_) => anyhow::bail!("rlm.collect wait_any must be a bool"),
                };
                let results = host.collect(targets, timeout_ms, wait_any).await?;
                Ok(json!({ "results": results }))
            })
        }),
    );
}

fn register_rename(handlers: &mut HostRequestHandlers, bridge: &Arc<RlmHostBridge>) {
    let host = Arc::clone(&bridge.host);
    handlers.register(
        "rlm.rename",
        host_handler(move |payload| {
            let host = Arc::clone(&host);
            Box::pin(async move {
                const OPERATION: &str = "rlm.rename";
                let data = &payload.data;
                // The name follows the spawn rules exactly (TS
                // `createRlmRenameHostHandler` reuses the spawn
                // normalizer); absent or non-string names read as the
                // TS "must be a string" error.
                let Some(name) = normalize_requested_rlm_subagent_session_name(
                    data.get("name").and_then(Value::as_str),
                    OPERATION,
                )?
                else {
                    anyhow::bail!("rlm.rename name must be a string");
                };
                assert_direct_agent_message_target(&name)?;
                let session_id = match data.get("session_id") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(raw)) => {
                        let trimmed = raw.trim();
                        if trimmed.is_empty() {
                            anyhow::bail!("rlm.rename session_id must be a non-empty string");
                        }
                        Some(trimmed.to_string())
                    }
                    Some(_) => anyhow::bail!("rlm.rename session_id must be a non-empty string"),
                };
                let name = host.rename(name, session_id).await?;
                Ok(json!({ "name": name }))
            })
        }),
    );
}

fn register_session_messages(handlers: &mut HostRequestHandlers, bridge: &Arc<RlmHostBridge>) {
    #[derive(serde::Deserialize)]
    struct Request {
        start: i64,
        limit: u64,
        roles: Vec<String>,
    }
    let host = Arc::clone(&bridge.host);
    handlers.register(
        "rlm.session.messages",
        host_handler(move |payload| {
            let host = Arc::clone(&host);
            Box::pin(async move {
                let request: Request = serde_json::from_value(payload.data.clone())
                    .map_err(|error| anyhow::anyhow!("rlm.session.messages is invalid: {error}"))?;
                host.session_messages(request.start, request.limit, request.roles)
                    .await
            })
        }),
    );
}

/// Present-but-non-string kwargs fail like the TS normalizers do.
fn optional_string_kwarg<'a>(
    kwargs: &'a Map<String, Value>,
    key: &str,
    operation: &str,
) -> anyhow::Result<Option<&'a str>> {
    match kwargs.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value)),
        Some(_) => anyhow::bail!("{operation} {key} must be a string"),
    }
}

fn cwd_kwarg(kwargs: &Map<String, Value>, operation: &str) -> anyhow::Result<Option<String>> {
    match kwargs.get("cwd") {
        None => Ok(None),
        Some(Value::String(cwd)) if !cwd.trim().is_empty() => Ok(Some(cwd.trim().to_string())),
        Some(_) => anyhow::bail!("{operation} cwd must be a non-empty string"),
    }
}

fn reject_unsupported_kwargs(
    kwargs: &Map<String, Value>,
    operation: &str,
    supported: &[&str],
) -> anyhow::Result<()> {
    let mut unsupported: Vec<&str> = kwargs
        .keys()
        .map(String::as_str)
        .filter(|key| !supported.contains(key))
        .collect();
    if unsupported.is_empty() {
        return Ok(());
    }
    unsupported.sort_unstable();
    anyhow::bail!("Unsupported {operation} kwargs: {}", unsupported.join(", "));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kernel::shared::HostRequestPayload;
    use crate::session::manager::SessionManager;
    use std::sync::Arc;
    use tokio::sync::Mutex;

    /// A host recording every call, answering with fixed handles.
    /// One recorded collect call: its targets, timeout, and `wait_any` flag.
    type CollectCall = (Vec<String>, u64, bool);
    /// One recorded rename: the normalized name and the optional child id.
    type RecordedRename = (String, Option<String>);

    struct RecordingHost {
        spawn_requests: Arc<Mutex<Vec<RlmSpawnRequest>>>,
        create_requests: Arc<Mutex<Vec<RlmCreateSessionRequest>>>,
        targets: Arc<Mutex<Vec<String>>>,
        collects: Arc<Mutex<Vec<CollectCall>>>,
        renames: Arc<Mutex<Vec<RecordedRename>>>,
    }

    impl RecordingHost {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                spawn_requests: Arc::new(Mutex::new(Vec::new())),
                create_requests: Arc::new(Mutex::new(Vec::new())),
                targets: Arc::new(Mutex::new(Vec::new())),
                collects: Arc::new(Mutex::new(Vec::new())),
                renames: Arc::new(Mutex::new(Vec::new())),
            })
        }
    }

    impl RlmSubagentHost for RecordingHost {
        fn spawn(&self, request: RlmSpawnRequest) -> RlmHostFuture<RlmSpawnHandle> {
            let requests = Arc::clone(&self.spawn_requests);
            Box::pin(async move {
                requests.lock().await.push(request);
                Ok(RlmSpawnHandle {
                    rlm_child_id: "sub-1".into(),
                    name: "worker".into(),
                    session_dir: "/tmp/sub-1".into(),
                    model: "p/m".into(),
                    notice: None,
                })
            })
        }
        fn create_session(
            &self,
            request: RlmCreateSessionRequest,
        ) -> RlmHostFuture<RlmCreateSessionHandle> {
            let requests = Arc::clone(&self.create_requests);
            Box::pin(async move {
                requests.lock().await.push(request);
                Ok(RlmCreateSessionHandle {
                    active_session_id: "live-2".into(),
                    session_id: "s-2".into(),
                    name: "root-2".into(),
                    session_file: "/tmp/s-2.jsonl".into(),
                    model: "p/m".into(),
                })
            })
        }
        fn list_subagents(&self) -> RlmHostFuture<Vec<RlmSubagentEntry>> {
            Box::pin(async {
                Ok(vec![RlmSubagentEntry {
                    rlm_child_id: "sub-1".into(),
                    active_session_id: Some("live-2".into()),
                    session_id: Some("s-2".into()),
                    session_name: "worker".into(),
                    session_dir: "/tmp/sub-1".into(),
                    status: "running",
                    activity: Some(RlmSubagentActivity {
                        kind: "executing",
                        tool_name: Some("bash".into()),
                    }),
                    tool_use_count: Some(3),
                    duration_ms: Some(1_500),
                    answer_preview: None,
                    replied_since_task: Some(false),
                    progress_note: Some("halfway".into()),
                    label: Some("child agent".into()),
                    last_activity_at: Some(1_000),
                    activity_stale_ms: None,
                }])
            })
        }
        fn delete_subagent(&self, target: String) -> RlmHostFuture<RlmDeleteSubagentResult> {
            let targets = Arc::clone(&self.targets);
            Box::pin(async move {
                targets.lock().await.push(target);
                Ok(RlmDeleteSubagentResult {
                    subagent: RlmSubagentEntry {
                        rlm_child_id: "sub-1".into(),
                        active_session_id: None,
                        session_id: None,
                        session_name: "worker".into(),
                        session_dir: "/tmp/sub-1".into(),
                        status: "completed",
                        activity: None,
                        tool_use_count: None,
                        duration_ms: None,
                        answer_preview: None,
                        replied_since_task: None,
                        progress_note: None,
                        label: None,
                        last_activity_at: None,
                        activity_stale_ms: None,
                    },
                    outcome: Some("deleted"),
                })
            })
        }
        fn collect(
            &self,
            targets: Vec<String>,
            timeout_ms: u64,
            wait_any: bool,
        ) -> RlmHostFuture<Vec<RlmChildResult>> {
            let collects = Arc::clone(&self.collects);
            Box::pin(async move {
                collects.lock().await.push((targets, timeout_ms, wait_any));
                Ok(vec![RlmChildResult {
                    rlm_child_id: "sub-1".into(),
                    session_name: Some("worker".into()),
                    session_dir: Some("/tmp/sub-1".into()),
                    status: "done",
                    settled: true,
                    factory_task_busy: None,
                    answer_preview: Some("all done".into()),
                    answer_text: Some("all done".into()),
                    error: None,
                    duration_ms: Some(2_000),
                    tool_uses: Some(3),
                    input_tokens: Some(1_200),
                    output_tokens: Some(340),
                    cost_usd: Some(0.42),
                    board_posts: Some(2),
                    replied_since_task: Some(true),
                }])
            })
        }
        fn rename(&self, name: String, session_id: Option<String>) -> RlmHostFuture<String> {
            let renames = Arc::clone(&self.renames);
            Box::pin(async move {
                renames.lock().await.push((name.clone(), session_id));
                Ok(name)
            })
        }
    }

    fn persisted_session(dir: &std::path::Path) -> SessionManager {
        let session_dir = dir.join("session");
        std::fs::create_dir_all(&session_dir).unwrap();
        let mut session = SessionManager::in_memory(dir);
        session.materialize_session_file(Some(session_dir));
        session
    }

    /// Write a models.json with one auth-configured custom provider.
    fn registry_with_custom_model(dir: &std::path::Path) -> Arc<ModelRegistry> {
        // Hermetic environment credential source: this sandbox exports
        // PRIME_API_KEY globally, which would unlock the built-in providers
        // and evict the custom catalog from the default empty-query limit.
        struct NoEnvCredentials;
        impl crate::auth::manager::EnvCredentialSource for NoEnvCredentials {
            fn key_names(&self, _provider: &str) -> Option<Vec<String>> {
                None
            }
            fn api_key(&self, _provider: &str) -> Option<String> {
                None
            }
            fn prime_team_id(&self) -> Option<String> {
                None
            }
            fn ambient_identity_material(&self, _provider: &str) -> String {
                String::new()
            }
        }
        std::fs::write(
            dir.join("models.json"),
            r#"{
                "providers": {
                    "test-provider": {
                        "baseUrl": "http://localhost:9",
                        "apiKey": "test-key",
                        "api": "openai-completions",
                        "models": [
                            { "id": "glm-5.3", "name": "GLM 5.3", "contextWindow": 1000, "maxTokens": 100 },
                            { "id": "glm-5.3-turbo", "name": "GLM Turbo", "contextWindow": 1000, "maxTokens": 100 }
                        ]
                    }
                }
            }"#,
        )
        .unwrap();
        let auth = crate::auth::AuthStorage::in_memory_with_env(
            &crate::auth::types::AuthStorageData::default(),
            std::sync::Arc::new(crate::auth::NoOAuth),
            std::sync::Arc::new(NoEnvCredentials),
        );
        Arc::new(ModelRegistry::create(auth, dir.join("models.json")))
    }

    fn wired(
        dir: &std::path::Path,
        host: Option<Arc<dyn RlmSubagentHost>>,
    ) -> crate::session_engine::runtime_wiring::SessionKernelWiring {
        let session = persisted_session(dir);
        let registry = registry_with_custom_model(dir);
        crate::session_engine::runtime_wiring::wire_session_runtime(
            session,
            dir,
            crate::session_engine::runtime_wiring::RlmWiring {
                model_registry: Some(Arc::clone(&registry)),
                subagent_host: host,
                usage_store: None,
                progress_note_emit: None,
                inbox: None,
                board_log_path: None,
                board_post_hook: None,
            },
            None,
            None,
        )
    }

    fn payload(data: Value) -> HostRequestPayload {
        HostRequestPayload { data }
    }

    async fn call(
        wiring: &crate::session_engine::runtime_wiring::SessionKernelWiring,
        request_type: &str,
        data: Value,
    ) -> anyhow::Result<Value> {
        let handler = wiring
            .handlers
            .get(request_type)
            .unwrap_or_else(|| panic!("{request_type} handler registered"))
            .clone();
        handler(payload(data)).await
    }

    #[tokio::test]
    async fn find_models_round_trip_through_the_registry() {
        let dir = tempfile::TempDir::new().unwrap();
        let wiring = wired(dir.path(), None);
        // The bundled catalog also answers, so query by the custom selector.
        let response = call(
            &wiring,
            "rlm.find_models",
            json!({ "type": "rlm.find_models", "query": "test-provider/glm-5.3" }),
        )
        .await
        .unwrap();
        let models = response["models"].as_array().unwrap();
        assert_eq!(models.len(), 2);
        assert_eq!(
            models[0],
            json!({
                "provider": "test-provider",
                "id": "glm-5.3",
                "name": "GLM 5.3",
                "selector": "test-provider/glm-5.3",
            })
        );
        assert_eq!(models[1]["selector"], "test-provider/glm-5.3-turbo");
        let response = call(
            &wiring,
            "rlm.find_models",
            json!({ "type": "rlm.find_models", "query": "glm-5.3", "limit": 2 }),
        )
        .await
        .unwrap();
        let models = response["models"].as_array().unwrap();
        assert_eq!(
            models[0]["selector"], "test-provider/glm-5.3",
            "exact selector match ranks first: {models:?}"
        );
        // Default limit 8, empty query lists every searchable model.
        let response = call(
            &wiring,
            "rlm.find_models",
            json!({ "type": "rlm.find_models", "query": "" }),
        )
        .await
        .unwrap();
        let listed = response["models"].as_array().unwrap();
        assert!(listed.len() >= 2);
        let selectors: Vec<&str> = listed
            .iter()
            .map(|model| model["selector"].as_str().unwrap())
            .collect();
        assert!(selectors.contains(&"test-provider/glm-5.3"));
        assert!(selectors.contains(&"test-provider/glm-5.3-turbo"));
        // Validation: query type, limit range.
        let error = call(&wiring, "rlm.find_models", json!({ "limit": 3 }))
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "rlm.find_models query must be a string");
        let error = call(
            &wiring,
            "rlm.find_models",
            json!({ "query": "glm", "limit": 0 }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "rlm.find_models limit must be an integer from 1 to 20"
        );
        let error = call(
            &wiring,
            "rlm.find_models",
            json!({ "query": "glm", "limit": "eight" }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "rlm.find_models limit must be an integer from 1 to 20"
        );
    }

    #[tokio::test]
    async fn find_models_sees_replaced_model_registry_without_restart() {
        let dir = tempfile::TempDir::new().unwrap();
        let wiring = wired(dir.path(), None);

        let before = call(
            &wiring,
            "rlm.find_models",
            json!({ "type": "rlm.find_models", "query": "test-provider/glm-5.4" }),
        )
        .await
        .unwrap();
        assert!(
            before["models"]
                .as_array()
                .unwrap()
                .iter()
                .all(|m| m["selector"] != "test-provider/glm-5.4"),
            "glm-5.4 is absent before registry swap"
        );

        std::fs::write(
            dir.path().join("models.json"),
            serde_json::to_string(&json!({
                "providers": {
                    "test-provider": {
                        "baseUrl": "https://example.invalid/v1",
                        "apiKey": "TEST_KEY",
                        "api": "openai-completions",
                        "models": [
                            { "id": "glm-5.4", "name": "GLM 5.4" },
                        ],
                    },
                },
            }))
            .unwrap(),
        )
        .unwrap();
        let mut auth = crate::auth::AuthStorage::in_memory_without_env(
            &crate::auth::AuthStorageData::default(),
            Arc::new(crate::auth::NoOAuth),
        );
        auth.set_runtime_api_key("test-provider", "sk-test".to_string());
        let updated = Arc::new(ModelRegistry::create(auth, dir.path().join("models.json")));
        wiring.rlm.replace_model_registry(updated);

        let after = call(
            &wiring,
            "rlm.find_models",
            json!({ "type": "rlm.find_models", "query": "test-provider/glm-5.4" }),
        )
        .await
        .unwrap();
        let models = after["models"].as_array().unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0]["selector"], "test-provider/glm-5.4");
    }

    #[tokio::test]
    async fn progress_note_throttles_and_stores() {
        let dir = tempfile::TempDir::new().unwrap();
        let wiring = wired(dir.path(), None);
        let accepted = call(
            &wiring,
            "rlm.progress.note",
            json!({ "type": "rlm.progress.note", "message": "  making progress  " }),
        )
        .await
        .unwrap();
        assert_eq!(accepted, json!({ "accepted": true }));
        let (latest, _) = wiring.rlm.notes.latest_note().unwrap();
        assert_eq!(latest, "making progress");
        wiring.rlm.notes.clear();
        assert!(wiring.rlm.notes.latest_note().is_none());
        let still_throttled = call(
            &wiring,
            "rlm.progress.note",
            json!({ "type": "rlm.progress.note", "message": "too soon" }),
        )
        .await
        .unwrap();
        assert_eq!(still_throttled["accepted"], false);
        let throttled = call(
            &wiring,
            "rlm.progress.note",
            json!({ "type": "rlm.progress.note", "message": "again" }),
        )
        .await
        .unwrap();
        assert_eq!(throttled["accepted"], false);
        let retry = throttled["retry_after_ms"].as_u64().unwrap();
        assert!(retry > 0 && retry <= RLM_PROGRESS_NOTE_MIN_INTERVAL_MS);
        // Validation: empty and oversized messages.
        let error = call(&wiring, "rlm.progress.note", json!({ "message": "  " }))
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "rlm.progress.note message must be a non-empty string"
        );
        let astral = "\u{1F600}".repeat(513);
        let error = call(&wiring, "rlm.progress.note", json!({ "message": astral }))
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "rlm.progress.note message must be at most 512 characters"
        );
    }

    /// The accepted note announces with its message and wall-clock
    /// timestamp; a throttled note announces nothing.
    #[tokio::test]
    async fn accepted_note_announces_throttled_note_stays_silent() {
        let dir = tempfile::TempDir::new().unwrap();
        let session = persisted_session(dir.path());
        let announced: Arc<std::sync::Mutex<Vec<(String, u64)>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Arc::clone(&announced);
        let wiring = crate::session_engine::runtime_wiring::wire_session_runtime(
            session,
            dir.path(),
            crate::session_engine::runtime_wiring::RlmWiring {
                model_registry: None,
                subagent_host: None,
                usage_store: None,
                progress_note_emit: Some(Arc::new(move |message, timestamp| {
                    sink.lock().unwrap().push((message.to_string(), timestamp));
                })),
                inbox: None,
                board_log_path: None,
                board_post_hook: None,
            },
            None,
            None,
        );
        call(
            &wiring,
            "rlm.progress.note",
            json!({ "type": "rlm.progress.note", "message": "halfway" }),
        )
        .await
        .unwrap();
        let seen = announced.lock().unwrap().clone();
        assert_eq!(seen.len(), 1, "the accepted note announced: {seen:?}");
        assert_eq!(seen[0].0, "halfway");
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        assert!(
            seen[0].1.abs_diff(now_ms) < 5_000,
            "the announcement carries the note's wall-clock timestamp"
        );
        call(
            &wiring,
            "rlm.progress.note",
            json!({ "type": "rlm.progress.note", "message": "again" }),
        )
        .await
        .unwrap();
        assert_eq!(announced.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn spawn_round_trip_through_the_registry() {
        let dir = tempfile::TempDir::new().unwrap();
        let host = RecordingHost::new();
        let spawn_requests = Arc::clone(&host.spawn_requests);
        let wiring = wired(dir.path(), Some(host));
        let response = call(
            &wiring,
            "rlm.run",
            json!({
                "type": "rlm.run",
                "prompt": "ship the lane",
                "kwargs": {
                    "name": "worker", "model": "p/m", "thinking": "High", "cwd": "lanes/a",
                    "subagentEffort": "Low",
                    "factory": { "runId": "r1", "specId": "sw", "stateId": "build" },
                    "factoryContract": { "outputs": [{ "name": "verdict", "type": "text" }], "records": {}, "inputs": {} },
                }
            }),
        )
        .await
        .unwrap();
        assert_eq!(
            response,
            json!({
                "rlm_child_id": "sub-1",
                "name": "worker",
                "session_dir": "/tmp/sub-1",
                "model": "p/m",
            })
        );
        let requests = spawn_requests.lock().await;
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].prompt, "ship the lane");
        assert_eq!(requests[0].name.as_deref(), Some("worker"));
        assert_eq!(requests[0].model.as_deref(), Some("p/m"));
        assert_eq!(requests[0].thinking.as_deref(), Some("high"));
        assert_eq!(
            requests[0].subagent_effort,
            Some(pa_types::ai::SubagentEffort::Low)
        );
        assert_eq!(requests[0].kind, RlmSpawnKind::Subagent);
        assert_eq!(requests[0].cwd.as_deref(), Some("lanes/a"));
        assert_eq!(
            requests[0].factory,
            Some(RlmFactoryTag {
                run_id: "r1".to_string(),
                spec_id: "sw".to_string(),
                state_id: "build".to_string(),
                contract: Some(
                    json!({ "outputs": [{ "name": "verdict", "type": "text" }], "records": {}, "inputs": {} })
                ),
            })
        );
        drop(requests);

        // An unknown effort is refused loudly, not silently dropped.
        let error = call(
            &wiring,
            "rlm.run",
            json!({ "prompt": "p", "kwargs": { "subagentEffort": "turbo" } }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "rlm.spawn subagentEffort must be one of: off, low, medium, high"
        );
        let response = call(
            &wiring,
            "rlm.run",
            json!({ "prompt": "p", "kwargs": { "name": "w", "kind": "decision" } }),
        )
        .await
        .unwrap();
        assert_eq!(response["name"], "worker");
        let requests = spawn_requests.lock().await;
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[1].kind, RlmSpawnKind::Decision);
        drop(requests);
        let error = call(
            &wiring,
            "rlm.run",
            json!({ "prompt": "p", "kwargs": { "name": "w", "kind": "oracle" } }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "rlm.spawn kind must be \"decision\" when given, not \"oracle\". Only the Decision API \
             child has a kind."
        );
        // A decision child's model comes from the `decisionModel` setting:
        // the pair is refused instead of silently dropping the model.
        let error = call(
            &wiring,
            "rlm.run",
            json!({ "prompt": "p", "kwargs": { "name": "w", "kind": "decision", "model": "p/m" } }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "The decision child's model comes from the decisionModel setting; the spawn carries no \
             model (got Some(\"p/m\"))."
        );

        // Validation: prompt type, unsupported kwargs, name rules.
        let error = call(&wiring, "rlm.run", json!({ "kwargs": {} }))
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "rlm.spawn prompt must be a string");
        let error = call(
            &wiring,
            "rlm.run",
            json!({ "prompt": "p", "kwargs": { "name": "w", "depth": 1, "budget": 2 } }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Unsupported rlm.spawn kwargs: budget, depth"
        );
        let error = call(
            &wiring,
            "rlm.run",
            json!({ "prompt": "p", "kwargs": { "name": "  " } }),
        )
        .await
        .unwrap_err();
        assert_eq!(error.to_string(), "rlm.spawn name must not be empty");
        let error = call(
            &wiring,
            "rlm.run",
            json!({ "prompt": "p", "kwargs": { "name": "all" } }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Broadcast agent messaging is not supported"
        );
        let error = call(
            &wiring,
            "rlm.run",
            json!({ "prompt": "p", "kwargs": { "thinking": "sideways" } }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "rlm.spawn thinking must be one of: off, minimal, low, medium, high, xhigh, max"
        );
        let error = call(
            &wiring,
            "rlm.run",
            json!({ "prompt": "p", "kwargs": { "name": 5 } }),
        )
        .await
        .unwrap_err();
        assert_eq!(error.to_string(), "rlm.spawn name must be a string");
    }

    #[tokio::test]
    async fn spawn_target_placement_contract() {
        let dir = tempfile::TempDir::new().unwrap();
        let host = RecordingHost::new();
        let spawn_requests = Arc::clone(&host.spawn_requests);
        let wiring = wired(dir.path(), Some(host));

        let admitted = call(
            &wiring,
            "rlm.run",
            json!({ "type": "rlm.run", "prompt": "p", "kwargs": { "name": "w1" } }),
        )
        .await
        .unwrap();
        assert_eq!(admitted["rlm_child_id"], "sub-1");
        assert_eq!(spawn_requests.lock().await[0].target, RlmSpawnTarget::Local);

        call(
            &wiring,
            "rlm.run",
            json!({ "type": "rlm.run", "prompt": "p", "kwargs": { "name": "w2", "target": "sandbox" } }),
        )
        .await
        .unwrap();
        assert_eq!(
            spawn_requests.lock().await[1].target,
            RlmSpawnTarget::Sandbox
        );

        let error = call(
            &wiring,
            "rlm.run",
            json!({ "type": "rlm.run", "prompt": "p", "kwargs": { "name": "w3", "target": "edge" } }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "rlm.spawn target must be one of: local, sandbox"
        );
        assert_eq!(spawn_requests.lock().await.len(), 2);
    }

    #[tokio::test]
    async fn spawn_bots_kwarg_parse() {
        let dir = tempfile::TempDir::new().unwrap();
        let host = RecordingHost::new();
        let spawn_requests = Arc::clone(&host.spawn_requests);
        let wiring = wired(dir.path(), Some(host));

        // The bots flag parses onto a sandbox target.
        let admitted = call(
            &wiring,
            "rlm.run",
            json!({ "type": "rlm.run", "prompt": "p",
                    "kwargs": { "name": "w1", "target": "sandbox", "bots": true } }),
        )
        .await
        .unwrap();
        assert_eq!(admitted["rlm_child_id"], "sub-1");
        assert!(spawn_requests.lock().await[0].bots);

        // Omitted stays false.
        call(
            &wiring,
            "rlm.run",
            json!({ "type": "rlm.run", "prompt": "p",
                    "kwargs": { "name": "w2", "target": "sandbox" } }),
        )
        .await
        .unwrap();
        assert!(!spawn_requests.lock().await[1].bots);

        // The flag applies only to a sandbox target, and must be a bool.
        let error = call(
            &wiring,
            "rlm.run",
            json!({ "type": "rlm.run", "prompt": "p", "kwargs": { "name": "w3", "bots": true } }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "rlm.spawn bots applies only to target=\"sandbox\" (a bot)."
        );
        let error = call(
            &wiring,
            "rlm.run",
            json!({ "type": "rlm.run", "prompt": "p",
                    "kwargs": { "name": "w4", "target": "sandbox", "bots": "yes" } }),
        )
        .await
        .unwrap_err();
        assert_eq!(error.to_string(), "rlm.spawn bots must be a bool");
    }

    #[tokio::test]
    async fn spawn_size_kwargs_parse() {
        let dir = tempfile::TempDir::new().unwrap();
        let host = RecordingHost::new();
        let spawn_requests = Arc::clone(&host.spawn_requests);
        let wiring = wired(dir.path(), Some(host));

        // The sizes parse onto a sandbox target.
        let admitted = call(
            &wiring,
            "rlm.run",
            json!({ "type": "rlm.run", "prompt": "p",
                    "kwargs": { "name": "w1", "target": "sandbox", "cpu": 8, "memoryGb": 16 } }),
        )
        .await
        .unwrap();
        assert_eq!(admitted["rlm_child_id"], "sub-1");
        assert_eq!(spawn_requests.lock().await[0].cpu, Some(8));
        assert_eq!(spawn_requests.lock().await[0].memory_gb, Some(16));

        // Omitted sizes stay None.
        call(
            &wiring,
            "rlm.run",
            json!({ "type": "rlm.run", "prompt": "p",
                    "kwargs": { "name": "w2", "target": "sandbox" } }),
        )
        .await
        .unwrap();
        assert_eq!(spawn_requests.lock().await[1].cpu, None);
        assert_eq!(spawn_requests.lock().await[1].memory_gb, None);

        // The sizes apply only to a sandbox target.
        let error = call(
            &wiring,
            "rlm.run",
            json!({ "type": "rlm.run", "prompt": "p", "kwargs": { "name": "w3", "cpu": 8 } }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "rlm.spawn cpu applies only to target=\"sandbox\" (a bot)."
        );
        let error = call(
            &wiring,
            "rlm.run",
            json!({ "type": "rlm.run", "prompt": "p", "kwargs": { "name": "w4", "memoryGb": 16 } }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "rlm.spawn memoryGb applies only to target=\"sandbox\" (a bot)."
        );

        // Zero, negative, fractional, and non-numbers are refused.
        for bad in [json!(0), json!(-1), json!(2.5), json!("eight"), json!(true)] {
            let error = call(
                &wiring,
                "rlm.run",
                json!({ "type": "rlm.run", "prompt": "p",
                        "kwargs": { "name": "w5", "target": "sandbox", "cpu": bad } }),
            )
            .await
            .unwrap_err();
            assert_eq!(
                error.to_string(),
                "rlm.spawn cpu must be a positive whole number"
            );
        }
    }

    #[tokio::test]
    async fn create_session_round_trip_through_the_registry() {
        let dir = tempfile::TempDir::new().unwrap();
        let host = RecordingHost::new();
        let create_requests = Arc::clone(&host.create_requests);
        let wiring = wired(dir.path(), Some(host));
        let response = call(
            &wiring,
            "rlm.create_session",
            json!({
                "type": "rlm.create_session",
                "prompt": "start a root session",
                "kwargs": { "name": "root-2", "cwd": "/tmp" }
            }),
        )
        .await
        .unwrap();
        assert_eq!(
            response,
            json!({
                "active_session_id": "live-2",
                "session_id": "s-2",
                "name": "root-2",
                "session_file": "/tmp/s-2.jsonl",
                "model": "p/m",
            })
        );
        let requests = create_requests.lock().await;
        assert_eq!(requests[0].cwd.as_deref(), Some("/tmp"));
        drop(requests);

        // Validation: empty prompt, unsupported kwargs, empty cwd.
        let error = call(
            &wiring,
            "rlm.create_session",
            json!({ "prompt": "   ", "kwargs": {} }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "rlm.create_session prompt must not be empty"
        );
        let error = call(
            &wiring,
            "rlm.create_session",
            json!({ "prompt": "p", "kwargs": { "env": {} } }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Unsupported rlm.create_session kwargs: env"
        );
        let error = call(
            &wiring,
            "rlm.create_session",
            json!({ "prompt": "p", "kwargs": { "cwd": "  " } }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "rlm.create_session cwd must be a non-empty string"
        );
        // Without a host the TS error is exact.
        let dir2 = tempfile::TempDir::new().unwrap();
        let no_host = wired(dir2.path(), None);
        let error = call(
            &no_host,
            "rlm.create_session",
            json!({ "prompt": "p", "kwargs": {} }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "rlm.create_session requires a daemon-backed depth-0 session"
        );
    }

    #[tokio::test]
    async fn roster_collect_and_delete_round_trip() {
        let dir = tempfile::TempDir::new().unwrap();
        let host = RecordingHost::new();
        let targets = Arc::clone(&host.targets);
        let collects = Arc::clone(&host.collects);
        let wiring = wired(dir.path(), Some(host));
        let active_count = call(&wiring, "rlm.active_subagent_count", json!({}))
            .await
            .unwrap();
        assert_eq!(active_count, json!({ "count": 1 }));
        let listed = call(&wiring, "rlm.list_subagents", json!({}))
            .await
            .unwrap();
        assert_eq!(
            listed["subagents"][0],
            json!({
                "rlm_child_id": "sub-1",
                "active_session_id": "live-2",
                "session_id": "s-2",
                "session_name": "worker",
                "session_dir": "/tmp/sub-1",
                "status": "running",
                "activity": { "kind": "executing", "tool_name": "bash" },
                "tool_use_count": 3,
                "duration_ms": 1500,
                "replied_since_task": false,
                "progress_note": "halfway",
                "label": "child agent",
                "last_activity_at": 1000,
            })
        );
        let deleted = call(
            &wiring,
            "rlm.delete_subagent",
            json!({ "target": "  sub-1  " }),
        )
        .await
        .unwrap();
        assert_eq!(deleted["subagent"]["status"], "completed");
        assert_eq!(deleted["outcome"], "deleted");
        assert_eq!(*targets.lock().await, vec!["sub-1".to_string()]);

        let collected = call(
            &wiring,
            "rlm.collect",
            json!({ "targets": ["sub-1"], "timeout_ms": 250 }),
        )
        .await
        .unwrap();
        assert_eq!(collected["results"][0]["status"], "done");
        assert_eq!(collected["results"][0]["settled"], true);
        assert_eq!(collected["results"][0]["answer_preview"], "all done");
        // The per-child telemetry rides the envelope, and `None` fields
        // stay absent on the wire.
        assert_eq!(collected["results"][0]["tool_uses"], 3);
        assert_eq!(collected["results"][0]["input_tokens"], 1_200);
        assert_eq!(collected["results"][0]["output_tokens"], 340);
        assert_eq!(collected["results"][0]["cost_usd"], 0.42);
        assert_eq!(collected["results"][0]["board_posts"], 2);
        assert_eq!(collected["results"][0].get("factory_task_busy"), None);
        assert_eq!(
            *collects.lock().await,
            vec![(vec!["sub-1".to_string()], 250u64, false)]
        );
        // Defaults: absent targets mean every child, absent timeout is 0,
        // absent wait_any is false.
        call(&wiring, "rlm.collect", json!({})).await.unwrap();
        assert_eq!(
            collects
                .lock()
                .await
                .last()
                .map(|(targets, timeout, wait_any)| (targets.clone(), *timeout, *wait_any)),
            Some((vec![], 0, false))
        );
        // wait_any parses and reaches the host; a non-bool is refused.
        call(
            &wiring,
            "rlm.collect",
            json!({ "targets": ["sub-1"], "wait_any": true }),
        )
        .await
        .unwrap();
        assert_eq!(
            collects
                .lock()
                .await
                .last()
                .map(|(_, _, wait_any)| *wait_any),
            Some(true)
        );
        let error = call(&wiring, "rlm.collect", json!({ "wait_any": "yes" }))
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "rlm.collect wait_any must be a bool");
        // Validation: target shapes and timeout bound.
        let error = call(&wiring, "rlm.collect", json!({ "targets": "sub-1" }))
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "rlm.collect targets must be an array of child ids or names"
        );
        let error = call(&wiring, "rlm.collect", json!({ "targets": ["sub-1", " "] }))
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "rlm.collect targets must be non-empty strings"
        );
        let error = call(&wiring, "rlm.collect", json!({ "timeout_ms": -1 }))
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "rlm.collect timeout_ms must be a non-negative integer up to 2147483647"
        );
        let error = call(&wiring, "rlm.delete_subagent", json!({ "target": "" }))
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "rlm.delete_subagent target must be a non-empty string"
        );
    }

    #[tokio::test]
    async fn rename_round_trip_and_validation() {
        let dir = tempfile::TempDir::new().unwrap();
        let host = RecordingHost::new();
        let renames = Arc::clone(&host.renames);
        let wiring = wired(dir.path(), Some(host));

        // A child rename forwards the normalized name and the trimmed
        // session id (the Python side already resolved handles to child
        // ids).
        let reply = call(
            &wiring,
            "rlm.rename",
            json!({ "name": "  bench-runner ", "session_id": "  sub-1  " }),
        )
        .await
        .unwrap();
        assert_eq!(reply, json!({ "name": "bench-runner" }));
        assert_eq!(
            *renames.lock().await,
            vec![("bench-runner".to_string(), Some("sub-1".to_string()))]
        );

        // A self rename carries no session id.
        call(&wiring, "rlm.rename", json!({ "name": "solo" }))
            .await
            .unwrap();
        assert_eq!(
            renames.lock().await.last(),
            Some(&("solo".to_string(), None))
        );

        // Validation: the shared spawn normalizer (the length rule) plus
        // the rename-local broadcast guard, then the session id shape.
        let error = call(&wiring, "rlm.rename", json!({})).await.unwrap_err();
        assert_eq!(error.to_string(), "rlm.rename name must be a string");
        let error = call(&wiring, "rlm.rename", json!({ "name": "x".repeat(65) }))
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "rlm.rename name must be at most 64 characters"
        );
        let error = call(&wiring, "rlm.rename", json!({ "name": "all" }))
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Broadcast agent messaging is not supported"
        );
        let error = call(
            &wiring,
            "rlm.rename",
            json!({ "name": "x", "session_id": "   " }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "rlm.rename session_id must be a non-empty string"
        );
        let error = call(
            &wiring,
            "rlm.rename",
            json!({ "name": "x", "session_id": 7 }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "rlm.rename session_id must be a non-empty string"
        );
    }

    #[tokio::test]
    async fn no_host_rename_appends_locally_and_rejects_child_targets() {
        let dir = tempfile::TempDir::new().unwrap();
        let wiring = wired(dir.path(), None);
        // A self rename appends the session's `session_info` name row
        // (TS `setSessionName`).
        let renamed = call(&wiring, "rlm.rename", json!({ "name": "solo-lane" }))
            .await
            .unwrap();
        assert_eq!(renamed, json!({ "name": "solo-lane" }));
        assert_eq!(
            wiring.session.lock().await.get_session_name(),
            Some("solo-lane".to_string())
        );
        // A child target requires the daemon-backed host.
        let error = call(
            &wiring,
            "rlm.rename",
            json!({ "name": "x", "session_id": "sub-1" }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "rlm.rename with session_id requires a daemon-backed session"
        );
    }

    #[tokio::test]
    async fn no_host_session_reports_empty_roster_and_selector_misses() {
        let dir = tempfile::TempDir::new().unwrap();
        let wiring = wired(dir.path(), None);
        let listed = call(&wiring, "rlm.list_subagents", json!({}))
            .await
            .unwrap();
        assert_eq!(listed, json!({ "subagents": [] }));
        let collected = call(&wiring, "rlm.collect", json!({})).await.unwrap();
        assert_eq!(collected, json!({ "results": [] }));
        let error = call(&wiring, "rlm.collect", json!({ "targets": ["ghost"] }))
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "No direct RLM child matches \"ghost\" in the current parent session"
        );
        let error = call(&wiring, "rlm.delete_subagent", json!({ "target": "ghost" }))
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "No direct RLM subagent matches \"ghost\" in the current parent session"
        );
        let error = call(&wiring, "rlm.run", json!({ "prompt": "p", "kwargs": {} }))
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "rlm.spawn requires a daemon-backed session: this session has no RLM child runtime"
        );
    }
}
