// The kernel census scans /proc: Linux only.
#![cfg(target_os = "linux")]

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

static TEST_LOCK: Mutex<()> = Mutex::new(());

fn test_lock() -> MutexGuard<'static, ()> {
    TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn kernel_python() -> Option<PathBuf> {
    if let Some(explicit) = std::env::var_os("PA_E2E_KERNEL_PYTHON") {
        let explicit = PathBuf::from(explicit);
        assert!(
            explicit.exists(),
            "PA_E2E_KERNEL_PYTHON {} not found",
            explicit.display()
        );
        return Some(explicit);
    }
    let candidate = PathBuf::from(std::env::var("HOME").map_or_else(
        |_| "/home/ubuntu/.prime/agent/kernel-venv/bin/python".to_string(),
        |home| format!("{home}/.prime/agent/kernel-venv/bin/python"),
    ));
    if candidate.exists() {
        return Some(candidate);
    }
    eprintln!(
        "kernel python {} not found; skipping live kernel-dispose e2e",
        candidate.display()
    );
    None
}

fn kernel_pids() -> Vec<u32> {
    let mut found = Vec::new();
    let entries = std::fs::read_dir("/proc").unwrap_or_else(|e| panic!("read /proc: {e}"));
    for entry in entries.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        let Ok(cmdline) = std::fs::read_to_string(format!("/proc/{pid}/cmdline")) else {
            continue;
        };
        let args: Vec<&str> = cmdline.split('\0').collect();
        if args.windows(2).any(|window| window == ["-m", "rlm.repl"]) {
            found.push(pid);
        }
    }
    found.sort_unstable();
    found
}

fn await_new_kernel(baseline: &[u32], budget: Duration) -> Vec<u32> {
    let deadline = Instant::now() + budget;
    loop {
        let fresh: Vec<u32> = kernel_pids()
            .into_iter()
            .filter(|pid| !baseline.contains(pid))
            .collect();
        if !fresh.is_empty() {
            return fresh;
        }
        assert!(
            Instant::now() < deadline,
            "no kernel process appeared within the budget (baseline {baseline:?})"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn await_kernels_gone(baseline: &[u32], budget: Duration) {
    let deadline = Instant::now() + budget;
    loop {
        let fresh: Vec<u32> = kernel_pids()
            .into_iter()
            .filter(|pid| !baseline.contains(pid))
            .collect();
        if fresh.is_empty() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "kernel processes {fresh:?} outlived the session-end path (missing dispose)"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

struct Daemon {
    child: Child,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[allow(clippy::zombie_processes)]
fn spawn_supervisor(
    socket: &Path,
    agent_dir: &Path,
    kernel_python: &Path,
    lost_window_ms: &str,
) -> Daemon {
    std::fs::create_dir_all(agent_dir).expect("agent dir");
    let child = Command::new(env!("CARGO_BIN_EXE_pa-daemon"))
        .arg("supervisor")
        .arg("--socket")
        .arg(socket)
        .arg("--agent-dir")
        .arg(agent_dir)
        .env("PRIME_AGENT_KERNEL_PYTHON", kernel_python)
        .env("PRIME_AGENT_CODING_AGENT_DIR", agent_dir)
        .env_remove("PRIME_API_KEY")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .env(
            pa_daemon::worker::WORKER_SUPERVISOR_LOST_EXIT_MS_ENV,
            lost_window_ms,
        )
        .spawn()
        .expect("spawn pa-daemon supervisor");
    Daemon { child }
}

fn wait_socket_ready(socket: &Path) {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if UnixStream::connect(socket).is_ok() {
            return;
        }
        assert!(Instant::now() < deadline, "supervisor socket never came up");
        std::thread::sleep(Duration::from_millis(20));
    }
}

struct Client {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
}

impl Client {
    fn connect(socket: &Path) -> (Self, Value) {
        let stream = UnixStream::connect(socket).expect("connect supervisor");
        let writer = stream.try_clone().expect("clone socket");
        let mut client = Client {
            reader: BufReader::new(stream),
            writer,
        };
        let hello = client.read_line();
        (client, hello)
    }

    fn send_command(&mut self, id: &str, command: &Value) {
        self.write_line(&json!({
            "type": "command",
            "id": id,
            "protocol": { "name": "prime-agent.daemon", "version": 7 },
            "command": command,
        }));
    }

    fn write_line(&mut self, value: &Value) {
        let mut line = serde_json::to_string(value).expect("serialize line");
        line.push('\n');
        self.writer.write_all(line.as_bytes()).expect("send");
        self.writer.flush().expect("flush");
    }

    fn read_line(&mut self) -> Value {
        let mut line = String::new();
        let deadline = Instant::now() + Duration::from_mins(2);
        self.reader
            .get_mut()
            .set_read_timeout(Some(Duration::from_millis(100)))
            .expect("set timeout");
        loop {
            match self.reader.read_line(&mut line) {
                Ok(0) => panic!("supervisor closed the connection"),
                Ok(_) if line.trim().is_empty() => line.clear(),
                Ok(_) => return serde_json::from_str(line.trim()).expect("parse line"),
                Err(error) => {
                    assert!(
                        Instant::now() < deadline,
                        "timed out waiting for supervisor line: {error}"
                    );
                }
            }
        }
    }

    fn read_response(&mut self, id: &str) -> Value {
        let deadline = Instant::now() + Duration::from_mins(4);
        loop {
            assert!(Instant::now() < deadline, "no response for id {id}");
            let line = self.read_line();
            if line.get("id").and_then(Value::as_str) == Some(id) {
                return line;
            }
        }
    }
}

fn write_faux_script(dir: &Path) -> PathBuf {
    let receipts_dir = dir.join("receipts");
    std::fs::create_dir_all(&receipts_dir).expect("receipts dir");
    let receipt = receipts_dir.join("cell.json");
    let cell = format!(
        "open({receipt:?}, \"w\").write(\"kernel alive\")\nprint(\"kernel alive\")",
        receipt = receipt.to_string_lossy(),
    );
    let script = dir.join("faux.json");
    std::fs::write(
        &script,
        json!({
            "engine": "faux",
            "responses": [
                { "content": [
                    { "type": "toolCall", "name": "python_repl", "arguments": {
                        "code": cell,
                    } },
                ] },
                { "text": "done" },
            ],
        })
        .to_string(),
    )
    .expect("write faux script");
    script
}

fn create_session_with_kernel(client: &mut Client, dir: &Path, script: &Path, id: &str) -> String {
    let sessions_dir = dir.join("sessions");
    std::fs::create_dir_all(&sessions_dir).expect("sessions dir");
    client.send_command(
        id,
        &json!({
            "type": "create",
            "config": {
                "cwd": dir.to_string_lossy(),
                "sessionDir": sessions_dir.to_string_lossy(),
                "script": script.to_string_lossy(),
            },
        }),
    );
    let created = client.read_response(id);
    assert_eq!(created["success"], true, "create failed: {created}");
    let session_id = created["data"]["activeSessionId"]
        .as_str()
        .or_else(|| created["data"]["id"].as_str())
        .expect("active session id")
        .to_string();
    let prompt_id = format!("{id}-prompt");
    client.send_command(
        &prompt_id,
        &json!({ "type": "prompt", "activeSessionId": session_id, "message": "run the cell" }),
    );
    let prompted = client.read_response(&prompt_id);
    assert_eq!(prompted["success"], true, "prompt failed: {prompted}");
    let idle_id = format!("{id}-idle");
    client.send_command(
        &idle_id,
        &json!({ "type": "wait_for_idle", "activeSessionId": session_id }),
    );
    let idle = client.read_response(&idle_id);
    assert_eq!(idle["success"], true, "wait_for_idle failed: {idle}");
    session_id
}

fn await_receipt(dir: &Path) {
    let receipt = dir.join("receipts").join("cell.json");
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Ok(content) = std::fs::read_to_string(&receipt) {
            assert_eq!(content, "kernel alive");
            return;
        }
        assert!(
            Instant::now() < deadline,
            "kernel cell receipt never appeared at {}",
            receipt.display()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn kill_disposes_the_session_kernel() {
    let Some(kernel_python) = kernel_python() else {
        return;
    };
    let _guard = test_lock();
    let dir = tempfile::TempDir::new().expect("temp dir");
    let agent_dir = dir.path().join("agent");
    let socket = dir.path().join("supervisor.sock");
    let script = write_faux_script(dir.path());
    let baseline = kernel_pids();

    let _daemon = spawn_supervisor(&socket, &agent_dir, &kernel_python, "15000");
    wait_socket_ready(&socket);
    let (mut client, hello) = Client::connect(&socket);
    assert_eq!(hello["type"], "daemon_hello");
    let session_id = create_session_with_kernel(&mut client, dir.path(), &script, "c1");

    let kernels = await_new_kernel(&baseline, Duration::from_mins(2));
    await_receipt(dir.path());

    client.send_command(
        "k1",
        &json!({ "type": "kill", "activeSessionId": session_id }),
    );
    let killed = client.read_response("k1");
    assert_eq!(killed["success"], true, "kill failed: {killed}");
    let _ = kernels;

    await_kernels_gone(&baseline, Duration::from_secs(90));
}

#[test]
fn shutdown_disposes_session_kernels_before_the_worker_exits() {
    let Some(kernel_python) = kernel_python() else {
        return;
    };
    let _guard = test_lock();
    let dir = tempfile::TempDir::new().expect("temp dir");
    let agent_dir = dir.path().join("agent");
    let socket = dir.path().join("supervisor.sock");
    let script = write_faux_script(dir.path());
    let baseline = kernel_pids();

    let _daemon = spawn_supervisor(&socket, &agent_dir, &kernel_python, "15000");
    wait_socket_ready(&socket);
    let (mut client, hello) = Client::connect(&socket);
    assert_eq!(hello["type"], "daemon_hello");
    let _session_id = create_session_with_kernel(&mut client, dir.path(), &script, "c1");
    await_new_kernel(&baseline, Duration::from_mins(2));
    await_receipt(dir.path());

    client.send_command("sd", &json!({ "type": "shutdown" }));
    let shutdown = client.read_response("sd");
    assert_eq!(shutdown["success"], true, "shutdown failed: {shutdown}");

    await_kernels_gone(&baseline, Duration::from_secs(90));
}

#[test]
fn orphan_exit_disposes_the_kernel_before_the_worker_exits() {
    let Some(kernel_python) = kernel_python() else {
        return;
    };
    let _guard = test_lock();
    let dir = tempfile::TempDir::new().expect("temp dir");
    let agent_dir = dir.path().join("agent");
    let socket = dir.path().join("supervisor.sock");
    let script = write_faux_script(dir.path());
    let baseline = kernel_pids();

    let mut daemon = spawn_supervisor(&socket, &agent_dir, &kernel_python, "5000");
    wait_socket_ready(&socket);
    let (mut client, hello) = Client::connect(&socket);
    assert_eq!(hello["type"], "daemon_hello");
    let _session_id = create_session_with_kernel(&mut client, dir.path(), &script, "c1");
    await_new_kernel(&baseline, Duration::from_mins(2));
    await_receipt(dir.path());

    daemon.child.kill().expect("SIGKILL supervisor");
    let _ = daemon.child.wait();

    await_kernels_gone(&baseline, Duration::from_secs(90));
}
