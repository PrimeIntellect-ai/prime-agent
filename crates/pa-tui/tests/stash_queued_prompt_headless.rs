//! Headless e2e for the queue-browse stash key when the daemon refuses the delete: the parked
//! message was consumed under the browse, so nothing is stashed and the edit stays in the editor.
#![cfg(unix)]

mod support;

use std::sync::{Arc, Mutex};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use pa_tui::interactive::{HeadlessPlan, HeadlessStep, InteractiveOptions, SessionSelection};
use serde_json::{json, Value};

use support::{
    accept_within_idle_window, attach_response, respond, run_headless, serve_connection,
    write_json, write_session_event, MockSupervisor, Request,
};

fn key(code: KeyCode, modifiers: KeyModifiers) -> HeadlessStep {
    HeadlessStep::Key(KeyEvent::new(code, modifiers))
}

#[test]
fn a_refused_queue_stash_keeps_the_edit_and_leaves_the_stash_empty() {
    let mutations: Arc<Mutex<Vec<Value>>> = Arc::default();
    let seen = Arc::clone(&mutations);
    let plan = HeadlessPlan {
        steps: vec![
            HeadlessStep::WaitRender {
                needle: "Follow-up: parked prompt".to_string(),
                timeout_ms: 5_000,
            },
            key(KeyCode::Up, KeyModifiers::ALT),
            HeadlessStep::WaitRender {
                needle: "enter steers".to_string(),
                timeout_ms: 5_000,
            },
            HeadlessStep::Type(" edited".to_string()),
            key(KeyCode::Char('s'), KeyModifiers::CONTROL),
            HeadlessStep::WaitRender {
                needle: "Queue changed; edit kept in the editor".to_string(),
                timeout_ms: 5_000,
            },
            // The consumed message's queue update ends the browse; the kept edit then stashes
            // through the plain key, which proves the refused stash left the stash empty.
            HeadlessStep::WaitGone {
                needle: "enter steers".to_string(),
                timeout_ms: 5_000,
            },
            key(KeyCode::Char('s'), KeyModifiers::CONTROL),
            HeadlessStep::WaitRender {
                needle: "Stashed prompt".to_string(),
                timeout_ms: 5_000,
            },
        ],
        width: 100,
        height: 30,
    };
    let outcome = run_headless(
        plan,
        |socket| InteractiveOptions {
            session: SessionSelection::Attach("s1".to_string()),
            ..support::options(socket)
        },
        |socket| {
            let supervisor = MockSupervisor::bind(socket);
            move || {
                let Some(stream) = accept_within_idle_window(&supervisor.listener) else {
                    return;
                };
                serve_connection(stream, &[], |writer, Request { id, kind, command }| {
                    match kind {
                        "attach" => {
                            let mut response = attach_response(id, "queue stash probe");
                            response["data"]["snapshot"]["state"]["sessionActions"] = json!({
                                "queuedCount": 1,
                                "steering": [],
                                "followUps": ["parked prompt"],
                            });
                            write_json(writer, &response);
                        }
                        "mutate_queued_message" => {
                            seen.lock().expect("mutations").push(command);
                            write_session_event(
                                writer,
                                &json!({
                                    "type": "session_action_update",
                                    "actions": {
                                        "queuedCount": 0,
                                        "steering": [],
                                        "followUps": [],
                                    },
                                }),
                            );
                            respond(
                                writer,
                                id,
                                "mutate_queued_message",
                                &json!({ "status": "rejected" }),
                            );
                        }
                        _ => return false,
                    }
                    true
                });
            }
        },
    );

    let refused = outcome
        .frames
        .iter()
        .find(|frame| frame.contains("Queue changed; edit kept in the editor"))
        .expect("the refusal status rendered");
    assert!(
        refused.contains("parked prompt edited"),
        "the edit stays in the editor:\n{refused}"
    );
    let mutations = mutations.lock().expect("mutations");
    assert_eq!(mutations.len(), 1, "one delete was sent: {mutations:?}");
    assert_eq!(mutations[0]["mutation"], json!({ "type": "delete" }));
    assert_eq!(mutations[0]["expectedText"], "parked prompt");
}
