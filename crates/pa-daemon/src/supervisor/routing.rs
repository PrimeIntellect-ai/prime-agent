use super::{
    anyhow, attach_client_capabilities, bail, client_command_payload, command_active_session_id,
    json, mpsc, oneshot, response_failure, response_line, response_success, streamed_attach_lines,
    wants_chunked, Arc, DaemonCommand, DaemonResponse, Duration, Outbound, ResidentWorker, Result,
    RosterFamilySeedOwner, RouteAdmission, SnapshotPurpose, Supervisor, Value, WorkerReply,
    WorkerRequest,
};
use anyhow::Context as _;

pub(super) enum WakeRoute {
    Woken(Arc<ResidentWorker>),
    Fallthrough(String),
}

pub(crate) const ROUTE_TIMEOUT_MS: u64 = 30_000;
pub(crate) const SUMMARY_TIMEOUT_MS: u64 = 5_000;
pub(crate) const WORKER_NOT_CONNECTED: &str = "Session worker is not connected";
pub(crate) const WORKER_READ_TIMED_OUT: &str = "Session worker timed out";
pub(crate) const WORKER_SOCKET_CLOSED: &str = "Daemon worker socket closed";

pub(super) async fn fail_unsent_request(resident: &Arc<ResidentWorker>, request_id: &str) {
    if let Some(reply) = resident.pending.lock().await.remove(request_id) {
        let _ = reply.send(WorkerReply::Typed(response_failure(
            Some(request_id),
            "route",
            WORKER_NOT_CONNECTED,
            None,
        )));
    }
}
pub(crate) const WORKER_REQUEST_TIMEOUT_MS: u64 = 24 * 60 * 60 * 1000;

pub(crate) fn client_route_timeout(command: &DaemonCommand) -> u64 {
    if let DaemonCommand::WaitForIdle {
        timeout_ms: Some(timeout_ms),
        ..
    } = command
    {
        return timeout_ms
            .saturating_add(crate::rlm_children::IDLE_WAIT_GRACE_MS)
            .min(WORKER_REQUEST_TIMEOUT_MS);
    }
    if matches!(
        command,
        DaemonCommand::PromptAndWait { .. }
            | DaemonCommand::WaitForIdle { .. }
            // Headless completion settles a whole autonomous run.
            | DaemonCommand::WaitForHeadlessCompletion { .. }
            // Compaction runs a summarizer model call, like a turn.
            | DaemonCommand::Compact { .. }
            // A tree navigation may run a branch-summary model call.
            | DaemonCommand::NavigateTree { .. }
    ) {
        WORKER_REQUEST_TIMEOUT_MS
    } else {
        ROUTE_TIMEOUT_MS
    }
}

impl Supervisor {
    pub(crate) async fn route_command(
        &self,
        resident: &Arc<ResidentWorker>,
        command_type: &str,
        payload: Value,
        timeout_ms: u64,
        admission: RouteAdmission,
    ) -> Result<WorkerReply> {
        let cmd_tx = {
            let guard = resident.cmd_tx.lock().await;
            guard.clone().ok_or_else(|| anyhow!(WORKER_NOT_CONNECTED))?
        };
        self.route_command_on(
            resident,
            cmd_tx,
            command_type,
            payload,
            timeout_ms,
            admission,
        )
        .await
    }

    pub(crate) async fn route_command_on(
        &self,
        resident: &Arc<ResidentWorker>,
        cmd_tx: mpsc::Sender<WorkerRequest>,
        command_type: &str,
        payload: Value,
        timeout_ms: u64,
        admission: RouteAdmission,
    ) -> Result<WorkerReply> {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
        let inflight = Arc::clone(&resident.inflight);
        let _permit = match admission {
            RouteAdmission::ClientRequest => match inflight.try_acquire_owned() {
                Ok(permit) => permit,
                Err(_saturated) => {
                    self.note_daemon_event("worker_overloaded", None);
                    return Ok(WorkerReply::Typed(
                        crate::backpressure::overloaded_response(command_type, &resident.worker_id),
                    ));
                }
            },
            RouteAdmission::SupervisorInternal => {
                match tokio::time::timeout_at(deadline, inflight.acquire_owned()).await {
                    Ok(Ok(permit)) => permit,
                    Ok(Err(_)) | Err(_) => return Err(anyhow!(WORKER_READ_TIMED_OUT)),
                }
            }
        };
        if matches!(admission, RouteAdmission::ClientRequest) && resident.route_state().retired() {
            return Err(anyhow!(WORKER_NOT_CONNECTED));
        }
        let (reply_tx, reply_rx) = oneshot::channel();
        let request_id = uuid::Uuid::new_v4().to_string();
        resident
            .pending
            .lock()
            .await
            .insert(request_id.clone(), reply_tx);
        let request = WorkerRequest {
            request_id: request_id.clone(),
            command_type: command_type.to_string(),
            payload,
        };
        let unsent = match cmd_tx.try_send(request) {
            Ok(()) => None,
            Err(mpsc::error::TrySendError::Full(unsent)) => Some(unsent),
            Err(mpsc::error::TrySendError::Closed(_)) => {
                resident.pending.lock().await.remove(&request_id);
                return Err(anyhow!(WORKER_NOT_CONNECTED));
            }
        };
        if let Some(unsent) = unsent {
            match admission {
                RouteAdmission::ClientRequest => {
                    resident.pending.lock().await.remove(&request_id);
                    self.note_daemon_event("worker_overloaded", None);
                    return Ok(WorkerReply::Typed(
                        crate::backpressure::overloaded_response(command_type, &resident.worker_id),
                    ));
                }
                RouteAdmission::SupervisorInternal => {
                    match tokio::time::timeout_at(deadline, cmd_tx.send(unsent)).await {
                        Ok(Ok(())) => {}
                        Ok(Err(_channel_closed)) => {
                            resident.pending.lock().await.remove(&request_id);
                            return Err(anyhow!(WORKER_NOT_CONNECTED));
                        }
                        Err(_budget_elapsed) => {
                            resident.pending.lock().await.remove(&request_id);
                            return Err(anyhow!(WORKER_READ_TIMED_OUT));
                        }
                    }
                }
            }
        }
        match tokio::time::timeout_at(deadline, reply_rx).await {
            Ok(Ok(WorkerReply::Typed(response)))
                if !response.success && response.error.as_deref() == Some(WORKER_NOT_CONNECTED) =>
            {
                Err(anyhow!(WORKER_NOT_CONNECTED))
            }
            Ok(Ok(reply)) => Ok(reply),
            Ok(Err(_)) => Err(anyhow!(WORKER_SOCKET_CLOSED)),
            Err(_) => {
                resident.pending.lock().await.remove(&request_id);
                Err(anyhow!(WORKER_READ_TIMED_OUT))
            }
        }
    }

    pub(crate) async fn route_command_ready(
        self: &Arc<Self>,
        resident: &Arc<ResidentWorker>,
        command_type: &str,
        payload: Value,
        timeout_ms: u64,
        admission: RouteAdmission,
    ) -> Result<WorkerReply> {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            self.await_route_ready(resident, deadline).await?;
            let remaining_ms = deadline
                .saturating_duration_since(tokio::time::Instant::now())
                .as_millis() as u64;
            match self
                .route_command(
                    resident,
                    command_type,
                    payload.clone(),
                    remaining_ms,
                    admission,
                )
                .await
            {
                Err(error) if error.to_string() == WORKER_NOT_CONNECTED => {
                    if tokio::time::Instant::now() >= deadline
                        || resident.route_state().retired()
                        || self.is_stopping(resident)
                    {
                        return Err(error);
                    }
                }
                other => return other,
            }
        }
    }

    pub(crate) async fn route_command_typed(
        &self,
        resident: &Arc<ResidentWorker>,
        command_type: &str,
        payload: Value,
        timeout_ms: u64,
        admission: RouteAdmission,
    ) -> Result<DaemonResponse> {
        self.route_command(resident, command_type, payload, timeout_ms, admission)
            .await?
            .typed()
    }

    pub(crate) async fn route_command_on_typed(
        &self,
        resident: &Arc<ResidentWorker>,
        cmd_tx: mpsc::Sender<WorkerRequest>,
        command_type: &str,
        payload: Value,
        timeout_ms: u64,
        admission: RouteAdmission,
    ) -> Result<DaemonResponse> {
        self.route_command_on(
            resident,
            cmd_tx,
            command_type,
            payload,
            timeout_ms,
            admission,
        )
        .await?
        .typed()
    }

    pub(crate) async fn route_command_ready_typed(
        self: &Arc<Self>,
        resident: &Arc<ResidentWorker>,
        command_type: &str,
        payload: Value,
        timeout_ms: u64,
        admission: RouteAdmission,
    ) -> Result<DaemonResponse> {
        self.route_command_ready(resident, command_type, payload, timeout_ms, admission)
            .await?
            .typed()
    }

    async fn await_route_ready(
        &self,
        resident: &Arc<ResidentWorker>,
        deadline: tokio::time::Instant,
    ) -> Result<()> {
        let mut state = resident.route_state_watcher();
        loop {
            let current = *state.borrow_and_update();
            if current.connected && current.session_ready {
                return Ok(());
            }
            if current.retired() || self.is_stopping(resident) {
                bail!(WORKER_NOT_CONNECTED);
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                bail!(WORKER_READ_TIMED_OUT);
            }
            match tokio::time::timeout_at(deadline, state.changed()).await {
                Ok(Ok(())) => {}
                Ok(Err(_)) => bail!(WORKER_NOT_CONNECTED),
                Err(_) => bail!(WORKER_READ_TIMED_OUT),
            }
        }
    }

    pub(crate) async fn route_client_command(
        self: &Arc<Self>,
        command: &DaemonCommand,
        client_id: &str,
        attached: &Arc<crate::supervisor::subscribers::ClientSubscriptions>,
        command_id: String,
        type_name: String,
        raw_out: Option<&tokio::sync::mpsc::Sender<(Vec<Outbound>, bool)>>,
    ) -> (Vec<Value>, bool) {
        let Some(selector) = command_active_session_id(command) else {
            return (
                vec![response_line(&response_failure(
                    Some(&command_id),
                    &type_name,
                    &format!("Supervisor cannot route daemon command: {type_name}"),
                    None,
                ))],
                false,
            );
        };
        let selector = selector.to_string();
        let mut rebound_to: Option<String> = None;
        let resident = if let Ok(resident) = self.registry.resolve(&selector).await {
            resident
        } else {
            self.await_restore_target(&selector).await;
            match self.registry.resolve(&selector).await {
                Ok(resident) => resident,
                Err(_) => {
                    if let Some(resident) = self.binding_target(&selector).await {
                        if matches!(command, DaemonCommand::Detach { .. }) {
                            attached.detach(&self.session_subscribers, &selector);
                            return (
                                vec![response_line(&response_success(
                                    Some(&command_id),
                                    &type_name,
                                    None,
                                ))],
                                false,
                            );
                        }
                        rebound_to =
                            Some(self.rebind_connection(&selector, &resident, attached).await);
                        resident
                    } else if matches!(
                        command,
                        DaemonCommand::Prompt { .. }
                            | DaemonCommand::PromptAndWait { .. }
                            | DaemonCommand::Steer { .. }
                            | DaemonCommand::FollowUp { .. }
                            | DaemonCommand::Attach { .. }
                            | DaemonCommand::Reattach { .. }
                            | DaemonCommand::Rename { .. }
                            | DaemonCommand::WaitForIdle { .. }
                    ) {
                        let telemetry_disabled = match command {
                            DaemonCommand::Attach {
                                telemetry_disabled, ..
                            }
                            | DaemonCommand::Reattach {
                                telemetry_disabled, ..
                            } => telemetry_disabled.filter(|disabled| *disabled),
                            _ => None,
                        };
                        match self.wake_saved_session(&selector, telemetry_disabled).await {
                            WakeRoute::Woken(resident) => {
                                rebound_to = Some(
                                    self.rebind_connection(&selector, &resident, attached).await,
                                );
                                resident
                            }
                            WakeRoute::Fallthrough(message) => {
                                return (
                                    vec![response_line(&response_failure(
                                        Some(&command_id),
                                        &type_name,
                                        &message,
                                        None,
                                    ))],
                                    false,
                                );
                            }
                        }
                    } else if let DaemonCommand::GetSessionMessages {
                        start,
                        limit,
                        roles,
                        session_file: Some(session_file),
                        ..
                    } = command
                    {
                        let response =
                            match saved_session_messages(session_file, *start, *limit, roles).await
                            {
                                Ok(data) => {
                                    response_success(Some(&command_id), &type_name, Some(data))
                                }
                                Err(error) => response_failure(
                                    Some(&command_id),
                                    &type_name,
                                    &format!("{error:#}"),
                                    None,
                                ),
                            };
                        return (vec![response_line(&response)], false);
                    } else if let DaemonCommand::Kill { rest, .. } = command {
                        if let Some(reason) = rest
                            .get("rlmLedgerDelete")
                            .and_then(Value::as_str)
                            .and_then(crate::rlm_ledger::RlmLedgerDeleteReason::from_wire)
                        {
                            let child_id = rest
                                .get("rlmChildId")
                                .and_then(Value::as_str)
                                .map(str::to_string);
                            match self
                                .tombstone_saved_rlm_child(&selector, child_id.as_deref(), reason)
                                .await
                            {
                                Ok(()) => {
                                    return (
                                        vec![response_line(&response_success(
                                            Some(&command_id),
                                            &type_name,
                                            None,
                                        ))],
                                        false,
                                    );
                                }
                                Err(error) => {
                                    return (
                                        vec![response_line(&response_failure(
                                            Some(&command_id),
                                            &type_name,
                                            &format!("Failed to delete RLM subagent: {error:#}"),
                                            None,
                                        ))],
                                        false,
                                    );
                                }
                            }
                        }
                        let message = self
                            .restore_failure_for(&selector)
                            .unwrap_or_else(|| format!("Unknown active session: {selector}"));
                        return (
                            vec![response_line(&response_failure(
                                Some(&command_id),
                                &type_name,
                                &message,
                                None,
                            ))],
                            false,
                        );
                    } else {
                        let message = self
                            .restore_failure_for(&selector)
                            .unwrap_or_else(|| format!("Unknown active session: {selector}"));
                        return (
                            vec![response_line(&response_failure(
                                Some(&command_id),
                                &type_name,
                                &message,
                                None,
                            ))],
                            false,
                        );
                    }
                }
            }
        };
        let plain_kill = match command {
            DaemonCommand::Kill { rest, .. } => {
                let no_marker = !rest.contains_key("rlmCloseReason");
                let target_depth = resident
                    .descriptor
                    .lock()
                    .await
                    .create_command
                    .rest
                    .get("rlmDepth")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                no_marker || target_depth == 0
            }
            _ => false,
        };
        if plain_kill {
            if let Err(error) = self.persist_stop_tombstone(&resident).await {
                return (
                    vec![response_line(&response_failure(
                        Some(&command_id),
                        &type_name,
                        &format!("Failed to persist the session stop: {error:#}"),
                        None,
                    ))],
                    false,
                );
            }
        }
        if let DaemonCommand::Kill { rest, .. } = command {
            if let Some(reason) = rest
                .get("rlmLedgerDelete")
                .and_then(Value::as_str)
                .and_then(crate::rlm_ledger::RlmLedgerDeleteReason::from_wire)
            {
                let child_id = rest
                    .get("rlmChildId")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                if let Err(error) = self
                    .tombstone_rlm_child(&resident, child_id.as_deref(), reason)
                    .await
                {
                    return (
                        vec![response_line(&response_failure(
                            Some(&command_id),
                            &type_name,
                            &format!("Failed to delete RLM subagent: {error:#}"),
                            None,
                        ))],
                        false,
                    );
                }
                let (pid, start_id) = {
                    let descriptor = resident.descriptor.lock().await;
                    (descriptor.pid, descriptor.process_start_id.clone())
                };
                if super::worker_lifecycle::worker_process_gone(pid, start_id).await {
                    let _ = self.finish_plain_kill_stop(&resident, rest).await;
                    return (
                        vec![response_line(&response_success(
                            Some(&command_id),
                            &type_name,
                            None,
                        ))],
                        false,
                    );
                }
            }
        }
        if let DaemonCommand::Abort { scope: Some(_), .. } = command {
            if !resident
                .background_cell_abort_capable
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                return (
                    vec![response_line(&response_failure(
                        Some(&command_id),
                        &type_name,
                        "this session's worker does not support scoped aborts",
                        None,
                    ))],
                    false,
                );
            }
        }
        if let DaemonCommand::Attach {
            telemetry_disabled: Some(true),
            ..
        }
        | DaemonCommand::Reattach {
            telemetry_disabled: Some(true),
            ..
        } = command
        {
            let worker_disabled = {
                let descriptor = resident.descriptor.lock().await;
                descriptor.telemetry_disabled
            };
            if worker_disabled != Some(true) {
                return (
                    vec![response_line(&response_failure(
                        Some(&command_id),
                        &type_name,
                        "Cannot attach to this active agent while telemetry is disabled for the current invocation. Stop the agent and retry so it can restart without telemetry.",
                        None,
                    ))],
                    false,
                );
            }
        }
        let timeout = client_route_timeout(command);
        let (worker_command, mut payload) = match client_command_payload(command, client_id) {
            Ok(payload) => payload,
            Err(error) => {
                return (
                    vec![response_line(&response_failure(
                        Some(&command_id),
                        &type_name,
                        &error.to_string(),
                        None,
                    ))],
                    false,
                )
            }
        };
        let mut worker_command = worker_command;
        if let Some(current) = &rebound_to {
            if let Some(object) = payload.as_object_mut() {
                object.insert("activeSessionId".to_string(), json!(current));
            }
            if worker_command == "reattach" {
                worker_command = "attach";
            }
        }
        let admission = match command {
            DaemonCommand::Kill { .. } => RouteAdmission::SupervisorInternal,
            _ => RouteAdmission::ClientRequest,
        };
        let response = match command {
            DaemonCommand::Rename { name, .. } | DaemonCommand::SetSessionName { name, .. } => {
                match self.live_session_name_scope(&resident.worker_id, name.trim().to_string()) {
                    Ok(scope) => self
                        .with_session_name_reservation(
                            &scope,
                            self.route_command_ready(
                                &resident,
                                worker_command,
                                payload,
                                timeout,
                                admission,
                            ),
                        )
                        .await
                        .unwrap_or_else(|error| Err(anyhow!(error))),
                    Err(error) => Err(anyhow!(error)),
                }
            }
            _ => {
                self.route_command_ready(&resident, worker_command, payload, timeout, admission)
                    .await
            }
        };
        let client_wants_chunked = match command {
            DaemonCommand::Attach { capabilities, .. }
            | DaemonCommand::Reattach { capabilities, .. } => {
                wants_chunked(&attach_client_capabilities(capabilities.as_deref()))
            }
            _ => false,
        };
        let attach_family = matches!(
            command,
            DaemonCommand::Attach { .. } | DaemonCommand::Reattach { .. }
        );
        let typed_needed = rebound_to.is_some()
            || client_wants_chunked
            || matches!(
                command,
                DaemonCommand::Detach { .. }
                    | DaemonCommand::Kill { .. }
                    | DaemonCommand::Rename { .. }
                    | DaemonCommand::SetSessionName { .. }
                    | DaemonCommand::CronAdd {
                        promote_owned_session: Some(true),
                        ..
                    }
                    | DaemonCommand::HeartbeatSet {
                        promote_owned_session: Some(true),
                        ..
                    }
            );
        let splice = match response.as_ref() {
            Ok(reply) if raw_out.is_some() => {
                let has_payload = reply
                    .relayed_payload()
                    .is_some_and(|payload| payload.starts_with(b"{\"type\":\"response\""));
                let hints_present = !attach_family
                    || (reply.relayed_success().is_some()
                        && reply.relayed_active_session_id().is_some());
                has_payload && hints_present && !typed_needed
            }
            _ => false,
        };
        if splice {
            let Ok(reply) = response.as_ref() else {
                unreachable!("the splice arm only runs on an Ok reply")
            };
            let success = reply.relayed_success();
            let payload = reply.relayed_payload().unwrap_or_default();
            if success == Some(true) && attach_family {
                let active_id = reply
                    .relayed_active_session_id()
                    .map_or_else(|| resident.worker_id.clone(), str::to_string);
                self.note_daemon_event(
                    if matches!(command, DaemonCommand::Reattach { .. }) {
                        "reattach"
                    } else {
                        "attach"
                    },
                    None,
                );
                let (session_id, session_file) = {
                    let descriptor = resident.descriptor.lock().await;
                    (
                        descriptor.root_session_id.clone(),
                        descriptor.session_file.clone(),
                    )
                };
                self.record_session_binding(
                    &active_id,
                    session_id.as_deref(),
                    session_file.as_deref(),
                );
                attached.attach(&self.session_subscribers, &active_id);
            }
            let line = spliced_client_line(&command_id, payload);
            if let Some(raw_out) = raw_out {
                let _ = raw_out.send((vec![Outbound::Raw(line)], false)).await;
            }
            return (Vec::new(), false);
        }

        match response {
            Ok(reply) => {
                let mut response = reply.typed().unwrap_or_else(|_| {
                    response_failure(
                        Some(&command_id),
                        &type_name,
                        "invalid worker response",
                        None,
                    )
                });
                response.id = Some(command_id.clone());
                if rebound_to.is_some() && type_name == "reattach" {
                    response.command = type_name.clone();
                }
                if let DaemonCommand::Attach { capabilities, .. }
                | DaemonCommand::Reattach { capabilities, .. } = command
                {
                    if response.success {
                        if let Some(data) = response.data.as_mut() {
                            let active_id = data
                                .get("activeSessionId")
                                .and_then(Value::as_str)
                                .map_or_else(|| resident.worker_id.clone(), str::to_string);
                            self.note_daemon_event(
                                if matches!(command, DaemonCommand::Reattach { .. }) {
                                    "reattach"
                                } else {
                                    "attach"
                                },
                                None,
                            );
                            let (session_id, session_file) = {
                                let descriptor = resident.descriptor.lock().await;
                                (
                                    descriptor.root_session_id.clone(),
                                    descriptor.session_file.clone(),
                                )
                            };
                            self.record_session_binding(
                                &active_id,
                                session_id.as_deref(),
                                session_file.as_deref(),
                            );
                            attached.attach(&self.session_subscribers, &active_id);
                            let client_capabilities =
                                attach_client_capabilities(capabilities.as_deref());
                            if let Some(client) = data.get_mut("client") {
                                client["capabilities"] = json!(client_capabilities);
                            }
                            if wants_chunked(&client_capabilities) {
                                let purpose = if matches!(command, DaemonCommand::Reattach { .. }) {
                                    SnapshotPurpose::Replacement
                                } else {
                                    SnapshotPurpose::Attach
                                };
                                return streamed_attach_lines(response, &active_id, purpose);
                            }
                            return (vec![response_line(&response)], false);
                        }
                    }
                    return (vec![response_line(&response)], false);
                }
                if let DaemonCommand::Detach { .. } = command {
                    if response.success {
                        self.note_daemon_event("detach", None);
                        attached.detach(&self.session_subscribers, &resident.worker_id);
                    }
                }
                if let DaemonCommand::Kill { rest, .. } = command {
                    if plain_kill {
                        let _ = self.finish_plain_kill_stop(&resident, rest).await;
                    } else if response.success {
                        if let Err(error) = self.stop_worker(&resident).await {
                            self.log_line(&format!(
                                "session worker {} stop after kill failed: {error:#}; the tombstoned descriptor holds the stop for the next boot",
                                resident.worker_id
                            ));
                        }
                    }
                }
                if let DaemonCommand::Rename { name, .. }
                | DaemonCommand::SetSessionName { name, .. } = command
                {
                    if response.success {
                        let descriptor = resident.descriptor.lock().await;
                        let is_child = descriptor
                            .create_command
                            .rest
                            .get("rlmDepth")
                            .and_then(Value::as_u64)
                            .unwrap_or(0)
                            >= 1;
                        let session_file = descriptor.session_file.clone();
                        drop(descriptor);
                        if is_child {
                            if let Some(session_file) = session_file {
                                if let Ok(ledger) = self.rlm_spawn_ledger_for(None).await {
                                    if let Err(error) =
                                        ledger.append_rename_by_child_path(&session_file, name)
                                    {
                                        self.log_line(&format!(
                                            "failed to append RLM ledger rename: {error:#}"
                                        ));
                                    }
                                }
                            }
                        }
                    }
                }
                (vec![response_line(&response)], false)
            }
            Err(error) => {
                if plain_kill {
                    if let DaemonCommand::Kill { rest, .. } = command {
                        let (pid, start_id) = {
                            let descriptor = resident.descriptor.lock().await;
                            (descriptor.pid, descriptor.process_start_id.clone())
                        };
                        let worker_already_gone =
                            super::worker_lifecycle::worker_process_gone(pid, start_id).await;
                        let stopped = self.finish_plain_kill_stop(&resident, rest).await;
                        if worker_already_gone && stopped {
                            return (
                                vec![response_line(&response_success(
                                    Some(&command_id),
                                    &type_name,
                                    None,
                                ))],
                                false,
                            );
                        }
                    }
                }
                (
                    vec![response_line(&response_failure(
                        Some(&command_id),
                        &type_name,
                        &error.to_string(),
                        None,
                    ))],
                    false,
                )
            }
        }
    }

    pub(super) async fn wake_saved_session(
        self: &Arc<Self>,
        selector: &str,
        telemetry_disabled: Option<bool>,
    ) -> WakeRoute {
        let resolve_error = anyhow!("Unknown active session: {selector}");
        match self
            .wake_saved_target(&resolve_error, selector, None, telemetry_disabled)
            .await
        {
            crate::messaging::WakeOutcome::Woken(resident) => WakeRoute::Woken(resident),
            crate::messaging::WakeOutcome::Unknown => {
                match self.wake_roster_session(selector, telemetry_disabled).await {
                    Some(crate::messaging::WakeOutcome::Woken(resident)) => {
                        WakeRoute::Woken(resident)
                    }
                    Some(crate::messaging::WakeOutcome::Failed(message)) => {
                        WakeRoute::Fallthrough(message)
                    }
                    Some(crate::messaging::WakeOutcome::Unknown) | None => WakeRoute::Fallthrough(
                        self.restore_failure_for(selector)
                            .unwrap_or_else(|| format!("Unknown active session: {selector}")),
                    ),
                }
            }
            crate::messaging::WakeOutcome::Failed(message) => WakeRoute::Fallthrough(message),
        }
    }

    async fn wake_roster_session(
        self: &Arc<Self>,
        selector: &str,
        telemetry_disabled: Option<bool>,
    ) -> Option<crate::messaging::WakeOutcome> {
        let mut files: Vec<String> = {
            let roster = self.roster.lock().unwrap();
            roster
                .by_active_session_id(selector)
                .map(|row| {
                    row.summary
                        .get("sessionFile")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .into_iter()
                .flatten()
                .collect()
        };
        files.sort();
        files.dedup();
        let session_file = files.first()?.clone();
        // The passive row's durable summary carries the child identity: the
        // depth + child id ride the create's rest (without `rest.rlmDepth`
        // the revived child never re-passivates), the runtime kind gates the
        // subagent identity the create arm extracts (a child row must present
        // `kind: "subagent"` or the child id and the parent edge are dropped),
        // the parent path restores the parent edge a revived decision
        // child's replies route by, and the decision flag must replay or the
        // revived decision child boots the agent engine.
        let (depth, child_id, parent_session_id, parent_session_path, is_child, decision_child) = {
            let roster = self.roster.lock().unwrap();
            roster.by_active_session_id(selector).map_or(
                (0, String::new(), String::new(), String::new(), false, false),
                |row| {
                    let parent_session_path = row
                        .summary
                        .get("parentSessionPath")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let parent_session_id = std::path::Path::new(&parent_session_path)
                        .file_stem()
                        .map(|stem| stem.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    (
                        row.summary
                            .get("rlmDepth")
                            .and_then(Value::as_u64)
                            .unwrap_or_default(),
                        row.summary
                            .get("rlmChildId")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        parent_session_id,
                        parent_session_path,
                        row.summary
                            .get("runtimeKind")
                            .and_then(Value::as_str)
                            .is_some_and(|kind| kind == "subagent"),
                        row.summary.get("decisionChild").and_then(Value::as_bool) == Some(true),
                    )
                },
            )
        };
        let cwd = crate::session_store::read_session_info(std::path::Path::new(&session_file))
            .map_or_else(|| "/".to_string(), |info| info.cwd);
        let mut config = json!({ "cwd": cwd, "rlmDepth": depth });
        if decision_child {
            config["decisionChild"] = json!(true);
        }
        let mut runtime_metadata = json!({ "rlmChildId": child_id });
        if is_child {
            runtime_metadata["kind"] = json!("subagent");
            if !parent_session_id.is_empty() {
                runtime_metadata["parentSessionId"] = json!(parent_session_id);
            }
            if !parent_session_path.is_empty() {
                // The spawn's config carries the parent path into the
                // durable create command's rest; the wake keeps that shape
                // so a respawn replays it too.
                config["parentSessionPath"] = json!(parent_session_path);
            }
        }
        let create = DaemonCommand::Create {
            id: None,
            session_path: Some(session_file.clone()),
            continue_recent: Some(false),
            no_session: None,
            name: None,
            config: Some(config),
            telemetry_disabled,
            runtime_metadata: Some(runtime_metadata),
            lifecycle: None,
            env: None,
            launch_env: None,
            rest: serde_json::Map::default(),
        };
        if let Some(resident) = self.registry.find_by_session_file(&session_file).await {
            return Some(crate::messaging::WakeOutcome::Woken(resident));
        }
        let launch = tokio::spawn({
            let supervisor = Arc::clone(self);
            let create = create;
            async move {
                supervisor
                    .launch_worker(&create, None, RosterFamilySeedOwner::Registration)
                    .await
            }
        });
        let launched =
            tokio::time::timeout(std::time::Duration::from_millis(ROUTE_TIMEOUT_MS), launch).await;
        match launched {
            Ok(Ok(Ok((resident, _create_summary)))) => {
                self.refresh_roster_entry(&resident).await;
                Some(crate::messaging::WakeOutcome::Woken(resident))
            }
            Ok(Ok(Err(error))) => {
                if let Some(resident) = self.registry.find_by_session_file(&session_file).await {
                    return Some(crate::messaging::WakeOutcome::Woken(resident));
                }
                Some(crate::messaging::WakeOutcome::Failed(format!("{error:#}")))
            }
            Ok(Err(join_error)) => Some(crate::messaging::WakeOutcome::Failed(format!(
                "the revival launch task: {join_error}"
            ))),
            Err(_budget) => {
                if let Some(resident) = self.registry.find_by_session_file(&session_file).await {
                    return Some(crate::messaging::WakeOutcome::Woken(resident));
                }
                Some(crate::messaging::WakeOutcome::Failed(
                    "the revival launch exceeded the route budget; retry the command".to_string(),
                ))
            }
        }
    }

    pub(super) async fn tombstone_saved_rlm_child(
        self: &Arc<Self>,
        selector: &str,
        child_id: Option<&str>,
        reason: crate::rlm_ledger::RlmLedgerDeleteReason,
    ) -> anyhow::Result<()> {
        let ledger = self
            .rlm_spawn_ledger_for(None)
            .await
            .with_context(|| "resolve the spawn ledger sessions dir".to_string())?;
        let edges = ledger
            .live_edges()
            .with_context(|| "read the spawn ledger edges".to_string())?;
        let session_file = if let Some((child_id, session_file)) =
            resolve_ledger_child(&edges, selector, child_id)
        {
            ledger
                .append_delete(&child_id, &session_file, reason)
                .with_context(|| format!("tombstone RLM subagent {child_id}"))?;
            session_file
        } else {
            let tombstoned: Vec<_> = ledger
                .edges(true)
                .with_context(|| "read the spawn ledger edges".to_string())?
                .into_iter()
                .filter(|edge| edge.deleted.is_some())
                .collect();
            let Some((_, session_file)) = resolve_ledger_child(&tombstoned, selector, child_id)
            else {
                anyhow::bail!("stopped RLM subagent \"{selector}\" is not in the spawn ledger");
            };
            let canonical =
                crate::lease::canonical_session_path(std::path::Path::new(&session_file));
            for (_, descriptor) in
                crate::descriptor::load_descriptors(&self.descriptor_dir, &self.options.socket_path)
            {
                let same_session = descriptor.session_file.as_deref().is_some_and(|file| {
                    crate::lease::canonical_session_path(std::path::Path::new(file)) == canonical
                });
                if same_session
                    && !super::worker_lifecycle::worker_process_gone(
                        descriptor.pid,
                        descriptor.process_start_id.clone(),
                    )
                    .await
                {
                    anyhow::bail!(
                        "deleted RLM subagent \"{selector}\": worker {} (pid {}) is still running; delete refused until it exits",
                        descriptor.worker_id,
                        descriptor.pid
                    );
                }
            }
            // The first attempt may have stopped after appending its tombstone.
            // Reuse the same finalization without writing a second boundary.
            session_file
        };
        // The stopped child's teardown mirrors the resident delete's end state: the archived
        // state and artifact sweep land as a live child's kill leaves them.
        // Live coverage captured AFTER the tombstone append: a wake that registered a resident
        // between the two must be visible here (the archive/sweep skips its tree).
        let live = self.live_session_files().await;
        if self
            .registry
            .find_by_session_file(&session_file)
            .await
            .is_some()
        {
            return Ok(());
        }
        crate::stop_cleanup::finalize_archived_stop(
            &ledger,
            std::path::Path::new(&session_file),
            &live,
        );
        // The sweep unlinks the descendants' transcripts: their spend must be
        // in the usage ledger first.
        let moved = self
            .reconcile_usage(std::path::Path::new(&session_file))
            .await;
        crate::saved_session_commands::remove_session_artifacts(std::path::Path::new(
            &session_file,
        ));
        // The resident delete's end state, continued: no stop ran for this
        // child (its worker was already passivated), so its lingering row goes.
        let canonical = crate::lease::canonical_session_path(std::path::Path::new(&session_file))
            .to_string_lossy()
            .to_string();
        // The rows whose totals the reconcile moved ride the same push.
        let (changed, removed): (Vec<_>, Vec<String>) = {
            let mut roster = self.roster.lock().unwrap();
            let agent_id = roster
                .by_session_file(&canonical)
                .map(|row| row.agent_id.clone());
            if let Some(agent_id) = &agent_id {
                roster.delete(agent_id);
            }
            (roster.restamp_spend(&moved), agent_id.into_iter().collect())
        };
        self.push_roster_update(changed, removed);
        Ok(())
    }
}

async fn saved_session_messages(
    session_file: &str,
    start: i64,
    limit: u64,
    roles: &[String],
) -> Result<Value> {
    let query = crate::session_store::SessionMessagesQuery::new(start, limit, roles)?;
    let path = std::path::PathBuf::from(session_file);
    let slice = tokio::task::spawn_blocking(move || query.read_file(&path)).await??;
    Ok(slice.into_reply())
}

fn resolve_ledger_child(
    edges: &[crate::rlm_ledger::RlmLedgerEdge],
    selector: &str,
    child_id: Option<&str>,
) -> Option<(String, String)> {
    let stem_matches = |edge: &crate::rlm_ledger::RlmLedgerEdge| {
        std::path::Path::new(&edge.child)
            .file_stem()
            .is_some_and(|name| name.to_string_lossy() == selector)
    };
    let found = match child_id {
        Some(id) => edges
            .iter()
            .find(|edge| stem_matches(edge) && edge.child_id == id)
            .or_else(|| edges.iter().rev().find(|edge| edge.child_id == id)),
        None => edges.iter().find(|edge| stem_matches(edge)),
    };
    found.map(|edge| (edge.child_id.clone(), edge.child.clone()))
}

pub(crate) fn spliced_client_line(command_id: &str, worker_payload: &[u8]) -> Vec<u8> {
    let mut line = Vec::with_capacity(command_id.len() + worker_payload.len() + 8);
    line.extend_from_slice(b"{\"id\":");
    serde_json::to_writer(&mut line, &Value::String(command_id.to_string()))
        .expect("a command id serializes");
    line.extend_from_slice(b",");
    if worker_payload.first() == Some(&b'{') {
        line.extend_from_slice(&worker_payload[1..]);
    } else {
        line.extend_from_slice(worker_payload);
    }
    line.push(b'\n');
    line
}
