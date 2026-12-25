//! Command routing between clients and workers: the route tables, the
//! per-request deadlines, and the worker-not-connected refusal.
use super::{
    anyhow, attach_client_capabilities, bail, client_command_payload, command_active_session_id,
    json, mpsc, oneshot, response_failure, response_line, response_success, streamed_attach_lines,
    wants_chunked, Arc, DaemonCommand, DaemonResponse, Duration, Outbound, ResidentWorker, Result,
    RosterFamilySeedOwner, RouteAdmission, SnapshotPurpose, Supervisor, Value, WorkerReply,
    WorkerRequest,
};
use anyhow::Context as _;

/// The route-level wake outcome: a woken resident, or the fallthrough
/// error the caller answers (no saved session matched).
pub(super) enum WakeRoute {
    Woken(Arc<ResidentWorker>),
    Fallthrough(String),
}

pub(crate) const ROUTE_TIMEOUT_MS: u64 = 30_000;
pub(crate) const SUMMARY_TIMEOUT_MS: u64 = 5_000;
/// The route failure for a worker whose command channel is gone: the request did not
/// leave the supervisor, so the route may retry it without risking a duplicate landing.
pub(crate) const WORKER_NOT_CONNECTED: &str = "Session worker is not connected";
/// The route failure for a read that outlives its budget: the request landed but the
/// worker never answered inside it. The overview's busy-owner classification matches
/// this same constant, so a wording change cannot strand a busy owner as broken.
pub(crate) const WORKER_READ_TIMED_OUT: &str = "Session worker timed out";
/// TS daemon-worker-client.ts:98 reports this when the worker socket closes.
pub(crate) const WORKER_SOCKET_CLOSED: &str = "Daemon worker socket closed";

/// The saved-session wake's create config: the session's durable identity
/// replays — the decision-child flag, the delegation effort the roster row
/// carries (a dropped key would revive the child at the settings default
/// instead of its configured layer), and the parent edge a child's replies
/// route by (children only).
fn saved_session_wake_config(
    cwd: &str,
    depth: u64,
    decision_child: bool,
    subagent_effort: Option<pa_types::ai::SubagentEffort>,
    is_child: bool,
    parent_session_path: &str,
) -> Value {
    let mut config = json!({ "cwd": cwd, "rlmDepth": depth });
    if decision_child {
        config["decisionChild"] = json!(true);
    }
    if let Some(effort) = subagent_effort {
        config["subagentEffort"] = json!(effort.wire_name());
    }
    if is_child && !parent_session_path.is_empty() {
        // The spawn's config carries the parent path into the durable
        // create command's rest; the wake keeps that shape so a respawn
        // replays it too.
        config["parentSessionPath"] = json!(parent_session_path);
    }
    config
}

/// Resolve a pending request whose frame provably never reached the worker with the
/// retryable not-connected failure, never an ambiguous timeout.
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
/// TS daemon-supervisor.ts:204 `WORKER_REQUEST_TIMEOUT_MS`.
pub(crate) const WORKER_REQUEST_TIMEOUT_MS: u64 = 24 * 60 * 60 * 1000;

/// Explicit `wait_for_idle` slices use their budget plus grace. Other
/// turn-long waits use TS's 24 h worker-request budget; controls use a short route.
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
    async fn route_command_ordered(
        &self,
        resident: &Arc<ResidentWorker>,
        command_type: &str,
        payload: Value,
        timeout_ms: u64,
        admission: RouteAdmission,
        enqueue_done: &mut Option<oneshot::Sender<()>>,
    ) -> Result<WorkerReply> {
        let cmd_tx = {
            let guard = resident.cmd_tx.lock().await;
            guard.clone().ok_or_else(|| anyhow!(WORKER_NOT_CONNECTED))?
        };
        self.route_command_on_ordered(
            resident,
            cmd_tx,
            command_type,
            payload,
            timeout_ms,
            admission,
            enqueue_done,
        )
        .await
    }

    /// Route over an explicit worker channel: the handshake's own private one, or the
    /// resident's installed channel via [`Self::route_command`] — only the channel differs.
    pub(crate) async fn route_command_on(
        &self,
        resident: &Arc<ResidentWorker>,
        cmd_tx: mpsc::Sender<WorkerRequest>,
        command_type: &str,
        payload: Value,
        timeout_ms: u64,
        admission: RouteAdmission,
    ) -> Result<WorkerReply> {
        self.route_command_on_ordered(
            resident,
            cmd_tx,
            command_type,
            payload,
            timeout_ms,
            admission,
            &mut None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn route_command_on_ordered(
        &self,
        resident: &Arc<ResidentWorker>,
        cmd_tx: mpsc::Sender<WorkerRequest>,
        command_type: &str,
        payload: Value,
        timeout_ms: u64,
        admission: RouteAdmission,
        enqueue_done: &mut Option<oneshot::Sender<()>>,
    ) -> Result<WorkerReply> {
        // Bounded admission: a client request answers the overload refusal when the bound is
        // full; internal traffic waits for a slot inside the budget.
        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
        // The semaphore methods take their Arc by value (the permit owns it for its
        // lifetime), so the route hands them a strong reference of their own.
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
                    // Both remaining shapes are budget exhaustion: the wait elapsed, or the
                    // semaphore closed with its resident.
                    Ok(Err(_)) | Err(_) => return Err(anyhow!(WORKER_READ_TIMED_OUT)),
                }
            }
        };
        // A retired worker admits no client request (the
        // retire-then-release order of the idle passivation fence): the
        // check runs after admission, so a route that passed readiness
        // before the retire cannot enqueue behind it.
        if matches!(admission, RouteAdmission::ClientRequest) && resident.route_state().retired() {
            return Err(anyhow!(WORKER_NOT_CONNECTED));
        }
        let (reply_tx, mut reply_rx) = oneshot::channel();
        let request_id = uuid::Uuid::new_v4().to_string();
        resident
            .pending
            .lock()
            .await
            .insert(request_id.clone(), reply_tx);
        // A full channel means the writer pump is wedged: client commands answer the same
        // overload refusal (a cancelled send enqueues nothing, so a retry cannot duplicate).
        let (committed_tx, mut committed_rx) = if enqueue_done.is_some() {
            let (tx, rx) = oneshot::channel();
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };
        let request = WorkerRequest {
            request_id: request_id.clone(),
            command_type: command_type.to_string(),
            payload,
            committed: committed_tx,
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
        let reply_outcome = loop {
            if let Some(rx) = committed_rx.as_mut() {
                tokio::select! {
                    biased;
                    committed = rx => {
                        committed_rx = None;
                        if committed.is_ok() {
                            drop(enqueue_done.take());
                        }
                    }
                    outcome = tokio::time::timeout_at(deadline, &mut reply_rx) => {
                        break outcome;
                    }
                }
            } else {
                break tokio::time::timeout_at(deadline, &mut reply_rx).await;
            }
        };
        match reply_outcome {
            // The writer pump resolves provably-unsent requests with the not-connected
            // failure: surface it as the retryable route error, not a worker response.
            Ok(Ok(WorkerReply::Typed(response)))
                if !response.success && response.error.as_deref() == Some(WORKER_NOT_CONNECTED) =>
            {
                Err(anyhow!(WORKER_NOT_CONNECTED))
            }
            Ok(Ok(reply)) => Ok(reply),
            Ok(Err(_)) => Err(anyhow!(WORKER_SOCKET_CLOSED)),
            Err(_) => {
                // A timed-out request's reply slot must not sit in the pending map forever
                // (a wedged worker never answers).
                resident.pending.lock().await.remove(&request_id);
                Err(anyhow!(WORKER_READ_TIMED_OUT))
            }
        }
    }

    /// Route one client-facing command, waiting out an in-flight worker replacement inside
    /// the budget; only the not-connected error is retried (never duplicates a command).
    pub(crate) async fn route_command_ready(
        self: &Arc<Self>,
        resident: &Arc<ResidentWorker>,
        command_type: &str,
        payload: Value,
        timeout_ms: u64,
        admission: RouteAdmission,
    ) -> Result<WorkerReply> {
        self.route_command_ready_ordered(
            resident,
            command_type,
            payload,
            timeout_ms,
            admission,
            None,
        )
        .await
    }

    async fn route_command_ready_ordered(
        self: &Arc<Self>,
        resident: &Arc<ResidentWorker>,
        command_type: &str,
        payload: Value,
        timeout_ms: u64,
        admission: RouteAdmission,
        mut enqueue_done: Option<oneshot::Sender<()>>,
    ) -> Result<WorkerReply> {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            self.await_route_ready(resident, deadline).await?;
            let remaining_ms = deadline
                .saturating_duration_since(tokio::time::Instant::now())
                .as_millis() as u64;
            match self
                .route_command_ordered(
                    resident,
                    command_type,
                    payload.clone(),
                    remaining_ms,
                    admission,
                    &mut enqueue_done,
                )
                .await
            {
                // The socket died before the send: the command never reached a worker, so
                // waiting for the replacement and sending again cannot duplicate it.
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

    /// The typed [`Self::route_command`]: supervisor-internal forwards read the
    /// response tree, so the relayed byte path parses back here.
    pub(crate) async fn route_command_typed(
        &self,
        resident: &Arc<ResidentWorker>,
        command_type: &str,
        payload: Value,
        timeout_ms: u64,
        admission: RouteAdmission,
    ) -> Result<DaemonResponse> {
        self.route_command_typed_ordered(
            resident,
            command_type,
            payload,
            timeout_ms,
            admission,
            &mut None,
        )
        .await
    }

    pub(crate) async fn route_command_typed_ordered(
        &self,
        resident: &Arc<ResidentWorker>,
        command_type: &str,
        payload: Value,
        timeout_ms: u64,
        admission: RouteAdmission,
        enqueue_done: &mut Option<oneshot::Sender<()>>,
    ) -> Result<DaemonResponse> {
        self.route_command_ordered(
            resident,
            command_type,
            payload,
            timeout_ms,
            admission,
            enqueue_done,
        )
        .await?
        .typed()
    }

    /// The typed [`Self::route_command_on`]: the handshake's private-channel route.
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

    /// The typed [`Self::route_command_ready`].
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

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn route_command_ready_typed_ordered(
        self: &Arc<Self>,
        resident: &Arc<ResidentWorker>,
        command_type: &str,
        payload: Value,
        timeout_ms: u64,
        admission: RouteAdmission,
        enqueue_done: Option<oneshot::Sender<()>>,
    ) -> Result<DaemonResponse> {
        self.route_command_ready_ordered(
            resident,
            command_type,
            payload,
            timeout_ms,
            admission,
            enqueue_done,
        )
        .await?
        .typed()
    }

    /// Wait until the resident is route-ready (a live connection whose session
    /// create completed), bailing fast on retired/stopping workers.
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
            // Sleep until the route state moves or the deadline passes.
            match tokio::time::timeout_at(deadline, state.changed()).await {
                Ok(Ok(())) => {}
                // The resident (and its watch sender) was dropped entirely.
                Ok(Err(_)) => bail!(WORKER_NOT_CONNECTED),
                Err(_) => bail!(WORKER_READ_TIMED_OUT),
            }
        }
    }

    #[cfg(test)]
    pub(crate) async fn route_client_command(
        self: &Arc<Self>,
        command: &DaemonCommand,
        client_id: &str,
        attached: &Arc<crate::supervisor::subscribers::ClientSubscriptions>,
        command_id: String,
        type_name: String,
        raw_out: Option<&tokio::sync::mpsc::Sender<(Vec<Outbound>, bool)>>,
    ) -> (Vec<Value>, bool) {
        self.route_client_command_ordered(
            command, client_id, attached, command_id, type_name, raw_out, None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn route_client_command_ordered(
        self: &Arc<Self>,
        command: &DaemonCommand,
        client_id: &str,
        attached: &Arc<crate::supervisor::subscribers::ClientSubscriptions>,
        command_id: String,
        type_name: String,
        raw_out: Option<&tokio::sync::mpsc::Sender<(Vec<Outbound>, bool)>>,
        enqueue_done: Option<oneshot::Sender<()>>,
    ) -> (Vec<Value>, bool) {
        // Routing gate: the generic forward requires the `activeSessionId` field
        // (present-but-empty is an unknown session).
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
        // The rebind target when the selector addresses a superseded id: the
        // routed command is rewritten to the current id.
        let mut rebound_to: Option<String> = None;
        let resident = if let Ok(resident) = self.registry.resolve(&selector).await {
            resident
        } else {
            // Spec §10.4: attach-by-durable-id at any time. A restore pass may still be
            // bringing the session up, so the command queues server-side behind it.
            self.await_restore_target(&selector).await;
            match self.registry.resolve(&selector).await {
                Ok(resident) => resident,
                Err(_) => {
                    // The stale-active-id rebind: the command never reached a worker, so
                    // routing once to the current resident delivers it exactly once.
                    if let Some(resident) = self.binding_target(&selector).await {
                        // A detach addressed to a superseded id has no worker to reach:
                        // forwarding it would drop the client's fresh attach, so retire
                        // the stale address here.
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
                    } else {
                        // The passivated-session surfaces (TS's
                        // whole-worker idle eviction: the worker is gone,
                        // the session file survives). A prompt-family
                        // command (or an attach) aimed at a session whose
                        // worker stopped resolves the SAVED session and
                        // wakes it (reuse a resident host, otherwise launch
                        // a fresh worker over the file — TS's tier-2
                        // relaunch); a delete's kill marker resolves the
                        // ledger edge and tombstones without a worker. A
                        // parent-directed rename must hydrate its target
                        // the same way (TS `renameAgentFamilySession`
                        // resolves through the hydrated target).
                        if matches!(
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
                            // An attaching client's telemetry opt-out rides the wake: the
                            // attach gate admits it only to a worker that kept the opt-out.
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
                                        self.rebind_connection(&selector, &resident, attached)
                                            .await,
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
                            // A family member's read of a session no worker holds (a
                            // passivated child): a read-only open of its file, never a wake.
                            let response =
                                match saved_session_messages(session_file, *start, *limit, roles)
                                    .await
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
                                // The delete of a stopped child: no worker to kill — the ledger
                                // tombstone IS the deletion boundary.
                                let child_id = rest
                                    .get("rlmChildId")
                                    .and_then(Value::as_str)
                                    .map(str::to_string);
                                match self
                                    .tombstone_saved_rlm_child(
                                        &selector,
                                        child_id.as_deref(),
                                        reason,
                                    )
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
                                                &format!(
                                                    "Failed to delete RLM subagent: {error:#}"
                                                ),
                                                None,
                                            ))],
                                            false,
                                        );
                                    }
                                }
                            }
                            // No delete marker: a kill of a stopped session stays the plain
                            // unknown-session error — nothing to kill.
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
            }
        };
        // The plain-kill gate (TS `isRootKill`): the `rlmCloseReason` marker is a child-close
        // cascade, not a root kill. Only the plain kill tombstones and finalizes BEFORE the
        // worker is told, so a mid-stop death adopts the tombstone.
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
        // A delete's deletion boundary persists BEFORE the teardown: a failed tombstone is
        // a failed, retryable deletion; a plain stop must not tombstone the child.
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
                // A dead worker can never answer the kill: a routed kill would fail (not
                // connected) after the stop already ran. The tombstone stands, so the stop
                // completes without a handshake and the delete succeeds.
                let (pid, start_id) = {
                    let descriptor = resident.descriptor.lock().await;
                    (descriptor.pid, descriptor.process_start_id.clone())
                };
                if super::worker_lifecycle::worker_process_gone(pid, start_id).await {
                    let child_descriptor = resident.descriptor.lock().await.clone();
                    let _ = self.finish_plain_kill_stop(&resident, rest).await;
                    if !rest.contains_key("rlmLedgerDelete") {
                        self.notify_parent_of_child_termination(
                            &child_descriptor,
                            "exited",
                            "Child worker stopped externally".to_string(),
                            true,
                        )
                        .await;
                    }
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
        // The scoped idle cancel must reach a worker that reads the
        // scope: an older worker answers EVERY abort with the full
        // queue-suspending abort, so forwarding would mutate true-idle
        // queues. Refuse at the routing boundary — the serving worker's
        // own `worker_auth` advertisement is the only gate that matters
        // (the supervisor's own hello is not evidence about the adopted
        // worker's binary); never fall back to the plain abort.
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
                // A telemetry-disabled client may not attach to a worker with telemetry enabled.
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
        // A rebind retargets the routed frame (the worker does not know the
        // superseded id); a rebound reattach routes as the worker's attach.
        let mut worker_command = worker_command;
        if let Some(current) = &rebound_to {
            if let Some(object) = payload.as_object_mut() {
                object.insert("activeSessionId".to_string(), json!(current));
            }
            if worker_command == "reattach" {
                worker_command = "attach";
            }
        }
        // `Kill` is the one client command with a durable pre-route side effect (its stop
        // tombstone), so it rides the never-refused control admission.
        let admission = match command {
            DaemonCommand::Kill { .. } => RouteAdmission::SupervisorInternal,
            _ => RouteAdmission::ClientRequest,
        };
        // TS daemon-supervisor's `routeClientCommand` wraps the live
        // `rename`/`set_session_name` forward in the name-reservation
        // ladder: name uniqueness is daemon-owned, so a session worker's
        // own rename can never mint a duplicate sibling name.
        let response = match command {
            DaemonCommand::Rename { name, .. } | DaemonCommand::SetSessionName { name, .. } => {
                match self.live_session_name_scope(&resident.worker_id, name.trim().to_string()) {
                    Ok(scope) => self
                        .with_session_name_reservation(&scope, async {
                            let reply = self
                                .route_command_ready_ordered(
                                    &resident,
                                    worker_command,
                                    payload,
                                    timeout,
                                    admission,
                                    enqueue_done,
                                )
                                .await?;
                            let response = reply.typed()?;
                            if response.success {
                                self.apply_live_rename_summary(
                                    &resident.worker_id,
                                    &response,
                                    name,
                                );
                            }
                            Ok(WorkerReply::Typed(response))
                        })
                        .await
                        .unwrap_or_else(|error| Err(anyhow!(error))),
                    Err(error) => Err(anyhow!(error)),
                }
            }
            _ => {
                self.route_command_ready_ordered(
                    &resident,
                    worker_command,
                    payload,
                    timeout,
                    admission,
                    enqueue_done,
                )
                .await
            }
        };
        // The byte relay: a routed response the supervisor neither edits nor
        // inspects goes to the client as the worker's own payload bytes with
        // the client's command id spliced in front. The worker serializes
        // `response_line` (id absent), so its payload opens with
        // `"type":"response"` and the splice reproduces the exact line the
        // typed path would - without the parse, the per-key clone walk of
        // `from_value`, the `response_line` deep clone, and the re-serialize.
        // The typed path stays for every response this arm edits or reads
        // beyond the frame header's hints: the chunked-snapshot attach
        // clients, a rebound reattach (command echo rewrite), and the
        // small-payload bookkeeping commands (detach, kill, rename,
        // set_session_name, the promote-owned catalog forms). An
        // attach-family relay also needs the frame header's
        // success/activeSessionId hints for the
        // supervisor's own bookkeeping; a hint-less one falls back to the
        // typed parse so the bookkeeping never silently changes shape.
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
                    | DaemonCommand::RenameSavedSession { .. }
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
                // Only the response_line shape splices: prepending the id reproduces the
                // typed path's key order exactly.
                let has_payload = reply
                    .relayed_payload()
                    .is_some_and(|payload| payload.starts_with(b"{\"type\":\"response\""));
                let hints_present = !attach_family
                    || (reply.relayed_success().is_some()
                        && reply.relayed_active_session_id().is_some());
                has_payload && hints_present && !typed_needed
            }
            // No raw queue or a typed-only command: the typed path below.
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
                // Worker replies carry no client request id; clients match
                // responses by the id they sent, so stamp it back here.
                response.id = Some(command_id.clone());
                // A rebound reattach routed as the worker's attach still
                // answers as the command the client sent.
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
                            // The binding table learns the id the worker reports (a durable-id or
                            // file-stem attach resolves to the worker's current id).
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
                            // The client's own capability set, not the supervisor's, is echoed in
                            // the attach result.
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
                        // The retire removes the RESIDENT's active id — the id the attached list
                        // actually holds (the selector may be a durable-id alias). The registry
                        // entry goes first: delivery stops at the detach instant.
                        attached.detach(&self.session_subscribers, &resident.worker_id);
                    }
                }
                if let DaemonCommand::Kill { rest, .. } = command {
                    // TS's root-kill `finally`: the stop completes on a rejected or timed-out
                    // forward too; the marker-carrying child closes keep the success gate.
                    if plain_kill {
                        let child_descriptor = resident.descriptor.lock().await.clone();
                        let _ = self.finish_plain_kill_stop(&resident, rest).await;
                        if !rest.contains_key("rlmLedgerDelete") {
                            self.notify_parent_of_child_termination(
                                &child_descriptor,
                                "exited",
                                "Child worker stopped externally".to_string(),
                                true,
                            )
                            .await;
                        }
                    } else if response.success {
                        // A cascade-stop failure is observable (logged) instead of silently
                        // skipping the retire/registry/passivation tail.
                        if let Err(error) = self.stop_worker(&resident).await {
                            self.log_line(&format!(
                                "session worker {} stop after kill failed: {error:#}; the tombstoned descriptor holds the stop for the next boot",
                                resident.worker_id
                            ));
                        }
                    }
                }
                if let DaemonCommand::RenameSavedSession {
                    session_path, name, ..
                } = command
                {
                    self.apply_rename_saved_session_roster_update(
                        &resident.worker_id,
                        session_path,
                        name.trim(),
                        &mut response,
                    );
                }
                if let DaemonCommand::Rename { name, .. }
                | DaemonCommand::SetSessionName { name, .. } = command
                {
                    // A subagent rename is durable in the ledger, so the
                    // passive roster keeps the new name after passivation.
                    // The TS worker appends it in `applyStateSessionName`
                    // for both commands; the Rust port keeps the one
                    // supervisor-side block.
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
                // TS's root-kill `finally` runs its stop on a thrown forward as well, so the
                // lease cannot outlive the command; child closes keep the plain forward.
                // When the worker disconnected or exited mid-kill and the plain-kill stop
                // completed cleanly, the target session is stopped, retired, and finalized:
                // answer success instead of surfacing the dead worker's route failure (parity
                // with the pre-route gone-worker fast path above).
                if plain_kill {
                    if let DaemonCommand::Kill { rest, .. } = command {
                        let (pid, start_id) = {
                            let descriptor = resident.descriptor.lock().await;
                            (descriptor.pid, descriptor.process_start_id.clone())
                        };
                        let child_descriptor = resident.descriptor.lock().await.clone();
                        let worker_already_gone =
                            super::worker_lifecycle::worker_process_gone(pid, start_id).await;
                        let stopped = self.finish_plain_kill_stop(&resident, rest).await;
                        if (stopped || worker_already_gone) && !rest.contains_key("rlmLedgerDelete")
                        {
                            self.notify_parent_of_child_termination(
                                &child_descriptor,
                                "exited",
                                "Child worker stopped externally".to_string(),
                                true,
                            )
                            .await;
                        }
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

    /// The saved-session wake for a passivated session (TS's tier-2 relaunch); a selector
    /// that resolves to no saved session falls through to the unknown-session error.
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
                // The routing selector is the session's ACTIVE id (the registry key), which
                // the catalog and ledger edges do not carry — the ROSTER row does.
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
        // The command itself is untouched: the caller rebinds and routes it to the
        // woken resident (the prompt lands as the next turn on the replayed file).
    }

    /// The roster-row wake: a passive (or live-but-unregistered) row carrying
    /// this active session id names the session file to launch a worker over.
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
        let (
            depth,
            child_id,
            parent_session_id,
            parent_session_path,
            is_child,
            decision_child,
            subagent_effort,
        ) = {
            let roster = self.roster.lock().unwrap();
            roster.by_active_session_id(selector).map_or(
                (
                    0,
                    String::new(),
                    String::new(),
                    String::new(),
                    false,
                    false,
                    None,
                ),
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
                        row.summary
                            .get("subagentEffort")
                            .and_then(Value::as_str)
                            .and_then(pa_types::ai::subagent_effort_from_str),
                    )
                },
            )
        };
        let cwd = crate::session_store::read_session_info(std::path::Path::new(&session_file))
            .map_or_else(|| "/".to_string(), |info| info.cwd);
        // The identity rides `config.rlmDepth` + `runtime_metadata.rlmChildId` —
        // the keys launch_worker copies into the DURABLE create command's rest.
        let mut config = saved_session_wake_config(
            &cwd,
            depth,
            decision_child,
            subagent_effort,
            is_child,
            &parent_session_path,
        );
        let mut runtime_metadata = json!({ "rlmChildId": child_id });
        if is_child {
            runtime_metadata["kind"] = json!("subagent");
            if !parent_session_id.is_empty() {
                runtime_metadata["parentSessionId"] = json!(parent_session_id);
            }
            if !parent_session_path.is_empty() {
                if let Some(board_path) = self.parent_board_path(&parent_session_path).await {
                    config["boardPath"] = board_path;
                }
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
        // Reuse before launching (TS `createOrReuseWorker`): a concurrent revival
        // may already host the file.
        if let Some(resident) = self.registry.find_by_session_file(&session_file).await {
            return Some(crate::messaging::WakeOutcome::Woken(resident));
        }
        // The caller's route budget bounds the WAIT, not the launch: the launch detaches and
        // runs to completion; a timeout tries the join lookup first.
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
                // The check-and-launch race: the rival wins the session lease while this launch
                // runs, so the loser joins the rival's resident instead of failing its command.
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

    /// The ledger tombstone for a delete aimed at a STOPPED child: no worker to kill, the
    /// tombstone IS the deletion boundary, persisted before any teardown.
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
        // The child's identity: the explicit id the parent's delete carries, else
        // the live ledger edge matching the selector.
        let (session_file, appended) = {
            let ledger = Arc::clone(&ledger);
            let selector = selector.to_string();
            let child_id = child_id.map(str::to_string);
            tokio::task::spawn_blocking(move || -> anyhow::Result<(String, bool)> {
                let edges = ledger
                    .live_edges()
                    .with_context(|| "read the spawn ledger edges".to_string())?;
                if let Some((child_id, session_file)) =
                    resolve_ledger_child(&edges, &selector, child_id.as_deref())
                {
                    ledger
                        .append_delete(&child_id, &session_file, reason)
                        .with_context(|| format!("tombstone RLM subagent {child_id}"))?;
                    return Ok((session_file, true));
                }
                let tombstoned: Vec<_> = ledger
                    .edges(true)
                    .with_context(|| "read the spawn ledger edges".to_string())?
                    .into_iter()
                    .filter(|edge| edge.deleted.is_some())
                    .collect();
                let Some((_, session_file)) =
                    resolve_ledger_child(&tombstoned, &selector, child_id.as_deref())
                else {
                    anyhow::bail!("stopped RLM subagent \"{selector}\" is not in the spawn ledger");
                };
                Ok((session_file, false))
            })
            .await??
        };
        if !appended {
            // A retry after the boundary already stands: an earlier attempt tombstoned the
            // edge and ran its finalize, so only a still-running worker blocks the delete.
            // The first attempt may have stopped after appending its tombstone: the same
            // finalization reruns without writing a second boundary.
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
        }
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
            // A revival raced the delete: the tombstone stands as the durable boundary, but the
            // revived session stays live — no archive, no artifact sweep.
            return Ok(());
        }
        {
            let root = std::path::PathBuf::from(&session_file);
            tokio::task::spawn_blocking(move || {
                crate::stop_cleanup::finalize_archived_stop(&ledger, &root, &live);
            })
            .await?;
        }
        // The sweep unlinks the descendants' transcripts: their spend must be
        // in the usage ledger first.
        let moved = self
            .reconcile_usage(std::path::Path::new(&session_file))
            .await;
        {
            let root = std::path::PathBuf::from(&session_file);
            tokio::task::spawn_blocking(move || {
                crate::saved_session_commands::remove_session_artifacts(&root);
            })
            .await?;
        }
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

/// `get_session_messages` over a session file no worker holds; the file I/O runs off
/// the async runtime.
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

/// The ledger edge a delete addresses, as `(child_id, child_file)`. `rlmChildId` is the durable
/// key; the selector is the child's LIVE id, NOT the file stem. Order: (1a) edge matching BOTH
/// the stem and the id; (1b) the LAST edge carrying the id; (2) the stem-matching edge.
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

/// The client response line for one relayed worker payload: the worker's
/// own `response_line` bytes with the client's command id spliced in front.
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

#[cfg(test)]
mod tests {
    use super::*;

    /// The saved-session wake replays the row's delegation effort: a
    /// revived child keeps its prompt layer instead of falling back to
    /// the settings default (the pre-fix exposure).
    #[test]
    fn the_saved_session_wake_config_replays_the_effort() {
        let config = saved_session_wake_config(
            "/c",
            1,
            false,
            Some(pa_types::ai::SubagentEffort::Low),
            true,
            "/agent/sessions/parent.jsonl",
        );
        assert_eq!(config["subagentEffort"], json!("low"));
        assert_eq!(
            config["parentSessionPath"],
            json!("/agent/sessions/parent.jsonl")
        );
        // A row without the effort (a session that never pinned one) sends
        // no key: the revived child resolves the current settings default.
        let config = saved_session_wake_config("/c", 0, false, None, false, "");
        assert!(config.get("subagentEffort").is_none());
        assert!(config.get("parentSessionPath").is_none());
        // The parent edge stays child-gated.
        let config =
            saved_session_wake_config("/c", 0, false, None, false, "/agent/sessions/parent.jsonl");
        assert!(config.get("parentSessionPath").is_none());
    }
}
