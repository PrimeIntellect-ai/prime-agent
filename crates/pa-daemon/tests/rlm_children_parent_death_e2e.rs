#![allow(clippy::large_futures)]
#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss
)]
#![allow(clippy::too_many_lines)]
#![allow(
    clippy::unnecessary_wraps,
    clippy::zero_sized_map_values,
    clippy::struct_excessive_bools,
    clippy::struct_field_names
)]
#![cfg(unix)]
// The SIGKILL tests are Linux-only, so their helpers are unused elsewhere.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use pa_core::session_engine::semantic_edges::SemanticEdgeLedgerEvent as LedgerEvent;

use serde_json::{json, Value};

struct Daemon {
    child: Child,
    #[allow(dead_code)]
    socket: PathBuf,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[allow(clippy::zombie_processes)]
fn spawn_supervisor(socket: &Path, agent_dir: &Path, kernel_python: &Path) -> Daemon {
    let binary = env!("CARGO_BIN_EXE_pa-daemon");
    let child = Command::new(binary)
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
            "15000",
        )
        .spawn()
        .expect("spawn pa-daemon supervisor");
    Daemon {
        child,
        socket: socket.to_path_buf(),
    }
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
        "kernel python {} not found; skipping live RLM parent-death e2e",
        candidate.display()
    );
    None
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
        let write_stream = stream.try_clone().expect("clone socket");
        let mut client = Client {
            reader: BufReader::new(stream),
            writer: write_stream,
        };
        let hello = client.read_line();
        (client, hello)
    }

    fn send_command(&mut self, id: &str, command: &Value) {
        let envelope = json!({
            "type": "command",
            "id": id,
            "protocol": { "name": "prime-agent.daemon", "version": 7 },
            "command": command,
        });
        let mut line = serde_json::to_string(&envelope).expect("serialize command");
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
                Ok(_) => return serde_json::from_str(line.trim()).expect("parse response line"),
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

fn wait_until<T>(
    client: &mut Client,
    budget: Duration,
    mut probe: impl FnMut(&mut Client) -> Option<T>,
) -> T {
    let deadline = Instant::now() + budget;
    loop {
        if let Some(value) = probe(client) {
            return value;
        }
        assert!(Instant::now() < deadline, "condition never became true");
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn roster_summaries(client: &mut Client, id: &str) -> Vec<Value> {
    client.send_command(id, &json!({ "type": "list" }));
    let list = client.read_response(id);
    assert_eq!(list["success"], true, "list failed: {list}");
    list["data"]["sessions"]
        .as_array()
        .cloned()
        .expect("sessions array")
}

fn all_roster_summaries(client: &mut Client, id: &str) -> Vec<Value> {
    client.send_command(id, &json!({ "type": "list", "all": true }));
    let list = client.read_response(id);
    assert_eq!(list["success"], true, "list --all failed: {list}");
    list["data"]["sessions"]
        .as_array()
        .cloned()
        .expect("sessions array")
}

fn rlm_children_rows(client: &mut Client, id: &str, parent: &str) -> Vec<Value> {
    client.send_command(
        id,
        &json!({ "type": "get_rlm_children", "activeSessionId": parent }),
    );
    let response = client.read_response(id);
    assert_eq!(
        response["success"], true,
        "get_rlm_children failed: {response}"
    );
    response["data"]["children"]
        .as_array()
        .cloned()
        .expect("children array")
}

fn run_turn(client: &mut Client, session_id: &str, message: &str, id: &str) {
    client.send_command(
        id,
        &json!({ "type": "prompt", "activeSessionId": session_id, "message": message }),
    );
    let prompted = client.read_response(id);
    assert_eq!(prompted["success"], true, "prompt failed: {prompted}");
    let idle_id = format!("{id}-idle");
    client.send_command(
        &idle_id,
        &json!({ "type": "wait_for_idle", "activeSessionId": session_id }),
    );
    let idle = client.read_response(&idle_id);
    assert_eq!(idle["success"], true, "wait_for_idle failed: {idle}");
}

fn await_receipt(receipt: &Path) -> String {
    let deadline = Instant::now() + Duration::from_mins(1);
    loop {
        if let Ok(content) = std::fs::read_to_string(receipt) {
            if !content.is_empty() {
                return content;
            }
        }
        assert!(
            Instant::now() < deadline,
            "kernel cell receipt never appeared at {}",
            receipt.display()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn spawn_cell(receipt: &Path, error_receipt: &Path) -> String {
    format!(
        "import json, traceback\ntry:\n    handle = await rlm.spawn(\"run the lane task\", name=\"kid\")\n    open({receipt:?}, \"w\").write(json.dumps({{\"rlm_child_id\": handle.rlm_child_id}}))\n    print(handle.rlm_child_id)\nexcept Exception:\n    open({error_receipt:?}, \"w\").write(traceback.format_exc())\n    raise",
        receipt = receipt.display().to_string(),
        error_receipt = error_receipt.display().to_string(),
    )
}

fn create_session_cell(receipt: &Path, error_receipt: &Path) -> String {
    format!(
        "import json, traceback\ntry:\n    handle = await rlm.create_session(\"root session task\", name=\"rootkid\")\n    open({receipt:?}, \"w\").write(json.dumps({{\"name\": handle.name}}))\n    print(handle.name)\nexcept Exception:\n    open({error_receipt:?}, \"w\").write(traceback.format_exc())\n    raise",
        receipt = receipt.display().to_string(),
        error_receipt = error_receipt.display().to_string(),
    )
}

fn write_child_script(dir: &Path) -> PathBuf {
    let script = dir.join("child.json");
    std::fs::write(
        &script,
        json!({ "responses": [ { "text": "kid still working", "delayMs": 30_000 } ] }).to_string(),
    )
    .expect("write child script");
    script
}

fn write_parent_script(dir: &Path, first_cell: &str) -> PathBuf {
    let script = dir.join("parent.json");
    std::fs::write(
        &script,
        json!({
            "engine": "faux",
            "responses": [
                { "content": [
                    { "type": "toolCall", "name": "python_repl", "arguments": { "code": first_cell } },
                ] },
                { "text": "spawn turn done" },
            ],
        })
        .to_string(),
    )
    .expect("write parent script");
    script
}

fn create_parent(
    client: &mut Client,
    dir: &Path,
    parent_script: &Path,
    child_script: &Path,
    id: &str,
) -> Value {
    let sessions_dir = dir.join("sessions");
    std::fs::create_dir_all(&sessions_dir).expect("sessions dir");
    client.send_command(
        id,
        &json!({
            "type": "create",
            "name": "parent",
            "config": {
                "cwd": dir.to_string_lossy(),
                "sessionDir": sessions_dir.to_string_lossy(),
                "script": parent_script.to_string_lossy(),
                "childScript": child_script.to_string_lossy(),
            },
        }),
    );
    let created = client.read_response(id);
    assert_eq!(created["success"], true, "create parent failed: {created}");
    created["data"].clone()
}

fn parent_worker_pid(agent_dir: &Path, socket: &Path, parent_id: &str) -> u32 {
    let descriptor_path =
        pa_daemon::descriptor::descriptor_dir(agent_dir, socket).join(format!("{parent_id}.json"));
    let descriptor: Value = serde_json::from_str(
        &std::fs::read_to_string(&descriptor_path)
            .unwrap_or_else(|_| panic!("read parent descriptor {}", descriptor_path.display())),
    )
    .expect("parent descriptor json");
    let pid = descriptor["pid"].as_u64().expect("descriptor pid") as u32;
    let environ = std::fs::read_to_string(format!("/proc/{pid}/environ"))
        .unwrap_or_else(|_| panic!("read /proc/{pid}/environ"));
    assert!(
        environ.contains(&format!("={parent_id}\0"))
            && environ.contains(pa_daemon::worker::WORKER_ACTIVE_SESSION_ID_ENV),
        "pid {pid} is not the worker for session {parent_id}"
    );
    pid
}

fn sigkill(pid: u32) {
    let status = Command::new("kill")
        .arg("-9")
        .arg(pid.to_string())
        .status()
        .expect("run kill");
    assert!(status.success(), "kill -9 {pid} failed: {status}");
}

// The parent pid check reads /proc/<pid>/environ: Linux only.
#[cfg(target_os = "linux")]
#[test]
fn sigkill_closes_the_spawned_child_and_passivates_the_row() {
    let Some(kernel_python) = kernel_python() else {
        return;
    };
    let dir = tempfile::TempDir::new().expect("temp dir");
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(&agent_dir).expect("agent dir");
    let socket = dir.path().join("supervisor.sock");
    let receipts = dir.path().join("receipts");
    std::fs::create_dir_all(&receipts).expect("receipts dir");
    let spawn_receipt = receipts.join("spawn.json");
    let spawn_error = receipts.join("spawn.error");

    let child_script = write_child_script(dir.path());
    let parent_script = write_parent_script(dir.path(), &spawn_cell(&spawn_receipt, &spawn_error));
    let _daemon = spawn_supervisor(&socket, &agent_dir, &kernel_python);
    wait_socket_ready(&socket);
    let (mut client, hello) = Client::connect(&socket);
    assert_eq!(hello["type"], "daemon_hello");
    let parent = create_parent(&mut client, dir.path(), &parent_script, &child_script, "c1");
    let parent_id = parent["activeSessionId"]
        .as_str()
        .or_else(|| parent["id"].as_str())
        .expect("parent active session id")
        .to_string();
    let parent_session_id = parent["sessionId"].as_str().expect("parent session id");

    run_turn(&mut client, &parent_id, "spawn the kid", "t1");
    let spawned: Value =
        serde_json::from_str(&await_receipt(&spawn_receipt)).expect("spawn receipt json");
    let child_id = spawned["rlm_child_id"]
        .as_str()
        .expect("child id")
        .to_string();
    assert!(
        child_id.starts_with("sub-"),
        "the spawn handle must carry the child id: {spawned}"
    );
    assert!(
        !spawn_error.exists(),
        "the spawn cell failed: {}",
        std::fs::read_to_string(&spawn_error).unwrap_or_default()
    );

    let child_row = wait_until(&mut client, Duration::from_mins(1), |client| {
        let rows = rlm_children_rows(client, "g1", &parent_id);
        rows.into_iter()
            .find(|row| row["id"] == json!(child_id) && row["status"] == "running")
    });
    assert_eq!(child_row["sessionName"], "kid");
    let supervisor_row = wait_until(&mut client, Duration::from_secs(30), |client| {
        roster_summaries(client, "l1").into_iter().find(|summary| {
            summary["sessionName"] == json!("kid") && summary["runtimeKind"] == "subagent"
        })
    });
    let child_active_session_id = supervisor_row["activeSessionId"]
        .as_str()
        .expect("child active session id")
        .to_string();

    let pid = parent_worker_pid(&agent_dir, &socket, &parent_id);
    sigkill(pid);

    wait_until(&mut client, Duration::from_mins(1), |client| {
        let summaries = roster_summaries(client, "l2");
        summaries
            .iter()
            .all(|summary| summary["activeSessionId"] != json!(child_active_session_id))
            .then_some(())
    });

    let child_session_file = {
        let child_dir = agent_dir
            .join("session-artifacts")
            .join(parent_session_id)
            .join(&child_id);
        let file = std::fs::read_dir(&child_dir)
            .expect("child session dir")
            .filter_map(std::result::Result::ok)
            .map(|entry| entry.path())
            .find(|path| path.extension().and_then(|extension| extension.to_str()) == Some("jsonl"))
            .expect("one child session file");
        file
    };
    let child_session =
        std::fs::read_to_string(&child_session_file).expect("read child session file");
    assert!(
        !child_session.contains("\"archived\""),
        "the parent-death close keeps the child's resume entry (no archive): {child_session}"
    );

    wait_until(&mut client, Duration::from_mins(1), |client| {
        rlm_children_rows(client, "g3", &parent_id)
            .into_iter()
            .find(|row| row["id"] == json!(child_id) && row["status"] == "error")
    });

    let passive_row = wait_until(&mut client, Duration::from_secs(30), |client| {
        all_roster_summaries(client, "l3")
            .into_iter()
            .find(|summary| summary["rlmChildId"] == json!(child_id))
    });
    assert_eq!(passive_row["sessionName"], "kid");
    assert_eq!(passive_row["runtimeKind"], "subagent");
    assert_eq!(passive_row["isSessionActive"], false);
    assert_eq!(passive_row["parentActiveSessionId"], json!(parent_id));

    let ledger_dir = agent_dir.join(pa_daemon::rlm_ledger::RLM_LEDGER_DIR);
    let ledger = std::fs::read_dir(&ledger_dir)
        .expect("ledger dir")
        .filter_map(std::result::Result::ok)
        .map(|entry| std::fs::read_to_string(entry.path()).unwrap_or_default())
        .find(|content| content.contains(&child_id))
        .expect("the spawn ledger holds the child edge");
    assert!(
        ledger.contains("\"op\":\"spawn\""),
        "the spawn record must survive: {ledger}"
    );
    assert!(
        !ledger.contains("\"op\":\"delete\""),
        "a parent-death close is a stop, never a ledger delete: {ledger}"
    );
}

// The parent pid check reads /proc/<pid>/environ: Linux only.
#[cfg(target_os = "linux")]
#[test]
fn sigkill_keeps_a_created_root_session_running() {
    let Some(kernel_python) = kernel_python() else {
        return;
    };
    let dir = tempfile::TempDir::new().expect("temp dir");
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(&agent_dir).expect("agent dir");
    let socket = dir.path().join("supervisor.sock");
    let receipts = dir.path().join("receipts");
    std::fs::create_dir_all(&receipts).expect("receipts dir");
    let create_receipt = receipts.join("create.json");
    let create_error = receipts.join("create.error");

    let child_script = write_child_script(dir.path());
    let parent_script = write_parent_script(
        dir.path(),
        &create_session_cell(&create_receipt, &create_error),
    );
    let _daemon = spawn_supervisor(&socket, &agent_dir, &kernel_python);
    wait_socket_ready(&socket);
    let (mut client, hello) = Client::connect(&socket);
    assert_eq!(hello["type"], "daemon_hello");
    let parent = create_parent(&mut client, dir.path(), &parent_script, &child_script, "c1");
    let parent_id = parent["activeSessionId"]
        .as_str()
        .or_else(|| parent["id"].as_str())
        .expect("parent active session id")
        .to_string();

    run_turn(&mut client, &parent_id, "create the root session", "t1");
    let created: Value =
        serde_json::from_str(&await_receipt(&create_receipt)).expect("create receipt json");
    assert_eq!(
        created["name"], "rootkid",
        "the create_session handle must carry the session name: {created}"
    );
    assert!(
        !create_error.exists(),
        "the create_session cell failed: {}",
        std::fs::read_to_string(&create_error).unwrap_or_default()
    );
    let root_active_session_id = wait_until(&mut client, Duration::from_secs(30), |client| {
        roster_summaries(client, "l1")
            .into_iter()
            .find(|summary| summary["sessionName"] == json!("rootkid"))
            .map(|summary| {
                summary["activeSessionId"]
                    .as_str()
                    .expect("root active session id")
                    .to_string()
            })
    });

    let pid = parent_worker_pid(&agent_dir, &socket, &parent_id);
    sigkill(pid);
    wait_until(&mut client, Duration::from_mins(1), |client| {
        client.send_command(
            "g1",
            &json!({ "type": "get_rlm_children", "activeSessionId": parent_id }),
        );
        let response = client.read_response("g1");
        (response["success"] == true
            && response["data"]["children"]
                .as_array()
                .is_some_and(std::vec::Vec::is_empty))
        .then_some(())
    });

    let survivor = wait_until(&mut client, Duration::from_secs(30), |client| {
        roster_summaries(client, "l2")
            .into_iter()
            .find(|summary| summary["activeSessionId"] == json!(root_active_session_id))
    });
    assert_eq!(survivor["sessionName"], "rootkid");
}

fn semantic_spawn_cell(receipt: &Path, error_receipt: &Path) -> String {
    format!(
        "import json, traceback\ntry:\n    handle = await rlm.spawn(\"child task text\", name=\"kid\")\n    open({receipt:?}, \"w\").write(json.dumps({{\"rlm_child_id\": handle.rlm_child_id, \"session_dir\": str(handle.session_dir)}}))\n    print(handle.rlm_child_id)\nexcept Exception:\n    open({error_receipt:?}, \"w\").write(traceback.format_exc())\n    raise",
        receipt = receipt.display().to_string(),
        error_receipt = error_receipt.display().to_string(),
    )
}

fn semantic_ledger(path: &Path) -> Vec<LedgerEvent> {
    let Ok(contents) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    contents
        .lines()
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_str(line).expect("ledger line"))
        .collect()
}

#[test]
fn a_spawned_child_ledger_names_its_spawning_request_and_the_parent_records_the_return() {
    let Some(kernel_python) = kernel_python() else {
        return;
    };
    let dir = tempfile::TempDir::new().expect("temp dir");
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(&agent_dir).expect("agent dir");
    let socket = dir.path().join("supervisor.sock");
    let receipts = dir.path().join("receipts");
    std::fs::create_dir_all(&receipts).expect("receipts dir");
    let spawn_receipt = receipts.join("spawn.json");
    let spawn_error = receipts.join("spawn.error");

    let child_script = dir.path().join("child.json");
    std::fs::write(
        &child_script,
        json!({
            "engine": "faux",
            "responses": [ { "text": "child reply", "delayMs": 30 } ],
        })
        .to_string(),
    )
    .expect("write child script");
    let parent_script = write_parent_script(
        dir.path(),
        &semantic_spawn_cell(&spawn_receipt, &spawn_error),
    );
    let _daemon = spawn_supervisor(&socket, &agent_dir, &kernel_python);
    wait_socket_ready(&socket);
    let (mut client, hello) = Client::connect(&socket);
    assert_eq!(hello["type"], "daemon_hello");
    let parent = create_parent(&mut client, dir.path(), &parent_script, &child_script, "c1");
    let parent_id = parent["activeSessionId"]
        .as_str()
        .or_else(|| parent["id"].as_str())
        .expect("parent active session id")
        .to_string();
    let parent_session_id = parent["sessionId"]
        .as_str()
        .expect("parent session id")
        .to_string();
    let parent_session_file = parent["sessionFile"]
        .as_str()
        .expect("parent session file")
        .to_string();

    run_turn(&mut client, &parent_id, "spawn the kid", "t1");
    let spawned: Value =
        serde_json::from_str(&await_receipt(&spawn_receipt)).expect("spawn receipt json");
    assert!(
        !spawn_error.exists(),
        "the spawn cell failed: {}",
        std::fs::read_to_string(&spawn_error).unwrap_or_default()
    );
    let child_id = spawned["rlm_child_id"]
        .as_str()
        .expect("child id")
        .to_string();
    let child_session_dir = spawned["session_dir"]
        .as_str()
        .expect("child session dir")
        .to_string();

    let settle_deadline = Instant::now() + Duration::from_mins(2);
    loop {
        if rlm_children_rows(&mut client, "g1", &parent_id)
            .into_iter()
            .any(|row| row["id"] == json!(child_id) && row["status"] == "done")
        {
            break;
        }
        assert!(
            Instant::now() < settle_deadline,
            "the child never settled: rows {:?}; agent dir {}",
            rlm_children_rows(&mut client, "g1", &parent_id),
            agent_dir.display()
        );
        std::thread::sleep(Duration::from_millis(200));
    }
    let parent_ledger_path = std::path::Path::new(&parent_session_file)
        .parent()
        .and_then(Path::parent)
        .map(|sessions| sessions.join("session-artifacts").join(&parent_session_id))
        .map(|artifacts| artifacts.join("semantic-edges.jsonl"))
        .expect("parent ledger path");
    let child_ledger_path = Path::new(&child_session_dir).join("semantic-edges.jsonl");
    let (parent_ledger, child_ledger) = loop {
        let parent_ledger = semantic_ledger(&parent_ledger_path);
        let child_ledger = semantic_ledger(&child_ledger_path);
        let returned_at = parent_ledger
            .iter()
            .position(|event| matches!(event, LedgerEvent::ChildReturned { .. }));
        let next_turn_started = returned_at.is_some_and(|at| {
            parent_ledger[at + 1..]
                .iter()
                .any(|event| matches!(event, LedgerEvent::RequestStarted { .. }))
        });
        if next_turn_started {
            break (parent_ledger, child_ledger);
        }
        assert!(
            Instant::now() < settle_deadline,
            "the parent never recorded the return and its notice turn: parent {parent_ledger:?}; child {child_ledger:?}"
        );
        std::thread::sleep(Duration::from_millis(200));
    };

    let spawning_request = parent_ledger
        .iter()
        .find_map(|event| match event {
            LedgerEvent::RequestStarted {
                request_id,
                compaction_id: None,
                ..
            } => Some(request_id.clone()),
            _ => None,
        })
        .expect("the parent's first request_started");
    let child_session_id = child_ledger_session_id(&child_ledger);
    assert_eq!(
        child_ledger.first(),
        Some(&LedgerEvent::SessionRegistered {
            session_id: child_session_id.clone(),
            parent_session_id: Some(parent_session_id),
            spawned_by_request_id: Some(spawning_request.clone()),
        })
    );
    let child_last_committed = child_ledger
        .iter()
        .rev()
        .find_map(|event| match event {
            LedgerEvent::RequestFinished { request_id } => Some(request_id.clone()),
            _ => None,
        })
        .expect("the child committed its reply turn");
    let returned_at = parent_ledger
        .iter()
        .position(|event| {
            matches!(
                event,
                LedgerEvent::ChildReturned {
                    session_id: _,
                    child_session_id: returned_child,
                    request_id,
                } if returned_child == &child_session_id && request_id == &child_last_committed
            )
        })
        .unwrap_or_else(|| panic!("the parent recorded the child's return: {parent_ledger:?}"));
    assert!(
        parent_ledger[..returned_at]
            .iter()
            .any(|event| matches!(event, LedgerEvent::RequestFinished { request_id } if request_id == &spawning_request)),
        "the spawning turn committed before the return: {parent_ledger:?}"
    );
}

fn child_ledger_session_id(ledger: &[LedgerEvent]) -> String {
    ledger
        .iter()
        .find_map(|event| match event {
            LedgerEvent::SessionRegistered { session_id, .. } => Some(session_id.clone()),
            _ => None,
        })
        .expect("the child registered")
}
