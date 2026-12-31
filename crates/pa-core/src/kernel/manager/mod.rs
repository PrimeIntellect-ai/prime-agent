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

/// Which running requests a new request must wait out before it starts.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Admission {
    /// Internal ops and state requests: every running request.
    Exclusive,
    /// A user cell: attached requests only, so it runs beside backgrounded
    /// cells (the kernel refuses it while one runs synchronous code).
    BesideDetached,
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

mod control;
mod delegations;
mod events;
mod execution;
mod host_requests;
mod lifecycle;
mod operations;
mod repair;
mod requests;
mod snapshot;
mod startup;
mod state;
mod teardown;

use lifecycle::{KernelLifecycle, Lifecycle, Starting};
use requests::{append_truncated, describe_failure, HeadTailBuffer, Signal};

#[allow(
    unused_imports,
    reason = "preserve the existing crate-visible manager path"
)]
pub(crate) use state::user_cancel_retirement_error;
pub(crate) use state::{ActiveExecution, Inner, InternalExecuteResult};
use state::{
    CaptureFreshness, ChildHandle, ExecBuffers, ExitInfo, Guarded, ManifestStat, MemoSlot,
    RepairHandle, RepairOwner, RestoredNamespaceSkip, StderrLog,
};
