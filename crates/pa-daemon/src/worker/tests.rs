//! Worker tests.
use super::*;

thread_local! {
    pub(super) static BEFORE_REFINEMENT_ROW_BROADCAST: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

mod refinement_row_tests;

/// A created worker over the scripted engine.
async fn created_dispatch_worker() -> std::sync::Arc<Worker> {
    let dir = std::env::temp_dir().join(format!("pa-worker-susp-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let config = WorkerConfig {
        socket_path: dir.join("worker.sock"),
        supervisor_socket_path: std::path::PathBuf::new(),
        token: "token".to_string(),
        worker_instance_id: String::new(),
        active_session_id: "suspension-session".to_string(),
        agent_dir: dir.join("agent"),
        recovery_journal_path: dir.join("recovery.jsonl"),
        telemetry_disabled: None,
        script: Some(json!({ "responses": ["ack"] })),
    };
    let worker = std::sync::Arc::new(Worker::new(config, None));
    let created = worker
        .dispatch(
            "create",
            &json!({ "noSession": true, "cwd": "/tmp", "name": "suspension" }),
        )
        .await;
    assert!(created.success, "create failed: {created:?}");
    worker
}

/// The session events seen by an attached client since `mark`, in
/// wire order.
fn session_events_since(
    subscription: &mut tokio::sync::broadcast::Receiver<Arc<OutboundFrame>>,
) -> Vec<Value> {
    let mut events = Vec::new();
    while let Ok(frame) = subscription.try_recv() {
        if frame.outbound_type == "session_event" {
            if let Ok(outbound) = serde_json::from_slice::<Value>(&frame.payload) {
                events.push(outbound["event"].clone());
            }
        }
    }
    events
}

/// A fake supervisor link endpoint (unix): greets the link handshake,
/// answers every request line with success, and records the full command
/// values in arrival order. The callers read the field they need (roster
/// deltas read `command["summary"]`, message probes filter the type).
#[cfg(unix)]
pub(crate) fn fake_supervisor(
    socket: &std::path::Path,
) -> (
    std::sync::Arc<std::sync::Mutex<Vec<Value>>>,
    tokio::task::JoinHandle<()>,
) {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let listener = tokio::net::UnixListener::bind(socket).unwrap();
    let recorded = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
    let sink = std::sync::Arc::clone(&recorded);
    let server = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let sink = std::sync::Arc::clone(&sink);
            tokio::spawn(async move {
                let (reader, mut writer) = stream.into_split();
                writer
                    .write_all(
                        b"{\"type\":\"daemon_hello\",\"protocol\":{\"name\":\"prime-agent.daemon\",\"version\":7}}\n",
                    )
                    .await
                    .unwrap();
                let mut lines = BufReader::new(reader);
                loop {
                    let mut line = String::new();
                    if lines.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    if line.trim().is_empty() {
                        continue;
                    }
                    let Ok(request) = serde_json::from_str::<Value>(line.trim()) else {
                        continue;
                    };
                    let command = request["command"].clone();
                    sink.lock().unwrap().push(command.clone());
                    let response =
                        crate::protocol::response_line(&crate::protocol::response_success(
                            request["id"].as_str(),
                            command["type"].as_str().unwrap_or_default(),
                            None,
                        ));
                    writer
                        .write_all(serde_json::to_string(&response).unwrap().as_bytes())
                        .await
                        .unwrap();
                    writer.write_all(b"\n").await.unwrap();
                }
            });
        }
    });
    (recorded, server)
}

/// The daemon route of the billed-row report: the worker store tells the
/// observed sink about each billed row it appends (a `model_usage` call and a
/// compaction), once each, and nothing about a plain message.
#[tokio::test]
async fn the_worker_store_reports_each_billed_row_once() {
    use pa_core::session_engine::usage_store::UsageStore;
    let dir = tempfile::tempdir().unwrap();
    let session_dir = dir.path().join("sessions");
    std::fs::create_dir_all(&session_dir).unwrap();
    let worker = Worker::new(
        WorkerConfig {
            socket_path: dir.path().join("worker.sock"),
            supervisor_socket_path: std::path::PathBuf::new(),
            token: "token".to_string(),
            worker_instance_id: String::new(),
            active_session_id: "billed-session".to_string(),
            agent_dir: dir.path().join("agent"),
            recovery_journal_path: dir.path().join("recovery.jsonl"),
            telemetry_disabled: Some(true),
            script: Some(json!({ "responses": [] })),
        },
        None,
    );
    let created = worker
        .dispatch(
            "create",
            &json!({ "cwd": dir.path(), "sessionDir": session_dir, "name": "billed" }),
        )
        .await;
    assert!(created.success, "create failed: {created:?}");
    let store = CoreUsageStore {
        core: Arc::clone(&worker.core),
        usage_reports: crate::usage_report::UsageReports::disabled(),
    };
    let session_id = {
        let core = worker.core.lock().unwrap();
        core.store.as_ref().unwrap().session_id().to_string()
    };
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink_seen = Arc::clone(&seen);
    store
        .observe_billed_rows(Arc::new(
            move |row: &pa_core::session::billed_row::BilledRow| {
                sink_seen.lock().unwrap().push(row.usage.total_tokens);
            },
        ))
        .await;
    let usage = |tokens: u64| pa_types::ai::Usage {
        input: tokens,
        total_tokens: tokens,
        ..Default::default()
    };
    store
        .append_model_usage(
            session_id,
            pa_core::session_engine::model_usage::ModelUsage::new(
                "side_question",
                "p",
                "m",
                usage(30),
            )
            .unwrap(),
        )
        .await
        .unwrap();
    {
        let mut core = worker.core.lock().unwrap();
        let file = core.store.as_mut().unwrap();
        file.persist_entry(
            "message",
            json!({ "message": { "role": "user", "content": "hi", "timestamp": 0 } }),
        )
        .unwrap();
        file.persist_entry(
            "compaction",
            json!({ "summary": "s", "firstKeptEntryId": "x", "tokensBefore": 1, "usage": usage(50) }),
        )
        .unwrap();
    }
    assert_eq!(*seen.lock().unwrap(), vec![30, 50]);
}

mod abort_boundary_tests;
mod connection_state_tests;
mod goal_tests;
mod kill_broadcast_tests;
mod last_answer_tests;
mod navigation_pause_tests;
mod queue_tests;
mod sidecar_exit_tests;
mod summary_tests;
mod wake_starvation_tests;
mod warning_marker_tests;
mod windowed_attach_tests;
#[tokio::test]
async fn background_refinement_event_is_fenced_to_its_review_session() {
    let dir = std::env::temp_dir().join(format!("pa-refine-event-{}", uuid::Uuid::new_v4()));
    let worker = Worker::new(
        WorkerConfig {
            socket_path: dir.join("worker.sock"),
            supervisor_socket_path: std::path::PathBuf::new(),
            token: "token".to_string(),
            worker_instance_id: String::new(),
            active_session_id: "refinement-session".to_string(),
            agent_dir: dir.join("agent"),
            recovery_journal_path: dir.join("recovery.jsonl"),
            telemetry_disabled: None,
            script: Some(json!({ "responses": [] })),
        },
        None,
    );
    let mut subscription = worker.events.subscribe();
    let original = SessionFile::create("/tmp", None, 0);
    let original_id = original.session_id().to_string();
    worker.core.lock().unwrap().store = Some(original);
    assert!(emit_refinement_event_for_session(
        &worker.core,
        &worker.events,
        &original_id,
        json!({ "type": "refine_complete" }),
    ));
    assert_eq!(session_events_since(&mut subscription).len(), 1);

    worker.core.lock().unwrap().store = Some(SessionFile::create("/tmp", None, 0));
    assert!(!emit_refinement_event_for_session(
        &worker.core,
        &worker.events,
        &original_id,
        json!({ "type": "refine_complete" }),
    ));
    assert!(!emit_refinement_event_for_session(
        &worker.core,
        &worker.events,
        &original_id,
        json!({ "type": "refine_failed", "error": "old session" }),
    ));
    assert!(session_events_since(&mut subscription).is_empty());
}

/// A bill made in one session never lands in the session the worker moved
/// to: once `core.store` holds the replacement, the store refuses it.
#[tokio::test]
async fn a_bill_made_before_a_session_replace_never_lands_in_the_replacement() {
    use pa_core::session_engine::usage_store::UsageStore as _;
    let dir = std::env::temp_dir().join(format!("pa-bill-fence-{}", uuid::Uuid::new_v4()));
    let worker = Worker::new(
        WorkerConfig {
            socket_path: dir.join("worker.sock"),
            supervisor_socket_path: std::path::PathBuf::new(),
            token: "token".to_string(),
            worker_instance_id: String::new(),
            active_session_id: "bill-session".to_string(),
            agent_dir: dir.join("agent"),
            recovery_journal_path: dir.join("recovery.jsonl"),
            telemetry_disabled: None,
            script: Some(json!({ "responses": [] })),
        },
        None,
    );
    let bill = || {
        pa_core::session_engine::model_usage::ModelUsage::new(
            "compaction_discarded",
            "p",
            "m",
            pa_types::ai::Usage {
                input: 5,
                total_tokens: 5,
                ..Default::default()
            },
        )
        .unwrap()
    };
    let billed_rows = |worker: &Worker| {
        let core = worker.core.lock().unwrap();
        core.store
            .as_ref()
            .unwrap()
            .entries()
            .iter()
            .filter(|entry| entry.type_ == "custom")
            .count()
    };
    let session_at = |name: &str| {
        let mut file = SessionFile::create("/tmp", None, 0);
        file.set_path(dir.join(name));
        file
    };
    let store = CoreUsageStore {
        core: Arc::clone(&worker.core),
        usage_reports: crate::usage_report::UsageReports::disabled(),
    };
    let original = session_at("original.jsonl");
    let original_id = original.session_id().to_string();
    worker.core.lock().unwrap().store = Some(original);
    store
        .append_model_usage(original_id.clone(), bill())
        .await
        .unwrap();
    assert_eq!(billed_rows(&worker), 1);

    worker.core.lock().unwrap().store = Some(session_at("replacement.jsonl"));
    assert!(store.append_model_usage(original_id, bill()).await.is_err());
    assert_eq!(billed_rows(&worker), 0);
}

#[tokio::test(start_paused = true)]
async fn wait_for_idle_bounds_one_busy_slice_without_stopping_work() {
    let worker = created_dispatch_worker().await;
    for _ in 0..4 {
        tokio::task::yield_now().await;
    }
    worker.core.lock().unwrap().busy = true;

    let waiting_worker = std::sync::Arc::clone(&worker);
    let mut bounded = tokio::spawn(async move {
        waiting_worker
            .dispatch(
                "wait_for_idle",
                &json!({"timeoutMs": 25, "waitForRlmQuiescence": true}),
            )
            .await
    });
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_millis(25)).await;
    let bounded_response = tokio::time::timeout(Duration::from_millis(1), &mut bounded).await;
    assert!(
        worker.core.lock().unwrap().busy,
        "a wait timeout must not stop the running work"
    );
    let state = worker.dispatch("get_state", &json!({})).await;
    assert!(
        state.success,
        "state access failed during a bounded wait: {state:?}"
    );

    let bounded_response = if let Ok(response) = bounded_response {
        response.expect("bounded worker task")
    } else {
        // Let the old unbounded implementation finish so the regression fails
        // on its response shape instead of hanging the test process.
        worker.core.lock().unwrap().busy = false;
        worker.idle_notify.notify_waiters();
        bounded.await.expect("unbounded worker task")
    };
    assert!(bounded_response.success);
    assert_eq!(bounded_response.data, Some(json!({"timedOut": true})));

    let zero_busy = worker
        .dispatch("wait_for_idle", &json!({"timeoutMs": 0}))
        .await;
    assert!(zero_busy.success);
    assert_eq!(zero_busy.data, Some(json!({"timedOut": true})));
    assert!(worker.core.lock().unwrap().busy);

    worker.core.lock().unwrap().busy = true;
    let waiting_worker = std::sync::Arc::clone(&worker);
    let unbounded =
        tokio::spawn(async move { waiting_worker.dispatch("wait_for_idle", &json!({})).await });
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_hours(1)).await;
    assert!(
        !unbounded.is_finished(),
        "an omitted timeout must keep the long quiescence wait"
    );
    worker.core.lock().unwrap().busy = false;
    worker.idle_notify.notify_waiters();
    let idle_response = unbounded.await.expect("unbounded worker task");
    assert!(idle_response.success);
    let immediate = worker
        .dispatch("wait_for_idle", &json!({"timeoutMs": 0}))
        .await;
    assert!(immediate.success, "an idle worker must answer immediately");
    assert_eq!(
        immediate.data, None,
        "an idle observation keeps the old response shape"
    );
}

/// The parent's child wait (`waitForRlmQuiescence`) holds while a
/// background completion is still owed and answers once it delivers. A held
/// input pause keeps the owed `[bash-done]` row queued while the session
/// itself reads idle.
#[tokio::test(start_paused = true)]
async fn child_wait_holds_while_a_background_completion_is_owed() {
    let worker = created_dispatch_worker().await;
    for _ in 0..4 {
        tokio::task::yield_now().await;
    }
    let pause = worker.hold_queued_work_pause("owed-completion");
    admit_kernel_notice(
        &worker.recovery,
        &worker.core,
        &worker.work_notify,
        crate::engine::KernelNotice::bash_completion(4321, "fixture command", 0),
        || false,
    );
    let waiting_worker = std::sync::Arc::clone(&worker);
    let waiting = tokio::spawn(async move {
        waiting_worker
            .dispatch(
                "wait_for_idle",
                &json!({"timeoutMs": 60_000, "waitForRlmQuiescence": true}),
            )
            .await
    });
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_secs(1)).await;
    assert!(
        !waiting.is_finished(),
        "the child wait must hold while a completion is owed"
    );

    // The owed row delivers: its turn end notifies idle.
    {
        let mut core = worker.core.lock().unwrap();
        core.steering.clear();
        core.follow_up.clear();
    }
    worker.idle_notify.notify_waiters();
    let response = waiting.await.expect("child wait task");
    assert!(response.success);
    assert_eq!(
        response.data, None,
        "the wait answered on delivery, not timeout"
    );
    drop(pause);
}

#[tokio::test]
async fn get_state_and_connection_state_expose_queued_input_suspended_and_clear_on_follow_up() {
    let worker = created_dispatch_worker().await;

    let initial_state = worker.dispatch("get_state", &json!({})).await;
    assert!(initial_state.success);
    let data = initial_state.data.as_ref().unwrap();
    assert!(data.get("queuedInputSuspended").is_none(), "{data}");
    assert!(
        data["sessionActions"].get("queuedInputSuspended").is_none(),
        "{data}"
    );
    let initial_conn = worker.dispatch("get_connection_state", &json!({})).await;
    assert!(initial_conn.success);
    assert!(initial_conn
        .data
        .as_ref()
        .unwrap()
        .get("queuedInputSuspended")
        .is_none());

    let aborted = worker.dispatch("abort", &json!({})).await;
    assert!(aborted.success);
    let suspended_state = worker.dispatch("get_state", &json!({})).await;
    let s_data = suspended_state.data.as_ref().unwrap();
    assert_eq!(s_data["queuedInputSuspended"], true, "{s_data}");
    assert_eq!(
        s_data["sessionActions"]["queuedInputSuspended"], true,
        "{s_data}"
    );
    let suspended_conn = worker.dispatch("get_connection_state", &json!({})).await;
    let c_data = suspended_conn.data.as_ref().unwrap();
    assert_eq!(c_data["queuedInputSuspended"], true, "{c_data}");
    assert_eq!(
        c_data["sessionActions"]["queuedInputSuspended"], true,
        "{c_data}"
    );

    let rejected = worker
        .dispatch("prompt", &json!({ "message": "plain prompt" }))
        .await;
    assert!(!rejected.success);

    let resumed = worker
        .dispatch(
            "prompt",
            &json!({ "message": "resume", "streamingBehavior": "followUp" }),
        )
        .await;
    assert!(resumed.success, "{resumed:?}");
    let after_state = worker.dispatch("get_state", &json!({})).await;
    let a_data = after_state.data.as_ref().unwrap();
    assert!(a_data.get("queuedInputSuspended").is_none(), "{a_data}");
    assert!(
        a_data["sessionActions"]
            .get("queuedInputSuspended")
            .is_none(),
        "{a_data}"
    );
}

#[tokio::test]
async fn suspended_state_waits_for_idle_during_busy_abort_and_broadcasts_clear_on_resume() {
    let worker = created_dispatch_worker().await;
    let mut rx = worker.events.subscribe();

    // While a turn is still busy, `abort` sets `queued_input_suspended`, but
    // public state must NOT advertise `queuedInputSuspended: true` yet (a
    // follow-up sent while busy cannot clear the gate).
    worker.core.lock().unwrap().busy = true;
    let aborted = worker.dispatch("abort", &json!({})).await;
    assert!(aborted.success);
    let busy_state = worker.dispatch("get_state", &json!({})).await;
    let b_data = busy_state.data.as_ref().unwrap();
    assert!(
        b_data.get("queuedInputSuspended").is_none(),
        "must not expose suspension while turn is still busy: {b_data}"
    );
    assert!(
        b_data["sessionActions"]
            .get("queuedInputSuspended")
            .is_none(),
        "must not expose suspension in sessionActions while busy: {b_data}"
    );

    // Once the cancelled turn settles to idle, `queuedInputSuspended: true` surfaces.
    worker.core.lock().unwrap().busy = false;
    let _ = crate::worker::summary::emit_action_update_fresh(&worker.core, &worker.events);
    let idle_state = worker.dispatch("get_state", &json!({})).await;
    assert_eq!(
        idle_state.data.as_ref().unwrap()["queuedInputSuspended"],
        true
    );

    // Drain any prior events, then verify `resume_queued_input` broadcasts
    // a `session_action_update` clearing `queuedInputSuspended`.
    while rx.try_recv().is_ok() {}
    worker.resume_queued_input();
    let mut saw_clear = false;
    while let Ok(frame) = rx.try_recv() {
        let parsed: serde_json::Value = serde_json::from_slice(&frame.payload).unwrap();
        if parsed["event"]["type"] == "session_action_update"
            && parsed["event"]["actions"]
                .get("queuedInputSuspended")
                .is_none()
        {
            saw_clear = true;
        }
    }
    assert!(
        saw_clear,
        "resume_queued_input must broadcast a session_action_update clearing queuedInputSuspended"
    );
}
