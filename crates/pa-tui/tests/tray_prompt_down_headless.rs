#![cfg(unix)]
#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss
)]
#![allow(clippy::too_many_lines)]
#![allow(clippy::struct_excessive_bools, clippy::fn_params_excessive_bools)]
#![allow(clippy::large_futures)]
#![allow(clippy::unnecessary_wraps)]

mod support;

use std::os::unix::net::UnixListener;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use pa_tui::interactive::{HeadlessPlan, HeadlessStep, InteractiveOptions};
use serde_json::json;

use support::{
    accept_within_idle_window, attach_response, create_response, options, run_headless,
    serve_connection, write_json, Request,
};

struct MockSupervisor {
    listener: UnixListener,
    shell_running: bool,
}

impl MockSupervisor {
    fn bind(socket: &std::path::Path, shell_running: bool) -> Self {
        MockSupervisor {
            listener: UnixListener::bind(socket).expect("bind mock socket"),
            shell_running,
        }
    }

    fn serve(self) {
        let Some(stream) = accept_within_idle_window(&self.listener) else {
            return;
        };
        serve_connection(
            stream,
            &["kernel_bash_activity"],
            |writer, Request { id, kind, .. }| {
                match kind {
                    "create" => {
                        write_json(writer, &create_response(id));
                    }
                    "attach" => {
                        write_json(writer, &attach_response(id, "tray session"));
                    }
                    "list_kernel_bash" => {
                        let activities = if self.shell_running {
                            json!([
                                {"id": "shell-1", "command": "render the frames", "pid": 4242, "status": "running"},
                            ])
                        } else {
                            json!([])
                        };
                        write_json(
                            writer,
                            &json!({
                                "type": "response",
                                "id": id,
                                "command": "list_kernel_bash",
                                "success": true,
                                "data": { "activities": activities },
                            }),
                        );
                    }
                    _ => return false,
                }
                true
            },
        );
    }
}

fn down() -> KeyEvent {
    KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)
}

fn up() -> KeyEvent {
    KeyEvent::new(KeyCode::Up, KeyModifiers::NONE)
}

fn left() -> KeyEvent {
    KeyEvent::new(KeyCode::Left, KeyModifiers::NONE)
}

fn enter() -> KeyEvent {
    KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)
}

fn escape() -> KeyEvent {
    KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)
}

fn run_plan(
    steps: Vec<HeadlessStep>,
    shell_running: bool,
) -> pa_tui::interactive::InteractiveOutcome {
    run_headless(
        HeadlessPlan {
            steps,
            width: 100,
            height: 40,
        },
        |socket| InteractiveOptions {
            fullscreen_mouse: false,
            ..options(socket)
        },
        |socket| {
            let supervisor = MockSupervisor::bind(socket, shell_running);
            move || supervisor.serve()
        },
    )
}

const ALL_ZERO_DOCK: &str =
    " \u{25c6} 0 subagents  \u{b7}  \u{25f7} 0 heartbeats  \u{b7}  \u{25b8} 0 shells";

#[test]
fn prompt_down_enters_the_all_zero_dock_and_enter_opens_subagents() {
    let steps = vec![
        HeadlessStep::WaitRender {
            needle: ALL_ZERO_DOCK.to_string(),
            timeout_ms: 5_000,
        },
        HeadlessStep::Key(down()),
        HeadlessStep::Key(enter()),
        HeadlessStep::WaitMs(300),
    ];
    let outcome = run_plan(steps, false);
    assert!(
        outcome.return_to_agents_view,
        "Down then Enter opened the scoped agents view:\n{}",
        outcome.frames.join("\n")
    );
}

#[test]
fn prompt_down_reaches_every_empty_group() {
    let steps = vec![
        HeadlessStep::WaitRender {
            needle: ALL_ZERO_DOCK.to_string(),
            timeout_ms: 5_000,
        },
        HeadlessStep::Key(down()),
        HeadlessStep::Key(down()),
        HeadlessStep::Key(enter()),
        HeadlessStep::WaitRender {
            needle: "No running or paused heartbeats".to_string(),
            timeout_ms: 5_000,
        },
        HeadlessStep::Key(escape()),
        HeadlessStep::Key(down()),
        HeadlessStep::Key(enter()),
        HeadlessStep::WaitRender {
            needle: "No background commands".to_string(),
            timeout_ms: 5_000,
        },
    ];
    let outcome = run_plan(steps, false);
    let all = outcome.frames.join("\n");
    assert!(
        all.contains("No running or paused heartbeats"),
        "the empty heartbeats group opened its view:\n{all}"
    );
    assert!(
        all.contains("No background commands"),
        "the empty shells group opened its view:\n{all}"
    );
}

#[test]
fn prompt_down_reaches_the_shells_group_with_zero_subagents() {
    let steps = vec![
        HeadlessStep::WaitRender {
            needle: "\u{25c6} 0 subagents  \u{b7}  \u{25f7} 0 heartbeats  \u{b7}  \u{25b8} 1 shell"
                .to_string(),
            timeout_ms: 5_000,
        },
        HeadlessStep::Key(down()),
        HeadlessStep::Key(down()),
        HeadlessStep::Key(down()),
        HeadlessStep::Key(enter()),
        HeadlessStep::WaitRender {
            needle: "render the frames".to_string(),
            timeout_ms: 5_000,
        },
    ];
    let outcome = run_plan(steps, true);
    let all = outcome.frames.join("\n");
    assert!(
        all.contains("render the frames"),
        "the shells group opened the bash view with the running shell:\n{all}"
    );
    assert!(!outcome.return_to_agents_view);
}

#[test]
fn up_from_the_top_row_and_esc_or_left_return_from_the_dock_to_the_prompt() {
    let cases = [
        (vec![down()], up()),
        (vec![down(), down()], escape()),
        (vec![down(), down()], left()),
    ];
    for (grab, back) in cases {
        let mut steps = vec![HeadlessStep::WaitRender {
            needle: ALL_ZERO_DOCK.to_string(),
            timeout_ms: 5_000,
        }];
        steps.extend(grab.into_iter().map(HeadlessStep::Key));
        steps.extend([
            HeadlessStep::Key(back),
            HeadlessStep::Key(enter()),
            HeadlessStep::Type("back at the prompt".to_string()),
            HeadlessStep::WaitRender {
                needle: "back at the prompt".to_string(),
                timeout_ms: 5_000,
            },
        ]);
        let outcome = run_plan(steps, false);
        let all = outcome.frames.join("\n");
        let last = outcome.frames.last().cloned().unwrap_or_default();
        assert!(
            last.contains("back at the prompt")
                && last.contains(ALL_ZERO_DOCK)
                && !all.contains("No running or paused heartbeats")
                && !outcome.return_to_agents_view,
            "{back:?} collapsed the dock and returned the focus to the prompt before the Enter:\n{all}"
        );
    }
}
