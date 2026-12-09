use super::{
    active_session_id_of, anyhow, app_version, bind_transport, broadcast,
    create_daemon_replay_info, current_protocol_info, default_client_capabilities, json,
    normalize_client_capabilities, peer_command_allowed, response_failure, response_success,
    worker_peer_command_allowed, worker_server_capabilities, write_frame, write_frame_segments,
    Arc, AtomicU64, ConnectionRole, Context, DaemonOutbound, DaemonResponse, DaemonResumeCursor,
    Map, Ordering, Result, TransportStream, Value, Worker, WorkerRecoveryJournal, DAEMON_SCHEMA_ID,
    DAEMON_SCHEMA_REVISION, DEFAULT_PRIVATE_FRAME_LIMITS, PEER_COMMAND_NOT_ALLOWED,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AuthOutcome {
    Authenticated,
    Failed,
}

pub(crate) struct OutboundFrame {
    pub(crate) payload: Vec<u8>,
    pub(crate) outbound_type: &'static str,
    pub(crate) seq: u64,
}

impl OutboundFrame {
    pub(crate) fn session_event(payload: Vec<u8>) -> Self {
        OutboundFrame {
            payload,
            outbound_type: "session_event",
            seq: 0,
        }
    }

    pub(crate) fn side_question_event(payload: Vec<u8>) -> Self {
        OutboundFrame {
            payload,
            outbound_type: "side_question_event",
            seq: 0,
        }
    }

    pub(crate) fn heartbeats_changed() -> Self {
        OutboundFrame {
            payload: br#"{"type":"heartbeats_changed"}"#.to_vec(),
            outbound_type: "heartbeats_changed",
            seq: 0,
        }
    }

    pub(crate) fn model_catalog_changed() -> Self {
        OutboundFrame {
            payload: br#"{"type":"model_catalog_changed"}"#.to_vec(),
            outbound_type: "model_catalog_changed",
            seq: 0,
        }
    }
}

pub(crate) struct EventPump {
    events: broadcast::Sender<Arc<OutboundFrame>>,
    next_seq: AtomicU64,
    send_guard: std::sync::Mutex<()>,
}

impl EventPump {
    pub(crate) fn new() -> Self {
        let (events, _) = broadcast::channel(4096);
        EventPump {
            events,
            next_seq: AtomicU64::new(0),
            send_guard: std::sync::Mutex::new(()),
        }
    }

    pub(crate) fn subscribe(&self) -> broadcast::Receiver<Arc<OutboundFrame>> {
        self.events.subscribe()
    }

    pub(crate) fn send(&self, mut frame: OutboundFrame) {
        let _guard = self.send_guard.lock().unwrap();
        frame.seq = self.next_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let _ = self.events.send(Arc::new(frame));
    }

    /// The current broadcast sequence: a response written now must wait for
    /// every frame with a sequence up to this value to be flushed.
    pub(crate) fn current_seq(&self) -> u64 {
        self.next_seq.load(Ordering::SeqCst)
    }
}

/// One connection's outbound state: the framed writer plus the fan-out's
/// flush position; response writes wait for the fan-out to catch up, so
/// a command's events precede its response.
pub(crate) struct ConnectionSink {
    pub(crate) writer:
        Arc<tokio::sync::Mutex<Box<dyn pa_types::platform::transport::AsyncWriteHalf>>>,
    /// The fan-out's flush position; `FLUSH_CLOSED` once the fan-out ended
    /// (the sink's permanent receiver keeps watch sends from dropping).
    flushed: tokio::sync::watch::Sender<u64>,
    _flushed_anchor: tokio::sync::watch::Receiver<u64>,
    /// The first broadcast sequence this connection can receive: a gate
    /// below `entry_seq` is already satisfied.
    entry_seq: u64,
}

/// The fan-out either wrote every frame or the connection ended; a waiting
/// response proceeds on both paths.
const FLUSH_CLOSED: u64 = u64::MAX;

impl ConnectionSink {
    pub(crate) fn new(
        writer: Arc<tokio::sync::Mutex<Box<dyn pa_types::platform::transport::AsyncWriteHalf>>>,
        entry_seq: u64,
    ) -> Self {
        let (flushed, flushed_anchor) = tokio::sync::watch::channel(0);
        ConnectionSink {
            writer,
            flushed,
            _flushed_anchor: flushed_anchor,
            entry_seq,
        }
    }

    pub(crate) fn mark_flushed(&self, seq: u64) {
        let _ = self.flushed.send(seq);
    }

    pub(crate) fn mark_closed(&self) {
        let _ = self.flushed.send(FLUSH_CLOSED);
    }

    pub(crate) async fn wait_flushed(&self, gate: u64) {
        if gate < self.entry_seq {
            return;
        }
        let mut rx = self.flushed.subscribe();
        loop {
            if *rx.borrow_and_update() >= gate {
                return;
            }
            if rx.changed().await.is_err() {
                return;
            }
        }
    }
}

struct SupervisorClaimRelease {
    role: Arc<std::sync::Mutex<crate::peer::ConnectionRole>>,
    claims: Arc<std::sync::atomic::AtomicUsize>,
}

struct SessionAttachGuard {
    worker: Arc<Worker>,
    token: String,
}

impl Drop for SessionAttachGuard {
    fn drop(&mut self) {
        self.worker.release_session_attachments(&self.token, true);
    }
}

impl Drop for SupervisorClaimRelease {
    fn drop(&mut self) {
        let supervisor = matches!(
            *self.role.lock().unwrap(),
            crate::peer::ConnectionRole::Supervisor { .. }
        );
        if supervisor {
            self.claims
                .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        }
    }
}

impl Worker {
    /// # Errors
    /// # Panics
    pub async fn serve(self: Arc<Self>) -> Result<()> {
        if let Err(error) = crate::socket::prepare_socket_path(&self.config.socket_path).await {
            self.listener_closed.notify_one();
            return Err(error);
        }
        let listener = match bind_transport(&self.config.socket_path).await {
            Ok(listener) => listener,
            Err(error) => {
                let error = error.context(format!(
                    "bind worker socket {}",
                    self.config.socket_path.display()
                ));
                self.listener_closed.notify_one();
                return Err(error);
            }
        };
        crate::socket::bind_capture_gap().await;
        *self.bound_socket_identity.lock().unwrap() =
            crate::socket::socket_identity(&self.config.socket_path);
        crate::socket::restrict_socket_path(&self.config.socket_path);
        match WorkerRecoveryJournal::open(&self.config.recovery_journal_path) {
            Ok(journal) => *self.recovery.lock().unwrap() = Some(journal),
            Err(error) => {
                drop(listener);
                let identity = self.bound_socket_identity.lock().unwrap().clone();
                crate::socket::cleanup_socket_path_after_close(&self.config.socket_path, identity);
                self.listener_closed.notify_one();
                return Err(error);
            }
        }
        if !self.config.supervisor_socket_path.as_os_str().is_empty() {
            crate::supervisor_lost::start(self.clone());
        }

        let accept_error = loop {
            let stream = tokio::select! {
                accepted = listener.accept() => match accepted {
                    Ok(accepted) => {
                        if std::env::var("PA_DAEMON_DEBUG").is_ok() {
                            eprintln!("[worker {}] accepted connection", std::process::id());
                        }
                        accepted
                    }
                    Err(error) => break Some(anyhow!("worker accept: {error}")),
                },
                () = self.listener_close_requested.notified() => break None,
            };
            let worker = Arc::clone(&self);
            tokio::spawn(async move {
                if let Err(error) = worker.handle_connection(stream).await {
                    eprintln!("pa-daemon worker connection error: {error:#}");
                }
            });
        };
        drop(listener);
        self.listener_closed.notify_one();
        if let Some(error) = accept_error {
            return Err(error);
        }
        std::future::pending::<Result<()>>().await
    }

    async fn handle_connection(self: Arc<Self>, stream: Box<dyn TransportStream>) -> Result<()> {
        let (reader, writer) = stream.split();
        let writer = Arc::new(tokio::sync::Mutex::new(writer));
        // The subscription and its entry sequence are captured together
        // (before any awaited write): every frame the receiver can see is at
        // or above `entry_seq`.
        let subscription = self.events.subscribe();
        let entry_seq = self.events.current_seq() + 1;
        let sink = Arc::new(ConnectionSink::new(Arc::clone(&writer), entry_seq));
        {
            let mut sinks = self.connection_sinks.lock().unwrap();
            sinks.retain(|sink| sink.strong_count() > 0);
            sinks.push(Arc::downgrade(&sink));
        }
        // daemon_hello goes out immediately on every connection. The
        // factory lane's advertisement gate reads the settings file
        // (metadata plus a locked read on a cache miss) — off the
        // executor thread, the same spawn_blocking posture as the
        // daemon's other settings reads, and the same fresh-per-connection
        // read the supervisor's hello does.
        let agent_dir = self.config.agent_dir.clone();
        let factory_capabilities =
            tokio::task::spawn_blocking(move || worker_server_capabilities(&agent_dir))
                .await
                .map_err(|error| anyhow::anyhow!("the factory settings read failed: {error:#}"))?;
        let hello = DaemonOutbound::DaemonHello {
            socket_path: self.config.socket_path.to_string_lossy().to_string(),
            protocol: current_protocol_info(),
            schema_id: Some(DAEMON_SCHEMA_ID.to_string()),
            schema_revision: Some(DAEMON_SCHEMA_REVISION),
            app_version: Some(app_version().to_string()),
            runtime: None,
            supervisor_generation: None,
            supervisor_pid: Some(u64::from(std::process::id())),
            supervisor_owner_token: None,
            supervisor_process_start_id: None,
            supervisor_socket_path: None,
            update_resume: None,
            client_id: crate::util::new_display_id(),
            server_capabilities: factory_capabilities,
            rest: Map::default(),
        };
        let hello_bytes = serde_json::to_vec(&hello)?;
        if let Err(error) = self
            .write_frame(
                &writer,
                &json!({ "kind": "outbound", "outboundType": "daemon_hello" }),
                &hello_bytes,
            )
            .await
        {
            if std::env::var("PA_DAEMON_DEBUG").is_ok() {
                eprintln!(
                    "[worker {}] hello write failed: {error:#}",
                    std::process::id()
                );
            }
            return Ok(());
        }

        let role = Arc::new(std::sync::Mutex::new(ConnectionRole::Unauthenticated));

        let _claim_release = SupervisorClaimRelease {
            role: Arc::clone(&role),
            claims: Arc::clone(&self.supervisor_claims),
        };

        let (closed_tx, closed_rx) = tokio::sync::watch::channel(false);

        {
            let worker = Arc::clone(&self);
            let sink = Arc::clone(&sink);
            let role = Arc::clone(&role);
            let mut closed = closed_rx;
            tokio::spawn(async move {
                let mut events = subscription;
                loop {
                    tokio::select! {
                        changed = closed.changed() => {
                            let _ = changed;
                            sink.mark_closed();
                            break;
                        }
                        received = events.recv() => {
                            match received {
                                Ok(frame) => {
                                    if role.lock().unwrap().streams_events() {
                                        let active_session_id = active_session_id_of(&frame.payload);
                                        let header = json!({
                                            "kind": "outbound",
                                            "outboundType": frame.outbound_type,
                                            "activeSessionId": active_session_id,
                                        });
                                        if worker
                                            .write_frame(&sink.writer, &header, &frame.payload)
                                            .await
                                            .is_err()
                                        {
                                            sink.mark_closed();
                                            break;
                                        }
                                    }
                                    sink.mark_flushed(frame.seq);
                                }
                                Err(broadcast::error::RecvError::Lagged(_)) => {}
                                Err(broadcast::error::RecvError::Closed) => {
                                    sink.mark_closed();
                                    break;
                                }
                            }
                        }
                    }
                }
            });
        }

        let connection_token = crate::util::new_display_id();
        let _attach_release = SessionAttachGuard {
            worker: Arc::clone(&self),
            token: connection_token.clone(),
        };
        let mut reader =
            crate::framing::PrivateFrameReader::new(reader, DEFAULT_PRIVATE_FRAME_LIMITS);
        loop {
            let frame: Option<crate::framing::PrivateFrame> = reader.read_frame().await?;
            let Some(frame) = frame else {
                let _ = closed_tx.send(true);
                break;
            };
            let command_type = frame
                .header
                .get("commandType")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let request_id = frame
                .header
                .get("requestId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let mut payload: Value = serde_json::from_slice(&frame.payload)
                .with_context(|| format!("invalid worker command JSON for {command_type}"))?;
            if std::env::var("PA_DAEMON_DEBUG").is_ok() {
                eprintln!("[worker {}] got command {command_type}", std::process::id());
            }

            let current_role = role.lock().unwrap().clone();
            match current_role {
                ConnectionRole::Unauthenticated => {
                    let outcome = self
                        .authenticate_connection(&command_type, &payload, &request_id, &role, &sink)
                        .await;
                    if outcome == AuthOutcome::Failed {
                        let _ = closed_tx.send(true);
                        break;
                    }
                }
                ConnectionRole::Supervisor { ref generation } => {
                    if command_type == "worker_register_peer_transport" {
                        let response =
                            self.handle_worker_register_peer_transport(&payload, generation);
                        self.write_response_frame(&sink, &request_id, response)
                            .await;
                        continue;
                    }
                    // Shutdown stays sequential: the reply must precede the exit. Every
                    // other command runs concurrently: a long-running command must not
                    // block aborts or state reads.
                    if command_type == "shutdown" {
                        let response = self.dispatch(&command_type, &payload).await;
                        // The reply must precede the exit, so capture the outcome before
                        // the write consumes the response.
                        let success = response.success;
                        self.write_response_frame(&sink, &request_id, response)
                            .await;
                        if success {
                            self.exit_after_close().await;
                        }
                        continue;
                    }
                    let worker = Arc::clone(&self);
                    let sink = Arc::clone(&sink);
                    let request_id = request_id.clone();
                    let command_type = command_type.clone();
                    tokio::spawn(async move {
                        let response = worker.dispatch(&command_type, &payload).await;
                        worker
                            .write_response_frame(&sink, &request_id, response)
                            .await;
                    });
                }
                ConnectionRole::SessionClient { ref session } => {
                    if matches!(command_type.as_str(), "attach" | "detach") {
                        if let Some(object) = payload.as_object_mut() {
                            object.insert("connectionToken".to_string(), json!(connection_token));
                        }
                    }
                    if !peer_command_allowed(&command_type, &payload, &session.grant) {
                        let failure = response_failure(
                            Some(&request_id),
                            &command_type,
                            PEER_COMMAND_NOT_ALLOWED,
                            None,
                        );
                        self.write_response_frame(&sink, &request_id, failure).await;
                        continue;
                    }
                    let worker = Arc::clone(&self);
                    let sink = Arc::clone(&sink);
                    let request_id = request_id.clone();
                    let command_type = command_type.clone();
                    let session = Arc::clone(session);
                    tokio::spawn(async move {
                        let response = worker.dispatch(&command_type, &payload).await;
                        let success = response.success;
                        if success {
                            match command_type.as_str() {
                                "attach" => session.mark_attached(),
                                "detach" => session.mark_detached(),
                                _ => {}
                            }
                        }
                        worker
                            .write_response_frame(&sink, &request_id, response)
                            .await;
                    });
                }
                ConnectionRole::PeerWorker { ref session } => {
                    if !worker_peer_command_allowed(&command_type, &payload, &session.grant) {
                        let failure = response_failure(
                            Some(&request_id),
                            &command_type,
                            PEER_COMMAND_NOT_ALLOWED,
                            None,
                        );
                        self.write_response_frame(&sink, &request_id, failure).await;
                        continue;
                    }
                    let worker = Arc::clone(&self);
                    let sink = Arc::clone(&sink);
                    let request_id = request_id.clone();
                    let command_type = command_type.clone();
                    tokio::spawn(async move {
                        let response = worker.dispatch(&command_type, &payload).await;
                        worker
                            .write_response_frame(&sink, &request_id, response)
                            .await;
                    });
                }
            }
        }
        Ok(())
    }

    async fn authenticate_connection(
        self: &Arc<Self>,
        command_type: &str,
        payload: &Value,
        request_id: &str,
        role: &Arc<std::sync::Mutex<ConnectionRole>>,
        sink: &ConnectionSink,
    ) -> AuthOutcome {
        if command_type == "peer_auth" {
            return self.handle_peer_auth(payload, request_id, role, sink).await;
        }
        if command_type != "worker_auth" {
            let failure = response_failure(
                Some(request_id),
                "worker_auth",
                "Worker authentication failed",
                None,
            );
            self.write_response_frame(sink, request_id, failure).await;
            return AuthOutcome::Failed;
        }
        match self.authenticate(payload) {
            Ok(()) => {
                if std::env::var("PA_DAEMON_DEBUG").is_ok() {
                    eprintln!("[worker {}] auth ok", std::process::id());
                }
                let generation = payload
                    .get("supervisorGeneration")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let mut capabilities = vec!["agent_roster".to_string()];
                if !self.config.worker_instance_id.is_empty() {
                    capabilities.push("direct_peer_transport".to_string());
                }
                capabilities.push("background_cell_abort".to_string());
                let success = response_success(
                    Some(request_id),
                    "worker_auth",
                    Some(json!({ "capabilities": capabilities })),
                );
                *role.lock().unwrap() = ConnectionRole::Supervisor { generation };
                self.supervisor_claims
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                self.write_response_frame(sink, request_id, success).await;
                AuthOutcome::Authenticated
            }
            Err(error) => {
                let failure =
                    response_failure(Some(request_id), "worker_auth", &error.to_string(), None);
                self.write_response_frame(sink, request_id, failure).await;
                AuthOutcome::Failed
            }
        }
    }

    fn authenticate(&self, payload: &Value) -> Result<()> {
        let token = payload
            .get("token")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if token.is_empty() || token != self.config.token {
            return Err(anyhow!("Worker authentication failed"));
        }
        if payload
            .get("supervisorGeneration")
            .and_then(Value::as_str)
            .is_none()
        {
            return Err(anyhow!("Worker authentication failed"));
        }
        let pid = payload
            .get("supervisorPid")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        if pid == 0 {
            return Err(anyhow!("Worker authentication failed"));
        }
        if payload
            .get("supervisorSocketPath")
            .and_then(Value::as_str)
            .is_none()
        {
            return Err(anyhow!("Worker authentication failed"));
        }
        if let Some(instance) = payload.get("workerInstanceId") {
            if !instance.is_null()
                && instance.as_str() != Some("")
                && instance.as_str().map(str::to_string)
                    != Some(self.config.worker_instance_id.clone())
            {
                return Err(anyhow!("Worker authentication failed"));
            }
        }
        Ok(())
    }

    pub(crate) async fn write_frame(
        &self,
        writer: &Arc<tokio::sync::Mutex<Box<dyn pa_types::platform::transport::AsyncWriteHalf>>>,
        header: &Value,
        payload: &[u8],
    ) -> Result<()> {
        let mut guard = writer.lock().await;
        write_frame(&mut *guard, header, payload, DEFAULT_PRIVATE_FRAME_LIMITS)
            .await
            .context("write private frame")
    }

    pub(crate) async fn write_frame_segments(
        &self,
        writer: &Arc<tokio::sync::Mutex<Box<dyn pa_types::platform::transport::AsyncWriteHalf>>>,
        header: &Value,
        payload: &[u8],
    ) -> Result<()> {
        let mut guard = writer.lock().await;
        write_frame_segments(&mut *guard, header, payload, DEFAULT_PRIVATE_FRAME_LIMITS)
            .await
            .context("write private frame")
    }

    pub(crate) async fn write_response_frame(
        &self,
        sink: &ConnectionSink,
        request_id: &str,
        response: DaemonResponse,
    ) {
        sink.wait_flushed(self.events.current_seq()).await;
        let mut header = json!({
            "kind": "outbound",
            "requestId": request_id,
            "outboundType": "response",
        });
        if matches!(response.command.as_str(), "attach" | "reattach") {
            header["ok"] = json!(response.success);
            if let Some(active_session_id) = response
                .data
                .as_ref()
                .and_then(|data| data.get("activeSessionId"))
                .and_then(Value::as_str)
            {
                header["activeSessionId"] = json!(active_session_id);
            }
        }
        let payload = crate::protocol::response_line_bytes(&response);
        let payload_len = payload.len();
        if let Err(error) = self
            .write_frame_segments(&sink.writer, &header, &payload)
            .await
        {
            eprintln!("pa-daemon worker response write failed: {error:#}");
        }
        drop(payload);
        drop(response);
        pa_types::memory_release::trim_freed_heap_if_large(payload_len);
    }
}

const ATTACH_TAIL_MESSAGE_BUDGET: usize = 512;

impl Worker {
    pub(crate) fn handle_attach(&self, payload: &Value) -> DaemonResponse {
        if let Err(response) = self.require_created("attach") {
            return response;
        }
        self.poke_context_tree_refresh();
        let client_id = payload
            .get("clientId")
            .and_then(Value::as_str)
            .unwrap_or("anonymous")
            .to_string();
        let capabilities = payload
            .get("capabilities")
            .and_then(Value::as_array)
            .map_or_else(default_client_capabilities, |array| {
                normalize_client_capabilities(
                    &array
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect::<Vec<_>>(),
                )
            });
        let echoed_client_capabilities = payload
            .get("clientCapabilities")
            .and_then(Value::as_array)
            .map(|array| {
                array
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect::<Vec<String>>()
            });
        let resume_cursor = payload
            .get("resumeCursor")
            .cloned()
            .filter(|value| !value.is_null())
            .and_then(|value| serde_json::from_value::<DaemonResumeCursor>(value).ok());

        let (mut core, summary_inputs, connection_inputs) = self.attach_inputs();
        let retained = match payload.get("connectionToken").and_then(Value::as_str) {
            Some(token) => self.register_session_attach(token, &client_id),
            None => true,
        };
        if retained && !core.attached_client_ids.iter().any(|id| id == &client_id) {
            core.attached_client_ids.push(client_id.clone());
        }
        let summary = self.summary_locked(&core, summary_inputs);
        let client_capabilities = echoed_client_capabilities
            .clone()
            .unwrap_or_else(|| capabilities.clone());
        let windowed = crate::snapshot_stream::wants_windowed(&client_capabilities);
        let (mut messages, history_before_entry_id, last_user_prompt_ms) = match core.store.as_ref()
        {
            Some(store) if windowed => store
                .transcript_page(&pa_types::daemon::TranscriptPage::End {
                    before: None,
                    limit: ATTACH_TAIL_MESSAGE_BUDGET,
                })
                .map_or((Vec::new(), None, None), |page| {
                    let last_user_prompt_ms =
                        page.more.then(|| store.last_user_prompt_ms()).flatten();
                    (
                        page.messages,
                        page.first_entry_id.filter(|_| page.more),
                        last_user_prompt_ms,
                    )
                }),
            Some(store) => (store.messages(), None, None),
            None => (Vec::new(), None, None),
        };
        if crate::snapshot_stream::wants_image_elision(&client_capabilities) {
            crate::snapshot_stream::elide_snapshot_image_payloads(&mut messages);
        }
        let state = Self::connection_state_locked(&core, connection_inputs);
        let last_event_sequence = core.last_event_sequence;
        let generation = core.generation.clone();
        let active_session_id = core.active_session_id.clone();
        drop(core);
        let replay =
            create_daemon_replay_info(resume_cursor.as_ref(), last_event_sequence, &generation);
        let cursor = json!({ "generation": generation, "sequence": last_event_sequence });
        let summary_value = serde_json::to_value(&summary).unwrap_or(Value::Null);
        let state_value = serde_json::to_value(&state).unwrap_or(Value::Null);
        let mut snapshot = json!({
            "activeSessionId": active_session_id,
            "summary": summary_value,
            "state": state_value,
            "messages": Value::Null,
            "lastEventSequence": last_event_sequence,
            "lastEventCursor": cursor,
            "children": [],
        });
        snapshot["messages"] = Value::Array(messages);
        if let Some(entry_id) = history_before_entry_id {
            snapshot["historyBeforeEntryId"] = json!(entry_id);
            if let Some(last_user_prompt_ms) = last_user_prompt_ms {
                snapshot["lastUserPromptMs"] = json!(last_user_prompt_ms);
            }
        }
        let slim = capabilities.iter().any(|cap| cap == "slim_attach");
        let mut result = json!({
            "protocol": { "name": "prime-agent.daemon", "version": 7 },
            "activeSessionId": active_session_id,
        });
        if !slim {
            result["state"] = summary_value;
            result["messages"] = snapshot["messages"].clone();
        }
        result["snapshot"] = snapshot;
        result["replay"] = json!(replay);
        result["lastEventSequence"] = json!(last_event_sequence);
        result["lastEventCursor"] = cursor;
        result["client"] = json!({
            "id": client_id,
            "capabilities": echoed_client_capabilities.unwrap_or(capabilities),
        });
        {
            let client_env: std::collections::BTreeMap<String, String> = payload
                .get("env")
                .cloned()
                .and_then(|env| serde_json::from_value(env).ok())
                .map(|env| crate::herdr::filter_client_env(&env))
                .unwrap_or_default();
            if let Some(config) = crate::herdr::HerdrConfig::from_env(&client_env) {
                let (active, session_ref, rlm_depth) = {
                    let core = self.core.lock().unwrap();
                    (core.busy, Worker::herdr_session_ref(&core), core.rlm_depth)
                };
                if rlm_depth == 0 {
                    let mut slot = self.herdr.lock().unwrap();
                    if !slot.enabled() {
                        let generation = self
                            .herdr_generation
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                            + 1;
                        let reporter = crate::herdr::HerdrReporter::start(
                            config,
                            session_ref.clone(),
                            generation,
                            std::sync::Arc::clone(&self.herdr_generation),
                        );
                        reporter.session_started(active, session_ref);
                        *slot = reporter;
                    }
                }
            }
        }

        response_success(None, "attach", Some(result))
    }

    pub(crate) fn register_session_attach(&self, token: &str, client_id: &str) -> bool {
        let mut attachments = self.session_attachments.lock().unwrap();
        if self.released_attach_tokens.lock().unwrap().contains(token) {
            return false;
        }
        let ids = attachments.entry(token.to_string()).or_default();
        if !ids.iter().any(|id| id == client_id) {
            ids.push(client_id.to_string());
        }
        true
    }

    pub(crate) fn release_session_attachments(&self, token: &str, final_release: bool) {
        if final_release {
            let mut released = self.released_attach_tokens.lock().unwrap();
            if released.len() >= 8192 {
                released.clear();
            }
            released.insert(token.to_string());
        }
        let mut core = self.core.lock().unwrap();
        let ids = {
            let mut attachments = self.session_attachments.lock().unwrap();
            attachments.remove(token).unwrap_or_default()
        };
        if ids.is_empty() {
            return;
        }
        for id in &ids {
            let held_elsewhere = self
                .session_attachments
                .lock()
                .unwrap()
                .values()
                .any(|other| other.iter().any(|entry| entry == id));
            if !held_elsewhere {
                core.attached_client_ids.retain(|entry| entry != id);
            }
        }
        drop(core);
        self.work_notify.notify_one();
    }

    pub(crate) fn handle_detach(&self, payload: &Value) -> DaemonResponse {
        let client_id = payload
            .get("clientId")
            .and_then(Value::as_str)
            .unwrap_or("anonymous")
            .to_string();
        self.side_questions.abort_for_client(&client_id);
        self.release_input_pauses_for_detach(&client_id);
        if let Some(token) = payload.get("connectionToken").and_then(Value::as_str) {
            self.release_session_attachments(token, false);
        }
        let mut core = self.core.lock().unwrap();
        let held_elsewhere = self
            .session_attachments
            .lock()
            .unwrap()
            .values()
            .any(|other| other.iter().any(|entry| entry == &client_id));
        if !held_elsewhere {
            core.attached_client_ids.retain(|id| id != &client_id);
        }
        drop(core);
        self.work_notify.notify_one();
        response_success(None, "detach", None)
    }
}
