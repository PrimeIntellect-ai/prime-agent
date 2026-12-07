use super::*;

#[tokio::test]
async fn refinement_row_cannot_broadcast_into_a_replacement_session() {
    let dir = tempfile::tempdir().unwrap();
    let worker = Worker::new(
        WorkerConfig {
            socket_path: dir.path().join("worker.sock"),
            supervisor_socket_path: std::path::PathBuf::new(),
            token: "token".to_string(),
            worker_instance_id: String::new(),
            active_session_id: "original-active".to_string(),
            agent_dir: dir.path().join("agent"),
            recovery_journal_path: dir.path().join("recovery.jsonl"),
            telemetry_disabled: None,
            script: Some(json!({ "responses": [] })),
        },
        None,
    );
    let original = SessionFile::create("/tmp", None, 0);
    let original_id = original.session_id().to_string();
    let generation = {
        let mut core = worker.core.lock().unwrap();
        core.store = Some(original);
        core.generation.clone()
    };
    let mut subscription = worker.events.subscribe();
    let replacement_blocked = std::rc::Rc::new(std::cell::Cell::new(false));
    let observed = replacement_blocked.clone();
    let core = Arc::clone(&worker.core);
    // Interleave navigation at the precise persistence-to-broadcast boundary.
    // Before the fix, this acquires the released lock and both frames land on
    // replacement-active. With the fix, navigation must wait for the pair.
    BEFORE_REFINEMENT_ROW_BROADCAST.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || match core.try_lock() {
            Ok(mut core) => {
                core.store = Some(SessionFile::create("/tmp", None, 0));
                core.active_session_id = "replacement-active".to_string();
                core.generation = "replacement-generation".to_string();
            }
            Err(std::sync::TryLockError::WouldBlock) => observed.set(true),
            Err(std::sync::TryLockError::Poisoned(_)) => panic!("core lock poisoned"),
        }));
    });
    let message = json!({
        "role": "custom",
        "customType": "refinement_outcome",
        "content": "Refinement complete",
        "display": true,
        "details": { "refinementId": "refine-test" },
    });
    assert!(emit_refinement_row_for_generation(
        &worker.core,
        &worker.events,
        &original_id,
        /*expected_generation*/ None,
        &message,
    ));
    let mut actual = Vec::new();
    while let Ok(frame) = subscription.try_recv() {
        let outbound: Value = serde_json::from_slice(&frame.payload).unwrap();
        actual.push(json!({
            "activeSessionId": outbound["activeSessionId"],
            "event": outbound["event"],
            "metaSession": outbound["meta"]["activeSessionId"],
            "cursor": outbound["meta"]["cursor"],
        }));
    }
    let expected: Vec<_> = ["message_start", "message_end"]
        .into_iter()
        .enumerate()
        .map(|(index, kind)| {
            json!({
                "activeSessionId": "original-active",
                "event": { "type": kind, "message": message },
                "metaSession": "original-active",
                "cursor": { "generation": generation, "sequence": index + 1 },
            })
        })
        .collect();
    assert_eq!(actual, expected);
    assert!(replacement_blocked.get());
    // Returning to the same session file creates a new generation. A completed
    // old callback must not append its rows a second time after that return.
    worker.core.lock().unwrap().generation = "reattached-generation".to_string();
    assert!(!emit_refinement_row_for_generation(
        &worker.core,
        &worker.events,
        &original_id,
        Some(&generation),
        &message,
    ));
    assert!(!emit_refinement_event_for_generation(
        &worker.core,
        &worker.events,
        &original_id,
        Some(&generation),
        json!({ "type": "refine_complete" }),
    ));
    assert!(subscription.try_recv().is_err());
    {
        let mut core = worker.core.lock().unwrap();
        assert_eq!(core.store.as_ref().unwrap().entries().len(), 1);
        core.store = Some(SessionFile::create("/tmp", None, 0));
        core.active_session_id = "replacement-active".to_string();
    }
    assert!(!emit_refinement_row_for_generation(
        &worker.core,
        &worker.events,
        &original_id,
        /*expected_generation*/ None,
        &message,
    ));
    assert!(subscription.try_recv().is_err());
    assert!(worker
        .core
        .lock()
        .unwrap()
        .store
        .as_ref()
        .unwrap()
        .entries()
        .is_empty());
}
/// `wait_until_idle` holds while a settled refinement outcome is parked on an
/// otherwise idle worker (`core.busy == false`, empty queues) and releases only
/// after `TurnRunner::apply_parked_refine_replies` applies and emits its rows
/// and event.
#[allow(clippy::await_holding_lock)] // faux registry is process-global for this worker flow
#[tokio::test]
async fn wait_until_idle_holds_for_parked_refine_outcome_until_emitted() {
    let _faux = crate::agent_engine::tests::FAUX_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = tempfile::tempdir().unwrap();
    let sessions = dir.path().join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    let worker = Arc::new(Worker::new(
        WorkerConfig {
            socket_path: dir.path().join("worker.sock"),
            supervisor_socket_path: std::path::PathBuf::new(),
            token: "token".to_string(),
            worker_instance_id: String::new(),
            active_session_id: "refine-idle-gate".to_string(),
            agent_dir: dir.path().join("agent"),
            recovery_journal_path: dir.path().join("recovery.jsonl"),
            telemetry_disabled: Some(true),
            script: Some(json!({ "engine": "faux", "responses": [{ "text": "seed reply" }] })),
        },
        None,
    ));
    let created = worker
        .dispatch(
            "create",
            &json!({
                "cwd": dir.path().to_string_lossy(),
                "sessionDir": sessions.to_string_lossy(),
            }),
        )
        .await;
    assert!(created.success, "create failed: {created:?}");

    // Run one seed turn so the session engine builds its `AgentSession` and
    // returns to rest (`core.busy == false`, empty queues).
    let prompted = worker
        .dispatch(
            "prompt",
            &json!({ "activeSessionId": "refine-idle-gate", "message": "seed turn" }),
        )
        .await;
    assert!(prompted.success, "seed prompt failed: {prompted:?}");
    tokio::time::timeout(std::time::Duration::from_secs(5), worker.wait_until_idle())
        .await
        .expect("seed turn settles to idle");
    {
        let core = worker.core.lock().unwrap();
        assert!(
            !core.busy,
            "worker is idle before parking the refine outcome"
        );
        assert!(core.steering.is_empty() && core.follow_up.is_empty());
    }

    let engine = worker
        .agent_engine
        .clone()
        .expect("faux worker builds AgentSessionEngine");
    let model = engine.session_model().unwrap();
    let session = engine.session.lock().await.clone().expect("built session");
    let (prepared, _prompt) = session
        .session
        .prepare_refinement(
            &pa_core::session_engine::refine::RefineOptions::default(),
            &model,
        )
        .await
        .unwrap();
    engine
        .refine_flights
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(
            "refine-child-1".to_string(),
            crate::refine_children::RefineChildFlight {
                rlm_child_id: "rlm-refine-1".to_string(),
                prepared,
                source: pa_core::session_engine::refine::RefinementSource::User,
            },
        );

    let mut subscription = worker.events.subscribe();

    // Hold `refine_spawn_lock` while parking and waking the runner so the
    // runner pauses deterministically before applying the parked outcome.
    let spawn_guard = engine.refine_spawn_lock.lock().await;
    let proposal = crate::rlm_children::RefineChildOutcome::Answered(
        json!({
            "reasoning": "parked refinement outcome",
            "edits": [{
                "action": "create",
                "kind": "memory",
                "id": "m1",
                "title": "Idle Gate",
                "content": "Hold wait_until_idle until refine applies",
                "path": "general",
            }],
        })
        .to_string(),
    );
    assert!(engine.park_refine_child_outcome("refine-child-1", proposal));
    assert!(engine.refine_outcome_owed());
    worker.work_notify.notify_one();

    // Even though `core.busy` is false and the queues are empty, `wait_until_idle`
    // must stay blocked while the parked refinement outcome is owed.
    let waiter = {
        let worker = Arc::clone(&worker);
        tokio::spawn(async move {
            worker.wait_until_idle().await;
        })
    };
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(
        !waiter.is_finished(),
        "wait_until_idle must hold while a parked refinement outcome is owed"
    );

    // Let `TurnRunner::apply_parked_refine_replies` apply, emit, and clear debt.
    drop(spawn_guard);
    tokio::time::timeout(std::time::Duration::from_secs(5), waiter)
        .await
        .expect("wait_until_idle completes once the parked outcome is emitted")
        .unwrap();
    assert!(!engine.refine_outcome_owed(), "debt cleared after emit");

    let events = session_events_since(&mut subscription);
    assert!(
        events
            .iter()
            .any(|event| event["type"] == "refine_complete"),
        "refine_complete must have emitted before wait_until_idle returned: {events:?}"
    );
    let has_notice_row = worker
        .core
        .lock()
        .unwrap()
        .store
        .as_ref()
        .unwrap()
        .entries()
        .iter()
        .any(|entry| {
            entry.type_ == "custom_message"
                && entry.fields.get("customType").and_then(Value::as_str)
                    == Some("refinement_notice")
        });
    assert!(
        has_notice_row,
        "durable refinement_notice row must land before wait_until_idle returns"
    );
}
