use super::{
    as_reason_array, as_string_array, describe_failure, lock, manifest_stat_of, Arc, Duration,
    ExecuteOptions, ExecuteStatus, Inner, Request, RestoreResult, RestoredNamespaceSkip,
    DEFAULT_SNAPSHOT_MAX_BYTES, DEFAULT_SNAPSHOT_MAX_VARIABLE_BYTES, REPAIR_STEP_TIMEOUT_MS,
    RESTORE_EXECUTION_TIMEOUT_MS,
};

use crate::kernel::snapshot_mac;

impl Inner {
    /// The restore-side gate: `Ok(bytes)` authenticates and returns the exact
    /// verified payload bytes (the caller stages them for the kernel to
    /// read); `Err(detail)` refuses the load (fail closed) before the kernel
    /// ever sees the bytes.
    async fn authenticate_snapshot_payload(
        self: &Arc<Self>,
        cfg: &crate::kernel::shared::KernelSnapshotConfig,
        timeout_ms: u64,
    ) -> Result<Option<Vec<u8>>, AuthFailure> {
        let key_path = self
            .options
            .snapshot_mac_key
            .clone()
            .or_else(snapshot_mac::default_key_path);
        let payload_path = cfg.path.clone();
        let session_id = self.options.session_id.clone().unwrap_or_default();
        let max_payload_bytes = cfg.max_bytes.unwrap_or(DEFAULT_SNAPSHOT_MAX_BYTES);
        let verdict = tokio::time::timeout(
            Duration::from_millis(timeout_ms),
            tokio::task::spawn_blocking(move || {
                snapshot_mac::authenticate_snapshot_if_present(
                    key_path.as_deref(),
                    &session_id,
                    &payload_path,
                    max_payload_bytes,
                )
            }),
        )
        .await;
        match verdict {
            Ok(Ok(Ok(bytes))) => Ok(bytes),
            Ok(Ok(Err(error))) => {
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::Interrupted
                        | std::io::ErrorKind::WouldBlock
                ) {
                    Err(AuthFailure::Transient(error.to_string()))
                } else {
                    Err(AuthFailure::Refused(error.to_string()))
                }
            }
            Ok(Err(error)) => Err(AuthFailure::Transient(format!(
                "mac verification join failed: {error}"
            ))),
            Err(_elapsed) => Err(AuthFailure::Transient(
                "mac verification timed out".to_string(),
            )),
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
        let auth_timeout_ms = if protocol_repair {
            REPAIR_STEP_TIMEOUT_MS
        } else {
            RESTORE_EXECUTION_TIMEOUT_MS
        };
        let Some(verified) = (match self
            .authenticate_snapshot_payload(&cfg, auth_timeout_ms)
            .await
        {
            Ok(maybe_bytes) => maybe_bytes,
            Err(AuthFailure::Refused(detail)) => {
                return Some(self.refuse_restore(&detail, cfg.path.clone()));
            }
            Err(AuthFailure::Transient(detail)) => {
                let deferred = self.defer_restore_over_verified_payload(
                    &detail,
                    cfg.path.clone(),
                    protocol_repair,
                );
                return if protocol_repair {
                    None
                } else {
                    Some(deferred)
                };
            }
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
        let staged = match tokio::time::timeout(
            Duration::from_millis(auth_timeout_ms),
            tokio::task::spawn_blocking(move || stage_verified_snapshot(&verified)),
        )
        .await
        {
            Ok(Ok(Ok(staging))) => staging,
            Ok(Ok(Err(error))) => {
                let deferred = self.defer_restore_over_verified_payload(
                    &format!("snapshot staging failed: {error}"),
                    cfg.path.clone(),
                    protocol_repair,
                );
                return if protocol_repair {
                    None
                } else {
                    Some(deferred)
                };
            }
            Ok(Err(error)) => {
                let deferred = self.defer_restore_over_verified_payload(
                    &format!("snapshot staging join failed: {error}"),
                    cfg.path.clone(),
                    protocol_repair,
                );
                return if protocol_repair {
                    None
                } else {
                    Some(deferred)
                };
            }
            Err(_elapsed) => {
                let deferred = self.defer_restore_over_verified_payload(
                    "snapshot staging timed out",
                    cfg.path.clone(),
                    protocol_repair,
                );
                return if protocol_repair {
                    None
                } else {
                    Some(deferred)
                };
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
}

enum AuthFailure {
    Refused(String),
    Transient(String),
}

/// A private staging copy of the authenticated snapshot bytes: the restore
/// request points here, never back at the (swappable) original payload path.
/// Dropping the guard removes the staged file and its directory, on success,
/// error, or cancel alike.
#[derive(Debug)]
pub(super) struct StagedSnapshot {
    pub(super) dir: std::path::PathBuf,
}

impl StagedSnapshot {
    pub(super) fn payload_path(&self) -> std::path::PathBuf {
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
pub(super) fn stage_verified_snapshot(bytes: &[u8]) -> std::io::Result<StagedSnapshot> {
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
pub(super) fn stage_verified_snapshot_at(
    dir: std::path::PathBuf,
    bytes: &[u8],
) -> std::io::Result<StagedSnapshot> {
    let created = crate::platform::private_fs::create_private_dir(&dir);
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
