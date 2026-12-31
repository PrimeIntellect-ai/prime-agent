use super::*;

/// Regression test for discussion #3783: when a child worker is replaced under a
/// new `activeSessionId`, `observe_live_state` / `child_busy` updates
/// `ChildRecord.active_session_id` so subsequent `watch_child_settle` slices
/// address the new worker ID instead of rebinding the dead ID every 2s, and
/// `mark_replied_with_session` matches replies by durable `sessionId` so no
/// spurious `completed_without_reply` notice fires.
#[tokio::test]
async fn superseded_child_rebinds_active_session_id_and_suppresses_spurious_no_reply() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;

    let tmp = tempfile::tempdir().unwrap();
    let sock = tmp.path().join("sup.sock");
    let listener = UnixListener::bind(&sock).unwrap();

    // Track every activeSessionId addressed by `wait_for_idle` and `get_state`.
    let addressed: Arc<std::sync::Mutex<Vec<(String, String)>>> = Arc::default();
    let server_addressed = Arc::clone(&addressed);
    let server = tokio::spawn(async move {
        let mut get_state_calls = 0usize;
        for _ in 0..8 {
            let Ok(Ok((stream, _))) =
                tokio::time::timeout(Duration::from_secs(5), listener.accept()).await
            else {
                break;
            };
            let (reader, mut writer) = stream.into_split();
            let _ = writer
                .write_all(b"{\"type\":\"daemon_hello\",\"version\":1}\n")
                .await;
            let mut lines = BufReader::new(reader).lines();
            let Ok(Some(line)) = lines.next_line().await else {
                continue;
            };
            let req: Value = serde_json::from_str(&line).unwrap();
            let inner = req.get("command").unwrap_or(&req);
            let cmd = inner.get("type").and_then(Value::as_str).unwrap_or("");
            let target = inner
                .get("activeSessionId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let id = req.get("id").cloned();
            if matches!(cmd, "wait_for_idle" | "get_state") {
                server_addressed
                    .lock()
                    .unwrap()
                    .push((cmd.to_string(), target));
            }
            let data = match cmd {
                "wait_for_idle" => json!({ "idle": true }),
                "get_state" => {
                    get_state_calls += 1;
                    // Simulate worker replacement: supervisor routes stale
                    // `child-old` to the replacement worker `child-new` (same
                    // durable `sessionId`), busy on the first two reads and
                    // idle thereafter.
                    let busy = get_state_calls <= 2;
                    json!({
                        "id": "child-new",
                        "activeSessionId": "child-new",
                        "sessionId": "dur-child-1",
                        "workerInstanceId": "worker-gen-2",
                        "isStreaming": busy,
                        "isCompacting": false,
                        "pendingMessageCount": 0,
                        "hasRunningSubagents": false,
                        "hasBackgroundKernelWork": false,
                        "outstandingBackgroundJobs": 0,
                    })
                }
                "get_last_assistant_text" => json!({ "text": "child finished" }),
                _ => json!({}),
            };
            let resp = json!({
                "type": "response",
                "id": id,
                "command": cmd,
                "success": true,
                "data": data,
            });
            let mut framed = resp.to_string();
            framed.push('\n');
            let _ = writer.write_all(framed.as_bytes()).await;
            let _ = writer.shutdown().await;
        }
    });

    let sessions = SupervisorChildSessions::new(
        Arc::new(SupervisorLink::new(sock.clone())),
        tmp.path().join("agent"),
        "parent-active".to_string(),
        Arc::new(crate::model_allowlist::ModelRefusalTelemetry::new(
            tmp.path().join("agent"),
            true,
        )),
        String::new(),
    );
    let child_dir = tmp.path().join("child-dir");
    std::fs::create_dir_all(&child_dir).unwrap();
    let record = Arc::new(Mutex::new(ChildRecord {
        rlm_child_id: "child-1".to_string(),
        session_name: "builder".to_string(),
        active_session_id: "child-old".to_string(),
        session_id: Some("dur-child-1".to_string()),
        session_dir: child_dir.to_string_lossy().to_string(),
        model: "p/m".to_string(),
        label: "builder".to_string(),
        started_at_ms: 1,
        run: RunState::admitted(),
        decision_child: false,
        answer_preview: None,
        answer_text: None,
        answer_captured: false,
        replied_since_task: false,
        progress_note: None,
        tool_use_count: None,
        input_tokens: None,
        output_tokens: None,
        cost_usd: None,
        live_observation: None,
        direct_observation: Arc::new(Mutex::new(())),
        notice_delivered: false,
        terminated_by_supervisor: false,
        return_recorded: false,
        factory: false,
        factory_task_busy: None,
        refine_child: false,
        retirement: Retirement::live(),
        session_file: None,
        last_emitted_status: None,
        last_published_outcome: None,
        outcome_publish_lock: std::sync::Arc::new(tokio::sync::Mutex::new(())),
        rename_lock: std::sync::Arc::new(tokio::sync::Mutex::new(())),
    }));
    sessions
        .inner
        .children
        .lock()
        .await
        .push(Arc::clone(&record));

    // Foreign-session guard: a summary carrying a different durable sessionId
    // must NOT overwrite `record.active_session_id`.
    crate::rlm_children::reconcile_child_active_session_id(
        &mut *record.lock().await,
        &json!({
            "activeSessionId": "foreign-worker",
            "sessionId": "different-durable-id",
        }),
    );
    assert_eq!(record.lock().await.active_session_id, "child-old");

    // Pass 1: `refresh_record` queries `child-old`, receives `child-new`, and
    // reconciles `record.active_session_id` immediately.
    let busy = sessions.inner.refresh_record(&record).await;
    assert!(busy);
    assert_eq!(
        record.lock().await.active_session_id,
        "child-new",
        "refresh_record must rebind superseded active_session_id from live summary"
    );

    // Pass 2: subsequent `child_busy` / `wait_for_child` now addresses `child-new`
    // directly instead of polling the dead `child-old` ID.
    let still_busy = sessions.inner.child_busy(&record).await.unwrap();
    assert!(still_busy);
    let calls = addressed.lock().unwrap().clone();
    assert_eq!(calls[0], ("get_state".to_string(), "child-old".to_string()));
    assert_eq!(calls[1], ("get_state".to_string(), "child-new".to_string()));

    // Reply from the replaced worker (`child-old`, same durable session):
    // marks `replied_since_task = true` without reverting `active_session_id`.
    record.lock().await.replied_since_task = false;
    sessions
        .mark_replied_with_session("child-old", Some("dur-child-1"))
        .await;
    {
        let guard = record.lock().await;
        assert!(
            guard.replied_since_task,
            "reply from previous worker for the same durable session must set replied_since_task"
        );
        assert_eq!(
            guard.active_session_id, "child-new",
            "reply must never revert active_session_id back to child-old"
        );
    }

    // Stale out-of-order observation carrying superseded `child-old` must be
    // ignored by `observe_live_state` generation ordering.
    sessions
        .inner
        .observe_live_state(
            &record,
            &json!({
                "id": "child-old",
                "activeSessionId": "child-old",
                "sessionId": "dur-child-1",
                "workerInstanceId": "worker-gen-1",
            }),
            0,
            ChildObservationSource::Roster,
        )
        .await;
    assert_eq!(record.lock().await.active_session_id, "child-new");

    // Reply-before-poll case: a replacement worker (`child-restarted`) replying
    // before the next poll matches via durable `sessionId` and sets
    // `replied_since_task = true`, leaving `observe_live_state` as the sole
    // writer of `active_session_id`.
    record.lock().await.replied_since_task = false;
    sessions
        .mark_replied_with_session("child-restarted", Some("dur-child-1"))
        .await;
    {
        let guard = record.lock().await;
        assert!(
            guard.replied_since_task,
            "reply from replacement worker must set replied_since_task via durable sessionId"
        );
        assert_eq!(
            guard.active_session_id, "child-new",
            "reply must not rebind active_session_id; observe_live_state is the sole writer"
        );
    }

    // Refine-flight key stability: even after worker replacement
    // (`child-old` -> `child-new`), `deliver_refine_outcome` keys the hook by
    // the stable `rlm_child_id`.
    let mut outcomes = refine_outcomes(&sessions);
    let expected_child_id = {
        let mut guard = record.lock().await;
        guard.refine_child = true;
        guard.run.apply(RunEvent::IdleRead {
            final_turn_error: Some("proposal failed".to_string()),
        });
        guard.rlm_child_id.clone()
    };
    assert!(sessions.inner.deliver_refine_outcome(&record).await);
    let (flight_key, _outcome) = next_refine_outcome(&mut outcomes, Duration::from_secs(2)).await;
    assert_eq!(
        flight_key, expected_child_id,
        "rebound refine child must deliver under its stable rlm_child_id"
    );

    server.abort();
}
