use super::{
    anyhow, create_command_payload, json, persist_worker, persist_worker_at, probe_worker_socket,
    Arc, Command, Context, DaemonWorkerLifecycle, Ordering, OrphanGeneration, PathBuf,
    ResidentWorker, Result, RouteAdmission, SpawnedWorker, Supervisor, TempSync,
    TypedCreateRejection, Value, WorkerTransition, ROUTE_TIMEOUT_MS, WORKER_REQUEST_TIMEOUT_MS,
};

/// Compose the worker spawn env (TS `launchWorker`'s merged env,
/// `daemon-supervisor.ts`): the daemon's own process env stays the
/// inherited base, the client-forwarded launch env rides over it, and
/// the internal identity overrides ride over both — then `RLM_DEPTH`
/// never survives: a client may itself run inside an agent (its env
/// carries the recursion marker), and a worker that inherited it would
/// stamp every root session it creates with a stale depth (audit #9).
pub(super) fn apply_worker_env(
    command: &mut Command,
    client_launch_env: Option<&std::collections::BTreeMap<String, String>>,
    internal_launch_env: std::collections::BTreeMap<String, String>,
) {
    if let Some(env) = client_launch_env {
        command.envs(env);
    }
    command.envs(internal_launch_env);
    command.env_remove("RLM_DEPTH");
}

impl Supervisor {
    /// Spawn a fresh worker process, connect, and replay the durable create.
    pub(crate) async fn relaunch_worker(
        self: &Arc<Self>,
        resident: &Arc<ResidentWorker>,
    ) -> Result<SpawnedWorker> {
        if self.is_stopping(resident) {
            return Err(anyhow!("supervisor is shutting down"));
        }
        // The replacement's create replay is pending: routed client commands must wait
        // for the replayed session (the replacement-aware route gates on this).
        resident.transition(WorkerTransition::SessionReplaying);
        // The old worker is gone for good: a run with a pending abort is declared
        // terminal HERE, before the create payload is built, so the journal record
        // rides this replay even when the dead connection's EOF is late.
        self.declare_compaction_terminal(resident, || resident.compaction.observe_worker_gone())
            .await;
        let deadline = self.connect_deadline();
        // The relaunch REPLACES an established, already-durable
        // descriptor: its spawn record keeps the synced persist (the
        // fresh create is the only launch class that rides the unsynced
        // TS `persistWorker` shape).
        let child = self
            .spawn_worker_process(resident, deadline, TempSync::Synced)
            .await?;
        if let Err(error) = self.connect_worker(resident, deadline).await {
            // Never leave a spawned-but-unwired worker process behind.
            let mut child = child;
            let _ = child.kill().await;
            return Err(error);
        }
        let (payload, injected_compaction_abort) = {
            let descriptor = resident.descriptor.lock().await;
            let mut payload = create_command_payload(&descriptor.create_command);
            // The pending terminal record rides the create replay: the replacement
            // discloses the aborted run in the rebuilt transcript, and the record is
            // consumed by the reply.
            let pending = {
                match self.with_compaction_journal(|journal| {
                    Ok(journal
                        .pending(&descriptor.root_active_session_id)?
                        .cloned())
                }) {
                    Ok(pending) => pending,
                    Err(error) => {
                        self.log_line(&format!(
                            "terminal compaction journal retry failed for {}: {error:#}",
                            descriptor.root_active_session_id
                        ));
                        None
                    }
                }
            };
            if let Some(record) = pending {
                // `declaredAt` is the disclosure row's identity: the replacement stamps it
                // into the persisted entry, so a replay of the same declaration is idempotent.
                payload["interruptedCompaction"] = serde_json::json!({
                    "reason": record.reason,
                    "sessionFile": record.session_file,
                    "declaredAt": record.declared_at,
                });
                (payload, Some(descriptor.root_active_session_id.clone()))
            } else {
                (payload, None)
            }
        };
        let response = match self
            .route_command_typed(
                resident,
                "create",
                payload,
                WORKER_REQUEST_TIMEOUT_MS,
                RouteAdmission::SupervisorInternal,
            )
            .await
        {
            Ok(response) => response,
            // The replay never answered: the freshly spawned worker is not supervised by the
            // monitor path, so it must die with the relaunch attempt instead of orphaning.
            Err(error) => {
                let mut child = child;
                let _ = child.kill().await;
                return Err(error);
            }
        };
        if self.is_stopping(resident) {
            // A shutdown raced the relaunch: stop the freshly spawned worker
            // instead of leaving it running with nobody supervising it.
            let _ = self
                .route_command_typed(
                    resident,
                    "shutdown",
                    json!({}),
                    ROUTE_TIMEOUT_MS,
                    RouteAdmission::SupervisorInternal,
                )
                .await;
            let mut child = child;
            let _ = child.kill().await;
            return Err(anyhow!("supervisor is shutting down"));
        }
        if !response.success {
            // Same rule as the route error above: a worker whose create replay failed must
            // not be left running; a typed rejection relays verbatim like the launch path.
            let mut child = child;
            let _ = child.kill().await;
            return Err(match response.error_info {
                Some(error_info) => {
                    let message = response.error.clone().unwrap_or_default();
                    let headline = message.lines().next().unwrap_or_default();
                    self.log_line(&format!("relaunch create refused — {headline}"));
                    TypedCreateRejection {
                        message,
                        error_info,
                    }
                    .into()
                }
                None => anyhow!(
                    "worker create failed on relaunch: {}",
                    response.error.unwrap_or_default()
                ),
            });
        }
        // The create replay consumed the terminal record only when the disclosure it
        // carried is durable; a replay whose persist failed keeps the record pending.
        if let Some(root_active_session_id) = injected_compaction_abort {
            let persisted = response
                .data
                .as_ref()
                .and_then(|data| data.get("interruptedCompactionPersisted"))
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            if persisted {
                if let Err(error) =
                    self.with_compaction_journal(|journal| journal.consume(&root_active_session_id))
                {
                    self.log_line(&format!(
                        "terminal compaction journal consume failed for {root_active_session_id}: {error:#}"
                    ));
                }
            } else {
                self.log_line(&format!(
                    "terminal compaction disclosure did not persist for {root_active_session_id}; the record stays pending for the next replacement"
                ));
            }
        }
        let mut descriptor = resident.descriptor.lock().await;
        descriptor.lifecycle = DaemonWorkerLifecycle::Ready;
        // The persisted failure count stays: the give-up cap and any
        // adoption decision read the real history, not a relaunch-blanked one.
        let _ = persist_worker(&resident.descriptor_path, &descriptor);
        drop(descriptor);
        // The replayed create restored the session: routed client commands
        // may run against this worker again.
        resident.transition(WorkerTransition::SessionReady);
        // The replacement is identity-complete and its replay answered: record the binding
        // now — the boot registration carries no session id, so this retargets every
        // stale client id.
        {
            let descriptor = resident.descriptor.lock().await;
            self.record_session_binding(
                &resident.worker_id,
                descriptor.root_session_id.as_deref(),
                descriptor.session_file.as_deref(),
            );
        }
        Ok(child)
    }

    pub(in crate::supervisor) async fn spawn_worker_process(
        self: &Arc<Self>,
        resident: &Arc<ResidentWorker>,
        connect_deadline: tokio::time::Instant,
        spawn_record_sync: TempSync,
    ) -> Result<SpawnedWorker> {
        // One env definition for spawn and for the update roster's `launch_env` row
        // (spec §8: "env snapshot to respawn the worker identically").
        let (worker_socket, cwd, launch_env, orphan_path) = {
            let mut descriptor = resident.descriptor.lock().await.clone();
            // Each process lifetime owns a different file. An old owner's
            // in-flight reap must never clear a replacement's journal.
            let orphan_path = crate::journal::orphan_journal_path(
                &self.descriptor_dir,
                &format!("{}-{}", resident.worker_id, uuid::Uuid::new_v4()),
            )
            .to_string_lossy()
            .into_owned();
            descriptor.orphan_process_journal_path = Some(orphan_path.clone());
            (
                PathBuf::from(&descriptor.socket_path),
                descriptor
                    .create_command
                    .rest
                    .get("cwd")
                    .and_then(Value::as_str)
                    .unwrap_or("/")
                    .to_string(),
                crate::descriptor::worker_launch_env(
                    &self.options.agent_dir,
                    &self.options.socket_path.to_string_lossy(),
                    &uuid::Uuid::new_v4().to_string(),
                    &descriptor,
                ),
                orphan_path,
            )
        };

        let executable = std::env::current_exe().context("resolve pa-daemon executable")?;
        let stderr_log_path =
            crate::worker_stderr::log_path(&self.options.agent_dir, &resident.worker_id);
        let stderr_log = crate::worker_stderr::open_for_spawn(&stderr_log_path)?;
        // The client launch env travels from the resident (TS `launchEnv`).
        let client_launch_env = resident
            .launch_env
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let mut command = Command::new(&executable);
        command.arg("worker");
        apply_worker_env(&mut command, client_launch_env.as_ref(), launch_env);
        command
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            // The worker's stderr lands in its per-worker log (a detached supervisor has no
            // inherited stderr): the launch failure errors below tail this file.
            .stderr(std::process::Stdio::from(stderr_log));
        if std::path::Path::new(&cwd).is_dir() {
            command.current_dir(&cwd);
        }
        // Detached and window-hidden, the TS worker spawn (`spawnHidden`, `{ detached: true }`):
        // the worker leaves the supervisor's console group and shows no fresh console.
        pa_core::platform::process::set_new_process_group(command.as_std_mut());
        let child = command
            .spawn()
            .with_context(|| format!("spawn session worker {}", resident.worker_id))?;
        let child = SpawnedWorker {
            orphan_generation: OrphanGeneration {
                pid: child.id().unwrap_or(0),
                path: orphan_path.clone(),
            },
            child,
        };
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_millis() as u64);
        resident.spawned_at_ms.store(now_ms, Ordering::SeqCst);
        if std::env::var("PA_DAEMON_DEBUG").is_ok() {
            eprintln!("[supervisor] spawned worker pid {:?}", child.id());
        }
        let spawn_record = {
            let mut descriptor = resident.descriptor.lock().await;
            // Capture the child's start identity alongside its pid (TS `getProcessStartId`
            // at spawn): the holder checks need it to recognize a recycled pid.
            let child_pid = child.id().unwrap_or(0);
            descriptor.pid = u64::from(child_pid);
            descriptor.process_start_id = crate::protocol::process_start_id(child_pid);
            // Publish the path with its owner identity, never against the
            // previous generation's pid before the spawn succeeds.
            descriptor.orphan_process_journal_path = Some(orphan_path);
            descriptor.lifecycle = DaemonWorkerLifecycle::Starting;
            // The spawn record's durability is per launch class
            // (`spawn_record_sync`): a fresh create rides the TS
            // `persistWorker` shape — the atomic rename without the
            // pre-rename fsync (TS's `writeFileAtomicSync` fsync is
            // opt-in and the descriptor family never requests it) — and
            // the create-completion persist (`launch_worker`'s
            // post-create write) re-establishes the durable write as the
            // metadata-survival barrier. A relaunch REPLACES an
            // established, already-durable descriptor: it keeps the
            // synced persist, because a torn unsynced replacement would
            // lose the descriptor's whole payload — the recovery journal
            // pointer and the durable create command the next boot's
            // revival replays.
            persist_worker_at(&resident.descriptor_path, &descriptor, spawn_record_sync)
        };
        // Fail closed: a spawn record that could not land would leave the
        // successor boot adopting this pid as live (or a recycled pid as the
        // worker), so the launch is rolled back instead of left unrecorded.
        if let Err(error) = spawn_record {
            let mut child = child;
            let _ = child.kill().await;
            return Err(error).context("persist spawned worker identity");
        }

        // A worker that never comes up inside the connect budget is killed here, so a
        // stuck child never outlives its failed launch.
        if let Err(error) =
            probe_worker_socket(&resident.worker_id, &worker_socket, connect_deadline).await
        {
            let mut child = child;
            let _ = child.kill().await;
            return Err(crate::worker_stderr::not_ready_with_tail(
                error,
                &stderr_log_path,
            ));
        }
        Ok(child)
    }
}
