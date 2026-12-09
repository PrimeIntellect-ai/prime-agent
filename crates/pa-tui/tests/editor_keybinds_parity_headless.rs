#![cfg(unix)]
#![warn(clippy::allow_attributes_without_reason)]

mod support;

use std::os::unix::net::UnixListener;
use std::path::Path;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use pa_tui::interactive::{HeadlessPlan, HeadlessStep};

use support::{
    attach_response, create_response, options, run_headless, serve_connection, write_json, Request,
};

struct MockSupervisor {
    listener: UnixListener,
}

impl MockSupervisor {
    fn bind(socket: &Path) -> Self {
        MockSupervisor {
            listener: UnixListener::bind(socket).expect("bind mock socket"),
        }
    }

    fn serve(self) {
        let (stream, _) = self.listener.accept().expect("accept");
        serve_connection(stream, &[], |writer, Request { id, kind, .. }| {
            match kind {
                "create" => {
                    write_json(writer, &create_response(id));
                }
                "attach" => {
                    write_json(writer, &attach_response(id, "editing session"));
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

fn key(code: KeyCode, modifiers: KeyModifiers) -> HeadlessStep {
    HeadlessStep::Key(KeyEvent::new(code, modifiers))
}

fn undo_key() -> HeadlessStep {
    key(KeyCode::Char('7'), KeyModifiers::CONTROL)
}

fn redo_key() -> HeadlessStep {
    key(KeyCode::Char('Z'), KeyModifiers::CONTROL)
}

fn select_all_key() -> HeadlessStep {
    key(KeyCode::Char('A'), KeyModifiers::CONTROL)
}

fn ctrl_home() -> HeadlessStep {
    key(KeyCode::Home, KeyModifiers::CONTROL)
}

#[test]
fn paste_undo_redo_round_trip() {
    let frames = run_plan(vec![
        HeadlessStep::Type("draft before".to_string()),
        HeadlessStep::Paste("PASTED PAYLOAD".to_string()),
        undo_key(),
        redo_key(),
    ]);
    let all = frames.join("\n");
    assert!(
        all.contains("draft before"),
        "the draft text renders in the editor surface"
    );
    assert!(
        all.contains("PASTED PAYLOAD"),
        "the pasted payload renders after redo"
    );
    let undone = frames
        .iter()
        .any(|frame| frame.contains("draft before") && !frame.contains("PASTED PAYLOAD"));
    assert!(
        undone,
        "undo removes the whole paste in one press (pre-paste draft restored)"
    );
    let pasted_frame = frames
        .iter()
        .position(|frame| frame.contains("PASTED PAYLOAD"));
    let undone_frame = frames
        .iter()
        .rposition(|frame| frame.contains("draft before") && !frame.contains("PASTED PAYLOAD"));
    assert!(
        match (pasted_frame, undone_frame) {
            (Some(pasted), Some(undone)) => undone > pasted,
            _ => false,
        },
        "the undo frame follows the paste frame (undo, not pre-paste state)"
    );
}

#[test]
fn select_all_replaces_and_undo_restores() {
    let frames = run_plan(vec![
        HeadlessStep::Type("original draft text".to_string()),
        select_all_key(),
        HeadlessStep::Type("replacement".to_string()),
        undo_key(),
    ]);
    let all = frames.join("\n");
    assert!(all.contains("replacement"), "the typed replace landed");
    let restored = frames
        .iter()
        .any(|frame| frame.contains("original draft text"));
    assert!(
        restored,
        "undo restores the replaced original after the select-all overwrite"
    );
    assert!(
        frames
            .last()
            .is_some_and(|frame| frame.contains("original draft text")),
        "the final frame is the restored original: {frames:?}"
    );
}

#[test]
fn shift_selection_backspace_deletes_the_selection() {
    let frames = run_plan(vec![
        HeadlessStep::Type("abcdef".to_string()),
        key(KeyCode::Left, KeyModifiers::SHIFT),
        key(KeyCode::Left, KeyModifiers::SHIFT),
        key(KeyCode::Backspace, KeyModifiers::NONE),
    ]);
    assert!(
        frames.last().is_some_and(|frame| frame.contains("abcd")),
        "backspace removed the whole two-char selection: {frames:?}"
    );
    assert!(
        frames.last().is_some_and(|frame| !frame.contains("abcde")),
        "the selection (not one character) was deleted: {frames:?}"
    );
}

#[test]
fn ctrl_home_jumps_to_the_start() {
    let frames = run_plan(vec![
        HeadlessStep::Type("tail text".to_string()),
        ctrl_home(),
        HeadlessStep::Type("HEAD ".to_string()),
    ]);
    assert!(
        frames
            .last()
            .is_some_and(|frame| frame.contains("HEAD tail text")),
        "the doc-start jump placed the insertion at the head: {frames:?}"
    );
}
