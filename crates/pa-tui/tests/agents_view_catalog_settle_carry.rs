#![cfg(unix)]
#![warn(clippy::allow_attributes_without_reason)]

mod support;

use std::io::BufReader;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use pa_tui::agents_view::{AgentsHeadlessPlan, AgentsStep, AgentsViewOptions, AgentsViewUiMode};
use pa_tui::interactive::SessionSelection;
use serde_json::{json, Value};

use support::{read_line, respond, respond_failure, write_json};

const CATALOG_ANSWER_DELAY_MS: u64 = 400;

struct MockSupervisor {
    listener: UnixListener,
    saved_requests: Arc<Mutex<Vec<Value>>>,
    late_frame: bool,
}

impl MockSupervisor {
    fn bind(socket: &std::path::Path) -> Self {
        Self::bind_with(socket, false)
    }

    fn bind_with(socket: &std::path::Path, late_frame: bool) -> Self {
        MockSupervisor {
            listener: UnixListener::bind(socket).expect("bind mock socket"),
            saved_requests: Arc::new(Mutex::new(Vec::new())),
            late_frame,
        }
    }

    fn serve(self) {
        let (stream, _) = self.listener.accept().expect("accept view connection");
        stream
            .set_read_timeout(Some(Duration::from_millis(100)))
            .expect("read timeout");
        let write_stream = stream.try_clone().expect("clone socket");
        let mut writer = write_stream;
        let mut reader = BufReader::new(stream);
        let hello = json!({
            "type": "daemon_hello",
            "protocol": { "name": "prime-agent.daemon", "version": 7 },
            "serverCapabilities": [],
        });
        write_json(&mut writer, &hello);
        loop {
            let Some(line) = read_line(&mut reader) else {
                return;
            };
            let Ok(envelope) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            let id = envelope
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let command = envelope.get("command").cloned().unwrap_or(Value::Null);
            let command_type = command
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or_default();
            match command_type {
                "roster_subscribe" => {
                    let roster = vec![json!({
                        "agentId": "s1",
                        "status": "idle",
                        "summary": {
                            "sessionId": "s1",
                            "lifecycle": "live",
                            "activeSessionId": "s1-live",
                            "sessionFile": "/tmp/s1.jsonl",
                            "runtimeKind": "top-level",
                            "sessionName": "live one",
                            "messageCount": 2,
                            "rlmDepth": 0,
                        },
                    })];
                    respond(
                        &mut writer,
                        id,
                        "roster_subscribe",
                        &json!({ "roster": roster }),
                    );
                }
                "list_saved_sessions" => {
                    self.saved_requests.lock().unwrap().push(command.clone());
                    std::thread::sleep(Duration::from_millis(CATALOG_ANSWER_DELAY_MS));
                    for row in saved_catalog() {
                        write_json(
                            &mut writer,
                            &json!({
                                "id": id,
                                "type": "session_list_item",
                                "command": "list_saved_sessions",
                                "session": row,
                            }),
                        );
                    }
                    respond(
                        &mut writer,
                        id,
                        "list_saved_sessions",
                        &json!({ "sessions": saved_catalog() }),
                    );
                    if self.late_frame {
                        let mut stale =
                            saved_catalog_row("/tmp/sessions/s2.jsonl", "s2", "stale clobber");
                        stale["messageCount"] = json!(9);
                        write_json(
                            &mut writer,
                            &json!({
                                "id": id,
                                "type": "session_list_item",
                                "command": "list_saved_sessions",
                                "session": stale,
                            }),
                        );
                    }
                }
                "roster_unsubscribe" => {
                    respond(&mut writer, id, "roster_unsubscribe", &Value::Null);
                }
                other => {
                    respond_failure(&mut writer, id, other, "not handled by the mock");
                }
            }
        }
    }
}

fn saved_catalog() -> Vec<Value> {
    vec![
        saved_catalog_row("/tmp/sessions/s2.jsonl", "s2", "carried alpha"),
        saved_catalog_row("/tmp/sessions/s3.jsonl", "s3", "carried beta"),
    ]
}

fn saved_catalog_row(path: &str, id: &str, name: &str) -> Value {
    json!({
        "path": path,
        "id": id,
        "cwd": "/tmp",
        "rlmDepth": 0,
        "created": "2024-01-01T00:00:00.000Z",
        "modified": "2024-01-01T00:00:00.000Z",
        "messageCount": 3,
        "name": name,
    })
}

fn view_options(socket: &std::path::Path, anchor: Option<&str>) -> AgentsViewOptions {
    AgentsViewOptions {
        anchor_session_id: anchor.map(str::to_string),
        ..support::view_options(socket)
    }
}

#[tokio::test]
async fn a_successful_load_settles_the_anchor_wait_when_the_row_is_missing() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let socket = dir.path().join("agents-view.sock");
    let mock = MockSupervisor::bind(&socket);
    let saved_requests = Arc::clone(&mock.saved_requests);
    let server = std::thread::spawn(move || mock.serve());

    let plan = AgentsHeadlessPlan {
        steps: vec![
            AgentsStep::Key("enter".to_string()),
            AgentsStep::WaitSettle { timeout_ms: 2500 },
            AgentsStep::Key("enter".to_string()),
        ],
        width: 120,
        height: 36,
    };
    let outcome = pa_tui::agents_view::run_agents_view(
        view_options(&socket, Some("ghost-01")),
        AgentsViewUiMode::Headless(plan),
        None,
    )
    .await
    .expect("the agents view run")
    .outcome;

    {
        let requests = saved_requests.lock().unwrap();
        assert_eq!(
            requests.len(),
            1,
            "the saved-catalog fetch ran exactly once: {requests:?}"
        );
    }
    assert_eq!(
        outcome.selection,
        Some(SessionSelection::Attach("s1-live".to_string())),
        "the Enter after the settled load opens the default row"
    );
    let frames_text = outcome.frames.join("\n");
    assert!(
        frames_text.contains("Still loading sessions"),
        "the pre-load Enter armed the loading hint once: {frames_text}"
    );
    assert!(
        !outcome
            .frames
            .last()
            .is_some_and(|frame| frame.contains("Still loading sessions")),
        "the settled load retired the loading hint: {:?}",
        outcome.frames.last()
    );

    let _ = server.join();
}

#[tokio::test]
async fn the_carried_catalog_paints_the_first_frame_and_skips_the_refetch() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let socket = dir.path().join("agents-view.sock");
    let mock = MockSupervisor::bind(&socket);
    let saved_requests = Arc::clone(&mock.saved_requests);
    let server = std::thread::spawn(move || mock.serve());

    let plan = AgentsHeadlessPlan {
        steps: vec![
            AgentsStep::WaitSettle { timeout_ms: 2500 },
            AgentsStep::Key("enter".to_string()),
        ],
        width: 120,
        height: 36,
    };
    let run = pa_tui::agents_view::run_agents_view(
        view_options(&socket, Some("s2")),
        AgentsViewUiMode::Headless(plan),
        None,
    )
    .await
    .expect("the first agents view run");
    assert_eq!(
        run.outcome.selection,
        Some(SessionSelection::Resume(PathBuf::from(
            "/tmp/sessions/s2.jsonl"
        ))),
        "the anchored saved row opened: {:?}",
        run.outcome.selection
    );
    let link = run
        .link
        .expect("the opening run hands its roster link back to the flow");

    let plan = AgentsHeadlessPlan {
        steps: vec![AgentsStep::WaitSettle { timeout_ms: 600 }],
        width: 120,
        height: 36,
    };
    let run_two = pa_tui::agents_view::run_agents_view(
        view_options(&socket, None),
        AgentsViewUiMode::Headless(plan),
        Some(link),
    )
    .await
    .expect("the second agents view run");

    {
        let requests = saved_requests.lock().unwrap();
        assert_eq!(
            requests.len(),
            1,
            "the loaded catalog never re-fetches on the handoff: {requests:?}"
        );
    }
    let first = run_two.outcome.frames.first().cloned().unwrap_or_default();
    assert!(
        first.contains("carried alpha"),
        "the carried catalog paints the Inactive rows on the FIRST frame:\n{first}"
    );
    assert!(
        first.contains("carried beta"),
        "the whole carried section paints, not just the anchor:\n{first}"
    );

    let _ = server.join();
}

#[tokio::test]
async fn a_carried_catalog_settles_the_entry_anchor_at_open() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let socket = dir.path().join("agents-view.sock");
    let mock = MockSupervisor::bind(&socket);
    let saved_requests = Arc::clone(&mock.saved_requests);
    let server = std::thread::spawn(move || mock.serve());

    let plan = AgentsHeadlessPlan {
        steps: vec![
            AgentsStep::WaitSettle { timeout_ms: 2500 },
            AgentsStep::Key("enter".to_string()),
        ],
        width: 120,
        height: 36,
    };
    let run = pa_tui::agents_view::run_agents_view(
        view_options(&socket, Some("s2")),
        AgentsViewUiMode::Headless(plan),
        None,
    )
    .await
    .expect("the first agents view run");
    assert!(run.outcome.selection.is_some(), "run one opened a row");
    let link = run.link.expect("the opening run hands its link back");

    let plan = AgentsHeadlessPlan {
        steps: vec![
            AgentsStep::Key("enter".to_string()),
            AgentsStep::WaitSettle { timeout_ms: 600 },
        ],
        width: 120,
        height: 36,
    };
    let run_two = pa_tui::agents_view::run_agents_view(
        view_options(&socket, Some("ghost-01")),
        AgentsViewUiMode::Headless(plan),
        Some(link),
    )
    .await
    .expect("the second agents view run");

    assert_eq!(
        run_two.outcome.selection,
        Some(SessionSelection::Attach("s1-live".to_string())),
        "the settled anchor opens the default row, never a hint"
    );
    let frames_text = run_two.outcome.frames.join("\n");
    assert!(
        !frames_text.contains("Still loading sessions"),
        "the open-time settle never arms the loading hint: {frames_text}"
    );
    {
        let requests = saved_requests.lock().unwrap();
        assert_eq!(
            requests.len(),
            1,
            "the carried catalog never re-fetches (run one's only): {requests:?}"
        );
    }

    let _ = server.join();
}

#[tokio::test]
async fn a_late_stream_frame_never_clobbers_the_settled_catalog() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let socket = dir.path().join("agents-view.sock");
    let mock = MockSupervisor::bind_with(&socket, true);
    let _saved_requests = Arc::clone(&mock.saved_requests);
    let server = std::thread::spawn(move || mock.serve());

    let plan = AgentsHeadlessPlan {
        steps: vec![
            AgentsStep::WaitSettle { timeout_ms: 2500 },
            AgentsStep::Key("enter".to_string()),
        ],
        width: 120,
        height: 36,
    };
    let run = pa_tui::agents_view::run_agents_view(
        view_options(&socket, Some("s2")),
        AgentsViewUiMode::Headless(plan),
        None,
    )
    .await
    .expect("the first agents view run");
    assert!(
        run.outcome.selection.is_some(),
        "the anchored row opened: {:?}",
        run.outcome.selection
    );
    let link = run.link.expect("the opening run hands its link back");

    let plan = AgentsHeadlessPlan {
        steps: vec![AgentsStep::WaitSettle { timeout_ms: 600 }],
        width: 120,
        height: 36,
    };
    let run_two = pa_tui::agents_view::run_agents_view(
        view_options(&socket, None),
        AgentsViewUiMode::Headless(plan),
        Some(link),
    )
    .await
    .expect("the second agents view run");
    let first = run_two.outcome.frames.first().cloned().unwrap_or_default();
    assert!(
        first.contains("carried alpha"),
        "the settled catalog's row paints (the response is authoritative):\n{first}"
    );
    assert!(
        !first.contains("stale clobber"),
        "the late un-enriched frame never upserts over the settled row:\n{first}"
    );

    let _ = server.join();
}
