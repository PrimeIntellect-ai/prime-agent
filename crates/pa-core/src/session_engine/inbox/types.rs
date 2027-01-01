use serde_json::{Map, Value};

use pa_types::inbox_notice::{
    INBOX_CLASS_AGENT_MESSAGE, INBOX_CLASS_BASH_DONE, INBOX_CLASS_CELL_DONE,
    INBOX_CLASS_CHILD_EXITED, INBOX_CLASS_CHILD_FAILED, INBOX_CLASS_FACTORY_PROGRESS,
    INBOX_CLASS_HEARTBEAT,
};

use super::store::SessionInbox;

/// The kernel host request that drains and returns the waiting messages
/// (all of them, or the subset a targeted-read filter narrows to).
pub const INBOX_READ_REQUEST_TYPE: &str = "rlm.inbox.read";
/// The kernel host request that counts the waiting messages.
pub const INBOX_COUNT_REQUEST_TYPE: &str = "rlm.inbox.count";
/// The journal file one session's inbox appends under its session dir.
pub const INBOX_JOURNAL_FILE: &str = "inbox.jsonl";
pub const MAX_INBOX_ITEMS: usize = 512;
pub const MAX_INBOX_BYTES: usize = 4 * 1024 * 1024;
/// The notice clause while the journal's last write failed: the inbox
/// stays memory-only until a write succeeds again (nano-rlm's
/// `inbox_error` visibility — the notice names the degradation).
pub const INBOX_PERSISTENCE_ERROR_CLAUSE: &str =
    "(inbox persistence failed; messages are memory-only)";

/// The coalescing batch state the daemon's notice sink owns: the
/// arrivals the currently queued short-notice row covers (reset when the
/// row delivers or clears).
pub type InboxArrivals = std::sync::Arc<std::sync::Mutex<Vec<InboxMessage>>>;

/// The daemon's post-drain seam: every successful `rlm.inbox.read` runs
/// it so the queued wake rows can retract or re-render over what is left
/// (a drained store leaves no stale notice or reminder behind).
pub type InboxReadHook = std::sync::Arc<dyn Fn(&std::sync::Arc<SessionInbox>) + Send + Sync>;

/// One inbox message: the same text the notice row carries, its arrival
/// time, and the notice's metadata. The wire and journal shapes are one
/// (camelCase, like the TS-era notice rows).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InboxMessage {
    pub id: String,
    pub class: String,
    /// Epoch milliseconds of the message's arrival.
    pub arrived_at_ms: u64,
    /// The sending agent's name (agent messages only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender: Option<String>,
    pub text: String,
    #[serde(default)]
    pub meta: Map<String, Value>,
}

impl InboxMessage {
    /// The class's own identity a targeted read's `key` matches: the
    /// command of a bash completion, the run id of a factory milestone,
    /// the cell id of a background cell completion,
    /// the child's session name of a child lifecycle notice, and the job
    /// id of a heartbeat fire. Agent messages have none (they filter by
    /// `sender`).
    #[must_use]
    pub fn key(&self) -> Option<&str> {
        let field = match self.class.as_str() {
            INBOX_CLASS_BASH_DONE => "command",
            INBOX_CLASS_FACTORY_PROGRESS => "runId",
            INBOX_CLASS_CELL_DONE => "cellId",
            INBOX_CLASS_CHILD_EXITED | INBOX_CLASS_CHILD_FAILED => "sessionName",
            INBOX_CLASS_HEARTBEAT => "jobId",
            _ => return None,
        };
        self.meta.get(field).and_then(Value::as_str)
    }

    /// Whether this is the completion of the bash job `pid` running
    /// `command` (pids are reused, so the command disambiguates).
    #[must_use]
    pub fn is_bash_completion(&self, pid: u32, command: &str) -> bool {
        self.class == INBOX_CLASS_BASH_DONE
            && self.meta.get("pid").and_then(Value::as_u64) == Some(u64::from(pid))
            && self.key() == Some(command)
    }

    /// Whether this is a fire of the heartbeat job `job_id`.
    #[must_use]
    pub fn is_heartbeat_fire(&self, job_id: &str) -> bool {
        self.class == INBOX_CLASS_HEARTBEAT && self.key() == Some(job_id)
    }
}

/// The inbox projection of one routed notice: the class label, the
/// sender (agent messages only), the row's text, and its metadata.
#[derive(Debug, Clone)]
pub struct InboxNotice {
    pub class: &'static str,
    pub sender: Option<String>,
    pub text: String,
    pub meta: Map<String, Value>,
}

/// The targeted-read filter for `rlm.inbox.read` (`rlm.inbox.read()` in
/// Python): every set field narrows the read (`ANDed`), an all-`None`
/// filter reads everything. The wire shape is camelCase, like the
/// message rows.
///
/// The shape is STRICT: an unknown field is a request error, never a
/// silently empty filter that would drain the whole inbox — a typo has
/// to fail closed. `type` is reserved for the host-request envelope's
/// routing key (the read handler strips it), so no filter field may
/// ever take that name.
#[derive(Debug, Clone, Default, PartialEq, serde::Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct InboxReadFilter {
    /// Exact sender match; only agent messages have a sender.
    pub sender: Option<String>,
    /// Exact class match (`bash-done`, `factory-progress`, `agent-message`, ...).
    pub class: Option<String>,
    /// Exact match on the class's own key ([`InboxMessage::key`]); only
    /// valid together with `class`, so a key never matches across classes.
    pub key: Option<String>,
    /// Arrival lower bound, inclusive (epoch milliseconds).
    pub since_ms: Option<u64>,
    /// Arrival upper bound, exclusive (epoch milliseconds).
    pub before_ms: Option<u64>,
}

impl InboxReadFilter {
    pub(super) fn matches(&self, message: &InboxMessage) -> bool {
        self.sender.as_deref().is_none_or(|sender| {
            message.class == INBOX_CLASS_AGENT_MESSAGE && message.sender.as_deref() == Some(sender)
        }) && self
            .class
            .as_deref()
            .is_none_or(|class| message.class == class)
            && self
                .key
                .as_deref()
                .is_none_or(|key| message.key() == Some(key))
            && self
                .since_ms
                .is_none_or(|since| message.arrived_at_ms >= since)
            && self
                .before_ms
                .is_none_or(|before| message.arrived_at_ms < before)
    }
}

/// Frequency-based routing configuration resolved from `agentInbox` settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InboxRoutingConfig {
    pub enabled: bool,
    pub mode: crate::settings::types::AgentInboxMode,
    pub swarm_agent_threshold: usize,
    pub burst_threshold: usize,
    pub burst_window_ms: u64,
}

impl Default for InboxRoutingConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            mode: crate::settings::types::AgentInboxMode::Auto,
            swarm_agent_threshold:
                crate::settings::types::DEFAULT_AGENT_INBOX_SWARM_AGENT_THRESHOLD,
            burst_threshold: crate::settings::types::DEFAULT_AGENT_INBOX_BURST_THRESHOLD,
            burst_window_ms: crate::settings::types::DEFAULT_AGENT_INBOX_BURST_WINDOW_MS,
        }
    }
}
