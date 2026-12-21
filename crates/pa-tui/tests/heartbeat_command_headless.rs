//! Headless e2e for `/heartbeat`: the command parses its arguments in the client and drives the
//! daemon's `heartbeat_set` / `heartbeat_get` off the UI loop, reporting the job it got back.
#![cfg(unix)]
#![warn(clippy::allow_attributes_without_reason)]

mod support;

use std::sync::{Arc, Mutex};

use pa_tui::interactive::{HeadlessPlan, HeadlessStep};
use serde_json::{json, Value};

use support::{
    attach_response, create_response, detach_response, options, respond, run_headless,
    serve_connection, session_stats_response, write_json, MockSupervisor, Request,
};

fn heartbeat_job(command: &Value) -> Value {
    json!({
        "id": "hb-1",
        "status": "active",
        "source": "heartbeat",
        "deliveryMode": command["deliveryMode"].as_str().unwrap_or("steer"),
        "activeSessionId": "s1",
        "sessionId": "sess-1",
        "prompt": command["prompt"],
        "schedule": { "kind": "interval", "expression": command["schedule"] },
    })
}

impl MockSupervisor {
    /// Serve one connection, recording every heartbeat request; `heartbeat_set` echoes the job it
    /// would create and `heartbeat_get` reports none.
    fn serve(self, heartbeat_requests: &Mutex<Vec<Value>>) {
        let (stream, _) = self.listener.accept().expect("accept");
        serve_connection(stream, &[], |writer, Request { id, kind, command }| {
            match kind {
                "create" => write_json(writer, &create_response(id)),
                "attach" => write_json(writer, &attach_response(id, "heartbeat session")),
                "get_session_stats" => write_json(writer, &session_stats_response(id)),
                "detach" => write_json(writer, &detach_response(id)),
                "heartbeat_set" => {
                    let job = heartbeat_job(&command);
                    heartbeat_requests.lock().unwrap().push(command);
                    respond(writer, id, kind, &json!({ "heartbeat": job }));
                }
                "heartbeat_get" => {
                    heartbeat_requests.lock().unwrap().push(command);
                    respond(writer, id, kind, &json!({ "heartbeat": null }));
                }
                _ => return false,
            }
            true
        });
    }
}

fn wait_render(needle: &str) -> HeadlessStep {
    HeadlessStep::WaitRender {
        needle: needle.to_string(),
        timeout_ms: 30_000,
    }
}

#[test]
fn heartbeat_command_sets_and_reads_the_session_heartbeat() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&requests);
    let outcome = run_headless(
        HeadlessPlan {
            steps: vec![
                HeadlessStep::Submit("/heartbeat every 10m --follow-up check the build".into()),
                wait_render("Heartbeat active: every 10m, follow_up delivery: check the build"),
                HeadlessStep::Submit("/heartbeat".into()),
                wait_render("No heartbeat is set for this session"),
            ],
            width: 110,
            height: 30,
        },
        options,
        |socket| {
            let supervisor = MockSupervisor::bind(socket);
            move || supervisor.serve(&recorded)
        },
    );
    assert!(
        outcome
            .frames
            .iter()
            .all(|frame| !frame.contains("not available in this client")),
        "/heartbeat dispatches instead of reporting unavailability"
    );
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 2, "{requests:?}");
    assert_eq!(requests[0]["type"], "heartbeat_set");
    assert_eq!(requests[0]["activeSessionId"], "s1");
    assert_eq!(requests[0]["schedule"], "every 10m");
    assert_eq!(requests[0]["prompt"], "check the build");
    assert_eq!(requests[0]["deliveryMode"], "follow_up");
    assert_eq!(requests[1]["type"], "heartbeat_get");
}
