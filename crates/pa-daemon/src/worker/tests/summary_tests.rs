//! Worker summary/wire unit tests.
use super::*;

fn inputs() -> SummaryInputs {
    SummaryInputs {
        thinking_level: "default".to_string(),
        model: None,
        model_fallback_message: None,
        bash_running: false,
        quota_parked: false,
        subagents_running: false,
        background_wake_work: false,
        progress_note: None,
        last_turn_error: None,
        context_window: None,
    }
}

/// The error/context observability fields (operator directive
/// 2026-12-06) reach the summary wire and omit cleanly when unknown;
/// `contextTokens` derives from the same store fold the connection
/// state's `contextUsage` serves.
#[test]
fn the_error_and_context_fields_reach_the_summary_wire() {
    let core = SessionCore::test_core(None, "/tmp".to_string());
    let plain = serde_json::to_value(session_summary(&core, inputs())).expect("wire");
    for field in ["lastError", "lastErrorAt", "contextTokens", "contextWindow"] {
        assert!(
            plain.get(field).is_none(),
            "{field} omits when unknown (got {})",
            plain[field]
        );
    }
    // A store whose last assistant usage reads 499_510 context tokens
    // feeds the fold; without a context window the field stays off.
    let mut store = crate::session_store::SessionFile::create("/tmp", None, 0);
    store.append_message(&json!({
        "role": "user", "content": "hi", "timestamp": 1u64,
    }));
    store.append_message(&json!({
        "role": "assistant",
        "content": [{ "type": "text", "text": "done" }],
        "provider": "p", "model": "m", "stopReason": "stop",
        "timestamp": 2u64,
        "usage": {
            "input": 499_000, "output": 510, "cacheRead": 0, "cacheWrite": 0,
            "totalTokens": 499_510,
        },
    }));
    let errored_core = SessionCore::test_core(Some(store), "/tmp".to_string());
    let errored = serde_json::to_value(session_summary(
        &errored_core,
        SummaryInputs {
            last_turn_error: Some((
                "Retry failed after 3 attempts: The model ended its reply with no visible answer"
                    .to_string(),
                1_766_000_000_000_i64,
            )),
            context_window: Some(1_000_000),
            ..inputs()
        },
    ))
    .expect("wire");
    assert_eq!(
        errored["lastError"],
        json!("Retry failed after 3 attempts: The model ended its reply with no visible answer")
    );
    assert_eq!(errored["lastErrorAt"], json!(1_766_000_000_000_i64));
    assert_eq!(errored["contextTokens"], json!(499_510));
    assert_eq!(errored["contextWindow"], json!(1_000_000));
    // No model context window: the fold reports nothing.
    let windowless = serde_json::to_value(session_summary(
        &errored_core,
        SummaryInputs {
            last_turn_error: Some(("boom".to_string(), 1_i64)),
            ..inputs()
        },
    ))
    .expect("wire");
    assert!(windowless.get("contextTokens").is_none());
    assert!(windowless.get("contextWindow").is_none());
    assert_eq!(windowless["lastError"], json!("boom"));
}

#[test]
fn sender_child_edge_decides_the_relationship_label() {
    let true_child = json!({
        "activeSessionId": "ddd444",
        "runtimeKind": "subagent",
        "parentSessionId": "sess-a",
    });
    assert!(sender_parent_edge_is(
        &true_child,
        Some("sess-a"),
        "aaa111",
        None
    ));
    let live_child = json!({
        "activeSessionId": "eee555",
        "runtimeKind": "subagent",
        "parentActiveSessionId": "aaa111",
    });
    assert!(sender_parent_edge_is(
        &live_child,
        Some("sess-a"),
        "aaa111",
        None
    ));
    let foreign_child = json!({
        "activeSessionId": "fff666",
        "runtimeKind": "subagent",
        "parentSessionId": "sess-zz",
    });
    assert!(!sender_parent_edge_is(
        &foreign_child,
        Some("sess-a"),
        "aaa111",
        None
    ));
    let edgeless = json!({ "activeSessionId": "ggg777", "runtimeKind": "subagent" });
    assert!(!sender_parent_edge_is(
        &edgeless,
        Some("sess-a"),
        "aaa111",
        None
    ));
    let moved_child = json!({
        "activeSessionId": "hhh888",
        "runtimeKind": "subagent",
        "parentSessionPath": "/old/root/sessions/01a0d0a5-e954-71b7-8479-8dc7980768a1.jsonl",
    });
    assert!(sender_parent_edge_is(
        &moved_child,
        Some("sess-a"),
        "aaa111",
        Some(std::path::Path::new(
            "/new/root/sessions/01a0d0a5-e954-71b7-8479-8dc7980768a1.jsonl"
        )),
    ));
}

/// The explicit delegation effort reaches the summary wire (the
/// saved-session wake replays it into the revived create config) and
/// omits when the session never pinned one.
#[test]
fn the_explicit_subagent_effort_reaches_the_summary() {
    let plain = SessionCore::test_core(None, "/tmp".to_string());
    assert_eq!(session_summary(&plain, inputs()).subagent_effort, None);
    let mut pinned = SessionCore::test_core(None, "/tmp".to_string());
    pinned.subagent_effort = Some(pa_types::ai::SubagentEffort::Low);
    let summary = session_summary(&pinned, inputs());
    assert_eq!(summary.subagent_effort, Some("low".to_string()));
    let wire = serde_json::to_value(&summary).expect("wire");
    assert_eq!(wire["subagentEffort"], json!("low"));
    let plain_wire = serde_json::to_value(session_summary(&plain, inputs())).expect("wire");
    assert!(plain_wire.get("subagentEffort").is_none());
}

#[test]
fn the_decision_child_flag_reaches_the_summary() {
    let plain = SessionCore::test_core(None, "/tmp".to_string());
    assert_eq!(session_summary(&plain, inputs()).decision_child, None);
    let mut decision = SessionCore::test_core(None, "/tmp".to_string());
    decision.decision_child = true;
    let summary = session_summary(&decision, inputs());
    assert_eq!(summary.decision_child, Some(true));
    let wire = serde_json::to_value(&summary).expect("wire");
    assert_eq!(wire["decisionChild"], json!(true));
}

#[test]
fn summary_lifecycle_is_message_based() {
    let empty = SessionCore::test_core(None, "/tmp".to_string());
    assert_eq!(session_summary(&empty, inputs()).lifecycle, "draft");
    let mut subagent = SessionCore::test_core(None, "/tmp".to_string());
    subagent.runtime_kind = "subagent".to_string();
    assert_eq!(session_summary(&subagent, inputs()).lifecycle, "live");
    // The busy-flip roster delta fires before the store flushes the admitted
    // prompt; a busy turn is live at that wire moment.
    let mut busy = SessionCore::test_core(None, "/tmp".to_string());
    busy.busy = true;
    busy.running_tool_calls.insert("call-1".to_string());
    // `isRunningTools` is the streaming gate over the in-flight tool
    // set.
    assert!(session_summary(&busy, inputs()).is_running_tools);
    busy.running_tool_calls.clear();
    assert!(!session_summary(&busy, inputs()).is_running_tools);
    busy.running_tool_calls.insert("call-1".to_string());
    busy.busy = false;
    assert!(!session_summary(&busy, inputs()).is_running_tools);
    // The user bash state rides the summary as its own flag.
    assert_eq!(
        session_summary(
            &busy,
            SummaryInputs {
                bash_running: true,
                ..inputs()
            },
        )
        .is_bash_running,
        Some(true)
    );
    busy.busy = true;
    assert_eq!(session_summary(&busy, inputs()).lifecycle, "live");
    let dir = std::env::temp_dir().join(format!("pa-worker-lc-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut session = crate::session_store::SessionFile::create("/tmp", None, 0);
    let path = dir.join(crate::session_store::session_file_name(
        session.session_id(),
    ));
    session.set_path(path);
    session.append_message(&serde_json::json!({
        "role": "user", "content": "hi", "timestamp": 1u64
    }));
    session.rewrite().unwrap();
    let with_message = SessionCore::test_core(Some(session), "/tmp".to_string());
    assert_eq!(session_summary(&with_message, inputs()).lifecycle, "live");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A session whose own turn ended keeps reporting `working` while any of
/// its subagents runs (each child counts its own descendants the same
/// way), so every roster surface classifies it running; with no running
/// subagents it is idle again. Its own-work flag stays its own.
#[test]
fn running_subagents_keep_an_idle_session_working() {
    let core = SessionCore::test_core(None, "/tmp".to_string());
    let summary = |subagents_running| {
        serde_json::to_value(session_summary(
            &core,
            SummaryInputs {
                subagents_running,
                ..inputs()
            },
        ))
        .unwrap()
    };
    let classify =
        |summary: &Value| pa_types::daemon::agent_roster::classify_summary_value(summary, false);
    let waiting = summary(true);
    assert_eq!(waiting["activity"], "working");
    assert_eq!(waiting["hasRunningSubagents"], true);
    assert_eq!(waiting["isSessionActive"], false);
    assert_eq!(
        classify(&waiting),
        pa_types::daemon::agent_roster::AgentRosterStatus::Running
    );
    let done = summary(false);
    assert_eq!(done["activity"], "idle");
    assert_eq!(
        classify(&done),
        pa_types::daemon::agent_roster::AgentRosterStatus::Idle
    );
}

/// A session whose LLM turn ended while wake-producing background work
/// still runs (a non-persistent background `bash(...)` job or a detached
/// cell) keeps reporting `working`, and so does a direct user bash run;
/// with the work gone it is idle again.
#[test]
fn background_wake_work_and_user_bash_keep_an_idle_session_working() {
    let core = SessionCore::test_core(None, "/tmp".to_string());
    let summary =
        |inputs: SummaryInputs| serde_json::to_value(session_summary(&core, inputs)).unwrap();
    let classify =
        |summary: &Value| pa_types::daemon::agent_roster::classify_summary_value(summary, false);

    let background = summary(SummaryInputs {
        background_wake_work: true,
        ..inputs()
    });
    assert_eq!(background["activity"], "working");
    assert_eq!(background["hasBackgroundWakeWork"], true);
    assert_eq!(background["isStreaming"], false);
    assert_eq!(
        classify(&background),
        pa_types::daemon::agent_roster::AgentRosterStatus::Running
    );

    let bash = summary(SummaryInputs {
        bash_running: true,
        ..inputs()
    });
    assert_eq!(bash["activity"], "working");
    assert_eq!(
        classify(&bash),
        pa_types::daemon::agent_roster::AgentRosterStatus::Running
    );

    let done = summary(inputs());
    assert_eq!(done["activity"], "idle");
    assert_eq!(done["hasBackgroundWakeWork"], false);
    assert_eq!(
        classify(&done),
        pa_types::daemon::agent_roster::AgentRosterStatus::Idle
    );
}

/// The live row's `usage` is the whole-file own-usage fold the saved
/// row publishes, including spend before the latest compaction and the
/// compaction's own call.
#[test]
fn live_summary_usage_is_the_catalog_fold() {
    let dir = std::env::temp_dir().join(format!("pa-worker-usage-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("live-usage.jsonl");
    let usage = |input: u64, output: u64, cost: f64| {
        json!({
            "input": input, "output": output, "cacheRead": 0, "cacheWrite": 0,
            "totalTokens": input + output,
            "cost": { "input": 0.0, "output": cost, "cacheRead": 0.0, "cacheWrite": 0.0, "total": cost },
        })
    };
    let assistant = |id: &str, parent: &str, cost: f64| {
        json!({
            "type": "message", "id": id, "parentId": parent,
            "timestamp": "2026-09-23T00:00:00.000Z",
            "message": {
                "role": "assistant", "provider": "prime-inference",
                "model": "internal/glm-5.3-fast", "content": [], "stopReason": "stop",
                "usage": usage(100, 10, cost),
            },
        })
        .to_string()
    };
    let user = |id: &str, parent: Option<&str>| {
        json!({
            "type": "message", "id": id, "parentId": parent,
            "timestamp": "2026-09-23T00:00:00.000Z",
            "message": { "role": "user", "content": "hi" },
        })
        .to_string()
    };
    let lines = [
        json!({"type": "session", "version": 3, "id": "s1", "timestamp": "2026-09-23T00:00:00.000Z", "cwd": "/tmp"}).to_string(),
        user("u1", None),
        assistant("a1", "u1", 1.0),
        json!({
            "type": "compaction", "id": "c1", "parentId": "a1",
            "timestamp": "2026-09-23T00:00:00.000Z",
            "summary": "s", "firstKeptEntryId": "u2", "tokensBefore": 100,
            "usage": usage(20, 2, 0.25),
        })
        .to_string(),
        user("u2", Some("c1")),
        assistant("a2", "u2", 0.5),
    ];
    std::fs::write(&path, format!("{}\n", lines.join("\n"))).unwrap();
    let store = crate::session_store::SessionFile::open_windowed(&path).unwrap();
    assert!(
        store.window.is_some(),
        "the fixture must serve a windowed open"
    );
    let core = SessionCore::test_core(Some(store), "/tmp".to_string());
    let summary = session_summary(&core, inputs());
    // The live row equals the saved row, whole-object.
    let catalog = crate::session_store::read_session_info(&path)
        .unwrap()
        .usage
        .expect("the catalog fold bills the whole file");
    assert_eq!(
        json!(summary.usage),
        json!(catalog),
        "live and catalog rows agree"
    );
    // The whole file's own spend: the pre-cut turn + the summarizer
    // + the kept turn, tokens folded in.
    assert_eq!(
        json!(summary.usage),
        json!({ "inputTokens": 220, "outputTokens": 22, "cacheReadTokens": 0, "cost": 1.75 })
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The live row bills the turn's own spend instead of reporting nothing.
#[test]
fn pathless_summary_usage_folds_the_in_memory_entries() {
    let mut store = crate::session_store::SessionFile::create("/tmp", None, 0);
    assert!(store.path.as_os_str().is_empty(), "the store is pathless");
    store.append_message(&json!({
        "role": "user", "content": "hi", "timestamp": 1u64,
    }));
    store.append_message(&json!({
        "role": "assistant",
        "content": [{ "type": "text", "text": "done" }],
        "provider": "p", "model": "m", "stopReason": "stop",
        "timestamp": 2u64,
        "usage": {
            "input": 100, "output": 10, "cacheRead": 0, "cacheWrite": 0,
            "totalTokens": 110,
            "cost": { "input": 0.0, "output": 0.5, "cacheRead": 0.0, "cacheWrite": 0.0, "total": 0.5 },
        },
    }));
    let core = SessionCore::test_core(Some(store), "/tmp".to_string());
    let summary = session_summary(&core, inputs());
    assert_eq!(
        json!(summary.usage),
        json!({ "inputTokens": 100, "outputTokens": 10, "cacheReadTokens": 0, "cost": 0.5 })
    );
}

/// #4: a resumed session's summary counts the tool calls its file already
/// holds, so a revived child's `toolUseCount` never resets (TS counts a
/// run-less child's assistant tool calls).
#[tokio::test]
async fn a_resumed_sessions_summary_counts_its_persisted_tool_calls() {
    let dir = std::env::temp_dir().join(format!("pa-worker-tools-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("tool-count.jsonl");
    let header = json!({
        "type": "session", "version": 3, "id": "tool-count",
        "timestamp": "2026-01-01T00:00:00.000Z", "cwd": "/tmp",
    });
    let user = json!({
        "type": "message", "id": "u1", "parentId": null,
        "timestamp": "2026-01-01T00:00:00.000Z",
        "message": { "role": "user", "content": "run it" },
    });
    let tools = json!({
        "type": "message", "id": "a1", "parentId": "u1",
        "timestamp": "2026-01-01T00:00:01.000Z",
        "message": {
            "role": "assistant",
            "content": [
                { "type": "toolCall", "toolCallId": "t1", "name": "bash", "arguments": {} },
                { "type": "toolCall", "toolCallId": "t2", "name": "edit", "arguments": {} },
            ],
            "provider": "p", "model": "m", "stopReason": "toolUse",
        },
    });
    std::fs::write(&path, format!("{header}\n{user}\n{tools}\n")).unwrap();
    let config = WorkerConfig {
        socket_path: dir.join("worker.sock"),
        supervisor_socket_path: std::path::PathBuf::new(),
        token: "token".to_string(),
        worker_instance_id: String::new(),
        active_session_id: "tool-count".to_string(),
        agent_dir: dir.join("agent"),
        recovery_journal_path: dir.join("recovery.jsonl"),
        telemetry_disabled: None,
        script: Some(json!({ "responses": [] })),
    };
    let worker = Worker::new(config, None);
    let resumed = worker
        .dispatch(
            "create",
            &json!({
                "cwd": "/tmp",
                "sessionPath": path,
                "name": "resumed",
            }),
        )
        .await;
    assert!(resumed.success, "resume failed: {resumed:?}");
    let state = worker.dispatch("get_state", &json!({})).await;
    assert!(state.success, "get_state failed: {state:?}");
    assert_eq!(
        state.data.unwrap_or(Value::Null)["toolUseCount"],
        json!(2),
        "the resumed summary counts the persisted tool calls"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn display_ids_are_twelve_hex() {
    let id = crate::util::new_display_id();
    assert_eq!(id.len(), 12);
    assert!(id.chars().all(|c| c.is_ascii_hexdigit()));
}

/// The summary carries the live note, and the next run's boundaries clear it.
#[tokio::test]
async fn summary_carries_the_live_note_until_the_run_boundaries_clear_it() {
    let dir = std::env::temp_dir().join(format!("pa-worker-note-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let config = WorkerConfig {
        socket_path: dir.join("worker.sock"),
        supervisor_socket_path: std::path::PathBuf::new(),
        token: "token".to_string(),
        worker_instance_id: String::new(),
        active_session_id: "note-session".to_string(),
        agent_dir: dir.join("agent"),
        recovery_journal_path: dir.join("recovery.jsonl"),
        telemetry_disabled: None,
        script: Some(json!({
            "engine": "faux",
            "responses": ["first reply", "second reply"],
        })),
    };
    let worker = std::sync::Arc::new(Worker::new(config, None));
    let created = worker
        .dispatch(
            "create",
            &json!({ "noSession": true, "cwd": "/tmp", "name": "note" }),
        )
        .await;
    assert!(created.success, "create failed: {created:?}");
    let first = worker
        .dispatch(
            "prompt_and_wait",
            &json!({ "activeSessionId": "note-session", "message": "hello" }),
        )
        .await;
    assert!(first.success, "the first turn failed: {first:?}");
    let engine = worker
        .agent_engine
        .as_ref()
        .expect("the faux worker runs the real engine");
    let notes = engine
        .built_handles()
        .expect("the built session mirrored its note store")
        .progress_notes
        .clone();
    assert!(
        notes.note("running tests", 0).accepted,
        "the fresh store accepts the injected note"
    );
    let state = worker.dispatch("get_state", &json!({})).await;
    assert!(state.success, "get_state failed: {state:?}");
    assert_eq!(
        state.data.as_ref().unwrap_or(&Value::Null)["progressNote"],
        json!("running tests"),
        "the summary carries the live note: {state:?}"
    );
    let second = worker
        .dispatch(
            "prompt_and_wait",
            &json!({ "activeSessionId": "note-session", "message": "again" }),
        )
        .await;
    assert!(second.success, "the second turn failed: {second:?}");
    let state = worker.dispatch("get_state", &json!({})).await;
    let summary = state.data.unwrap_or(Value::Null);
    assert!(
        summary.get("progressNote").is_none(),
        "the run boundary cleared the note: {summary:?}"
    );
}

/// Every `get_state` summary now carries the owed background-completion
/// count.
///
/// This is a deliberate wire-shape change: the field was absent from
/// `get_state`, and an ordinary child's settle watcher could not see a
/// detached cell or a queued completion, so the child settled
/// done/no-reply while the work was still landing. The count rides every
/// read. The zero case is pinned too, so dropping the insertion fails here.
#[allow(clippy::await_holding_lock)] // faux registry is process-global for this worker flow
#[tokio::test]
async fn get_state_reports_owed_background_completions_on_every_read() {
    let _faux = crate::agent_engine::tests::FAUX_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = std::env::temp_dir().join(format!(
        "pa-worker-background-jobs-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let worker = std::sync::Arc::new(Worker::new(
        WorkerConfig {
            socket_path: dir.join("worker.sock"),
            supervisor_socket_path: std::path::PathBuf::new(),
            token: "token".to_string(),
            worker_instance_id: String::new(),
            active_session_id: "background-jobs".to_string(),
            agent_dir: dir.join("agent"),
            recovery_journal_path: dir.join("recovery.jsonl"),
            telemetry_disabled: None,
            script: Some(json!({ "engine": "faux", "responses": ["ready"] })),
        },
        None,
    ));
    let created = worker
        .dispatch("create", &json!({ "noSession": true, "cwd": "/tmp" }))
        .await;
    assert!(created.success, "create failed: {created:?}");
    worker.core.lock().unwrap().steering.push_back(QueuedItem {
        message: "cell completion".to_string(),
        priority: QueuePriority::Background,
        preview: None,
        custom_message: Some(json!({
            "customType": pa_types::inbox_notice::INBOX_NOTICE_CUSTOM_TYPE,
            "details": {
                "class": pa_types::inbox_notice::INBOX_NOTICE_CLASS_ARRIVAL,
                "coversCellDone": true,
            },
        })),
        agent_message: None,
        queue_key: None,
        admission_id: None,
        images: Vec::new(),
        done: None,
        queue_visible: false,
        policy: TurnPolicy::Injected,
        forced_batch: false,
    });

    let ordinary = worker.dispatch("get_state", &json!({})).await;
    assert!(ordinary.success, "get_state failed: {ordinary:?}");
    assert_eq!(
        ordinary.data.as_ref().unwrap_or(&Value::Null)["pendingBackgroundCompletions"],
        json!(1),
        "ordinary summaries carry the queued cell completion"
    );
    // The factory task observation opts in to the wider aggregate; ordinary
    // summaries do not carry it.
    assert!(
        ordinary
            .data
            .as_ref()
            .unwrap_or(&Value::Null)
            .get("outstandingBackgroundJobs")
            .is_none(),
        "only the factory task observation reports outstanding jobs"
    );
    let observed = worker
        .dispatch("get_state", &json!({ "taskObservation": "factory" }))
        .await;
    assert_eq!(
        observed.data.as_ref().unwrap_or(&Value::Null)["outstandingBackgroundJobs"],
        json!(1),
        "the opt-in reports the pending completion delivery"
    );
    // The handler reads the summary and the count under one core guard; the
    // locked variant must not re-lock it (that would deadlock here).
    let core = worker.core.lock().unwrap();
    assert_eq!(worker.outstanding_background_jobs_locked(&core), 1);
    drop(core);
    // The zero case: the field is present with 0, so a dropped insertion
    // fails this assertion instead of silently returning the old shape.
    worker.core.lock().unwrap().steering.clear();
    let idle = worker.dispatch("get_state", &json!({})).await;
    assert_eq!(
        idle.data.as_ref().unwrap_or(&Value::Null)["pendingBackgroundCompletions"],
        json!(0),
        "the field is always present, zero included"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn session_summary_reports_has_registered_cron_job_from_active_scheduled_jobs() {
    let dir = tempfile::tempdir().unwrap();
    let session_path = dir.path().join("child-session.jsonl");
    let cwd_str = dir.path().to_string_lossy().into_owned();
    let mut store = crate::session_store::SessionFile::create(&cwd_str, None, 1);
    store.path = session_path.clone();
    let session_id = store.session_id().to_string();
    let artifact_dir =
        crate::scheduled_jobs::session_artifact_dir(&store.path, &session_id).unwrap();
    std::fs::create_dir_all(&artifact_dir).unwrap();
    let core = SessionCore::test_core(Some(store), cwd_str.clone());

    assert_eq!(
        session_summary(&core, inputs()).has_registered_cron_job,
        Some(false)
    );

    let cron_store = pa_core::cron::store::AgentCronJobStore::for_session_artifacts();
    cron_store.register_session_artifact(&session_id, &artifact_dir);
    let created = cron_store
        .create(&pa_core::cron::store::CreateAgentCronJobInput {
            source: Some("rlm_heartbeat".to_string()),
            runtime_kind: Some("rlm_child".to_string()),
            delivery_mode: Some(pa_core::cron::DeliveryMode::FollowUp),
            active_session_id: core.active_session_id.clone(),
            session_id: session_id.clone(),
            session_file: session_path.to_string_lossy().into_owned(),
            cwd: cwd_str,
            label: Some("check-in".to_string()),
            prompt: "ping".to_string(),
            schedule_text: "every 5m".to_string(),
            now: Some(1_700_000_000_000),
        })
        .unwrap();
    assert_eq!(
        session_summary(&core, inputs()).has_registered_cron_job,
        Some(true)
    );

    cron_store
        .update_rlm_heartbeat(
            &session_id,
            &created.id,
            &pa_core::cron::store::RlmHeartbeatUpdate {
                status: Some(pa_core::cron::store::RlmHeartbeatStatusUpdate::Pause),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(
        session_summary(&core, inputs()).has_registered_cron_job,
        Some(false)
    );
}
