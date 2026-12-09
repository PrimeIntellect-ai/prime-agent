#![cfg(unix)]

mod support;

use std::io::{BufRead, BufReader};
use std::os::unix::net::{UnixListener, UnixStream};
use std::time::Duration;

use pa_tui::interactive::{
    run_interactive, HeadlessPlan, HeadlessStep, InteractiveOptions, UiMode,
};
use serde_json::{json, Value};

use support::{options, write_json};

const STREAM_INTERVAL_MS: u64 = 20;
const STREAM_DELTAS: usize = 130;
const BARRIER_TIMEOUT_MS: u64 = 1200;

fn serve(listener: &UnixListener) {
    let (stream, _) = listener.accept().expect("accept");
    let mut writer = stream.try_clone().expect("clone mock socket");
    let mut reader = BufReader::new(stream);

    write_json(
        &mut writer,
        &json!({
            "type": "daemon_hello",
            "protocol": { "name": "prime-agent.daemon", "version": 7 },
            "serverCapabilities": [],
            "clientId": "mock",
        }),
    );

    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let Ok(envelope) = serde_json::from_str::<Value>(line.trim()) else {
            continue;
        };
        let id = envelope.get("id").and_then(Value::as_str).unwrap_or("");
        let command_type = envelope
            .get("command")
            .and_then(|command| command.get("type"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        match command_type.as_str() {
            "attach" => {
                write_json(&mut writer, &attach_data(id));
                let stream_writer = writer.try_clone().expect("clone stream socket");
                std::thread::spawn(move || stream_reply(stream_writer));
            }
            _ => {
                write_json(
                    &mut writer,
                    &json!({
                        "type": "response",
                        "id": id,
                        "command": command_type,
                        "success": true,
                        "data": {
                            "activeSessionId": "s1",
                            "id": "s1",
                            "sessionId": "sess-1",
                            "sessionFile": "/tmp/sess-1.jsonl",
                        },
                    }),
                );
            }
        }
    }
}

fn stream_reply(mut writer: UnixStream) {
    let event = |payload: Value| {
        json!({
            "type": "session_event",
            "activeSessionId": "s1",
            "event": payload,
        })
    };
    write_json(&mut writer, &event(json!({ "type": "turn_start" })));
    for delta in 0..STREAM_DELTAS {
        std::thread::sleep(Duration::from_millis(STREAM_INTERVAL_MS));
        write_json(
            &mut writer,
            &event(json!({
                "type": "message_update",
                "message": {
                    "role": "assistant",
                    "content": [{ "type": "text", "text": format!("reply delta {delta}") }],
                },
                "assistantMessageEvent": { "type": "text_delta", "delta": " more text" },
            })),
        );
    }
    write_json(&mut writer, &event(json!({ "type": "turn_end" })));
    write_json(&mut writer, &event(json!({ "type": "agent_end" })));
}

fn attach_data(id: &str) -> Value {
    json!({
        "type": "response",
        "id": id,
        "command": "attach",
        "success": true,
        "data": {
            "activeSessionId": "s1",
            "snapshot": {
                "state": {
                    "sessionId": "sess-1",
                    "sessionName": "busy stream session",
                    "isStreaming": false,
                },
                "messages": [],
            },
        },
    })
}

fn run_plan(steps: Vec<HeadlessStep>) -> Vec<String> {
    // Scrub the ambient TMUX variable: its startup notice must not reach the frames.
    std::env::remove_var("TMUX");
    let dir = tempfile::TempDir::new().expect("temp dir");
    let socket = dir.path().join("tui.sock");
    let listener = UnixListener::bind(&socket).expect("bind mock socket");
    let handle = std::thread::spawn(move || serve(&listener));
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let plan = HeadlessPlan {
        steps,
        width: 100,
        height: 30,
    };
    let outcome = runtime
        .block_on(run_interactive(
            InteractiveOptions {
                fullscreen_mouse: false,
                ..options(socket)
            },
            UiMode::Headless(plan),
        ))
        .expect("interactive run");
    handle.join().expect("mock supervisor finished");
    outcome.frames
}

#[test]
fn the_quiet_tick_materializes_autocomplete_while_a_reply_streams() {
    let frames = run_plan(vec![
        HeadlessStep::WaitRender {
            needle: "reply delta".to_string(),
            timeout_ms: BARRIER_TIMEOUT_MS,
        },
        HeadlessStep::Type("/".to_string()),
        HeadlessStep::WaitRender {
            needle: "\u{203a} settings".to_string(),
            timeout_ms: BARRIER_TIMEOUT_MS,
        },
    ]);
    let all = frames.join("\n");
    assert!(
        !all.contains("timed out waiting"),
        "a render barrier timed out: the tick starved while the stream ran:\n{all}"
    );
}

#[test]
fn a_typed_command_burst_submits_as_typed() {
    let mut steps = vec![HeadlessStep::WaitRender {
        needle: "reply delta".to_string(),
        timeout_ms: BARRIER_TIMEOUT_MS,
    }];
    for key in ["/", "n", "a", "m", "e"] {
        steps.push(HeadlessStep::Type(key.to_string()));
        steps.push(HeadlessStep::WaitMs(15));
    }
    steps.push(HeadlessStep::Type("\r".to_string()));
    steps.push(HeadlessStep::WaitRender {
        needle: "Session name: busy stream session".to_string(),
        timeout_ms: BARRIER_TIMEOUT_MS,
    });
    let all = run_plan(steps).join("\n");
    assert!(
        all.contains("Session name: busy stream session"),
        "the burst's Enter completed a mid-burst dropdown instead of submitting /name:\n{all}"
    );
}
