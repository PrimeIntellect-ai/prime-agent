//! An empty bracketed paste is what terminals send when the clipboard has no
//! text (for example an image-only screenshot). It must probe the clipboard
//! image path instead of being dropped, while a normal text paste stays text.
#![cfg(unix)]

mod support;

use std::os::unix::net::UnixListener;
use std::path::Path;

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

    /// Serve one connection: acknowledge the attach, then let the plan end.
    fn serve(self) {
        let (stream, _) = self.listener.accept().expect("accept");
        serve_connection(stream, &[], |writer, Request { id, kind, .. }| {
            match kind {
                "create" => write_json(writer, &create_response(id)),
                "attach" => write_json(writer, &attach_response(id, "image paste session")),
                _ => return false,
            }
            true
        });
    }
}

fn run_plan(steps: Vec<HeadlessStep>) -> Vec<String> {
    run_headless(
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
    )
    .frames
}

struct ClipboardFixture {
    previous: Option<std::ffi::OsString>,
}

impl Drop for ClipboardFixture {
    fn drop(&mut self) {
        match self.previous.take() {
            Some(previous) => std::env::set_var("PRIME_AGENT_TEST_CLIPBOARD_IMAGE", previous),
            None => std::env::remove_var("PRIME_AGENT_TEST_CLIPBOARD_IMAGE"),
        }
    }
}

#[test]
fn an_empty_bracketed_paste_attaches_the_clipboard_image_and_text_paste_still_wins() {
    let dir = tempfile::tempdir().expect("temp dir");
    let image_path = dir.path().join("clip.png");
    std::fs::write(
        &image_path,
        [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 13],
    )
    .expect("write fixture image");
    let _fixture = ClipboardFixture {
        previous: std::env::var_os("PRIME_AGENT_TEST_CLIPBOARD_IMAGE"),
    };
    std::env::set_var("PRIME_AGENT_TEST_CLIPBOARD_IMAGE", &image_path);

    let frames = run_plan(vec![
        HeadlessStep::WaitIdle { timeout_ms: 30_000 },
        HeadlessStep::Paste(String::new()),
    ]);
    assert!(
        frames.join("\n").contains("[image #1]"),
        "the empty paste must attach the clipboard image"
    );

    let frames = run_plan(vec![
        HeadlessStep::WaitIdle { timeout_ms: 30_000 },
        HeadlessStep::Paste("中文文本".to_string()),
    ]);
    let all = frames.join("\n");
    assert!(
        all.contains("中文文本"),
        "the text paste must land in the editor"
    );
    assert!(
        !all.contains("[image #"),
        "a non-empty paste must remain text, not become an image"
    );
}
