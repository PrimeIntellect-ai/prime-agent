#![cfg(unix)]

#[path = "support/daemon_socket.rs"]
mod daemon_socket;

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

fn kernel_python() -> Option<PathBuf> {
    let candidate = PathBuf::from(std::env::var("HOME").map_or_else(
        |_| "/home/ubuntu/.prime/agent/kernel-venv/bin/python".to_string(),
        |home| format!("{home}/.prime/agent/kernel-venv/bin/python"),
    ));
    if candidate.exists() {
        return Some(candidate);
    }
    eprintln!(
        "kernel python {} not found; skipping live kernel test",
        candidate.display()
    );
    None
}

fn faux_script(dir: &Path) -> PathBuf {
    let path = dir.join("faux-script.json");
    std::fs::write(
        &path,
        json!({
            "engine": "faux",
            "modelId": "faux-1",
            "modelName": "Faux Model",
            "reasoning": false,
            "contextWindow": 128_000,
            "tokensPerSecond": 30,
            "responses": [
                {"content": [
                    {"type": "text", "text": "Running the wedge cell."},
                    {"type": "toolCall", "name": "python_repl", "id": "toolu_wedge01",
                     "arguments": {"code":
                        "import time\nopen('wedge-started', 'w').write('1')\ntime.sleep(300)\nopen('wedge-finished', 'w').write('1')\nprint('cell completed')"}}
                ]},
                {"content": [{"type": "text", "text": "The cell completed."}]}
            ]
        })
        .to_string(),
    )
    .expect("write faux script");
    path
}

struct Supervisor {
    child: Child,
    #[allow(dead_code)]
    socket: PathBuf,
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[allow(clippy::zombie_processes)]
fn spawn_supervisor(socket: &Path, agent_dir: &Path, script: &Path) -> Supervisor {
    std::fs::create_dir_all(agent_dir).expect("agent dir");
    let child = Command::new(env!("CARGO_BIN_EXE_pa-daemon"))
        .arg("supervisor")
        .arg("--socket")
        .arg(socket)
        .arg("--agent-dir")
        .arg(agent_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .env_remove("PRIME_API_KEY")
        .env_remove("PRIME_AGENT_CODING_AGENT_DIR")
        .env(pa_daemon::worker::WORKER_SCRIPT_ENV, script)
        .env(
            "PRIME_AGENT_KERNEL_PYTHON",
            kernel_python().expect("kernel python"),
        )
        .env(
            pa_daemon::worker::WORKER_SUPERVISOR_LOST_EXIT_MS_ENV,
            "15000",
        )
        .spawn()
        .expect("spawn pa-daemon supervisor");
    daemon_socket::wait_until_listening(socket, Duration::from_secs(10));
    Supervisor {
        child,
        socket: socket.to_path_buf(),
    }
}

struct Client {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
    events: Vec<Value>,
}

impl Client {
    fn connect(socket: &Path) -> Client {
        let stream = UnixStream::connect(socket).expect("connect");
        let writer = stream.try_clone().expect("clone");
        let mut client = Client {
            reader: BufReader::new(stream),
            writer,
            events: Vec::new(),
        };
        let hello = client.read_line();
        assert_eq!(hello["type"], "daemon_hello");
        client
    }

    fn read_line(&mut self) -> Value {
        let deadline = Instant::now() + Duration::from_mins(1);
        self.reader
            .get_mut()
            .set_read_timeout(Some(Duration::from_millis(100)))
            .expect("timeout");
        let mut line = String::new();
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

    fn send_command(&mut self, id: &str, command: &Value) {
        let envelope = json!({
            "type": "command",
            "id": id,
            "protocol": { "name": "prime-agent.daemon", "version": 7 },
            "command": command,
        });
        let mut line = serde_json::to_string(&envelope).expect("serialize");
        line.push('\n');
        self.writer
            .write_all(line.as_bytes())
            .unwrap_or_else(|error| panic!("write command {id}: {error}"));
    }

    fn request(&mut self, id: &str) -> Value {
        let deadline = Instant::now() + Duration::from_mins(2);
        loop {
            assert!(Instant::now() < deadline, "no response for id {id}");
            let line = self.read_line();
            if line.get("id").and_then(Value::as_str) == Some(id) {
                return line;
            }
            self.collect_event(&line);
        }
    }

    fn collect_event(&mut self, line: &Value) {
        if line.get("type").and_then(Value::as_str) == Some("session_event") {
            self.events.push(line["event"].clone());
        }
    }

    fn send(&mut self, id: &str, command: &Value) -> Value {
        self.send_command(id, command);
        self.request(id)
    }

    fn drain_events(&mut self, quiet_ms: Duration) {
        let deadline = Instant::now() + Duration::from_mins(1);
        let mut last_line = Instant::now();
        let mut line = String::new();
        loop {
            assert!(Instant::now() < deadline, "event drain timed out");
            self.reader
                .get_mut()
                .set_read_timeout(Some(Duration::from_millis(100)))
                .expect("timeout");
            match self.reader.read_line(&mut line) {
                Ok(0) => return,
                Ok(_) => {
                    let value: Value = serde_json::from_str(line.trim()).expect("parse line");
                    self.collect_event(&value);
                    last_line = Instant::now();
                    line.clear();
                }
                Err(_) => {
                    if last_line.elapsed() >= quiet_ms {
                        return;
                    }
                }
            }
        }
    }
}

#[test]
fn abort_during_a_kernel_cell_settles_the_daemon_turn_immediately() {
    let Some(_) = kernel_python() else {
        return;
    };
    let dir = tempfile::TempDir::new().expect("temp dir");
    let agent_dir = dir.path().join("agent");
    let session_dir = agent_dir.join("sessions");
    let cwd = dir.path().join("project");
    std::fs::create_dir_all(&session_dir).expect("session dir");
    std::fs::create_dir_all(&cwd).expect("project dir");
    let script = faux_script(dir.path());
    let socket = dir.path().join("abort-kernel.sock");
    let supervisor = spawn_supervisor(&socket, &agent_dir, &script);
    let mut client = Client::connect(&socket);
    let created = client.send(
        "c1",
        &json!({
            "type": "create",
            "config": {
                "cwd": cwd.to_string_lossy(),
                "sessionDir": session_dir.to_string_lossy(),
                "model": "faux-1",
            },
        }),
    );
    assert_eq!(created["success"], true, "create failed: {created}");
    let session_id = created["data"]["id"]
        .as_str()
        .or_else(|| created["data"]["sessionId"].as_str())
        .expect("session id")
        .to_string();
    let attached = client.send(
        "a1",
        &json!({ "type": "attach", "activeSessionId": session_id }),
    );
    assert_eq!(attached["success"], true, "attach failed: {attached}");

    let started = client.send(
        "p1",
        &json!({ "type": "prompt", "activeSessionId": session_id, "message": "run the wedge cell" }),
    );
    assert_eq!(started["success"], true, "prompt failed: {started}");
    let marker = cwd.join("wedge-started");
    let deadline = Instant::now() + Duration::from_mins(3);
    while Instant::now() < deadline {
        if marker.exists() {
            break;
        }
        client.drain_events(Duration::from_millis(300));
    }
    assert!(
        marker.exists(),
        "the wedge cell never started; events: {:#?}",
        client.events
    );

    let aborted = client.send(
        "x1",
        &json!({ "type": "abort", "activeSessionId": session_id }),
    );
    assert_eq!(aborted["success"], true, "abort failed: {aborted}");

    let settle = Instant::now() + Duration::from_secs(20);
    loop {
        client.drain_events(Duration::from_millis(400));
        let types = event_types(&client.events);
        if types.iter().any(|t| t == "agent_end") {
            break;
        }
        assert!(
            Instant::now() < settle,
            "the aborted turn never settled; events: {types:?}"
        );
    }

    std::thread::sleep(Duration::from_secs(3));
    assert!(
        !cwd.join("wedge-finished").exists(),
        "the interrupted cell must not run to completion"
    );
    drop(supervisor);
}

fn event_rows(events: &[Value]) -> Vec<(String, String)> {
    events
        .iter()
        .filter(|event| event.get("type").and_then(Value::as_str) == Some("message_end"))
        .filter_map(|event| {
            let message = event.get("message")?;
            let role = message.get("role").and_then(Value::as_str)?;
            let text = match message.get("content") {
                Some(Value::String(text)) => text.clone(),
                Some(Value::Array(blocks)) => blocks
                    .iter()
                    .filter_map(|block| block.get("text").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join(""),
                _ => String::new(),
            };
            Some((role.to_string(), text))
        })
        .collect()
}

fn event_types(events: &[Value]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| event.get("type").and_then(Value::as_str))
        .map(str::to_string)
        .collect()
}

fn faux_idle_cancel_script(dir: &Path) -> PathBuf {
    let path = dir.join("faux-idle-cancel.json");
    std::fs::write(
        &path,
        json!({
            "engine": "faux",
            "modelId": "faux-1",
            "modelName": "Faux Model",
            "reasoning": false,
            "contextWindow": 128_000,
            "tokensPerSecond": 30,
            "responses": [
                {"content": [
                    {"type": "text", "text": "Running the background cell."},
                    {"type": "toolCall", "name": "python_repl", "id": "toolu_bg01",
                     "arguments": {"code":
                        "import time\nopen('bg-started', 'w').write('1')\ntry:\n    time.sleep(120)\nexcept KeyboardInterrupt:\n    open('bg-caught', 'w').write('1')\n    while True:\n        time.sleep(0.05)\nprint('cell completed')",
                        "timeout": 2}}
                ]},
                {"content": [{"type": "text", "text": "The cell backgrounds; ending the turn."}]},
                {"content": [
                    {"type": "text", "text": "Running the fresh cell."},
                    {"type": "toolCall", "name": "python_repl", "id": "toolu_fresh01",
                     "arguments": {"code": "print('fresh cell ok')"}}
                ]},
                {"content": [{"type": "text", "text": "The fresh cell completed."}]}
            ]
        })
        .to_string(),
    )
    .expect("write faux script");
    path
}

#[test]
#[allow(clippy::too_many_lines)]
fn an_idle_scoped_abort_stops_a_parked_backgrounded_cell() {
    let Some(_) = kernel_python() else {
        return;
    };
    let dir = tempfile::TempDir::new().expect("temp dir");
    let agent_dir = dir.path().join("agent");
    let session_dir = agent_dir.join("sessions");
    let cwd = dir.path().join("project");
    std::fs::create_dir_all(&session_dir).expect("session dir");
    std::fs::create_dir_all(&cwd).expect("project dir");
    let script = faux_idle_cancel_script(dir.path());
    let socket = dir.path().join("idle-cancel.sock");
    let supervisor = spawn_supervisor(&socket, &agent_dir, &script);
    let mut client = Client::connect(&socket);
    let created = client.send(
        "c1",
        &json!({
            "type": "create",
            "config": {
                "cwd": cwd.to_string_lossy(),
                "sessionDir": session_dir.to_string_lossy(),
                "model": "faux-1",
            },
        }),
    );
    assert_eq!(created["success"], true, "create failed: {created}");
    let session_id = created["data"]["id"]
        .as_str()
        .or_else(|| created["data"]["sessionId"].as_str())
        .expect("session id")
        .to_string();
    let attached = client.send(
        "a1",
        &json!({ "type": "attach", "activeSessionId": session_id }),
    );
    assert_eq!(attached["success"], true, "attach failed: {attached}");

    let started = client.send(
        "p1",
        &json!({ "type": "prompt", "activeSessionId": session_id, "message": "run the background cell" }),
    );
    assert_eq!(started["success"], true, "prompt failed: {started}");
    let marker = cwd.join("bg-started");
    let deadline = Instant::now() + Duration::from_mins(3);
    while Instant::now() < deadline {
        if marker.exists() {
            break;
        }
        client.drain_events(Duration::from_millis(300));
    }
    assert!(
        marker.exists(),
        "the background cell never started; events: {:#?}",
        client.events
    );

    let settle = Instant::now() + Duration::from_secs(30);
    loop {
        client.drain_events(Duration::from_millis(400));
        let rows = event_rows(&client.events);
        let backgrounded = rows
            .iter()
            .any(|(role, text)| role == "toolResult" && text.contains("auto-backgrounded"));
        let turn_done = event_types(&client.events).iter().any(|t| t == "agent_end");
        if backgrounded && turn_done {
            break;
        }
        assert!(
            Instant::now() < settle,
            "the backgrounding turn never settled; rows: {rows:?}; events: {:?}",
            event_types(&client.events)
        );
    }

    let aborted = client.send(
        "x1",
        &json!({
            "type": "abort",
            "activeSessionId": session_id,
            "scope": "background_cell"
        }),
    );
    assert_eq!(aborted["success"], true, "scoped abort failed: {aborted}");

    let caught = cwd.join("bg-caught");
    let caught_by = Instant::now() + Duration::from_secs(15);
    while Instant::now() < caught_by {
        if caught.exists() {
            break;
        }
        client.drain_events(Duration::from_millis(200));
    }
    assert!(
        caught.exists(),
        "the idle cancel never reached the parked backgrounded cell"
    );

    // The ignored interrupt retired the kernel, and the forced-stop
    // completion published as the cell's terminal notice (the inbox
    // arrival row; the status rides the inbox message the notice points
    // at).
    let noticed = Instant::now() + Duration::from_secs(20);
    loop {
        client.drain_events(Duration::from_millis(400));
        let rows = event_rows(&client.events);
        if rows
            .iter()
            .any(|(_, text)| text.contains("new message (cell-done)"))
        {
            break;
        }
        assert!(
            Instant::now() < noticed,
            "the retired cell's terminal notice never landed; rows: {rows:?}"
        );
    }

    let second = client.send(
        "p2",
        &json!({ "type": "prompt", "activeSessionId": session_id, "message": "run the fresh cell" }),
    );
    assert_eq!(second["success"], true, "second prompt failed: {second}");
    let fresh = Instant::now() + Duration::from_mins(2);
    loop {
        client.drain_events(Duration::from_millis(400));
        let rows = event_rows(&client.events);
        if rows
            .iter()
            .any(|(role, text)| role == "toolResult" && text.contains("fresh cell ok"))
        {
            break;
        }
        assert!(
            Instant::now() < fresh,
            "the fresh cell never ran on the revived kernel; rows: {rows:?}"
        );
    }
    drop(supervisor);
}

#[test]
#[allow(clippy::too_many_lines)]
fn a_late_unscoped_abort_stops_a_parked_backgrounded_cell() {
    let Some(_) = kernel_python() else {
        return;
    };
    let dir = tempfile::TempDir::new().expect("temp dir");
    let agent_dir = dir.path().join("agent");
    let session_dir = agent_dir.join("sessions");
    let cwd = dir.path().join("project");
    std::fs::create_dir_all(&session_dir).expect("session dir");
    std::fs::create_dir_all(&cwd).expect("project dir");
    let script = faux_idle_cancel_script(dir.path());
    let socket = dir.path().join("late-abort.sock");
    let supervisor = spawn_supervisor(&socket, &agent_dir, &script);
    let mut client = Client::connect(&socket);
    let created = client.send(
        "c1",
        &json!({
            "type": "create",
            "config": {
                "cwd": cwd.to_string_lossy(),
                "sessionDir": session_dir.to_string_lossy(),
                "model": "faux-1",
            },
        }),
    );
    assert_eq!(created["success"], true, "create failed: {created}");
    let session_id = created["data"]["id"]
        .as_str()
        .or_else(|| created["data"]["sessionId"].as_str())
        .expect("session id")
        .to_string();
    let attached = client.send(
        "a1",
        &json!({ "type": "attach", "activeSessionId": session_id }),
    );
    assert_eq!(attached["success"], true, "attach failed: {attached}");

    let started = client.send(
        "p1",
        &json!({ "type": "prompt", "activeSessionId": session_id, "message": "run the background cell" }),
    );
    assert_eq!(started["success"], true, "prompt failed: {started}");
    let marker = cwd.join("bg-started");
    let deadline = Instant::now() + Duration::from_mins(3);
    while Instant::now() < deadline {
        if marker.exists() {
            break;
        }
        client.drain_events(Duration::from_millis(300));
    }
    assert!(marker.exists(), "the background cell never started");
    let settle = Instant::now() + Duration::from_secs(30);
    loop {
        client.drain_events(Duration::from_millis(400));
        let rows = event_rows(&client.events);
        let backgrounded = rows
            .iter()
            .any(|(role, text)| role == "toolResult" && text.contains("auto-backgrounded"));
        let turn_done = event_types(&client.events).iter().any(|t| t == "agent_end");
        if backgrounded && turn_done {
            break;
        }
        assert!(
            Instant::now() < settle,
            "the backgrounding turn never settled"
        );
    }

    let aborted = client.send(
        "x1",
        &json!({ "type": "abort", "activeSessionId": session_id }),
    );
    assert_eq!(aborted["success"], true, "abort failed: {aborted}");

    let caught = cwd.join("bg-caught");
    let caught_by = Instant::now() + Duration::from_secs(15);
    while Instant::now() < caught_by {
        if caught.exists() {
            break;
        }
        client.drain_events(Duration::from_millis(200));
    }
    assert!(
        caught.exists(),
        "the idle unscoped abort never reached the parked backgrounded cell"
    );

    let parked = Instant::now() + Duration::from_secs(20);
    loop {
        client.drain_events(Duration::from_millis(200));
        let queue = client.send(
            "q1",
            &json!({ "type": "get_queue", "activeSessionId": session_id }),
        );
        let parked_notice = queue["data"]["steering"].as_array().is_some_and(|rows| {
            rows.iter()
                .any(|row| row.as_str().is_some_and(|text| text.contains("cell-done")))
        });
        if parked_notice {
            break;
        }
        assert!(
            Instant::now() < parked,
            "the retired cell's terminal notice never parked: {queue:#?}"
        );
    }
    let resumed = client.send(
        "r1",
        &json!({ "type": "resume_queue", "activeSessionId": session_id }),
    );
    assert_eq!(
        resumed["success"], true,
        "the queue resume failed: {resumed}"
    );
    let settled = Instant::now() + Duration::from_mins(3);
    loop {
        client.drain_events(Duration::from_millis(400));
        let rows = event_rows(&client.events);
        let noticed = rows
            .iter()
            .any(|(_, text)| text.contains("new message (cell-done)"));
        let fresh = rows
            .iter()
            .any(|(role, text)| role == "toolResult" && text.contains("fresh cell ok"));
        if noticed && fresh {
            break;
        }
        assert!(
            Instant::now() < settled,
            "the parked notice or the revived fresh cell never landed: {rows:?}"
        );
    }
    drop(supervisor);
}

fn faux_lost_supervisor_script(dir: &Path) -> PathBuf {
    let path = dir.join("faux-lost-supervisor.json");
    let woken = json!({"content": [{"type": "text", "text": "WOKEN AFTER THE STOP"}]});
    std::fs::write(
        &path,
        json!({
            "engine": "faux",
            "modelId": "faux-1",
            "modelName": "Faux Model",
            "reasoning": false,
            "contextWindow": 128_000,
            "tokensPerSecond": 30,
            "responses": [
                {"content": [
                    {"type": "text", "text": "Running the background cell."},
                    {"type": "toolCall", "name": "python_repl", "id": "toolu_lost01",
                     "arguments": {"code":
                        "import os, time\nfrom rlm import emit\nopen('bg-pids', 'w').write(f'{os.getpid()} {os.getppid()}')\ntime.sleep(3)\nemit({'application/vnd.prime-agent.attachment+json': {'mime_type': 'image/png', 'data': 'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg=='}, 'text/plain': 'an image'})\ntry:\n    time.sleep(600)\nexcept KeyboardInterrupt:\n    open('bg-caught', 'w').write('1')\n    raise",
                        "timeout": 2}}
                ]},
                {"content": [{"type": "text", "text": "The cell runs in the background."}]},
                woken.clone(), woken
            ]
        })
        .to_string(),
    )
    .expect("write faux script");
    path
}

fn process_alive(pid: u32) -> bool {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    let Some((_, rest)) = stat.rsplit_once(')') else {
        return false;
    };
    let state = rest.split_whitespace().next().unwrap_or_default();
    !state.starts_with('Z') && !state.starts_with('X')
}

#[test]
#[allow(clippy::too_many_lines)]
fn a_lost_supervisor_stops_a_parked_backgrounded_cell() {
    let Some(_) = kernel_python() else {
        return;
    };
    let dir = tempfile::TempDir::new().expect("temp dir");
    let agent_dir = dir.path().join("agent");
    let session_dir = agent_dir.join("sessions");
    let cwd = dir.path().join("project");
    std::fs::create_dir_all(&session_dir).expect("session dir");
    std::fs::create_dir_all(&cwd).expect("project dir");
    let script = faux_lost_supervisor_script(dir.path());
    let socket = dir.path().join("lost-supervisor.sock");
    let mut supervisor = spawn_supervisor(&socket, &agent_dir, &script);
    let mut client = Client::connect(&socket);
    let created = client.send(
        "c1",
        &json!({
            "type": "create",
            "config": {
                "cwd": cwd.to_string_lossy(),
                "sessionDir": session_dir.to_string_lossy(),
                "model": "faux-1",
            },
        }),
    );
    assert_eq!(created["success"], true, "create failed: {created}");
    let session_id = created["data"]["id"]
        .as_str()
        .or_else(|| created["data"]["sessionId"].as_str())
        .expect("session id")
        .to_string();
    let session_file = PathBuf::from(
        created["data"]["sessionFile"]
            .as_str()
            .expect("the created session file"),
    );
    let attached = client.send(
        "a1",
        &json!({ "type": "attach", "activeSessionId": session_id }),
    );
    assert_eq!(attached["success"], true, "attach failed: {attached}");

    let started = client.send(
        "p1",
        &json!({ "type": "prompt", "activeSessionId": session_id, "message": "run the background cell" }),
    );
    assert_eq!(started["success"], true, "prompt failed: {started}");
    let settle = Instant::now() + Duration::from_mins(3);
    loop {
        client.drain_events(Duration::from_millis(400));
        let rows = event_rows(&client.events);
        let backgrounded = rows
            .iter()
            .any(|(role, text)| role == "toolResult" && text.contains("auto-backgrounded"));
        let turn_done = event_types(&client.events).iter().any(|t| t == "agent_end");
        if backgrounded && turn_done {
            break;
        }
        assert!(
            Instant::now() < settle,
            "the backgrounding turn never settled; rows: {rows:?}"
        );
    }
    let pids = std::fs::read_to_string(cwd.join("bg-pids")).expect("the cell wrote its pids");
    let worker_pid: u32 = pids
        .split_whitespace()
        .nth(1)
        .and_then(|pid| pid.parse().ok())
        .expect("the worker pid");

    drop(client);
    supervisor.child.kill().expect("kill the supervisor");
    supervisor.child.wait().expect("reap the supervisor");
    let lost_at = Instant::now();
    let window = Duration::from_secs(15);

    let caught = cwd.join("bg-caught");
    while !caught.exists() {
        assert!(
            lost_at.elapsed() < window * 2,
            "the lost supervisor never stopped the backgrounded cell"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    let stopped_after = lost_at.elapsed();
    assert!(
        stopped_after >= window,
        "the cell stopped before the supervisor-lost window elapsed: {stopped_after:?}"
    );

    let exit_by = Instant::now() + Duration::from_secs(30);
    while process_alive(worker_pid) {
        assert!(
            Instant::now() < exit_by,
            "the orphaned worker never exited after the stop"
        );
        std::thread::sleep(Duration::from_millis(200));
    }

    let transcript = std::fs::read_to_string(&session_file).expect("read the session file");
    assert!(
        !transcript.contains("WOKEN AFTER THE STOP"),
        "the stopped cell's notice started a model turn on the orphaned worker"
    );

    let inbox_dir =
        pa_core::session_engine::harness_digest::session_artifact_dir_for_log(&session_file)
            .expect("the session's artifact dir");
    let (_, _, classes) =
        pa_core::session_engine::inbox::SessionInbox::open(Some(&inbox_dir)).count();
    assert_eq!(
        classes.get(pa_types::inbox_notice::INBOX_CLASS_CELL_DONE),
        Some(&1),
        "the stopped cell's notice waits in the inbox: {classes:?}"
    );
}
