//! The queue-admission family: the suspension park, the
//! steering/follow-up batching policies, the forced batch, the
//! abort-and-send-queued flow, and the pump fixtures.
use super::*;

#[tokio::test]
async fn suspended_runner_parks_a_queued_item_until_resumed() {
    let engine = ScriptedEngine::default();
    let runner = burst_runner(Arc::new(engine));
    let (done_tx, mut done_rx) = oneshot::channel();
    {
        let mut core = runner.core.lock().unwrap();
        core.queued_input_suspended = true;
        core.steering.push_back(QueuedItem {
            priority: QueuePriority::Human,
            preview: None,
            message: "parked steer".to_string(),
            custom_message: None,
            agent_message: None,
            queue_key: None,
            admission_id: None,
            images: Vec::new(),
            done: Some(TurnWaiter::Settled(done_tx)),
            queue_visible: true,
            policy: TurnPolicy::Queued,
            forced_batch: false,
        });
    }
    let parked = std::sync::Arc::clone(&runner.core);
    let work_notify = std::sync::Arc::clone(&runner.work_notify);
    let running = tokio::spawn(async move { runner.run().await });
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    {
        let core = parked.lock().unwrap();
        assert!(!core.busy, "the runner started a turn while suspended");
        assert_eq!(
            core.steering.len(),
            1,
            "the queued item was consumed while suspended"
        );
    }
    {
        let mut core = parked.lock().unwrap();
        core.queued_input_suspended = false;
    }
    work_notify.notify_one();
    let done = tokio::time::timeout(std::time::Duration::from_secs(5), &mut done_rx).await;
    assert!(done.is_ok(), "the parked turn never ran after resume");
    running.abort();
}

/// A prompt whose ack waits on its run's start answers when the runner parks or stops instead.
#[tokio::test]
async fn a_runner_that_starts_nothing_answers_a_prompt_waiting_on_its_start() {
    for (case, stop) in [("parked", false), ("stopping", true)] {
        let runner = burst_runner(Arc::new(ScriptedEngine::default()));
        let (started_tx, started_rx) = oneshot::channel();
        {
            let mut core = runner.core.lock().unwrap();
            core.queued_input_suspended = !stop;
            core.shutdown_requested = stop;
            core.steering.push_back(QueuedItem {
                priority: QueuePriority::Human,
                preview: None,
                message: "unstarted prompt".to_string(),
                custom_message: None,
                agent_message: None,
                queue_key: None,
                admission_id: None,
                images: Vec::new(),
                done: Some(TurnWaiter::Started(started_tx)),
                queue_visible: false,
                policy: TurnPolicy::Direct,
                forced_batch: false,
            });
        }
        let running = tokio::spawn(async move { runner.run().await });
        let answered = tokio::time::timeout(std::time::Duration::from_secs(5), started_rx).await;
        assert!(
            matches!(answered, Ok(Ok(()))),
            "the {case} runner left the ack waiting: {answered:?}"
        );
        running.abort();
    }
}

/// The session-event frames off the runner's event pump.
fn runner_events(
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

/// A queued plain-prompt item for the pump tests.
fn queued_prompt(message: &str, policy: TurnPolicy) -> QueuedItem {
    QueuedItem {
        priority: QueuePriority::Human,
        preview: None,
        message: message.to_string(),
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

/// Run the pump until both lanes drain (the runner keeps idling; the
/// task is aborted by the test's end).
async fn drain_pump(core: &Arc<Mutex<SessionCore>>, work_notify: &Arc<crate::worker::WorkNotify>) {
    work_notify.notify_one();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        {
            let core = core.lock().unwrap();
            let drained = core.steering.is_empty() && core.follow_up.is_empty() && !core.busy;
            if drained {
                return;
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the pump never drained the lanes"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

/// The settled user/assistant rows of the session events, in wire
/// order (`message_end` frames; string content or content parts).
fn delivered_rows(events: &[Value]) -> Vec<(String, String)> {
    events
        .iter()
        .filter_map(|event| {
            if event.get("type").and_then(Value::as_str) != Some("message_end") {
                return None;
            }
            let message = event.get("message")?;
            let row_role = message.get("role").and_then(Value::as_str)?.to_string();
            let content = message.get("content")?;
            let text = content
                .as_str()
                .map(str::to_string)
                .or_else(|| {
                    content
                        .as_array()
                        .and_then(|parts| parts.first())
                        .and_then(|part| part.get("text"))
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .or_else(|| {
                    content
                        .as_array()
                        .and_then(|parts| {
                            parts.iter().find(|part| {
                                part.get("type").and_then(Value::as_str) == Some("text")
                            })
                        })
                        .and_then(|part| part.get("text"))
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })?;
            Some((row_role, text))
        })
        .collect()
}

#[tokio::test]
async fn steering_mode_all_batches_the_queued_prefix_into_one_turn() {
    let engine: Arc<dyn SessionEngine> = Arc::new(
        ScriptedEngine::from_value(&json!({ "responses": ["batched reply"] })).unwrap_or_default(),
    );
    let runner = burst_runner(Arc::clone(&engine));
    {
        let mut core = runner.core.lock().unwrap();
        core.steering_mode = "all".to_string();
        core.steering
            .push_back(queued_prompt("steer one", TurnPolicy::Queued));
        core.steering
            .push_back(queued_prompt("steer two", TurnPolicy::Queued));
        core.steering
            .push_back(queued_prompt("steer three", TurnPolicy::Queued));
    }
    let mut subscription = runner.events.subscribe();
    let core = std::sync::Arc::clone(&runner.core);
    let work_notify = std::sync::Arc::clone(&runner.work_notify);
    let running = tokio::spawn(async move { runner.run().await });
    drain_pump(&core, &work_notify).await;
    running.abort();

    let events = runner_events(&mut subscription);
    let starts = events
        .iter()
        .filter(|event| event.get("type").and_then(Value::as_str) == Some("agent_start"))
        .count();
    let turn_starts = events
        .iter()
        .filter(|event| event.get("type").and_then(Value::as_str) == Some("turn_start"))
        .count();
    assert_eq!(starts, 1, "one agent_start for the whole batch");
    assert_eq!(turn_starts, 1, "one turn_start for the whole batch");
    let rows = delivered_rows(&events);
    assert_eq!(
        rows,
        vec![
            ("user".to_string(), "steer one".to_string()),
            ("user".to_string(), "steer two".to_string()),
            ("user".to_string(), "steer three".to_string()),
            ("assistant".to_string(), "batched reply".to_string()),
        ],
        "the batched prefix delivered as one turn: {rows:?}"
    );
}

#[tokio::test]
async fn the_default_mode_co_delivers_the_queued_steering_prefix() {
    let engine: Arc<dyn SessionEngine> = Arc::new(
        ScriptedEngine::from_value(&json!({ "responses": ["batched reply"] })).unwrap_or_default(),
    );
    let runner = burst_runner(Arc::clone(&engine));
    {
        let mut core = runner.core.lock().unwrap();
        assert_eq!(core.steering_mode, "all", "the default is the batched mode");
        core.steering
            .push_back(queued_prompt("steer one", TurnPolicy::Queued));
        core.steering
            .push_back(queued_prompt("steer two", TurnPolicy::Queued));
        core.steering
            .push_back(queued_prompt("steer three", TurnPolicy::Queued));
    }
    let mut subscription = runner.events.subscribe();
    let core = std::sync::Arc::clone(&runner.core);
    let work_notify = std::sync::Arc::clone(&runner.work_notify);
    let running = tokio::spawn(async move { runner.run().await });
    drain_pump(&core, &work_notify).await;
    running.abort();

    let events = runner_events(&mut subscription);
    let starts = events
        .iter()
        .filter(|event| event.get("type").and_then(Value::as_str) == Some("agent_start"))
        .count();
    assert_eq!(
        starts, 1,
        "the default batches the whole prefix: {events:?}"
    );
    let rows = delivered_rows(&events);
    assert_eq!(
        rows,
        vec![
            ("user".to_string(), "steer one".to_string()),
            ("user".to_string(), "steer two".to_string()),
            ("user".to_string(), "steer three".to_string()),
            ("assistant".to_string(), "batched reply".to_string()),
        ],
        "the default mode co-delivers every parked steer: {rows:?}"
    );
}

#[tokio::test]
async fn one_at_a_time_delivers_each_queued_steer_as_its_own_turn() {
    // The burst harness has no session store, so the scripted engine serves
    // its first response for EVERY turn (prompt_index stays 0): the turns
    // are discriminated by the agent_start count and the user-row order.
    let engine: Arc<dyn SessionEngine> = Arc::new(
        ScriptedEngine::from_value(&json!({ "responses": ["settled reply"] })).unwrap_or_default(),
    );
    let runner = burst_runner(Arc::clone(&engine));
    {
        let mut core = runner.core.lock().unwrap();
        core.steering_mode = "one-at-a-time".to_string();
        core.steering
            .push_back(queued_prompt("steer one", TurnPolicy::Queued));
        core.steering
            .push_back(queued_prompt("steer two", TurnPolicy::Queued));
    }
    let mut subscription = runner.events.subscribe();
    let core = std::sync::Arc::clone(&runner.core);
    let work_notify = std::sync::Arc::clone(&runner.work_notify);
    let running = tokio::spawn(async move { runner.run().await });
    drain_pump(&core, &work_notify).await;
    running.abort();

    let events = runner_events(&mut subscription);
    let starts = events
        .iter()
        .filter(|event| event.get("type").and_then(Value::as_str) == Some("agent_start"))
        .count();
    assert_eq!(starts, 2, "one agent_start per steer: {events:?}");
    let rows = delivered_rows(&events);
    assert_eq!(
        rows,
        vec![
            ("user".to_string(), "steer one".to_string()),
            ("assistant".to_string(), "settled reply".to_string()),
            ("user".to_string(), "steer two".to_string()),
            ("assistant".to_string(), "settled reply".to_string()),
        ],
        "one-at-a-time delivers in order, one turn each: {rows:?}"
    );
}

/// An item queued after the arm stays out of the batch.
#[tokio::test]
async fn forced_batch_delivers_the_armed_prefix_as_one_turn() {
    let engine: Arc<dyn SessionEngine> = Arc::new(
        ScriptedEngine::from_value(&json!({ "responses": ["batch reply"] })).unwrap_or_default(),
    );
    let runner = burst_runner(Arc::clone(&engine));
    {
        let mut core = runner.core.lock().unwrap();
        core.steering_mode = "one-at-a-time".to_string();
        core.steering
            .push_back(queued_prompt("armed one", TurnPolicy::Queued));
        core.steering
            .push_back(queued_prompt("armed two", TurnPolicy::Queued));
        core.forced_all_steering = true;
        for item in &mut core.steering {
            item.forced_batch = true;
        }
        core.steering
            .push_back(queued_prompt("late steer", TurnPolicy::Queued));
    }
    let mut subscription = runner.events.subscribe();
    let core = std::sync::Arc::clone(&runner.core);
    let work_notify = std::sync::Arc::clone(&runner.work_notify);
    let running = tokio::spawn(async move { runner.run().await });
    drain_pump(&core, &work_notify).await;
    running.abort();

    let events = runner_events(&mut subscription);
    let starts = events
        .iter()
        .filter(|event| event.get("type").and_then(Value::as_str) == Some("agent_start"))
        .count();
    assert_eq!(
        starts, 2,
        "the armed batch runs as one turn, the late steer its own"
    );
    let rows = delivered_rows(&events);
    assert_eq!(
        rows,
        vec![
            ("user".to_string(), "armed one".to_string()),
            ("user".to_string(), "armed two".to_string()),
            ("assistant".to_string(), "batch reply".to_string()),
            ("user".to_string(), "late steer".to_string()),
            ("assistant".to_string(), "batch reply".to_string()),
        ],
        "the armed prefix batched; the late steer never joined: {rows:?}"
    );
}

#[tokio::test]
async fn mode_all_never_batches_across_policy_classes() {
    let engine: Arc<dyn SessionEngine> = Arc::new(
        ScriptedEngine::from_value(&json!({ "responses": ["lane reply"] })).unwrap_or_default(),
    );
    let runner = burst_runner(Arc::clone(&engine));
    {
        let mut core = runner.core.lock().unwrap();
        core.steering_mode = "all".to_string();
        core.steering
            .push_back(queued_prompt("client steer", TurnPolicy::Queued));
        core.steering
            .push_back(queued_prompt("nudge the mission", TurnPolicy::Injected));
    }
    let mut subscription = runner.events.subscribe();
    let core = std::sync::Arc::clone(&runner.core);
    let work_notify = std::sync::Arc::clone(&runner.work_notify);
    let running = tokio::spawn(async move { runner.run().await });
    drain_pump(&core, &work_notify).await;
    running.abort();

    let events = runner_events(&mut subscription);
    let starts = events
        .iter()
        .filter(|event| event.get("type").and_then(Value::as_str) == Some("agent_start"))
        .count();
    assert_eq!(starts, 2, "policy classes never share a turn");
    let rows = delivered_rows(&events);
    assert_eq!(
        rows,
        vec![
            ("user".to_string(), "client steer".to_string()),
            ("assistant".to_string(), "lane reply".to_string()),
            ("user".to_string(), "nudge the mission".to_string()),
            ("assistant".to_string(), "lane reply".to_string()),
        ],
        "each policy class delivered its own turn: {rows:?}"
    );
}

#[tokio::test]
async fn follow_up_mode_all_batches_the_follow_up_lane() {
    let engine: Arc<dyn SessionEngine> = Arc::new(
        ScriptedEngine::from_value(&json!({ "responses": ["follow-up batch reply"] }))
            .unwrap_or_default(),
    );
    let runner = burst_runner(Arc::clone(&engine));
    {
        let mut core = runner.core.lock().unwrap();
        core.follow_up_mode = "all".to_string();
        core.follow_up
            .push_back(queued_prompt("follow up one", TurnPolicy::Queued));
        core.follow_up
            .push_back(queued_prompt("follow up two", TurnPolicy::Queued));
    }
    let mut subscription = runner.events.subscribe();
    let core = std::sync::Arc::clone(&runner.core);
    let work_notify = std::sync::Arc::clone(&runner.work_notify);
    let running = tokio::spawn(async move { runner.run().await });
    drain_pump(&core, &work_notify).await;
    running.abort();

    let events = runner_events(&mut subscription);
    let starts = events
        .iter()
        .filter(|event| event.get("type").and_then(Value::as_str) == Some("agent_start"))
        .count();
    assert_eq!(starts, 1, "the follow-up lane batched under mode all");
    let rows = delivered_rows(&events);
    assert_eq!(
        rows,
        vec![
            ("user".to_string(), "follow up one".to_string()),
            ("user".to_string(), "follow up two".to_string()),
            ("assistant".to_string(), "follow-up batch reply".to_string()),
        ],
        "the follow-up prefix batched into one turn: {rows:?}"
    );
}

/// Kevin's acceptance case: ALL visible steers send together; the follow-up runs once idle.
#[tokio::test]
async fn abort_and_send_queued_delivers_the_steering_batch_then_the_follow_ups() {
    let dir = std::env::temp_dir().join(format!("pa-worker-abort-send-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let config = WorkerConfig {
        socket_path: dir.join("worker.sock"),
        supervisor_socket_path: PathBuf::new(),
        token: "token".to_string(),
        worker_instance_id: String::new(),
        active_session_id: "abort-send-family".to_string(),
        agent_dir: dir.join("agent"),
        recovery_journal_path: dir.join("recovery.jsonl"),
        telemetry_disabled: None,
        script: Some(json!({
            "engine": "faux",
            "responses": [
                { "text": "held reply", "delayMs": 600_000 },
                "batch reply",
                "follow-up reply"
            ],
        })),
    };
    let worker = std::sync::Arc::new(Worker::new(config, None));
    let created = worker
        .dispatch(
            "create",
            &json!({ "noSession": true, "cwd": "/tmp", "name": "abort-send-family" }),
        )
        .await;
    assert!(created.success, "create failed: {created:?}");
    let mut subscription = worker.events.subscribe();
    // The held turn parks the queue behind it (the 600s fetch hold).
    let prompt = worker
        .dispatch(
            "prompt",
            &json!({
                "activeSessionId": "abort-send-family",
                "message": "held turn for the batch abort",
            }),
        )
        .await;
    assert!(prompt.success, "prompt failed: {prompt:?}");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if worker.core.lock().unwrap().busy {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the held turn was never admitted"
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    // The abort must land on the REGISTERED run (ENG-5991's `waitForToolStart`
    // discipline): `core.busy` flips at the runner's pickup, before the
    // engine's admission, so a busy-only sync races the session build. The
    // run slot is the registration signal.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let registered = worker
            .agent_engine
            .as_ref()
            .and_then(|engine| {
                engine
                    .built_handles()
                    .map(|handles| handles.turn_agent.clone())
            })
            .and_then(|agent| agent.signal())
            .is_some();
        if registered {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the held turn's run never registered"
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    // Two steers and one follow-up behind the streaming turn.
    for message in ["steering one", "steering two"] {
        let steered = worker
            .dispatch("steer", &json!({ "message": message }))
            .await;
        assert!(steered.success, "steer failed: {steered:?}");
    }
    let follow = worker
        .dispatch(
            "follow_up",
            &json!({ "message": "follow up after the batch" }),
        )
        .await;
    assert!(follow.success, "follow_up failed: {follow:?}");
    // The funnel: arm the steering, abort the run, resume the pump.
    let sent = worker.abort_and_send_queued();
    assert!(sent, "the armed steering batch sent with the abort");
    let idle = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        worker.dispatch("wait_for_idle", &json!({})),
    )
    .await;
    assert!(idle.is_ok(), "the session never went idle after the abort");
    assert!(idle.unwrap().success, "wait_for_idle failed");
    let messages = worker.dispatch("get_messages", &json!({})).await;
    assert!(messages.success, "get_messages failed: {messages:?}");
    let wire_messages = messages
        .data
        .as_ref()
        .and_then(|data| data.get("messages"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let texts: Vec<String> = wire_messages
        .iter()
        .filter(|message| crate::types::message_role(message) == Some("user"))
        .map(crate::types::message_text)
        .collect();
    assert_eq!(
        texts,
        [
            "held turn for the batch abort",
            "steering one",
            "steering two",
            "follow up after the batch",
        ],
        "the steering batch sent as one turn; the follow-up ran after it: {texts:?}"
    );
    let replies: Vec<String> = wire_messages
        .iter()
        .filter(|message| crate::types::message_role(message) == Some("assistant"))
        .map(crate::types::message_text)
        .collect();
    assert_eq!(
        replies.len(),
        3,
        "the aborted row, the batch's one reply, the follow-up's reply: {replies:?}"
    );
    assert_eq!(
        &replies[1..],
        &["batch reply".to_string(), "follow-up reply".to_string()],
        "one reply for the batch, one for the follow-up: {replies:?}"
    );
    let events = runner_events(&mut subscription);
    let wire_user_starts: Vec<String> = events
        .iter()
        .filter(|event| event.get("type").and_then(Value::as_str) == Some("message_start"))
        .filter(|event| {
            let message = event.get("message").unwrap_or(&Value::Null);
            message.get("role").and_then(Value::as_str) == Some("user")
        })
        .filter_map(|event| {
            let message = event.get("message")?;
            let content = message.get("content")?;
            content
                .as_array()
                .and_then(|parts| parts.first())
                .and_then(|part| part.get("text"))
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .collect();
    assert_eq!(
        wire_user_starts,
        vec![
            "held turn for the batch abort".to_string(),
            "steering one".to_string(),
            "steering two".to_string(),
            "follow up after the batch".to_string(),
        ],
        "every user row broadcast exactly once: {wire_user_starts:?}"
    );
    {
        let core = worker.core.lock().unwrap();
        assert!(
            core.steering.is_empty() && core.follow_up.is_empty(),
            "both lanes drained in order"
        );
        assert_eq!(
            core.steering_mode, "all",
            "the default mode is the batched-at-the-boundary product default"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Answers immediately while both the aborted turn and the follow-up's reply are held.
#[tokio::test]
async fn abort_and_send_queued_acks_before_the_follow_up_delivery() {
    let dir = std::env::temp_dir().join(format!("pa-worker-abort-ack-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let config = WorkerConfig {
        socket_path: dir.join("worker.sock"),
        supervisor_socket_path: PathBuf::new(),
        token: "token".to_string(),
        worker_instance_id: String::new(),
        active_session_id: "abort-ack-session".to_string(),
        agent_dir: dir.join("agent"),
        recovery_journal_path: dir.join("recovery.jsonl"),
        telemetry_disabled: None,
        script: Some(json!({
            "engine": "faux",
            "responses": [
                { "text": "held reply", "delayMs": 60000 },
                { "text": "follow-up reply", "delayMs": 60000 },
            ],
        })),
    };
    let worker = std::sync::Arc::new(Worker::new(config, None));
    let created = worker
        .dispatch(
            "create",
            &json!({ "noSession": true, "cwd": "/tmp", "name": "abort-ack" }),
        )
        .await;
    assert!(created.success, "create failed: {created:?}");
    let prompt = worker
        .dispatch(
            "prompt",
            &json!({
                "activeSessionId": "abort-ack-session",
                "message": "held turn for the ack probe",
            }),
        )
        .await;
    assert!(prompt.success, "prompt failed: {prompt:?}");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if worker.core.lock().unwrap().busy {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the held turn was never admitted"
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    let follow = worker
        .dispatch("follow_up", &json!({ "message": "ack follow-up" }))
        .await;
    assert!(follow.success, "follow_up failed: {follow:?}");
    // Both the aborted turn's settle and the follow-up's reply are held, so
    // a funnel that awaited either would never answer inside the bound.
    let aborted = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        worker.dispatch("abort_and_send_queued", &json!({})),
    )
    .await;
    assert!(
        aborted.is_ok(),
        "the abort ack never arrived while everything downstream was held"
    );
    let aborted = aborted.unwrap();
    assert!(aborted.success, "abort_and_send_queued failed: {aborted:?}");
    assert_eq!(aborted.command, "abort_and_send_queued");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let (busy, queued) = {
            let core = worker.core.lock().unwrap();
            (core.busy, core.follow_up.len())
        };
        if busy && queued == 0 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the follow-up never started after the abort ack"
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    let messages = worker.dispatch("get_messages", &json!({})).await;
    assert!(messages.success, "get_messages failed: {messages:?}");
    let texts: Vec<String> = messages
        .data
        .as_ref()
        .and_then(|data| data.get("messages"))
        .and_then(Value::as_array)
        .map(|wire| {
            wire.iter()
                .filter(|message| crate::types::message_role(message) == Some("user"))
                .map(crate::types::message_text)
                .collect()
        })
        .unwrap_or_default();
    assert_eq!(
        texts,
        [
            "held turn for the ack probe".to_string(),
            "ack follow-up".to_string()
        ],
        "the follow-up row must deliver exactly once: {texts:?}"
    );
    // A bare `abort` ends the follow-up's turn cleanly and parks the emptied
    // queue behind the suspension (the TS plain-abort park the Ctrl+C
    // funnel deliberately does not take).
    let aborted_again = worker.dispatch("abort", &json!({})).await;
    assert!(
        aborted_again.success,
        "the bare abort failed: {aborted_again:?}"
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while worker.core.lock().unwrap().busy {
        assert!(
            std::time::Instant::now() < deadline,
            "the follow-up's turn never settled on the bare abort"
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    {
        let core = worker.core.lock().unwrap();
        assert!(
            core.steering.is_empty() && core.follow_up.is_empty(),
            "the queue must stay drained"
        );
        assert!(
            core.queued_input_suspended,
            "the bare abort parks the queue behind the suspension"
        );
    }
    let messages = worker.dispatch("get_messages", &json!({})).await;
    assert!(messages.success, "get_messages failed: {messages:?}");
    let texts: Vec<String> = messages
        .data
        .as_ref()
        .and_then(|data| data.get("messages"))
        .and_then(Value::as_array)
        .map(|wire| {
            wire.iter()
                .filter(|message| crate::types::message_role(message) == Some("user"))
                .map(crate::types::message_text)
                .collect()
        })
        .unwrap_or_default();
    assert_eq!(
        texts,
        [
            "held turn for the ack probe".to_string(),
            "ack follow-up".to_string()
        ],
        "the follow-up row survived the bare abort exactly once: {texts:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[derive(Default)]
struct NoteWitnessEngine {
    note: Mutex<Option<String>>,
    note_at_notice_turn: Mutex<Option<String>>,
    withdraw_follow_up_after_end: Mutex<Option<Arc<Mutex<SessionCore>>>>,
    turns: std::sync::atomic::AtomicUsize,
}

impl SessionEngine for NoteWitnessEngine {
    fn progress_note(&self) -> Option<String> {
        self.note.lock().unwrap().clone()
    }

    fn clear_progress_note(&self) {
        *self.note.lock().unwrap() = None;
    }

    fn run_prompt(
        &self,
        _prompt_index: usize,
        _request: PromptRequest,
        _aborted: &dyn Fn() -> bool,
        emit: &mut dyn FnMut(EngineEvent) -> bool,
    ) {
        emit(EngineEvent::AgentStart);
        if self.turns.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            // Turn one: the mid-run note acceptance (the model's
            // `rlm.progress_note`).
            *self.note.lock().unwrap() = Some("halfway through the review".to_string());
        } else {
            *self.note_at_notice_turn.lock().unwrap() = self.note.lock().unwrap().clone();
        }
        emit(EngineEvent::AgentEnd {
            messages: Vec::new(),
            aborted: false,
        });
        if let Some(core) = self.withdraw_follow_up_after_end.lock().unwrap().take() {
            // A queue withdrawal can land after AgentEnd but before the runner settles.
            core.lock().unwrap().follow_up.clear();
        }
    }

    fn run_side_question(
        &self,
        _request: SideQuestionRequest,
        _signal: &pa_agent::abort::AbortSignal,
        _sink: &pa_core::session_engine::side_question::SideQuestionSink,
    ) -> SideQuestionOutcome {
        SideQuestionOutcome::Failed {
            answer: String::new(),
            error: "unsupported".to_string(),
        }
    }

    fn run_compaction(
        &self,
        _request: CompactionRequest,
        _signal: &pa_agent::abort::AbortSignal,
    ) -> CompactionOutcome {
        CompactionOutcome::Skipped {
            message: "nothing to compact".to_string(),
        }
    }

    fn run_branch_summary(
        &self,
        _request: crate::engine::BranchSummaryRequest,
        _signal: &pa_agent::abort::AbortSignal,
    ) -> crate::engine::BranchSummaryOutcome {
        crate::engine::BranchSummaryOutcome::Failed {
            error: "unsupported".to_string(),
        }
    }

    fn rebuild_session_context(
        &self,
        _branch_entries: Vec<pa_types::session::FileEntry>,
        _goal_reload: pa_core::session_engine::goal_driver::GoalBranchReload,
    ) -> anyhow::Result<()> {
        Ok(())
    }
}

/// The queued async bash completion's delivery keeps the note its cut run
/// accepted mid-flight; the note clears only at the run's true end.
#[tokio::test]
async fn the_async_completion_notice_delivery_keeps_the_live_note() {
    let engine = Arc::new(NoteWitnessEngine::default());
    let runner = burst_runner(engine.clone());
    // The busy-session row `admit_kernel_notice` queues.
    runner
        .core
        .lock()
        .unwrap()
        .steering
        .push_back(queued_prompt(
            "[bash-done pid:4321 exit:137]",
            TurnPolicy::Queued,
        ));
    // Turn one's end is the steering cut; the runner then hands the queued
    // notice its own turn.
    runner
        .run_turn(
            engine.clone(),
            Lane::Steering,
            vec![queued_prompt("review the installer", TurnPolicy::Queued)],
        )
        .await;
    assert_eq!(
        engine.note.lock().unwrap().as_deref(),
        Some("halfway through the review"),
        "the steering-cut run end must keep the live note"
    );
    let notice = runner.core.lock().unwrap().steering.pop_front();
    runner
        .run_turn(
            engine.clone(),
            Lane::Steering,
            vec![notice.expect("the queued notice row")],
        )
        .await;
    assert_eq!(
        engine.note_at_notice_turn.lock().unwrap().as_deref(),
        Some("halfway through the review"),
        "the notice's turn must still see the live note"
    );
    assert!(
        engine.note.lock().unwrap().is_none(),
        "the lanes-empty run end cleared the note"
    );
}

/// An ordinary queued follow-up retains the note until its own final end, like steering.
#[tokio::test]
async fn queued_follow_up_keeps_the_note_until_its_final_end() {
    let engine = Arc::new(NoteWitnessEngine::default());
    let runner = burst_runner(engine.clone());
    runner
        .core
        .lock()
        .unwrap()
        .follow_up
        .push_back(queued_prompt(
            "also check the deployment",
            TurnPolicy::Queued,
        ));
    runner
        .run_turn(
            engine.clone(),
            Lane::Steering,
            vec![queued_prompt("review", TurnPolicy::Queued)],
        )
        .await;
    assert_eq!(
        engine.progress_note().as_deref(),
        Some("halfway through the review")
    );
    let follow_up = runner.core.lock().unwrap().follow_up.pop_front().unwrap();
    runner
        .run_turn(engine.clone(), Lane::FollowUp, vec![follow_up])
        .await;
    assert_eq!(
        engine.note_at_notice_turn.lock().unwrap().as_deref(),
        Some("halfway through the review")
    );
    assert_eq!(engine.progress_note(), None);
}

/// `AgentEnd`'s queued-work decision must be reconsidered if the queue is withdrawn
/// before the final idle snapshot.
#[tokio::test]
async fn withdrawing_follow_up_after_agent_end_clears_the_note_at_settle() {
    let engine = Arc::new(NoteWitnessEngine::default());
    let runner = burst_runner(engine.clone());
    runner
        .core
        .lock()
        .unwrap()
        .follow_up
        .push_back(queued_prompt("withdraw this follow-up", TurnPolicy::Queued));
    *engine.withdraw_follow_up_after_end.lock().unwrap() = Some(Arc::clone(&runner.core));
    runner
        .run_turn(
            engine.clone(),
            Lane::Steering,
            vec![queued_prompt("review", TurnPolicy::Queued)],
        )
        .await;
    assert!(!runner.core.lock().unwrap().busy);
    assert_eq!(
        engine.progress_note(),
        None,
        "idle must not retain the canceled work's note"
    );
}

/// Clearing queued work while a run is active preserves its note, but clearing the
/// last queued work after the run settled ends the retained note's lifetime.
#[tokio::test]
async fn clearing_an_idle_queue_drops_the_retained_note() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Arc::new(NoteWitnessEngine::default());
    let mut worker = Worker::new(
        WorkerConfig {
            socket_path: dir.path().join("worker.sock"),
            supervisor_socket_path: dir.path().join("supervisor.sock"),
            token: "token".to_string(),
            worker_instance_id: String::new(),
            active_session_id: "note-session".to_string(),
            agent_dir: dir.path().join("agent"),
            recovery_journal_path: dir.path().join("recovery.jsonl"),
            telemetry_disabled: Some(true),
            script: Some(json!({ "responses": ["unused"] })),
        },
        None,
    );
    worker.engine = engine.clone();
    *engine.note.lock().unwrap() = Some("checking deployment".to_string());
    {
        let mut core = worker.core.lock().unwrap();
        core.created = true;
        core.busy = true;
        core.follow_up
            .push_back(queued_prompt("queued", TurnPolicy::Queued));
    }
    assert!(worker.dispatch("clear_queue", &json!({})).await.success);
    assert_eq!(
        engine.progress_note().as_deref(),
        Some("checking deployment")
    );
    {
        let mut core = worker.core.lock().unwrap();
        core.busy = false;
        core.queued_input_suspended = true;
        core.follow_up
            .push_back(queued_prompt("queued", TurnPolicy::Queued));
    }
    assert!(worker.dispatch("clear_queue", &json!({})).await.success);
    assert_eq!(
        engine.progress_note(),
        None,
        "no remaining work can replace the stale note"
    );
}

/// An engine whose run parks mid-flight until the worker aborts, then
/// ends with the abort gate armed and no `agent_end` of its own: the
/// user stop that cuts the run at the source.
#[derive(Default)]
struct AbortSwallowedEngine {
    note: Mutex<Option<String>>,
    clear_gate: Option<Arc<NoteClearGate>>,
}

struct NoteClearGate {
    entered: Notify,
    release: Mutex<std::sync::mpsc::Receiver<()>>,
}

impl SessionEngine for AbortSwallowedEngine {
    fn progress_note(&self) -> Option<String> {
        self.note.lock().unwrap().clone()
    }

    fn clear_progress_note(&self) {
        if let Some(gate) = &self.clear_gate {
            gate.entered.notify_one();
            gate.release
                .lock()
                .unwrap()
                .recv_timeout(std::time::Duration::from_secs(10))
                .expect("the test releases the note clear");
        }
        *self.note.lock().unwrap() = None;
    }

    fn run_prompt(
        &self,
        _prompt_index: usize,
        _request: PromptRequest,
        aborted: &dyn Fn() -> bool,
        emit: &mut dyn FnMut(EngineEvent) -> bool,
    ) {
        emit(EngineEvent::AgentStart);
        // The mid-run note acceptance (the model's `rlm.progress_note`).
        *self.note.lock().unwrap() = Some("halfway through the review".to_string());
        // Park until the user's stop lands mid-flight.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !aborted() {
            assert!(
                std::time::Instant::now() < deadline,
                "the test never aborted the run"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        // The stop cuts the next event before it settles: the abort gate
        // arms on the sighting and the run ends with NO `agent_end`.
        emit(EngineEvent::AgentStart);
    }

    fn run_side_question(
        &self,
        _request: SideQuestionRequest,
        _signal: &pa_agent::abort::AbortSignal,
        _sink: &pa_core::session_engine::side_question::SideQuestionSink,
    ) -> SideQuestionOutcome {
        SideQuestionOutcome::Failed {
            answer: String::new(),
            error: "unsupported".to_string(),
        }
    }

    fn run_compaction(
        &self,
        _request: CompactionRequest,
        _signal: &pa_agent::abort::AbortSignal,
    ) -> CompactionOutcome {
        CompactionOutcome::Skipped {
            message: "nothing to compact".to_string(),
        }
    }

    fn run_branch_summary(
        &self,
        _request: crate::engine::BranchSummaryRequest,
        _signal: &pa_agent::abort::AbortSignal,
    ) -> crate::engine::BranchSummaryOutcome {
        crate::engine::BranchSummaryOutcome::Failed {
            error: "unsupported".to_string(),
        }
    }

    fn rebuild_session_context(
        &self,
        _branch_entries: Vec<pa_types::session::FileEntry>,
        _goal_reload: pa_core::session_engine::goal_driver::GoalBranchReload,
    ) -> anyhow::Result<()> {
        Ok(())
    }
}

/// The abort gate swallows the stopped run's `agent_end`, but the pane
/// still settles idle at the same settle: the note — the roster
/// summary's `progressNote` source — must not survive that idle settle.
#[tokio::test]
async fn an_aborted_run_clears_the_note_at_its_idle_settle() {
    let engine = Arc::new(AbortSwallowedEngine::default());
    let runner = burst_runner(engine.clone());
    let core = std::sync::Arc::clone(&runner.core);
    let engine_for_turn = std::sync::Arc::clone(&engine);
    let turn = tokio::spawn(async move {
        runner
            .run_turn(
                engine_for_turn,
                Lane::Steering,
                vec![queued_prompt("review the gate", TurnPolicy::Queued)],
            )
            .await;
    });
    // The run parks mid-flight: wait for the note, then stop the run.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while engine.progress_note().is_none() {
        assert!(
            std::time::Instant::now() < deadline,
            "the run never set its note"
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    core.lock().unwrap().abort_requested = true;
    let _ = turn.await;
    assert!(
        engine.note.lock().unwrap().is_none(),
        "the aborted run's idle settle must clear the note"
    );
}

/// Pause the note clear so a roster reader can attempt the same
/// core-then-note snapshot as `SummaryInputs`. Idle must never become
/// observable with the stopped run's note still present.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_aborted_run_never_exposes_an_idle_summary_with_its_old_note() {
    let (release, receiver) = std::sync::mpsc::channel();
    let gate = Arc::new(NoteClearGate {
        entered: Notify::new(),
        release: Mutex::new(receiver),
    });
    let engine = Arc::new(AbortSwallowedEngine {
        note: Mutex::new(None),
        clear_gate: Some(Arc::clone(&gate)),
    });
    let runner = burst_runner(engine.clone());
    let core = Arc::clone(&runner.core);
    core.lock().unwrap().busy = true;
    let engine_for_turn = Arc::clone(&engine);
    let turn = tokio::spawn(async move {
        runner
            .run_turn(
                engine_for_turn,
                Lane::Steering,
                vec![queued_prompt("review the gate", TurnPolicy::Queued)],
            )
            .await;
    });
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while engine.progress_note().is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the run publishes a progress note");
    core.lock().unwrap().abort_requested = true;
    tokio::time::timeout(std::time::Duration::from_secs(10), gate.entered.notified())
        .await
        .expect("the aborted run reaches its note clear");
    let exposed_stale_idle = match core.try_lock() {
        Ok(core) => !core.busy && engine.progress_note().is_some(),
        Err(std::sync::TryLockError::WouldBlock) => false,
        Err(error) => panic!("the summary lock is poisoned: {error}"),
    };
    release.send(()).unwrap();
    turn.await.unwrap();
    assert!(
        !exposed_stale_idle,
        "an idle roster snapshot could retain the aborted run's progress note"
    );
    assert!(!core.lock().unwrap().busy);
    assert!(engine.progress_note().is_none());
}

mod withdrawal;

/// The runner-level durable pin for the inbox read's drain seam: a
/// turn whose cell reads the inbox (`rlm.inbox.read` drained the store
/// and fired the sweep at the drain) parks with the journal settled —
/// the queued reminder never wakes a second turn, the durable snapshot
/// loses it while the turn still runs (a crash in that window revives no
/// stale wake), and the parked verdict reads idle.
struct DrainSweepEngine {
    core: std::sync::OnceLock<Arc<Mutex<SessionCore>>>,
    recovery: std::sync::OnceLock<Arc<Mutex<Option<WorkerRecoveryJournal>>>>,
    inbox: Arc<pa_core::session_engine::inbox::SessionInbox>,
    prompts: Mutex<Vec<String>>,
    mid_turn_snapshot: Mutex<Vec<crate::journal::WorkerQueueItemRecord>>,
}

impl SessionEngine for DrainSweepEngine {
    fn run_prompt(
        &self,
        _prompt_index: usize,
        request: PromptRequest,
        _aborted: &dyn Fn() -> bool,
        emit: &mut dyn FnMut(EngineEvent) -> bool,
    ) {
        self.prompts.lock().unwrap().push(request.message);
        // The kernel's rlm.inbox.read drained the store inside the cell
        // and fired the drain seam: the sweep runs inside the read's own
        // host handler.
        self.inbox
            .read(&pa_core::session_engine::inbox::InboxReadFilter::default());
        let core = self.core.get().expect("the runner's core");
        if refresh_inbox_wake_rows(&mut core.lock().unwrap(), &self.inbox) {
            checkpoint_queue_recovery(
                self.recovery.get().expect("the runner's recovery"),
                core,
                QueueCheckpoint::Settle {
                    operation: "queue_mutated",
                },
            );
        }
        // The durable snapshot read back MID-TURN (the crash window):
        // the swept reminder must already be gone from the journal.
        let snapshot = {
            let recovery = self.recovery.get().expect("the runner's recovery");
            let recovery = recovery.lock().unwrap();
            recovery
                .as_ref()
                .expect("the runner's journal")
                .latest_queue_snapshot("burst-session")
                .map(|(steering, _, _)| steering)
                .unwrap_or_default()
        };
        *self.mid_turn_snapshot.lock().unwrap() = snapshot;
        emit(EngineEvent::Done(Ok(())));
    }

    fn run_side_question(
        &self,
        _request: SideQuestionRequest,
        _signal: &pa_agent::abort::AbortSignal,
        _sink: &pa_core::session_engine::side_question::SideQuestionSink,
    ) -> SideQuestionOutcome {
        SideQuestionOutcome::Failed {
            answer: String::new(),
            error: "unsupported".to_string(),
        }
    }

    fn run_compaction(
        &self,
        _request: CompactionRequest,
        _signal: &pa_agent::abort::AbortSignal,
    ) -> CompactionOutcome {
        CompactionOutcome::Skipped {
            message: "nothing to compact".to_string(),
        }
    }

    fn run_branch_summary(
        &self,
        _request: crate::engine::BranchSummaryRequest,
        _signal: &pa_agent::abort::AbortSignal,
    ) -> crate::engine::BranchSummaryOutcome {
        crate::engine::BranchSummaryOutcome::Failed {
            error: "unsupported".to_string(),
        }
    }

    fn rebuild_session_context(
        &self,
        _branch_entries: Vec<pa_types::session::FileEntry>,
        _goal_reload: pa_core::session_engine::goal_driver::GoalBranchReload,
    ) -> anyhow::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn a_draining_turn_sweeps_the_queued_reminder_and_parks_settled() {
    let dir = tempfile::tempdir().unwrap();
    let journal_path = dir.path().join("recovery.jsonl");
    let inbox = Arc::new(pa_core::session_engine::inbox::SessionInbox::in_memory());
    // The unread message a reminder row announces.
    inbox.push(
        pa_core::session_engine::inbox::InboxNotice {
            class: pa_types::inbox_notice::INBOX_CLASS_BASH_DONE,
            sender: None,
            text: "the command finished".to_string(),
            meta: serde_json::from_value(json!({ "pid": 4321 })).unwrap(),
        },
        1_000,
    );
    let engine = Arc::new(DrainSweepEngine {
        core: std::sync::OnceLock::new(),
        recovery: std::sync::OnceLock::new(),
        inbox: Arc::clone(&inbox),
        prompts: Mutex::new(Vec::new()),
        mid_turn_snapshot: Mutex::new(Vec::new()),
    });
    let runner = burst_runner(Arc::clone(&engine) as Arc<dyn SessionEngine>);
    // The runner's journal: the admission and the sweep checkpoint against
    // the same durable file.
    *runner.recovery.lock().unwrap() = Some(WorkerRecoveryJournal::open(&journal_path).unwrap());
    let _ = engine.core.set(Arc::clone(&runner.core));
    let _ = engine.recovery.set(Arc::clone(&runner.recovery));
    {
        let mut core = runner.core.lock().unwrap();
        // The human turn runs first; the reminder row parks behind it.
        core.steering
            .push_back(queued_prompt("drain the inbox", TurnPolicy::Queued));
    }
    assert!(admit_inbox_reminder(
        &mut runner.core.lock().unwrap(),
        &inbox
    ));
    checkpoint_queue_recovery(
        &runner.recovery,
        &runner.core,
        QueueCheckpoint::Admitted {
            operation: "steer_queued",
        },
    );
    let running = tokio::spawn(async move { runner.run().await });
    // The park readiness: exactly one prompt ran (the reminder never
    // woke) and the runner parked idle with empty lanes.
    let parked = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            {
                let engine_prompts = engine.prompts.lock().unwrap().len();
                let core = engine
                    .core
                    .get()
                    .expect("the runner's core")
                    .lock()
                    .unwrap();
                let empty = core.steering.is_empty() && core.follow_up.is_empty();
                if engine_prompts == 1 && !core.busy && empty {
                    return;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await;
    running.abort();
    parked.expect("the runner never parked after the draining turn");
    assert_eq!(
        *engine.prompts.lock().unwrap(),
        vec!["drain the inbox".to_string()],
        "the human turn ran; the swept reminder never woke a second turn"
    );
    assert!(
        engine.mid_turn_snapshot.lock().unwrap().is_empty(),
        "the durable snapshot lost the swept reminder while the turn still ran"
    );
    assert!(
        !WorkerRecoveryJournal::read_interrupted(&journal_path),
        "the parked verdict reads idle: no swept row revives as interrupted work"
    );
}
