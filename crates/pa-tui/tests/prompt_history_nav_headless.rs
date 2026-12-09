#![cfg(unix)]
#![warn(clippy::allow_attributes_without_reason)]

mod support;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use pa_tui::interactive::{HeadlessPlan, HeadlessStep};
use serde_json::json;

use support::{
    attach_response, create_response, options, run_headless, serve_connection, write_json,
    write_session_event, MockSupervisor, Request,
};

impl MockSupervisor {
    fn serve(self) {
        let (stream, _) = self.listener.accept().expect("accept");
        serve_connection(stream, &[], |writer, Request { id, kind, .. }| {
            match kind {
                "create" => {
                    write_json(writer, &create_response(id));
                }
                "attach" => {
                    write_json(writer, &attach_response(id, "recall session"));
                }
                "heartbeats_list" => {
                    write_json(
                        writer,
                        &json!({
                            "type": "response",
                            "id": id,
                            "command": "heartbeats_list",
                            "success": true,
                            "data": {
                                "heartbeats": [
                                    {
                                        "job": {
                                            "id": "hb-1",
                                            "status": "active",
                                            "source": "heartbeat",
                                            "activeSessionId": "s1",
                                            "sessionId": "sess-1",
                                            "label": "dock recall beat",
                                            "schedule": {
                                                "kind": "interval",
                                                "expression": "every 30m",
                                            },
                                        },
                                    },
                                ],
                            },
                        }),
                    );
                }
                "prompt" => {
                    write_json(
                        writer,
                        &json!({
                            "type": "response",
                            "id": id,
                            "command": "prompt",
                            "success": true,
                        }),
                    );
                    write_session_event(writer, &json!({ "type": "turn_start" }));
                    write_session_event(writer, &json!({ "type": "turn_end" }));
                    write_session_event(writer, &json!({ "type": "agent_end" }));
                }
                _ => return false,
            }
            true
        });
    }
}

fn run_plan(steps: Vec<HeadlessStep>) -> Vec<String> {
    let outcome = run_headless(
        HeadlessPlan {
            steps,
            width: 100,
            height: 30,
        },
        options,
        |socket| {
            let supervisor = MockSupervisor::bind(socket);
            move || supervisor.serve()
        },
    );
    outcome.frames
}

fn assert_no_barrier_timeouts(frames: &[String]) {
    let all = frames.join("\n");
    assert!(
        !all.contains("timed out waiting"),
        "a plan barrier timed out (the step's condition never rendered):\n{all}"
    );
}

fn submit(prompt: &str) -> Vec<HeadlessStep> {
    vec![
        HeadlessStep::Type(prompt.to_string()),
        HeadlessStep::Key(enter()),
        HeadlessStep::WaitGone {
            needle: prompt.to_string(),
            timeout_ms: 3000,
        },
    ]
}

fn enter() -> KeyEvent {
    KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)
}

fn up() -> KeyEvent {
    KeyEvent::new(KeyCode::Up, KeyModifiers::NONE)
}

fn down() -> KeyEvent {
    KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)
}

fn alt_a() -> KeyEvent {
    KeyEvent::new(KeyCode::Char('a'), KeyModifiers::ALT)
}

fn escape() -> KeyEvent {
    KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)
}

fn wait_render(needle: &str) -> HeadlessStep {
    HeadlessStep::WaitRender {
        needle: needle.to_string(),
        timeout_ms: 3000,
    }
}

fn wait_gone(needle: &str) -> HeadlessStep {
    HeadlessStep::WaitGone {
        needle: needle.to_string(),
        timeout_ms: 3000,
    }
}

#[test]
fn up_walks_backward_down_forward_and_the_draft_returns() {
    let mut steps = Vec::new();
    steps.extend(submit("first prompt"));
    steps.extend(submit("second prompt"));
    steps.push(HeadlessStep::Key(up()));
    steps.push(wait_render("second prompt"));
    steps.push(HeadlessStep::Key(up()));
    steps.push(wait_gone("second prompt"));
    steps.push(wait_render("first prompt"));
    steps.push(HeadlessStep::Key(down()));
    steps.push(wait_gone("first prompt"));
    steps.push(wait_render("second prompt"));
    steps.push(HeadlessStep::Key(down()));
    steps.push(wait_gone("second prompt"));
    let frames = run_plan(steps);
    assert_no_barrier_timeouts(&frames);
    let last = frames.last().expect("the plan rendered frames");
    assert!(
        !last.contains("first prompt") && !last.contains("second prompt"),
        "the final Down returned to the empty draft, not a recalled prompt: {last:?}"
    );
}

#[test]
fn the_drafts_down_enters_the_dock_and_up_returns_before_the_recall() {
    let mut steps = Vec::new();
    steps.push(wait_render("heartbeat"));
    steps.extend(submit("first prompt"));
    steps.extend(submit("second prompt"));
    steps.push(HeadlessStep::Key(up()));
    steps.push(wait_render("second prompt"));
    steps.push(HeadlessStep::Key(down()));
    steps.push(wait_gone("second prompt"));
    steps.push(HeadlessStep::Key(down()));
    steps.push(HeadlessStep::Key(up()));
    steps.push(HeadlessStep::Key(up()));
    steps.push(wait_render("second prompt"));
    steps.push(HeadlessStep::WaitMs(100));
    let frames = run_plan(steps);
    assert_no_barrier_timeouts(&frames);
    let last = frames.last().expect("the plan rendered frames");
    assert!(
        last.contains("second prompt") && !last.contains("first prompt"),
        "the first Up left the dock and the second recalled the newest prompt: {last:?}"
    );
}

#[test]
fn alt_a_arrows_and_enter_still_open_the_dock_group_view_and_recall_survives_it() {
    let mut steps = Vec::new();
    steps.push(wait_render("heartbeat"));
    steps.extend(submit("first prompt"));
    steps.push(HeadlessStep::Key(alt_a()));
    steps.push(HeadlessStep::Key(down()));
    steps.push(HeadlessStep::Key(enter()));
    steps.push(wait_render("Heartbeats"));
    steps.push(HeadlessStep::Key(escape()));
    steps.push(wait_gone("Heartbeats"));
    steps.push(HeadlessStep::Key(escape()));
    steps.push(HeadlessStep::Key(up()));
    steps.push(wait_render("first prompt"));
    let frames = run_plan(steps);
    assert_no_barrier_timeouts(&frames);
    let last = frames.last().expect("the plan rendered frames");
    assert!(
        last.contains("first prompt"),
        "the recall works right after the dock round trip: {last:?}"
    );
}
