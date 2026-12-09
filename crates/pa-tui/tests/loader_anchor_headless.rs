#![cfg(unix)]
#![warn(clippy::allow_attributes_without_reason)]

mod support;

use std::os::unix::net::UnixListener;

use crossterm::event::KeyCode;
use pa_tui::interactive::{
    run_interactive, HeadlessPlan, HeadlessStep, InteractiveOptions, UiMode,
};
use serde_json::{json, Value};

use support::{
    accept_within_idle_window, attach_response, create_response, options, serve_connection,
    write_json, Request,
};

struct MockSupervisor {
    listener: UnixListener,
    prompt_age_ms: u64,
}

impl MockSupervisor {
    fn bind(socket: &std::path::Path, prompt_age_ms: u64) -> Self {
        MockSupervisor {
            listener: UnixListener::bind(socket).expect("bind mock socket"),
            prompt_age_ms,
        }
    }

    fn serve(self) {
        let Some(stream) = accept_within_idle_window(&self.listener) else {
            return;
        };
        serve_connection(stream, &[], |writer, Request { id, kind, .. }| {
            match kind {
                "create" => {
                    write_json(writer, &create_response(id));
                }
                "attach" => {
                    write_json(writer, &attach_data(id, self.prompt_age_ms));
                    let mut event_writer = writer.try_clone().expect("clone event socket");
                    std::thread::spawn(move || {
                        std::thread::sleep(std::time::Duration::from_millis(2500));
                        for event_type in ["turn_end", "agent_end"] {
                            write_json(
                                &mut event_writer,
                                &json!({
                                    "type": "session_event",
                                    "activeSessionId": "s1",
                                    "event": { "type": event_type },
                                }),
                            );
                        }
                    });
                }
                _ => return false,
            }
            true
        });
    }
}

fn attach_data(id: &str, prompt_age_ms: u64) -> Value {
    #[expect(
        clippy::cast_possible_truncation,
        reason = "epoch milliseconds stay far below the target type's max"
    )]
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_millis() as u64)
        .unwrap_or_default();
    let mut response = attach_response(id, "loader anchor session");
    response["data"]["snapshot"]["state"]["isStreaming"] = json!(true);
    response["data"]["snapshot"]["messages"] = json!([
        {
            "role": "user",
            "content": [{ "type": "text", "text": "run the sweep" }],
            "timestamp": now_ms.saturating_sub(prompt_age_ms),
        },
    ]);
    response
}

fn loader_elapsed_secs(prompt_age_ms: u64) -> u64 {
    // The ambient TMUX variable adds a startup notice; scrub it so runs are the same inside tmux
    // and out.
    std::env::remove_var("TMUX");
    let dir = tempfile::TempDir::new().expect("temp dir");
    let socket = dir.path().join("tui.sock");
    let supervisor = MockSupervisor::bind(&socket, prompt_age_ms);
    let handle = std::thread::spawn(move || supervisor.serve());

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let plan = HeadlessPlan {
        steps: vec![
            HeadlessStep::WaitMs(700),
            HeadlessStep::Key(crossterm::event::KeyEvent::new(
                KeyCode::Char(' '),
                crossterm::event::KeyModifiers::NONE,
            )),
            HeadlessStep::WaitMs(500),
        ],
        width: 100,
        height: 40,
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
    let all = outcome.frames.join("\n");
    let loader_line = all
        .lines()
        .rev()
        .find(|line| line.contains("Waiting"))
        .unwrap_or_else(|| {
            panic!(
                "the loader renders ({} frames): {all}",
                outcome.frames.len()
            )
        });
    let elapsed = loader_line
        .split("·")
        .nth(1)
        .and_then(|tail| tail.trim().split(|c: char| !c.is_ascii_digit()).next())
        .and_then(|secs| secs.parse::<u64>().ok())
        .unwrap_or_else(|| panic!("the loader carries an elapsed readout: {loader_line}"));
    elapsed
}

#[test]
fn the_loader_anchor_survives_the_agents_view_round_trip() {
    let first = loader_elapsed_secs(25_000);
    assert!(
        first >= 20,
        "the loader counts since the prompt on the first attach: {first}s"
    );
    let returned = loader_elapsed_secs(25_000);
    assert!(
        returned >= 20,
        "the round trip keeps the prompt's anchor (the timer continues, not ~0s): {returned}s"
    );
    let reanchored = loader_elapsed_secs(3_000);
    assert!(
        reanchored <= 15,
        "a newer prompt re-anchors the timer onto itself: {reanchored}s"
    );
}
