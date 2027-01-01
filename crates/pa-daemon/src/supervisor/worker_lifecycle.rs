//! Worker lifecycle: the launch/probe/connect plumbing for new workers
//! and the stop, kill, retire, and tombstone passes for resident ones.

use super::routing::WORKER_REQUEST_TIMEOUT_MS;
use super::{
    anyhow, create_command_payload, json, persist_worker, socket, util, Arc, Context,
    DaemonCommand, DaemonWorkerDescriptor, DaemonWorkerLifecycle, DurableDaemonCreateCommand,
    Duration, EngineModelSelection, Map, Ordering, Path, ResidentWorker, Result, RouteAdmission,
    Supervisor, TempSync, TypedCreateRejection, Value, WorkerTransition, ROUTE_TIMEOUT_MS,
};
use crate::lease::is_process_alive;
use crate::protocol::{response_failure, response_success, DaemonResponse};
use pa_types::platform::process::RecordedProcess;

impl Supervisor {
    /// Complete a tombstoned stop for a worker encountered at adoption: adoption
    /// finishes the stop, never adopts the worker as healthy. The `archive_on_stop`
    /// variant rides it: the kill stop is irreversible; the per-session stop keeps
    /// the session resumable.
    pub(super) async fn finish_tombstoned_stop(
        self: &Arc<Self>,
        resident: &Arc<ResidentWorker>,
        alive: bool,
    ) {
        let kill_stop = resident.descriptor.lock().await.archive_on_stop == Some(true);
        if alive {
            // The worker outlived the stop: connect and forward the ORIGINAL stop intent —
            // kill for the kill stop, shutdown for the resumable stop. A failed connect
            // degrades to the finalize below.
            resident.transition(WorkerTransition::RequestStop);
            // TS stopWorker(force) bounds the graceful IPC leg to one
            // second before process escalation. Auth and stop share that
            // budget: the ordinary route's 30s timeout begins only AFTER
            // auth and cannot bound a silent listener in the auth phase.
            let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
            if matches!(
                self.connect_worker_for_stop(resident, deadline).await,
                Ok(())
            ) {
                let command = if kill_stop { "kill" } else { "shutdown" };
                let remaining_ms = deadline
                    .saturating_duration_since(tokio::time::Instant::now())
                    .as_millis() as u64;
                if remaining_ms > 0 {
                    let _ = self
                        .route_command_typed(
                            resident,
                            command,
                            json!({}),
                            remaining_ms,
                            RouteAdmission::SupervisorInternal,
                        )
                        .await;
                }
            }
        }
        // TS `scheduleWorkerStopFinalization`: the interrupted stop's
        // cleanup re-runs instead of a relaunch, honoring the variant.
        if kill_stop {
            // The descriptor survives an unsettled finalize; a settled stop still dies
            // only with a provably-gone process — the settle is not a death certificate.
            let settled = self.finalize_worker_stop(resident, None).await;
            if settled {
                if self.retire_worker_after_stop(resident, false).await {
                    self.log_line(&format!(
                        "finished the tombstoned stop of session worker {}",
                        resident.worker_id
                    ));
                }
            } else {
                self.log_line(&format!(
                    "tombstoned stop of session worker {} not settled; descriptor kept",
                    resident.worker_id
                ));
            }
        } else {
            // The per-session stop's durable half is the ephemeral schedule cancel (the
            // session stays resumable), and the descriptor dies only with a provably-gone
            // process. Only an owned (ephemeral) stop cancels its tree — a resident RLM
            // child's preserved jobs must survive a parent's stop-driven death.
            if resident.descriptor.lock().await.owner_client_id.is_some() {
                self.finalize_owned_stop(resident).await;
            }
            if self.retire_worker_after_stop(resident, false).await {
                self.log_line(&format!(
                    "finished the tombstoned per-session stop of session worker {}",
                    resident.worker_id
                ));
            }
        }
    }

    /// Persist one subagent deletion (TS `recordRlmSubagentDeletion`): the ledger delete record is
    /// the topology tombstone, the display file a status tombstone. The transcript stays;
    /// live-edge reads drop tombstones, so the row disappears from rosters.
    pub(super) async fn tombstone_rlm_child(
        self: &Arc<Self>,
        resident: &Arc<ResidentWorker>,
        child_id: Option<&str>,
        reason: crate::rlm_ledger::RlmLedgerDeleteReason,
    ) -> Result<()> {
        let (session_file, session_dir, child_id) = {
            let descriptor = resident.descriptor.lock().await;
            let session_file = descriptor
                .session_file
                .clone()
                .ok_or_else(|| anyhow!("deleted RLM subagent has no session file"))?;
            let session_dir = descriptor
                .create_command
                .rest
                .get("sessionDir")
                .and_then(Value::as_str)
                .map_or_else(
                    || {
                        Path::new(&session_file)
                            .parent()
                            .map(|dir| dir.to_string_lossy().to_string())
                            .unwrap_or_default()
                    },
                    str::to_string,
                );
            (
                session_file,
                session_dir,
                child_id.map(str::to_string).or_else(|| {
                    descriptor
                        .create_command
                        .rest
                        .get("rlmChildId")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                }),
            )
        };
        let Some(child_id) = child_id else {
            anyhow::bail!("deleted RLM subagent is missing its child id");
        };
        let ledger = self
            .rlm_spawn_ledger_for(None)
            .await
            .with_context(|| "resolve the spawn ledger sessions dir".to_string())?;
        ledger
            .append_delete(&child_id, &session_file, reason)
            .with_context(|| format!("tombstone RLM subagent {child_id}"))?;
        // The display tombstone keeps the child's identity for hydration retries;
        // best-effort because the ledger tombstone is the authority.
        let display = crate::rlm_ledger::read_rlm_subagent_display(Path::new(&session_dir));
        let tombstone = crate::rlm_ledger::RlmSubagentDisplayEntry {
            type_tag: "rlm_subagent".to_string(),
            child_id: child_id.clone(),
            session_name: display
                .as_ref()
                .map(|entry| entry.session_name.clone())
                .unwrap_or_default(),
            session_dir,
            session_file: display
                .as_ref()
                .map_or_else(|| session_file.clone(), |entry| entry.session_file.clone()),
            rlm_parent_node_id: display
                .as_ref()
                .and_then(|entry| entry.rlm_parent_node_id.clone()),
            prompt: display.as_ref().and_then(|entry| entry.prompt.clone()),
            spawn_code: display.as_ref().and_then(|entry| entry.spawn_code.clone()),
            model: display.as_ref().and_then(|entry| entry.model.clone()),
            status: "deleted".to_string(),
            created_at: display.as_ref().map_or(0, |entry| entry.created_at),
        };
        if let Err(error) = crate::rlm_ledger::write_rlm_subagent_display(&tombstone) {
            self.log_line(&format!(
                "failed to reconcile display entry for tombstoned RLM subagent {child_id}: {error:#}"
            ));
        }
        Ok(())
    }

    /// The plain kill's stop aftermath, run on every route outcome: TS's root-kill block wraps
    /// the forward in a `finally`, so a hung worker still completes the stop. The stop's only
    /// `Err` is the tombstone persist, so the worker stays untouched and the kill retryable.
    /// Returns `true` once the worker is stopped, retired from the registry, and finalized.
    pub(super) async fn finish_plain_kill_stop(
        self: &Arc<Self>,
        resident: &Arc<ResidentWorker>,
        rest: &Map<String, Value>,
    ) -> bool {
        let active_id = resident
            .descriptor
            .lock()
            .await
            .root_active_session_id
            .clone();
        if let Err(error) = self.stop_worker(resident).await {
            self.log_line(&format!(
                "session worker {} stop after kill failed: {error:#}; the stop never durably started and stays retryable",
                resident.worker_id
            ));
            return false;
        }
        // Guarantee terminal `session_closed` delivery even if the worker exited
        // before its own fan-out task flushed to supervisor or direct clients.
        let close_reason =
            crate::worker::env::KillCloseReason::from_rest(rest).session_closed_reason();
        self.publish_session_closed(&active_id, close_reason).await;
        if resident.worker_id != active_id {
            self.publish_session_closed(&resident.worker_id, close_reason)
                .await;
        }
        // The archived-stop finalize (the plain kill's durable half): the killed tree's
        // scheduled jobs cancel durably and the root file carries the `archived` state, so
        // no wake pass can revive the session. A ledger-tombstoned delete also sweeps the
        // child's artifacts.
        let deleted_child = rest
            .get("rlmLedgerDelete")
            .and_then(Value::as_str)
            .and_then(crate::rlm_ledger::RlmLedgerDeleteReason::from_wire)
            .map(|_| crate::stop_cleanup::DeletedChild);
        self.finalize_worker_stop(resident, deleted_child.as_ref())
            .await
    }

    /// The worker-driven idle passivation (TS's `idleEvictionMinutes`
    /// tier, whole-worker): an unowned worker whose park arm proved the
    /// idle state and crossed the threshold asks for its own graceful
    /// stop over the supervisor link — TS `canEvictWorker` reaches roots
    /// and children alike. The supervisor verifies the worker token,
    /// refuses a client-owned descriptor (TS `hasOwnerClient`), and re-reads
    /// the setting — the supervisor's own fresh-snapshot fence: a setting
    /// flipped to `"off"` (or past the threshold) between the worker's
    /// ask and the stop cancels the passivation. The stop runs under the
    /// eviction fence (TS `withEvictionFence`) and is the existing
    /// graceful path (`stop_worker`: durable tombstone, routed
    /// shutdown, process-retirement wait, registry removal, roster
    /// passivation), so the passivated worker's row stays visible and
    /// its next prompt (or an attach by durable id) wakes a fresh worker
    /// over the session file.
    pub(crate) async fn handle_worker_idle_passivation(
        self: &Arc<Self>,
        command_id: &str,
        type_name: &str,
        worker_token: &str,
        idle_minutes: Option<u64>,
    ) -> DaemonResponse {
        let Some(resident) = self.registry.find_by_token(worker_token).await else {
            return response_failure(
                Some(command_id),
                type_name,
                "Worker authentication failed",
                None,
            );
        };
        // The owner gate (TS `canEvictWorker`'s `hasOwnerClient` arm): a
        // client-owned worker never passivates itself.
        if resident.descriptor.lock().await.owner_client_id.is_some() {
            return response_failure(
                Some(command_id),
                type_name,
                "Idle passivation is refused for a client-owned worker",
                None,
            );
        }
        // The supervisor-side settings re-read (the fence): the same
        // `idleEvictionMinutes` surface the worker read.
        let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("/"));
        let settings =
            pa_core::settings::SettingsManager::create(cwd.as_path(), &self.options.agent_dir);
        let threshold = match settings.get_idle_eviction() {
            pa_core::settings::IdleEviction::Off => {
                return response_success(Some(command_id), type_name, None);
            }
            pa_core::settings::IdleEviction::Minutes(minutes) => minutes,
        };
        // The idle claim the worker reported must match the live setting (a stale ask
        // against a raised threshold is refused).
        if let Some(reported) = idle_minutes {
            if reported != threshold {
                return response_success(Some(command_id), type_name, None);
            }
        }
        // TS `withEvictionFence`: holding every in-flight route permit
        // proves no routed request is still running on this worker (a
        // drained `cron_add` or prompt would fail TS's fresh
        // `canEvictWorker`), and refuses new client routes until the
        // stop has retired the worker. A request in flight defers the
        // passivation; the worker's next park re-asks.
        let Ok(fence) = Arc::clone(&resident.inflight).try_acquire_many_owned(
            u32::try_from(crate::backpressure::WORKER_INFLIGHT_CAPACITY)
                .expect("in-flight capacity fits u32"),
        ) else {
            return response_success(Some(command_id), type_name, None);
        };
        match self.stop_worker_releasing(&resident, Some(fence)).await {
            Ok(()) => {
                self.log_line(&format!(
                    "session worker {} passivated idle (idleEvictionMinutes={threshold})",
                    resident.worker_id
                ));
                response_success(Some(command_id), type_name, None)
            }
            Err(error) => response_failure(
                Some(command_id),
                type_name,
                &format!("Idle passivation stop failed: {error:#}"),
                None,
            ),
        }
    }

    pub(crate) async fn stop_worker(
        self: &Arc<Self>,
        resident: &Arc<ResidentWorker>,
    ) -> anyhow::Result<()> {
        self.stop_worker_releasing(resident, None).await
    }

    /// The graceful stop; `fence` (the idle passivation's) is released
    /// past the retire. Every other stop caller passes `None`.
    async fn stop_worker_releasing(
        self: &Arc<Self>,
        resident: &Arc<ResidentWorker>,
        fence: Option<tokio::sync::OwnedSemaphorePermit>,
    ) -> anyhow::Result<()> {
        // The stop's durable intent persists BEFORE the worker is told (TS
        // `persistWorkerStopTombstone`): a supervisor that dies mid-stop, or a worker that
        // survives the escalation, must never be adopted as healthy by a later boot.
        self.persist_stop_tombstone_stop(resident).await?;
        // The stop is intentional and final: routes waiting out a replacement
        // must fail fast instead of parking on this worker.
        resident.transition(WorkerTransition::RetireStopped);
        // The fence releases past the retire (a tombstone-persist failure
        // fails the stop before it, and the worker stays fully
        // routable) and before the shutdown route, which needs a permit
        // of its own. A client route that acquires a freed permit next
        // sees the retire (the post-admission check in routing.rs).
        drop(fence);
        match self
            .route_command_typed(
                resident,
                "shutdown",
                json!({}),
                ROUTE_TIMEOUT_MS,
                RouteAdmission::SupervisorInternal,
            )
            .await
        {
            Ok(response) if response.success => {}
            Ok(response) => {
                self.log_line(&format!(
                    "session worker {} shutdown route refused: {:?}",
                    resident.worker_id, response.error
                ));
            }
            Err(error) => {
                self.log_line(&format!(
                    "session worker {} shutdown route failed: {error:#}",
                    resident.worker_id
                ));
            }
        }
        // The per-session stop shares the terminal-stop contract: the descriptor dies only
        // with a provably-gone process — a worker that missed the shutdown stays adoptable.
        self.retire_worker_after_stop(resident, false).await;
        // A client-owned (ephemeral) worker's scheduled jobs die with the
        // registration (TS `cancelEphemeralWorkerScheduledJobs`).
        let ephemeral = resident.descriptor.lock().await.owner_client_id.is_some();
        if ephemeral {
            self.finalize_owned_stop(resident).await;
        }
        self.registry.remove(&resident.worker_id).await;
        self.registry.forget(&resident.worker_id).await;
        // The residency change lands in the scheduled-jobs invalidation (TS
        // `broadcastHeartbeatsChanged`): the stopped session's durable jobs are passive
        // from here on, so a snapshot from while it was live must not be served again.
        self.broadcast_heartbeats_changed();
        // TS `flipWorkerRosterEntriesInactive`: the stopped worker's rows settle in place —
        // owned non-ephemeral, non-queued rows passivate and keep their model/thinking/cwd;
        // tombstoned, queued, and ephemeral rows die with the stop.
        self.passivate_roster_worker(&resident.worker_id, ephemeral)
            .await;
        Ok(())
    }

    /// Delete one stopped worker's descriptor only after its process is provably gone (TS
    /// `stopWorkerUntracked`'s contract): deleting the descriptor of a live worker orphans
    /// it behind its lease. Returns whether the descriptor was deleted or already absent.
    pub(super) async fn retire_worker_after_stop(
        self: &Arc<Self>,
        resident: &Arc<ResidentWorker>,
        keep_interrupted_work: bool,
    ) -> bool {
        let (pid, start_id, recovery_journal_path, no_session) = {
            let descriptor = resident.descriptor.lock().await;
            (
                descriptor.pid as u32,
                descriptor.process_start_id.clone(),
                descriptor.recovery_journal_path.clone(),
                descriptor.create_command.no_session == Some(true),
            )
        };
        // An unobservable identity never receives the escalation's signals; a live process
        // behind such a pid keeps its tombstoned descriptor like a SIGKILL survivor (the
        // next boot retries the stop).
        let alive_unverified = (start_id.is_none()
            || crate::lease::get_process_start_id(pid).is_none())
            && crate::lease::is_process_alive(pid).unwrap_or(false);
        match crate::boot_reap::stop_process(pid, start_id.clone()).await {
            crate::boot_reap::ReapOutcome::Survived => {
                self.log_line(&format!(
                    "session worker {} survived the shutdown escalation; descriptor tombstoned for the next boot",
                    resident.worker_id
                ));
                false
            }
            _ if alive_unverified => {
                self.log_line(&format!(
                    "session worker {} cannot be identity-verified; descriptor tombstoned for the next boot",
                    resident.worker_id
                ));
                false
            }
            _ => {
                // The worker is provably gone, so its kernels can no longer
                // run their teardown reap: kill the `bash()` groups they
                // journaled before the descriptor dies with its files.
                self.reap_dead_worker_orphans(resident).await;
                if keep_interrupted_work
                    && !no_session
                    && crate::journal::WorkerRecoveryJournal::read_interrupted(Path::new(
                        &recovery_journal_path,
                    ))
                {
                    // A shutdown-continued worker keeps descriptor and journal so
                    // the next boot can adopt the interrupted work. An in-memory
                    // noSession worker has no saved conversation to adopt.
                    let mut descriptor = resident.descriptor.lock().await;
                    descriptor.stop_requested_at = None;
                    descriptor.archive_on_stop = None;
                    let _ = persist_worker(&resident.descriptor_path, &descriptor);
                    return false;
                }
                // Metadata retirement historically treats failed liveness probes
                // as gone. Journal deletion needs positive owner-death evidence:
                // an unobservable process may still be writing durable work.
                if RecordedProcess::probe(pid, start_id.as_deref()) == RecordedProcess::Gone {
                    let _ = std::fs::remove_file(&recovery_journal_path);
                }
                match std::fs::remove_file(&resident.descriptor_path) {
                    Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                        self.log_line(&format!(
                            "failed to retire the descriptor of session worker {}: {error}; descriptor kept",
                            resident.worker_id
                        ));
                        return false;
                    }
                    Ok(()) | Err(_) => {}
                }
                // The identity-pending side record dies with the descriptor it shadows
                // (an orphaned pending would shadow the next identity).
                let _ = crate::descriptor::clear_identity_pending(&resident.descriptor_path);
                // The reaper alone owns orphan-journal removal. A read or
                // identity-verified kill failure must preserve its retry records.
                true
            }
        }
    }

    /// Kill the `bash()` process groups a provably-dead worker's kernels
    /// journaled (TS `recoverUncertainWorkerOperations`' orphan sweep):
    /// a worker killed without its shutdown hook leaves them behind, and
    /// only the supervisor still knows the journal's path.
    pub(super) async fn reap_dead_worker_orphans(self: &Arc<Self>, resident: &Arc<ResidentWorker>) {
        // Capture one generation: a concurrent retry or registration may
        // replace the descriptor while the blocking identity probe runs.
        let (pid, start_id, orphan_path) = {
            let descriptor = resident.descriptor.lock().await;
            (
                descriptor.pid,
                descriptor.process_start_id.clone(),
                descriptor.orphan_process_journal_path.clone(),
            )
        };
        let Some(orphan_path) = orphan_path else {
            return;
        };
        let Ok(worker_pid) = i32::try_from(pid) else {
            return;
        };
        // The reap is blocking file I/O and kill signals (and on macOS a
        // `ps` probe): keep it off the async executor, as the adoption
        // identity probes do.
        let _ = tokio::task::spawn_blocking(move || {
            // Stop escalation and adopted-process watch failures do not
            // prove death. The proof and reap must use the same owner pid.
            if RecordedProcess::probe(worker_pid as u32, start_id.as_deref())
                != RecordedProcess::Gone
            {
                return;
            }
            pa_core::kernel::orphan_journal::reap_worker_orphan_processes(
                Path::new(&orphan_path),
                worker_pid,
            );
        })
        .await;
    }
}

/// Whether a worker process is provably gone (the journal-owner rule: dead, or its pid now
/// belongs to another process). Pid 0 records no identity and is never proof.
pub(super) async fn worker_process_gone(pid: u64, start_id: Option<String>) -> bool {
    let Ok(pid) = u32::try_from(pid) else {
        return false;
    };
    if pid == 0 {
        return false;
    }
    // On macOS the start-id probe shells out to `ps`: keep it off the executor.
    tokio::task::spawn_blocking(move || {
        RecordedProcess::probe(pid, start_id.as_deref()) == RecordedProcess::Gone
    })
    .await
    .unwrap_or(false)
}

/// The real graceful-stop transport (spec §5 `Stopping`): the routed
/// `shutdown` request - the worker's handler is the flush barrier (it
/// persists the recovery journal and finalizes telemetry before replying) -
/// and a pid/start-id liveness poll for the exit wait (a foreign process
/// cannot be waited on directly). The stop is marked intentional before the
/// request so the monitor never races an exit into a crash-restart.
impl crate::update_stop::WorkerStopTransport for std::sync::Arc<Supervisor> {
    async fn request_shutdown(
        &self,
        resident: &Arc<ResidentWorker>,
        timeout: Duration,
    ) -> Result<()> {
        resident.transition(WorkerTransition::RequestStop);
        let response = self
            .route_command_typed(
                resident,
                "shutdown",
                json!({}),
                timeout.as_millis() as u64,
                RouteAdmission::SupervisorInternal,
            )
            .await?;
        if !response.success {
            anyhow::bail!(
                "worker {} refused the graceful stop: {}",
                resident.worker_id,
                response.error.unwrap_or_default()
            );
        }
        Ok(())
    }

    async fn wait_exit(&self, resident: &Arc<ResidentWorker>, timeout: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let (pid, start_id) = {
                let descriptor = resident.descriptor.lock().await;
                (descriptor.pid, descriptor.process_start_id.clone())
            };
            let alive = is_process_alive(pid as u32).unwrap_or(false)
                && start_id.as_deref().is_none_or(|start| {
                    crate::protocol::process_start_id(pid as u32).as_deref() == Some(start)
                });
            if !alive {
                return true;
            }
            if tokio::time::Instant::now() + WORKER_EXIT_POLL >= deadline {
                return false;
            }
            tokio::time::sleep(WORKER_EXIT_POLL).await;
        }
    }
}

/// How often the graceful-stop exit wait polls worker process liveness.
const WORKER_EXIT_POLL: Duration = Duration::from_millis(250);

mod launch;
pub(crate) use launch::RosterFamilySeedOwner;
pub(super) use launch::{probe_worker_socket, worker_connect_deadline};

#[cfg(all(test, unix))]
mod tests;
