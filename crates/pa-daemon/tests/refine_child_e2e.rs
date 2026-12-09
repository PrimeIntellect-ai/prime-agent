#![allow(clippy::large_futures)]
#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss
)]
#![allow(clippy::too_many_lines)]
#![cfg(unix)]

#[path = "support/daemon_socket.rs"]
mod daemon_socket;

use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

/// The child's planning reply delay: far past the `/refine` command's own
/// answer (the fire-and-wake boundary).
const PLAN_DELAY_MS: u64 = 4_000;

/// The fire-and-wake boundary: the refine command's answer must land before
/// the (delayed) planning call settles, with room for the spawn admission.
const REFINE_ANSWER_BOUND_MS: u64 = 2_000;

/// The refinement proposal the mock answers the child's planning call with:
/// one memory create the wake-side apply persists into the local harness
/// store.
const PROPOSAL: &str = r#"{"summary":"tactic","rationale":"the seed turn repeats a tactic","expectedOutcome":"recall","edits":[{"action":"create","kind":"memory","id":"m1","title":"Tactic","content":"Use tactic A"}]}"#;

/// The lookup child's proposal: one memory whose content runs past the
/// registry's capped answer text, so only the whole final message parses.
fn long_proposal() -> String {
    json!({
        "summary": "tactic",
        "rationale": "the child checked the parent's history and store",
        "expectedOutcome": "recall",
        "edits": [{
            "action": "create", "kind": "memory", "id": "m1", "title": "Tactic",
            "content": "a".repeat(pa_daemon::rlm_child_model::ANSWER_TEXT_MAX_CHARS),
        }],
    })
    .to_string()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlanMode {
    Proposal,
    Garbage,
    Length,
    Lookup,
}

/// The mock's turn hold: while `holding`, a turn request waits for the
/// release and the planning request waits until a held turn arrived, so
/// the child's reply always lands while the parent's turn is open.
#[derive(Default)]
struct TurnHold {
    state: Mutex<TurnHoldState>,
    changed: Condvar,
}

#[derive(Default)]
struct TurnHoldState {
    holding: bool,
    turn_seen: bool,
    plan: PlanHold,
}

#[derive(Default, PartialEq, Eq)]
enum PlanHold {
    #[default]
    Off,
    Armed,
    Held,
}

/// An OpenAI-compatible SSE mock: the refinement child's planning request
/// (the one carrying the refinement prompt's harness overview) is answered
/// per [`PlanMode`] after [`PLAN_DELAY_MS`]; every other request gets the
/// fixed turn reply. While [`RefineMock::hold_turns`] is on, the
/// [`TurnHold`] orders the two instead.
struct RefineMock {
    requests: Arc<Mutex<Vec<Value>>>,
    plan_mode: Arc<Mutex<PlanMode>>,
    hold: Arc<TurnHold>,
    port: u16,
}

impl RefineMock {
    fn start() -> RefineMock {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let plan_mode = Arc::new(Mutex::new(PlanMode::Proposal));
        let hold = Arc::new(TurnHold::default());
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock");
        let port = listener.local_addr().expect("mock addr").port();
        let requests_for_thread = Arc::clone(&requests);
        let mode_for_thread = Arc::clone(&plan_mode);
        let hold_for_thread = Arc::clone(&hold);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                let requests = Arc::clone(&requests_for_thread);
                let mode = Arc::clone(&mode_for_thread);
                let hold = Arc::clone(&hold_for_thread);
                std::thread::spawn(move || {
                    let _ = serve(stream, &requests, &mode, &hold);
                });
            }
        });
        RefineMock {
            requests,
            plan_mode,
            hold,
            port,
        }
    }

    fn url(&self) -> String {
        format!("http://127.0.0.1:{}/v1", self.port)
    }

    fn set_plan_mode(&self, mode: PlanMode) {
        *self.plan_mode.lock().expect("mock lock") = mode;
    }

    /// Hold every turn request until [`Self::release_turns`]; the planning
    /// request answers once a held turn arrived.
    fn hold_turns(&self) {
        self.hold.state.lock().expect("mock lock").holding = true;
    }

    /// Wait until a turn request is held.
    fn wait_for_held_turn(&self) {
        drop(
            self.hold
                .changed
                .wait_while(self.hold.state.lock().expect("mock lock"), |state| {
                    !state.turn_seen
                })
                .expect("mock lock"),
        );
    }

    fn release_turns(&self) {
        self.hold.state.lock().expect("mock lock").holding = false;
        self.hold.changed.notify_all();
    }

    /// Hold every planning request until [`Self::release_plans`].
    fn hold_plans(&self) {
        self.hold.state.lock().expect("mock lock").plan = PlanHold::Armed;
    }

    /// Wait until a planning request is held (the child is mid-plan).
    fn wait_for_held_plan(&self) {
        drop(
            self.hold
                .changed
                .wait_while(self.hold.state.lock().expect("mock lock"), |state| {
                    state.plan != PlanHold::Held
                })
                .expect("mock lock"),
        );
    }

    fn release_plans(&self) {
        self.hold.state.lock().expect("mock lock").plan = PlanHold::Off;
        self.hold.changed.notify_all();
    }

    fn planning_request_count(&self) -> usize {
        self.requests
            .lock()
            .expect("mock lock")
            .iter()
            .filter(|body| is_refinement_plan_request(body))
            .count()
    }
}

fn is_refinement_plan_request(body: &Value) -> bool {
    body["messages"].as_array().is_some_and(|messages| {
        messages
            .iter()
            .any(|message| message_text(message).contains("<current_harness_state>"))
    })
}

fn message_text(message: &Value) -> String {
    let content = &message["content"];
    content
        .as_str()
        .map(str::to_string)
        .or_else(|| {
            content
                .as_array()
                .and_then(|blocks| blocks.first())
                .and_then(|block| block.get("text"))
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_default()
}

fn read_body(reader: &mut BufReader<TcpStream>) -> std::io::Result<Value> {
    let mut head = String::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            return Ok(Value::Null);
        }
        head.push_str(&line);
        if line == "\r\n" {
            break;
        }
    }
    let mut content_length = 0usize;
    for line in head.lines() {
        let lower = line.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("content-length:") {
            content_length = rest.trim().parse().unwrap_or_default();
        }
    }
    let mut body = vec![0u8; content_length];
    reader.read_exact(&mut body)?;
    serde_json::from_slice(&body)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
}

fn chunk(delta: &Value, finish_reason: Option<&str>, usage: &Value) -> String {
    json!({
        "id": "chatcmpl-test",
        "object": "chat.completion.chunk",
        "created": 1_750_000_000,
        "model": "mock-1",
        "choices": [{
            "index": 0,
            "delta": delta,
            "finish_reason": finish_reason,
        }],
        "usage": usage,
    })
    .to_string()
}

fn small_usage() -> Value {
    json!({
        "prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15,
        "prompt_tokens_details": {"cached_tokens": 0},
    })
}

fn write_sse(
    stream: &mut TcpStream,
    reply: &str,
    finish_reason: &str,
    usage: &Value,
) -> std::io::Result<()> {
    let mut payload = String::new();
    for data in [
        chunk(
            &json!({"role": "assistant", "content": reply}),
            None,
            &small_usage(),
        ),
        chunk(&json!({}), Some(finish_reason), usage),
        json!({
            "id": "chatcmpl-test",
            "object": "chat.completion.chunk",
            "created": 1_750_000_000,
            "model": "mock-1",
            "choices": [],
            "usage": usage,
        })
        .to_string(),
    ] {
        let _ = write!(payload, "data: {data}\n\n");
    }
    payload.push_str("data: [DONE]\n\n");
    stream.write_all(
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{payload}"
        )
        .as_bytes(),
    )
}

fn write_sse_tool_call(stream: &mut TcpStream, code: &str) -> std::io::Result<()> {
    let mut payload = String::new();
    for data in [
        chunk(
            &json!({
                "role": "assistant",
                "content": "",
                "tool_calls": [{
                    "index": 0,
                    "id": "call-lookup-1",
                    "type": "function",
                    "function": {
                        "name": "python_repl",
                        "arguments": json!({ "code": code }).to_string(),
                    },
                }],
            }),
            None,
            &small_usage(),
        ),
        chunk(&json!({}), Some("tool_calls"), &small_usage()),
    ] {
        let _ = write!(payload, "data: {data}\n\n");
    }
    payload.push_str("data: [DONE]\n\n");
    stream.write_all(
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{payload}"
        )
        .as_bytes(),
    )
}

fn carries_tool_result(body: &Value) -> bool {
    body["messages"]
        .as_array()
        .is_some_and(|messages| messages.iter().any(|message| message["role"] == "tool"))
}

fn child_task(body: &Value) -> String {
    body["messages"]
        .as_array()
        .and_then(|messages| {
            messages
                .iter()
                .map(message_text)
                .find(|text| text.contains("<current_harness_state>"))
        })
        .expect("the child's task message")
}

fn lookup_cell(task: &str) -> String {
    let between = |start: &str, end: &str| -> String {
        let from = task
            .find(start)
            .unwrap_or_else(|| panic!("the task names {start:?}: {task}"))
            + start.len();
        let to = from + task[from..].find(end).expect("the task value ends");
        task[from..to].to_string()
    };
    let parent = between("rlm.session.messages(agent=\"", "\")");
    let local_store = between("Its local harness store is `", "`");
    format!(
        r#"import json
history = await rlm.session.messages(0, 50, agent="{parent}")
parent_store = rlm.get_harness_state(state_dir="{local_store}")
writes = {{}}
for scope, is_global in (("local", False), ("global", True)):
    try:
        rlm.harness.create_memory("Child write", "must not land", id="child_" + scope, global_=is_global)
        writes[scope] = "written"
    except RuntimeError as error:
        writes[scope] = str(error)
print("LOOKUP " + json.dumps({{"history": any("seed turn" in m.text for m in history), "parent_memories": sorted(parent_store.entries["memory"]), "writes": writes}}))
"#
    )
}

fn serve(
    mut stream: TcpStream,
    requests: &Arc<Mutex<Vec<Value>>>,
    plan_mode: &Arc<Mutex<PlanMode>>,
    hold: &TurnHold,
) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let body = read_body(&mut reader)?;
    requests.lock().expect("mock lock").push(body.clone());
    if is_refinement_plan_request(&body) {
        let mut state = hold.state.lock().expect("mock lock");
        if state.plan != PlanHold::Off {
            state.plan = PlanHold::Held;
            hold.changed.notify_all();
            drop(
                hold.changed
                    .wait_while(state, |state| state.plan != PlanHold::Off)
                    .expect("mock lock"),
            );
        } else if state.holding {
            drop(
                hold.changed
                    .wait_while(state, |state| state.holding && !state.turn_seen)
                    .expect("mock lock"),
            );
        } else {
            drop(state);
            std::thread::sleep(Duration::from_millis(PLAN_DELAY_MS));
        }
        let mode = *plan_mode.lock().expect("mock lock");
        if mode == PlanMode::Lookup && !carries_tool_result(&body) {
            return write_sse_tool_call(&mut stream, &lookup_cell(&child_task(&body)));
        }
        let (reply, reason) = match mode {
            PlanMode::Proposal => (PROPOSAL.to_string(), "stop"),
            PlanMode::Lookup => (long_proposal(), "stop"),
            PlanMode::Garbage => ("not a plan".to_string(), "stop"),
            PlanMode::Length => ("{\"summary\":\"cut".to_string(), "length"),
        };
        return write_sse(&mut stream, &reply, reason, &small_usage());
    }
    let mut state = hold.state.lock().expect("mock lock");
    if state.holding {
        state.turn_seen = true;
        hold.changed.notify_all();
        drop(
            hold.changed
                .wait_while(state, |state| state.holding)
                .expect("mock lock"),
        );
    } else {
        drop(state);
    }
    write_sse(&mut stream, "a reply", "stop", &small_usage())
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

fn spawn_supervisor(socket: &Path, agent_dir: &Path, stderr_path: &Path) -> Supervisor {
    spawn_supervisor_with(socket, agent_dir, stderr_path, |_| {})
}

#[allow(clippy::zombie_processes)]
fn spawn_supervisor_with(
    socket: &Path,
    agent_dir: &Path,
    stderr_path: &Path,
    configure: impl FnOnce(&mut Command),
) -> Supervisor {
    std::fs::create_dir_all(agent_dir).expect("agent dir");
    let stderr_file = std::fs::File::create(stderr_path).expect("daemon stderr file");
    let mut command = Command::new(env!("CARGO_BIN_EXE_pa-daemon"));
    configure(&mut command);
    let child = command
        .arg("supervisor")
        .arg("--socket")
        .arg(socket)
        .arg("--agent-dir")
        .arg(agent_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr_file))
        .env_remove("PRIME_API_KEY")
        .env_remove("PRIME_AGENT_CODING_AGENT_DIR")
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

fn write_fixture(agent_dir: &Path, session_dir: &Path, mock_url: &str) {
    std::fs::create_dir_all(session_dir).expect("session dir");
    std::fs::write(
        agent_dir.join("models.json"),
        json!({
            "providers": {
                "prime-inference": {
                    "api": "openai-completions",
                    "baseUrl": mock_url,
                    "apiKey": "sk-battery",
                    "models": [
                        {
                            "id": "mock-1",
                            "name": "Mock 1",
                            "api": "openai-completions",
                            "contextWindow": 128_000,
                            "maxTokens": 4096,
                        }
                    ]
                }
            }
        })
        .to_string(),
    )
    .expect("write models.json");
    // No provider retries: a cut-off child reply fails its run at once.
    std::fs::write(
        agent_dir.join("settings.json"),
        json!({ "compaction": {"enabled": false}, "retry": {"maxRetries": 0} }).to_string(),
    )
    .expect("write settings.json");
}

/// JSONL supervisor client (command envelopes, id-matched responses,
/// captured session events).
struct TimedClient {
    reader: BufReader<std::os::unix::net::UnixStream>,
    writer: std::os::unix::net::UnixStream,
    events: Vec<(Value, Instant)>,
}

impl TimedClient {
    fn connect(socket: &Path) -> TimedClient {
        let stream = std::os::unix::net::UnixStream::connect(socket).expect("connect");
        let writer = stream.try_clone().expect("clone");
        let mut client = TimedClient {
            reader: BufReader::new(stream),
            writer,
            events: Vec::new(),
        };
        let hello = client.read_line();
        assert_eq!(hello["type"], "daemon_hello");
        client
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
        self.writer.write_all(line.as_bytes()).expect("send");
        self.writer.flush().expect("flush");
    }

    fn read_line(&mut self) -> Value {
        let mut line = String::new();
        let deadline = Instant::now() + Duration::from_secs(120);
        self.reader
            .get_mut()
            .set_read_timeout(Some(Duration::from_millis(100)))
            .expect("timeout");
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
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            assert!(Instant::now() < deadline, "no response for id {id}");
            let line = self.read_line();
            if line.get("id").and_then(Value::as_str) == Some(id) {
                return line;
            }
            if line.get("type").and_then(Value::as_str) == Some("session_event") {
                self.events.push((line["event"].clone(), Instant::now()));
            }
        }
    }

    fn drain_events(&mut self, quiet_ms: u64) {
        let deadline = Instant::now() + Duration::from_millis(quiet_ms);
        self.reader
            .get_mut()
            .set_read_timeout(Some(Duration::from_millis(50)))
            .expect("timeout");
        let mut line = String::new();
        loop {
            match self.reader.read_line(&mut line) {
                Ok(0) => return,
                Ok(_) if line.trim().is_empty() => line.clear(),
                Ok(_) => {
                    if let Ok(event) = serde_json::from_str::<Value>(line.trim()) {
                        if event.get("type").and_then(Value::as_str) == Some("session_event") {
                            self.events.push((event["event"].clone(), Instant::now()));
                        }
                    }
                    line.clear();
                }
                Err(_) => {}
            }
            if Instant::now() >= deadline {
                return;
            }
        }
    }
}

fn create_and_attach(client: &mut TimedClient, session_dir: &Path) -> (String, String) {
    client.send_command(
        "c1",
        &json!({
            "type": "create",
            "config": {
                "cwd": session_dir.to_string_lossy(),
                "sessionDir": session_dir.to_string_lossy(),
                "provider": "prime-inference",
                "model": "mock-1",
            },
        }),
    );
    let created = client.read_response("c1");
    assert_eq!(created["success"], true, "create failed: {created}");
    let session_id = created["data"]["id"]
        .as_str()
        .or_else(|| created["data"]["sessionId"].as_str())
        .or_else(|| created["data"]["activeSessionId"].as_str())
        .expect("session id")
        .to_string();
    client.send_command(
        "a1",
        &json!({ "type": "attach", "activeSessionId": session_id }),
    );
    let attached = client.read_response("a1");
    assert_eq!(attached["success"], true, "attach failed: {attached}");
    client.send_command("l1", &json!({ "type": "list" }));
    let listed = client.read_response("l1");
    assert_eq!(listed["success"], true, "list failed: {listed}");
    let row = listed["data"]["sessions"]
        .as_array()
        .expect("sessions array")
        .iter()
        .find(|row| row["activeSessionId"] == json!(session_id) || row["id"] == json!(session_id))
        .expect("the attached session's roster row");
    let durable_session_id = row["sessionId"]
        .as_str()
        .or_else(|| row["id"].as_str())
        .expect("durable session id")
        .to_string();
    (session_id, durable_session_id)
}

fn prompt_and_wait(client: &mut TimedClient, id: &str, session_id: &str, message: &str) {
    client.send_command(
        id,
        &json!({"type": "prompt_and_wait", "activeSessionId": session_id, "message": message}),
    );
    let response = client.read_response(id);
    assert_eq!(response["success"], true, "prompt {id} failed: {response}");
}

fn refine(client: &mut TimedClient, id: &str, session_id: &str) -> Value {
    client.send_command(
        id,
        &json!({
            "type": "refine",
            "activeSessionId": session_id,
            "instructions": "record the recurring tactic as a memory",
        }),
    );
    client.read_response(id)
}

/// Wait until the refinement child's record retired: the registry hands
/// the settled child's outcome to the parent before it retires the record,
/// so by then the parent has parked it.
fn wait_for_refine_child_settle(client: &mut TimedClient, parent: &str) {
    let deadline = Instant::now() + Duration::from_secs(30);
    for attempt in 0.. {
        let rows = rlm_children_rows(client, &format!("settle{attempt}"), parent);
        if rows.is_empty() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "the refinement child never settled; rows: {rows:?}"
        );
        client.drain_events(100);
    }
}

fn rlm_children_rows(client: &mut TimedClient, id: &str, parent: &str) -> Vec<Value> {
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

fn child_ledger(agent_dir: &Path, durable_session_id: &str, child_id: &str) -> Vec<Value> {
    let ledger_path = agent_dir
        .join("session-artifacts")
        .join(durable_session_id)
        .join(child_id)
        .join("semantic-edges.jsonl");
    let content = std::fs::read_to_string(&ledger_path).unwrap_or_default();
    content
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .collect()
}

/// The local harness state the wake-side apply wrote: the session's own
/// digest store — the artifact dir the conversation log implies — never a
/// shared sessions/harness file.
fn local_harness_state(session_dir: &Path) -> Value {
    let log = std::fs::read_dir(session_dir)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .find(|path| {
            path.extension()
                .is_some_and(|extension| extension == "jsonl")
        });
    let Some(store) = log
        .as_deref()
        .and_then(pa_core::session_engine::harness_digest::local_harness_dir_for_log)
    else {
        return Value::Null;
    };
    let path = pa_core::refinement::get_harness_state_path(&store);
    std::fs::read_to_string(&path).map_or(Value::Null, |content| {
        serde_json::from_str::<Value>(&content).expect("harness state parses")
    })
}

fn daemon_stderr(path: &Path) -> String {
    let content = std::fs::read_to_string(path).unwrap_or_default();
    let tail: Vec<&str> = content.lines().rev().take(16).collect();
    tail.into_iter().rev().collect::<Vec<&str>>().join(" | ")
}

fn wait_for_event(
    client: &mut TimedClient,
    budget: Duration,
    name: &str,
    stderr_path: &Path,
) -> Value {
    let deadline = Instant::now() + budget;
    loop {
        client.drain_events(200);
        if let Some(event) = client
            .events
            .iter()
            .rev()
            .find(|(event, _)| event["type"] == json!(name))
            .map(|(event, _)| event.clone())
        {
            return event;
        }
        assert!(
            Instant::now() < deadline,
            "the {name} event never landed; events: {:?}; stderr: {}",
            client
                .events
                .iter()
                .map(|(event, _)| event["type"].clone())
                .collect::<Vec<_>>(),
            daemon_stderr(stderr_path)
        );
    }
}

#[test]
fn refine_spawns_a_child_that_applies_at_its_settle() {
    let dir = tempfile::tempdir().expect("temp dir");
    let agent_dir = dir.path().join("agent");
    let session_dir = agent_dir.join("sessions");
    let mock = RefineMock::start();
    write_fixture(&agent_dir, &session_dir, &mock.url());
    let socket = dir.path().join("daemon.sock");
    let _supervisor = spawn_supervisor(&socket, &agent_dir, &dir.path().join("daemon.stderr"));
    let mut client = TimedClient::connect(&socket);
    let (session_id, durable_session_id) = create_and_attach(&mut client, &session_dir);
    prompt_and_wait(&mut client, "p0", &session_id, "seed turn");

    let refine_started = Instant::now();
    let response = refine(&mut client, "r1", &session_id);
    let answer_elapsed = refine_started.elapsed();
    assert_eq!(response["success"], true, "refine failed: {response}");
    assert_eq!(
        response["data"]["refinementChildSpawned"], true,
        "the refine command ran a planning pass inline: {response}"
    );
    let child_id = response["data"]["rlmChildId"]
        .as_str()
        .expect("child id")
        .to_string();
    assert!(
        answer_elapsed < Duration::from_millis(REFINE_ANSWER_BOUND_MS),
        "the refine answer waited {answer_elapsed:?} — it must not hold for the child"
    );

    let deadline = Instant::now() + Duration::from_secs(10);
    let registered = loop {
        let ledger = child_ledger(&agent_dir, &durable_session_id, &child_id);
        let registered = ledger
            .iter()
            .find(|event| event["type"] == "session_registered");
        if let Some(registered) = registered {
            break registered.clone();
        }
        assert!(
            Instant::now() < deadline,
            "the child never registered its spawn provenance; ledger: {ledger:?}"
        );
        std::thread::sleep(Duration::from_millis(100));
    };
    assert_eq!(registered["parent_session_id"], json!(durable_session_id));

    let complete = wait_for_event(
        &mut client,
        Duration::from_secs(20),
        "refine_complete",
        &dir.path().join("daemon.stderr"),
    );
    assert_eq!(
        complete["result"]["appliedEdits"][0]["id"], "m1",
        "the proposal applied: {complete}"
    );
    assert_eq!(complete["result"]["appliedEdits"][0]["applied"], true);
    assert!(
        client.events.iter().any(|(event, _)| {
            event["type"] == "message_end" && event["message"]["customType"] == "refinement_outcome"
        }),
        "the refinement outcome row never surfaced"
    );
    let state = local_harness_state(&session_dir);
    assert_eq!(
        state["entries"]["memory"]["m1"]["title"], "Tactic",
        "the applied harness state: {state}"
    );
    assert_eq!(
        mock.planning_request_count(),
        1,
        "exactly one planning call (the child's, never the parent's)"
    );

    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let rows = rlm_children_rows(&mut client, "g1", &session_id);
        if rows.is_empty() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the refinement child never tore down; rows: {rows:?}"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
    // The child's run bills on the parent's totals: its assistant row
    // carries the mock's usage (input 10, output 5), and the retired child's
    // ledger edge folds it into the parent's published total.
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut attempt = 0;
    loop {
        attempt += 1;
        let id = format!("list-{attempt}");
        client.send_command(&id, &json!({ "type": "list" }));
        let listed = client.read_response(&id);
        let parent = listed["data"]["sessions"]
            .as_array()
            .and_then(|sessions| {
                sessions.iter().find(|session| {
                    session["sessionFile"]
                        .as_str()
                        .and_then(|file| Path::new(file).file_stem())
                        .and_then(|stem| stem.to_str())
                        == Some(durable_session_id.as_str())
                })
            })
            .cloned()
            .unwrap_or_default();
        let tokens = |key: &str, field: &str| parent[key][field].as_u64().unwrap_or(0);
        let child_input =
            tokens("totalUsage", "inputTokens").saturating_sub(tokens("usage", "inputTokens"));
        let child_output =
            tokens("totalUsage", "outputTokens").saturating_sub(tokens("usage", "outputTokens"));
        if (child_input, child_output) == (10, 5) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the child's model call never billed on the parent's total: {parent}"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
    assert!(
        !client
            .events
            .iter()
            .any(|(event, _)| event["type"] == "refine_failed"),
        "no failed refinement surfaced on the happy path"
    );
}

#[test]
fn a_slash_refine_records_its_spawn_result_row() {
    let dir = tempfile::tempdir().expect("temp dir");
    let agent_dir = dir.path().join("agent");
    let session_dir = agent_dir.join("sessions");
    let mock = RefineMock::start();
    write_fixture(&agent_dir, &session_dir, &mock.url());
    let socket = dir.path().join("daemon.sock");
    let _supervisor = spawn_supervisor(&socket, &agent_dir, &dir.path().join("daemon.stderr"));
    let mut client = TimedClient::connect(&socket);
    let (session_id, _durable_session_id) = create_and_attach(&mut client, &session_dir);
    prompt_and_wait(&mut client, "p0", &session_id, "seed turn");

    prompt_and_wait(
        &mut client,
        "r2",
        &session_id,
        "/refine record the recurring tactic as a memory",
    );

    let result_text = client
        .events
        .iter()
        .rev()
        .find_map(|(event, _)| {
            (event["type"] == "message_end"
                && event["message"]["customType"] == "session_slash_command_result")
                .then(|| {
                    event["message"]["content"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string()
                })
        })
        .expect("the slash /refine result row surfaced");
    assert!(
        result_text.starts_with("Refinement child spawned ("),
        "unexpected slash /refine result row: {result_text}"
    );

    let session_file = std::fs::read_dir(&session_dir)
        .expect("read session dir")
        .filter_map(std::result::Result::ok)
        .find(|entry| entry.path().extension().and_then(|ext| ext.to_str()) == Some("jsonl"))
        .expect("the parent's session file")
        .path();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let rows: Vec<Value> = std::fs::read_to_string(&session_file)
            .expect("read session file")
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect();
        if rows.iter().any(|row| {
            row["type"] == "custom_message"
                && row["customType"] == "session_slash_command_result"
                && row["content"]
                    .as_str()
                    .is_some_and(|text| text.starts_with("Refinement child spawned ("))
        }) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the slash /refine result row is not durable; rows: {rows:?}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The failed proposal surfaces visibly: the child's unparseable final
/// message wakes the parent into a `refine_failed` event, and the child still
/// tears down (a failed refinement is never silent).
#[test]
fn a_failed_child_proposal_surfaces_the_refine_failed_event() {
    let dir = tempfile::tempdir().expect("temp dir");
    let agent_dir = dir.path().join("agent");
    let session_dir = agent_dir.join("sessions");
    let mock = RefineMock::start();
    mock.set_plan_mode(PlanMode::Garbage);
    write_fixture(&agent_dir, &session_dir, &mock.url());
    let socket = dir.path().join("daemon.sock");
    let _supervisor = spawn_supervisor(&socket, &agent_dir, &dir.path().join("daemon.stderr"));
    let mut client = TimedClient::connect(&socket);
    let (session_id, _durable) = create_and_attach(&mut client, &session_dir);
    prompt_and_wait(&mut client, "p0", &session_id, "seed turn");

    let response = refine(&mut client, "r1", &session_id);
    assert_eq!(response["success"], true, "refine failed: {response}");
    assert_eq!(response["data"]["refinementChildSpawned"], true);

    let failed = wait_for_event(
        &mut client,
        Duration::from_secs(20),
        "refine_failed",
        &dir.path().join("daemon.stderr"),
    );
    let error = failed["error"].as_str().unwrap_or_default();
    assert!(!error.is_empty(), "the failure message rides the event");
    assert_eq!(
        failed["source"], "user",
        "the failure names its source: {failed}"
    );
    assert!(
        client
            .events
            .iter()
            .all(|(event, _)| event["type"] != "refine_complete"),
        "no refinement completed on the failed path"
    );
    assert_eq!(
        local_harness_state(&session_dir),
        Value::Null,
        "the failed proposal never persisted harness state"
    );

    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let rows = rlm_children_rows(&mut client, "g1", &session_id);
        if rows.is_empty() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the failed refinement child never tore down; rows: {rows:?}"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[test]
fn a_length_stop_fails_the_refinement_with_the_cut_off_reason() {
    let dir = tempfile::tempdir().expect("temp dir");
    let agent_dir = dir.path().join("agent");
    let session_dir = agent_dir.join("sessions");
    let mock = RefineMock::start();
    mock.set_plan_mode(PlanMode::Length);
    write_fixture(&agent_dir, &session_dir, &mock.url());
    let socket = dir.path().join("daemon.sock");
    let _supervisor = spawn_supervisor(&socket, &agent_dir, &dir.path().join("daemon.stderr"));
    let mut client = TimedClient::connect(&socket);
    let (session_id, _durable) = create_and_attach(&mut client, &session_dir);
    prompt_and_wait(&mut client, "p0", &session_id, "seed turn");

    let response = refine(&mut client, "r1", &session_id);
    assert_eq!(response["success"], true, "refine failed: {response}");
    assert_eq!(response["data"]["refinementChildSpawned"], true);

    let failed = wait_for_event(
        &mut client,
        Duration::from_secs(30),
        "refine_failed",
        &dir.path().join("daemon.stderr"),
    );
    assert_eq!(
        failed["source"], "user",
        "the failure names its source: {failed}"
    );
    let error = failed["error"].as_str().unwrap_or_default();
    assert!(
        error.contains("cut off at its output limit"),
        "the failure names the cut-off reply: {error}"
    );
    assert!(
        client
            .events
            .iter()
            .all(|(event, _)| event["type"] != "refine_complete"),
        "no completion event on the length path"
    );
}

#[test]
fn a_child_that_settles_mid_turn_applies_only_after_the_turn_settles() {
    let dir = tempfile::tempdir().expect("temp dir");
    let agent_dir = dir.path().join("agent");
    let session_dir = agent_dir.join("sessions");
    let mock = RefineMock::start();
    write_fixture(&agent_dir, &session_dir, &mock.url());
    let socket = dir.path().join("daemon.sock");
    let _supervisor = spawn_supervisor(&socket, &agent_dir, &dir.path().join("daemon.stderr"));
    let mut client = TimedClient::connect(&socket);
    let (session_id, _durable) = create_and_attach(&mut client, &session_dir);
    prompt_and_wait(&mut client, "p0", &session_id, "seed turn");

    // Fire: the mock holds the parent's next turn open and answers the
    // child's planning request only once that turn is in flight, so the
    // child settles mid-turn; the turn is released after the child
    // settled (its outcome parked).
    mock.hold_turns();
    let response = refine(&mut client, "r1", &session_id);
    assert_eq!(response["success"], true, "refine failed: {response}");
    assert_eq!(response["data"]["refinementChildSpawned"], true);
    client.send_command(
        "p1",
        &json!({
            "type": "prompt_and_wait",
            "activeSessionId": session_id,
            "message": "second turn",
        }),
    );
    wait_for_refine_child_settle(&mut client, &session_id);
    mock.release_turns();
    let second = client.read_response("p1");
    assert_eq!(second["success"], true, "second turn failed: {second}");
    client.drain_events(200);

    let complete = wait_for_event(
        &mut client,
        Duration::from_secs(30),
        "refine_complete",
        &dir.path().join("daemon.stderr"),
    );
    assert_eq!(
        complete["result"]["appliedEdits"][0]["id"], "m1",
        "the proposal applied: {complete}"
    );
    assert_eq!(complete["result"]["appliedEdits"][0]["applied"], true);
    assert!(
        !client
            .events
            .iter()
            .any(|(event, _)| event["type"] == "refine_failed"),
        "no failed refinement surfaced on the parked-outcome path"
    );

    // The ordering pin: the parent's open turn settled first — its final
    // assistant row precedes the refinement rows and the completion
    // event. An apply inside the delivery emits them while the turn is
    // still streaming, before that row.
    let assistant_end = client
        .events
        .iter()
        .rposition(|(event, _)| {
            event["type"] == "message_end" && event["message"]["role"] == "assistant"
        })
        .expect("the open turn's final assistant row");
    let event_index = |name: &str, matches: &dyn Fn(&Value) -> bool| -> usize {
        client
            .events
            .iter()
            .position(|(event, _)| matches(event))
            .unwrap_or_else(|| panic!("{name} never surfaced"))
    };
    let outcome_end = event_index("the refinement outcome row", &|event: &Value| {
        event["type"] == "message_end" && event["message"]["customType"] == "refinement_outcome"
    });
    let notice_end = event_index("the refinement notice row", &|event: &Value| {
        event["type"] == "message_end" && event["message"]["customType"] == "refinement_notice"
    });
    let complete_index = event_index("the refine_complete event", &|event: &Value| {
        event["type"] == "refine_complete"
    });
    for (name, index) in [
        ("the refinement outcome row", outcome_end),
        ("the refinement notice row", notice_end),
        ("the refine_complete event", complete_index),
    ] {
        assert!(
            index > assistant_end,
            "{name} (index {index}) must follow the open turn's settled row (index {assistant_end})"
        );
    }

    let session_file = std::fs::read_dir(&session_dir)
        .expect("read session dir")
        .filter_map(std::result::Result::ok)
        .find(|entry| entry.path().extension().and_then(|ext| ext.to_str()) == Some("jsonl"))
        .expect("the parent's session file")
        .path();
    let rows: Vec<Value> = std::fs::read_to_string(&session_file)
        .expect("read session file")
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    let durable_assistant = rows
        .iter()
        .rposition(|row| row["type"] == "message" && row["message"]["role"] == "assistant")
        .expect("the durable assistant row");
    let durable_notice = rows
        .iter()
        .position(|row| row["type"] == "custom_message" && row["customType"] == "refinement_notice")
        .expect("the durable notice row");
    assert!(
        durable_notice > durable_assistant,
        "the durable notice row ({durable_notice}) must follow the settled turn's assistant row ({durable_assistant})"
    );
    assert_eq!(
        local_harness_state(&session_dir)["entries"]["memory"]["m1"]["title"],
        "Tactic",
        "the parked outcome's apply wrote the harness state"
    );

    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let rows = rlm_children_rows(&mut client, "g2", &session_id);
        if rows.is_empty() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the refinement child never tore down; rows: {rows:?}"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[test]
fn a_queued_follow_up_sees_the_parked_apply_before_its_turn() {
    let dir = tempfile::tempdir().expect("temp dir");
    let agent_dir = dir.path().join("agent");
    let session_dir = agent_dir.join("sessions");
    let mock = RefineMock::start();
    write_fixture(&agent_dir, &session_dir, &mock.url());
    let socket = dir.path().join("daemon.sock");
    let _supervisor = spawn_supervisor(&socket, &agent_dir, &dir.path().join("daemon.stderr"));
    let mut client = TimedClient::connect(&socket);
    let (session_id, _durable) = create_and_attach(&mut client, &session_dir);
    prompt_and_wait(&mut client, "p0", &session_id, "seed turn");

    // The mock holds the parent's next turn open and answers the child's
    // planning request only once that turn is in flight; the follow-up is
    // queued during that turn, and the turn is released only after the
    // child settled (its outcome parked).
    mock.hold_turns();
    let response = refine(&mut client, "r1", &session_id);
    assert_eq!(response["success"], true, "refine failed: {response}");
    assert_eq!(response["data"]["refinementChildSpawned"], true);
    client.send_command(
        "p1",
        &json!({
            "type": "prompt_and_wait",
            "activeSessionId": session_id,
            "message": "second turn",
        }),
    );
    // The follow-up is sent only once the second turn is in flight, so it
    // queues behind that turn.
    mock.wait_for_held_turn();
    client.send_command(
        "f1",
        &json!({
            "type": "follow_up",
            "activeSessionId": session_id,
            "message": "queued follow",
        }),
    );
    let follow = client.read_response("f1");
    assert_eq!(follow["success"], true, "follow_up failed: {follow}");
    wait_for_refine_child_settle(&mut client, &session_id);
    mock.release_turns();
    let second = client.read_response("p1");
    assert_eq!(second["success"], true, "second turn failed: {second}");

    let deadline = Instant::now() + Duration::from_secs(20);
    let follow_index = loop {
        if let Some(index) = client.events.iter().position(|(event, _)| {
            event["type"] == "message_end"
                && event["message"]["role"] == "user"
                && event["message"]["content"][0]["text"] == "queued follow"
        }) {
            break index;
        }
        assert!(
            Instant::now() < deadline,
            "the queued follow-up turn never started"
        );
        client.drain_events(100);
    };
    let outcome_index = client
        .events
        .iter()
        .position(|(event, _)| {
            event["type"] == "message_end" && event["message"]["customType"] == "refinement_outcome"
        })
        .expect("the refinement outcome row surfaced");
    assert!(
        outcome_index < follow_index,
        "the refinement outcome (index {outcome_index}) must precede the queued follow-up turn (index {follow_index})"
    );
    assert_eq!(
        local_harness_state(&session_dir)["entries"]["memory"]["m1"]["title"],
        "Tactic",
        "the parked outcome's apply wrote the harness state"
    );
}

/// A branch move abandons the in-flight refinement child: the move cancels
/// the child while its model call is still open and drops its lane, so
/// no proposal applies to the moved-to branch and no late outcome reaches the
/// parent's conversation; the next `/refine` spawns at once. Red when the
/// move keeps the lane (the proposal applies after the move) or skips the
/// cancel (the child's settle fails a refinement or lands as a notice).
#[test]
fn a_branch_move_cancels_the_in_flight_refine_child() {
    let dir = tempfile::tempdir().expect("temp dir");
    let agent_dir = dir.path().join("agent");
    let session_dir = agent_dir.join("sessions");
    let mock = RefineMock::start();
    write_fixture(&agent_dir, &session_dir, &mock.url());
    let socket = dir.path().join("daemon.sock");
    let stderr_path = dir.path().join("daemon.stderr");
    let _supervisor = spawn_supervisor(&socket, &agent_dir, &stderr_path);
    let mut client = TimedClient::connect(&socket);
    let (session_id, _durable) = create_and_attach(&mut client, &session_dir);
    prompt_and_wait(&mut client, "p0", &session_id, "seed turn");
    prompt_and_wait(&mut client, "p1", &session_id, "second turn");

    let response = refine(&mut client, "r1", &session_id);
    assert_eq!(response["success"], true, "refine failed: {response}");
    assert_eq!(response["data"]["refinementChildSpawned"], true);

    client.send_command(
        "t1",
        &json!({ "type": "get_session_tree", "activeSessionId": session_id }),
    );
    let tree = client.read_response("t1");
    let first_assistant_id = tree["data"]["flatNodes"]
        .as_array()
        .expect("flatNodes")
        .iter()
        .find(|node| {
            node["entry"]["type"] == "message" && node["entry"]["message"]["role"] == "assistant"
        })
        .and_then(|node| node["entry"]["id"].as_str())
        .expect("the first assistant entry")
        .to_string();
    client.send_command(
        "n1",
        &json!({
            "type": "navigate_tree",
            "activeSessionId": session_id,
            "targetId": first_assistant_id,
        }),
    );
    let moved = client.read_response("n1");
    assert_eq!(moved["success"], true, "the branch move failed: {moved}");
    let rows = rlm_children_rows(&mut client, "g0", &session_id);
    assert!(
        rows.iter().all(|row| row["status"] != "running"),
        "the abandoned refinement child still runs after the move: {rows:?}"
    );

    std::thread::sleep(Duration::from_millis(PLAN_DELAY_MS + 2_000));
    client.drain_events(500);
    assert!(
        client
            .events
            .iter()
            .all(|(event, _)| event["type"] != "refine_complete"),
        "the abandoned proposal applied after the branch move; stderr: {}",
        daemon_stderr(&stderr_path)
    );
    assert!(
        !client.events.iter().any(|(event, _)| {
            event["type"] == "message_end"
                && [
                    pa_core::session_engine::agent_messaging::AGENT_MESSAGE_CUSTOM_TYPE,
                    pa_core::session_engine::rlm_notices::RLM_CHILD_TERMINAL_NOTICE_CUSTOM_TYPE,
                    pa_core::session_engine::rlm_notices::RLM_CHILD_FAILURE_CUSTOM_TYPE,
                ]
                .contains(&event["message"]["customType"].as_str().unwrap_or_default())
        }),
        "the abandoned child's end reached the parent's conversation"
    );
    assert!(
        client
            .events
            .iter()
            .all(|(event, _)| event["type"] != "refine_failed"),
        "the abandoned child's settle failed no refinement"
    );
    assert_eq!(
        local_harness_state(&session_dir),
        Value::Null,
        "no abandoned proposal reached the harness store"
    );
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let rows = rlm_children_rows(&mut client, "g1", &session_id);
        if rows.is_empty() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the cancelled refinement child never tore down; rows: {rows:?}\n{}",
            daemon_stderr(&stderr_path)
        );
        std::thread::sleep(Duration::from_millis(200));
    }

    let response = refine(&mut client, "r2", &session_id);
    assert_eq!(
        response["success"], true,
        "the lane stayed held: {response}"
    );
    let complete = wait_for_event(
        &mut client,
        Duration::from_secs(20),
        "refine_complete",
        &stderr_path,
    );
    assert_eq!(complete["result"]["appliedEdits"][0]["applied"], true);
}

#[test]
fn a_refine_child_looks_things_up_with_its_tools_before_it_proposes() {
    let dir = tempfile::tempdir().expect("temp dir");
    let agent_dir = dir.path().join("agent");
    let session_dir = agent_dir.join("sessions");
    let mock = RefineMock::start();
    mock.set_plan_mode(PlanMode::Lookup);
    write_fixture(&agent_dir, &session_dir, &mock.url());
    let socket = dir.path().join("daemon.sock");
    let stderr_path = dir.path().join("daemon.stderr");
    let kernel_venv = dir.path().join("kernel-venv");
    let _supervisor = spawn_supervisor_with(&socket, &agent_dir, &stderr_path, |command| {
        command.env("PRIME_AGENT_KERNEL_VENV", &kernel_venv);
    });
    let mut client = TimedClient::connect(&socket);
    let (session_id, _durable) = create_and_attach(&mut client, &session_dir);
    prompt_and_wait(&mut client, "p0", &session_id, "seed turn");

    // The parent's local store holds one entry the child must find.
    let parent_log = std::fs::read_dir(&session_dir)
        .expect("read session dir")
        .filter_map(std::result::Result::ok)
        .map(|entry| entry.path())
        .find(|path| {
            path.extension()
                .is_some_and(|extension| extension == "jsonl")
        })
        .expect("the parent's session file");
    let local_store =
        pa_core::session_engine::harness_digest::local_harness_dir_for_log(&parent_log)
            .expect("the parent's local store");
    let mut seeded = pa_core::refinement::empty_harness_state();
    seeded
        .entries
        .get_mut(&pa_core::refinement::RefinementKind::Memory)
        .expect("memory entries")
        .insert(
            "seeded".to_string(),
            pa_core::refinement::HarnessEntry {
                id: "seeded".to_string(),
                kind: pa_core::refinement::RefinementKind::Memory,
                title: "Seeded".to_string(),
                content: "An entry the parent already holds".to_string(),
                path: "general".to_string(),
                scope: None,
                reference: serde_json::Map::new(),
                arguments: serde_json::Map::new(),
                metadata: serde_json::Map::new(),
                source: "agent".to_string(),
                created_at: "2026-01-01T00:00:00Z".to_string(),
                updated_at: "2026-01-01T00:00:00Z".to_string(),
                version: 1,
            },
        );
    pa_core::refinement::save_harness_state(&local_store, &seeded).expect("seed the parent store");

    let response = refine(&mut client, "r1", &session_id);
    assert_eq!(response["success"], true, "refine failed: {response}");
    assert_eq!(response["data"]["refinementChildSpawned"], true);
    let complete = wait_for_event(
        &mut client,
        Duration::from_secs(180),
        "refine_complete",
        &stderr_path,
    );
    assert_eq!(
        complete["result"]["appliedEdits"][0]["id"], "m1",
        "the child's final message committed: {complete}"
    );

    let lookup = {
        let requests = mock.requests.lock().expect("mock lock");
        let result = requests
            .iter()
            .filter(|body| is_refinement_plan_request(body))
            .flat_map(|body| body["messages"].as_array().cloned().unwrap_or_default())
            .filter(|message| message["role"] == "tool")
            .map(|message| message_text(&message))
            .find(|text| text.contains("LOOKUP "))
            .expect("the child's lookup cell ran and its result reached the model");
        let line = result
            .lines()
            .find_map(|line| line.strip_prefix("LOOKUP "))
            .expect("the lookup line")
            .to_string();
        serde_json::from_str::<Value>(&line).expect("the lookup JSON")
    };
    assert_eq!(
        lookup["history"], true,
        "rlm.session.messages(agent=<parent>) read the parent's transcript: {lookup}"
    );
    assert_eq!(
        lookup["parent_memories"],
        json!(["seeded"]),
        "the child read the parent's local store: {lookup}"
    );
    for scope in ["local", "global"] {
        assert!(
            lookup["writes"][scope]
                .as_str()
                .is_some_and(|text| text.contains("refinement child")),
            "the child's {scope} harness write refused: {lookup}"
        );
    }

    let state = local_harness_state(&session_dir);
    assert_eq!(state["entries"]["memory"]["seeded"]["title"], "Seeded");
    assert_eq!(
        state["entries"]["memory"]["m1"]["content"]
            .as_str()
            .map(str::len),
        Some(pa_daemon::rlm_child_model::ANSWER_TEXT_MAX_CHARS),
        "the whole final message committed, past the capped answer text"
    );
    let mut pending = vec![agent_dir];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir).expect("read dir").flatten() {
            let path = entry.path();
            if path.is_dir() {
                if path != kernel_venv {
                    pending.push(path);
                }
            } else if path.file_name()
                == pa_core::refinement::get_harness_state_path(Path::new("")).file_name()
            {
                let content = std::fs::read_to_string(&path).unwrap_or_default();
                assert!(
                    !content.contains("must not land"),
                    "a child harness write landed in {}",
                    path.display()
                );
            }
        }
    }
}

#[test]
fn a_refine_child_that_ends_mid_plan_fails_the_refinement() {
    let dir = tempfile::tempdir().expect("temp dir");
    let agent_dir = dir.path().join("agent");
    let session_dir = agent_dir.join("sessions");
    let mock = RefineMock::start();
    write_fixture(&agent_dir, &session_dir, &mock.url());
    let socket = dir.path().join("daemon.sock");
    let stderr_path = dir.path().join("daemon.stderr");
    let _supervisor = spawn_supervisor(&socket, &agent_dir, &stderr_path);
    let mut client = TimedClient::connect(&socket);
    let (session_id, _durable) = create_and_attach(&mut client, &session_dir);
    prompt_and_wait(&mut client, "p0", &session_id, "seed turn");

    mock.hold_plans();
    let response = refine(&mut client, "r1", &session_id);
    assert_eq!(response["success"], true, "refine failed: {response}");
    let child_id = response["data"]["rlmChildId"]
        .as_str()
        .expect("child id")
        .to_string();
    mock.wait_for_held_plan();
    client.send_command(
        "x1",
        &json!({
            "type": "cancel_rlm_child",
            "activeSessionId": session_id,
            "childId": child_id,
        }),
    );
    let failed = wait_for_event(
        &mut client,
        Duration::from_secs(30),
        "refine_failed",
        &stderr_path,
    );
    assert_eq!(
        failed["source"], "user",
        "the failure names its source: {failed}"
    );
    let error = failed["error"].as_str().unwrap_or_default();
    assert!(
        error.contains("Cancelled by user"),
        "the failure names the child's end: {error}"
    );
    mock.release_plans();
    let deadline = Instant::now() + Duration::from_secs(30);
    while !client.events.iter().any(|(event, _)| {
        event["type"] == "rlm_child_update"
            && event["child"]["id"] == json!(child_id)
            && event["child"]["error"] == "Deleted by parent orchestrator"
    }) {
        assert!(
            Instant::now() < deadline,
            "the ended refinement child never retired; stderr: {}",
            daemon_stderr(&stderr_path)
        );
        client.drain_events(100);
    }

    let response = refine(&mut client, "r2", &session_id);
    assert_eq!(response["success"], true, "refine failed: {response}");
    let complete = wait_for_event(
        &mut client,
        Duration::from_secs(30),
        "refine_complete",
        &stderr_path,
    );
    assert_eq!(complete["result"]["appliedEdits"][0]["applied"], true);
    assert_eq!(
        client
            .events
            .iter()
            .filter(|(event, _)| event["type"] == "refine_failed")
            .count(),
        1,
        "exactly one refine_failed"
    );

    let session_file = std::fs::read_dir(&session_dir)
        .expect("read session dir")
        .filter_map(std::result::Result::ok)
        .find(|entry| entry.path().extension().and_then(|ext| ext.to_str()) == Some("jsonl"))
        .expect("the parent's session file")
        .path();
    let rows: Vec<Value> = std::fs::read_to_string(&session_file)
        .expect("read session file")
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    let child_notices: Vec<&Value> = rows
        .iter()
        .filter(|row| {
            [
                pa_core::session_engine::rlm_notices::RLM_CHILD_FAILURE_CUSTOM_TYPE,
                pa_core::session_engine::rlm_notices::RLM_CHILD_TERMINAL_NOTICE_CUSTOM_TYPE,
                pa_core::session_engine::agent_messaging::AGENT_MESSAGE_CUSTOM_TYPE,
            ]
            .iter()
            .any(|kind| row["customType"] == json!(kind))
        })
        .collect();
    assert!(
        child_notices.is_empty(),
        "a child notice or a late reply reached the parent: {child_notices:?}"
    );
    let assistant_rows = rows
        .iter()
        .filter(|row| row["type"] == "message" && row["message"]["role"] == "assistant")
        .count();
    assert_eq!(assistant_rows, 1, "no extra parent turn ran: {rows:?}");
}
