#![cfg(unix)]

#[path = "support/daemon_socket.rs"]
mod daemon_socket;

use std::io::{Read, Write};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

fn socket_identity(path: &Path) -> (u64, u64) {
    let metadata = std::fs::symlink_metadata(path).expect("stat socket file");
    (metadata.dev(), metadata.ino())
}

fn bind_replacement_at(socket: &Path, original_identity: (u64, u64)) -> (UnixListener, (u64, u64)) {
    let aside: PathBuf = socket.parent().expect("socket parent").join(format!(
        "{}.replaced-aside",
        socket
            .file_name()
            .expect("socket file name")
            .to_string_lossy()
    ));
    std::fs::rename(socket, &aside).expect("rename the original socket file aside");
    let replacement = UnixListener::bind(socket).expect("bind the replacement socket");
    let identity = socket_identity(socket);
    assert_ne!(
        identity, original_identity,
        "the replacement must be a different file than the one the daemon bound"
    );
    (replacement, identity)
}

fn assert_replacement_serves(socket: &Path, identity: (u64, u64)) {
    assert!(
        socket.exists(),
        "the replacement socket file survived the old owner's exit"
    );
    assert_eq!(
        socket_identity(socket),
        identity,
        "the file at the path is still the replacement's, not a new file"
    );
    let connect = UnixStream::connect(socket).expect("the replacement socket still accepts");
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

fn wait_socket_ready(socket: &Path) {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if UnixStream::connect(socket).is_ok() {
            return;
        }
        assert!(Instant::now() < deadline, "daemon socket never came up");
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
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn pa-daemon supervisor");
    ProcessGuard { child }
}

fn spawn_worker(
    dir: &Path,
    socket: &Path,
    token: &str,
    lost_window_ms: Option<&str>,
) -> ProcessGuard {
    std::fs::create_dir_all(dir.join("agent")).expect("agent dir");
    let mut command = Command::new(env!("CARGO_BIN_EXE_pa-daemon"));
    command
        .arg("worker")
        .env(pa_daemon::worker::WORKER_ROLE_ENV, "1")
        .env(pa_daemon::worker::WORKER_TOKEN_ENV, token)
        .env(
            pa_daemon::worker::WORKER_ACTIVE_SESSION_ID_ENV,
            "socket-identity-guard",
        )
        .env(pa_daemon::worker::WORKER_SOCKET_ENV, socket)
        .env(
            pa_daemon::worker::WORKER_SUPERVISOR_SOCKET_ENV,
            dir.join("absent-supervisor.sock"),
        )
        .env(
            pa_daemon::worker::WORKER_RECOVERY_JOURNAL_ENV,
            dir.join("recovery.jsonl"),
        )
        .env("PRIME_AGENT_CODING_AGENT_DIR", dir.join("agent"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(window) = lost_window_ms {
        command.env(
            pa_daemon::worker::WORKER_SUPERVISOR_LOST_EXIT_MS_ENV,
            window,
        );
    }
    let child = command.spawn().expect("spawn pa-daemon worker");
    ProcessGuard { child }
}

fn wait_worker_socket(socket: &Path) {
    daemon_socket::wait_until_listening(socket, Duration::from_secs(15));
}

struct WorkerClient {
    stream: UnixStream,
}

impl WorkerClient {
    fn connect(socket: &Path, token: &str) -> Self {
        let stream = UnixStream::connect(socket).expect("connect worker socket");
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
                "supervisorGeneration": "sup:socket-identity-guard",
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

/// The survivor-wakes scenario on the orphan exit (`supervisor_lost.rs`
/// `exit_orphaned`): the supervisor relaunches a stopped worker's
/// replacement on the same deterministic socket path, and the old
/// process's late orphan exit must leave the replacement's live socket
/// alone - a stale-socket unlink there bounces every route to the
/// replacement until the next relaunch cycle.
#[test]
fn orphan_exit_never_unlinks_a_replacement_bound_on_the_worker_path() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let socket = dir.path().join("worker.sock");
    // The zero window exits the worker at the first availability check
    // (1.5s after boot); the replacement is bound long before it.
    let mut worker = spawn_worker(dir.path(), &socket, "orphan-guard-token", Some("0"));
    wait_worker_socket(&socket);
    let original = socket_identity(&socket);
    let (_replacement, replacement_identity) = bind_replacement_at(&socket, original);
    // The oracle's served-path precondition: the exit must fire with the
    // replacement in place, or a pass would say nothing about the guard.
    assert!(
        worker.child.try_wait().expect("poll worker").is_none(),
        "the replacement must be bound before the orphan exit fires"
    );
    wait_clean_exit(&mut worker.child, Duration::from_secs(15));
    assert_replacement_serves(&socket, replacement_identity);
}

// `unix_listener_definitely_closed` never claims closure off Linux (a full
// backlog also refuses there), so the exit deliberately keeps the file.
#[cfg(target_os = "linux")]
#[test]
fn routed_shutdown_removes_the_workers_own_socket_file() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let socket = dir.path().join("worker.sock");
    let mut worker = spawn_worker(dir.path(), &socket, "shutdown-guard-token", Some("15000"));
    wait_worker_socket(&socket);
    let mut client = WorkerClient::connect(&socket, "shutdown-guard-token");
    let shutdown = client.request("shutdown", &json!({}));
    assert_eq!(shutdown["success"], true, "shutdown failed: {shutdown}");
    wait_clean_exit(&mut worker.child, Duration::from_secs(10));
    assert!(
        !socket.exists(),
        "the graceful exit removed the worker's own socket file"
    );
}

/// The replaced-socket scenario on the routed `shutdown` arm
/// (`worker.rs` `exit_after_close`): the same survivor class as the
/// orphan exit - a file replaced at the path after the bind is never
/// unlinked by the old owner's exit.
#[test]
fn routed_shutdown_never_unlinks_a_replacement_bound_on_the_worker_path() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let socket = dir.path().join("worker.sock");
    let mut worker = spawn_worker(dir.path(), &socket, "shutdown-guard-token", Some("15000"));
    wait_worker_socket(&socket);
    // Authenticate first: the supervisor role both arms the routed
    // `shutdown` arm and disarms the orphan monitor (claims > 0), so the
    // exit below is `exit_after_close` alone.
    let mut client = WorkerClient::connect(&socket, "shutdown-guard-token");
    let original = socket_identity(&socket);
    let (_replacement, replacement_identity) = bind_replacement_at(&socket, original);
    assert!(
        worker.child.try_wait().expect("poll worker").is_none(),
        "the replacement must be bound before the shutdown exit fires"
    );
    let shutdown = client.request("shutdown", &json!({}));
    assert_eq!(shutdown["success"], true, "shutdown failed: {shutdown}");
    wait_clean_exit(&mut worker.child, Duration::from_secs(10));
    assert_replacement_serves(&socket, replacement_identity);
}

#[test]
fn a_drained_supervisor_never_unlinks_a_replaced_socket_file() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let socket = dir.path().join("daemon.sock");
    let agent_dir = dir.path().join("agent");
    let mut daemon = spawn_supervisor(&socket, &agent_dir);
    wait_socket_ready(&socket);
    let original = socket_identity(&socket);
    let (_replacement, replacement_identity) = bind_replacement_at(&socket, original);
    assert!(
        daemon.child.try_wait().expect("poll supervisor").is_none(),
        "the replacement must be bound before the supervisor's exit"
    );
    let _ = Command::new("kill")
        .arg("-TERM")
        .arg(daemon.child.id().to_string())
        .status()
        .expect("SIGTERM the supervisor");
    wait_clean_exit(&mut daemon.child, Duration::from_secs(10));
    assert_replacement_serves(&socket, replacement_identity);
}
