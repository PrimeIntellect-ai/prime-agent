use super::*;

async fn supervisor_with_registered_worker(dir: &Path) -> Supervisor {
    let supervisor = Supervisor::new(crate::supervisor::SupervisorOptions {
        socket_path: dir.join("daemon.sock"),
        agent_dir: dir.join("agent"),
    })
    .expect("supervisor");
    let descriptor = pa_types::daemon::DaemonWorkerDescriptor {
        version: 1,
        worker_id: "w-delta".to_string(),
        pid: 4242,
        process_start_id: None,
        socket_path: dir.join("worker.sock").to_string_lossy().to_string(),
        recovery_journal_path: dir.join("recovery.jsonl").to_string_lossy().to_string(),
        orphan_process_journal_path: None,
        supervisor_socket_path: dir.join("daemon.sock").to_string_lossy().to_string(),
        authentication_token: "delta-token".to_string(),
        worker_instance_id: None,
        root_active_session_id: "a-delta".to_string(),
        owner_client_id: None,
        root_session_id: None,
        session_file: Some(dir.join("session.jsonl").to_string_lossy().to_string()),
        session_dir: Some(dir.to_string_lossy().to_string()),
        telemetry_disabled: Some(true),
        created_at: "t".to_string(),
        updated_at: "t".to_string(),
        lifecycle: pa_types::daemon::DaemonWorkerLifecycle::Ready,
        create_command: pa_types::daemon::DurableDaemonCreateCommand {
            session_path: None,
            no_session: None,
            rest: Map::default(),
        },
        consecutive_failures: 0,
        stop_requested_at: None,
        archive_on_stop: None,
        last_failure_at: None,
        last_error: None,
        rest: Map::default(),
    };
    supervisor
        .registry
        .insert(ResidentWorker::new(
            "w-delta".to_string(),
            descriptor,
            dir.join("descriptor.json"),
        ))
        .await;
    supervisor
}

fn flip_summary(dir: &Path, busy: bool) -> Value {
    json!({
        "id": "a-delta",
        "lifecycle": "active",
        "activity": if busy { "working" } else { "idle" },
        "isSessionActive": busy,
        "isStreaming": busy,
        "isCompacting": false,
        "activeSessionId": "a-delta",
        "sessionId": "s-delta",
        "sessionFile": dir.join("session.jsonl").to_string_lossy(),
        "sessionName": "bench",
        "cwd": dir.to_string_lossy(),
        "rlmDepth": 0,
        "runtimeKind": "top-level",
        "messageCount": 12,
        "attachedClients": 0,
        "thinkingLevel": "default",
        "lastActivityAt": "2026-09-23T00:00:00.000Z",
        "created": "2026-09-23T00:00:00.000Z",
        "modified": "2026-09-23T00:00:00.000Z",
        "workerState": "ready",
        "workerPid": 4242,
    })
}

#[tokio::test]
async fn worker_roster_delta_drops_stale_sequences() {
    fn summary(level: &str) -> Value {
        serde_json::json!({
            "sessionId": "s1",
            "activeSessionId": "s1",
            "activity": "idle",
            "thinkingLevel": level,
        })
    }
    async fn delta(
        supervisor: &Arc<Supervisor>,
        token: &str,
        level: &str,
        sequence: Option<u64>,
        instance: &str,
    ) -> DaemonResponse {
        supervisor
            .handle_worker_roster_delta(
                "d",
                "worker_roster_delta",
                WorkerRosterDelta {
                    worker_token: token.to_string(),
                    summary: summary(level),
                    removed: Vec::new(),
                    sequence,
                    worker_instance_id: Some(instance.to_string()),
                },
            )
            .await
    }

    let dir = std::env::temp_dir().join(format!("pa-roster-seq-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let supervisor = Arc::new(
        Supervisor::new(crate::supervisor::SupervisorOptions {
            socket_path: dir.join("supervisor.sock"),
            agent_dir: dir.join("agent"),
        })
        .expect("supervisor"),
    );
    let descriptor: pa_types::daemon::DaemonWorkerDescriptor =
        serde_json::from_value(serde_json::json!({
            "version": 2,
            "workerId": "seq-worker",
            "pid": 0,
            "socketPath": "/tmp/none.sock",
            "recoveryJournalPath": "/tmp/none.jsonl",
            "supervisorSocketPath": "/tmp/none.sock",
            "authenticationToken": "seq-token",
            "workerInstanceId": "i1",
            "rootActiveSessionId": "s1",
            "createdAt": "2026-09-23T00:00:00Z",
            "updatedAt": "2026-09-23T00:00:00Z",
            "lifecycle": "ready",
            "createCommand": {},
            "consecutiveFailures": 0,
        }))
        .expect("descriptor");
    supervisor
        .registry
        .insert(ResidentWorker::new(
            "seq-worker".to_string(),
            descriptor,
            dir.join("descriptor.json"),
        ))
        .await;
    let entry_level = || {
        supervisor
            .roster
            .lock()
            .unwrap()
            .get("s1")
            .map(|entry| entry.summary["thinkingLevel"].clone())
            .expect("the roster entry")
    };
    let resident = supervisor
        .registry
        .get("seq-worker")
        .await
        .expect("resident");
    let mut fresh_pull = summary("off");
    fresh_pull["rosterDeltaSequence"] = serde_json::json!(0);
    fresh_pull["workerInstanceId"] = serde_json::json!("i1");
    let fresh = supervisor
        .write_roster_summary_for_resident(&resident, &fresh_pull)
        .await;
    assert!(
        fresh.is_some(),
        "a stamped-zero pull starts the slot: {fresh:?}"
    );
    assert_eq!(entry_level(), serde_json::json!("off"));
    let applied = delta(&supervisor, "seq-token", "high", Some(2), "i1").await;
    assert!(applied.success, "sequence 2 applies: {applied:?}");
    assert_eq!(entry_level(), serde_json::json!("high"));
    let stale = delta(&supervisor, "seq-token", "low", Some(1), "i1").await;
    assert!(
        stale.success,
        "a stale delta still answers success: {stale:?}"
    );
    assert_eq!(
        entry_level(),
        serde_json::json!("high"),
        "the stale snapshot never overwrites the newer one"
    );
    let applied = delta(&supervisor, "seq-token", "low", Some(3), "i1").await;
    assert!(applied.success, "sequence 3 applies: {applied:?}");
    assert_eq!(entry_level(), serde_json::json!("low"));
    let mut pulled = summary("off");
    pulled["rosterDeltaSequence"] = serde_json::json!(4);
    pulled["workerInstanceId"] = serde_json::json!("i1");
    let pull = supervisor
        .write_roster_summary_for_resident(&resident, &pulled)
        .await;
    assert_eq!(
        pull.expect("pull entry").summary["thinkingLevel"],
        serde_json::json!("off")
    );
    assert_eq!(entry_level(), serde_json::json!("off"));
    let stale = delta(&supervisor, "seq-token", "high", Some(4), "i1").await;
    assert!(
        stale.success,
        "the in-flight delta answers success: {stale:?}"
    );
    assert_eq!(
        entry_level(),
        serde_json::json!("off"),
        "a delta older than the pull never overwrites the pull"
    );
    let mut stale_pull = summary("medium");
    stale_pull["rosterDeltaSequence"] = serde_json::json!(3);
    stale_pull["workerInstanceId"] = serde_json::json!("i1");
    assert!(
        supervisor
            .write_roster_summary_for_resident(&resident, &stale_pull)
            .await
            .is_none(),
        "an older in-flight refresh drops"
    );
    assert_eq!(entry_level(), serde_json::json!("off"));
    let mut zero_pull = summary("high");
    zero_pull["rosterDeltaSequence"] = serde_json::json!(0);
    zero_pull["workerInstanceId"] = serde_json::json!("i1");
    assert!(
        supervisor
            .write_roster_summary_for_resident(&resident, &zero_pull)
            .await
            .is_none(),
        "a delayed pre-push pull never overwrites a newer delta"
    );
    assert_eq!(entry_level(), serde_json::json!("off"));
    let applied = delta(&supervisor, "seq-token", "high", Some(5), "i1").await;
    assert!(applied.success, "sequence 5 applies: {applied:?}");
    assert_eq!(entry_level(), serde_json::json!("high"));
    let mut equal_pull = summary("medium");
    equal_pull["rosterDeltaSequence"] = serde_json::json!(5);
    equal_pull["workerInstanceId"] = serde_json::json!("i1");
    assert!(
        supervisor
            .write_roster_summary_for_resident(&resident, &equal_pull)
            .await
            .is_some(),
        "a post-push equal-counter pull has the newer content"
    );
    assert_eq!(entry_level(), serde_json::json!("medium"));
    let stale_equal = delta(&supervisor, "seq-token", "low", Some(5), "i1").await;
    assert!(
        stale_equal.success,
        "stale equal delta answers: {stale_equal:?}"
    );
    assert_eq!(entry_level(), serde_json::json!("medium"));
    supervisor
        .roster
        .lock()
        .unwrap()
        .note_worker_generation("seq-worker", "i2");
    let replacement = delta(&supervisor, "seq-token", "medium", Some(1), "i2").await;
    assert!(
        replacement.success,
        "the replacement applies: {replacement:?}"
    );
    assert_eq!(entry_level(), serde_json::json!("medium"));
    let predecessor = delta(&supervisor, "seq-token", "high", Some(9_000_000), "i1").await;
    assert!(
        predecessor.success,
        "a superseded frame still answers success: {predecessor:?}"
    );
    assert_eq!(entry_level(), serde_json::json!("medium"));
    let mut predecessor_pull = summary("low");
    predecessor_pull["rosterDeltaSequence"] = serde_json::json!(9_000_000);
    predecessor_pull["workerInstanceId"] = serde_json::json!("i1");
    assert!(
        supervisor
            .write_roster_summary_for_resident(&resident, &predecessor_pull)
            .await
            .is_none(),
        "a superseded pull drops"
    );
    assert_eq!(entry_level(), serde_json::json!("medium"));
    let mut predecessor_zero_pull = summary("low");
    predecessor_zero_pull["rosterDeltaSequence"] = serde_json::json!(0);
    predecessor_zero_pull["workerInstanceId"] = serde_json::json!("i1");
    assert!(
        supervisor
            .write_roster_summary_for_resident(&resident, &predecessor_zero_pull)
            .await
            .is_none(),
        "a superseded zero-counter pull drops"
    );
    assert_eq!(entry_level(), serde_json::json!("medium"));
    let unsequenced = delta(&supervisor, "seq-token", "low", None, "i2").await;
    assert!(unsequenced.success, "unsequenced applies: {unsequenced:?}");
    assert_eq!(entry_level(), serde_json::json!("low"));
    let rejected = delta(&supervisor, "wrong-token", "high", Some(9), "i2").await;
    assert!(
        !rejected.success,
        "authentication still gates: {rejected:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

fn delta_frame(worker_token: &str, summary: Value, removed: Vec<String>) -> WorkerRosterDelta {
    WorkerRosterDelta {
        worker_token: worker_token.to_string(),
        summary,
        removed,
        sequence: None,
        worker_instance_id: None,
    }
}

#[tokio::test]
async fn worker_roster_delta_pushes_one_update_per_flip() {
    let dir = tempfile::tempdir().expect("temp dir");
    let supervisor = Arc::new(supervisor_with_registered_worker(dir.path()).await);
    let mut events = supervisor.events.subscribe();

    supervisor
        .handle_worker_roster_delta(
            "d1",
            "worker_roster_delta",
            delta_frame("delta-token", flip_summary(dir.path(), true), Vec::new()),
        )
        .await;
    let pushes = drain_roster_pushes(&mut events);
    assert_eq!(pushes.len(), 1, "one roster_update per delta: {pushes:?}");
    assert_eq!(pushes[0]["changed"][0]["status"], "running");
    assert_eq!(
        pushes[0]["changed"][0]["summary"]["activeSessionId"],
        "a-delta"
    );

    supervisor
        .handle_worker_roster_delta(
            "d2",
            "worker_roster_delta",
            delta_frame("delta-token", flip_summary(dir.path(), false), Vec::new()),
        )
        .await;
    let pushes = drain_roster_pushes(&mut events);
    assert_eq!(pushes.len(), 1, "one roster_update per delta: {pushes:?}");
    assert_eq!(pushes[0]["changed"][0]["status"], "idle");
}

#[tokio::test]
async fn worker_roster_delta_batches_removals_into_the_same_push() {
    let dir = tempfile::tempdir().expect("temp dir");
    let supervisor = Arc::new(supervisor_with_registered_worker(dir.path()).await);
    let mut events = supervisor.events.subscribe();

    let child_summary = json!({
        "activity": "idle",
        "isSessionActive": false,
        "activeSessionId": "a-child",
        "sessionId": "s-child",
        "rlmChildId": "c-1",
        "parentSessionPath": dir
            .path()
            .join("session.jsonl")
            .to_string_lossy(),
        "runtimeKind": "subagent",
        "rlmDepth": 1,
    });
    supervisor
        .handle_worker_roster_delta(
            "d1",
            "worker_roster_delta",
            delta_frame("delta-token", child_summary, Vec::new()),
        )
        .await;
    let child_pushes = drain_roster_pushes(&mut events);
    assert_eq!(
        child_pushes.len(),
        1,
        "one roster_update per delta: {child_pushes:?}"
    );
    let child_agent_id = child_pushes[0]["changed"][0]["agentId"]
        .as_str()
        .expect("child agent id")
        .to_string();

    supervisor
        .handle_worker_roster_delta(
            "d2",
            "worker_roster_delta",
            delta_frame(
                "delta-token",
                flip_summary(dir.path(), true),
                vec![child_agent_id.clone()],
            ),
        )
        .await;
    let pushes = drain_roster_pushes(&mut events);
    assert_eq!(
        pushes.len(),
        1,
        "removals batch into the delta push: {pushes:?}"
    );
    assert_eq!(pushes[0]["changed"].as_array().map(Vec::len), Some(1));
    assert_eq!(pushes[0]["removed"][0], json!(child_agent_id));
}

#[ignore = "manual roster delta push benchmark"]
#[tokio::test]
async fn roster_delta_push_benchmark() {
    const FLIPS: usize = 2000;
    const WARMUP_FLIPS: usize = 50;
    let dir = tempfile::tempdir().expect("temp dir");
    let supervisor = Arc::new(supervisor_with_registered_worker(dir.path()).await);
    let mut events = supervisor.events.subscribe();

    for i in 0..WARMUP_FLIPS {
        let summary = flip_summary(dir.path(), i % 2 == 0);
        supervisor
            .handle_worker_roster_delta(
                "warm",
                "worker_roster_delta",
                delta_frame("delta-token", summary.clone(), Vec::new()),
            )
            .await;
        drain_roster_pushes(&mut events);
    }

    let mut pushes = 0usize;
    let mut payload_bytes = 0usize;
    let mut handler_nanos = 0u128;
    for i in 0..FLIPS {
        let summary = flip_summary(dir.path(), i % 2 == 0);
        let start = std::time::Instant::now();
        supervisor
            .handle_worker_roster_delta(
                "b",
                "worker_roster_delta",
                delta_frame("delta-token", summary.clone(), Vec::new()),
            )
            .await;
        handler_nanos += start.elapsed().as_nanos();
        for push in drain_roster_pushes(&mut events) {
            pushes += 1;
            payload_bytes += serde_json::to_string(&push).map_or(0, |payload| payload.len());
        }
    }
    let flips = FLIPS as f64;
    println!("flips: {FLIPS}");
    println!(
        "roster_update pushes: {pushes} ({:.3}/flip)",
        pushes as f64 / flips
    );
    println!(
        "supervisor-side serializations: {} ({:.3}/flip; two per push)",
        2 * pushes,
        2.0 * pushes as f64 / flips
    );
    println!(
        "pushed payload bytes: {payload_bytes} ({:.0}/flip)",
        payload_bytes as f64 / flips
    );
    println!(
        "handler wall time: {:.2} us/flip",
        handler_nanos as f64 / flips / 1000.0
    );
}

#[tokio::test]
async fn child_registry_settle_projects_outcome_onto_roster_summary() {
    use pa_types::daemon::agent_roster::{
        classify_child_roster_state, ChildRosterOutcome, ChildRosterState,
    };

    let dir = tempfile::tempdir().unwrap();
    let supervisor = Arc::new(supervisor_with_registered_worker(dir.path()).await);
    let socket_path = dir.path().join("daemon.sock");
    let server = tokio::spawn({
        let supervisor = Arc::clone(&supervisor);
        async move {
            let _ = supervisor.run().await;
        }
    });
    for _ in 0..100 {
        if socket_path.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    let child_plain_summary = json!({
        "id": "a-child-1",
        "lifecycle": "active",
        "activity": "idle",
        "isSessionActive": false,
        "isStreaming": false,
        "isCompacting": false,
        "activeSessionId": "a-child-1",
        "sessionId": "s-child-1",
        "sessionFile": dir.path().join("child1.jsonl").to_string_lossy(),
        "sessionName": "kid-1",
        "cwd": dir.path().to_string_lossy(),
        "rlmDepth": 1,
        "runtimeKind": "subagent",
        "rlmChildId": "child-1",
        "parentSessionPath": dir.path().join("session.jsonl").to_string_lossy(),
        "parentActiveSessionId": "a-delta",
        "messageCount": 2,
        "attachedClients": 0,
        "workerState": "ready",
    });
    let entry = supervisor
        .write_roster_summary(&child_plain_summary, Some("w-child-1"))
        .expect("child roster entry");
    assert_eq!(classify_child_roster_state(&entry.summary), None);

    let link = Arc::new(crate::supervisor_link::SupervisorLink::new(
        socket_path.clone(),
    ));
    let sessions = crate::rlm_children::SupervisorChildSessions::new(
        link,
        dir.path().join("agent"),
        "a-delta".to_string(),
        Arc::new(crate::model_allowlist::ModelRefusalTelemetry::new(
            dir.path().join("agent"),
            true,
        )),
        "delta-token".to_string(),
    );
    sessions
        .push_test_child(crate::rlm_children::RlmChildIdentity {
            rlm_child_id: "child-1".to_string(),
            session_name: "kid-1".to_string(),
            active_session_id: "a-child-1".to_string(),
            session_id: Some("s-child-1".to_string()),
        })
        .await;

    sessions.mark_replied("a-child-1").await;
    sessions
        .settle_test_child_done("a-child-1", Some("verified 3 files".to_string()))
        .await;

    let entry = supervisor
        .roster
        .lock()
        .unwrap()
        .by_active_session_id("a-child-1")
        .cloned()
        .expect("child entry present");
    assert_eq!(entry.summary["taskState"], "completed");
    assert_eq!(entry.summary["repliedSinceTask"], true);
    assert_eq!(entry.summary["answerPreview"], "verified 3 files");
    assert!(entry.summary.get("error").is_none());
    assert_eq!(
        classify_child_roster_state(&entry.summary),
        Some(ChildRosterState {
            outcome: ChildRosterOutcome::Completed {
                answer_preview: Some("verified 3 files".to_string()),
            },
            replied_since_task: Some(true),
        })
    );

    let rewritten = supervisor
        .write_roster_summary(&child_plain_summary, Some("w-child-1"))
        .expect("rewritten entry");
    assert_eq!(rewritten.summary["taskState"], "completed");
    assert_eq!(rewritten.summary["repliedSinceTask"], true);
    assert_eq!(rewritten.summary["answerPreview"], "verified 3 files");

    let child2_plain = json!({
        "id": "a-child-2",
        "lifecycle": "active",
        "activity": "idle",
        "isSessionActive": false,
        "isStreaming": false,
        "isCompacting": false,
        "activeSessionId": "a-child-2",
        "sessionId": "s-child-2",
        "sessionFile": dir.path().join("child2.jsonl").to_string_lossy(),
        "sessionName": "kid-2",
        "cwd": dir.path().to_string_lossy(),
        "rlmDepth": 1,
        "runtimeKind": "subagent",
        "rlmChildId": "child-2",
        "parentSessionPath": dir.path().join("session.jsonl").to_string_lossy(),
        "parentActiveSessionId": "a-delta",
        "messageCount": 1,
        "attachedClients": 0,
        "workerState": "ready",
    });
    supervisor.write_roster_summary(&child2_plain, Some("w-child-2"));
    sessions
        .push_test_child(crate::rlm_children::RlmChildIdentity {
            rlm_child_id: "child-2".to_string(),
            session_name: "kid-2".to_string(),
            active_session_id: "a-child-2".to_string(),
            session_id: Some("s-child-2".to_string()),
        })
        .await;
    sessions
        .settle_test_child_failed("a-child-2", "provider 500".to_string())
        .await;
    let entry2 = supervisor
        .roster
        .lock()
        .unwrap()
        .by_active_session_id("a-child-2")
        .cloned()
        .expect("child2 entry present");
    assert_eq!(entry2.summary["taskState"], "error");
    assert_eq!(entry2.summary["repliedSinceTask"], false);
    assert_eq!(entry2.summary["error"], "provider 500");
    assert!(entry2.summary.get("answerPreview").is_none());
    assert_eq!(
        classify_child_roster_state(&entry2.summary),
        Some(ChildRosterState {
            outcome: ChildRosterOutcome::Error {
                detail: Some("provider 500".to_string()),
            },
            replied_since_task: Some(false),
        })
    );

    server.abort();
}

#[tokio::test]
async fn child_outcome_survives_passivation_post_passivation_update_and_revival() {
    use pa_types::daemon::agent_roster::ChildOutcomeSummary;

    let dir = tempfile::tempdir().unwrap();
    let supervisor = Arc::new(supervisor_with_registered_worker(dir.path()).await);
    let mut events = supervisor.events.subscribe();
    let child_file = dir.path().join("child-passivate.jsonl");
    let child_file_str = child_file.to_string_lossy().to_string();

    let live_summary = json!({
        "id": "a-child-live",
        "lifecycle": "active",
        "activity": "idle",
        "isSessionActive": false,
        "isStreaming": false,
        "isCompacting": false,
        "activeSessionId": "a-child-live",
        "sessionId": "s-child-durable",
        "sessionFile": child_file_str,
        "sessionName": "kid-durable",
        "cwd": dir.path().to_string_lossy(),
        "rlmDepth": 1,
        "runtimeKind": "subagent",
        "rlmChildId": "child-durable",
        "parentSessionPath": dir.path().join("session.jsonl").to_string_lossy(),
        "parentActiveSessionId": "a-delta",
        "messageCount": 2,
        "attachedClients": 0,
        "workerState": "ready",
    });
    supervisor.write_roster_summary(&live_summary, Some("w-child-1"));

    let resp = supervisor
        .handle_worker_child_outcome(
            "o1",
            "worker_child_outcome",
            WorkerChildOutcomeUpdate {
                worker_token: "delta-token",
                child_active_session_id: "a-child-live",
                child_session_file: Some(&child_file_str),
                child_session_id: Some("s-child-durable"),
                outcome: ChildOutcomeSummary {
                    task_state: "running".to_string(),
                    replied_since_task: false,
                    answer_preview: None,
                    error: None,
                },
            },
        )
        .await;
    assert!(resp.success, "{resp:?}");
    let _ = drain_roster_pushes(&mut events);

    let passivated = {
        let mut roster = supervisor.roster.lock().unwrap();
        let current = roster
            .by_active_session_id("a-child-live")
            .cloned()
            .expect("live child row");
        roster.write_summary(passivated_summary(current.summary), None, None)
    };
    assert!(passivated.summary.get("activeSessionId").is_none());
    assert_eq!(passivated.summary["taskState"], "running");

    let resp = supervisor
        .handle_worker_child_outcome(
            "o2",
            "worker_child_outcome",
            WorkerChildOutcomeUpdate {
                worker_token: "delta-token",
                child_active_session_id: "a-child-live",
                child_session_file: Some(&child_file_str),
                child_session_id: Some("s-child-durable"),
                outcome: ChildOutcomeSummary {
                    task_state: "completed".to_string(),
                    replied_since_task: true,
                    answer_preview: Some("finished after passivate".to_string()),
                    error: None,
                },
            },
        )
        .await;
    assert!(resp.success, "{resp:?}");
    let pushes = drain_roster_pushes(&mut events);
    assert_eq!(pushes.len(), 1, "passive row update pushes: {pushes:?}");
    assert_eq!(pushes[0]["changed"][0]["summary"]["taskState"], "completed");
    assert_eq!(pushes[0]["changed"][0]["summary"]["repliedSinceTask"], true);
    assert_eq!(
        pushes[0]["changed"][0]["summary"]["answerPreview"],
        "finished after passivate"
    );

    let mut revived_summary = live_summary.clone();
    revived_summary["id"] = json!("a-child-revived");
    revived_summary["activeSessionId"] = json!("a-child-revived");
    let revived = supervisor
        .write_roster_summary(&revived_summary, Some("w-child-2"))
        .expect("revived row");
    assert_eq!(revived.summary["taskState"], "completed");
    assert_eq!(revived.summary["repliedSinceTask"], true);
    assert_eq!(revived.summary["answerPreview"], "finished after passivate");

    let resp = supervisor
        .handle_worker_child_outcome(
            "o3",
            "worker_child_outcome",
            WorkerChildOutcomeUpdate {
                worker_token: "delta-token",
                child_active_session_id: "a-child-live",
                child_session_file: Some(&child_file_str),
                child_session_id: Some("s-child-durable"),
                outcome: ChildOutcomeSummary {
                    task_state: "error".to_string(),
                    replied_since_task: true,
                    answer_preview: None,
                    error: Some("late failure".to_string()),
                },
            },
        )
        .await;
    assert!(resp.success, "{resp:?}");
    let after = supervisor
        .roster
        .lock()
        .unwrap()
        .by_active_session_id("a-child-revived")
        .cloned()
        .expect("revived row present");
    assert_eq!(after.summary["taskState"], "error");
    assert_eq!(after.summary["error"], "late failure");
}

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

    let dir = tempfile::tempdir().unwrap();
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
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while *reg_rx.borrow() == 0 {
            reg_rx.changed().await.expect("registration channel open");
        }
    })
    .await
    .expect("initial registration with supervisor #1");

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

    let _ = stop1_tx.send(());
    server1.await.unwrap();

    let supervisor2 = Arc::new(supervisor_with_registered_worker(dir.path()).await);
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

#[tokio::test]
async fn roster_delta_and_pull_stamp_descriptor_telemetry_disabled_only_when_true() {
    let dir = tempfile::TempDir::new().unwrap();
    let supervisor = std::sync::Arc::new(supervisor_with_registered_worker(dir.path()).await);
    let off_resident = supervisor
        .registry
        .get("w-delta")
        .await
        .expect("off worker");

    let mut on_desc = off_resident.descriptor.lock().await.clone();
    on_desc.worker_id = "w-on".to_string();
    on_desc.root_active_session_id = "a-on".to_string();
    on_desc.authentication_token = "tok-on".to_string();
    on_desc.telemetry_disabled = None;
    let on_resident =
        ResidentWorker::new("w-on".to_string(), on_desc, dir.path().join("w-on.json"));
    supervisor
        .registry
        .insert(std::sync::Arc::clone(&on_resident))
        .await;

    let resp = supervisor
        .handle_worker_roster_delta(
            "d-off",
            "worker_roster_delta",
            WorkerRosterDelta {
                worker_token: "delta-token".to_string(),
                summary: json!({
                    "activeSessionId": "a-delta",
                    "sessionId": "s-off",
                    "activity": "idle",
                }),
                removed: Vec::new(),
                sequence: Some(1),
                worker_instance_id: Some("inst-1".to_string()),
            },
        )
        .await;
    assert!(resp.success);
    let off_entry = supervisor
        .roster
        .lock()
        .unwrap()
        .by_active_session_id("a-delta")
        .cloned()
        .expect("off entry present");
    assert_eq!(off_entry.summary["telemetryDisabled"], true);

    let on_entry = supervisor
        .write_roster_summary_for_resident(
            &on_resident,
            &json!({
                "activeSessionId": "a-on",
                "sessionId": "s-on",
                "activity": "idle",
            }),
        )
        .await
        .expect("on entry written");
    assert!(on_entry.summary.get("telemetryDisabled").is_none());

    let off_pulled = supervisor
        .write_roster_summary_for_resident(
            &off_resident,
            &json!({
                "activeSessionId": "a-delta",
                "sessionId": "s-off",
                "activity": "idle",
                "workerInstanceId": "inst-1",
                "rosterDeltaSequence": 2,
            }),
        )
        .await
        .expect("off pull written");
    assert_eq!(off_pulled.summary["telemetryDisabled"], true);
}
