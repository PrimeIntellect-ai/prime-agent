use super::super::{
    anyhow, app_version, bind_transport, current_protocol_info, json, peer_command_allowed,
    response_failure, worker_peer_command_allowed, worker_server_capabilities, Arc, ConnectionRole,
    Context, DaemonOutbound, Map, Result, TransportStream, Value, Worker, WorkerRecoveryJournal,
    DAEMON_SCHEMA_ID, DAEMON_SCHEMA_REVISION, DEFAULT_PRIVATE_FRAME_LIMITS,
    PEER_COMMAND_NOT_ALLOWED,
};
use super::attach::SessionAttachGuard;
use super::auth::{AuthOutcome, SupervisorClaimRelease};
use super::frame::{self, ConnectionSink};

impl Worker {
    /// Serve worker connections until the process is asked to shut down.
    ///
    /// # Errors
    ///
    /// Returns an error when the journal cannot be opened, the socket
    /// cannot be prepared or bound, or an accept fails.
    ///
    /// # Panics
    ///
    /// Panics when the recovery mutex is poisoned.
    pub async fn serve(self: Arc<Self>) -> Result<()> {
        if let Err(error) = crate::socket::prepare_socket_path(&self.config.socket_path).await {
            // The no-listener confirmation of the close handshake: an
            // exit path already parked on the confirmation proceeds (its
            // `None` identity makes the cleanup a no-op) instead of
            // waiting on a listener that will never exist.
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
        // From the bind on, the close handshake is fully asynchronous:
        // an exit path firing anywhere in the setup below (a
        // registration refusal parked in the capture gap, the orphan
        // monitor, a routed shutdown) parks on the confirmation, which
        // only this task emits - after the accept loop has consumed the
        // stored close request and dropped the listener. The close
        // request's permit stays stored while the loop has not armed
        // yet, so the loop consumes it as its first event, and the
        // confirmation always orders an exit path's identity read
        // behind the capture below: a bound listener's own cleanup
        // never reads the gap's `None` identity.
        crate::socket::bind_capture_gap().await;
        // Capture the bound file's identity before anything can replace
        // it (TS daemon-mode.ts:718, the listen callback, between the
        // identity capture and `restrictDaemonSocketPath`): the exit
        // cleanups compare against THIS value, never a fresh read, so a
        // successor's file at the same path survives this worker's exit.
        // `bind_transport` already restricted the socket to 0600.
        *self.bound_socket_identity.lock().unwrap() =
            crate::socket::socket_identity(&self.config.socket_path);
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
        // No journal snapshot is loaded before endpoint and write ownership.
        if !self.config.supervisor_socket_path.as_os_str().is_empty() {
            crate::supervisor_lost::start(self.clone());
        }

        // This loop owns the bound listener and hands its close to the
        // exit paths (TS daemon-mode.ts:8011-8018 awaits `server.close()`
        // FIRST and cleans the socket path after): an exiting path
        // requests the close, the loop drops the listener - releasing
        // the bind while every already-accepted connection keeps its own
        // socket - confirms, and parks; the exiting path owns the
        // process from its confirmation on. The arm order is safe
        // against wake loss: a close request that fires while an accept
        // is being handed off leaves its permit stored, and the next
        // loop iteration consumes it.
        let accept_error = loop {
            let stream = tokio::select! {
                accepted = listener.accept() => match accepted {
                    Ok(accepted) => {
                        if std::env::var("PA_DAEMON_DEBUG").is_ok() {
                            eprintln!("[worker {}] accepted connection", std::process::id());
                        }
                        accepted
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                        eprintln!("pa-daemon worker rejected unauthorized peer: {error}");
                        continue;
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
        // The graceful close: drop the bound listener so the bind
        // releases, confirm to the exiting path, and park forever (the
        // parked task keeps the runtime - and so the in-flight
        // connections - alive until the exiting path's `process::exit`
        // ends them all).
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
            // The worker's hello carries no resume contract (the
            // supervisor owns the boot restore pass).
            update_resume: None,
            client_id: crate::util::new_display_id(),
            server_capabilities: factory_capabilities,
            rest: Map::default(),
        };
        let hello_bytes = serde_json::to_vec(&hello)?;
        // A supervisor liveness probe may connect and drop immediately; that
        // is not an error worth reporting (the peer simply went away first).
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

        // The connection's authenticated role, shared with the event
        // fan-out task (streaming is gated on it).
        let role = Arc::new(std::sync::Mutex::new(ConnectionRole::Unauthenticated));

        let _claim_release = SupervisorClaimRelease {
            role: Arc::clone(&role),
            claims: Arc::clone(&self.supervisor_claims),
        };

        // Connection-closed signal. The fan-out must not outlive the
        // connection: its write half keeps the fd open, and a per-connection
        // fd leak ends in EMFILE.
        let (closed_tx, closed_rx) = tokio::sync::watch::channel(false);

        frame::spawn_connection_events(&self, &sink, &role, subscription, closed_rx);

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
                // Peer closed: wake the fan-out so it drops the write half.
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
                    // The first command authenticates the connection; a
                    // failed authentication ends it.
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
                    // The connection token rides the attach/detach payloads; the registry
                    // keys this connection's retained ids by it.
                    if matches!(command_type.as_str(), "attach" | "detach") {
                        if let Some(object) = payload.as_object_mut() {
                            object.insert("connectionToken".to_string(), json!(connection_token));
                        }
                    }
                    // A direct peer may only run session-plane commands for
                    // the grant's session (TS `peerClaims` gate).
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
                    // Session-plane commands run concurrently for the same
                    // reason as the supervisor arm above.
                    let worker = Arc::clone(&self);
                    let sink = Arc::clone(&sink);
                    let request_id = request_id.clone();
                    let command_type = command_type.clone();
                    let session = Arc::clone(session);
                    tokio::spawn(async move {
                        let response = worker.dispatch(&command_type, &payload).await;
                        // The attach/detach bookkeeping reads the outcome
                        // before the write consumes the response.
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
                    // A peer worker delivers agent messages only, for the grant's session;
                    // everything else bounces with the gate string.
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
                    // Delivery runs concurrently, like the other planes.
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
}
