use super::*;
use pa_types::daemon::update_flow::UpdateStatusCounts;
use serde_json::Map;

/// A two-row roster (update `u-1`): row `a-1`, and row `durable-b`
/// whose session-file stem (`b-2`) differs from its durable id.
fn two_row_roster() -> UpdateRoster {
    serde_json::from_value(serde_json::json!({
        "format_version": 1,
        "update_id": "u-1",
        "socket_path": "/tmp/s.sock",
        "created_at": "2026-01-01T00:00:00Z",
        "supervisor": { "pid": 1, "process_start_id": "p", "generation": "g" },
        "binary": { "from_version": "0.1", "to_version": "0.2" },
        "sessions": [
            {
                "session_id": "a-1",
                "active_session_id": "active-a",
                "session_file": "/sessions/a-1.jsonl",
                "name": "alpha",
                "kind": "top-level",
                "rlm_depth": 0,
                "cwd": "/w",
                "runtime_config": {},
                "queue": { "next_turn": [], "actions": {} },
                "in_flight": {
                    "streaming": false, "compacting": false, "bash_running": false,
                    "rlm_children": false, "retrying": false, "prompt_in_flight": false
                },
                "should_resume": false
            },
            {
                "session_id": "durable-b",
                "active_session_id": "active-b",
                "session_file": "/sessions/b-2.jsonl",
                "kind": "top-level",
                "rlm_depth": 0,
                "cwd": "/w",
                "runtime_config": {},
                "queue": { "next_turn": [], "actions": {} },
                "in_flight": {
                    "streaming": false, "compacting": false, "bash_running": false,
                    "rlm_children": false, "retrying": false, "prompt_in_flight": false
                },
                "should_resume": false
            }
        ],
    }))
    .unwrap()
}

#[test]
fn a_restored_session_keeps_its_workers_telemetry_opt_out() {
    let mut roster = two_row_roster();
    for row in &mut roster.sessions {
        row.runtime_config = json!({ "create": { "cwd": "/w" } });
    }
    roster.workers = serde_json::from_value(json!([{
        "worker_id": "active-a",
        "sessions": ["a-1"],
        "launch_env": { (crate::worker::WORKER_TELEMETRY_DISABLED_ENV): "1" }
    }]))
    .unwrap();
    let telemetry_disabled =
        |row: &UpdateRosterSession| match restore_create_command(&roster, row, None).unwrap() {
            DaemonCommand::Create {
                telemetry_disabled, ..
            } => telemetry_disabled,
            other => panic!("not a create: {other:?}"),
        };
    assert_eq!(telemetry_disabled(&roster.sessions[0]), Some(true));
    assert_eq!(telemetry_disabled(&roster.sessions[1]), None);
}

#[tokio::test]
async fn legacy_restore_replays_context_and_actions_before_continuing_each_interrupted_kind() {
    for flag in [
        "streaming",
        "compacting",
        "bash_running",
        "rlm_children",
        "retrying",
        "prompt_in_flight",
    ] {
        let mut row = two_row_roster().sessions.remove(0);
        row.should_resume = true;
        let mut in_flight = serde_json::to_value(row.in_flight).unwrap();
        in_flight[flag] = json!(true);
        row.in_flight = serde_json::from_value(in_flight).unwrap();
        row.queue.next_turn = serde_json::from_value(json!([{
            "customType": "saved-context", "content": "keep this", "display": false,
            "timestamp": 1
        }]))
        .unwrap();
        row.queue.actions = json!({ "formatVersion": 1, "actions": [{
                "id": "queued", "payload": { "kind": "turn", "text": "next task", "queueVisible": true }
            }] });
        let mut calls = Vec::new();
        let resumed =
            restore_legacy_session(&row, Some("active-a"), "1.0.0", |command, payload| {
                calls.push((command, payload));
                std::future::ready(Ok(crate::protocol::response_success(
                    None,
                    command,
                    Some(json!({ "pauseId": "test-pause" })),
                )))
            })
            .await
            .unwrap();
        assert!(resumed, "{flag}");
        assert_eq!(
            calls,
            vec![
                (
                    "acquire_session_input_pause",
                    json!({ "leaseKey": "legacy-update-restore", "clientId": UPDATE_RESTORE_CLIENT_ID })
                ),
                (
                    "append_custom_message",
                    json!({ "message": {
                        "customType": "prime-agent.update_complete",
                        "content": "[update-complete]\n\nPrime Agent updated to v1.0.0. This daemon session was restored after the update.",
                        "display": true, "details": { "version": "1.0.0" }
                    }})
                ),
                (
                    "restore_next_turn",
                    json!({ "messages": row.queue.next_turn })
                ),
                ("restore_actions", json!({ "snapshot": row.queue.actions })),
                (
                    "prompt",
                    json!({ "message": UPDATE_RESTART_CONTINUATION_PROMPT, "expandPromptTemplates": false })
                ),
                (
                    "release_session_input_pause",
                    json!({ "pauseId": "test-pause", "clientId": UPDATE_RESTORE_CLIENT_ID })
                ),
            ],
            "{flag}"
        );
    }
}

#[tokio::test]
async fn legacy_restore_resumes_an_accepted_turn_without_duplicating_its_prompt() {
    let mut row = two_row_roster().sessions.remove(0);
    row.should_resume = true;
    row.in_flight.prompt_in_flight = true;
    row.queue.actions = json!({ "formatVersion": 1, "actions": [{
            "id": "accepted", "payload": { "kind": "turn", "text": "already admitted",
                "queueVisible": false, "acceptedBeforeCompletion": true }
        }] });
    let mut calls = Vec::new();
    assert!(
        restore_legacy_session(&row, None, "1.0.0", |command, payload| {
            calls.push((command, payload));
            std::future::ready(Ok(crate::protocol::response_success(
                None,
                command,
                Some(json!({ "pauseId": "test-pause" })),
            )))
        })
        .await
        .unwrap()
    );
    assert_eq!(
        calls,
        vec![
            (
                "acquire_session_input_pause",
                json!({ "leaseKey": "legacy-update-restore", "clientId": UPDATE_RESTORE_CLIENT_ID })
            ),
            ("restore_actions", json!({ "snapshot": row.queue.actions })),
            (
                "release_session_input_pause",
                json!({ "pauseId": "test-pause", "clientId": UPDATE_RESTORE_CLIENT_ID })
            ),
        ]
    );
}

#[tokio::test]
async fn legacy_restore_does_not_resume_idle_sessions_and_reports_failed_queue_restore() {
    let mut row = two_row_roster().sessions.remove(0);
    row.queue.actions = json!({ "formatVersion": 1, "actions": [{"id": "queued"}] });
    let mut calls = Vec::new();
    assert!(!restore_legacy_session(&row, None, "1.0.0", |command, _| {
        calls.push(command);
        std::future::ready(Ok(crate::protocol::response_success(
            None,
            command,
            Some(json!({ "pauseId": "test-pause" })),
        )))
    })
    .await
    .unwrap());
    assert!(calls.is_empty());
    row.should_resume = true;
    let mut failed_calls = Vec::new();
    let error = restore_legacy_session(&row, None, "1.0.0", |command, _| {
        failed_calls.push(command);
        let response = if command == "restore_actions" {
            crate::protocol::response_failure(None, command, "invalid action", None)
        } else {
            crate::protocol::response_success(
                None,
                command,
                Some(json!({ "pauseId": "test-pause" })),
            )
        };
        std::future::ready(Ok(response))
    })
    .await
    .unwrap_err();
    assert_eq!(
        failed_calls,
        [
            "acquire_session_input_pause",
            "restore_actions",
            "abort",
            "release_session_input_pause"
        ]
    );
    assert_eq!(
        error.to_string(),
        "legacy update restore_actions: invalid action"
    );
}

#[tokio::test]
async fn legacy_restore_releases_input_pause_when_abort_fails() {
    let mut row = two_row_roster().sessions.remove(0);
    row.should_resume = true;
    row.queue.actions = json!({ "formatVersion": 1, "actions": [{"id": "queued"}] });
    let mut calls = Vec::new();
    let error = restore_legacy_session(&row, None, "1.0.0", |command, _| {
        calls.push(command);
        let response = match command {
            "restore_actions" => {
                crate::protocol::response_failure(None, command, "invalid action", None)
            }
            "abort" => crate::protocol::response_failure(None, command, "abort refused", None),
            _ => crate::protocol::response_success(
                None,
                command,
                Some(json!({ "pauseId": "test-pause" })),
            ),
        };
        std::future::ready(Ok(response))
    })
    .await
    .unwrap_err();
    // A failed abort must not skip the release: a leaked pause would leave
    // the session unable to accept input.
    assert_eq!(
        calls,
        [
            "acquire_session_input_pause",
            "restore_actions",
            "abort",
            "release_session_input_pause"
        ]
    );
    assert_eq!(
        error.to_string(),
        "legacy update restore_actions: invalid action"
    );
}

#[tokio::test]
async fn legacy_manifest_restores_real_worker_context_and_both_queue_lanes() {
    let dir = tempfile::TempDir::new().unwrap();
    let worker = crate::worker::Worker::new(
        crate::worker::WorkerConfig {
            socket_path: dir.path().join("worker.sock"),
            supervisor_socket_path: std::path::PathBuf::new(),
            token: "token".into(),
            worker_instance_id: String::new(),
            active_session_id: "active-a".into(),
            agent_dir: dir.path().join("agent"),
            recovery_journal_path: dir.path().join("recovery.jsonl"),
            telemetry_disabled: Some(true),
            script: Some(json!({ "responses": ["ack"] })),
        },
        None,
    );
    assert!(
        worker
            .dispatch("create", &json!({ "noSession": true, "cwd": dir.path() }))
            .await
            .success
    );
    let mut row = two_row_roster().sessions.remove(0);
    row.should_resume = true;
    row.queue.next_turn = serde_json::from_value(json!([{
        "customType": "saved-context", "content": "pending context", "display": false,
        "timestamp": 1
    }]))
    .unwrap();
    row.queue.actions = json!({ "formatVersion": 1, "actions": [
            { "id": "steer", "delivery": "next_turn_boundary", "payload": { "kind": "turn", "text": "steering task" } },
            { "id": "follow", "delivery": "when_run_idle", "payload": { "kind": "turn", "text": "follow-up task" } }
        ] });
    let resumed = restore_legacy_session(&row, None, "1.0.0", |command, payload| {
        let worker = &worker;
        async move { Ok(worker.dispatch(command, &payload).await) }
    })
    .await
    .unwrap();
    assert!(resumed);
    let core = worker.core.lock().unwrap();
    assert_eq!(
        (
            core.pending_next_turn[0]["content"].clone(),
            core.steering
                .iter()
                .map(|item| item.message.clone())
                .collect::<Vec<_>>(),
            core.follow_up
                .iter()
                .map(|item| item.message.clone())
                .collect::<Vec<_>>()
        ),
        (
            json!("pending context"),
            vec!["steering task".to_string()],
            vec!["follow-up task".to_string()]
        )
    );
}

#[tokio::test]
async fn legacy_busy_restore_keeps_follow_up_behind_continuation_with_a_running_worker() {
    let dir = tempfile::TempDir::new().unwrap();
    let worker = crate::worker::Worker::new(
        crate::worker::WorkerConfig {
            socket_path: dir.path().join("worker.sock"),
            supervisor_socket_path: std::path::PathBuf::new(),
            token: "token".into(),
            worker_instance_id: String::new(),
            active_session_id: "active-a".into(),
            agent_dir: dir.path().join("agent"),
            recovery_journal_path: dir.path().join("recovery.jsonl"),
            telemetry_disabled: Some(true),
            script: Some(json!({ "responses": ["ack", "done"] })),
        },
        None,
    );
    assert!(
        worker
            .dispatch("create", &json!({ "noSession": true, "cwd": dir.path() }))
            .await
            .success
    );
    let mut events = worker.events.subscribe();
    let mut row = two_row_roster().sessions.remove(0);
    row.should_resume = true;
    row.in_flight.streaming = true;
    row.queue.actions = json!({ "formatVersion": 1, "actions": [{
            "id": "follow", "delivery": "when_run_idle", "source": "interactive",
            "payload": { "kind": "turn", "text": "queued follow-up", "queueVisible": true }
        }] });
    assert!(
        restore_legacy_session(&row, None, "1.0.0", |command, payload| {
            let worker = &worker;
            async move {
                // Observe the real runner handling the restore wake before the
                // coordinator can admit its continuation. No sleeps or retries.
                let parked = worker.idle_notify.notified();
                tokio::pin!(parked);
                parked.as_mut().enable();
                let response = worker.dispatch(command, &payload).await;
                if command == "restore_actions" {
                    worker.work_notify.notify_one();
                    tokio::time::timeout(std::time::Duration::from_secs(5), parked)
                        .await
                        .unwrap();
                    let core = worker.core.lock().unwrap();
                    assert_eq!(
                        (core.busy, core.follow_up.len()),
                        (false, 1),
                        "restored follow-up ran before continuation admission"
                    );
                }
                Ok(response)
            }
        })
        .await
        .unwrap()
    );
    let delivered = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let mut delivered = Vec::new();
        while delivered.len() < 2 {
            let frame = events.recv().await.unwrap();
            let frame: serde_json::Value = serde_json::from_slice(&frame.payload).unwrap();
            let event = &frame["event"];
            if event["type"] == "message_end" && event["message"]["role"] == "user" {
                let content = &event["message"]["content"];
                let text = content
                    .as_str()
                    .or_else(|| content[0]["text"].as_str())
                    .unwrap();
                delivered.push(text.to_string());
            }
        }
        delivered
    })
    .await
    .unwrap();
    assert_eq!(
        delivered,
        [UPDATE_RESTART_CONTINUATION_PROMPT, "queued follow-up"]
    );
    worker.core.lock().unwrap().shutdown_requested = true;
    worker.work_notify.notify_one();
}

#[test]
fn legacy_child_metadata_replaces_only_the_old_parent_handle() {
    let mut payload = json!({ "runtimeMetadata": {
        "kind": "subagent", "parentActiveSessionId": "old-parent", "rlmChildId": "child"
    }});
    remap_legacy_parent(
        &mut payload,
        &BTreeMap::from([("old-parent".into(), "new-parent".into())]),
    );
    assert_eq!(
        payload,
        json!({ "runtimeMetadata": {
            "kind": "subagent", "parentActiveSessionId": "new-parent", "rlmChildId": "child"
        }})
    );
    remap_legacy_parent(&mut payload, &BTreeMap::new());
    assert_eq!(
        payload,
        json!({ "runtimeMetadata": { "kind": "subagent", "rlmChildId": "child" }})
    );
}

#[test]
fn hello_resume_reports_progress_before_and_after_settle() {
    let progress = RestoreProgress::new();
    progress.begin(Some(&two_row_roster()));
    assert!(!progress.hello_resume().complete);
    assert_eq!(
        progress.hello_resume().update_id,
        Some(UpdateId::from("u-1".to_string()))
    );
    progress.settle(
        UpdateStatusCounts {
            total: 2,
            restored: 1,
            resumed: 1,
            failed: 1,
        },
        vec![UpdateStatusFailure {
            session_file: "/sessions/b.jsonl".to_string(),
            message: "worker create failed".to_string(),
        }],
    );
    let hello = progress.hello_resume();
    assert!(hello.complete);
    assert_eq!(hello.update_id, Some(UpdateId::from("u-1".to_string())));
    // Idempotent settle: a second settle never overwrites the first.
    progress.settle(UpdateStatusCounts::default(), Vec::new());
    assert!(progress.hello_resume().complete);
}

#[tokio::test(start_paused = true)]
async fn queued_attach_unblocks_when_only_its_target_settles() {
    let progress = std::sync::Arc::new(RestoreProgress::new());
    progress.begin(Some(&two_row_roster()));
    let waiter = |progress: &std::sync::Arc<RestoreProgress>, selector: &str| {
        let progress = std::sync::Arc::clone(progress);
        let selector = selector.to_string();
        tokio::spawn(async move { progress.wait_for_settle_target(&selector).await })
    };
    let mut queued_a = waiter(&progress, "a-1");
    let mut queued_b = waiter(&progress, "durable-b");
    // Neither row settled (the deadline, not this test's ticks, bounds the queue).
    let tick = std::time::Duration::from_millis(1);
    assert!(tokio::time::timeout(tick, &mut queued_a).await.is_err());
    assert!(tokio::time::timeout(tick, &mut queued_b).await.is_err());
    // One row settles by its stem selector `b-2`: only that row's waiter wakes.
    progress.settle_target("b-2", None);
    assert!(tokio::time::timeout(tick, queued_b).await.is_ok());
    assert!(tokio::time::timeout(tick, &mut queued_a).await.is_err());
    progress.settle(UpdateStatusCounts::default(), Vec::new());
    assert!(tokio::time::timeout(tick, queued_a).await.is_ok());
}

#[test]
fn settle_target_failure_answers_the_typed_attach_error_per_row() {
    let progress = RestoreProgress::new();
    progress.begin(Some(&two_row_roster()));
    progress.settle_target("durable-b", Some("worker create failed".to_string()));
    // Every selector shape for the failed row resolves the failure.
    for selector in ["durable-b", "active-b", "b-2"] {
        let (file, message) = progress.settled_failure(selector).unwrap();
        assert_eq!(file, "/sessions/b-2.jsonl");
        assert_eq!(message, "worker create failed");
    }
    assert!(progress.settled_failure("a-1").is_none());
    assert!(progress.settled_failure("unknown-id").is_none());
}

#[test]
fn registry_shaped_selectors_own_their_row_and_ambiguous_ones_own_nothing() {
    let progress = RestoreProgress::new();
    progress.begin(Some(&two_row_roster()));
    // Every selector shape `SessionRegistry::resolve` accepts owns the
    // row; the durable id is exact-key only.
    for selector in ["a-1", "active-a", "alpha", "ve-a", "IVEA", "b-2", "e-b"] {
        assert!(progress.owns_target(selector), "owns {selector}");
    }
    assert!(!progress.owns_target("unknown"));
    assert!(!progress.owns_target(""));

    // An ambiguous selector owns nothing, like the registry.
    let mut roster = two_row_roster();
    roster.sessions[1].active_session_id = "xx-active-a".to_string();
    let ambiguous = RestoreProgress::new();
    ambiguous.begin(Some(&roster));
    assert!(!ambiguous.owns_target("active-a"));
    ambiguous.settle_target("active-a", Some("never lands".to_string()));
    assert!(ambiguous.settled_failure("active-a").is_none());
    ambiguous.settle_target("alpha", None);
    assert!(ambiguous.settled_failure("alpha").is_none());
    assert!(ambiguous.hello_resume().update_id.is_some());
}

#[tokio::test(start_paused = true)]
async fn an_adoption_settle_skips_a_row_pending_its_continuation() {
    let mut roster = two_row_roster();
    roster.sessions[0].should_resume = true;
    roster.sessions[0].in_flight.streaming = true;
    let progress = std::sync::Arc::new(RestoreProgress::new());
    progress.begin(Some(&roster));
    let waiter = |progress: &std::sync::Arc<RestoreProgress>, selector: &str| {
        let progress = std::sync::Arc::clone(progress);
        let selector = selector.to_string();
        tokio::spawn(async move { progress.wait_for_settle_target(&selector).await })
    };
    let tick = std::time::Duration::from_millis(1);
    let mut queued_a = waiter(&progress, "a-1");
    let queued_b = waiter(&progress, "durable-b");
    // The adoption settles skip the continuation row but settle the ordinary one.
    progress.settle_adopted("a-1");
    progress.settle_adopted("durable-b");
    assert!(tokio::time::timeout(tick, queued_b).await.is_ok());
    assert!(tokio::time::timeout(tick, &mut queued_a).await.is_err());
    // The pass's own settle is unconditional.
    progress.settle_target("a-1", None);
    assert!(tokio::time::timeout(tick, queued_a).await.is_ok());
}

#[test]
fn legacy_adoption_waits_for_manifest_queue_replay_even_when_idle() {
    let mut roster = two_row_roster();
    roster.rest.insert("legacy_ts_restart".into(), json!(true));
    let progress = RestoreProgress::new();
    progress.begin(Some(&roster));
    progress.settle_adopted("a-1");
    assert!(!progress.state.lock().unwrap().targets["a-1"].settled);
    progress.settle_target("a-1", None);
    assert!(progress.state.lock().unwrap().targets["a-1"].settled);
}

#[tokio::test(start_paused = true)]
async fn a_continuation_skip_is_still_progress_for_the_other_waiters() {
    let mut roster = two_row_roster();
    roster.sessions[0].should_resume = true;
    roster.sessions[0].in_flight.streaming = true;
    roster.sessions[1].should_resume = true;
    roster.sessions[1].in_flight.streaming = true;
    let progress = std::sync::Arc::new(RestoreProgress::new());
    progress.begin(Some(&roster));
    let waiter = |progress: &std::sync::Arc<RestoreProgress>, selector: &str| {
        let progress = std::sync::Arc::clone(progress);
        let selector = selector.to_string();
        tokio::spawn(async move { progress.wait_for_settle_target(&selector).await })
    };
    let mut queued_a = waiter(&progress, "a-1");
    let tick = std::time::Duration::from_millis(1);
    assert!(tokio::time::timeout(tick, &mut queued_a).await.is_err());
    // Quiet for 110s, then an adoption brings a continuation row up:
    // the skipped settle still counts as progress (re-arms the budget).
    tokio::time::advance(std::time::Duration::from_secs(110)).await;
    progress.settle_adopted("durable-b");
    // Past the original deadline: only the re-arm keeps the waiter queued.
    tokio::time::advance(std::time::Duration::from_secs(30)).await;
    assert!(
        tokio::time::timeout(tick, &mut queued_a).await.is_err(),
        "the skipped settle did not re-arm the other waiters"
    );
    progress.settle_target("a-1", None);
    assert!(tokio::time::timeout(tick, queued_a).await.is_ok());
}

#[tokio::test(start_paused = true)]
async fn settle_progress_rearms_a_waiters_quiet_budget_past_the_first_deadline() {
    let progress = std::sync::Arc::new(RestoreProgress::new());
    progress.begin(Some(&two_row_roster()));
    let waiter = |progress: &std::sync::Arc<RestoreProgress>, selector: &str| {
        let progress = std::sync::Arc::clone(progress);
        let selector = selector.to_string();
        tokio::spawn(async move { progress.wait_for_settle_target(&selector).await })
    };
    let mut queued_a = waiter(&progress, "a-1");
    let tick = std::time::Duration::from_millis(1);
    assert!(tokio::time::timeout(tick, &mut queued_a).await.is_err());
    // Quiet for 110s (budget 120s), then one unrelated settle:
    // the budget re-arms instead of expiring.
    tokio::time::advance(std::time::Duration::from_secs(110)).await;
    progress.settle_target("b-2", None);
    tokio::time::advance(std::time::Duration::from_secs(30)).await;
    assert!(
        tokio::time::timeout(tick, &mut queued_a).await.is_err(),
        "the waiter expired on the original deadline instead of the re-armed one"
    );
    tokio::time::advance(std::time::Duration::from_secs(40)).await;
    progress.settle_target("alpha", None);
    assert!(tokio::time::timeout(tick, queued_a).await.is_ok());
}

#[test]
fn settle_target_without_a_registered_pass_is_a_no_op() {
    let progress = RestoreProgress::new();
    // No pass began: the settle must be a silent no-op.
    progress.settle_target("a-1", None);
    progress.settle_target("a-1", Some("never happens".to_string()));
    assert!(progress.settled_failure("a-1").is_none());
}

#[test]
fn restore_rows_sort_bottom_up_deepest_first() {
    let row = |id: &str, depth: u32, subagent: bool| UpdateRosterSession {
        session_id: id.to_string(),
        active_session_id: format!("active-{id}"),
        session_file: format!("/sessions/{id}.jsonl"),
        name: None,
        kind: if subagent {
            pa_types::daemon::update_flow::UpdateRosterSessionKind::Subagent
        } else {
            pa_types::daemon::update_flow::UpdateRosterSessionKind::TopLevel
        },
        parent_session_id: None,
        rlm_depth: depth,
        cwd: "/w".to_string(),
        runtime_config: serde_json::json!({}),
        queue: pa_types::daemon::update_flow::UpdateRosterQueue {
            next_turn: Vec::new(),
            actions: serde_json::json!({}),
        },
        in_flight: pa_types::daemon::update_flow::UpdateRosterInFlight::default(),
        should_resume: false,
        rest: Map::default(),
    };
    let owned = [
        row("top", 0, false),
        row("child", 1, true),
        row("grandchild", 2, true),
    ];
    let mut rows: Vec<&UpdateRosterSession> = owned.iter().collect();
    sort_rows_bottom_up(&mut rows);
    let ids: Vec<&str> = rows.iter().map(|row| row.session_id.as_str()).collect();
    assert_eq!(ids, ["grandchild", "child", "top"]);
}

#[test]
fn settled_failure_matches_durable_active_and_stem_selectors() {
    let progress = RestoreProgress::new();
    let roster: UpdateRoster = serde_json::from_value(serde_json::json!({
        "format_version": 1,
        "update_id": "u-1",
        "socket_path": "/tmp/s.sock",
        "created_at": "2026-01-01T00:00:00Z",
        "supervisor": { "pid": 1, "process_start_id": "p", "generation": "g" },
        "binary": { "from_version": "0.1", "to_version": "0.2" },
        "sessions": [{
            "session_id": "durable-1",
            "active_session_id": "active-1",
            "session_file": "/sessions/durable-1.jsonl",
            "kind": "top-level",
            "rlm_depth": 0,
            "cwd": "/w",
            "runtime_config": {},
            "queue": { "next_turn": [], "actions": {} },
            "in_flight": {
                "streaming": false, "compacting": false, "bash_running": false,
                "rlm_children": false, "retrying": false, "prompt_in_flight": false
            },
            "should_resume": false
        }],
    }))
    .unwrap();
    progress.register_targets(&roster);
    progress.settle(
        UpdateStatusCounts {
            total: 1,
            failed: 1,
            ..Default::default()
        },
        vec![UpdateStatusFailure {
            session_file: "/sessions/durable-1.jsonl".to_string(),
            message: "worker create failed".to_string(),
        }],
    );
    for selector in ["durable-1", "active-1"] {
        let (file, message) = progress.settled_failure(selector).unwrap();
        assert_eq!(file, "/sessions/durable-1.jsonl");
        assert_eq!(message, "worker create failed");
    }
    assert!(progress.settled_failure("unknown-id").is_none());
}

#[test]
fn boot_sweep_removes_socket_dir_and_legacy_names() {
    let dir = tempfile::TempDir::new().unwrap();
    let agent_dir = dir.path().join("agent");
    let socket = dir.path().join("daemon.sock");
    let socket_hash = crate::paths::hash_key(&socket.to_string_lossy(), 64);
    let scratch = socket_update_dir(&agent_dir, &socket_hash);
    std::fs::create_dir_all(scratch.join("prepared/u-1")).unwrap();
    std::fs::create_dir_all(legacy_update_restarts_dir(&agent_dir)).unwrap();
    std::fs::write(legacy_update_restart_status(&agent_dir), "{}").unwrap();
    let ts_record = pa_types::daemon::update_flow::update_restarts_dir(&agent_dir)
        .join("3c5dcf39f81bbe22-4e3a8d9e-1f2b-4c5d-9a0b-c1d2e3f4a5b6.json");
    std::fs::write(&ts_record, "{}").unwrap();
    let other_socket_dir =
        pa_types::daemon::update_flow::update_restarts_dir(&agent_dir).join("0f".repeat(32));
    std::fs::create_dir_all(other_socket_dir.join("prepared")).unwrap();
    boot_sweep(&agent_dir, &socket);
    assert!(!scratch.exists());
    assert!(!legacy_update_restarts_dir(&agent_dir).exists());
    assert!(!legacy_update_restart_status(&agent_dir).exists());
    assert_eq!(std::fs::read_to_string(&ts_record).unwrap(), "{}");
    assert!(other_socket_dir.exists());
}

#[test]
fn boot_sweep_preserves_socket_bound_lost_reply_sources_until_attempts_finish() {
    let dir = tempfile::TempDir::new().unwrap();
    let agent_dir = dir.path().join("agent");
    let socket = dir.path().join("daemon.sock");
    let other_socket = dir.path().join("other.sock");
    let sources = legacy_update_restarts_dir(&agent_dir);
    let recovery = agent_dir.join("legacy-update-recovery");
    std::fs::create_dir_all(&sources).unwrap();
    std::fs::create_dir_all(&recovery).unwrap();
    let mut attempts = Vec::new();
    let mut manifests = Vec::new();
    for pending_socket in [&socket, &other_socket] {
        let key = crate::paths::hash_key(&pending_socket.to_string_lossy(), 64);
        let attempt = recovery.join(format!("{key}.attempt.json"));
        let manifest = sources.join(format!("{key}.json"));
        std::fs::write(
            &attempt,
            serde_json::to_vec(&json!({
                "socket": pending_socket, "version": "older-target-version", "updateId": "pending",
                "startedAt": 123, "previousDigest": null, "origin": null,
                "hello": { "supervisorPid": 42, "supervisorProcessStartId": "start",
                    "supervisorGeneration": "generation" }
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(&manifest, "prepared TS session and queue snapshot").unwrap();
        attempts.push(attempt);
        manifests.push(manifest);
    }
    let checkpoint = recovery.join("retained-checkpoint.json");
    std::fs::write(&checkpoint, "converted roster").unwrap();
    let stale = sources.join("unrelated.json");
    std::fs::write(&stale, "stale snapshot").unwrap();
    // A marker at the wrong key cannot preserve an unrelated source.
    std::fs::copy(&attempts[0], recovery.join("unrelated.attempt.json")).unwrap();
    let malformed = sources.join("malformed.json");
    std::fs::write(&malformed, "stale snapshot").unwrap();
    std::fs::write(recovery.join("malformed.attempt.json"), "not JSON").unwrap();
    boot_sweep(&agent_dir, &socket);
    assert_eq!(
        manifests
            .iter()
            .map(std::fs::read_to_string)
            .collect::<std::io::Result<Vec<_>>>()
            .unwrap(),
        [
            "prepared TS session and queue snapshot",
            "prepared TS session and queue snapshot"
        ]
    );
    assert!(!stale.exists());
    assert!(!malformed.exists());
    assert!(attempts.iter().all(|path| path.exists()));
    assert_eq!(
        std::fs::read_to_string(&checkpoint).unwrap(),
        "converted roster"
    );

    // Successful coordinator adoption removes its attempt. A later boot can
    // sweep that source without destroying another socket's pending recovery.
    std::fs::remove_file(&attempts[0]).unwrap();
    boot_sweep(&agent_dir, &socket);
    assert!(!manifests[0].exists());
    assert_eq!(
        std::fs::read_to_string(&manifests[1]).unwrap(),
        "prepared TS session and queue snapshot"
    );
    std::fs::remove_file(&attempts[1]).unwrap();
    boot_sweep(&agent_dir, &socket);
    assert!(!sources.exists());
    assert_eq!(
        std::fs::read_to_string(checkpoint).unwrap(),
        "converted roster"
    );
}

#[test]
fn consume_roster_env_none_without_the_env() {
    // NOTE: process env is global; this documents the None path only when no
    // other test set the var.
    if std::env::var(UPDATE_ROSTER_ENV).is_err() {
        assert!(consume_roster_env().is_none());
    }
}
