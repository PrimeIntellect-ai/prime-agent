#![cfg(unix)]

mod support;

use pa_tui::interactive::{
    run_interactive, HeadlessPlan, HeadlessStep, InteractiveOptions, UiMode,
};
use serde_json::{json, Value};

use support::{
    accept_within_idle_window, attach_response, create_response, options, serve_connection,
    write_json, MockSupervisor, Request,
};

impl MockSupervisor {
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
                    write_json(writer, &attach_data(id));
                    let mut event_writer = writer.try_clone().expect("clone event socket");
                    std::thread::spawn(move || {
                        std::thread::sleep(std::time::Duration::from_millis(QUIET_TURN_MS));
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

fn attach_data(id: &str) -> Value {
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock after the epoch")
        .as_millis();
    let mut response = attach_response(id, "quiet turn session");
    response["data"]["snapshot"]["state"]["isStreaming"] = json!(true);
    response["data"]["snapshot"]["messages"] = json!([
        {
            "role": "user",
            "content": [{ "type": "text", "text": "run the sweep" }],
            "timestamp": now_ms,
        },
    ]);
    response
}

const QUIET_TURN_MS: u64 = 3500;

#[test]
fn a_quiet_turn_keeps_the_loader_animating() {
    // The ambient TMUX variable adds a startup notice to the
    // transcript; scrub it so the run is the same inside tmux and out.
    std::env::remove_var("TMUX");
    let dir = tempfile::TempDir::new().expect("temp dir");
    let socket = dir.path().join("tui.sock");
    let supervisor = MockSupervisor::bind(&socket);
    let handle = std::thread::spawn(move || supervisor.serve());
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let plan = HeadlessPlan {
        steps: vec![HeadlessStep::WaitMs(3000)],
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

    let loader_lines: Vec<&str> = outcome
        .frames
        .iter()
        .filter_map(|frame| frame.lines().find(|line| line.contains("Waiting")))
        .collect();
    let elapsed: Vec<u64> = loader_lines
        .iter()
        .filter_map(|line| {
            line.split('·')
                .nth(1)?
                .trim()
                .split(|c: char| !c.is_ascii_digit())
                .next()?
                .parse()
                .ok()
        })
        .collect();
    let transcript = loader_lines.join("\n");
    let quiet_frames = elapsed.iter().filter(|secs| **secs < 3).count();
    assert!(
        quiet_frames >= 10,
        "the spinner repaints through the quiet turn ({quiet_frames} frames under 3s):\n{transcript}"
    );
    assert!(
        elapsed.contains(&1) && elapsed.contains(&2),
        "the elapsed counter paints every whole second:\n{transcript}"
    );
}
