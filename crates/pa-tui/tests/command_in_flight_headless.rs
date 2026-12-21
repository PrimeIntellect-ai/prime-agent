//! Headless e2e for off-loop slash commands: while a command's daemon reply is outstanding the
//! loop keeps painting (the tray shows the command's progress) and holds typed input, which
//! replays in order once the reply folds.
#![cfg(unix)]
#![warn(clippy::allow_attributes_without_reason)]

mod support;

use std::time::Duration;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use pa_tui::interactive::{HeadlessPlan, HeadlessStep};
use serde_json::json;

use support::{
    attach_response, create_response, detach_response, options, run_headless, serve_connection,
    session_stats_response, write_json, MockSupervisor, Request,
};

impl MockSupervisor {
    /// Serve one connection; `get_session_stats` answers only after a hold, so the command is
    /// observably in flight.
    fn serve(self) {
        let (stream, _) = self.listener.accept().expect("accept");
        serve_connection(stream, &[], |writer, Request { id, kind, .. }| {
            match kind {
                "create" => write_json(writer, &create_response(id)),
                "get_commands" => write_json(
                    writer,
                    &json!({
                        "type": "response",
                        "id": id,
                        "command": "get_commands",
                        "success": true,
                        "data": { "commands": [] },
                    }),
                ),
                "attach" => write_json(writer, &attach_response(id, "in flight session")),
                "get_session_stats" => {
                    std::thread::sleep(Duration::from_millis(400));
                    write_json(writer, &session_stats_response(id));
                }
                "detach" => write_json(writer, &detach_response(id)),
                _ => return false,
            }
            true
        });
    }
}

/// `/session` paints its progress while the stats request is outstanding, and the key typed
/// behind it lands only after the panel mounted: the panel's Esc closes it instead of reaching
/// the editor first.
#[test]
fn a_slash_command_in_flight_keeps_painting_and_replays_typed_input() {
    let steps = vec![
        HeadlessStep::Submit("/session".to_string()),
        HeadlessStep::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
    ];
    let outcome = run_headless(
        HeadlessPlan {
            steps,
            width: 110,
            height: 30,
        },
        options,
        |socket| {
            let supervisor = MockSupervisor::bind(socket);
            move || supervisor.serve()
        },
    );
    let frames = outcome.frames;
    let rendered = frames.join("\n");
    assert!(
        frames
            .iter()
            .any(|frame| frame.contains("Loading session info")),
        "the tray painted the in-flight command:\n{rendered}"
    );
    assert!(
        rendered.contains("Session Info"),
        "the reply folded into the info panel:\n{rendered}"
    );
    let last = frames.last().expect("a final frame");
    assert!(
        !last.contains("Session Info") && !last.contains("Loading session info"),
        "the held Esc closed the panel after it mounted:\n{last}"
    );
}
