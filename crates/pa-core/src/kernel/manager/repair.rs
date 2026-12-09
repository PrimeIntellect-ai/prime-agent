use super::{
    anyhow, live_kernels, lock, AbortSignal, Arc, AtomicBool, ExecuteOptions, ExecuteStatus, Inner,
    KernelStartOptions, Lifecycle, MemoSlot, Ordering, RepairHandle, RepairOwner, Request, Signal,
    REPAIR_STEP_TIMEOUT_MS,
};

impl Inner {
    pub(crate) fn fail_protocol_frame(self: &Arc<Self>, generation: u64, diagnostic: &str) {
        if self.start_stale(generation) {
            return;
        }
        self.append_diagnostic(diagnostic);
        let error = format!("Kernel protocol error: {diagnostic}");
        if let Some(starting) = lock(&self.guarded).lifecycle.starting_mut() {
            starting.protocol_error = Some(error.clone());
            if let Some(tx) = starting.ready_tx.take() {
                let _ = tx.send(Err(anyhow!("{error}")));
            }
        }
        self.reject_active_executions(&error);
        if lock(&self.shutdown_memo).is_some() || !lock(&self.guarded).lifecycle.is_running() {
            return;
        }
        let existing = lock(&self.guarded).protocol_repair.clone();
        if let Some(existing) = existing {
            self.append_diagnostic(
                "replacement kernel corrupted during protocol repair; giving up",
            );
            existing.owner.superseded.store(true, Ordering::SeqCst);
            let snapshot_suspect = lock(&self.guarded).pending_restore;
            self.kill_child_to_idle();
            if snapshot_suspect {
                let mut g = lock(&self.guarded);
                g.pending_restore = false;
                g.restore_incomplete = false;
            }
            return;
        }
        let owner = Arc::new(RepairOwner {
            superseded: AtomicBool::new(false),
        });
        let handle = Arc::new(RepairHandle {
            owner: owner.clone(),
            slot: MemoSlot::new(),
        });
        lock(&self.guarded).protocol_repair = Some(handle.clone());
        let inner = Arc::clone(self);
        tokio::spawn(async move {
            inner.repair_protocol_child(generation, owner.clone()).await;
            let superseded = handle.owner.superseded.load(Ordering::SeqCst);
            let current = lock(&inner.guarded).protocol_repair.clone();
            if matches!(&current, Some(current) if Arc::ptr_eq(&current.owner, &handle.owner))
                && !superseded
            {
                handle.slot.finish(None);
            } else {
                handle
                    .slot
                    .finish(Some(anyhow!("protocol repair superseded")));
            }
            let mut g = lock(&inner.guarded);
            if matches!(&g.protocol_repair, Some(current) if Arc::ptr_eq(&current.owner, &handle.owner))
            {
                g.protocol_repair = None;
            }
        });
    }

    async fn repair_protocol_child(self: &Arc<Self>, generation: u64, owner: Arc<RepairOwner>) {
        if self.start_stale(generation) || lock(&self.guarded).lifecycle.is_shut_down() {
            return;
        }
        self.kill_child_to_idle();

        if let Err(error) = self.do_start(&KernelStartOptions::default()).await {
            self.finish_failed_protocol_repair(&owner, Some(format!("{error:#}")));
            return;
        }
        let generation = self.current_generation();
        if self.start_stale(generation) || !lock(&self.guarded).lifecycle.is_running() {
            self.finish_failed_protocol_repair(&owner, None);
            return;
        }

        let restored = self.perform_restore(true).await;
        if self.start_stale(generation) || !lock(&self.guarded).lifecycle.is_running() {
            self.finish_failed_protocol_repair(&owner, None);
            return;
        }
        if self.options.snapshot.is_some() && restored.is_none() {
            if self.repair_superseded(&owner) {
                return;
            }
            self.append_diagnostic("protocol repair restore failed; discarding replacement kernel");
            self.kill_child_to_idle();
            lock(&self.guarded).pending_restore = false;
            lock(&self.guarded).restore_incomplete = true;
            return;
        }

        let Some(code) = self.options.bootstrap_code.clone() else {
            return;
        };
        let bootstrapped = self.bootstrap_repaired_kernel(&code).await;
        if self.start_stale(generation) || !lock(&self.guarded).lifecycle.is_running() {
            self.finish_failed_protocol_repair(&owner, None);
            return;
        }
        if !bootstrapped {
            if self.repair_superseded(&owner) {
                return;
            }
            self.append_diagnostic(
                "protocol repair bootstrap failed; discarding replacement kernel",
            );
            self.kill_child_to_idle();
        }
    }

    fn repair_superseded(&self, owner: &Arc<RepairOwner>) -> bool {
        if owner.superseded.load(Ordering::SeqCst) {
            return true;
        }
        let current = lock(&self.guarded).protocol_repair.clone();
        !matches!(&current, Some(handle) if Arc::ptr_eq(&handle.owner, owner))
    }

    async fn bootstrap_repaired_kernel(self: &Arc<Self>, code: &str) -> bool {
        let result = Box::pin(self.enqueue_request(
            Request::Execute {
                code: code.to_string(),
                runtime_bootstrap: true,
            },
            ExecuteOptions {
                internal: true,
                protocol_repair: true,
                runtime_bootstrap: true,
                ..ExecuteOptions::default()
            },
            Some(REPAIR_STEP_TIMEOUT_MS),
        ))
        .await;
        match result {
            Ok(r) if r.result.status == ExecuteStatus::Ok => {
                lock(&self.guarded).pending_rebootstrap = false;
                true
            }
            Ok(r) => {
                let detail = r.result.error.as_ref().map_or_else(
                    || r.result.stderr.trim_end().to_string(),
                    |e| e.evalue.clone(),
                );
                self.append_diagnostic(&format!("protocol repair bootstrap failed: {detail}"));
                false
            }
            Err(error) => {
                self.append_diagnostic(&format!("protocol repair bootstrap error: {error:#}"));
                false
            }
        }
    }

    pub(crate) async fn ensure_kernel_rebootstrapped(
        self: &Arc<Self>,
        signal: Option<&AbortSignal>,
    ) -> anyhow::Result<()> {
        let code = self.options.bootstrap_code.clone();
        let needs_restore = self.options.snapshot.is_some() && lock(&self.guarded).pending_restore;
        let needs_bootstrap = code.is_some() && lock(&self.guarded).pending_rebootstrap;
        if (!needs_restore && !needs_bootstrap)
            || lock(&self.guarded).protocol_repair.is_some()
            || lock(&self.shutdown_memo).is_some()
            || !lock(&self.guarded).lifecycle.is_running()
        {
            return Ok(());
        }
        let task = {
            let mut memo = lock(&self.rebootstrap_memo);
            if let Some(existing) = memo.as_ref() {
                existing.clone()
            } else {
                let inner = Arc::clone(self);
                let slot = MemoSlot::new();
                let run_slot = slot.clone();
                tokio::spawn(async move {
                    let ok = inner.reprovision_fresh_kernel().await;
                    run_slot.finish(
                        (!ok).then(|| anyhow!("Kernel bootstrap failed after protocol repair")),
                    );
                    *lock(&inner.rebootstrap_memo) = None;
                });
                *memo = Some(slot.clone());
                slot
            }
        };
        match signal {
            None => task.wait().await,
            Some(signal) => {
                if signal.is_aborted() {
                    return Ok(());
                }
                tokio::select! {
                    result = task.wait() => result,
                    () = signal.cancelled() => Ok(()),
                }
            }
        }
    }

    async fn reprovision_fresh_kernel(self: &Arc<Self>) -> bool {
        if self.options.snapshot.is_some() && lock(&self.guarded).pending_restore {
            self.perform_restore(true).await;
            if lock(&self.guarded).protocol_repair.is_some()
                || !lock(&self.guarded).lifecycle.is_running()
            {
                return false;
            }
            lock(&self.guarded).pending_restore = false;
        }
        let Some(code) = self.options.bootstrap_code.clone() else {
            return true;
        };
        if !lock(&self.guarded).pending_rebootstrap {
            return true;
        }
        let ok = self.bootstrap_repaired_kernel(&code).await;
        if !ok && lock(&self.guarded).lifecycle.is_running() {
            self.kill_child_to_idle();
        }
        ok
    }

    fn kill_child_to_idle(self: &Arc<Self>) {
        {
            let mut g = lock(&self.guarded);
            g.pending_rebootstrap = true;
            g.pending_restore = true;
            g.lifecycle.transition(Lifecycle::Discarding);
        }
        live_kernels::remove(self);
        self.cleanup_resources(Signal::Kill);
        lock(&self.guarded).lifecycle.transition(Lifecycle::Idle);
    }

    fn finish_failed_protocol_repair(&self, owner: &Arc<RepairOwner>, error: Option<String>) {
        if let Some(error) = error {
            self.append_diagnostic(&format!("protocol repair start failed: {error}"));
        }
        if owner.superseded.load(Ordering::SeqCst) || !self.repair_owner_is(owner) {
            return;
        }
        let mut g = lock(&self.guarded);
        if g.lifecycle.is_shut_down() {
            g.lifecycle.transition(Lifecycle::Idle);
        }
    }

    fn repair_owner_is(&self, owner: &Arc<RepairOwner>) -> bool {
        let current = lock(&self.guarded).protocol_repair.clone();
        matches!(&current, Some(handle) if Arc::ptr_eq(&handle.owner, owner))
    }

    pub(crate) fn supersede_protocol_repair(&self) {
        if let Some(handle) = &lock(&self.guarded).protocol_repair {
            handle.owner.superseded.store(true, Ordering::SeqCst);
        }
    }

    pub(crate) async fn wait_for_protocol_repair(
        &self,
        signal: Option<&AbortSignal>,
    ) -> anyhow::Result<()> {
        loop {
            let Some(repair) = lock(&self.guarded).protocol_repair.clone() else {
                return Ok(());
            };
            match signal {
                None => repair.slot.wait().await?,
                Some(signal) => {
                    if signal.is_aborted() {
                        return Ok(());
                    }
                    tokio::select! {
                        result = repair.slot.wait() => result?,
                        () = signal.cancelled() => return Ok(()),
                    }
                }
            }
        }
    }
}
