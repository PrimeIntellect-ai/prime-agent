#![cfg(unix)]
#![allow(clippy::too_many_lines, clippy::large_futures)]

mod support;

use std::os::unix::net::UnixStream;
use std::path::PathBuf;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use pa_tui::interactive::{
    run_interactive, HeadlessPlan, HeadlessStep, InteractiveOptions, SessionSelection, UiMode,
};
use serde_json::{json, Value};

use support::{
    attach_response, serve_connection, session_stats_response, write_json, MockSupervisor, Request,
};

const REOPEN_ATTACH_STALL_MS: u64 = 1_500;

fn ctrl_d() -> KeyEvent {
    KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL)
}

fn ctrl_q() -> KeyEvent {
    KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL)
}

impl MockSupervisor {
    fn serve(self) {
        let (first, _) = self.listener.accept().expect("accept first");
        serve_session(first, false);
        let (second, _) = self.listener.accept().expect("accept second");
        serve_session(second, true);
    }
}

fn serve_session(stream: UnixStream, stall_attach: bool) {
    serve_connection(
        stream,
        &["kernel_bash_activity"],
        |writer, Request { id, kind, .. }| {
            match kind {
                "attach" => {
                    if stall_attach {
                        std::thread::sleep(std::time::Duration::from_millis(
                            REOPEN_ATTACH_STALL_MS,
                        ));
                    }
                    write_json(writer, &attach_data(id));
                }
                "heartbeats_list" => {
                    write_json(
                        writer,
                        &json!({
                            "type": "response",
                            "id": id,
                            "command": "heartbeats_list",
                            "success": true,
                            "data": { "heartbeats": [] },
                        }),
                    );
                }
                "list_kernel_bash" => {
                    write_json(
                        writer,
                        &json!({
                            "type": "response",
                            "id": id,
                            "command": "list_kernel_bash",
                            "success": true,
                            "data": { "activities": [] },
                        }),
                    );
                }
                "get_session_stats" => {
                    write_json(writer, &session_stats_response(id));
                }
                _ => return false,
            }
            true
        },
    );
}

fn attach_data(id: &str) -> Value {
    let mut response = attach_response(id, "stash reopen probe");
    response["data"]["snapshot"]["state"]["model"] = json!("faux-1");
    response
}

fn options(
    socket: PathBuf,
    keybindings: pa_tui::keybindings::KeybindingsManager,
) -> InteractiveOptions {
    InteractiveOptions {
        session: SessionSelection::Attach("s1".to_string()),
        keybindings,
        ..support::options(socket)
    }
}

#[test]
fn the_reopen_restores_the_stash_before_the_queued_exit_key_evaluates() {
    std::env::remove_var("TMUX");
    let dir = tempfile::TempDir::new().expect("temp dir");
    let socket = dir.path().join("tui.sock");
    let supervisor = MockSupervisor::bind(&socket);
    let handle = std::thread::spawn(move || supervisor.serve());

    let stash: std::sync::Arc<std::sync::Mutex<pa_tui::prompt_stash::PromptStashStore>> =
        std::sync::Arc::default();

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");

    let mut first = options(socket.clone(), agents_view_exit_bindings());
    first.prompt_stash = std::sync::Arc::clone(&stash);
    let first_plan = HeadlessPlan {
        steps: vec![
            HeadlessStep::Type("the stashed draft".to_string()),
            HeadlessStep::Key(ctrl_q()),
        ],
        width: 100,
        height: 30,
    };
    let first_outcome = runtime
        .block_on(run_interactive(first, UiMode::Headless(first_plan)))
        .expect("first interactive run");

    let mut second = options(socket, pa_tui::keybindings::KeybindingsManager::new());
    second.prompt_stash = std::sync::Arc::clone(&stash);
    let second_plan = HeadlessPlan {
        steps: vec![
            HeadlessStep::Key(ctrl_d()),
            HeadlessStep::WaitRender {
                needle: "the stashed draft".to_string(),
                timeout_ms: 8_000,
            },
            HeadlessStep::WaitRender {
                needle: "Restored stashed prompt".to_string(),
                timeout_ms: 8_000,
            },
        ],
        width: 100,
        height: 30,
    };
    let second_outcome = runtime
        .block_on(run_interactive(second, UiMode::Headless(second_plan)))
        .expect("second interactive run");
    handle.join().expect("mock supervisor finished");

    let frames = second_outcome.frames.join("\n");
    assert!(
        frames.contains("the stashed draft"),
        "the stashed draft must return to the reopened editor before any \
         queued input dispatches; frames:\n{frames}"
    );
    assert!(
        frames.contains("Restored stashed prompt"),
        "the restore notice must land with the restored draft; frames:\n{frames}"
    );
    assert!(
        !second_outcome.frames.is_empty(),
        "the run exited during the stalled reopen instead of restoring the draft"
    );
    assert!(
        first_outcome.return_to_agents_view,
        "the first run must hand off to the agents view so its draft \
         auto-stashes as the restore-on-open head"
    );
}

fn agents_view_exit_bindings() -> pa_tui::keybindings::KeybindingsManager {
    use std::collections::BTreeMap;
    let config = [("app.session.resume".to_string(), vec!["ctrl+q".to_string()])]
        .into_iter()
        .collect::<BTreeMap<_, _>>();
    pa_tui::keybindings::KeybindingsManager::with_user_bindings(config)
}
