#![cfg(unix)]
#![warn(clippy::allow_attributes_without_reason)]

mod support;

use std::os::unix::net::UnixListener;

use pa_tui::interactive::{HeadlessPlan, HeadlessStep};
use serde_json::{json, Value};

use support::{
    create_response, detach_response, options, run_headless, serve_connection, write_json, Request,
};

struct MockSession {
    model: Value,
    levels: Vec<String>,
    level: String,
    fail_state_after_switch: bool,
}

fn reasoning_session() -> MockSession {
    MockSession {
        model: json!({ "id": "glm-5.3", "name": "GLM 5.3", "provider": "zai", "reasoning": true }),
        levels: vec![
            "off".to_string(),
            "minimal".to_string(),
            "low".to_string(),
            "medium".to_string(),
            "high".to_string(),
        ],
        level: "medium".to_string(),
        fail_state_after_switch: false,
    }
}

fn plain_session() -> MockSession {
    MockSession {
        model: json!({
            "id": "gpt-4o-mini",
            "name": "GPT 4o mini",
            "provider": "openai",
            "reasoning": false
        }),
        levels: vec!["off".to_string()],
        level: "off".to_string(),
        fail_state_after_switch: false,
    }
}

impl MockSession {
    fn bind(self, socket: &std::path::Path) -> MockSupervisor {
        MockSupervisor {
            listener: UnixListener::bind(socket).expect("bind mock socket"),
            session: self,
        }
    }
}

struct MockSupervisor {
    listener: UnixListener,
    session: MockSession,
}

impl MockSupervisor {
    fn serve(mut self) {
        let (stream, _) = self.listener.accept().expect("accept");
        let mut state_reads_fail = false;
        serve_connection(stream, &[], |writer, Request { id, kind, command }| {
            match kind {
                "create" => {
                    write_json(writer, &create_response(id));
                }
                "attach" => {
                    write_json(writer, &self.attach_data(id));
                }
                "get_state" | "get_connection_state" => {
                    if state_reads_fail {
                        write_json(
                            writer,
                            &json!({
                                "type": "response",
                                "id": id,
                                "command": kind,
                                "success": false,
                                "error": "the state read failed",
                            }),
                        );
                    } else {
                        write_json(writer, &self.state_data(id, kind));
                    }
                }
                "set_thinking_level" => {
                    if let Some(level) = command.get("level").and_then(Value::as_str) {
                        self.session.level = level.to_string();
                    }
                    state_reads_fail = self.session.fail_state_after_switch;
                    write_json(
                        writer,
                        &json!({
                            "type": "response",
                            "id": id,
                            "command": "set_thinking_level",
                            "success": true,
                            "data": null,
                        }),
                    );
                }
                "detach" => {
                    write_json(writer, &detach_response(id));
                }
                _ => return false,
            }
            true
        });
    }

    fn attach_data(&self, id: &str) -> Value {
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
                    "state": {
                        "activeSessionId": "s1",
                        "cwd": "/tmp",
                        "sessionId": "sess-1",
                        "sessionName": "effort session",
                        "model": self.session.model,
                        "thinkingLevel": self.session.level,
                        "availableThinkingLevels": self.session.levels,
                        "serviceTier": "auto",
                        "isStreaming": false,
                        "isCompacting": false,
                        "sessionActions": { "queuedCount": 0, "steering": [], "followUps": [] },
                    },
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

    fn state_data(&self, id: &str, command: &str) -> Value {
        json!({
            "type": "response",
            "id": id,
            "command": command,
            "success": true,
            "data": {
                "model": self.session.model,
                "thinkingLevel": self.session.level,
                "availableThinkingLevels": self.session.levels,
                "isStreaming": false,
                "isCompacting": false,
                "sessionActions": { "queuedCount": 0, "steering": [], "followUps": [] },
            },
        })
    }
}

fn run_plan(session: MockSession, steps: Vec<HeadlessStep>) -> Vec<String> {
    let outcome = run_headless(
        HeadlessPlan {
            steps,
            width: 100,
            height: 30,
        },
        options,
        |socket| {
            let supervisor = session.bind(socket);
            move || supervisor.serve()
        },
    );
    outcome.frames
}

#[test]
fn effort_command_moves_the_tray_model_label() {
    let steps = vec![
        HeadlessStep::Submit("/effort high".to_string()),
        HeadlessStep::WaitRender {
            needle: "glm-5.3:high".to_string(),
            timeout_ms: 10_000,
        },
        HeadlessStep::WaitMs(200),
    ];
    let frames = run_plan(reasoning_session(), steps);
    assert!(
        frames.iter().any(|frame| frame.contains("glm-5.3:medium")),
        "the attach state seeds the level suffix:\n{}",
        frames.join("\n---\n")
    );
    let switched = frames
        .iter()
        .rev()
        .find(|frame| frame.contains("Thinking level: high"))
        .expect("the switch's status note rendered");
    assert!(
        switched.contains("glm-5.3:high"),
        "the tray label follows the switch:\n{switched}"
    );
    assert!(
        !switched.contains("glm-5.3:medium"),
        "the pre-switch label is gone:\n{switched}"
    );
}

#[test]
fn effort_switch_with_failed_state_read_never_keeps_the_stale_suffix() {
    let mut session = reasoning_session();
    session.fail_state_after_switch = true;
    let steps = vec![
        HeadlessStep::Submit("/effort high".to_string()),
        HeadlessStep::WaitRender {
            needle: "Thinking level: high".to_string(),
            timeout_ms: 10_000,
        },
        HeadlessStep::WaitMs(200),
    ];
    let frames = run_plan(session, steps);
    let switched = frames
        .iter()
        .rev()
        .find(|frame| frame.contains("Thinking level: high"))
        .expect("the switch's status note rendered");
    assert!(
        switched.contains("glm-5.3:high"),
        "the failed read falls back to the requested level:\n{switched}"
    );
    assert!(
        !switched.contains("glm-5.3:medium"),
        "the pre-switch suffix never survives a switch:\n{switched}"
    );
}

#[test]
fn tray_label_stays_bare_without_reasoning() {
    let steps = vec![HeadlessStep::WaitRender {
        needle: "gpt-4o-mini".to_string(),
        timeout_ms: 10_000,
    }];
    let frames = run_plan(plain_session(), steps);
    let all = frames.join("\n---\n");
    assert!(
        frames.iter().any(|frame| frame.contains("gpt-4o-mini")),
        "the bare model id renders in the tray:\n{all}"
    );
    assert!(
        !all.contains("gpt-4o-mini:"),
        "a model without reasoning never carries an effort suffix:\n{all}"
    );
}
