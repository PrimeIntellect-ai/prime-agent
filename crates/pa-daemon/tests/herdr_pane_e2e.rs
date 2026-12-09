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

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

struct Daemon {
    child: Child,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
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
        "kernel python {} not found; skipping the herdr pane e2e",
        candidate.display()
    );
    None
}

fn spawn_supervisor(
    socket: &Path,
    agent_dir: &Path,
    kernel_python: &Path,
    herdr_socket: &Path,
) -> Daemon {
    let binary = env!("CARGO_BIN_EXE_pa-daemon");
    let log_file = std::fs::File::create(socket.with_extension("daemon.log")).expect("log file");
    let log_err = log_file.try_clone().expect("clone log file");
    let child = Command::new(binary)
        .arg("supervisor")
        .arg("--socket")
        .arg(socket)
        .arg("--agent-dir")
        .arg(agent_dir)
        .env("PRIME_AGENT_KERNEL_PYTHON", kernel_python)
        .env("PRIME_AGENT_CODING_AGENT_DIR", agent_dir)
        .env_remove("PRIME_API_KEY")
        .env("HERDR_ENV", "1")
        .env("HERDR_SOCKET_PATH", herdr_socket)
        .env("HERDR_PANE_ID", "w0:boot")
        .env(
            pa_daemon::worker::WORKER_SUPERVISOR_LOST_EXIT_MS_ENV,
            "15000",
        )
        .stdout(Stdio::null())
        .stderr(Stdio::from(log_err))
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

fn fake_herdr(socket: &Path) -> Arc<Mutex<Vec<Value>>> {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let listener = UnixListener::bind(socket).expect("bind the fake herdr socket");
    let seen = Arc::clone(&requests);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { return };
            let Ok(reader) = stream.try_clone() else {
                continue;
            };
            let Ok(mut writer) = stream.try_clone() else {
                continue;
            };
            let mut line = String::new();
            if BufReader::new(reader).read_line(&mut line).unwrap_or(0) == 0 {
                continue;
            }
            if let Ok(request) = serde_json::from_str::<Value>(line.trim()) {
                seen.lock().unwrap().push(request.clone());
                let response = json!({ "id": request.get("id").cloned().unwrap_or(Value::Null), "result": { "type": "ok" } });
                let _ = writer.write_all(format!("{response}\n").as_bytes());
                let _ = writer.flush();
            }
        }
    });
    requests
}

fn wait_for_requests(requests: &Arc<Mutex<Vec<Value>>>, count: usize) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if requests.lock().unwrap().len() >= count {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "the connector never sent {count} requests: {:?}",
            requests.lock().unwrap()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn assert_no_boot_pane(requests: &Arc<Mutex<Vec<Value>>>, expected_pane: &str) {
    let frames = requests.lock().unwrap();
    for frame in frames.iter() {
        assert_eq!(
            frame["params"]["pane_id"], expected_pane,
            "a report leaked the boot context: {frame}"
        );
    }
}

struct Client {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
}

impl Client {
    fn connect(socket: &Path) -> (Self, Value) {
        let writer = UnixStream::connect(socket).expect("connect");
        let reader = BufReader::new(writer.try_clone().expect("clone"));
        let mut client = Self { reader, writer };
        let hello = client.read_line();
        (client, hello)
    }

    fn send_command(&mut self, id: &str, command: &Value) {
        let envelope = json!({
            "type": "command",
            "id": id,
            "protocol": {"name": "prime-agent.daemon", "version": 7},
            "command": command,
        });
        let mut line = serde_json::to_string(&envelope).expect("serialize");
        line.push('\n');
        self.writer.write_all(line.as_bytes()).expect("write");
        self.writer.flush().expect("flush");
    }

    fn read_line(&mut self) -> Value {
        let mut line = String::new();
        match self.reader.read_line(&mut line) {
            Ok(0) => panic!("daemon closed the socket"),
            Ok(_) => serde_json::from_str(line.trim()).expect("line json"),
            Err(error) => panic!("read failed: {error}"),
        }
    }

    fn read_response(&mut self, id: &str) -> Value {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let line = self.read_line();
            if line.get("id").and_then(Value::as_str) == Some(id) {
                return line;
            }
            assert!(Instant::now() < deadline, "no response for {id}");
        }
    }

    fn request(&mut self, id: &str, command: &Value) -> Value {
        self.send_command(id, command);
        self.read_response(id)
    }
}

fn write_faux_script(dir: &Path, responses: &Value) -> PathBuf {
    let path = dir.join("script.json");
    std::fs::write(
        &path,
        json!({ "engine": "faux", "responses": responses }).to_string(),
    )
    .expect("write faux script");
    path
}

fn pane_env(herdr_socket: &Path, pane_id: &str) -> Value {
    json!({
        "HERDR_ENV": "1",
        "HERDR_SOCKET_PATH": herdr_socket.to_string_lossy(),
        "HERDR_PANE_ID": pane_id,
        "HERDR_TAB_ID": "t1",
        "HERDR_WORKSPACE_ID": "ws1",
    })
}

#[test]
fn the_session_reports_its_payload_pane_across_the_lifecycle() {
    let Some(kernel_python) = kernel_python() else {
        return;
    };
    let dir = tempfile::TempDir::new().expect("temp dir");
    let socket = dir.path().join("daemon.sock");
    let herdr_socket = dir.path().join("herdr.sock");
    let agent_dir = dir.path().join("agent");
    let sessions_dir = agent_dir.join("sessions");
    std::fs::create_dir_all(&sessions_dir).expect("sessions dir");
    let responses = json!([{ "text": "turn done" }, { "text": "turn done" }]);
    let script = write_faux_script(dir.path(), &responses);
    let requests = fake_herdr(&herdr_socket);
    let _daemon = spawn_supervisor(&socket, &agent_dir, &kernel_python, &herdr_socket);
    wait_socket_ready(&socket);
    let (mut client, hello) = Client::connect(&socket);
    assert_eq!(hello["type"], "daemon_hello");

    let created = client.request(
        "create-a",
        &json!({
            "type": "create",
            "name": "pane-a",
            "config": {
                "cwd": dir.path().to_string_lossy(),
                "sessionDir": sessions_dir.to_string_lossy(),
                "script": script.to_string_lossy(),
            },
            "env": pane_env(&herdr_socket, "w1:payload"),
        }),
    );
    assert_eq!(created["success"], true, "create failed: {created}");
    let data = &created["data"];
    let session_id = data["activeSessionId"]
        .as_str()
        .or_else(|| data["id"].as_str())
        .expect("session id")
        .to_string();
    let session_file = data["sessionFile"]
        .as_str()
        .expect("session file")
        .to_string();

    wait_for_requests(&requests, 1);
    let report = requests.lock().unwrap()[0].clone();
    assert_eq!(report["method"], "pane.report_agent");
    let params = &report["params"];
    assert_eq!(params["pane_id"], "w1:payload");
    assert_eq!(params["source"], "herdr:pi");
    assert_eq!(params["agent"], "prime-agent");
    assert_eq!(params["state"], "idle");
    assert!(params.get("message").is_none(), "idle carries no message");
    assert_eq!(params["agent_session_path"], session_file);
    assert_eq!(
        params["resume_argv"],
        json!(["prime-agent", "--resume", session_file])
    );
    assert!(params["seq"].as_u64().expect("seq") > 0);
    assert_no_boot_pane(&requests, "w1:payload");

    let prompted = client.request(
        "prompt-a",
        &json!({ "type": "prompt", "activeSessionId": session_id, "message": "run the turn" }),
    );
    assert_eq!(prompted["success"], true, "prompt failed: {prompted}");
    wait_for_requests(&requests, 3);
    {
        let frames = requests.lock().unwrap();
        assert_eq!(
            frames[1]["params"]["state"], "working",
            "the turn start never reported working: {}",
            frames[1]
        );
        assert_eq!(
            frames[2]["params"]["state"], "idle",
            "the settle never reported idle: {}",
            frames[2]
        );
        let seqs: Vec<u64> = frames
            .iter()
            .map(|frame| frame["params"]["seq"].as_u64().expect("seq"))
            .collect();
        assert!(
            seqs.windows(2).all(|pair| pair[0] < pair[1]),
            "the seq chain is not monotonic: {seqs:?}"
        );
    }
    assert_no_boot_pane(&requests, "w1:payload");

    let killed = client.request(
        "kill-a",
        &json!({ "type": "kill", "activeSessionId": session_id }),
    );
    assert_eq!(killed["success"], true, "kill failed: {killed}");
    wait_for_requests(&requests, 4);
    {
        let frames = requests.lock().unwrap();
        let release = frames.last().expect("the release");
        assert_eq!(release["method"], "pane.release_agent");
        assert_eq!(release["params"]["pane_id"], "w1:payload");
        assert_eq!(release["params"]["source"], "herdr:pi");
        let report_seq = frames[frames.len() - 2]["params"]["seq"]
            .as_u64()
            .expect("seq");
        assert!(
            release["params"]["seq"].as_u64().expect("seq") > report_seq,
            "the release seq must stay above the last report's"
        );
    }
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(
        requests.lock().unwrap().len(),
        4,
        "a late report reclaimed the pane: {:?}",
        requests.lock().unwrap()
    );
}

#[test]
fn an_envless_session_stays_silent_until_its_attach_adopts_the_pane() {
    let Some(kernel_python) = kernel_python() else {
        return;
    };
    let dir = tempfile::TempDir::new().expect("temp dir");
    let socket = dir.path().join("daemon.sock");
    let herdr_socket = dir.path().join("herdr.sock");
    let agent_dir = dir.path().join("agent");
    let sessions_dir = agent_dir.join("sessions");
    std::fs::create_dir_all(&sessions_dir).expect("sessions dir");
    let responses = json!([{ "text": "turn done" }, { "text": "turn done" }]);
    let script = write_faux_script(dir.path(), &responses);
    let requests = fake_herdr(&herdr_socket);
    let _daemon = spawn_supervisor(&socket, &agent_dir, &kernel_python, &herdr_socket);
    wait_socket_ready(&socket);
    let (mut client, hello) = Client::connect(&socket);
    assert_eq!(hello["type"], "daemon_hello");

    let created = client.request(
        "create-b",
        &json!({
            "type": "create",
            "name": "pane-b",
            "config": {
                "cwd": dir.path().to_string_lossy(),
                "sessionDir": sessions_dir.to_string_lossy(),
                "script": script.to_string_lossy(),
            },
        }),
    );
    assert_eq!(created["success"], true, "create failed: {created}");
    let data = &created["data"];
    let session_id = data["activeSessionId"]
        .as_str()
        .or_else(|| data["id"].as_str())
        .expect("session id")
        .to_string();
    std::thread::sleep(Duration::from_millis(400));
    assert!(
        requests.lock().unwrap().is_empty(),
        "the env-less session reported for the boot context: {:?}",
        requests.lock().unwrap()
    );

    let attached = client.request(
        "attach-b",
        &json!({
            "type": "attach",
            "activeSessionId": session_id,
            "env": pane_env(&herdr_socket, "w2:adopted"),
        }),
    );
    assert_eq!(attached["success"], true, "attach failed: {attached}");
    wait_for_requests(&requests, 1);
    let report = requests.lock().unwrap()[0].clone();
    assert_eq!(report["method"], "pane.report_agent");
    assert_eq!(report["params"]["pane_id"], "w2:adopted");
    assert_eq!(report["params"]["state"], "idle");
    assert_no_boot_pane(&requests, "w2:adopted");

    let killed = client.request(
        "kill-b",
        &json!({ "type": "kill", "activeSessionId": session_id }),
    );
    assert_eq!(killed["success"], true, "kill failed: {killed}");
    wait_for_requests(&requests, 2);
    {
        let frames = requests.lock().unwrap();
        let release = frames.last().expect("the release");
        assert_eq!(release["method"], "pane.release_agent");
        assert_eq!(release["params"]["pane_id"], "w2:adopted");
    }
}
