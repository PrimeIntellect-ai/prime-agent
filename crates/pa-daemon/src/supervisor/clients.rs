//! Client connections: the per-connection task - read loop, dispatch,
//! and the parsed-command execution surface.
use super::{
    app_version, broadcast, command_type_name, current_protocol_info,
    daemon_closing_shutdown_event, input_admission_id, json, parse_supervisor_command_line,
    response_failure, response_line, response_success, salvage_command_type, salvage_id,
    subscribers, update_gate_refuses, util, Arc, AsyncBufReadExt, AsyncWriteExt, BufReader,
    ClientRouting, DaemonCommand, DaemonOutbound, DaemonRuntimeIdentity, Duration,
    EnvelopeParseError, Map, Ordering, Outbound, ResidentWorker, Result, RouteAdmission,
    Supervisor, TransportStream, TypedCreateRejection, Value, DAEMON_SCHEMA_ID,
    DAEMON_SCHEMA_REVISION, ROUTE_TIMEOUT_MS, UPDATE_PREPARING_MESSAGE,
};

use tokio::io::AsyncBufRead;

/// TS `OWNED_WORKER_DISCONNECT_GRACE_MS`: how long a client-owned worker
/// keeps running after its owner's last connection closes.
const OWNED_WORKER_DISCONNECT_GRACE: Duration = Duration::from_secs(30);

/// The most bytes one client command line may hold, newline included,
/// aligned with the kernel plane's protocol line cap
/// (`MAX_PROTOCOL_LINE_BYTES`): the largest legitimate single line is a
/// `prompt_and_wait` carrying base64 images (the CLI's file processor
/// allows 4.5 MB of base64 per image, several per prompt) or an ACP
/// prompt with image blocks, all serialized onto one JSONL line. A
/// client that streams bytes without a newline (or one oversized line)
/// is dropped at this bound instead of growing the connection's memory
/// without limit.
const MAX_CLIENT_LINE_BYTES: usize = 32 * 1024 * 1024;

/// How long an over-limit connection keeps draining the rejected line's
/// tail after answering: a well-behaved client finishes its write and
/// reads the failure; a stream that never ends cannot hold the
/// connection open past this bound.
const OVERSIZED_LINE_DRAIN: Duration = Duration::from_secs(5);

/// Read one newline-terminated command line into `line`, bounded: the
/// buffer stops at `MAX_CLIENT_LINE_BYTES + 1` bytes, so a newline-free
/// stream cannot grow memory without limit. The caller treats a line
/// longer than `MAX_CLIENT_LINE_BYTES` as a protocol violation, answers
/// with a `command too large` failure, and resumes serving once the
/// rejected line's tail is drained (closing when the tail never ends).
async fn read_client_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    line: &mut Vec<u8>,
) -> std::io::Result<usize> {
    loop {
        let available = match reader.fill_buf().await {
            Ok(available) => available,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        let eof = available.is_empty();
        let (newline, used) = match available.iter().position(|&byte| byte == b'\n') {
            Some(index) => (true, index + 1),
            None => (false, available.len()),
        };
        let remaining = MAX_CLIENT_LINE_BYTES
            .saturating_add(1)
            .saturating_sub(line.len());
        let used = used.min(remaining);
        line.extend_from_slice(&available[..used]);
        reader.consume(used);
        if newline || eof || line.len() > MAX_CLIENT_LINE_BYTES {
            return Ok(line.len());
        }
    }
}

/// Best-effort request id for an over-limit line: the read stopped at
/// `MAX_CLIENT_LINE_BYTES + 1` bytes, so the document is truncated and a
/// full parse fails — but every client envelope carries its `id` near the
/// line's start, so a bounded prefix scan recovers it without parsing (or
/// buffering) the whole oversized document.
fn salvage_oversized_id(line: &[u8]) -> Option<String> {
    let prefix = &line[..line.len().min(64 * 1024)];
    let key = b"\"id\"";
    let at = prefix.windows(key.len()).position(|window| window == key)?;
    let mut rest = &prefix[(at + key.len()).min(prefix.len())..];
    rest = strip_leading_ascii_whitespace(rest);
    if rest.first() != Some(&b':') {
        return None;
    }
    rest = strip_leading_ascii_whitespace(&rest[1..]);
    if rest.first() != Some(&b'"') {
        return None;
    }
    // The complete raw string token, opening quote through the closing
    // quote no backslash escapes; serde then decodes the escapes
    // (`\\u0062`, `\\\\`, `\\"`) — a hand scan would drop or mangle them.
    let mut end = None;
    let mut escaped = false;
    for (index, &byte) in rest.iter().enumerate().skip(1) {
        match (escaped, byte) {
            (true, _) => escaped = false,
            (false, b'\\') => escaped = true,
            (false, b'"') => {
                end = Some(index);
                break;
            }
            (false, _) => {}
        }
    }
    let end = end?;
    let token = std::str::from_utf8(&rest[..=end]).ok()?;
    serde_json::from_str(token).ok()
}

fn strip_leading_ascii_whitespace(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .iter()
        .position(|byte| !byte.is_ascii_whitespace())
        .unwrap_or(bytes.len());
    &bytes[start..]
}

struct DispatchSlotGuard {
    permit: Option<tokio::sync::OwnedSemaphorePermit>,
    wake: Arc<tokio::sync::Notify>,
}

impl DispatchSlotGuard {
    fn new(permit: tokio::sync::OwnedSemaphorePermit, wake: Arc<tokio::sync::Notify>) -> Self {
        Self {
            permit: Some(permit),
            wake,
        }
    }
}

impl Drop for DispatchSlotGuard {
    fn drop(&mut self) {
        drop(self.permit.take());
        self.wake.notify_one();
    }
}

struct WatchBarrierRelease(tokio::sync::watch::Sender<bool>);

impl Drop for WatchBarrierRelease {
    fn drop(&mut self) {
        let _ = self.0.send(true);
    }
}

/// Commands whose `active_session_id` targets a worker-routed session operation
/// and therefore participate in per-client same-session wire ordering.
/// Supervisor-only catalog/lookup/lifecycle commands and `cancel_prompt_admission`
/// bypass the chain so a slow scan or lookup never delays a same-session `abort`.
fn participates_in_session_order(command: &DaemonCommand) -> bool {
    !matches!(
        command,
        DaemonCommand::CancelPromptAdmission { .. }
            | DaemonCommand::ListSavedSessions { .. }
            | DaemonCommand::GetDirectWorkerTransport { .. }
            | DaemonCommand::CompleteOwnedSession { .. }
            | DaemonCommand::PromoteOwnedSession { .. }
            | DaemonCommand::RetryWorker { .. }
            | DaemonCommand::WorkerRegister { .. }
    ) && !matches!(
        command,
        DaemonCommand::FactoryActivity { action, .. } if action == "overview"
    )
}

fn prune_completed_session_orders(
    session_order: &mut std::collections::HashMap<String, tokio::sync::oneshot::Receiver<()>>,
) {
    session_order.retain(|_, rx| {
        matches!(
            rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        )
    });
}

fn parse_error_outbound(line: &str, error: &EnvelopeParseError) -> Outbound {
    let id = salvage_id(line);
    let salvaged_type = salvage_command_type(line);
    let type_name = if matches!(
        error,
        EnvelopeParseError::UnknownCommand(_) | EnvelopeParseError::Invalid(_)
    ) {
        salvaged_type.as_deref().unwrap_or("parse")
    } else {
        "parse"
    };
    Outbound::Line(response_line(&response_failure(
        id.as_deref(),
        type_name,
        &error.to_string(),
        None,
    )))
}

async fn write_line<W: AsyncWriteExt + Unpin>(writer: &mut W, value: &Value) -> Result<usize> {
    let mut line = serde_json::to_string(value)?;
    line.push('\n');
    let bytes = line.len();
    writer.write_all(line.as_bytes()).await?;
    writer.flush().await?;
    Ok(bytes)
}

/// Write one pre-serialized client line (the byte relay's raw form
/// already carries its trailing newline).
async fn write_raw_line<W: AsyncWriteExt + Unpin>(writer: &mut W, line: &[u8]) -> Result<usize> {
    let bytes = line.len();
    writer.write_all(line).await?;
    writer.flush().await?;
    Ok(bytes)
}

pub(crate) fn client_command_payload(
    command: &DaemonCommand,
    client_id: &str,
) -> Result<(&'static str, Value)> {
    let type_name = command_type_name(command);
    let mut payload = serde_json::to_value(command)?;
    if let Some(object) = payload.as_object_mut() {
        object.insert("clientId".to_string(), json!(client_id));
        // The supervisor always attaches slim; the client's OWN capability set rides
        // alongside as `clientCapabilities`, which the worker echoes into the attach result.
        if let DaemonCommand::Attach { capabilities, .. }
        | DaemonCommand::Reattach { capabilities, .. } = command
        {
            object.insert(
                "capabilities".to_string(),
                json!(["attach_snapshot", "event_sequence", "slim_attach"]),
            );
            object.insert(
                "clientCapabilities".to_string(),
                json!(crate::snapshot_stream::attach_client_capabilities(
                    capabilities.as_deref()
                )),
            );
        }
        // Create carries its fields under `config`; the worker reads them flat.
        if let Some(config) = object.remove("config") {
            if let Some(config) = config.as_object() {
                for (key, value) in config {
                    object.insert(key.clone(), value.clone());
                }
            }
        }
    }
    Ok((type_name, payload))
}

impl Supervisor {
    /// Register the connection, serve it, then deregister and arm the
    /// owner-disconnect cleanup (TS socket `cleanup`) on every exit path.
    pub(super) async fn handle_client(
        self: Arc<Self>,
        stream: Box<dyn TransportStream>,
    ) -> Result<()> {
        let connection_id = util::new_display_id();
        let effective_client_id = Arc::new(std::sync::Mutex::new(connection_id.clone()));
        self.client_connections
            .lock()
            .unwrap()
            .insert(connection_id.clone(), Arc::clone(&effective_client_id));
        let served = Arc::clone(&self)
            .serve_client(
                stream,
                connection_id.clone(),
                Arc::clone(&effective_client_id),
            )
            .await;
        self.client_connections
            .lock()
            .unwrap()
            .remove(&connection_id);
        let owner = effective_client_id.lock().unwrap().clone();
        self.schedule_owned_worker_cleanup_for_client(&owner).await;
        served
    }

    async fn serve_client(
        self: Arc<Self>,
        stream: Box<dyn TransportStream>,
        connection_id: String,
        effective_client_id: Arc<std::sync::Mutex<String>>,
    ) -> Result<()> {
        self.serve_client_with_slots(
            stream,
            connection_id,
            effective_client_id,
            Arc::new(tokio::sync::Semaphore::new(
                crate::backpressure::CLIENT_DISPATCH_CONCURRENCY,
            )),
            Arc::new(tokio::sync::Notify::new()),
        )
        .await
    }

    async fn serve_client_with_slots(
        self: Arc<Self>,
        stream: Box<dyn TransportStream>,
        connection_id: String,
        effective_client_id: Arc<std::sync::Mutex<String>>,
        dispatch_slots: Arc<tokio::sync::Semaphore>,
        slot_freed: Arc<tokio::sync::Notify>,
    ) -> Result<()> {
        let (reader, mut writer) = stream.split();
        // The factory lane's advertisement gate reads the settings file
        // (metadata plus a locked read on a cache miss) — off the
        // executor thread, the same spawn_blocking posture as the daemon's
        // other settings reads. The read stays fresh per connection, so a
        // `/factory on` toggle surfaces on the next client start.
        let agent_dir = self.options.agent_dir.clone();
        let factory_capabilities = tokio::task::spawn_blocking(move || {
            crate::factory_activity::advertised_server_capabilities(&agent_dir)
        })
        .await
        .map_err(|error| anyhow::anyhow!("the factory settings read failed: {error:#}"))?;
        let hello = DaemonOutbound::DaemonHello {
            socket_path: self.options.socket_path.to_string_lossy().to_string(),
            protocol: current_protocol_info(),
            schema_id: Some(DAEMON_SCHEMA_ID.to_string()),
            schema_revision: Some(DAEMON_SCHEMA_REVISION),
            app_version: Some(app_version().to_string()),
            runtime: Some(DaemonRuntimeIdentity {
                build_id: concat!("pa-daemon-rs-", env!("CARGO_PKG_VERSION")).to_string(),
                executable_path: std::env::current_exe()
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_default(),
                entrypoint_path: None,
                launcher_path: None,
            }),
            supervisor_generation: Some(format!("sup:{}", std::process::id())),
            supervisor_pid: Some(u64::from(std::process::id())),
            supervisor_owner_token: Some(uuid::Uuid::new_v4().to_string()),
            supervisor_process_start_id: crate::protocol::process_start_id(std::process::id()),
            supervisor_socket_path: Some(self.options.socket_path.to_string_lossy().to_string()),
            update_resume: Some(self.restore.hello_resume()),
            client_id: connection_id.clone(),
            server_capabilities: factory_capabilities,
            rest: Map::default(),
        };
        write_line(&mut writer, &serde_json::to_value(&hello)?).await?;

        let mut reader = BufReader::new(reader);
        // The partial line survives a cancelled read: another arm can win the
        // select while a command is half-received, and `read_until` keeps the
        // bytes it already took (`read_line` drops them).
        let mut line = Vec::new();
        let mut events = self.events.subscribe();
        // Session events ride this per-connection queue (the subscriber
        // registry resolves delivery at publish time, TS `handleWorkerFrame`
        // parity); broadcast-class events keep the ring above.
        let (targeted_tx, mut targeted_rx) = tokio::sync::mpsc::channel::<Arc<Value>>(
            crate::backpressure::TARGETED_EVENT_QUEUE_CAPACITY,
        );
        // Connection state shared with the per-command dispatch tasks (the registry
        // insertion is the delivery boundary).
        let attached = subscribers::ClientSubscriptions::new(connection_id.clone(), targeted_tx);
        // Roster subscription flag shared with the per-command dispatch
        // tasks (`roster_subscribe` flips it; the event arm filters pushes).
        let roster_subscribed: Arc<std::sync::atomic::AtomicBool> =
            Arc::new(std::sync::atomic::AtomicBool::new(false));
        let connection = Arc::new(crate::input_pause_lease::ClientConnectionState::new());
        // Completed dispatches flow back through this channel so the loop keeps
        // writing: a long command must not block this client's events or its other
        // commands. Bounded so a slow client stalls only its own dispatch tasks.
        let (dispatch_tx, mut dispatch_rx) = tokio::sync::mpsc::channel::<(Vec<Outbound>, bool)>(
            crate::backpressure::CLIENT_OUTBOUND_CAPACITY,
        );
        // One dispatch slot per concurrent command. The read arm is armed only while a
        // slot is free — at the bound the loop stops reading the client's socket
        // (transport-level flow control, not unbounded task spawn).
        let mut session_order: std::collections::HashMap<
            String,
            tokio::sync::oneshot::Receiver<()>,
        > = std::collections::HashMap::new();
        let mut global_barrier: Option<tokio::sync::watch::Receiver<bool>> = None;
        let served: Result<()> = 'serve: loop {
            let slot_wake = slot_freed.notified();
            tokio::pin!(slot_wake);
            slot_wake.as_mut().enable();
            let can_read = dispatch_slots.available_permits() > 0;
            tokio::select! {
                biased;
                read = read_client_line(&mut reader, &mut line), if can_read => {
                    let Ok(read) = read else { break 'serve Ok(()) };
                    // At end of stream, bytes a cancelled read took are still
                    // buffered: they are the client's last command, even
                    // without its newline. The next read finds `line` empty.
                    // An over-limit line is a protocol violation: answer with
                    // an actionable failure, then drain the line's tail.
                    if line.len() > MAX_CLIENT_LINE_BYTES {
                        // The salvaged id keeps the failure matchable: the
                        // clients pair responses by request id, and an idless
                        // failure would be ignored until the close.
                        let id = salvage_oversized_id(&line);
                        let _ = write_line(
                            &mut writer,
                            &response_line(&response_failure(
                                id.as_deref(),
                                "parse",
                                &format!(
                                    "command too large: the line exceeds {MAX_CLIENT_LINE_BYTES} bytes"
                                ),
                                None,
                            )),
                        )
                        .await;
                        // The delimiter may have ridden in with the capped
                        // read itself (a line of exactly the cap plus one
                        // bytes): nothing to drain, and the next command
                        // is already next in the buffer.
                        if line.last() == Some(&b'\n') {
                            line.clear();
                            continue 'serve;
                        }
                        // DRAIN the rejected line's tail: the writer is
                        // still sending it, and a close with unread bytes
                        // resets the connection — discarding the failure
                        // the client has not read yet. The drain stops at
                        // the line's newline, so a persistent client's next
                        // command (a retry of the oversized one) is served,
                        // not discarded; the bounded deadline keeps a
                        // never-ending flood from holding the connection.
                        let drained_to_newline = tokio::time::timeout(
                            OVERSIZED_LINE_DRAIN,
                            async {
                                loop {
                                    let Ok(available) = reader.fill_buf().await else {
                                        return false;
                                    };
                                    if available.is_empty() {
                                        return false;
                                    }
                                    // Consume exactly through the newline:
                                    // anything after it is the client's
                                    // NEXT command, still served.
                                    if let Some(index) =
                                        available.iter().position(|&byte| byte == b'\n')
                                    {
                                        reader.consume(index + 1);
                                        return true;
                                    }
                                    let len = available.len();
                                    reader.consume(len);
                                }
                            },
                        )
                        .await
                        .unwrap_or(false);
                        if drained_to_newline {
                            // The rejected line is fully consumed: keep
                            // serving the connection.
                            line.clear();
                            continue 'serve;
                        }
                        break 'serve Ok(());
                    }
                    if read == 0 {
                        break 'serve Ok(());
                    }
                    let Ok(line) = String::from_utf8(std::mem::take(&mut line)) else {
                        break 'serve Ok(());
                    };
                    let trimmed = line.trim().to_string();
                    if trimmed.is_empty() {
                        continue;
                    }
                    prune_completed_session_orders(&mut session_order);
                    if global_barrier.as_ref().is_some_and(|rx| *rx.borrow()) {
                        global_barrier = None;
                    }
                    // Any inbound line is client activity: a bot guest's
                    // idle self-pause re-arms on it (a no-op elsewhere).
                    crate::bots::self_pause::note_client_activity();
                    let dispatch_slot = DispatchSlotGuard::new(
                        Arc::clone(&dispatch_slots)
                            .try_acquire_owned()
                            .expect("the read arm's guard held a dispatch slot"),
                        Arc::clone(&slot_freed),
                    );
                    let parsed = match parse_supervisor_command_line(&trimmed) {
                        Ok(envelope) => envelope,
                        Err(error) => {
                            let failure = parse_error_outbound(&trimmed, &error);
                            let dispatch_tx = dispatch_tx.clone();
                            tokio::spawn(async move {
                                let _ = dispatch_tx.send((vec![failure], false)).await;
                                drop(dispatch_slot);
                            });
                            continue;
                        }
                    };
                    let request_client_id = parsed
                        .client_id
                        .clone()
                        .unwrap_or_else(|| effective_client_id.lock().unwrap().clone());
                    if let Some(client_id) = parsed.client_id.clone() {
                        *effective_client_id.lock().unwrap() = client_id;
                    }
                    if let Some(admission_id) =
                        crate::prompt_admission::input_admission_id(&parsed.command)
                    {
                        let active_session_id =
                            crate::protocol::command_active_session_id(&parsed.command)
                                .unwrap_or_default()
                                .to_string();
                        if let Err(error) = connection
                            .prompt_admissions
                            .register(&active_session_id, admission_id)
                        {
                            let failure = Outbound::Line(response_line(&response_failure(
                                Some(&parsed.id),
                                "parse",
                                &error,
                                None,
                            )));
                            let dispatch_tx = dispatch_tx.clone();
                            tokio::spawn(async move {
                                let _ = dispatch_tx.send((vec![failure], false)).await;
                                drop(dispatch_slot);
                            });
                            continue;
                        }
                    }
                    let mut wait_for: Vec<tokio::sync::oneshot::Receiver<()>> = Vec::new();
                    let mut wait_global = global_barrier.clone();
                    let mut enqueue_done: Option<tokio::sync::oneshot::Sender<()>> = None;
                    let mut global_release: Option<WatchBarrierRelease> = None;
                    if let Some(selector) =
                        crate::protocol::command_active_session_id(&parsed.command)
                            .filter(|_| participates_in_session_order(&parsed.command))
                    {
                        let (tx, rx) = tokio::sync::oneshot::channel();
                        if let Some(prev) = session_order.insert(selector.to_string(), rx) {
                            wait_for.push(prev);
                        }
                        enqueue_done = Some(tx);
                    } else if matches!(parsed.command, DaemonCommand::Detach { .. }) {
                        wait_for.extend(session_order.drain().map(|(_, rx)| rx));
                        let (tx, rx) = tokio::sync::watch::channel(false);
                        global_barrier = Some(rx);
                        global_release = Some(WatchBarrierRelease(tx));
                    } else if matches!(
                        &parsed.command,
                        DaemonCommand::CancelPromptAdmission { .. }
                    ) {
                        wait_global = None;
                    }
                    let supervisor = Arc::clone(&self);
                    let attached = Arc::clone(&attached);
                    let roster_subscribed = Arc::clone(&roster_subscribed);
                    let connection = Arc::clone(&connection);
                    let dispatch_tx = dispatch_tx.clone();
                    let stream_tx = dispatch_tx.clone();
                    let connection_id = connection_id.clone();
                    tokio::spawn(async move {
                        let _global_release = global_release;
                        if let Some(mut barrier) = wait_global {
                            let _ = barrier.wait_for(|done| *done).await;
                        }
                        for prev in wait_for {
                            let _ = prev.await;
                        }
                        let (lines, stop) = supervisor
                            .dispatch_parsed_client(
                                parsed,
                                request_client_id,
                                &attached,
                                &roster_subscribed,
                                &connection,
                                &connection_id,
                                &stream_tx,
                                enqueue_done,
                            )
                            .await;
                        if dispatch_tx.send((lines, stop)).await.is_err() && stop {
                            supervisor
                                .start_shutdown_if_owner(&connection_id)
                                .await;
                        }
                        drop(dispatch_slot);
                    });
                }
                () = &mut slot_wake, if !can_read => {}
                targeted = targeted_rx.recv() => {
                    // A session event routed by the subscriber registry at
                    // publish time: the delivery decision already ran, the
                    // frame only writes (the queue preserves per-session
                    // publish order). The arm polls ahead of the response
                    // arm, so an event published before a response bundle
                    // is queued is written first - the worker's own
                    // event-before-response socket order survives the hop.
                    if let Some(payload) = targeted {
                        if let Err(error) = write_line(&mut writer, &payload).await {
                            // An event-write failure exits through the shared cleanup below.
                            break 'serve Err(error);
                        }
                    } else {
                        break 'serve Ok(());
                    }
                }
                dispatched = dispatch_rx.recv() => {
                    let Some((lines, stop)) = dispatched else { break 'serve Ok(()) };
                    for outbound in lines {
                        let written = match &outbound {
                            Outbound::Line(value) => write_line(&mut writer, value).await,
                            Outbound::Raw(line) => write_raw_line(&mut writer, line).await,
                        };
                        let bytes = match written {
                            Ok(bytes) => bytes,
                            Err(error) => {
                                // A failed response write must not strand the
                                // shutdown: the stop pass still has to run.
                                if stop {
                                    self.ensure_shutdown_started().await;
                                }
                                break 'serve Err(error);
                            }
                        };
                        // A large outbound response freed big transients: return the heap to
                        // the OS instead of letting the arenas hold the phase's peak.
                        drop(outbound);
                        pa_types::memory_release::trim_freed_heap_if_large(bytes);
                    }
                    if stop {
                        // The initiating client's response and daemon_closing lines are flushed
                        // above; only now may the stop pass end the runtime (the accept loop
                        // stays up until begin_shutdown sets accept_exit).
                        self.ensure_shutdown_started().await;
                        break 'serve Ok(());
                    }
                }
                event = events.recv() => {
                    match event {
                        Ok((routing, payload)) => {
                            let deliver = match &routing {
                                ClientRouting::Broadcast => true,
                                ClientRouting::BroadcastExcept {
                                    connection_id: excluded,
                                } => excluded.as_str() != connection_id.as_str(),
                                ClientRouting::RosterSubscribers => {
                                    roster_subscribed.load(std::sync::atomic::Ordering::SeqCst)
                                }
                            };
                            if deliver {
                                if let Err(error) = write_line(&mut writer, &payload).await {
                                    // An event-write failure exits through the shared cleanup below.
                                    break 'serve Err(error);
                                }
                            }
                        }
                        // A lagged receiver means the ring dropped this many events for THIS
                        // connection: the loss is the defined backpressure, but never invisible —
                        Err(broadcast::error::RecvError::Lagged(skipped)) => {
                            self.log_line(&format!(
                                "client {connection_id} lagged on the event ring: {skipped} events dropped"
                            ));
                        }
                        Err(broadcast::error::RecvError::Closed) => break 'serve Ok(()),
                    }
                }
            }
        };
        // Only the connection that accepted the shutdown may run the stop pass from this
        // fallback: another client disconnecting in the response window must not preempt the
        // acknowledgement. Every exit path lands here, including the write failures.
        self.retire_client_dispatches(&mut dispatch_rx, &connection_id)
            .await;
        // Detach from every attached session on disconnect (a TUI exit does not
        // stop the session). The registry entries go first — no session event may
        // be enqueued for a connection whose loop has exited.
        attached.detach_all(&self.session_subscribers);
        let attached_sessions = attached.session_ids();
        for active_session_id in &attached_sessions {
            if let Ok(resident) = self.registry.resolve(active_session_id).await {
                let payload = json!({ "type": "detach", "clientId": effective_client_id.lock().unwrap().clone() });
                let _ = self
                    .route_command_typed(
                        &resident,
                        "detach",
                        payload,
                        ROUTE_TIMEOUT_MS,
                        RouteAdmission::SupervisorInternal,
                    )
                    .await;
            }
        }
        // The disconnect's pause-lease cleanup: in-flight acquisitions invalidate, every held
        // lease releases, and waiting prompt admissions cancel with the TS cancellation error.
        self.release_all_client_pauses(&connection).await;
        connection.prompt_admissions.cancel_all_waiting();
        served
    }

    /// Retire a connection's response path before its asynchronous cleanup.
    async fn retire_client_dispatches(
        self: &Arc<Self>,
        dispatch_rx: &mut tokio::sync::mpsc::Receiver<(Vec<Outbound>, bool)>,
        connection_id: &str,
    ) {
        // Cleanup below awaits worker replies. A shutdown that claims this
        // connection later must fail its send and run the owner fallback,
        // rather than successfully enqueueing into a loop that has exited.
        dispatch_rx.close();
        self.start_shutdown_if_owner(connection_id).await;
    }

    /// The accepted-shutdown fallback on a connection's exit: only the
    /// connection that accepted the shutdown may start the stop pass, so
    /// another client disconnecting in the response window cannot preempt
    /// the acknowledgement.
    async fn start_shutdown_if_owner(self: &Arc<Self>, connection_id: &str) {
        let is_shutdown_owner =
            self.shutdown_owner.lock().unwrap().as_deref() == Some(connection_id);
        if is_shutdown_owner
            && self.shutting_down.load(Ordering::SeqCst)
            && !self.accept_exit.load(Ordering::SeqCst)
        {
            self.ensure_shutdown_started().await;
        }
    }

    /// Whether any live connection still speaks for `client_id` (one
    /// process may hold several connections).
    fn client_connected(&self, client_id: &str) -> bool {
        self.client_connections
            .lock()
            .unwrap()
            .values()
            .any(|effective| *effective.lock().unwrap() == client_id)
    }

    /// TS `scheduleOwnedWorkerCleanupForClient`.
    async fn schedule_owned_worker_cleanup_for_client(self: &Arc<Self>, client_id: &str) {
        for resident in self.registry.list().await {
            let owner = resident.descriptor.lock().await.owner_client_id.clone();
            if owner.as_deref() == Some(client_id) {
                self.schedule_owned_worker_cleanup(&resident).await;
            }
        }
    }

    /// Stop a client-owned worker [`OWNED_WORKER_DISCONNECT_GRACE`] after
    /// its owner's last connection closed (TS `scheduleOwnedWorkerCleanup`).
    /// A later arm replaces a pending timer; an owner connected at expiry
    /// keeps the worker.
    pub(super) async fn schedule_owned_worker_cleanup(
        self: &Arc<Self>,
        resident: &Arc<ResidentWorker>,
    ) {
        let owner = resident.descriptor.lock().await.owner_client_id.clone();
        let Some(owner) = owner else { return };
        if self.client_connected(&owner) {
            return;
        }
        let supervisor = Arc::clone(self);
        let timer_resident = Arc::clone(resident);
        let deadline = tokio::time::Instant::now() + OWNED_WORKER_DISCONNECT_GRACE;
        let task = tokio::spawn(async move {
            tokio::time::sleep_until(deadline).await;
            // Clear this timer's own handle first, so a later arm can only
            // abort a sleeping timer, never a stop in progress. A newer arm's
            // handle in the slot means this timer was replaced (and aborted).
            {
                let mut slot = timer_resident.owner_cleanup.lock().unwrap();
                if slot.as_ref().map(tokio::task::AbortHandle::id) != Some(tokio::task::id()) {
                    return;
                }
                slot.take();
            }
            if supervisor.shutting_down.load(Ordering::SeqCst) {
                return;
            }
            if supervisor.client_connected(&owner) {
                return;
            }
            if timer_resident
                .descriptor
                .lock()
                .await
                .owner_client_id
                .as_deref()
                != Some(owner.as_str())
            {
                return;
            }
            // Skip if the worker was stopped or replaced since the arm.
            let Some(current) = supervisor.registry.get(&timer_resident.worker_id).await else {
                return;
            };
            if !Arc::ptr_eq(&current, &timer_resident) {
                return;
            }
            // Descriptor and registry reads can yield while the owner
            // reconnects. Recheck immediately before claiming the stop.
            if supervisor.client_connected(&owner) {
                return;
            }
            match supervisor.stop_worker(&timer_resident).await {
                Ok(()) => supervisor.log_line(&format!(
                    "stopped client-owned worker {} after its owner {owner} disconnected",
                    timer_resident.worker_id
                )),
                Err(error) => supervisor.log_line(&format!(
                    "could not clean up client-owned worker {}: {error:#}",
                    timer_resident.worker_id
                )),
            }
        });
        let previous = resident
            .owner_cleanup
            .lock()
            .unwrap()
            .replace(task.abort_handle());
        if let Some(previous) = previous {
            previous.abort();
        }
    }

    /// Handle one client command line: returns outbound lines in order and
    /// whether this client connection should stop.
    // The per-connection stream sender rides the same context bundle (lint budget +1).
    #[allow(clippy::too_many_arguments)]
    #[cfg(all(test, unix))]
    async fn dispatch_client(
        self: &Arc<Self>,
        line: &str,
        effective_client_id: &Arc<std::sync::Mutex<String>>,
        attached: &Arc<crate::supervisor::subscribers::ClientSubscriptions>,
        roster_subscribed: &Arc<std::sync::atomic::AtomicBool>,
        connection: &Arc<crate::input_pause_lease::ClientConnectionState>,
        connection_id: &str,
        stream: &tokio::sync::mpsc::Sender<(Vec<Outbound>, bool)>,
    ) -> (Vec<Outbound>, bool) {
        let envelope = match parse_supervisor_command_line(line) {
            Ok(envelope) => envelope,
            Err(error) => return (vec![parse_error_outbound(line, &error)], false),
        };
        let request_client_id = envelope
            .client_id
            .clone()
            .unwrap_or_else(|| effective_client_id.lock().unwrap().clone());
        if let Some(client_id) = envelope.client_id.clone() {
            *effective_client_id.lock().unwrap() = client_id;
        }
        if let Some(admission_id) = crate::prompt_admission::input_admission_id(&envelope.command) {
            let active_session_id = crate::protocol::command_active_session_id(&envelope.command)
                .unwrap_or_default()
                .to_string();
            if let Err(error) = connection
                .prompt_admissions
                .register(&active_session_id, admission_id)
            {
                return (
                    vec![Outbound::Line(response_line(&response_failure(
                        Some(&envelope.id),
                        "parse",
                        &error,
                        None,
                    )))],
                    false,
                );
            }
        }
        self.dispatch_parsed_client(
            envelope,
            request_client_id,
            attached,
            roster_subscribed,
            connection,
            connection_id,
            stream,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn dispatch_parsed_client(
        self: &Arc<Self>,
        envelope: crate::protocol::DaemonCommandEnvelope,
        request_client_id: String,
        attached: &Arc<crate::supervisor::subscribers::ClientSubscriptions>,
        roster_subscribed: &Arc<std::sync::atomic::AtomicBool>,
        connection: &Arc<crate::input_pause_lease::ClientConnectionState>,
        connection_id: &str,
        stream: &tokio::sync::mpsc::Sender<(Vec<Outbound>, bool)>,
        enqueue_done: Option<tokio::sync::oneshot::Sender<()>>,
    ) -> (Vec<Outbound>, bool) {
        let command_id = envelope.id.clone();
        let type_name = command_type_name(&envelope.command).to_string();
        // Terminal shutdown admission gate: once `shutting_down` has flipped, no later
        // client command may reach a worker (the stop pass may already be retiring it).
        if self.shutting_down.load(Ordering::SeqCst) {
            return (
                vec![Outbound::Line(response_line(&response_failure(
                    Some(&command_id),
                    &type_name,
                    pa_types::daemon::SUPERVISOR_SHUTTING_DOWN_MESSAGE,
                    Some(pa_types::daemon::DaemonErrorInfo::SupervisorShuttingDown),
                )))],
                false,
            );
        }
        // Update-prepare watchdog on any later command (spec §5): an expired marker
        // returns the supervisor to Serving before the command is served.
        if let Some(abort) = self.update_prepare.abort_if_expired(util::now_ms()) {
            self.finish_update_abort(&abort);
        }
        // Admission gate: mutating commands are refused while a prepare transaction is
        // active, except the drain commands during `Draining`.
        let is_update_driver = matches!(
            &envelope.command,
            DaemonCommand::PrepareUpdateRestart { .. } | DaemonCommand::CommitUpdateRestart { .. }
        );
        if !is_update_driver {
            if let Some(state) = self.update_prepare.active_state() {
                if update_gate_refuses(state, &type_name) {
                    return (
                        vec![Outbound::Line(response_line(&response_failure(
                            Some(&command_id),
                            &type_name,
                            UPDATE_PREPARING_MESSAGE,
                            // The typed `update_restarting` info rides beside the plain message,
                            // so clients can recognize the transient state and wait through it.
                            Some(pa_types::daemon::DaemonErrorInfo::UpdateRestarting),
                        )))],
                        false,
                    );
                }
            }
        }
        // Mutating commands count against the prepare transaction's drain.
        let mutating =
            !is_update_driver && pa_types::daemon::is_daemon_mutating_command(&type_name);
        if mutating {
            self.mutation_drain.begin();
        }
        let outcome = self
            .execute_parsed_command(
                &envelope.command,
                &request_client_id,
                attached,
                roster_subscribed,
                connection,
                connection_id,
                command_id,
                type_name,
                stream,
                enqueue_done,
            )
            .await;
        if mutating {
            self.mutation_drain.end();
        }
        (
            outcome
                .0
                .into_iter()
                .map(Outbound::Line)
                .collect::<Vec<_>>(),
            outcome.1,
        )
    }
    /// The parsed-command match of [`Self::dispatch_client`], executed under
    /// the mutation-drain latch by that wrapper.
    #[allow(clippy::too_many_arguments)]
    async fn execute_parsed_command(
        self: &Arc<Self>,
        command: &DaemonCommand,
        request_client_id: &str,
        attached: &Arc<crate::supervisor::subscribers::ClientSubscriptions>,
        roster_subscribed: &Arc<std::sync::atomic::AtomicBool>,
        connection: &Arc<crate::input_pause_lease::ClientConnectionState>,
        connection_id: &str,
        command_id: String,
        type_name: String,
        stream: &tokio::sync::mpsc::Sender<(Vec<Outbound>, bool)>,
        enqueue_done: Option<tokio::sync::oneshot::Sender<()>>,
    ) -> (Vec<Value>, bool) {
        match command {
            DaemonCommand::AckResult { .. } => (Vec::new(), false),
            DaemonCommand::Restart { .. } | DaemonCommand::Shutdown { .. } => {
                // WHO asked: the request's client id and command id land in the daemon log
                // the moment the drain commits, so the client that stopped the daemon is
                // nameable from the log alone. Both values are newline-stripped: a
                // client-chosen id carrying \n must not forge attribution lines.
                let logged_client = request_client_id.replace(['\n', '\r'], " ");
                let logged_command = command_id.replace(['\n', '\r'], " ");
                self.log_line(&format!(
                    "{type_name} requested by client {logged_client} (command {logged_command})"
                ));
                let response = response_success(Some(&command_id), &type_name, None);
                let mut lines = vec![response_line(&response)];
                // daemon_closing goes to every client before the exit.
                let closing = daemon_closing_shutdown_event();
                let _ = self.events.send((
                    ClientRouting::BroadcastExcept {
                        connection_id: connection_id.to_string(),
                    },
                    std::sync::Arc::new(closing.clone()),
                ));
                lines.push(closing);
                // Answer first, then shut down: the client receives the response and
                // daemon_closing before the stop pass can end the process. The gate flips
                // synchronously here, so no create dispatched after the shutdown can slip past it.
                *self.shutdown_owner.lock().unwrap() = Some(connection_id.to_string());
                self.shutting_down.store(true, Ordering::SeqCst);
                (lines, true)
            }
            DaemonCommand::List {
                all,
                cwd,
                session_dir,
                ..
            } => {
                let response = self
                    .handle_list(
                        command_id,
                        type_name,
                        *all,
                        cwd.clone(),
                        session_dir.clone(),
                    )
                    .await;
                (vec![response_line(&response)], false)
            }
            DaemonCommand::ListSavedSessions { .. } => {
                let lines = self
                    .handle_saved_session_list(command, &command_id, stream)
                    .await;
                (lines, false)
            }
            DaemonCommand::RosterSubscribe { .. } => {
                roster_subscribed.store(true, std::sync::atomic::Ordering::SeqCst);
                let response = self.handle_roster_subscribe(&command_id, &type_name).await;
                (vec![response_line(&response)], false)
            }
            DaemonCommand::RosterUnsubscribe { .. } => {
                roster_subscribed.store(false, std::sync::atomic::Ordering::SeqCst);
                let response = Self::handle_roster_unsubscribe(&command_id, &type_name);
                (vec![response_line(&response)], false)
            }
            DaemonCommand::AttachBot { bot_id, .. } => {
                let response = self
                    .handle_attach_bot(&command_id, &type_name, bot_id)
                    .await;
                (vec![response_line(&response)], false)
            }
            DaemonCommand::WorkerIdlePassivation {
                worker_token,
                idle_minutes,
                ..
            } => {
                let response = self
                    .handle_worker_idle_passivation(
                        &command_id,
                        &type_name,
                        worker_token,
                        *idle_minutes,
                    )
                    .await;
                (vec![response_line(&response)], false)
            }
            DaemonCommand::WorkerRosterDelta {
                worker_token,
                summary,
                removed,
                sequence,
                worker_instance_id,
                ..
            } => {
                let response = self
                    .handle_worker_roster_delta(
                        &command_id,
                        &type_name,
                        crate::supervisor_roster::WorkerRosterDelta {
                            worker_token: worker_token.clone(),
                            summary: summary.clone(),
                            removed: removed.clone().unwrap_or_default(),
                            sequence: *sequence,
                            worker_instance_id: worker_instance_id.clone(),
                        },
                    )
                    .await;
                (vec![response_line(&response)], false)
            }
            DaemonCommand::WorkerUsage {
                worker_token,
                session_id,
                entry_id,
                usage,
                ..
            } => {
                let response = self
                    .handle_worker_usage(
                        &command_id,
                        &type_name,
                        worker_token,
                        session_id,
                        entry_id,
                        *usage,
                    )
                    .await;
                (vec![response_line(&response)], false)
            }
            DaemonCommand::WorkerChildOutcome {
                worker_token,
                child_active_session_id,
                child_session_file,
                child_session_id,
                outcome,
                ..
            } => {
                let response = self
                    .handle_worker_child_outcome(
                        &command_id,
                        &type_name,
                        crate::supervisor_roster::WorkerChildOutcomeUpdate {
                            worker_token,
                            child_active_session_id,
                            child_session_file: child_session_file.as_deref(),
                            child_session_id: child_session_id.as_deref(),
                            outcome: outcome.clone(),
                        },
                    )
                    .await;
                (vec![response_line(&response)], false)
            }
            DaemonCommand::Create { .. } => {
                let client_id = request_client_id.to_string();
                match self.handle_create(command, client_id).await {
                    Ok(summary) => (
                        vec![response_line(&response_success(
                            Some(&command_id),
                            &type_name,
                            Some(summary),
                        ))],
                        false,
                    ),
                    Err(error) => {
                        let (message, error_info) = format_create_rejection(&error);
                        (
                            vec![response_line(&response_failure(
                                Some(&command_id),
                                &type_name,
                                &message,
                                error_info,
                            ))],
                            false,
                        )
                    }
                }
            }
            DaemonCommand::GetDirectWorkerTransport {
                active_session_id, ..
            } => {
                // Direct-attach ticket: a single-use grant for a registered session, handed to
                // the client with the worker's own socket; it stays out of the streaming path.
                let response = self
                    .handle_get_direct_worker_transport(&command_id, &type_name, active_session_id)
                    .await;
                (vec![response_line(&response)], false)
            }
            DaemonCommand::SpawnBot { .. } => (
                vec![response_line(
                    &self.handle_spawn_bot(&command_id, command).await,
                )],
                false,
            ),
            DaemonCommand::AllowBotSpawns { bot, .. } => (
                vec![response_line(
                    &self.handle_allow_bot_spawns(&command_id, bot).await,
                )],
                false,
            ),
            DaemonCommand::DeleteBot { .. } => (
                vec![response_line(
                    &self.handle_delete_bot(&command_id, command).await,
                )],
                false,
            ),
            DaemonCommand::PullBotFiles { .. } => (
                vec![response_line(
                    &self.handle_pull_bot_files(&command_id, command).await,
                )],
                false,
            ),
            DaemonCommand::PauseBot { bot_id, .. } => (
                vec![response_line(
                    &self.handle_pause_bot(&command_id, bot_id).await,
                )],
                false,
            ),
            DaemonCommand::ResumeBot { bot_id, .. } => (
                vec![response_line(
                    &self.handle_resume_bot(&command_id, bot_id).await,
                )],
                false,
            ),
            DaemonCommand::ListBots { .. } => (
                vec![response_line(&self.handle_list_bots(&command_id, command))],
                false,
            ),
            DaemonCommand::RefreshBots { .. } => (
                vec![response_line(&self.handle_refresh_bots(&command_id).await)],
                false,
            ),
            DaemonCommand::ListBotSecrets { .. }
            | DaemonCommand::SetBotSecretInject { .. }
            | DaemonCommand::AddBotSecret { .. }
            | DaemonCommand::RemoveBotSecret { .. } => (
                vec![response_line(
                    &self.handle_bot_secrets(&command_id, command).await,
                )],
                false,
            ),
            DaemonCommand::RefreshBotRules { .. } => (
                vec![response_line(
                    &self.handle_refresh_bot_rules(&command_id).await,
                )],
                false,
            ),
            DaemonCommand::SendMessage { .. } => {
                let client_id = request_client_id.to_string();
                let response = self
                    .handle_send_message(&command_id, &client_id, command)
                    .await;
                (vec![response_line(&response)], false)
            }
            DaemonCommand::GetWorkerPeerTransport {
                worker_token,
                target_active_session_id,
                ..
            } => {
                // Worker-to-worker peer ticket: a single-use `worker` grant pushed into
                // the target worker's memory, so the delivery bypasses this route plane.
                let response = self
                    .handle_get_worker_peer_transport(
                        &command_id,
                        &type_name,
                        worker_token,
                        target_active_session_id,
                    )
                    .await;
                (vec![response_line(&response)], false)
            }
            DaemonCommand::WorkerRegister { .. } => {
                // Worker self-registration: rebuilds the roster entry from the worker's
                // own identity instead of routing to a session.
                let response = self
                    .handle_worker_register(&command_id, &type_name, command)
                    .await;
                (vec![response_line(&response)], false)
            }
            DaemonCommand::CommitUpdateRestart { .. } => {
                // The coordinator's commit (spec §5 `Prepared -> Stopping`): consume the
                // prepared transaction, stop the workers in budget, and exit or abandon it.
                self.handle_commit_update_restart(&command_id, &type_name, command)
                    .await
            }
            DaemonCommand::TasksList {
                include_completed, ..
            } => {
                let response = self
                    .handle_tasks_list(&command_id, &type_name, include_completed.unwrap_or(false))
                    .await;
                (vec![response_line(&response)], false)
            }
            DaemonCommand::TasksGet { task_id, .. } => {
                let response = self
                    .handle_tasks_get(&command_id, &type_name, task_id)
                    .await;
                (vec![response_line(&response)], false)
            }
            DaemonCommand::TasksCreate { input, .. } => {
                let response = self
                    .handle_tasks_create(&command_id, &type_name, input)
                    .await;
                (vec![response_line(&response)], false)
            }
            DaemonCommand::TasksUpdate { task_id, input, .. } => {
                let response = self
                    .handle_tasks_update(&command_id, &type_name, task_id, input)
                    .await;
                (vec![response_line(&response)], false)
            }
            DaemonCommand::PrepareUpdateRestart { .. } => {
                // The update-flow coordinator's prepare RPC: accepts (or idempotently
                // polls) the supervisor-side prepare transaction (spec §5).
                let response = self
                    .handle_prepare_update_restart(&command_id, &type_name, command)
                    .await;
                (vec![response_line(&response)], false)
            }
            DaemonCommand::UpdateRestoreStatus { .. } => {
                // The boot restore pass's live snapshot (spec §6/§9): the successor
                // coordinator's `Restoring` report polls this for real counts and failures.
                let data = self.restore_status_body();
                (
                    vec![response_line(&response_success(
                        Some(&command_id),
                        &type_name,
                        Some(data),
                    ))],
                    false,
                )
            }
            DaemonCommand::ListPersistentShells { .. } => {
                // The machine-wide persistent shells, each with its assigned session id.
                let agent_dir = self.options.agent_dir.clone();
                let line = crate::persistent_shells::respond(&command_id, &type_name, move || {
                    Ok(Some(
                        json!({ "activities": crate::persistent_shells::shell_rows(&agent_dir) }),
                    ))
                })
                .await;
                (vec![line], false)
            }
            DaemonCommand::ReadRemoteParent { after_seq, .. } => {
                // A bot guest's outbox for its owner, read over the bot link.
                let agent_dir = self.options.agent_dir.clone();
                let after_seq = *after_seq;
                let read = tokio::task::spawn_blocking(move || {
                    crate::bots::remote_parent::read_after(&agent_dir, after_seq)
                })
                .await
                .map_err(anyhow::Error::from)
                .and_then(|read| read);
                let response = match read {
                    Ok(entries) => response_success(
                        Some(&command_id),
                        &type_name,
                        Some(json!({ "entries": entries })),
                    ),
                    Err(error) => {
                        response_failure(Some(&command_id), &type_name, &format!("{error:#}"), None)
                    }
                };
                (vec![response_line(&response)], false)
            }
            DaemonCommand::ReadNestedRequests { .. } => {
                let agent_dir = self.options.agent_dir.clone();
                let read = tokio::task::spawn_blocking(move || {
                    crate::bots::nested_broker::read_requests(&agent_dir)
                })
                .await
                .map_err(anyhow::Error::from)
                .and_then(|read| read);
                let response = match read {
                    Ok(requests) => response_success(
                        Some(&command_id),
                        &type_name,
                        Some(json!({ "requests": requests })),
                    ),
                    Err(error) => {
                        response_failure(Some(&command_id), &type_name, &format!("{error:#}"), None)
                    }
                };
                (vec![response_line(&response)], false)
            }
            DaemonCommand::WriteNestedResponses { responses, .. } => {
                let agent_dir = self.options.agent_dir.clone();
                let responses = responses.clone();
                let written = tokio::task::spawn_blocking(move || {
                    let outcomes: Vec<crate::bots::nested_broker::NestedOutcome> = responses
                        .into_iter()
                        .filter_map(|response| serde_json::from_value(response).ok())
                        .collect();
                    crate::bots::nested_broker::append_responses(&agent_dir, &outcomes)
                })
                .await
                .map_err(anyhow::Error::from)
                .and_then(|written| written);
                let response = match written {
                    Ok(()) => response_success(Some(&command_id), &type_name, None),
                    Err(error) => {
                        response_failure(Some(&command_id), &type_name, &format!("{error:#}"), None)
                    }
                };
                (vec![response_line(&response)], false)
            }
            DaemonCommand::SearchSessionContent {
                session_dir, query, ..
            } => {
                let dir = match session_dir.as_deref() {
                    Some(dir) => crate::paths::expand_tilde(dir),
                    None => crate::paths::sessions_dir(&self.options.agent_dir),
                };
                let query = query.clone();
                let response = match dir {
                    Ok(dir) => match tokio::task::spawn_blocking(move || {
                        crate::session_content_search::search_session_content(&dir, &query)
                    })
                    .await
                    {
                        Ok(session_ids) => response_success(
                            Some(&command_id),
                            &type_name,
                            Some(json!({ "sessionIds": session_ids })),
                        ),
                        Err(error) => response_failure(
                            Some(&command_id),
                            &type_name,
                            &error.to_string(),
                            None,
                        ),
                    },
                    Err(error) => {
                        response_failure(Some(&command_id), &type_name, &error.to_string(), None)
                    }
                };
                (vec![response_line(&response)], false)
            }
            DaemonCommand::TailPersistentShell {
                shell_id, lines, ..
            } => {
                let agent_dir = self.options.agent_dir.clone();
                let (shell_id, lines) = (shell_id.clone(), *lines as usize);
                let line = crate::persistent_shells::respond(&command_id, &type_name, move || {
                    crate::persistent_shells::output_tail(&agent_dir, &shell_id, lines)
                        .map(|tail| tail.map(|tail| json!({ "shellId": shell_id, "tail": tail })))
                })
                .await;
                (vec![line], false)
            }
            DaemonCommand::KillPersistentShell { shell_id, .. } => {
                let agent_dir = self.options.agent_dir.clone();
                let shell_id = shell_id.clone();
                let line = crate::persistent_shells::respond(&command_id, &type_name, move || {
                    crate::persistent_shells::kill_shell(&agent_dir, &shell_id)
                        .map(|known| known.then(|| json!({ "shellId": shell_id })))
                })
                .await;
                (vec![line], false)
            }
            DaemonCommand::Prompt {
                active_session_id, ..
            }
            | DaemonCommand::PromptAndWait {
                active_session_id, ..
            } if input_admission_id(command).is_some_and(|id| !id.is_empty()) => {
                // An admitted prompt: the cancellation checks, the admission-id rewrite,
                // and the owned commit around the routed prompt.
                let client_id = request_client_id.to_string();
                self.route_prompt_with_admission(
                    connection,
                    command,
                    &client_id,
                    attached,
                    command_id,
                    type_name,
                    active_session_id,
                    enqueue_done,
                )
                .await
            }
            DaemonCommand::CancelPromptAdmission { .. } => {
                // The supervisor's status ladder over the admission registry.
                self.handle_cancel_prompt_admission(connection, command, &command_id, &type_name)
                    .await
            }
            DaemonCommand::CompleteOwnedSession { .. } => {
                let client_id = request_client_id.to_string();
                self.handle_complete_owned_session(command, &client_id, &command_id, &type_name)
                    .await
            }
            DaemonCommand::PromoteOwnedSession { .. } => {
                let client_id = request_client_id.to_string();
                self.handle_promote_owned_session(command, &client_id, &command_id, &type_name)
                    .await
            }
            DaemonCommand::RetryWorker { .. } => {
                // The recovery is a supervisor arm — the worker never sees the command.
                let client_id = request_client_id.to_string();
                self.handle_retry_worker(command, &client_id, &command_id, &type_name)
                    .await
            }
            DaemonCommand::AbortCompaction { .. } => {
                // The supervisor answers the abort itself: a wedged worker must not turn
                // the abort into its own 30s route timeout and a loader that never clears.
                let client_id = request_client_id.to_string();
                self.handle_abort_compaction(
                    command,
                    &client_id,
                    attached,
                    &command_id,
                    &type_name,
                    enqueue_done,
                )
                .await
            }
            DaemonCommand::AcquireSessionInputPause { .. } => {
                // The supervisor-owned lease path: resolve, rewrite the lease key, forward, record.
                let client_id = request_client_id.to_string();
                self.handle_acquire_session_input_pause(
                    connection,
                    command,
                    &client_id,
                    &command_id,
                    &type_name,
                    enqueue_done,
                )
                .await
            }
            DaemonCommand::ReleaseSessionInputPause { .. } => {
                self.handle_release_session_input_pause(
                    connection,
                    command,
                    &command_id,
                    &type_name,
                    enqueue_done,
                )
                .await
            }
            DaemonCommand::Detach {
                active_session_id, ..
            } => {
                // Detach carries the pause-lease bookkeeping: mark the detaching sessions and
                // bump the epoch BEFORE the routed detach, then release the client's leases.
                let client_id = request_client_id.to_string();
                let attached_ids = attached.session_ids();
                let marked = Self::begin_detach_pause_bookkeeping(
                    connection,
                    active_session_id.as_deref(),
                    &attached_ids,
                );
                let outcome = self
                    .route_client_command_ordered(
                        command,
                        &client_id,
                        attached,
                        command_id.clone(),
                        type_name.clone(),
                        Some(stream),
                        enqueue_done,
                    )
                    .await;
                // A selector that resolves to nothing detaches nothing and still answers success.
                if outcome.0.first().is_some_and(|line| {
                    line.get("success").and_then(Value::as_bool) == Some(false)
                        && line
                            .get("error")
                            .and_then(Value::as_str)
                            .is_some_and(|error| error.starts_with("Unknown active session:"))
                }) {
                    return (
                        vec![response_line(&response_success(
                            Some(&command_id),
                            &type_name,
                            None,
                        ))],
                        false,
                    );
                }
                let succeeded = outcome
                    .0
                    .first()
                    .is_some_and(|line| line.get("success").and_then(Value::as_bool) == Some(true));
                if succeeded {
                    self.release_client_pauses_for_sessions(connection, &marked)
                        .await;
                }
                outcome
            }
            DaemonCommand::Attach { .. } | DaemonCommand::Reattach { .. } => {
                // An attach or reattach clears the detach marks for its sessions (TS
                // reattach arm; an attach after a finished detach ends it the same way),
                // before the answer goes out: the session may acquire pauses again.
                let (mut cleared, target) = match command {
                    DaemonCommand::Reattach {
                        active_session_id,
                        target_active_session_id,
                        ..
                    } => (
                        vec![active_session_id.clone(), target_active_session_id.clone()],
                        target_active_session_id,
                    ),
                    DaemonCommand::Attach {
                        active_session_id, ..
                    } => (vec![active_session_id.clone()], active_session_id),
                    _ => unreachable!("the arm matches attach and reattach"),
                };
                if let Ok(resident) = self.registry.resolve(target).await {
                    cleared.push(resident.worker_id.clone());
                }
                Self::clear_detaching_after_reattach(connection, &cleared);
                let client_id = request_client_id.to_string();
                self.route_client_command_ordered(
                    command,
                    &client_id,
                    attached,
                    command_id,
                    type_name,
                    Some(stream),
                    enqueue_done,
                )
                .await
            }
            DaemonCommand::AgentMessagesStatus {
                active_session_id, ..
            } if active_session_id.is_none() => {
                // Selector-less `agent_messages_status`: the first live worker answers,
                // else the TS empty-status object.
                let client_id = request_client_id.to_string();
                self.handle_agent_messages_status_broadcast(
                    command,
                    &client_id,
                    &command_id,
                    &type_name,
                )
                .await
            }
            DaemonCommand::ListAgentPeers { .. } => {
                // `list_agent_peers`: the worker-token-authenticated peer roster.
                self.handle_list_agent_peers(command, &command_id, &type_name)
                    .await
            }
            DaemonCommand::RenameSavedSession { .. } => {
                // `rename_saved_session`: reservation ladder, then catalog rename or worker route.
                let client_id = request_client_id.to_string();
                self.handle_rename_saved_session(
                    command,
                    &client_id,
                    attached,
                    &command_id,
                    &type_name,
                    enqueue_done,
                )
                .await
            }
            DaemonCommand::DeleteSavedSession {
                active_session_id, ..
            } if active_session_id.is_none() => {
                // Selector-less `delete_saved_session`: the supervisor's catalog delete.
                let client_id = request_client_id.to_string();
                self.handle_delete_saved_session(command, &client_id, &command_id, &type_name)
                    .await
            }
            DaemonCommand::CronList {
                active_session_id, ..
            } if active_session_id.is_none() => {
                // Selector-less `cron_list`: merge the live workers' jobs with the passive ones.
                let client_id = request_client_id.to_string();
                self.handle_cron_list_catalog(command, &client_id, &command_id, &type_name)
                    .await
            }
            DaemonCommand::HeartbeatsList {
                active_session_id, ..
            } if active_session_id.is_none() => {
                // Selector-less `heartbeats_list`: the merged heartbeat catalog.
                let client_id = request_client_id.to_string();
                self.handle_heartbeats_list_catalog(command, &client_id, &command_id, &type_name)
                    .await
            }
            DaemonCommand::CronCancel {
                active_session_id, ..
            } if active_session_id.is_none() => {
                // Selector-less `cron_cancel`: the owner-worker search, then the passive
                // store, then the TS error.
                let client_id = request_client_id.to_string();
                self.handle_cron_cancel_catalog(command, &client_id, &command_id, &type_name)
                    .await
            }
            DaemonCommand::HeartbeatManage { .. } => {
                // `heartbeat_manage`: passive jobs are managed against their durable store,
                // live ones route to their worker.
                let client_id = request_client_id.to_string();
                self.handle_heartbeat_manage_catalog(
                    command,
                    &client_id,
                    attached,
                    &command_id,
                    &type_name,
                    enqueue_done,
                )
                .await
            }
            DaemonCommand::CronAdd { .. } => {
                // `cron_add`: the routed add plus the ownership promotion the command may
                // ask for.
                let client_id = request_client_id.to_string();
                self.handle_cron_add_catalog(
                    command,
                    &client_id,
                    attached,
                    &command_id,
                    &type_name,
                    enqueue_done,
                )
                .await
            }
            DaemonCommand::HeartbeatSet { .. } => {
                // `heartbeat_set`: the same forward-and-promote path as `cron_add`.
                let client_id = request_client_id.to_string();
                self.handle_heartbeat_set_catalog(
                    command,
                    &client_id,
                    attached,
                    &command_id,
                    &type_name,
                    enqueue_done,
                )
                .await
            }
            DaemonCommand::AgentMessagesPause {
                active_session_id, ..
            }
            | DaemonCommand::AgentMessagesResume {
                active_session_id, ..
            } if active_session_id.is_none() => {
                // Selector-less pause/resume: the broadcast to every live worker.
                let client_id = request_client_id.to_string();
                self.handle_agent_messages_pause_resume_broadcast(
                    command,
                    &client_id,
                    &command_id,
                    &type_name,
                )
                .await
            }
            // `factory_activity` with `overview`: the supervisor-owned,
            // read-only all-session assembly. The normal route below
            // would forward it to one session's worker, so the command is
            // intercepted here and `overview` itself never reaches a
            // kernel; the supervisor's live half reads each owner's
            // kernel through the non-arming `peek` action instead, and
            // every other factory action keeps its session-scoped route.
            DaemonCommand::FactoryActivity {
                action,
                run_id,
                spec_id,
                ..
            } if action == "overview" => {
                // The lane's opt-in gate, on the one factory arm that
                // never reaches a kernel: the hello advertisement only
                // hides the capability, so a stale client that connected
                // while enabled — and a hand-written request — must meet
                // the same refusal the kernel-side lane raises while
                // `factory.enabled` is off, before any catalog scan or
                // live peek read. The settings read stays fresh per
                // request (the same spawn_blocking posture as the hello
                // gate) and a failed read refuses.
                let agent_dir = self.options.agent_dir.clone();
                let lane_enabled = tokio::task::spawn_blocking(move || {
                    crate::factory_activity::factory_lane_enabled(&agent_dir)
                })
                .await
                .unwrap_or(false);
                if !lane_enabled {
                    let response = response_failure(
                        Some(&command_id),
                        &type_name,
                        pa_core::refinement::FACTORY_DISABLED_MESSAGE,
                        None,
                    );
                    return (vec![response_line(&response)], false);
                }
                if run_id.is_some() || spec_id.is_some() {
                    let response = response_failure(
                        Some(&command_id),
                        &type_name,
                        "factory activity overview takes no runId or specId",
                        None,
                    );
                    return (vec![response_line(&response)], false);
                }
                let response = self.factory_overview(&command_id, &type_name).await;
                (vec![response_line(&response)], false)
            }
            command => {
                let client_id = request_client_id.to_string();
                self.route_client_command_ordered(
                    command,
                    &client_id,
                    attached,
                    command_id,
                    type_name,
                    Some(stream),
                    enqueue_done,
                )
                .await
            }
        }
    }
}

/// A create failure as the client response: a typed worker rejection keeps
/// its wire info; any other error renders its full cause chain.
fn format_create_rejection(
    error: &anyhow::Error,
) -> (String, Option<pa_types::daemon::DaemonErrorInfo>) {
    match error.downcast_ref::<TypedCreateRejection>() {
        Some(rejection) => (
            rejection.message.clone(),
            Some(rejection.error_info.clone()),
        ),
        None => (format!("{error:#}"), None),
    }
}

#[cfg(all(test, unix))]
mod tests {
    #[cfg(unix)]
    use super::*;
    #[cfg(unix)]
    use crate::supervisor::SupervisorOptions;
    #[cfg(unix)]
    use pa_types::daemon::DaemonWorkerDescriptor;
    #[cfg(unix)]
    use pa_types::platform::transport::TransportStream;
    #[cfg(unix)]
    use serde_json::json;
    #[cfg(unix)]
    use std::sync::Arc;
    use std::time::Duration;

    #[tokio::test]
    async fn client_line_reads_are_bounded_and_keep_their_newlines() {
        let command = br#"{"type":"command","id":"a"}"#;
        let mut reader = BufReader::new(&command[..]);
        let mut line = Vec::new();
        let read = read_client_line(&mut reader, &mut line)
            .await
            .expect("bounded read");
        assert_eq!(read, command.len());
        assert_eq!(line, command.to_vec());
        line.clear();
        let read = read_client_line(&mut reader, &mut line)
            .await
            .expect("bounded read at eof");
        assert_eq!(read, 0, "a drained stream reads zero, not a hang");
        let mut reader = BufReader::new(&b"{\"a\"}\nnext"[..]);
        let mut line = Vec::new();
        read_client_line(&mut reader, &mut line)
            .await
            .expect("bounded read");
        assert_eq!(line, b"{\"a\"}\n".to_vec());
        line.clear();
        read_client_line(&mut reader, &mut line)
            .await
            .expect("bounded read of the torn tail");
        assert_eq!(line, b"next".to_vec());
    }

    #[tokio::test]
    async fn a_newline_free_client_flood_is_capped_not_unbounded() {
        let flood = vec![b'x'; MAX_CLIENT_LINE_BYTES + 64 * 1024];
        let mut reader = BufReader::new(&flood[..]);
        let mut line = Vec::new();
        let read = read_client_line(&mut reader, &mut line)
            .await
            .expect("bounded read");
        assert!(
            read > MAX_CLIENT_LINE_BYTES,
            "the capped read must report the over-limit line"
        );
        assert!(
            line.len() <= MAX_CLIENT_LINE_BYTES + 1,
            "the read must stop at MAX_CLIENT_LINE_BYTES + 1: {}",
            line.len()
        );
        assert!(!line.contains(&b'\n'));
    }

    /// An over-limit line is answered with an actionable `command too large`
    /// failure instead of a silent close, so the caller can report the
    /// rejection (a legitimate image-bearing command sits far below the cap).
    #[tokio::test]
    async fn an_oversized_client_line_is_answered_with_a_failure() {
        let dir = tempfile::TempDir::new().unwrap();
        let supervisor = Arc::new(
            Supervisor::new(SupervisorOptions {
                socket_path: dir.path().join("daemon.sock"),
                agent_dir: dir.path().join("agent"),
            })
            .expect("supervisor"),
        );
        let socket_path = dir.path().join("client.sock");
        let listener = pa_types::platform::transport::bind_transport(&socket_path)
            .await
            .expect("bind the test client listener");
        let served = {
            let supervisor = Arc::clone(&supervisor);
            tokio::spawn(async move {
                let stream = listener.accept().await.expect("accept the test client");
                supervisor.handle_client(stream).await.expect("serve");
            })
        };
        let client = pa_types::platform::transport::connect_transport(&socket_path)
            .await
            .expect("connect the test client");
        let (read_half, write_half) = client.split();
        let mut reader = BufReader::new(read_half);
        let mut writer = write_half;
        // The hello line arrives first; consume it so the failure is the next line.
        let mut hello = String::new();
        reader.read_line(&mut hello).await.expect("read the hello");
        assert!(hello.contains("daemon_hello"), "the hello line: {hello}");
        // Stream a newline-free flood past the cap, opened by a real
        // envelope prefix so the salvaged id keeps the failure matchable
        // (the clients pair responses by request id). The supervisor stops
        // reading at the bound, answers, and drains the tail.
        let flood = tokio::spawn(async move {
            let prefix = br#"{"type":"command","id":"oversize-1","command":"#;
            if writer.write_all(prefix).await.is_err() {
                return;
            }
            let chunk = vec![b'x'; 1024 * 1024];
            let rounds = MAX_CLIENT_LINE_BYTES / chunk.len() + 2;
            for _ in 0..rounds {
                if writer.write_all(&chunk).await.is_err() {
                    break;
                }
            }
        });
        let mut response = String::new();
        reader
            .read_line(&mut response)
            .await
            .expect("read the failure");
        assert!(
            response.contains("command too large"),
            "the failure line: {response}"
        );
        assert!(
            response.contains("\"id\":\"oversize-1\""),
            "the failure line carries the salvaged request id: {response}"
        );
        assert!(
            response.contains("\"success\":false"),
            "the failure line: {response}"
        );
        // The failure is the last line, and the drain delivers it: dropping
        // the write half ends the client's line, the supervisor drains to
        // EOF, and the close is a clean end of stream — not a reset that
        // would discard the failure the client already read.
        flood.abort();
        let mut trailing = String::new();
        let read = reader
            .read_line(&mut trailing)
            .await
            .expect("read the close");
        assert_eq!(read, 0, "a clean end of stream, got: {trailing}");
        served.await.expect("the serve loop exited cleanly");
    }

    /// A persistent client that finishes its oversized line with a newline
    /// gets its next command served: the drain stops at the rejected
    /// line's newline instead of stalling to EOF (or the 5-second
    /// deadline), so a retry is answered, not discarded.
    #[tokio::test]
    async fn a_retry_after_an_oversized_line_is_still_served() {
        let dir = tempfile::TempDir::new().unwrap();
        let supervisor = Arc::new(
            Supervisor::new(SupervisorOptions {
                socket_path: dir.path().join("daemon.sock"),
                agent_dir: dir.path().join("agent"),
            })
            .expect("supervisor"),
        );
        let socket_path = dir.path().join("client.sock");
        let listener = pa_types::platform::transport::bind_transport(&socket_path)
            .await
            .expect("bind the test client listener");
        let served = {
            let supervisor = Arc::clone(&supervisor);
            tokio::spawn(async move {
                let stream = listener.accept().await.expect("accept the test client");
                supervisor.handle_client(stream).await.expect("serve");
            })
        };
        let client = pa_types::platform::transport::connect_transport(&socket_path)
            .await
            .expect("connect the test client");
        let (read_half, write_half) = client.split();
        let mut reader = BufReader::new(read_half);
        let mut writer = write_half;
        let mut hello = String::new();
        reader.read_line(&mut hello).await.expect("read the hello");
        // One oversized line, properly newline-terminated, then a small
        // retry command on the same (still open) connection.
        let mut flood = Vec::with_capacity(MAX_CLIENT_LINE_BYTES + 1024);
        flood.extend_from_slice(br#"{"type":"command","id":"oversize-2","command":"#);
        flood.resize(MAX_CLIENT_LINE_BYTES + 1024, b'x');
        flood.push(b'\n');
        writer
            .write_all(&flood)
            .await
            .expect("write the oversized line");
        let retry =
            br#"{"type":"command","id":"retry-2","protocol":{"name":"prime-agent.daemon","version":7},"command":{"type":"definitely_not_a_command"}}"#;
        writer.write_all(retry).await.expect("write the retry");
        writer.write_all(b"\n").await.expect("terminate the retry");
        let mut response = String::new();
        reader
            .read_line(&mut response)
            .await
            .expect("read the failure");
        assert!(
            response.contains("command too large"),
            "the failure line: {response}"
        );
        assert!(
            response.contains("\"id\":\"oversize-2\""),
            "the failure line carries the salvaged request id: {response}"
        );
        // The retry is served without waiting out the drain deadline.
        let mut retry_response = String::new();
        let read = tokio::time::timeout(
            std::time::Duration::from_millis(1500),
            reader.read_line(&mut retry_response),
        )
        .await
        .expect("the retry is served without the drain deadline stalling it")
        .expect("read the retry response");
        assert!(read > 0, "a response line, got EOF");
        assert!(
            retry_response.contains("\"id\":\"retry-2\""),
            "the retry response: {retry_response}"
        );
        assert!(
            retry_response.contains("Unknown daemon command"),
            "the retry response: {retry_response}"
        );
        drop(writer);
        served.await.expect("the serve loop exited cleanly");
    }

    /// The delimiter can ride in with the capped read itself: a line of
    /// exactly `MAX_CLIENT_LINE_BYTES + 1` bytes whose last byte is the
    /// newline. The oversized answer still fires, nothing is drained
    /// (the delimiter is already consumed), and the next command is
    /// served immediately.
    #[tokio::test]
    async fn an_oversized_line_ending_in_its_newline_still_serves_the_next_command() {
        let dir = tempfile::TempDir::new().unwrap();
        let supervisor = Arc::new(
            Supervisor::new(SupervisorOptions {
                socket_path: dir.path().join("daemon.sock"),
                agent_dir: dir.path().join("agent"),
            })
            .expect("supervisor"),
        );
        let socket_path = dir.path().join("client.sock");
        let listener = pa_types::platform::transport::bind_transport(&socket_path)
            .await
            .expect("bind the test client listener");
        let served = {
            let supervisor = Arc::clone(&supervisor);
            tokio::spawn(async move {
                let stream = listener.accept().await.expect("accept the test client");
                supervisor.handle_client(stream).await.expect("serve");
            })
        };
        let client = pa_types::platform::transport::connect_transport(&socket_path)
            .await
            .expect("connect the test client");
        let (read_half, write_half) = client.split();
        let mut reader = BufReader::new(read_half);
        let mut writer = write_half;
        let mut hello = String::new();
        reader.read_line(&mut hello).await.expect("read the hello");
        // Exactly cap + 1 bytes, newline-terminated: the capped read
        // consumes the delimiter with the line.
        let mut boundary = Vec::with_capacity(MAX_CLIENT_LINE_BYTES + 1);
        boundary.extend_from_slice(br#"{"type":"command","id":"boundary-1","command":"#);
        boundary.resize(MAX_CLIENT_LINE_BYTES + 1, b'x');
        if let Some(last) = boundary.last_mut() {
            *last = b'\n';
        }
        writer
            .write_all(&boundary)
            .await
            .expect("write the boundary-sized line");
        let retry = br#"{"type":"command","id":"retry-3","protocol":{"name":"prime-agent.daemon","version":7},"command":{"type":"definitely_not_a_command"}}"#;
        writer.write_all(retry).await.expect("write the retry");
        writer.write_all(b"\n").await.expect("terminate the retry");
        let mut response = String::new();
        reader
            .read_line(&mut response)
            .await
            .expect("read the failure");
        assert!(
            response.contains("command too large"),
            "the failure line: {response}"
        );
        assert!(
            response.contains("\"id\":\"boundary-1\""),
            "the failure line carries the salvaged request id: {response}"
        );
        let mut retry_response = String::new();
        let read = tokio::time::timeout(
            std::time::Duration::from_millis(1500),
            reader.read_line(&mut retry_response),
        )
        .await
        .expect("the retry is served without a drain stall")
        .expect("read the retry response");
        assert!(read > 0, "a response line, got EOF");
        assert!(
            retry_response.contains("\"id\":\"retry-3\""),
            "the retry response: {retry_response}"
        );
        drop(writer);
        served.await.expect("the serve loop exited cleanly");
    }

    /// The over-limit id salvage reads the envelope's id from a truncated
    /// line's prefix and nothing else.
    #[test]
    fn the_oversized_id_salvage_reads_the_envelope_prefix() {
        let line = br#"{"type":"command","id":"daemon_42","command":{"type":"p"#;
        assert_eq!(
            salvage_oversized_id(line).as_deref(),
            Some("daemon_42"),
            "the envelope id is recovered from the truncated prefix"
        );
        // Whitespace around the colon, and escapes the JSON parser decodes.
        let line = br#"{"a":1,"id": "esc\"aped", "x""#;
        assert_eq!(salvage_oversized_id(line).as_deref(), Some("esc\"aped"));
        let line = br#"{"a":1,"id"  :  "spaced", "x""#;
        assert_eq!(salvage_oversized_id(line).as_deref(), Some("spaced"));
        // `\\u0062` decodes to `b`; a hand scan would mangle it.
        let line = br#"{"a":1,"id":"unico\u0064e", "x""#;
        assert_eq!(salvage_oversized_id(line).as_deref(), Some("unicode"));
        // `\\` decodes to a single backslash instead of vanishing.
        let line = br#"{"a":1,"id":"back\\slash", "x""#;
        assert_eq!(salvage_oversized_id(line).as_deref(), Some("back\\slash"));
        // A flood with no envelope yields no id.
        assert_eq!(salvage_oversized_id(&vec![b'x'; 128 * 1024]), None);
        // The scan is bounded: an id past the prefix window is not found.
        let mut far = vec![b' '; 64 * 1024];
        far.extend_from_slice(br#""id":"far""#);
        assert_eq!(salvage_oversized_id(&far), None);
    }

    /// A response-write failure can retire the serve loop while an accepted
    /// shutdown task has not claimed its owner yet. Keep the receiver alive
    /// through that cleanup window, then release the real shutdown dispatch.
    #[tokio::test]
    async fn a_late_shutdown_cannot_send_into_a_retired_client_queue() {
        let dir = tempfile::TempDir::new().unwrap();
        let supervisor = Arc::new(
            Supervisor::new(SupervisorOptions {
                socket_path: dir.path().join("daemon.sock"),
                agent_dir: dir.path().join("agent"),
            })
            .expect("supervisor"),
        );
        let (dispatch_tx, mut dispatch_rx) = tokio::sync::mpsc::channel(1);
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let late_dispatch = {
            let supervisor = Arc::clone(&supervisor);
            tokio::spawn(async move {
                release_rx.await.expect("release the in-flight dispatch");
                let effective = Arc::new(std::sync::Mutex::new("shutdown-client".to_string()));
                let (targeted_tx, _targeted_rx) = tokio::sync::mpsc::channel(1);
                let attached = subscribers::ClientSubscriptions::new(
                    "shutdown-client".to_string(),
                    targeted_tx,
                );
                let roster = Arc::new(std::sync::atomic::AtomicBool::new(false));
                let connection = Arc::new(crate::input_pause_lease::ClientConnectionState::new());
                let command = json!({
                    "type": "command", "id": "late-stop",
                    "protocol": { "name": "prime-agent.daemon", "version": 7 },
                    "command": { "type": "shutdown", "force": true }
                })
                .to_string();
                let (lines, stop) = supervisor
                    .dispatch_client(
                        &command,
                        &effective,
                        &attached,
                        &roster,
                        &connection,
                        "shutdown-client",
                        &dispatch_tx,
                    )
                    .await;
                assert!(stop, "the real shutdown dispatch accepted the stop");
                let rejected = dispatch_tx.send((lines, stop)).await.is_err();
                if rejected {
                    supervisor.start_shutdown_if_owner("shutdown-client").await;
                }
                rejected
            })
        };
        assert!(supervisor.shutdown_owner.lock().unwrap().is_none());
        supervisor
            .retire_client_dispatches(&mut dispatch_rx, "shutdown-client")
            .await;
        assert!(!supervisor.accept_exit.load(Ordering::SeqCst));
        release_tx.send(()).expect("resume the in-flight shutdown");
        let rejected = tokio::time::timeout(Duration::from_secs(5), late_dispatch)
            .await
            .expect("late dispatch settles")
            .expect("late dispatch task");
        assert!(
            rejected,
            "a retired response queue accepted the shutdown bundle"
        );
        assert!(supervisor.shutting_down.load(Ordering::SeqCst));
        assert!(supervisor.shutdown_started.load(Ordering::SeqCst));
        assert!(
            supervisor.accept_exit.load(Ordering::SeqCst),
            "the failed-send fallback completed the stop pass"
        );
        // The caller still owns the receiver during this cleanup window.
        assert!(dispatch_rx.recv().await.is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_shutdown_request_logs_its_client() {
        let dir = tempfile::TempDir::new().unwrap();
        let options = SupervisorOptions {
            socket_path: dir.path().join("daemon.sock"),
            agent_dir: dir.path().join("agent"),
        };
        let log_path = crate::paths::daemon_log_path(&options.socket_path, &options.agent_dir);
        let supervisor = Arc::new(Supervisor::new(options).expect("supervisor"));
        let (server_side, client_side) = tokio::net::UnixStream::pair().expect("socket pair");
        let connection = {
            let supervisor = Arc::clone(&supervisor);
            let stream: Box<dyn TransportStream> = Box::new(server_side);
            tokio::spawn(async move { supervisor.handle_client(stream).await })
        };
        // The greeting arrives before the loop reads: consume it first.
        let (client_read, mut client_write) = client_side.into_split();
        let mut client = BufReader::new(client_read);
        let mut hello = String::new();
        client.read_line(&mut hello).await.expect("hello line");
        assert!(
            hello.contains("\"type\":\"daemon_hello\""),
            "the greeting: {hello}"
        );
        let envelope = json!({
            "type": "command",
            "id": "installer-stop",
            "protocol": {"name": "prime-agent.daemon", "version": 7},
            "clientId": "install-rust-sh",
            "command": {"type": "shutdown", "force": true, "id": "installer-stop"},
        });
        client_write
            .write_all((serde_json::to_string(&envelope).unwrap() + "\n").as_bytes())
            .await
            .expect("send the shutdown envelope");
        // The drain commits synchronously with the log line, so the log is the wait
        // point; the response and daemon_closing follow on their own schedule.
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let log = loop {
            let log = std::fs::read_to_string(&log_path).unwrap_or_default();
            if log.contains("shutdown requested by client") {
                break log;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the shutdown request was never logged; log: {log}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        assert!(
            log.contains("shutdown requested by client install-rust-sh (command installer-stop)"),
            "the log names the requesting client and its command: {log}"
        );
        connection.abort();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_lagged_client_event_stream_is_logged() {
        use tokio::io::AsyncReadExt as _;
        let dir = tempfile::TempDir::new().unwrap();
        let options = SupervisorOptions {
            socket_path: dir.path().join("daemon.sock"),
            agent_dir: dir.path().join("agent"),
        };
        let log_path = crate::paths::daemon_log_path(&options.socket_path, &options.agent_dir);
        let supervisor = Arc::new(Supervisor::new(options).expect("supervisor"));
        let (server_side, client_side) = tokio::net::UnixStream::pair().expect("socket pair");
        // The write half stays held so the connection's writes fail only when the test ends.
        let (client_read, _client_write) = client_side.into_split();
        let connection = {
            let supervisor = Arc::clone(&supervisor);
            let stream: Box<dyn TransportStream> = Box::new(server_side);
            tokio::spawn(async move { supervisor.handle_client(stream).await })
        };
        // The handshake greeting arrives before the loop's first poll.
        let mut client = BufReader::new(client_read);
        let mut hello = String::new();
        client.read_line(&mut hello).await.expect("hello line");
        assert!(
            hello.contains("\"type\":\"daemon_hello\""),
            "the greeting: {hello}"
        );
        // The greeting is written BEFORE the loop subscribes to the event ring, so the
        // flood waits for the subscription — sends into a receiver-less ring are dropped.
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while supervisor.events.receiver_count() == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "the connection loop never subscribed"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // Flood the ring past its capacity with frames too big for the client's socket
        // buffer: the loop parks in its event write and its receiver falls out of the
        let capacity = crate::backpressure::EVENT_RING_CAPACITY;
        let padding = "x".repeat(2048);
        let flood = capacity + 2048;
        for index in 0..flood {
            let _ = supervisor.events.send((
                ClientRouting::Broadcast,
                std::sync::Arc::new(json!({
                    "type": "session_event", "index": index, "padding": padding
                })),
            ));
        }
        // Drain the parked connection while watching for the log line: the loop unparks
        // as the reader frees the buffer, and its next event read reports the dropped span.
        let mut buffer = vec![0u8; 64 * 1024];
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let log = loop {
            let log = std::fs::read_to_string(&log_path).unwrap_or_default();
            if log.contains("lagged on the event ring") {
                break log;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the lagged drain was never logged; log: {log}"
            );
            match tokio::time::timeout(Duration::from_millis(150), client.read(&mut buffer)).await {
                Ok(Ok(_) | Err(_)) => {}
                Err(_) => tokio::time::sleep(Duration::from_millis(25)).await,
            }
        };
        let line = log
            .lines()
            .rev()
            .find(|line| line.contains("lagged on the event ring"))
            .expect("the lag line");
        assert!(
            line.contains("events dropped"),
            "the log names the dropped count: {line}"
        );
        connection.abort();
    }

    /// A command whose bytes arrive in two reads must survive the select
    /// arm that wins in between: here the response to the command sent just
    /// before it, which cancels the read holding the first half.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_half_received_command_survives_a_response_between_its_reads() {
        let dir = tempfile::TempDir::new().unwrap();
        let supervisor = Arc::new(
            Supervisor::new(SupervisorOptions {
                socket_path: dir.path().join("daemon.sock"),
                agent_dir: dir.path().join("agent"),
            })
            .expect("supervisor"),
        );
        let (server_side, client_side) = tokio::net::UnixStream::pair().expect("socket pair");
        let connection = {
            let supervisor = Arc::clone(&supervisor);
            let stream: Box<dyn TransportStream> = Box::new(server_side);
            tokio::spawn(async move { supervisor.handle_client(stream).await })
        };
        let (client_read, mut client_write) = client_side.into_split();
        let mut client = BufReader::new(client_read);
        let mut hello = String::new();
        client.read_line(&mut hello).await.expect("hello line");
        let unsubscribe = |id: &str| {
            json!({
                "type": "command",
                "id": id,
                "protocol": {"name": "prime-agent.daemon", "version": 7},
                "command": {"type": "roster_unsubscribe"},
            })
            .to_string()
        };
        let split = unsubscribe("split");
        let (head, tail) = split.split_at(split.len() / 2);
        // One write, so one socket read takes the first command and the
        // second one's head: the loop dispatches the first, its next read
        // holds the head while waiting for the rest, and the first response
        // then wins the select.
        client_write
            .write_all(format!("{}\n{head}", unsubscribe("first")).as_bytes())
            .await
            .expect("send the first command and the head");
        let expected =
            |id: &str| response_line(&response_success(Some(id), "roster_unsubscribe", None));
        let mut first = String::new();
        client
            .read_line(&mut first)
            .await
            .expect("the first response");
        assert_eq!(
            serde_json::from_str::<Value>(&first).unwrap(),
            expected("first")
        );
        client_write
            .write_all(format!("{tail}\n").as_bytes())
            .await
            .expect("send the tail");
        let mut second = String::new();
        client
            .read_line(&mut second)
            .await
            .expect("the second response");
        assert_eq!(
            serde_json::from_str::<Value>(&second).unwrap(),
            expected("split")
        );
        connection.abort();
    }

    /// A last command without its newline, whose bytes a cancelled read took,
    /// must still run when the client closes its write half.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_half_received_last_command_runs_at_end_of_stream() {
        let dir = tempfile::TempDir::new().unwrap();
        let supervisor = Arc::new(
            Supervisor::new(SupervisorOptions {
                socket_path: dir.path().join("daemon.sock"),
                agent_dir: dir.path().join("agent"),
            })
            .expect("supervisor"),
        );
        let mut events = supervisor.events.subscribe();
        let (server_side, client_side) = tokio::net::UnixStream::pair().expect("socket pair");
        let connection = {
            let supervisor = Arc::clone(&supervisor);
            let stream: Box<dyn TransportStream> = Box::new(server_side);
            tokio::spawn(async move { supervisor.handle_client(stream).await })
        };
        let (client_read, mut client_write) = client_side.into_split();
        let mut client = BufReader::new(client_read);
        let mut hello = String::new();
        client.read_line(&mut hello).await.expect("hello line");
        let first = json!({
            "type": "command",
            "id": "first",
            "protocol": {"name": "prime-agent.daemon", "version": 7},
            "command": {"type": "roster_unsubscribe"},
        });
        let last = json!({
            "type": "command",
            "id": "last",
            "protocol": {"name": "prime-agent.daemon", "version": 7},
            "command": {"type": "shutdown", "force": true},
        });
        // One write, so one socket read takes both commands: the loop
        // dispatches the first, its next read holds the whole last command
        // while waiting for a newline, and the first response wins the select.
        client_write
            .write_all(format!("{first}\n{last}").as_bytes())
            .await
            .expect("send both commands");
        let mut response = String::new();
        client
            .read_line(&mut response)
            .await
            .expect("the first response");
        assert_eq!(
            serde_json::from_str::<Value>(&response).unwrap(),
            response_line(&response_success(Some("first"), "roster_unsubscribe", None))
        );
        client_write.shutdown().await.expect("close the write half");
        connection.await.expect("connection task").unwrap();
        // The shutdown command's broadcast proves it ran.
        let (_, closing) = tokio::time::timeout(Duration::from_secs(10), events.recv())
            .await
            .expect("the last command ran")
            .expect("the event ring");
        assert_eq!(*closing, daemon_closing_shutdown_event());
    }

    // One real connection speaking for `client_id`, driven through its
    // first response so the envelope id is the connection's effective
    // id before it closes. "Closed" = drop the write half (EOF) and
    // await the connection task, which runs the disconnect cleanup.
    async fn connect_as(
        supervisor: &Arc<Supervisor>,
        client_id: &str,
    ) -> (
        tokio::task::JoinHandle<Result<()>>,
        tokio::net::unix::OwnedWriteHalf,
    ) {
        let (server_side, client_side) = tokio::net::UnixStream::pair().expect("socket pair");
        let connection = {
            let supervisor = Arc::clone(supervisor);
            let stream: Box<dyn TransportStream> = Box::new(server_side);
            tokio::spawn(async move { supervisor.handle_client(stream).await })
        };
        let (client_read, mut client_write) = client_side.into_split();
        let mut client = BufReader::new(client_read);
        let mut hello = String::new();
        client.read_line(&mut hello).await.expect("hello line");
        let envelope = json!({
            "type": "command",
            "id": format!("{client_id}-command"),
            "protocol": {"name": "prime-agent.daemon", "version": 7},
            "clientId": client_id,
            "command": {"type": "roster_unsubscribe", "id": format!("{client_id}-command")},
        });
        client_write
            .write_all((serde_json::to_string(&envelope).unwrap() + "\n").as_bytes())
            .await
            .expect("send the id envelope");
        let mut response = String::new();
        client.read_line(&mut response).await.expect("the response");
        assert!(
            response.contains("\"success\":true"),
            "the roster_unsubscribe response: {response}"
        );
        (connection, client_write)
    }

    /// Reconnecting while an expired timer waits on the descriptor must
    /// prevent a stop. The first connectivity check already happened when
    /// the slot clears, but the descriptor read can yield to a new client.
    #[cfg(unix)]
    #[tokio::test]
    async fn reconnect_during_expired_cleanup_keeps_owned_worker() {
        let dir = tempfile::TempDir::new().unwrap();
        let supervisor = Arc::new(
            Supervisor::new(SupervisorOptions {
                socket_path: dir.path().join("daemon.sock"),
                agent_dir: dir.path().join("agent"),
            })
            .expect("supervisor"),
        );
        let descriptor: DaemonWorkerDescriptor = serde_json::from_value(json!({
            "version": 2,
            "workerId": "w-reconnect",
            "pid": 0,
            "socketPath": "/tmp/none.sock",
            "recoveryJournalPath": "/tmp/none.jsonl",
            "supervisorSocketPath": "/tmp/none.sock",
            "authenticationToken": "token",
            "rootActiveSessionId": "w-reconnect",
            "ownerClientId": "acp:reconnect",
            "createdAt": "t",
            "updatedAt": "t",
            "lifecycle": "ready",
            "createCommand": {},
            "consecutiveFailures": 0,
        }))
        .expect("descriptor");
        let resident = ResidentWorker::new(
            "w-reconnect".to_string(),
            descriptor,
            dir.path().join("w-reconnect.json"),
        );
        supervisor.registry.insert(Arc::clone(&resident)).await;
        let (first, first_write) = connect_as(&supervisor, "acp:reconnect").await;
        drop(first_write);
        first.await.expect("first connection").unwrap();
        assert!(resident.owner_cleanup.lock().unwrap().is_some());

        // Hold the descriptor AFTER arming, while the expired timer passes
        // its first client_connected check and waits to read ownership.
        let guard = resident.descriptor.lock().await;
        tokio::time::pause();
        tokio::time::advance(OWNED_WORKER_DISCONNECT_GRACE + Duration::from_secs(1)).await;
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(
            resident.owner_cleanup.lock().unwrap().is_none(),
            "timer expired"
        );
        let (reconnected, reconnected_write) = connect_as(&supervisor, "acp:reconnect").await;
        drop(guard);
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(
            supervisor.registry.get("w-reconnect").await.is_some(),
            "reconnected owner keeps worker even when old timer expired"
        );
        assert!(
            resident.descriptor.lock().await.stop_requested_at.is_none(),
            "reconnect must veto the stop tombstone"
        );
        drop(reconnected_write);
        reconnected.await.expect("reconnected connection").unwrap();
    }

    /// A client-owned worker stops 30 seconds after its owner's LAST
    /// connection closes (the TS `scheduleOwnedWorkerCleanup` port): a
    /// second connection of the same client id (one process, several
    /// connections) keeps the worker, an owner that reconnects inside
    /// the grace keeps it, and the stop waits out the full grace instead
    /// of firing at the disconnect.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_client_owned_worker_stops_after_its_owner_s_last_connection_closes() {
        let dir = tempfile::TempDir::new().unwrap();
        let supervisor = Arc::new(
            Supervisor::new(SupervisorOptions {
                socket_path: dir.path().join("daemon.sock"),
                agent_dir: dir.path().join("agent"),
            })
            .expect("supervisor"),
        );
        let descriptor: DaemonWorkerDescriptor = serde_json::from_value(json!({
            "version": 2,
            "workerId": "w-owned",
            "pid": 0,
            "socketPath": "/tmp/none.sock",
            "recoveryJournalPath": "/tmp/none.jsonl",
            "supervisorSocketPath": "/tmp/none.sock",
            "authenticationToken": "token",
            "rootActiveSessionId": "w-owned",
            "ownerClientId": "acp:1",
            "createdAt": "t",
            "updatedAt": "t",
            "lifecycle": "ready",
            "createCommand": {},
            "consecutiveFailures": 0,
        }))
        .expect("descriptor");
        let resident = ResidentWorker::new(
            "w-owned".to_string(),
            descriptor,
            dir.path().join("w-owned.json"),
        );
        supervisor.registry.insert(Arc::clone(&resident)).await;

        // Phase 1: two connections speak for acp:1; closing one must leave
        // the worker alone while the other still holds the id.
        let (a, a_write) = connect_as(&supervisor, "acp:1").await;
        let (b, b_write) = connect_as(&supervisor, "acp:1").await;
        drop(a_write);
        a.await.expect("connection a's task").unwrap();
        // Phase 2: the last connection closes -> the grace timer is armed.
        drop(b_write);
        b.await.expect("connection b's task").unwrap();
        // Phase 3: the owner reconnects well inside the grace.
        let (c, c_write) = connect_as(&supervisor, "acp:1").await;
        // Phase 4: the timer expires with the reconnected owner live, so
        // it must leave the worker alone.
        tokio::time::pause();
        tokio::time::advance(OWNED_WORKER_DISCONNECT_GRACE + Duration::from_secs(1)).await;
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(
            resident.owner_cleanup.lock().unwrap().is_none(),
            "the expiry ran"
        );
        assert!(
            supervisor.registry.get("w-owned").await.is_some(),
            "the reconnecting owner keeps its worker"
        );
        // Phase 5: the last connection closes with no timer pending, so a
        // fresh grace runs: the worker keeps running a grace-minus-a-
        // second past the disconnect, then stops.
        drop(c_write);
        c.await.expect("connection c's task").unwrap();
        tokio::time::advance(OWNED_WORKER_DISCONNECT_GRACE.saturating_sub(Duration::from_secs(1)))
            .await;
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(
            supervisor.registry.get("w-owned").await.is_some(),
            "the worker keeps running inside the grace"
        );
        tokio::time::advance(Duration::from_secs(2)).await;
        let stopped = tokio::time::timeout(Duration::from_secs(5), async {
            while supervisor.registry.get("w-owned").await.is_some() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(stopped.is_ok(), "the owned worker was never stopped");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pipelined_client_commands_reach_worker_in_wire_order_without_blocking_abort() {
        let dir = tempfile::TempDir::new().unwrap();
        let supervisor = Arc::new(
            Supervisor::new(SupervisorOptions {
                socket_path: dir.path().join("daemon.sock"),
                agent_dir: dir.path().join("agent"),
            })
            .expect("supervisor"),
        );
        let descriptor: pa_types::daemon::DaemonWorkerDescriptor = serde_json::from_value(json!({
            "version": 2,
            "workerId": "w-ordered",
            "pid": 0,
            "socketPath": "/tmp/none.sock",
            "recoveryJournalPath": "/tmp/none.jsonl",
            "supervisorSocketPath": "/tmp/none.sock",
            "authenticationToken": "test",
            "rootActiveSessionId": "w-ordered",
            "createdAt": "2026-09-26T00:00:00Z",
            "updatedAt": "2026-09-26T00:00:00Z",
            "lifecycle": "ready",
            "createCommand": {},
            "consecutiveFailures": 0,
        }))
        .expect("descriptor");
        let resident = crate::registry::ResidentWorker::new(
            "w-ordered".to_string(),
            descriptor,
            dir.path().join("w-ordered.descriptor.json"),
        );
        let (cmd_tx, mut cmd_rx) =
            tokio::sync::mpsc::channel(crate::backpressure::WORKER_INFLIGHT_CAPACITY);
        resident
            .install_command_channel(resident.begin_connection(), cmd_tx)
            .await;
        supervisor.registry.insert(Arc::clone(&resident)).await;
        resident.transition(crate::registry::WorkerTransition::SessionReady);

        let (server_side, client_side) = tokio::net::UnixStream::pair().expect("socket pair");
        let connection = {
            let supervisor = Arc::clone(&supervisor);
            let stream: Box<dyn TransportStream> = Box::new(server_side);
            tokio::spawn(async move { supervisor.handle_client(stream).await })
        };
        let (client_read, mut client_write) = client_side.into_split();
        let mut client = BufReader::new(client_read);
        let mut hello = String::new();
        client.read_line(&mut hello).await.expect("hello line");

        let mut batch = String::new();
        for index in 0..20 {
            let frame = json!({
                "type": "command",
                "id": format!("p-{index}"),
                "protocol": {
                    "name": "prime-agent.daemon",
                    "version": pa_types::daemon::DAEMON_PROTOCOL_VERSION,
                },
                "command": {
                    "type": "prompt",
                    "activeSessionId": "w-ordered",
                    "message": format!("msg-{index:02}"),
                },
            });
            batch.push_str(&frame.to_string());
            batch.push('\n');
        }
        for (id, command) in [
            (
                "wait-turn",
                json!({
                    "type": "prompt_and_wait",
                    "activeSessionId": "w-ordered",
                    "message": "slow-turn",
                }),
            ),
            (
                "abort-turn",
                json!({
                    "type": "abort",
                    "activeSessionId": "w-ordered",
                }),
            ),
        ] {
            let frame = json!({
                "type": "command",
                "id": id,
                "protocol": {
                    "name": "prime-agent.daemon",
                    "version": pa_types::daemon::DAEMON_PROTOCOL_VERSION,
                },
                "command": command,
            });
            batch.push_str(&frame.to_string());
            batch.push('\n');
        }
        client_write
            .write_all(batch.as_bytes())
            .await
            .expect("write pipelined batch");
        client_write.flush().await.expect("flush batch");

        let mut observed = Vec::new();
        for _ in 0..22 {
            let request = tokio::time::timeout(Duration::from_secs(5), cmd_rx.recv())
                .await
                .expect("worker request before timeout")
                .expect("worker channel open");
            observed.push((
                request.command_type.clone(),
                request
                    .payload
                    .get("message")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            ));
            if let Some(committed) = request.committed {
                let _ = committed.send(());
            }
        }

        for (index, (cmd_type, message)) in observed.iter().take(20).enumerate() {
            assert_eq!(cmd_type, "prompt");
            assert_eq!(
                message.as_deref(),
                Some(format!("msg-{index:02}").as_str()),
                "pipelined prompts must reach the worker in exact wire order: {observed:?}"
            );
        }
        assert_eq!(observed[20].0, "prompt_and_wait");
        assert_eq!(observed[20].1.as_deref(), Some("slow-turn"));
        assert_eq!(
            observed[21].0, "abort",
            "abort must reach the worker strictly after prompt_and_wait without waiting for its reply"
        );

        connection.abort();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pipelined_client_ids_and_parse_errors_stay_attributed_and_non_stalling() {
        let dir = tempfile::TempDir::new().unwrap();
        let supervisor = Arc::new(
            Supervisor::new(SupervisorOptions {
                socket_path: dir.path().join("daemon.sock"),
                agent_dir: dir.path().join("agent"),
            })
            .expect("supervisor"),
        );
        let descriptor: pa_types::daemon::DaemonWorkerDescriptor = serde_json::from_value(json!({
            "version": 2,
            "workerId": "w-attr",
            "pid": 0,
            "socketPath": "/tmp/none.sock",
            "recoveryJournalPath": "/tmp/none.jsonl",
            "supervisorSocketPath": "/tmp/none.sock",
            "authenticationToken": "test",
            "rootActiveSessionId": "w-attr",
            "createdAt": "2026-09-26T00:00:00Z",
            "updatedAt": "2026-09-26T00:00:00Z",
            "lifecycle": "ready",
            "createCommand": {},
            "consecutiveFailures": 0,
        }))
        .expect("descriptor");
        let resident = crate::registry::ResidentWorker::new(
            "w-attr".to_string(),
            descriptor,
            dir.path().join("w-attr.descriptor.json"),
        );
        let (cmd_tx, mut cmd_rx) =
            tokio::sync::mpsc::channel(crate::backpressure::WORKER_INFLIGHT_CAPACITY);
        resident
            .install_command_channel(resident.begin_connection(), cmd_tx)
            .await;
        supervisor.registry.insert(Arc::clone(&resident)).await;
        resident.transition(crate::registry::WorkerTransition::SessionReady);

        let (server_side, client_side) = tokio::net::UnixStream::pair().expect("socket pair");
        let connection = {
            let supervisor = Arc::clone(&supervisor);
            let stream: Box<dyn TransportStream> = Box::new(server_side);
            tokio::spawn(async move { supervisor.handle_client(stream).await })
        };
        let (client_read, mut client_write) = client_side.into_split();
        let mut client = BufReader::new(client_read);
        let mut hello = String::new();
        client.read_line(&mut hello).await.expect("hello line");

        let mut batch = String::new();
        batch.push_str("{not valid json\n");
        for (id, client_id, msg) in [
            ("c-a", Some("client-A"), "from-A"),
            ("c-b", Some("client-B"), "from-B"),
            ("c-inherit", None, "from-B-inherited"),
        ] {
            let mut frame = json!({
                "type": "command",
                "id": id,
                "protocol": {
                    "name": "prime-agent.daemon",
                    "version": pa_types::daemon::DAEMON_PROTOCOL_VERSION,
                },
                "command": {
                    "type": "prompt",
                    "activeSessionId": "w-attr",
                    "message": msg,
                },
            });
            if let Some(cid) = client_id {
                frame["clientId"] = json!(cid);
            }
            batch.push_str(&frame.to_string());
            batch.push('\n');
        }
        client_write
            .write_all(batch.as_bytes())
            .await
            .expect("write batch");
        client_write.flush().await.expect("flush batch");

        let mut err_line = String::new();
        tokio::time::timeout(Duration::from_secs(5), client.read_line(&mut err_line))
            .await
            .expect("parse error reply before timeout")
            .expect("read parse error");
        let err_val: Value = serde_json::from_str(&err_line).expect("json error reply");
        assert_eq!(err_val["success"], false);

        let mut seen = Vec::new();
        for _ in 0..3 {
            let req = tokio::time::timeout(Duration::from_secs(5), cmd_rx.recv())
                .await
                .expect("worker req before timeout")
                .expect("worker channel open");
            seen.push((
                req.payload["clientId"].as_str().map(str::to_string),
                req.payload["message"].as_str().map(str::to_string),
            ));
            if let Some(committed) = req.committed {
                let _ = committed.send(());
            }
        }
        assert_eq!(
            seen,
            vec![
                (Some("client-A".to_string()), Some("from-A".to_string())),
                (Some("client-B".to_string()), Some("from-B".to_string())),
                (
                    Some("client-B".to_string()),
                    Some("from-B-inherited".to_string())
                ),
            ],
            "pipelined commands must preserve each envelope's resolved clientId"
        );
        connection.abort();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancel_prompt_admission_is_not_blocked_by_pending_session_order() {
        let dir = tempfile::TempDir::new().unwrap();
        let supervisor = Arc::new(
            Supervisor::new(SupervisorOptions {
                socket_path: dir.path().join("daemon.sock"),
                agent_dir: dir.path().join("agent"),
            })
            .expect("supervisor"),
        );
        let descriptor: pa_types::daemon::DaemonWorkerDescriptor = serde_json::from_value(json!({
            "version": 2,
            "workerId": "w-booting",
            "pid": 0,
            "socketPath": "/tmp/none.sock",
            "recoveryJournalPath": "/tmp/none.jsonl",
            "supervisorSocketPath": "/tmp/none.sock",
            "authenticationToken": "test",
            "rootActiveSessionId": "w-booting",
            "createdAt": "2026-09-26T00:00:00Z",
            "updatedAt": "2026-09-26T00:00:00Z",
            "lifecycle": "ready",
            "createCommand": {},
            "consecutiveFailures": 0,
        }))
        .expect("descriptor");
        let resident = crate::registry::ResidentWorker::new(
            "w-booting".to_string(),
            descriptor,
            dir.path().join("w-booting.descriptor.json"),
        );
        let (cmd_tx, mut cmd_rx) =
            tokio::sync::mpsc::channel(crate::backpressure::WORKER_INFLIGHT_CAPACITY);
        resident
            .install_command_channel(resident.begin_connection(), cmd_tx)
            .await;
        supervisor.registry.insert(Arc::clone(&resident)).await;
        resident.transition(crate::registry::WorkerTransition::SessionReady);

        let (server_side, client_side) = tokio::net::UnixStream::pair().expect("socket pair");
        let connection = {
            let supervisor = Arc::clone(&supervisor);
            let stream: Box<dyn TransportStream> = Box::new(server_side);
            tokio::spawn(async move { supervisor.handle_client(stream).await })
        };
        let (client_read, mut client_write) = client_side.into_split();
        let mut client = BufReader::new(client_read);
        let mut hello = String::new();
        client.read_line(&mut hello).await.expect("hello line");

        let prompt_frame = json!({
            "type": "command",
            "id": "p-blocked",
            "protocol": {
                "name": "prime-agent.daemon",
                "version": pa_types::daemon::DAEMON_PROTOCOL_VERSION,
            },
            "command": {
                "type": "prompt_and_wait",
                "activeSessionId": "w-booting",
                "message": "pending",
                "admissionId": "adm-cancel-me",
            },
        });
        client_write
            .write_all(format!("{prompt_frame}\n").as_bytes())
            .await
            .expect("write prompt");
        client_write.flush().await.expect("flush prompt");

        // Wait until `p-blocked` is bound and reaches `cmd_rx`, and keep its
        // `committed` ack unfulfilled so it still holds `enqueue_done`.
        let held_prompt = tokio::time::timeout(Duration::from_secs(3), cmd_rx.recv())
            .await
            .expect("prompt reaches worker channel")
            .expect("worker channel open");
        assert_eq!(held_prompt.command_type, "prompt_and_wait");

        let cancel_frame = json!({
            "type": "command",
            "id": "c-now",
            "protocol": {
                "name": "prime-agent.daemon",
                "version": pa_types::daemon::DAEMON_PROTOCOL_VERSION,
            },
            "command": {
                "type": "cancel_prompt_admission",
                "activeSessionId": "w-booting",
                "admissionId": "adm-cancel-me",
                "cancelOwned": true,
            },
        });
        client_write
            .write_all(format!("{cancel_frame}\n").as_bytes())
            .await
            .expect("write cancel");
        client_write.flush().await.expect("flush cancel");

        let cancel_req = tokio::time::timeout(Duration::from_secs(3), cmd_rx.recv())
            .await
            .expect("cancel_prompt_admission must bypass pending session_order")
            .expect("worker channel open");
        assert_eq!(cancel_req.command_type, "cancel_prompt_admission");
        if let Some(reply) = resident.pending.lock().await.remove(&cancel_req.request_id) {
            let _ = reply.send(crate::registry::WorkerReply::Typed(response_success(
                None,
                "cancel_prompt_admission",
                Some(json!({ "status": "owned" })),
            )));
        }

        let mut reply_line = String::new();
        tokio::time::timeout(Duration::from_secs(3), client.read_line(&mut reply_line))
            .await
            .expect("cancel_prompt_admission reply before timeout")
            .expect("read cancel reply");
        let reply: Value = serde_json::from_str(&reply_line).expect("json reply");
        assert_eq!(reply["id"], "c-now");
        assert_eq!(reply["success"], true);
        drop(held_prompt);
        connection.abort();
    }

    #[test]
    fn session_order_prunes_completed_entries_and_keeps_pending_tails() {
        let mut map = std::collections::HashMap::new();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
        drop(done_tx);
        let (_pending_tx, pending_rx) = tokio::sync::oneshot::channel::<()>();
        map.insert("done-session".to_string(), done_rx);
        map.insert("live-session".to_string(), pending_rx);
        prune_completed_session_orders(&mut map);
        assert!(!map.contains_key("done-session"));
        assert!(map.contains_key("live-session"));
    }

    #[test]
    fn supervisor_only_catalog_commands_do_not_enter_session_order() {
        let parse = |cmd: Value| {
            parse_supervisor_command_line(
                &json!({
                    "type": "command",
                    "id": "t-1",
                    "protocol": {
                        "name": "prime-agent.daemon",
                        "version": pa_types::daemon::DAEMON_PROTOCOL_VERSION,
                    },
                    "command": cmd,
                })
                .to_string(),
            )
            .expect("valid command")
            .command
        };
        assert!(!participates_in_session_order(&parse(json!({
            "type": "list_saved_sessions",
            "activeSessionId": "sess-1",
        }))));
        assert!(!participates_in_session_order(&parse(json!({
            "type": "cancel_prompt_admission",
            "activeSessionId": "sess-1",
            "admissionId": "adm-1",
        }))));
        assert!(!participates_in_session_order(&parse(json!({
            "type": "get_direct_worker_transport",
            "activeSessionId": "sess-1",
        }))));
        assert!(!participates_in_session_order(&parse(json!({
            "type": "factory_activity",
            "activeSessionId": "sess-1",
            "action": "overview",
        }))));
        assert!(participates_in_session_order(&parse(json!({
            "type": "attach",
            "activeSessionId": "sess-1",
        }))));
        assert!(participates_in_session_order(&parse(json!({
            "type": "detach",
            "activeSessionId": "sess-1",
        }))));
        assert!(participates_in_session_order(&parse(json!({
            "type": "acquire_session_input_pause",
            "activeSessionId": "sess-1",
            "leaseKey": "k",
        }))));
        assert!(participates_in_session_order(&parse(json!({
            "type": "abort",
            "activeSessionId": "sess-1",
        }))));
        for worker_routed in [
            json!({ "type": "cron_add", "activeSessionId": "sess-1", "prompt": "hi", "schedule": "every 5m" }),
            json!({ "type": "heartbeat_set", "activeSessionId": "sess-1", "prompt": "hi", "schedule": "every 5m" }),
            json!({ "type": "heartbeat_manage", "activeSessionId": "sess-1", "jobId": "j1", "action": "pause" }),
            json!({ "type": "rename_saved_session", "activeSessionId": "sess-1", "sessionPath": "/tmp/s.jsonl", "name": "n" }),
            json!({ "type": "delete_saved_session", "activeSessionId": "sess-1", "sessionPath": "/tmp/s.jsonl" }),
            json!({ "type": "cron_list", "activeSessionId": "sess-1" }),
            json!({ "type": "heartbeats_list", "activeSessionId": "sess-1" }),
            json!({ "type": "cron_cancel", "activeSessionId": "sess-1", "jobId": "j1" }),
        ] {
            assert!(
                participates_in_session_order(&parse(worker_routed.clone())),
                "session-scoped worker route must stay ordered: {worker_routed}"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn attach_releases_session_order_barrier_on_write_commit_before_worker_reply() {
        let dir = tempfile::TempDir::new().unwrap();
        let supervisor = Arc::new(
            Supervisor::new(SupervisorOptions {
                socket_path: dir.path().join("daemon.sock"),
                agent_dir: dir.path().join("agent"),
            })
            .expect("supervisor"),
        );
        let descriptor: pa_types::daemon::DaemonWorkerDescriptor = serde_json::from_value(json!({
            "version": 2,
            "workerId": "w-wedged",
            "pid": 0,
            "socketPath": "/tmp/none.sock",
            "recoveryJournalPath": "/tmp/none.jsonl",
            "supervisorSocketPath": "/tmp/none.sock",
            "authenticationToken": "test",
            "rootActiveSessionId": "w-wedged",
            "createdAt": "2026-09-26T00:00:00Z",
            "updatedAt": "2026-09-26T00:00:00Z",
            "lifecycle": "ready",
            "createCommand": {},
            "consecutiveFailures": 0,
        }))
        .expect("descriptor");
        let resident = crate::registry::ResidentWorker::new(
            "w-wedged".to_string(),
            descriptor,
            dir.path().join("w-wedged.descriptor.json"),
        );
        let (cmd_tx, mut cmd_rx) =
            tokio::sync::mpsc::channel(crate::backpressure::WORKER_INFLIGHT_CAPACITY);
        resident
            .install_command_channel(resident.begin_connection(), cmd_tx)
            .await;
        supervisor.registry.insert(Arc::clone(&resident)).await;
        resident.transition(crate::registry::WorkerTransition::SessionReady);

        let (server_side, client_side) = tokio::net::UnixStream::pair().expect("socket pair");
        let connection = {
            let supervisor = Arc::clone(&supervisor);
            let stream: Box<dyn TransportStream> = Box::new(server_side);
            tokio::spawn(async move { supervisor.handle_client(stream).await })
        };
        let (client_read, mut client_write) = client_side.into_split();
        let mut client = BufReader::new(client_read);
        let mut hello = String::new();
        client.read_line(&mut hello).await.expect("hello line");

        let send_cmd = |id: &str, cmd: Value| {
            format!(
                "{}\n",
                json!({
                    "type": "command",
                    "id": id,
                    "protocol": {
                        "name": "prime-agent.daemon",
                        "version": pa_types::daemon::DAEMON_PROTOCOL_VERSION,
                    },
                    "command": cmd,
                })
            )
        };
        let batch = format!(
            "{}{}",
            send_cmd(
                "a-1",
                json!({ "type": "attach", "activeSessionId": "w-wedged" })
            ),
            send_cmd(
                "ab-1",
                json!({ "type": "abort", "activeSessionId": "w-wedged" })
            ),
        );
        client_write
            .write_all(batch.as_bytes())
            .await
            .expect("write");
        client_write.flush().await.expect("flush");

        // Worker receives `attach`, acknowledges wire commit (`committed`),
        // and deliberately does NOT reply yet (simulating a wedged worker).
        let attach_req = tokio::time::timeout(Duration::from_secs(3), cmd_rx.recv())
            .await
            .expect("attach reaches worker")
            .expect("channel open");
        assert_eq!(attach_req.command_type, "attach");
        if let Some(committed) = attach_req.committed {
            let _ = committed.send(());
        }

        // `abort` must arrive immediately without waiting for `attach`'s reply.
        let abort_req = tokio::time::timeout(Duration::from_secs(3), cmd_rx.recv())
            .await
            .expect("abort must not block on attach reply")
            .expect("channel open");
        assert_eq!(abort_req.command_type, "abort");

        connection.abort();
    }

    #[test]
    fn spawn_open_failure_surfaces_the_underlying_os_error_cause() {
        let dir = tempfile::tempdir().expect("temp dir");
        let agent_dir = dir.path().join("agent");
        let path = crate::worker_stderr::log_path(&agent_dir, "a");
        std::fs::create_dir_all(&path).expect("create the log path as a directory");
        let error = crate::worker_stderr::open_for_spawn(&path)
            .expect_err("opening a directory as a log fails");
        let cause = error.root_cause().to_string();
        assert!(!cause.is_empty(), "root cause io::Error must be non-empty");
        assert!(
            !error.to_string().contains(&cause),
            "plain Display omits the root cause, which is why create rejections render the full chain"
        );
        let (message, error_info) = format_create_rejection(&error);
        assert!(error_info.is_none());
        assert!(
            message.contains("open worker stderr log"),
            "keeps the open context: {message}"
        );
        assert!(
            message.contains(&cause),
            "surfaces the underlying OS error cause ({cause:?}): {message}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn client_connection_wakes_from_zero_dispatch_slots_without_events() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let supervisor = Arc::new(
            Supervisor::new(SupervisorOptions {
                socket_path: dir.path().join("daemon.sock"),
                agent_dir: dir.path().join("agent"),
            })
            .expect("supervisor"),
        );
        let dispatch_slots = Arc::new(tokio::sync::Semaphore::new(1));
        let slot_freed = Arc::new(tokio::sync::Notify::new());
        let held = DispatchSlotGuard::new(
            Arc::clone(&dispatch_slots)
                .try_acquire_owned()
                .expect("acquire the sole dispatch slot"),
            Arc::clone(&slot_freed),
        );
        assert_eq!(dispatch_slots.available_permits(), 0);

        let (server_side, client_side) = tokio::net::UnixStream::pair().expect("socket pair");
        let connection = {
            let supervisor = Arc::clone(&supervisor);
            let dispatch_slots = Arc::clone(&dispatch_slots);
            let slot_freed = Arc::clone(&slot_freed);
            let stream: Box<dyn TransportStream> = Box::new(server_side);
            tokio::spawn(async move {
                supervisor
                    .serve_client_with_slots(
                        stream,
                        "conn-wake".to_string(),
                        Arc::new(std::sync::Mutex::new("conn-wake".to_string())),
                        dispatch_slots,
                        slot_freed,
                    )
                    .await
            })
        };

        let (client_read, mut client_write) = client_side.into_split();
        let mut reader = BufReader::new(client_read);
        let mut hello = String::new();
        reader.read_line(&mut hello).await.expect("hello");

        let cmd = format!(
            "{}
",
            json!({
                "type": "command",
                "id": "wake-after-zero",
                "protocol": current_protocol_info(),
                "command": { "type": "list" },
            })
        );
        client_write.write_all(cmd.as_bytes()).await.expect("write");
        client_write.flush().await.expect("flush");

        // While all slots are occupied, the read arm stays disabled and no response arrives.
        let mut line = String::new();
        assert!(
            tokio::time::timeout(Duration::from_millis(50), reader.read_line(&mut line))
                .await
                .is_err(),
            "connection must not read while zero dispatch slots are free"
        );

        // Releasing the slot with zero events or queued responses must wake the loop.
        drop(held);
        let read = tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line))
            .await
            .expect("releasing a dispatch slot must wake the parked read loop")
            .expect("read response");
        assert!(read > 0);
        let response: Value = serde_json::from_str(line.trim()).expect("valid json");
        assert_eq!(response["id"], json!("wake-after-zero"));
        assert_eq!(response["success"], json!(true));
        connection.abort();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn client_connection_resumes_reading_after_dispatch_concurrency_saturation_without_events(
    ) {
        use std::fmt::Write as _;

        let dir = tempfile::TempDir::new().expect("temp dir");
        let supervisor = Arc::new(
            Supervisor::new(SupervisorOptions {
                socket_path: dir.path().join("daemon.sock"),
                agent_dir: dir.path().join("agent"),
            })
            .expect("supervisor"),
        );
        let (server_side, client_side) = tokio::net::UnixStream::pair().expect("socket pair");
        let connection = {
            let supervisor = Arc::clone(&supervisor);
            let stream: Box<dyn TransportStream> = Box::new(server_side);
            tokio::spawn(async move { supervisor.handle_client(stream).await })
        };

        let (client_read, mut client_write) = client_side.into_split();
        let mut reader = BufReader::new(client_read);
        let mut hello = String::new();
        reader.read_line(&mut hello).await.expect("hello");

        let total = crate::backpressure::CLIENT_DISPATCH_CONCURRENCY + 16;
        let mut batch = String::new();
        for index in 0..total {
            let _ = writeln!(
                batch,
                "{}",
                json!({
                    "type": "command",
                    "id": format!("sat-{index}"),
                    "protocol": current_protocol_info(),
                    "command": { "type": "list" },
                })
            );
        }
        let writer_task = tokio::spawn(async move {
            client_write
                .write_all(batch.as_bytes())
                .await
                .expect("write saturated batch");
            client_write.flush().await.expect("flush");
            client_write
        });

        let mut seen = std::collections::HashSet::with_capacity(total);
        for _ in 0..total {
            let mut line = String::new();
            let read = tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
                .await
                .expect("connection must not stall after saturating CLIENT_DISPATCH_CONCURRENCY")
                .expect("read response");
            assert!(read > 0, "connection closed after {} responses", seen.len());
            let response: Value = serde_json::from_str(line.trim()).expect("valid response json");
            assert_eq!(response["success"], json!(true), "unexpected: {response}");
            if let Some(id) = response.get("id").and_then(Value::as_str) {
                seen.insert(id.to_string());
            }
        }
        assert_eq!(seen.len(), total, "every pipelined command must answer");
        let _client_write = writer_task.await.expect("writer task");
        connection.abort();
    }
}
