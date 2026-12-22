//! The daemon-attached ACP transport: the same ACP JSON-RPC surface served
//! over a daemon session (TS
//! `runAcpModeWithConnection(DaemonAgentConnection)`).
//!
//! Startup creates and attaches the daemon session the CLI session flags
//! select. `session/new` binds it, admits its MCP servers through the
//! `replace_acp_mcp_servers` wire command, and every prompt runs
//! `prompt_and_wait` while the streamed session events fan out as ACP
//! updates. The turn settlement (response boundary, completion envelope
//! with the live outstanding-subagent count, terminal frame after the RLM
//! family settles, stop reason) mirrors the TS captures, and the stop
//! sequence cancels the outstanding children (TS #1612).
//! The daemon worker's `goal_update` session events surface through the
//! wire mapping (`wire_events.rs`), and the autonomous accounting rides the
//! `wait_for_headless_completion` response into the completion envelope
//! and the stop reason (TS `waitForHeadlessCompletion` + `acpStopReason`).
//!
//! The model and effort pickers (TS #2455) ride the worker's own wire
//! commands: `get_connection_state` for the live model/level,
//! `get_available_models` for discovery, `set_model` /
//! `set_thinking_level` for the applied selection.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use pa_types::daemon::{
    DaemonCommand, DaemonCommandEnvelope, DaemonCommandFrameType, DaemonProtocolInfo,
    DaemonResponse, DaemonSessionLifecycle, DAEMON_PROTOCOL_NAME, DAEMON_PROTOCOL_VERSION,
};
use serde_json::{json, Map, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot, Mutex};

use super::jsonrpc::{self, Incoming};
use super::meta::{self, PrimeAgentEventPhase, PrimeAgentOutcome, PrimeAgentSessionMeta};
use super::producer::{self, UpdateProducer};
use super::types;
use super::wire_config::{
    context_window_from_state, fetch_available_models, fetch_connection_state,
    handle_set_config_option, picker_options_from_state, refresh_wire_config, HostedConfig,
};
use super::wire_events::{self, WireMappingState};

/// Response timeout for session-scoped commands.
const REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// One frame the link's reader classified, in wire order.
enum ReadFrame {
    Response(DaemonResponse),
    Frame(LinkFrame),
}

/// A frame for the link's consumer (responses go to their waiters).
pub(crate) enum LinkFrame {
    Event(Value),
    /// The daemon-global heartbeat-catalog broadcast the supervisor
    /// re-broadcasts to every client (`heartbeats_changed`).
    HeartbeatsChanged,
    /// A worker re-host moved an attached session to a new active id
    /// (`session_binding`).
    SessionBinding(Value),
}

/// A client connection to the supervisor socket: JSONL command envelopes
/// out, responses matched by id, session events forwarded raw.
pub(crate) struct DaemonLink {
    writer: mpsc::UnboundedSender<String>,
    pending: Arc<std::sync::Mutex<HashMap<String, oneshot::Sender<DaemonResponse>>>>,
    /// Set once the frame channel ends (the socket closed and every
    /// frame the reader read is delivered): every new request fails
    /// fast instead of waiting for a response no one will send.
    closed: Arc<std::sync::atomic::AtomicBool>,
    frames: Mutex<mpsc::UnboundedReceiver<ReadFrame>>,
    protocol_version: u64,
    /// The daemon hello's advertised server capabilities: the gate for
    /// capability-scoped worker commands.
    server_capabilities: Vec<String>,
    next_request_id: std::sync::atomic::AtomicU64,
    /// The mode name that prefixes request and client ids (`acp`, `a2a`).
    label: &'static str,
}

impl DaemonLink {
    pub(crate) async fn connect(socket_path: &Path, label: &'static str) -> anyhow::Result<Self> {
        let stream = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            pa_types::platform::transport::connect_transport(socket_path),
        )
        .await
        .map_err(|_| anyhow::anyhow!("timed out connecting to the daemon socket"))??;
        let (reader_half, writer_half) = stream.split();
        let (line_tx, mut line_rx) = mpsc::unbounded_channel::<String>();
        let (frame_tx, frame_rx) = mpsc::unbounded_channel::<ReadFrame>();
        let (hello_tx, hello_rx) = oneshot::channel::<Value>();
        let pending: Arc<std::sync::Mutex<HashMap<String, oneshot::Sender<DaemonResponse>>>> =
            Arc::new(std::sync::Mutex::new(HashMap::new()));
        let closed: Arc<std::sync::atomic::AtomicBool> =
            Arc::new(std::sync::atomic::AtomicBool::new(false));

        tokio::spawn(async move {
            let mut writer = writer_half;
            while let Some(line) = line_rx.recv().await {
                let mut payload = line.into_bytes();
                payload.push(b'\n');
                if writer.write_all(&payload).await.is_err() {
                    break;
                }
            }
            let _ = writer.shutdown().await;
        });
        // The reader only classifies frames; the consumer loop below owns
        // the ordering, so a turn's chunks always precede its boundary
        // frames.
        tokio::spawn(async move {
            let mut reader = BufReader::new(reader_half);
            let mut line = String::new();
            let mut hello_tx = Some(hello_tx);
            loop {
                line.clear();
                match reader.read_line(&mut line).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
                let Ok(value) = serde_json::from_str::<Value>(line.trim()) else {
                    continue;
                };
                match value
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                {
                    "daemon_hello" => {
                        if let Some(tx) = hello_tx.take() {
                            let _ = tx.send(value);
                        }
                    }
                    "response" => {
                        let Ok(response) = serde_json::from_value::<DaemonResponse>(value.clone())
                        else {
                            continue;
                        };
                        let _ = frame_tx.send(ReadFrame::Response(response));
                    }
                    "session_event" => {
                        let _ = frame_tx.send(ReadFrame::Frame(LinkFrame::Event(value)));
                    }
                    "heartbeats_changed" => {
                        let _ = frame_tx.send(ReadFrame::Frame(LinkFrame::HeartbeatsChanged));
                    }
                    "session_binding" => {
                        let _ = frame_tx.send(ReadFrame::Frame(LinkFrame::SessionBinding(value)));
                    }
                    _ => {}
                }
            }
        });

        let hello = tokio::time::timeout(std::time::Duration::from_secs(3), hello_rx)
            .await
            .map_err(|_| anyhow::anyhow!("the daemon did not send its handshake"))?
            .map_err(|_| anyhow::anyhow!("the daemon connection closed before the handshake"))?;
        let protocol = hello
            .get("protocol")
            .cloned()
            .and_then(|p| serde_json::from_value::<DaemonProtocolInfo>(p).ok())
            .unwrap_or(DaemonProtocolInfo {
                name: DAEMON_PROTOCOL_NAME.to_string(),
                version: DAEMON_PROTOCOL_VERSION,
            });
        let version = protocol.version.min(DAEMON_PROTOCOL_VERSION);
        let server_capabilities = hello
            .get("serverCapabilities")
            .and_then(Value::as_array)
            .map(|capabilities| {
                capabilities
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect::<Vec<String>>()
            })
            .unwrap_or_default();
        Ok(DaemonLink {
            writer: line_tx,
            pending,
            closed,
            frames: Mutex::new(frame_rx),
            protocol_version: version,
            server_capabilities,
            next_request_id: std::sync::atomic::AtomicU64::new(0),
            label,
        })
    }

    /// The next event or broadcast frame, in wire order. Responses are
    /// handed to their waiters on the way, so every event the daemon sent
    /// before a response is returned before that response resolves. `None`
    /// once the socket closed: the pending requests fail and later requests
    /// fail fast. One consumer task calls this.
    pub(crate) async fn next_frame(&self) -> Option<LinkFrame> {
        let mut frames = self.frames.lock().await;
        loop {
            match frames.recv().await {
                Some(ReadFrame::Response(response)) => {
                    let id = response.id.clone().unwrap_or_default();
                    if let Some(tx) = self.pending.lock().unwrap().remove(&id) {
                        let _ = tx.send(response);
                    }
                }
                Some(ReadFrame::Frame(frame)) => return Some(frame),
                None => {
                    // The flag goes up before the clear; `dispatch` covers
                    // the race.
                    self.closed.store(true, std::sync::atomic::Ordering::SeqCst);
                    self.pending.lock().unwrap().clear();
                    return None;
                }
            }
        }
    }

    /// Send one command envelope and wait for the matching response
    /// under the session-scoped response timeout.
    pub(crate) async fn request(&self, command: DaemonCommand) -> anyhow::Result<DaemonResponse> {
        self.exchange(command, Some(REQUEST_TIMEOUT)).await
    }

    /// Whether the linked daemon advertised `capability` in its hello: the
    /// gate for capability-scoped worker commands.
    pub(crate) fn supports_server_capability(&self, capability: &str) -> bool {
        self.server_capabilities
            .iter()
            .any(|entry| entry == capability)
    }

    pub(crate) async fn request_ok(&self, command: DaemonCommand) -> anyhow::Result<()> {
        let response = self.request(command).await?;
        if !response.success {
            anyhow::bail!(response
                .error
                .unwrap_or_else(|| "unknown error".to_string()));
        }
        Ok(())
    }

    /// Send one command envelope with no fixed cap: the response or the
    /// link close ends the wait (turn-long commands — declared
    /// divergence, TS caps them at 24 h; the link-close signal is the
    /// liveness bound here, not a timer).
    async fn request_until_close(&self, command: DaemonCommand) -> anyhow::Result<DaemonResponse> {
        self.exchange(command, None).await
    }

    /// One exchange: send the envelope, then wait for the answer.
    async fn exchange(
        &self,
        command: DaemonCommand,
        timeout: Option<std::time::Duration>,
    ) -> anyhow::Result<DaemonResponse> {
        let (id, rx) = self.dispatch(command)?;
        match timeout {
            Some(timeout) => tokio::time::timeout(timeout, rx).await.map_err(|_| {
                self.pending.lock().unwrap().remove(&id);
                anyhow::anyhow!("timed out waiting for the daemon response")
            })?,
            None => rx.await,
        }
        .map_err(|_| anyhow::anyhow!("the daemon connection closed mid-request"))
    }

    /// Register the response slot and queue the envelope on the writer,
    /// synchronously: commands dispatched one after another reach the
    /// socket in that order. The receiver answers once the response
    /// arrives; it fails when the link closes first.
    pub(crate) fn dispatch(
        &self,
        command: DaemonCommand,
    ) -> anyhow::Result<(String, oneshot::Receiver<DaemonResponse>)> {
        use std::sync::atomic::Ordering;
        let id = format!(
            "{}-{}",
            self.label,
            self.next_request_id.fetch_add(1, Ordering::SeqCst) + 1
        );
        let envelope = DaemonCommandEnvelope {
            frame_type: DaemonCommandFrameType::Command,
            id: id.clone(),
            protocol: DaemonProtocolInfo {
                name: DAEMON_PROTOCOL_NAME.to_string(),
                version: self.protocol_version,
            },
            client_id: Some(format!("{}:{}", self.label, std::process::id())),
            command,
        };
        let line = serde_json::to_string(&envelope)?;
        let (tx, rx) = oneshot::channel::<DaemonResponse>();
        self.pending.lock().unwrap().insert(id.clone(), tx);
        // A request that races the close loses either way: the flag
        // fails it here, or the pending clear already dropped its
        // sender. The flag is stored before the clear, so no request
        // parks unnoticed.
        if self.closed.load(Ordering::SeqCst) {
            self.pending.lock().unwrap().remove(&id);
            anyhow::bail!("the daemon connection is closed");
        }
        if self.writer.send(line).is_err() {
            // A closed writer leaves the pending slot behind otherwise; a
            // link that never answers again would grow one entry per
            // request.
            self.pending.lock().unwrap().remove(&id);
            anyhow::bail!("the daemon connection is closed");
        }
        Ok((id, rx))
    }
}

#[derive(Clone)]
pub struct DaemonAcpOptions {
    pub socket_path: PathBuf,
    pub actual_cwd: PathBuf,
    pub product_version: String,
    /// The startup `create` built from the CLI session flags.
    pub create: DaemonCommand,
    pub wait_for_background_jobs: bool,
}

/// The daemon session this connection is bound to: the startup create's,
/// or the saved session a `session/load` opened. Every `session/new`
/// binds it.
#[derive(Clone, Default)]
pub(crate) struct DaemonBinding {
    pub(crate) active_session_id: String,
    /// The durable prime-agent session id, which is also the ACP session id.
    pub(crate) session_id: String,
    /// The session's working directory: MCP stdio servers start in it and
    /// the cwd-mismatch meta reports it.
    pub(crate) cwd: PathBuf,
    /// The create's `client_owned` lifecycle (`--no-session`): the
    /// session ends with the connection.
    pub(crate) client_owned: bool,
    pub(crate) mcp_owner_id: String,
}

/// The hosted daemon session: the ACP identity, the daemon routing id,
/// the update producer, and the stop state.
pub(crate) struct HostedSession {
    pub(crate) acp_session_id: String,
    pub(crate) daemon_active_session_id: String,
    pub(crate) producer: Arc<UpdateProducer>,
    pub(crate) config: Arc<HostedConfig>,
    cancelling: bool,
    stop_failure: Option<String>,
    input_pause_key: Option<String>,
    input_pause_id: Option<String>,
    cancel_task: Option<tokio::sync::watch::Receiver<bool>>,
    /// The running prompt turn; one at a time. A cancelled turn keeps
    /// the slot until its cancel stop finishes.
    turn: Option<ActiveTurn>,
    /// The newest assistant stop reason observed on the event stream,
    /// cleared when a prompt turn is admitted so a turn never reads a
    /// previous turn's stop reason (read after the settlement for the
    /// stop-reason response).
    assistant_stop_reason: Option<pa_types::ai::StopReason>,
    /// Aggregated token usage across assistant model calls in the running
    /// prompt turn, cleared at `admit_prompt` so model-less turns emit `None`.
    turn_usage: Option<types::AcpUsage>,
    /// The event mapping state lives and dies with the session, like TS.
    mapping: WireMappingState,
    observed_children: std::collections::HashSet<String>,
    /// The injected steering messages by `messageId`, with their text. The
    /// lock is held across a steering request, so one session's steering
    /// requests run one at a time.
    steering: Arc<Mutex<HashMap<String, String>>>,
    pub(crate) wait_for_background_jobs: bool,
}

struct ActiveTurn {
    /// TS `admissionId`; the stop sequence cancels the admission by it.
    admission_id: String,
    /// TS the per-turn `AbortController`.
    cancelled: bool,
    wait_for_background_jobs: bool,
}

/// The ACP transport state: one hosted session at most.
#[derive(Default)]
pub(crate) struct DaemonAcpState {
    pub(crate) binding: DaemonBinding,
    pub(crate) session: Option<HostedSession>,
    pub(crate) session_new_in_flight: bool,
    /// Live `activeSessionId` of an in-flight `session/load` candidate attached
    /// before `session` and `binding` switch over, so worker re-hosts during
    /// `fetch_history` and `admit_session` still rebind and re-attach it.
    pub(crate) pending_load_active_session_id: Option<String>,
    /// In-flight re-host `attach` completion watches keyed by replacement
    /// `activeSessionId` so requests targeting that worker wait for
    /// subscription before sending commands like `PromptAndWait`.
    pub(crate) pending_rehost_attach: HashMap<String, tokio::sync::watch::Receiver<bool>>,
    pub(crate) session_close_done: Option<tokio::sync::watch::Receiver<bool>>,
    pub(crate) closed_input_pause_id: Option<String>,
    pub(crate) closed_input_pause_key: Option<String>,
    pub(crate) mcp_server_names: Vec<String>,
    pub(crate) default_wait_for_background_jobs: bool,
}

/// Serve the daemon-attached ACP mode until stdin closes. The caller
/// guarantees the socket answers (the composition spawns a supervisor
/// when none is listening).
///
/// # Errors
///
/// Returns an error, before any ACP frame is written, when the daemon
/// socket connect, the startup create, or its attach fails; a daemon that
/// drops mid-session fails the hosted session's requests instead, exactly
/// like the TS daemon connection.
///
/// # Panics
///
/// The frame-consumer task panics when the link's pending-response map
/// lock is poisoned (a holder panicked while holding it).
pub async fn run_daemon_attached_acp_mode(options: DaemonAcpOptions) -> anyhow::Result<i32> {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let writer = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(frame) = rx.recv().await {
            let Ok(mut line) = serde_json::to_string(&frame) else {
                continue;
            };
            line.push('\n');
            if stdout.write_all(line.as_bytes()).await.is_err() {
                break;
            }
            if stdout.flush().await.is_err() {
                break;
            }
        }
    });

    let link = Arc::new(DaemonLink::connect(&options.socket_path, "acp").await?);
    let state = Arc::new(Mutex::new(DaemonAcpState {
        default_wait_for_background_jobs: options.wait_for_background_jobs,
        ..DaemonAcpState::default()
    }));

    {
        let link = Arc::clone(&link);
        let state = Arc::clone(&state);
        tokio::spawn(async move {
            while let Some(frame) = link.next_frame().await {
                match frame {
                    LinkFrame::Event(frame) => {
                        handle_session_event_frame(&link, &state, &frame).await;
                    }
                    LinkFrame::SessionBinding(frame) => {
                        let previous_active_session_id = frame
                            .get("previousActiveSessionId")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        let active_session_id = frame
                            .get("activeSessionId")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        handle_session_binding_frame(
                            &link,
                            &state,
                            previous_active_session_id,
                            active_session_id,
                        )
                        .await;
                    }
                    // Heartbeats are connection-scoped, not session events,
                    // so the consumer maps the broadcast directly instead of
                    // `wire_updates`: TS publishes the change at origin turn 0
                    // even while a prompt runs.
                    LinkFrame::HeartbeatsChanged => {
                        let guard = state.lock().await;
                        if let Some(current) = guard.session.as_ref() {
                            let _ = current
                                .producer
                                .publish(
                                    &types::AcpSessionUpdate::SessionInfoUpdate {
                                        meta: meta::prime_agent_meta(&PrimeAgentSessionMeta {
                                            heartbeats_changed: Some(true),
                                            ..Default::default()
                                        }),
                                    },
                                    0,
                                    PrimeAgentEventPhase::Event,
                                    None,
                                )
                                .await;
                        }
                    }
                }
            }
        });
    }
    bind_daemon_session(&link, &state, &options).await?;

    // Only the prompt handlers stay owned: EOF aborts them (TS aborts the
    // controller and exits), so the process never waits on a prompt still
    // settling its subagents. The other handlers spawn detached: a close
    // in flight at EOF finishes — its `tx` clone holds `writer.await` — so
    // its session still stops and releases its servers.
    let mut handlers = tokio::task::JoinSet::new();
    let mut stdin = BufReader::new(tokio::io::stdin());
    let mut input_line = String::new();
    loop {
        input_line.clear();
        tokio::select! {
            biased;
            () = tx.closed() => break,
            read = stdin.read_line(&mut input_line) => match read {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
        if input_line.trim().is_empty() {
            continue;
        }
        let incoming = match jsonrpc::parse_line(&input_line) {
            Ok(incoming) => incoming,
            Err(error_response) => {
                let _ = tx.send(error_response);
                continue;
            }
        };
        // Handlers run concurrently (like the TS acp agent's request
        // handling): a prompt turn may span minutes, and `session/cancel`
        // must reach the daemon while it is in flight. The state machine
        // (one hosted session, one in-flight close) keeps the concurrency
        // bounded. Prompt admission and cancel marking run here, in frame
        // order (TS runs a request's synchronous prefix before the next
        // frame's handler).
        match frame_order_prefix(&incoming, &state).await {
            FrameOrder::Spawn => {
                // `session/new` and `session/load` settle before the next
                // frame is read, so EOF's teardown always sees the session
                // and binding they install.
                if matches!(&incoming, Incoming::Request { method, .. } if method == "session/new" || method == "session/load")
                {
                    let options_tx = tx.clone();
                    handle_incoming(incoming, &link, &state, &options, options_tx).await;
                } else {
                    let link = Arc::clone(&link);
                    let state = Arc::clone(&state);
                    let options = options.clone();
                    let options_tx = tx.clone();
                    tokio::spawn(async move {
                        handle_incoming(incoming, &link, &state, &options, options_tx).await;
                    });
                }
            }
            FrameOrder::AdmitPrompt {
                id,
                params,
                admission_id,
            } => {
                let link = Arc::clone(&link);
                let state = Arc::clone(&state);
                let options_tx = tx.clone();
                handlers.spawn(async move {
                    handle_session_prompt(id, params, admission_id, &link, &state, options_tx)
                        .await;
                });
            }
            // A refused prompt or close answers from the prefix; the
            // running turn is untouched.
            FrameOrder::Refused { id, message } => {
                let _ = tx.send(super::internal_error(&id, &message));
            }
            FrameOrder::Close { id, params, done } => {
                let link = Arc::clone(&link);
                let state = Arc::clone(&state);
                let options_tx = tx.clone();
                let owner_id = state.lock().await.binding.mcp_owner_id.clone();
                tokio::spawn(async move {
                    handle_session_close(id, params, &link, &state, options_tx, done, owner_id)
                        .await;
                });
            }
            FrameOrder::Cancel(order) => {
                let link = Arc::clone(&link);
                let state = Arc::clone(&state);
                tokio::spawn(async move {
                    let mut order = order;
                    loop {
                        order = match order {
                            CancelOrder::None => return,
                            CancelOrder::Armed(stop) => {
                                run_cancel_stop(stop, &link, &state).await;
                                return;
                            }
                            CancelOrder::WaitForClose { session_id } => {
                                wait_for_session_close(&state).await;
                                cancel_order(&json!({ "sessionId": session_id }), &state).await
                            }
                            CancelOrder::IdleBackgroundCell { daemon_session_id } => {
                                run_background_cell_abort(daemon_session_id, &link).await;
                                return;
                            }
                        };
                    }
                });
            }
        }
        // Reap finished prompt handlers.
        while handlers.try_join_next().is_some() {}
    }

    handlers.shutdown().await;
    // A close frame is reserved synchronously but its stop runs detached.
    // Let it finish before EOF teardown takes the hosted session away.
    wait_for_session_close(&state).await;
    let binding = state.lock().await.binding.clone();
    teardown(&link, &state, &binding).await;
    drop(tx);
    let _ = writer.await;
    Ok(0)
}

/// Process one `session_event` frame from the daemon link: drop stale
/// `activeSessionId` frames, stamp updates with the active prompt turn (`0`
/// once a turn has settled), and refresh picker config options when
/// model/thinking state changes.
async fn handle_session_event_frame(
    link: &Arc<DaemonLink>,
    state: &Arc<Mutex<DaemonAcpState>>,
    frame: &Value,
) {
    let frame_session_id = frame.get("activeSessionId").and_then(Value::as_str);
    let event = frame.get("event").cloned().unwrap_or(Value::Null);
    // The refresh triggers: runs or explicit switches that can change the
    // model or clamp a thinking level. Captured under the guard, spawned once
    // released.
    let mut refresh: Option<(Arc<HostedConfig>, Arc<UpdateProducer>, String)> = None;
    {
        let mut guard = state.lock().await;
        let Some(current) = guard.session.as_mut() else {
            return;
        };
        if let Some(frame_session_id) = frame_session_id {
            if frame_session_id != current.daemon_active_session_id {
                return;
            }
        }
        if let Some(stop) = wire_events::assistant_stop(&event) {
            current.assistant_stop_reason = stop.stop_reason;
        }
        if let Some(call_usage) = wire_events::assistant_usage(&event) {
            current
                .turn_usage
                .get_or_insert_with(types::AcpUsage::default)
                .add(&call_usage);
        }
        if event.get("type").and_then(Value::as_str) == Some("rlm_child_update") {
            if let Some(id) = event
                .get("child")
                .and_then(|child| child.get("id"))
                .and_then(Value::as_str)
            {
                current.observed_children.insert(id.to_string());
            }
        }
        current.mapping.set_context_window(
            current
                .config
                .context_window
                .load(std::sync::atomic::Ordering::Relaxed),
        );
        let turn_id = current.producer.active_prompt_turn().await;
        for update in wire_events::wire_updates(&event, &mut current.mapping) {
            let _ = current
                .producer
                .publish(&update, turn_id, PrimeAgentEventPhase::Event, None)
                .await;
        }
        if matches!(
            event.get("type").and_then(Value::as_str),
            Some(
                "agent_end"
                    | "auto_retry_start"
                    | "auto_retry_end"
                    | "thinking_level_changed"
                    | "thinking_level_change"
                    | "model_change"
            )
        ) {
            refresh = Some((
                Arc::clone(&current.config),
                Arc::clone(&current.producer),
                current.daemon_active_session_id.clone(),
            ));
        }
    }
    if let Some((config, producer, daemon_session_id)) = refresh {
        let link = Arc::clone(link);
        tokio::spawn(async move {
            let _guard = config.queue.lock().await;
            // The background trigger drops refresh
            // failures (TS `.catch(() => undefined)`).
            let _ = refresh_wire_config(&link, &daemon_session_id, &config, &producer).await;
        });
    }
}

/// Apply one `session_binding` supersede frame from the supervisor when a
/// worker re-hosts this session: update the bound, pending-load, or hosted
/// `activeSessionId`, register a completion watch for callers targeting the
/// replacement worker, and re-attach on a spawned task so the frame consumer
/// remains free to resolve the `attach` response.
async fn handle_session_binding_frame(
    link: &Arc<DaemonLink>,
    state: &Arc<Mutex<DaemonAcpState>>,
    previous_active_session_id: &str,
    active_session_id: &str,
) -> bool {
    if previous_active_session_id.is_empty()
        || active_session_id.is_empty()
        || previous_active_session_id == active_session_id
    {
        return false;
    }
    let attach_tx = {
        let mut guard = state.lock().await;
        let mut rebound = false;
        if guard.binding.active_session_id == previous_active_session_id {
            guard.binding.active_session_id = active_session_id.to_string();
            rebound = true;
        }
        if guard.pending_load_active_session_id.as_deref() == Some(previous_active_session_id) {
            guard.pending_load_active_session_id = Some(active_session_id.to_string());
            rebound = true;
        }
        if let Some(hosted) = guard.session.as_mut() {
            if hosted.daemon_active_session_id == previous_active_session_id {
                hosted.daemon_active_session_id = active_session_id.to_string();
                rebound = true;
            }
        }
        if rebound {
            let (tx, rx) = tokio::sync::watch::channel(false);
            guard
                .pending_rehost_attach
                .insert(active_session_id.to_string(), rx);
            Some(tx)
        } else {
            None
        }
    };
    if let Some(attach_tx) = attach_tx {
        let link = Arc::clone(link);
        let state = Arc::clone(state);
        let target = active_session_id.to_string();
        tokio::spawn(async move {
            let _ = attach_daemon_session(&link, &target).await;
            let mut guard = state.lock().await;
            let _ = attach_tx.send(true);
            if guard
                .pending_rehost_attach
                .get(&target)
                .is_some_and(|rx| *rx.borrow())
            {
                guard.pending_rehost_attach.remove(&target);
            }
        });
        return true;
    }
    false
}

/// Resolve a caller-selected live daemon `activeSessionId` (plus any caller
/// payload) under `state`, looping while a re-host `attach` for that ID is in
/// flight so prompt, steering, admission, and failed-load cleanup all share
/// one settled-worker wait loop.
pub(super) async fn resolve_attached_daemon_session<T>(
    state: &Arc<Mutex<DaemonAcpState>>,
    mut select: impl FnMut(&mut DaemonAcpState) -> Option<(String, T)>,
) -> Option<(String, T)> {
    loop {
        let (resolved, pending) = {
            let mut guard = state.lock().await;
            match select(&mut guard) {
                None => return None,
                Some((id, value)) => {
                    let pending = guard
                        .pending_rehost_attach
                        .get(&id)
                        .filter(|rx| !*rx.borrow())
                        .cloned();
                    ((id, value), pending)
                }
            }
        };
        let Some(mut rx) = pending else {
            return Some(resolved);
        };
        let _ = rx.wait_for(|done| *done).await;
    }
}

/// Resolve the connection's live `activeSessionId` once any in-flight re-host
/// `attach` (including chained supersedes) has finished.
async fn live_attached_daemon_session_id(
    state: &Arc<Mutex<DaemonAcpState>>,
    binding: &DaemonBinding,
) -> String {
    resolve_attached_daemon_session(state, |guard| {
        let id = if let Some(hosted) = guard.session.as_ref() {
            hosted.daemon_active_session_id.clone()
        } else if !guard.binding.active_session_id.is_empty() {
            guard.binding.active_session_id.clone()
        } else {
            binding.active_session_id.clone()
        };
        Some((id, ()))
    })
    .await
    .map_or_else(|| binding.active_session_id.clone(), |(id, ())| id)
}

/// The connection's live daemon `activeSessionId`, reflecting any worker
/// re-host since startup.
async fn active_daemon_session_id(
    state: &Arc<Mutex<DaemonAcpState>>,
    binding: &DaemonBinding,
) -> String {
    let guard = state.lock().await;
    if let Some(hosted) = guard.session.as_ref() {
        return hosted.daemon_active_session_id.clone();
    }
    if !guard.binding.active_session_id.is_empty() {
        return guard.binding.active_session_id.clone();
    }
    binding.active_session_id.clone()
}

/// The live `activeSessionId` for a session currently in `admit_session`:
/// tracks `pending_load_active_session_id` for a rebinding `session/load` and
/// `guard.binding.active_session_id` for `session/new`.
async fn admission_target_session_id(
    state: &Arc<Mutex<DaemonAcpState>>,
    binding: &DaemonBinding,
    rebind: bool,
) -> String {
    let guard = state.lock().await;
    if rebind {
        if let Some(id) = guard.pending_load_active_session_id.as_ref() {
            return id.clone();
        }
    }
    if let Some(hosted) = guard.session.as_ref() {
        return hosted.daemon_active_session_id.clone();
    }
    if !rebind && !guard.binding.active_session_id.is_empty() {
        return guard.binding.active_session_id.clone();
    }
    binding.active_session_id.clone()
}

/// Create and attach the startup daemon session (TS main.ts, before the
/// ACP connection serves). A failed attach releases the created session
/// the way EOF does.
async fn bind_daemon_session(
    link: &Arc<DaemonLink>,
    state: &Arc<Mutex<DaemonAcpState>>,
    options: &DaemonAcpOptions,
) -> anyhow::Result<()> {
    let client_owned = matches!(
        options.create,
        DaemonCommand::Create {
            lifecycle: Some(DaemonSessionLifecycle::ClientOwned),
            ..
        }
    );
    let summary = create_daemon_session(link, options.create.clone()).await?;
    let binding = DaemonBinding {
        active_session_id: summary_str(&summary, "activeSessionId"),
        session_id: summary_str(&summary, "sessionId"),
        cwd: options.actual_cwd.clone(),
        client_owned,
        mcp_owner_id: uuid::Uuid::new_v4().to_string(),
    };
    state.lock().await.binding = binding.clone();
    if let Err(error) = attach_daemon_session(link, &binding.active_session_id).await {
        teardown(link, state, &binding).await;
        return Err(error);
    }
    Ok(())
}

pub(crate) fn summary_str(summary: &Value, key: &str) -> String {
    summary
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

/// Send one `create` and return the session summary it answers.
pub(crate) async fn create_daemon_session(
    link: &Arc<DaemonLink>,
    create: DaemonCommand,
) -> anyhow::Result<Value> {
    let created = link.request(create).await?;
    if !created.success {
        anyhow::bail!(created.error.unwrap_or_else(|| "unknown error".to_string()));
    }
    Ok(created.data.unwrap_or(Value::Null))
}

pub(crate) async fn attach_daemon_session(
    link: &Arc<DaemonLink>,
    active_session_id: &str,
) -> anyhow::Result<()> {
    link.request_ok(DaemonCommand::Attach {
        id: None,
        active_session_id: active_session_id.to_string(),
        client_id: None,
        capabilities: None,
        resume_cursor: None,
        telemetry_disabled: None,
        recovery_config: None,
        env: None,
        launch_env: None,
        rest: Map::default(),
    })
    .await
}

enum FrameOrder {
    Spawn,
    AdmitPrompt {
        id: Value,
        params: Value,
        admission_id: String,
    },
    Refused {
        id: Value,
        message: String,
    },
    Close {
        id: Value,
        params: Value,
        done: tokio::sync::watch::Sender<bool>,
    },
    Cancel(CancelOrder),
}

enum CancelOrder {
    None,
    Armed(CancelStop),
    WaitForClose {
        session_id: String,
    },
    /// A local prompt and a stop failure are both absent: the session reads
    /// idle, but a parked backgrounded cell can still hold the kernel.
    IdleBackgroundCell {
        daemon_session_id: String,
    },
}

struct CancelStop {
    acp_session_id: String,
    daemon_session_id: String,
    admission_id: Option<String>,
    stop_background_bash: bool,
    done: tokio::sync::watch::Sender<bool>,
}

/// Prompt admission and cancel marking, in the client's frame order.
async fn frame_order_prefix(incoming: &Incoming, state: &Arc<Mutex<DaemonAcpState>>) -> FrameOrder {
    match incoming {
        Incoming::Request { id, method, params } if method == "session/prompt" => {
            match admit_prompt(params, state).await {
                Ok(admission_id) => FrameOrder::AdmitPrompt {
                    id: id.clone(),
                    params: params.clone(),
                    admission_id,
                },
                Err(message) => FrameOrder::Refused {
                    id: id.clone(),
                    message,
                },
            }
        }
        Incoming::Request { id, method, params } if method == "session/close" => {
            let session_id = params
                .get("sessionId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let (done_tx, done_rx) = tokio::sync::watch::channel(false);
            let mut guard = state.lock().await;
            if guard
                .session
                .as_ref()
                .is_none_or(|hosted| hosted.acp_session_id != session_id)
            {
                return FrameOrder::Refused {
                    id: id.clone(),
                    message: format!("Unknown ACP session: {session_id}"),
                };
            }
            if guard.session_close_done.is_some() {
                return FrameOrder::Refused {
                    id: id.clone(),
                    message: format!("ACP session is already closing: {session_id}"),
                };
            }
            guard.session_close_done = Some(done_rx);
            FrameOrder::Close {
                id: id.clone(),
                params: params.clone(),
                done: done_tx,
            }
        }
        Incoming::Notification { method, params } if method == "session/cancel" => {
            FrameOrder::Cancel(cancel_order(params, state).await)
        }
        _ => FrameOrder::Spawn,
    }
}

/// Reserve the turn slot for one prompt. `Err` is the refusal message,
/// checked in TS order: unknown session, closing, cancelling, stop
/// failure, turn running.
async fn admit_prompt(
    params: &Value,
    state: &Arc<Mutex<DaemonAcpState>>,
) -> Result<String, String> {
    let session_id = params
        .get("sessionId")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let mut guard = state.lock().await;
    let session_closing = guard.session_close_done.is_some();
    let Some(hosted) = guard
        .session
        .as_mut()
        .filter(|hosted| hosted.acp_session_id == session_id)
    else {
        return Err(format!("Unknown ACP session: {session_id}"));
    };
    if session_closing {
        return Err(format!("ACP session is closing: {session_id}"));
    }
    if hosted.cancelling {
        return Err(format!("ACP session is cancelling: {session_id}"));
    }
    if let Some(stop_failure) = hosted.stop_failure.as_ref() {
        return Err(format!("ACP session stop failed: {stop_failure}"));
    }
    if hosted.turn.is_some() {
        return Err("A prompt turn is already running for this ACP session".to_string());
    }
    let admission_id = format!("prompt-admission:{}", uuid::Uuid::new_v4());
    // Stop reason and token usage are per-turn: a turn that runs no model
    // call (a slash command) must not inherit the previous turn's values.
    hosted.assistant_stop_reason = None;
    hosted.turn_usage = None;
    let prompt_wait_for_bg = types::PromptParams::parse(params)
        .wait_for_background_jobs
        .unwrap_or(hosted.wait_for_background_jobs);
    hosted.turn = Some(ActiveTurn {
        admission_id: admission_id.clone(),
        cancelled: false,
        wait_for_background_jobs: prompt_wait_for_bg,
    });
    Ok(admission_id)
}

async fn cancel_order(params: &Value, state: &Arc<Mutex<DaemonAcpState>>) -> CancelOrder {
    let Some(session_id) = params.get("sessionId").and_then(Value::as_str) else {
        return CancelOrder::None;
    };
    let steering = {
        let guard = state.lock().await;
        if guard.session_close_done.is_some() {
            return CancelOrder::WaitForClose {
                session_id: session_id.to_string(),
            };
        }
        guard
            .session
            .as_ref()
            .filter(|hosted| hosted.acp_session_id == session_id)
            .map(|hosted| Arc::clone(&hosted.steering))
    };
    let Some(steering) = steering else {
        return CancelOrder::None;
    };
    // Serialize cancel admission with steering. A cancel must not mark the
    // turn between a steer's admission check and its worker receipt.
    let _steering = steering.lock().await;
    let mut guard = state.lock().await;
    if guard.session_close_done.is_some() {
        return CancelOrder::WaitForClose {
            session_id: session_id.to_string(),
        };
    }
    arm_cancel_locked(session_id, &mut guard)
}

fn arm_cancel_locked(session_id: &str, guard: &mut DaemonAcpState) -> CancelOrder {
    let Some(hosted) = guard
        .session
        .as_mut()
        .filter(|hosted| hosted.acp_session_id == session_id)
    else {
        return CancelOrder::None;
    };
    if hosted.cancelling {
        return CancelOrder::None;
    }
    let (admission_id, stop_background_bash) = match hosted.turn.as_mut() {
        Some(turn) => {
            turn.cancelled = true;
            (
                Some(turn.admission_id.clone()),
                turn.wait_for_background_jobs,
            )
        }
        // The otherwise-idle cancel still reaches a parked backgrounded
        // cell: the scoped abort stops it without the queue mutation a bare
        // abort would perform.
        None if hosted.stop_failure.is_none() => {
            return CancelOrder::IdleBackgroundCell {
                daemon_session_id: hosted.daemon_active_session_id.clone(),
            }
        }
        None => (None, hosted.wait_for_background_jobs),
    };
    let (done_tx, done_rx) = tokio::sync::watch::channel(false);
    hosted.cancel_task = Some(done_rx);
    hosted.cancelling = true;
    CancelOrder::Armed(CancelStop {
        acp_session_id: hosted.acp_session_id.clone(),
        daemon_session_id: hosted.daemon_active_session_id.clone(),
        admission_id,
        stop_background_bash,
        done: done_tx,
    })
}

/// The otherwise-idle cancel's scoped abort: it reaches a parked
/// backgrounded cell without mutating the queues. A peer without the
/// capability keeps the old no-op. The supervisor's own hello is a
/// first-line filter only: its routing boundary refuses the scoped abort
/// for a serving worker that did not advertise the capability in its own
/// `worker_auth` (a mixed-version daemon may have adopted an older worker
/// that reads every abort as the full queue-suspending abort), and the
/// scoped request never falls back to a plain abort.
async fn run_background_cell_abort(daemon_session_id: String, link: &Arc<DaemonLink>) {
    if link.supports_server_capability("background_cell_abort") {
        let _ = link
            .request_ok(DaemonCommand::Abort {
                id: None,
                active_session_id: daemon_session_id,
                scope: Some("background_cell".to_string()),
                rest: Map::default(),
            })
            .await;
    }
}

async fn wait_for_session_close(state: &Arc<Mutex<DaemonAcpState>>) {
    let close_done = { state.lock().await.session_close_done.clone() };
    if let Some(mut done) = close_done {
        let _ = done.wait_for(|finished| *finished).await;
    }
}

async fn run_cancel_stop(
    stop: CancelStop,
    link: &Arc<DaemonLink>,
    state: &Arc<Mutex<DaemonAcpState>>,
) {
    let outcome = match acquire_stop_input_pause(link, state, &stop.acp_session_id).await {
        Ok(lease) => {
            match stop_session_work_with_background_bash(
                link,
                &stop.daemon_session_id,
                stop.admission_id.as_deref(),
                stop.stop_background_bash,
            )
            .await
            {
                Ok(()) => {
                    release_session_input_pause(link, &stop.daemon_session_id, &lease.pause_id)
                        .await
                        .map(|()| lease)
                }
                Err(error) => Err(error),
            }
        }
        Err(error) => Err(error),
    };
    {
        let mut guard = state.lock().await;
        let released_closed = matches!(
            &outcome,
            Ok(lease) if guard.closed_input_pause_id.as_deref() == Some(&lease.pause_id)
        );
        if let Some(hosted) = guard
            .session
            .as_mut()
            .filter(|hosted| hosted.acp_session_id == stop.acp_session_id)
        {
            hosted.cancelling = false;
            hosted.cancel_task = None;
            match &outcome {
                Ok(lease) => {
                    if hosted.input_pause_id.as_deref() == Some(&lease.pause_id) {
                        hosted.input_pause_id = None;
                    }
                    if hosted.input_pause_key.as_deref() == Some(&lease.lease_key) {
                        hosted.input_pause_key = None;
                    }
                    hosted.stop_failure = None;
                }
                Err(error) => hosted.stop_failure = Some(error.to_string()),
            }
        }
        if released_closed {
            guard.closed_input_pause_id = None;
            guard.closed_input_pause_key = None;
        }
    }
    let _ = stop.done.send(true);
}

/// TS `stopSessionWork`: abort the worker's running and queued work, stop
/// the owned admission (a prompt sent before the stop but committed after
/// the abort), wait the idle, then cancel the RLM children.
pub(crate) async fn stop_session_work(
    link: &Arc<DaemonLink>,
    daemon_session_id: &str,
    admission_id: Option<&str>,
) -> anyhow::Result<()> {
    stop_session_work_with_background_bash(link, daemon_session_id, admission_id, false).await
}

pub(crate) async fn stop_session_work_with_background_bash(
    link: &Arc<DaemonLink>,
    daemon_session_id: &str,
    admission_id: Option<&str>,
    stop_background_bash: bool,
) -> anyhow::Result<()> {
    link.request_ok(DaemonCommand::AbortAndClearQueue {
        id: None,
        active_session_id: daemon_session_id.to_string(),
        rest: Map::default(),
    })
    .await?;
    if let Some(admission_id) = admission_id {
        cancel_owned_admission(link, daemon_session_id, admission_id).await;
    }
    link.request_ok(DaemonCommand::WaitForIdle {
        id: None,
        active_session_id: daemon_session_id.to_string(),
        wait_for_rlm_quiescence: None,
        timeout_ms: None,
        rest: Map::default(),
    })
    .await?;
    // The scoped awaited-bash abort runs AFTER the idle wait: while the
    // turn was still running, a cell could degrade another `await bash()`
    // after the abort enumerated the marked handles, so the later abort
    // and idle wait would miss (and never kill) the straggler. Idle, no
    // cell can mark new handles, so the enumeration sees every one. A
    // peer without the capability keeps the old stop (its barrier never
    // waits for awaited bash handles).
    if link.supports_server_capability("awaited_bash_abort") {
        let mut rest = Map::default();
        if stop_background_bash {
            rest.insert("waitForBackgroundJobs".to_string(), json!(true));
        }
        let _ = link
            .request_ok(DaemonCommand::Abort {
                id: None,
                active_session_id: daemon_session_id.to_string(),
                scope: Some("awaited_bash".to_string()),
                rest,
            })
            .await;
    }
    // A parked auto-backgrounded cell outlives the queue clear, and the
    // prompt settlement's headless barrier holds for it: the scoped abort
    // stops the cell so the cancelled prompt's turn settles with the stop
    // instead of wedging on the cell's natural end. A peer without the
    // capability keeps the old stop (its barrier never waits for cells).
    run_background_cell_abort(daemon_session_id.to_string(), link).await;
    cancel_outstanding_rlm_children(link, daemon_session_id).await
}

/// TS `cancelOutstandingRlmChildren`: cancel every roster row, no status
/// filter — a row already settling keeps its own settle, and the cancels
/// run one after another (TS `Promise.allSettled` is the declared
/// divergence). A failed roster fetch or the first failed cancel fails the
/// stop; every row still gets its cancel.
async fn cancel_outstanding_rlm_children(
    link: &Arc<DaemonLink>,
    daemon_session_id: &str,
) -> anyhow::Result<()> {
    let children = fetch_rlm_children(link, daemon_session_id).await?;
    let mut failure = None;
    for child in children {
        let child_id = child
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if let Err(error) = link
            .request_ok(DaemonCommand::CancelRlmChild {
                id: None,
                active_session_id: daemon_session_id.to_string(),
                child_id,
                rest: Map::default(),
            })
            .await
        {
            failure.get_or_insert(error);
        }
    }
    failure.map_or(Ok(()), Err)
}

/// TS `cancel_prompt_admission` with `cancelOwned`: a committed prompt's
/// running turn aborts.
async fn cancel_owned_admission(
    link: &Arc<DaemonLink>,
    daemon_session_id: &str,
    admission_id: &str,
) {
    let _ = link
        .request(DaemonCommand::CancelPromptAdmission {
            id: None,
            active_session_id: daemon_session_id.to_string(),
            admission_id: admission_id.to_string(),
            cancel_owned: Some(true),
            rest: Map::default(),
        })
        .await;
}

struct InputPauseLease {
    pause_id: String,
    lease_key: String,
}

async fn acquire_stop_input_pause(
    link: &Arc<DaemonLink>,
    state: &Arc<Mutex<DaemonAcpState>>,
    acp_session_id: &str,
) -> anyhow::Result<InputPauseLease> {
    let (daemon_session_id, lease_key) = {
        let mut guard = state.lock().await;
        let Some(hosted) = guard
            .session
            .as_mut()
            .filter(|hosted| hosted.acp_session_id == acp_session_id)
        else {
            anyhow::bail!("Unknown ACP session: {acp_session_id}");
        };
        let lease_key = hosted
            .input_pause_key
            .clone()
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        hosted.input_pause_key = Some(lease_key.clone());
        (hosted.daemon_active_session_id.clone(), lease_key)
    };
    let pause_id = acquire_session_input_pause(link, &daemon_session_id, &lease_key).await?;
    {
        let mut guard = state.lock().await;
        if let Some(hosted) = guard
            .session
            .as_mut()
            .filter(|hosted| hosted.acp_session_id == acp_session_id)
        {
            hosted.input_pause_id = Some(pause_id.clone());
        }
    }
    Ok(InputPauseLease {
        pause_id,
        lease_key,
    })
}

/// Take a session input pause (queued input does not start turns while it
/// is held) and answer its pause id.
pub(crate) async fn acquire_session_input_pause(
    link: &Arc<DaemonLink>,
    daemon_session_id: &str,
    lease_key: &str,
) -> anyhow::Result<String> {
    let response = link
        .request(DaemonCommand::AcquireSessionInputPause {
            id: None,
            active_session_id: daemon_session_id.to_string(),
            lease_key: lease_key.to_string(),
            rest: Map::default(),
        })
        .await?;
    if !response.success {
        anyhow::bail!(response
            .error
            .unwrap_or_else(|| "unknown error".to_string()));
    }
    response
        .data
        .unwrap_or(Value::Null)
        .get("pauseId")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| anyhow::anyhow!("the daemon returned no session input pause id"))
}

pub(crate) async fn release_session_input_pause(
    link: &Arc<DaemonLink>,
    daemon_session_id: &str,
    pause_id: &str,
) -> anyhow::Result<()> {
    link.request_ok(DaemonCommand::ReleaseSessionInputPause {
        id: None,
        active_session_id: daemon_session_id.to_string(),
        pause_id: pause_id.to_string(),
        rest: Map::default(),
    })
    .await
}

/// One incoming ACP frame. Requests answer.
async fn handle_incoming(
    incoming: Incoming,
    link: &Arc<DaemonLink>,
    state: &Arc<Mutex<DaemonAcpState>>,
    options: &DaemonAcpOptions,
    tx: producer::FrameSink,
) {
    let Incoming::Request { id, method, params } = incoming else {
        return;
    };
    match method.as_str() {
        "initialize" => {
            handle_initialize(&id, &params, &options.product_version, &tx);
        }
        "session/new" => {
            handle_session_new(id, params, link, state, tx).await;
        }
        "session/load" => {
            super::sessions::handle_session_load(id, params, link, state, options, tx).await;
        }
        "session/list" => {
            super::sessions::handle_session_list(id, params, link, state, tx).await;
        }
        "session/set_config_option" => {
            handle_set_config_option(id, params, link, state, tx).await;
        }
        // The ACP SDKs send extension methods with a leading `_`.
        "_session/steering" => {
            handle_session_steering(id, params, link, state, tx).await;
        }
        "_session/rename" => {
            handle_session_rename(id, params, link, state, tx).await;
        }
        other => {
            let _ = tx.send(jsonrpc::error_response(
                &id,
                jsonrpc::METHOD_NOT_FOUND,
                &format!("\"Method not found\": {other}"),
                Some(&json!({ "method": other })),
            ));
        }
    }
}

fn handle_initialize(id: &Value, params: &Value, product_version: &str, tx: &producer::FrameSink) {
    if let Err(error_response) = validate_initialize(id, params) {
        let _ = tx.send(error_response);
        return;
    }
    let result =
        serde_json::to_value(types::initialize_result(product_version)).expect("serializes");
    let _ = tx.send(jsonrpc::response(id, &result));
}

/// The `initialize` schema check the TS SDK performs: the protocol version
/// must be a number. The error body mirrors the observed TS response.
fn validate_initialize(id: &Value, params: &Value) -> std::result::Result<(), Value> {
    let field_error = |received: &str| {
        jsonrpc::error_response(
            id,
            jsonrpc::INVALID_PARAMS,
            "Invalid params",
            Some(&json!({
                "_errors": [],
                "protocolVersion": {
                    "_errors": [format!("Invalid input: expected number, received {received}")]
                },
            })),
        )
    };
    match params.get("protocolVersion") {
        None => Err(field_error("undefined")),
        Some(value) if value.is_number() => Ok(()),
        Some(Value::String(_)) => Err(field_error("string")),
        Some(Value::Bool(_)) => Err(field_error("boolean")),
        Some(Value::Null) => Err(field_error("null")),
        Some(_) => Err(field_error("object")),
    }
}

/// Admit one session over the bound daemon session.
async fn handle_session_new(
    id: Value,
    params: Value,
    link: &Arc<DaemonLink>,
    state: &Arc<Mutex<DaemonAcpState>>,
    tx: producer::FrameSink,
) {
    if !reserve_session_slot(&id, state, &tx).await {
        return;
    }
    let params = types::NewSessionParams::parse(&params);
    let binding = state.lock().await.binding.clone();
    admit_session(id, params, binding, None, link, state, tx).await;
}

/// Reserve the connection's one session slot for a `session/new` or
/// `session/load`; a refused request is answered here.
pub(crate) async fn reserve_session_slot(
    id: &Value,
    state: &Arc<Mutex<DaemonAcpState>>,
    tx: &producer::FrameSink,
) -> bool {
    let mut guard = state.lock().await;
    if guard.session.is_some() || guard.session_new_in_flight || guard.session_close_done.is_some()
    {
        let _ = tx.send(super::internal_error(
            id,
            "prime-agent ACP mode hosts one session per connection; start another prime-agent process for a second session",
        ));
        return false;
    }
    guard.session_new_in_flight = true;
    true
}

/// Host `binding`'s daemon session as the ACP session and admit its MCP
/// servers through the wire command. The caller reserved the slot. A
/// `session/load` passes the stored conversation in `history`: it is
/// replayed before the response. When `binding` is not the bound daemon
/// session (a load that attached another one), the connection rebinds to
/// it only once the admission succeeded; a failed admission detaches it.
pub(crate) async fn admit_session(
    id: Value,
    params: types::NewSessionParams,
    binding: DaemonBinding,
    history: Option<Vec<Value>>,
    link: &Arc<DaemonLink>,
    state: &Arc<Mutex<DaemonAcpState>>,
    tx: producer::FrameSink,
) {
    let (bound, attached) = {
        let guard = state.lock().await;
        let is_rebind = history.is_some() && guard.pending_load_active_session_id.is_some();
        (
            guard.binding.clone(),
            is_rebind.then_some(binding.active_session_id.as_str()),
        )
    };
    // The pending clear targets the bound session, which the earlier
    // servers were installed on.
    if !state.lock().await.mcp_server_names.is_empty() {
        if let Err(error) =
            clear_connection_servers(link, &bound.active_session_id, &bound.mcp_owner_id, state)
                .await
        {
            let error_response = super::internal_error(&id, &error.to_string());
            fail_admission(link, state, attached, &tx, error_response).await;
            return;
        }
    }
    // MCP admission runs after the pending-clear retry: a rejected list
    // fails the request with the same error payloads.
    let resolved = match resolve_session_mcp_servers(&id, &params.mcp_servers, &binding.cwd) {
        Ok(resolved) => resolved,
        Err(error_response) => {
            fail_admission(link, state, attached, &tx, error_response).await;
            return;
        }
    };

    let acp_session_id = binding.session_id.clone();
    let producer = UpdateProducer::new(acp_session_id.clone(), tx.clone());
    // Neither picker fetch may fail the admission: discovery failures
    // catch to an empty list, a state fetch failure degrades to no
    // options.
    let fetch_target = admission_target_session_id(state, &binding, attached.is_some()).await;
    let (state_value, models) = (
        fetch_connection_state(link, &fetch_target).await,
        fetch_available_models(link, &fetch_target)
            .await
            .unwrap_or_default(),
    );
    let context_window = context_window_from_state(state_value.as_ref(), &models);
    let published = picker_options_from_state(state_value.as_ref(), &models);
    let config = Arc::new(HostedConfig {
        queue: tokio::sync::Mutex::new(()),
        published: tokio::sync::Mutex::new(published),
        models: tokio::sync::Mutex::new(models),
        context_window: std::sync::atomic::AtomicU64::new(context_window),
    });
    let mut mapping = WireMappingState::default();
    mapping.set_context_window(context_window);
    let mut hosted = HostedSession {
        acp_session_id: acp_session_id.clone(),
        daemon_active_session_id: binding.active_session_id.clone(),
        producer,
        config,
        cancelling: false,
        stop_failure: None,
        input_pause_key: None,
        input_pause_id: None,
        cancel_task: None,
        turn: None,
        assistant_stop_reason: None,
        turn_usage: None,
        mapping,
        observed_children: std::collections::HashSet::new(),
        steering: Arc::default(),
        wait_for_background_jobs: params
            .wait_for_background_jobs
            .unwrap_or(state.lock().await.default_wait_for_background_jobs),
    };
    // The ACP MCP servers ride the wire command, not a local manager.
    let replace_skipped = resolved.is_empty() && state.lock().await.mcp_server_names.is_empty();
    if !replace_skipped {
        // A failed response does not prove the worker rejected this list.
        // Keep the names until a clear is acknowledged, even if the
        // best-effort clear below also loses its acknowledgement.
        if !resolved.is_empty() {
            state.lock().await.mcp_server_names = resolved
                .iter()
                .map(pa_core::mcp::AcpMcpServerConfig::name)
                .map(str::to_string)
                .collect();
        }
        let mcp_target_session_id =
            admission_target_session_id(state, &binding, attached.is_some()).await;
        if let Err(error) = replace_connection_servers(
            link,
            &mcp_target_session_id,
            &binding.mcp_owner_id,
            &resolved,
        )
        .await
        {
            // The worker may have applied the list before this failed (a
            // lost acknowledgement); the clear is best-effort, like TS.
            let clear_target =
                admission_target_session_id(state, &binding, attached.is_some()).await;
            let _ =
                clear_connection_servers(link, &clear_target, &binding.mcp_owner_id, state).await;
            let error_response = super::internal_error(&id, &error.to_string());
            fail_admission(link, state, attached, &tx, error_response).await;
            return;
        }
        if resolved.is_empty() {
            state.lock().await.mcp_server_names.clear();
        }
    }

    let mut result = json!({ "configOptions": *hosted.config.published.lock().await });
    if history.is_none() {
        result["sessionId"] = json!(acp_session_id);
    }
    if let Some(requested) = params.cwd.as_deref().filter(|cwd| !cwd.is_empty()) {
        let actual = binding.cwd.display().to_string();
        if !super::same_cwd(Path::new(requested), &binding.cwd) {
            result["_meta"] = meta::prime_agent_meta(&PrimeAgentSessionMeta {
                cwd: Some(meta::PrimeAgentCwdMeta {
                    requested: requested.to_string(),
                    actual,
                }),
                ..Default::default()
            });
        }
    }
    // The replay is held first, so live updates queue behind it.
    for update in super::sessions::history_updates(
        history.as_deref().unwrap_or_default(),
        &mut hosted.mapping,
    ) {
        let _ = hosted
            .producer
            .publish(&update, 0, PrimeAgentEventPhase::Event, None)
            .await;
    }
    // Install the hosted session before the admission response leaves
    // (an immediate `session/set_config_option` must resolve against
    // it). For `session/new` the producer gate opens only after the
    // response is queued, so no held update can precede it.
    let producer = Arc::clone(&hosted.producer);
    // The pause the last close held belongs to the bound session; a
    // rebinding load releases it with that session instead.
    let inherited_pause = {
        let mut guard = state.lock().await;
        guard.session_new_in_flight = false;
        // Reconcile any worker re-host that updated `guard.binding` (for
        // `session/new`) or `guard.pending_load_active_session_id` (for a
        // rebinding `session/load`) while admission awaited wire fetches with
        // `guard.session == None`.
        if attached.is_none() {
            if !guard.binding.active_session_id.is_empty() {
                hosted
                    .daemon_active_session_id
                    .clone_from(&guard.binding.active_session_id);
            }
        } else if let Some(live_loaded_id) = guard.pending_load_active_session_id.take() {
            hosted.daemon_active_session_id = live_loaded_id;
        }
        if let Some(pause_id) = guard
            .closed_input_pause_id
            .clone()
            .filter(|_| attached.is_none())
        {
            hosted.input_pause_id = Some(pause_id);
            hosted.input_pause_key = guard.closed_input_pause_key.clone();
        }
        guard.session = Some(hosted);
        guard
            .closed_input_pause_id
            .clone()
            .zip(guard.closed_input_pause_key.clone())
            .filter(|_| attached.is_none())
    };
    let live_active_session_id = live_attached_daemon_session_id(state, &binding).await;
    let children = match fetch_rlm_children(link, &live_active_session_id).await {
        Ok(children) => children,
        Err(error) => {
            let clear_target = active_daemon_session_id(state, &binding).await;
            let _ =
                clear_connection_servers(link, &clear_target, &binding.mcp_owner_id, state).await;
            {
                let mut guard = state.lock().await;
                let latest = guard
                    .session
                    .take()
                    .map_or_else(|| clear_target.clone(), |s| s.daemon_active_session_id);
                if attached.is_some() {
                    guard.pending_load_active_session_id = Some(latest);
                }
            }
            let error_response = super::internal_error(&id, &error.to_string());
            fail_admission(
                link,
                state,
                attached.map(|_| clear_target.as_str()),
                &tx,
                error_response,
            )
            .await;
            return;
        }
    };
    if attached.is_some() {
        let current_bound = state.lock().await.binding.clone();
        if current_bound.session_id != binding.session_id
            && current_bound.active_session_id != live_active_session_id
        {
            leave_daemon_session(link, state, &current_bound).await;
        } else {
            // Same-session reload skips `leave_daemon_session` so we do not
            // detach or complete the reloaded worker, but any close-held input
            // pause must still be released before clearing bookkeeping. If
            // release fails, retain the pause ID/key and record `stop_failure`
            // on the hosted session (matching the `inherited_pause` path below).
            let closed_pause = {
                let guard = state.lock().await;
                guard
                    .closed_input_pause_id
                    .clone()
                    .map(|pause_id| (pause_id, guard.closed_input_pause_key.clone()))
            };
            if let Some((pause_id, lease_key)) = closed_pause {
                let target = active_daemon_session_id(state, &binding).await;
                let mut release_result =
                    release_session_input_pause(link, &target, &pause_id).await;
                if current_bound.active_session_id != target {
                    let prev_result = release_session_input_pause(
                        link,
                        &current_bound.active_session_id,
                        &pause_id,
                    )
                    .await;
                    // The close-held lease lives on one of the two workers; if
                    // either release acknowledges it, the pause is cleared.
                    release_result = release_result.or(prev_result);
                }
                let mut guard = state.lock().await;
                match release_result {
                    Ok(()) => {
                        if guard.closed_input_pause_id.as_deref() == Some(&pause_id) {
                            guard.closed_input_pause_id = None;
                            guard.closed_input_pause_key = None;
                        }
                    }
                    Err(error) => {
                        if let Some(hosted) = guard.session.as_mut().filter(|hosted| {
                            (hosted.input_pause_id.is_none()
                                && hosted.input_pause_key.is_none()
                                && hosted.stop_failure.is_none())
                                || hosted.input_pause_id.as_deref() == Some(&pause_id)
                        }) {
                            hosted.input_pause_id = Some(pause_id);
                            hosted.input_pause_key = lease_key;
                            hosted.stop_failure = Some(error.to_string());
                        }
                    }
                }
            }
        }
        let mut guard = state.lock().await;
        let mut rebound = binding.clone();
        if let Some(current) = guard.session.as_ref() {
            rebound
                .active_session_id
                .clone_from(&current.daemon_active_session_id);
        }
        guard.binding = rebound;
    }
    {
        let mut guard = state.lock().await;
        if let Some(current) = guard.session.as_mut() {
            for child in children {
                let id = child.get("id").and_then(Value::as_str).unwrap_or_default();
                if !current.observed_children.insert(id.to_string()) {
                    continue;
                }
                let event = json!({ "type": "rlm_child_update", "child": child });
                for update in wire_events::wire_updates(&event, &mut current.mapping) {
                    let _ = current
                        .producer
                        .publish(&update, 0, PrimeAgentEventPhase::Event, None)
                        .await;
                }
            }
        }
    }
    // Release any inherited close input pause BEFORE queueing the admission
    // response so the client's first `session/prompt` cannot race ahead of the
    // pause release.
    if let Some((pause_id, lease_key)) = inherited_pause {
        let daemon_session_id = active_daemon_session_id(state, &binding).await;
        match release_session_input_pause(link, &daemon_session_id, &pause_id).await {
            Ok(()) => {
                let mut guard = state.lock().await;
                if guard.closed_input_pause_id.as_deref() == Some(&pause_id) {
                    guard.closed_input_pause_id = None;
                    guard.closed_input_pause_key = None;
                }
                if let Some(hosted) = guard
                    .session
                    .as_mut()
                    .filter(|hosted| hosted.input_pause_id.as_deref() == Some(&pause_id))
                {
                    hosted.input_pause_id = None;
                    if hosted.input_pause_key.as_deref() == Some(&lease_key) {
                        hosted.input_pause_key = None;
                    }
                }
            }
            Err(error) => {
                if let Some(hosted) = state
                    .lock()
                    .await
                    .session
                    .as_mut()
                    .filter(|hosted| hosted.input_pause_id.as_deref() == Some(&pause_id))
                {
                    hosted.stop_failure = Some(error.to_string());
                }
            }
        }
    }
    // ACP `session/load` answers only after the whole history streamed.
    if history.is_some() {
        producer.commit_session_new_response().await;
    }
    let _ = tx.send(jsonrpc::response(&id, &result));
    producer.commit_session_new_response().await;
}

/// Answer a failed admission and free the slot. A load that attached
/// another daemon session detaches it, so the connection keeps its binding.
async fn fail_admission(
    link: &Arc<DaemonLink>,
    state: &Arc<Mutex<DaemonAcpState>>,
    attached: Option<&str>,
    tx: &producer::FrameSink,
    error_response: Value,
) {
    if let Some(active_session_id) = attached {
        super::sessions::cleanup_failed_pending_load(link, state, active_session_id, false).await;
    } else {
        state.lock().await.pending_load_active_session_id = None;
    }
    state.lock().await.session_new_in_flight = false;
    let _ = tx.send(error_response);
}

/// Leave the daemon session a successful `session/load` rebound away from:
/// release the pause its last close held, then end it (client-owned) or
/// detach it. Admission's pending clear already removed its MCP servers.
async fn leave_daemon_session(
    link: &Arc<DaemonLink>,
    state: &Arc<Mutex<DaemonAcpState>>,
    previous: &DaemonBinding,
) {
    let closed_pause = {
        let mut guard = state.lock().await;
        guard.closed_input_pause_key = None;
        guard.closed_input_pause_id.take()
    };
    if let Some(pause_id) = closed_pause {
        let _ = release_session_input_pause(link, &previous.active_session_id, &pause_id).await;
    }
    if previous.client_owned {
        let _ = link
            .request(DaemonCommand::CompleteOwnedSession {
                id: None,
                active_session_id: previous.active_session_id.clone(),
                rest: Map::default(),
            })
            .await;
    } else {
        detach_daemon_session(link, &previous.active_session_id).await;
    }
}

pub(crate) async fn detach_daemon_session(link: &Arc<DaemonLink>, active_session_id: &str) {
    let _ = link
        .request(DaemonCommand::Detach {
            id: None,
            active_session_id: Some(active_session_id.to_string()),
            rest: Map::default(),
        })
        .await;
}

/// Resolve and check a session's ACP MCP servers against its cwd; `Err` is
/// the request's error response.
pub(crate) fn resolve_session_mcp_servers(
    id: &Value,
    servers: &[Value],
    cwd: &Path,
) -> Result<Vec<pa_core::mcp::AcpMcpServerConfig>, Value> {
    let resolved = super::mcp::resolve_acp_mcp_servers(servers, cwd).map_err(|reason| {
        jsonrpc::error_response(
            id,
            jsonrpc::INVALID_PARAMS,
            "Invalid params",
            Some(&json!({ "reason": reason })),
        )
    })?;
    super::mcp::acp_mcp_tool_names(&resolved)
        .map_err(|details| super::internal_error(id, &details))?;
    Ok(resolved)
}

async fn replace_connection_servers(
    link: &Arc<DaemonLink>,
    daemon_session_id: &str,
    owner_id: &str,
    resolved: &[pa_core::mcp::AcpMcpServerConfig],
) -> anyhow::Result<()> {
    link.request_ok(DaemonCommand::ReplaceAcpMcpServers {
        id: None,
        active_session_id: daemon_session_id.to_string(),
        owner_id: owner_id.to_string(),
        servers: serde_json::to_value(resolved)?,
        rest: Map::default(),
    })
    .await
}

async fn clear_connection_servers(
    link: &Arc<DaemonLink>,
    daemon_session_id: &str,
    owner_id: &str,
    state: &Arc<Mutex<DaemonAcpState>>,
) -> anyhow::Result<()> {
    replace_connection_servers(link, daemon_session_id, owner_id, &[]).await?;
    state.lock().await.mcp_server_names.clear();
    Ok(())
}

/// `_session/rename`: rename the hosted daemon session.
async fn handle_session_rename(
    id: Value,
    params: Value,
    link: &Arc<DaemonLink>,
    state: &Arc<Mutex<DaemonAcpState>>,
    tx: producer::FrameSink,
) {
    let params = types::RenameSessionParams::parse(&params);
    let Some(title) = params
        .title
        .as_deref()
        .map(str::trim)
        .filter(|title| !title.is_empty())
        .map(str::to_string)
    else {
        let _ = tx.send(jsonrpc::error_response(
            &id,
            jsonrpc::INVALID_PARAMS,
            "Invalid params",
            Some(&json!({ "reason": "_session/rename requires a non-empty title" })),
        ));
        return;
    };
    let daemon_session_id = {
        let guard = state.lock().await;
        let session_closing = guard.session_close_done.is_some();
        match guard
            .session
            .as_ref()
            .filter(|hosted| hosted.acp_session_id == params.session_id)
        {
            Some(_) if session_closing => {
                let _ = tx.send(super::internal_error(
                    &id,
                    &format!("ACP session is closing: {}", params.session_id),
                ));
                return;
            }
            Some(hosted) => hosted.daemon_active_session_id.clone(),
            None => {
                let _ = tx.send(super::internal_error(
                    &id,
                    &format!("Unknown ACP session: {}", params.session_id),
                ));
                return;
            }
        }
    };
    if let Err(error) = link
        .request_ok(DaemonCommand::SetSessionName {
            id: None,
            active_session_id: daemon_session_id,
            name: title.clone(),
            worker_token: None,
            rest: Map::default(),
        })
        .await
    {
        let _ = tx.send(super::internal_error(&id, &error.to_string()));
        return;
    }
    let _ = tx.send(jsonrpc::response(&id, &json!({ "title": title })));
}

async fn handle_session_prompt(
    id: Value,
    params: Value,
    admission_id: String,
    link: &Arc<DaemonLink>,
    state: &Arc<Mutex<DaemonAcpState>>,
    tx: producer::FrameSink,
) {
    let reply = prompt_turn(id, params, &admission_id, link, state).await;
    release_turn_slot(state, &admission_id).await;
    let _ = tx.send(reply);
}

/// `_session/steering`: hand the text to the running prompt turn through the
/// worker's steering lane. The worker admits it only while that turn is busy
/// (`requireBusy`, checked under the lock that enqueues), and the turn's
/// final idle barrier drains the lane, so an injected message is consumed
/// before the prompt answers; with no running turn nothing is delivered.
async fn handle_session_steering(
    id: Value,
    params: Value,
    link: &Arc<DaemonLink>,
    state: &Arc<Mutex<DaemonAcpState>>,
    tx: producer::FrameSink,
) {
    let request = match types::SteeringParams::parse(&params) {
        Ok(request) => request,
        Err(reason) => {
            let _ = tx.send(invalid_params(&id, reason));
            return;
        }
    };
    let steering = state
        .lock()
        .await
        .session
        .as_ref()
        .filter(|hosted| hosted.acp_session_id == request.session_id)
        .map(|hosted| Arc::clone(&hosted.steering));
    let Some(steering) = steering else {
        let _ = tx.send(super::internal_error(
            &id,
            &format!("Unknown ACP session: {}", request.session_id),
        ));
        return;
    };
    let mut injected = steering.lock().await;
    if let Some(text) = request
        .message_id
        .as_ref()
        .and_then(|message_id| injected.get(message_id))
    {
        let reply = if *text == request.text {
            jsonrpc::response(&id, &json!({ "outcome": "injected" }))
        } else {
            invalid_params(&id, "messageId was already used with different content")
        };
        let _ = tx.send(reply);
        return;
    }
    let daemon_session_id = resolve_attached_daemon_session(state, |guard| {
        guard
            .session
            .as_ref()
            .filter(|hosted| {
                hosted.acp_session_id == request.session_id
                    && guard.session_close_done.is_none()
                    && hosted.turn.as_ref().is_some_and(|turn| !turn.cancelled)
            })
            .map(|hosted| (hosted.daemon_active_session_id.clone(), ()))
    })
    .await
    .map(|(id, ())| id);
    let queued = match daemon_session_id {
        None => false,
        Some(daemon_session_id) => {
            match steer_running_turn(link, daemon_session_id, &request.text).await {
                Ok(queued) => queued,
                Err(error) => {
                    let _ = tx.send(super::internal_error(&id, &error.to_string()));
                    return;
                }
            }
        }
    };
    let receipt = if queued {
        if let Some(message_id) = request.message_id {
            injected.insert(message_id, request.text);
        }
        json!({ "outcome": "injected" })
    } else {
        json!({ "outcome": "promptRequired", "reason": "noRunningTurn" })
    };
    let _ = tx.send(jsonrpc::response(&id, &receipt));
}

/// Send one `steer` with `requireBusy`; `Ok(false)` when the worker had no
/// running turn to take it.
async fn steer_running_turn(
    link: &Arc<DaemonLink>,
    daemon_session_id: String,
    text: &str,
) -> anyhow::Result<bool> {
    let response = link
        .request(DaemonCommand::Steer {
            id: None,
            active_session_id: daemon_session_id,
            message: text.to_string(),
            require_busy: Some(true),
            input: pa_types::daemon::PromptInput {
                content: None,
                images: None,
                streaming_behavior: None,
                queue_if_busy: None,
                expand_prompt_templates: None,
                source: None,
                agent_message_id: None,
                custom_message: None,
                queue_key: None,
                prefix_messages: None,
                admission_id: None,
                rlm_notice_nonce: None,
            },
            rest: Map::default(),
        })
        .await?;
    if !response.success {
        anyhow::bail!(response
            .error
            .unwrap_or_else(|| "unknown error".to_string()));
    }
    Ok(response
        .data
        .and_then(|data| data.get("queued").and_then(Value::as_bool))
        == Some(true))
}

fn invalid_params(id: &Value, reason: &str) -> Value {
    jsonrpc::error_response(
        id,
        jsonrpc::INVALID_PARAMS,
        "Invalid params",
        Some(&json!({ "reason": reason })),
    )
}

/// Release this prompt's turn slot, after its stop sequence if it was
/// cancelled. A slot holding another prompt's turn (close + new while
/// this prompt ran) is left alone.
async fn release_turn_slot(state: &Arc<Mutex<DaemonAcpState>>, admission_id: &str) {
    let (mut cancel_task, steering) = {
        let guard = state.lock().await;
        let Some(hosted) = guard.session.as_ref().filter(|hosted| {
            hosted
                .turn
                .as_ref()
                .is_some_and(|turn| turn.admission_id == admission_id)
        }) else {
            return;
        };
        (hosted.cancel_task.clone(), Arc::clone(&hosted.steering))
    };
    if let Some(cancel_task) = cancel_task.as_mut() {
        let _ = cancel_task.wait_for(|finished| *finished).await;
    }
    let _steering = steering.lock().await;
    if let Some(hosted) = state.lock().await.session.as_mut().filter(|hosted| {
        hosted
            .turn
            .as_ref()
            .is_some_and(|turn| turn.admission_id == admission_id)
    }) {
        hosted.turn = None;
    }
}

/// Whether this prompt lost its turn: cancelled, or its session was closed
/// (close, or close + new, takes the slot - like TS close aborting the turn).
fn turn_cancelled(state: &DaemonAcpState, admission_id: &str) -> bool {
    !state
        .session
        .as_ref()
        .and_then(|hosted| hosted.turn.as_ref())
        .is_some_and(|turn| turn.admission_id == admission_id && !turn.cancelled)
}

fn cancelled_response(id: &Value) -> Value {
    jsonrpc::response(
        id,
        &serde_json::to_value(types::AcpStopReasonResponse {
            stop_reason: types::AcpStopReason::Cancelled,
            usage: None,
            meta: None,
        })
        .expect("serializes"),
    )
}

/// Render a prompt-block failure as the ACP invalid-params error. The TS
/// SDK validates the request schema; the Rust port validates the blocks it
/// actually reads.
fn prompt_block_error(id: &Value, error: &types::PromptBlockError) -> Value {
    invalid_params(id, &error.to_string())
}

/// Run one admitted prompt turn and return its reply frame.
async fn prompt_turn(
    id: Value,
    params: Value,
    admission_id: &str,
    link: &Arc<DaemonLink>,
    state: &Arc<Mutex<DaemonAcpState>>,
) -> Value {
    let params = types::PromptParams::parse(&params);
    let admitted = match types::AdmittedPrompt::parse(&params.prompt) {
        Ok(admitted) => admitted,
        Err(error) => return prompt_block_error(&id, &error),
    };
    let Some((hosted_daemon_session_id, (producer, session_wait_for_background_jobs))) =
        resolve_attached_daemon_session(state, |guard| {
            guard
                .session
                .as_ref()
                .filter(|hosted| hosted.acp_session_id == params.session_id)
                .map(|hosted| {
                    (
                        hosted.daemon_active_session_id.clone(),
                        (
                            Arc::clone(&hosted.producer),
                            hosted.wait_for_background_jobs,
                        ),
                    )
                })
        })
        .await
    else {
        // Admission checked the session id: a miss is a close since.
        return cancelled_response(&id);
    };
    let wait_for_background_jobs = params
        .wait_for_background_jobs
        .unwrap_or(session_wait_for_background_jobs);
    let turn_id = producer.begin_prompt().await;
    // TS `abort.signal.aborted` before `promptAndWait`.
    let cancelled = turn_cancelled(&*state.lock().await, admission_id);
    if cancelled {
        producer.finish_prompt(turn_id).await;
        return cancelled_response(&id);
    }
    let prompt = DaemonCommand::PromptAndWait {
        id: None,
        active_session_id: hosted_daemon_session_id.clone(),
        message: admitted.text,
        input: pa_types::daemon::PromptInput {
            content: None,
            // The image blocks ride the wire form `parse_prompt_images`
            // reads (`{type, data, mimeType}`); TS forwards `images`
            // only when the prompt carries any.
            images: (!admitted.images.is_empty()).then(|| {
                json!(admitted
                    .images
                    .into_iter()
                    .map(|image| json!({ "type": "image", "data": image.data, "mimeType": image.mime_type }))
                    .collect::<Vec<_>>())
            }),
            // The async contract (the dev port of 48ad250c9) promises a
            // user message ends a running cell's wait early, and every wake
            // mechanism reads the steering lane alone (the cell wake, its
            // pending probe, and the run-stop probe) — a follow-up row is
            // invisible to all three, so an ordinary user prompt arriving
            // over a sleeping cell starved until the cell settled. The
            // adapter therefore steers (the TUI's Enter path already
            // sends `steer`); the worker still honors an explicit
            // follow-up lane for machine work. The prompt keeps its
            // streaming behavior, so it stays the worker's resume site
            // for the post-abort queued-input suspension.
            streaming_behavior: Some(pa_types::daemon::StreamingBehavior::Steer),
            queue_if_busy: Some(true),
            expand_prompt_templates: None,
            source: None,
            agent_message_id: None,
            custom_message: None,
            queue_key: None,
            prefix_messages: None,
            admission_id: Some(admission_id.to_string()),
            rlm_notice_nonce: None,
        },
        rest: Map::default(),
    };
    let response = match link.request_until_close(prompt).await {
        Ok(response) => response,
        Err(error) => {
            publish_error_boundary(&producer, turn_id).await;
            producer.finish_prompt(turn_id).await;
            // The lost supervisor link (route timeout, worker loss) is
            // classified like every other failed-prompt arm: typed data,
            // never retryable at the boundary — the turn's outcome is
            // unknown, so a host retry may re-run side-effecting tools.
            return super::turn_failure_error(&id, &error.to_string(), &error.to_string());
        }
    };
    // TS `abort.signal.aborted` after `promptAndWait`: every turn frame
    // is published by now - the worker flushes its session events before
    // the response leaves its socket, and the supervisor's per-client
    // writer writes a queued event ahead of a queued response - so the
    // settle reads the stream directly, with no marker wait.
    let cancelled = {
        let guard = state.lock().await;
        turn_cancelled(&guard, admission_id)
    };
    if cancelled {
        producer.finish_prompt(turn_id).await;
        return cancelled_response(&id);
    }
    // TS settle catch: one error boundary, no terminal-quiescence update.
    if !response.success {
        let failure = response
            .error
            .unwrap_or_else(|| "unknown error".to_string());
        // The failure text rides the internal_error reply, where a test
        // asserting only the stop reason loses it: echo it to stderr so
        // every harness's child-stderr dump shows WHY the turn failed.
        eprintln!("pa-daemon: acp turn failed: {failure}");
        publish_error_boundary(&producer, turn_id).await;
        producer.finish_prompt(turn_id).await;
        // The worker's failure text classifies into the #200 host
        // contract (the raw text still never rides past `details`), so
        // the reply data is machine-readable at the transport boundary.
        return super::turn_failure_error(
            &id,
            &failure,
            &format!("prime-agent turn failed: {failure}"),
        );
    }
    // The autonomous accounting for the completion envelope: the daemon's
    // headless-completion status (TS `waitForHeadlessCompletion`), fetched
    // after the turn settled (the response is the run's end). A failed
    // fetch degrades to no autonomous meta (the envelope still settles
    // without a run, quiescence zeroed).
    let (autonomous_status, outstanding_background_jobs, last_turn_error) =
        fetch_autonomous_status(
            link,
            &hosted_daemon_session_id,
            false,
            wait_for_background_jobs,
        )
        .await
        .map_or((None, 0, None), |snapshot| {
            (
                Some(snapshot.status),
                snapshot.outstanding_background_jobs,
                snapshot.last_turn_error,
            )
        });
    // TS `abort.signal.aborted` after `waitForHeadlessCompletion`: queued
    // continuations (goal, post-compaction autonomous) run inside that wait.
    if turn_cancelled(&*state.lock().await, admission_id) {
        producer.finish_prompt(turn_id).await;
        return cancelled_response(&id);
    }
    if let Some(failure) = last_turn_error {
        eprintln!("pa-daemon: acp continuation turn failed: {failure}");
        publish_error_boundary(&producer, turn_id).await;
        producer.finish_prompt(turn_id).await;
        return super::turn_failure_error(
            &id,
            &failure,
            &format!("prime-agent turn failed: {failure}"),
        );
    }
    // The completion observation's roster read (TS `getRlmChildSnapshots`
    // throws): a failed read errors the prompt before the boundary, never
    // publishes a wrong count — with the same typed data as every other
    // failed-prompt arm.
    let children = match fetch_rlm_children(link, &hosted_daemon_session_id).await {
        Ok(children) => children,
        Err(error) => {
            publish_error_boundary(&producer, turn_id).await;
            producer.finish_prompt(turn_id).await;
            return super::turn_failure_error(&id, &error.to_string(), &error.to_string());
        }
    };
    if turn_cancelled(&*state.lock().await, admission_id) {
        producer.finish_prompt(turn_id).await;
        return cancelled_response(&id);
    }
    let autonomous_meta = autonomous_status
        .as_ref()
        .filter(|status| status.enabled)
        .map(meta::autonomous_meta);
    // The boundary, completion, and terminal quiescence frames match the
    // TS captures.
    let boundary = types::AcpSessionUpdate::SessionInfoUpdate {
        meta: meta::prime_agent_meta(&PrimeAgentSessionMeta {
            terminal_quiescence_expected: Some(true),
            ..Default::default()
        }),
    };
    let published = producer
        .publish(
            &boundary,
            turn_id,
            PrimeAgentEventPhase::ResponseBoundary,
            Some(PrimeAgentOutcome::Result),
        )
        .await;
    // The completion envelope: the turn's own observation, with the
    // live outstanding-subagent count the settle loop then waits down to
    // zero.
    let quiescence = types::AcpSessionUpdate::SessionInfoUpdate {
        meta: meta::prime_agent_meta(&PrimeAgentSessionMeta {
            autonomous: autonomous_meta,
            quiescence: Some(quiescence_meta(
                autonomous_status.as_ref(),
                &children,
                outstanding_background_jobs,
            )),
            ..Default::default()
        }),
    };
    let completion_published = producer
        .publish(&quiescence, turn_id, PrimeAgentEventPhase::Event, None)
        .await;
    // The settlement loop (TS `finalizePendingTerminal`): the barrier is
    // the event, no timer, and the roster re-read is the response-cut
    // telemetry (a child can publish a terminal status before its result
    // reaches the parent). A failed barrier or read errors the prompt; a
    // degraded status would spin the loop.
    let mut settle_retry = 0u32;
    let settled_status = loop {
        let snapshot = match fetch_autonomous_status(
            link,
            &hosted_daemon_session_id,
            true,
            wait_for_background_jobs,
        )
        .await
        {
            Ok(snapshot) => snapshot,
            Err(error) => {
                producer.finish_prompt(turn_id).await;
                return super::turn_failure_error(
                    &id,
                    &error.to_string(),
                    &format!("ACP lifecycle reconciliation failed: {error}"),
                );
            }
        };
        if turn_cancelled(&*state.lock().await, admission_id) {
            producer.finish_prompt(turn_id).await;
            return cancelled_response(&id);
        }
        if let Some(failure) = snapshot.last_turn_error {
            eprintln!("pa-daemon: acp subagent continuation turn failed: {failure}");
            publish_error_boundary(&producer, turn_id).await;
            producer.finish_prompt(turn_id).await;
            return super::turn_failure_error(
                &id,
                &failure,
                &format!("prime-agent turn failed: {failure}"),
            );
        }
        let children = match fetch_rlm_children(link, &hosted_daemon_session_id).await {
            Ok(children) => children,
            Err(error) => {
                producer.finish_prompt(turn_id).await;
                return super::turn_failure_error(
                    &id,
                    &error.to_string(),
                    &format!("ACP lifecycle reconciliation failed: {error}"),
                );
            }
        };
        if turn_cancelled(&*state.lock().await, admission_id) {
            producer.finish_prompt(turn_id).await;
            return cancelled_response(&id);
        }
        let terminal_quiescence = quiescence_meta(
            Some(&snapshot.status),
            &children,
            snapshot.outstanding_background_jobs,
        );
        if terminal_quiescence.outstanding_subagents != 0 {
            if settle_retry == 0 {
                tokio::task::yield_now().await;
            } else {
                let delay_ms = (5u64 << (settle_retry - 1).min(4)).min(100);
                tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
            }
            settle_retry = settle_retry.saturating_add(1);
            continue;
        }
        // The settled session's billed total, with every child's spend in.
        if let Some(cost) = fetch_session_cost(link, &hosted_daemon_session_id).await {
            let usage = state
                .lock()
                .await
                .session
                .as_ref()
                .map(|current| current.mapping.settled_usage_update(cost));
            if let Some(usage) = usage {
                let _ = producer
                    .publish(&usage, turn_id, PrimeAgentEventPhase::Event, None)
                    .await;
            }
        }
        // TS `sealTerminal`: the terminal frame is the last update stamped
        // with this turn; later events resume turn 0.
        producer.finish_prompt(turn_id).await;
        let terminal = types::AcpSessionUpdate::SessionInfoUpdate {
            meta: meta::prime_agent_meta(&PrimeAgentSessionMeta {
                autonomous: snapshot
                    .status
                    .enabled
                    .then(|| meta::autonomous_meta(&snapshot.status)),
                quiescence: Some(terminal_quiescence),
                ..Default::default()
            }),
        };
        let terminal_published = producer
            .publish(
                &terminal,
                turn_id,
                PrimeAgentEventPhase::TerminalQuiescence,
                Some(PrimeAgentOutcome::Result),
            )
            .await;
        if !published || !completion_published || !terminal_published {
            // The typed shape even for a publish failure: a host can tell
            // "classified, not retryable" from an untyped error here too.
            return super::turn_failure_error(
                &id,
                "Failed to publish ACP completion",
                "Failed to publish ACP completion",
            );
        }
        break snapshot.status;
    };
    let semantic_meta = fetch_semantic_edges_meta(link, &hosted_daemon_session_id).await;
    // The stop reason follows the TS mapping (acp-stop-reason.ts) plus the
    // turn's final assistant stop reason (#3363): read the abort flag AFTER
    // `fetch_semantic_edges_meta` resolves so a `session/cancel` arriving
    // during that await is never lost, alongside the settlement's status
    // (`pending.status`), not the first observation's, and the newest
    // assistant stop reason — the link's one frame consumer applies every
    // message_end (the autonomous continuations' included, since they run
    // inside the waits above) before the response that ended each wait
    // resolved, so this read sees the run's final one.
    let (cancelled, assistant_stop_reason, turn_usage) = {
        let guard = state.lock().await;
        (
            turn_cancelled(&guard, admission_id),
            guard
                .session
                .as_ref()
                .and_then(|hosted| hosted.assistant_stop_reason),
            guard
                .session
                .as_ref()
                .and_then(|hosted| hosted.turn_usage.clone()),
        )
    };
    if cancelled {
        return cancelled_response(&id);
    }
    let stop_reason =
        meta::acp_stop_reason_for_status(false, Some(&settled_status), assistant_stop_reason);
    jsonrpc::response(
        &id,
        &serde_json::to_value(types::AcpStopReasonResponse {
            stop_reason,
            usage: turn_usage,
            meta: semantic_meta,
        })
        .expect("serializes"),
    )
}

/// The error boundary a failed turn publishes (TS
/// `terminalQuiescenceExpected: false`).
async fn publish_error_boundary(producer: &Arc<UpdateProducer>, turn_id: u64) {
    let boundary = types::AcpSessionUpdate::SessionInfoUpdate {
        meta: meta::prime_agent_meta(&PrimeAgentSessionMeta {
            terminal_quiescence_expected: Some(false),
            ..Default::default()
        }),
    };
    let _ = producer
        .publish(
            &boundary,
            turn_id,
            PrimeAgentEventPhase::ResponseBoundary,
            Some(PrimeAgentOutcome::Error),
        )
        .await;
}

/// The settled headless-completion snapshot answered by
/// `wait_for_headless_completion`.
struct HeadlessCompletionStatus {
    status: pa_core::autonomous::AgentAutonomousStatus,
    outstanding_background_jobs: u64,
    last_turn_error: Option<String>,
}

/// Fetch the session's autonomous-run status (`wait_for_headless_completion`
/// on the daemon wire; TS `waitForHeadlessCompletion`), once the daemon's
/// headless run settled. With `wait_for_rlm_quiescence`, the answer comes
/// from the quiescence barrier instead: it holds past the parent's idle
/// until every tracked child run settled, so it is the RLM-quiescence
/// event the settlement loop waits on. A failure is the caller's policy
/// (TS throws for both callers): the completion observation degrades, the
/// settlement loop errors the prompt.
///
/// # Errors
///
/// Returns an error when the daemon connection fails or closes mid-request,
/// when the response reports a failure, or when the status payload does not
/// deserialize.
async fn fetch_autonomous_status(
    link: &Arc<DaemonLink>,
    active_session_id: &str,
    wait_for_rlm_quiescence: bool,
    wait_for_background_jobs: bool,
) -> anyhow::Result<HeadlessCompletionStatus> {
    let response = link
        .request_until_close(DaemonCommand::WaitForHeadlessCompletion {
            id: None,
            active_session_id: active_session_id.to_string(),
            wait_for_rlm_quiescence: wait_for_rlm_quiescence.then_some(true),
            wait_for_background_jobs: wait_for_background_jobs.then_some(true),
            rest: Map::default(),
        })
        .await?;
    if !response.success {
        anyhow::bail!(response
            .error
            .unwrap_or_else(|| "unknown error".to_string()));
    }
    let data = response.data.unwrap_or(Value::Null);
    // The bash-lane quiescence count and terminal turn error ride the status
    // data as additive keys; a host that predates them answers zero / None.
    let outstanding_background_jobs = data
        .get("outstandingBackgroundJobs")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let last_turn_error = data
        .get("lastTurnError")
        .and_then(Value::as_str)
        .filter(|error| !error.is_empty())
        .map(str::to_string);
    Ok(HeadlessCompletionStatus {
        status: serde_json::from_value(data)?,
        outstanding_background_jobs,
        last_turn_error,
    })
}

/// The live child roster (`get_rlm_children` on the daemon wire; TS
/// `getRlmChildSnapshots` throws).
///
/// # Errors
///
/// Returns an error when the daemon connection fails or closes mid-request,
/// when the response reports a failure, or when the answer carries no
/// children array.
async fn fetch_rlm_children(
    link: &Arc<DaemonLink>,
    active_session_id: &str,
) -> anyhow::Result<Vec<Value>> {
    let response = link
        .request(DaemonCommand::GetRlmChildren {
            id: None,
            active_session_id: active_session_id.to_string(),
            rest: Map::default(),
        })
        .await?;
    if !response.success {
        anyhow::bail!(response
            .error
            .unwrap_or_else(|| "unknown error".to_string()));
    }
    response
        .data
        .unwrap_or(Value::Null)
        .get("children")
        .cloned()
        .and_then(|children| children.as_array().cloned())
        .ok_or_else(|| anyhow::anyhow!("get_rlm_children answered no children array"))
}

/// Fetch the session tree's folded Verifiers semantic-edge set from the worker
/// (`get_semantic_edges`) and wrap it in `_meta["ai.prime.acp/semantic-edges-v1"]`
/// when non-empty. Best-effort: an older daemon or failed read degrades to `None`
/// rather than failing the prompt or close.
async fn fetch_semantic_edges_meta(
    link: &Arc<DaemonLink>,
    active_session_id: &str,
) -> Option<Value> {
    let response = link
        .request(DaemonCommand::GetSemanticEdges {
            id: None,
            active_session_id: active_session_id.to_string(),
            rest: Map::default(),
        })
        .await
        .ok()?;
    if !response.success {
        return None;
    }
    let edge_set: pa_core::session_engine::semantic_edges::SemanticEdgeSet =
        serde_json::from_value(response.data?).ok()?;
    meta::semantic_edges_meta(&edge_set)
}

/// The session's billed cost from `get_session_stats`: children,
/// compactions, and turns before a `session/load` included. `None` when the
/// stats are unavailable.
async fn fetch_session_cost(link: &Arc<DaemonLink>, active_session_id: &str) -> Option<f64> {
    let response = link
        .request(DaemonCommand::GetSessionStats {
            id: None,
            active_session_id: active_session_id.to_string(),
            rest: Map::default(),
        })
        .await
        .ok()?;
    if !response.success {
        return None;
    }
    response.data?.get("cost")?.as_f64()
}

/// TS `outstandingSubagentCount`: the roster's live statuses, verbatim.
fn outstanding_subagents(children: &[Value]) -> u64 {
    children
        .iter()
        .filter(|child| {
            matches!(
                child.get("status").and_then(Value::as_str),
                Some("queued" | "running")
            )
        })
        .count() as u64
}

/// TS `quiescenceMeta`: the outstanding-subagent count, the run's
/// remaining continuation slots, and the bash lane's outstanding jobs,
/// observed together at one completion point.
fn quiescence_meta(
    status: Option<&pa_core::autonomous::AgentAutonomousStatus>,
    children: &[Value],
    outstanding_background_jobs: u64,
) -> meta::PrimeAgentQuiescenceMeta {
    meta::PrimeAgentQuiescenceMeta {
        outstanding_subagents: outstanding_subagents(children),
        remaining_autonomous_continuations: status.filter(|status| status.enabled).map_or(
            0,
            |status| {
                status
                    .limits
                    .max_continuations
                    .saturating_sub(status.continuations_used)
            },
        ),
        outstanding_background_jobs,
    }
}

async fn handle_session_close(
    id: Value,
    params: Value,
    link: &Arc<DaemonLink>,
    state: &Arc<Mutex<DaemonAcpState>>,
    tx: producer::FrameSink,
    close_done: tokio::sync::watch::Sender<bool>,
    owner_id: String,
) {
    let session_id = params
        .get("sessionId")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let (cancel_task, steering) = {
        let guard = state.lock().await;
        let hosted = guard
            .session
            .as_ref()
            .filter(|hosted| hosted.acp_session_id == session_id);
        (
            hosted.and_then(|hosted| hosted.cancel_task.clone()),
            hosted.map(|hosted| Arc::clone(&hosted.steering)),
        )
    };
    if let Some(mut cancel_task) = cancel_task {
        let _ = cancel_task.wait_for(|finished| *finished).await;
    }
    let Some(steering) = steering else {
        state.lock().await.session_close_done = None;
        let _ = close_done.send(true);
        return;
    };
    let (acp_session_id, daemon_session_id, config, producer, admission_id, stop_background_bash) = {
        let _steering = steering.lock().await;
        let mut guard = state.lock().await;
        let Some(hosted) = guard
            .session
            .as_mut()
            .filter(|hosted| hosted.acp_session_id == session_id)
        else {
            drop(guard);
            state.lock().await.session_close_done = None;
            let _ = close_done.send(true);
            return;
        };
        hosted.cancelling = true;
        if let Some(turn) = hosted.turn.as_mut() {
            turn.cancelled = true;
        }
        let admission_id = hosted.turn.as_ref().map(|turn| turn.admission_id.clone());
        let stop_background_bash = hosted
            .turn
            .as_ref()
            .map_or(hosted.wait_for_background_jobs, |turn| {
                turn.wait_for_background_jobs
            });
        (
            hosted.acp_session_id.clone(),
            hosted.daemon_active_session_id.clone(),
            Arc::clone(&hosted.config),
            Arc::clone(&hosted.producer),
            admission_id,
            stop_background_bash,
        )
    };
    let close_result = match acquire_stop_input_pause(link, state, &acp_session_id).await {
        Ok(lease) => {
            match stop_session_work_with_background_bash(
                link,
                &daemon_session_id,
                admission_id.as_deref(),
                stop_background_bash,
            )
            .await
            {
                Ok(()) => {
                    // The serialized config work settles before the
                    // producer fences (TS `await configTask`).
                    let _ = config.queue.lock().await;
                    producer.close().await;
                    let semantic_meta = fetch_semantic_edges_meta(link, &daemon_session_id).await;
                    let _ =
                        clear_connection_servers(link, &daemon_session_id, &owner_id, state).await;
                    let mut guard = state.lock().await;
                    guard.closed_input_pause_id = Some(lease.pause_id.clone());
                    guard.closed_input_pause_key = Some(lease.lease_key.clone());
                    if let Some(hosted) = guard
                        .session
                        .as_mut()
                        .filter(|hosted| hosted.acp_session_id == session_id)
                    {
                        if hosted.input_pause_id.as_deref() == Some(&lease.pause_id) {
                            hosted.input_pause_id = None;
                        }
                        if hosted.input_pause_key.as_deref() == Some(&lease.lease_key) {
                            hosted.input_pause_key = None;
                        }
                        hosted.stop_failure = None;
                    }
                    guard
                        .session
                        .take_if(|hosted| hosted.acp_session_id == session_id);
                    Ok(semantic_meta)
                }
                Err(error) => Err(error),
            }
        }
        Err(error) => Err(error),
    };
    {
        let mut guard = state.lock().await;
        if let Some(hosted) = guard
            .session
            .as_mut()
            .filter(|hosted| hosted.acp_session_id == acp_session_id)
        {
            hosted.cancelling = false;
            if let Err(error) = &close_result {
                hosted.stop_failure = Some(error.to_string());
            }
        }
        guard.session_close_done = None;
    }
    let _ = close_done.send(true);
    match close_result {
        Ok(semantic_meta) => {
            let payload = match semantic_meta {
                Some(meta) => json!({ "_meta": meta }),
                None => json!({}),
            };
            let _ = tx.send(jsonrpc::response(&id, &payload));
        }
        Err(error) => {
            let _ = tx.send(super::internal_error(&id, &error.to_string()));
        }
    }
}

/// Release the connection's hold after stdin closes (TS dispose): the
/// running prompt is cancelled (TS EOF abort → `cancel_prompt_admission`
/// with `cancelOwned`), the MCP servers go and the producer fences. A
/// client-owned session ends with the connection; a resident one stays
/// and is detached when the link drops.
async fn teardown(
    link: &Arc<DaemonLink>,
    state: &Arc<Mutex<DaemonAcpState>>,
    binding: &DaemonBinding,
) {
    let daemon_session_id = active_daemon_session_id(state, binding).await;
    let hosted = state.lock().await.session.take();
    if let Some(hosted) = hosted.as_ref() {
        if let Some(turn) = hosted.turn.as_ref() {
            cancel_owned_admission(link, &daemon_session_id, &turn.admission_id).await;
        }
        if let Some(pause_id) = hosted.input_pause_id.as_ref() {
            let _ = release_session_input_pause(link, &daemon_session_id, pause_id).await;
        }
    }
    let closed_pause = {
        let mut guard = state.lock().await;
        guard.closed_input_pause_key = None;
        guard.closed_input_pause_id.take()
    };
    if let Some(pause_id) = closed_pause {
        let _ = release_session_input_pause(link, &daemon_session_id, &pause_id).await;
    }
    let _ = clear_connection_servers(link, &daemon_session_id, &binding.mcp_owner_id, state).await;
    // The owned worker stops before the config queue drains: a stalled
    // config operation holding the queue on a wire request fails fast.
    if binding.client_owned {
        let _ = link
            .request(DaemonCommand::CompleteOwnedSession {
                id: None,
                active_session_id: daemon_session_id,
                rest: Map::default(),
            })
            .await;
    }
    if let Some(hosted) = hosted {
        let _ = hosted.config.queue.lock().await;
        hosted.producer.close().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hosted_session() -> HostedSession {
        let (sink, _drain) = mpsc::unbounded_channel();
        HostedSession {
            acp_session_id: "acp-1".to_string(),
            daemon_active_session_id: "daemon-1".to_string(),
            producer: UpdateProducer::new("acp-1", sink),
            config: Arc::new(HostedConfig {
                queue: tokio::sync::Mutex::new(()),
                published: tokio::sync::Mutex::new(Vec::new()),
                models: tokio::sync::Mutex::new(Vec::new()),
                context_window: std::sync::atomic::AtomicU64::new(0),
            }),
            cancelling: false,
            stop_failure: None,
            input_pause_key: None,
            input_pause_id: None,
            cancel_task: None,
            turn: None,
            assistant_stop_reason: None,
            turn_usage: None,
            mapping: WireMappingState::default(),
            observed_children: std::collections::HashSet::new(),
            steering: Arc::default(),
            wait_for_background_jobs: false,
        }
    }

    fn state(session: Option<HostedSession>) -> DaemonAcpState {
        DaemonAcpState {
            session,
            ..DaemonAcpState::default()
        }
    }

    #[tokio::test]
    async fn eof_waits_for_a_reserved_close_before_taking_the_session() {
        let state = Arc::new(Mutex::new(state(Some(hosted_session()))));
        let order = frame_order_prefix(
            &Incoming::Request {
                id: json!(1),
                method: "session/close".to_string(),
                params: json!({ "sessionId": "acp-1" }),
            },
            &state,
        )
        .await;
        let FrameOrder::Close { done, .. } = order else {
            panic!("the close should reserve its stop");
        };
        let eof = tokio::spawn({
            let state = Arc::clone(&state);
            async move {
                wait_for_session_close(&state).await;
                state.lock().await.session.take().is_some()
            }
        });
        tokio::task::yield_now().await;
        assert!(
            !eof.is_finished(),
            "EOF must not take the session before close finishes"
        );
        assert!(state.lock().await.session.is_some());
        done.send(true).unwrap();
        state.lock().await.session_close_done = None;
        assert!(eof.await.unwrap());

        // A close can settle before EOF checks the state. No stale watch
        // should be awaited, and the hosted session is still available.
        let (done, mut done_rx) = tokio::sync::watch::channel(false);
        let settled = Arc::new(Mutex::new(self::state(Some(hosted_session()))));
        done.send(true).unwrap();
        assert!(*done_rx.borrow_and_update());
        settled.lock().await.session_close_done = Some(done_rx);
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            wait_for_session_close(&settled),
        )
        .await
        .expect("an already completed close must not strand EOF");
    }

    #[tokio::test]
    async fn lost_replace_and_clear_ack_retries_clear_before_an_empty_session() {
        let (writer, mut commands) = mpsc::unbounded_channel::<String>();
        let (_frames_tx, frames) = mpsc::unbounded_channel();
        let pending = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let link = Arc::new(DaemonLink {
            writer,
            pending: Arc::clone(&pending),
            closed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            frames: Mutex::new(frames),
            protocol_version: DAEMON_PROTOCOL_VERSION,
            server_capabilities: Vec::new(),
            next_request_id: std::sync::atomic::AtomicU64::new(0),
            label: "acp",
        });
        let worker = tokio::spawn(async move {
            let mut replacements = Vec::new();
            let mut installed = Vec::<String>::new();
            while let Some(line) = commands.recv().await {
                let envelope: DaemonCommandEnvelope = serde_json::from_str(&line).unwrap();
                let id = envelope.id;
                let (command, data, lose_ack) = match envelope.command {
                    DaemonCommand::GetConnectionState { .. } => {
                        ("get_connection_state", None, false)
                    }
                    DaemonCommand::GetAvailableModels { .. } => {
                        ("get_available_models", Some(json!({ "models": [] })), false)
                    }
                    DaemonCommand::GetRlmChildren { .. } => {
                        ("get_rlm_children", Some(json!({ "children": [] })), false)
                    }
                    DaemonCommand::ReplaceAcpMcpServers { servers, .. } => {
                        installed = servers
                            .as_array()
                            .unwrap()
                            .iter()
                            .map(|server| server.get("name").unwrap().as_str().unwrap().to_string())
                            .collect();
                        replacements.push(installed.clone());
                        ("replace_acp_mcp_servers", None, replacements.len() <= 2)
                    }
                    other => panic!("unexpected command: {other:?}"),
                };
                let reply = pending.lock().unwrap().remove(&id).unwrap();
                if !lose_ack {
                    reply
                        .send(DaemonResponse {
                            id: Some(id),
                            command: command.to_string(),
                            success: true,
                            data,
                            error: None,
                            error_info: None,
                        })
                        .unwrap();
                }
                // Dropping the reply simulates an applied command whose
                // acknowledgement never reaches the ACP connection.
            }
            (replacements, installed)
        });
        let state = Arc::new(Mutex::new(DaemonAcpState {
            binding: DaemonBinding {
                active_session_id: "daemon-1".to_string(),
                session_id: "session-1".to_string(),
                cwd: PathBuf::from("/tmp"),
                client_owned: false,
                mcp_owner_id: "owner-1".to_string(),
            },
            ..DaemonAcpState::default()
        }));
        let (tx, mut responses) = mpsc::unbounded_channel();
        handle_session_new(
            json!(1),
            json!({ "mcpServers": [{ "name": "example", "command": "echo", "args": [], "env": [] }] }),
            &link, &state, tx.clone(),
        ).await;
        assert!(responses.recv().await.unwrap().get("error").is_some());
        assert_eq!(state.lock().await.mcp_server_names, vec!["example"]);

        handle_session_new(json!(2), json!({ "mcpServers": [] }), &link, &state, tx).await;
        assert!(responses.recv().await.unwrap().get("result").is_some());
        assert!(state.lock().await.mcp_server_names.is_empty());
        drop(link);
        let (replacements, installed) = worker.await.unwrap();
        assert_eq!(replacements, vec![vec!["example"], vec![], vec![]]);
        assert!(installed.is_empty());
    }

    #[tokio::test]
    async fn admit_prompt_matches_the_ts_refusal_order() {
        let none = Arc::new(Mutex::new(state(None)));
        assert_eq!(
            admit_prompt(&json!({ "sessionId": "nope" }), &none)
                .await
                .unwrap_err(),
            "Unknown ACP session: nope"
        );

        let closing = Arc::new(Mutex::new({
            let mut state = state(Some(hosted_session()));
            let (_done_tx, done_rx) = tokio::sync::watch::channel(false);
            state.session_close_done = Some(done_rx);
            state
        }));
        assert_eq!(
            admit_prompt(&json!({ "sessionId": "acp-1" }), &closing)
                .await
                .unwrap_err(),
            "ACP session is closing: acp-1"
        );

        let mut cancelling = state(Some(hosted_session()));
        cancelling.session.as_mut().unwrap().cancelling = true;
        let cancelling = Arc::new(Mutex::new(cancelling));
        assert_eq!(
            admit_prompt(&json!({ "sessionId": "acp-1" }), &cancelling)
                .await
                .unwrap_err(),
            "ACP session is cancelling: acp-1"
        );

        let mut failed = state(Some(hosted_session()));
        failed.session.as_mut().unwrap().stop_failure = Some("boom".to_string());
        failed.session.as_mut().unwrap().turn = Some(ActiveTurn {
            admission_id: "prompt-admission:1".to_string(),
            cancelled: false,
            wait_for_background_jobs: false,
        });
        let failed = Arc::new(Mutex::new(failed));
        assert_eq!(
            admit_prompt(&json!({ "sessionId": "acp-1" }), &failed)
                .await
                .unwrap_err(),
            "ACP session stop failed: boom"
        );

        let clean = Arc::new(Mutex::new(state(Some(hosted_session()))));
        let admitted = admit_prompt(&json!({ "sessionId": "acp-1" }), &clean)
            .await
            .unwrap();
        assert!(admitted.starts_with("prompt-admission:"));
        assert_eq!(
            admit_prompt(&json!({ "sessionId": "acp-1" }), &clean)
                .await
                .unwrap_err(),
            "A prompt turn is already running for this ACP session"
        );
    }

    #[tokio::test]
    async fn steering_reaches_only_a_running_turn_and_dedupes_by_message_id() {
        let (writer, mut commands) = mpsc::unbounded_channel::<String>();
        let (_frames_tx, frames) = mpsc::unbounded_channel();
        let pending = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let link = Arc::new(DaemonLink {
            writer,
            pending: Arc::clone(&pending),
            closed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            frames: Mutex::new(frames),
            protocol_version: DAEMON_PROTOCOL_VERSION,
            server_capabilities: Vec::new(),
            next_request_id: std::sync::atomic::AtomicU64::new(0),
            label: "acp",
        });
        let worker = tokio::spawn(async move {
            let mut steers = Vec::new();
            while let Some(line) = commands.recv().await {
                let envelope: DaemonCommandEnvelope = serde_json::from_str(&line).unwrap();
                let DaemonCommand::Steer {
                    message,
                    require_busy,
                    ..
                } = envelope.command
                else {
                    panic!("unexpected command: {:?}", envelope.command);
                };
                steers.push((message, require_busy));
                let reply = pending.lock().unwrap().remove(&envelope.id).unwrap();
                reply
                    .send(DaemonResponse {
                        id: Some(envelope.id),
                        command: "steer".to_string(),
                        success: true,
                        data: Some(json!({ "queued": true })),
                        error: None,
                        error_info: None,
                    })
                    .unwrap();
            }
            steers
        });
        let state = Arc::new(Mutex::new(state(Some(hosted_session()))));
        let (tx, mut replies) = mpsc::unbounded_channel();
        let mut steer = async |params: Value| {
            handle_session_steering(json!(1), params, &link, &state, tx.clone()).await;
            replies.recv().await.unwrap()
        };
        let params = |text: &str| {
            json!({
                "sessionId": "acp-1",
                "prompt": [{ "type": "text", "text": text }, { "type": "text", "text": "two" }],
                "messageId": "m1",
                "_meta": { "steering": { "idleBehavior": "promptRequired" } },
            })
        };

        let idle = steer(params("one")).await;
        assert_eq!(
            idle["result"],
            json!({ "outcome": "promptRequired", "reason": "noRunningTurn" })
        );
        state.lock().await.session.as_mut().unwrap().turn = Some(ActiveTurn {
            admission_id: "prompt-admission:1".to_string(),
            cancelled: false,
            wait_for_background_jobs: false,
        });
        assert_eq!(
            steer(params("one")).await["result"],
            json!({ "outcome": "injected" })
        );
        assert_eq!(
            steer(params("one")).await["result"],
            json!({ "outcome": "injected" })
        );
        let conflict = steer(params("changed")).await;
        assert_eq!(conflict["error"]["code"], jsonrpc::INVALID_PARAMS);
        let empty = steer(json!({ "sessionId": "acp-1", "prompt": [] })).await;
        assert_eq!(empty["error"]["code"], jsonrpc::INVALID_PARAMS);
        let unknown =
            steer(json!({ "sessionId": "nope", "prompt": [{ "type": "text", "text": "x" }] }))
                .await;
        assert_eq!(
            unknown["error"]["data"]["details"],
            "Unknown ACP session: nope"
        );

        drop(link);
        assert_eq!(
            worker.await.unwrap(),
            vec![("one\ntwo".to_string(), Some(true))],
            "only the first running-turn steer reaches the worker"
        );
    }

    #[test]
    fn arm_cancel_arms_a_running_turn_a_stop_retry_or_nothing() {
        let mut running = state(Some(hosted_session()));
        running.session.as_mut().unwrap().turn = Some(ActiveTurn {
            admission_id: "prompt-admission:1".to_string(),
            cancelled: false,
            wait_for_background_jobs: false,
        });
        let CancelOrder::Armed(stop) = arm_cancel_locked("acp-1", &mut running) else {
            panic!("a running turn arms its stop");
        };
        assert_eq!(stop.admission_id.as_deref(), Some("prompt-admission:1"));
        let turn = running.session.as_ref().unwrap().turn.as_ref().unwrap();
        assert!(turn.cancelled);
        assert!(running.session.as_ref().unwrap().cancelling);
        assert!(running.session.as_ref().unwrap().cancel_task.is_some());

        let mut idle = state(Some(hosted_session()));
        // The otherwise-idle cancel orders the scoped background-cell stop:
        // the parked cell is the only work an idle cancel can own, and the
        // queue-mutating arm stays closed.
        match arm_cancel_locked("acp-1", &mut idle) {
            CancelOrder::IdleBackgroundCell { daemon_session_id } => {
                assert_eq!(daemon_session_id, "daemon-1");
            }
            CancelOrder::None | CancelOrder::Armed(_) | CancelOrder::WaitForClose { .. } => {
                panic!("an idle cancel orders the scoped stop")
            }
        }
        assert!(idle.session.as_ref().unwrap().turn.is_none());
        assert!(!idle.session.as_ref().unwrap().cancelling);

        let mut failed = state(Some(hosted_session()));
        failed.session.as_mut().unwrap().stop_failure = Some("boom".to_string());
        let CancelOrder::Armed(stop) = arm_cancel_locked("acp-1", &mut failed) else {
            panic!("a stop failure arms the retry");
        };
        assert!(stop.admission_id.is_none());
        assert!(failed.session.as_ref().unwrap().turn.is_none());
        assert!(failed.session.as_ref().unwrap().cancelling);
        assert!(failed.session.as_ref().unwrap().cancel_task.is_some());
    }

    #[test]
    fn a_cancel_while_a_stop_runs_never_arms_a_second_stop() {
        let mut stopping = state(Some(hosted_session()));
        stopping.session.as_mut().unwrap().cancelling = true;
        stopping.session.as_mut().unwrap().turn = Some(ActiveTurn {
            admission_id: "prompt-admission:1".to_string(),
            cancelled: true,
            wait_for_background_jobs: false,
        });
        assert!(matches!(
            arm_cancel_locked("acp-1", &mut stopping),
            CancelOrder::None
        ));
    }

    /// BUG 2 (auto-background wake starvation): the ACP adapter steers
    /// ordinary user prompts — every wake mechanism reads the steering
    /// lane alone, so a `followUp` prompt starved behind a sleeping cell
    /// until the cell settled. The prompt keeps a streaming behavior, so
    /// it remains the worker's resume site for the post-abort suspension.
    #[tokio::test]
    async fn an_acp_user_prompt_admits_on_the_steering_lane() {
        let (writer, mut commands) = mpsc::unbounded_channel::<String>();
        let (_frames_tx, frames) = mpsc::unbounded_channel();
        let link = Arc::new(DaemonLink {
            writer,
            pending: Arc::new(std::sync::Mutex::new(HashMap::new())),
            closed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            frames: Mutex::new(frames),
            protocol_version: DAEMON_PROTOCOL_VERSION,
            server_capabilities: Vec::new(),
            next_request_id: std::sync::atomic::AtomicU64::new(0),
            label: "acp",
        });
        // The admission owns the turn slot (prompt_turn treats a missing or
        // mismatched slot as cancelled and never reaches the link).
        let mut with_turn = state(Some(hosted_session()));
        with_turn.session.as_mut().unwrap().turn = Some(ActiveTurn {
            admission_id: "prompt-admission:1".to_string(),
            cancelled: false,
            wait_for_background_jobs: false,
        });
        let state = Arc::new(Mutex::new(with_turn));
        let handler = tokio::spawn({
            let link = Arc::clone(&link);
            async move {
                prompt_turn(
                    json!(1),
                    json!({
                        "sessionId": "acp-1",
                        "prompt": [{ "type": "text", "text": "steer over the sleeping cell" }],
                    }),
                    "prompt-admission:1",
                    &link,
                    &state,
                )
                .await
            }
        });
        let sent = commands
            .recv()
            .await
            .expect("the prompt reaches the worker");
        let envelope: DaemonCommandEnvelope = serde_json::from_str(&sent).unwrap();
        let DaemonCommand::PromptAndWait { input, .. } = envelope.command else {
            panic!("the prompt reached the worker: {sent}");
        };
        assert_eq!(
            input.streaming_behavior,
            Some(pa_types::daemon::StreamingBehavior::Steer),
            "an ordinary ACP user prompt steers: {sent}"
        );
        handler.abort();
    }

    /// An otherwise-idle cancel orders the scoped background-cell abort,
    /// and with the daemon's capability the abort is the only command:
    /// no queue mutation, no armed stop.
    #[tokio::test]
    async fn an_idle_cancel_sends_the_scoped_abort_with_the_capability() {
        let state = Arc::new(Mutex::new(state(Some(hosted_session()))));
        let order = cancel_order(&json!({ "sessionId": "acp-1" }), &state).await;
        let CancelOrder::IdleBackgroundCell { daemon_session_id } = order else {
            panic!("an idle cancel orders the scoped stop");
        };
        let (writer, mut commands) = mpsc::unbounded_channel::<String>();
        let (_frames_tx, frames) = mpsc::unbounded_channel();
        let pending = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let link = Arc::new(DaemonLink {
            writer,
            pending: Arc::clone(&pending),
            closed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            frames: Mutex::new(frames),
            protocol_version: DAEMON_PROTOCOL_VERSION,
            server_capabilities: vec!["background_cell_abort".to_string()],
            next_request_id: std::sync::atomic::AtomicU64::new(0),
            label: "acp",
        });
        let abort = tokio::spawn({
            let link = Arc::clone(&link);
            async move { run_background_cell_abort(daemon_session_id, &link).await }
        });
        let sent = commands.recv().await.expect("the scoped abort goes out");
        let envelope: DaemonCommandEnvelope = serde_json::from_str(&sent).unwrap();
        let DaemonCommand::Abort {
            active_session_id,
            scope,
            ..
        } = envelope.command
        else {
            panic!("the idle cancel sends an abort: {sent}")
        };
        assert_eq!(active_session_id, "daemon-1");
        assert_eq!(
            scope.as_deref(),
            Some("background_cell"),
            "the idle cancel is the scoped one"
        );
        let reply = pending.lock().unwrap().remove(&envelope.id).unwrap();
        reply
            .send(DaemonResponse {
                id: Some(envelope.id),
                command: "abort".to_string(),
                success: true,
                data: None,
                error: None,
                error_info: None,
            })
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), abort)
            .await
            .expect("the scoped abort settles")
            .unwrap();
        assert!(
            commands.try_recv().is_err(),
            "the scoped abort is the only command"
        );
        assert!(
            !state.lock().await.session.as_ref().unwrap().cancelling,
            "no stop was armed"
        );
    }

    /// A peer without the capability keeps the old idle no-op: the cancel
    /// sends nothing (a bare abort would mutate the queues).
    #[tokio::test]
    async fn an_idle_cancel_without_the_capability_sends_nothing() {
        let (writer, mut commands) = mpsc::unbounded_channel::<String>();
        let (_frames_tx, frames) = mpsc::unbounded_channel();
        let link = Arc::new(DaemonLink {
            writer,
            pending: Arc::new(std::sync::Mutex::new(HashMap::new())),
            closed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            frames: Mutex::new(frames),
            protocol_version: DAEMON_PROTOCOL_VERSION,
            server_capabilities: Vec::new(),
            next_request_id: std::sync::atomic::AtomicU64::new(0),
            label: "acp",
        });
        run_background_cell_abort("daemon-1".to_string(), &link).await;
        assert!(
            commands.try_recv().is_err(),
            "a peer without the capability receives no request"
        );
    }

    #[tokio::test]
    async fn cancel_waits_while_steering_holds_its_gate() {
        let mut initial = state(Some(hosted_session()));
        initial.session.as_mut().unwrap().turn = Some(ActiveTurn {
            admission_id: "prompt-admission:1".to_string(),
            cancelled: false,
            wait_for_background_jobs: false,
        });
        let state = Arc::new(Mutex::new(initial));
        let steering = Arc::clone(&state.lock().await.session.as_ref().unwrap().steering);
        let steer_in_progress = steering.lock().await;
        let cancel = tokio::spawn({
            let state = Arc::clone(&state);
            async move { cancel_order(&json!({ "sessionId": "acp-1" }), &state).await }
        });
        tokio::task::yield_now().await;
        let guard = state.lock().await;
        let hosted = guard.session.as_ref().unwrap();
        assert!(
            !hosted.cancelling && !hosted.turn.as_ref().unwrap().cancelled,
            "cancellation waits at the steering admission gate"
        );
        drop(guard);
        drop(steer_in_progress);
        let CancelOrder::Armed(stop) = cancel.await.unwrap() else {
            panic!("the cancel starts after the steer settles");
        };
        assert_eq!(stop.admission_id.as_deref(), Some("prompt-admission:1"));
    }

    #[tokio::test]
    async fn fetch_semantic_edges_meta_wraps_edges_and_degrades_on_empty_or_error() {
        let (writer, mut commands) = mpsc::unbounded_channel::<String>();
        let (_frames_tx, frames) = mpsc::unbounded_channel();
        let pending = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let link = Arc::new(DaemonLink {
            writer,
            pending: Arc::clone(&pending),
            closed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            frames: Mutex::new(frames),
            protocol_version: DAEMON_PROTOCOL_VERSION,
            server_capabilities: Vec::new(),
            next_request_id: std::sync::atomic::AtomicU64::new(0),
            label: "acp",
        });
        let task = tokio::spawn({
            let link = Arc::clone(&link);
            async move {
                let non_empty = fetch_semantic_edges_meta(&link, "daemon-1").await;
                let empty = fetch_semantic_edges_meta(&link, "daemon-1").await;
                let errored = fetch_semantic_edges_meta(&link, "daemon-1").await;
                (non_empty, empty, errored)
            }
        });
        let replies = [
            DaemonResponse {
                id: None,
                command: "get_semantic_edges".to_string(),
                success: true,
                data: Some(json!({
                    "edges": [{
                        "source_request_id": "req-1",
                        "target_request_id": "req-2",
                        "type": "continuation",
                    }]
                })),
                error: None,
                error_info: None,
            },
            DaemonResponse {
                id: None,
                command: "get_semantic_edges".to_string(),
                success: true,
                data: Some(json!({ "edges": [] })),
                error: None,
                error_info: None,
            },
            DaemonResponse {
                id: None,
                command: "get_semantic_edges".to_string(),
                success: false,
                data: None,
                error: Some("unsupported".to_string()),
                error_info: None,
            },
        ];
        for mut response in replies {
            let sent = commands
                .recv()
                .await
                .expect("get_semantic_edges command sent");
            let envelope: DaemonCommandEnvelope = serde_json::from_str(&sent).unwrap();
            assert!(
                matches!(envelope.command, DaemonCommand::GetSemanticEdges { .. }),
                "expected GetSemanticEdges: {sent}"
            );
            response.id = Some(envelope.id.clone());
            let reply = pending.lock().unwrap().remove(&envelope.id).unwrap();
            reply.send(response).unwrap();
        }
        let (non_empty, empty, errored) = task.await.unwrap();
        assert_eq!(
            non_empty,
            Some(json!({
                "ai.prime.acp/semantic-edges-v1": {
                    "edges": [{
                        "source_request_id": "req-1",
                        "target_request_id": "req-2",
                        "type": "continuation",
                    }]
                }
            }))
        );
        assert_eq!(empty, None);
        assert_eq!(errored, None);
    }

    #[tokio::test]
    async fn session_cost_reads_the_session_stats_cost() {
        let (writer, mut commands) = mpsc::unbounded_channel::<String>();
        let (_frames_tx, frames) = mpsc::unbounded_channel();
        let pending = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let link = Arc::new(DaemonLink {
            writer,
            pending: Arc::clone(&pending),
            closed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            frames: Mutex::new(frames),
            protocol_version: DAEMON_PROTOCOL_VERSION,
            server_capabilities: Vec::new(),
            next_request_id: std::sync::atomic::AtomicU64::new(0),
            label: "acp",
        });
        let task = tokio::spawn({
            let link = Arc::clone(&link);
            async move { fetch_session_cost(&link, "daemon-1").await }
        });
        let sent = commands
            .recv()
            .await
            .expect("get_session_stats command sent");
        let envelope: DaemonCommandEnvelope = serde_json::from_str(&sent).unwrap();
        assert!(
            matches!(envelope.command, DaemonCommand::GetSessionStats { .. }),
            "expected GetSessionStats: {sent}"
        );
        // A loaded session's billed total, child spend included: no
        // message_end on this connection carried it. The context usage is
        // unknown after a compaction, and the cost still reads.
        let reply = pending.lock().unwrap().remove(&envelope.id).unwrap();
        reply
            .send(DaemonResponse {
                id: Some(envelope.id.clone()),
                command: "get_session_stats".to_string(),
                success: true,
                data: Some(json!({
                    "cost": 4.5,
                    "contextUsage": { "tokens": null, "contextWindow": 128_000, "percent": null },
                })),
                error: None,
                error_info: None,
            })
            .unwrap();
        assert_eq!(task.await.unwrap(), Some(4.5));
    }

    #[tokio::test]
    async fn cancel_during_semantic_edges_fetch_reports_cancelled_stop_reason() {
        let (sink, _drain) = mpsc::unbounded_channel();
        let mut hosted = hosted_session();
        hosted.producer = UpdateProducer::new("acp-1", sink);
        hosted.turn = Some(ActiveTurn {
            admission_id: "prompt-admission:1".to_string(),
            cancelled: false,
            wait_for_background_jobs: false,
        });
        let state = Arc::new(Mutex::new(state(Some(hosted))));
        let (writer, mut commands) = mpsc::unbounded_channel::<String>();
        let (_frames_tx, frames) = mpsc::unbounded_channel();
        let pending = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let link = Arc::new(DaemonLink {
            writer,
            pending: Arc::clone(&pending),
            closed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            frames: Mutex::new(frames),
            protocol_version: DAEMON_PROTOCOL_VERSION,
            server_capabilities: Vec::new(),
            next_request_id: std::sync::atomic::AtomicU64::new(0),
            label: "acp",
        });

        let task = tokio::spawn({
            let link = Arc::clone(&link);
            let state = Arc::clone(&state);
            async move {
                prompt_turn(
                    json!(42),
                    json!({
                        "sessionId": "acp-1",
                        "prompt": [{ "type": "text", "text": "hello" }],
                    }),
                    "prompt-admission:1",
                    &link,
                    &state,
                )
                .await
            }
        });

        let autonomous_status =
            serde_json::to_value(pa_core::autonomous::disabled_autonomous_status()).unwrap();
        let mut cancelled_during_edges = false;
        while let Some(sent) = commands.recv().await {
            let envelope: DaemonCommandEnvelope = serde_json::from_str(&sent).unwrap();
            let reply = pending.lock().unwrap().remove(&envelope.id).unwrap();
            let response = match envelope.command {
                DaemonCommand::PromptAndWait { .. } => DaemonResponse {
                    id: Some(envelope.id),
                    command: "prompt_and_wait".to_string(),
                    success: true,
                    data: None,
                    error: None,
                    error_info: None,
                },
                DaemonCommand::WaitForHeadlessCompletion { .. } => DaemonResponse {
                    id: Some(envelope.id),
                    command: "wait_for_headless_completion".to_string(),
                    success: true,
                    data: Some(autonomous_status.clone()),
                    error: None,
                    error_info: None,
                },
                DaemonCommand::GetRlmChildren { .. } => DaemonResponse {
                    id: Some(envelope.id),
                    command: "get_rlm_children".to_string(),
                    success: true,
                    data: Some(json!({ "children": [] })),
                    error: None,
                    error_info: None,
                },
                DaemonCommand::GetSessionStats { .. } => DaemonResponse {
                    id: Some(envelope.id),
                    command: "get_session_stats".to_string(),
                    success: true,
                    data: Some(json!({ "cost": 0.0 })),
                    error: None,
                    error_info: None,
                },
                DaemonCommand::GetSemanticEdges { .. } => {
                    // Simulate a `session/cancel` arriving while `get_semantic_edges` is pending.
                    let order = cancel_order(&json!({ "sessionId": "acp-1" }), &state).await;
                    assert!(
                        matches!(order, CancelOrder::Armed(_)),
                        "cancel must arm while semantic-edges fetch is pending"
                    );
                    cancelled_during_edges = true;
                    let response = DaemonResponse {
                        id: Some(envelope.id),
                        command: "get_semantic_edges".to_string(),
                        success: true,
                        data: Some(json!({ "edges": [] })),
                        error: None,
                        error_info: None,
                    };
                    reply.send(response).unwrap();
                    break;
                }
                other => panic!("unexpected daemon command: {other:?}"),
            };
            reply.send(response).unwrap();
        }
        assert!(cancelled_during_edges);
        let frame = tokio::time::timeout(std::time::Duration::from_secs(2), task)
            .await
            .expect("prompt_turn settles")
            .unwrap();
        assert_eq!(frame["id"], json!(42));
        assert_eq!(frame["result"]["stopReason"], json!("cancelled"));
    }

    struct FakeLink {
        link: Arc<DaemonLink>,
        commands: mpsc::UnboundedReceiver<String>,
        _frames_tx: mpsc::UnboundedSender<ReadFrame>,
    }

    fn fake_link_with_capabilities(capabilities: &[&str]) -> FakeLink {
        let mut fake = fake_link();
        let link = Arc::get_mut(&mut fake.link).expect("the test owns the link");
        link.server_capabilities = capabilities
            .iter()
            .map(|capability| (*capability).to_string())
            .collect();
        fake
    }

    fn fake_link() -> FakeLink {
        let (writer, commands) = mpsc::unbounded_channel::<String>();
        let (frames_tx, frames) = mpsc::unbounded_channel();
        let link = Arc::new(DaemonLink {
            writer,
            pending: Arc::new(std::sync::Mutex::new(HashMap::new())),
            closed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            frames: Mutex::new(frames),
            protocol_version: DAEMON_PROTOCOL_VERSION,
            server_capabilities: Vec::new(),
            next_request_id: std::sync::atomic::AtomicU64::new(0),
            label: "acp",
        });
        FakeLink {
            link,
            commands,
            _frames_tx: frames_tx,
        }
    }

    impl FakeLink {
        async fn expect(
            &mut self,
            respond: impl Fn(DaemonCommand) -> Option<DaemonResponse>,
        ) -> DaemonCommand {
            let line =
                tokio::time::timeout(std::time::Duration::from_secs(2), self.commands.recv())
                    .await
                    .expect("a command arrives")
                    .expect("the link stays open");
            let envelope: DaemonCommandEnvelope = serde_json::from_str(&line).unwrap();
            let id = envelope.id.clone();
            if let Some(response) = respond(envelope.command.clone()) {
                self.link
                    .pending
                    .lock()
                    .unwrap()
                    .remove(&id)
                    .expect("the round trip is pending")
                    .send(response)
                    .expect("the answer lands");
            }
            envelope.command
        }
    }

    fn daemon_response(command: &str, data: Option<Value>) -> DaemonResponse {
        DaemonResponse {
            id: None,
            command: command.to_string(),
            success: true,
            data,
            error: None,
            error_info: None,
        }
    }

    /// The armed stop sequence reaches a parked auto-backgrounded cell:
    /// after the queue clear, the stop sends the scoped `background_cell`
    /// abort — the cancelled prompt's settlement holds on the headless
    /// barrier, which waits the cell out, so only the scoped abort
    /// releases it with the stop instead of the cell's natural end.
    #[tokio::test]
    async fn the_stop_sequence_aborts_a_parked_background_cell() {
        let mut fake = fake_link_with_capabilities(&["background_cell_abort"]);
        let state = Arc::new(Mutex::new(state(Some(hosted_session()))));
        let stop = CancelStop {
            acp_session_id: "acp-1".to_string(),
            daemon_session_id: "daemon-1".to_string(),
            admission_id: Some("adm-1".to_string()),
            stop_background_bash: false,
            done: tokio::sync::watch::channel(false).0,
        };
        let stop_run = tokio::spawn({
            let link = Arc::clone(&fake.link);
            let state = Arc::clone(&state);
            async move { run_cancel_stop(stop, &link, &state).await }
        });
        let mut scoped_aborts = 0;
        loop {
            let command = fake
                .expect(|command| match &command {
                    DaemonCommand::AcquireSessionInputPause { .. } => Some(daemon_response(
                        "acquire_session_input_pause",
                        Some(json!({ "pauseId": "pause-1" })),
                    )),
                    DaemonCommand::Abort { scope, .. } => {
                        assert_eq!(
                            scope.as_deref(),
                            Some("background_cell"),
                            "the stop's abort is the scoped one: {command:?}"
                        );
                        Some(daemon_response(
                            "abort",
                            Some(json!({ "stoppedBackgroundCell": true })),
                        ))
                    }
                    DaemonCommand::WaitForIdle { .. } => {
                        Some(daemon_response("wait_for_idle", None))
                    }
                    DaemonCommand::GetRlmChildren { .. } => Some(daemon_response(
                        "get_rlm_children",
                        Some(json!({ "children": [] })),
                    )),
                    DaemonCommand::ReleaseSessionInputPause { .. } => {
                        Some(daemon_response("release_session_input_pause", None))
                    }
                    DaemonCommand::AbortAndClearQueue { .. } => {
                        Some(daemon_response("abort_and_clear_queue", None))
                    }
                    DaemonCommand::CancelPromptAdmission { .. } => {
                        Some(daemon_response("cancel_prompt_admission", None))
                    }
                    other => panic!("unexpected command: {other:?}"),
                })
                .await;
            match command {
                DaemonCommand::Abort {
                    active_session_id, ..
                } => {
                    assert_eq!(active_session_id, "daemon-1");
                    scoped_aborts += 1;
                }
                DaemonCommand::GetRlmChildren { .. } => break,
                _ => {}
            }
        }
        let release = fake
            .expect(|_| Some(daemon_response("release_session_input_pause", None)))
            .await;
        assert!(matches!(
            release,
            DaemonCommand::ReleaseSessionInputPause { .. }
        ));
        tokio::time::timeout(std::time::Duration::from_secs(2), stop_run)
            .await
            .expect("the stop settles")
            .unwrap();
        assert_eq!(
            scoped_aborts, 1,
            "the stop sends exactly one scoped background-cell abort"
        );
    }

    #[tokio::test]
    async fn continuation_turn_error_fails_prompt_instead_of_end_turn() {
        let (sink, mut updates_rx) = mpsc::unbounded_channel();
        let mut hosted = hosted_session();
        hosted.producer = UpdateProducer::new("acp-1", sink);
        hosted.producer.commit_session_new_response().await;
        let state = Arc::new(Mutex::new(state(Some(hosted))));
        let admission_id = admit_prompt(&json!({ "sessionId": "acp-1" }), &state)
            .await
            .unwrap();
        let mut fake = fake_link();

        let prompt_task = tokio::spawn({
            let link = Arc::clone(&fake.link);
            let state = Arc::clone(&state);
            let admission_id = admission_id.clone();
            async move {
                prompt_turn(
                    json!(7),
                    json!({ "sessionId": "acp-1", "prompt": [{ "type": "text", "text": "go" }] }),
                    &admission_id,
                    &link,
                    &state,
                )
                .await
            }
        });

        let cmd = fake
            .expect(|_| Some(daemon_response("prompt_and_wait", None)))
            .await;
        assert!(matches!(cmd, DaemonCommand::PromptAndWait { .. }));

        let mut status = serde_json::to_value(pa_core::autonomous::disabled_autonomous_status())
            .expect("status serializes");
        status["outstandingBackgroundJobs"] = json!(0);
        status["lastTurnError"] = json!("401 unauthorized");
        let cmd = fake
            .expect(move |_| {
                Some(daemon_response(
                    "wait_for_headless_completion",
                    Some(status.clone()),
                ))
            })
            .await;
        assert!(matches!(
            cmd,
            DaemonCommand::WaitForHeadlessCompletion { .. }
        ));

        let reply = tokio::time::timeout(std::time::Duration::from_secs(2), prompt_task)
            .await
            .expect("prompt settles")
            .unwrap();
        assert_eq!(reply["error"]["code"], jsonrpc::INTERNAL_ERROR);
        assert_eq!(reply["error"]["data"]["kind"], "authentication");
        assert!(reply["error"]["data"]["details"]
            .as_str()
            .unwrap_or_default()
            .contains("401 unauthorized"));

        let boundary = updates_rx
            .try_recv()
            .expect("error boundary notification published");
        let meta = &boundary["params"]["update"]["_meta"]["ai.primeintellect.prime-agent"];
        assert_eq!(meta["phase"], "responseBoundary");
        assert_eq!(meta["outcome"], "error");
        assert_eq!(meta["terminalQuiescenceExpected"], false);
    }

    #[tokio::test]
    async fn session_binding_rehosts_and_filters_stale_active_session_events() {
        let (sink, mut updates_rx) = mpsc::unbounded_channel();
        let mut hosted = hosted_session();
        hosted.producer = UpdateProducer::new("acp-1", sink);
        hosted.producer.commit_session_new_response().await;
        let mut st = state(Some(hosted));
        st.binding.active_session_id = "daemon-1".to_string();
        let state = Arc::new(Mutex::new(st));
        let mut fake = fake_link();

        assert!(
            handle_session_binding_frame(&fake.link, &state, "daemon-1", "daemon-2").await,
            "matching supersede frame rebinds"
        );
        let attach = fake.expect(|_| Some(daemon_response("attach", None))).await;
        assert!(matches!(
            attach,
            DaemonCommand::Attach { active_session_id, .. } if active_session_id == "daemon-2"
        ));
        {
            let guard = state.lock().await;
            assert_eq!(guard.binding.active_session_id, "daemon-2");
            assert_eq!(
                guard.session.as_ref().unwrap().daemon_active_session_id,
                "daemon-2"
            );
        }

        // Event from the superseded worker is dropped.
        handle_session_event_frame(
            &fake.link,
            &state,
            &json!({
                "type": "session_event",
                "activeSessionId": "daemon-1",
                "event": {
                    "type": "message_update",
                    "message": { "role": "assistant" },
                    "assistantMessageEvent": { "type": "text_delta", "delta": "stale" },
                },
            }),
        )
        .await;
        assert!(
            updates_rx.try_recv().is_err(),
            "stale activeSessionId frame must be filtered"
        );

        // Event from the live worker is delivered.
        handle_session_event_frame(
            &fake.link,
            &state,
            &json!({
                "type": "session_event",
                "activeSessionId": "daemon-2",
                "event": {
                    "type": "message_update",
                    "message": { "role": "assistant" },
                    "assistantMessageEvent": { "type": "text_delta", "delta": "live" },
                },
            }),
        )
        .await;
        let live = updates_rx.try_recv().expect("live event delivered");
        assert_eq!(live["params"]["update"]["content"]["text"], "live");
    }

    #[tokio::test]
    async fn session_new_reconciles_rehost_during_admission() {
        let mut st = state(None);
        st.binding = DaemonBinding {
            active_session_id: "daemon-1".to_string(),
            session_id: "session-1".to_string(),
            cwd: PathBuf::from("/tmp"),
            client_owned: true,
            mcp_owner_id: "owner-1".to_string(),
        };
        let state = Arc::new(Mutex::new(st));
        let mut fake = fake_link();
        let (tx, mut rx) = mpsc::unbounded_channel();

        let task = tokio::spawn({
            let link = Arc::clone(&fake.link);
            let state = Arc::clone(&state);
            async move {
                handle_session_new(json!(11), json!({ "mcpServers": [] }), &link, &state, tx).await;
            }
        });

        let _ = fake
            .expect(|_| Some(daemon_response("get_connection_state", Some(json!({})))))
            .await;

        // Re-host arrives while `session/new` is awaiting `get_available_models`
        // with `guard.session == None`: `guard.binding` updates to `daemon-2`.
        assert!(
            handle_session_binding_frame(&fake.link, &state, "daemon-1", "daemon-2").await,
            "supersede frame updates guard.binding during admission"
        );

        let mut saw_attach = false;
        let mut saw_models = false;
        let mut saw_children = false;
        for _ in 0..3 {
            let cmd = fake
                .expect(|cmd| match cmd {
                    DaemonCommand::GetAvailableModels { .. } => Some(daemon_response(
                        "get_available_models",
                        Some(json!({ "models": [] })),
                    )),
                    DaemonCommand::Attach { .. } => Some(daemon_response("attach", None)),
                    DaemonCommand::GetRlmChildren { .. } => Some(daemon_response(
                        "get_rlm_children",
                        Some(json!({ "children": [] })),
                    )),
                    other => panic!("unexpected command during admission: {other:?}"),
                })
                .await;
            match cmd {
                DaemonCommand::GetAvailableModels { .. } => saw_models = true,
                DaemonCommand::Attach {
                    active_session_id, ..
                } => {
                    assert_eq!(active_session_id, "daemon-2");
                    saw_attach = true;
                }
                DaemonCommand::GetRlmChildren {
                    active_session_id, ..
                } => {
                    assert_eq!(
                        active_session_id, "daemon-2",
                        "rlm children fetch must target the re-hosted worker"
                    );
                    saw_children = true;
                }
                _ => {}
            }
        }
        assert!(saw_attach && saw_models && saw_children);

        tokio::time::timeout(std::time::Duration::from_secs(2), task)
            .await
            .expect("session/new settles")
            .unwrap();
        let reply = rx.try_recv().expect("session/new response queued");
        assert_eq!(reply["id"], 11);

        {
            let guard = state.lock().await;
            assert_eq!(guard.binding.active_session_id, "daemon-2");
            assert_eq!(
                guard.session.as_ref().unwrap().daemon_active_session_id,
                "daemon-2"
            );
        }

        // Events from the superseded worker are dropped; replacement worker events land.
        handle_session_event_frame(
            &fake.link,
            &state,
            &json!({
                "type": "session_event",
                "activeSessionId": "daemon-1",
                "event": {
                    "type": "message_update",
                    "message": { "role": "assistant" },
                    "assistantMessageEvent": { "type": "text_delta", "delta": "stale" },
                },
            }),
        )
        .await;
        assert!(
            rx.try_recv().is_err(),
            "stale worker event must be filtered after re-hosted admission"
        );

        handle_session_event_frame(
            &fake.link,
            &state,
            &json!({
                "type": "session_event",
                "activeSessionId": "daemon-2",
                "event": {
                    "type": "message_update",
                    "message": { "role": "assistant" },
                    "assistantMessageEvent": { "type": "text_delta", "delta": "live" },
                },
            }),
        )
        .await;
        let live = rx.try_recv().expect("replacement worker event delivered");
        assert_eq!(live["params"]["update"]["content"]["text"], "live");
    }

    #[tokio::test]
    async fn prompt_turn_waits_for_rehost_attach_before_sending_prompt_and_wait() {
        let (sink, _updates_rx) = mpsc::unbounded_channel();
        let mut hosted = hosted_session();
        hosted.producer = UpdateProducer::new("acp-1", sink);
        hosted.producer.commit_session_new_response().await;
        let mut st = state(Some(hosted));
        st.binding.active_session_id = "daemon-1".to_string();
        let state = Arc::new(Mutex::new(st));
        let admission_id = admit_prompt(&json!({ "sessionId": "acp-1" }), &state)
            .await
            .unwrap();
        let mut fake = fake_link();

        assert!(
            handle_session_binding_frame(&fake.link, &state, "daemon-1", "daemon-2").await,
            "supersede frame rebinds and spawns attach"
        );

        let prompt_task = tokio::spawn({
            let link = Arc::clone(&fake.link);
            let state = Arc::clone(&state);
            let admission_id = admission_id.clone();
            async move {
                prompt_turn(
                    json!(8),
                    json!({ "sessionId": "acp-1", "prompt": [{ "type": "text", "text": "go" }] }),
                    &admission_id,
                    &link,
                    &state,
                )
                .await
            }
        });

        // Capture the in-flight `attach` command without answering it yet.
        let line = tokio::time::timeout(std::time::Duration::from_secs(2), fake.commands.recv())
            .await
            .expect("attach command arrives")
            .expect("link stays open");
        let attach_envelope: DaemonCommandEnvelope = serde_json::from_str(&line).unwrap();
        assert!(matches!(
            attach_envelope.command,
            DaemonCommand::Attach { ref active_session_id, .. } if active_session_id == "daemon-2"
        ));

        // While `attach` has not completed, `PromptAndWait` must not be sent.
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), fake.commands.recv())
                .await
                .is_err(),
            "prompt_turn must wait for re-host attach before sending PromptAndWait"
        );

        // Completing `attach` unblocks `PromptAndWait` targeting the replacement worker.
        fake.link
            .pending
            .lock()
            .unwrap()
            .remove(&attach_envelope.id)
            .expect("attach round trip is pending")
            .send(daemon_response("attach", None))
            .expect("attach response lands");

        let cmd = fake
            .expect(|_| Some(daemon_response("prompt_and_wait", None)))
            .await;
        assert!(matches!(
            cmd,
            DaemonCommand::PromptAndWait { active_session_id, .. } if active_session_id == "daemon-2"
        ));

        let mut status = serde_json::to_value(pa_core::autonomous::disabled_autonomous_status())
            .expect("status serializes");
        status["outstandingBackgroundJobs"] = json!(0);
        for _ in 0..2 {
            let status_reply = status.clone();
            let cmd = fake
                .expect(move |_| {
                    Some(daemon_response(
                        "wait_for_headless_completion",
                        Some(status_reply.clone()),
                    ))
                })
                .await;
            assert!(matches!(
                cmd,
                DaemonCommand::WaitForHeadlessCompletion { .. }
            ));

            let cmd = fake
                .expect(|_| {
                    Some(daemon_response(
                        "get_rlm_children",
                        Some(json!({ "children": [] })),
                    ))
                })
                .await;
            assert!(matches!(
                cmd,
                DaemonCommand::GetRlmChildren { active_session_id, .. } if active_session_id == "daemon-2"
            ));
        }

        let cmd = fake
            .expect(|_| Some(daemon_response("get_session_stats", None)))
            .await;
        assert!(matches!(
            cmd,
            DaemonCommand::GetSessionStats { active_session_id, .. } if active_session_id == "daemon-2"
        ));

        let cmd = fake
            .expect(|_| Some(daemon_response("get_semantic_edges", None)))
            .await;
        assert!(matches!(
            cmd,
            DaemonCommand::GetSemanticEdges { active_session_id, .. } if active_session_id == "daemon-2"
        ));

        let reply = tokio::time::timeout(std::time::Duration::from_secs(2), prompt_task)
            .await
            .expect("prompt settles")
            .unwrap();
        assert_eq!(reply["result"]["stopReason"], "end_turn");
    }

    #[tokio::test]
    async fn session_load_reconciles_rehost_during_admission() {
        let mut st = state(None);
        st.pending_load_active_session_id = Some("loaded-1".to_string());
        st.binding = DaemonBinding {
            active_session_id: "startup-1".to_string(),
            session_id: "session-0".to_string(),
            cwd: PathBuf::from("/tmp"),
            client_owned: true,
            mcp_owner_id: "owner-1".to_string(),
        };
        let state = Arc::new(Mutex::new(st));
        let mut fake = fake_link();
        let (tx, mut rx) = mpsc::unbounded_channel();
        assert!(reserve_session_slot(&json!(12), &state, &tx).await);

        let loaded = DaemonBinding {
            active_session_id: "loaded-1".to_string(),
            session_id: "session-loaded".to_string(),
            cwd: PathBuf::from("/tmp"),
            client_owned: false,
            mcp_owner_id: "owner-1".to_string(),
        };
        let task = tokio::spawn({
            let link = Arc::clone(&fake.link);
            let state = Arc::clone(&state);
            async move {
                admit_session(
                    json!(12),
                    types::NewSessionParams::parse(&json!({ "mcpServers": [] })),
                    loaded,
                    Some(Vec::new()),
                    &link,
                    &state,
                    tx,
                )
                .await;
            }
        });

        let cmd = fake
            .expect(|_| Some(daemon_response("get_connection_state", Some(json!({})))))
            .await;
        assert!(matches!(
            cmd,
            DaemonCommand::GetConnectionState { active_session_id, .. } if active_session_id == "loaded-1"
        ));

        // Re-host for the loaded candidate arrives while `session/load` is
        // awaiting `get_available_models` with `guard.session == None` and
        // `guard.binding` still pointing at `startup-1`.
        assert!(
            handle_session_binding_frame(&fake.link, &state, "loaded-1", "loaded-2").await,
            "supersede frame for an in-flight session/load candidate must not be dropped"
        );

        let mut saw_attach = false;
        let mut saw_models = false;
        let mut saw_children = false;
        let mut saw_complete_startup = false;
        for _ in 0..4 {
            let cmd = fake
                .expect(|cmd| match cmd {
                    DaemonCommand::GetAvailableModels { .. } => Some(daemon_response(
                        "get_available_models",
                        Some(json!({ "models": [] })),
                    )),
                    DaemonCommand::Attach { .. } => Some(daemon_response("attach", None)),
                    DaemonCommand::GetRlmChildren { .. } => Some(daemon_response(
                        "get_rlm_children",
                        Some(json!({ "children": [] })),
                    )),
                    DaemonCommand::CompleteOwnedSession { .. } => {
                        Some(daemon_response("complete_owned_session", None))
                    }
                    other => panic!("unexpected command during session/load admission: {other:?}"),
                })
                .await;
            match cmd {
                DaemonCommand::GetAvailableModels { .. } => saw_models = true,
                DaemonCommand::Attach {
                    active_session_id, ..
                } => {
                    assert_eq!(active_session_id, "loaded-2");
                    saw_attach = true;
                }
                DaemonCommand::GetRlmChildren {
                    active_session_id, ..
                } => {
                    assert_eq!(
                        active_session_id, "loaded-2",
                        "rlm children fetch must target the re-hosted loaded worker"
                    );
                    saw_children = true;
                }
                DaemonCommand::CompleteOwnedSession {
                    active_session_id, ..
                } => {
                    assert_eq!(active_session_id, "startup-1");
                    saw_complete_startup = true;
                }
                _ => {}
            }
        }
        assert!(saw_attach && saw_models && saw_children && saw_complete_startup);

        tokio::time::timeout(std::time::Duration::from_secs(2), task)
            .await
            .expect("session/load settles")
            .unwrap();
        let reply = rx.try_recv().expect("session/load response queued");
        assert_eq!(reply["id"], 12);

        {
            let guard = state.lock().await;
            assert_eq!(guard.binding.active_session_id, "loaded-2");
            assert_eq!(
                guard.session.as_ref().unwrap().daemon_active_session_id,
                "loaded-2"
            );
            assert!(guard.pending_load_active_session_id.is_none());
        }

        // Events from the superseded loaded worker are dropped; replacement events land.
        handle_session_event_frame(
            &fake.link,
            &state,
            &json!({
                "type": "session_event",
                "activeSessionId": "loaded-1",
                "event": {
                    "type": "message_update",
                    "message": { "role": "assistant" },
                    "assistantMessageEvent": { "type": "text_delta", "delta": "stale" },
                },
            }),
        )
        .await;
        assert!(
            rx.try_recv().is_err(),
            "stale loaded worker event must be filtered after re-hosted admission"
        );

        handle_session_event_frame(
            &fake.link,
            &state,
            &json!({
                "type": "session_event",
                "activeSessionId": "loaded-2",
                "event": {
                    "type": "message_update",
                    "message": { "role": "assistant" },
                    "assistantMessageEvent": { "type": "text_delta", "delta": "live" },
                },
            }),
        )
        .await;
        let live = rx
            .try_recv()
            .expect("replacement loaded worker event delivered");
        assert_eq!(live["params"]["update"]["content"]["text"], "live");
    }

    #[tokio::test]
    async fn rlm_child_updates_follow_active_turn_and_config_events_refresh() {
        let (sink, mut updates_rx) = mpsc::unbounded_channel();
        let mut hosted = hosted_session();
        hosted.producer = UpdateProducer::new("acp-1", sink);
        hosted.producer.commit_session_new_response().await;
        let producer = Arc::clone(&hosted.producer);
        let state = Arc::new(Mutex::new(state(Some(hosted))));
        let mut fake = fake_link();

        let turn1 = producer.begin_prompt().await;
        assert_eq!(turn1, 1);
        handle_session_event_frame(
            &fake.link,
            &state,
            &json!({
                "type": "session_event",
                "activeSessionId": "daemon-1",
                "event": {
                    "type": "rlm_child_update",
                    "child": { "id": "child-1", "status": "running" },
                },
            }),
        )
        .await;
        let first = updates_rx.try_recv().expect("running child update");
        assert_eq!(
            first["params"]["update"]["_meta"]["ai.primeintellect.prime-agent"]["promptTurnId"],
            1
        );

        producer.finish_prompt(turn1).await;
        handle_session_event_frame(
            &fake.link,
            &state,
            &json!({
                "type": "session_event",
                "activeSessionId": "daemon-1",
                "event": {
                    "type": "rlm_child_update",
                    "child": { "id": "child-1", "status": "completed" },
                },
            }),
        )
        .await;
        let late = updates_rx.try_recv().expect("late child update");
        assert_eq!(
            late["params"]["update"]["_meta"]["ai.primeintellect.prime-agent"]["promptTurnId"], 0,
            "post-terminal child update resumes turn 0 instead of stamping sealed turn 1"
        );

        let turn2 = producer.begin_prompt().await;
        assert_eq!(turn2, 2);
        handle_session_event_frame(
            &fake.link,
            &state,
            &json!({
                "type": "session_event",
                "activeSessionId": "daemon-1",
                "event": {
                    "type": "rlm_child_update",
                    "child": { "id": "child-1", "status": "running" },
                },
            }),
        )
        .await;
        let reused = updates_rx
            .try_recv()
            .expect("persistent child update in turn 2");
        assert_eq!(
            reused["params"]["update"]["_meta"]["ai.primeintellect.prime-agent"]["promptTurnId"], 2,
            "persistent child messaged in turn 2 stamps turn 2"
        );
        producer.finish_prompt(turn2).await;

        // `thinking_level_changed` triggers a background config refresh.
        handle_session_event_frame(
            &fake.link,
            &state,
            &json!({
                "type": "session_event",
                "activeSessionId": "daemon-1",
                "event": { "type": "thinking_level_changed", "level": "high" },
            }),
        )
        .await;
        let cmd = fake
            .expect(|_| {
                Some(daemon_response(
                    "get_connection_state",
                    Some(json!({
                        "model": { "provider": "openai", "id": "gpt-5", "name": "GPT-5" },
                        "thinkingLevel": "high",
                        "availableThinkingLevels": ["off", "low", "high"],
                    })),
                ))
            })
            .await;
        assert!(matches!(cmd, DaemonCommand::GetConnectionState { .. }));
        let config_frame =
            tokio::time::timeout(std::time::Duration::from_secs(2), updates_rx.recv())
                .await
                .expect("config_option_update published")
                .unwrap();
        assert_eq!(
            config_frame["params"]["update"]["sessionUpdate"],
            "config_option_update"
        );

        // `model_change` also triggers a background config refresh.
        handle_session_event_frame(
            &fake.link,
            &state,
            &json!({
                "type": "session_event",
                "activeSessionId": "daemon-1",
                "event": { "type": "model_change", "provider": "openai", "modelId": "gpt-5-mini" },
            }),
        )
        .await;
        let cmd = fake
            .expect(|_| {
                Some(daemon_response(
                    "get_connection_state",
                    Some(json!({
                        "model": { "provider": "openai", "id": "gpt-5-mini", "name": "GPT-5 Mini" },
                        "thinkingLevel": "low",
                        "availableThinkingLevels": ["off", "low", "high"],
                    })),
                ))
            })
            .await;
        assert!(matches!(cmd, DaemonCommand::GetConnectionState { .. }));
        let config_frame =
            tokio::time::timeout(std::time::Duration::from_secs(2), updates_rx.recv())
                .await
                .expect("config_option_update published on model_change")
                .unwrap();
        assert_eq!(
            config_frame["params"]["update"]["sessionUpdate"],
            "config_option_update"
        );
    }

    #[tokio::test]
    async fn session_new_releases_inherited_input_pause_before_sending_response() {
        let mut st = state(None);
        st.closed_input_pause_id = Some("pause-42".to_string());
        st.closed_input_pause_key = Some("key-42".to_string());
        st.binding = DaemonBinding {
            active_session_id: "daemon-1".to_string(),
            session_id: "session-1".to_string(),
            cwd: PathBuf::from("/tmp"),
            client_owned: true,
            mcp_owner_id: "owner-1".to_string(),
        };
        let state = Arc::new(Mutex::new(st));
        let mut fake = fake_link();
        let (tx, mut rx) = mpsc::unbounded_channel();

        let task = tokio::spawn({
            let link = Arc::clone(&fake.link);
            let state = Arc::clone(&state);
            async move {
                handle_session_new(json!(10), json!({ "mcpServers": [] }), &link, &state, tx).await;
            }
        });

        let _ = fake
            .expect(|_| Some(daemon_response("get_connection_state", Some(json!({})))))
            .await;
        let _ = fake
            .expect(|_| {
                Some(daemon_response(
                    "get_available_models",
                    Some(json!({ "models": [] })),
                ))
            })
            .await;
        let _ = fake
            .expect(|_| {
                Some(daemon_response(
                    "get_rlm_children",
                    Some(json!({ "children": [] })),
                ))
            })
            .await;

        // `release_session_input_pause` must arrive BEFORE any `session/new` response is queued.
        let release_cmd = fake
            .expect(|_| {
                assert!(
                    rx.is_empty(),
                    "session/new response must not precede release_session_input_pause"
                );
                Some(daemon_response("release_session_input_pause", None))
            })
            .await;
        assert!(matches!(
            release_cmd,
            DaemonCommand::ReleaseSessionInputPause { pause_id, .. } if pause_id == "pause-42"
        ));

        tokio::time::timeout(std::time::Duration::from_secs(2), task)
            .await
            .expect("session/new settles")
            .unwrap();
        let reply = rx
            .try_recv()
            .expect("session/new response queued after release");
        assert_eq!(reply["id"], 10);
        assert!(reply["result"]["sessionId"].as_str().is_some());
        assert!(state.lock().await.closed_input_pause_id.is_none());
    }

    #[tokio::test]
    async fn session_rename_routes_to_set_session_name_and_validates_title() {
        let state = Arc::new(Mutex::new(state(Some(hosted_session()))));
        let mut fake = fake_link();
        let (tx, mut rx) = mpsc::unbounded_channel();

        // Blank title is rejected with INVALID_PARAMS before hitting the daemon.
        handle_session_rename(
            json!(1),
            json!({ "sessionId": "acp-1", "title": "   " }),
            &fake.link,
            &state,
            tx.clone(),
        )
        .await;
        let bad = rx.try_recv().expect("invalid params reply");
        assert_eq!(bad["error"]["code"], jsonrpc::INVALID_PARAMS);

        // Valid `_session/rename` trims title and dispatches `SetSessionName`.
        let rename_task = tokio::spawn({
            let link = Arc::clone(&fake.link);
            let state = Arc::clone(&state);
            async move {
                handle_session_rename(
                    json!(2),
                    json!({ "sessionId": "acp-1", "title": "  My Bench Task  " }),
                    &link,
                    &state,
                    tx,
                )
                .await;
            }
        });
        let cmd = fake
            .expect(|_| Some(daemon_response("set_session_name", None)))
            .await;
        assert!(matches!(
            cmd,
            DaemonCommand::SetSessionName {
                active_session_id,
                name,
                ..
            } if active_session_id == "daemon-1" && name == "My Bench Task"
        ));
        rename_task.await.unwrap();
        let ok = rx.try_recv().expect("rename response");
        assert_eq!(ok["id"], 2);
        assert_eq!(ok["result"], json!({ "title": "My Bench Task" }));
    }

    #[tokio::test]
    async fn open_saved_session_attach_error_after_rehost_avoids_deadlock_and_protects_bound_worker(
    ) {
        let dir = tempfile::tempdir().unwrap();
        let session_path = dir.path().join("saved-session.jsonl");
        std::fs::write(&session_path, "{\"type\":\"session\",\"id\":\"saved-1\"}\n").unwrap();
        let params = types::NewSessionParams::parse(&json!({
            "cwd": dir.path().display().to_string(),
            "mcpServers": []
        }));
        let catalog_row = json!({
            "sessions": [{
                "id": "saved-1",
                "path": session_path.display().to_string(),
                "cwd": dir.path().display().to_string(),
                "rlmDepth": 0,
                "messageCount": 1
            }]
        });

        // Case 1: attach fails AFTER pending_load_active_session_id moved to a
        // distinct replacement worker -> must NOT deadlock on `state` and must
        // detach the replacement worker.
        let mut st1 = state(None);
        st1.binding = DaemonBinding {
            active_session_id: "daemon-bound".to_string(),
            session_id: "bound-1".to_string(),
            cwd: dir.path().to_path_buf(),
            client_owned: true,
            mcp_owner_id: "owner-1".to_string(),
        };
        let state1 = Arc::new(Mutex::new(st1));
        let mut fake1 = fake_link();
        let params1 = params.clone();
        let task1 = tokio::spawn({
            let link = Arc::clone(&fake1.link);
            let state = Arc::clone(&state1);
            async move {
                let opts = DaemonAcpOptions {
                    socket_path: PathBuf::from("/tmp/acp-test.sock"),
                    actual_cwd: PathBuf::from("/tmp"),
                    product_version: "0.0.0-test".to_string(),
                    create: serde_json::from_value(json!({ "type": "create", "config": {} }))
                        .unwrap(),
                    wait_for_background_jobs: false,
                };
                crate::acp::sessions::open_saved_session(
                    &json!(1),
                    "saved-1",
                    &params1,
                    &link,
                    &state,
                    &opts,
                )
                .await
            }
        });
        let cat1 = catalog_row.clone();
        let _ = fake1
            .expect(move |cmd| {
                assert!(matches!(cmd, DaemonCommand::ListSavedSessions { .. }));
                Some(daemon_response("list_saved_sessions", Some(cat1.clone())))
            })
            .await;
        let _ = fake1
            .expect(|cmd| {
                assert!(matches!(cmd, DaemonCommand::Create { .. }));
                Some(daemon_response(
                    "create",
                    Some(json!({
                        "activeSessionId": "daemon-load-1",
                        "sessionId": "saved-1",
                        "cwd": dir.path().display().to_string()
                    })),
                ))
            })
            .await;
        let state1_rehost = Arc::clone(&state1);
        let _ = fake1
            .expect(move |cmd| {
                assert!(matches!(cmd, DaemonCommand::Attach { .. }));
                state1_rehost
                    .try_lock()
                    .expect("state free during attach")
                    .pending_load_active_session_id = Some("daemon-load-rehosted".to_string());
                Some(DaemonResponse {
                    id: None,
                    command: "attach".to_string(),
                    success: false,
                    data: None,
                    error: Some("superseded".to_string()),
                    error_info: None,
                })
            })
            .await;
        let detach_cmd = fake1
            .expect(|cmd| {
                assert!(matches!(
                    cmd,
                    DaemonCommand::Detach { active_session_id: Some(id), .. }
                        if id == "daemon-load-rehosted"
                ));
                Some(daemon_response("detach", None))
            })
            .await;
        assert!(matches!(detach_cmd, DaemonCommand::Detach { .. }));
        let res1 = tokio::time::timeout(std::time::Duration::from_secs(2), task1)
            .await
            .expect("must not deadlock when state mutex was taken before wait_for_rehost_attach")
            .unwrap();
        assert!(res1.is_err());

        // Case 2: supersede moves pending_load_active_session_id onto the
        // connection's ALREADY-BOUND worker -> must NOT detach `"daemon-bound"`.
        let mut st2 = state(None);
        st2.binding = DaemonBinding {
            active_session_id: "daemon-bound".to_string(),
            session_id: "bound-1".to_string(),
            cwd: dir.path().to_path_buf(),
            client_owned: true,
            mcp_owner_id: "owner-1".to_string(),
        };
        let state2 = Arc::new(Mutex::new(st2));
        let mut fake2 = fake_link();
        let task2 = tokio::spawn({
            let link = Arc::clone(&fake2.link);
            let state = Arc::clone(&state2);
            async move {
                let opts = DaemonAcpOptions {
                    socket_path: PathBuf::from("/tmp/acp-test.sock"),
                    actual_cwd: PathBuf::from("/tmp"),
                    product_version: "0.0.0-test".to_string(),
                    create: serde_json::from_value(json!({ "type": "create", "config": {} }))
                        .unwrap(),
                    wait_for_background_jobs: false,
                };
                crate::acp::sessions::open_saved_session(
                    &json!(2),
                    "saved-1",
                    &params,
                    &link,
                    &state,
                    &opts,
                )
                .await
            }
        });
        let _ = fake2
            .expect(move |cmd| {
                assert!(matches!(cmd, DaemonCommand::ListSavedSessions { .. }));
                Some(daemon_response(
                    "list_saved_sessions",
                    Some(catalog_row.clone()),
                ))
            })
            .await;
        let _ = fake2
            .expect(|_| {
                Some(daemon_response(
                    "create",
                    Some(json!({
                        "activeSessionId": "daemon-load-2",
                        "sessionId": "saved-1",
                        "cwd": dir.path().display().to_string()
                    })),
                ))
            })
            .await;
        let state2_rehost = Arc::clone(&state2);
        let _ = fake2
            .expect(move |cmd| {
                assert!(matches!(cmd, DaemonCommand::Attach { .. }));
                state2_rehost
                    .try_lock()
                    .expect("state free during attach")
                    .pending_load_active_session_id = Some("daemon-bound".to_string());
                Some(DaemonResponse {
                    id: None,
                    command: "attach".to_string(),
                    success: false,
                    data: None,
                    error: Some("superseded onto bound".to_string()),
                    error_info: None,
                })
            })
            .await;
        let res2 = tokio::time::timeout(std::time::Duration::from_secs(2), task2)
            .await
            .expect("must settle without detaching bound worker")
            .unwrap();
        assert!(res2.is_err());
        assert!(
            fake2.commands.try_recv().is_err(),
            "must NOT send Detach for the connection's already-bound live worker"
        );
    }

    #[tokio::test]
    async fn same_session_reload_after_worker_replacement_releases_closed_input_pause() {
        let mut st = state(None);
        st.closed_input_pause_id = Some("pause-77".to_string());
        st.closed_input_pause_key = Some("key-77".to_string());
        st.pending_load_active_session_id = Some("daemon-new".to_string());
        st.binding = DaemonBinding {
            active_session_id: "daemon-old".to_string(),
            session_id: "session-same".to_string(),
            cwd: PathBuf::from("/tmp"),
            client_owned: true,
            mcp_owner_id: "owner-1".to_string(),
        };
        let state = Arc::new(Mutex::new(st));
        let mut fake = fake_link();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let replacement = DaemonBinding {
            active_session_id: "daemon-new".to_string(),
            session_id: "session-same".to_string(),
            cwd: PathBuf::from("/tmp"),
            client_owned: false,
            mcp_owner_id: "owner-1".to_string(),
        };

        let task = tokio::spawn({
            let link = Arc::clone(&fake.link);
            let state = Arc::clone(&state);
            async move {
                let params = types::NewSessionParams::parse(&json!({ "mcpServers": [] }));
                admit_session(
                    json!(99),
                    params,
                    replacement,
                    Some(Vec::new()),
                    &link,
                    &state,
                    tx,
                )
                .await;
            }
        });

        let _ = fake
            .expect(|_| Some(daemon_response("get_connection_state", Some(json!({})))))
            .await;
        let _ = fake
            .expect(|_| {
                Some(daemon_response(
                    "get_available_models",
                    Some(json!({ "models": [] })),
                ))
            })
            .await;
        let _ = fake
            .expect(|_| {
                Some(daemon_response(
                    "get_rlm_children",
                    Some(json!({ "children": [] })),
                ))
            })
            .await;

        let mut released_targets = Vec::new();
        for _ in 0..2 {
            let cmd = fake
                .expect(|cmd| {
                    assert!(
                        !matches!(
                            cmd,
                            DaemonCommand::Detach { .. }
                                | DaemonCommand::CompleteOwnedSession { .. }
                        ),
                        "same-session reload must not detach or complete the reloaded worker: {cmd:?}"
                    );
                    Some(daemon_response("release_session_input_pause", None))
                })
                .await;
            if let DaemonCommand::ReleaseSessionInputPause {
                active_session_id,
                pause_id,
                ..
            } = cmd
            {
                assert_eq!(pause_id, "pause-77");
                released_targets.push(active_session_id);
            }
        }
        assert!(released_targets.contains(&"daemon-new".to_string()));
        assert!(released_targets.contains(&"daemon-old".to_string()));

        tokio::time::timeout(std::time::Duration::from_secs(2), task)
            .await
            .expect("same-session reload settles")
            .unwrap();
        let reply = rx.try_recv().expect("session/load response");
        assert_eq!(reply["id"], 99);
        assert!(state.lock().await.closed_input_pause_id.is_none());
        assert!(state.lock().await.closed_input_pause_key.is_none());
    }

    #[tokio::test]
    async fn open_saved_session_failed_load_tracks_chained_rehost_during_wait_and_detaches_final_worker(
    ) {
        let dir = tempfile::tempdir().unwrap();
        let session_path = dir.path().join("saved-chain.jsonl");
        std::fs::write(
            &session_path,
            "{\"type\":\"session\",\"id\":\"saved-chain\"}\n",
        )
        .unwrap();
        let params = types::NewSessionParams::parse(&json!({
            "cwd": dir.path().display().to_string(),
            "mcpServers": []
        }));
        let catalog_row = json!({
            "sessions": [{
                "id": "saved-chain",
                "path": session_path.display().to_string(),
                "cwd": dir.path().display().to_string(),
                "rlmDepth": 0,
                "messageCount": 1
            }]
        });

        let mut st = state(None);
        st.binding = DaemonBinding {
            active_session_id: "daemon-bound".to_string(),
            session_id: "bound-1".to_string(),
            cwd: dir.path().to_path_buf(),
            client_owned: true,
            mcp_owner_id: "owner-1".to_string(),
        };
        let state_arc = Arc::new(Mutex::new(st));
        let mut fake = fake_link();
        let (rehost_b_tx, rehost_b_rx) = tokio::sync::watch::channel(false);

        let task = tokio::spawn({
            let link = Arc::clone(&fake.link);
            let state = Arc::clone(&state_arc);
            async move {
                let opts = DaemonAcpOptions {
                    socket_path: PathBuf::from("/tmp/acp-test.sock"),
                    actual_cwd: PathBuf::from("/tmp"),
                    product_version: "0.0.0-test".to_string(),
                    create: serde_json::from_value(json!({ "type": "create", "config": {} }))
                        .unwrap(),
                    wait_for_background_jobs: false,
                };
                crate::acp::sessions::open_saved_session(
                    &json!(3),
                    "saved-chain",
                    &params,
                    &link,
                    &state,
                    &opts,
                )
                .await
            }
        });

        let _ = fake
            .expect(move |_| {
                Some(daemon_response(
                    "list_saved_sessions",
                    Some(catalog_row.clone()),
                ))
            })
            .await;
        let _ = fake
            .expect(|_| {
                Some(daemon_response(
                    "create",
                    Some(json!({
                        "activeSessionId": "daemon-load-a",
                        "sessionId": "saved-chain",
                        "cwd": dir.path().display().to_string()
                    })),
                ))
            })
            .await;
        let _ = fake.expect(|_| Some(daemon_response("attach", None))).await;

        // Before `get_messages` fails, worker A re-hosts to B with an in-flight
        // re-host attach watch. Once `expect` returns and drops the closure's
        // captured receiver, `receiver_count()` is 1 (map entry only) until
        // `wait_for_rehost_attach` clones it and blocks on B (`>= 2`).
        let state_for_b = Arc::clone(&state_arc);
        let _ = fake
            .expect(move |cmd| {
                assert!(matches!(cmd, DaemonCommand::GetMessages { .. }));
                let mut guard = state_for_b
                    .try_lock()
                    .expect("state free during get_messages");
                guard.pending_load_active_session_id = Some("daemon-load-b".to_string());
                guard
                    .pending_rehost_attach
                    .insert("daemon-load-b".to_string(), rehost_b_rx.clone());
                Some(DaemonResponse {
                    id: None,
                    command: "get_messages".to_string(),
                    success: false,
                    data: None,
                    error: Some("history failed".to_string()),
                    error_info: None,
                })
            })
            .await;

        // B's `receiver_count()` reaches 2 once `resolve_attached_daemon_session`
        // clones the watch receiver and waits on B.
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while rehost_b_tx.receiver_count() < 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("cleanup enters wait on B");
        {
            let mut guard = state_arc.lock().await;
            assert_eq!(
                guard.pending_load_active_session_id.as_deref(),
                Some("daemon-load-b"),
                "pending_load_active_session_id must stay tracked while waiting on re-host attach"
            );
            guard.pending_load_active_session_id = Some("daemon-load-c".to_string());
            let _ = rehost_b_tx.send(true);
            guard.pending_rehost_attach.remove("daemon-load-b");
        }

        // Cleanup must re-resolve to C and detach C (NOT stale B!). Also
        // verify a supersede arriving *during* detach (`C -> D`) stays tracked
        // and triggers a follow-up detach for D before clearing the slot.
        let state_for_d = Arc::clone(&state_arc);
        let detach_c = fake
            .expect(move |cmd| {
                assert!(matches!(
                    cmd,
                    DaemonCommand::Detach { active_session_id: Some(id), .. }
                        if id == "daemon-load-c"
                ));
                let mut guard = state_for_d
                    .try_lock()
                    .expect("state free while detach is in flight");
                assert_eq!(
                    guard.pending_load_active_session_id.as_deref(),
                    Some("daemon-load-c"),
                    "pending_load_active_session_id must stay tracked across detach"
                );
                guard.pending_load_active_session_id = Some("daemon-load-d".to_string());
                Some(daemon_response("detach", None))
            })
            .await;
        assert!(matches!(detach_c, DaemonCommand::Detach { .. }));

        let detach_d = fake
            .expect(|cmd| {
                assert!(matches!(
                    cmd,
                    DaemonCommand::Detach { active_session_id: Some(id), .. }
                        if id == "daemon-load-d"
                ));
                Some(daemon_response("detach", None))
            })
            .await;
        assert!(matches!(detach_d, DaemonCommand::Detach { .. }));

        let res = tokio::time::timeout(std::time::Duration::from_secs(2), task)
            .await
            .expect("chained rehost cleanup settles")
            .unwrap();
        assert!(res.is_err());
        assert!(state_arc
            .lock()
            .await
            .pending_load_active_session_id
            .is_none());
    }

    #[tokio::test]
    async fn fail_admission_does_not_detach_bound_worker_after_same_session_supersede() {
        let mut st = state(None);
        st.binding = DaemonBinding {
            active_session_id: "daemon-old".to_string(),
            session_id: "session-same".to_string(),
            cwd: PathBuf::from("/tmp"),
            client_owned: true,
            mcp_owner_id: "owner-1".to_string(),
        };
        st.mcp_server_names = vec!["srv-1".to_string()];
        st.pending_load_active_session_id = Some("daemon-new".to_string());
        let state = Arc::new(Mutex::new(st));
        let mut fake = fake_link();
        let (tx, mut rx) = mpsc::unbounded_channel();
        assert!(reserve_session_slot(&json!(77), &state, &tx).await);

        let replacement = DaemonBinding {
            active_session_id: "daemon-new".to_string(),
            session_id: "session-same".to_string(),
            cwd: PathBuf::from("/tmp"),
            client_owned: false,
            mcp_owner_id: "owner-1".to_string(),
        };
        let task = tokio::spawn({
            let link = Arc::clone(&fake.link);
            let state = Arc::clone(&state);
            async move {
                let params = types::NewSessionParams::parse(&json!({ "mcpServers": [] }));
                admit_session(
                    json!(77),
                    params,
                    replacement,
                    Some(Vec::new()),
                    &link,
                    &state,
                    tx,
                )
                .await;
            }
        });

        // While pending MCP clear runs, a supersede rebinds `daemon-old` -> `daemon-new`
        // AND the pending MCP clear fails, triggering `fail_admission`.
        let state_for_rehost = Arc::clone(&state);
        let _ = fake
            .expect(move |cmd| {
                assert!(matches!(cmd, DaemonCommand::ReplaceAcpMcpServers { .. }));
                state_for_rehost
                    .try_lock()
                    .expect("state free during clear")
                    .binding
                    .active_session_id = "daemon-new".to_string();
                Some(DaemonResponse {
                    id: None,
                    command: "replace_acp_mcp_servers".to_string(),
                    success: false,
                    data: None,
                    error: Some("clear failed".to_string()),
                    error_info: None,
                })
            })
            .await;

        tokio::time::timeout(std::time::Duration::from_secs(2), task)
            .await
            .expect("fail_admission settles")
            .unwrap();
        let reply = rx.try_recv().expect("error reply");
        assert_eq!(reply["id"], 77);
        assert!(
            reply.get("error").is_some(),
            "expected error reply: {reply}"
        );
        assert!(
            fake.commands.try_recv().is_err(),
            "fail_admission must NOT detach daemon-new while the connection is bound to daemon-new"
        );
        let guard = state.lock().await;
        assert!(guard.pending_load_active_session_id.is_none());
        assert!(!guard.session_new_in_flight);
    }

    #[tokio::test]
    async fn same_session_reload_retains_pause_and_records_failure_when_release_fails() {
        let mut st = state(None);
        st.closed_input_pause_id = Some("pause-88".to_string());
        st.closed_input_pause_key = Some("key-88".to_string());
        st.pending_load_active_session_id = Some("daemon-new".to_string());
        st.binding = DaemonBinding {
            active_session_id: "daemon-old".to_string(),
            session_id: "session-same".to_string(),
            cwd: PathBuf::from("/tmp"),
            client_owned: true,
            mcp_owner_id: "owner-1".to_string(),
        };
        let state = Arc::new(Mutex::new(st));
        let mut fake = fake_link();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let replacement = DaemonBinding {
            active_session_id: "daemon-new".to_string(),
            session_id: "session-same".to_string(),
            cwd: PathBuf::from("/tmp"),
            client_owned: false,
            mcp_owner_id: "owner-1".to_string(),
        };

        let task = tokio::spawn({
            let link = Arc::clone(&fake.link);
            let state = Arc::clone(&state);
            async move {
                let params = types::NewSessionParams::parse(&json!({ "mcpServers": [] }));
                admit_session(
                    json!(101),
                    params,
                    replacement,
                    Some(Vec::new()),
                    &link,
                    &state,
                    tx,
                )
                .await;
            }
        });

        let _ = fake
            .expect(|_| Some(daemon_response("get_connection_state", Some(json!({})))))
            .await;
        let _ = fake
            .expect(|_| {
                Some(daemon_response(
                    "get_available_models",
                    Some(json!({ "models": [] })),
                ))
            })
            .await;
        let _ = fake
            .expect(|_| {
                Some(daemon_response(
                    "get_rlm_children",
                    Some(json!({ "children": [] })),
                ))
            })
            .await;

        // Both `daemon-new` and `daemon-old` fail to release the pause.
        for expected_worker in ["daemon-new", "daemon-old"] {
            let _ = fake
                .expect(move |cmd| {
                    assert!(matches!(
                        cmd,
                        DaemonCommand::ReleaseSessionInputPause { active_session_id, pause_id, .. }
                            if active_session_id == expected_worker && pause_id == "pause-88"
                    ));
                    Some(DaemonResponse {
                        id: None,
                        command: "release_session_input_pause".to_string(),
                        success: false,
                        data: None,
                        error: Some("pause release rejected".to_string()),
                        error_info: None,
                    })
                })
                .await;
        }

        tokio::time::timeout(std::time::Duration::from_secs(2), task)
            .await
            .expect("same-session reload settles")
            .unwrap();
        let reply = rx.try_recv().expect("session/load response");
        assert_eq!(reply["id"], 101);

        let guard = state.lock().await;
        assert_eq!(
            guard.closed_input_pause_id.as_deref(),
            Some("pause-88"),
            "pause ID must be retained when release fails"
        );
        assert_eq!(guard.closed_input_pause_key.as_deref(), Some("key-88"));
        let hosted = guard.session.as_ref().expect("hosted session");
        assert_eq!(hosted.input_pause_id.as_deref(), Some("pause-88"));
        assert_eq!(hosted.input_pause_key.as_deref(), Some("key-88"));
        assert!(
            hosted
                .stop_failure
                .as_deref()
                .is_some_and(|err| err.contains("pause release rejected")),
            "hosted session must record stop_failure: {:?}",
            hosted.stop_failure
        );
    }

    #[tokio::test]
    async fn same_session_reload_clears_pause_when_fallback_release_succeeds_and_never_clobbers_live_pause(
    ) {
        // Case 1: release fails on replacement worker (`daemon-new`) but succeeds
        // on the previous worker (`daemon-old`) -> pause is cleared with no stop_failure.
        let mut st = state(None);
        st.closed_input_pause_id = Some("pause-91".to_string());
        st.closed_input_pause_key = Some("key-91".to_string());
        st.pending_load_active_session_id = Some("daemon-new".to_string());
        st.binding = DaemonBinding {
            active_session_id: "daemon-old".to_string(),
            session_id: "session-same".to_string(),
            cwd: PathBuf::from("/tmp"),
            client_owned: true,
            mcp_owner_id: "owner-1".to_string(),
        };
        let state_arc = Arc::new(Mutex::new(st));
        let mut fake = fake_link();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let replacement = DaemonBinding {
            active_session_id: "daemon-new".to_string(),
            session_id: "session-same".to_string(),
            cwd: PathBuf::from("/tmp"),
            client_owned: false,
            mcp_owner_id: "owner-1".to_string(),
        };
        let task = tokio::spawn({
            let link = Arc::clone(&fake.link);
            let state = Arc::clone(&state_arc);
            async move {
                let params = types::NewSessionParams::parse(&json!({ "mcpServers": [] }));
                admit_session(
                    json!(102),
                    params,
                    replacement,
                    Some(Vec::new()),
                    &link,
                    &state,
                    tx,
                )
                .await;
            }
        });
        let _ = fake
            .expect(|_| Some(daemon_response("get_connection_state", Some(json!({})))))
            .await;
        let _ = fake
            .expect(|_| {
                Some(daemon_response(
                    "get_available_models",
                    Some(json!({ "models": [] })),
                ))
            })
            .await;
        let _ = fake
            .expect(|_| {
                Some(daemon_response(
                    "get_rlm_children",
                    Some(json!({ "children": [] })),
                ))
            })
            .await;
        let _ = fake
            .expect(|_| {
                Some(DaemonResponse {
                    id: None,
                    command: "release_session_input_pause".to_string(),
                    success: false,
                    data: None,
                    error: Some("unknown pause on replacement".to_string()),
                    error_info: None,
                })
            })
            .await;
        let _ = fake
            .expect(|_| Some(daemon_response("release_session_input_pause", None)))
            .await;
        tokio::time::timeout(std::time::Duration::from_secs(2), task)
            .await
            .expect("fallback success settles")
            .unwrap();
        assert_eq!(rx.try_recv().unwrap()["id"], 102);
        {
            let guard = state_arc.lock().await;
            assert!(guard.closed_input_pause_id.is_none());
            assert!(guard.session.as_ref().unwrap().stop_failure.is_none());
        }

        // Case 2: both releases fail while a concurrent cancel already installed
        // a newer live pause (`live-cancel-99`) on `hosted` -> must NOT clobber it.
        let mut st2 = state(None);
        st2.closed_input_pause_id = Some("pause-92".to_string());
        st2.closed_input_pause_key = Some("key-92".to_string());
        st2.pending_load_active_session_id = Some("daemon-new".to_string());
        st2.binding = DaemonBinding {
            active_session_id: "daemon-old".to_string(),
            session_id: "session-same".to_string(),
            cwd: PathBuf::from("/tmp"),
            client_owned: true,
            mcp_owner_id: "owner-1".to_string(),
        };
        let state2 = Arc::new(Mutex::new(st2));
        let mut fake2 = fake_link();
        let (tx2, mut rx2) = mpsc::unbounded_channel();
        let replacement2 = DaemonBinding {
            active_session_id: "daemon-new".to_string(),
            session_id: "session-same".to_string(),
            cwd: PathBuf::from("/tmp"),
            client_owned: false,
            mcp_owner_id: "owner-1".to_string(),
        };
        let task2 = tokio::spawn({
            let link = Arc::clone(&fake2.link);
            let state = Arc::clone(&state2);
            async move {
                let params = types::NewSessionParams::parse(&json!({ "mcpServers": [] }));
                admit_session(
                    json!(103),
                    params,
                    replacement2,
                    Some(Vec::new()),
                    &link,
                    &state,
                    tx2,
                )
                .await;
            }
        });
        let _ = fake2
            .expect(|_| Some(daemon_response("get_connection_state", Some(json!({})))))
            .await;
        let _ = fake2
            .expect(|_| {
                Some(daemon_response(
                    "get_available_models",
                    Some(json!({ "models": [] })),
                ))
            })
            .await;
        let _ = fake2
            .expect(|_| {
                Some(daemon_response(
                    "get_rlm_children",
                    Some(json!({ "children": [] })),
                ))
            })
            .await;
        let state2_cancel = Arc::clone(&state2);
        let _ = fake2
            .expect(move |_| {
                let mut guard = state2_cancel.try_lock().expect("state free during release");
                let hosted = guard.session.as_mut().expect("hosted installed");
                hosted.input_pause_id = Some("live-cancel-99".to_string());
                hosted.input_pause_key = Some("live-key-99".to_string());
                Some(DaemonResponse {
                    id: None,
                    command: "release_session_input_pause".to_string(),
                    success: false,
                    data: None,
                    error: Some("stale release failed".to_string()),
                    error_info: None,
                })
            })
            .await;
        let _ = fake2
            .expect(|_| {
                Some(DaemonResponse {
                    id: None,
                    command: "release_session_input_pause".to_string(),
                    success: false,
                    data: None,
                    error: Some("stale release failed".to_string()),
                    error_info: None,
                })
            })
            .await;
        tokio::time::timeout(std::time::Duration::from_secs(2), task2)
            .await
            .expect("concurrent live pause settles")
            .unwrap();
        assert_eq!(rx2.try_recv().unwrap()["id"], 103);
        let guard2 = state2.lock().await;
        let hosted2 = guard2.session.as_ref().unwrap();
        assert_eq!(
            hosted2.input_pause_id.as_deref(),
            Some("live-cancel-99"),
            "must NOT clobber newer concurrent live pause"
        );
        assert_eq!(hosted2.input_pause_key.as_deref(), Some("live-key-99"));
        assert!(hosted2.stop_failure.is_none());

        // Case 3: concurrent cancel in progress has set `input_pause_key` before
        // `input_pause_id` is assigned -> failed stale release must NOT clobber it.
        let mut st3 = state(None);
        st3.closed_input_pause_id = Some("pause-93".to_string());
        st3.closed_input_pause_key = Some("key-93".to_string());
        st3.pending_load_active_session_id = Some("daemon-new".to_string());
        st3.binding = DaemonBinding {
            active_session_id: "daemon-old".to_string(),
            session_id: "session-same".to_string(),
            cwd: PathBuf::from("/tmp"),
            client_owned: true,
            mcp_owner_id: "owner-1".to_string(),
        };
        let state3 = Arc::new(Mutex::new(st3));
        let mut fake3 = fake_link();
        let (tx3, mut rx3) = mpsc::unbounded_channel();
        let replacement3 = DaemonBinding {
            active_session_id: "daemon-new".to_string(),
            session_id: "session-same".to_string(),
            cwd: PathBuf::from("/tmp"),
            client_owned: false,
            mcp_owner_id: "owner-1".to_string(),
        };
        let task3 = tokio::spawn({
            let link = Arc::clone(&fake3.link);
            let state = Arc::clone(&state3);
            async move {
                let params = types::NewSessionParams::parse(&json!({ "mcpServers": [] }));
                admit_session(
                    json!(104),
                    params,
                    replacement3,
                    Some(Vec::new()),
                    &link,
                    &state,
                    tx3,
                )
                .await;
            }
        });
        let _ = fake3
            .expect(|_| Some(daemon_response("get_connection_state", Some(json!({})))))
            .await;
        let _ = fake3
            .expect(|_| {
                Some(daemon_response(
                    "get_available_models",
                    Some(json!({ "models": [] })),
                ))
            })
            .await;
        let _ = fake3
            .expect(|_| {
                Some(daemon_response(
                    "get_rlm_children",
                    Some(json!({ "children": [] })),
                ))
            })
            .await;
        let state3_cancel = Arc::clone(&state3);
        let _ = fake3
            .expect(move |_| {
                let mut guard = state3_cancel.try_lock().expect("state free during release");
                let hosted = guard.session.as_mut().expect("hosted installed");
                hosted.input_pause_key = Some("in-flight-cancel-key".to_string());
                Some(DaemonResponse {
                    id: None,
                    command: "release_session_input_pause".to_string(),
                    success: false,
                    data: None,
                    error: Some("stale release failed".to_string()),
                    error_info: None,
                })
            })
            .await;
        let _ = fake3
            .expect(|_| {
                Some(DaemonResponse {
                    id: None,
                    command: "release_session_input_pause".to_string(),
                    success: false,
                    data: None,
                    error: Some("stale release failed".to_string()),
                    error_info: None,
                })
            })
            .await;
        tokio::time::timeout(std::time::Duration::from_secs(2), task3)
            .await
            .expect("in-flight cancel key settles")
            .unwrap();
        assert_eq!(rx3.try_recv().unwrap()["id"], 104);
        let guard3 = state3.lock().await;
        let hosted3 = guard3.session.as_ref().unwrap();
        assert!(hosted3.input_pause_id.is_none());
        assert_eq!(
            hosted3.input_pause_key.as_deref(),
            Some("in-flight-cancel-key"),
            "must NOT clobber in-flight concurrent cancel input_pause_key"
        );
        assert!(hosted3.stop_failure.is_none());
    }
}
