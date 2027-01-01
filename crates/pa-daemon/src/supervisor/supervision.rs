//! Worker supervision: the watch loop, the restart backoff, and
//! the spawn/connect plumbing.
use super::routing::{fail_unsent_request, WORKER_REQUEST_TIMEOUT_MS, WORKER_SOCKET_CLOSED};
use super::{
    anyhow, connect_transport, create_command_payload, json, mpsc, persist_worker,
    persist_worker_at, probe_worker_socket, util, write_frame, Arc, Child, ClientRouting, Command,
    Context, DaemonWorkerLifecycle, Duration, Ordering, PathBuf, PrivateFrameReader,
    ResidentWorker, Result, RouteAdmission, Supervisor, TempSync, TypedCreateRejection, Value,
    WorkerReply, WorkerRequest, WorkerTransition, DEFAULT_PRIVATE_FRAME_LIMITS, ROUTE_TIMEOUT_MS,
    WORKER_AUTH_FLOOR_MS,
};
use crate::lease::is_process_alive;
use crate::registry::WorkerRelay;
use pa_types::platform::process::RecordedProcess;

/// The immutable cleanup identity of one worker process lifetime.
#[derive(Clone, Debug)]
pub(super) struct OrphanGeneration {
    pub(super) pid: u32,
    pub(super) path: String,
}

impl OrphanGeneration {
    pub(super) fn from_descriptor(
        descriptor: &crate::descriptor::WorkerDescriptor,
    ) -> Option<Self> {
        Some(Self {
            pid: u32::try_from(descriptor.pid).ok()?,
            path: descriptor.orphan_process_journal_path.clone()?,
        })
    }

    /// The caller has observed this generation exit; no resident lookup or
    /// fallible liveness recheck may substitute a different process here.
    async fn reap(&self) {
        let generation = self.clone();
        let _ = tokio::task::spawn_blocking(move || {
            if let Ok(pid) = i32::try_from(generation.pid) {
                pa_core::kernel::orphan_journal::reap_worker_orphan_processes(
                    std::path::Path::new(&generation.path),
                    pid,
                );
            }
        })
        .await;
    }
}

/// A child and its cleanup identity must survive descriptor replacements together.
#[derive(Debug)]
pub(crate) struct SpawnedWorker {
    child: Child,
    orphan_generation: OrphanGeneration,
}

impl SpawnedWorker {
    pub(crate) fn id(&self) -> Option<u32> {
        self.child.id()
    }

    pub(crate) async fn kill(&mut self) -> std::io::Result<()> {
        self.child.kill().await?;
        self.orphan_generation.reap().await;
        Ok(())
    }
}

pub(super) const MAX_CONSECUTIVE_FAILURES: u32 = 5;
/// A crash-path child that lived at least this long proved health: its death resets
/// the failure count instead of accumulating toward the give-up cap.
pub(super) const STABLE_LIFETIME_MS: u64 = 30_000;
const BASE_BACKOFF_MS: u64 = 250;
const MAX_BACKOFF_MS: u64 = 30_000;

/// The adopted-worker liveness poll used only where the kernel exit watch
/// cannot register (no pidfd, descriptor exhaustion, Windows).
const ADOPTED_EXIT_FALLBACK_POLL: Duration = Duration::from_secs(30);

impl Supervisor {
    /// The crash path's failure-count update: a stable-lifetime child was healthy, so its
    /// death starts a fresh count; a spawn-dies-fast child (or an adopted pid) accumulates.
    pub(super) fn next_failure_count(resident: &ResidentWorker, now_ms: u64) -> u32 {
        let spawned_at = resident.spawned_at_ms.load(Ordering::SeqCst);
        let stable = spawned_at > 0 && now_ms.saturating_sub(spawned_at) >= STABLE_LIFETIME_MS;
        if stable {
            resident.consecutive_failures.store(1, Ordering::SeqCst);
            1
        } else {
            resident.consecutive_failures.fetch_add(1, Ordering::SeqCst) + 1
        }
    }

    pub(super) fn spawn_monitor(
        self: &Arc<Self>,
        resident: Arc<ResidentWorker>,
        child: Option<SpawnedWorker>,
        pid: u64,
        orphan_generation: Option<OrphanGeneration>,
    ) {
        let supervisor = Arc::clone(self);
        tokio::spawn(supervisor.watch_worker(resident, child, pid, orphan_generation));
    }

    /// Watch one process lifetime for the resident. The generation claim is
    /// synchronous, so the newest arm owns the resident before its task is
    /// even polled: a watch whose generation a later arm superseded returns
    /// at the exit check instead of running crash bookkeeping over the new
    /// owner's process.
    pub(super) fn watch_worker(
        self: Arc<Self>,
        resident: Arc<ResidentWorker>,
        child: Option<SpawnedWorker>,
        adopted_pid: u64,
        orphan_generation: Option<OrphanGeneration>,
    ) -> impl std::future::Future<Output = ()> {
        let monitor_epoch = resident.monitor_epoch.fetch_add(1, Ordering::SeqCst) + 1;
        self.watch_worker_owned(
            resident,
            child,
            adopted_pid,
            monitor_epoch,
            orphan_generation,
        )
    }

    async fn watch_worker_owned(
        self: Arc<Self>,
        resident: Arc<ResidentWorker>,
        mut child: Option<SpawnedWorker>,
        mut adopted_pid: u64,
        monitor_epoch: u64,
        mut orphan_generation: Option<OrphanGeneration>,
    ) {
        loop {
            if let Some(mut child) = child.take() {
                let status = child.child.wait().await;
                if status.is_ok() {
                    child.orphan_generation.reap().await;
                }
                if resident.route_state().stop_requested()
                    || self.shutting_down.load(Ordering::SeqCst)
                {
                    self.log_line(&format!(
                        "session worker {} stopped intentionally (status {status:?})",
                        resident.worker_id
                    ));
                    self.note_daemon_event("worker_exited", Some("normal"));
                    return;
                }
            } else if adopted_pid != 0 {
                // Adopted worker (no Child handle): park on the kernel's
                // exit notification for the pid. A previous relaunch that
                // produced no worker leaves pid 0 here - there is nothing
                // to watch, and a watch on pid 0 would report a phantom
                // exit; fall straight to the failure/backoff/relaunch arm
                // instead.
                let exited = match pa_core::platform::process::wait_for_exit(adopted_pid as u32)
                    .await
                {
                    Ok(()) => true,
                    Err(error) => {
                        self.log_line(&format!(
                            "session worker {}: kernel exit watch unavailable ({error}); polling liveness every {}s",
                            resident.worker_id, ADOPTED_EXIT_FALLBACK_POLL.as_secs()
                        ));
                        loop {
                            match is_process_alive(adopted_pid as u32) {
                                Ok(false) => break true,
                                Ok(true) => tokio::time::sleep(ADOPTED_EXIT_FALLBACK_POLL).await,
                                Err(_) => break false,
                            }
                        }
                    }
                };
                if let Some(generation) = orphan_generation.take().filter(|_| exited) {
                    generation.reap().await;
                }
                // A known-resident registration naming a new pid writes it under
                // the descriptor lock before its monitor arm claims the generation:
                // the pid fence keeps the predecessor's exit out of crash recovery
                // over the registrant in that window.
                if resident.descriptor.lock().await.pid != adopted_pid {
                    return;
                }
            }
            // The exit is the watched process's, not the resident's: a later
            // monitor arm (a registration re-arm, an update abandon) owns the
            // resident now.
            if self.superseded(&resident, monitor_epoch) {
                return;
            }
            self.note_daemon_event("worker_exited", Some("crash"));
            // A hard-killed parent bypasses every worker-side close (#246): close the
            // resident RLM children here, before the restart, so a relaunched parent
            // never resumes beside an orphaned child worker.
            self.close_children_of_dead_parent(&resident).await;
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_millis() as u64);
            let failures = Self::next_failure_count(&resident, now_ms);
            if failures > MAX_CONSECUTIVE_FAILURES {
                // A stop during the storm owns the terminal state: the give-up must
                // not persist `Failed` over the stop's tombstone or recreate a deleted
                // descriptor (the next boot would adopt a stopped worker as `GaveUp`).
                if self.is_stopping(&resident) {
                    return;
                }
                let mut descriptor = resident.descriptor.lock().await;
                descriptor.lifecycle = DaemonWorkerLifecycle::Failed;
                descriptor.last_failure_at = Some(util::now_iso());
                let journal_path = descriptor.recovery_journal_path.clone();
                let owner_pid = descriptor.pid as u32;
                let owner_start_id = descriptor.process_start_id.clone();
                let _ = persist_worker(&resident.descriptor_path, &descriptor);
                let give_up_descriptor = descriptor.clone();
                drop(descriptor);
                // The give-up settles its own revival evidence: the journal's busy records
                // are what a later boot reads as "interrupted live work" — the give-up
                // verdict must outlive them.
                if RecordedProcess::probe(owner_pid, owner_start_id.as_deref())
                    == RecordedProcess::Gone
                {
                    if let Err(error) = crate::journal::WorkerRecoveryJournal::settle_busy_records(
                        std::path::Path::new(&journal_path),
                        "worker_gave_up",
                    ) {
                        self.log_line(&format!(
                            "session worker {} give-up journal settle failed: {error:#}",
                            resident.worker_id
                        ));
                    }
                } else {
                    self.log_line(&format!(
                        "session worker {} give-up journal preserved: owner death is unproven",
                        resident.worker_id
                    ));
                }
                // The give-up is final: routes waiting out this worker's
                // replacement must fail fast instead of parking.
                resident.transition(WorkerTransition::GiveUp);
                self.registry.remove(&resident.worker_id).await;
                self.registry.forget(&resident.worker_id).await;
                // The residency change lands in the scheduled-jobs invalidation (TS
                // `broadcastHeartbeatsChanged`): the dead worker's durable jobs are passive
                // from here on, so a snapshot from while it was live must not be served again.
                self.broadcast_heartbeats_changed();
                // The give-up settles the dead worker's rows exactly like a stop: owned
                // non-ephemeral, non-queued rows passivate and keep their model/thinking/cwd.
                let ephemeral = resident.descriptor.lock().await.owner_client_id.is_some();
                self.passivate_roster_worker(&resident.worker_id, ephemeral)
                    .await;
                // The exhausted-failure state must release the session hold: the belt reaps
                // the id's same-socket leftovers identity-gated; the lease self-heals on
                // the next acquire.
                crate::boot_reap::reap_abandoned_workers(&self, &resident.worker_id).await;
                self.log_line(&format!(
                    "session worker {} failed after {failures} consecutive failures",
                    resident.worker_id
                ));
                self.notify_parent_of_child_termination(
                    &give_up_descriptor,
                    "failed",
                    format!("Child worker failed after {failures} consecutive crashes"),
                    true,
                )
                .await;
                return;
            }
            let backoff_ms = (BASE_BACKOFF_MS << (failures - 1).min(7)).min(MAX_BACKOFF_MS);
            self.log_line(&format!(
                "session worker {} exited unexpectedly; restarting in {backoff_ms}ms (failure {failures}/{MAX_CONSECUTIVE_FAILURES})",
                resident.worker_id
            ));
            tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
            // The backoff can span a registration re-arm or an update
            // commit's abandon: both claim the resident while this watch
            // slept, and a superseded watch must not relaunch a second
            // worker next to the new owner's.
            if self.superseded(&resident, monitor_epoch) {
                return;
            }
            match self.relaunch_worker(&resident).await {
                Ok(new_child) => {
                    // No counter reset on a successful relaunch: a spawn that dies fast must
                    // accumulate toward the give-up cap (the reset comes only from a stable
                    // lifetime on the crash path).
                    self.note_daemon_event("worker_restarted", None);
                    child = Some(new_child);
                }
                Err(error) => {
                    self.log_line(&format!(
                        "worker {} relaunch failed: {error:#}",
                        resident.worker_id
                    ));
                    child = None;
                    adopted_pid = 0;
                    if self.is_stopping(&resident) {
                        return;
                    }
                    // A failed relaunch has no lifetime of its own: clear
                    // the spawn time so the count accumulates to the give-up cap.
                    resident.spawned_at_ms.store(0, Ordering::SeqCst);
                }
            }
        }
    }

    pub(crate) fn is_stopping(&self, resident: &Arc<ResidentWorker>) -> bool {
        self.shutting_down.load(Ordering::SeqCst) || resident.route_state().stop_requested()
    }

    /// Whether this watch no longer owns the resident's process: the stop
    /// flag is read before the generation, so an update abandon's clear and
    /// bump can never both slip past the same check.
    fn superseded(&self, resident: &Arc<ResidentWorker>, monitor_epoch: u64) -> bool {
        self.is_stopping(resident) || resident.monitor_epoch.load(Ordering::SeqCst) != monitor_epoch
    }

    /// Whether the supervisor is tearing down (long-lived daemon tasks
    /// poll this instead of holding their own shutdown wiring).
    pub(crate) fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::SeqCst)
    }

    /// A relaunch outside the crash path that takes the resident's supervision over.
    /// The caller has already retired the current watch (a `monitor_epoch` bump: one
    /// sleeping in its backoff returns at its superseded check instead of relaunching a
    /// second worker). The outcome gets a monitor — the new child's, or a failed
    /// relaunch handed to the crash path's backoff instead of leaving the resident
    /// unsupervised.
    pub(crate) async fn relaunch_supervised(
        self: &Arc<Self>,
        resident: &Arc<ResidentWorker>,
    ) -> Result<()> {
        match self.relaunch_worker(resident).await {
            Ok(child) => {
                self.spawn_monitor(Arc::clone(resident), Some(child), 0, None);
                Ok(())
            }
            Err(error) => {
                if !self.is_stopping(resident) {
                    resident.spawned_at_ms.store(0, Ordering::SeqCst);
                    self.spawn_monitor(Arc::clone(resident), None, 0, None);
                }
                Err(error)
            }
        }
    }
}

mod connection;
mod process;

#[cfg(test)]
mod tests;
