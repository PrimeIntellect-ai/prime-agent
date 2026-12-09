use std::sync::Arc;

use super::{
    anyhow, json, load_descriptors, response_failure, response_success, socket,
    worker_connect_deadline, Context, DaemonCommand, DaemonResponse, DaemonWorkerLifecycle,
    Duration, Ordering, Path, PathBuf, ResidentWorker, Result, Supervisor, Value,
    WorkerRegistration, WorkerTransition,
};

fn recorded_process_alive(
    alive: Option<bool>,
    expected: Option<&str>,
    observed: Option<&str>,
) -> bool {
    alive != Some(false) && (expected.is_none() || observed.is_none() || expected == observed)
}

#[cfg(test)]
mod recorded_process_tests {
    use super::recorded_process_alive;

    #[test]
    fn unobservable_start_id_keeps_live_tombstone_owned_by_recorded_pid() {
        assert!(recorded_process_alive(Some(true), Some("original"), None));
        assert!(recorded_process_alive(None, Some("original"), None));
        assert!(recorded_process_alive(Some(true), None, None));
        assert!(recorded_process_alive(
            Some(true),
            Some("original"),
            Some("original")
        ));
        assert!(!recorded_process_alive(
            Some(true),
            Some("original"),
            Some("recycled")
        ));
        assert!(!recorded_process_alive(Some(false), Some("original"), None));
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(super) enum AdoptionBoot {
    UpdateRoster {
        kept: Arc<std::collections::HashSet<String>>,
    },
    PlainStartup,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum AdoptionOutcome {
    AdoptedLive,
    Revived,
    SkippedIdle,
    Stopped,
    Failed,
}

impl Supervisor {
    #[allow(clippy::too_many_arguments)]
    fn note_worker_adoption(
        &self,
        boot: &str,
        adopted_live: usize,
        revived: usize,
        skipped_idle: usize,
        stopped: usize,
        failed: usize,
    ) {
        if let Some(client) = &*self.telemetry.lock().unwrap() {
            pa_core::session_engine::telemetry::track_worker_adoption(
                client,
                boot,
                adopted_live,
                revived,
                skipped_idle,
                stopped,
                failed,
            );
        }
    }

    pub(super) async fn adopt_persisted_workers(self: &Arc<Self>, boot: AdoptionBoot) {
        let descriptors = load_descriptors(&self.descriptor_dir, &self.options.socket_path);
        let adopted_live = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let revived = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let skipped_idle = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let stopped = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let failed = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let jobs: Vec<_> = descriptors
            .into_iter()
            .map(|(path, descriptor)| {
                let supervisor = Arc::clone(self);
                let boot = boot.clone();
                let adopted_live = Arc::clone(&adopted_live);
                let revived = Arc::clone(&revived);
                let skipped_idle = Arc::clone(&skipped_idle);
                let stopped = Arc::clone(&stopped);
                let failed = Arc::clone(&failed);
                move || async move {
                    let outcome = supervisor
                        .adopt_persisted_worker(path, descriptor, boot)
                        .await;
                    let counter = match outcome {
                        AdoptionOutcome::AdoptedLive => adopted_live,
                        AdoptionOutcome::Revived => revived,
                        AdoptionOutcome::SkippedIdle => skipped_idle,
                        AdoptionOutcome::Stopped => stopped,
                        AdoptionOutcome::Failed => failed,
                    };
                    counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
            })
            .collect();
        crate::recovery_pacing::run_bounded(jobs, crate::recovery_pacing::ADOPTION_CONCURRENCY)
            .await;
        let adopted_live = adopted_live.load(std::sync::atomic::Ordering::Relaxed);
        let revived = revived.load(std::sync::atomic::Ordering::Relaxed);
        let skipped_idle = skipped_idle.load(std::sync::atomic::Ordering::Relaxed);
        let stopped = stopped.load(std::sync::atomic::Ordering::Relaxed);
        let failed = failed.load(std::sync::atomic::Ordering::Relaxed);
        if adopted_live + revived + skipped_idle + stopped + failed > 0 {
            let boot_label = match boot {
                AdoptionBoot::UpdateRoster { .. } => "update",
                AdoptionBoot::PlainStartup => "plain",
            };
            self.note_worker_adoption(
                boot_label,
                adopted_live,
                revived,
                skipped_idle,
                stopped,
                failed,
            );
        }
        for resident in self.registry.list().await {
            self.schedule_owned_worker_cleanup(&resident).await;
        }
        self.spawn_roster_boot_seed();
    }

    async fn recorded_worker_is_gone(&self, resident: &Arc<ResidentWorker>) -> bool {
        let (pid, expected) = {
            let descriptor = resident.descriptor.lock().await;
            (descriptor.pid, descriptor.process_start_id.clone())
        };
        let Ok(pid) = u32::try_from(pid) else {
            return false;
        };
        tokio::task::spawn_blocking(move || {
            let alive = crate::lease::is_process_alive(pid).ok();
            let observed = crate::lease::get_process_start_id(pid);
            !recorded_process_alive(alive, expected.as_deref(), observed.as_deref())
        })
        .await
        .unwrap_or(false)
    }

    async fn adopt_persisted_worker(
        self: &Arc<Self>,
        path: PathBuf,
        descriptor: crate::descriptor::WorkerDescriptor,
        boot: AdoptionBoot,
    ) -> AdoptionOutcome {
        let worker_id = descriptor.worker_id.clone();
        let guard = self.registry.adoption_guard(&worker_id).await;
        if self.registry.get(&worker_id).await.is_some() {
            self.log_line(&format!(
                "session worker {worker_id} already registered; skipping descriptor adoption"
            ));
            return AdoptionOutcome::AdoptedLive;
        }
        let socket_path = PathBuf::from(&descriptor.socket_path);
        let tombstoned = descriptor.stop_requested_at.is_some();
        let recorded_process_alive = if tombstoned {
            let pid = descriptor.pid as u32;
            let expected = descriptor.process_start_id.clone();
            tokio::task::spawn_blocking(move || {
                recorded_process_alive(
                    crate::lease::is_process_alive(pid).ok(),
                    expected.as_deref(),
                    crate::lease::get_process_start_id(pid).as_deref(),
                )
            })
            .await
            .unwrap_or(true)
        } else {
            true
        };
        let alive = (descriptor.stop_requested_at.is_none() || recorded_process_alive)
            && socket::can_connect(&socket_path, Duration::from_millis(500)).await;
        let pid = descriptor.pid;
        let orphan_generation = super::supervision::OrphanGeneration::from_descriptor(&descriptor);
        let journal_path = PathBuf::from(&descriptor.recovery_journal_path);
        let resident = ResidentWorker::new(worker_id.clone(), descriptor, path);
        self.apply_identity_pending(&resident).await;
        if resident.descriptor.lock().await.stop_requested_at.is_some() {
            self.finish_tombstoned_stop(&resident, alive).await;
            return AdoptionOutcome::Stopped;
        }
        let (result, revived_child) = if alive {
            let adopted = self
                .connect_worker(&resident, worker_connect_deadline())
                .await;
            if adopted.is_ok() {
                if !self.refresh_roster_entry(&resident).await {
                    resident.mark_identity_quarantined();
                    self.spawn_identity_reconciliation_retry(&resident);
                    self.log_line(&format!(
                        "session worker {worker_id}: the boot reconciliation pull failed; the resident is quarantined from routing until the live state lands"
                    ));
                }
                resident.transition(WorkerTransition::SessionReady);
            }
            (adopted, None)
        } else {
            if self.recorded_worker_is_gone(&resident).await {
                self.reap_dead_worker_orphans(&resident).await;
            }
            let interrupted =
                crate::journal::WorkerRecoveryJournal::read_interrupted(&journal_path);
            let kept = match &boot {
                AdoptionBoot::UpdateRoster { kept } => kept.contains(&worker_id),
                AdoptionBoot::PlainStartup => false,
            };
            if !interrupted && !kept {
                self.log_line(&format!(
                    "session worker {worker_id} was idle at exit; not revived (reopens on the next client open)"
                ));
                return AdoptionOutcome::SkippedIdle;
            }
            let busy_recorded_at =
                crate::journal::WorkerRecoveryJournal::latest_busy_recorded_at(&journal_path);
            let gated = resident.descriptor.lock().await;
            let veto = crate::revival_gate::revival_veto(
                &self.options.agent_dir,
                &gated,
                kept,
                busy_recorded_at.as_deref(),
            );
            drop(gated);
            if let Some(veto) = veto {
                self.log_line(&format!(
                    "session worker {worker_id} not revived: {}",
                    veto.log_reason()
                ));
                return AdoptionOutcome::SkippedIdle;
            }
            match self.relaunch_worker(&resident).await {
                Ok(child) => (Ok(()), Some(child)),
                Err(error) => (Err(error), None),
            }
        };
        let outcome = match result {
            Ok(()) => {
                self.registry.insert(Arc::clone(&resident)).await;
                match revived_child {
                    Some(child) => {
                        let child_pid = child.id().unwrap_or(0);
                        self.spawn_monitor(
                            Arc::clone(&resident),
                            Some(child),
                            u64::from(child_pid),
                            None,
                        );
                    }
                    None => self.spawn_monitor(Arc::clone(&resident), None, pid, orphan_generation),
                }
                self.refresh_roster_entry(&resident).await;
                if let Some(session_file) = resident.descriptor.lock().await.session_file.clone() {
                    if let Some(stem) = Path::new(&session_file)
                        .file_stem()
                        .map(|stem| stem.to_string_lossy().to_string())
                    {
                        self.restore.settle_adopted(&stem);
                    }
                }
                self.log_line(&format!(
                    "adopted session worker {worker_id} (was alive: {alive})"
                ));
                if alive {
                    AdoptionOutcome::AdoptedLive
                } else {
                    AdoptionOutcome::Revived
                }
            }
            Err(error) => {
                self.log_line(&format!("could not adopt worker {worker_id}: {error:#}"));
                AdoptionOutcome::Failed
            }
        };
        drop(guard);
        outcome
    }

    pub(super) async fn handle_worker_register(
        self: &Arc<Self>,
        command_id: &str,
        type_name: &str,
        command: &DaemonCommand,
    ) -> DaemonResponse {
        let DaemonCommand::WorkerRegister {
            active_session_id,
            session_id,
            socket_path,
            worker_instance_id,
            token,
            pid,
            ..
        } = command
        else {
            return response_failure(Some(command_id), type_name, "not a registration", None);
        };
        let fail = |error: &str| response_failure(Some(command_id), type_name, error, None);
        if self.shutting_down.load(Ordering::SeqCst) {
            return fail("Supervisor is shutting down");
        }
        if active_session_id.is_empty() || socket_path.is_empty() || *pid == 0 {
            return fail("Session worker registration is missing identity fields");
        }
        let worker_instance_id =
            (!worker_instance_id.is_empty()).then(|| worker_instance_id.clone());
        let registration = WorkerRegistration {
            active_session_id: active_session_id.clone(),
            session_id: session_id
                .clone()
                .filter(|value: &String| !value.is_empty()),
            socket_path: socket_path.clone(),
            worker_instance_id: worker_instance_id.clone(),
            pid: *pid,
        };
        let guard = self.registry.adoption_guard(active_session_id).await;
        let (resident, re_arm_monitor) = match self.registry.get(active_session_id).await {
            Some(resident) => {
                let pid_changed = resident.descriptor.lock().await.pid != *pid;
                (resident, pid_changed)
            }
            None => match self.adopt_registered_worker(&registration, token).await {
                Ok(resident) => (resident, false),
                Err(error) => {
                    let message = format!("{error:#}");
                    if message.starts_with(crate::registration::UNKNOWN_SESSION_WORKER_PREFIX) {
                        self.log_line(&format!(
                            "session worker {active_session_id} registration refused; the worker retires"
                        ));
                        self.note_daemon_event("registration_refused", None);
                    }
                    return fail(&message);
                }
            },
        };
        // The registration's durable id is optional on the wire: a re-registering worker
        // that does not report it still owns its persisted descriptor. Both reads share
        // this one lock acquisition — a second one let the create path race into a stall.
        let (durable_session_id, orphan_generation) = {
            let mut descriptor = resident.descriptor.lock().await;
            if token.as_str() != descriptor.authentication_token {
                return fail("Session worker authentication failed");
            }
            // A registrant must not inherit the predecessor's journal merely
            // because registration updates its pid. Spawn publishes the path
            // and pid together; only that already-matching pair is cleanup evidence.
            let orphan_generation =
                super::supervision::OrphanGeneration::from_descriptor(&descriptor)
                    .filter(|generation| u64::from(generation.pid) == *pid);
            let previous_worker_instance_id = descriptor.worker_instance_id.clone();
            // A REPLACEMENT registration flips the roster's stale-delta slot to the replacement
            // BEFORE it is exposed anywhere: a predecessor's pull or frame still in flight must
            // meet the slot naming the replacement; a re-register keeps it untouched.
            if previous_worker_instance_id.as_deref() != worker_instance_id.as_deref() {
                let replacement = worker_instance_id.clone().unwrap_or_default();
                let mut roster = self.roster.lock().unwrap();
                roster.note_worker_generation(&resident.worker_id, &replacement);
            }
            if descriptor.pid != *pid {
                // The old monitor retains the predecessor's cleanup identity.
                // The registrant's path is unknown: reserve an unused generation
                // path so boot backfill cannot restore the predecessor's legacy
                // path. This does not claim the live registrant writes this file.
                descriptor.orphan_process_journal_path = Some(
                    crate::journal::orphan_journal_path(
                        &self.descriptor_dir,
                        &format!("{}-{}", descriptor.worker_id, uuid::Uuid::new_v4()),
                    )
                    .to_string_lossy()
                    .into_owned(),
                );
            }
            descriptor.pid = *pid;
            if let Some(start_id) = crate::protocol::process_start_id(*pid as u32) {
                descriptor.process_start_id = Some(start_id);
            }
            descriptor.socket_path.clone_from(socket_path);
            descriptor
                .worker_instance_id
                .clone_from(&worker_instance_id);
            if let Some(session_id) = &registration.session_id {
                descriptor.root_session_id = Some(session_id.clone());
            }
            descriptor.lifecycle = DaemonWorkerLifecycle::Ready;
            // A (re-)registered worker refreshes its binding: the id stays addressable
            // with its current durable identity; a newly owned session file supersedes.
            self.record_session_binding(
                active_session_id,
                descriptor.root_session_id.as_deref(),
                descriptor.session_file.as_deref(),
            );
            // The registration refreshes the resident in memory only — no
            // persist here. The spawn record already carries the
            // launch-time identity (pid, socket), and the create-completion
            // persist (`launch_worker`'s post-create write) owns the next
            // durable state — `Ready` with the session identity — as the
            // metadata-survival barrier. The boot scan adopts a live worker
            // socket-first regardless of the recorded lifecycle, and a dead
            // worker's recovery replays the durable create command.
            let durable_session_id = match registration.session_id.clone() {
                Some(session_id) => Some(session_id),
                None => descriptor
                    .session_file
                    .clone()
                    .as_deref()
                    .and_then(|file| Path::new(file).file_stem())
                    .map(|stem| stem.to_string_lossy().to_string()),
            };
            (durable_session_id, orphan_generation)
        };
        if re_arm_monitor {
            self.spawn_monitor(Arc::clone(&resident), None, *pid, orphan_generation);
        }
        let record = self.registry.record_registration(registration).await;
        if let Some(session_id) = durable_session_id {
            self.restore.settle_adopted(&session_id);
        }
        let verb = if record.epoch > 1 {
            "re-registered"
        } else {
            "registered"
        };
        self.log_line(&format!(
            "session worker {active_session_id} {verb} (epoch {}, pid {pid})",
            record.epoch
        ));
        drop(guard);
        if record.epoch == 1
            && !resident
                .roster_family_seed_owned_by_create
                .load(Ordering::SeqCst)
        {
            let family_root = {
                let descriptor = resident.descriptor.lock().await;
                descriptor
                    .session_file
                    .clone()
                    .or_else(|| descriptor.create_command.session_path.clone())
            };
            if let Some(root) = family_root {
                self.spawn_roster_registration_seed(Path::new(&root));
            }
        }
        // Reports sent while no supervisor listened are lost (a restart, or a
        // worker kept across an update that sends none): reconcile the
        // family's shards with their transcripts, detached from the reply.
        let usage_root = resident.descriptor.lock().await.session_file.clone();
        if let Some(root) = usage_root {
            let supervisor = Arc::clone(self);
            drop(tokio::spawn(async move {
                let moved = supervisor.reconcile_usage(Path::new(&root)).await;
                supervisor.push_spend(&moved);
            }));
        }
        self.refresh_roster_entry(&resident).await;
        response_success(
            Some(command_id),
            type_name,
            Some(json!({
                "workerId": active_session_id,
                "sessionId": session_id,
                "supervisorGeneration": format!("sup:{}", std::process::id()),
                "supervisorPid": std::process::id(),
                "epoch": record.epoch,
            })),
        )
    }

    async fn adopt_registered_worker(
        self: &Arc<Self>,
        registration: &WorkerRegistration,
        token: &str,
    ) -> Result<Arc<ResidentWorker>> {
        let descriptor_path = self
            .descriptor_dir
            .join(format!("{}.json", registration.active_session_id));
        let content = match std::fs::read_to_string(&descriptor_path) {
            Ok(content) => content,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(anyhow!(
                    "{}: {}",
                    crate::registration::UNKNOWN_SESSION_WORKER_PREFIX,
                    registration.active_session_id
                ));
            }
            Err(error) => {
                return Err(anyhow!(
                    "descriptor read failed for {}: {error}",
                    registration.active_session_id
                ));
            }
        };
        let mut descriptor: crate::descriptor::WorkerDescriptor = serde_json::from_str(&content)
            .with_context(|| format!("invalid descriptor {}", descriptor_path.display()))?;
        crate::descriptor::validate_descriptor(&descriptor, &self.options.socket_path)?;
        if token != descriptor.authentication_token.as_str() {
            return Err(anyhow!("Session worker authentication failed"));
        }
        crate::descriptor::backfill_orphan_journal_path(&self.descriptor_dir, &mut descriptor);
        let worker_id = descriptor.worker_id.clone();
        let orphan_generation = super::supervision::OrphanGeneration::from_descriptor(&descriptor)
            .filter(|generation| u64::from(generation.pid) == registration.pid);
        let resident = ResidentWorker::new(
            registration.active_session_id.clone(),
            descriptor,
            descriptor_path,
        );
        self.apply_identity_pending(&resident).await;
        if resident.descriptor.lock().await.stop_requested_at.is_some() {
            {
                let mut descriptor = resident.descriptor.lock().await;
                if descriptor.pid != registration.pid {
                    descriptor.orphan_process_journal_path = Some(
                        crate::journal::orphan_journal_path(
                            &self.descriptor_dir,
                            &format!("{}-{}", descriptor.worker_id, uuid::Uuid::new_v4()),
                        )
                        .to_string_lossy()
                        .into_owned(),
                    );
                    descriptor.pid = registration.pid;
                }
                if let Some(start_id) = crate::lease::get_process_start_id(registration.pid as u32)
                {
                    descriptor.process_start_id = Some(start_id);
                }
                let _ = crate::descriptor::persist_worker(&resident.descriptor_path, &descriptor);
            }
            self.finish_tombstoned_stop(&resident, true).await;
            return Err(anyhow!(
                crate::registration::tombstoned_registration_refusal(
                    &registration.active_session_id
                )
            ));
        }
        self.connect_worker(&resident, worker_connect_deadline())
            .await?;
        if !self.refresh_roster_entry(&resident).await {
            resident.mark_identity_quarantined();
            self.spawn_identity_reconciliation_retry(&resident);
            self.log_line(&format!(
                "session worker {worker_id}: the registration reconciliation pull failed; the resident is quarantined from routing until the live state lands"
            ));
        }
        resident.transition(WorkerTransition::SessionReady);
        self.registry.insert(Arc::clone(&resident)).await;
        self.spawn_monitor(
            Arc::clone(&resident),
            None,
            registration.pid,
            orphan_generation,
        );
        self.log_line(&format!(
            "adopted session worker {worker_id} via self-registration"
        ));
        Ok(resident)
    }

    pub(super) async fn record_rlm_child_admission(
        self: &Arc<Self>,
        command: &DaemonCommand,
        summary: &Value,
    ) -> Result<()> {
        let DaemonCommand::Create {
            name,
            config,
            runtime_metadata,
            ..
        } = command
        else {
            return Ok(());
        };
        let Some(metadata) = runtime_metadata else {
            return Ok(());
        };
        // A refine child records its edge too: the parent's spend folds its
        // planning call, while every edge listing skips the flagged edge.
        let refine_child = match metadata.get("kind").and_then(Value::as_str) {
            Some("subagent") => false,
            Some("refine") => true,
            _ => return Ok(()),
        };
        let child_id = metadata
            .get("rlmChildId")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("RLM child admission is missing rlmChildId"))?
            .to_string();
        let depth = metadata
            .get("rlmDepth")
            .and_then(Value::as_u64)
            .unwrap_or(1) as u32;
        let parent = metadata.get("parentSessionFile").and_then(Value::as_str);
        let child = summary
            .get("sessionFile")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("RLM child admission is missing the child session file"))?;
        let session_name = summary
            .get("sessionName")
            .and_then(Value::as_str)
            .or(name.as_deref())
            .unwrap_or_default()
            .to_string();
        let session_dir = config
            .as_ref()
            .and_then(|config| config.get("sessionDir"))
            .and_then(Value::as_str)
            .map_or_else(
                || {
                    Path::new(child)
                        .parent()
                        .map(|dir| dir.to_string_lossy().to_string())
                        .unwrap_or_default()
                },
                str::to_string,
            );
        // A parent without a session file (a client-owned in-memory
        // session, the ACP `--no-session` shape) has no ledger edge to
        // anchor: the edge is skipped and the child still admits with
        // its display entry. A parent with a session file keeps the hard
        // append failure below.
        match parent.filter(|parent| !parent.is_empty()) {
            Some(parent) => {
                let ledger = self.rlm_spawn_ledger_for(None).await?;
                ledger
                    .append_spawn(&crate::rlm_ledger::RlmSpawnInput {
                        child_id: child_id.clone(),
                        parent: parent.to_string(),
                        child: child.to_string(),
                        depth,
                        name: session_name.clone(),
                        factory: metadata
                            .get("factory")
                            .and_then(|factory| serde_json::from_value(factory.clone()).ok()),
                        decision_child: config
                            .as_ref()
                            .and_then(|config| config.get("decisionChild"))
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                        refine_child,
                    })
                    .inspect_err(|error| {
                        self.log_line(&format!("failed to append RLM ledger spawn: {error:#}"));
                    })?;
            }
            None => {
                self.log_line(&format!(
                    "skipped RLM ledger spawn for {child_id}: the parent session has no session file"
                ));
            }
        }
        let display = crate::rlm_ledger::RlmSubagentDisplayEntry {
            type_tag: "rlm_subagent".to_string(),
            child_id,
            session_name,
            session_dir,
            session_file: child.to_string(),
            rlm_parent_node_id: metadata
                .get("rlmParentNodeId")
                .and_then(Value::as_str)
                .map(str::to_string),
            prompt: metadata
                .get("prompt")
                .and_then(Value::as_str)
                .map(str::to_string),
            spawn_code: metadata
                .get("spawnCode")
                .and_then(Value::as_str)
                .map(str::to_string),
            model: metadata.get("model").cloned(),
            status: "running".to_string(),
            created_at: metadata
                .get("createdAt")
                .and_then(Value::as_u64)
                .unwrap_or_else(crate::util::now_ms),
        };
        let written =
            crate::rlm_ledger::write_rlm_subagent_display(&display).inspect_err(|error| {
                self.log_line(&format!(
                    "failed to persist RLM subagent display entry: {error:#}"
                ));
            })?;
        if !written {
            self.log_line(&format!(
                "skipped RLM subagent display entry for {}: deleted tombstone exists",
                display.child_id
            ));
        }
        Ok(())
    }
}
