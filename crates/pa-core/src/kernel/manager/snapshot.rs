//! Snapshot / restore: capture state snapshots from the kernel, restore them,
//! and flush on dispose.

use super::{
    describe_failure, lock, Arc, CaptureFreshness, Duration, ExecuteOptions, ExecuteStatus, Inner,
    Instant, ManifestStat, MemoSlot, Request, RestoreResult, RestoredNamespaceSkip, SnapshotResult,
    SnapshotSkip, Value, DEFAULT_SNAPSHOT_DEBOUNCE_MS, DEFAULT_SNAPSHOT_MAX_BYTES,
    DEFAULT_SNAPSHOT_MAX_VARIABLE_BYTES, REPAIR_STEP_TIMEOUT_MS, RESTORE_EXECUTION_TIMEOUT_MS,
    SNAPSHOT_EXECUTION_TIMEOUT_MS,
};

use crate::kernel::snapshot_mac;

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
                // The MAC anchor: the file identity the kernel's completed
                // capture left at the payload path. The stat runs OFF the
                // executor, bounded, and SINGLE-FLIGHT (a stalled stat keeps
                // exactly one pool thread; every capture that finds the
                // probe in flight records unverified immediately instead of
                // piling another thread onto the stalled filesystem), and a
                // stat that fails or times out records an UNVERIFIED anchor
                // — every later MAC commit (including the dispose flush's
                // owed retry) then refuses to sign until a later capture
                // records a verifiable one, so a failed stat can never open
                // the gate for whatever regular file happens to sit at the
                // path.
                let anchor = if self
                    .anchor_stat_probe
                    .swap(true, std::sync::atomic::Ordering::AcqRel)
                {
                    None
                } else {
                    let payload_path = cfg.path.clone();
                    // The claim transfers INTO the spawned task and releases
                    // only when the stat actually exits: a timeout (or a
                    // dropped capture future) cannot hand the probe to the
                    // next capture while the stalled stat is still running,
                    // so exactly one anchor-stat thread can ever sit on the
                    // stalled filesystem. There is no await between the swap
                    // and the spawn, so the claim cannot be orphaned between
                    // them; if the task never runs, the claim simply stays
                    // held and every later capture records unverified.
                    let probe = AnchorProbeClaim(self.anchor_stat_probe.clone());
                    tokio::time::timeout(
                        MAC_COMMIT_TIMEOUT,
                        tokio::task::spawn_blocking(move || {
                            let _claim = probe;
                            snapshot_mac::payload_identity(&payload_path)
                        }),
                    )
                    .await
                    .ok()
                    .and_then(std::result::Result::ok)
                    .and_then(std::result::Result::ok)
                };
                self.record_capture_anchor(capture_sequence, anchor);
                // The MAC commits BEFORE the freshness memo arms, and the
                // memo's payload witness is the SAME pinned descriptor whose
                // bytes were MAC'd: a transient MAC failure leaves the capture
                // un-memoized (the next snapshot_state() retries it instead of
                // replaying a sidecar-less payload), and a writer swapping the
                // artifact path after the capture cannot get different bytes
                // signed while keeping the memo armed.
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
        let (Some(current_payload), Some(current_manifest)) = current else {
            return None;
        };
        if Some(current_payload) != memo.payload_stat
            || Some(current_manifest) != memo.manifest_stat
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
        mac_stats: Option<(Option<ManifestStat>, Option<ManifestStat>)>,
    ) {
        let live_over_cap = result.skipped.iter().any(|skip| {
            skip.reason == OVER_CAP_SKIP_REASON
                && !result
                    .pruned
                    .as_ref()
                    .is_some_and(|pruned| pruned.contains(&skip.name))
        });
        let mut g = lock(&self.guarded);
        if let Some((payload_stat, manifest_stat)) = mac_stats {
            if payload_stat.is_some()
                && manifest_stat.is_some()
                && g.freshness_epoch == epoch
                && g.capture_sequence == capture_sequence
            {
                g.capture_freshness = Some(CaptureFreshness {
                    user_executions,
                    epoch,
                    payload_stat,
                    manifest_stat,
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
    ) -> Option<(Option<ManifestStat>, Option<ManifestStat>)> {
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
        let payload_path = cfg.path.clone();
        let manifest_path = cfg.manifest_path.clone();
        let max_payload_bytes = cfg.max_bytes.unwrap_or(DEFAULT_SNAPSHOT_MAX_BYTES);
        let session_id = self.options.session_id.clone().unwrap_or_default();
        // The anchor the kernel's last completed capture left: this commit
        // (or the dispose flush's owed retry) signs only those bytes. A
        // capture whose identity stat failed (or no completed capture at
        // all) is UNVERIFIED and signs nothing.
        let anchor = match lock(&self.guarded).captured_payload_identity {
            Some(Some(identity)) => snapshot_mac::MacAnchor::Captured(identity),
            _ => snapshot_mac::MacAnchor::Unverified,
        };
        let inner = Arc::clone(self);
        let written = tokio::time::timeout(
            MAC_COMMIT_TIMEOUT,
            tokio::task::spawn_blocking(move || {
                // One lock across the pinned payload read and the sidecar write: a
                // concurrent capture's replacement can never pair with this
                // capture's older MAC.
                let _guard = inner.acquire_snapshot_mac_lock()?;
                let payload_stat = snapshot_mac::commit_snapshot_mac(
                    &key_path,
                    &session_id,
                    &payload_path,
                    max_payload_bytes,
                    anchor,
                )?;
                let manifest_stat = manifest_stat_of(&manifest_path);
                std::io::Result::Ok((payload_stat, manifest_stat))
            }),
        )
        .await;
        match written {
            Ok(Ok(Ok((payload_stat, manifest_stat)))) => Some((
                payload_stat.map(|stat| ManifestStat {
                    mtime: stat.modified,
                    size: stat.len,
                }),
                manifest_stat,
            )),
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

    /// The restore-side gate: `Ok(bytes)` authenticates and returns the exact
    /// verified payload bytes (the caller stages them for the kernel to
    /// read); `Err(detail)` refuses the load (fail closed) before the kernel
    /// ever sees the bytes.
    async fn authenticate_snapshot_payload(
        self: &Arc<Self>,
        cfg: &crate::kernel::shared::KernelSnapshotConfig,
    ) -> Result<Option<Vec<u8>>, String> {
        let key_path = self
            .options
            .snapshot_mac_key
            .clone()
            .or_else(snapshot_mac::default_key_path);
        let payload_path = cfg.path.clone();
        let session_id = self.options.session_id.clone().unwrap_or_default();
        // The reader enforces the SAME effective limit the capture signed
        // under, so a payload the kernel accepted above the default cap
        // stays restorable when `max_bytes` permits it.
        let max_payload_bytes = cfg.max_bytes.unwrap_or(DEFAULT_SNAPSHOT_MAX_BYTES);
        let verdict = tokio::task::spawn_blocking(move || {
            snapshot_mac::authenticate_snapshot_if_present(
                key_path.as_deref(),
                &session_id,
                &payload_path,
                max_payload_bytes,
            )
        })
        .await;
        match verdict {
            Ok(Ok(bytes)) => Ok(bytes),
            Ok(Err(error)) => Err(error.to_string()),
            Err(error) => Err(format!("mac verification join failed: {error}")),
        }
    }

    /// The shared fail-closed refusal for an unverifiable or unstageable
    /// payload: record the diagnostic, never arm the post-restore snapshot
    /// skip over refused bytes (the next capture is welcome to replace
    /// them), and answer with the whole-load refusal.
    fn refuse_restore(self: &Arc<Self>, detail: &str, path: std::path::PathBuf) -> RestoreResult {
        self.append_diagnostic(&format!("state restore refused: {detail}"));
        {
            let mut g = lock(&self.guarded);
            g.restored_manifest_stat = None;
            g.restore_failure = Some(snapshot_mac::REFUSAL_REASON.to_string());
        }
        RestoreResult {
            restored: Vec::new(),
            failed: Vec::new(),
            load_error: Some(snapshot_mac::REFUSAL_REASON.to_string()),
            path,
        }
    }

    /// A staging failure is NOT an authentication refusal: the on-disk payload
    /// VERIFIED, so it stays the fresher copy of the namespace. Arm exactly
    /// the guards a failed runtime restore arms — the dispose flush and the
    /// debounced auto-snapshot must not overwrite it, and the manifest stat
    /// stays armed so a later successful restore can still skip over it —
    /// and answer with the staging detail, never the whole-load refusal
    /// reason (which would misreport a full or unusable temp directory as an
    /// untrusted bundle).
    fn defer_restore_over_verified_payload(
        self: &Arc<Self>,
        detail: &str,
        path: std::path::PathBuf,
        protocol_repair: bool,
    ) -> RestoreResult {
        self.append_diagnostic(&format!("state restore deferred: {detail}"));
        {
            let mut g = lock(&self.guarded);
            g.restore_failure = Some(detail.to_string());
            if !protocol_repair {
                g.pending_restore = true;
                g.restore_boot_hold = Some(g.completed_executions);
            }
            // Unconditional, repair or not: `reprovision_fresh_kernel`
            // clears `pending_restore` on its fresh boot, and without this
            // flag the dispose flush would then overwrite the verified
            // snapshot with the empty or degraded kernel.
            g.restore_incomplete = true;
        }
        RestoreResult {
            restored: Vec::new(),
            failed: Vec::new(),
            load_error: Some(detail.to_string()),
            path,
        }
    }

    /// Store the capture's MAC anchor, sequence-guarded: a slower earlier
    /// capture's stat (or its timeout) can never clobber the anchor a newer
    /// capture recorded — only the newest capture's sequence may write.
    fn record_capture_anchor(
        &self,
        capture_sequence: u64,
        anchor: Option<snapshot_mac::PinnedPayloadStat>,
    ) {
        let mut g = lock(&self.guarded);
        if g.capture_sequence == capture_sequence {
            g.captured_payload_identity = Some(anchor);
        }
    }

    /// A MAC commit that could not finish leaves the payload unsigned:
    /// the capture stays owed so the next settled cell retries the capture
    /// (and with it the sidecar) instead of abandoning it, exactly like a
    /// failed capture request.
    fn mark_snapshot_mac_owed(&self) {
        self.snapshot_owed
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Acquire the snapshot MAC lock with a bounded wait: a stalled commit
    /// holding the lock must not queue one blocked pool thread per later
    /// capture — every waiter gives up within the bound and its capture
    /// fails fast (un-memoized and owed) instead of piling onto the pool.
    fn acquire_snapshot_mac_lock(&self) -> std::io::Result<std::sync::MutexGuard<'_, ()>> {
        self.acquire_snapshot_mac_lock_bounded(MAC_COMMIT_TIMEOUT)
    }

    fn acquire_snapshot_mac_lock_bounded(
        &self,
        bound: Duration,
    ) -> std::io::Result<std::sync::MutexGuard<'_, ()>> {
        let deadline = Instant::now() + bound;
        loop {
            match self.snapshot_mac_lock.try_lock() {
                Ok(guard) => return Ok(guard),
                Err(std::sync::TryLockError::Poisoned(poisoned)) => {
                    return Ok(poisoned.into_inner());
                }
                Err(std::sync::TryLockError::WouldBlock) => {
                    if Instant::now() >= deadline {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            "timed out waiting for the snapshot mac lock",
                        ));
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
            }
        }
    }

    /// The host-side failure of the last restore attempt, if one happened.
    pub(crate) fn restore_failure(&self) -> Option<String> {
        lock(&self.guarded).restore_failure.clone()
    }

    /// Revive a previously snapshotted namespace. `None` when no snapshot is configured or the
    /// restore failed; every restore is bounded so a wedged kernel cannot stall `start()`.
    pub(crate) async fn perform_restore(
        self: &Arc<Self>,
        protocol_repair: bool,
    ) -> Option<RestoreResult> {
        let cfg = self.options.snapshot.clone()?;
        // Before the attempt, so a failed restore still arms the skip;
        // repair retries keep the non-repair stat.
        if !protocol_repair {
            // Off the executor: a stalled (network/FUSE) artifacts filesystem
            // must not wedge the async worker during startup or recovery.
            let manifest_path = cfg.manifest_path.clone();
            let stat = tokio::task::spawn_blocking(move || manifest_stat_of(&manifest_path))
                .await
                .ok();
            lock(&self.guarded).restored_manifest_stat = stat;
        }
        // Fail closed: the kernel unpickles whatever bytes the payload holds,
        // so a payload that does not authenticate against this installation's
        // key (bound to this session and the exact bytes) never reaches it —
        // an untrusted session bundle opens a clean kernel instead.
        //
        // The verified bytes are staged into a private temporary copy and only
        // that copy is handed to the kernel: re-opening the original payload
        // path would leave a swap-or-remove window between authentication and
        // the kernel's read, so the kernel never touches it.
        let Some(verified) = (match self.authenticate_snapshot_payload(&cfg).await {
            Ok(maybe_bytes) => maybe_bytes,
            Err(detail) => return Some(self.refuse_restore(&detail, cfg.path.clone())),
        }) else {
            self.append_diagnostic("state restore skipped: snapshot not found");
            {
                let mut g = lock(&self.guarded);
                g.restore_failure = None;
                if !protocol_repair {
                    g.restore_boot_hold = Some(g.completed_executions);
                }
                g.pending_restore = false;
                g.restore_incomplete = false;
            }
            return Some(RestoreResult {
                restored: Vec::new(),
                failed: Vec::new(),
                load_error: None,
                path: cfg.path,
            });
        };
        let staged =
            match tokio::task::spawn_blocking(move || stage_verified_snapshot(&verified)).await {
                Ok(Ok(staging)) => staging,
                Ok(Err(error)) => {
                    return Some(self.defer_restore_over_verified_payload(
                        &format!("snapshot staging failed: {error}"),
                        cfg.path.clone(),
                        protocol_repair,
                    ));
                }
                Err(error) => {
                    return Some(self.defer_restore_over_verified_payload(
                        &format!("snapshot staging join failed: {error}"),
                        cfg.path.clone(),
                        protocol_repair,
                    ));
                }
            };
        let restore_path = staged.payload_path();
        let request = Request::Restore {
            path: restore_path.to_string_lossy().to_string(),
            max_bytes: cfg.max_bytes.unwrap_or(DEFAULT_SNAPSHOT_MAX_BYTES),
            max_variable_bytes: cfg
                .max_variable_bytes
                .unwrap_or(DEFAULT_SNAPSHOT_MAX_VARIABLE_BYTES),
        };
        let result = self
            .enqueue_request(
                request,
                ExecuteOptions {
                    internal: true,
                    protocol_repair,
                    ..ExecuteOptions::default()
                },
                Some(if protocol_repair {
                    REPAIR_STEP_TIMEOUT_MS
                } else {
                    RESTORE_EXECUTION_TIMEOUT_MS
                }),
            )
            .await;
        {
            // The attempt reached the runtime: any earlier refusal no longer
            // describes this boot's restore state.
            let mut g = lock(&self.guarded);
            g.restore_failure = None;
        }
        if !protocol_repair {
            // Suppress the debounced auto-snapshot the following bootstrap schedules
            // until the skip arm or a user cell takes over.
            let mut g = lock(&self.guarded);
            g.restore_boot_hold = Some(g.completed_executions);
        }
        match result {
            Ok(r) if r.result.status == ExecuteStatus::Ok => {
                let failed = if let Some(fields) = &r.done_fields {
                    as_reason_array(fields, "failed")
                } else {
                    self.append_diagnostic("state restore failed: no done fields");
                    {
                        let mut g = lock(&self.guarded);
                        g.pending_restore = false;
                        g.restore_incomplete = true;
                    }
                    return None;
                };
                // A partial restore still leaves the on-disk payload the fuller copy:
                // the dispose flush must not overwrite it either.
                let incomplete = !failed.is_empty();
                {
                    let mut g = lock(&self.guarded);
                    g.pending_restore = false;
                    g.restore_incomplete = incomplete;
                }
                Some(RestoreResult {
                    restored: as_string_array(r.done_fields.as_ref().expect("checked"), "restored"),
                    failed,
                    load_error: None,
                    path: cfg.path,
                })
            }
            Ok(r) => {
                let reason = describe_failure(&r.result);
                self.append_diagnostic(&format!(
                    "state restore {}: {}",
                    if r.result.status == ExecuteStatus::Aborted {
                        "timed out"
                    } else {
                        "failed"
                    },
                    reason,
                ));
                if r.result.status != ExecuteStatus::Aborted {
                    lock(&self.guarded).restore_failure = Some(reason);
                }
                // The namespace never got the saved state, so the on-disk
                // payload must stay the fresher copy.
                if !protocol_repair {
                    let mut g = lock(&self.guarded);
                    g.pending_restore = true;
                    g.restore_incomplete = true;
                }
                None
            }
            Err(error) => {
                let reason = format!("{error:#}");
                self.append_diagnostic(&format!("state restore error: {reason}"));
                lock(&self.guarded).restore_failure = Some(reason);
                if !protocol_repair {
                    let mut g = lock(&self.guarded);
                    g.pending_restore = true;
                    g.restore_incomplete = true;
                }
                None
            }
        }
    }

    /// Arm the one-shot post-restore snapshot skip: the bootstrap-scheduled snapshot would rewrite
    /// identical content.
    pub(crate) fn mark_restored_namespace_fresh(self: &Arc<Self>) {
        let mut g = lock(&self.guarded);
        // No attempted non-repair restore to match.
        let Some(manifest_stat) = g.restored_manifest_stat.take() else {
            return;
        };
        g.restored_namespace_skip = Some(RestoredNamespaceSkip {
            manifest_stat,
            completed_executions: g.completed_executions,
        });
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
                .snapshot_owed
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

/// Ownership of the anchor-stat probe claim: unlike [`ProbeClaimGuard`],
/// this is handed INTO the spawned stat task, so the claim is released
/// only when the filesystem call actually exits — a timeout or a dropped
/// capture future cannot hand the probe to the next capture while a
/// stalled stat is still running.
struct AnchorProbeClaim(std::sync::Arc<std::sync::atomic::AtomicBool>);

impl Drop for AnchorProbeClaim {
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
) -> (Option<ManifestStat>, Option<ManifestStat>) {
    let payload = cfg.path.clone();
    let manifest = cfg.manifest_path.clone();
    // Serialize: a stalled probe keeps exactly one pool task blocked, not
    // one per capture; every other caller reads as no-stats.
    if claim.swap(true, std::sync::atomic::Ordering::AcqRel) {
        return (None, None);
    }
    // A drop guard, not a trailing store: the capture future can be dropped at ANY await — a
    // cancelled probe must release the claim or the skip would stay off.
    let _guard = ProbeClaimGuard(claim);
    let probe = tokio::task::spawn_blocking(move || {
        (manifest_stat_of(&payload), manifest_stat_of(&manifest))
    });
    match tokio::time::timeout(STAT_TIMEOUT, probe).await {
        Ok(Ok(pair)) => pair,
        _ => (None, None),
    }
}
fn manifest_stat_of(path: &std::path::Path) -> Option<ManifestStat> {
    std::fs::metadata(path).ok().map(|m| ManifestStat {
        mtime: m.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH),
        size: m.len(),
    })
}

fn as_string_array(fields: &Value, key: &str) -> Vec<String> {
    fields
        .get(key)
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn as_reason_array(fields: &Value, key: &str) -> Vec<SnapshotSkip> {
    fields
        .get(key)
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|entry| {
                    let obj = entry.as_object()?;
                    Some(SnapshotSkip {
                        name: obj.get("name")?.as_str()?.to_string(),
                        reason: obj
                            .get("reason")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// A private staging copy of the authenticated snapshot bytes: the restore
/// request points here, never back at the (swappable) original payload path.
/// Dropping the guard removes the staged file and its directory, on success,
/// error, or cancel alike.
#[derive(Debug)]
struct StagedSnapshot {
    dir: std::path::PathBuf,
}

impl StagedSnapshot {
    fn payload_path(&self) -> std::path::PathBuf {
        self.dir.join("kernel-state.dill")
    }
}

impl Drop for StagedSnapshot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Stage the verified snapshot bytes into a fresh unguessable owner-only
/// (`0700`) temporary directory holding one owner-only (`0600`, `O_EXCL`)
/// file: the kernel unpickles exactly the bytes this process authenticated,
/// so a swap or removal of the original payload path after authentication
/// cannot reach it.
fn stage_verified_snapshot(bytes: &[u8]) -> std::io::Result<StagedSnapshot> {
    let dir = std::env::temp_dir().join(format!(
        "prime-agent-kernel-restore-{}",
        uuid::Uuid::new_v4().simple()
    ));
    stage_verified_snapshot_at(dir, bytes)
}

/// The staging step proper over a caller-chosen directory (the production
/// name is unguessable; tests choose colliding names to exercise failures).
/// The cleanup guard owns the directory from the FIRST fallible step after
/// its creation: any staging I/O failure — open, create, write, sync —
/// removes the staging tree instead of leaving a partial directory behind.
/// A directory left by a crashed stage is reused rather than refused; a
/// leftover payload file inside it still fails closed at the exclusive
/// create below.
fn stage_verified_snapshot_at(
    dir: std::path::PathBuf,
    bytes: &[u8],
) -> std::io::Result<StagedSnapshot> {
    #[cfg(unix)]
    let created = {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new().mode(0o700).create(&dir)
    };
    #[cfg(not(unix))]
    let created = std::fs::create_dir(&dir);
    if let Err(error) = created {
        if error.kind() != std::io::ErrorKind::AlreadyExists {
            return Err(error);
        }
    }
    // Armed before the fallible I/O: every error exit below (and a dropped
    // future holding this value) removes the directory.
    let staged = StagedSnapshot { dir };
    stage_payload_in(&staged, bytes).map(|()| staged)
}

fn stage_payload_in(staged: &StagedSnapshot, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    #[cfg(unix)]
    {
        let handle = crate::platform::private_fs::open_dir_no_follow(&staged.dir)?;
        let mut file =
            crate::platform::private_fs::create_new_private_at(&handle, "kernel-state.dill")?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    #[cfg(not(unix))]
    {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(staged.payload_path())?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kernel::snapshot_mac;

    /// The payload cap the manager-side fixtures sign and verify under.
    const TEST_PAYLOAD_CAP: u64 = 1024 * 1024;

    fn committed_payload(
        dir: &std::path::Path,
        session_id: &str,
        payload: &[u8],
    ) -> std::path::PathBuf {
        let payload_path = dir.join("kernel-state.dill");
        std::fs::write(&payload_path, payload).expect("write payload");
        let key_path = dir.join("mac.key");
        snapshot_mac::write_snapshot_mac(&key_path, session_id, &payload_path, TEST_PAYLOAD_CAP)
            .expect("write mac");
        payload_path
    }

    #[test]
    fn a_post_authentication_path_swap_cannot_change_the_restored_bytes() {
        let dir = tempfile::tempdir().expect("temp dir");
        let key_path = dir.path().join("mac.key");
        let payload_path = committed_payload(dir.path(), "session-a", b"authenticated bytes");
        // Authentication reads and verifies the payload once...
        let verified = snapshot_mac::authenticate_snapshot(
            &key_path,
            "session-a",
            &payload_path,
            TEST_PAYLOAD_CAP,
        )
        .expect("a locally captured snapshot passes verification");
        // ...and the original path is then swapped and removed out from
        // under the restore.
        std::fs::write(&payload_path, b"attacker bytes").expect("swap payload");
        std::fs::remove_file(&payload_path).expect("remove payload");
        // Only the staged copy reaches the kernel, and it holds exactly the
        // authenticated bytes.
        let staged = stage_verified_snapshot(&verified).expect("stage verified bytes");
        assert_eq!(
            std::fs::read(staged.payload_path()).expect("read staged payload"),
            b"authenticated bytes",
            "the kernel must unpickle the authenticated bytes, not the swapped path's"
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_staged_snapshot_is_owner_only_and_removed_on_drop() {
        use std::os::unix::fs::PermissionsExt;
        let staged = stage_verified_snapshot(b"payload bytes").expect("stage");
        let dir = staged.dir.clone();
        let payload_path = staged.payload_path();
        assert_eq!(
            std::fs::metadata(&dir)
                .expect("staged dir")
                .permissions()
                .mode()
                & 0o777,
            0o700,
            "the staging directory must be owner-only"
        );
        assert_eq!(
            std::fs::metadata(&payload_path)
                .expect("staged payload")
                .permissions()
                .mode()
                & 0o777,
            0o600,
            "the staged payload must be owner-only"
        );
        drop(staged);
        assert!(!payload_path.exists(), "drop must remove the staged file");
        assert!(!dir.exists(), "drop must remove the staging directory");
    }

    #[tokio::test]
    async fn the_snapshot_mac_lock_wait_is_bounded() {
        let manager = super::super::ReplKernelManager::new(
            crate::kernel::shared::KernelManagerOptions::default(),
        );
        // A stalled holder keeps the lock: a later capture's wait must give
        // up within the bound (TimedOut) instead of queueing a pool thread
        // behind it forever.
        let stalled = manager
            .inner
            .snapshot_mac_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let started = Instant::now();
        let error = manager
            .inner
            .acquire_snapshot_mac_lock_bounded(Duration::from_millis(50))
            .expect_err("the bounded wait gives up");
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut, "{error}");
        assert!(
            started.elapsed() >= Duration::from_millis(50),
            "the wait respected the bound"
        );
        drop(stalled);
        let _free = manager
            .inner
            .acquire_snapshot_mac_lock_bounded(Duration::from_millis(50))
            .expect("a free lock acquires immediately");
    }

    #[tokio::test]
    async fn a_mac_commit_signs_only_the_last_captures_bytes() {
        let dir = tempfile::tempdir().expect("temp dir");
        let options = crate::kernel::shared::KernelManagerOptions {
            snapshot: Some(crate::kernel::shared::KernelSnapshotConfig {
                path: crate::kernel::state_snapshot::snapshot_path_in(dir.path()),
                manifest_path: crate::kernel::state_snapshot::manifest_path_in(dir.path()),
                max_bytes: None,
                max_variable_bytes: None,
                debounce_ms: None,
            }),
            snapshot_mac_key: Some(dir.path().join("mac.key")),
            session_id: Some("anchor-test".to_string()),
            ..crate::kernel::shared::KernelManagerOptions::default()
        };
        let manager = super::super::ReplKernelManager::new(options);
        let cfg = manager
            .inner
            .options
            .snapshot
            .clone()
            .expect("snapshot config");

        // The kernel's completed capture leaves these bytes at the path.
        std::fs::write(&cfg.path, b"captured bytes").expect("write payload");
        let anchor = snapshot_mac::payload_identity(&cfg.path).expect("capture anchor");
        lock(&manager.inner.guarded).captured_payload_identity = Some(Some(anchor));
        let stats = manager.inner.commit_snapshot_mac(&cfg).await;
        assert!(
            stats.is_some(),
            "the anchored commit signs the captured bytes"
        );
        let key_path = dir.path().join("mac.key");
        snapshot_mac::authenticate_snapshot(&key_path, "anchor-test", &cfg.path, TEST_PAYLOAD_CAP)
            .expect("the anchored commit verifies");

        // A swap after the capture (here: the dispose flush's owed retry,
        // which follows no fresh capture) must NOT earn a sidecar: the
        // replaced file's identity no longer matches the anchor.
        std::fs::write(&cfg.path, b"attacker bytes").expect("swap payload");
        let refused = manager.inner.commit_snapshot_mac(&cfg).await;
        assert!(
            refused.is_none(),
            "a MAC commit without a fresh capture must refuse swapped bytes"
        );
        let stderr = manager.kernel_stderr();
        assert!(
            stderr.contains("replaced"),
            "the refusal is diagnosable: {stderr}"
        );

        // A capture whose identity stat failed records an UNVERIFIED
        // anchor: the commit (or the flush's owed retry) must not sign
        // whatever regular file is at the path, even a genuine capture's.
        std::fs::write(&cfg.path, b"captured bytes").expect("restore captured payload");
        lock(&manager.inner.guarded).captured_payload_identity = Some(None);
        let refused = manager.inner.commit_snapshot_mac(&cfg).await;
        assert!(
            refused.is_none(),
            "an unverified anchor must fail closed, never open the gate"
        );
        let stderr = manager.kernel_stderr();
        assert!(
            stderr.contains("anchor"),
            "the unverified refusal is diagnosable: {stderr}"
        );
    }

    #[tokio::test]
    async fn a_late_anchor_stat_cannot_clobber_a_newer_capture() {
        let manager = super::super::ReplKernelManager::new(
            crate::kernel::shared::KernelManagerOptions::default(),
        );
        let dir = tempfile::tempdir().expect("temp dir");
        std::fs::write(dir.path().join("payload"), b"newer capture").expect("payload");
        let newer =
            snapshot_mac::payload_identity(&dir.path().join("payload")).expect("newer anchor");
        {
            let mut g = lock(&manager.inner.guarded);
            g.capture_sequence = 5;
            g.captured_payload_identity = Some(Some(newer));
        }
        // A slower earlier capture (sequence 4) completes its stat late:
        // its store must be refused, keeping capture 5's verified anchor.
        std::fs::write(dir.path().join("older"), b"older capture").expect("payload");
        let older =
            snapshot_mac::payload_identity(&dir.path().join("older")).expect("older anchor");
        manager.inner.record_capture_anchor(4, Some(older));
        assert_eq!(
            lock(&manager.inner.guarded).captured_payload_identity,
            Some(Some(newer)),
            "a late stat from an older capture must not clobber the newer anchor"
        );
        // The newest sequence may still record (including unverified).
        manager.inner.record_capture_anchor(5, None);
        assert_eq!(
            lock(&manager.inner.guarded).captured_payload_identity,
            Some(None),
            "the newest capture's sequence may write the anchor"
        );
    }

    #[test]
    fn an_anchor_probe_claim_releases_only_when_dropped() {
        let probe = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        assert!(
            probe
                .swap(true, std::sync::atomic::Ordering::AcqRel)
                .eq(&false),
            "a free probe is claimed"
        );
        {
            let _claim = AnchorProbeClaim(probe.clone());
            assert!(
                probe.load(std::sync::atomic::Ordering::Acquire),
                "the claim holds the probe while the stat runs"
            );
        }
        assert!(
            !probe.load(std::sync::atomic::Ordering::Acquire),
            "dropping the claim (the stat exiting) releases the probe"
        );
    }

    #[test]
    fn a_staging_failure_removes_the_staging_directory() {
        let root = tempfile::tempdir().expect("root");
        let dir = root.path().join("prime-agent-kernel-restore-collided");
        std::fs::create_dir(&dir).expect("pre-created staging directory");
        std::fs::write(dir.join("kernel-state.dill"), b"leftover").expect("leftover payload");
        // The exclusive payload create refuses the leftover file — the same
        // class of in-directory failure as a full or unusable staging area —
        // and the cleanup guard must remove the whole staging directory.
        let error = stage_verified_snapshot_at(dir.clone(), b"payload bytes")
            .expect_err("the exclusive create refuses the leftover payload");
        assert_eq!(
            error.kind(),
            std::io::ErrorKind::AlreadyExists,
            "the failure is the exclusive create: {error}"
        );
        assert!(
            !dir.exists(),
            "a failed stage must remove the staging directory, not leak it"
        );
    }

    #[test]
    fn a_crashed_empty_staging_directory_is_reused() {
        let root = tempfile::tempdir().expect("root");
        let dir = root.path().join("prime-agent-kernel-restore-orphan");
        std::fs::create_dir(&dir).expect("crash orphan directory");
        let staged = stage_verified_snapshot_at(dir.clone(), b"payload bytes")
            .expect("an empty orphan directory self-heals");
        assert_eq!(
            std::fs::read(staged.payload_path()).expect("staged payload"),
            b"payload bytes"
        );
        drop(staged);
        assert!(!dir.exists());
    }
}
