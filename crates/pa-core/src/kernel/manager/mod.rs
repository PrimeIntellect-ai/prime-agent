//! Kernel client for the REPL runtime: the kernel is a JSON-lines subprocess
//! (`python -m rlm.repl`) — requests on stdin, events on stdout, stderr kept
//! as a diagnostics tail. The protocol is documented in
//! prime-agent-runtime/src/rlm/repl.md (protocol version 3).

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use std::io::Write;

use anyhow::anyhow;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{oneshot, Notify};

use crate::kernel::cancellation::{merge_signals, AbortSignal};
use crate::kernel::live_kernels;
use crate::kernel::orphan_journal;
use crate::kernel::protocol::{parse_event, Event, Request, REPL_PROTOCOL_VERSION};
use crate::kernel::shared::FACTORY_ACTIVITY_ACTIONS;
use crate::kernel::shared::{
    parse_attachment_display, parse_diff_display, parse_sent_agent_message, ExecuteOptions,
    ExecuteResult, ExecuteStatus, HostRequestPayload, KernelAttachment, KernelBashCommands,
    KernelDiffDisplay, KernelError, KernelManagerOptions, KernelSentAgentMessage,
    KernelShutdownOptions, LateSentAgentMessageCallback, StreamCallback, StreamName,
    AGENT_MESSAGE_DISPLAY_MIME, ATTACHMENT_DISPLAY_MIME, BASH_ACTIVITY_DISPLAY_MIME,
    BASH_COMMAND_DISPLAY_MIME, DEFAULT_MAX_OUTPUT_CHARS, DEFAULT_SNAPSHOT_DEBOUNCE_MS,
    DIFF_DISPLAY_MIME, END_TURN_REQUEST_TYPE, FACTIVITY_SETTLE_TIMEOUT_MS,
    FACTIVITY_WATCH_TIMEOUT_MS_CAP, HOST_REQUEST_SHUTDOWN_TIMEOUT_MS, INBOX_MESSAGE_DISPLAY_MIME,
    KERNEL_ABORT_GRACE_MS, KERNEL_BUSY_AFTER_INTERRUPT_MESSAGE,
    KERNEL_BUSY_BACKGROUND_CELL_MESSAGE, KERNEL_BUSY_INTERRUPT_INTERVAL_MS,
    KERNEL_BUSY_REUSE_WAIT_MS, KERNEL_SHUTDOWN_TIMEOUT_MS, KERNEL_STDERR_LOG_BUDGET_MARKER,
    MAX_ATTACHMENT_DATA_CHARS, MAX_BACKGROUND_OUTPUT_CHARS, MAX_KERNEL_STDERR_CHARS,
    MAX_KERNEL_STDERR_LOG_BYTES, MAX_LATE_SENT_AGENT_MESSAGE_HANDLERS,
    RESTORE_EXECUTION_TIMEOUT_MS, SNAPSHOT_EXECUTION_TIMEOUT_MS, TRANSCRIPT_READ_DISPLAY_MIME,
};
use crate::kernel::state_snapshot::{
    RestoreResult, SnapshotResult, SnapshotSkip, DEFAULT_SNAPSHOT_MAX_BYTES,
    DEFAULT_SNAPSHOT_MAX_VARIABLE_BYTES,
};

const READY_TIMEOUT_MS: u64 = 30_000;
const REPAIR_STEP_TIMEOUT_MS: u64 = 30_000;
/// The MCP status lane's settle margin over the per-server timeout (the
/// kernel lists every server concurrently): the reply always settles
/// inside the bound, and a wedged reply errors instead of hanging the
/// caller.
const MCP_STATUS_SETTLE_MARGIN_MS: u64 = 5_000;
/// Largest legit frame is an attachment display event, base64 capped at
/// `MAX_ATTACHMENT_DATA_CHARS`; a longer line is corruption the protocol repair owns.
const MAX_PROTOCOL_LINE_BYTES: usize = 32 * 1024 * 1024;
/// Runtime-minted host-request ids never repeat; the bound only guards a
/// misbehaving runtime from growing the dedup set forever.
const MAX_HANDLED_HOST_REQUEST_IDS: usize = 1024;

pub type KernelBootstrapProgressHandler = Arc<dyn Fn(&str) + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KernelBashActivity {
    pub pid: i32,
    pub awaited_snapshot: bool,
}

#[derive(Default)]
pub struct KernelStartOptions {
    pub signal: Option<AbortSignal>,
    pub on_bootstrap_progress: Option<KernelBootstrapProgressHandler>,
}

/// Lock a mutex, surviving poisoning: the guarded state is plain data, and a
/// panicked reader must not cascade into an unusable kernel.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ExitInfo {
    code: Option<i32>,
    signal: Option<i32>,
}

/// Which running requests a new request must wait out before it starts.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Admission {
    /// Internal ops and state requests: every running request.
    Exclusive,
    /// A user cell: attached requests only, so it runs beside backgrounded
    /// cells (the kernel refuses it while one runs synchronous code).
    BesideDetached,
}

/// Fields of a settled execution shared with the stdout reader task.
#[allow(clippy::struct_excessive_bools)] // independent settlement flags, not a state machine
#[derive(Default)]
struct ExecBuffers {
    stdout: HeadTailBuffer,
    stderr: HeadTailBuffer,
    result: Option<String>,
    diffs: Vec<KernelDiffDisplay>,
    attachments: Vec<KernelAttachment>,
    attachment_oversized: bool,
    sent_agent_messages: Vec<KernelSentAgentMessage>,
    bash_commands: Option<KernelBashCommands>,
    transcript_reads: Vec<Value>,
    inbox_messages: Vec<Value>,
    background_output: String,
    background_output_chars: usize,
    background_output_truncated: bool,
    error: Option<KernelError>,
    status: ExecuteStatus,
    /// The cell called `rlm.end_turn()`; the host-request dispatch marks it.
    ended_turn: bool,
    done_fields: Option<Value>,
    settled: bool,
}

pub(crate) struct ActiveExecution {
    request_id: String,
    started: Instant,
    max_chars: usize,
    opts: ExecuteOptions,
    /// Live stdout/stderr callback for the foreground caller; cleared on detach
    /// so a backgrounded cell stops forwarding chunks and releases the caller's
    /// update channel immediately.
    on_stream: Mutex<Option<StreamCallback>>,
    /// The call detached from this execution (a wake or the wait budget): its
    /// result now goes to the background-completion sink. A detached cell is
    /// never interrupted by a new cell's reuse wait.
    detached: AtomicBool,
    /// The execution-local stop signal: a child of the caller's cancellation
    /// token (or fresh when absent), so a run abort, a manager-targeted user
    /// cancel, and the hard deadline all reach THIS execution's stop path —
    /// and stopping it never cancels the provider run or a later cell.
    stop_signal: crate::kernel::cancellation::AbortSignal,
    /// The request runs user-namespace code (an execute — the bootstrap class
    /// included, internal or not): its settle can rebind or mutate names.
    namespace_code: bool,
    /// The request replaces the namespace wholesale (a restore).
    restores_namespace: bool,
    buffers: Mutex<ExecBuffers>,
    result_tx: Mutex<Option<oneshot::Sender<anyhow::Result<InternalExecuteResult>>>>,
    /// The execution's terminal watch: `true` once the execution settled,
    /// was rejected by a teardown, or was retired — every watcher
    /// (out-of-band stop, deadline) selects on it so a terminal execution
    /// leaves no task awaiting a signal that will never fire.
    settled_tx: tokio::sync::watch::Sender<bool>,
}

impl ActiveExecution {
    /// Mark the execution terminal and wake its watchers: they exit
    /// instead of awaiting a stop signal that will never fire.
    pub(crate) fn notify_terminated(&self) {
        let _ = self.settled_tx.send_if_modified(|settled| {
            if *settled {
                false
            } else {
                *settled = true;
                true
            }
        });
    }
}

/// The kernel error of a user cancel whose interrupt was ignored: the cell
/// did not stop within the grace, so the kernel was retired — the outcome
/// names the retirement and the unsnapshotted state it may have lost.
pub(crate) fn user_cancel_retirement_error() -> crate::kernel::shared::KernelError {
    crate::kernel::shared::KernelError {
        ename: "CellUserCancelRetired".to_string(),
        evalue: "The cell did not stop on its cancel interrupt, so the kernel was retired; \
unsnapshotted state may be lost."
            .to_string(),
        traceback: Vec::new(),
    }
}

/// `ExecuteResult` plus the raw fields of the request's `done` event (state ops).
pub(crate) struct InternalExecuteResult {
    result: ExecuteResult,
    done_fields: Option<Value>,
}

impl InternalExecuteResult {
    fn aborted(started: Instant) -> Self {
        Self {
            result: ExecuteResult {
                stdout: String::new(),
                stderr: String::new(),
                result: None,
                diffs: None,
                attachments: None,
                sent_agent_messages: None,
                bash_commands: None,
                transcript_reads: None,
                inbox_messages: None,
                background_output: None,
                ended_turn: false,
                status: ExecuteStatus::Aborted,
                error: None,
                duration_ms: started.elapsed().as_millis() as u64,
                detached: None,
            },
            done_fields: None,
        }
    }

    /// The early return of a detached call: the cell keeps running; the
    /// result carries the partial output so far and the detach marker.
    fn detached(
        started: Instant,
        reason: crate::kernel::shared::DetachReason,
        cell_id: String,
        stdout: String,
        stderr: String,
    ) -> Self {
        Self {
            result: ExecuteResult {
                stdout,
                stderr,
                result: None,
                diffs: None,
                attachments: None,
                sent_agent_messages: None,
                bash_commands: None,
                transcript_reads: None,
                inbox_messages: None,
                background_output: None,
                ended_turn: false,
                status: ExecuteStatus::Ok,
                error: None,
                duration_ms: started.elapsed().as_millis() as u64,
                detached: Some(crate::kernel::shared::DetachedCell { reason, cell_id }),
            },
            done_fields: None,
        }
    }

    /// The forced-stop completion of a captured execution whose kernel was
    /// just retired: the partial output so far, and an abort whose error
    /// names the ignored cancel and the retirement's possible state loss.
    fn forced_stop(execution: &ActiveExecution) -> Self {
        let max_chars = execution.max_chars;
        let (stdout, stderr) = {
            let buffers = lock(&execution.buffers);
            (
                buffers.stdout.snapshot(max_chars),
                buffers.stderr.snapshot(max_chars),
            )
        };
        Self {
            result: ExecuteResult {
                stdout,
                stderr,
                result: None,
                diffs: None,
                attachments: None,
                sent_agent_messages: None,
                bash_commands: None,
                transcript_reads: None,
                inbox_messages: None,
                background_output: None,
                ended_turn: false,
                status: ExecuteStatus::Aborted,
                error: Some(user_cancel_retirement_error()),
                duration_ms: execution.started.elapsed().as_millis() as u64,
                // No detach marker: an attached caller sees the forced stop as
                // its own tool result, and a detached call's continuation
                // stamps the marker (the original reason and cell id) itself.
                detached: None,
            },
            done_fields: None,
        }
    }
}

/// A memoized one-shot operation (start / shutdown / repair / rebootstrap /
/// flush) that concurrent callers join, with an optional abort-aware wait.
struct MemoSlot {
    done: AtomicBool,
    failed: Mutex<Option<String>>,
    notify: Notify,
}

impl MemoSlot {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            done: AtomicBool::new(false),
            failed: Mutex::new(None),
            notify: Notify::new(),
        })
    }

    fn outcome(&self) -> anyhow::Result<()> {
        match &*lock(&self.failed) {
            Some(err) => Err(anyhow!("{err}")),
            None => Ok(()),
        }
    }

    async fn wait(&self) -> anyhow::Result<()> {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.done.load(Ordering::SeqCst) {
                return self.outcome();
            }
            notified.await;
        }
    }

    /// Wait for completion, returning an abort error as soon as `signal` fires.
    async fn wait_or_abort(
        &self,
        signal: Option<&AbortSignal>,
        message: &str,
    ) -> anyhow::Result<()> {
        match signal {
            None => self.wait().await,
            Some(signal) => {
                if signal.is_aborted() {
                    return Err(anyhow!("{message}"));
                }
                let wait = self.wait();
                tokio::select! {
                    r = wait => r,
                    () = signal.cancelled() => Err(anyhow!("{message}")),
                }
            }
        }
    }

    fn finish(&self, error: Option<anyhow::Error>) {
        if let Some(err) = error {
            *lock(&self.failed) = Some(format!("{err:#}"));
        }
        self.done.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }
}

struct RepairOwner {
    superseded: AtomicBool,
}

struct RepairHandle {
    owner: Arc<RepairOwner>,
    slot: Arc<MemoSlot>,
}

/// File-stat identity of a snapshot manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ManifestStat {
    mtime: std::time::SystemTime,
    size: u64,
}

/// One-shot post-restore snapshot skip: the debounced auto-snapshot after a
/// bootstrap would rewrite identical content or clobber the payload after a failed restore.
struct RestoredNamespaceSkip {
    manifest_stat: Option<ManifestStat>,
    completed_executions: u64,
}

/// The last committed capture, replayed while the namespace provably cannot
/// have changed: a settled cell is the only path that rebinds namespace objects.
#[derive(Clone)]
struct CaptureFreshness {
    /// Settled USER-execution count at the commit; any later user settle
    /// defeats the memo (internal state requests never move it).
    user_executions: u64,
    /// The invalidation epoch at the commit: any later bump (a
    /// namespace-code or restore settle, a kernel start) defeats the memo.
    epoch: u64,
    /// The payload stat right after the commit — the load-bearing witness:
    /// it fingerprints the file a later restore actually reads.
    payload_stat: Option<ManifestStat>,
    /// The manifest stat right after the commit, re-checked at every consult.
    manifest_stat: Option<ManifestStat>,
    /// The MAC sidecar stat right after the commit, re-checked at every consult.
    sidecar_stat: Option<ManifestStat>,
    /// The committed capture's result, replayed to callers while fresh: a
    /// fresh capture reports the same lists, except the prune, which finds nothing.
    result: SnapshotResult,
    /// Live names above the per-variable cap survived the commit: a pruning
    /// capture must still run to remove and disclose them.
    live_over_cap: bool,
}

// The mirrored TS API shape is deliberate (the booleans are the product's own surface).
#[allow(clippy::struct_excessive_bools)]
struct Guarded {
    lifecycle: KernelLifecycle,
    /// A repair discarded its kernel: the next fresh start must re-run the runtime bootstrap.
    pending_rebootstrap: bool,
    /// Restore the saved namespace on that fresh start too (false when the
    /// snapshot itself is the declared culprit). A failed non-repair restore re-arms it.
    pending_restore: bool,
    /// Settled-execution counter: the post-restore skip arm and the debounced
    /// snapshot compare it to spot a real cell in between.
    completed_executions: u64,
    /// Settled USER executions only (internal state requests never touch the
    /// user namespace); the capture-freshness memo compares this counter.
    user_executions: u64,
    /// A restore attempt failed or revived only part of the saved namespace;
    /// only a fully-successful restore clears it.
    restore_incomplete: bool,
    /// The host-side failure of the last restore attempt (an authentication
    /// refusal, a staging deferral, or a runtime load failure): `None` while
    /// the saved namespace is intact or was never attempted.
    restore_failure: Option<String>,
    /// The restore settle's execution count: the debounced auto-snapshot stays suppressed
    /// until a third execution settles, so a near-zero debounce cannot fire before the skip arm.
    restore_boot_hold: Option<u64>,
    /// Tri-state manifest stat of the last non-repair restore ATTEMPT:
    /// `None` = no attempt yet, `Some(None)` = manifest was missing at it.
    #[allow(clippy::option_option)] // the tri-state IS the semantics
    restored_manifest_stat: Option<Option<ManifestStat>>,
    /// Armed one-shot post-restore snapshot skip (see `RestoredNamespaceSkip`).
    restored_namespace_skip: Option<RestoredNamespaceSkip>,
    /// The recurring freshness memo every capture entry consults (see `CaptureFreshness`).
    capture_freshness: Option<CaptureFreshness>,
    /// Bumped by every memo invalidation, so an invalidation landing
    /// mid-capture can never be re-described by that capture's post-await arm.
    freshness_epoch: u64,
    /// Bumped by every capture COMMIT: a straggling earlier capture's delayed stat
    /// probe could otherwise pair its stale result lists with the newer capture's files.
    capture_sequence: u64,
    /// Unattributed stream text that arrived between cells; surfaced on the next execution.
    pending_background_output: String,
    pending_background_output_chars: usize,
    pending_background_output_truncated: bool,
    flushing_snapshot_for_dispose: bool,
    protocol_repair: Option<Arc<RepairHandle>>,
    kernel_stderr: String,
    background_bash_handles: HashMap<String, KernelBashActivity>,
    handled_host_request_ids: (HashSet<String>, VecDeque<String>),
    /// Late agent-message handlers keyed by request id, insertion-ordered with eviction.
    late_handlers: VecDeque<(String, LateSentAgentMessageCallback)>,
    /// Resolvers for done events outside the active execution (the shutdown reply).
    pending_done_waiters: HashMap<String, oneshot::Sender<()>>,
    bash_activity_waiters: HashMap<String, oneshot::Sender<Value>>,
    /// Resolvers for out-of-band `factory_activity` done events (the
    /// factory bridge's lane; ids never collide with cell requests).
    factory_activity_waiters: HashMap<String, oneshot::Sender<Value>>,
    /// Resolvers for out-of-band `mcp_status` done events (the MCP
    /// status lane; ids never collide with cell requests — the eager
    /// settle and the connections view ride it, and a slow server must
    /// never hold the execution queue a python cell needs).
    mcp_status_waiters: HashMap<String, oneshot::Sender<Value>>,
    host_inflight: Vec<tokio::task::JoinHandle<()>>,
    /// Every physically running request, oldest first. More than one only
    /// when user cells run beside backgrounded (detached) ones.
    active_executions: Vec<Arc<ActiveExecution>>,
}

struct ChildHandle {
    pid: i32,
    stdin: Arc<tokio::sync::Mutex<Option<tokio::process::ChildStdin>>>,
    exit_rx: tokio::sync::watch::Receiver<Option<ExitInfo>>,
}

/// The RLM kernel manager: owns one `python -m rlm.repl` subprocess and the
/// JSON-lines protocol v3 conversation with it.
#[derive(Clone)]
pub struct ReplKernelManager {
    pub(crate) inner: Arc<Inner>,
}

impl std::fmt::Debug for ReplKernelManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReplKernelManager")
            .field("running", &self.is_running())
            .field("defunct", &self.is_defunct())
            .field("owner_session_id", &self.owner_session_id())
            .finish()
    }
}

pub(crate) struct Inner {
    options: KernelManagerOptions,
    freshness_stat_probe: std::sync::atomic::AtomicBool,
    resolved_python: Mutex<Option<std::path::PathBuf>>,
    guarded: Mutex<Guarded>,
    child: Mutex<Option<ChildHandle>>,
    busy_notify: Notify,
    /// Serializes `execute()` calls. A call that detached has released it, so
    /// a user cell can run beside the backgrounded one.
    execution_queue: tokio::sync::Mutex<()>,
    shutdown_memo: Mutex<Option<Arc<MemoSlot>>>,
    rebootstrap_memo: Mutex<Option<Arc<MemoSlot>>>,
    flush_memo: Mutex<Option<Arc<MemoSlot>>>,
    snapshot_timer: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// Serializes snapshot MAC sidecar writes (read payload + write sidecar
    /// under one lock) so two overlapping captures can never leave a sidecar
    /// describing bytes a later commit already replaced.
    snapshot_mac_lock: Arc<tokio::sync::Mutex<()>>,
    /// A capture that failed stays owed (the usual cause is a detached
    /// cell holding the kernel): the cell's settle (any status, kernel
    /// alive) retries it, so the last settled namespace cannot stay
    /// unsnapshotted behind a backgrounded cell.
    snapshot_owed: std::sync::atomic::AtomicBool,
    /// Set only when a local capture succeeded on disk but its MAC sidecar
    /// commit failed; cleared once a MAC commit succeeds. Prevents a failed
    /// capture request from making dispose sign an existing refused snapshot.
    snapshot_mac_owed: std::sync::atomic::AtomicBool,
    stderr_closed: Notify,
    stderr_closed_flag: AtomicBool,
    /// File receiving pre-ready kernel stderr, with its remaining write budget.
    stderr_log: Mutex<Option<Arc<Mutex<StderrLog>>>>,
    /// The session-scoped count of detached cells awaiting their terminal
    /// admission; the session provisioner shares its own counter with every
    /// manager it creates, and a directly constructed manager owns a
    /// private default.
    pending_detached_completions: Arc<crate::kernel::shared::PendingDetachedCompletions>,
    /// This manager retired its kernel because a cell ignored its stop
    /// interrupt: the provisioner turns the flag into the next foreground
    /// result's kernel-restart note when it revives a replacement.
    retired_for_ignored_interrupt: AtomicBool,
}

struct StderrLog {
    file: std::fs::File,
    budget: u64,
}

impl Guarded {
    /// Whether `execution` is one of the physically running requests.
    fn holds(&self, execution: &Arc<ActiveExecution>) -> bool {
        self.active_executions
            .iter()
            .any(|active| Arc::ptr_eq(active, execution))
    }

    /// The running request that owns protocol id `id`.
    fn active_execution(&self, id: &str) -> Option<Arc<ActiveExecution>> {
        self.active_executions
            .iter()
            .find(|active| active.request_id == id)
            .cloned()
    }
}

impl Inner {
    /// Fire the stop of every running execution `filter` selects, returning
    /// the executions it stopped.
    fn stop_active_executions(
        &self,
        filter: impl Fn(&ActiveExecution) -> bool,
    ) -> Vec<Arc<ActiveExecution>> {
        let executions: Vec<_> = lock(&self.guarded)
            .active_executions
            .iter()
            .filter(|execution| filter(execution))
            .cloned()
            .collect();
        for execution in &executions {
            execution.stop_signal.abort();
        }
        executions
    }

    /// Whether a detached (backgrounded) execution is physically active:
    /// internal ops queued behind it cannot run until the cell settles.
    pub(crate) fn has_detached_active_execution(&self) -> bool {
        lock(&self.guarded)
            .active_executions
            .iter()
            .any(|execution| execution.detached.load(Ordering::SeqCst))
    }

    /// Fire the embedding's background-work settlement notice: the settlement is already recorded,
    /// so a host-callback panic neither breaks the kernel event path nor aborts the teardown.
    pub(crate) fn notify_background_work_settled(&self) {
        let Some(callback) = self.options.on_background_work_settled.clone() else {
            return;
        };
        if let Err(panic) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| callback())) {
            let reason = panic
                .downcast_ref::<&str>()
                .map(|message| (*message).to_string())
                .or_else(|| panic.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "unknown panic".to_string());
            self.append_diagnostic(&format!(
                "background work settled callback failed: {reason}"
            ));
        }
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        // Synchronous best-effort cleanup.
        self.supersede_protocol_repair();
        lock(&self.guarded).lifecycle.transition(Lifecycle::Defunct);
        live_kernels::remove_inner(self);
        self.cleanup_resources(Signal::Kill);
    }
}

// The manager's sections live in child modules; all sections operate on the
// same [`Inner`] state defined here, so private fields stay in this module.
mod delegations;
mod events;
mod execution;
mod host_requests;
mod lifecycle;
mod repair;
mod requests;
mod snapshot;
mod startup;
mod teardown;

use lifecycle::{KernelLifecycle, Lifecycle, Starting};
use requests::{append_truncated, describe_failure, HeadTailBuffer, Signal};

// Public API

impl ReplKernelManager {
    #[must_use]
    pub fn new(options: KernelManagerOptions) -> Self {
        let pending_detached_completions = options
            .pending_detached_completions
            .clone()
            .unwrap_or_else(|| {
                Arc::new(crate::kernel::shared::PendingDetachedCompletions::default())
            });
        let inner = Arc::new(Inner {
            options,
            freshness_stat_probe: std::sync::atomic::AtomicBool::new(false),
            resolved_python: Mutex::new(None),
            guarded: Mutex::new(Guarded {
                lifecycle: KernelLifecycle::new(),
                pending_rebootstrap: false,
                pending_restore: false,
                completed_executions: 0,
                user_executions: 0,
                restore_incomplete: false,
                restore_failure: None,
                restore_boot_hold: None,
                restored_manifest_stat: None,
                restored_namespace_skip: None,
                capture_freshness: None,
                freshness_epoch: 0,
                capture_sequence: 0,
                pending_background_output: String::new(),
                pending_background_output_chars: 0,
                pending_background_output_truncated: false,
                flushing_snapshot_for_dispose: false,
                protocol_repair: None,
                kernel_stderr: String::new(),
                background_bash_handles: HashMap::new(),
                handled_host_request_ids: (HashSet::new(), VecDeque::new()),
                late_handlers: VecDeque::new(),
                pending_done_waiters: HashMap::new(),
                bash_activity_waiters: HashMap::new(),
                factory_activity_waiters: HashMap::new(),
                mcp_status_waiters: HashMap::new(),
                host_inflight: Vec::new(),
                active_executions: Vec::new(),
            }),
            child: Mutex::new(None),
            busy_notify: Notify::new(),
            execution_queue: tokio::sync::Mutex::new(()),
            shutdown_memo: Mutex::new(None),
            rebootstrap_memo: Mutex::new(None),
            flush_memo: Mutex::new(None),
            snapshot_timer: Mutex::new(None),
            snapshot_mac_lock: Arc::new(tokio::sync::Mutex::new(())),
            snapshot_owed: std::sync::atomic::AtomicBool::new(false),
            snapshot_mac_owed: std::sync::atomic::AtomicBool::new(false),
            stderr_closed: Notify::new(),
            stderr_closed_flag: AtomicBool::new(false),
            stderr_log: Mutex::new(None),
            pending_detached_completions,
            retired_for_ignored_interrupt: AtomicBool::new(false),
        });
        Self { inner }
    }

    #[must_use]
    pub fn owner_session_id(&self) -> Option<&str> {
        self.inner.options.session_id.as_deref()
    }

    /// Whether any background `bash()` handle is live: the `> 0` form of
    /// [`Self::background_bash_handle_count`], read by the CLI's inline
    /// factory children's `factory_task_busy` through
    /// `SessionEngine::has_background_bash`.
    #[must_use]
    pub fn has_background_work(&self) -> bool {
        self.background_bash_handle_count() > 0
    }

    /// The number of detached cells whose terminal outcome is not yet
    /// admitted (the count is released only after the terminal sink call):
    /// a cell stays outstanding until its notice lands, not just until the
    /// physical execution clears. Shared with the session provisioner, so a
    /// replacement manager cannot hide an older pending notice.
    #[must_use]
    pub fn pending_detached_completions(&self) -> usize {
        self.inner.pending_detached_completions.count()
    }

    /// Stop the kernel's current USER executions out-of-band (attached and
    /// detached): an interrupt now; when the interrupt is ignored, an
    /// attached cell is force-aborted and a detached one retires the
    /// kernel. `false` when no user execution is active —
    /// internal ops (bootstrap, restore, snapshot) are never targeted.
    #[must_use]
    pub fn abort_user_execution(&self) -> bool {
        !self
            .inner
            .stop_active_executions(|execution| !execution.opts.internal)
            .is_empty()
    }

    /// Stop only detached (backgrounded) executions — the scoped idle
    /// cancel's target; attached work is never touched. `false` when no
    /// detached execution is running.
    #[must_use]
    pub fn abort_detached_execution(&self) -> bool {
        !self
            .inner
            .stop_active_executions(|execution| execution.detached.load(Ordering::SeqCst))
            .is_empty()
    }

    /// Stop the detached (backgrounded) execution `request_id` and wait
    /// until it settled or its kernel was retired for ignoring the
    /// interrupt. `false` when no detached execution with that id is running.
    pub async fn stop_detached_execution(&self, request_id: &str) -> bool {
        let stopped = self.inner.stop_active_executions(|execution| {
            execution.request_id == request_id && execution.detached.load(Ordering::SeqCst)
        });
        for execution in &stopped {
            // The execution holds the sender, so the wait cannot fail.
            let _ = execution
                .settled_tx
                .subscribe()
                .wait_for(|settled| *settled)
                .await;
        }
        !stopped.is_empty()
    }

    /// The number of live background `bash()` handles (the count behind
    /// [`Self::has_background_work`], read by the quiescence observation).
    #[must_use]
    pub fn background_bash_handle_count(&self) -> usize {
        lock(&self.inner.guarded).background_bash_handles.len()
    }

    #[must_use]
    pub fn pending_awaited_bash_snapshots(&self) -> usize {
        lock(&self.inner.guarded)
            .background_bash_handles
            .values()
            .filter(|activity| activity.awaited_snapshot)
            .count()
    }

    pub async fn kill_awaited_bash_snapshots(&self) -> usize {
        let activity_ids: Vec<String> = lock(&self.inner.guarded)
            .background_bash_handles
            .iter()
            .filter(|(_, activity)| activity.awaited_snapshot)
            .map(|(id, _)| id.clone())
            .collect();
        let mut killed = 0;
        for activity_id in activity_ids {
            if self
                .bash_activity("kill", Some(&activity_id), 0)
                .await
                .is_ok()
            {
                killed += 1;
            }
        }
        killed
    }

    /// Process id of the spawned kernel child, when present. Used by tests and
    /// orphan bookkeeping.
    #[must_use]
    pub fn process_id(&self) -> Option<i32> {
        lock(&self.inner.child).as_ref().map(|c| c.pid)
    }

    #[must_use]
    pub fn is_running(&self) -> bool {
        lock(&self.inner.guarded).lifecycle.is_running()
    }

    /// The kernel died or was torn down (or a graceful shutdown is under way): only a
    /// fresh manager can serve again.
    #[must_use]
    pub fn is_defunct(&self) -> bool {
        match lock(&self.inner.guarded).lifecycle.current() {
            Lifecycle::ShuttingDown { .. } | Lifecycle::Defunct => true,
            Lifecycle::Idle
            | Lifecycle::Starting(_)
            | Lifecycle::Running
            | Lifecycle::Discarding => false,
        }
    }

    /// Whether this manager's kernel was retired because its cell ignored
    /// a stop interrupt: the provisioner's revival reads it so the next
    /// foreground result carries the kernel-restart note.
    #[must_use]
    pub fn retired_for_ignored_interrupt(&self) -> bool {
        self.inner
            .retired_for_ignored_interrupt
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Diagnostics tail (kernel stderr, at most the last 8 KiB).
    #[must_use]
    pub fn kernel_stderr(&self) -> String {
        lock(&self.inner.guarded).kernel_stderr.clone()
    }

    /// Start the kernel, memoizing concurrent callers onto one startup.
    /// An aborted signal abandons the wait without stopping the underlying startup.
    ///
    /// # Errors
    ///
    /// Returns an error when the abort signal fires or the kernel fails to spawn or bootstrap.
    pub async fn start(&self, options: KernelStartOptions) -> anyhow::Result<()> {
        if let Some(signal) = &options.signal {
            if signal.is_aborted() {
                return Err(anyhow!("Kernel startup aborted"));
            }
        }
        // The guard is strictly scoped: a conditionally dropped non-Send
        // MutexGuard would make the whole future non-Send.
        let (slot, owner) = {
            let mut g = lock(&self.inner.guarded);
            match g.lifecycle.current() {
                Lifecycle::Starting(Starting {
                    start: Some(slot), ..
                }) => (slot.clone(), false),
                Lifecycle::Idle => {
                    let slot = MemoSlot::new();
                    g.lifecycle.transition(Lifecycle::starting(slot.clone()));
                    (slot, true)
                }
                Lifecycle::Starting(Starting { start: None, .. })
                | Lifecycle::Running
                | Lifecycle::ShuttingDown { .. }
                | Lifecycle::Discarding
                | Lifecycle::Defunct => return Ok(()),
            }
        };
        if !owner {
            return slot
                .wait_or_abort(options.signal.as_ref(), "Kernel startup aborted")
                .await;
        }
        // Owner: run the startup to completion in a task so the caller\'s abort
        // signal can abandon the wait without killing the kernel for others.
        let inner = self.inner.clone();
        let run_slot = slot.clone();
        let wait_signal = options.signal.clone();
        let task = tokio::spawn(async move { inner.run_start(&options, &run_slot).await });
        match wait_signal.as_ref() {
            None => match task.await {
                Ok(result) => result,
                Err(join_error) => {
                    slot.finish(Some(anyhow!("{join_error}")));
                    Err(anyhow!("{join_error}"))
                }
            },
            Some(signal) => {
                let wait = slot.wait();
                tokio::select! {
                    r = wait => {
                        // Join the task to keep it observable; its result is already in the slot.
                        let _ = task.await;
                        r
                    }
                    () = signal.cancelled() => {
                        // The startup keeps running for other callers.
                        Err(anyhow!("Kernel startup aborted"))
                    }
                }
            }
        }
    }

    /// Execute one cell. Refreshes the on-disk snapshot after real work so a later resume (or a
    /// crash before graceful shutdown) revives namespace.
    ///
    /// # Errors
    ///
    /// Returns an error when the in-flight protocol repair fails or the enqueued execution fails.
    pub async fn execute(&self, code: &str, opts: ExecuteOptions) -> anyhow::Result<ExecuteResult> {
        self.execute_bounded(code, opts, /*execution_timeout_ms*/ None)
            .await
    }

    /// The bounded entry onto the shared execute path: the provisioner's
    /// runtime bootstrap passes its bound, so a lost bootstrap frame fails
    /// the boot loudly instead of parking it forever.
    ///
    /// # Errors
    ///
    /// Returns an error when the in-flight protocol repair fails, or when the
    /// enqueued execution fails (kernel error, timeout, or aborted request).
    pub(crate) async fn execute_bounded(
        &self,
        code: &str,
        opts: ExecuteOptions,
        execution_timeout_ms: Option<u64>,
    ) -> anyhow::Result<ExecuteResult> {
        self.wait_for_protocol_repair(opts.signal.as_ref()).await?;
        let result = self
            .enqueue_execute(code, opts, execution_timeout_ms)
            .await?;
        // An ok cell that settled committed its namespace changes: refresh
        // the snapshot, or a crash would revive a namespace missing the cell.
        // A detached call's cell is still running: its continuation schedules
        // the snapshot at its own settlement.
        if result.result.status == ExecuteStatus::Ok && result.result.detached.is_none() {
            self.schedule_snapshot();
        }
        Ok(result.result)
    }

    /// Queue and run a cell, serializing against all other executions.
    async fn enqueue_execute(
        &self,
        code: &str,
        opts: ExecuteOptions,
        execution_timeout_ms: Option<u64>,
    ) -> anyhow::Result<InternalExecuteResult> {
        self.enqueue_request(
            Request::Execute {
                code: code.to_string(),
                runtime_bootstrap: opts.runtime_bootstrap,
            },
            opts,
            execution_timeout_ms,
        )
        .await
    }

    /// Inspect or stop a kernel-owned bash handle without waiting behind a cell.
    /// Does not boot an idle kernel. The caller scopes this manager to its session.
    ///
    /// # Errors
    ///
    /// Returns an error when the kernel is not running, or the request to the kernel fails.
    pub async fn bash_activity(
        &self,
        action: &str,
        activity_id: Option<&str>,
        lines: usize,
    ) -> anyhow::Result<Value> {
        if !self.is_running() {
            return Err(anyhow!("Kernel is not running"));
        }
        // The runtime's pre-validation answers with a protocol error that carries no request id;
        // mirror the contract locally and fail fast.
        if !matches!(action, "list" | "tail" | "kill") {
            return Err(anyhow!("unknown bash activity action"));
        }
        let requires_id = action != "list" && activity_id.map_or("", str::trim).is_empty();
        if requires_id {
            return Err(anyhow!(
                "bash activity tail/kill requires string activityId"
            ));
        }
        if action == "tail" && !(1..=200).contains(&lines) {
            return Err(anyhow!("lines must be an integer between 1 and 200"));
        }
        let request_id = uuid::Uuid::new_v4().to_string();
        let (tx, rx) = oneshot::channel();
        lock(&self.inner.guarded)
            .bash_activity_waiters
            .insert(request_id.clone(), tx);
        let frame = json!({"type": "bash_activity", "id": request_id, "action": action,
                           "activityId": activity_id, "lines": lines});
        if let Err(error) = self.inner.write_line(&frame).await {
            lock(&self.inner.guarded)
                .bash_activity_waiters
                .remove(&request_id);
            return Err(error);
        }
        let Ok(Ok(fields)) = tokio::time::timeout(Duration::from_secs(3), rx).await else {
            lock(&self.inner.guarded)
                .bash_activity_waiters
                .remove(&request_id);
            return Err(anyhow!("Kernel bash activity request did not settle"));
        };
        if fields.get("status").and_then(Value::as_str) != Some("ok") {
            return Err(anyhow!(
                "{}",
                fields
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("Kernel bash activity failed")
            ));
        }
        Ok(fields)
    }

    /// Run one out-of-band `factory_activity` request against the kernel's
    /// factory executor: the `/factory` view's bridge lane. Like
    /// [`Self::bash_activity`] this bypasses the cell FIFO (a running turn
    /// must never delay the live view) and never boots an idle kernel.
    ///
    /// `action` is one of `graph`/`status`/`watch`/`run`/`stop`/`resume`/
    /// `library` (the machine library's list/graph reads), `node` (one run
    /// state's detail) and `peek` (the all-session overview's arming-free
    /// live list, which takes no target); `run_id`/`spec_id` carry the
    /// target, `selector` picks a node's `(entry, instance)`, and
    /// `timeout_ms` bounds a watch.
    /// The kernel owns the run registry, so the reply is the kernel's
    /// result payload verbatim.
    ///
    /// # Errors
    ///
    /// Returns an error when the kernel is not running, the action or
    /// arguments are invalid, or the request does not settle inside its
    /// per-action bound (a watch gets its own timeout plus a margin; every
    /// other action gets a fixed settle bound).
    pub async fn factory_activity(
        &self,
        action: &str,
        run_id: Option<&str>,
        spec_id: Option<&str>,
        timeout_ms: Option<u64>,
        selector: Option<(u64, u64)>,
    ) -> anyhow::Result<Value> {
        if !self.is_running() {
            return Err(anyhow!("Kernel is not running"));
        }
        if !FACTORY_ACTIVITY_ACTIONS.contains(&action) {
            return Err(anyhow!("unknown factory activity action"));
        }
        let timeout_ms = timeout_ms.unwrap_or(0).min(FACTIVITY_WATCH_TIMEOUT_MS_CAP);
        let request_id = uuid::Uuid::new_v4().to_string();
        let (tx, rx) = oneshot::channel();
        lock(&self.inner.guarded)
            .factory_activity_waiters
            .insert(request_id.clone(), tx);
        let frame = json!({
            "type": "factory_activity",
            "id": request_id,
            "action": action,
            "runId": run_id,
            "specId": spec_id,
            "timeoutMs": timeout_ms,
            "entry": selector.map(|(entry, _)| entry),
            "instance": selector.map(|(_, instance)| instance),
        });
        if let Err(error) = self.inner.write_line(&frame).await {
            lock(&self.inner.guarded)
                .factory_activity_waiters
                .remove(&request_id);
            return Err(error);
        }
        // The bound: a watch waits at most its declared timeout, so the
        // margin covers the executor's own settle work; every other action
        // settles inside a fixed window (run/stop/resume issue child
        // requests through the supervisor, which stay well under it).
        let bound_ms = FACTIVITY_SETTLE_TIMEOUT_MS
            + if action == "watch" {
                timeout_ms + FACTIVITY_SETTLE_TIMEOUT_MS
            } else {
                0
            };
        let Ok(Ok(mut fields)) = tokio::time::timeout(Duration::from_millis(bound_ms), rx).await
        else {
            lock(&self.inner.guarded)
                .factory_activity_waiters
                .remove(&request_id);
            return Err(anyhow!("Kernel factory activity request did not settle"));
        };
        if let Some(object) = fields.as_object_mut() {
            object.remove("event");
            object.remove("id");
        }
        if fields.get("status").and_then(Value::as_str) != Some("ok") {
            return Err(anyhow!(
                "{}",
                fields
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("Kernel factory activity failed")
            ));
        }
        fields
            .as_object_mut()
            .and_then(|object| object.remove("result"))
            .ok_or_else(|| anyhow!("Kernel factory activity reply carried no result"))
    }

    // -------------------------------------------------------- state ops API

    /// Serialize the user namespace to disk (best-effort, per-variable).
    /// `None` when the kernel isn\'t running or no snapshot target was
    /// configured. Never fails on kernel errors; they land in diagnostics.
    pub async fn snapshot_state(&self) -> Option<SnapshotResult> {
        self.capture_snapshot(None, false).await
    }

    /// Persist the namespace, then remove variables above the per-variable cap.
    pub async fn prune_oversized_variables(&self) -> Option<SnapshotResult> {
        self.capture_snapshot(Some(SNAPSHOT_EXECUTION_TIMEOUT_MS), true)
            .await
    }

    /// Revive a previously snapshotted namespace into the kernel. Call right after `start()` and
    /// before the runtime bootstrap, which then refreshes live handles.
    pub async fn restore_state(&self) -> Option<RestoreResult> {
        self.perform_restore(false).await
    }

    /// Arm the one-shot post-restore snapshot skip (see `RestoredNamespaceSkip`);
    /// call after the bootstrap succeeds. No-op when no non-repair restore was attempted.
    pub fn mark_restored_namespace_fresh(&self) {
        self.inner.mark_restored_namespace_fresh();
    }

    /// The host-side failure of the last restore attempt (an authentication
    /// refusal, a staging deferral, or a runtime load failure), if one
    /// happened: `None` while the saved namespace is intact.
    #[must_use]
    pub fn restore_failure(&self) -> Option<String> {
        self.inner.restore_failure()
    }

    /// Live user-defined top-level names, or `None` if the kernel isn\'t running.
    pub async fn list_namespace_names(&self, signal: Option<AbortSignal>) -> Option<Vec<String>> {
        if !self.is_running() {
            return None;
        }
        let opts = ExecuteOptions {
            internal: true,
            signal,
            ..ExecuteOptions::default()
        };
        match self.enqueue_request(Request::ListNames, opts, None).await {
            Ok(r) if r.result.status == ExecuteStatus::Ok => {
                let names = r
                    .done_fields
                    .as_ref()
                    .and_then(|fields| fields.get("names"))
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                Some(names)
            }
            Ok(r) => {
                self.inner.append_diagnostic(&format!(
                    "namespace listing failed: {}",
                    describe_failure(&r.result)
                ));
                None
            }
            Err(error) => {
                self.inner
                    .append_diagnostic(&format!("namespace listing error: {error:#}"));
                None
            }
        }
    }

    /// Per-server MCP tool listing (the runtime `mcp_status` request): one entry per requested
    /// server or the error string when that server failed or timed out. `None` when the kernel
    /// isn't running.
    ///
    /// The listing opens each not-yet-connected server (bounded by
    /// `per_server_timeout_ms`), so the call can take seconds; callers
    /// bound it with their own deadline.
    ///
    /// The request rides the dedicated MCP status lane (the eager
    /// background settle and the connections view are its callers): the
    /// done event settles by request id, so the listing NEVER occupies
    /// the manager's execution queue — a slow or unreachable server
    /// would otherwise park the user's first python cell behind its
    /// handshake for up to the per-server timeout (the pre-bar review's
    /// finding). The kernel runtime's own dedicated lane keeps its
    /// serve loop free the same way, and the registry's per-server locks
    /// still join an early user call onto the same in-flight open.
    pub async fn mcp_tool_listing(
        &self,
        servers: &[String],
        per_server_timeout_ms: u64,
    ) -> Option<Vec<Value>> {
        if !self.is_running() {
            return None;
        }
        if servers.is_empty() {
            return Some(Vec::new());
        }
        let request_id = uuid::Uuid::new_v4().to_string();
        let (tx, rx) = oneshot::channel();
        lock(&self.inner.guarded)
            .mcp_status_waiters
            .insert(request_id.clone(), tx);
        let frame = json!({
            "type": "mcp_status",
            "id": request_id,
            "servers": servers,
            "timeout_ms": per_server_timeout_ms,
        });
        if let Err(error) = self.inner.write_line(&frame).await {
            lock(&self.inner.guarded)
                .mcp_status_waiters
                .remove(&request_id);
            self.inner
                .append_diagnostic(&format!("mcp tool listing error: {error:#}"));
            return None;
        }
        // The kernel lists every server concurrently, each bounded by the
        // per-server timeout, so the settle bound is one timeout plus the
        // serve work's margin — a wedged reply never hangs the caller.
        let bound_ms = per_server_timeout_ms.saturating_add(MCP_STATUS_SETTLE_MARGIN_MS);
        let Ok(Ok(fields)) = tokio::time::timeout(Duration::from_millis(bound_ms), rx).await else {
            lock(&self.inner.guarded)
                .mcp_status_waiters
                .remove(&request_id);
            self.inner
                .append_diagnostic("mcp tool listing did not settle inside the per-server bound");
            return None;
        };
        match fields.get("status").and_then(Value::as_str) {
            Some("ok") => {
                let connections = fields.get("connections").and_then(Value::as_array).cloned();
                Some(connections.unwrap_or_default())
            }
            status => {
                self.inner.append_diagnostic(&format!(
                    "mcp tool listing failed: {}",
                    status.unwrap_or("unset status")
                ));
                None
            }
        }
    }

    /// Resolves `true` when this call performed the cleanup (false: a
    /// concurrent teardown won; a joiner\'s options are ignored).
    ///
    /// # Errors
    ///
    /// Never returns `Err`: a failed teardown task is swallowed and reported as `Ok(false)`.
    pub async fn shutdown(&self, opts: KernelShutdownOptions) -> anyhow::Result<bool> {
        let existing = lock(&self.inner.shutdown_memo).as_ref().cloned();
        if let Some(existing) = existing {
            let _ = existing.wait().await;
            return Ok(false);
        }
        let slot = {
            let mut memo = lock(&self.inner.shutdown_memo);
            let slot = MemoSlot::new();
            *memo = Some(slot.clone());
            slot
        };
        self.supersede_protocol_repair();
        let inner = self.inner.clone();
        let result = tokio::spawn(async move {
            let performed = inner.perform_shutdown(opts).await;
            slot.finish(None);
            let mut memo = lock(&inner.shutdown_memo);
            if matches!(memo.as_ref(), Some(current) if Arc::ptr_eq(current, &slot)) {
                *memo = None;
            }
            performed
        })
        .await
        .unwrap_or(false);
        Ok(result)
    }

    pub fn kill(&self) {
        self.supersede_protocol_repair();
        lock(&self.inner.guarded)
            .lifecycle
            .transition(Lifecycle::Defunct);
        live_kernels::remove_inner(&self.inner);
        self.inner.cleanup_resources(Signal::Kill);
    }

    /// Synchronous best-effort cleanup. Safe to call from drop paths.
    pub fn dispose_sync(&self) {
        self.supersede_protocol_repair();
        lock(&self.inner.guarded)
            .lifecycle
            .transition(Lifecycle::Defunct);
        live_kernels::remove_inner(&self.inner);
        self.inner.cleanup_resources(Signal::Term);
    }
}

#[cfg(test)]
mod memo_slot_tests {
    use super::MemoSlot;
    use std::sync::Arc;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn memo_slot_wait_never_loses_wakeup_under_concurrent_finish() {
        for _ in 0..500 {
            let slot = Arc::new(MemoSlot::new());
            let barrier = Arc::new(tokio::sync::Barrier::new(2));

            let waiter_slot = Arc::clone(&slot);
            let waiter_barrier = Arc::clone(&barrier);
            let waiter = tokio::spawn(async move {
                waiter_barrier.wait().await;
                waiter_slot.wait().await
            });

            let notifier_slot = Arc::clone(&slot);
            let notifier_barrier = Arc::clone(&barrier);
            let notifier = tokio::spawn(async move {
                notifier_barrier.wait().await;
                notifier_slot.finish(None);
            });

            let outcome = tokio::time::timeout(std::time::Duration::from_secs(5), async move {
                let (w, n) = tokio::join!(waiter, notifier);
                n.unwrap();
                w.unwrap()
            })
            .await
            .expect("MemoSlot::wait must not lose a concurrent finish wakeup");
            assert!(outcome.is_ok());
        }
    }
}
