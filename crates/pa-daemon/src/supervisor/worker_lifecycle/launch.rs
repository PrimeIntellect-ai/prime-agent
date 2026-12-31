#[cfg(unix)]
use super::super::launch_budget::WORKER_CONNECT_BACKOFF_MS;
use super::super::launch_budget::{
    DEFAULT_WORKER_CONNECT_TIMEOUT_MS, WORKER_CONNECT_PROBE_MS, WORKER_CONNECT_TIMEOUT_ENV,
};
#[cfg(not(unix))]
use super::super::launch_budget::{WORKER_PROBE_BACKOFF_MAX_MS, WORKER_PROBE_BACKOFF_MIN_MS};
use super::{
    anyhow, create_command_payload, json, persist_worker, socket, util, Arc, DaemonCommand,
    DaemonWorkerDescriptor, DaemonWorkerLifecycle, DurableDaemonCreateCommand, Duration,
    EngineModelSelection, Map, Ordering, Path, ResidentWorker, Result, RouteAdmission, Supervisor,
    TempSync, TypedCreateRejection, Value, WorkerTransition, WORKER_REQUEST_TIMEOUT_MS,
};

/// Which admission path publishes a fresh worker's passive family.
pub(crate) enum RosterFamilySeedOwner {
    Create,
    Registration,
}

impl Supervisor {
    /// Launch a brand-new worker for a create command.
    pub(crate) async fn launch_worker(
        self: &Arc<Self>,
        create: &DaemonCommand,
        owner_client_id: Option<String>,
        family_seed_owner: RosterFamilySeedOwner,
    ) -> Result<(Arc<ResidentWorker>, Value)> {
        let DaemonCommand::Create {
            session_path,
            continue_recent,
            no_session,
            name,
            config,
            telemetry_disabled,
            runtime_metadata,
            env,
            launch_env,
            ..
        } = create
        else {
            return Err(anyhow!("launch_worker requires a create command"));
        };
        // The allowlisted client env (the pane identity, e.g. Herdr's
        // `HERDR_*`) re-filtered here (the socket peer is untrusted) and
        // carried on the durable create command: the worker resolves its
        // session's pane identity from the create payload — never from
        // this supervisor process's boot environment (the TS daemon
        // boot-context bug class, not reproduced) — and a respawned
        // worker re-receives the same identity.
        let client_env = env
            .as_ref()
            .map(crate::herdr::filter_client_env)
            .filter(|env| !env.is_empty());
        // The client's launch env (TS `launchEnv`) re-filtered on receipt
        // (the socket peer is untrusted). In-memory only; the lifetime is
        // documented on the `ResidentWorker::launch_env` field.
        let client_launch_env = launch_env
            .clone()
            .map(pa_types::daemon::launch_env::collect_launch_env)
            .filter(|env| !env.is_empty());
        // The shutdown gate: a create dispatched while the supervisor is
        // stopping must never launch a worker the stop pass would miss (a
        // late create racing a shutdown would otherwise orphan its worker
        // process). The command surfaces the same failure as any refused
        // create.
        if self.shutting_down.load(Ordering::SeqCst) {
            return Err(anyhow!(pa_types::daemon::SUPERVISOR_SHUTTING_DOWN_MESSAGE));
        }
        let config_object = config.as_ref().and_then(Value::as_object);
        let explicit_cwd = config_object
            .and_then(|config| config.get("cwd"))
            .and_then(Value::as_str);
        // A path-only reopen follows the session, not the supervisor's launch
        // directory. Pin the file before changing the worker's process cwd so a
        // relative sessionPath still opens the same file. Explicit-cwd creates
        // retain their existing relative-path semantics.
        let session_path = match (session_path, explicit_cwd) {
            (Some(path), None) => Some(
                std::path::absolute(crate::paths::expand_tilde(path)?)?
                    .to_string_lossy()
                    .into_owned(),
            ),
            _ => session_path.clone(),
        };
        let saved_cwd = if explicit_cwd.is_none() {
            session_path
                .as_deref()
                .filter(|path| Path::new(path).is_file())
                .and_then(|path| pa_core::session::manager::read_session_header(Path::new(path)))
                .map(|header| header.cwd)
                .filter(|cwd| !cwd.is_empty())
        } else {
            None
        };
        if let Some(cwd) = saved_cwd.as_ref().filter(|cwd| !Path::new(cwd).is_dir()) {
            return Err(anyhow!(
                "Saved session directory is unavailable: {cwd}. Supply an explicit cwd to reopen elsewhere."
            ));
        }
        let cwd_value = explicit_cwd
            .map(str::to_string)
            .or(saved_cwd)
            .or_else(|| {
                std::env::current_dir()
                    .ok()
                    .map(|p| p.to_string_lossy().to_string())
            })
            .unwrap_or_else(|| "/".to_string());
        let session_dir = config_object
            .and_then(|config| config.get("sessionDir"))
            .and_then(Value::as_str)
            .map(str::to_string);
        let script = config_object
            .and_then(|config| config.get("script"))
            .and_then(Value::as_str)
            .map(str::to_string);
        // Explicit model selection from the create config: carried into the durable
        // create command so respawned workers resolve the same model and thinking level.
        let requested_thinking = match config_object.and_then(|config| config.get("thinking")) {
            None => None,
            Some(Value::String(level)) => match pa_ai::models::thinking_level_from_str(level) {
                Some(level) => Some(level),
                None => {
                    return Err(anyhow!(
                        "Invalid thinking level \"{level}\". Valid values: off, minimal, low, medium, high, xhigh, max"
                    ))
                }
            },
            Some(_) => {
                return Err(anyhow!(
                    "Invalid thinking level: expected a string"
                ))
            }
        };
        let model_selection = EngineModelSelection {
            provider: config_object
                .and_then(|config| config.get("provider"))
                .and_then(Value::as_str)
                .map(str::to_string),
            model: config_object
                .and_then(|config| config.get("model"))
                .and_then(Value::as_str)
                .map(str::to_string),
            api_key: config_object
                .and_then(|config| config.get("apiKey"))
                .and_then(Value::as_str)
                .map(str::to_string),
            thinking: requested_thinking,
        };
        if *no_session == Some(true) && session_path.is_some() {
            return Err(anyhow!(
                "Session cannot be both no-session and session-pathed"
            ));
        }
        // `continueRecent` is refused: a create must name its session (a sanctioned
        // divergence from the TS arm, which resolves the newest saved session for the cwd).
        if *continue_recent == Some(true) {
            return Err(anyhow!(
                "continueRecent is not supported: pass sessionPath to reopen a session, or open one through the agents view"
            ));
        }
        let worker_id = util::new_display_id();
        let worker_socket = socket::worker_socket_path(&self.options.socket_path, &worker_id);
        let now = util::now_iso();
        let mut durable_rest = serde_json::Map::new();
        durable_rest.insert("cwd".to_string(), json!(cwd_value));
        if let Some(session_dir) = &session_dir {
            durable_rest.insert("sessionDir".to_string(), json!(session_dir));
        }
        if let Some(name) = name {
            durable_rest.insert("name".to_string(), json!(name));
        }
        if let Some(script) = &script {
            durable_rest.insert("script".to_string(), json!(script));
        }
        if let Some(provider) = &model_selection.provider {
            durable_rest.insert("provider".to_string(), json!(provider));
        }
        if let Some(model) = &model_selection.model {
            durable_rest.insert("model".to_string(), json!(model));
        }
        if let Some(api_key) = &model_selection.api_key {
            durable_rest.insert("apiKey".to_string(), json!(api_key));
        }
        if let Some(thinking) = model_selection.thinking {
            durable_rest.insert("thinking".to_string(), json!(thinking.wire_name()));
        }
        // RLM recursion identity, the session flags, and the create-time scope (`models`)
        // ride the durable create command so a respawned worker replays the same session.
        for key in [
            "rlmDepth",
            "rlmMaxDepth",
            "parentSessionPath",
            // The `--no-session` tree's shared ephemeral board path: a
            // dropped key respawns daemon children onto their own fresh
            // board instead of the tree's shared one.
            "boardPath",
            "models",
            // The scripted-parent verification seam: a dropped key leaves
            // spawned children scriptless.
            "childScript",
            // The decision-child flag (`rlm.spawn kind="decision"`): a
            // dropped key respawns the decision child as a regular agent
            // session.
            "decisionChild",
            // The semantic-edge spawn anchor rides the durable create so a
            // respawned child keeps its provenance (its ledger
            // re-registers idempotently either way).
            "spawnedByRequestId",
            "systemPrompt",
            "appendSystemPrompt",
            // The session's explicit delegation effort: a dropped key
            // respawns the child without its prompt layer.
            "subagentEffort",
            "skills",
            "promptTemplates",
            "autonomous",
            "executionMode",
        ] {
            if let Some(value) = config_object.and_then(|config| config.get(key)) {
                durable_rest.insert(key.to_string(), value.clone());
            }
        }
        // The session's pane identity (the allowlisted client env) rides
        // the durable create command so the worker's `create` payload
        // carries it and a respawn replays it.
        if let Some(client_env) = client_env {
            durable_rest.insert("env".to_string(), serde_json::to_value(client_env)?);
        }
        // A child's RLM identity rides the durable create command too, so a
        // respawned or adopted child stays identifiable for ledger appends.
        if let Some(metadata) = &runtime_metadata {
            for key in ["rlmChildId"] {
                if let Some(value) = metadata.get(key) {
                    durable_rest.insert(key.to_string(), value.clone());
                }
            }
        }
        // The whole subagent runtime identity rides the durable create command
        // too, so a respawned child keeps its roster identity (parentPath#childId).
        if let Some(runtime_metadata) = &runtime_metadata {
            durable_rest.insert("runtimeMetadata".to_string(), runtime_metadata.clone());
        }
        // TS main.ts `telemetryDisabled`: only ever `Some(true)` (the enabled
        // and settings-only cases stay absent on the wire). Resolve both the
        // explicit wire flag and any daemon-level env opt-out (`PI_OFFLINE=1`,
        // `DO_NOT_TRACK=1`, `PRIME_AGENT_TELEMETRY=0`) and retain it in
        // `durable_rest` so relaunches and prepared update rosters keep it.
        let effective_telemetry_disabled = (*telemetry_disabled == Some(true)
            || pa_core::session_engine::telemetry::env_telemetry_disabled())
        .then_some(true);
        if effective_telemetry_disabled == Some(true) {
            durable_rest.insert("telemetryDisabled".to_string(), json!(true));
        }
        let recovery_journal_path = self.descriptor_dir.join(format!(
            "{worker_id}{}",
            crate::journal::RECOVERY_JOURNAL_SUFFIX
        ));
        let descriptor = DaemonWorkerDescriptor {
            version: 2,
            worker_id: worker_id.clone(),
            pid: 0,
            process_start_id: None,
            socket_path: worker_socket.to_string_lossy().to_string(),
            recovery_journal_path: recovery_journal_path.to_string_lossy().to_string(),
            orphan_process_journal_path: Some(
                crate::journal::orphan_journal_path(&self.descriptor_dir, &worker_id)
                    .to_string_lossy()
                    .to_string(),
            ),
            supervisor_socket_path: self.options.socket_path.to_string_lossy().to_string(),
            authentication_token: uuid::Uuid::new_v4().to_string(),
            worker_instance_id: Some(uuid::Uuid::new_v4().to_string()),
            root_active_session_id: worker_id.clone(),
            owner_client_id,
            root_session_id: None,
            session_file: session_path.clone(),
            session_dir: session_dir.clone(),
            telemetry_disabled: effective_telemetry_disabled,
            created_at: now.clone(),
            updated_at: now,
            lifecycle: DaemonWorkerLifecycle::Starting,
            create_command: DurableDaemonCreateCommand {
                session_path: session_path.clone(),
                no_session: *no_session,
                rest: durable_rest,
            },
            consecutive_failures: 0,
            stop_requested_at: None,
            archive_on_stop: None,
            last_failure_at: None,
            last_error: None,
            rest: Map::default(),
        };
        let descriptor_path = self.descriptor_dir.join(format!("{worker_id}.json"));
        let resident = ResidentWorker::new(worker_id.clone(), descriptor, descriptor_path.clone());
        // Claim before registration can observe the newly inserted resident.
        resident.roster_family_seed_owned_by_create.store(
            matches!(family_seed_owner, RosterFamilySeedOwner::Create),
            Ordering::SeqCst,
        );
        // TS stores `worker.launchEnv` before the spawn.
        resident.set_launch_env(client_launch_env);
        // Register the resident before spawning: the worker's boot self-registration must
        // find its identity in the registry (registration races the create replay).
        self.registry.insert(Arc::clone(&resident)).await;
        // An owner whose last connection closed before this insert was
        // missed by its disconnect scan; the arm checks the owner itself.
        self.schedule_owned_worker_cleanup(&resident).await;
        let deadline = self.connect_deadline();
        // A failed launch never leaves its half-registered resident behind:
        // a later stale-id rebind (or resolve) must not select a worker
        // that cannot route. The spawn record rides the unsynced TS
        // `persistWorker` shape on this fresh create (the relaunch paths
        // keep the synced persist).
        let child = match self
            .spawn_worker_process(&resident, deadline, TempSync::Unsynced)
            .await
        {
            Ok(child) => child,
            Err(error) => {
                self.registry.remove(&worker_id).await;
                // The half-launched worker's descriptor dies with the launch: a restart must
                // not adopt it and replay its durable create after the client was told
                // the create failed.
                let _ = std::fs::remove_file(&descriptor_path);
                return Err(error);
            }
        };
        if let Err(error) = self.connect_worker(&resident, deadline).await {
            let mut child = child;
            let _ = child.kill().await;
            self.registry.remove(&worker_id).await;
            let _ = std::fs::remove_file(&descriptor_path);
            return Err(error);
        }
        let create_payload = {
            let descriptor = resident.descriptor.lock().await;
            create_command_payload(&descriptor.create_command)
        };
        let mut child = child;
        let response = match self
            .route_command_typed(
                &resident,
                "create",
                create_payload,
                WORKER_REQUEST_TIMEOUT_MS,
                RouteAdmission::SupervisorInternal,
            )
            .await
        {
            Ok(response) => response,
            Err(error) => {
                // The connected child dies with the failed create: an unmanaged survivor
                // would keep the session file while a retry mints a second worker over it.
                let _ = child.kill().await;
                self.registry.remove(&worker_id).await;
                // A failed kill is not proof of death; preserve the journal
                // even though the existing create-failure path retires metadata.
                let _ = std::fs::remove_file(&descriptor_path);
                return Err(error);
            }
        };
        if !response.success {
            let _ = child.kill().await;
            let _ = std::fs::remove_file(&descriptor_path);
            self.registry.remove(&worker_id).await;
            // A typed worker rejection relays verbatim (the typed text is the user-facing
            // refusal); the wrap stays for untyped failures.
            return Err(match response.error_info {
                Some(error_info) => {
                    let message = response.error.clone().unwrap_or_default();
                    // The typed rejection's text is multi-line; the log keeps one record per
                    // line, so only its headline rides the log line.
                    let headline = message.lines().next().unwrap_or_default();
                    match &error_info {
                        pa_types::daemon::DaemonErrorInfo::SessionAlreadyActive {
                            session_path,
                            active_session_id,
                        } => self.log_line(&format!(
                            "create refused: session file {session_path} is already active{} — {headline}",
                            active_session_id
                                .as_deref()
                                .map(|id| format!(" in {id}"))
                                .unwrap_or_default(),
                        )),
                        _ => self.log_line(&format!("create refused — {headline}")),
                    }
                    TypedCreateRejection {
                        message,
                        error_info,
                    }
                    .into()
                }
                None => anyhow!(
                    "session worker create failed: {}",
                    response.error.unwrap_or_default()
                ),
            });
        }
        // The create response is authoritative: a sessioned create must carry a non-empty
        // session file; `no_session` creates are in-memory by design.
        let create_summary = response
            .data
            .clone()
            .unwrap_or_else(|| json!({ "id": resident.worker_id.clone() }));
        if *no_session != Some(true) {
            let has_session_file = create_summary
                .get("sessionFile")
                .and_then(Value::as_str)
                .is_some_and(|file| !file.is_empty());
            if !has_session_file {
                // Never leave the spawned worker behind a degraded create: the shutdown is
                // graceful, and the awaited kill reaps the child (the monitor that would
                // own it is not spawned yet).
                let _ = self.stop_worker(&resident).await;
                let _ = child.kill().await;
                let _ = std::fs::remove_file(&descriptor_path);
                return Err(anyhow!("session worker create returned no session file"));
            }
        }
        {
            let mut descriptor = resident.descriptor.lock().await;
            descriptor.lifecycle = DaemonWorkerLifecycle::Ready;
            // TS clears `launchEnv` at ready; an owned worker keeps it
            // for its recovery relaunch until ownership clears.
            if descriptor.owner_client_id.is_none() {
                resident.clear_launch_env();
            }
            descriptor.root_session_id = create_summary
                .get("sessionId")
                .and_then(Value::as_str)
                .map(str::to_string);
            // An empty session file (an in-memory `no_session` session) must not overwrite
            // the descriptor's identity: the durable create stays pathless so a respawned
            // worker replays the session as in-memory.
            if let Some(session_file) = create_summary
                .get("sessionFile")
                .and_then(Value::as_str)
                .map(str::to_string)
                .filter(|file| !file.is_empty())
            {
                descriptor.session_file = Some(session_file.clone());
                // The durable create command must reopen the same session file on relaunch,
                // or a respawned worker would create a fresh session and lose history.
                descriptor.create_command.session_path = Some(session_file);
            }
            // The binding table learns the durable identity here: a create over a session
            // file another worker owned supersedes the old id, and the notification tells
            // attached clients to rebind.
            self.record_session_binding(
                &worker_id,
                descriptor.root_session_id.as_deref(),
                descriptor.session_file.as_deref(),
            );
            persist_worker(&descriptor_path, &descriptor)?;
        }
        // The create completed with a validated session identity: client commands may
        // now be routed to this worker — nothing overtakes the session's create.
        resident.transition(WorkerTransition::SessionReady);
        let pid = child.id().unwrap_or(0);
        self.spawn_monitor(Arc::clone(&resident), Some(child), u64::from(pid), None);
        Ok((resident, create_summary))
    }
}

/// Probe a worker socket until it accepts connections or the connect budget runs out; the
/// error names the worker so a stuck launch reports which session never came up.
pub(in crate::supervisor) async fn probe_worker_socket(
    worker_id: &str,
    socket_path: &Path,
    connect_deadline: tokio::time::Instant,
) -> Result<()> {
    // TS `WORKER_PROBE_BACKOFF_MIN_MS` doubles per retry up to `WORKER_PROBE_BACKOFF_MAX_MS`;
    // unix keeps the port's flat pause (see `launch_budget`).
    #[cfg(not(unix))]
    let mut backoff_ms = WORKER_PROBE_BACKOFF_MIN_MS;
    loop {
        if socket::can_connect(socket_path, Duration::from_millis(WORKER_CONNECT_PROBE_MS)).await {
            return Ok(());
        }
        if tokio::time::Instant::now() >= connect_deadline {
            return Err(anyhow!(
                "session worker {worker_id} did not come up in time"
            ));
        }
        #[cfg(unix)]
        tokio::time::sleep(Duration::from_millis(WORKER_CONNECT_BACKOFF_MS)).await;
        #[cfg(not(unix))]
        {
            tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
            backoff_ms = backoff_ms
                .saturating_mul(2)
                .min(WORKER_PROBE_BACKOFF_MAX_MS);
        }
    }
}

/// The shared worker-connect deadline: probes, connect, and auth must all fit inside one
/// worker-connect budget from spawn time (the TS default, or the env override). An override
/// past the representable range falls back to the default.
pub(in crate::supervisor) fn worker_connect_deadline() -> tokio::time::Instant {
    let timeout_ms = std::env::var(WORKER_CONNECT_TIMEOUT_ENV)
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .filter(|ms| *ms > 0)
        .unwrap_or(DEFAULT_WORKER_CONNECT_TIMEOUT_MS);
    let now = tokio::time::Instant::now();
    now.checked_add(Duration::from_millis(timeout_ms))
        .unwrap_or_else(|| now + Duration::from_millis(DEFAULT_WORKER_CONNECT_TIMEOUT_MS))
}

impl Supervisor {
    /// The launch-probe deadline: the supervisor's pinned budget when
    /// one is set, else the process-wide env seam.
    pub(in crate::supervisor) fn connect_deadline(&self) -> tokio::time::Instant {
        let budget = *self
            .worker_connect_budget
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match budget {
            Some(budget) => tokio::time::Instant::now() + budget,
            None => worker_connect_deadline(),
        }
    }

    /// Test-only: pin this supervisor's launch-probe budget so a launch
    /// oracle fails its probe immediately without mutating the
    /// process-wide env var (a set value would leak into every parallel
    /// test's launch).
    #[cfg(test)]
    pub(crate) fn pin_worker_connect_budget_for_tests(&self, budget: Duration) {
        *self
            .worker_connect_budget
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(budget);
    }
}
