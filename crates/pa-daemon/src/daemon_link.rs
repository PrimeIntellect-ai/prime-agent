//! Client connection to the daemon supervisor socket.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use pa_types::daemon::{
    DaemonCommand, DaemonCommandEnvelope, DaemonCommandFrameType, DaemonProtocolInfo,
    DaemonResponse, DAEMON_PROTOCOL_NAME, DAEMON_PROTOCOL_VERSION,
};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot, Mutex};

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
            while let Some(mut line) = line_rx.recv().await {
                if crate::framing::write_json_line(&mut writer, &mut line)
                    .await
                    .is_err()
                {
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
    pub(crate) async fn request_until_close(
        &self,
        command: DaemonCommand,
    ) -> anyhow::Result<DaemonResponse> {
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

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    pub(crate) struct FakeLink {
        pub(crate) link: Arc<DaemonLink>,
        pub(crate) commands: mpsc::UnboundedReceiver<String>,
        pub(crate) pending: Arc<std::sync::Mutex<HashMap<String, oneshot::Sender<DaemonResponse>>>>,
        _frames_tx: mpsc::UnboundedSender<ReadFrame>,
    }

    pub(crate) fn fake_link_with_capabilities(capabilities: &[&str]) -> FakeLink {
        let (writer, commands) = mpsc::unbounded_channel::<String>();
        let (frames_tx, frames) = mpsc::unbounded_channel();
        let pending = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let link = Arc::new(DaemonLink {
            writer,
            pending: Arc::clone(&pending),
            closed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            frames: Mutex::new(frames),
            protocol_version: DAEMON_PROTOCOL_VERSION,
            server_capabilities: capabilities
                .iter()
                .map(|value| (*value).to_string())
                .collect(),
            next_request_id: std::sync::atomic::AtomicU64::new(0),
            label: "acp",
        });
        FakeLink {
            link,
            commands,
            pending,
            _frames_tx: frames_tx,
        }
    }

    pub(crate) fn fake_link() -> FakeLink {
        fake_link_with_capabilities(&[])
    }

    impl FakeLink {
        pub(crate) fn take_commands(&mut self) -> mpsc::UnboundedReceiver<String> {
            let (_, replacement) = mpsc::unbounded_channel();
            std::mem::replace(&mut self.commands, replacement)
        }

        pub(crate) async fn expect(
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
                self.pending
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
}
