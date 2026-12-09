use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use pa_types::daemon::DaemonCommand;
use serde_json::{json, Map, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

use crate::protocol::current_protocol_info;
use crate::worker::WorkerConfig;
use pa_types::platform::transport::{
    connect_transport, AsyncReadHalf, AsyncWriteHalf, TransportStream,
};

pub(crate) const UNKNOWN_SESSION_WORKER_PREFIX: &str = "Unknown session worker";

fn is_definitive_rejection(message: &str) -> bool {
    message.contains(UNKNOWN_SESSION_WORKER_PREFIX)
}

pub(crate) fn tombstoned_registration_refusal(active_session_id: &str) -> String {
    format!(
        "{UNKNOWN_SESSION_WORKER_PREFIX}: {active_session_id} is stopping: the stop was forwarded; registration refused"
    )
}

const BASE_BACKOFF_MS: u64 = 250;
const MAX_BACKOFF_MS: u64 = 30_000;
const CONNECT_TIMEOUT_MS: u64 = 1_000;
const RESPONSE_TIMEOUT_MS: u64 = 10_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegistrationSignal {
    SessionCreated { session_id: String },
}

#[derive(Clone)]
pub struct RegistrationHandle {
    session_id: Arc<std::sync::Mutex<Option<String>>>,
    tx: mpsc::UnboundedSender<RegistrationSignal>,
    retired: Arc<tokio::sync::Notify>,
    registered: tokio::sync::watch::Sender<u64>,
}

impl RegistrationHandle {
    /// # Panics
    pub fn notify_session_created(&self, session_id: String) {
        *self.session_id.lock().unwrap() = Some(session_id.clone());
        let _ = self
            .tx
            .send(RegistrationSignal::SessionCreated { session_id });
    }

    pub async fn retired(&self) {
        self.retired.notified().await;
    }

    #[must_use]
    pub fn subscribe_registered(&self) -> tokio::sync::watch::Receiver<u64> {
        self.registered.subscribe()
    }
}

#[derive(Debug, Clone)]
struct Identity {
    active_session_id: String,
    socket_path: String,
    worker_instance_id: String,
    token: String,
}

#[must_use]
pub fn start(config: &WorkerConfig) -> Option<RegistrationHandle> {
    if config.supervisor_socket_path.as_os_str().is_empty() {
        return None;
    }
    let identity = Identity {
        active_session_id: config.active_session_id.clone(),
        socket_path: config.socket_path.to_string_lossy().to_string(),
        worker_instance_id: config.worker_instance_id.clone(),
        token: config.token.clone(),
    };
    let session_id = Arc::new(std::sync::Mutex::new(None));
    let retired = Arc::new(tokio::sync::Notify::new());
    let (registered, _) = tokio::sync::watch::channel(0u64);
    let (tx, rx) = mpsc::unbounded_channel();
    let task = RegistrationTask {
        supervisor_socket_path: PathBuf::from(&config.supervisor_socket_path),
        identity,
        session_id: Arc::clone(&session_id),
        retired: Arc::clone(&retired),
        registered: registered.clone(),
        signals: rx,
    };
    tokio::spawn(async move {
        task.run().await;
    });
    Some(RegistrationHandle {
        session_id,
        tx,
        retired,
        registered,
    })
}

struct RegistrationTask {
    supervisor_socket_path: PathBuf,
    identity: Identity,
    session_id: Arc<std::sync::Mutex<Option<String>>>,
    retired: Arc<tokio::sync::Notify>,
    registered: tokio::sync::watch::Sender<u64>,
    signals: mpsc::UnboundedReceiver<RegistrationSignal>,
}

fn current_session_id(session_id: &Arc<std::sync::Mutex<Option<String>>>) -> Option<String> {
    session_id.lock().unwrap().clone()
}

impl RegistrationTask {
    async fn run(mut self) {
        let mut backoff = BASE_BACKOFF_MS;
        loop {
            let attempt = self.connect_and_register().await;
            match attempt {
                Ok((reader, writer)) => {
                    backoff = BASE_BACKOFF_MS;
                    self.registered
                        .send_modify(|count| *count = count.saturating_add(1));
                    if let Err(error) = self.hold_connection(reader, writer).await {
                        let message = format!("{error:#}");
                        if is_definitive_rejection(&message) {
                            debug_log(&format!(
                                "registration refused for good: {message}; retiring"
                            ));
                            self.retired.notify_one();
                            return;
                        }
                        debug_log(&format!("registration connection lost: {message}"));
                    }
                }
                Err(error) => {
                    let message = format!("{error:#}");
                    if is_definitive_rejection(&message) {
                        debug_log(&format!(
                            "registration refused for good: {message}; retiring"
                        ));
                        self.retired.notify_one();
                        return;
                    }
                    debug_log(&format!(
                        "registration failed: {message}; retrying in {backoff}ms"
                    ));
                }
            }
            tokio::time::sleep(Duration::from_millis(backoff)).await;
            backoff = (backoff * 2).min(MAX_BACKOFF_MS);
        }
    }

    async fn connect_and_register(
        &self,
    ) -> Result<(BufReader<Box<dyn AsyncReadHalf>>, Box<dyn AsyncWriteHalf>)> {
        let connect = connect_transport(&self.supervisor_socket_path);
        let stream = tokio::time::timeout(Duration::from_millis(CONNECT_TIMEOUT_MS), connect)
            .await
            .map_err(|_| anyhow!("registration connect timed out"))??;
        let stream: Box<dyn TransportStream> = stream;
        let (read_half, mut write_half) = stream.split();
        let mut reader = BufReader::new(read_half);
        let mut line = Vec::new();
        let hello = read_line(&mut reader, &mut line)
            .await
            .context("read daemon hello")?;
        if hello.get("type").and_then(Value::as_str) != Some("daemon_hello") {
            bail!("unexpected first line from supervisor");
        }
        let session_id = current_session_id(&self.session_id);
        self.send_register(
            &mut reader,
            &mut write_half,
            &mut line,
            session_id.as_deref(),
        )
        .await?;
        Ok((reader, write_half))
    }

    async fn send_register(
        &self,
        reader: &mut BufReader<Box<dyn AsyncReadHalf>>,
        writer: &mut Box<dyn AsyncWriteHalf>,
        line: &mut Vec<u8>,
        session_id: Option<&str>,
    ) -> Result<()> {
        let request_id = uuid::Uuid::new_v4().to_string();
        let command = DaemonCommand::WorkerRegister {
            id: Some(request_id.clone()),
            active_session_id: self.identity.active_session_id.clone(),
            session_id: session_id.map(str::to_string),
            socket_path: self.identity.socket_path.clone(),
            worker_instance_id: self.identity.worker_instance_id.clone(),
            token: self.identity.token.clone(),
            pid: u64::from(std::process::id()),
            rest: Map::default(),
        };
        let envelope = json!({
            "type": "command",
            "id": request_id,
            "protocol": current_protocol_info(),
            "command": command,
        });
        let mut envelope_line = serde_json::to_string(&envelope)?;
        envelope_line.push('\n');
        writer
            .write_all(envelope_line.as_bytes())
            .await
            .context("write registration")?;
        writer.flush().await?;
        let deadline = tokio::time::Instant::now() + Duration::from_millis(RESPONSE_TIMEOUT_MS);
        loop {
            let response = tokio::time::timeout_at(deadline, read_line(reader, line)).await;
            let response = match response {
                Ok(response) => response?,
                Err(_) => bail!("registration response timed out"),
            };
            if response.get("id").and_then(Value::as_str) != Some(request_id.as_str()) {
                continue;
            }
            if response.get("success").and_then(Value::as_bool) != Some(true) {
                bail!(
                    "registration rejected: {}",
                    response
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown error")
                );
            }
            return Ok(());
        }
    }

    async fn hold_connection(
        &mut self,
        mut reader: BufReader<Box<dyn AsyncReadHalf>>,
        mut writer: Box<dyn AsyncWriteHalf>,
    ) -> Result<()> {
        let mut line = Vec::new();
        loop {
            tokio::select! {
                read = reader.read_until(b'\n', &mut line) => match read {
                    Ok(0) => bail!("supervisor closed the registration connection"),
                    Ok(_) => {
                        line.clear();
                    }
                    Err(error) => bail!("registration connection error: {error}"),
                },
                signal = self.signals.recv() => match signal {
                    None => {
                        return Ok(());
                    }
                    Some(RegistrationSignal::SessionCreated { session_id }) => {
                        *self.session_id.lock().unwrap() = Some(session_id);
                        let session_id = current_session_id(&self.session_id);
                        self.send_register(
                            &mut reader,
                            &mut writer,
                            &mut line,
                            session_id.as_deref(),
                        )
                        .await?;
                    }
                },
            }
        }
    }
}

async fn read_line(
    reader: &mut BufReader<Box<dyn AsyncReadHalf>>,
    line: &mut Vec<u8>,
) -> Result<Value> {
    let read = reader.read_until(b'\n', line).await?;
    if read == 0 {
        bail!("connection closed by supervisor");
    }
    let line = std::mem::take(line);
    let trimmed = line.trim_ascii();
    if trimmed.is_empty() {
        bail!("empty line from supervisor");
    }
    serde_json::from_slice(trimmed).context("invalid supervisor line")
}

fn debug_log(message: &str) {
    if std::env::var("PA_DAEMON_DEBUG").is_ok() {
        eprintln!("[worker {} registration] {message}", std::process::id());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{DAEMON_PROTOCOL_NAME, DAEMON_PROTOCOL_VERSION};
    use pa_types::platform::transport::{bind_transport, TransportStream};

    #[test]
    fn only_the_unknown_worker_verdict_is_definitive() {
        assert!(is_definitive_rejection(
            "registration rejected: Unknown session worker: abc123def456"
        ));
        assert!(is_definitive_rejection("Unknown session worker: w"));
        assert!(!is_definitive_rejection(
            "registration rejected: Supervisor is shutting down"
        ));
        assert!(!is_definitive_rejection(
            "registration rejected: Session worker authentication failed"
        ));
        assert!(!is_definitive_rejection("registration connect timed out"));
        assert!(!is_definitive_rejection("read daemon hello"));
    }

    fn test_config(dir: &std::path::Path, supervisor_socket: &std::path::Path) -> WorkerConfig {
        WorkerConfig {
            socket_path: dir.join("worker.sock"),
            supervisor_socket_path: supervisor_socket.to_path_buf(),
            token: "bootstrap-token".to_string(),
            worker_instance_id: "instance-1".to_string(),
            active_session_id: "abc123def456".to_string(),
            agent_dir: dir.to_path_buf(),
            recovery_journal_path: dir.join("recovery.jsonl"),
            telemetry_disabled: None,
            script: None,
        }
    }

    async fn fake_supervisor_handshake(
        stream: Box<dyn TransportStream>,
    ) -> anyhow::Result<(
        Value,
        BufReader<Box<dyn AsyncReadHalf>>,
        Box<dyn AsyncWriteHalf>,
    )> {
        let stream: Box<dyn TransportStream> = stream;
        let (read_half, mut write_half) = stream.split();
        let mut reader = BufReader::new(read_half);
        write_half
            .write_all(
                b"{\"type\":\"daemon_hello\",\"protocol\":{\"name\":\"prime-agent.daemon\",\"version\":7}}\n",
            )
            .await?;
        write_half.flush().await?;
        let mut line = String::new();
        reader.read_line(&mut line).await?;
        let envelope: Value = serde_json::from_str(line.trim())?;
        assert_eq!(
            envelope["protocol"],
            json!({"name": DAEMON_PROTOCOL_NAME, "version": DAEMON_PROTOCOL_VERSION})
        );
        let request_id = envelope["id"].as_str().unwrap_or_default().to_string();
        let response = json!({
            "id": request_id,
            "type": "response",
            "command": "worker_register",
            "success": true,
        });
        write_half
            .write_all(format!("{response}\n").as_bytes())
            .await?;
        write_half.flush().await?;
        Ok((envelope["command"].clone(), reader, write_half))
    }

    #[tokio::test]
    async fn worker_registers_then_re_registers_with_same_identity() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let supervisor_socket = dir.path().join("supervisor.sock");
        let config = test_config(dir.path(), &supervisor_socket);
        let handle = start(&config).expect("registration starts");

        tokio::time::sleep(Duration::from_millis(300)).await;

        let listener = bind_transport(&supervisor_socket).await.expect("bind");
        let stream = tokio::time::timeout(Duration::from_secs(5), listener.accept())
            .await
            .expect("registration within bounded window")
            .expect("accept");
        let (command, mut reader, mut fake_writer) =
            fake_supervisor_handshake(stream).await.expect("handshake");
        assert_eq!(command["type"], "worker_register");
        assert_eq!(command["activeSessionId"], "abc123def456");
        assert_eq!(
            command["socketPath"],
            dir.path().join("worker.sock").to_string_lossy().to_string()
        );
        assert_eq!(command["workerInstanceId"], "instance-1");
        assert_eq!(command["token"], "bootstrap-token");
        assert!(command["sessionId"].is_null());
        assert!(command["pid"].as_u64().unwrap_or_default() > 0);

        handle.notify_session_created("session-uuid-1".to_string());
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
            .await
            .expect("re-registration within bounded window")
            .expect("read re-register");
        let envelope: Value = serde_json::from_str(line.trim()).expect("parse re-register");
        assert_eq!(envelope["command"]["sessionId"], "session-uuid-1");
        let request_id = envelope["id"].as_str().unwrap_or_default().to_string();
        let response = json!({
            "id": request_id,
            "type": "response",
            "command": "worker_register",
            "success": true,
        });
        fake_writer
            .write_all(format!("{response}\n").as_bytes())
            .await
            .expect("respond");
        fake_writer.flush().await.expect("flush");

        drop(reader);
        drop(fake_writer);
        let stream2 = tokio::time::timeout(Duration::from_secs(10), listener.accept())
            .await
            .expect("re-registration after supervisor restart")
            .expect("accept");
        let (command2, reader2, writer2) = fake_supervisor_handshake(stream2)
            .await
            .expect("handshake 2");
        assert_eq!(command2["activeSessionId"], "abc123def456");
        assert_eq!(command2["token"], "bootstrap-token");
        assert_eq!(
            command2["socketPath"],
            dir.path().join("worker.sock").to_string_lossy().to_string()
        );
        assert_eq!(command2["workerInstanceId"], "instance-1");
        assert_eq!(command2["sessionId"], "session-uuid-1");
        drop(reader2);
        drop(writer2);
    }

    #[tokio::test]
    async fn a_definitive_rejection_on_the_held_connection_retires() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let supervisor_socket = dir.path().join("supervisor.sock");
        let config = test_config(dir.path(), &supervisor_socket);
        let handle = start(&config).expect("registration starts");

        let listener = bind_transport(&supervisor_socket).await.expect("bind");
        let stream = tokio::time::timeout(Duration::from_secs(5), listener.accept())
            .await
            .expect("registration within bounded window")
            .expect("accept");
        let (command, mut reader, mut fake_writer) =
            fake_supervisor_handshake(stream).await.expect("handshake");
        assert_eq!(command["type"], "worker_register");

        handle.notify_session_created("session-uuid-1".to_string());
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
            .await
            .expect("re-registration within bounded window")
            .expect("read re-register");
        let envelope: Value = serde_json::from_str(line.trim()).expect("parse re-register");
        let request_id = envelope["id"].as_str().unwrap_or_default().to_string();
        let response = json!({
            "id": request_id,
            "type": "response",
            "command": "worker_register",
            "success": false,
            "error": "Unknown session worker: abc123def456",
        });
        fake_writer
            .write_all(
                format!(
                    "{response}
"
                )
                .as_bytes(),
            )
            .await
            .expect("refuse");
        fake_writer.flush().await.expect("flush");
        tokio::time::timeout(Duration::from_secs(5), handle.retired())
            .await
            .expect("the definitive rejection on the held connection retires the worker");
        tokio::time::sleep(Duration::from_millis(750)).await;
        let late = tokio::time::timeout(Duration::from_millis(750), listener.accept()).await;
        assert!(late.is_err(), "a retired registration never retries");
    }

    #[tokio::test]
    async fn a_tombstoned_registration_refusal_retires_the_worker() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let supervisor_socket = dir.path().join("supervisor.sock");
        let config = test_config(dir.path(), &supervisor_socket);
        let listener = bind_transport(&supervisor_socket).await.expect("bind");
        let handle = start(&config).expect("registration starts");

        let refusal = tombstoned_registration_refusal("abc123def456");
        let started = std::time::Instant::now();
        let attempts = Arc::new(std::sync::Mutex::new(Vec::<u128>::new()));
        let refuser = {
            let attempts = Arc::clone(&attempts);
            tokio::spawn(async move {
                loop {
                    let Ok(stream) = listener.accept().await else {
                        return;
                    };
                    let (read_half, mut write_half) = stream.split();
                    let mut reader = BufReader::new(read_half);
                    write_half
                        .write_all(
                            b"{\"type\":\"daemon_hello\",\"protocol\":{\"name\":\"prime-agent.daemon\",\"version\":7}}\n",
                        )
                        .await
                        .expect("hello");
                    let mut line = String::new();
                    reader.read_line(&mut line).await.expect("register");
                    let envelope: Value = serde_json::from_str(line.trim()).expect("envelope");
                    let request_id = envelope["id"].as_str().unwrap_or_default().to_string();
                    let response = json!({
                        "id": request_id,
                        "type": "response",
                        "command": "worker_register",
                        "success": false,
                        "error": refusal,
                    });
                    attempts.lock().unwrap().push(started.elapsed().as_millis());
                    write_half
                        .write_all(format!("{response}\n").as_bytes())
                        .await
                        .expect("refuse");
                    write_half.flush().await.expect("flush");
                }
            })
        };

        tokio::time::timeout(Duration::from_secs(6), handle.retired())
            .await
            .unwrap_or_else(|_| {
                let attempts = attempts.lock().unwrap();
                panic!(
                    "the tombstoned refusal never retired the worker: {} re-registrations within 6s: {:?}",
                    attempts.len(),
                    *attempts
                );
            });

        let attempts = attempts.lock().unwrap();
        assert_eq!(attempts.len(), 1, "a retired registration never retries");
        refuser.abort();
    }

    #[tokio::test]
    async fn a_definitive_rejection_retires_and_a_transient_one_retries() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let supervisor_socket = dir.path().join("supervisor.sock");
        let config = test_config(dir.path(), &supervisor_socket);
        let handle = start(&config).expect("registration starts");
        let listener = bind_transport(&supervisor_socket).await.expect("bind");

        let stream = tokio::time::timeout(Duration::from_secs(5), listener.accept())
            .await
            .expect("first registration within bounded window")
            .expect("accept");
        let (reader, mut writer) = stream.split();
        let mut reader = BufReader::new(reader);
        writer
            .write_all(
                b"{\"type\":\"daemon_hello\",\"protocol\":{\"name\":\"prime-agent.daemon\",\"version\":7}}\n",
            )
            .await
            .expect("hello");
        let mut line = String::new();
        reader.read_line(&mut line).await.expect("register");
        let envelope: Value = serde_json::from_str(line.trim()).expect("envelope");
        let request_id = envelope["id"].as_str().unwrap_or_default().to_string();
        let response = json!({
            "id": request_id,
            "type": "response",
            "command": "worker_register",
            "success": false,
            "error": "Unknown session worker: abc123def456",
        });
        writer
            .write_all(format!("{response}\n").as_bytes())
            .await
            .expect("refuse");
        tokio::time::timeout(Duration::from_secs(5), handle.retired())
            .await
            .expect("the definitive rejection retires the worker");
        tokio::time::sleep(Duration::from_millis(750)).await;
        let late = tokio::time::timeout(Duration::from_millis(750), listener.accept()).await;
        assert!(late.is_err(), "a retired registration never retries");

        let config = test_config(dir.path(), &supervisor_socket);
        let handle = start(&config).expect("registration starts");
        let stream = tokio::time::timeout(Duration::from_secs(5), listener.accept())
            .await
            .expect("transient registration within bounded window")
            .expect("accept");
        let (reader, mut writer) = stream.split();
        let mut reader = BufReader::new(reader);
        writer
            .write_all(
                b"{\"type\":\"daemon_hello\",\"protocol\":{\"name\":\"prime-agent.daemon\",\"version\":7}}\n",
            )
            .await
            .expect("hello");
        let mut line = String::new();
        reader.read_line(&mut line).await.expect("register");
        let envelope: Value = serde_json::from_str(line.trim()).expect("envelope");
        let request_id = envelope["id"].as_str().unwrap_or_default().to_string();
        let response = json!({
            "id": request_id,
            "type": "response",
            "command": "worker_register",
            "success": false,
            "error": "Supervisor is shutting down",
        });
        writer
            .write_all(format!("{response}\n").as_bytes())
            .await
            .expect("refuse");
        let retry = tokio::time::timeout(Duration::from_secs(10), listener.accept())
            .await
            .expect("a transient refusal retries")
            .expect("accept");
        drop(retry);
        drop(handle);
    }

    struct ReportingRead<R> {
        inner: R,
        delivered: Arc<tokio::sync::Notify>,
    }

    impl<R: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for ReportingRead<R> {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            let before = buf.filled().len();
            let poll = std::pin::Pin::new(&mut self.inner).poll_read(cx, buf);
            if buf.filled().len() > before {
                self.delivered.notify_one();
            }
            poll
        }
    }

    #[tokio::test]
    async fn a_signal_mid_broadcast_line_keeps_the_registration_connection() {
        let (worker_side, supervisor_side) = tokio::io::duplex(4096);
        let (worker_read, worker_write) = tokio::io::split(worker_side);
        let (supervisor_read, mut supervisor_write) = tokio::io::split(supervisor_side);
        let mut supervisor_reader = BufReader::new(supervisor_read);
        let delivered = Arc::new(tokio::sync::Notify::new());
        let reader: Box<dyn AsyncReadHalf> = Box::new(ReportingRead {
            inner: worker_read,
            delivered: Arc::clone(&delivered),
        });
        let writer: Box<dyn AsyncWriteHalf> = Box::new(worker_write);
        let (tx, signals) = mpsc::unbounded_channel();
        let mut task = RegistrationTask {
            supervisor_socket_path: PathBuf::new(),
            identity: Identity {
                active_session_id: "abc123def456".to_string(),
                socket_path: "worker.sock".to_string(),
                worker_instance_id: "instance-1".to_string(),
                token: "bootstrap-token".to_string(),
            },
            session_id: Arc::new(std::sync::Mutex::new(None)),
            retired: Arc::new(tokio::sync::Notify::new()),
            registered: tokio::sync::watch::channel(0u64).0,
            signals,
        };
        let held =
            tokio::spawn(async move { task.hold_connection(BufReader::new(reader), writer).await });

        let broadcast = b"{\"type\":\"event\",\"event\":{\"type\":\"daemon_roster\"}}\n";
        let (first_part, rest) = broadcast.split_at(20);
        supervisor_write
            .write_all(first_part)
            .await
            .expect("write first part");
        delivered.notified().await;
        tx.send(RegistrationSignal::SessionCreated {
            session_id: "session-uuid-1".to_string(),
        })
        .expect("signal");

        let mut line = String::new();
        supervisor_reader
            .read_line(&mut line)
            .await
            .expect("read re-register");
        let envelope: Value = serde_json::from_str(line.trim()).expect("parse re-register");
        assert_eq!(envelope["command"]["sessionId"], "session-uuid-1");
        let response = json!({
            "id": envelope["id"],
            "type": "response",
            "command": "worker_register",
            "success": true,
        });
        supervisor_write.write_all(rest).await.expect("write rest");
        supervisor_write
            .write_all(format!("{response}\n").as_bytes())
            .await
            .expect("respond");
        drop(tx);
        let held = tokio::time::timeout(Duration::from_secs(5), held)
            .await
            .expect("the hold ends")
            .expect("join")
            .map_err(|error| format!("{error:#}"));
        assert_eq!(held, Ok(()));
    }
}
