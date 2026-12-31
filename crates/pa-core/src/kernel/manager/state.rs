use super::{
    anyhow, live_kernels, lock, oneshot, AbortSignal, Arc, AtomicBool, ExecuteOptions,
    ExecuteResult, ExecuteStatus, HashMap, HashSet, HeadTailBuffer, Instant, KernelAttachment,
    KernelBashActivity, KernelBashCommands, KernelDiffDisplay, KernelError, KernelLifecycle,
    KernelManagerOptions, KernelSentAgentMessage, LateSentAgentMessageCallback, Lifecycle, Mutex,
    Notify, Ordering, Signal, SnapshotResult, StreamCallback, Value, VecDeque,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ExitInfo {
    pub(super) code: Option<i32>,
    pub(super) signal: Option<i32>,
}

/// Fields of a settled execution shared with the stdout reader task.
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent settlement flags, not a state machine"
)]
#[derive(Default)]
pub(super) struct ExecBuffers {
    pub(super) stdout: HeadTailBuffer,
    pub(super) stderr: HeadTailBuffer,
    pub(super) result: Option<String>,
    pub(super) diffs: Vec<KernelDiffDisplay>,
    pub(super) attachments: Vec<KernelAttachment>,
    pub(super) attachment_oversized: bool,
    pub(super) sent_agent_messages: Vec<KernelSentAgentMessage>,
    pub(super) bash_commands: Option<KernelBashCommands>,
    pub(super) transcript_reads: Vec<Value>,
    pub(super) inbox_messages: Vec<Value>,
    pub(super) background_output: String,
    pub(super) background_output_chars: usize,
    pub(super) background_output_truncated: bool,
    pub(super) error: Option<KernelError>,
    pub(super) status: ExecuteStatus,
    /// The cell called `rlm.end_turn()`; the host-request dispatch marks it.
    pub(super) ended_turn: bool,
    pub(super) done_fields: Option<Value>,
    pub(super) settled: bool,
}

pub(crate) struct ActiveExecution {
    pub(super) request_id: String,
    pub(super) started: Instant,
    pub(super) max_chars: usize,
    pub(super) opts: ExecuteOptions,
    /// Live stdout/stderr callback for the foreground caller; cleared on detach
    /// so a backgrounded cell stops forwarding chunks and releases the caller's
    /// update channel immediately.
    pub(super) on_stream: Mutex<Option<StreamCallback>>,
    /// The call detached from this execution (a wake or the wait budget): its
    /// result now goes to the background-completion sink. A detached cell is
    /// never interrupted by a new cell's reuse wait.
    pub(super) detached: AtomicBool,
    /// The execution-local stop signal: a child of the caller's cancellation
    /// token (or fresh when absent), so a run abort, a manager-targeted user
    /// cancel, and the hard deadline all reach THIS execution's stop path —
    /// and stopping it never cancels the provider run or a later cell.
    pub(super) stop_signal: crate::kernel::cancellation::AbortSignal,
    /// The request runs user-namespace code (an execute — the bootstrap class
    /// included, internal or not): its settle can rebind or mutate names.
    pub(super) namespace_code: bool,
    /// The request replaces the namespace wholesale (a restore).
    pub(super) restores_namespace: bool,
    pub(super) buffers: Mutex<ExecBuffers>,
    pub(super) result_tx: Mutex<Option<oneshot::Sender<anyhow::Result<InternalExecuteResult>>>>,
    /// The execution's terminal watch: `true` once the execution settled,
    /// was rejected by a teardown, or was retired — every watcher
    /// (out-of-band stop, deadline) selects on it so a terminal execution
    /// leaves no task awaiting a signal that will never fire.
    pub(super) settled_tx: tokio::sync::watch::Sender<bool>,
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
fn user_cancel_retirement_error() -> crate::kernel::shared::KernelError {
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
    pub(super) result: ExecuteResult,
    pub(super) done_fields: Option<Value>,
}

impl InternalExecuteResult {
    pub(super) fn aborted(started: Instant) -> Self {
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
    pub(super) fn detached(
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
    pub(super) fn forced_stop(execution: &ActiveExecution) -> Self {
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
pub(super) struct MemoSlot {
    pub(super) done: AtomicBool,
    pub(super) failed: Mutex<Option<String>>,
    pub(super) notify: Notify,
}

impl MemoSlot {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            done: AtomicBool::new(false),
            failed: Mutex::new(None),
            notify: Notify::new(),
        })
    }

    pub(super) fn outcome(&self) -> anyhow::Result<()> {
        match &*lock(&self.failed) {
            Some(err) => Err(anyhow!("{err}")),
            None => Ok(()),
        }
    }

    pub(super) async fn wait(&self) -> anyhow::Result<()> {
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
    pub(super) async fn wait_or_abort(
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

    pub(super) fn finish(&self, error: Option<anyhow::Error>) {
        if let Some(err) = error {
            *lock(&self.failed) = Some(format!("{err:#}"));
        }
        self.done.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }
}

pub(super) struct RepairOwner {
    pub(super) superseded: AtomicBool,
}

pub(super) struct RepairHandle {
    pub(super) owner: Arc<RepairOwner>,
    pub(super) slot: Arc<MemoSlot>,
}

/// File-stat identity of a snapshot manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ManifestStat {
    pub(super) mtime: std::time::SystemTime,
    pub(super) size: u64,
}

/// One-shot post-restore snapshot skip: the debounced auto-snapshot after a
/// bootstrap would rewrite identical content or clobber the payload after a failed restore.
pub(super) struct RestoredNamespaceSkip {
    pub(super) manifest_stat: Option<ManifestStat>,
    pub(super) completed_executions: u64,
}

/// The last committed capture, replayed while the namespace provably cannot
/// have changed: a settled cell is the only path that rebinds namespace objects.
#[derive(Clone)]
pub(super) struct CaptureFreshness {
    /// Settled USER-execution count at the commit; any later user settle
    /// defeats the memo (internal state requests never move it).
    pub(super) user_executions: u64,
    /// The invalidation epoch at the commit: any later bump (a
    /// namespace-code or restore settle, a kernel start) defeats the memo.
    pub(super) epoch: u64,
    /// The payload stat right after the commit — the load-bearing witness:
    /// it fingerprints the file a later restore actually reads.
    pub(super) payload_stat: Option<ManifestStat>,
    /// The manifest stat right after the commit, re-checked at every consult.
    pub(super) manifest_stat: Option<ManifestStat>,
    /// The MAC sidecar stat right after the commit, re-checked at every consult.
    pub(super) sidecar_stat: Option<ManifestStat>,
    /// The committed capture's result, replayed to callers while fresh: a
    /// fresh capture reports the same lists, except the prune, which finds nothing.
    pub(super) result: SnapshotResult,
    /// Live names above the per-variable cap survived the commit: a pruning
    /// capture must still run to remove and disclose them.
    pub(super) live_over_cap: bool,
}

// The mirrored TS API shape is deliberate (the booleans are the product's own surface).
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent kernel bookkeeping fields are not a state machine"
)]
pub(super) struct Guarded {
    pub(super) lifecycle: KernelLifecycle,
    /// A repair discarded its kernel: the next fresh start must re-run the runtime bootstrap.
    pub(super) pending_rebootstrap: bool,
    /// Restore the saved namespace on that fresh start too (false when the
    /// snapshot itself is the declared culprit). A failed non-repair restore re-arms it.
    pub(super) pending_restore: bool,
    /// Settled-execution counter: the post-restore skip arm and the debounced
    /// snapshot compare it to spot a real cell in between.
    pub(super) completed_executions: u64,
    /// Settled USER executions only (internal state requests never touch the
    /// user namespace); the capture-freshness memo compares this counter.
    pub(super) user_executions: u64,
    /// A restore attempt failed or revived only part of the saved namespace;
    /// only a fully-successful restore clears it.
    pub(super) restore_incomplete: bool,
    /// The host-side failure of the last restore attempt (an authentication
    /// refusal, a staging deferral, or a runtime load failure): `None` while
    /// the saved namespace is intact or was never attempted.
    pub(super) restore_failure: Option<String>,
    /// The restore settle's execution count: the debounced auto-snapshot stays suppressed
    /// until a third execution settles, so a near-zero debounce cannot fire before the skip arm.
    pub(super) restore_boot_hold: Option<u64>,
    /// Tri-state manifest stat of the last non-repair restore ATTEMPT:
    /// `None` = no attempt yet, `Some(None)` = manifest was missing at it.
    #[allow(clippy::option_option, reason = "the tri-state is the semantics")]
    pub(super) restored_manifest_stat: Option<Option<ManifestStat>>,
    /// Armed one-shot post-restore snapshot skip (see `RestoredNamespaceSkip`).
    pub(super) restored_namespace_skip: Option<RestoredNamespaceSkip>,
    /// The recurring freshness memo every capture entry consults (see `CaptureFreshness`).
    pub(super) capture_freshness: Option<CaptureFreshness>,
    /// Bumped by every memo invalidation, so an invalidation landing
    /// mid-capture can never be re-described by that capture's post-await arm.
    pub(super) freshness_epoch: u64,
    /// Bumped by every capture COMMIT: a straggling earlier capture's delayed stat
    /// probe could otherwise pair its stale result lists with the newer capture's files.
    pub(super) capture_sequence: u64,
    /// Unattributed stream text that arrived between cells; surfaced on the next execution.
    pub(super) pending_background_output: String,
    pub(super) pending_background_output_chars: usize,
    pub(super) pending_background_output_truncated: bool,
    pub(super) flushing_snapshot_for_dispose: bool,
    pub(super) protocol_repair: Option<Arc<RepairHandle>>,
    pub(super) kernel_stderr: String,
    pub(super) background_bash_handles: HashMap<String, KernelBashActivity>,
    pub(super) handled_host_request_ids: (HashSet<String>, VecDeque<String>),
    /// Late agent-message handlers keyed by request id, insertion-ordered with eviction.
    pub(super) late_handlers: VecDeque<(String, LateSentAgentMessageCallback)>,
    /// Resolvers for done events outside the active execution (the shutdown reply).
    pub(super) pending_done_waiters: HashMap<String, oneshot::Sender<()>>,
    pub(super) bash_activity_waiters: HashMap<String, oneshot::Sender<Value>>,
    /// Resolvers for out-of-band `factory_activity` done events (the
    /// factory bridge's lane; ids never collide with cell requests).
    pub(super) factory_activity_waiters: HashMap<String, oneshot::Sender<Value>>,
    /// Resolvers for out-of-band `mcp_status` done events (the MCP
    /// status lane; ids never collide with cell requests — the eager
    /// settle and the connections view ride it, and a slow server must
    /// never hold the execution queue a python cell needs).
    pub(super) mcp_status_waiters: HashMap<String, oneshot::Sender<Value>>,
    pub(super) host_inflight: Vec<tokio::task::JoinHandle<()>>,
    /// Every physically running request, oldest first. More than one only
    /// when user cells run beside backgrounded (detached) ones.
    pub(super) active_executions: Vec<Arc<ActiveExecution>>,
}

pub(super) struct ChildHandle {
    pub(super) pid: i32,
    pub(super) stdin: Arc<tokio::sync::Mutex<Option<tokio::process::ChildStdin>>>,
    pub(super) exit_rx: tokio::sync::watch::Receiver<Option<ExitInfo>>,
}

pub(crate) struct Inner {
    pub(super) options: KernelManagerOptions,
    pub(super) freshness_stat_probe: std::sync::atomic::AtomicBool,
    pub(super) resolved_python: Mutex<Option<std::path::PathBuf>>,
    pub(super) guarded: Mutex<Guarded>,
    pub(super) child: Mutex<Option<ChildHandle>>,
    pub(super) busy_notify: Notify,
    /// Serializes `execute()` calls. A call that detached has released it, so
    /// a user cell can run beside the backgrounded one.
    pub(super) execution_queue: tokio::sync::Mutex<()>,
    pub(super) shutdown_memo: Mutex<Option<Arc<MemoSlot>>>,
    pub(super) rebootstrap_memo: Mutex<Option<Arc<MemoSlot>>>,
    pub(super) flush_memo: Mutex<Option<Arc<MemoSlot>>>,
    pub(super) snapshot_timer: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// Serializes snapshot MAC sidecar writes (read payload + write sidecar
    /// under one lock) so two overlapping captures can never leave a sidecar
    /// describing bytes a later commit already replaced.
    pub(super) snapshot_mac_lock: Arc<tokio::sync::Mutex<()>>,
    /// A capture that failed stays owed (the usual cause is a detached
    /// cell holding the kernel): the cell's settle (any status, kernel
    /// alive) retries it, so the last settled namespace cannot stay
    /// unsnapshotted behind a backgrounded cell.
    pub(super) snapshot_owed: std::sync::atomic::AtomicBool,
    /// Set only when a local capture succeeded on disk but its MAC sidecar
    /// commit failed; cleared once a MAC commit succeeds. Prevents a failed
    /// capture request from making dispose sign an existing refused snapshot.
    pub(super) snapshot_mac_owed: std::sync::atomic::AtomicBool,
    pub(super) stderr_closed: Notify,
    pub(super) stderr_closed_flag: AtomicBool,
    /// File receiving pre-ready kernel stderr, with its remaining write budget.
    pub(super) stderr_log: Mutex<Option<Arc<Mutex<StderrLog>>>>,
    /// The session-scoped count of detached cells awaiting their terminal
    /// admission; the session provisioner shares its own counter with every
    /// manager it creates, and a directly constructed manager owns a
    /// private default.
    pub(super) pending_detached_completions: Arc<crate::kernel::shared::PendingDetachedCompletions>,
    /// This manager retired its kernel because a cell ignored its stop
    /// interrupt: the provisioner turns the flag into the next foreground
    /// result's kernel-restart note when it revives a replacement.
    pub(super) retired_for_ignored_interrupt: AtomicBool,
}

pub(super) struct StderrLog {
    pub(super) file: std::fs::File,
    pub(super) budget: u64,
}

impl Guarded {
    /// Whether `execution` is one of the physically running requests.
    pub(super) fn holds(&self, execution: &Arc<ActiveExecution>) -> bool {
        self.active_executions
            .iter()
            .any(|active| Arc::ptr_eq(active, execution))
    }

    /// The running request that owns protocol id `id`.
    pub(super) fn active_execution(&self, id: &str) -> Option<Arc<ActiveExecution>> {
        self.active_executions
            .iter()
            .find(|active| active.request_id == id)
            .cloned()
    }
}

impl Inner {
    /// Fire the stop of every running execution `filter` selects, returning
    /// the executions it stopped.
    pub(super) fn stop_active_executions(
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

#[cfg(test)]
mod memo_slot_tests {
    use super::MemoSlot;
    use std::sync::Arc;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn memo_slot_wait_never_loses_wakeup_under_concurrent_finish() {
        for _ in 0..500 {
            let slot = MemoSlot::new();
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
