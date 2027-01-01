//! Command routing between clients and workers: the route tables, the
//! per-request deadlines, and the worker-not-connected refusal.
use super::{
    anyhow, attach_client_capabilities, bail, client_command_payload, command_active_session_id,
    json, mpsc, oneshot, response_failure, response_line, response_success, streamed_attach_lines,
    wants_chunked, Arc, DaemonCommand, DaemonResponse, Duration, Outbound, ResidentWorker, Result,
    RosterFamilySeedOwner, RouteAdmission, SnapshotPurpose, Supervisor, Value, WorkerReply,
    WorkerRequest,
};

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

mod client;
mod saved;

#[cfg(test)]
mod tests;
