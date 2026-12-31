//! Shared constants, result shapes, and host-bridge types for the kernel layer.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use serde_json::Value;

use crate::kernel::bootstrap::KernelPythonSkill;

/// Per-cell stdout/stderr cap. `HeadTailBuffer` splits it between head and
/// tail, so a long failing run keeps its printed verdict.
pub const DEFAULT_MAX_OUTPUT_CHARS: usize = 65_536;
pub const HOST_REQUEST_SHUTDOWN_TIMEOUT_MS: u64 = 5_000;
pub const KERNEL_SHUTDOWN_TIMEOUT_MS: u64 = 5_000;
pub const DEFAULT_SNAPSHOT_DEBOUNCE_MS: u64 = 1_500;
pub const SNAPSHOT_EXECUTION_TIMEOUT_MS: u64 = 5_000;
/// Restore deserializes everything a snapshot serializes: bounded like the repair step.
pub const RESTORE_EXECUTION_TIMEOUT_MS: u64 = 30_000;
/// The provisioner's runtime bootstrap imports the runtime and skills in one
/// cell: bounded like the restore step, so a lost bootstrap frame fails the
/// boot loudly instead of parking it forever. Shrunk in test builds so the
/// regression test does not wait out the production bound.
#[cfg(not(test))]
pub const BOOTSTRAP_EXECUTION_TIMEOUT_MS: u64 = 30_000;
#[cfg(test)]
pub const BOOTSTRAP_EXECUTION_TIMEOUT_MS: u64 = 500;
pub const KERNEL_ABORT_GRACE_MS: u64 = 1_000;
pub const KERNEL_BUSY_REUSE_WAIT_MS: u64 = 5_000;
pub const KERNEL_BUSY_INTERRUPT_INTERVAL_MS: u64 = 500;
/// How long a wait whose wake level was already pending at the write
/// settles for before detaching: a quick cell (including one doing a quick
/// host RPC such as `await rlm.inbox.read()` under CPU/disk load) answers its
/// own tool result inline (one model turn saved), while a long cell still
/// backgrounds promptly (< 1s) and the steer proceeds.
pub const KERNEL_LEVEL_WAKE_SETTLE_MS: u64 = 750;
pub const MAX_LATE_SENT_AGENT_MESSAGE_HANDLERS: usize = 256;
pub const KERNEL_BUSY_AFTER_INTERRUPT_MESSAGE: &str = "The Python kernel is still running the previously interrupted cell. Wait and try again, or kill the kernel to start fresh.";
/// The message when a state request or the runtime bootstrap cannot start
/// because a backgrounded cell is still running (user cells run beside it).
pub const KERNEL_BUSY_BACKGROUND_CELL_MESSAGE: &str = "The Python kernel is still running a backgrounded cell, so this request cannot start until it settles. Read the cell's completion notice when it arrives. The user can cancel backgrounded work; a cell that ignores the cancel's interrupt has its kernel retired.";

/// Cap for unattributed background output buffered between and during cells.
pub const MAX_BACKGROUND_OUTPUT_CHARS: usize = 64 * 1024;

pub const MAX_KERNEL_STDERR_CHARS: usize = 8 * 1024;

/// The `factory_activity` out-of-band frame's action vocabulary, mirroring
/// the kernel executor's `ACTIVITY_ACTIONS` (the `/factory` view's bridge):
/// one run's graph/status/watch/stop/resume, a run by spec id, the machine
/// library's list/graph reads (the `/factory` view's library page),
/// `peek` (the all-session overview's foreign live read: the unscoped
/// graph minus the rehydration re-arm), and `node` (one run state's detail
/// for the node view).
pub const FACTORY_ACTIVITY_ACTIONS: [&str; 9] = [
    "graph", "status", "watch", "run", "stop", "resume", "library", "peek", "node",
];

/// Upper bound on one `factory_activity` watch's `timeoutMs` (the kernel
/// caps its own at 60s; the host bridge pins the view's polling cadence
/// lower). Mirrors the kernel's `ACTIVITY_TIMEOUT_MS_CAP` for the preflight.
pub const FACTIVITY_WATCH_TIMEOUT_MS_CAP: u64 = 60_000;

/// Fixed settle bound for one `factory_activity` request (a watch adds its
/// own declared timeout on top, plus this margin for the executor's work).
pub const FACTIVITY_SETTLE_TIMEOUT_MS: u64 = 5_000;
pub const MAX_KERNEL_STDERR_LOG_BYTES: u64 = 5 * 1024 * 1024;
pub const KERNEL_STDERR_LOG_BUDGET_MARKER: &str = "[stderr log budget exhausted]\n";

/// Hard ceiling on a single attachment's base64 payload, a defensive guard against a runaway direct
/// display emit. The `attach-image` skill caps its own images well under this.
pub const MAX_ATTACHMENT_DATA_CHARS: usize = 10_000_000;

/// MIME tag the `edit` skill emits diff payloads under.
pub const DIFF_DISPLAY_MIME: &str = "application/vnd.prime-agent.diff+json";
/// MIME tag the `attach-image` skill emits media payloads under.
pub const ATTACHMENT_DISPLAY_MIME: &str = "application/vnd.prime-agent.attachment+json";
/// MIME tag the `agent-message` skill emits after sending a message.
pub const AGENT_MESSAGE_DISPLAY_MIME: &str = "application/vnd.prime-agent.agent-message+json";
/// Internal lifetime notices, consumed before user display rendering.
pub const BASH_ACTIVITY_DISPLAY_MIME: &str = "application/vnd.prime-agent.bash-activity+json";
/// One `bash()` call's command text (capped) and non-blank line count.
pub const BASH_COMMAND_DISPLAY_MIME: &str = "application/vnd.prime-agent.bash-command+json";
/// One `rlm.session.messages` read: `{returned, first, total, roles}`.
pub const TRANSCRIPT_READ_DISPLAY_MIME: &str = "application/vnd.prime-agent.transcript-read+json";
/// One message an `rlm.inbox.read` returned, as its wire dict (display only).
pub const INBOX_MESSAGE_DISPLAY_MIME: &str = "application/vnd.prime-agent.inbox-message+json";
/// The kernel host request that reports a background bash completion
/// (the `[bash-done]` lane). The daemon registers the handler
/// (`bash_notices`), and the provisioner keys the bounded-await bootstrap
/// default on its presence.
pub const BASH_COMPLETED_REQUEST_TYPE: &str = "bash.completed";

/// The kernel host request that ends the turn from inside a cell
/// (`rlm.end_turn()`). The host-request dispatch answers it by marking
/// the executing cell's result, so the turn ends once the batch settles.
pub const END_TURN_REQUEST_TYPE: &str = "rlm.end_turn";

pub const EXECUTE_STATUS_OK: &str = "ok";
pub const EXECUTE_STATUS_ERROR: &str = "error";
pub const EXECUTE_STATUS_ABORTED: &str = "aborted";

/// Execution status of one cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ExecuteStatus {
    #[default]
    Ok,
    Error,
    Aborted,
}

impl ExecuteStatus {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            ExecuteStatus::Ok => EXECUTE_STATUS_OK,
            ExecuteStatus::Error => EXECUTE_STATUS_ERROR,
            ExecuteStatus::Aborted => EXECUTE_STATUS_ABORTED,
        }
    }
}

/// Stream a streamed chunk belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamName {
    Stdout,
    Stderr,
}

/// Callback receiving streamed output chunks as they arrive.
pub type StreamCallback = Arc<dyn Fn(&str, StreamName) + Send + Sync>;

/// Fires when the kernel's last live background `bash()` handle settles, so owed continuations can
/// resume.
pub type BackgroundWorkSettledCallback = Arc<dyn Fn() + Send + Sync>;

/// Callback receiving an agent message sent late by the kernel.
pub type LateSentAgentMessageCallback = Arc<dyn Fn(KernelSentAgentMessage) + Send + Sync>;

/// One file edit, captured from a [`DIFF_DISPLAY_MIME`] display payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KernelDiffDisplay {
    pub path: String,
    pub old_str: String,
    pub new_str: String,
    /// 1-based line where `old_str` begins in the file, for absolute line numbers.
    pub start_line: Option<u64>,
}

/// One media attachment, captured from an [`ATTACHMENT_DISPLAY_MIME`] display payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KernelAttachment {
    pub mime_type: String,
    /// base64-encoded bytes.
    pub data: String,
    /// Source path, surfaced to the TUI renderer.
    pub path: Option<String>,
}

/// A delivery receipt for one agent message sent from the kernel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KernelSentAgentMessage {
    pub id: String,
    pub message: String,
    pub delivery_status: SentDeliveryStatus,
    pub receiver_role: Option<ReceiverRole>,
    pub target: SentAgentMessageTarget,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SentDeliveryStatus {
    Delivered,
    Queued,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReceiverRole {
    Parent,
    Sibling,
    Child,
}

impl ReceiverRole {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            ReceiverRole::Parent => "parent",
            ReceiverRole::Sibling => "sibling",
            ReceiverRole::Child => "child",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SentAgentMessageTarget {
    pub active_session_id: String,
    pub session_id: String,
    pub session_name: Option<String>,
}

/// The `bash()` commands one cell started, summarized for display.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KernelBashCommands {
    pub first: String,
    pub count: usize,
    pub lines: usize,
}

/// A kernel error reported by a failed cell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KernelError {
    pub ename: String,
    pub evalue: String,
    pub traceback: Vec<String>,
}

/// Result of executing one cell.
#[derive(Debug, Clone)]
pub struct ExecuteResult {
    pub stdout: String,
    pub stderr: String,
    /// Text of the cell's trailing expression value, if the cell produced one.
    pub result: Option<String>,
    /// Diffs emitted via display events, in order.
    pub diffs: Option<Vec<KernelDiffDisplay>>,
    /// Media attachments emitted via display events, in order.
    pub attachments: Option<Vec<KernelAttachment>>,
    /// Agent messages sent from this cell, in order.
    pub sent_agent_messages: Option<Vec<KernelSentAgentMessage>>,
    /// The `bash()` commands this cell started, summarized for display.
    pub bash_commands: Option<KernelBashCommands>,
    /// The cell's `rlm.session.messages` reads, one display record each.
    pub transcript_reads: Option<Vec<Value>>,
    /// The messages the cell's `rlm.inbox.read` calls returned, in order.
    pub inbox_messages: Option<Vec<Value>>,
    /// Output that arrived without this cell's id (user threads, other cells' leftovers, raw fd writes).
    pub background_output: Option<String>,
    /// The cell called the sanctioned `rlm.end_turn()`: the host marked
    /// this execution, and the turn ends once the batch settles.
    pub ended_turn: bool,
    pub status: ExecuteStatus,
    pub error: Option<KernelError>,
    pub duration_ms: u64,
    /// `Some` when this call did not wait for the cell: the wait returned
    /// early (a wake, or the wait budget) and the cell keeps running. `None`
    /// when the cell settled within the call.
    pub detached: Option<DetachedCell>,
    /// Files the cell opened (only when the kernel tracks file opens).
    pub opened_paths: Vec<String>,
}

/// Why a running cell's wait returned early. The cell is never signalled;
/// it keeps running either way, and its completion arrives as a notice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetachReason {
    /// A user message or inbox arrival interrupted the wait.
    Interrupted,
    /// The cell outlived this call's wait budget (milliseconds).
    WaitBudget(u64),
}

/// The early-return marker on an [`ExecuteResult`]: the call did not wait
/// for the cell, which keeps running in the kernel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetachedCell {
    pub reason: DetachReason,
    /// The cell's request id; the completion notice names it.
    pub cell_id: String,
}

/// One auto-backgrounded cell's late completion, handed to the session's
/// callback so the embedding can land a notice (the daemon routes it into
/// the inbox).
#[derive(Debug, Clone)]
pub struct BackgroundCellOutcome {
    pub cell_id: String,
    pub reason: DetachReason,
    pub result: ExecuteResult,
}

/// The session's count of detached cells whose terminal outcome is not yet
/// admitted: the residency gates' live-work term. The count is shared with
/// every manager the owning provisioner creates, so a defunct-manager
/// replacement cannot hide an older pending notice.
#[derive(Debug, Default)]
pub struct PendingDetachedCompletions {
    count: std::sync::atomic::AtomicUsize,
    notify: tokio::sync::Notify,
}

impl PendingDetachedCompletions {
    /// The number of detached cells awaiting their terminal admission.
    #[must_use]
    pub fn count(&self) -> usize {
        self.count.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Wait for the next detached completion hold or awaited-bash release.
    pub fn notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.notify.notified()
    }

    pub fn notify_release(&self) {
        self.notify.notify_waiters();
    }

    /// Acquire a residency hold for one detached cell until dropped.
    pub(crate) fn acquire(self: &std::sync::Arc<Self>) -> DetachedCompletionHold {
        self.count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        DetachedCompletionHold {
            owner: std::sync::Arc::clone(self),
        }
    }

    fn release(&self) {
        self.count.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        self.notify.notify_waiters();
    }
}

/// One detached cell's residency hold: acquired before the detached result
/// returns and released exactly once on drop — the normal path releases by
/// dropping after the synchronous terminal sink call, and the error,
/// absent-sink, dropped-task, and unwound-callback paths release the same
/// way (a panic inside the sink must not strand the session-wide count).
pub struct DetachedCompletionHold {
    owner: std::sync::Arc<PendingDetachedCompletions>,
}

impl Drop for DetachedCompletionHold {
    fn drop(&mut self) {
        self.owner.release();
    }
}

/// Receives [`BackgroundCellOutcome`]s.
pub type BackgroundCellCallback = Arc<dyn Fn(BackgroundCellOutcome) + Send + Sync>;

/// Options for one `execute` call.
#[derive(Default)]
pub struct ExecuteOptions {
    /// Aborting interrupts the kernel out-of-band.
    pub signal: Option<crate::kernel::cancellation::AbortSignal>,
    /// Streaming callback for stdout/stderr chunks.
    pub on_stream: Option<StreamCallback>,
    /// Receives agent messages the kernel reports after the cell settled.
    pub on_late_sent_agent_message: Option<LateSentAgentMessageCallback>,
    /// Cap stdout / stderr / result at this many characters. Default 65536.
    pub max_output_chars: Option<usize>,
    /// Synthetic host cell (snapshot/restore/list); excluded from lastCellCode attribution.
    pub internal: bool,
    /// The protocol repair's own request; exempt from waiting on the repair it belongs to.
    pub protocol_repair: bool,
    /// The session's shared cell wake: when it fires while the cell runs, this
    /// call returns early ([`ExecuteResult::detached`]) and the cell keeps
    /// running. `None` leaves the call unbounded by wakes.
    pub wake: Option<Arc<crate::kernel::cell_wake::CellWake>>,
    /// Receives the late completion of a detached cell; `None` drops it (the
    /// cell still runs on).
    pub on_background_cell: Option<BackgroundCellCallback>,
    /// Wait budget in milliseconds for this call, measured from the request
    /// going on the wire (queue wait and kernel boot excluded). A cell that
    /// outlives it is detached, not interrupted: this call returns early with
    /// [`ExecuteResult::detached`] (reason [`DetachReason::WaitBudget`]), the
    /// cell keeps running, and its completion goes to `on_background_cell`.
    /// `None` and zero disable it; the runtime bootstrap and state ops never
    /// arm it.
    pub cell_timeout_ms: Option<u64>,
    /// The runtime's OWN bootstrap execute: the host sends it after every
    /// restore attempt (a refused restore included), so it is internal
    /// machinery, never a gate-permitted command. The runtime's only use
    /// of the flag is to skip `boot_arm_persisted_runs()`, so this execute
    /// never releases the factory boot arm.
    pub runtime_bootstrap: bool,
}

/// A typed request from Python code running in the kernel to the host.
#[derive(Debug, Clone)]
pub struct HostRequestPayload {
    /// The request payload: the WHOLE request object, carrying the
    /// envelope's routing `type` key beside any request fields — a
    /// handler that deserializes the body into a strict struct must
    /// strip that transport key itself (see the inbox read handler).
    pub data: Value,
}

pub type HostHandlerFuture = Pin<Box<dyn Future<Output = anyhow::Result<Value>> + Send>>;
pub type HostHandlerFn = Arc<dyn Fn(HostRequestPayload) -> HostHandlerFuture + Send + Sync>;

/// Handles one typed request from Python code running in the kernel.
/// The returned value is delivered verbatim to the Python caller.
pub trait HostRequestHandler: Send + Sync {
    fn handle(&self, payload: HostRequestPayload) -> HostHandlerFuture;
}

impl<F> HostRequestHandler for F
where
    F: Fn(HostRequestPayload) -> HostHandlerFuture + Send + Sync,
{
    fn handle(&self, payload: HostRequestPayload) -> HostHandlerFuture {
        self(payload)
    }
}

/// Build a [`HostRequestHandler`] from a closure returning a future.
pub fn host_handler<F, Fut>(f: F) -> HostHandlerFn
where
    F: Fn(HostRequestPayload) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = anyhow::Result<Value>> + Send + 'static,
{
    Arc::new(move |payload| Box::pin(f(payload)) as HostHandlerFuture)
}

/// Host request handlers keyed by request type (e.g. `rlm.run`, `goal.complete`).
#[derive(Clone, Default)]
pub struct HostRequestHandlers {
    handlers: Arc<HashMap<String, HostHandlerFn>>,
}

impl HostRequestHandlers {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, request_type: impl Into<String>, handler: HostHandlerFn) {
        let mut map = Arc::try_unwrap(std::mem::take(&mut self.handlers))
            .unwrap_or_else(|shared| (*shared).clone());
        map.insert(request_type.into(), handler);
        self.handlers = Arc::new(map);
    }

    /// Merge another registry into this one; the other registry's entries
    /// win on key collisions (later registrations override).
    pub fn merge(&mut self, other: Self) {
        let other_map = Arc::try_unwrap(other.handlers).unwrap_or_else(|shared| (*shared).clone());
        let mut map = Arc::try_unwrap(std::mem::take(&mut self.handlers))
            .unwrap_or_else(|shared| (*shared).clone());
        for (key, handler) in other_map {
            map.insert(key, handler);
        }
        self.handlers = Arc::new(map);
    }

    #[must_use]
    pub fn get(&self, request_type: &str) -> Option<&HostHandlerFn> {
        self.handlers.get(request_type)
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.handlers.is_empty()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.handlers.len()
    }
}

/// Where and how to persist the kernel's user namespace so it survives resume.
#[derive(Debug, Clone)]
pub struct KernelSnapshotConfig {
    /// Absolute path for the dill payload.
    pub path: std::path::PathBuf,
    /// Absolute path for the JSON manifest written alongside the payload.
    pub manifest_path: std::path::PathBuf,
    /// Maximum aggregate snapshot size. Default 256 MiB.
    pub max_bytes: Option<u64>,
    /// Maximum serialized size of one variable. Default 16 MiB.
    pub max_variable_bytes: Option<u64>,
    /// Debounce window for the auto-snapshot after a successful execution. Default 1500 ms.
    pub debounce_ms: Option<u64>,
}

/// Options for constructing a [`ReplKernelManager`].
#[derive(Clone, Default)]
pub struct KernelManagerOptions {
    /// Python interpreter with the kernel runtime available. Defaults to the auto-bootstrapped kernel.
    pub python: Option<std::path::PathBuf>,
    pub cwd: Option<std::path::PathBuf>,
    pub env: HashMap<String, String>,
    pub session_id: Option<String>,
    pub host_handlers: HostRequestHandlers,
    pub python_skills: Vec<KernelPythonSkill>,
    /// Fires when the last live background `bash()` handle settles (its activity
    /// track empties or the kernel tears down), so owed continuations can resume.
    pub on_background_work_settled: Option<BackgroundWorkSettledCallback>,
    /// The session-scoped count of detached cells awaiting their terminal
    /// admission (the residency gates' live-work term): shared with every
    /// manager the owning provisioner creates, so a replacement manager
    /// cannot hide an older pending notice. `None` gives the manager its own
    /// private count (a direct manager owns its default count).
    pub pending_detached_completions: Option<std::sync::Arc<PendingDetachedCompletions>>,
    /// Persist/revive the user namespace across kernel restarts and session resume.
    pub snapshot: Option<KernelSnapshotConfig>,
    /// Owner-only HMAC key authenticating snapshot payloads (see
    /// [`crate::kernel::snapshot_mac`]); `None` resolves to
    /// `<agent_dir>/snapshot-mac.key`. Snapshots whose MAC does not verify
    /// against this key are refused before the kernel unpickles them.
    pub snapshot_mac_key: Option<std::path::PathBuf>,
    /// Runtime bootstrap re-run on a protocol-repaired kernel so live handles (rlm, bash, skills) exist again.
    pub bootstrap_code: Option<String>,
    /// File receiving the kernel process's stderr, rotated once at each spawn.
    pub stderr_log_path: Option<std::path::PathBuf>,
}

/// Shutdown options: whether to flush a final namespace snapshot and drain
/// in-flight host requests before tearing the kernel down.
#[derive(Debug, Clone, Copy, Default)]
pub struct KernelShutdownOptions {
    pub snapshot: bool,
    pub drain_host_requests: bool,
}

/// Parse a [`DIFF_DISPLAY_MIME`] payload, tolerating malformed input.
#[must_use]
pub fn parse_diff_display(payload: &Value) -> Option<KernelDiffDisplay> {
    let obj = payload.as_object()?;
    let path = obj.get("path")?.as_str()?;
    let old_str = obj.get("old_str")?.as_str()?;
    let new_str = obj.get("new_str")?.as_str()?;
    let start_line = match obj.get("start_line") {
        Some(v) => v.as_u64(),
        None => None,
    };
    Some(KernelDiffDisplay {
        path: path.to_string(),
        old_str: old_str.to_string(),
        new_str: new_str.to_string(),
        start_line,
    })
}

/// Parse an [`ATTACHMENT_DISPLAY_MIME`] payload. Malformed payloads are tolerantly ignored;
/// [`MAX_ATTACHMENT_DATA_CHARS`] is reported as [`AttachmentParse::Oversized`].
pub fn parse_attachment_display(
    payload: &Value,
) -> Option<Result<KernelAttachment, AttachmentOversized>> {
    let obj = payload.as_object()?;
    let mime_type = obj.get("mime_type")?.as_str()?;
    let data = obj.get("data")?.as_str()?;
    if data.len() > MAX_ATTACHMENT_DATA_CHARS {
        return Some(Err(AttachmentOversized));
    }
    Some(Ok(KernelAttachment {
        mime_type: mime_type.to_string(),
        data: data.to_string(),
        path: obj.get("path").and_then(Value::as_str).map(str::to_string),
    }))
}

/// Marker for an attachment exceeding the size ceiling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AttachmentOversized;

/// Parse an [`AGENT_MESSAGE_DISPLAY_MIME`] payload, tolerating malformed input.
pub fn parse_sent_agent_message(payload: &Value) -> Option<KernelSentAgentMessage> {
    let obj = payload.as_object()?;
    let target = obj.get("target")?.as_object()?;
    let id = obj.get("id")?.as_str()?;
    let message = obj.get("message")?.as_str()?;
    let delivery_status = match obj.get("deliveryStatus")?.as_str()? {
        "delivered" => SentDeliveryStatus::Delivered,
        "queued" => SentDeliveryStatus::Queued,
        _ => return None,
    };
    let active_session_id = target.get("activeSessionId")?.as_str()?;
    let session_id = target.get("sessionId")?.as_str()?;
    let receiver_role = match obj.get("receiverRole").and_then(Value::as_str) {
        Some("parent") => Some(ReceiverRole::Parent),
        Some("sibling") => Some(ReceiverRole::Sibling),
        Some("child") => Some(ReceiverRole::Child),
        _ => None,
    };
    Some(KernelSentAgentMessage {
        id: id.to_string(),
        message: message.to_string(),
        delivery_status,
        receiver_role,
        target: SentAgentMessageTarget {
            active_session_id: active_session_id.to_string(),
            session_id: session_id.to_string(),
            session_name: target
                .get("sessionName")
                .and_then(Value::as_str)
                .map(str::to_string),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A hold's release wakes an enabled `notified()` waiter: the headless
    /// barrier parks on that future while a detached cell is live, so the
    /// release must wake it without any other signal (a drop after the
    /// completion turn's final `idle_notify` fired).
    #[tokio::test]
    async fn a_hold_release_wakes_an_enabled_notified_waiter() {
        let pending = std::sync::Arc::new(PendingDetachedCompletions::default());
        let hold = pending.acquire();
        assert_eq!(pending.count(), 1);
        let notified = pending.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        drop(hold);
        assert_eq!(pending.count(), 0);
        let woken = tokio::time::timeout(std::time::Duration::from_secs(1), notified).await;
        assert!(
            woken.is_ok(),
            "the hold release must wake the enabled notified waiter"
        );
    }
}
