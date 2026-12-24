// large_futures: stack-resident futures on hot paths by design.
// too_many_lines: style gate, not correctness. Casts: 64-bit targets;
// narrowing sits at bounded OS/protocol boundaries.
#![allow(
    clippy::large_futures,
    clippy::too_many_lines,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss
)]

//! End-to-end RPC-mode verification: the real binary serves the TS
//! `modes/rpc` JSONL command surface over stdio, driven by the scripted
//! faux provider: protocol contract, core command set, daemon-mode
//! errors, and the stdin-close lifecycle.

use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{channel, Receiver};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

/// The child plus the tempdir it runs in (it must outlive the child's cwd).
struct RpcChild {
    child: Child,
    /// `Some` while the pipe is open: the EOF tests take it (closing stdin).
    stdin: Option<std::process::ChildStdin>,
    lines: Receiver<String>,
    next_id: u64,
    /// The lease tests also read the agent dir off it; `None` when the
    /// caller owns the home (shared with an earlier child, `--continue`).
    home: Option<tempfile::TempDir>,
    spawn_stderr: Option<std::process::ChildStderr>,
    /// Drain the child's stderr AFTER the Drop kills and reaps it (a live pipe blocks).
    drain_stderr_on_drop: bool,
}

impl RpcChild {
    fn spawn(args: &[&str], script: &Value) -> RpcChild {
        Self::spawn_seeded(args, script, None, None)
    }

    /// Spawn with a live kernel Python: the background-bash lane needs a
    /// real kernel behind the `ipython` tool.
    fn spawn_kernel(args: &[&str], script: &Value) -> RpcChild {
        Self::spawn_seeded(args, script, None, Some(Self::kernel_python()))
    }

    /// The kernel Python with prime-agent-runtime installed; a missing
    /// kernel FAILS the lane loudly (the wake lane's proof).
    fn kernel_python() -> std::path::PathBuf {
        if let Some(explicit) = std::env::var_os("PA_E2E_KERNEL_PYTHON") {
            let explicit = std::path::PathBuf::from(explicit);
            assert!(
                explicit.exists(),
                "PA_E2E_KERNEL_PYTHON {} not found",
                explicit.display()
            );
            return explicit;
        }
        let candidate = std::path::PathBuf::from(std::env::var("HOME").map_or_else(
            |_| "/home/ubuntu/.prime/agent/kernel-venv/bin/python".to_string(),
            |home| format!("{home}/.prime/agent/kernel-venv/bin/python"),
        ));
        assert!(
            candidate.exists(),
            "kernel python {} not found: set PA_E2E_KERNEL_PYTHON",
            candidate.display()
        );
        candidate
    }

    /// Spawn with a seeded `models.json`: the faux provider needs its
    /// provider entry + key to pass the registry's configured-auth gate.
    fn spawn_seeded(
        args: &[&str],
        script: &Value,
        models: Option<Value>,
        kernel_python: Option<std::path::PathBuf>,
    ) -> RpcChild {
        let home = tempfile::TempDir::new().unwrap();
        let home_path = home.path().to_path_buf();
        Self::spawn_with_home(&home_path, Some(home), args, script, models, kernel_python)
    }

    /// Spawn into a home the caller owns and keeps alive (the session store
    /// is shared with whatever ran there before, like `--continue` needs).
    fn spawn_at(home: &std::path::Path, args: &[&str], script: &Value) -> RpcChild {
        Self::spawn_with_home(home, None, args, script, None, None)
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_with_home(
        home: &std::path::Path,
        owned_home: Option<tempfile::TempDir>,
        args: &[&str],
        script: &Value,
        models: Option<Value>,
        kernel_python: Option<std::path::PathBuf>,
    ) -> RpcChild {
        if let Some(models) = models {
            let agent_dir = home.join("agent");
            std::fs::create_dir_all(&agent_dir).unwrap();
            std::fs::write(agent_dir.join("models.json"), models.to_string()).unwrap();
        }
        let bin = env!("CARGO_BIN_EXE_prime-agent");
        let mut command = Command::new(bin);
        command
            .args(args)
            .env("HOME", home)
            .env("PRIME_AGENT_CODING_AGENT_DIR", home.join("agent"))
            .env("PRIME_AGENT_FAUX_SCRIPT", script.to_string())
            .env_remove("RLM_DEPTH")
            .env_remove("RLM_MAX_DEPTH");
        if let Some(kernel) = kernel_python {
            command.env("PRIME_AGENT_KERNEL_PYTHON", kernel);
        }
        let mut child = command
            .current_dir(home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("binary present");
        let stdin = child.stdin.take().expect("stdin piped");
        let stdout = child.stdout.take().expect("stdout piped");
        let stderr = child.stderr.take().expect("stderr piped");
        let (tx, lines) = channel();
        std::thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines() {
                match line {
                    Ok(line) => {
                        if tx.send(line).is_err() {
                            return;
                        }
                    }
                    Err(_) => return,
                }
            }
        });
        RpcChild {
            child,
            stdin: Some(stdin),
            lines,
            next_id: 0,
            home: owned_home,
            spawn_stderr: Some(stderr),
            drain_stderr_on_drop: false,
        }
    }

    fn send(&mut self, frame: &Value) {
        let mut line = serde_json::to_string(&frame).unwrap();
        line.push('\n');
        let stdin = self.stdin.as_mut().expect("stdin piped");
        stdin.write_all(line.as_bytes()).unwrap();
        stdin.flush().unwrap();
    }

    fn command(&mut self, command: &Value) -> String {
        self.next_id += 1;
        let id = format!("t-{}", self.next_id);
        let mut frame = command.clone();
        frame["id"] = json!(id);
        self.send(&frame);
        id
    }

    /// Read frames until the response `id` answers, returning the events seen before it.
    fn wait_response(&mut self, id: &str, timeout: Duration) -> (Value, Vec<Value>) {
        let deadline = Instant::now() + timeout;
        let mut events = Vec::new();
        loop {
            let timeout_left = deadline.saturating_duration_since(Instant::now());
            assert!(
                !timeout_left.is_zero(),
                "timed out waiting for response {id} (events: {events:?})"
            );
            match self.lines.recv_timeout(timeout_left) {
                Ok(line) => {
                    let frame: Value = serde_json::from_str(&line).expect("valid JSON line");
                    if frame.get("type").and_then(Value::as_str) == Some("response")
                        && frame.get("id").and_then(Value::as_str) == Some(id)
                    {
                        return (frame, events);
                    }
                    events.push(frame);
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    panic!("timed out waiting for response {id} (events: {events:?})")
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    let status = self.child.try_wait().ok().flatten();
                    panic!("rpc child stdout closed before response {id} (status: {status:?})")
                }
            }
        }
    }

    /// Read frames until one event of `event_type` arrives (event-gated).
    fn wait_event(&mut self, event_type: &str, timeout: Duration) -> Value {
        let deadline = Instant::now() + timeout;
        loop {
            let timeout_left = deadline.saturating_duration_since(Instant::now());
            assert!(
                !timeout_left.is_zero(),
                "timed out waiting for event {event_type}"
            );
            match self.lines.recv_timeout(timeout_left) {
                Ok(line) => {
                    let frame: Value = serde_json::from_str(&line).expect("valid JSON line");
                    if frame.get("type").and_then(Value::as_str) == Some(event_type) {
                        return frame;
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    panic!("timed out waiting for event {event_type}")
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    panic!("rpc child stdout closed before event {event_type}")
                }
            }
        }
    }

    fn request(&mut self, command: &Value) -> Value {
        let id = self.command(command);
        let (response, _) = self.wait_response(&id, TIMEOUT);
        response
    }

    /// Arm the Drop-side stderr drain.
    fn drain_stderr(&mut self) {
        self.drain_stderr_on_drop = true;
    }

    /// The agent dir the child runs with; the lease owner records live under `session-leases`.
    fn agent_dir(&self) -> std::path::PathBuf {
        self.home
            .as_ref()
            .map_or_else(std::path::PathBuf::new, |home| home.path().join("agent"))
    }
}

/// The session files holding a runtime lease right now.
fn leased_session_files(agent_dir: &std::path::Path) -> Vec<String> {
    let mut leased = Vec::new();
    let Ok(entries) = std::fs::read_dir(agent_dir.join("session-leases")) else {
        return leased;
    };
    for entry in entries.flatten() {
        let Ok(text) = std::fs::read_to_string(entry.path().join("owner.json")) else {
            continue;
        };
        let Ok(owner) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        if let Some(path) = owner.get("sessionPath").and_then(Value::as_str) {
            leased.push(path.to_string());
        }
    }
    leased
}

/// Canonical-path comparison: host symlinks must not mask the match.
fn is_leased(leased: &[String], session_file: &str) -> bool {
    let session_file = std::path::Path::new(session_file);
    leased.iter().any(|leased| {
        std::fs::canonicalize(leased).ok() == std::fs::canonicalize(session_file).ok()
    })
}

impl Drop for RpcChild {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if self.drain_stderr_on_drop {
            if let Some(mut stderr) = self.spawn_stderr.take() {
                let mut text = String::new();
                let _ = stderr.read_to_string(&mut text);
                if !text.is_empty() {
                    eprintln!("RPC child stderr: {text}");
                }
            }
        }
    }
}

const TIMEOUT: Duration = Duration::from_secs(60);

fn turn_script(steps: &Value) -> Value {
    json!({ "responses": steps })
}

#[test]
fn rpc_get_state_answers_the_fresh_session() {
    let mut client = RpcChild::spawn(
        &["--mode", "rpc", "--no-session"],
        &turn_script(&json!(["unused"])),
    );
    let response = client.request(&json!({ "type": "get_state" }));
    assert_eq!(response["success"], true, "the response: {response}");
    let data = &response["data"];
    assert_eq!(data["isStreaming"], false);
    assert_eq!(data["isCompacting"], false);
    assert!(
        data["model"]["id"].is_string(),
        "the resolved model rides the state"
    );
    assert!(data["thinkingLevel"].is_string());
    assert_eq!(data["messageCount"], 0);
    assert_eq!(data["sessionActions"]["queuedCount"], 0);
    assert_eq!(data["sessionActions"]["steering"], json!([]));
    assert_eq!(data["sessionActions"]["followUps"], json!([]));
    assert_eq!(data["goal"]["active"], false);
    assert!(
        data.get("sessionFile").is_none(),
        "--no-session keeps the session in memory (no sessionFile key)"
    );
    assert!(data["sessionId"].is_string());
    client.drain_stderr();
}

/// The prompt response precedes the turn's stream events (TS `promptResponsePending` buffering).
#[test]
fn rpc_prompt_streams_events_after_the_response() {
    let mut client = RpcChild::spawn(
        &["--mode", "rpc", "--no-session"],
        &turn_script(&json!(["first reply"])),
    );
    let id = client.command(&json!({ "type": "prompt", "message": "hi" }));
    let (response, before) = client.wait_response(&id, TIMEOUT);
    assert_eq!(response["success"], true, "the response: {response}");
    assert!(
        response.get("data").is_none(),
        "prompt answers without a data key (TS success(id, command))"
    );
    assert!(
        before.is_empty(),
        "the prompt response precedes every turn event: {before:?}"
    );
    // The harness digest rides ahead as its own row, so the reply starts
    // at the first ASSISTANT `message_start`.
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let frame = client.wait_event("message_start", TIMEOUT);
        if frame["message"]["role"] == "assistant" {
            break;
        }
        assert!(Instant::now() < deadline, "the assistant start never came");
    }
    let end = client.wait_event("agent_end", TIMEOUT);
    assert!(
        end["messages"]
            .as_array()
            .is_some_and(|messages| !messages.is_empty()),
        "agent_end carries the run's messages"
    );
    client.drain_stderr();
}

#[test]
fn rpc_parse_and_unknown_command_errors() {
    let mut client = RpcChild::spawn(
        &["--mode", "rpc", "--no-session"],
        &turn_script(&json!(["unused"])),
    );
    // No id to match on, so match the command name.
    client.send(&json!("not an object"));
    let deadline = Instant::now() + TIMEOUT;
    let parse_error = loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let frame = client.lines.recv_timeout(left).expect("a frame");
        let frame: Value = serde_json::from_str(&frame).expect("valid JSON line");
        if frame.get("type").and_then(Value::as_str) == Some("response")
            && frame.get("command").and_then(Value::as_str) == Some("parse")
        {
            break frame;
        }
    };
    assert_eq!(parse_error["success"], false);
    assert_eq!(
        parse_error["error"],
        "Invalid command: expected an object with a string type"
    );
    client.send(&json!({ "type": "definitely_not_a_command" }));
    let deadline = Instant::now() + TIMEOUT;
    let unknown = loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let frame = client.lines.recv_timeout(left).expect("a frame");
        let frame: Value = serde_json::from_str(&frame).expect("valid JSON line");
        if frame.get("command").and_then(Value::as_str) == Some("definitely_not_a_command") {
            break frame;
        }
    };
    assert_eq!(unknown["success"], false);
    assert_eq!(
        unknown["error"],
        "Unknown command: definitely_not_a_command"
    );
    client.drain_stderr();
}

/// Steer and follow-up queue behind a running turn; abort parks them; the next
/// prompt's run folds the steer and delivers the follow-up (TS `runLoop`).
#[test]
fn rpc_steer_and_follow_up_queue_then_abort() {
    let script = json!({
        "responses": [
            { "text": "slow turn", "delayMs": 5000 },
            { "text": "continue reply" },
            { "text": "steer answer" },
        ],
    });
    let mut client = RpcChild::spawn(&["--mode", "rpc", "--no-session"], &script);
    // Arm the stderr drain up front: a panic line would otherwise vanish with the pipe.
    client.drain_stderr();
    // The settings default is "all"; this test needs "one-at-a-time" (TS `setSteeringMode`).
    let mode = client.request(&json!({ "type": "set_steering_mode", "mode": "one-at-a-time" }));
    assert_eq!(mode["success"], true, "the mode is set: {mode}");
    let response = client.request(&json!({ "type": "prompt", "message": "go" }));
    assert_eq!(response["success"], true);
    // The response fires at admission (TS `preflightResult`): the turn is mid-LLM-call here.
    std::thread::sleep(Duration::from_millis(1000));
    let steer = client.request(&json!({ "type": "steer", "message": "steer this" }));
    assert_eq!(steer["success"], true, "steer queues: {steer}");
    let follow_up = client.request(&json!({ "type": "follow_up", "message": "fu this" }));
    assert_eq!(follow_up["success"], true);
    let state = client.request(&json!({ "type": "get_state" }));
    assert_eq!(
        state["data"]["isStreaming"], true,
        "the turn is still running past the prompt response: {state}"
    );
    assert_eq!(
        state["data"]["sessionActions"]["queuedCount"], 2,
        "both rows queued while the turn runs its request: {state}"
    );
    assert_eq!(
        state["data"]["sessionActions"]["steering"],
        json!(["steer this"]),
        "the queue projection carries the queued previews"
    );
    let abort_id = client.command(&json!({ "type": "abort" }));
    let (aborted, before_abort) = client.wait_response(&abort_id, TIMEOUT);
    assert_eq!(aborted["success"], true);
    // The settle's `agent_end` can land before or after the abort response (no ordering guarantee).
    if !before_abort
        .iter()
        .any(|frame| frame.get("type").and_then(Value::as_str) == Some("agent_end"))
    {
        client.wait_event("agent_end", TIMEOUT);
    }
    let parked = client.request(&json!({ "type": "get_state" }));
    assert_eq!(
        parked["data"]["sessionActions"]["queuedCount"], 2,
        "the abort parks the queued rows: {parked}"
    );
    // The next prompt's run folds the parked rows (TS `runLoop`): one run,
    // two turns, one `agent_end`.
    let second = client.request(&json!({ "type": "prompt", "message": "continue" }));
    assert_eq!(second["success"], true);
    let end = client.wait_event("agent_end", TIMEOUT);
    let texts = end["messages"]
        .as_array()
        .expect("the run's messages on agent_end")
        .iter()
        .map(|message| {
            message["content"]
                .as_array()
                .and_then(|content| content.first())
                .and_then(|part| part.get("text"))
                .and_then(Value::as_str)
                .unwrap_or_default()
        })
        .collect::<Vec<_>>();
    assert_eq!(
        texts,
        vec![
            "continue",
            "steer this",
            "continue reply",
            "fu this",
            "steer answer"
        ],
        "the folded run carries the parked rows in TS order: {end}"
    );
    let text = client.request(&json!({ "type": "get_last_assistant_text" }));
    assert_eq!(
        text["data"]["text"], "steer answer",
        "the folded follow-up turn ran last: {text}"
    );
    client.drain_stderr();
}

#[test]
fn rpc_thinking_level_set_and_cycle() {
    let script = json!({ "responses": ["unused"], "reasoning": true });
    let mut client = RpcChild::spawn(&["--mode", "rpc", "--no-session"], &script);
    // The changed event lands BEFORE the response: assert it among the pre-response frames.
    let id = client.command(&json!({ "type": "set_thinking_level", "level": "high" }));
    let (response, before) = client.wait_response(&id, TIMEOUT);
    assert_eq!(response["success"], true, "the response: {response}");
    assert!(
        response.get("data").is_none(),
        "set_thinking_level answers without data"
    );
    let changed = before
        .iter()
        .find(|frame| {
            frame.get("type").and_then(serde_json::Value::as_str) == Some("thinking_level_changed")
        })
        .expect("the changed event precedes the response");
    assert_eq!(changed["level"], "high");
    let state = client.request(&json!({ "type": "get_state" }));
    assert_eq!(state["data"]["thinkingLevel"], "high");
    let cycled = client.request(&json!({ "type": "cycle_thinking_level" }));
    assert_eq!(cycled["success"], true);
    assert!(
        cycled["data"]["level"].is_string(),
        "the cycle answers the next level: {cycled}"
    );
    let invalid = client.request(&json!({ "type": "set_thinking_level", "level": "bogus" }));
    assert_eq!(invalid["success"], false);
    assert!(
        invalid["error"]
            .as_str()
            .unwrap()
            .starts_with("Invalid thinking level \"bogus\". Valid values:"),
        "the TS invalid-level error text: {invalid}"
    );
    client.drain_stderr();
}

#[test]
fn rpc_compact_answers_the_ts_skip_error() {
    let mut client = RpcChild::spawn(
        &["--mode", "rpc", "--no-session"],
        &turn_script(&json!(["unused"])),
    );
    let id = client.command(&json!({ "type": "compact" }));
    let (response, events) = client.wait_response(&id, TIMEOUT);
    assert_eq!(response["success"], false, "the response: {response}");
    assert_eq!(
        response["error"],
        "Session is too short to compact — try again once it grows"
    );
    let types: Vec<&str> = events
        .iter()
        .filter_map(|event| event.get("type").and_then(Value::as_str))
        .collect();
    assert_eq!(
        types,
        vec!["compaction_start", "compaction_end"],
        "the compaction frames publish around the skip error"
    );
    assert_eq!(
        events[1]["result"],
        Value::Null,
        "a skipped compaction carries no result"
    );
    client.drain_stderr();
}

#[test]
fn rpc_daemon_mode_families_answer_the_ts_inprocess_semantics() {
    let mut client = RpcChild::spawn(
        &["--mode", "rpc", "--no-session"],
        &turn_script(&json!(["unused"])),
    );
    let bash = client.request(&json!({ "type": "bash", "command": "echo hi" }));
    assert_eq!(bash["success"], false);
    assert!(
        bash["error"]
            .as_str()
            .unwrap()
            .starts_with("Bash execution requires"),
        "the bash gap names its backend: {bash}"
    );
    let send = client.request(&json!(
        { "type": "send_message", "targetActiveSessionId": "x", "message": "hi" }
    ));
    assert_eq!(send["error"], "Agent messaging requires daemon mode");
    let schedule =
        client.request(&json!({ "type": "add_schedule", "schedule": "every 5m", "prompt": "hi" }));
    assert_eq!(schedule["error"], "Cron jobs require daemon mode");
    let heartbeat =
        client.request(&json!({ "type": "set_heartbeat", "schedule": "every 5m", "prompt": "hi" }));
    assert_eq!(heartbeat["error"], "Heartbeats require daemon mode");
    let observe = client.request(&json!({ "type": "observe", "activeSessionId": "nope" }));
    assert_eq!(observe["error"], "Unknown active session: nope");
    let jobs = client.request(&json!({ "type": "list_schedules" }));
    assert_eq!(jobs["data"], json!({ "jobs": [] }));
    let heartbeats = client.request(&json!({ "type": "list_heartbeats" }));
    assert_eq!(heartbeats["data"], json!({ "heartbeats": [] }));
    let get_heartbeat = client.request(&json!({ "type": "get_heartbeat" }));
    assert_eq!(get_heartbeat["data"], json!({ "heartbeat": null }));
    client.drain_stderr();
}

#[test]
fn rpc_set_session_name_round_trip() {
    let mut client = RpcChild::spawn(
        &["--mode", "rpc", "--no-session"],
        &turn_script(&json!(["unused"])),
    );
    // The changed event lands BEFORE the response: assert it among the pre-response frames.
    let id = client.command(&json!({ "type": "set_session_name", "name": "  my session  " }));
    let (response, before) = client.wait_response(&id, TIMEOUT);
    assert_eq!(response["success"], true, "the response: {response}");
    let changed = before
        .iter()
        .find(|frame| {
            frame.get("type").and_then(serde_json::Value::as_str) == Some("session_info_changed")
        })
        .expect("the changed event precedes the response");
    assert_eq!(changed["name"], "my session");
    let state = client.request(&json!({ "type": "get_state" }));
    assert_eq!(state["data"]["sessionName"], "my session");
    let empty = client.request(&json!({ "type": "set_session_name", "name": "   " }));
    assert_eq!(empty["error"], "Session name cannot be empty");
    client.drain_stderr();
}

/// `fork` branches at the entry's parent leaf and moves the connection onto the fork's file.
#[test]
fn rpc_fork_messages_and_fork_swap() {
    let script = turn_script(&json!(["one", "two"]));
    let mut client = RpcChild::spawn(&["--mode", "rpc"], &script);
    for message in ["first turn", "second turn"] {
        let response = client.request(&json!({ "type": "prompt", "message": message }));
        assert_eq!(response["success"], true, "the response: {response}");
        client.wait_event("agent_end", TIMEOUT);
    }
    let forks = client.request(&json!({ "type": "get_fork_messages" }));
    let messages = forks["data"]["messages"].as_array().cloned().unwrap();
    assert_eq!(
        messages
            .iter()
            .map(|message| message["text"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec!["first turn", "second turn"],
        "the user rows in file order"
    );
    assert!(
        messages
            .iter()
            .all(|message| message["entryId"].as_str().is_some_and(|id| !id.is_empty())),
        "each row carries its entry id"
    );
    let before = client.request(&json!({ "type": "get_state" }));
    let first_entry_id = messages[0]["entryId"].as_str().unwrap().to_string();
    let fork = client.request(&json!({ "type": "fork", "entryId": first_entry_id }));
    assert_eq!(fork["success"], true, "the fork response: {fork}");
    assert_eq!(fork["data"]["text"], "first turn");
    assert_eq!(fork["data"]["cancelled"], false);
    let after = client.request(&json!({ "type": "get_state" }));
    assert_ne!(
        before["data"]["sessionId"], after["data"]["sessionId"],
        "the fork is a new session file"
    );
    client.drain_stderr();
}

#[test]
fn rpc_new_session_swaps_the_engine() {
    let script = turn_script(&json!(["one", "unused"]));
    let mut client = RpcChild::spawn(&["--mode", "rpc"], &script);
    let response = client.request(&json!({ "type": "prompt", "message": "hi" }));
    assert_eq!(response["success"], true);
    client.wait_event("agent_end", TIMEOUT);
    let before = client.request(&json!({ "type": "get_state" }));
    let fresh = client.request(&json!({ "type": "new_session" }));
    assert_eq!(fresh["data"], json!({ "cancelled": false }));
    let after = client.request(&json!({ "type": "get_state" }));
    assert_ne!(
        before["data"]["sessionId"], after["data"]["sessionId"],
        "new_session adopts a fresh session"
    );
    assert_eq!(after["data"]["messageCount"], 0);
    client.drain_stderr();
}

#[test]
fn rpc_get_available_models_lists_the_catalog() {
    let mut client = RpcChild::spawn_seeded(
        &["--mode", "rpc", "--no-session"],
        &turn_script(&json!(["unused"])),
        Some(json!({
            "providers": {
                "faux": {
                    "api": "faux",
                    "baseUrl": "http://localhost:0",
                    "apiKey": "sk-faux",
                    "models": [{
                        "id": "faux-1",
                        "name": "Faux Model",
                        "contextWindow": 100_000,
                        "maxTokens": 4_096,
                    }],
                }
            }
        })),
        None,
    );
    let response = client.request(&json!({ "type": "get_available_models" }));
    assert_eq!(response["success"], true, "the response: {response}");
    let models = response["data"]["models"].as_array().cloned().unwrap();
    assert!(
        models.iter().any(|model| model["id"] == "faux-1"),
        "the faux model is available: {models:?}"
    );
    client.drain_stderr();
}

#[test]
fn rpc_eof_settles_and_exits_zero() {
    let script = json!({
        "responses": [
            { "text": "slow", "delayMs": 300 },
            { "text": "after" },
        ],
    });
    let mut client = RpcChild::spawn(&["--mode", "rpc", "--no-session"], &script);
    let response = client.request(&json!({ "type": "prompt", "message": "go" }));
    assert_eq!(response["success"], true);
    client.wait_event("message_start", TIMEOUT);
    drop(client.stdin.take());
    let wait_status = client
        .child
        .wait()
        .expect("the child exits when stdin closes");
    assert!(
        wait_status.success(),
        "stdin close settles the turn and exits 0 (status {wait_status})"
    );
    client.spawn_stderr = None;
}

#[test]
fn rpc_get_session_stats_answers_the_ts_shape() {
    let script = turn_script(&json!(["one"]));
    let mut client = RpcChild::spawn(&["--mode", "rpc"], &script);
    let response = client.request(&json!({ "type": "prompt", "message": "hi" }));
    assert_eq!(response["success"], true);
    client.wait_event("agent_end", TIMEOUT);
    let stats = client.request(&json!({ "type": "get_session_stats" }));
    assert_eq!(stats["success"], true, "the stats response: {stats}");
    let data = &stats["data"];
    assert_eq!(data["userMessages"], 1);
    assert_eq!(data["assistantMessages"], 1);
    assert_eq!(data["totalMessages"], 2);
    assert!(data["sessionId"].is_string());
    assert!(
        data["sessionFile"].is_string(),
        "persisted session reports its file"
    );
    assert!(data["tokens"].is_object());
    client.drain_stderr();
}

/// Regression test: `--mode rpc` must never print the missing-subsystem stub.
#[test]
fn rpc_mode_never_prints_the_missing_subsystem_stub() {
    let mut client = RpcChild::spawn(
        &["--mode", "rpc", "--no-session"],
        &turn_script(&json!(["unused"])),
    );
    // Any answered command proves the transport is live (the stub exited 1).
    let response = client.request(&json!({ "type": "get_state" }));
    assert_eq!(response["success"], true);
    drop(client.stdin.take());
    let wait_status = client.child.wait().expect("exit");
    assert!(
        wait_status.success(),
        "the mode serves the protocol: {wait_status}"
    );
    client.spawn_stderr = None;
}

/// A fresh persisted session leases its file before the engine can write it.
#[test]
fn rpc_fresh_sessions_lease_their_files() {
    let mut client = RpcChild::spawn(&["--mode", "rpc"], &turn_script(&json!(["one"])));
    let response = client.request(&json!({ "type": "prompt", "message": "hi" }));
    assert_eq!(response["success"], true);
    client.wait_event("agent_end", TIMEOUT);
    let stats = client.request(&json!({ "type": "get_session_stats" }));
    let session_file = stats["data"]["sessionFile"]
        .as_str()
        .expect("the persisted session reports its file")
        .to_string();
    let leased = leased_session_files(&client.agent_dir());
    assert!(
        is_leased(&leased, &session_file),
        "the fresh session's file is runtime-leased while the engine is live (leased: {leased:?})"
    );
    drop(client.stdin.take());
    let wait_status = client.child.wait().expect("exit");
    assert!(
        wait_status.success(),
        "eof settles the leased session: {wait_status}"
    );
    client.spawn_stderr = None;
}

/// The `--fork` copy leases its materialized file before the engine writes it.
#[test]
fn rpc_fork_leases_the_materialized_file() {
    let mut source = RpcChild::spawn(&["--mode", "rpc"], &turn_script(&json!(["one"])));
    let response = source.request(&json!({ "type": "prompt", "message": "hi" }));
    assert_eq!(response["success"], true);
    source.wait_event("agent_end", TIMEOUT);
    let stats = source.request(&json!({ "type": "get_session_stats" }));
    let source_file = stats["data"]["sessionFile"]
        .as_str()
        .expect("the source session reports its file")
        .to_string();
    drop(source.stdin.take());
    let wait_status = source.child.wait().expect("the source exits cleanly");
    assert!(
        wait_status.success(),
        "the source session settles: {wait_status}"
    );
    source.spawn_stderr = None;

    let mut forked = RpcChild::spawn(
        &["--mode", "rpc", "--fork", &source_file],
        &turn_script(&json!(["hi there"])),
    );
    let response = forked.request(&json!({ "type": "prompt", "message": "again" }));
    assert_eq!(response["success"], true);
    forked.wait_event("agent_end", TIMEOUT);
    let stats = forked.request(&json!({ "type": "get_session_stats" }));
    let forked_file = stats["data"]["sessionFile"]
        .as_str()
        .expect("the forked session reports its file")
        .to_string();
    assert_ne!(forked_file, source_file, "the fork materialized a new file");
    let leased = leased_session_files(&forked.agent_dir());
    assert!(
        is_leased(&leased, &forked_file),
        "the fork's materialized file is runtime-leased (leased: {leased:?})"
    );
    drop(forked.stdin.take());
    let wait_status = forked.child.wait().expect("exit");
    assert!(
        wait_status.success(),
        "eof settles the forked session: {wait_status}"
    );
    forked.spawn_stderr = None;
}

/// A FAILED whole-session replacement never strands the queued work: the post-turn fold drains it.
#[test]
fn rpc_failed_replacement_restarts_the_queue_pump() {
    let script = json!({ "responses": [
        { "text": "first answer", "delayMs": 300 },
        "steer answer",
    ]});
    let mut client = RpcChild::spawn(&["--mode", "rpc", "--no-session"], &script);
    let response = client.request(&json!({ "type": "prompt", "message": "go" }));
    assert_eq!(response["success"], true);
    client.wait_event("message_start", TIMEOUT);
    let steer = client.request(&json!({ "type": "steer", "message": "steer me" }));
    assert_eq!(steer["success"], true, "the steer queues: {steer}");
    // The crafted header stores a gone cwd, so the switch fails deterministically.
    let bad_file = client.agent_dir().join("bad-cwd-session.jsonl");
    std::fs::write(
        &bad_file,
        concat!(
            "{\"type\":\"session\",\"id\":\"bad-cwd\",",
            "\"timestamp\":\"2026-09-26T00:00:00.000Z\",",
            "\"cwd\":\"/definitely/missing/project\"}\n"
        ),
    )
    .expect("write the crafted session");
    let bad = client.command(&json!({
        "type": "switch_session",
        "sessionPath": bad_file.to_string_lossy()
    }));
    client.drain_stderr();
    let (failed, before) = client.wait_response(&bad, TIMEOUT);
    assert_eq!(
        failed["success"], false,
        "the stale-cwd session fails the switch: {failed}"
    );
    let error = failed["error"].as_str().unwrap_or_default();
    assert!(
        error.contains("Stored session working directory does not exist"),
        "the failure is the crafted stale cwd, not an unrelated refusal: {failed}"
    );
    // The parked row must still deliver: the fold drains it or the pump delivers after the failure.
    let steer_answer_landed = |frame: &Value| {
        if frame.get("type").and_then(Value::as_str) != Some("agent_end") {
            return false;
        }
        frame["messages"].as_array().is_some_and(|messages| {
            messages.iter().any(|message| {
                message["content"]
                    .as_array()
                    .and_then(|content| content.first())
                    .and_then(|part| part.get("text"))
                    .and_then(Value::as_str)
                    .is_some_and(|text| text.contains("steer answer"))
            })
        })
    };
    if before.iter().any(steer_answer_landed) {
        return;
    }
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let timeout_left = deadline.saturating_duration_since(Instant::now());
        assert!(
            !timeout_left.is_zero(),
            "no second turn: the parked steer stranded"
        );
        match client.lines.recv_timeout(timeout_left) {
            Ok(line) => {
                let frame: Value = serde_json::from_str(&line).expect("valid JSON line");
                if steer_answer_landed(&frame) {
                    break;
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                panic!("the parked steer never delivered after the failed switch");
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                panic!("rpc child closed before the parked steer delivered");
            }
        }
    }
}

/// An idle RPC session wakes on a background `bash()` completion
/// (audit #3; TS registers `bash.completed` in every mode): turn 1
/// starts a detached command and settles, and the completion row runs
/// as a second turn with no further client command driving it. The
/// lane must survive a whole-session replacement (the listener serves
/// the live engine's wake).
#[test]
fn rpc_idle_session_runs_a_turn_on_a_background_bash_completion() {
    let mut client = RpcChild::spawn_kernel(
        &["--mode", "rpc", "--no-session"],
        &json!({
            "responses": [
                { "content": [
                    { "type": "toolCall", "name": "ipython",
                      "arguments": { "code": "h = bash(\"sleep 3; echo RPC_BG\")\nprint(\"STARTED\")" } },
                ] },
                "WAITING",
                { "content": [
                    { "type": "toolCall", "name": "ipython",
                      "arguments": { "code": "print(\"WOKEN\", \"RPC_BG\" in h.output())" } },
                ] },
                "RPC WOKEN",
            ],
            "repeatLastResponse": true,
        }),
    );
    // Replace the whole session BEFORE the background lane runs: the
    // wake listener must serve the replacement's engine too.
    let fresh = client.request(&json!({ "type": "new_session" }));
    assert_eq!(fresh["data"], json!({ "cancelled": false }));
    let id = client
        .command(&json!({ "type": "prompt", "message": "run the long command in the background" }));
    let (response, _) = client.wait_response(&id, TIMEOUT);
    assert_eq!(response["success"], true, "the response: {response}");
    // Turn 1 settles on the background command still running.
    client.wait_event("agent_end", TIMEOUT);
    // The completion row arrives unprompted: its turn is the second
    // agent_end (the queue pump delivers the steered row).
    client.wait_event("agent_end", Duration::from_secs(30));
}

/// The 143 exit must not queue behind the replacement's settle.
#[test]
fn rpc_sigterm_during_replacement_exits_promptly() {
    let script = json!({ "responses": [ { "text": "slow", "delayMs": 30_000 } ] });
    let mut client = RpcChild::spawn(&["--mode", "rpc", "--no-session"], &script);
    let response = client.request(&json!({ "type": "prompt", "message": "go" }));
    assert_eq!(response["success"], true);
    client.wait_event("message_start", TIMEOUT);
    // The replacement queues behind the settle; SIGTERM must cut through both.
    client.send(&json!({ "type": "new_session", "id": "t-replace" }));
    let wait_status = std::process::Command::new("kill")
        .arg("-TERM")
        .arg(client.child.id().to_string())
        .status()
        .expect("send SIGTERM");
    assert!(wait_status.success(), "the SIGTERM dispatch succeeded");
    // Event-gated wait: the pipe closes exactly when the child exits.
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        match client.lines.recv_timeout(Duration::from_millis(500)) {
            Ok(_) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                assert!(
                    Instant::now() < deadline,
                    "the signal exit queued behind the replacement's settle"
                );
            }
        }
    }
    let wait_status = client.child.wait().expect("the signal exits the child");
    assert_eq!(wait_status.code(), Some(143), "SIGTERM exits 143");
    client.spawn_stderr = None;
}

/// A deterministic large session fixture (header, harness-digest, user/assistant/
/// toolResult turns, final marker pair) sized to scale the pre-summarizer CPU span.
fn write_corpus_fixture(path: &std::path::Path, size_mib: usize) {
    let home = path.parent().unwrap().parent().unwrap();
    let mut rows: Vec<Value> = Vec::new();
    rows.push(json!({
        "type": "session", "id": "cvis-e2e-corpus", "version": 3,
        "timestamp": "2026-09-16T18:40:16.600Z",
        "cwd": home.display().to_string(), "rlmDepth": 0,
    }));
    let mut counter: u64 = 0;
    let mut parent = String::new();
    let entry = |counter: &mut u64, parent: &mut String, fields: Value| {
        *counter += 1;
        let id = format!("{:08x}", *counter);
        let mut row = fields;
        row["id"] = json!(id);
        row["parentId"] = json!(parent);
        row["timestamp"] = json!(format!(
            "2026-09-16T18:{:02}:{:02}.{:03}Z",
            (*counter / 60) % 60,
            *counter % 60,
            *counter % 1000
        ));
        *parent = id;
        row
    };
    for base in 0..11 {
        let row = entry(
            &mut counter,
            &mut parent,
            json!({
                "customType": "harness_digest",
                "content": format!(
                    "[harness-digest] base note {base}: persistent state summary for the corpus."
                ),
                "type": "custom_message",
            }),
        );
        rows.push(row);
    }
    // ~40KB of assistant text per turn keeps the fixture at `size_mib` MiB.
    let paragraph = "Latency tools daemon terminal kernel parity settle memory viewport \
                     streaming cadence corpus sentinel transcript snapshot roster. "
        .repeat(10);
    let turn_text = paragraph.repeat(90);
    let per_turn = turn_text.len() + 1024;
    let turns = (size_mib * (1 << 20)) / per_turn;
    for turn in 0..turns {
        let row = entry(
            &mut counter,
            &mut parent,
            json!({
                "message": {
                    "role": "user",
                    "content": [{ "type": "text", "text": format!("please do task number {turn}") }],
                    "timestamp": 1_789_584_016_603_i64 + turn as i64,
                },
                "type": "message",
            }),
        );
        rows.push(row);
        let call_id = format!("call_{turn:06}");
        let row = entry(
            &mut counter,
            &mut parent,
            json!({
                "message": {
                    "role": "assistant",
                    "content": [
                        { "type": "thinking", "thinking": format!("task {turn}: run the corpus command") },
                        { "type": "text", "text": turn_text },
                    ],
                    "toolCalls": [{
                        "id": call_id,
                        "name": "ipython",
                        "arguments": { "code": format!("print('corpus {turn}')") },
                    }],
                    "api": "openai-completions",
                    "provider": "prime-inference",
                    "model": "mock-1",
                    "usage": {
                        "input": 100, "output": 20, "cacheRead": 10, "cacheWrite": 0,
                        "totalTokens": 130,
                        "cost": { "input": 0.1, "output": 0.02, "cacheRead": 0, "cacheWrite": 0, "total": 0.12 },
                    },
                    "stopReason": "tool_calls",
                    "timestamp": 1_789_584_016_603_i64 + turn as i64,
                },
                "type": "message",
            }),
        );
        rows.push(row);
        let row = entry(
            &mut counter,
            &mut parent,
            json!({
                "message": {
                    "role": "toolResult",
                    "toolCallId": call_id,
                    "content": [{ "type": "text", "text": format!("corpus {turn}\n[0, 1, 2]\n") }],
                    "isError": false,
                    "timestamp": 1_789_584_016_603_i64 + turn as i64,
                },
                "type": "message",
            }),
        );
        rows.push(row);
        if (turn + 1) % 20 == 0 {
            let row = entry(
                &mut counter,
                &mut parent,
                json!({
                    "customType": "harness_digest",
                    "content": format!(
                        "[harness-digest] note {turn}: persistent state summary for the corpus."
                    ),
                    "type": "custom_message",
                }),
            );
            rows.push(row);
        }
    }
    let row = entry(
        &mut counter,
        &mut parent,
        json!({
            "message": {
                "role": "user",
                "content": [{ "type": "text", "text": "final marker request" }],
                "timestamp": 1_789_584_016_603_i64,
            },
            "type": "message",
        }),
    );
    rows.push(row);
    let row = entry(
        &mut counter,
        &mut parent,
        json!({
            "message": {
                "role": "assistant",
                "content": [
                    { "type": "thinking", "thinking": "final marker" },
                    { "type": "text", "text": "CVIS-E2E-TAIL end of corpus." },
                ],
                "api": "openai-completions",
                "provider": "prime-inference",
                "model": "mock-1",
                "usage": {
                    "input": 100, "output": 20, "cacheRead": 10, "cacheWrite": 0,
                    "totalTokens": 130,
                    "cost": { "input": 0.1, "output": 0.02, "cacheRead": 0, "cacheWrite": 0, "total": 0.12 },
                },
                "stopReason": "stop",
                "timestamp": 1_789_584_016_603_i64,
            },
            "type": "message",
        }),
    );
    rows.push(row);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut text = String::new();
    for row in rows {
        text.push_str(&serde_json::to_string(&row).unwrap());
        text.push('\n');
    }
    std::fs::write(path, text).unwrap();
}

/// One timestamped RPC child: each frame records the `Instant` its chunk arrived.
struct TimedRpcChild {
    child: std::process::Child,
    stdin: std::process::ChildStdin,
    frames: Option<std::sync::mpsc::Receiver<(std::time::Instant, Value)>>,
    /// Held while the reader is deferred (the stalled-reader oracle).
    pending_stdout: Option<std::process::ChildStdout>,
    next_id: u64,
    /// Held so the tempdir (the child's cwd) outlives the child: Drop reaps first.
    _home: tempfile::TempDir,
}

impl TimedRpcChild {
    fn spawn(fixture: &std::path::Path, script: &Value) -> TimedRpcChild {
        let mut child = Self::spawn_stalled(fixture, script);
        child.begin_reading();
        child
    }

    /// Spawn against a live HTTP provider seeded in `models.json` (no faux script).
    fn spawn_with_models(fixture: &std::path::Path, models: &Value) -> TimedRpcChild {
        let mut child = Self::spawn_inner(fixture, None, Some(models));
        child.begin_reading();
        child
    }

    /// Spawn with the reader deferred (stdout held unread until `begin_reading`).
    fn spawn_stalled(fixture: &std::path::Path, script: &Value) -> TimedRpcChild {
        Self::spawn_inner(fixture, Some(script), None)
    }

    fn spawn_inner(
        fixture: &std::path::Path,
        script: Option<&Value>,
        models: Option<&Value>,
    ) -> TimedRpcChild {
        let home = tempfile::TempDir::new().unwrap();
        let agent_dir = home.path().join("agent");
        if let Some(models) = models {
            std::fs::create_dir_all(&agent_dir).unwrap();
            std::fs::write(agent_dir.join("models.json"), models.to_string()).unwrap();
        }
        let bin = env!("CARGO_BIN_EXE_prime-agent");
        let mut command = Command::new(bin);
        command
            .args(["--mode", "rpc", "--resume", fixture.to_str().unwrap()])
            .env("HOME", home.path())
            .env("PRIME_AGENT_CODING_AGENT_DIR", &agent_dir)
            .env("RUST_LOG", "error")
            .current_dir(home.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if models.is_some() {
            command.env("PRIME_AGENT_KERNEL_PYTHON", RpcChild::kernel_python());
        }
        if let Some(script) = script {
            command.env("PRIME_AGENT_FAUX_SCRIPT", script.to_string());
        } else {
            command.env_remove("PRIME_AGENT_FAUX_SCRIPT");
        }
        let mut child = command.spawn().expect("binary present");
        let stdin = child.stdin.take().expect("stdin piped");
        let stdout = child.stdout.take().expect("stdout piped");
        let stderr = child.stderr.take().expect("stderr piped");
        // The child's stderr must drain: an undrained pipe fills and blocks its next log write.
        std::thread::spawn(move || {
            use std::io::Read;
            let mut sink = [0u8; 8192];
            let mut stderr = stderr;
            while matches!(stderr.read(&mut sink), Ok(n) if n > 0) {}
        });
        TimedRpcChild {
            child,
            stdin,
            frames: None,
            pending_stdout: Some(stdout),
            next_id: 0,
            _home: home,
        }
    }

    fn begin_reading(&mut self) {
        let (tx, frames) = std::sync::mpsc::channel();
        let stdout = self.pending_stdout.take().expect("reader started once");
        std::thread::spawn(move || {
            use std::io::Read;
            let mut stdout = stdout;
            let mut buf: Vec<u8> = Vec::new();
            let mut chunk = vec![0u8; 65536].into_boxed_slice();
            loop {
                match stdout.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let arrived = Instant::now();
                        buf.extend_from_slice(&chunk[..n]);
                        while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                            let line: Vec<u8> = buf.drain(..=pos).collect();
                            let line = String::from_utf8_lossy(&line).trim().to_owned();
                            if line.is_empty() {
                                continue;
                            }
                            let frame: Value =
                                serde_json::from_str(&line).expect("valid JSON line");
                            if tx.send((arrived, frame)).is_err() {
                                return;
                            }
                        }
                    }
                }
            }
        });
        self.frames = Some(frames);
    }

    fn send(&mut self, frame: &Value) {
        let mut line = serde_json::to_string(frame).unwrap();
        line.push('\n');
        self.stdin.write_all(line.as_bytes()).unwrap();
        self.stdin.flush().unwrap();
    }

    fn command(&mut self, command: &Value) -> (String, Instant) {
        self.next_id += 1;
        let id = format!("t-{}", self.next_id);
        let mut frame = command.clone();
        frame["id"] = json!(id);
        let sent = Instant::now();
        self.send(&frame);
        (id, sent)
    }

    /// Read frames until an event of `event_type` arrives (failing if `response`
    /// or `compaction_end` overtakes it).
    fn wait_event(&mut self, event_type: &str, timeout: Duration) -> (Value, Vec<Value>) {
        let deadline = Instant::now() + timeout;
        let mut earlier = Vec::new();
        let frames = self.frames.as_ref().expect("reader started");
        loop {
            let timeout_left = deadline.saturating_duration_since(Instant::now());
            assert!(
                !timeout_left.is_zero(),
                "timed out waiting for event {event_type} (earlier: {earlier:?})"
            );
            match frames.recv_timeout(timeout_left) {
                Ok((_, frame)) => {
                    if frame.get("type").and_then(Value::as_str) == Some(event_type) {
                        return (frame, earlier);
                    }
                    earlier.push(frame);
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    panic!("timed out waiting for event {event_type} (earlier: {earlier:?})")
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    panic!("rpc child closed before event {event_type} (earlier: {earlier:?})")
                }
            }
        }
    }

    /// Read frames until `id`'s response, with the events before it and their instants.
    fn wait_response(&mut self, id: &str, timeout: Duration) -> (Value, Vec<(Instant, Value)>) {
        let deadline = Instant::now() + timeout;
        let mut events = Vec::new();
        let frames = self.frames.as_ref().expect("reader started");
        loop {
            let timeout_left = deadline.saturating_duration_since(Instant::now());
            assert!(!timeout_left.is_zero(), "timed out waiting for {id}");
            match frames.recv_timeout(timeout_left) {
                Ok((arrived, frame)) => {
                    if frame.get("type").and_then(Value::as_str) == Some("response")
                        && frame.get("id").and_then(Value::as_str) == Some(id)
                    {
                        return (frame, events);
                    }
                    events.push((arrived, frame));
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    panic!("timed out waiting for response {id} (events: {events:?})")
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    panic!("rpc child closed before {id} answered (events: {events:?})")
                }
            }
        }
    }
}

impl Drop for TimedRpcChild {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A local OpenAI-completions SSE mock that holds every summarizer request on a
/// `Condvar` barrier until the test releases it, letting the test prove causally
/// that `compaction_start` flushes to stdout while the summarizer is blocked.
struct GatedSummarizerMock {
    url: String,
    gate: std::sync::Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
    entered: std::sync::mpsc::Receiver<Vec<u8>>,
}

enum Reply {
    Text(&'static str),
    ToolAtThreshold,
}

impl GatedSummarizerMock {
    fn start(answers: Vec<Reply>) -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind summarizer mock");
        let url = format!(
            "http://127.0.0.1:{}/v1",
            listener.local_addr().expect("local addr").port()
        );
        let gate = std::sync::Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let answers = std::sync::Arc::new(std::sync::Mutex::new(std::collections::VecDeque::from(
            answers,
        )));
        let (entered_tx, entered) = std::sync::mpsc::channel();
        let accept_gate = std::sync::Arc::clone(&gate);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                let gate = std::sync::Arc::clone(&accept_gate);
                let answers = std::sync::Arc::clone(&answers);
                let entered_tx = entered_tx.clone();
                std::thread::spawn(move || {
                    let _ = Self::serve(stream, &gate, &answers, &entered_tx);
                });
            }
        });
        Self { url, gate, entered }
    }

    fn client(&self, fixture: &std::path::Path) -> TimedRpcChild {
        let models = json!({
            "providers": {
                "prime-inference": {
                    "api": "openai-completions",
                    "baseUrl": self.url,
                    "apiKey": "sk-rpc-compact",
                    "models": [{
                        "id": "mock-1",
                        "name": "Mock 1",
                        "api": "openai-completions",
                        "contextWindow": 128_000,
                        "maxTokens": 4096
                    }]
                }
            }
        });
        TimedRpcChild::spawn_with_models(fixture, &models)
    }

    fn release(&self) {
        let (released, wake) = &*self.gate;
        let mut released = released.lock().unwrap();
        *released = true;
        wake.notify_all();
    }

    fn serve(
        mut stream: std::net::TcpStream,
        gate: &(std::sync::Mutex<bool>, std::sync::Condvar),
        answers: &std::sync::Mutex<std::collections::VecDeque<Reply>>,
        entered_tx: &std::sync::mpsc::Sender<Vec<u8>>,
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
            if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                content_length = value.trim().parse().unwrap_or_default();
            }
        }
        let mut body = vec![0u8; content_length];
        reader.read_exact(&mut body)?;
        let _ = entered_tx.send(body);
        {
            let (released, wake) = gate;
            let mut released = released.lock().unwrap();
            while !*released {
                released = wake.wait(released).unwrap();
            }
        }
        let answer = answers
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Reply::Text("unexpected summarizer call"));
        let (delta, finish, usage) = match answer {
            Reply::Text(text) => (
                json!({"role":"assistant","content":text}),
                "stop",
                Value::Null,
            ),
            Reply::ToolAtThreshold => (
                json!({"role":"assistant", "tool_calls":[{
                    "index":0,"id":"call_check","type":"function",
                    "function":{"name":"python_repl","arguments":json!({"code":"print('rpc-tool-' + 'marker')"}).to_string()}
                }]}),
                "tool_calls",
                json!({"prompt_tokens":124_000,"completion_tokens":10,"total_tokens":124_010}),
            ),
        };
        let mut payload = String::new();
        for (delta, finish_reason) in [(delta, Value::Null), (json!({}), json!(finish))] {
            let chunk = json!({
                "usage": if finish_reason.is_null() { Value::Null } else { usage.clone() },
                "id": "chatcmpl-rpc-compact",
                "object": "chat.completion.chunk",
                "created": 1_750_000_000,
                "model": "mock-1",
                "choices": [{ "index": 0, "delta": delta, "finish_reason": finish_reason }],
            });
            let _ = std::fmt::Write::write_fmt(&mut payload, format_args!("data: {chunk}\n\n"));
        }
        payload.push_str("data: [DONE]\n\n");
        stream.write_all(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{payload}"
            )
            .as_bytes(),
        )
    }
}

#[path = "rpc_mode_e2e/auto_compaction.rs"]
mod auto_compaction;

/// The `compaction_start` frame must reach the client BEFORE the pipeline
/// completes: hold the mock summarizer behind a deterministic causal barrier
/// until the client has observed `compaction_start`, then release it and verify
/// `compaction_end` and the `compact` response arrive only after release.
#[test]
fn rpc_compact_flushes_the_start_frame_before_the_pipeline() {
    let home = tempfile::TempDir::new().unwrap();
    let fixture = home.path().join("sess").join("fixture.jsonl");
    write_corpus_fixture(&fixture, 10);
    // The split-turn cut makes two concurrent summarizer calls; the mock
    // holds both behind `release()` and answers one summary each.
    let mock = GatedSummarizerMock::start(vec![
        Reply::Text("corpus history summary: the scale corpus ran"),
        Reply::Text("corpus turn-prefix summary: the final marker"),
    ]);
    let mut client = mock.client(&fixture);
    let (ready, _) = client.command(&json!({ "type": "get_state" }));
    let (_, _) = client.wait_response(&ready, TIMEOUT);
    let (id, _) = client.command(&json!({ "type": "compact" }));

    // Causal barrier: `compaction_start` MUST flush to stdout BEFORE we release
    // the blocked summarizer HTTP calls (otherwise this read times out).
    let (cs_event, earlier) = client.wait_event("compaction_start", TIMEOUT);
    assert!(
        !earlier.iter().any(|frame| {
            matches!(
                frame.get("type").and_then(Value::as_str),
                Some("compaction_end" | "response")
            )
        }),
        "compaction_end/response must not precede compaction_start: {earlier:?}"
    );
    assert_eq!(cs_event["reason"], "requested");
    assert!(
        cs_event.get("result").is_none(),
        "compaction_start carries no result (TS shape)"
    );
    // Prove the compaction pipeline is actually blocked inside the summarizer
    // while `compaction_start` has already arrived, and no terminal frame has
    // landed yet.
    mock.entered
        .recv_timeout(TIMEOUT)
        .expect("summarizer request reached the mock while gated");
    let mut queued_while_gated = Vec::new();
    let frames = client.frames.as_ref().expect("reader");
    while let Ok((_, frame)) = frames.try_recv() {
        queued_while_gated.push(frame);
    }
    assert!(
        !queued_while_gated.iter().any(|frame| {
            matches!(
                frame.get("type").and_then(Value::as_str),
                Some("compaction_end" | "response")
            )
        }),
        "no compaction_end or compact response may arrive before the summarizer is released: {queued_while_gated:?}"
    );

    // Release the summarizer and verify `compaction_end` + the response land.
    mock.release();
    let (response, post_release_events) = client.wait_response(&id, TIMEOUT);
    assert_eq!(response["success"], true, "the response: {response}");
    let result = &response["data"];
    let summary = result["summary"].as_str().expect("the summary");
    assert!(
        summary.contains("corpus history summary: the scale corpus ran")
            && summary.contains("corpus turn-prefix summary: the final marker"),
        "the split-turn compaction composes both summarizer answers: {summary}"
    );
    assert!(
        result["tokensBefore"].is_number(),
        "the CompactionResult shape"
    );
    assert!(
        post_release_events
            .iter()
            .any(|(_, event)| event.get("type").and_then(Value::as_str) == Some("compaction_end")),
        "compaction_end must arrive after releasing the summarizer: {post_release_events:?}"
    );
}

/// The flush is bounded against a stalled reader: with the pipe full the writer
/// blocks mid-write and the compaction must still complete.
#[test]
fn rpc_compact_flush_is_bounded_against_a_stalled_reader() {
    let home = tempfile::TempDir::new().unwrap();
    let fixture = home.path().join("sess").join("fixture.jsonl");
    write_corpus_fixture(&fixture, 10);
    let script = json!({
        // The split-turn cut makes two concurrent summarizer calls; the
        // script queues one response each.
        "responses": [
            { "text": "corpus history summary: the scale corpus ran" },
            { "text": "corpus turn-prefix summary: the final marker" },
        ],
    });
    let mut client = TimedRpcChild::spawn_stalled(&fixture, &script);
    // No reader touches stdout: the response fills the pipe, so the flush retires at the budget.
    let (messages, _) = client.command(&json!({ "type": "get_messages" }));
    let (id, _) = client.command(&json!({ "type": "compact" }));
    // The compaction runs BEHIND the stalled pipe: the durable row's appearance IS
    // the readiness signal (polled, never a fixed sleep).
    let row_deadline = Instant::now() + Duration::from_secs(4);
    let mut compacted_behind_the_stall = false;
    while Instant::now() < row_deadline {
        let session = std::fs::read_to_string(&fixture).expect("session file");
        if session
            .lines()
            .any(|line| line.contains("\"type\":\"compaction\""))
        {
            compacted_behind_the_stall = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        compacted_behind_the_stall,
        "the compaction never ran behind the stalled reader: the flush \
         wedged the command on the reader"
    );
    // The stall drains now: every held frame flows, the compact's response among them.
    let _ = messages;
    client.begin_reading();
    let (response, _) = client.wait_response(&id, TIMEOUT);
    assert_eq!(response["success"], true, "the response: {response}");
}

/// Discussion #4594: on Windows, the startup resume path panicked before
/// `get_state` could answer, because the synchronous session open guard
/// dialed the daemon through the blocking named-pipe client from inside the
/// RPC runtime (a nested `Runtime::block_on`). Resuming `-r` must answer the
/// matching response id instead of exiting 101.
#[test]
fn rpc_disc_4594_startup_resume_answers_get_state() {
    let home = tempfile::TempDir::new().unwrap();
    let mut source = RpcChild::spawn_at(
        home.path(),
        &["--mode", "rpc"],
        &turn_script(&json!(["one"])),
    );
    source.drain_stderr();
    let response = source.request(&json!({ "type": "prompt", "message": "hi" }));
    assert_eq!(
        response["success"], true,
        "the source turn runs: {response}"
    );
    source.wait_event("agent_end", TIMEOUT);
    let source_stats = source.request(&json!({ "type": "get_session_stats" }));
    let saved = source_stats["data"]["sessionFile"]
        .as_str()
        .expect("the source session reports its file")
        .to_string();
    let saved_id = source_stats["data"]["sessionId"]
        .as_str()
        .expect("the source session reports its id")
        .to_string();
    drop(source.stdin.take());
    let wait_status = source.child.wait().expect("the source exits cleanly");
    assert!(wait_status.success(), "the source settles: {wait_status}");
    source.spawn_stderr = None;

    let mut client = RpcChild::spawn_at(
        home.path(),
        &["--mode", "rpc", "--offline", "-r", &saved],
        &turn_script(&json!(["unused"])),
    );
    client.drain_stderr();
    client.send(&json!({ "type": "get_state", "id": "st" }));
    let (state, _) = client.wait_response("st", TIMEOUT);
    assert_eq!(
        state["success"], true,
        "the resumed session answers get_state: {state}"
    );
    assert_eq!(
        state["data"]["sessionId"], saved_id,
        "the saved file is resumed, not a fresh session: {state}"
    );
    assert_eq!(
        state["data"]["messageCount"], 3,
        "the saved file's completed turn is loaded: {state}"
    );
    drop(client.stdin.take());
    let wait_status = client.child.wait().expect("exit");
    assert!(
        wait_status.success(),
        "eof settles the resumed session: {wait_status}"
    );
    client.spawn_stderr = None;
}

/// Discussion #4594's second startup selector: `--continue` picks the saved
/// session through the same synchronous open guard and must answer
/// `get_state` with the matching response id.
#[test]
fn rpc_disc_4594_startup_continue_answers_get_state() {
    let home = tempfile::TempDir::new().unwrap();
    let mut source = RpcChild::spawn_at(
        home.path(),
        &["--mode", "rpc"],
        &turn_script(&json!(["one"])),
    );
    source.drain_stderr();
    let response = source.request(&json!({ "type": "prompt", "message": "hi" }));
    assert_eq!(
        response["success"], true,
        "the source turn runs: {response}"
    );
    source.wait_event("agent_end", TIMEOUT);
    let source_stats = source.request(&json!({ "type": "get_session_stats" }));
    let saved = source_stats["data"]["sessionFile"]
        .as_str()
        .expect("the source session reports its file")
        .to_string();
    drop(source.stdin.take());
    let wait_status = source.child.wait().expect("the source exits cleanly");
    assert!(wait_status.success(), "the source settles: {wait_status}");
    source.spawn_stderr = None;

    let mut client = RpcChild::spawn_at(
        home.path(),
        &["--mode", "rpc", "--offline", "--continue"],
        &turn_script(&json!(["unused"])),
    );
    client.drain_stderr();
    client.send(&json!({ "type": "get_state", "id": "st" }));
    let (state, _) = client.wait_response("st", TIMEOUT);
    assert_eq!(
        state["success"], true,
        "the continued session answers get_state: {state}"
    );
    assert_eq!(
        state["data"]["sessionFile"], saved,
        "--continue picked the only saved session: {state}"
    );
    assert_eq!(
        state["data"]["messageCount"], 3,
        "the saved file's completed turn is loaded: {state}"
    );
    drop(client.stdin.take());
    let wait_status = client.child.wait().expect("exit");
    assert!(
        wait_status.success(),
        "eof settles the continued session: {wait_status}"
    );
    client.spawn_stderr = None;
}

/// Discussion #4594's lost-reply case: switching to a different saved file
/// runs the open guard inside the RPC runtime, which panicked a Tokio worker
/// and swallowed the `switch` response entirely (exit 0 after EOF, no reply).
/// The switch must answer its matching command id and adopt the target file.
#[test]
fn rpc_disc_4594_switch_session_answers_the_matching_id() {
    let home = tempfile::TempDir::new().unwrap();
    let mut client = RpcChild::spawn_at(
        home.path(),
        &["--mode", "rpc", "--offline"],
        &turn_script(&json!(["one"])),
    );
    client.drain_stderr();
    let response = client.request(&json!({ "type": "prompt", "message": "hi" }));
    assert_eq!(response["success"], true, "the first turn runs: {response}");
    client.wait_event("agent_end", TIMEOUT);
    let before = client.request(&json!({ "type": "get_state" }));

    let other = home
        .path()
        .join("agent")
        .join("disc-4594-switch-target.jsonl");
    let header = json!({
        "type": "session",
        "id": "disc-4594-switch-target",
        "timestamp": "2026-12-14T00:00:00.000Z",
        "cwd": home.path().to_string_lossy(),
    });
    std::fs::create_dir_all(other.parent().unwrap()).unwrap();
    std::fs::write(&other, format!("{header}\n")).unwrap();

    client.send(&json!({
        "type": "switch_session",
        "id": "switch",
        "sessionPath": other.to_string_lossy()
    }));
    let (switch, _) = client.wait_response("switch", TIMEOUT);
    assert_eq!(
        switch["success"], true,
        "the different-file switch answers instead of panicking: {switch}"
    );
    assert_eq!(switch["data"], json!({ "cancelled": false }));

    let after = client.request(&json!({ "type": "get_state" }));
    assert_ne!(
        before["data"]["sessionId"], after["data"]["sessionId"],
        "the engine adopted the switched file: {after}"
    );
    assert_eq!(
        after["data"]["messageCount"], 0,
        "the switched file carries no messages: {after}"
    );
    drop(client.stdin.take());
    let wait_status = client.child.wait().expect("exit");
    assert!(
        wait_status.success(),
        "eof settles the switched session: {wait_status}"
    );
    client.spawn_stderr = None;
}

/// The prompt-admitted `/compact`'s frames ride the prompt-response buffer (TS
/// `promptResponsePending`) and publish AFTER the response.
#[test]
fn rpc_prompt_admitted_compact_frames_flush_after_the_response() {
    let home = tempfile::TempDir::new().unwrap();
    let fixture = home.path().join("sess").join("fixture.jsonl");
    write_corpus_fixture(&fixture, 10);
    let script = json!({
        // The split-turn cut makes two concurrent summarizer calls; the
        // script queues one response each.
        "responses": [
            { "text": "corpus history summary: the scale corpus ran" },
            { "text": "corpus turn-prefix summary: the final marker" },
        ],
    });
    let mut client = TimedRpcChild::spawn(&fixture, &script);
    let (id, _) = client.command(&json!({ "type": "prompt", "message": "/compact" }));
    // Collect every frame until the response and both compaction frames arrive.
    let deadline = Instant::now() + TIMEOUT;
    let mut seen: Vec<Value> = Vec::new();
    loop {
        let timeout_left = deadline.saturating_duration_since(Instant::now());
        assert!(
            !timeout_left.is_zero(),
            "timed out waiting for the prompt-admitted compact's frames"
        );
        match client
            .frames
            .as_ref()
            .expect("reader started")
            .recv_timeout(timeout_left)
        {
            Ok((_, frame)) => {
                seen.push(frame);
                let seen_response = seen.iter().any(|frame: &Value| {
                    frame.get("type").and_then(Value::as_str) == Some("response")
                        && frame.get("id").and_then(Value::as_str) == Some(&id)
                });
                let has_start = seen.iter().any(|frame: &Value| {
                    frame.get("type").and_then(Value::as_str) == Some("compaction_start")
                });
                let has_end = seen.iter().any(|frame: &Value| {
                    frame.get("type").and_then(Value::as_str) == Some("compaction_end")
                });
                if seen_response && has_start && has_end {
                    break;
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                panic!(
                    "timed out mid-collection (seen: {:?})",
                    seen.iter().map(|f| f.get("type")).collect::<Vec<_>>()
                )
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                panic!("rpc child closed before the prompt-admitted compact's frames arrived")
            }
        }
    }
    let position = |kind: &str| {
        seen.iter()
            .position(|frame: &Value| frame.get("type").and_then(Value::as_str) == Some(kind))
    };
    let response_at = seen
        .iter()
        .position(|frame: &Value| {
            frame.get("type").and_then(Value::as_str) == Some("response")
                && frame.get("id").and_then(Value::as_str) == Some(&id)
        })
        .expect("the prompt response");
    let response = &seen[response_at];
    assert_eq!(response["success"], true, "the response: {response}");
    let start_at = position("compaction_start")
        .expect("the buffered compaction_start flushed with the response window");
    let end_at = position("compaction_end")
        .expect("the buffered compaction_end flushed with the response window");
    assert!(
        response_at < start_at,
        "the TS promptResponsePending contract: the prompt response (at {response_at}) \
         must precede the buffered compaction_start (at {start_at})"
    );
    assert!(
        start_at < end_at,
        "compaction_end (at {end_at}) must follow compaction_start (at {start_at})"
    );
    assert_eq!(seen[start_at]["reason"], "requested");
}
