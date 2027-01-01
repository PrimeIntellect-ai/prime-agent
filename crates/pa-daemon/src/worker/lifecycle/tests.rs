use super::*;
use crate::worker::WorkerConfig;

/// The session events streamed since `mark` (wire order).
fn session_events_since(
    subscription: &mut tokio::sync::broadcast::Receiver<
        std::sync::Arc<crate::worker::OutboundFrame>,
    >,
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

/// T-0388: a fire-and-forget background `bash(...)` job outlives the
/// turn that started it. When the job settles, the engine must fire
/// its roster push hook so the supervisor roster refreshes the
/// session's summary — dropping the "working" status the in-flight
/// job justified — even when no wake turn follows the completion.
#[allow(clippy::await_holding_lock)] // the faux registry is process-global: the guard must span the async flow
#[tokio::test]
async fn background_bash_settling_fires_the_roster_push_hook() {
    let _faux = crate::agent_engine::tests::FAUX_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = std::env::temp_dir().join(format!("pa-worker-roster-hook-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(dir.join("agent")).unwrap();
    let config = WorkerConfig {
        socket_path: dir.join("worker.sock"),
        supervisor_socket_path: std::path::PathBuf::new(),
        token: "token".to_string(),
        worker_instance_id: String::new(),
        active_session_id: "roster-hook-session".to_string(),
        agent_dir: dir.join("agent"),
        recovery_journal_path: dir.join("recovery.jsonl"),
        telemetry_disabled: None,
        script: Some(json!({
            "engine": "faux",
            "responses": [
                { "content": [
                    { "type": "toolCall", "name": "python_repl", "id": "toolu_hook01",
                      "arguments": { "code":
                        "from rlm import bash\nh = bash('sleep 2; echo HOOK_JOB_DONE')\nprint('JOB_STARTED', h.pid)" } },
                ] },
                { "text": "job parked, ending the turn" },
            ],
        })),
    };
    let worker = std::sync::Arc::new(Worker::new(config, None));
    let created = worker
        .dispatch(
            "create",
            &json!({ "noSession": true, "cwd": "/tmp", "name": "roster-hook" }),
        )
        .await;
    assert!(created.success, "create failed: {created:?}");
    let mut subscription = worker.events.subscribe();
    let fired = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = std::sync::Arc::clone(&fired);
    worker
        .agent_engine
        .as_ref()
        .expect("the worker owns a concrete engine")
        .set_roster_push_hook(std::sync::Arc::new(move || {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }));
    let start = worker
        .dispatch(
            "prompt_and_wait",
            &json!({
                "activeSessionId": "roster-hook-session",
                "message": "run the job",
            }),
        )
        .await;
    assert!(start.success, "the parking turn failed: {start:?}");
    // A gate run without the kernel environment fails the cell instead
    // of parking a job: fail with the diagnosis instead of a silent
    // hook mismatch.
    let events = session_events_since(&mut subscription);
    if let Some(failure) = events.iter().find(|event| {
        event.get("type").and_then(Value::as_str) == Some("message_end")
            && event["message"]["role"] == "toolResult"
            && event["message"]["isError"] == json!(true)
    }) {
        panic!(
            "the cell failed — this test needs the kernel environment \
             (a bootstrapped kernel venv, or uv on PATH to build it): {failure:?}"
        );
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while fired.load(std::sync::atomic::Ordering::SeqCst) == 0
        && std::time::Instant::now() < deadline
    {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(
        fired.load(std::sync::atomic::Ordering::SeqCst) > 0,
        "the background bash settle never fired the roster push hook"
    );
}

/// T-0342: the headless barrier holds for an auto-backgrounded Python
/// cell — `wait_for_headless_completion` answers only after the
/// detached cell settled AND the continuation turn its terminal notice
/// woke ran (the `-p` print parity, `has_background_cells`), never
/// `end_turn`-early while the cell still runs.
#[allow(clippy::await_holding_lock)] // the faux registry is process-global: the guard must span the async flow
#[tokio::test]
async fn wait_for_headless_completion_holds_for_an_auto_backgrounded_cell() {
    let _faux = crate::agent_engine::tests::FAUX_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = std::env::temp_dir().join(format!("pa-worker-cell-hold-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(dir.join("agent")).unwrap();
    // A short cell wait budget so the sleeping cell auto-backgrounds
    // instead of holding the turn.
    std::fs::write(
        dir.join("agent").join("settings.json"),
        json!({ "pythonCellTimeoutMs": 300 }).to_string(),
    )
    .unwrap();
    let config = WorkerConfig {
        socket_path: dir.join("worker.sock"),
        supervisor_socket_path: std::path::PathBuf::new(),
        token: "token".to_string(),
        worker_instance_id: String::new(),
        active_session_id: "cell-hold-session".to_string(),
        agent_dir: dir.join("agent"),
        recovery_journal_path: dir.join("recovery.jsonl"),
        telemetry_disabled: None,
        script: Some(json!({
            "engine": "faux",
            "responses": [
                { "content": [
                    { "type": "toolCall", "name": "python_repl", "id": "toolu_cell01",
                      "arguments": { "code":
                        "import time\ntime.sleep(3)\nprint('CELL_DONE')" } },
                ] },
                { "text": "cell parked, ending the turn" },
                { "text": "notice seen" },
            ],
        })),
    };
    let worker = std::sync::Arc::new(Worker::new(config, None));
    let created = worker
        .dispatch(
            "create",
            &json!({ "noSession": true, "cwd": "/tmp", "name": "cell-hold" }),
        )
        .await;
    assert!(created.success, "create failed: {created:?}");
    let mut subscription = worker.events.subscribe();
    let start = worker
        .dispatch(
            "prompt_and_wait",
            &json!({
                "activeSessionId": "cell-hold-session",
                "message": "start the cell",
            }),
        )
        .await;
    assert!(start.success, "the cell turn failed: {start:?}");
    // A gate run without the kernel environment fails the cell instead
    // of detaching it: fail with the diagnosis instead of a misleading
    // hold mismatch.
    let events = session_events_since(&mut subscription);
    if let Some(failure) = events.iter().find(|event| {
        event.get("type").and_then(Value::as_str) == Some("message_end")
            && event["message"]["role"] == "toolResult"
            && event["message"]["isError"] == json!(true)
    }) {
        panic!(
            "the cell failed — this test needs the kernel environment \
             (a bootstrapped kernel venv, or uv on PATH to build it): {failure:?}"
        );
    }
    // The barrier: it must hold for the detached cell (3s sleep,
    // detached at 300ms) and answer only after the cell's terminal
    // notice drove its continuation turn.
    let started = std::time::Instant::now();
    let waited = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        worker.dispatch(
            "wait_for_headless_completion",
            &json!({ "activeSessionId": "cell-hold-session" }),
        ),
    )
    .await
    .expect("the headless barrier never settled (the cell hold wedged)");
    assert!(waited.success, "the barrier failed: {waited:?}");
    assert!(
        started.elapsed() >= std::time::Duration::from_secs(1),
        "the barrier answered before the detached cell settled ({:?})",
        started.elapsed()
    );
    assert_eq!(
        waited.data.as_ref().unwrap()["outstandingBackgroundJobs"],
        0,
        "the barrier answered with cell work still outstanding: {waited:?}"
    );
    // The cell's completion notice drove its continuation turn inside
    // the barrier: the "notice seen" answer landed before the response.
    let events = session_events_since(&mut subscription);
    assert!(
        events.iter().any(|event| {
            event.get("type").and_then(Value::as_str) == Some("message_end")
                && event["message"]["role"] == "assistant"
                && event["message"]["content"]
                    .to_string()
                    .contains("notice seen")
        }),
        "the cell completion's continuation turn never drained inside the barrier: {events:?}"
    );
}

/// T-0342 (Macroscope): the abort shortcut is terminal only while the
/// abort's queue suspension still holds. A resume clears the
/// suspension but not the stale `abort_requested` flag (only the next
/// turn's admission resets it), so the barrier must keep holding for
/// the runnable queued work instead of answering on the stale flag.
#[tokio::test]
async fn wait_for_headless_completion_holds_for_a_queue_resumed_after_an_abort() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("agent")).unwrap();
    let config = WorkerConfig {
        socket_path: dir.path().join("worker.sock"),
        supervisor_socket_path: std::path::PathBuf::new(),
        token: "token".to_string(),
        worker_instance_id: String::new(),
        active_session_id: "resume-hold-session".to_string(),
        agent_dir: dir.path().join("agent"),
        recovery_journal_path: dir.path().join("recovery.jsonl"),
        telemetry_disabled: None,
        script: None,
    };
    let worker = std::sync::Arc::new(Worker::new(config, None));
    let created = worker
        .dispatch(
            "create",
            &json!({ "noSession": true, "cwd": "/tmp", "name": "resume-hold" }),
        )
        .await;
    assert!(created.success, "create failed: {created:?}");
    for _ in 0..4 {
        tokio::task::yield_now().await;
    }
    // A queue-visible row parks behind the abort's suspension.
    {
        let mut core = worker.core.lock().unwrap();
        core.steering.push_back(crate::worker::queue::QueuedItem {
            message: "queued work".to_string(),
            priority: crate::worker::QueuePriority::Human,
            preview: None,
            custom_message: None,
            agent_message: None,
            queue_key: None,
            admission_id: None,
            images: Vec::new(),
            done: None,
            queue_visible: true,
            policy: crate::worker::queue::TurnPolicy::Queued,
            forced_batch: false,
        });
    }
    let aborted = worker
        .dispatch(
            "abort",
            &json!({ "activeSessionId": "resume-hold-session" }),
        )
        .await;
    assert!(aborted.success, "abort failed: {aborted:?}");
    // The resume site's core effect: the suspension clears while the
    // abort flag stays stale until the next turn's admission.
    worker.core.lock().unwrap().queued_input_suspended = false;

    let waiting_worker = std::sync::Arc::clone(&worker);
    let waiting = tokio::spawn(async move {
        waiting_worker
            .dispatch(
                "wait_for_headless_completion",
                &json!({ "activeSessionId": "resume-hold-session" }),
            )
            .await
    });
    for _ in 0..4 {
        tokio::task::yield_now().await;
    }
    assert!(
        !waiting.is_finished(),
        "the barrier must hold for the resumed queue despite the stale abort flag"
    );

    // The resumed work drains: the barrier answers once the queue empties.
    {
        let mut core = worker.core.lock().unwrap();
        core.steering.clear();
        core.follow_up.clear();
    }
    worker.idle_notify.notify_waiters();
    let response = tokio::time::timeout(std::time::Duration::from_secs(2), waiting)
        .await
        .expect("the barrier must answer once the resumed queue drains")
        .expect("waiter join");
    assert!(response.success, "barrier failed: {response:?}");
}

/// T-0342 (Cursor): with `waitForRlmQuiescence` the abort shortcut
/// defers to the children — A2A cancellation aborts first and then
/// waits here, so the barrier must hold while a cancelled child is
/// still settling and answer once the last child settles.
#[tokio::test]
async fn wait_for_headless_completion_with_quiescence_waits_out_children_under_abort() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("agent")).unwrap();
    let config = WorkerConfig {
        socket_path: dir.path().join("worker.sock"),
        supervisor_socket_path: std::path::PathBuf::new(),
        token: "token".to_string(),
        worker_instance_id: String::new(),
        active_session_id: "abort-child-session".to_string(),
        agent_dir: dir.path().join("agent"),
        recovery_journal_path: dir.path().join("recovery.jsonl"),
        telemetry_disabled: None,
        script: None,
    };
    let worker = std::sync::Arc::new(Worker::new(config, None));
    let created = worker
        .dispatch(
            "create",
            &json!({ "noSession": true, "cwd": "/tmp", "name": "abort-child" }),
        )
        .await;
    assert!(created.success, "create failed: {created:?}");
    for _ in 0..4 {
        tokio::task::yield_now().await;
    }
    // One tracked child run, still unsettled (a cancelled child that
    // has not settled yet).
    let children = worker
        .agent_engine
        .as_ref()
        .and_then(|engine| engine.children.clone())
        .expect("the engine owns a child registry");
    children
        .push_test_child(crate::rlm_children::RlmChildIdentity {
            rlm_child_id: "child-1".to_string(),
            active_session_id: "child-1-session".to_string(),
            session_id: None,
            session_name: "child-1".to_string(),
        })
        .await;
    assert!(
        children.any_running().await,
        "the test child must read as running"
    );

    // The A2A cancel's abort: the queue parks and the flag is set.
    let aborted = worker
        .dispatch(
            "abort",
            &json!({ "activeSessionId": "abort-child-session" }),
        )
        .await;
    assert!(aborted.success, "abort failed: {aborted:?}");

    let waiting_worker = std::sync::Arc::clone(&worker);
    let waiting = tokio::spawn(async move {
        waiting_worker
            .dispatch(
                "wait_for_headless_completion",
                &json!({
                    "activeSessionId": "abort-child-session",
                    "waitForRlmQuiescence": true,
                }),
            )
            .await
    });
    for _ in 0..4 {
        tokio::task::yield_now().await;
    }
    assert!(
        !waiting.is_finished(),
        "the barrier must hold for the unsettled child despite the abort"
    );

    // The cancelled child settles: the barrier answers after it.
    children.settle_test_child("child-1-session").await;
    let response = tokio::time::timeout(std::time::Duration::from_secs(2), waiting)
        .await
        .expect("the barrier must answer once the cancelled child settles")
        .expect("waiter join");
    assert!(response.success, "barrier failed: {response:?}");
}

#[tokio::test]
async fn wait_for_headless_completion_exits_when_abort_suspends_queued_cell_notice() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("agent")).unwrap();
    let config = WorkerConfig {
        socket_path: dir.path().join("worker.sock"),
        supervisor_socket_path: std::path::PathBuf::new(),
        token: "token".to_string(),
        worker_instance_id: String::new(),
        active_session_id: "abort-notice-session".to_string(),
        agent_dir: dir.path().join("agent"),
        recovery_journal_path: dir.path().join("recovery.jsonl"),
        telemetry_disabled: None,
        script: None,
    };
    let worker = std::sync::Arc::new(Worker::new(config, None));
    let created = worker
        .dispatch(
            "create",
            &json!({ "noSession": true, "cwd": "/tmp", "name": "abort-notice" }),
        )
        .await;
    assert!(created.success, "create failed: {created:?}");

    // Park a visible cell completion notice on `core.steering` and abort:
    // `abort_requested` and `queued_input_suspended` are set while the queue
    // stays non-empty and no input pause is held.
    {
        let mut core = worker.core.lock().unwrap();
        core.steering.push_back(crate::worker::queue::QueuedItem {
            message: "<cell-done>".to_string(),
            priority: crate::worker::QueuePriority::Background,
            preview: None,
            custom_message: Some(json!({
                "role": "custom",
                "customType": pa_core::session_engine::messages::ASYNC_BACKGROUND_CELL_COMPLETION_CUSTOM_TYPE,
                "content": "<cell-done>",
                "display": true,
            })),
            agent_message: None,
            queue_key: None,
            admission_id: None,
            images: Vec::new(),
            done: None,
            queue_visible: true,
            policy: crate::worker::queue::TurnPolicy::Queued,
            forced_batch: false,
        });
    }
    let aborted = worker
        .dispatch(
            "abort",
            &json!({ "activeSessionId": "abort-notice-session" }),
        )
        .await;
    assert!(aborted.success, "abort failed: {aborted:?}");

    let response = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        worker.dispatch(
            "wait_for_headless_completion",
            &json!({ "activeSessionId": "abort-notice-session" }),
        ),
    )
    .await
    .expect("barrier must not deadlock on queued cell notice after abort");
    assert!(response.success, "barrier failed: {response:?}");
}

/// A bare worker config for the headless-hold predicate tests: no
/// engine script, so nothing runs turns and the pushed rows stay
/// queued (the runner only wakes on `work_notify`, which these tests
/// never fire).
fn hold_predicate_worker(name: &str) -> std::sync::Arc<Worker> {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("agent")).unwrap();
    let config = WorkerConfig {
        socket_path: dir.path().join("worker.sock"),
        supervisor_socket_path: std::path::PathBuf::new(),
        token: "token".to_string(),
        worker_instance_id: String::new(),
        active_session_id: format!("{name}-session"),
        agent_dir: dir.path().join("agent"),
        recovery_journal_path: dir.path().join("recovery.jsonl"),
        telemetry_disabled: None,
        script: None,
    };
    std::sync::Arc::new(Worker::new(config, None))
}

fn queued_row(custom_message: serde_json::Value) -> crate::worker::queue::QueuedItem {
    crate::worker::queue::QueuedItem {
        message: "row".to_string(),
        priority: crate::worker::QueuePriority::Background,
        preview: None,
        custom_message: Some(custom_message),
        agent_message: None,
        queue_key: None,
        admission_id: None,
        images: Vec::new(),
        done: None,
        queue_visible: true,
        policy: crate::worker::queue::TurnPolicy::Queued,
        forced_batch: false,
    }
}

/// The headless hold counts a bash completion routed through the
/// default inbox: the awaited command's `active: false` already
/// cleared the awaited count, so the coalesced arrival row carrying
/// its `coversBashDone` bit is the only pending-work signal left —
/// the barrier must hold until the row delivers, not answer while
/// the result is still queued.
#[tokio::test]
async fn the_headless_hold_counts_an_inbox_routed_bash_completion() {
    let worker = hold_predicate_worker("inbox-bash-hold");
    let covering = queued_row(pa_core::session_engine::inbox::create_inbox_notice_row(
        "[inbox 12:00 UTC] 1 new message (bash-done)",
        pa_types::inbox_notice::INBOX_NOTICE_CLASS_ARRIVAL,
        1,
        true,
        false,
        true,
        false,
        1_730_000_000_000,
    ));
    {
        let mut core = worker.core.lock().unwrap();
        core.steering.push_back(covering);
    }
    assert!(
        worker.headless_background_hold(),
        "the inbox-routed bash completion must hold the barrier"
    );
    // The same row without the bit (an agent-message-only batch)
    // holds nothing on its own.
    let uncovered = queued_row(pa_core::session_engine::inbox::create_inbox_notice_row(
        "[inbox 12:00 UTC] 1 new message (agent-message)",
        pa_types::inbox_notice::INBOX_NOTICE_CLASS_ARRIVAL,
        1,
        true,
        false,
        false,
        false,
        1_730_000_000_000,
    ));
    {
        let mut core = worker.core.lock().unwrap();
        core.steering.clear();
        core.steering.push_back(uncovered);
    }
    assert!(
        !worker.headless_background_hold(),
        "an arrival row without a bash completion must not hold the barrier"
    );
    let mut core = worker.core.lock().unwrap();
    core.steering.clear();
}

/// A coalesced inbox arrival that covers both a cell and a bash
/// completion is one pending delivery row: the outstanding-background
/// counts must not double it (the headless hold and the status keys
/// read the union of rows, one count per row).
#[tokio::test]
async fn a_coalesced_row_covering_cell_and_bash_counts_once() {
    let worker = hold_predicate_worker("coalesced-once");
    let covering = queued_row(pa_core::session_engine::inbox::create_inbox_notice_row(
        "[inbox 12:00 UTC] 2 new messages (cell-done, bash-done)",
        pa_types::inbox_notice::INBOX_NOTICE_CLASS_ARRIVAL,
        2,
        true,
        true,
        true,
        false,
        1_730_000_000_000,
    ));
    {
        let mut core = worker.core.lock().unwrap();
        core.steering.push_back(covering);
    }
    let core = worker.core.lock().unwrap();
    assert_eq!(
        queued_completion_deliveries(&core),
        1,
        "one coalesced row covering both a cell and a bash completion is one delivery"
    );
    assert_eq!(worker.outstanding_background_jobs_locked(&core), 1);
    drop(core);
    let mut core = worker.core.lock().unwrap();
    core.steering.clear();
}

/// While an input-pause lease holds the queue, the turn runner parks
/// and a queued completion row can never drain: the headless hold
/// must not count it, so the barrier answers the paused session's
/// status instead of spinning on the row.
#[tokio::test]
async fn the_headless_hold_ignores_undrainable_rows_while_an_input_pause_is_held() {
    let worker = hold_predicate_worker("pause-bash-hold");
    let notice = queued_row(json!({
        "role": "custom",
        "customType": pa_core::session_engine::messages::ASYNC_BASH_COMPLETION_CUSTOM_TYPE,
        "content": "[bash-done pid:4321 exit:0]",
        "display": true,
    }));
    {
        let mut core = worker.core.lock().unwrap();
        core.steering.push_back(notice);
    }
    assert!(
        worker.headless_background_hold(),
        "the queued bash completion must hold the barrier"
    );
    let pause = worker.hold_queued_work_pause("headless-hold-test");
    assert!(
        !worker.headless_background_hold(),
        "a paused queue's undrainable row must not hold the barrier"
    );
    drop(pause);
    assert!(
        worker.headless_background_hold(),
        "releasing the pause restores the hold"
    );
    let mut core = worker.core.lock().unwrap();
    core.steering.clear();
}

#[tokio::test]
async fn compaction_after_resumed_abort_does_not_trigger_headless_abort_terminal() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("agent")).unwrap();
    let config = WorkerConfig {
        socket_path: dir.path().join("worker.sock"),
        supervisor_socket_path: std::path::PathBuf::new(),
        token: "token".to_string(),
        worker_instance_id: String::new(),
        active_session_id: "compact-after-abort-session".to_string(),
        agent_dir: dir.path().join("agent"),
        recovery_journal_path: dir.path().join("recovery.jsonl"),
        telemetry_disabled: None,
        script: None,
    };
    let worker = std::sync::Arc::new(Worker::new(config, None));
    let created = worker
        .dispatch(
            "create",
            &json!({ "noSession": true, "cwd": "/tmp", "name": "compact-after-abort" }),
        )
        .await;
    assert!(created.success, "create failed: {created:?}");

    let aborted = worker
        .dispatch(
            "abort",
            &json!({ "activeSessionId": "compact-after-abort-session" }),
        )
        .await;
    assert!(aborted.success, "abort failed: {aborted:?}");
    {
        let core = worker.core.lock().unwrap();
        assert!(Worker::headless_abort_terminal(&core));
    }

    worker.resume_queued_input();
    {
        let core = worker.core.lock().unwrap();
        assert!(!core.abort_requested);
        assert!(!core.abort_suspended_queue);
        assert!(!core.queued_input_suspended);
        assert!(!Worker::headless_abort_terminal(&core));
    }

    {
        let mut core = worker.core.lock().unwrap();
        core.queued_input_suspended = true;
        core.abort_requested = true;
        assert!(
            !Worker::headless_abort_terminal(&core),
            "compaction pause after resumed abort must not look like terminal abort"
        );
        core.steering.push_back(crate::worker::queue::QueuedItem {
            message: "queued work".to_string(),
            priority: crate::worker::QueuePriority::Human,
            preview: None,
            custom_message: None,
            agent_message: None,
            queue_key: None,
            admission_id: None,
            images: Vec::new(),
            done: None,
            queue_visible: true,
            policy: crate::worker::queue::TurnPolicy::Queued,
            forced_batch: false,
        });
    }

    let waiting_worker = std::sync::Arc::clone(&worker);
    let waiting = tokio::spawn(async move {
        waiting_worker
            .dispatch(
                "wait_for_headless_completion",
                &json!({ "activeSessionId": "compact-after-abort-session" }),
            )
            .await
    });
    for _ in 0..4 {
        tokio::task::yield_now().await;
    }
    assert!(
        !waiting.is_finished(),
        "headless barrier must hold during compaction pause after resumed abort"
    );

    {
        let mut core = worker.core.lock().unwrap();
        core.queued_input_suspended = false;
        core.abort_requested = false;
        core.steering.clear();
    }
    worker.idle_notify.notify_waiters();
    let response = tokio::time::timeout(std::time::Duration::from_secs(2), waiting)
        .await
        .expect("barrier must answer once compaction pause and queued work clear")
        .expect("waiter join");
    assert!(response.success, "barrier failed: {response:?}");
}
/// T-0338: a whole-session replacement rebinds the RLM identity with
/// the delegation effort the create flag configured — `None` on the
/// rebind would reset an explicit `--subagent-effort` to the settings
/// default (or drop the prompt layer entirely).
#[tokio::test]
async fn a_replaced_session_keeps_the_configured_subagent_effort() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("agent")).unwrap();
    let config = WorkerConfig {
        socket_path: dir.path().join("worker.sock"),
        supervisor_socket_path: std::path::PathBuf::new(),
        token: "token".to_string(),
        worker_instance_id: String::new(),
        active_session_id: "effort-replace-session".to_string(),
        agent_dir: dir.path().join("agent"),
        recovery_journal_path: dir.path().join("recovery.jsonl"),
        telemetry_disabled: None,
        script: None,
    };
    let worker = std::sync::Arc::new(Worker::new(config, None));
    let created = worker
        .dispatch(
            "create",
            &json!({
                "noSession": true,
                "cwd": "/tmp",
                "name": "effort-replace",
                "subagentEffort": "off",
            }),
        )
        .await;
    assert!(created.success, "create failed: {created:?}");
    let engine = worker.agent_engine.as_ref().expect("the engine");
    assert_eq!(
        engine.subagent_effort(),
        Some(pa_types::ai::SubagentEffort::Off),
        "the create flag must configure the effort"
    );

    // The replacement rebind (the `/new`-class swap): the create flag
    // must survive it.
    worker.refresh_replaced_session_state().await;
    assert_eq!(
        engine.subagent_effort(),
        Some(pa_types::ai::SubagentEffort::Off),
        "the replacement rebind dropped the configured subagent effort"
    );
}

/// T-0338: a refinement session stays effort-less across a whole-session
/// replacement — the rebind carries the refinement-child lane, so the
/// settings default (`defaultSubagentEffort`) cannot re-apply the
/// fan-out layer to a session that still refuses every spawn.
#[tokio::test]
async fn a_replaced_refinement_session_stays_without_the_effort_layer() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("agent")).unwrap();
    // The settings default the ordinary fallback would apply.
    std::fs::write(
        dir.path().join("agent").join("settings.json"),
        serde_json::json!({ "defaultSubagentEffort": "high" }).to_string(),
    )
    .unwrap();
    let config = WorkerConfig {
        socket_path: dir.path().join("worker.sock"),
        supervisor_socket_path: std::path::PathBuf::new(),
        token: "token".to_string(),
        worker_instance_id: String::new(),
        active_session_id: "refine-replace-session".to_string(),
        agent_dir: dir.path().join("agent"),
        recovery_journal_path: dir.path().join("recovery.jsonl"),
        telemetry_disabled: None,
        script: None,
    };
    let worker = std::sync::Arc::new(Worker::new(config, None));
    let created = worker
        .dispatch(
            "create",
            &json!({
                "noSession": true,
                "cwd": "/tmp",
                "name": "refine-replace",
                "runtimeMetadata": { "kind": "refine" },
            }),
        )
        .await;
    assert!(created.success, "create failed: {created:?}");
    let engine = worker.agent_engine.as_ref().expect("the engine");
    assert_eq!(
        engine.subagent_effort(),
        None,
        "the refinement child resolves no effort layer despite the settings default"
    );

    // The replacement rebind (the `/new`-class swap): the refinement
    // lane must survive it.
    worker.refresh_replaced_session_state().await;
    assert_eq!(
        engine.subagent_effort(),
        None,
        "the replacement rebind re-applied the settings default to a refinement session"
    );
    assert!(
        engine.refine_child(),
        "the replacement rebind dropped the refinement-child lane"
    );
}

#[tokio::test]
async fn wait_until_quiescent_preserves_settle_wakeup_fired_during_any_running() {
    use std::future::Future;
    use std::pin::Pin;
    use std::task::{Context, Poll, Waker};

    let dir = tempfile::TempDir::new().unwrap();
    let supervisor_socket = dir.path().join("supervisor.sock");
    let config = WorkerConfig {
        socket_path: dir.path().join("w.sock"),
        supervisor_socket_path: supervisor_socket,
        token: "t".to_string(),
        worker_instance_id: String::new(),
        active_session_id: "settled-wakeup".to_string(),
        agent_dir: dir.path().join("agent"),
        recovery_journal_path: dir.path().join("recovery.jsonl"),
        telemetry_disabled: Some(true),
        script: None,
    };
    let worker = Worker::new(config, None);
    let children = worker
        .agent_engine
        .as_ref()
        .and_then(|engine| engine.children.clone())
        .expect("worker owns child registry");

    // Hold the children mutex with one running child so the first poll
    // executes `settled.as_mut().enable()` and then suspends inside
    // `children.any_running().await` BEFORE `settled.await` is ever polled.
    let guard = children.test_lock_and_seed_running_child();
    let payload = json!({ "waitForRlmQuiescence": true });
    let mut wait = Box::pin(worker.wait_until_quiescent(&payload));
    let mut cx = Context::from_waker(Waker::noop());
    assert_eq!(
        Pin::new(&mut wait).poll(&mut cx),
        Poll::Pending,
        "first poll suspends at children.any_running().await before settled.await is polled"
    );

    // Fire settle_notify while suspended at any_running().await and mark
    // the session busy so the next loop iteration parks on idle_notify
    // instead of returning early. Without `settled.as_mut().enable()`,
    // this notify_waiters() is lost and `wait` remains stuck on settled.await.
    children.test_notify_settled();
    worker.core.lock().unwrap().busy = true;
    drop(guard);

    assert_eq!(
        Pin::new(&mut wait).poll(&mut cx),
        Poll::Pending,
        "second poll consumes the enabled settle wakeup and parks on idle_notify"
    );

    // Clear the child and wake ONLY idle_notify (never settle_notify again):
    // succeeds only if the prior settle wakeup was preserved by enable().
    children.test_clear_children();
    worker.core.lock().unwrap().busy = false;
    worker.idle_notify.notify_waiters();

    assert_eq!(
        Pin::new(&mut wait).poll(&mut cx),
        Poll::Ready(()),
        "enabled settle waiter must preserve notify_waiters() fired before settled.await"
    );
}
