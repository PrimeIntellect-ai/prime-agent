use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use pa_types::daemon::{
    DaemonCommand, DaemonProtocolInfo, DaemonResponse, DAEMON_PROTOCOL_VERSION,
};
use pa_types::platform::transport::{connect_blocking, BlockingTransportStream};
use serde_json::json;

use crate::config;

const REQUEST_TIMEOUT_MS: u64 = 30_000;
const HELLO_TIMEOUT_MS: u64 = 15_000;
const READ_POLL: Duration = Duration::from_millis(50);

#[derive(Debug)]
pub(crate) struct DaemonClient {
    socket_path: PathBuf,
    reader: BufReader<Box<dyn BlockingTransportStream>>,
    partial_line: Vec<u8>,
    writer: Box<dyn BlockingTransportStream>,
    hello: Option<serde_json::Value>,
    daemon_closing_reason: Option<String>,
    request_id: u64,
    protocol_client_id: String,
}

impl DaemonClient {
    pub(crate) fn connect(socket_path: &Path) -> Result<Self> {
        Self::connect_raw(socket_path).map_err(|error| {
            anyhow!(
                "Failed to connect to the Prime Agent daemon: {}. {}",
                node_connect_error(&error, socket_path),
                endpoint_details(socket_path)
            )
        })
    }

    pub(crate) fn connect_probe(socket_path: &Path) -> Result<Self> {
        Self::connect_raw(socket_path).map_err(|error| anyhow!("connect: {error}"))
    }

    fn connect_raw(socket_path: &Path) -> std::io::Result<Self> {
        let stream = connect_blocking(socket_path)?;
        let writer = stream.try_clone_box()?;
        Ok(DaemonClient {
            socket_path: socket_path.to_path_buf(),
            reader: BufReader::new(stream),
            partial_line: Vec::new(),
            writer,
            hello: None,
            daemon_closing_reason: None,
            request_id: 0,
            protocol_client_id: format!("daemon-client:{}", uuid::Uuid::new_v4()),
        })
    }

    pub(crate) fn request(&mut self, command: DaemonCommand) -> Result<DaemonResponse> {
        self.request_with_timeout(command, REQUEST_TIMEOUT_MS)
    }

    pub(crate) fn request_with_timeout(
        &mut self,
        command: DaemonCommand,
        timeout_ms: u64,
    ) -> Result<DaemonResponse> {
        let command_type = command_type_name(&command).to_string();
        let operation = Operation::Command(&command_type);
        let hello = self.wait_for_hello(HELLO_TIMEOUT_MS)?;
        let protocol = daemon_protocol(&hello)?;
        if protocol.version < DAEMON_PROTOCOL_VERSION {
            return Err(anyhow!(
                "The running Prime Agent daemon does not support {command_type}."
            ));
        }
        self.request_id += 1;
        let id = format!("daemon_{}", self.request_id);
        let mut command_value = serde_json::to_value(command)?;
        if !command_value.is_object() {
            return Err(anyhow!("invalid daemon command"));
        }
        command_value["id"] = serde_json::Value::String(id.clone());
        let envelope = json!({
            "type": "command",
            "id": id,
            "protocol": protocol,
            "clientId": self.protocol_client_id,
            "command": command_value,
        });
        let mut line = serde_json::to_string(&envelope)?;
        line.push('\n');
        self.writer.write_all(line.as_bytes())?;
        self.writer.flush()?;

        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            let line = self.read_line(deadline, timeout_ms, operation)?;
            let value: serde_json::Value = match serde_json::from_str(line.trim()) {
                Ok(value) => value,
                Err(_) => continue,
            };
            match value.get("type").and_then(serde_json::Value::as_str) {
                Some("daemon_hello") => self.hello = Some(value),
                Some("daemon_closing") => {
                    self.daemon_closing_reason = value
                        .get("reason")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_string);
                }
                Some("response")
                    if value.get("id").and_then(serde_json::Value::as_str) == Some(id.as_str()) =>
                {
                    return serde_json::from_value(value)
                        .map_err(|error| anyhow!("invalid daemon response: {error}"));
                }
                _ => {}
            }
        }
    }

    pub(crate) fn wait_for_hello(&mut self, timeout_ms: u64) -> Result<serde_json::Value> {
        if let Some(hello) = &self.hello {
            return Ok(hello.clone());
        }
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            let line = self.read_line(deadline, timeout_ms, Operation::Handshake)?;
            let value: serde_json::Value = match serde_json::from_str(line.trim()) {
                Ok(value) => value,
                Err(_) => continue,
            };
            if value.get("type").and_then(serde_json::Value::as_str) == Some("daemon_hello") {
                self.hello = Some(value.clone());
                return Ok(value);
            }
        }
    }

    fn read_line(
        &mut self,
        deadline: Instant,
        timeout_ms: u64,
        operation: Operation<'_>,
    ) -> Result<String> {
        loop {
            self.reader
                .get_mut()
                .set_read_timeout(READ_POLL)
                .map_err(|error| anyhow!("daemon socket error: {error}"))?;
            let read = self.reader.read_until(b'\n', &mut self.partial_line);
            match read {
                Ok(0) => {
                    let reason = self
                        .daemon_closing_reason
                        .as_deref()
                        .map(|reason| format!(" Reason: {reason}."))
                        .unwrap_or_default();
                    return Err(anyhow!(
                        "Connection to the Prime Agent daemon closed.{reason} {}",
                        endpoint_details(&self.socket_path)
                    ));
                }
                Ok(_) => {
                    let line = String::from_utf8(std::mem::take(&mut self.partial_line)).map_err(
                        |_| anyhow!("daemon socket error: stream did not contain valid UTF-8"),
                    )?;
                    if line.trim().is_empty() {
                        continue;
                    }
                    return Ok(line);
                }
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock
                        || error.kind() == std::io::ErrorKind::TimedOut =>
                {
                    if Instant::now() >= deadline {
                        return Err(anyhow!(
                            "Timed out after {timeout_ms}ms {}. {}",
                            operation.wait_description(),
                            endpoint_details(&self.socket_path)
                        ));
                    }
                }
                Err(error) => {
                    return Err(anyhow!("daemon socket error: {error}"));
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
enum Operation<'a> {
    Handshake,
    Command(&'a str),
}

impl Operation<'_> {
    fn wait_description(&self) -> String {
        match self {
            Operation::Handshake => "waiting for the Prime Agent daemon handshake".to_string(),
            Operation::Command(command_type) => {
                format!("waiting for the Prime Agent daemon response to \"{command_type}\"")
            }
        }
    }
}

fn command_type_name(command: &DaemonCommand) -> &str {
    pa_daemon::protocol::command_type_name(command)
}

fn daemon_protocol(hello: &serde_json::Value) -> Result<DaemonProtocolInfo> {
    hello
        .get("protocol")
        .cloned()
        .and_then(|value| serde_json::from_value(value).ok())
        .ok_or_else(|| anyhow!("invalid daemon hello"))
}

fn endpoint_details(socket_path: &Path) -> String {
    let log = pa_daemon::paths::daemon_log_path(socket_path, &config::get_agent_dir());
    format!(
        "Socket: {}. Daemon log: {}.",
        socket_path.display(),
        log.display()
    )
}

fn node_connect_error(error: &std::io::Error, socket_path: &Path) -> String {
    let path = socket_path.display().to_string();
    match error.kind() {
        std::io::ErrorKind::NotFound => format!("connect ENOENT {path}"),
        std::io::ErrorKind::ConnectionRefused => format!("connect ECONNREFUSED {path}"),
        std::io::ErrorKind::PermissionDenied => format!("connect EACCES {path}"),
        _ => error.to_string(),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    fn list_command(id: &str) -> DaemonCommand {
        DaemonCommand::List {
            id: Some(id.to_string()),
            all: Some(false),
            cwd: None,
            session_dir: None,
            include_client_owned: None,
            rest: serde_json::Map::new(),
        }
    }

    #[test]
    fn request_matches_response_by_id() {
        let dir = tempfile::TempDir::new().unwrap();
        let socket = dir.path().join("daemon.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut writer = stream.try_clone().unwrap();
            let mut reader = BufReader::new(stream);
            writer.write_all(b"{\"type\":\"daemon_hello\",\"protocol\":{\"name\":\"prime-agent.daemon\",\"version\":7},\"serverCapabilities\":[]}\n").unwrap();
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let request: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
            let id = request["id"].as_str().unwrap();
            let response = format!(
                "{{\"id\":\"{id}\",\"type\":\"response\",\"command\":\"list\",\"success\":true,\"data\":{{\"sessions\":[]}}}}\n"
            );
            writer.write_all(response.as_bytes()).unwrap();
        });
        let mut client = DaemonClient::connect(&socket).unwrap();
        let response = client.request(list_command("daemon_1")).unwrap();
        assert!(response.success);
        assert!(server.join().is_ok());
    }

    #[test]
    fn connect_error_matches_node_text() {
        let dir = tempfile::TempDir::new().unwrap();
        let socket = dir.path().join("missing.sock");
        let error = DaemonClient::connect(&socket).unwrap_err();
        let text = error.to_string();
        assert!(
            text.starts_with("Failed to connect to the Prime Agent daemon: connect ENOENT "),
            "{text}"
        );
        assert!(text.contains("Socket: "), "{text}");
        assert!(text.contains("Daemon log: "), "{text}");
    }

    #[test]
    fn socket_close_reports_daemon_closing_reason() {
        let dir = tempfile::TempDir::new().unwrap();
        let socket = dir.path().join("daemon.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut writer = stream.try_clone().unwrap();
            let mut reader = BufReader::new(stream);
            writer
                .write_all(b"{\"type\":\"daemon_hello\",\"protocol\":{\"name\":\"prime-agent.daemon\",\"version\":7}}\n")
                .unwrap();
            writer
                .write_all(b"{\"type\":\"daemon_closing\",\"reason\":\"shutdown\"}\n")
                .unwrap();
            writer.flush().unwrap();
            let mut request = String::new();
            reader.read_line(&mut request).unwrap();
            drop(writer);
            drop(reader);
        });
        let mut client = DaemonClient::connect(&socket).unwrap();
        let error = client.request(list_command("daemon_1")).unwrap_err();
        let text = error.to_string();
        assert!(
            text.starts_with("Connection to the Prime Agent daemon closed. Reason: shutdown."),
            "{text}"
        );
        assert!(text.contains("Socket: "), "{text}");
        server.join().unwrap();
    }

    #[derive(Debug)]
    struct ScriptedReads(std::collections::VecDeque<Option<&'static [u8]>>);

    impl std::io::Read for ScriptedReads {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            match self.0.pop_front() {
                Some(Some(bytes)) => {
                    buf[..bytes.len()].copy_from_slice(bytes);
                    Ok(bytes.len())
                }
                Some(None) => Err(std::io::ErrorKind::WouldBlock.into()),
                None => Ok(0),
            }
        }
    }

    impl std::io::Write for ScriptedReads {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl BlockingTransportStream for ScriptedReads {
        fn try_clone_box(&self) -> std::io::Result<Box<dyn BlockingTransportStream>> {
            Err(std::io::ErrorKind::Unsupported.into())
        }

        fn set_read_timeout(&self, _: Duration) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn read_line_keeps_bytes_across_poll_timeouts() {
        let dir = tempfile::TempDir::new().unwrap();
        let socket = dir.path().join("daemon.sock");
        let _listener = UnixListener::bind(&socket).unwrap();
        let mut client = DaemonClient::connect(&socket).unwrap();
        let line: &'static [u8] = "{\"type\":\"daemon_hello\",\"name\":\"é\"}\n".as_bytes();
        let split = line.len() - 4;
        client.reader = BufReader::new(Box::new(ScriptedReads(
            [
                Some(&line[..10]),
                None,
                Some(&line[10..split]),
                None,
                Some(&line[split..]),
            ]
            .into(),
        )));
        let read = client
            .read_line(
                Instant::now() + Duration::from_secs(10),
                10_000,
                Operation::Handshake,
            )
            .unwrap();
        assert_eq!(read.as_bytes(), line);
    }
}
