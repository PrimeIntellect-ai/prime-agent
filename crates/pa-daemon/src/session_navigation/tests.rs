use super::*;
use serde_json::json;
use std::sync::Arc;

async fn created_worker() -> Arc<Worker> {
    let dir = std::env::temp_dir().join(format!("pa-worker-nav-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let config = crate::worker::WorkerConfig {
        socket_path: dir.join("worker.sock"),
        supervisor_socket_path: std::path::PathBuf::new(),
        token: "token".to_string(),
        worker_instance_id: String::new(),
        active_session_id: "nav-session".to_string(),
        agent_dir: dir.join("agent"),
        recovery_journal_path: dir.join("recovery.jsonl"),
        telemetry_disabled: None,
        script: Some(json!({ "responses": ["ack"] })),
    };
    let worker = Arc::new(Worker::new(config, None));
    let created = worker
        .dispatch(
            "create",
            &json!({ "noSession": true, "cwd": "/tmp", "name": "nav" }),
        )
        .await;
    assert!(created.success, "create failed: {created:?}");
    worker
}

#[tokio::test]
async fn new_session_answers_the_ts_cancelled_shape() {
    let worker = created_worker().await;
    let response = worker
        .dispatch("new_session", &json!({ "activeSessionId": "nav-session" }))
        .await;
    assert_eq!(response.data, Some(json!({ "cancelled": false })));
    let stats = worker
        .dispatch(
            "get_session_stats",
            &json!({ "activeSessionId": "nav-session" }),
        )
        .await;
    assert!(stats.success, "{stats:?}");
}

#[tokio::test]
async fn switch_session_replaces_the_store_and_fails_on_missing_files() {
    let worker = created_worker().await;
    let response = worker
            .dispatch(
                "switch_session",
                &json!({ "activeSessionId": "nav-session", "sessionPath": "/tmp/definitely-missing.jsonl" }),
            )
            .await;
    assert!(!response.success, "{response:?}");
    assert!(
        response
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("/tmp/definitely-missing.jsonl"),
        "{response:?}"
    );
}

/// A tree move is not a replacement: the built session stays warm.
#[tokio::test]
async fn replacement_flows_retire_only_on_a_prepared_file() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let sessions_dir = dir.path().join("sessions");
    std::fs::create_dir_all(&sessions_dir).expect("sessions dir");
    let config = crate::worker::WorkerConfig {
        socket_path: dir.path().join("worker.sock"),
        supervisor_socket_path: std::path::PathBuf::new(),
        token: "token".to_string(),
        worker_instance_id: String::new(),
        active_session_id: "replacement-session".to_string(),
        agent_dir: dir.path().join("agent"),
        recovery_journal_path: dir.path().join("recovery.jsonl"),
        telemetry_disabled: None,
        script: Some(json!({
            "engine": "faux",
            "responses": [{ "text": "one" }, { "text": "two" }],
        })),
    };
    let worker = Arc::new(Worker::new(config, None));
    let created = worker
        .dispatch(
            "create",
            &json!({
                "cwd": dir.path().to_string_lossy(),
                "sessionDir": sessions_dir.to_string_lossy(),
            }),
        )
        .await;
    assert!(created.success, "create failed: {created:?}");
    let session_id = "replacement-session".to_string();
    let prompted = worker
        .dispatch(
            "prompt_and_wait",
            &json!({ "activeSessionId": session_id, "message": "hello" }),
        )
        .await;
    assert!(prompted.success, "prompt failed: {prompted:?}");
    let engine = worker
        .agent_engine
        .as_ref()
        .expect("faux script drives the real engine")
        .clone();
    let session_built = || {
        let engine = std::sync::Arc::clone(&engine);
        tokio::task::spawn_blocking(move || engine.session.blocking_lock().is_some())
    };
    assert!(
        session_built().await.expect("built join"),
        "the turn built the session"
    );

    // A failed switch prepare leaves the live session untouched: no teardown ran.
    let failed = worker
        .dispatch(
            "switch_session",
            &json!({
                "activeSessionId": session_id,
                "sessionPath": "/tmp/definitely-missing-replacement.jsonl",
            }),
        )
        .await;
    assert!(
        !failed.success,
        "missing switch target succeeded: {failed:?}"
    );
    assert!(
        session_built().await.expect("built join"),
        "a failed prepare must not retire the session"
    );

    // A tree move is not a replacement: the built session stays warm.
    let tree = worker
        .dispatch(
            "get_session_tree",
            &json!({ "activeSessionId": session_id }),
        )
        .await;
    assert!(tree.success, "tree failed: {tree:?}");
    assert!(
        session_built().await.expect("built join"),
        "a tree move must keep the session warm"
    );

    // A successful replacement retires the built session and rebuilds it in the background.
    let replaced = worker
        .dispatch("new_session", &json!({ "activeSessionId": session_id }))
        .await;
    assert_eq!(
        replaced.data,
        Some(json!({ "cancelled": false })),
        "new_session failed: {replaced:?}"
    );
    let second = worker
        .dispatch(
            "prompt_and_wait",
            &json!({ "activeSessionId": session_id, "message": "again" }),
        )
        .await;
    assert!(
        second.success,
        "the replacement session's turn failed: {second:?}"
    );
    assert!(
        session_built().await.expect("built join"),
        "the replacement session rebuilt"
    );

    // The worker (and its engine's private runtime) must drop off the
    // async context.
    let worker_for_drop = worker;
    drop(engine);
    tokio::task::spawn_blocking(move || drop(worker_for_drop))
        .await
        .expect("worker drop join");
}

/// A replaced session is live: the teardown closes the OLD session, and
/// the moved-to session still runs its goal loop (a stale close would
/// stop every continuation mint after the first turn).
// The faux provider registration is global; the lock must span the
// awaited turns that consume its queue.
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn a_replaced_session_continues_its_goal() {
    let _faux = crate::agent_engine::FAUX_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = tempfile::TempDir::new().expect("temp dir");
    let sessions_dir = dir.path().join("sessions");
    std::fs::create_dir_all(&sessions_dir).expect("sessions dir");
    // No provider retry: the exhausted faux script ends the loop at once.
    std::fs::create_dir_all(dir.path().join("agent")).expect("agent dir");
    std::fs::write(
        dir.path().join("agent").join("settings.json"),
        json!({ "retry": { "enabled": false } }).to_string(),
    )
    .expect("settings");
    let config = crate::worker::WorkerConfig {
        socket_path: dir.path().join("worker.sock"),
        supervisor_socket_path: std::path::PathBuf::new(),
        token: "token".to_string(),
        worker_instance_id: String::new(),
        active_session_id: "replaced-goal-session".to_string(),
        agent_dir: dir.path().join("agent"),
        recovery_journal_path: dir.path().join("recovery.jsonl"),
        telemetry_disabled: None,
        script: Some(json!({
            "engine": "faux",
            "responses": ["before the replacement", "goal start", "goal continuation"],
        })),
    };
    let worker = Arc::new(Worker::new(config, None));
    let created = worker
        .dispatch(
            "create",
            &json!({
                "cwd": dir.path().to_string_lossy(),
                "sessionDir": sessions_dir.to_string_lossy(),
            }),
        )
        .await;
    assert!(created.success, "create failed: {created:?}");
    let session_id = "replaced-goal-session";
    let prompted = worker
        .dispatch(
            "prompt_and_wait",
            &json!({ "activeSessionId": session_id, "message": "hello" }),
        )
        .await;
    assert!(prompted.success, "prompt failed: {prompted:?}");
    let replaced = worker
        .dispatch("new_session", &json!({ "activeSessionId": session_id }))
        .await;
    assert_eq!(
        replaced.data,
        Some(json!({ "cancelled": false })),
        "new_session failed: {replaced:?}"
    );
    let goal = worker
        .dispatch(
            "prompt_and_wait",
            &json!({ "activeSessionId": session_id, "message": "/goal keep going" }),
        )
        .await;
    assert!(goal.success, "the goal start failed: {goal:?}");
    let idle = worker.dispatch("wait_for_idle", &json!({})).await;
    assert!(idle.success, "the goal loop never settled: {idle:?}");
    let state = worker.engine.goal_state_value();
    assert!(
        state["continuationsUsed"].as_u64().unwrap_or(0) >= 1,
        "the replaced session never continued its goal: {state}"
    );

    // The worker (and its engine's private runtime) must drop off the
    // async context.
    tokio::task::spawn_blocking(move || drop(worker))
        .await
        .expect("worker drop join");
}

#[tokio::test]
async fn switch_session_rebinds_the_worker_cwd_and_new_session_keeps_it() {
    let worker = created_worker().await;
    let state = worker
        .dispatch("get_state", &json!({ "activeSessionId": "nav-session" }))
        .await;
    assert!(state.success, "{state:?}");
    assert_eq!(state.data.as_ref().unwrap()["cwd"], "/tmp");

    // A target session file recording another existing cwd.
    let target_cwd = tempfile::TempDir::new().expect("target cwd");
    let target = target_cwd.path().join("switch-target.jsonl");
    std::fs::write(
        &target,
        format!(
            "{}\n",
            json!({
                "type": "session",
                "id": "switch-target",
                "timestamp": "2026-09-21T00:00:00.000Z",
                "cwd": target_cwd.path().to_string_lossy(),
            })
        ),
    )
    .expect("write switch target");
    let switched = worker
        .dispatch(
            "switch_session",
            &json!({
                "activeSessionId": "nav-session",
                "sessionPath": target.to_string_lossy(),
            }),
        )
        .await;
    assert!(switched.success, "{switched:?}");
    let state = worker
        .dispatch("get_state", &json!({ "activeSessionId": "nav-session" }))
        .await;
    let target_cwd = target_cwd.path().to_string_lossy().to_string();
    assert_eq!(state.data.as_ref().unwrap()["cwd"], target_cwd);

    // A target whose stored cwd no longer exists fails at the prepare
    // (TS `MissingSessionCwdError`); the live session keeps its rebound cwd.
    let gone_dir = tempfile::TempDir::new().expect("gone dir");
    let gone = gone_dir.path().join("gone-target.jsonl");
    std::fs::write(
        &gone,
        format!(
            "{}\n",
            json!({
                "type": "session",
                "id": "gone-target",
                "timestamp": "2026-09-21T00:00:00.000Z",
                "cwd": gone_dir.path().join("missing-cwd"),
            })
        ),
    )
    .expect("write gone target");
    let failed = worker
        .dispatch(
            "switch_session",
            &json!({
                "activeSessionId": "nav-session",
                "sessionPath": gone.to_string_lossy(),
            }),
        )
        .await;
    assert!(!failed.success, "{failed:?}");
    assert!(
        failed
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("Stored session working directory does not exist"),
        "{failed:?}"
    );
    let state = worker
        .dispatch("get_state", &json!({ "activeSessionId": "nav-session" }))
        .await;
    assert_eq!(state.data.as_ref().unwrap()["cwd"], target_cwd);

    let fresh = worker
        .dispatch("new_session", &json!({ "activeSessionId": "nav-session" }))
        .await;
    assert!(fresh.success, "{fresh:?}");
    let state = worker
        .dispatch("get_state", &json!({ "activeSessionId": "nav-session" }))
        .await;
    assert_eq!(state.data.as_ref().unwrap()["cwd"], target_cwd);
}

#[tokio::test]
async fn fork_rebinds_the_scheduled_jobs_onto_the_forked_session() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let sessions_dir = dir.path().join("sessions");
    std::fs::create_dir_all(&sessions_dir).expect("sessions dir");
    let config = crate::worker::WorkerConfig {
        socket_path: dir.path().join("worker.sock"),
        supervisor_socket_path: std::path::PathBuf::new(),
        token: "token".to_string(),
        worker_instance_id: String::new(),
        active_session_id: "fork-schedule-session".to_string(),
        agent_dir: dir.path().join("agent"),
        recovery_journal_path: dir.path().join("recovery.jsonl"),
        telemetry_disabled: None,
        script: Some(json!({ "responses": ["ack"] })),
    };
    let worker = Arc::new(Worker::new(config, None));
    let created = worker
        .dispatch(
            "create",
            &json!({
                "cwd": dir.path().to_string_lossy(),
                "sessionDir": sessions_dir.to_string_lossy(),
            }),
        )
        .await;
    assert!(created.success, "create failed: {created:?}");
    // One user message so the fork has a branch point.
    let entry_id = {
        let mut core = worker.core.lock().unwrap();
        let store = core.store.as_mut().expect("created store");
        let entry_id =
            store.append_message(&json!({ "role": "user", "content": "hi", "timestamp": 1u64 }));
        let _ = store.rewrite();
        entry_id
    };
    let added = worker
        .dispatch(
            "cron_add",
            &json!({
                "activeSessionId": "fork-schedule-session",
                "schedule": "in 10m",
                "prompt": "run me",
            }),
        )
        .await;
    assert!(added.success, "cron_add failed: {added:?}");
    let source_file = {
        let core = worker.core.lock().unwrap();
        core.store
            .as_ref()
            .expect("store")
            .path
            .to_string_lossy()
            .to_string()
    };

    let forked = worker
        .dispatch(
            "fork",
            &json!({
                "activeSessionId": "fork-schedule-session",
                "entryId": entry_id,
                "position": "at",
            }),
        )
        .await;
    assert!(forked.success, "fork failed: {forked:?}");

    let (forked_file, forked_id, forked_cwd) = {
        let core = worker.core.lock().unwrap();
        let store = core.store.as_ref().expect("forked store");
        (
            store.path.to_string_lossy().to_string(),
            store.session_id().to_string(),
            core.cwd.clone(),
        )
    };
    assert_ne!(forked_file, source_file, "fork did not move the store");
    let jobs = worker.scheduled.store().list();
    assert_eq!(jobs.len(), 1, "{jobs:?}");
    assert_eq!(jobs[0].session_file, forked_file, "{jobs:?}");
    assert_eq!(jobs[0].session_id, forked_id, "{jobs:?}");
    assert_eq!(jobs[0].active_session_id, "fork-schedule-session");
    assert_eq!(jobs[0].cwd, forked_cwd, "{jobs:?}");
}

#[tokio::test]
async fn import_jsonl_answers_the_ts_file_not_found_error() {
    let worker = created_worker().await;
    let response = worker
        .dispatch(
            "import_jsonl",
            &json!({ "activeSessionId": "nav-session", "inputPath": "/tmp/no-such-import.jsonl" }),
        )
        .await;
    assert!(!response.success, "{response:?}");
    assert_eq!(
        response.error.as_deref(),
        Some("File not found: /tmp/no-such-import.jsonl")
    );
    // The typed error info lets the client render the TS import error surface.
    assert_eq!(
        response.error_info,
        Some(DaemonErrorInfo::SessionImportFileNotFound {
            file_path: "/tmp/no-such-import.jsonl".to_string()
        })
    );
}

/// The typed issue carries the fallback cwd the client's confirm answers with.
#[tokio::test]
async fn import_jsonl_answers_the_ts_missing_cwd_error_info() {
    let dir = std::env::temp_dir().join(format!("pa-import-cwd-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    // The import copies its input into the live session's directory, so the worker starts on a
    // real file.
    let live = dir.join("live-session.jsonl");
    let mut live_file = SessionFile::create("/tmp", None, 0);
    live_file.set_path(live.clone());
    live_file.rewrite().unwrap();
    let config = crate::worker::WorkerConfig {
        socket_path: dir.join("worker.sock"),
        supervisor_socket_path: std::path::PathBuf::new(),
        token: "token".to_string(),
        worker_instance_id: String::new(),
        active_session_id: "nav-session".to_string(),
        agent_dir: dir.join("agent"),
        recovery_journal_path: dir.join("recovery.jsonl"),
        telemetry_disabled: None,
        script: Some(json!({ "responses": ["ack"] })),
    };
    let worker = Arc::new(crate::worker::Worker::new(config, None));
    let created = worker
        .dispatch(
            "create",
            &json!({ "cwd": "/tmp", "name": "nav", "sessionPath": live.to_string_lossy() }),
        )
        .await;
    assert!(created.success, "create failed: {created:?}");
    let gone = dir.join("gone-session.jsonl");
    let gone_cwd = dir.join("gone-cwd");
    // A well-formed session file whose stored cwd no longer exists.
    let mut file = SessionFile::create(&gone_cwd.to_string_lossy(), None, 0);
    file.set_path(gone.clone());
    file.rewrite().unwrap();
    let response = worker
        .dispatch(
            "import_jsonl",
            &json!({
                "activeSessionId": "nav-session",
                "inputPath": gone.to_string_lossy(),
            }),
        )
        .await;
    assert!(!response.success, "{response:?}");
    assert!(
        response
            .error
            .as_deref()
            .unwrap_or_default()
            .starts_with("Stored session working directory does not exist:"),
        "the TS-verbatim error text, got {response:?}"
    );
    match response.error_info {
        Some(DaemonErrorInfo::MissingSessionCwd { issue }) => {
            assert_eq!(issue["sessionCwd"], json!(gone_cwd.to_string_lossy()));
            assert_eq!(issue["fallbackCwd"], json!("/tmp"));
        }
        other => panic!("expected the typed missing-cwd error info, got {other:?}"),
    }
}
