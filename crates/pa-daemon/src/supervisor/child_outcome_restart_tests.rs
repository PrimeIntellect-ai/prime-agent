//! A settled child's outcome survives a supervisor restart: the parent
//! worker re-registers and republishes it to the fresh roster.
use super::*;
use crate::supervisor_roster::delta_push::supervisor_with_registered_worker;

#[tokio::test]
async fn settled_child_outcome_republishes_after_supervisor_restart_and_worker_reregistration() {
    async fn serve_supervisor_until_stopped(
        supervisor: Arc<Supervisor>,
        socket_path: std::path::PathBuf,
        ready_tx: tokio::sync::oneshot::Sender<()>,
        mut stop_rx: tokio::sync::oneshot::Receiver<()>,
    ) {
        crate::socket::prepare_socket_path(&socket_path)
            .await
            .unwrap();
        let listener = pa_types::platform::transport::bind_transport(&socket_path)
            .await
            .unwrap();
        let _ = ready_tx.send(());
        let mut conns = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                _ = &mut stop_rx => break,
                accepted = listener.accept() => match accepted {
                    Ok(stream) => {
                        let sup = Arc::clone(&supervisor);
                        conns.spawn(async move {
                            let _ = sup.handle_client(stream).await;
                        });
                    }
                    Err(_) => break,
                },
            }
        }
        drop(listener);
        conns.abort_all();
        while conns.join_next().await.is_some() {}
        let _ = std::fs::remove_file(&socket_path);
    }

    let dir = crate::test_support::restricted_temp_dir();
    let socket_path = dir.path().join("daemon.sock");
    let child_file = dir.path().join("child-restart.jsonl");
    let child_plain_summary = json!({
        "id": "a-child-restart",
        "lifecycle": "active",
        "activity": "idle",
        "isSessionActive": false,
        "isStreaming": false,
        "isCompacting": false,
        "activeSessionId": "a-child-restart",
        "sessionId": "s-child-restart",
        "sessionFile": child_file.to_string_lossy(),
        "sessionName": "kid-restart",
        "cwd": dir.path().to_string_lossy(),
        "rlmDepth": 1,
        "runtimeKind": "subagent",
        "rlmChildId": "child-restart",
        "parentSessionPath": dir.path().join("session.jsonl").to_string_lossy(),
        "parentActiveSessionId": "a-delta",
        "messageCount": 2,
        "attachedClients": 0,
        "workerState": "ready",
    });

    // 1. Boot supervisor #1 and connect parent registration + child registry.
    let supervisor1 = Arc::new(supervisor_with_registered_worker(dir.path()).await);
    let (ready1_tx, ready1_rx) = tokio::sync::oneshot::channel();
    let (stop1_tx, stop1_rx) = tokio::sync::oneshot::channel();
    let server1 = tokio::spawn(serve_supervisor_until_stopped(
        Arc::clone(&supervisor1),
        socket_path.clone(),
        ready1_tx,
        stop1_rx,
    ));
    ready1_rx.await.unwrap();
    supervisor1.write_roster_summary(&child_plain_summary, Some("w-child-1"));

    let link = Arc::new(crate::supervisor_link::SupervisorLink::new(
        socket_path.clone(),
    ));
    let sessions = Arc::new(crate::rlm_children::SupervisorChildSessions::new(
        link,
        dir.path().join("agent"),
        "a-delta".to_string(),
        Arc::new(crate::model_allowlist::ModelRefusalTelemetry::new(
            dir.path().join("agent"),
            true,
        )),
        "delta-token".to_string(),
    ));
    let parent_config = crate::worker::WorkerConfig {
        active_session_id: "w-delta".to_string(),
        socket_path: dir.path().join("worker.sock"),
        token: "delta-token".to_string(),
        agent_dir: dir.path().join("agent"),
        recovery_journal_path: dir.path().join("recovery.jsonl"),
        supervisor_socket_path: socket_path.clone(),
        worker_instance_id: "inst-parent".to_string(),
        telemetry_disabled: Some(true),
        script: None,
    };
    let registration = crate::registration::start(&parent_config).expect("registration handle");
    let mut reg_rx = registration.subscribe_registered();
    crate::roster_activity::spawn_child_outcome_republish_watch(&registration, &sessions);
    // Wait for initial boot registration with supervisor #1.
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while *reg_rx.borrow() == 0 {
            reg_rx.changed().await.expect("registration channel open");
        }
    })
    .await
    .expect("initial registration with supervisor #1");

    // Settle the child under supervisor #1.
    sessions
        .push_test_child(crate::rlm_children::RlmChildIdentity {
            rlm_child_id: "child-restart".to_string(),
            session_name: "kid-restart".to_string(),
            active_session_id: "a-child-restart".to_string(),
            session_id: Some("s-child-restart".to_string()),
        })
        .await;
    sessions.mark_replied("a-child-restart").await;
    sessions
        .settle_test_child_done("a-child-restart", Some("survived restart".to_string()))
        .await;
    let entry1 = supervisor1
        .roster
        .lock()
        .unwrap()
        .by_active_session_id("a-child-restart")
        .cloned()
        .expect("child row on supervisor #1");
    assert_eq!(entry1.summary["taskState"], "completed");
    assert_eq!(entry1.summary["repliedSinceTask"], true);
    assert_eq!(entry1.summary["answerPreview"], "survived restart");

    // 2. Restart supervisor: tear down supervisor #1 (closing its listener and
    //    active registration connection) and boot a brand-new supervisor #2
    //    with an empty in-memory `AgentRoster::child_outcomes`.
    let _ = stop1_tx.send(());
    server1.await.unwrap();

    let supervisor2 = Arc::new(supervisor_with_registered_worker(dir.path()).await);
    // Seed the child's plain post-restart summary (as if the child worker
    // re-registered and pushed a delta before the parent's republish).
    let plain_before = supervisor2
        .write_roster_summary(&child_plain_summary, Some("w-child-1"))
        .expect("plain child row on supervisor #2");
    assert!(
        plain_before.summary.get("taskState").is_none(),
        "fresh supervisor starts with empty in-memory child_outcomes"
    );

    let (ready2_tx, ready2_rx) = tokio::sync::oneshot::channel();
    let (stop2_tx, stop2_rx) = tokio::sync::oneshot::channel();
    let server2 = tokio::spawn(serve_supervisor_until_stopped(
        Arc::clone(&supervisor2),
        socket_path.clone(),
        ready2_tx,
        stop2_rx,
    ));
    ready2_rx.await.unwrap();

    // Parent worker automatically reconnects and re-registers with supervisor #2,
    // which triggers `republish_outcomes_after_registration` without any new
    // child transition.
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let recovered = supervisor2
                .roster
                .lock()
                .unwrap()
                .by_active_session_id("a-child-restart")
                .cloned();
            if let Some(entry) = recovered {
                if entry.summary.get("taskState").and_then(Value::as_str) == Some("completed")
                    && entry
                        .summary
                        .get("repliedSinceTask")
                        .and_then(Value::as_bool)
                        == Some(true)
                    && entry.summary.get("answerPreview").and_then(Value::as_str)
                        == Some("survived restart")
                {
                    break;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("settled child outcome republished to restarted supervisor #2");

    // Subsequent plain child deltas on supervisor #2 keep the republished outcome.
    let after_delta = supervisor2
        .write_roster_summary(&child_plain_summary, Some("w-child-1"))
        .expect("child row after delta on supervisor #2");
    assert_eq!(after_delta.summary["taskState"], "completed");
    assert_eq!(after_delta.summary["repliedSinceTask"], true);
    assert_eq!(after_delta.summary["answerPreview"], "survived restart");

    drop(registration);
    let _ = stop2_tx.send(());
    server2.await.unwrap();
}
