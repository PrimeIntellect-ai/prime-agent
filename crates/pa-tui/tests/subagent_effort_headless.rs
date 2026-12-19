#![cfg(unix)]
#![warn(clippy::allow_attributes_without_reason)]

mod support;

use std::os::unix::net::UnixListener;
use std::sync::{Arc, Mutex};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use pa_tui::interactive::{HeadlessPlan, HeadlessStep};
use serde_json::{json, Value};

use support::{
    create_response, detach_response, options, run_headless, serve_connection, write_json, Request,
};

#[derive(Default)]
struct MockSubagentState {
    subagent_effort: Option<String>,
    seen_levels: Vec<String>,
}

struct MockSupervisor {
    listener: UnixListener,
    state: Arc<Mutex<MockSubagentState>>,
}

impl MockSupervisor {
    fn bind(path: &std::path::Path, state: Arc<Mutex<MockSubagentState>>) -> Self {
        let listener = UnixListener::bind(path).expect("bind mock daemon socket");
        Self { listener, state }
    }

    fn serve(self) {
        let state = Arc::clone(&self.state);
        let (stream, _) = self.listener.accept().expect("accept");
        serve_connection(stream, &[], |writer, Request { id, kind, command }| {
            match kind {
                "create" => write_json(writer, &create_response(id)),
                "attach" => write_json(writer, &attach_data(id, &state)),
                "get_state" | "get_connection_state" => {
                    write_json(writer, &state_data(id, kind, &state));
                }
                "set_subagent_effort" => {
                    let level = command
                        .get("level")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    {
                        let mut guard = state.lock().unwrap();
                        guard.subagent_effort = Some(level.clone());
                        guard.seen_levels.push(level);
                    }
                    write_json(
                        writer,
                        &json!({
                            "type": "response",
                            "id": id,
                            "command": kind,
                            "success": true,
                        }),
                    );
                }
                "detach" => {
                    write_json(writer, &detach_response(id));
                    return false;
                }
                _ => write_json(
                    writer,
                    &json!({
                        "type": "response",
                        "id": id,
                        "command": kind,
                        "success": true,
                        "data": {},
                    }),
                ),
            }
            true
        });
    }
}

fn state_payload(state: &Arc<Mutex<MockSubagentState>>) -> Value {
    let mut payload = json!({
        "activeSessionId": "s1",
        "cwd": "/tmp",
        "sessionId": "sess-1",
        "sessionName": "subagent effort session",
        "model": { "id": "glm-5.3", "name": "GLM 5.3", "provider": "zai", "reasoning": true },
        "thinkingLevel": "medium",
        "availableThinkingLevels": ["off", "low", "medium", "high"],
        "serviceTier": "auto",
        "isStreaming": false,
        "isCompacting": false,
        "sessionActions": { "queuedCount": 0, "steering": [], "followUps": [] },
    });
    if let Some(effort) = state.lock().unwrap().subagent_effort.clone() {
        payload["subagentEffort"] = json!(effort);
    }
    payload
}

fn attach_data(id: &str, state: &Arc<Mutex<MockSubagentState>>) -> Value {
    json!({
        "type": "response",
        "id": id,
        "command": "attach",
        "success": true,
        "data": {
            "protocol": { "name": "prime-agent.daemon", "version": 7 },
            "activeSessionId": "s1",
            "snapshot": {
                "activeSessionId": "s1",
                "summary": { "id": "s1", "cwd": "/tmp" },
                "state": state_payload(state),
                "messages": [],
                "lastEventSequence": 0,
                "lastEventCursor": null,
            },
            "client": { "id": "mock", "capabilities": [] },
            "lastEventSequence": 0,
            "lastEventCursor": null,
        },
    })
}

fn state_data(id: &str, command: &str, state: &Arc<Mutex<MockSubagentState>>) -> Value {
    json!({
        "type": "response",
        "id": id,
        "command": command,
        "success": true,
        "data": state_payload(state),
    })
}

fn key(code: KeyCode) -> HeadlessStep {
    HeadlessStep::Key(KeyEvent::new(code, KeyModifiers::NONE))
}

#[test]
fn subagent_effort_command_applies_directly_opens_picker_and_reports_unknown_level() {
    let state = Arc::new(Mutex::new(MockSubagentState::default()));
    let steps = vec![
        HeadlessStep::Submit("/subagent-effort high".to_string()),
        HeadlessStep::WaitRender {
            needle: "Subagent effort: high".to_string(),
            timeout_ms: 10_000,
        },
        HeadlessStep::Submit("/subagent-effort".to_string()),
        HeadlessStep::WaitRender {
            needle: "Subagent Effort".to_string(),
            timeout_ms: 10_000,
        },
        key(KeyCode::Down),
        key(KeyCode::Enter),
        HeadlessStep::WaitRender {
            needle: "Subagent effort: low".to_string(),
            timeout_ms: 10_000,
        },
        HeadlessStep::Submit("/subagent-effort turbo".to_string()),
        HeadlessStep::WaitRender {
            needle: "Unknown subagent effort 'turbo'".to_string(),
            timeout_ms: 10_000,
        },
    ];

    let state_for_server = Arc::clone(&state);
    let outcome = run_headless(
        HeadlessPlan {
            steps,
            width: 100,
            height: 30,
        },
        options,
        move |socket| {
            let supervisor = MockSupervisor::bind(socket, state_for_server);
            move || supervisor.serve()
        },
    );

    let seen = state.lock().unwrap().seen_levels.clone();
    assert_eq!(seen, vec!["high".to_string(), "low".to_string()]);
    assert!(
        outcome
            .frames
            .iter()
            .any(|frame| frame.contains("Subagent Effort")),
        "expected Subagent Effort picker frame"
    );
    let last = outcome.frames.last().expect("final frame");
    assert!(
        last.contains("Unknown subagent effort 'turbo'"),
        "expected unknown-level error in final frame:\n{last}"
    );
}
