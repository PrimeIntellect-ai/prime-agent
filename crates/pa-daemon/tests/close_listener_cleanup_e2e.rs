#![cfg(unix)]

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

const BIND_CAPTURE_GAP_MS: &str = "2000";

fn socket_identity(path: &Path) -> (u64, u64) {
    let metadata = std::fs::symlink_metadata(path).expect("stat socket file");
    (metadata.dev(), metadata.ino())
}

fn rename_bound_socket_aside(socket: &Path) -> PathBuf {
    let aside: PathBuf = socket.parent().expect("socket parent").join(format!(
        "{}.poisoned-aside",
        socket
            .file_name()
            .expect("socket file name")
            .to_string_lossy()
    ));
    std::fs::rename(socket, &aside).expect("rename the bound socket file aside");
    aside
}

fn bind_poisoning_successor(socket: &Path) -> (UnixListener, (u64, u64)) {
    let successor = UnixListener::bind(socket).expect("bind the poisoning successor");
    let identity = socket_identity(socket);
    (successor, identity)
}

fn assert_successor_serves(socket: &Path, identity: (u64, u64)) {
    assert!(
        socket.exists(),
        "the successor's live socket survived the poisoned owner's exit"
    );
    assert_eq!(
        socket_identity(socket),
        identity,
        "the file at the path is still the successor's, not a new file"
    );
    let connect = UnixStream::connect(socket).expect("the successor socket still accepts");
    drop(connect);
}

struct ProcessGuard {
    child: Child,
}

impl Drop for ProcessGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn wait_clean_exit(child: &mut Child, budget: Duration) -> std::process::ExitStatus {
    let deadline = Instant::now() + budget;
    loop {
        if let Some(status) = child.try_wait().expect("poll child") {
            assert!(
                status.success(),
                "the exit path must end in a clean exit 0, not {status}"
            );
            return status;
        }
        assert!(Instant::now() < deadline, "the child did not exit");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn wait_socket_file(socket: &Path) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !socket.exists() {
        assert!(Instant::now() < deadline, "socket file never appeared");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn spawn_supervisor(socket: &Path, agent_dir: &Path) -> ProcessGuard {
    std::fs::create_dir_all(agent_dir).expect("agent dir");
    let child = Command::new(env!("CARGO_BIN_EXE_pa-daemon"))
        .arg("supervisor")
        .arg("--socket")
        .arg(socket)
        .arg("--agent-dir")
        .arg(agent_dir)
        .env("PRIME_AGENT_CODING_AGENT_DIR", agent_dir)
        .env_remove("PA_API_KEY")
        .env(pa_daemon::socket::BIND_CAPTURE_GAP_ENV, BIND_CAPTURE_GAP_MS)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn pa-daemon supervisor");
    ProcessGuard { child }
}

fn spawn_worker(dir: &Path, socket: &Path, supervisor_socket: &Path, token: &str) -> ProcessGuard {
    std::fs::create_dir_all(dir.join("agent")).expect("agent dir");
    let child = Command::new(env!("CARGO_BIN_EXE_pa-daemon"))
        .arg("worker")
        .env(pa_daemon::worker::WORKER_ROLE_ENV, "1")
        .env(pa_daemon::worker::WORKER_TOKEN_ENV, token)
        .env(
            pa_daemon::worker::WORKER_ACTIVE_SESSION_ID_ENV,
            "poisoned-capture",
        )
        .env(pa_daemon::worker::WORKER_SOCKET_ENV, socket)
        .env(
            pa_daemon::worker::WORKER_SUPERVISOR_SOCKET_ENV,
            supervisor_socket,
        )
        .env(
            pa_daemon::worker::WORKER_RECOVERY_JOURNAL_ENV,
            dir.join("recovery.jsonl"),
        )
        .env("PRIME_AGENT_CODING_AGENT_DIR", dir.join("agent"))
        .env(pa_daemon::socket::BIND_CAPTURE_GAP_ENV, BIND_CAPTURE_GAP_MS)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn pa-daemon worker");
    ProcessGuard { child }
}

fn spawn_rejecting_supervisor(socket: &Path) {
    let listener = UnixListener::bind(socket).expect("bind the rejecting supervisor");
    std::thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept the registration");
        let mut write_half = stream.try_clone().expect("clone the registration");
        let _ = write_half.write_all(br#"{"type":"daemon_hello"}"#);
        let _ = write_half.write_all(b"\n");
        let _ = write_half.flush();
        let mut line = String::new();
        let mut reader = BufReader::new(stream);
        reader
            .read_line(&mut line)
            .expect("read the worker registration");
        let request_id = serde_json::from_str::<Value>(&line)
            .expect("registration envelope")
            .get("id")
            .and_then(Value::as_str)
            .expect("registration id")
            .to_string();
        let rejection = json!({
            "id": request_id,
            "success": false,
            "error": "Unknown session worker: the supervisor holds no descriptor for this identity",
        });
        let _ = write_half.write_all(format!("{rejection}\n").as_bytes());
        let _ = write_half.flush();
    });
}

fn supervisor_hello_line(socket: &Path) -> Value {
    let stream = UnixStream::connect(socket).expect("connect the supervisor aside socket");
    stream
        .set_read_timeout(Some(Duration::from_millis(100)))
        .expect("set timeout");
    let mut reader = BufReader::new(stream);
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut line = String::new();
    loop {
        assert!(
            Instant::now() < deadline,
            "the poisoned supervisor never served its hello"
        );
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => {
                line.clear();
                std::thread::sleep(Duration::from_millis(20));
            }
            Ok(_) => return serde_json::from_str(&line).expect("hello line"),
        }
    }
}

struct WorkerClient {
    stream: UnixStream,
}

impl WorkerClient {
    fn connect(socket: &Path, token: &str) -> Self {
        let stream = UnixStream::connect(socket).expect("connect the worker aside socket");
        stream
            .set_read_timeout(Some(Duration::from_millis(100)))
            .expect("set timeout");
        let mut client = WorkerClient { stream };
        let (header, _payload) = client.read_frame();
        assert_eq!(header["outboundType"], "daemon_hello", "worker hello");
        let auth = client.request(
            "worker_auth",
            &json!({
                "token": token,
                "supervisorGeneration": "sup:poisoned-capture",
                "supervisorPid": 1,
                "supervisorSocketPath": "/nonexistent/supervisor.sock",
            }),
        );
        assert_eq!(auth["success"], true, "worker auth failed: {auth}");
        client
    }

    fn send_frame(&mut self, header: &Value, payload: &Value) {
        let frame = pa_daemon::framing::encode_private_frame(
            header,
            &serde_json::to_vec(payload).expect("payload"),
            pa_daemon::framing::DEFAULT_PRIVATE_FRAME_LIMITS,
        )
        .expect("encode frame");
        self.stream.write_all(&frame).expect("write frame");
        self.stream.flush().expect("flush");
    }

    fn request(&mut self, command_type: &str, payload: &Value) -> Value {
        let request_id = format!("req-{command_type}");
        self.send_frame(
            &json!({
                "kind": "command",
                "requestId": request_id,
                "commandType": command_type,
            }),
            payload,
        );
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            assert!(Instant::now() < deadline, "no response for {command_type}");
            let (header, body) = self.read_frame();
            if header["outboundType"].as_str() == Some("response")
                && header["requestId"].as_str() == Some(&request_id)
            {
                return serde_json::from_slice(&body).expect("response body");
            }
        }
    }

    fn read_frame(&mut self) -> (Value, Vec<u8>) {
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut prefix = [0u8; 8];
        read_exact_timeout(&mut self.stream, &mut prefix, deadline);
        let header_len = u32::from_be_bytes(prefix[0..4].try_into().unwrap()) as usize;
        let payload_len = u32::from_be_bytes(prefix[4..8].try_into().unwrap()) as usize;
        let mut header = vec![0u8; header_len];
        read_exact_timeout(&mut self.stream, &mut header, deadline);
        let mut payload = vec![0u8; payload_len];
        read_exact_timeout(&mut self.stream, &mut payload, deadline);
        let header: Value = serde_json::from_slice(&header).expect("frame header");
        (header, payload)
    }
}

fn read_exact_timeout(stream: &mut UnixStream, buffer: &mut [u8], deadline: Instant) {
    let mut read = 0usize;
    while read < buffer.len() {
        assert!(Instant::now() < deadline, "worker frame read timed out");
        match stream.read(&mut buffer[read..]) {
            Ok(0) => panic!("worker closed the connection mid-frame"),
            Ok(n) => read += n,
            Err(error)
                if error.kind() == std::io::ErrorKind::WouldBlock
                    || error.kind() == std::io::ErrorKind::TimedOut => {}
            Err(error) => panic!("worker read: {error}"),
        }
    }
}

#[test]
fn a_poisoned_workers_shutdown_exit_spares_the_successors_live_socket() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let socket = dir.path().join("worker.sock");
    let mut worker = spawn_worker(
        dir.path(),
        &socket,
        &dir.path().join("absent-supervisor.sock"),
        "poisoned-shutdown-token",
    );
    wait_socket_file(&socket);
    let aside = rename_bound_socket_aside(&socket);
    let (_successor, successor_identity) = bind_poisoning_successor(&socket);
    let mut client = WorkerClient::connect(&aside, "poisoned-shutdown-token");
    let shutdown = client.request("shutdown", &json!({}));
    assert_eq!(shutdown["success"], true, "shutdown failed: {shutdown}");
    wait_clean_exit(&mut worker.child, Duration::from_secs(10));
    assert_successor_serves(&socket, successor_identity);
}

#[test]
fn a_poisoned_supervisors_drain_spares_the_successors_live_socket() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let socket = dir.path().join("daemon.sock");
    let agent_dir = dir.path().join("agent");
    let mut daemon = spawn_supervisor(&socket, &agent_dir);
    wait_socket_file(&socket);
    let aside = rename_bound_socket_aside(&socket);
    let (_successor, successor_identity) = bind_poisoning_successor(&socket);
    let hello = supervisor_hello_line(&aside);
    assert_eq!(hello["type"], "daemon_hello", "supervisor hello: {hello}");
    let _ = Command::new("kill")
        .arg("-TERM")
        .arg(daemon.child.id().to_string())
        .status()
        .expect("SIGTERM the supervisor");
    wait_clean_exit(&mut daemon.child, Duration::from_secs(10));
    assert_successor_serves(&socket, successor_identity);
}

#[cfg(target_os = "linux")]
#[test]
fn a_refused_registrations_exit_removes_the_workers_own_dead_socket() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let socket = dir.path().join("worker.sock");
    let supervisor_socket = dir.path().join("rejecting-supervisor.sock");
    spawn_rejecting_supervisor(&supervisor_socket);
    let mut worker = spawn_worker(
        dir.path(),
        &socket,
        &supervisor_socket,
        "refused-registration-token",
    );
    wait_socket_file(&socket);
    wait_clean_exit(&mut worker.child, Duration::from_secs(10));
    assert!(
        !socket.exists(),
        "the refused worker's own dead socket file is removed, not left stale"
    );
}

#[cfg(not(target_os = "linux"))]
#[test]
fn a_refused_registrations_exit_preserves_its_dead_file_off_linux() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let socket = dir.path().join("worker.sock");
    let supervisor_socket = dir.path().join("rejecting-supervisor.sock");
    spawn_rejecting_supervisor(&supervisor_socket);
    let mut worker = spawn_worker(
        dir.path(),
        &socket,
        &supervisor_socket,
        "refused-registration-token",
    );
    wait_socket_file(&socket);
    wait_clean_exit(&mut worker.child, Duration::from_secs(10));
    assert!(
        socket.exists(),
        "off Linux the refusal exit never claims the dead file from the probe alone"
    );
}

#[test]
fn a_refused_registrations_exit_spares_the_poisoning_successor() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let socket = dir.path().join("worker.sock");
    let supervisor_socket = dir.path().join("rejecting-supervisor.sock");
    spawn_rejecting_supervisor(&supervisor_socket);
    let mut worker = spawn_worker(
        dir.path(),
        &socket,
        &supervisor_socket,
        "refused-poisoned-token",
    );
    wait_socket_file(&socket);
    let _aside = rename_bound_socket_aside(&socket);
    let (_successor, successor_identity) = bind_poisoning_successor(&socket);
    wait_clean_exit(&mut worker.child, Duration::from_secs(10));
    assert_successor_serves(&socket, successor_identity);
}
