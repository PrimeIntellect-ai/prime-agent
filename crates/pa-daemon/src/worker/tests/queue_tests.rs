//! Queue lane priority, snapshot, and arming tests.
use super::*;

fn priority_test_item(message: &str, policy: TurnPolicy) -> QueuedItem {
    QueuedItem {
        message: message.to_string(),
        priority: QueuePriority::Human,
        preview: None,
        custom_message: None,
        agent_message: None,
        queue_key: None,
        admission_id: None,
        images: Vec::new(),
        done: None,
        queue_visible: true,
        policy,
        forced_batch: false,
    }
}

#[test]
fn queue_priority_interleaves_lanes_fifo_and_preserves_explicit_order() {
    let mut core = SessionCore::test_core(None, "/tmp".to_string());
    core.steering_mode = "one-at-a-time".to_string();
    core.follow_up_mode = "one-at-a-time".to_string();
    let add = |core: &mut SessionCore, lane: Lane, text: &str, priority| {
        let mut item = priority_test_item(text, TurnPolicy::Queued);
        item.priority = priority;
        match lane {
            Lane::Steering => enqueue_priority(&mut core.steering, item),
            Lane::FollowUp => enqueue_priority(&mut core.follow_up, item),
        }
    };
    add(
        &mut core,
        Lane::FollowUp,
        "machine follow 1",
        QueuePriority::Background,
    );
    add(
        &mut core,
        Lane::Steering,
        "machine steer 1",
        QueuePriority::Background,
    );
    add(
        &mut core,
        Lane::FollowUp,
        "human follow 1",
        QueuePriority::Human,
    );
    add(
        &mut core,
        Lane::Steering,
        "human steer 1",
        QueuePriority::Human,
    );
    add(
        &mut core,
        Lane::Steering,
        "machine steer 2",
        QueuePriority::Background,
    );
    add(
        &mut core,
        Lane::FollowUp,
        "human follow 2",
        QueuePriority::Human,
    );
    add(
        &mut core,
        Lane::Steering,
        "human steer 2",
        QueuePriority::Human,
    );
    assert_eq!(
        session_snapshot(&core).steering,
        [
            "human steer 1",
            "human steer 2",
            "machine steer 1",
            "machine steer 2"
        ]
    );
    assert_eq!(
        session_snapshot(&core).follow_ups,
        ["human follow 1", "human follow 2", "machine follow 1"]
    );
    core.steering.swap(0, 2); // explicit user reorder crosses priority boundary
    add(
        &mut core,
        Lane::Steering,
        "human steer 3",
        QueuePriority::Human,
    );
    assert_eq!(
        session_snapshot(&core).steering,
        [
            "machine steer 1",
            "human steer 2",
            "human steer 1",
            "human steer 3",
            "machine steer 2"
        ]
    );
    assert_eq!(
        gather_delivery_batch(&mut core, Lane::Steering)[0].message,
        "machine steer 1"
    );
    assert_eq!(
        gather_delivery_batch(&mut core, Lane::Steering)[0].message,
        "human steer 2"
    );
    core.steering.clear();
    assert_eq!(
        gather_delivery_batch(&mut core, Lane::FollowUp)[0].message,
        "human follow 1"
    );
}

#[test]
fn queue_priority_drains_four_tiers_and_pinned_front() {
    let mut core = SessionCore::test_core(None, "/tmp".to_string());
    core.steering_mode = "one-at-a-time".to_string();
    core.follow_up_mode = "one-at-a-time".to_string();
    for (lane, text, priority) in [
        (Lane::FollowUp, "machine follow", QueuePriority::Background),
        (Lane::Steering, "machine steer", QueuePriority::Background),
        (Lane::FollowUp, "human follow", QueuePriority::Human),
        (Lane::Steering, "human steer", QueuePriority::Human),
        (Lane::FollowUp, "pinned follow", QueuePriority::Pinned),
    ] {
        let mut item = priority_test_item(text, TurnPolicy::Queued);
        item.priority = priority;
        match lane {
            Lane::Steering => enqueue_priority(&mut core.steering, item),
            Lane::FollowUp => enqueue_priority(&mut core.follow_up, item),
        }
    }
    let mut delivered = Vec::new();
    while !core.steering.is_empty() || !core.follow_up.is_empty() {
        let lane = if core.steering.is_empty() {
            Lane::FollowUp
        } else {
            Lane::Steering
        };
        delivered.push(gather_delivery_batch(&mut core, lane).remove(0).message);
    }
    assert_eq!(
        delivered,
        [
            "human steer",
            "machine steer",
            "pinned follow",
            "human follow",
            "machine follow"
        ]
    );
}

#[tokio::test]
async fn rpc_custom_rows_do_not_gain_human_queue_priority() {
    let worker = created_dispatch_worker().await;
    let pause = worker.dispatch("acquire_session_input_pause", &json!({
        "activeSessionId": "suspension-session", "leaseKey": "source-test", "clientId": "test"
    })).await;
    assert!(pause.success, "pause failed: {pause:?}");
    let custom = |content: &str| {
        json!({
            "role": "custom", "customType": "user", "content": content
        })
    };
    for (command, message, row) in [
        (
            "steer",
            "machine via steer",
            Some(custom("machine via steer")),
        ),
        (
            "prompt",
            "machine via prompt",
            Some(custom("machine via prompt")),
        ),
        ("steer", "human via steer", None),
        ("prompt", "human via prompt", None),
    ] {
        let mut payload = json!({ "activeSessionId": "suspension-session", "message": message });
        if let Some(row) = row {
            payload["customMessage"] = row;
        }
        let admitted = worker.dispatch(command, &payload).await;
        assert!(admitted.success, "{command}: {admitted:?}");
    }
    let core = worker.core.lock().unwrap();
    assert_eq!(
        session_snapshot(&core).steering,
        [
            "human via steer",
            "human via prompt",
            "machine via steer",
            "machine via prompt"
        ]
    );
    assert_eq!(
        core.steering
            .iter()
            .map(|item| item.priority)
            .collect::<Vec<_>>(),
        [
            QueuePriority::Human,
            QueuePriority::Human,
            QueuePriority::Background,
            QueuePriority::Background,
        ]
    );
}

#[tokio::test]
async fn waiting_rpc_prompt_overtakes_background_steer_and_settles() {
    let worker = created_dispatch_worker().await;
    let pause = worker.dispatch("acquire_session_input_pause", &json!({
        "activeSessionId": "suspension-session", "leaseKey": "priority-test", "clientId": "test"
    })).await;
    assert!(pause.success, "pause failed: {pause:?}");
    {
        let mut core = worker.core.lock().unwrap();
        core.busy = true; // a prompt admitted behind work is queue-visible
        let mut background = priority_test_item("machine steer", TurnPolicy::Injected);
        background.priority = QueuePriority::Background;
        enqueue_priority(&mut core.steering, background);
    }
    let waiting_worker = std::sync::Arc::clone(&worker);
    let waiting = tokio::spawn(async move {
        waiting_worker
            .dispatch(
                "prompt_and_wait",
                &json!({
                    "activeSessionId": "suspension-session",
                    "message": "human steer",
                    "streamingBehavior": "steer",
                }),
            )
            .await
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        if worker.core.lock().unwrap().steering.len() == 2 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "waiting prompt was not queued"
        );
        tokio::task::yield_now().await;
    }
    {
        let core = worker.core.lock().unwrap();
        assert_eq!(
            session_snapshot(&core).steering,
            ["human steer", "machine steer"]
        );
    }
    let released = worker.dispatch("release_session_input_pause", &json!({
        "activeSessionId": "suspension-session", "pauseId": pause.data.as_ref().unwrap()["pauseId"],
        "clientId": "test"
    })).await;
    assert!(released.success, "release failed: {released:?}");
    let settled = tokio::time::timeout(std::time::Duration::from_secs(5), waiting)
        .await
        .expect("prompt_and_wait did not settle")
        .expect("dispatch task panicked");
    assert!(settled.success, "waiting prompt failed: {settled:?}");
}

#[test]
fn legacy_queue_record_priority_defaults_by_row_and_keeps_order() {
    let dir = std::env::temp_dir().join(format!("pa-worker-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("priority-recovery.jsonl");
    let mut journal = WorkerRecoveryJournal::open(&path).unwrap();
    let machine: crate::journal::WorkerQueueItemRecord = serde_json::from_value(json!({
        "message": "machine", "custom_message": {"role": "custom", "customType": "notice"}
    }))
    .unwrap();
    let human: crate::journal::WorkerQueueItemRecord = serde_json::from_value(json!({
        "message": "human"
    }))
    .unwrap();
    let future: crate::journal::WorkerQueueItemRecord = serde_json::from_value(json!({
        "message": "future machine", "priority": "new_tier"
    }))
    .unwrap();
    journal
        .record_queue_snapshot("legacy", &[machine, human, future], &[], false)
        .unwrap();
    drop(journal);
    let reopened = WorkerRecoveryJournal::open(&path).unwrap();
    let (lane, _, _) = restore_queue_snapshot(&reopened, "legacy");
    assert_eq!(
        lane.iter()
            .map(|item| item.message.as_str())
            .collect::<Vec<_>>(),
        ["machine", "human", "future machine"]
    );
    assert_eq!(lane[0].priority, QueuePriority::Background);
    assert_eq!(lane[1].priority, QueuePriority::Human);
    assert_eq!(lane[2].priority, QueuePriority::Background);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn queue_snapshot_round_trips_through_the_recovery_journal() {
    let dir = std::env::temp_dir().join(format!("pa-worker-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let journal_path = dir.join("recovery.jsonl");
    let mut journal = WorkerRecoveryJournal::open(&journal_path).unwrap();
    // A parked heartbeat rides the journal with its full delivery row, so a
    // respawned worker restores the heartbeat component, not a plain user row.
    let content = "[heartbeat: every 10m run#0]\n\nnudge the mission";
    let labeled_preview = format!(
        "{}: {content}",
        pa_core::session_engine::messages::HEARTBEAT_PROMPT_PREVIEW_LABEL
    );
    let heartbeat = crate::journal::WorkerQueueItemRecord {
        message: content.to_string(),
        priority: Some(QueuePriority::Background),
        preview: Some(labeled_preview),
        custom_message: Some(json!({
            "role": "custom",
            "customType": "heartbeat_prompt",
            "content": content,
            "display": true,
            "details": { "jobId": "hb-1" },
        })),
        queue_key: Some("heartbeat:hb-1".to_string()),
        queue_visible: true,
        policy: "injected".to_string(),
        forced_batch: false,
        images: Vec::new(),
    };
    let plain = crate::journal::WorkerQueueItemRecord {
        message: "follow-me".to_string(),
        priority: Some(QueuePriority::Human),
        preview: None,
        custom_message: None,
        queue_key: None,
        queue_visible: true,
        policy: "queued".to_string(),
        forced_batch: false,
        images: Vec::new(),
    };
    journal
        .record_queue_snapshot(
            "session-a",
            std::slice::from_ref(&heartbeat),
            std::slice::from_ref(&plain),
            false,
        )
        .unwrap();
    // A reopen (respawned worker) reads the latest snapshot per session.
    drop(journal);
    let reloaded = WorkerRecoveryJournal::open(&journal_path).unwrap();
    let (steering, follow_up, _) = restore_queue_snapshot(&reloaded, "session-a");
    assert_eq!(steering.len(), 1);
    assert_eq!(steering[0].message, heartbeat.message);
    assert_eq!(steering[0].priority, QueuePriority::Background);
    assert_eq!(steering[0].preview, heartbeat.preview);
    assert_eq!(steering[0].custom_message, heartbeat.custom_message);
    assert_eq!(steering[0].queue_key, heartbeat.queue_key);
    assert!(steering[0].queue_visible);
    assert_eq!(follow_up.len(), 1);
    assert_eq!(follow_up[0].message, "follow-me");
    assert_eq!(follow_up[0].priority, QueuePriority::Human);
    // Compaction (triggered by an all-idle record) keeps the snapshot
    // with its full rows.
    drop(reloaded);
    let mut compacting = WorkerRecoveryJournal::open(&journal_path).unwrap();
    compacting
        .record("session-a", "s1", None, false, "idle")
        .unwrap();
    drop(compacting);
    let compacted = WorkerRecoveryJournal::open(&journal_path).unwrap();
    let (steering, _, _) = restore_queue_snapshot(&compacted, "session-a");
    assert_eq!(steering.len(), 1);
    assert_eq!(steering[0].custom_message, heartbeat.custom_message);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A version-1 queue snapshot (pre-item text lanes a prior binary wrote).
#[test]
fn a_version_one_queue_snapshot_restores_as_plain_rows() {
    let dir = std::env::temp_dir().join(format!("pa-worker-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let journal_path = dir.join("recovery.jsonl");
    std::fs::write(
        &journal_path,
        "{\"version\":1,\"type\":\"queue_snapshot\",\"active_session_id\":\"session-b\",\"steering\":[\"steer-me\"],\"follow_up\":[\"follow-me\"],\"recorded_at\":\"2026-09-22T00:00:00.000Z\"}\n",
    )
    .unwrap();
    let journal = WorkerRecoveryJournal::open(&journal_path).unwrap();
    let (steering, follow_up, _) = restore_queue_snapshot(&journal, "session-b");
    assert_eq!(steering.len(), 1);
    assert_eq!(steering[0].message, "steer-me");
    assert_eq!(steering[0].preview, None);
    assert_eq!(steering[0].custom_message, None);
    assert_eq!(steering[0].queue_key, None);
    assert!(steering[0].queue_visible);
    assert_eq!(follow_up.len(), 1);
    assert_eq!(follow_up[0].message, "follow-me");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Only the visible plain-user steering items arm; agent-message deliveries
/// and injected custom rows never join, and an empty lane arms nothing.
#[tokio::test]
async fn forced_batch_arming_classifies_the_visible_plain_rows() {
    let worker = created_dispatch_worker().await;
    {
        let mut core = worker.core.lock().unwrap();
        core.steering.push_back(QueuedItem {
            priority: QueuePriority::Human,
            preview: None,
            message: "steer one".to_string(),
            custom_message: None,
            agent_message: None,
            queue_key: None,
            admission_id: None,
            images: Vec::new(),
            done: None,
            queue_visible: true,
            policy: TurnPolicy::Queued,
            forced_batch: false,
        });
        core.steering.push_back(QueuedItem {
            priority: QueuePriority::Background,
            preview: None,
            message: "agent message row".to_string(),
            custom_message: None,
            agent_message: Some("agent message row".to_string()),
            queue_key: None,
            admission_id: None,
            images: Vec::new(),
            done: None,
            queue_visible: true,
            policy: TurnPolicy::Injected,
            forced_batch: false,
        });
        core.steering.push_back(QueuedItem {
            priority: QueuePriority::Background,
            preview: None,
            message: "injected custom row".to_string(),
            custom_message: Some(json!({ "role": "custom", "customType": "x" })),
            agent_message: None,
            queue_key: None,
            admission_id: None,
            images: Vec::new(),
            done: None,
            queue_visible: true,
            policy: TurnPolicy::Injected,
            forced_batch: false,
        });
        core.steering.push_back(QueuedItem {
            priority: QueuePriority::Human,
            preview: None,
            message: "steer two".to_string(),
            custom_message: None,
            agent_message: None,
            queue_key: None,
            admission_id: None,
            images: Vec::new(),
            done: None,
            queue_visible: true,
            policy: TurnPolicy::Queued,
            forced_batch: false,
        });
    }
    assert!(
        worker.arm_forced_all_steering(),
        "the armable rows exist: the arm fired"
    );
    {
        let core = worker.core.lock().unwrap();
        assert!(core.forced_all_steering, "the forced batch is armed");
        let armed: Vec<bool> = core.steering.iter().map(|item| item.forced_batch).collect();
        assert_eq!(
            armed,
            vec![true, false, false, true],
            "only the visible plain-user rows armed: {armed:?}"
        );
    }
    // A lane with nothing armable arms nothing new — the armed state
    // itself persists until a pump selection consumes or disarms it.
    worker.core.lock().unwrap().steering.clear();
    assert!(
        !worker.arm_forced_all_steering(),
        "an empty lane arms nothing"
    );
    {
        let core = worker.core.lock().unwrap();
        assert!(core.forced_all_steering, "the armed state persists");
        assert!(
            core.steering.iter().all(|item| !item.forced_batch),
            "no item carries the armed flag"
        );
    }
}

/// The "all" steering mode co-delivers the whole parked run as ONE batch: the
/// wake may move the delivery moment earlier (a steer ends a running cell's
/// wait), but the batch rule itself is unchanged.
#[test]
fn steering_all_mode_co_delivers_the_whole_parked_run() {
    let mut core = SessionCore::test_core(None, "/tmp".to_string());
    core.steering_mode = "all".to_string();
    for text in ["steer one", "steer two", "steer three"] {
        core.steering
            .push_back(priority_test_item(text, TurnPolicy::Queued));
    }
    let batch = gather_delivery_batch(&mut core, Lane::Steering);
    let messages: Vec<&str> = batch.iter().map(|item| item.message.as_str()).collect();
    assert_eq!(messages, ["steer one", "steer two", "steer three"]);
    assert!(
        core.steering.is_empty(),
        "the whole parked run leaves the lane as one batch"
    );
}

/// `requireBusy` steering never starts a turn: an idle session queues
/// nothing, while a running turn takes the message before it goes idle.
#[tokio::test]
async fn require_busy_steer_queues_only_into_a_running_turn() {
    let dir = std::env::temp_dir().join(format!("pa-worker-require-busy-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let config = WorkerConfig {
        socket_path: dir.join("worker.sock"),
        supervisor_socket_path: PathBuf::new(),
        token: "token".to_string(),
        worker_instance_id: String::new(),
        active_session_id: "require-busy-session".to_string(),
        agent_dir: dir.join("agent"),
        recovery_journal_path: dir.join("recovery.jsonl"),
        telemetry_disabled: None,
        script: Some(json!({
            "engine": "faux",
            "responses": [{ "text": "held reply", "delayMs": 3000 }, "steered reply"],
        })),
    };
    let worker = std::sync::Arc::new(Worker::new(config, None));
    let created = worker
        .dispatch(
            "create",
            &json!({ "noSession": true, "cwd": "/tmp", "name": "require-busy" }),
        )
        .await;
    assert!(created.success, "create failed: {created:?}");
    let steer = |message: &str| json!({ "message": message, "requireBusy": true });

    let idle = worker.dispatch("steer", &steer("idle note")).await;
    assert!(idle.success, "idle steer failed: {idle:?}");
    assert_eq!(idle.data, Some(json!({ "queued": false })));
    {
        let core = worker.core.lock().unwrap();
        assert!(core.steering.is_empty() && core.follow_up.is_empty());
        assert!(!core.busy, "a refused steer must not start a turn");
    }

    let prompt = worker
        .dispatch("prompt", &json!({ "message": "held turn" }))
        .await;
    assert!(prompt.success, "prompt failed: {prompt:?}");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !worker.core.lock().unwrap().busy {
        assert!(
            std::time::Instant::now() < deadline,
            "the held turn was never admitted"
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    let busy = worker.dispatch("steer", &steer("mid-turn note")).await;
    assert_eq!(busy.data, Some(json!({ "queued": true })), "{busy:?}");

    let idle = worker.dispatch("wait_for_idle", &json!({})).await;
    assert!(idle.success, "wait_for_idle failed: {idle:?}");
    let messages = worker.dispatch("get_messages", &json!({})).await;
    let texts: Vec<String> = messages
        .data
        .as_ref()
        .and_then(|data| data.get("messages"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|message| crate::types::message_role(message) == Some("user"))
        .map(crate::types::message_text)
        .collect();
    assert_eq!(texts, ["held turn", "mid-turn note"]);
}

/// An idle session's prompt answers after its run's `agent_start`, so a client that folds the
/// frames it received before the ack never holds an accepted prompt with no run in sight.
#[tokio::test]
async fn an_idle_sessions_prompt_ack_follows_its_agent_start() {
    let worker = created_dispatch_worker().await;
    let mut subscription = worker.events.subscribe();
    let prompt = worker
        .dispatch(
            "prompt",
            &json!({ "activeSessionId": "suspension-session", "message": "go" }),
        )
        .await;
    assert!(prompt.success, "prompt failed: {prompt:?}");
    let before_ack = session_events_since(&mut subscription);
    assert!(
        before_ack
            .iter()
            .any(|event| event["type"] == "agent_start"),
        "the ack waits for its run's agent_start: {before_ack:?}"
    );
}

/// A prompt placed ahead of a background row is still the runner's next pickup, so its ack waits
/// for its run's `agent_start` too.
#[tokio::test]
async fn a_prompt_ahead_of_a_background_row_acks_after_its_agent_start() {
    let worker = created_dispatch_worker().await;
    let mut background = priority_test_item("background row", TurnPolicy::Injected);
    background.priority = QueuePriority::Background;
    worker.core.lock().unwrap().steering.push_back(background);
    let mut subscription = worker.events.subscribe();
    let prompt = worker
        .dispatch(
            "prompt",
            &json!({ "activeSessionId": "suspension-session", "message": "go" }),
        )
        .await;
    assert!(prompt.success, "prompt failed: {prompt:?}");
    let before_ack = session_events_since(&mut subscription);
    assert!(
        before_ack
            .iter()
            .any(|event| event["type"] == "agent_start"),
        "the ack waits for its run's agent_start: {before_ack:?}"
    );
}

#[test]
fn crash_after_turn_started_restores_continuation_prompt_and_preserves_unstarted_queue() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("crash-started.recovery.jsonl");

    {
        let mut journal = WorkerRecoveryJournal::open(&path).expect("open journal");
        let prompt1 = crate::journal::WorkerQueueItemRecord {
            message: "run side-effect tool once".to_string(),
            priority: Some(QueuePriority::Human),
            preview: None,
            custom_message: None,
            queue_key: None,
            queue_visible: true,
            policy: "queued".to_string(),
            forced_batch: false,
            images: Vec::new(),
        };
        let prompt2 = crate::journal::WorkerQueueItemRecord {
            message: "unstarted queued follow-up".to_string(),
            priority: Some(QueuePriority::Human),
            preview: None,
            custom_message: None,
            queue_key: None,
            queue_visible: true,
            policy: "queued".to_string(),
            forced_batch: false,
            images: Vec::new(),
        };
        journal
            .record_queue_checkpoint(
                "s-crash",
                "sess-1",
                None,
                true,
                "prompt_accepted",
                &[prompt1],
                &[],
                false,
                false,
            )
            .expect("admit prompt1");
        journal
            .record_queue_checkpoint(
                "s-crash",
                "sess-1",
                None,
                true,
                "turn_started",
                &[],
                &[],
                false,
                true,
            )
            .expect("turn started");
        journal
            .record_queue_checkpoint(
                "s-crash",
                "sess-1",
                None,
                true,
                "prompt_accepted",
                &[prompt2],
                &[],
                false,
                true,
            )
            .expect("admit prompt2 while turn running");
    }

    let reopened = WorkerRecoveryJournal::open(&path).expect("reopen journal");
    let (steering, follow_up, suspended) = restore_queue_snapshot(&reopened, "s-crash");
    assert!(!suspended);
    assert!(follow_up.is_empty());
    let messages: Vec<&str> = steering.iter().map(|item| item.message.as_str()).collect();
    assert_eq!(
        messages,
        vec![
            crate::update_restore::UPDATE_RESTART_CONTINUATION_PROMPT,
            "unstarted queued follow-up",
        ]
    );
    assert_eq!(steering[0].policy, TurnPolicy::Direct);
    assert!(!steering[0].queue_visible);
    assert_eq!(steering[1].policy, TurnPolicy::Queued);
}

#[test]
fn crash_before_turn_started_replays_original_unstarted_prompt_verbatim() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("crash-unstarted.recovery.jsonl");
    {
        let mut journal = WorkerRecoveryJournal::open(&path).expect("open journal");
        let prompt1 = crate::journal::WorkerQueueItemRecord {
            message: "never started prompt".to_string(),
            priority: Some(QueuePriority::Human),
            preview: None,
            custom_message: None,
            queue_key: None,
            queue_visible: true,
            policy: "queued".to_string(),
            forced_batch: false,
            images: Vec::new(),
        };
        journal
            .record_queue_checkpoint(
                "s-unstarted",
                "sess-2",
                None,
                true,
                "prompt_accepted",
                &[prompt1],
                &[],
                false,
                false,
            )
            .expect("admit prompt");
    }

    let reopened = WorkerRecoveryJournal::open(&path).expect("reopen journal");
    let (steering, follow_up, _) = restore_queue_snapshot(&reopened, "s-unstarted");
    assert!(follow_up.is_empty());
    assert_eq!(steering.len(), 1);
    assert_eq!(steering[0].message, "never started prompt");
}

#[test]
fn settled_turn_clears_turn_started_recovery_marker() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("settled.recovery.jsonl");
    {
        let mut journal = WorkerRecoveryJournal::open(&path).expect("open journal");
        journal
            .record_queue_checkpoint(
                "s-settled",
                "sess-3",
                None,
                true,
                "turn_started",
                &[],
                &[],
                false,
                true,
            )
            .expect("turn started");
        journal
            .record_queue_checkpoint(
                "s-settled",
                "sess-3",
                None,
                false,
                "turn_end",
                &[],
                &[],
                false,
                false,
            )
            .expect("settle");
    }

    let reopened = WorkerRecoveryJournal::open(&path).expect("reopen journal");
    let (steering, follow_up, _) = restore_queue_snapshot(&reopened, "s-settled");
    assert!(steering.is_empty());
    assert!(follow_up.is_empty());
}

#[test]
fn mid_turn_settle_checkpoint_and_queue_snapshot_preserve_turn_started() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("mid-turn-settle.recovery.jsonl");
    let recovery = std::sync::Mutex::new(Some(
        WorkerRecoveryJournal::open(&path).expect("open journal"),
    ));
    let mut core =
        crate::worker::SessionCore::test_core(None, dir.path().to_string_lossy().into_owned());
    core.active_session_id = "s-mid".to_string();
    core.busy = true;
    core.turn_started = true;
    core.unaccepted_turn_tail = Some((
        crate::worker::Lane::Steering,
        vec![Some(crate::journal::WorkerQueueItemRecord {
            message: "unaccepted batch tail".to_string(),
            priority: Some(QueuePriority::Human),
            preview: None,
            custom_message: None,
            queue_key: None,
            queue_visible: true,
            policy: "queued".to_string(),
            forced_batch: false,
            images: Vec::new(),
        })],
    ));
    let core_lock = std::sync::Mutex::new(core);

    crate::worker::checkpoint_queue_recovery(
        &recovery,
        &core_lock,
        crate::worker::QueueCheckpoint::Admitted {
            operation: "turn_started",
        },
    );
    // Simulate mid-turn queue withdrawal / edit calling QueueCheckpoint::Settle while turn_in_flight=true.
    crate::worker::checkpoint_queue_recovery(
        &recovery,
        &core_lock,
        crate::worker::QueueCheckpoint::Settle {
            operation: "queue_edit",
        },
    );
    // Simulate mid-turn update_snapshot calling record_queue_snapshot with current queue_lanes(&core).
    let lanes = crate::worker::queue_lanes(&core_lock.lock().unwrap());
    recovery
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .record_queue_snapshot("s-mid", &lanes.steering, &lanes.follow_up, false)
        .expect("record queue snapshot");
    drop(recovery);

    let reopened = WorkerRecoveryJournal::open(&path).expect("reopen journal");
    let (steering, follow_up, _) = restore_queue_snapshot(&reopened, "s-mid");
    assert!(follow_up.is_empty());
    let messages: Vec<&str> = steering.iter().map(|item| item.message.as_str()).collect();
    assert_eq!(
        messages,
        vec![
            crate::update_restore::UPDATE_RESTART_CONTINUATION_PROMPT,
            "unaccepted batch tail",
        ]
    );
}
