//! Agent inbox e2e (stage 1): machine notices (`bash.completed`,
//! `factory.progress`) and delivered agent messages route into the
//! daemon-owned inbox instead of steering their full rows; a short
//! coalesced steering notice wakes the agent mid-batch;
//! `rlm.inbox.read()` returns the messages with their time signature,
//! drains everything, or narrows to a targeted subset (`sender`,
//! `inbox_class`, arrival window); the journal persists under the
//! session's artifact dir; and `agentInbox.enabled: false` (the kill
//! switch) restores the direct full-row steering. Everything asserts
//! transcript row order, never wall-clock caps.
//!
//! The kernel boots through the real runtime bootstrap: the daemon gets
//! a private `PRIME_AGENT_KERNEL_VENV` (never the user's shared venv),
//! so the runtime source ships from this checkout.

// 64-bit-only targets; the narrowing casts sit at bounded OS boundaries.
#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss
)]
// Fn length is a style gate, not correctness.
#![allow(clippy::too_many_lines)]
#![cfg(unix)]

#[path = "support/daemon_socket.rs"]
mod daemon_socket;

use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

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

/// The sequential mock: one scripted answer per provider request, in order.
fn spawn_mock(next: &'static AtomicUsize) -> (PathBuf, RequestBodies) {
    let bodies = RequestBodies::default();
    let url = spawn_mock_with(next, inbox_script, Arc::clone(&bodies));
    (url, bodies)
}

/// The sequential mock over one test's script function; the mock captures
/// each provider request body into `bodies` (per-mock state, so parallel
/// tests never cross-wire their pins).
fn spawn_mock_with(
    next: &'static AtomicUsize,
    script: fn(usize) -> Vec<String>,
    bodies: RequestBodies,
) -> PathBuf {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock");
    let url = format!(
        "http://127.0.0.1:{}/v1",
        listener.local_addr().unwrap().port()
    );
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            let bodies = Arc::clone(&bodies);
            std::thread::spawn(move || {
                let _ = serve(stream, next, script, &bodies);
            });
        }
    });
    PathBuf::from(url)
}

fn chunk(delta: &Value, finish_reason: Option<&str>) -> String {
    json!({
        "id": "chatcmpl-inbox",
        "object": "chat.completion.chunk",
        "created": 1_750_000_000,
        "model": "mock-1",
        "choices": [{"index": 0, "delta": delta, "finish_reason": finish_reason}],
    })
    .to_string()
}

fn python_cell(code: &str) -> Value {
    json!({
        "name": "python_repl",
        "arguments": serde_json::to_string(&json!({ "code": code })).unwrap(),
    })
}

/// One mock's captured provider request bodies, keyed by its scripted
/// index: the wake request's last user message is the delivered notice
/// row's own model-visible text (the byte-identical delivery pin). The
/// capture is per-mock state — the binary's tests run in parallel over
/// their own mocks, so a shared capture would cross-wire one test's
/// pin against another test's provider request.
type RequestBodies = Arc<Mutex<Vec<(usize, Value)>>>;

/// The captured provider request body for `request` (its scripted index).
fn captured_request_body(bodies: &RequestBodies, request: usize) -> Value {
    let bodies = bodies.lock().expect("request bodies lock");
    let (_, body) = bodies
        .iter()
        .find(|(index, _)| *index == request)
        .expect("the wake request reached the mock");
    body.clone()
}

/// The body's last user-role message text: the provider request carries
/// the delivered row's user-role view, so this is exactly the
/// model-visible prompt the notice's wake request sends.
fn last_user_text(body: &Value) -> String {
    let last = body
        .get("messages")
        .and_then(Value::as_array)
        .expect("messages array in the request body")
        .iter()
        .rev()
        .find(|message| message.get("role").and_then(Value::as_str) == Some("user"))
        .expect("a user message in the request body");
    match last.get("content").expect("content on the user message") {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|block| block.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        other => panic!("unexpected user content shape: {other}"),
    }
}

/// The readiness gates the mock's `@hold:<name>` directive waits on:
/// the test opens a gate only after the worker reported the arrival row
/// queued (`get_queue`), so the cell under test starts against
/// OBSERVABLE readiness — never a wall-clock sleep racing the arrivals.
static HOLD_GATES: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn open_gate(name: &str) {
    HOLD_GATES
        .lock()
        .expect("hold gates lock")
        .push(name.to_string());
}

fn gate_open(name: &str) -> bool {
    HOLD_GATES
        .lock()
        .expect("hold gates lock")
        .iter()
        .any(|open| open == name)
}

fn serve(
    mut stream: TcpStream,
    next: &AtomicUsize,
    script: fn(usize) -> Vec<String>,
    bodies: &RequestBodies,
) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            return Ok(());
        }
        if line == "\r\n" {
            break;
        }
        let lower = line.to_ascii_lowercase();
        if let Some(value) = lower.strip_prefix("content-length:") {
            content_length = value.trim().parse().unwrap_or_default();
        }
    }
    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        reader.read_exact(&mut body)?;
    }
    // The index and its captured body publish under one lock: a test that
    // saw the request count reach an index finds that index's body.
    let request = {
        let mut bodies = bodies.lock().expect("request bodies lock");
        let request = next.fetch_add(1, Ordering::SeqCst);
        if let Ok(captured) = serde_json::from_slice::<Value>(&body) {
            bodies.push((request, captured));
        }
        request
    };
    let data = script(request);
    let mut payload = String::new();
    for data in data {
        // `@sleep:<ms>`: hold the model call open first. A busy window with
        // no cell running is where the inbox coalesces its wake rows (a
        // running cell is woken by each arrival instead).
        if let Some(ms) = data.strip_prefix("@sleep:") {
            std::thread::sleep(Duration::from_millis(ms.parse().unwrap_or_default()));
            continue;
        }
        // `@hold:<name>`: hold the model call open until the test opens
        // the gate — the readiness barrier's mock half. The test opens it
        // only once the worker reported the arrival row queued, so the
        // cell that follows always starts with the batch already parked.
        if let Some(name) = data.strip_prefix("@hold:") {
            let deadline = std::time::Instant::now() + Duration::from_secs(120);
            while !gate_open(name) {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the readiness gate {name} never opened"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
            continue;
        }
        write!(payload, "data: {data}\n\n").expect("write to String");
    }
    payload.push_str("data: [DONE]\n\n");
    stream.write_all(
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{payload}"
        )
        .as_bytes(),
    )
}

/// The stage-1 script: the inbox turn (start three detached handles, count
/// mid-turn, read and drain), its settle, the notice's wake, then the
/// kill-switch turn and ITS full-row wake. Three failed commands make a
/// row that only counts them, so the read (not the delivery) consumes
/// them.
fn inbox_script(request: usize) -> Vec<String> {
    match request {
        0 => [
            chunk(
                &json!({
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [{
                        "index": 0,
                        "id": "call-inbox-1",
                        "type": "function",
                        "function": python_cell(
                            "from rlm import bash\nh1 = bash('sleep 2; echo INBOX_E2E_ONE; exit 1')\nh2 = bash('sleep 3; echo INBOX_E2E_TWO; exit 1')\nh3 = bash('sleep 3; echo INBOX_E2E_THREE; exit 1')\nprint('three handles started')"
                        )
                    }]
                }),
                None,
            ),
            chunk(&json!({}), Some("tool_calls")),
        ].to_vec(),
        // The arrivals' window: the three detached commands finish while this
        // model call is held open behind the readiness gate (a busy
        // window with no cell running, so the notices coalesce into ONE
        // queued wake). The count cell that follows runs with the batch
        // already parked: under the level wake contract it answers its own
        // tool result (the settle window lets a quick result win), and
        // the queued notice never cuts the turn — it steers the wake
        // request after the model's own final answer.
        1 => [
            "@hold:coalesce-arrivals".to_string(),
            chunk(
                &json!({
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [{
                        "index": 0,
                        "id": "call-inbox-2",
                        "type": "function",
                        "function": python_cell(
                            "from rlm import inbox\nc = await inbox.count()\nprint((c.count, c.oldest_arrived_at_ms > 0, dict(c.classes)))"
                        )
                    }]
                }),
                None,
            ),
            chunk(&json!({}), Some("tool_calls")),
        ].to_vec(),
        // The turn's own final answer: the queued arrival row is a
        // background wake (bash-done only, no agent message), so it never
        // cuts the run at the count's tool boundary — the model finishes
        // its turn on its own and the row delivers at its natural end.
        2 => [
            chunk(
                &json!({"role": "assistant", "content": "counted the arrivals, my turn ends on its own"}),
                None,
            ),
            chunk(&json!({}), Some("stop")),
        ].to_vec(),
        // The coalesced arrival delivered at the turn's natural end, so
        // this request IS the wake: its prompt is the short notice row.
        // The woken turn reads the inbox: the read cell runs with an empty
        // lane (the level is false) and completes its own tool result.
        3 => [
            chunk(
                &json!({
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [{
                        "index": 0,
                        "id": "call-inbox-3",
                        "type": "function",
                        "function": python_cell(
                            "from rlm import inbox\nmsgs = await inbox.read()\nafter = await inbox.count()\nheader = msgs[0].text.splitlines()[0]\nprint((len(msgs), msgs[0].inbox_class, header, msgs[0].arrived_at_ms > 0, after.count, dict(after.classes)))"
                        )
                    }]
                }),
                None,
            ),
            chunk(&json!({}), Some("tool_calls")),
        ].to_vec(),
        4 => [
            chunk(
                &json!({"role": "assistant", "content": "woken by the inbox notice"}),
                None,
            ),
            chunk(&json!({}), Some("stop")),
        ].to_vec(),
        5 => [
            chunk(
                &json!({
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [{
                        "index": 0,
                        "id": "call-inbox-4",
                        "type": "function",
                        "function": python_cell(
                            "from rlm import bash\nh3 = bash('sleep 2; echo INBOX_E2E_LEGACY')\nprint('legacy handle started')"
                        )
                    }]
                }),
                None,
            ),
            chunk(&json!({}), Some("tool_calls")),
        ].to_vec(),
        6 => [
            chunk(
                &json!({"role": "assistant", "content": "legacy turn complete"}),
                None,
            ),
            chunk(&json!({}), Some("stop")),
        ].to_vec(),
        _ => [
            chunk(
                &json!({"role": "assistant", "content": "woken by the legacy notice"}),
                None,
            ),
            chunk(&json!({}), Some("stop")),
        ].to_vec(),
    }
}

/// The scripted sequence for the drain-run test: the cell starts one
/// detached handle; the next cell waits PAST its completion (the arrival
/// notice queues behind the busy run) and then reads the inbox itself —
/// the drain seam must withdraw the queued row, so the model answers
/// the read's tool result (request 2) with no stale notice wake in
/// between. Any fourth request is an unexpected wake.
fn drain_run_script(request: usize) -> Vec<String> {
    match request {
        0 => [
            chunk(
                &json!({
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [{
                        "index": 0,
                        "id": "call-drain-1",
                        "type": "function",
                        "function": python_cell(
                            "from rlm import bash\nh1 = bash('sleep 2; echo DRAIN_E2E_ONE')\nprint('handle started')"
                        )
                    }]
                }),
                None,
            ),
            chunk(&json!({}), Some("tool_calls")),
        ].to_vec(),
        // The arrivals' window: the detached completion (~2s) lands while
        // this model call is held open behind the readiness gate, parking
        // its notice behind the busy run. The read cell that follows runs
        // with the batch already parked and answers its own tool result
        // (the settle window lets the quick read win): the drain seam then
        // sweeps the queued row inside the read's own host handler, so the
        // model answers the read's tool result and no stale notice ever
        // delivers.
        1 => [
            "@hold:drain-arrivals".to_string(),
            chunk(
                &json!({
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [{
                        "index": 0,
                        "id": "call-drain-2",
                        "type": "function",
                        "function": python_cell(
                            "from rlm import inbox\nmsgs = await inbox.read()\nprint(('drained', len(msgs)))"
                        )
                    }]
                }),
                None,
            ),
            chunk(&json!({}), Some("tool_calls")),
        ].to_vec(),
        2 => [
            chunk(
                &json!({"role": "assistant", "content": "continued after the read"}),
                None,
            ),
            chunk(&json!({}), Some("stop")),
        ].to_vec(),
        _ => [
            chunk(
                &json!({"role": "assistant", "content": "unexpected extra request"}),
                None,
            ),
            chunk(&json!({}), Some("stop")),
        ].to_vec(),
    }
}

/// The agent-message script: a busy turn waits while the inbox fills (one
/// delivered agent message plus one detached completion), the woken turn
/// reads the shell output by class and drains the rest, then the kill-switch
/// delivery steers its full row.
fn agent_message_script(request: usize) -> Vec<String> {
    match request {
        0 => [
            chunk(
                &json!({
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [{
                        "index": 0,
                        "id": "call-am-1",
                        "type": "function",
                        "function": python_cell(
                            "from rlm import bash\nh = bash('sleep 1; echo AM_E2E_BASH; exit 1')\nh2 = bash('sleep 1; echo AM_E2E_BASH_TWO; exit 1')\nprint('AM_E2E_BASH_STARTED')"
                        )
                    }]
                }),
                None,
            ),
            chunk(&json!({}), Some("tool_calls")),
        ].to_vec(),
        1 => [
            chunk(
                &json!({
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [{
                        "index": 0,
                        "id": "call-am-1b",
                        "type": "function",
                        "function": python_cell(
                            "from rlm import inbox\nimport asyncio\nfor _ in range(80):\n    c = await inbox.count()\n    if c.count >= 3:\n        break\n    await asyncio.sleep(0.25)\nprint(('AM_E2E_BUSY', c.count, tuple(sorted(c.classes))))"
                        )
                    }]
                }),
                None,
            ),
            chunk(&json!({}), Some("tool_calls")),
        ].to_vec(),
        2 => [
            chunk(
                &json!({
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [{
                        "index": 0,
                        "id": "call-am-2",
                        "type": "function",
                        "function": python_cell(
                            "from rlm import inbox\nshell = await inbox.read(inbox_class='bash-done')\nmid = await inbox.count()\nmsgs = await inbox.read()\nafter = await inbox.count()\nm = msgs[0]\nprint(('AM_E2E_READ', len(shell), shell[0].inbox_class, 'AM_E2E_BASH' in shell[0].text, len(msgs), m.inbox_class, len(m.sender or '') > 0, 'AGENT_MESSAGE_BODY_MARKER' in m.text))\nprint(('AM_E2E_MID_OK', mid.count >= 1, 'agent-message' in mid.classes, after.count in (0, 1)))"
                        )
                    }]
                }),
                None,
            ),
            chunk(&json!({}), Some("tool_calls")),
        ].to_vec(),
        3 => [
            chunk(
                &json!({"role": "assistant", "content": "woken by the agent-message notice"}),
                None,
            ),
            chunk(&json!({}), Some("stop")),
        ].to_vec(),
        _ => [
            chunk(
                &json!({"role": "assistant", "content": "woken by the legacy agent message"}),
                None,
            ),
            chunk(&json!({}), Some("stop")),
        ].to_vec(),
    }
}
struct Client {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
}

impl Client {
    fn connect(socket: &Path) -> Client {
        let stream = UnixStream::connect(socket).expect("connect");
        let writer = stream.try_clone().expect("clone");
        let mut client = Client {
            reader: BufReader::new(stream),
            writer,
        };
        let hello = client.read_line();
        assert_eq!(hello["type"], "daemon_hello");
        client
    }

    fn read_line(&mut self) -> Value {
        let mut line = String::new();
        let deadline = Instant::now() + Duration::from_secs(240);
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

    fn request(&mut self, id: &str, command: &Value) -> Value {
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
        let deadline = Instant::now() + Duration::from_secs(240);
        loop {
            assert!(Instant::now() < deadline, "no response for id {id}");
            let line = self.read_line();
            if line.get("id").and_then(Value::as_str) == Some(id) {
                return line;
            }
        }
    }

    fn messages(&mut self, active_session_id: &str) -> Value {
        let response = self.request(
            "gm",
            &json!({ "type": "get_messages", "activeSessionId": active_session_id }),
        );
        assert_eq!(response["success"], true, "get_messages failed: {response}");
        response["data"].clone()
    }

    fn transcript(&mut self, active_session_id: &str) -> String {
        serde_json::to_string(&self.messages(active_session_id)).expect("messages json")
    }
}

/// One transcript row's user-visible text: message rows join their text
/// blocks, custom rows carry their content field.
fn row_text(row: &Value) -> String {
    if row.get("role").and_then(Value::as_str) == Some("custom") {
        return row
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
    }
    row.get("content")
        .and_then(Value::as_array)
        .map(|blocks| {
            blocks
                .iter()
                .filter_map(|block| block.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

/// The transcript's delivered rows (steering rows and custom rows), with
/// tool results excluded.
fn delivered_rows(messages: &Value) -> Vec<(String, Value)> {
    messages
        .get("messages")
        .and_then(Value::as_array)
        .expect("messages array")
        .iter()
        .map(|row| (row_text(row), row.clone()))
        .filter(|(_, row)| row.get("role").and_then(Value::as_str) != Some("tool_result"))
        .collect()
}

/// The session's durable inbox journal: the daemon resolves the
/// per-session artifact dir off the session file's grandparent
/// (`session_artifact_dir_for_log`), so the journal sits at
/// `session-artifacts/<session id>/inbox.jsonl` beside the session dir.
fn inbox_journal_path(sessions: &Path) -> Option<PathBuf> {
    let session_file = sessions
        .read_dir()
        .ok()?
        .filter_map(std::result::Result::ok)
        .map(|entry| entry.path())
        .find(|path| path.extension().is_some_and(|ext| ext == "jsonl"))?;
    let session_id = session_file.file_stem()?.to_string_lossy().to_string();
    Some(
        session_file
            .parent()?
            .parent()?
            .join("session-artifacts")
            .join(session_id)
            .join("inbox.jsonl"),
    )
}

fn wait_until<T>(deadline: Duration, mut probe: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + deadline;
    loop {
        if let Some(value) = probe() {
            return value;
        }
        assert!(Instant::now() < deadline, "condition never became true");
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[allow(clippy::zombie_processes)]
fn spawn_daemon(socket: &Path, agent_dir: &Path, kernel_venv: &Path) -> Daemon {
    std::fs::create_dir_all(agent_dir).expect("agent dir");
    let mut command = Command::new(env!("CARGO_BIN_EXE_pa-daemon"));
    command
        .arg("supervisor")
        .arg("--socket")
        .arg(socket)
        .arg("--agent-dir")
        .arg(agent_dir)
        .env_remove("PRIME_API_KEY")
        .env("PRIME_AGENT_CODING_AGENT_DIR", agent_dir)
        // The session kernel boots through the real runtime bootstrap out
        // of this checkout, into a private venv (never the shared one).
        .env("PRIME_AGENT_KERNEL_VENV", kernel_venv)
        // A supervisor killed at teardown must not leak its session workers.
        .env(
            pa_daemon::worker::WORKER_SUPERVISOR_LOST_EXIT_MS_ENV,
            "20000",
        );
    let child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn pa-daemon supervisor");
    daemon_socket::wait_until_listening(socket, Duration::from_secs(15));
    Daemon {
        child,
        socket: socket.to_path_buf(),
    }
}

#[test]
fn machine_notices_inbox_coalesce_and_the_kill_switch_restores_steering() {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let root = tempfile::TempDir::new().expect("temp dir");
    let dir = root.path().to_path_buf();
    let agent_dir = dir.join("agent");
    std::fs::create_dir_all(&agent_dir).expect("agent dir");
    let socket = dir.join("daemon.sock");
    let kernel_venv = dir.join("kernel-venv");
    let (url, bodies) = spawn_mock(&NEXT);
    std::fs::write(
        agent_dir.join("models.json"),
        json!({
            "providers": {
                "prime-inference": {
                    "api": "openai-completions",
                    "baseUrl": url.to_string_lossy(),
                    "apiKey": "sk-inbox",
                    "models": [
                        {
                            "id": "mock-1",
                            "name": "Mock 1",
                            "api": "openai-completions",
                            "contextWindow": 128_000,
                            "maxTokens": 4096
                        }
                    ]
                }
            }
        })
        .to_string(),
    )
    .expect("write models.json");

    let supervisor = spawn_daemon(&socket, &agent_dir, &kernel_venv);
    let mut client = Client::connect(&socket);
    let sessions = agent_dir.join("sessions");
    std::fs::create_dir_all(&sessions).expect("sessions dir");
    let created = client.request(
        "c1",
        &json!({
            "type": "create",
            "name": "agent-inbox-lane",
            "config": {
                "cwd": dir.to_string_lossy(),
                "sessionDir": sessions.to_string_lossy(),
                "provider": "prime-inference",
                "model": "mock-1",
            },
        }),
    );
    assert_eq!(created["success"], true, "create failed: {created}");
    let active_id = created["data"]["id"]
        .as_str()
        .or_else(|| created["data"]["activeSessionId"].as_str())
        .expect("active session id")
        .to_string();

    // THE INBOX TURN: three detached commands start; all finish inside the
    // same busy turn, so their notices land in the inbox while the session
    // is busy. The turn runs on its own connection while the barrier
    // waits for the coalesced row to park: the gate opens only on the
    // worker's own queue report (observable readiness), and the count
    // cell starts only then.
    let turn_session = active_id.clone();
    let turn = {
        std::thread::spawn(move || {
            let turn = client.request(
                "p1",
                &json!({
                    "type": "prompt_and_wait",
                    "activeSessionId": turn_session,
                    "message": "run the three detached commands, count, read, and finish",
                }),
            );
            (turn, client)
        })
    };
    let mut barrier_client = Client::connect(&socket);
    let _parked = wait_until(Duration::from_secs(120), || {
        let queue = barrier_client.request(
            "q1",
            &json!({ "type": "get_queue", "activeSessionId": active_id.as_str() }),
        );
        queue["data"]["steering"]
            .as_array()
            .is_some_and(|rows| {
                rows.iter().any(|row| {
                    row.as_str()
                        .is_some_and(|text| text.contains("3 new bash-done messages"))
                })
            })
            .then_some(true)
    });
    open_gate("coalesce-arrivals");
    let (turn, client) = turn.join().expect("the turn thread lives");
    let mut client = client;
    assert_eq!(turn["success"], true, "inbox turn failed: {turn}");
    // The turn ran to the model's own final answer (the parked arrivals
    // never cut it), and the coalesced notice row delivered at the turn's
    // natural end, steering the wake request that follows.
    let _settled_cut = wait_until(Duration::from_secs(120), || {
        let messages = client.transcript(&active_id);
        messages
            .contains("3 new bash-done messages")
            .then_some(messages)
    });
    // The count cell answered its own tool result mid-turn: the parked
    // arrivals were already queued, and the settle window let the quick
    // count win (the level wake never backgrounds a cell that is about
    // to answer).
    let after_count_turn = client.transcript(&active_id);
    assert!(
        after_count_turn.contains("(3, True, {'bash-done': 3})"),
        "the mid-turn count saw all three arrivals in the inbox: {after_count_turn}"
    );
    assert!(
        !after_count_turn.contains("auto-backgrounded"),
        "the count answered inline; no cell ever detached behind the parked arrivals: {after_count_turn}"
    );

    // The woken turn's reply: the read completed behind the delivered
    // notice — no full async_bash_completion custom row ever steers.
    let _settled = wait_until(Duration::from_secs(120), || {
        let messages = client.transcript(&active_id);
        (messages.contains("woken by the inbox notice")).then_some(messages)
    });
    let after_woken = client.transcript(&active_id);
    assert!(
        after_woken.contains(r#"kind=\"bash_completed\" pid=\""#),
        "the read returned the notice text: {after_woken}"
    );
    assert!(
        after_woken.contains(r#"(3, 'bash-done', '<harness_notice kind=\"bash_completed\" pid=\""#)
            && after_woken.contains(r#"exit_code=\"1\">', True, 0, {})"#),
        "the read drained all three messages (count 0 after): {after_woken}"
    );
    let rows = client.messages(&active_id);
    let delivered = delivered_rows(&rows);
    let notice_at = delivered
        .iter()
        .position(|(text, _)| {
            text.starts_with("<harness_notice kind=\"inbox\" ")
                && text.contains("3 new bash-done messages")
        })
        .unwrap_or_else(|| panic!("the coalesced short notice never steered: {delivered:?}"));
    // The turn's own answer settled BEFORE the notice row delivered: the
    // row is a background wake, so it never cut the running turn.
    let own_answer_at = delivered
        .iter()
        .position(|(text, _)| text == "counted the arrivals, my turn ends on its own")
        .unwrap_or_else(|| panic!("the turn's own final answer missing: {delivered:?}"));
    assert!(
        own_answer_at < notice_at,
        "the turn's own answer must precede the wake row's delivery: {delivered:?}"
    );
    let notice_text = delivered[notice_at].0.clone();
    assert!(
        notice_text.contains("rlm.inbox.read()"),
        "the notice teaches the read API: {notice_text}"
    );
    // THE ROW-SHAPE PIN (the real admission -> delivery -> transcript
    // path): the delivered notice row is the inbox system's attributed
    // custom row, never typed user input.
    let notice_row = &delivered[notice_at].1;
    assert_eq!(
        notice_row["role"], "custom",
        "the delivered notice row's role: {notice_row}"
    );
    assert_eq!(
        notice_row["customType"], "inbox_notice",
        "the delivered notice row's customType: {notice_row}"
    );
    assert_eq!(
        notice_row["display"], true,
        "the delivered notice row stays displayed: {notice_row}"
    );
    assert_eq!(
        notice_row["details"]["sender"], "Agent inbox",
        "the delivered notice row's sender identity: {notice_row}"
    );
    assert_eq!(
        notice_row["details"]["class"], "arrival",
        "the arrival notice row's class word: {notice_row}"
    );
    // THE MODEL-VISIBLE PIN (byte-identical): the wake request's last
    // user message — the provider view of the injected row — equals the
    // delivered notice text exactly, so the row's typing change never
    // touched what the model reads.
    let wake_body = captured_request_body(&bodies, 3);
    assert_eq!(
        last_user_text(&wake_body),
        notice_text,
        "the wake request's model-visible prompt equals the notice text"
    );
    let woken_at = delivered
        .iter()
        .position(|(text, _)| text == "woken by the inbox notice")
        .unwrap_or_else(|| panic!("the woken reply never landed: {delivered:?}"));
    assert!(
        notice_at < woken_at,
        "the notice steers before the reply it woke: {notice_text}"
    );
    let full_rows = delivered
        .iter()
        .filter(|(_, row)| {
            row.get("customType").and_then(Value::as_str) == Some("async_bash_completion")
        })
        .count();
    assert_eq!(
        full_rows, 0,
        "no full notice row steers while the inbox is enabled: {delivered:?}"
    );
    // The durable journal under the session's artifact dir: the message
    // record plus the read's drain marker (persistence across a restart
    // replays the unread set).
    let session_file = sessions
        .read_dir()
        .expect("sessions dir readable")
        .filter_map(std::result::Result::ok)
        .map(|entry| entry.path())
        .find(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
        .expect("the session file landed in the configured session dir");
    let session_id = session_file
        .file_stem()
        .expect("session file stem")
        .to_string_lossy()
        .to_string();
    // The daemon resolves the per-session artifact dir off the session
    // file's grandparent (`session_artifact_dir_for_log`).
    let inbox_journal = session_file
        .parent()
        .and_then(Path::parent)
        .expect("session file grandparent")
        .join("session-artifacts")
        .join(&session_id)
        .join("inbox.jsonl");
    let journal = std::fs::read_to_string(&inbox_journal)
        .unwrap_or_else(|error| panic!("read {}: {error}", inbox_journal.display()));
    assert!(
        journal.contains("INBOX_E2E_ONE")
            && journal.contains("INBOX_E2E_TWO")
            && journal.contains("INBOX_E2E_THREE"),
        "the journal holds the three message records: {journal}"
    );
    assert!(
        journal.contains("\"kind\":\"drained\""),
        "the read appended its drain marker: {journal}"
    );

    // THE KILL SWITCH: `agentInbox.enabled: false` restores the direct
    // full-row steering for the next arrival.
    std::fs::write(
        agent_dir.join("settings.json"),
        json!({ "agentInbox": { "enabled": false } }).to_string(),
    )
    .expect("write the kill-switch settings");
    let legacy_turn = client.request(
        "p2",
        &json!({
            "type": "prompt_and_wait",
            "activeSessionId": active_id,
            "message": "start the legacy detached command and finish",
        }),
    );
    assert_eq!(
        legacy_turn["success"], true,
        "legacy turn failed: {legacy_turn}"
    );
    let _legacy_settled = wait_until(Duration::from_secs(120), || {
        let messages = client.transcript(&active_id);
        (messages.contains("woken by the legacy notice")).then_some(messages)
    });
    let rows = client.messages(&active_id);
    let delivered = delivered_rows(&rows);
    let full_row_at = delivered
        .iter()
        .position(|(text, row)| {
            row.get("customType").and_then(Value::as_str) == Some("async_bash_completion")
                && text.contains("kind=\"bash_completed\" pid=\"")
                && text.contains("INBOX_E2E_LEGACY")
        })
        .unwrap_or_else(|| {
            panic!("the kill switch never restored the full notice row: {delivered:?}")
        });
    let legacy_settle_at = delivered
        .iter()
        .position(|(text, _)| text == "legacy turn complete")
        .unwrap_or_else(|| panic!("the legacy turn's settle row missing: {delivered:?}"));
    assert!(
        full_row_at > legacy_settle_at,
        "the full notice row steers after the legacy turn: {}",
        delivered[full_row_at].0
    );
    let journal = std::fs::read_to_string(&inbox_journal)
        .unwrap_or_else(|error| panic!("re-read {}: {error}", inbox_journal.display()));
    assert!(
        !journal.contains("INBOX_E2E_LEGACY"),
        "the disabled inbox never journals the legacy arrival: {journal}"
    );

    // Teardown: stop the session through the live supervisor so the
    // worker (and its kernel + sleepers) do not leak past the test.
    client.request(
        "k1",
        &json!({ "type": "kill", "activeSessionId": active_id }),
    );
    drop(client);
    drop(supervisor);
}

/// THE DRAIN-SEAM PIN (level-wake contract): a cell that waits past a
/// bash completion backgrounds at once on the parked arrival (pending
/// wakeable input), so the read runs in the BACKGROUND — and the drain
/// seam still withdraws the queued bash-done row inside the read's own
/// host handler: the withdrawn row never delivers, and the read's own
/// [cell-done] notice is the only wake that follows. No stale notice
/// ever delivers.
#[test]
fn a_read_that_drains_the_inbox_continues_the_run_and_never_wakes_a_stale_notice() {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let root = tempfile::TempDir::new().expect("temp dir");
    let dir = root.path().to_path_buf();
    let agent_dir = dir.join("agent");
    std::fs::create_dir_all(&agent_dir).expect("agent dir");
    let socket = dir.join("daemon.sock");
    let kernel_venv = dir.join("kernel-venv");
    let url = spawn_mock_with(&NEXT, drain_run_script, RequestBodies::default());
    std::fs::write(
        agent_dir.join("models.json"),
        json!({
            "providers": {
                "prime-inference": {
                    "api": "openai-completions",
                    "baseUrl": url.to_string_lossy(),
                    "apiKey": "sk-inbox",
                    "models": [
                        {
                            "id": "mock-1",
                            "name": "Mock 1",
                            "api": "openai-completions",
                            "contextWindow": 128_000,
                            "maxTokens": 4096
                        }
                    ]
                }
            }
        })
        .to_string(),
    )
    .expect("write models.json");

    let supervisor = spawn_daemon(&socket, &agent_dir, &kernel_venv);
    let mut client = Client::connect(&socket);
    let sessions = agent_dir.join("sessions");
    std::fs::create_dir_all(&sessions).expect("sessions dir");
    let created = client.request(
        "c1",
        &json!({
            "type": "create",
            "name": "inbox-drain-lane",
            "config": {
                "cwd": dir.to_string_lossy(),
                "sessionDir": sessions.to_string_lossy(),
                "provider": "prime-inference",
                "model": "mock-1",
            },
        }),
    );
    assert_eq!(created["success"], true, "create failed: {created}");
    let active_id = created["data"]["id"]
        .as_str()
        .or_else(|| created["data"]["activeSessionId"].as_str())
        .expect("active session id")
        .to_string();

    // ONE run: start the handle; the next cell waits past its completion
    // (the arrival notice queues behind the busy run) and reads the
    // inbox itself. The turn runs on its own connection while the
    // barrier waits for the parked row: the gate opens only on the
    // worker's own queue report (observable readiness), and the read
    // cell starts only then. The read's tool result must get its
    // follow-up request — the drain seam swept the queued row first.
    let turn_session = active_id.clone();
    let turn = {
        std::thread::spawn(move || {
            let turn = client.request(
                "p1",
                &json!({
                    "type": "prompt_and_wait",
                    "activeSessionId": turn_session,
                    "message": "start the handle, wait past its completion, read the inbox, then continue",
                }),
            );
            (turn, client)
        })
    };
    let mut barrier_client = Client::connect(&socket);
    let _parked = wait_until(Duration::from_secs(120), || {
        let queue = barrier_client.request(
            "q1",
            &json!({ "type": "get_queue", "activeSessionId": active_id.as_str() }),
        );
        queue["data"]["steering"]
            .as_array()
            .is_some_and(|rows| {
                rows.iter()
                    .any(|row| row.as_str().is_some_and(|text| text.contains("bash-done")))
            })
            .then_some(true)
    });
    open_gate("drain-arrivals");
    let (turn, client) = turn.join().expect("the turn thread lives");
    let mut client = client;
    assert_eq!(turn["success"], true, "the drain turn failed: {turn}");
    let settled = wait_until(Duration::from_secs(120), || {
        let messages = client.transcript(&active_id);
        (messages.contains("continued after the read")).then_some(messages)
    });
    // THE DRAIN-SEAM PIN: the read answered its own tool result — the
    // settle window let the quick read win over the parked arrival, and
    // the drain seam swept the queued row inside the read's own host
    // handler, so the run continued with its tool result answered.
    assert!(
        settled.contains("('drained', 1)"),
        "the read drained the completion's message: {settled}"
    );
    assert!(
        !settled.contains("auto-backgrounded"),
        "the read answered inline; no cell ever detached behind the parked arrival: {settled}"
    );
    assert_eq!(
        NEXT.load(Ordering::SeqCst),
        3,
        "exactly the three scripted requests: start, wait-and-read, continue — no stale wake"
    );
    // NO STALE NOTICE DELIVERS: the queued arrival row withdrew at the
    // drain; neither its custom shape nor its user-role ghost appears.
    let rows = client.messages(&active_id);
    let delivered = delivered_rows(&rows);
    let stale = delivered
        .iter()
        .filter(|(text, row)| {
            row.get("customType").and_then(Value::as_str) == Some("inbox_notice")
                || text.starts_with("<harness_notice kind=\"inbox\" ")
        })
        .count();
    assert_eq!(
        stale, 0,
        "no inbox notice row (custom or user-typed) ever delivered: {delivered:?}"
    );

    // Teardown: stop the session through the live supervisor so the
    // worker (and its kernel + sleeper) do not leak past the test.
    client.request(
        "k1",
        &json!({ "type": "kill", "activeSessionId": active_id }),
    );
    drop(client);
    drop(supervisor);
}

/// The stage-1 agent-message coverage: a delivered agent message routes
/// into the inbox (class `agent-message`, its sender label, the rendered
/// `[agent-message from ...]` prompt as record text), ONE coalesced short
/// notice steers instead of the full row, the targeted read takes the
/// shell output by class and then drains the message, the journal keeps
/// both records, and `agentInbox.enabled: false` restores the direct
/// full-row steering for the next delivery.
#[test]
fn agent_messages_route_into_the_inbox_and_targeted_reads_pull_them_back() {
    static NEXT_AM: AtomicUsize = AtomicUsize::new(0);
    let root = tempfile::TempDir::new().expect("temp dir");
    let dir = root.path().to_path_buf();
    let agent_dir = dir.join("agent");
    std::fs::create_dir_all(&agent_dir).expect("agent dir");
    let socket = dir.join("daemon.sock");
    let kernel_venv = dir.join("kernel-venv");
    let url = spawn_mock_with(&NEXT_AM, agent_message_script, RequestBodies::default());
    std::fs::write(
        agent_dir.join("models.json"),
        json!({
            "providers": {
                "prime-inference": {
                    "api": "openai-completions",
                    "baseUrl": url.to_string_lossy(),
                    "apiKey": "sk-inbox-am",
                    "models": [
                        {
                            "id": "mock-1",
                            "name": "Mock 1",
                            "api": "openai-completions",
                            "contextWindow": 128_000,
                            "maxTokens": 4096
                        }
                    ]
                }
            }
        })
        .to_string(),
    )
    .expect("write models.json");

    let supervisor = spawn_daemon(&socket, &agent_dir, &kernel_venv);
    let mut client = Client::connect(&socket);
    let sessions = agent_dir.join("sessions");
    std::fs::create_dir_all(&sessions).expect("sessions dir");
    let created = client.request(
        "c1",
        &json!({
            "type": "create",
            "name": "agent-inbox-messages",
            "config": {
                "cwd": dir.to_string_lossy(),
                "sessionDir": sessions.to_string_lossy(),
                "provider": "prime-inference",
                "model": "mock-1",
            },
        }),
    );
    assert_eq!(created["success"], true, "create failed: {created}");
    let active_id = created["data"]["id"]
        .as_str()
        .or_else(|| created["data"]["activeSessionId"].as_str())
        .expect("active session id")
        .to_string();

    // THE BUSY WINDOW: the turn holds until a delivered agent message and
    // two failed detached commands wait in the inbox (three items the row
    // only counts, so the reads below, not the delivery, consume them).
    let accepted = client.request(
        "p1",
        &json!({
            "type": "prompt",
            "activeSessionId": active_id,
            "message": "hold the turn while the inbox fills",
        }),
    );
    assert_eq!(accepted["success"], true, "prompt failed: {accepted}");
    // The first provider request was served: the turn is running, so the
    // delivery below is a busy-window arrival.
    wait_until(Duration::from_secs(60), || {
        (NEXT_AM.load(Ordering::SeqCst) >= 1).then_some(())
    });
    // The batch's order contract: the delivery must EXTEND the detached
    // command's waiting batch, never start a second one. The durable
    // journal is the observable arrival — wait for the completion's
    // record instead of a fixed delay, which a cold first cell can
    // outlast (an early delivery would deliver alone at the cell
    // boundary and split the batch into two notices).
    wait_until(Duration::from_secs(120), || {
        let journal =
            inbox_journal_path(&sessions).and_then(|path| std::fs::read_to_string(path).ok())?;
        (journal.matches("\"class\":\"bash-done\"").count() >= 2).then_some(journal)
    });
    let delivered = client.request(
        "m1",
        &json!({
            "type": "send_message",
            "targetActiveSessionId": active_id,
            "message": "AGENT_MESSAGE_BODY_MARKER from the peer",
            "deliveryMode": "steer",
        }),
    );
    assert_eq!(
        delivered["success"], true,
        "send_message failed: {delivered}"
    );
    assert_eq!(
        delivered["data"]["deliveryStatus"], "queued",
        "a busy-window delivery reports queued: {delivered}"
    );

    // THE WOKEN TURN: ONE coalesced short notice steers (never the full
    // `[agent-message from ...]` row), the notice teaches the read, and
    // the read output proves the class filter and the drain.
    let _settled = wait_until(Duration::from_secs(120), || {
        let transcript = client.transcript(&active_id);
        (transcript.contains("woken by the agent-message notice")).then_some(transcript)
    });
    let transcript = client.transcript(&active_id);
    // The busy-wait cell's own print races the wake that interrupts it
    // (the notice can land during its sleep, backgrounding the cell
    // before the print), so the mid-turn witness is the read turn's own
    // count between the two reads — verified in the script, where the
    // count's invariant is checkable without racing: the waiting set
    // still held the agent message after the class-filtered read, and
    // the full read drained the store (tolerating the backgrounded
    // cell's own late completion).
    assert!(
        transcript.contains("('AM_E2E_MID_OK', True, True, True)"),
        "the mid-turn count still saw the waiting message between the reads: {transcript}"
    );
    // The read tuple's deterministic fields: the class filter took the
    // one shell output, and the drained message is the labeled agent
    // mail. The middle counts (waiting at the mid count, messages the
    // full read returned) and the post-read remainder vary with the
    // backgrounded busy-wait cell's completion landing inside the read
    // window, so only the invariant prefix and suffix are pinned; the
    // drain's tolerance for that late cell-done lives in MID_OK's
    // after.count in (0, 1).
    assert!(
        transcript.contains("('AM_E2E_READ', 2, 'bash-done', True,")
            && transcript.contains("'agent-message', True, True)"),
        "the targeted read took the shell output first and drained the message: {transcript}"
    );
    let rows = client.messages(&active_id);
    let notice_candidates = delivered_rows(&rows);
    let all_notices: Vec<&(String, Value)> = notice_candidates
        .iter()
        .filter(|(text, _)| text.starts_with("<harness_notice kind=\"inbox\" "))
        .collect();
    let notices: Vec<&(String, Value)> = all_notices
        .iter()
        .copied()
        .filter(|(_, row)| {
            row.get("details")
                .and_then(|d| d.get("wakesCell"))
                .and_then(Value::as_bool)
                != Some(false)
        })
        .collect();
    assert_eq!(
        notices.len(),
        1,
        "one coalesced notice steers: {notice_candidates:?}"
    );
    // If the auto-backgrounded busy-wait cell (`call-am-1b`) settled after
    // `call-am-2`'s `inbox.read()`, its own non-waking `cell-done` notice may
    // land as one extra inbox row — never a second waking bash/agent notice.
    assert!(
        all_notices.len() <= 2
            && all_notices
                .iter()
                .filter(|(_, row)| {
                    row.get("details")
                        .and_then(|d| d.get("wakesCell"))
                        .and_then(Value::as_bool)
                        == Some(false)
                })
                .all(|(_, row)| {
                    row.get("details")
                        .and_then(|d| d.get("coversCellDone"))
                        .and_then(Value::as_bool)
                        == Some(true)
                }),
        "any extra inbox notice must be solely the backgrounded busy-wait cell's cell-done: {notice_candidates:?}"
    );
    let notice_text = notices[0].0.clone();
    // The notice's arrival count and total float with the wake cell's own
    // backgrounded completion joining the coalesced batch (cell
    // completions are legitimate inbox arrivals; the machine-notices test
    // pins that coalescing), so the pin is the meaning: the notice names
    // both intended classes and teaches the read.
    assert!(
        notice_text.contains("2 bash-done")
            && notice_text.contains("1 agent-message")
            && notice_text.contains("rlm.inbox.read()"),
        "the notice covers both classes and teaches the read: {notice_text}"
    );
    assert!(
        !notice_candidates
            .iter()
            .any(|(text, _)| text.starts_with("[agent-message from")),
        "no full agent-message row steers while the inbox is on: {notice_candidates:?}"
    );

    // The durable journal under the session's artifact dir: the
    // agent-message record plus the read's drain marker.
    let session_file = sessions
        .read_dir()
        .expect("sessions dir readable")
        .filter_map(std::result::Result::ok)
        .map(|entry| entry.path())
        .find(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
        .expect("the session file landed in the configured session dir");
    let session_id = session_file
        .file_stem()
        .expect("session file stem")
        .to_string_lossy()
        .to_string();
    let inbox_journal = session_file
        .parent()
        .and_then(Path::parent)
        .expect("session file grandparent")
        .join("session-artifacts")
        .join(&session_id)
        .join("inbox.jsonl");
    let journal = std::fs::read_to_string(&inbox_journal)
        .unwrap_or_else(|error| panic!("read {}: {error}", inbox_journal.display()));
    assert!(
        journal.contains("\"class\":\"agent-message\"")
            && journal.contains("AGENT_MESSAGE_BODY_MARKER"),
        "the delivered message journaled with its class: {journal}"
    );
    assert!(
        journal.contains("\"kind\":\"drained\""),
        "the read appended its drain marker: {journal}"
    );

    // THE KILL SWITCH: `agentInbox.enabled: false` restores the direct
    // full-row steering for the next delivery.
    std::fs::write(
        agent_dir.join("settings.json"),
        json!({ "agentInbox": { "enabled": false } }).to_string(),
    )
    .expect("write the kill-switch settings");
    let legacy = client.request(
        "m2",
        &json!({
            "type": "send_message",
            "targetActiveSessionId": active_id,
            "message": "AGENT_MESSAGE_LEGACY_BODY",
            "deliveryMode": "steer",
        }),
    );
    assert_eq!(legacy["success"], true, "legacy delivery failed: {legacy}");
    let _legacy = wait_until(Duration::from_secs(120), || {
        let transcript = client.transcript(&active_id);
        (transcript.contains("woken by the legacy agent message")).then_some(transcript)
    });
    let rows = client.messages(&active_id);
    let legacy_rows = delivered_rows(&rows);
    let full_row_at = legacy_rows
        .iter()
        .position(|(text, _)| {
            text.contains("[agent-message from") && text.contains("AGENT_MESSAGE_LEGACY_BODY")
        })
        .unwrap_or_else(|| panic!("the kill switch never restored the full row: {legacy_rows:?}"));
    let legacy_reply_at = legacy_rows
        .iter()
        .position(|(text, _)| text == "woken by the legacy agent message")
        .unwrap_or_else(|| panic!("the legacy reply never landed: {legacy_rows:?}"));
    assert!(
        full_row_at < legacy_reply_at,
        "the full row steers before the reply it woke: {}",
        legacy_rows[full_row_at].0
    );
    let journal = std::fs::read_to_string(&inbox_journal)
        .unwrap_or_else(|error| panic!("re-read {}: {error}", inbox_journal.display()));
    assert!(
        !journal.contains("AGENT_MESSAGE_LEGACY_BODY"),
        "the disabled inbox never journals the legacy delivery: {journal}"
    );

    // Teardown: stop the session through the live supervisor so the
    // worker (and its kernel + sleepers) do not leak past the test.
    client.request(
        "k1",
        &json!({ "type": "kill", "activeSessionId": active_id }),
    );
    drop(client);
    drop(supervisor);
}

/// The child-lifecycle script: the parent spawns a worker through the
/// kernel, the child finishes its task with a plain answer (no message
/// back), the settle watcher routes its terminal notice into the
/// parent's inbox, and the woken parent finds it already consumed (the
/// wake row showed it inline).
fn child_lifecycle_script(request: usize) -> Vec<String> {
    match request {
        0 => [
            chunk(
                &json!({
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [{
                        "index": 0,
                        "id": "call-child-1",
                        "type": "function",
                        "function": python_cell(
                            "from rlm import spawn
h = await spawn('finish the task without sending a message back', name='f20-worker')
print('CHILD_SPAWNED ' + h.rlm_child_id)"
                        )
                    }]
                }),
                None,
            ),
            chunk(&json!({}), Some("tool_calls")),
        ]
        .to_vec(),
        // Requests 1-2 race (the parent's spawning-turn continuation and
        // the child's single answer): the same plain text fits both.
        1 | 2 => [
            chunk(&json!({"role": "assistant", "content": "ack"}), None),
            chunk(&json!({}), Some("stop")),
        ]
        .to_vec(),
        // The woken parent turn counts what still waits.
        3 => [
            chunk(
                &json!({
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [{
                        "index": 0,
                        "id": "call-child-read",
                        "type": "function",
                        "function": python_cell(
                            "from rlm import inbox
after = await inbox.count()
print(('CHILD_NOTICE_READ', after.count))"
                        )
                    }]
                }),
                None,
            ),
            chunk(&json!({}), Some("tool_calls")),
        ]
        .to_vec(),
        _ => [
            chunk(
                &json!({"role": "assistant", "content": "woken by the child-exit notice"}),
                None,
            ),
            chunk(&json!({}), Some("stop")),
        ]
        .to_vec(),
    }
}

/// The agent-lifecycle class: a settled child's terminal notice lands in
/// the parent's durable inbox (class `child-exited`, sender = the child
/// name, status in the metadata), ONE coalesced short notice wakes the
/// parent and shows the entry inline, its delivery consumes the record,
/// no full `rlm_child_terminal_notice` row steers, and the journal keeps
/// the record and its withdrawal.
#[test]
fn a_settled_child_lands_its_child_notice_in_the_parent_inbox() {
    static NEXT_CHILD: AtomicUsize = AtomicUsize::new(0);
    let root = tempfile::TempDir::new().expect("temp dir");
    let dir = root.path().to_path_buf();
    let agent_dir = dir.join("agent");
    std::fs::create_dir_all(&agent_dir).expect("agent dir");
    let socket = dir.join("daemon.sock");
    let kernel_venv = dir.join("kernel-venv");
    let url = spawn_mock_with(
        &NEXT_CHILD,
        child_lifecycle_script,
        RequestBodies::default(),
    );
    std::fs::write(
        agent_dir.join("models.json"),
        json!({
            "providers": {
                "prime-inference": {
                    "api": "openai-completions",
                    "baseUrl": url.to_string_lossy(),
                    "apiKey": "sk-inbox",
                    "models": [
                        {
                            "id": "mock-1",
                            "name": "Mock 1",
                            "api": "openai-completions",
                            "contextWindow": 128_000,
                            "maxTokens": 4096
                        }
                    ]
                }
            }
        })
        .to_string(),
    )
    .expect("write models.json");

    let supervisor = spawn_daemon(&socket, &agent_dir, &kernel_venv);
    let mut client = Client::connect(&socket);
    let sessions = agent_dir.join("sessions");
    std::fs::create_dir_all(&sessions).expect("sessions dir");
    let created = client.request(
        "c1",
        &json!({
            "type": "create",
            "name": "child-notice-lane",
            "config": {
                "cwd": dir.to_string_lossy(),
                "sessionDir": sessions.to_string_lossy(),
                "provider": "prime-inference",
                "model": "mock-1",
            },
        }),
    );
    assert_eq!(created["success"], true, "create failed: {created}");
    let active_id = created["data"]["id"]
        .as_str()
        .or_else(|| created["data"]["activeSessionId"].as_str())
        .expect("active session id")
        .to_string();

    // The spawning turn: the kernel cell admits a child that finishes
    // without replying; its terminal notice then wakes the parent.
    let turn = client.request(
        "p1",
        &json!({
            "type": "prompt_and_wait",
            "activeSessionId": active_id,
            "message": "spawn a worker that finishes without replying, then finish",
        }),
    );
    assert_eq!(turn["success"], true, "spawn turn failed: {turn}");
    let _settled = wait_until(Duration::from_secs(180), || {
        let messages = client.transcript(&active_id);
        (messages.contains("CHILD_NOTICE_READ")
            && messages.contains("woken by the child-exit notice"))
        .then_some(messages)
    });
    let after_read = client.transcript(&active_id);
    assert!(
        after_read.contains("CHILD_SPAWNED sub-"),
        "the spawn admission answered the handle: {after_read}"
    );
    assert!(
        after_read.contains("('CHILD_NOTICE_READ', 0)"),
        "the inline delivery consumed the record (count 0 after): {after_read}"
    );

    // The wake: ONE short coalesced notice steers, no full terminal row.
    let rows = client.messages(&active_id);
    let delivered = delivered_rows(&rows);
    let notice_at = delivered
        .iter()
        .position(|(text, _)| {
            text.starts_with("<harness_notice kind=\"inbox\" ") && text.contains("child-exited")
        })
        .unwrap_or_else(|| panic!("the coalesced short notice never steered: {delivered:?}"));
    let notice_text = delivered[notice_at].0.clone();
    assert!(
        notice_text.contains(
            "1 new message (child-exited); shown below and marked read; total waiting: 0."
        ) && notice_text.contains("[child-exited: no-reply child:f20-worker]"),
        "the wake counts the class and shows the entry: {notice_text}"
    );
    let reply_at = delivered
        .iter()
        .position(|(text, _)| text == "woken by the child-exit notice")
        .unwrap_or_else(|| panic!("the woken reply never landed: {delivered:?}"));
    assert!(
        notice_at < reply_at,
        "the notice steers before the reply it woke: {notice_text}"
    );
    let full_rows = delivered
        .iter()
        .filter(|(_, row)| {
            row.get("customType").and_then(Value::as_str) == Some("rlm_child_terminal_notice")
        })
        .count();
    assert_eq!(
        full_rows, 0,
        "no full terminal row steers while the inbox is enabled: {delivered:?}"
    );

    // The durable journal under the session's artifact dir keeps the
    // lifecycle record.
    let session_file = sessions
        .read_dir()
        .expect("sessions dir readable")
        .filter_map(std::result::Result::ok)
        .map(|entry| entry.path())
        .find(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
        .expect("the parent session file landed in the configured session dir");
    let session_id = session_file
        .file_stem()
        .expect("session file stem")
        .to_string_lossy()
        .to_string();
    let inbox_journal = session_file
        .parent()
        .and_then(Path::parent)
        .expect("session file grandparent")
        .join("session-artifacts")
        .join(&session_id)
        .join("inbox.jsonl");
    let journal = std::fs::read_to_string(&inbox_journal)
        .unwrap_or_else(|error| panic!("read {}: {error}", inbox_journal.display()));
    assert!(
        journal.contains("[child-exited: no-reply child:f20-worker]"),
        "the journal holds the lifecycle record: {journal}"
    );
    assert!(
        journal.contains("\"class\":\"child-exited\"")
            && journal.contains("\"sender\":\"f20-worker\"")
            && journal.contains("completed_without_reply"),
        "the journal names the class, the sender, and the kind: {journal}"
    );
    assert!(
        journal.contains("\"kind\":\"withdrawn\""),
        "the delivery journaled its consumption: {journal}"
    );

    // Teardown: stop the session through the live supervisor so the
    // worker (and its kernel, child, and sleepers) do not leak.
    client.request(
        "k1",
        &json!({ "type": "kill", "activeSessionId": active_id }),
    );
    drop(client);
    drop(supervisor);
}

/// The readiness wait holds while the socket path exists but nothing
/// listens (the gap between bind and listen), and returns once a listener
/// accepts its connect.
#[test]
fn the_readiness_wait_holds_until_a_listener_accepts() {
    let root = tempfile::TempDir::new().expect("temp dir");
    let socket = root.path().join("late-listener.sock");
    std::fs::write(&socket, "").expect("placeholder at the socket path");
    let late_socket = socket.clone();
    let listener = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(250));
        std::fs::remove_file(&late_socket).expect("drop the placeholder");
        std::os::unix::net::UnixListener::bind(&late_socket).expect("bind late listener")
    });

    daemon_socket::wait_until_listening(&socket, Duration::from_secs(5));

    let listener = listener.join().expect("late listener thread");
    listener
        .set_nonblocking(true)
        .expect("nonblocking listener");
    listener
        .accept()
        .expect("the wait connected to the listener");
}

/// The gate files the background-wake script's shell jobs wait on.
static WAKE_GATES: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

fn text_reply(text: &str) -> Vec<String> {
    vec![
        chunk(&json!({"role": "assistant", "content": text}), None),
        chunk(&json!({}), Some("stop")),
    ]
}

fn cell_reply(id: &str, code: &str) -> Vec<String> {
    vec![
        chunk(
            &json!({
                "role": "assistant",
                "content": "",
                "tool_calls": [{
                    "index": 0,
                    "id": id,
                    "type": "function",
                    "function": python_cell(code),
                }]
            }),
            None,
        ),
        chunk(&json!({}), Some("tool_calls")),
    ]
}

/// A shell job that runs until the test creates its gate file.
fn gated_job(name: &str) -> String {
    let gate = WAKE_GATES.get().expect("gate dir").join(name);
    format!(
        "while [ ! -f {} ]; do sleep 0.1; done; echo WAKE_{}",
        gate.to_string_lossy(),
        name.to_uppercase()
    )
}

/// The background-wake script: each turn runs one cell that starts jobs,
/// then ends; the rest are the replies to the wakes.
fn background_wake_script(request: usize) -> Vec<String> {
    match request {
        0 => cell_reply(
            "call-wake-server",
            &format!("from rlm import bash\nserver = bash('{}')\nprint('server started')", gated_job("server")),
        ),
        1 => text_reply("server started"),
        2 => cell_reply(
            "call-wake-jobs",
            &format!(
                "from rlm import bash\nha = bash('sleep 1; echo WAKE_A')\nhb = bash('{}')\nprint('two jobs started')",
                gated_job("b")
            ),
        ),
        3 => text_reply("jobs started"),
        4 => text_reply("woken by both successes"),
        5 => cell_reply(
            "call-wake-lone",
            "from rlm import bash\nhc = bash('sleep 1; echo WAKE_C')\nprint('one job started')",
        ),
        6 => text_reply("lone job started"),
        7 => text_reply("woken by the lone success"),
        8 => cell_reply(
            "call-wake-failure",
            &format!(
                "from rlm import bash\nhd = bash('{}')\nhe = bash('sleep 1; echo WAKE_E; exit 3')\nprint('two more jobs started')",
                gated_job("d")
            ),
        ),
        9 => text_reply("failure jobs started"),
        10 => text_reply("woken by the failure"),
        11 => text_reply("woken by job d"),
        12 => text_reply("woken by the server"),
        13 => cell_reply(
            "call-wake-midturn",
            "from rlm import bash\nhm = bash('sleep 1; echo WAKE_M')\nprint('mid-turn job started')",
        ),
        14 => [vec!["@sleep:3000".to_string()], text_reply("mid-turn job started")].concat(),
        15 => text_reply("woken by the mid-turn success"),
        16 => cell_reply(
            "call-wake-long",
            &format!(
                "from rlm import bash\nlong = bash('{}')\nok = bash('sleep 1; echo WAKE_OK')\nprint('server and job started')",
                gated_job("long")
            ),
        ),
        17 => text_reply("server and job started"),
        18 => text_reply("woken by ok while the server runs"),
        19 => text_reply("woken by the long server"),
        _ => text_reply("unexpected wake"),
    }
}

/// An idle agent is woken by events, and a success waits only for jobs
/// started in its own cell, at most `agentInbox.successHoldMs`: two jobs
/// from one cell report together, a dev server from an earlier cell never
/// holds a success, a failure wakes at once, a success that lands mid-turn
/// wakes after the turn, and a server that never exits in the same cell
/// holds a success only up to the cap.
#[test]
fn background_completions_wake_an_idle_agent_once_their_cell_settles_or_fails() {
    static NEXT_WAKE: AtomicUsize = AtomicUsize::new(0);
    let root = tempfile::TempDir::new().expect("temp dir");
    let dir = root.path().to_path_buf();
    let agent_dir = dir.join("agent");
    std::fs::create_dir_all(&agent_dir).expect("agent dir");
    let socket = dir.join("daemon.sock");
    let kernel_venv = dir.join("kernel-venv");
    WAKE_GATES.set(dir.clone()).expect("one gate dir");
    let bodies = RequestBodies::default();
    let url = spawn_mock_with(&NEXT_WAKE, background_wake_script, Arc::clone(&bodies));
    std::fs::write(
        agent_dir.join("models.json"),
        json!({
            "providers": {
                "prime-inference": {
                    "api": "openai-completions",
                    "baseUrl": url.to_string_lossy(),
                    "apiKey": "sk-inbox",
                    "models": [
                        {
                            "id": "mock-1",
                            "name": "Mock 1",
                            "api": "openai-completions",
                            "contextWindow": 128_000,
                            "maxTokens": 4096
                        }
                    ]
                }
            }
        })
        .to_string(),
    )
    .expect("write models.json");
    // The wakes' content is checked: a burst of completions must not switch
    // them to summary-only rows.
    std::fs::write(
        agent_dir.join("settings.json"),
        json!({"agentInbox": {"successHoldMs": 10_000, "burstThreshold": 100}}).to_string(),
    )
    .expect("write settings.json");

    let _supervisor = spawn_daemon(&socket, &agent_dir, &kernel_venv);
    let mut client = Client::connect(&socket);
    let sessions = agent_dir.join("sessions");
    std::fs::create_dir_all(&sessions).expect("sessions dir");
    let created = client.request(
        "c1",
        &json!({
            "type": "create",
            "name": "background-wake-lane",
            "config": {
                "cwd": dir.to_string_lossy(),
                "sessionDir": sessions.to_string_lossy(),
                "provider": "prime-inference",
                "model": "mock-1",
            },
        }),
    );
    assert_eq!(created["success"], true, "create failed: {created}");
    let active_id = created["data"]["id"]
        .as_str()
        .or_else(|| created["data"]["activeSessionId"].as_str())
        .expect("active session id")
        .to_string();
    let prompt = |client: &mut Client, id: &str, message: &str| {
        let turn = client.request(
            id,
            &json!({
                "type": "prompt_and_wait",
                "activeSessionId": active_id,
                "message": message,
            }),
        );
        assert_eq!(turn["success"], true, "turn {id} failed: {turn}");
    };
    let inbox_has = |text: &str| {
        std::fs::read_to_string(inbox_journal_path(&sessions)?)
            .ok()?
            .contains(text)
            .then_some(())
    };
    // The wake requests are the mock's request indexes; each reply is
    // scripted, so the count proves which wakes happened.
    let wait_for_requests = |count: usize| {
        wait_until(Duration::from_secs(120), || {
            (NEXT_WAKE.load(Ordering::SeqCst) >= count).then_some(())
        });
    };
    let wake_text = |request: usize| last_user_text(&captured_request_body(&bodies, request));
    let reply_landed = |client: &mut Client, reply: &str| {
        wait_until(Duration::from_secs(120), || {
            client.transcript(&active_id).contains(reply).then_some(())
        });
    };

    // A dev server starts in its own cell and keeps running.
    prompt(&mut client, "p1", "start the dev server");
    // Two jobs start in one cell. Job A succeeds while job B runs: its
    // message lands in the inbox, and no wake follows.
    prompt(&mut client, "p2", "start two jobs");
    wait_until(Duration::from_secs(120), || inbox_has("echo WAKE_A"));
    // A wake would follow the arrival promptly: wait a while before the check.
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(
        NEXT_WAKE.load(Ordering::SeqCst),
        4,
        "a success waits while a job from its cell runs"
    );
    // Job B succeeds: ONE wake carries both.
    std::fs::write(dir.join("b"), "").expect("open gate b");
    wait_for_requests(5);
    let wake = wake_text(4);
    assert!(
        wake.contains("2 new bash-done messages")
            && wake.contains("echo WAKE_A")
            && wake.contains("WAKE_B"),
        "the one wake carries both jobs of the cell: {wake}"
    );
    reply_landed(&mut client, "woken by both successes");

    // A lone success wakes at once although the server from an earlier
    // cell still runs.
    prompt(&mut client, "p3", "start one job");
    wait_for_requests(8);
    let wake = wake_text(7);
    assert!(
        wake.contains("echo WAKE_C") && !wake.contains("WAKE_SERVER"),
        "the earlier server never holds a success: {wake}"
    );
    reply_landed(&mut client, "woken by the lone success");

    // Job E fails while job D from the same cell runs: the failure wakes
    // at once. Then job D's success wakes on its own.
    prompt(&mut client, "p4", "start two more jobs");
    wait_for_requests(11);
    let wake = wake_text(10);
    assert!(
        wake.contains("exit_code=\"3\"") && !wake.contains("WAKE_D"),
        "the failure wakes while job D still runs: {wake}"
    );
    reply_landed(&mut client, "woken by the failure");
    std::fs::write(dir.join("d"), "").expect("open gate d");
    wait_for_requests(12);
    let wake = wake_text(11);
    assert!(wake.contains("WAKE_D"), "job D woke on its own: {wake}");
    reply_landed(&mut client, "woken by job d");

    // The server finishing is a success like any other.
    std::fs::write(dir.join("server"), "").expect("open the server gate");
    wait_for_requests(13);
    assert!(wake_text(12).contains("WAKE_SERVER"), "the server woke");
    reply_landed(&mut client, "woken by the server");

    // A success that lands while the turn's model call runs wakes after it.
    prompt(&mut client, "p5", "start a job mid-turn");
    wait_for_requests(16);
    assert!(
        wake_text(15).contains("WAKE_M"),
        "the mid-turn success woke"
    );
    reply_landed(&mut client, "woken by the mid-turn success");

    // A server that never exits shares the job's cell: the success wakes
    // once the hold cap passes, while the server still runs.
    prompt(&mut client, "p6", "start a server and a job");
    wait_for_requests(19);
    let wake = wake_text(18);
    assert!(
        wake.contains("WAKE_OK") && !wake.contains("WAKE_LONG"),
        "the success woke while the server runs: {wake}"
    );
    reply_landed(&mut client, "woken by ok while the server runs");
    std::fs::write(dir.join("long"), "").expect("open the long server gate");
    wait_for_requests(20);
    assert!(wake_text(19).contains("WAKE_LONG"), "the long server woke");
    reply_landed(&mut client, "woken by the long server");
    assert_eq!(NEXT_WAKE.load(Ordering::SeqCst), 20, "no other wake");
}
