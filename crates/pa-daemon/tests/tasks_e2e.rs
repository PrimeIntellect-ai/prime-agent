#![cfg(unix)]

use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

struct Daemon(Child);

impl Daemon {
    fn start(socket: &Path, agent_dir: &Path) -> Self {
        Self::start_with_kernel(socket, agent_dir, None)
    }

    fn start_with_kernel(socket: &Path, agent_dir: &Path, kernel_python: Option<&Path>) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_pa-daemon"));
        command
            .args(["supervisor", "--socket"])
            .arg(socket)
            .arg("--agent-dir")
            .arg(agent_dir)
            .env("PRIME_AGENT_CODING_AGENT_DIR", agent_dir)
            .env("PI_OFFLINE", "1")
            .env("DO_NOT_TRACK", "1")
            .env_remove("RLM_SESSION_DIR")
            .env_remove("RLM_HARNESS_STATE_DIR")
            .env(
                pa_daemon::worker::WORKER_SUPERVISOR_LOST_EXIT_MS_ENV,
                "1000",
            );
        if let Some(kernel_python) = kernel_python {
            command
                .env("PRIME_AGENT_KERNEL_PYTHON", kernel_python)
                .env("PI_PACKAGE_DIR", checkout_root())
                .env(
                    "PYTHONPATH",
                    format!(
                        "{}:{}",
                        checkout_root().join("prime-agent-runtime/src").display(),
                        checkout_root().join("skills/tasks/src").display(),
                    ),
                )
                .stderr(Stdio::from(
                    std::fs::File::create(agent_dir.join("supervisor.log"))
                        .expect("create supervisor log"),
                ));
        } else {
            command.stderr(Stdio::null());
        }
        let child = command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .expect("start isolated supervisor");
        let mut daemon = Self(child);
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if UnixStream::connect(socket).is_ok() {
                return daemon;
            }
            assert!(
                daemon.0.try_wait().unwrap().is_none(),
                "supervisor exited before ready"
            );
            assert!(
                Instant::now() < deadline,
                "supervisor socket never accepted connections"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Client {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
    next_id: u64,
}

impl Client {
    fn connect(socket: &Path) -> Self {
        let stream = UnixStream::connect(socket).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        let writer = stream.try_clone().unwrap();
        let mut client = Self {
            reader: BufReader::new(stream),
            writer,
            next_id: 0,
        };
        let hello = client.read_before(Instant::now() + Duration::from_secs(60), "daemon_hello");
        assert_eq!(hello["type"], "daemon_hello");
        assert!(
            hello["serverCapabilities"]
                .as_array()
                .is_some_and(|caps| caps.iter().any(|cap| cap == "tasks")),
            "daemon hello must advertise the tasks capability: {hello}"
        );
        client
    }

    fn read_before(&mut self, deadline: Instant, waiting_for: &str) -> Value {
        let mut line = String::new();
        loop {
            match self.reader.read_line(&mut line) {
                Ok(0) => panic!("supervisor disconnected while waiting for {waiting_for}"),
                Ok(_) => return serde_json::from_str(&line).unwrap(),
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    assert!(
                        Instant::now() < deadline,
                        "timed out waiting for {waiting_for}"
                    );
                }
                Err(error) => panic!("read while waiting for {waiting_for}: {error}"),
            }
        }
    }

    fn request(&mut self, command: &Value) -> Value {
        self.next_id += 1;
        let id = self.next_id.to_string();
        let envelope = json!({ "type": "command", "id": id,
            "protocol": { "name": "prime-agent.daemon", "version": 7 },
            "command": command });
        writeln!(self.writer, "{envelope}").unwrap();
        let deadline = Instant::now() + Duration::from_secs(120);
        let waiting_for = format!("the {} response", command["type"]);
        loop {
            let response = self.read_before(deadline, &waiting_for);
            if response["id"] == id && response["type"] == "response" {
                return response;
            }
        }
    }

    fn success(&mut self, command: &Value) -> Value {
        let response = self.request(command);
        assert_eq!(response["success"], true, "{response}");
        response["data"].clone()
    }
}

#[test]
// End-to-end daemon lifecycle test covering create, restart persistence, and explicit completion.
#[allow(clippy::too_many_lines)]
fn task_remains_open_until_outcome_is_explicitly_completed() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(agent_dir.join("sessions")).unwrap();
    let socket = dir.path().join("tasks.sock");
    let daemon = Daemon::start(&socket, &agent_dir);
    let mut client = Client::connect(&socket);
    let script = dir.path().join("script.json");
    std::fs::write(
        &script,
        json!({"responses": [{"text": "Ready for review"}]}).to_string(),
    )
    .unwrap();
    let session = client.success(&json!({ "type": "create", "telemetryDisabled": true,
        "config": { "cwd": dir.path(), "sessionDir": agent_dir.join("sessions"), "script": script } }));
    let active_id = session["id"]
        .as_str()
        .or_else(|| session["sessionId"].as_str())
        .unwrap();
    let durable_id = session["sessionId"].as_str().unwrap_or(active_id);
    let created = client.success(&json!({ "type": "tasks_create", "input": {
        "title": "Get the PR merged", "description": "Done when merged, not when CI is green",
        "area": "Features", "ownerSessionId": durable_id, "workerSessionId": durable_id } }));
    let task_id = created["task"]["id"].as_str().unwrap();
    client.success(
        &json!({ "type": "prompt_and_wait", "activeSessionId": active_id, "message": "Prepare PR" }),
    );
    let inbox = client.success(&json!({ "type": "tasks_list" }));
    assert_eq!(inbox, json!({"tasks": [created["task"]]}));
    let waiting = client.success(
        &json!({ "type": "tasks_update", "taskId": task_id, "input": {
        "status": "waiting", "blocker": "Review approval", "nextAction": "Merge after approval",
        "expectedRevision": 1 } }),
    );
    client.success(&json!({"type": "kill", "activeSessionId": active_id}));
    assert_eq!(
        client.success(&json!({ "type": "tasks_list" })),
        json!({"tasks": [waiting["task"]]})
    );
    drop(client);
    drop(daemon);

    let _restarted = Daemon::start(&socket, &agent_dir);
    let mut client = Client::connect(&socket);
    assert_eq!(
        client.success(&json!({ "type": "tasks_list" })),
        json!({"tasks": [waiting["task"]]})
    );
    assert_eq!(
        client.request(&json!({ "type": "tasks_update", "taskId": task_id,
        "input": { "status": "done" } }))["success"],
        false
    );
    assert_eq!(
        client.request(&json!({ "type": "tasks_update", "taskId": task_id,
        "input": { "status": "done", "completionNote": "Merged", "expectedRevision": 1 } }))
            ["success"],
        false
    );
    assert_eq!(
        client.success(&json!({ "type": "tasks_get", "taskId": task_id })),
        waiting
    );
    let done = client.success(&json!({ "type": "tasks_update", "taskId": task_id, "input": {
        "status": "done", "completionNote": "PR merged at the reviewed commit", "expectedRevision": 2 } }));
    assert_eq!(
        client.success(&json!({ "type": "tasks_list" })),
        json!({ "tasks": [] })
    );
    assert_eq!(
        client.success(&json!({ "type": "tasks_list", "includeCompleted": true })),
        json!({ "tasks": [done["task"]] })
    );
    let reopened = client.success(&json!({ "type": "tasks_update", "taskId": task_id,
        "input": { "status": "active", "expectedRevision": 3 } }));
    assert_eq!(reopened["task"]["completionNote"], "");
    assert_eq!(
        client.success(&json!({ "type": "tasks_list" })),
        json!({ "tasks": [reopened["task"]] })
    );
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
    let candidate = match std::env::var("HOME") {
        Ok(home) => PathBuf::from(format!("{home}/.prime/agent/kernel-venv/bin/python")),
        Err(_) => PathBuf::from("/home/ubuntu/.prime/agent/kernel-venv/bin/python"),
    };
    if candidate.exists() {
        return Some(candidate);
    }
    eprintln!(
        "kernel python {} not found; skipping live kernel tasks smoke",
        candidate.display()
    );
    None
}

fn checkout_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("workspace root")
}

fn tasks_skill_cell(receipt: &Path) -> String {
    format!(
        "import json, traceback\nreceipt = {{\"ok\": False, \"error\": \"\"}}\ntry:\n    receipt[\"preimported\"] = \"tasks\" in globals()\n    row = (await tasks.create(\"Merge the kernel task\", area=\"E2E\"))[\"task\"]\n    receipt[\"create\"] = row\n    receipt[\"get_matches_create\"] = (await tasks.get(row[\"id\"]))[\"task\"] == row\n    waiting = (await tasks.update(row[\"id\"], status=\"waiting\", blocker=\"Kernel review\", expected_revision=row[\"revision\"]))[\"task\"]\n    receipt[\"waiting_revision\"] = waiting[\"revision\"]\n    done = (await tasks.update(row[\"id\"], status=\"done\", completion_note=\"Kernel-verified merge\", expected_revision=waiting[\"revision\"]))[\"task\"]\n    receipt[\"done_status\"] = done[\"status\"]\n    receipt[\"done_revision\"] = done[\"revision\"]\n    receipt[\"done_completion_note\"] = done[\"completion_note\"]\n    receipt[\"open_count\"] = len((await tasks.list())[\"tasks\"])\n    receipt[\"history_count\"] = len((await tasks.list(include_completed=True))[\"tasks\"])\n    receipt[\"ok\"] = True\nexcept BaseException:\n    receipt[\"ok\"] = False\n    receipt[\"error\"] = traceback.format_exc()\nopen({receipt_path:?}, \"w\").write(json.dumps(receipt))\n",
        receipt_path = receipt.to_string_lossy(),
    )
}

fn write_faux_cell_script(dir: &Path, cell: &str) -> PathBuf {
    let script = dir.join("faux.json");
    std::fs::write(
        &script,
        json!({
            "engine": "faux",
            "responses": [
                { "content": [
                    { "type": "toolCall", "name": "python_repl", "arguments": { "code": cell } },
                ] },
                { "text": "done" },
            ],
        })
        .to_string(),
    )
    .expect("write faux script");
    script
}

fn kernel_failure_diagnostics(agent_dir: &Path) -> String {
    let mut out = String::new();
    if let Ok(entries) = std::fs::read_dir(agent_dir.join("logs")) {
        let mut paths: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.is_file())
            .collect();
        paths.sort();
        for path in paths {
            if let Ok(text) = std::fs::read_to_string(&path) {
                let tail: Vec<&str> = text.lines().rev().take(40).collect();
                let _ = writeln!(
                    out,
                    "--- {} tail ---\n{}",
                    path.display(),
                    tail.into_iter().rev().collect::<Vec<_>>().join("\n")
                );
            }
        }
    }
    if let Ok(entries) = std::fs::read_dir(agent_dir.join("sessions")) {
        let mut paths: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
            .collect();
        paths.sort();
        for path in paths {
            if let Ok(text) = std::fs::read_to_string(&path) {
                let _ = writeln!(out, "--- {} tail ---", path.display());
                for line in text
                    .lines()
                    .rev()
                    .take(10)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                {
                    out.push_str(line);
                    out.push('\n');
                }
            }
        }
    }
    out
}

#[test]
fn kernel_skill_manages_the_register_through_the_host() {
    let Some(kernel_python) = kernel_python() else {
        return;
    };
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(agent_dir.join("sessions")).unwrap();
    let socket = dir.path().join("kernel.sock");
    let receipt = dir.path().join("receipt.json");
    let script = write_faux_cell_script(dir.path(), &tasks_skill_cell(&receipt));
    let _daemon = Daemon::start_with_kernel(&socket, &agent_dir, Some(&kernel_python));
    let mut client = Client::connect(&socket);
    let session = client.success(&json!({ "type": "create", "telemetryDisabled": true,
        "config": { "cwd": dir.path(), "sessionDir": agent_dir.join("sessions"), "script": script } }));
    let active_id = session["id"]
        .as_str()
        .or_else(|| session["sessionId"].as_str())
        .unwrap();
    let durable_id = session["sessionId"].as_str().unwrap_or(active_id);
    client.success(
        &json!({ "type": "prompt", "activeSessionId": active_id, "message": "run the cell" }),
    );
    client.success(&json!({ "type": "wait_for_idle", "activeSessionId": active_id }));

    let receipt_text = std::fs::read_to_string(&receipt).unwrap_or_else(|error| {
        panic!(
            "kernel cell receipt missing: {error}\n{}",
            kernel_failure_diagnostics(&agent_dir)
        )
    });
    let receipt: Value = serde_json::from_str(&receipt_text).expect("parse kernel cell receipt");
    assert_eq!(
        receipt["ok"],
        true,
        "the kernel cell failed: {}",
        receipt["error"].as_str().unwrap_or_default()
    );
    assert_eq!(
        receipt["preimported"], true,
        "the bundled tasks skill was not preimported into the kernel"
    );
    let row = &receipt["create"];
    assert_eq!(row["id"], "T-0001");
    assert_eq!(row["status"], "inbox");
    assert_eq!(
        row["owner_session_id"], durable_id,
        "the creating session must default as owner"
    );
    assert_eq!(receipt["get_matches_create"], true);
    assert_eq!(receipt["waiting_revision"], 2);
    assert_eq!(receipt["done_status"], "done");
    assert_eq!(receipt["done_revision"], 3);
    assert_eq!(receipt["done_completion_note"], "Kernel-verified merge");
    assert_eq!(receipt["open_count"], 0);
    assert_eq!(receipt["history_count"], 1);

    assert_eq!(
        client.success(&json!({ "type": "tasks_list" })),
        json!({ "tasks": [] })
    );
    let history = client.success(&json!({ "type": "tasks_list", "includeCompleted": true }));
    assert_eq!(history["tasks"].as_array().unwrap().len(), 1);
    assert_eq!(history["tasks"][0]["id"], "T-0001");
    assert_eq!(history["tasks"][0]["status"], "done");
    assert_eq!(history["tasks"][0]["revision"], 3);
    assert_eq!(history["tasks"][0]["ownerSessionId"], durable_id);
    assert_eq!(
        history["tasks"][0]["completionNote"],
        "Kernel-verified merge"
    );
}
