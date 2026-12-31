use super::{
    as_reason_array, as_string_array, describe_failure, lock, manifest_stat_of, snapshot_mac, Arc,
    CaptureFreshness, Duration, ExecuteOptions, ExecuteStatus, Inner, Instant, ManifestStat,
    MemoSlot, Request, SnapshotResult, Value, DEFAULT_SNAPSHOT_DEBOUNCE_MS,
    DEFAULT_SNAPSHOT_MAX_BYTES, DEFAULT_SNAPSHOT_MAX_VARIABLE_BYTES, SNAPSHOT_EXECUTION_TIMEOUT_MS,
};

/// The runtime snapshot writer's reason for a name above the per-variable cap: such a skipped name
/// is a live over-cap survivor unless the same capture also pruned it.
const OVER_CAP_SKIP_REASON: &str = "exceeds per-variable snapshot size cap";

/// Bound on the witness stat pair's await: a stalled artifacts filesystem must not wedge a capture;
/// a timed-out stat reads as "not fresh".
const STAT_TIMEOUT: Duration = Duration::from_millis(250);

/// Bound on the capture-side MAC commit (the pinned payload read plus the
/// sidecar publish) and on each task's wait for the MAC lock: a stalled
/// artifacts filesystem must not wedge `capture_snapshot` — and through it
/// the dispose flush — waiting on I/O the snapshot request's own timeout
/// never covered. A timed-out commit leaves the capture un-memoized and
/// owed (the next settled cell retries the sidecar); a stalled holder keeps
/// exactly one pool thread (every later waiter gives up within the bound
/// instead of queueing behind it), and while a task holds the lock the
/// lock order is the write order — a timed-out commit can never overwrite
/// a newer MAC.
const MAC_COMMIT_TIMEOUT: Duration = Duration::from_secs(10);

impl Inner {
    /// Serialize the user namespace to disk (best-effort, per-variable). `None` when the kernel
    /// isn't running or no snapshot target was configured.
    pub(crate) async fn capture_snapshot(
        self: &Arc<Self>,
        execution_timeout_ms: Option<u64>,
        prune_oversized: bool,
    ) -> Option<SnapshotResult> {
        let cfg = self.options.snapshot.clone()?;
        if !lock(&self.guarded).lifecycle.is_running() {
            return None;
        }
        // While the namespace provably cannot have changed, a fresh capture would reproduce the
        // committed payload: skip the kernel request.
        if let Some(fresh) = self.fresh_capture(prune_oversized).await {
            return Some(fresh);
        }
        // The user-settled count and the invalidation epoch the memo may claim, read before the
        // request is queued. Only a user cell settling ahead of this capture can move the count.
        let (user_executions_before, epoch_before) = {
            let g = lock(&self.guarded);
            (g.user_executions, g.freshness_epoch)
        };
        let request = Request::Snapshot {
            path: cfg.path.to_string_lossy().to_string(),
            manifest_path: cfg.manifest_path.to_string_lossy().to_string(),
            max_bytes: cfg.max_bytes.unwrap_or(DEFAULT_SNAPSHOT_MAX_BYTES),
            max_variable_bytes: cfg
                .max_variable_bytes
                .unwrap_or(DEFAULT_SNAPSHOT_MAX_VARIABLE_BYTES),
            prune_oversized,
        };
        let result = self
            .enqueue_request(
                request,
                ExecuteOptions {
                    internal: true,
                    ..ExecuteOptions::default()
                },
                execution_timeout_ms,
            )
            .await;
        match result {
            Ok(r) if r.result.status == ExecuteStatus::Ok => {
                let Some(fields) = &r.done_fields else {
                    self.append_diagnostic("state snapshot failed: no done fields");
                    return None;
                };
                let committed = SnapshotResult {
                    saved: as_string_array(fields, "saved"),
                    skipped: as_reason_array(fields, "skipped"),
                    pruned: {
                        let pruned = as_string_array(fields, "pruned");
                        (!pruned.is_empty()).then_some(pruned)
                    },
                    bytes: fields.get("bytes").and_then(Value::as_u64).unwrap_or(0),
                    path: cfg.path.clone(),
                };
                // The commit sequence: the arm may only run while no LATER capture has committed.
                // Bumped BEFORE the anchor stat so the stat's store can be
                // sequence-guarded (a slower earlier capture can never
                // clobber a newer capture's anchor).
                let capture_sequence = {
                    let mut g = lock(&self.guarded);
                    g.capture_sequence += 1;
                    g.capture_sequence
                };
                // Commit the MAC sidecar before arming the freshness memo so a
                // transient MAC failure leaves the capture un-memoized and owed.
                let mac_stats = self.commit_snapshot_mac(&cfg).await;
                self.record_capture_freshness(
                    &committed,
                    user_executions_before,
                    epoch_before,
                    capture_sequence,
                    mac_stats,
                );
                Some(committed)
            }
            // A failed capture leaves the memo describing the last successful
            // commit — still valid while nothing settled since it.
            Ok(r) => {
                self.append_diagnostic(&format!(
                    "state snapshot {}: {}",
                    if r.result.status == ExecuteStatus::Aborted {
                        "timed out"
                    } else {
                        "failed"
                    },
                    describe_failure(&r.result),
                ));
                None
            }
            Err(error) => {
                self.append_diagnostic(&format!("state snapshot error: {error:#}"));
                // A failed capture stays owed: the next backgrounded cell's
                // settle (any status, kernel alive) retries it. No re-check
                // of the detached cell here: it may settle between the
                // failure and a re-check, which would drop the capture.
                self.snapshot_owed
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                None
            }
        }
    }

    pub(crate) fn is_running_state(&self) -> bool {
        lock(&self.guarded).lifecycle.is_running()
    }

    /// The recurring capture-freshness skip (see `CaptureFreshness`):
    /// `Some(result)` replays the last committed capture.
    async fn fresh_capture(self: &Arc<Self>, prune_oversized: bool) -> Option<SnapshotResult> {
        let (user_executions, memo) = {
            let g = lock(&self.guarded);
            (g.user_executions, g.capture_freshness.clone())
        };
        let memo = memo?;
        if user_executions != memo.user_executions {
            return None;
        }
        // A pruning capture still must run while live over-cap names
        // survive: it removes and discloses them (#227 semantics).
        if prune_oversized && memo.live_over_cap {
            return None;
        }
        let cfg = self.options.snapshot.clone()?;
        let current = stats_after_commit(&self.freshness_stat_probe, &cfg).await;
        // None never matches: a stalled or unavailable filesystem read (or
        // a memo armed without both stats) must not vouch for the payload.
        let (Some(current_payload), Some(current_manifest), Some(current_sidecar)) = current else {
            return None;
        };
        if Some(current_payload) != memo.payload_stat
            || Some(current_manifest) != memo.manifest_stat
            || Some(current_sidecar) != memo.sidecar_stat
        {
            return None;
        }
        // The invalidation epoch and the settle-race guard, read together under ONE lock
        // acquisition: reading both under the settle's acquisition closes the split-lock window.
        {
            let g = lock(&self.guarded);
            if g.freshness_epoch != memo.epoch || g.user_executions != memo.user_executions {
                return None;
            }
        }
        let mut result = memo.result;
        // The pruned names left the live namespace with the commit that
        // pruned them; a fresh prune finds nothing to disclose.
        result.pruned = None;
        Some(result)
    }

    /// Arm the freshness memo with a committed capture: the namespace stays provably unchanged
    /// until the next settled USER execution or an external payload replacement.
    ///
    /// The witness stat pair comes from the MAC commit — the payload stat is
    /// the pinned descriptor's own identity over the exact bytes that were
    /// signed. The memo arms ONLY when the MAC committed with both stats
    /// present and the epoch unmoved: a stalled, failed, or missing MAC never
    /// memoizes, so the next capture retries the sidecar instead of replaying
    /// a payload nothing vouches for.
    fn record_capture_freshness(
        self: &Arc<Self>,
        result: &SnapshotResult,
        user_executions: u64,
        epoch: u64,
        capture_sequence: u64,
        mac_stats: Option<(
            Option<ManifestStat>,
            Option<ManifestStat>,
            Option<ManifestStat>,
        )>,
    ) {
        let live_over_cap = result.skipped.iter().any(|skip| {
            skip.reason == OVER_CAP_SKIP_REASON
                && !result
                    .pruned
                    .as_ref()
                    .is_some_and(|pruned| pruned.contains(&skip.name))
        });
        let mut g = lock(&self.guarded);
        if let Some((payload_stat, manifest_stat, sidecar_stat)) = mac_stats {
            if payload_stat.is_some()
                && manifest_stat.is_some()
                && sidecar_stat.is_some()
                && g.freshness_epoch == epoch
                && g.capture_sequence == capture_sequence
            {
                g.capture_freshness = Some(CaptureFreshness {
                    user_executions,
                    epoch,
                    payload_stat,
                    manifest_stat,
                    sidecar_stat,
                    result: result.clone(),
                    live_over_cap,
                });
            }
        }
        // A missing stat pair or an epoch move never arms and leaves any
        // previous memo untouched: wiping would cost a redundant re-dump.
    }

    /// Commit the MAC sidecar for a just-committed capture (best-effort)
    /// and answer the freshness witness stats: the payload stat comes from
    /// the SAME pinned descriptor whose bytes were MAC'd — never a later
    /// re-open of the writable artifact path — and the manifest stat from
    /// the manifest path. `None` when the MAC could not commit (a
    /// diagnostic is appended; the freshness memo must not arm over a
    /// sidecar-less payload, so the next capture retries).
    async fn commit_snapshot_mac(
        self: &Arc<Self>,
        cfg: &crate::kernel::shared::KernelSnapshotConfig,
    ) -> Option<(
        Option<ManifestStat>,
        Option<ManifestStat>,
        Option<ManifestStat>,
    )> {
        let Some(key_path) = self
            .options
            .snapshot_mac_key
            .clone()
            .or_else(snapshot_mac::default_key_path)
        else {
            self.append_diagnostic(
                "state snapshot mac not written: no agent state directory for the key",
            );
            return None;
        };
        let deadline = tokio::time::Instant::now() + MAC_COMMIT_TIMEOUT;
        let Ok(guard) =
            tokio::time::timeout_at(deadline, Arc::clone(&self.snapshot_mac_lock).lock_owned())
                .await
        else {
            self.append_diagnostic("state snapshot mac write timed out");
            self.mark_snapshot_mac_owed();
            return None;
        };
        let payload_path = cfg.path.clone();
        let manifest_path = cfg.manifest_path.clone();
        let max_payload_bytes = cfg.max_bytes.unwrap_or(DEFAULT_SNAPSHOT_MAX_BYTES);
        let session_id = self.options.session_id.clone().unwrap_or_default();
        let written = tokio::time::timeout_at(
            deadline,
            tokio::task::spawn_blocking(move || {
                let _guard = guard;
                let payload_stat = snapshot_mac::commit_snapshot_mac(
                    &key_path,
                    &session_id,
                    &payload_path,
                    max_payload_bytes,
                )?;
                let manifest_stat = manifest_stat_of(&manifest_path);
                let sidecar_stat = manifest_stat_of(&snapshot_mac::mac_sidecar_path(&payload_path));
                std::io::Result::Ok((payload_stat, manifest_stat, sidecar_stat))
            }),
        )
        .await;
        match written {
            Ok(Ok(Ok((payload_stat, manifest_stat, sidecar_stat)))) => {
                self.snapshot_mac_owed
                    .store(false, std::sync::atomic::Ordering::SeqCst);
                Some((
                    payload_stat.map(|stat| ManifestStat {
                        mtime: stat.modified,
                        size: stat.len,
                    }),
                    manifest_stat,
                    sidecar_stat,
                ))
            }
            Ok(Ok(Err(error))) => {
                self.append_diagnostic(&format!("state snapshot mac write failed: {error}"));
                self.mark_snapshot_mac_owed();
                None
            }
            Ok(Err(error)) => {
                self.append_diagnostic(&format!("state snapshot mac write join failed: {error}"));
                self.mark_snapshot_mac_owed();
                None
            }
            Err(_elapsed) => {
                // The blocking task keeps running (bounded by its own lock
                // wait; see MAC_COMMIT_TIMEOUT for why the lock order is
                // the write order and a timed-out commit cannot overwrite
                // a newer MAC).
                self.append_diagnostic("state snapshot mac write timed out");
                self.mark_snapshot_mac_owed();
                None
            }
        }
    }

    /// A MAC commit that could not finish leaves the payload unsigned:
    /// the capture stays owed so the next settled cell retries the capture
    /// (and with it the sidecar) instead of abandoning it, exactly like a
    /// failed capture request.
    fn mark_snapshot_mac_owed(&self) {
        self.snapshot_owed
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.snapshot_mac_owed
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// One-shot: consumed whether or not it fires. The skip holds only when no execution settled
    /// since the arm AND the manifest stat still matches the one.
    async fn consume_restored_snapshot_skip(self: &Arc<Self>) -> bool {
        let skip = lock(&self.guarded).restored_namespace_skip.take();
        let Some(skip) = skip else {
            return false;
        };
        if lock(&self.guarded).completed_executions != skip.completed_executions {
            return false;
        }
        let Some(cfg) = self.options.snapshot.clone() else {
            return false;
        };
        // Off the executor, like the arming stat in perform_restore.
        let stat = tokio::task::spawn_blocking(move || manifest_stat_of(&cfg.manifest_path))
            .await
            .ok()
            .flatten();
        match (stat, skip.manifest_stat) {
            (Some(current), Some(armed)) => current == armed,
            (None, None) => true,
            _ => false,
        }
    }

    /// Debounced auto-snapshot after a successful execution: a later resume
    /// (or a crash before graceful shutdown) revives the most recent namespace.
    pub(crate) fn schedule_snapshot(self: &Arc<Self>) {
        if self.options.snapshot.is_none() {
            return;
        }
        let debounce = self
            .options
            .snapshot
            .as_ref()
            .and_then(|cfg| cfg.debounce_ms)
            .unwrap_or(DEFAULT_SNAPSHOT_DEBOUNCE_MS);
        let mut timer = lock(&self.snapshot_timer);
        if let Some(existing) = timer.take() {
            existing.abort();
        }
        // Weak so a dropped manager's pending debounce cannot delay the
        // teardown kill (dispose paths flush explicitly before dropping).
        let inner = Arc::downgrade(self);
        *timer = Some(tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(debounce)).await;
            if let Some(inner) = inner.upgrade() {
                // The bootstrap schedules this flush; rewriting the just-restored payload while the
                // namespace is unchanged is the one write that must not happen.
                if inner.consume_restored_snapshot_skip().await {
                    return;
                }
                // The boot that followed a restore owns this window: the +1 is the
                // bootstrap's own settle; a user cell is the +2 that ends the hold.
                let (held, completed) = {
                    let g = lock(&inner.guarded);
                    (g.restore_boot_hold, g.completed_executions)
                };
                if held.is_some_and(|held| completed <= held + 1) {
                    return;
                }
                inner
                    .capture_snapshot(Some(SNAPSHOT_EXECUTION_TIMEOUT_MS), false)
                    .await;
            }
        }));
    }

    /// Concurrent teardowns join one flush: a second flusher would clear the
    /// execution guard mid-snapshot and enqueue a duplicate final snapshot.
    pub(crate) async fn flush_snapshot_for_dispose(self: &Arc<Self>) {
        let slot = {
            let mut memo = lock(&self.flush_memo);
            if let Some(existing) = memo.as_ref() {
                existing.clone()
            } else {
                let slot = MemoSlot::new();
                *memo = Some(slot.clone());
                slot
            }
        };
        let owns = {
            let memo = lock(&self.flush_memo);
            matches!(memo.as_ref(), Some(current) if Arc::ptr_eq(current, &slot))
        };
        if owns {
            self.run_snapshot_flush_for_dispose().await;
            slot.finish(None);
            let mut memo = lock(&self.flush_memo);
            if matches!(memo.as_ref(), Some(current) if Arc::ptr_eq(current, &slot)) {
                *memo = None;
            }
        } else {
            let _ = slot.wait().await;
        }
    }

    async fn run_snapshot_flush_for_dispose(self: &Arc<Self>) {
        if self.options.snapshot.is_none() || !lock(&self.guarded).lifecycle.is_running() {
            return;
        }
        // A kernel that never (fully) restored the saved namespace must not
        // overwrite it: the on-disk snapshot is strictly fresher.
        if lock(&self.guarded).pending_restore || lock(&self.guarded).restore_incomplete {
            return;
        }
        // Block new external executions so none can splice ahead of the final
        // snapshot and stall dispose.
        lock(&self.guarded).flushing_snapshot_for_dispose = true;
        async {
            let running: Vec<String> = lock(&self.guarded)
                .active_executions
                .iter()
                .map(|execution| execution.request_id.clone())
                .collect();
            for id in running {
                let _ = self.interrupt(Some(&id)).await;
            }
            // Wait for the execution queue to drain, bounded by the snapshot
            // execution timeout.
            let deadline = Instant::now() + Duration::from_millis(SNAPSHOT_EXECUTION_TIMEOUT_MS);
            let drained = loop {
                if let Ok(guard) = self.execution_queue.try_lock() {
                    // Release immediately: the snapshot's own request takes the slot next.
                    drop(guard);
                    break true;
                }
                if Instant::now() >= deadline {
                    break false;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            };
            if !drained {
                return;
            }
            self.capture_snapshot(Some(SNAPSHOT_EXECUTION_TIMEOUT_MS), false)
                .await;
            // A capture (or its MAC commit) that stayed owed gets one final
            // bounded sidecar attempt here: the flush is the last writer
            // this session gets, and without it the latest snapshot could
            // stay unsigned through the process exit — a cleared stall
            // lands the sidecar, a live one exits bounded and fail closed.
            if self
                .snapshot_mac_owed
                .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                let cfg = self.options.snapshot.clone();
                if let Some(cfg) = cfg {
                    let _ = self.commit_snapshot_mac(&cfg).await;
                }
            }
        }
        .await;
        // Reset: a superseding start() can revive this kernel for new work.
        lock(&self.guarded).flushing_snapshot_for_dispose = false;
    }
}

/// File-stat identity of a snapshot manifest. Releases the probe claim on any exit path, including
/// a dropped future (see [`stats_after_commit`]).
struct ProbeClaimGuard<'a>(&'a std::sync::atomic::AtomicBool);

impl Drop for ProbeClaimGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, std::sync::atomic::Ordering::Release);
    }
}

/// Stat the committed payload + manifest pair, off the executor and SERIALIZED: a stalled artifacts
/// filesystem must not wedge the capture path. A probe already in flight reads as `(None, None)`,
/// which NEVER matches.
async fn stats_after_commit(
    claim: &std::sync::atomic::AtomicBool,
    cfg: &crate::kernel::shared::KernelSnapshotConfig,
) -> (
    Option<ManifestStat>,
    Option<ManifestStat>,
    Option<ManifestStat>,
) {
    let payload = cfg.path.clone();
    let manifest = cfg.manifest_path.clone();
    let sidecar = snapshot_mac::mac_sidecar_path(&payload);
    // Serialize: a stalled probe keeps exactly one pool task blocked, not
    // one per capture; every other caller reads as no-stats.
    if claim.swap(true, std::sync::atomic::Ordering::AcqRel) {
        return (None, None, None);
    }
    // A drop guard, not a trailing store: the capture future can be dropped at ANY await — a
    // cancelled probe must release the claim or the skip would stay off.
    let _guard = ProbeClaimGuard(claim);
    let probe = tokio::task::spawn_blocking(move || {
        (
            manifest_stat_of(&payload),
            manifest_stat_of(&manifest),
            manifest_stat_of(&sidecar),
        )
    });
    match tokio::time::timeout(STAT_TIMEOUT, probe).await {
        Ok(Ok(triple)) => triple,
        _ => (None, None, None),
    }
}
