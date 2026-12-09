#![cfg(unix)]
#![warn(clippy::allow_attributes_without_reason)]

mod support;

use std::io::{BufRead, BufReader};
use std::os::unix::net::UnixListener;
use std::sync::{Arc, Mutex};

use pa_tui::interactive::{
    run_interactive, HeadlessPlan, HeadlessStep, InteractiveOptions, UiMode,
};
use serde_json::{json, Value};

use support::{
    attach_response, create_response, options, session_stats_response, write_json,
    write_session_event,
};

const TALL_PLAN_HEIGHT: u16 = 64;

const LONG_RUN_END_DELAY_MS: u64 = 600;

struct MockSupervisor {
    listener: UnixListener,
    bash_requests: Arc<Mutex<Vec<Value>>>,
    side_question_requests: Arc<Mutex<Vec<Value>>>,
    end_delay_ms: u64,
    bash_chunks: Vec<String>,
    bash_end: Option<Value>,
    turn_end_delay_ms: u64,
    update_restart_after_bash: bool,
    foreign_main_run_after_side_run: bool,
    link_closed: Arc<std::sync::atomic::AtomicBool>,
    turn_end_after_bash_ack: bool,
    bang_ack: Arc<(Mutex<bool>, std::sync::Condvar)>,
}

impl MockSupervisor {
    fn bind(socket: &std::path::Path) -> Self {
        MockSupervisor {
            listener: UnixListener::bind(socket).expect("bind mock socket"),
            bash_requests: Arc::new(Mutex::new(Vec::new())),
            side_question_requests: Arc::new(Mutex::new(Vec::new())),
            end_delay_ms: 0,
            bash_chunks: vec!["hi\n".to_string()],
            bash_end: None,
            turn_end_delay_ms: 0,
            update_restart_after_bash: false,
            foreign_main_run_after_side_run: false,
            link_closed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            turn_end_after_bash_ack: false,
            bang_ack: Arc::new((Mutex::new(false), std::sync::Condvar::new())),
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "mock daemon request loop: one match arm per scripted request method"
    )]
    fn serve(self) {
        self.listener
            .set_nonblocking(true)
            .expect("nonblocking mock listener");
        let reconnect_window = std::time::Duration::from_secs(20);
        let idle_window = std::time::Duration::from_millis(1500);
        for connection in 0..5 {
            let window = if connection == 1 && self.update_restart_after_bash {
                reconnect_window
            } else {
                idle_window
            };
            let idle_until = std::time::Instant::now() + window;
            let (stream, _) = loop {
                match self.listener.accept() {
                    Ok(accepted) => break accepted,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        if std::time::Instant::now() >= idle_until {
                            return;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                    Err(_) => return,
                }
            };
            // macOS inherits O_NONBLOCK from the listener on accept; the request loop blocks.
            stream.set_nonblocking(false).expect("blocking mock stream");
            let write_stream = stream.try_clone().expect("clone mock socket");
            let mut writer = write_stream;
            let mut reader = BufReader::new(stream);

            let mut hello = json!({
                "type": "daemon_hello",
                "protocol": { "name": "prime-agent.daemon", "version": 7 },
                "serverCapabilities": [],
                "clientId": "mock",
            });
            if connection > 0 {
                hello["updateResume"] = json!({ "complete": true, "updateId": "update-1" });
            }
            write_json(&mut writer, &hello);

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
                let command = envelope.get("command").cloned().unwrap_or(Value::Null);
                let command_type = command
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                match command_type.as_str() {
                    "create" => {
                        write_json(&mut writer, &create_response(id));
                    }
                    "attach" => {
                        write_json(&mut writer, &attach_response(id, "bash session"));
                    }
                    "get_session_stats" => {
                        write_json(&mut writer, &session_stats_response(id));
                    }
                    "prompt" => {
                        write_json(
                            &mut writer,
                            &json!({
                                "type": "response",
                                "id": id,
                                "command": "prompt",
                                "success": true,
                            }),
                        );
                        if self.turn_end_delay_ms > 0 || self.turn_end_after_bash_ack {
                            let question = command
                                .get("message")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string();
                            write_session_event(&mut writer, &json!({ "type": "turn_start" }));
                            write_session_event(
                                &mut writer,
                                &json!({
                                    "type": "message_start",
                                    "message": { "role": "user", "content": question },
                                }),
                            );
                            write_session_event(
                                &mut writer,
                                &json!({
                                    "type": "message_start",
                                    "message": {
                                        "role": "assistant",
                                        "content": [{ "type": "text", "text": "" }],
                                    },
                                    "assistantMessageEvent": { "type": "start" },
                                }),
                            );
                            write_session_event(
                                &mut writer,
                                &json!({
                                    "type": "message_update",
                                    "message": {
                                        "role": "assistant",
                                        "content": [
                                            { "type": "text", "text": "Let me run the long check." },
                                        ],
                                    },
                                    "assistantMessageEvent": {
                                        "type": "text_delta",
                                        "delta": "Let me run the long check.",
                                    },
                                }),
                            );
                            let mut delayed = writer.try_clone().expect("clone delayed writer");
                            let delay = self.turn_end_delay_ms;
                            let waits_for_ack = self.turn_end_after_bash_ack;
                            let link_closed = self.link_closed.clone();
                            let bang_ack = self.bang_ack.clone();
                            std::thread::spawn(move || {
                                if waits_for_ack {
                                    let (lock, cvar) = &*bang_ack;
                                    let _ = cvar
                                        .wait_timeout_while(
                                            lock.lock().expect("ack lock"),
                                            std::time::Duration::from_secs(60),
                                            |arrived| !*arrived,
                                        )
                                        .expect("ack wait");
                                } else {
                                    std::thread::sleep(std::time::Duration::from_millis(delay));
                                }
                                if link_closed.load(std::sync::atomic::Ordering::SeqCst) {
                                    return;
                                }
                                write_session_event(
                                    &mut delayed,
                                    &json!({
                                        "type": "message_end",
                                        "message": {
                                            "role": "assistant",
                                            "stopReason": "stop",
                                            "content": [
                                                { "type": "text", "text": "Let me run the long check." },
                                            ],
                                        },
                                    }),
                                );
                                write_session_event(&mut delayed, &json!({ "type": "turn_end" }));
                                write_session_event(&mut delayed, &json!({ "type": "agent_end" }));
                            });
                        }
                    }
                    "start_side_question" => {
                        self.side_question_requests
                            .lock()
                            .unwrap()
                            .push(command.clone());
                        let side_question_id = command
                            .get("sideQuestionId")
                            .and_then(Value::as_str)
                            .unwrap_or("sq-1")
                            .to_string();
                        let question = command
                            .get("question")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        write_json(
                            &mut writer,
                            &json!({
                                "type": "response",
                                "id": id,
                                "command": "start_side_question",
                                "success": true,
                                "data": {},
                            }),
                        );
                        write_json(
                            &mut writer,
                            &side_question_event(&side_question_id, &question, "running", ""),
                        );
                        write_json(
                            &mut writer,
                            &side_question_event(&side_question_id, &question, "complete", "four"),
                        );
                    }
                    "execute_bash" => {
                        let command_text = command
                            .get("command")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        let run_id = command
                            .get("runId")
                            .and_then(Value::as_str)
                            .map(str::to_string);
                        let excluded = command
                            .get("excludeFromContext")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        let request_ordinal = {
                            let mut requests = self.bash_requests.lock().unwrap();
                            requests.push(command.clone());
                            requests.len()
                        };
                        write_json(
                            &mut writer,
                            &json!({
                                "type": "response",
                                "id": id,
                                "command": "execute_bash",
                                "success": true,
                                "data": {},
                            }),
                        );
                        let mut start = json!({
                            "type": "bash_start",
                            "command": command_text,
                            "excludeFromContext": excluded,
                        });
                        if let Some(run_id) = &run_id {
                            start["runId"] = json!(run_id);
                            start["transient"] = json!(true);
                        }
                        write_session_event(&mut writer, &start);
                        for chunk in &self.bash_chunks {
                            write_session_event(
                                &mut writer,
                                &json!({ "type": "bash_output", "chunk": chunk }),
                            );
                        }
                        if self.update_restart_after_bash {
                            self.link_closed
                                .store(true, std::sync::atomic::Ordering::SeqCst);
                            write_json(
                                &mut writer,
                                &json!({
                                    "type": "daemon_closing",
                                    "reason": "update",
                                    "payload": {
                                        "resume": true,
                                        "updateId": "update-1",
                                        "estSeconds": 1,
                                        "sessions": [
                                            { "sessionId": "s1", "name": "bash session" },
                                        ],
                                    },
                                }),
                            );
                            break;
                        }
                        let end = self.bash_end.clone().unwrap_or(json!({
                            "type": "bash_end",
                            "exitCode": 0,
                            "cancelled": false,
                            "truncated": false,
                        }));
                        let end = match &run_id {
                            Some(run_id) => {
                                let mut end = end;
                                end["runId"] = json!(run_id);
                                end["transient"] = json!(true);
                                end
                            }
                            None => end,
                        };
                        if self.foreign_main_run_after_side_run && run_id.is_some() {
                            let mut delayed = writer.try_clone().expect("clone delayed writer");
                            std::thread::spawn(move || {
                                std::thread::sleep(std::time::Duration::from_millis(250));
                                write_session_event(
                                    &mut delayed,
                                    &json!({
                                        "type": "bash_start",
                                        "command": "echo main",
                                        "excludeFromContext": false,
                                    }),
                                );
                                write_session_event(
                                    &mut delayed,
                                    &json!({ "type": "bash_output", "chunk": "main-out\n" }),
                                );
                                write_session_event(
                                    &mut delayed,
                                    &json!({
                                        "type": "bash_end",
                                        "exitCode": 0,
                                        "cancelled": false,
                                        "truncated": false,
                                    }),
                                );
                            });
                        }
                        if self.end_delay_ms == 0 {
                            write_session_event(&mut writer, &end);
                        } else {
                            let mut delayed = writer.try_clone().expect("clone delayed writer");
                            std::thread::spawn(move || {
                                std::thread::sleep(std::time::Duration::from_millis(
                                    self.end_delay_ms,
                                ));
                                write_session_event(&mut delayed, &end);
                            });
                        }
                        if self.turn_end_after_bash_ack && request_ordinal == 2 {
                            let (lock, cvar) = &*self.bang_ack;
                            let mut arrived = lock.lock().expect("ack lock");
                            *arrived = true;
                            cvar.notify_all();
                        }
                    }
                    _ => {
                        write_json(
                            &mut writer,
                            &json!({
                                "type": "response",
                                "id": id,
                                "command": command_type,
                                "success": true,
                                "data": {},
                            }),
                        );
                    }
                }
            }
        }
    }
}

fn side_question_event(id: &str, question: &str, status: &str, answer: &str) -> Value {
    json!({
        "type": "side_question_event",
        "activeSessionId": "s1",
        "event": {
            "id": id,
            "question": question,
            "answer": answer,
            "status": status,
        },
    })
}

#[derive(Debug)]
struct RunOutcome {
    frames: Vec<String>,
    bash_requests: Vec<Value>,
    side_question_requests: Vec<Value>,
}

fn run_plan(steps: Vec<HeadlessStep>, end_delay_ms: u64) -> RunOutcome {
    run_plan_with(steps, |supervisor| {
        supervisor.end_delay_ms = end_delay_ms;
    })
}

fn run_plan_with(
    steps: Vec<HeadlessStep>,
    configure: impl FnOnce(&mut MockSupervisor),
) -> RunOutcome {
    // The ambient TMUX variable adds a startup notice; scrub it so runs are the same inside tmux
    // and out.
    std::env::remove_var("TMUX");
    let dir = tempfile::TempDir::new().expect("temp dir");
    let socket = dir.path().join("tui.sock");
    let mut supervisor = MockSupervisor::bind(&socket);
    configure(&mut supervisor);
    let bash_requests = Arc::clone(&supervisor.bash_requests);
    let side_question_requests = Arc::clone(&supervisor.side_question_requests);
    let handle = std::thread::spawn(move || supervisor.serve());

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let plan = HeadlessPlan {
        steps,
        width: 100,
        height: TALL_PLAN_HEIGHT,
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
    let _ = handle.join();
    RunOutcome {
        frames: outcome.frames,
        bash_requests: Arc::try_unwrap(bash_requests).map_or_else(
            |locked| locked.lock().unwrap().clone(),
            |locked| locked.into_inner().unwrap(),
        ),
        side_question_requests: Arc::try_unwrap(side_question_requests).map_or_else(
            |locked| locked.lock().unwrap().clone(),
            |locked| locked.into_inner().unwrap(),
        ),
    }
}

#[test]
fn bang_runs_the_command_and_mounts_the_bash_card() {
    let steps = vec![
        HeadlessStep::Submit("!echo hi".to_string()),
        HeadlessStep::WaitMs(300),
        HeadlessStep::Submit("!!echo quiet".to_string()),
        HeadlessStep::WaitMs(300),
    ];
    let run = run_plan(steps, 0);
    let all = run.frames.join("\n");
    assert!(
        all.contains("$ echo hi"),
        "the ! card's command row rendered:\n{all}"
    );
    assert!(all.contains("hi"), "the streamed output rendered:\n{all}");
    assert!(
        !all.contains("bash \u{b7} done") && !all.contains("bash · done"),
        "the settled card renders no generic tool-card done row:\n{all}"
    );
    assert!(
        all.contains("$ echo quiet"),
        "the !! card's command row rendered:\n{all}"
    );
    assert_eq!(run.bash_requests.len(), 2, "both commands dispatched");
    assert_eq!(
        run.bash_requests[0].get("command").and_then(Value::as_str),
        Some("echo hi"),
        "the command reached the user-bash slot without the ! prefix"
    );
    assert_eq!(
        run.bash_requests[0]
            .get("excludeFromContext")
            .and_then(Value::as_bool),
        Some(false),
        "! output joins the session context"
    );
    assert_eq!(
        run.bash_requests[1]
            .get("excludeFromContext")
            .and_then(Value::as_bool),
        Some(true),
        "!! output stays excluded from the session context"
    );
    assert!(
        run.bash_requests[0].get("transient").is_none()
            && run.bash_requests[0].get("runId").is_none(),
        "main-thread runs are durable (recorded into the session)"
    );
}

#[test]
fn the_running_guard_blocks_and_a_bare_bang_is_inert() {
    let steps = vec![
        HeadlessStep::Submit("!echo hi".to_string()),
        HeadlessStep::WaitMs(250),
        HeadlessStep::Submit("!echo second".to_string()),
        HeadlessStep::WaitMs(150),
        HeadlessStep::Submit("!".to_string()),
        HeadlessStep::WaitMs(700),
    ];
    let run = run_plan(steps, LONG_RUN_END_DELAY_MS);
    let all = run.frames.join("\n");
    assert!(
        all.contains("Running... ("),
        "the held-open card owns the loader row with its cancel hint:\n{all}"
    );
    assert!(
        all.contains("A bash command is already running. Press"),
        "the guard row rendered:\n{all}"
    );
    assert_eq!(
        run.bash_requests.len(),
        1,
        "the guarded and bare submissions never dispatched:\n{run:?}"
    );
}

#[test]
fn a_side_conversation_bash_run_mounts_in_the_pane_and_seeds_follow_ups() {
    let steps = vec![
        HeadlessStep::Submit("/btw what is 2+2".to_string()),
        HeadlessStep::WaitMs(250),
        HeadlessStep::Submit("!echo pane".to_string()),
        HeadlessStep::WaitMs(250),
        HeadlessStep::Submit("was it four?".to_string()),
        HeadlessStep::WaitMs(250),
    ];
    let run = run_plan(steps, 0);
    let all = run.frames.join("\n");
    assert!(
        all.contains("$ echo pane"),
        "the pane-mounted bash row rendered:\n{all}"
    );
    assert_eq!(run.bash_requests.len(), 1, "the side bash dispatched");
    let request = &run.bash_requests[0];
    assert_eq!(
        request.get("excludeFromContext").and_then(Value::as_bool),
        Some(true),
        "side runs stay out of the main-session context"
    );
    assert_eq!(
        request.get("transient").and_then(Value::as_bool),
        Some(true),
        "side runs are transient (never recorded)"
    );
    assert!(
        request.get("runId").and_then(Value::as_str).is_some(),
        "the pane run carries its run identity"
    );
    assert_eq!(
        run.side_question_requests.len(),
        2,
        "the /btw turn and the follow-up both started"
    );
    let previous = run.side_question_requests[1]
        .get("previousTurns")
        .cloned()
        .unwrap_or(Value::Null);
    let turns = previous.as_array().cloned().unwrap_or_default();
    let seeded = turns.iter().any(|turn| {
        turn.get("question").and_then(Value::as_str) == Some("!echo pane")
            && turn
                .get("answer")
                .and_then(Value::as_str)
                .is_some_and(|answer| answer.contains("hi"))
    });
    assert!(
        seeded,
        "the bash run seeded the follow-up's previousTurns:\n{turns:?}"
    );
}
#[test]
fn a_main_run_after_a_settled_pane_run_owns_its_output() {
    let steps = vec![
        HeadlessStep::Submit("/btw what is 2+2".to_string()),
        HeadlessStep::WaitMs(250),
        HeadlessStep::Submit("!echo pane".to_string()),
        HeadlessStep::WaitMs(1000),
    ];
    let run = run_plan_with(steps, |supervisor| {
        supervisor.foreign_main_run_after_side_run = true;
    });
    let all = run.frames.join("\n");
    assert_eq!(
        run.bash_requests.len(),
        1,
        "only the pane's own run dispatched; the foreign run arrived on the wire:\n{all}"
    );
    assert!(
        all.contains("$ echo main"),
        "the foreign main run mounted its transcript card:\n{all}"
    );
    assert!(
        all.contains("main-out"),
        "the foreign run's output rendered:\n{all}"
    );
    let with_output = run
        .frames
        .iter()
        .find(|frame| frame.contains("$ echo main") && frame.contains("main-out"))
        .expect("a frame with the foreign card and its output");
    let row_of = |needle: &str| -> usize {
        with_output
            .lines()
            .position(|line| line.contains(needle))
            .unwrap_or_else(|| panic!("the {needle:?} row: {with_output}"))
    };
    let header_row = row_of("$ echo main");
    let output_row = row_of("main-out");
    assert!(
        output_row > header_row && output_row - header_row <= 3,
        "the output renders inside the foreign card, not the pane's stale row:\n{with_output}"
    );
    assert!(
        !all.contains("himain-out"),
        "the pane's settled row did not absorb the foreign chunks:\n{all}"
    );
}

#[test]
fn a_bang_during_a_streaming_turn_holds_then_flushes() {
    let steps = vec![
        HeadlessStep::Submit("run a turn".to_string()),
        HeadlessStep::WaitRender {
            needle: "Let me run the long check.".to_string(),
            timeout_ms: 30_000,
        },
        HeadlessStep::Submit("!echo mid".to_string()),
        HeadlessStep::WaitRender {
            needle: "$ echo mid".to_string(),
            timeout_ms: 30_000,
        },
        HeadlessStep::WaitGone {
            needle: "Running... (".to_string(),
            timeout_ms: 30_000,
        },
        HeadlessStep::Submit("!echo ack".to_string()),
        HeadlessStep::WaitMs(400),
        HeadlessStep::WaitMs(1000),
    ];
    let run = run_plan_with(steps, |supervisor| {
        supervisor.turn_end_after_bash_ack = true;
    });
    let both: Vec<&String> = run
        .frames
        .iter()
        .filter(|frame| {
            frame.contains("Let me run the long check.") && frame.contains("$ echo mid")
        })
        .collect();
    assert!(
        both.len() >= 2,
        "the run rendered frames in both the pending and flushed regimes:\n{}",
        run.frames.join("\n=====\n")
    );
    let row_of = |frame: &str, needle: &str| {
        frame
            .lines()
            .position(|line| line.contains(needle))
            .expect("the needle's row")
    };
    let loader_row_of = |frame: &str| -> usize {
        frame
            .lines()
            .position(|line| line.contains("Waiting") || line.contains("Writing"))
            .expect("the working loader row")
    };
    let pending = both[0];
    assert!(
        row_of(pending, "Let me run the long check.") < row_of(pending, "$ echo mid")
            && row_of(pending, "$ echo mid") < loader_row_of(pending),
        "while the turn streams the card holds above the execution indicator:\n{pending}"
    );
    let flushed = both[both.len() - 1];
    assert!(
        !flushed.contains("Writing"),
        "the flush frame is post-turn:\n{flushed}"
    );
    assert!(
        flushed.matches("$ echo mid").count() == 1,
        "the flushed card renders exactly once (not duplicated):\n{flushed}"
    );
    assert!(
        row_of(flushed, "Let me run the long check.") < row_of(flushed, "$ echo mid"),
        "after the turn ends the card sits in the transcript:\n{flushed}"
    );
}

#[test]
fn a_long_truncated_run_previews_the_tail_and_names_the_spill_file() {
    let steps = vec![
        HeadlessStep::Submit("!seq 40".to_string()),
        HeadlessStep::WaitMs(500),
    ];
    let run = run_plan_with(steps, |supervisor| {
        supervisor.bash_chunks = (1..=40).map(|n| format!("line-{n}\n")).collect();
        supervisor.bash_end = Some(json!({
            "type": "bash_end",
            "exitCode": 0,
            "cancelled": false,
            "truncated": true,
            "fullOutputPath": "/tmp/bang-spill.log",
        }));
    });
    let settled = run
        .frames
        .iter()
        .rev()
        .find(|frame| frame.contains("line-40"))
        .expect("the settled preview frame");
    assert!(settled.contains("line-40"), "the tail rendered:\n{settled}");
    assert!(
        settled.contains(" line-22")
            && !settled.contains(" line-21")
            && !settled.contains(" line-20"),
        "the preview shows exactly the last twenty visual lines:\n{settled}"
    );
    assert!(
        settled.contains("... 21 more lines"),
        "the hidden logical count names the cut (the trailing newline is\n its own line, TS parity):\n{settled}"
    );
    assert!(
        settled.contains("Output truncated. Full output: /tmp/bang-spill.log"),
        "the truncation notice names the spill file:\n{settled}"
    );
}

#[test]
fn a_cancelled_run_marks_the_card_cancelled() {
    let steps = vec![
        HeadlessStep::Submit("!sleep 5".to_string()),
        HeadlessStep::WaitMs(500),
    ];
    let run = run_plan_with(steps, |supervisor| {
        supervisor.bash_end = Some(json!({
            "type": "bash_end",
            "cancelled": true,
            "truncated": false,
        }));
    });
    let all = run.frames.join("\n");
    assert!(
        all.contains("(cancelled)"),
        "the cancelled marker rendered:\n{all}"
    );
    assert!(
        all.contains("$ sleep 5"),
        "the card keeps its command row:\n{all}"
    );
}

#[test]
fn an_update_restart_settles_the_held_bang_card_on_reattach() {
    let steps = vec![
        HeadlessStep::Submit("run a turn".to_string()),
        HeadlessStep::WaitMs(300),
        HeadlessStep::Submit("!echo mid".to_string()),
        HeadlessStep::WaitMs(600),
        HeadlessStep::WaitMs(2600),
    ];
    let run = run_plan_with(steps, |supervisor| {
        supervisor.turn_end_delay_ms = 1200;
        supervisor.update_restart_after_bash = true;
    });
    let all = run.frames.join("\n");
    assert!(
        all.contains("Reconnected to Prime Agent"),
        "the reattach banner landed:\n{all}"
    );
    let settled = run
        .frames
        .iter()
        .rev()
        .find(|frame| frame.contains("$ echo mid"))
        .expect("the reattached transcript kept the held card")
        .clone();
    assert!(
        !settled.contains("Running..."),
        "the held card settled on reattach:\n{settled}"
    );
    assert!(
        !settled.contains("(cancelled)") && !settled.contains("(exit "),
        "a run with no observed end renders no status marker:\n{settled}"
    );
    assert!(
        settled.contains("mid"),
        "the streamed output survived the resync:\n{settled}"
    );
}
