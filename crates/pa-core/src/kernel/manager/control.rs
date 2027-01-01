use super::{
    anyhow, live_kernels, lock, Arc, AtomicBool, Guarded, HashMap, HashSet, Inner, KernelLifecycle,
    KernelManagerOptions, KernelShutdownOptions, KernelStartOptions, Lifecycle, MemoSlot, Mutex,
    Notify, Ordering, ReplKernelManager, Signal, Starting, VecDeque,
};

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

    /// Promote every live non-persistent kernel `bash()` handle into the
    /// headless/ACP completion hold (used when `SpinAction::EndTurn` force-ends
    /// a polling turn while promising the model that running background work
    /// will wake it when finished).
    #[must_use]
    pub fn mark_background_bash_handles_held(&self) -> usize {
        let mut g = lock(&self.inner.guarded);
        let mut marked = 0;
        for activity in g.background_bash_handles.values_mut() {
            if !activity.awaited_snapshot {
                activity.awaited_snapshot = true;
                marked += 1;
            }
        }
        marked
    }

    pub async fn kill_awaited_bash_snapshots(&self) -> usize {
        let activity_ids: Vec<String> = lock(&self.inner.guarded)
            .background_bash_handles
            .iter()
            .filter(|(_, activity)| activity.awaited_snapshot)
            .map(|(id, _)| id.clone())
            .collect();
        self.kill_bash_activity_ids(activity_ids).await
    }

    pub async fn kill_background_bash_handles(&self) -> usize {
        let activity_ids: Vec<String> = lock(&self.inner.guarded)
            .background_bash_handles
            .keys()
            .cloned()
            .collect();
        self.kill_bash_activity_ids(activity_ids).await
    }

    async fn kill_bash_activity_ids(&self, activity_ids: Vec<String>) -> usize {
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
