use super::{
    anyhow, connect_transport, fail_unsent_request, json, mpsc, write_frame, Arc, ClientRouting,
    Context, Ordering, PathBuf, PrivateFrameReader, ResidentWorker, Result, RouteAdmission,
    Supervisor, Value, WorkerRelay, WorkerReply, WorkerRequest, DEFAULT_PRIVATE_FRAME_LIMITS,
    WORKER_AUTH_FLOOR_MS, WORKER_SOCKET_CLOSED,
};

/// A failed/cancelled authentication must close both pump-owned socket halves.
struct PreAuthPumps {
    writer: tokio::task::JoinHandle<()>,
    reader: tokio::task::JoinHandle<()>,
    resident: Arc<ResidentWorker>,
    epoch: u64,
    installed: bool,
}

impl Drop for PreAuthPumps {
    fn drop(&mut self) {
        if !self.installed {
            self.writer.abort();
            self.reader.abort();
            // A cancelled auth future skips route_command_on's timed-out
            // cleanup. Its dropped oneshot receiver identifies only this
            // attempt's pending slot, without disturbing newer routes.
            let resident = Arc::clone(&self.resident);
            let epoch = self.epoch;
            tokio::spawn(async move {
                resident.note_connection_lost(epoch).await;
                resident
                    .pending
                    .lock()
                    .await
                    .retain(|_, reply| !reply.is_closed());
            });
        }
    }
}
impl Supervisor {
    /// Connect to the worker socket, authenticate, and wire the request pump.
    /// The auth handshake must complete inside the remaining connect budget.
    pub(in crate::supervisor) async fn connect_worker(
        self: &Arc<Self>,
        resident: &Arc<ResidentWorker>,
        connect_deadline: tokio::time::Instant,
    ) -> Result<()> {
        self.connect_worker_with_auth_floor(resident, connect_deadline, true)
            .await
    }

    pub(in crate::supervisor) async fn connect_worker_for_stop(
        self: &Arc<Self>,
        resident: &Arc<ResidentWorker>,
        connect_deadline: tokio::time::Instant,
    ) -> Result<()> {
        self.connect_worker_with_auth_floor(resident, connect_deadline, false)
            .await
    }

    async fn connect_worker_with_auth_floor(
        self: &Arc<Self>,
        resident: &Arc<ResidentWorker>,
        connect_deadline: tokio::time::Instant,
        auth_floor: bool,
    ) -> Result<()> {
        let (socket_path, token) = {
            let descriptor = resident.descriptor.lock().await;
            (
                PathBuf::from(&descriptor.socket_path),
                descriptor.authentication_token.clone(),
            )
        };
        let stream = if auth_floor {
            connect_transport(&socket_path).await
        } else {
            tokio::time::timeout_at(connect_deadline, connect_transport(&socket_path))
                .await
                .map_err(|_| anyhow!("Session worker timed out"))?
        }
        .with_context(|| format!("connect worker socket {}", socket_path.display()))?;
        let (reader, mut writer) = stream.split();
        // Bounded at the in-flight capacity (the admission seam in `route_command` refuses
        // or waits before enqueueing): no unbounded channel on the request path.
        let (cmd_tx, mut cmd_rx) =
            mpsc::channel::<WorkerRequest>(crate::backpressure::WORKER_INFLIGHT_CAPACITY);
        resident.pending.lock().await.clear();
        let events = self.events.clone();
        // The connection epoch ties both pumps to this connection: only they
        // may retire it, and a superseded connection ending late cannot.
        let connection_epoch = resident.begin_connection();

        // Writer pump: holds only a weak resident reference — a strong one would keep
        // `cmd_tx` alive and park this pump forever after the resident is dropped.
        let writer_resident = Arc::downgrade(resident);
        let writer_pump = tokio::spawn(async move {
            while let Some(request) = cmd_rx.recv().await {
                let header = json!({
                    "kind": "command",
                    "requestId": request.request_id,
                    "commandType": request.command_type,
                });
                let written = write_frame(
                    &mut writer,
                    &header,
                    &serde_json::to_vec(&request.payload).unwrap_or_default(),
                    DEFAULT_PRIVATE_FRAME_LIMITS,
                )
                .await;
                if std::env::var("PA_DAEMON_DEBUG").is_ok() {
                    eprintln!(
                        "[supervisor] wrote worker frame {}: {:?}",
                        request.command_type,
                        written
                            .as_ref()
                            .map(|()| "ok")
                            .map_err(std::string::ToString::to_string)
                    );
                }
                if written.is_err() {
                    // The frame never fully reached the worker (a dead or mid-replacement
                    // socket): resolve it with the not-connected failure so a route may
                    // safely retry it.
                    if let Some(resident) = writer_resident.upgrade() {
                        fail_unsent_request(&resident, &request.request_id).await;
                    }
                    break;
                }
                if let Some(committed) = request.committed {
                    let _ = committed.send(());
                }
            }
            // Requests still queued when the pump ends were never written:
            // provably unsent, so they carry the same retryable failure.
            cmd_rx.close();
            if let Some(resident) = writer_resident.upgrade() {
                while let Ok(request) = cmd_rx.try_recv() {
                    fail_unsent_request(&resident, &request.request_id).await;
                }
                resident.note_connection_lost(connection_epoch).await;
            }
        });
        // Reader: route responses to pending requests, forward session events.
        let reader_pump = {
            let reader_resident = Arc::clone(resident);
            let reader_supervisor = Arc::clone(self);
            tokio::spawn(async move {
                let mut reader = PrivateFrameReader::new(reader, DEFAULT_PRIVATE_FRAME_LIMITS);
                while let Ok(Some(frame)) = reader.read_frame().await {
                    if std::env::var("PA_DAEMON_DEBUG").is_ok() {
                        eprintln!(
                            "[supervisor] worker frame: {:?}",
                            frame.header.get("outboundType")
                        );
                    }
                    let outbound_type = frame
                        .header
                        .get("outboundType")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let request_id = frame
                        .header
                        .get("requestId")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    if outbound_type == "response" {
                        // The response rides as bytes: the route splices the client's command
                        // id in front of the worker's own line; the bookkeeping scalars travel
                        // in the frame's routing header.
                        if let Some(reply) =
                            reader_resident.pending.lock().await.remove(&request_id)
                        {
                            let relay = WorkerRelay {
                                success: frame.header.get("ok").and_then(Value::as_bool),
                                active_session_id: frame
                                    .header
                                    .get("activeSessionId")
                                    .and_then(Value::as_str)
                                    .map(str::to_string),
                                payload: frame.payload,
                            };
                            let _ = reply.send(WorkerReply::Relayed(relay));
                        }
                        continue;
                    }
                    let Ok(payload) = serde_json::from_slice::<Value>(&frame.payload) else {
                        continue;
                    };
                    if outbound_type == "session_event" {
                        let active_session_id = payload
                            .get("activeSessionId")
                            .and_then(Value::as_str)
                            .map(str::to_string);
                        // The abort supervision rides the forwarded events: `compaction_start`
                        // arms the token, a settled `compaction_end` clears it; only live
                        // frames drive it.
                        if let Some(event) = payload
                            .get("event")
                            .filter(|_| reader_resident.connection_is_current(connection_epoch))
                        {
                            match event.get("type").and_then(Value::as_str) {
                                Some("compaction_start") => {
                                    let carried_abort = reader_resident.compaction.arm(
                                        active_session_id.as_deref().unwrap_or_default(),
                                        event
                                            .get("reason")
                                            .and_then(Value::as_str)
                                            .unwrap_or_default(),
                                    );
                                    // A pending fallback abort rode this start frame
                                    // onto the run it reveals: the carried epoch needs
                                    // its own watcher (the old epoch never matches again).
                                    if let Some(epoch) = carried_abort {
                                        let supervisor = Arc::clone(&reader_supervisor);
                                        let resident = Arc::clone(&reader_resident);
                                        tokio::spawn(async move {
                                            supervisor
                                                .watch_unresolved_compaction_abort(resident, epoch)
                                                .await;
                                        });
                                    }
                                }
                                Some("compaction_end") => {
                                    let clear_error = reader_supervisor
                                        .with_compaction_journal(|journal| {
                                            reader_resident.compaction.observe_end();
                                            if let Some(active_session_id) =
                                                active_session_id.as_deref()
                                            {
                                                journal.clear(active_session_id)?;
                                            }
                                            Ok(())
                                        })
                                        .err();
                                    if let Some(error) = clear_error {
                                        reader_supervisor.log_line(&format!(
                                            "terminal compaction journal clear failed for {active_session_id:?}: {error:#}"
                                        ));
                                    }
                                }
                                _ => {}
                            }
                        }
                        // The send-time delivery pass (TS `handleWorkerFrame` parity):
                        // attached connections get the frame; an event without an active
                        // session id is dropped, not broadcast.
                        if let Some(active_session_id) = active_session_id {
                            reader_supervisor.publish_session_event(
                                &active_session_id,
                                &std::sync::Arc::new(payload),
                            );
                        }
                    } else if outbound_type == "side_question_event" {
                        let active_session_id = payload
                            .get("activeSessionId")
                            .and_then(Value::as_str)
                            .map(str::to_string);
                        if let Some(active_session_id) = active_session_id {
                            reader_supervisor.publish_session_event(
                                &active_session_id,
                                &std::sync::Arc::new(payload),
                            );
                        }
                    } else if outbound_type == "heartbeats_changed" {
                        // The worker's own catalog changed: its last-good snapshot can no longer be
                        // trusted as fresh (Rust bumps the generation, so an in-flight read can
                        // never publish over this invalidation), and every client re-reads.
                        reader_resident
                            .heartbeat_snapshot_generation
                            .fetch_add(1, Ordering::SeqCst);
                        reader_resident.invalidate_cron_snapshot();
                        let _ =
                            events.send((ClientRouting::Broadcast, std::sync::Arc::new(payload)));
                    } else if outbound_type == "cron_jobs_changed" {
                        reader_resident.invalidate_cron_snapshot();
                    } else if outbound_type == "model_catalog_changed" {
                        // A worker's background catalog refresh changed the served snapshot:
                        // every client re-fetches (the pickers fold the fresh catalog
                        // without flicker).
                        let _ =
                            events.send((ClientRouting::Broadcast, std::sync::Arc::new(payload)));
                    }
                }
                // The connection is gone: no reply can arrive on it any
                // more (TS `notifyClosed` -> `rejectAll`); each waiting
                // route fails with the dropped-request error. A stale
                // reader drops nothing - the newer connection's handshake
                // inserts only after its epoch bump.
                {
                    let mut pending = reader_resident.pending.lock().await;
                    if reader_resident.connection_is_current(connection_epoch) {
                        pending.clear();
                    }
                }
                reader_resident.note_connection_lost(connection_epoch).await;
                // The connection ended (EOF or frame error): a run without an abort request
                // dies with the worker; an abort-requested run is declared terminal
                // immediately — the record must be durable before the relaunch replays.
                if reader_resident.connection_is_current(connection_epoch) {
                    reader_supervisor
                        .declare_compaction_terminal(&reader_resident, || {
                            reader_resident.compaction.observe_worker_gone()
                        })
                        .await;
                }
            })
        };
        let mut pumps = PreAuthPumps {
            writer: writer_pump,
            reader: reader_pump,
            resident: Arc::clone(resident),
            epoch: connection_epoch,
            installed: false,
        };
        // The handshake owns the channel privately (TS `pendingClient`): any non-`worker_auth`
        // route winning the enqueue race would strand the handshake for the whole connect
        // budget. A pre-auth route finds no installed channel; the install is epoch-guarded.
        let auth_tx = cmd_tx.clone();

        // Authenticate within the remaining connect budget (TS `handshakeBudgetMs`: probes,
        // connect, and auth share one deadline). A worker whose probes ate the whole budget
        // still proved it is alive, so the handshake always gets at least the auth floor.
        let remaining_ms = connect_deadline
            .saturating_duration_since(tokio::time::Instant::now())
            .as_millis() as u64;
        let auth_budget_ms = if auth_floor {
            remaining_ms.max(WORKER_AUTH_FLOOR_MS)
        } else {
            if remaining_ms == 0 {
                return Err(anyhow!("Session worker timed out"));
            }
            remaining_ms
        };
        let response = self
            .route_command_on_typed(
                resident,
                auth_tx,
                "worker_auth",
                json!({
                    "token": token,
                    "supervisorGeneration": format!("sup:{}", std::process::id()),
                    "supervisorPid": std::process::id(),
                    "supervisorProcessStartId": crate::protocol::process_start_id(std::process::id()),
                    "supervisorSocketPath": self.options.socket_path.to_string_lossy(),
                    "workerInstanceId": None::<String>,
                }),
                auth_budget_ms,
                RouteAdmission::SupervisorInternal,
            )
            .await
            .map_err(|error| {
                // A handshake that never finishes is a launch failure, not a
                // route timeout: report it with the worker's stderr tail.
                let message = match error.to_string().as_str() {
                    "Session worker timed out" => {
                        format!("session worker {} did not come up in time", resident.worker_id)
                    }
                    WORKER_SOCKET_CLOSED => format!(
                        "session worker {} exited before its handshake finished",
                        resident.worker_id
                    ),
                    _ => return error,
                };
                crate::worker_stderr::not_ready_with_tail(
                    anyhow!(message),
                    &crate::worker_stderr::log_path(&self.options.agent_dir, &resident.worker_id),
                )
            })?;
        if !response.success {
            return Err(anyhow!(
                "worker authentication failed: {}",
                response.error.unwrap_or_default()
            ));
        }
        // The handshake answered: install the channel for routing (TS
        // `worker.client = client`). A superseded connect never installs over it.
        resident
            .install_command_channel(connection_epoch, cmd_tx)
            .await;
        // Peer-transport capability rides on the worker instance id (the TS
        // worker only advertises `direct_peer_transport` with one).
        let peer_transport_capable = response
            .data
            .as_ref()
            .and_then(|data| data.get("capabilities"))
            .and_then(Value::as_array)
            .is_some_and(|capabilities| {
                capabilities
                    .iter()
                    .any(|capability| capability == "direct_peer_transport")
            });
        resident
            .peer_transport_capable
            .store(peer_transport_capable, Ordering::SeqCst);
        // The scoped-abort gate rides the same advertisement: the worker
        // reads `abort` with a `background_cell` scope, so a
        // mixed-version daemon never routes the scoped request to a
        // worker that would treat it as the full abort.
        let background_cell_abort_capable = response
            .data
            .as_ref()
            .and_then(|data| data.get("capabilities"))
            .and_then(Value::as_array)
            .is_some_and(|capabilities| {
                capabilities
                    .iter()
                    .any(|capability| capability == "background_cell_abort")
            });
        resident
            .background_cell_abort_capable
            .store(background_cell_abort_capable, Ordering::SeqCst);
        pumps.installed = true;
        Ok(())
    }
}
