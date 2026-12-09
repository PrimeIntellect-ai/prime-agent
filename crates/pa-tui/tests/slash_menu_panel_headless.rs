#![cfg(unix)]
#![warn(clippy::allow_attributes_without_reason)]

mod support;

use pa_tui::interactive::{HeadlessPlan, HeadlessStep};
use serde_json::json;

use support::{
    attach_response, create_response, detach_response, options, run_headless, serve_connection,
    session_stats_response, write_json, MockSupervisor, Request,
};

impl MockSupervisor {
    fn serve(self) {
        let (stream, _) = self.listener.accept().expect("accept");
        serve_connection(stream, &[], |writer, Request { id, kind, .. }| {
            match kind {
                "create" => {
                    write_json(writer, &create_response(id));
                }
                "get_commands" => {
                    write_json(
                        writer,
                        &json!({
                            "type": "response",
                            "id": id,
                            "command": "get_commands",
                            "success": true,
                            "data": { "commands": [] },
                        }),
                    );
                }
                "attach" => {
                    write_json(writer, &attach_response(id, "slash menu session"));
                }
                "get_session_stats" => {
                    write_json(writer, &session_stats_response(id));
                }
                "detach" => {
                    write_json(writer, &detach_response(id));
                }
                _ => return false,
            }
            true
        });
    }
}

const WIDTH: u16 = 100;

fn run_plan(steps: Vec<HeadlessStep>) -> Vec<String> {
    let outcome = run_headless(
        HeadlessPlan {
            steps,
            width: WIDTH,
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

#[test]
fn slash_menu_opens_with_the_top_border_rule() {
    let steps = vec![
        HeadlessStep::WaitMs(300),
        HeadlessStep::Type("/".to_string()),
        HeadlessStep::SettleIdle,
        HeadlessStep::WaitMs(100),
    ];
    let frames = run_plan(steps);
    let frame = frames
        .iter()
        .rev()
        .find(|frame| {
            frame
                .split('\n')
                .any(|line| line.trim_start().starts_with('\u{203a}'))
        })
        .expect("a frame renders the open slash menu");
    let lines: Vec<&str> = frame.split('\n').collect();
    let marker = lines
        .iter()
        .position(|line| line.trim_start().starts_with('\u{203a}'))
        .expect("the selected marker row");
    assert!(
        marker > 0,
        "the marker row is not the frame's first row:\n{frame}"
    );
    assert_eq!(
        lines[marker - 1],
        "\u{2500}".repeat(usize::from(WIDTH)),
        "the panel's top border sits directly above the menu rows:\n{frame}"
    );
}
