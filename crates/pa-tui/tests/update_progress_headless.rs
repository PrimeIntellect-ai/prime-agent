#![cfg(unix)]

mod support;

use std::io::{BufRead, BufReader};
use std::net::Shutdown;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::mpsc;
use std::time::Duration;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use pa_tui::interactive::{run_interactive, HeadlessPlan, HeadlessStep, SessionSelection, UiMode};
use pa_tui::update_command::{UpdateCommands, UpdateCommandsHandle, UpdateRunFuture};
use serde_json::{json, Value};
use support::{attach_response, write_json};

const UPDATE_RESULT: &str = "9.9.9-test";
const UPDATE_DELAY: Duration = Duration::from_millis(2400);

struct DelayedUpdate {
    delay: Duration,
}

impl UpdateCommands for DelayedUpdate {
    fn run_update(&self) -> UpdateRunFuture {
        let delay = self.delay;
        Box::pin(async move {
            tokio::time::sleep(delay).await;
            Ok(UPDATE_RESULT.to_string())
        })
    }
}

struct FactoryActivityUpdate {
    ready: std::sync::Arc<tokio::sync::Notify>,
}

impl UpdateCommands for FactoryActivityUpdate {
    fn run_update(&self) -> UpdateRunFuture {
        let ready = self.ready.clone();
        Box::pin(async move {
            ready.notified().await;
            Ok(UPDATE_RESULT.to_string())
        })
    }
}

enum CloseTrigger {
    Never,
    AfterAttach,
    AfterPrompt,
    FactoryActivity(std::sync::Arc<tokio::sync::Notify>),
}

fn delayed_update(delay: Duration) -> UpdateCommandsHandle {
    UpdateCommandsHandle(std::sync::Arc::new(DelayedUpdate { delay }))
}

fn enter() -> KeyEvent {
    KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)
}

fn daemon_hello() -> Value {
    json!({
        "type": "daemon_hello",
        "protocol": { "name": "prime-agent.daemon", "version": 7 },
        "serverCapabilities": [],
        "clientId": "update-progress-test",
    })
}

fn success_response(id: &str, command: &str) -> Value {
    json!({
        "type": "response",
        "id": id,
        "command": command,
        "success": true,
        "data": {},
    })
}

fn accept(listener: &UnixListener) -> UnixStream {
    listener
        .set_nonblocking(true)
        .expect("nonblocking listener");
    let deadline = std::time::Instant::now() + Duration::from_secs(8);
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false).expect("blocking connection");
                return stream;
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(
                    std::time::Instant::now() < deadline,
                    "daemon accept timed out"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(error) => panic!("accept daemon connection: {error}"),
        }
    }
}

fn serve_requests(
    stream: UnixStream,
    close_trigger: &CloseTrigger,
    mut on_attach: impl FnMut(&mut UnixStream, &str),
) {
    let mut writer = stream.try_clone().expect("clone daemon writer");
    let mut reader = BufReader::new(stream);
    write_json(&mut writer, &daemon_hello());
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let Ok(request) = serde_json::from_str::<Value>(line.trim()) else {
            continue;
        };
        let id = request
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let command = request.get("command").cloned().unwrap_or(Value::Null);
        let kind = command
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if kind == "attach" {
            on_attach(&mut writer, id);
            if matches!(close_trigger, CloseTrigger::AfterAttach) {
                write_json(&mut writer, &daemon_closing());
                break;
            }
            continue;
        }
        if kind == "factory_activity" {
            if let CloseTrigger::FactoryActivity(ready) = close_trigger {
                write_json(&mut writer, &daemon_closing());
                ready.notify_one();
                std::thread::sleep(Duration::from_millis(150));
                write_json(&mut writer, &success_response(id, kind));
                break;
            }
        }
        write_json(&mut writer, &success_response(id, kind));
        if matches!(close_trigger, CloseTrigger::AfterPrompt)
            && matches!(kind, "prompt" | "prompt_and_wait")
        {
            write_json(&mut writer, &daemon_closing());
            break;
        }
    }
}

fn daemon_closing() -> Value {
    let sessions = (0..128)
        .map(|index| json!({ "name": format!("resident-session-{index:03}") }))
        .collect::<Vec<_>>();
    json!({
        "type": "daemon_closing",
        "reason": "update",
        "payload": {
            "resume": true,
            "updateId": "update-test",
            "sessions": sessions,
        },
    })
}

fn update_start_steps() -> Vec<HeadlessStep> {
    vec![
        HeadlessStep::Submit("/update".to_string()),
        HeadlessStep::WaitRender {
            needle: "Update Prime Agent".to_string(),
            timeout_ms: 10_000,
        },
        HeadlessStep::Key(enter()),
        HeadlessStep::WaitRender {
            needle: "downloading and installing".to_string(),
            timeout_ms: 10_000,
        },
        HeadlessStep::WaitMs(600),
    ]
}

fn update_plan() -> HeadlessPlan {
    let mut steps = update_start_steps();
    steps.push(HeadlessStep::Submit(
        "close the daemon for the update".to_string(),
    ));
    HeadlessPlan {
        steps,
        width: 120,
        height: 36,
    }
}

fn queued_close_plan() -> HeadlessPlan {
    let mut steps = update_start_steps();
    steps.extend([
        HeadlessStep::Submit("/factory off".to_string()),
        HeadlessStep::WaitRender {
            needle: "reconnecting".to_string(),
            timeout_ms: 10_000,
        },
        HeadlessStep::WaitGone {
            needle: "Updating Prime Agent".to_string(),
            timeout_ms: 10_000,
        },
    ]);
    HeadlessPlan {
        steps,
        width: 120,
        height: 36,
    }
}

fn assert_update_progress(frames: &[String]) {
    let progress = frames
        .iter()
        .filter_map(|frame| {
            let lines = frame
                .lines()
                .filter(|line| {
                    line.contains("Updating Prime Agent")
                        || line.contains("Updating — downloading and installing the latest build…")
                        || line.contains("reconnecting")
                })
                .collect::<Vec<_>>();
            (!lines.is_empty()).then_some(lines)
        })
        .collect::<Vec<_>>();
    assert!(!progress.is_empty(), "the live update loader renders");
    assert!(
        progress.iter().all(|lines| lines.len() == 1),
        "each frame contains one update line: {progress:?}"
    );
    let rendered = frames.join("\n");
    for phase in [
        "downloading and installing",
        "restarting daemon",
        "reconnecting",
    ] {
        assert!(
            rendered.contains(phase),
            "the {phase} phase renders: {rendered}"
        );
    }
    let spinner_frames = frames
        .iter()
        .filter_map(|frame| {
            frame
                .lines()
                .find(|line| line.contains("Updating Prime Agent — downloading and installing"))
                .and_then(|line| line.split_whitespace().next())
        })
        .collect::<std::collections::HashSet<_>>();
    assert!(
        spinner_frames.len() >= 3,
        "the quiet install interval advances the update spinner: {spinner_frames:?}"
    );
    assert!(
        !rendered.contains("resident-session-"),
        "update session names never enter the transcript"
    );
    assert!(
        !rendered.contains("Updating — downloading and installing the latest build…"),
        "the permanent update progress note is not stacked under the live loader"
    );
    let final_frame = frames.last().expect("final frame");
    assert!(
        final_frame.contains(&format!("Updated to {UPDATE_RESULT}")),
        "local completion leaves one concise result row"
    );
    assert!(!final_frame.contains("Updating Prime Agent"));
    assert_eq!(final_frame.matches("Updated to ").count(), 1);
}

fn run_scenario(
    plan: HeadlessPlan,
    update: UpdateCommandsHandle,
    close_trigger: CloseTrigger,
    bind_delay: Duration,
) -> Vec<String> {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let socket = dir.path().join("daemon.sock");
    let listener = UnixListener::bind(&socket).expect("bind first generation");
    let (server_done_tx, server_done_rx) = mpsc::channel();
    let (second_stream_tx, second_stream_rx) = mpsc::channel();
    let server_socket = socket.clone();
    let server = std::thread::spawn(move || {
        let first = accept(&listener);
        serve_requests(first, &close_trigger, move |writer, id| {
            write_json(writer, &attach_response(id, "update session"));
        });
        drop(listener);
        std::fs::remove_file(&server_socket).expect("remove first socket");
        std::thread::sleep(bind_delay);
        let next = UnixListener::bind(&server_socket).expect("bind restarted daemon");
        let next_stream = accept(&next);
        let shutdown_stream = next_stream
            .try_clone()
            .expect("clone restarted daemon stream");
        let _ = second_stream_tx.send(shutdown_stream);
        serve_requests(next_stream, &CloseTrigger::Never, |writer, id| {
            write_json(writer, &attach_response(id, "update session"));
        });
        let _ = server_done_tx.send(());
    });

    let mut options = support::options(socket);
    options.session = SessionSelection::Attach("s1".to_string());
    options.update_commands = Some(update);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let outcome = runtime.block_on(async {
        tokio::time::timeout(
            Duration::from_secs(20),
            Box::pin(run_interactive(options, UiMode::Headless(plan))),
        )
        .await
        .expect("headless update run timed out")
        .expect("headless update run")
    });
    runtime.shutdown_timeout(Duration::from_secs(2));
    second_stream_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("the restarted daemon accepts its reconnect")
        .shutdown(Shutdown::Both)
        .expect("close the test daemon after the UI settles");
    server_done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("daemon generations finish");
    server.join().expect("daemon server thread finishes");
    outcome.frames
}

#[test]
fn update_progress_replaces_one_idle_spinner_and_headless_settle_waits_for_the_result() {
    let frames = run_scenario(
        update_plan(),
        delayed_update(UPDATE_DELAY),
        CloseTrigger::AfterPrompt,
        Duration::from_millis(300),
    );
    assert_update_progress(&frames);
}

#[test]
fn update_result_before_reattach_survives_the_transcript_resync() {
    let frames = run_scenario(
        update_plan(),
        delayed_update(Duration::from_millis(1000)),
        CloseTrigger::AfterPrompt,
        Duration::from_millis(1800),
    );
    assert_update_progress(&frames);
}

#[test]
fn queued_update_close_and_outcome_keep_the_local_result_after_reattach() {
    let ready = std::sync::Arc::new(tokio::sync::Notify::new());
    let update = UpdateCommandsHandle(std::sync::Arc::new(FactoryActivityUpdate {
        ready: ready.clone(),
    }));
    let frames = run_scenario(
        queued_close_plan(),
        update,
        CloseTrigger::FactoryActivity(ready),
        Duration::from_millis(300),
    );
    let rendered = frames.join("\n");
    assert!(rendered.contains("reconnecting"));
    let final_frame = frames.last().expect("final frame");
    assert!(final_frame.contains(&format!("Updated to {UPDATE_RESULT}")));
    assert_eq!(final_frame.matches("Updated to ").count(), 1);
    assert!(!final_frame.contains("Updating Prime Agent"));
}

#[test]
fn external_update_clears_silently_and_allows_a_later_local_update() {
    let plan = HeadlessPlan {
        steps: vec![
            HeadlessStep::WaitRender {
                needle: "Updating Prime Agent".to_string(),
                timeout_ms: 10_000,
            },
            HeadlessStep::WaitGone {
                needle: "Updating Prime Agent".to_string(),
                timeout_ms: 10_000,
            },
            HeadlessStep::Submit("/update".to_string()),
            HeadlessStep::WaitRender {
                needle: "Update Prime Agent".to_string(),
                timeout_ms: 10_000,
            },
            HeadlessStep::Key(enter()),
            HeadlessStep::WaitRender {
                needle: "Updated to".to_string(),
                timeout_ms: 10_000,
            },
        ],
        width: 120,
        height: 36,
    };
    let frames = run_scenario(
        plan,
        delayed_update(Duration::from_millis(200)),
        CloseTrigger::AfterAttach,
        Duration::from_millis(300),
    );
    let transcript = frames.join("\n");
    assert!(transcript.contains("restarting daemon"));
    assert!(transcript.contains("reconnecting"));
    assert!(!transcript.contains("Reconnected to Prime Agent"));
    assert!(!transcript.contains("resident-session-"));
    let final_frame = frames.last().expect("final frame");
    assert_eq!(final_frame.matches("Updated to").count(), 1);
    let reconnect_frame = frames
        .iter()
        .position(|frame| frame.contains("Updating Prime Agent — reconnecting"))
        .expect("external reconnect status rendered");
    assert!(
        frames[reconnect_frame + 1..]
            .iter()
            .any(|frame| !frame.contains("Updating Prime Agent")),
        "external update status clears before the later local update"
    );
}
