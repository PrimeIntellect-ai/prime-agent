use super::*;
use crate::protocol::{response_failure, response_success};
use pa_core::session_engine::rlm_host::RlmSpawnKind;
use pa_core::session_engine::semantic_edges::{
    ChildCancelledReason, SemanticEdgeIdentity, SemanticEdgeLedgerEvent, SemanticEdgeRecorder,
};
use pa_types::platform::transport::bind_transport;
use pa_types::session::AgentMessage;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

mod collect_release;

/// How the fake supervisor answers a child `kill`.
enum FakeKill {
    Success,
    /// The kill succeeds, but only after `ms` (the delete race window: the
    /// watcher wakes and tries to settle while the kill is in flight).
    SuccessAfterMs(u64),
    /// The child session is gone (the route failure a supervisor answers for a non-resident child).
    UnknownSession,
    /// The kill fails for a real reason (a stuck worker).
    Failure,
    /// The kill fails for a real reason, but only after `ms` (the delete
    /// race window with a refused kill: the watcher wakes and settles while
    /// the kill is still pending).
    FailureAfterMs(u64),
}

/// How the fake answers the child link: healthy, a failing `prompt`,
/// or a failing `get_state` (unreachable).
#[derive(Clone, Copy)]
enum FakeChild {
    Healthy,
    PromptFails,
    Unreachable,
    /// The first `get_last_assistant_text` reads no text (the settle raced
    /// the worker's answer hand-off); later reads answer it.
    TextLate,
    /// The worker leaves right after the settle answer is captured:
    /// every later child read fails.
    LeavesAfterSettle,
    /// The worker leaves after its final turn, before the settle's answer
    /// capture: the capture fails and only the durable file holds the answer.
    LeavesBeforeAnswerCapture,
    /// Unreachable; the watcher's give-up poll parks until the test
    /// lands a reader's verdict.
    UnreachableUntilVerdict,
    /// Every model call of the task run fails (#3366): the admitted
    /// prompt's run leaves a failed assistant row and the retry
    /// episode's failed outcome row in the child's session file.
    FinalTurnFails,
}

/// A scripted JSONL supervisor for the watcher tests: creates one child
/// session, reports it idle with a final answer, and captures the
/// `follow_up` commands routed to the parent (the terminal-notice
/// deliveries). `idle_delay_ms` paces `wait_for_idle` so a test can act
/// while the child is still "running". `child` scripts the child link
/// (`FakeChild`).
/// The fake supervisor's scripted answers: the kill and child behaviors
/// plus the pushed worker roster `list_agent_peers` serves.
struct FakeSupervisorScript {
    kill: FakeKill,
    child: FakeChild,
    child_subagents: Arc<FakeChildSubagents>,
    peers: Arc<std::sync::Mutex<Vec<Value>>>,
}

async fn spawn_fake_supervisor(
    socket: std::path::PathBuf,
    follow_up_tx: mpsc::UnboundedSender<Value>,
    idle_delay_ms: u64,
    kill_tx: mpsc::UnboundedSender<Value>,
    script: FakeSupervisorScript,
) {
    let FakeSupervisorScript {
        kill: kill_behavior,
        child,
        child_subagents,
        peers,
    } = script;
    let kill_behavior = std::sync::Arc::new(kill_behavior);
    // Per-fake child session file: a fixed path would let a leftover file
    // from another test (or run) carry the prompt text, flip the
    // prompt-retry arbitration to `landed`, and turn an expected failure
    // row into a no-reply notice.
    let child_session_file = std::sync::Arc::new(
        std::env::temp_dir()
            .join(format!(
                "pa-rlm-watch-child-{}.jsonl",
                uuid::Uuid::new_v4().simple()
            ))
            .to_string_lossy()
            .to_string(),
    );
    let listener = bind_transport(&socket).await.unwrap();
    tokio::spawn(async move {
        // Shared across link connections: a left worker fails every child
        // read on whichever connection carries it.
        let gone = Arc::new(AtomicBool::new(false));
        // Shared across link connections: the give-up gate counts the
        // child's state reads on whichever connection carries them.
        let state_reads = Arc::new(AtomicU32::new(0));
        loop {
            let Ok(stream) = listener.accept().await else {
                return;
            };
            let follow_up_tx = follow_up_tx.clone();
            let kill_tx = kill_tx.clone();
            let kill_behavior = std::sync::Arc::clone(&kill_behavior);
            let gone = Arc::clone(&gone);
            let state_reads = Arc::clone(&state_reads);
            let child_session_file = std::sync::Arc::clone(&child_session_file);
            let child_subagents = Arc::clone(&child_subagents);
            let peers = Arc::clone(&peers);
            tokio::spawn(async move {
                let (reader, mut writer) = stream.split();
                let mut reader = BufReader::new(reader);
                writer
                    .write_all(
                        b"{\"type\":\"daemon_hello\",\"protocol\":{\"name\":\"prime-agent.daemon\",\"version\":7}}\n",
                    )
                    .await
                    .unwrap();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap() == 0 {
                        return;
                    }
                    let value: Value = serde_json::from_str(line.trim()).unwrap();
                    let id = value["id"].as_str().unwrap_or_default().to_string();
                    let command = value["command"].clone();
                    let command_type: &str = command["type"].as_str().unwrap_or_default();
                    if command_type == "get_state" {
                        if let Some(gate) = child_subagents
                            .state_gate
                            .as_ref()
                            .filter(|gate| gate.armed.swap(false, Ordering::SeqCst))
                        {
                            gate.copied.notify_one();
                            gate.release.notified().await;
                        }
                    }
                    let response = match command_type {
                        _ if matches!(
                            (child, command_type),
                            (FakeChild::PromptFails, "prompt")
                                | (
                                    FakeChild::Unreachable | FakeChild::UnreachableUntilVerdict,
                                    "get_state",
                                )
                        ) =>
                        {
                            // Two get_state reads per watcher pass for the
                            // parked variant (the refresh read, then the
                            // liveness poll): the last one is the give-up
                            // poll. Only that variant counts, so a plain
                            // unreachable child keeps its instant refusal.
                            if matches!(child, FakeChild::UnreachableUntilVerdict)
                                && state_reads.fetch_add(1, Ordering::SeqCst) + 1
                                    == 2 * WATCH_MAX_UNREACHABLE_POLLS
                            {
                                GIVE_UP_POLL.notify_one();
                                VERDICT_LANDED.notified().await;
                            }
                            response_failure(
                                Some(&id),
                                command_type,
                                "refused by the fake supervisor",
                                None,
                            )
                        }
                        "get_state" | "wait_for_idle" if gone.load(Ordering::SeqCst) => {
                            response_failure(
                                Some(&id),
                                command_type,
                                "Unknown active session: child-live",
                                None,
                            )
                        }
                        "create" => response_success(
                            Some(&id),
                            command_type,
                            Some(json!({
                                "activeSessionId": "child-live",
                                "sessionId": "child-file",
                                "sessionFile": *child_session_file,
                                "sessionName": "f20-worker",
                            })),
                        ),
                        "prompt" => {
                            if matches!(child, FakeChild::FinalTurnFails) {
                                use super::lifecycle::exit_capture_tests::{
                                    assistant_row_ending, retry_outcome_row,
                                };
                                let failed_call = assistant_row_ending(
                                    "",
                                    pa_types::ai::StopReason::Error,
                                    Some("429 Provider returned error"),
                                );
                                std::fs::write(
                                    &*child_session_file,
                                    format!("{failed_call}\n{}\n", retry_outcome_row(false)),
                                )
                                .unwrap();
                            }
                            if matches!(child, FakeChild::LeavesBeforeAnswerCapture) {
                                use super::lifecycle::exit_capture_tests::assistant_row_ending;
                                let answer = assistant_row_ending(
                                    "the child final answer",
                                    pa_types::ai::StopReason::Stop,
                                    None,
                                );
                                std::fs::write(&*child_session_file, format!("{answer}\n"))
                                    .unwrap();
                            }
                            if let Some(gate) = child_subagents
                                .prompt_gate
                                .as_ref()
                                .filter(|gate| gate.armed.swap(false, Ordering::SeqCst))
                            {
                                gate.copied.notify_one();
                                gate.release.notified().await;
                            }
                            response_success(Some(&id), command_type, None)
                        }
                        "wait_for_idle" => {
                            child_subagents
                                .wait_for_idle_requests
                                .fetch_add(1, Ordering::SeqCst);
                            tokio::time::sleep(std::time::Duration::from_millis(idle_delay_ms))
                                .await;
                            // The quiescence arm also waits out the
                            // child's own running subagents.
                            if command["waitForRlmQuiescence"] == true {
                                child_subagents
                                    .quiescent_waits
                                    .fetch_add(1, Ordering::SeqCst);
                                while child_subagents.running.load(Ordering::SeqCst) {
                                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                                }
                            }
                            response_success(Some(&id), command_type, None)
                        }
                        "get_state" => {
                            let mut state = child_subagents.scripted_states.lock().unwrap().pop_front().or_else(|| child_subagents.live_state.lock().unwrap().clone()).unwrap_or_else(|| {
                                json!({
                                    "isStreaming": false,
                                    "hasRunningSubagents": child_subagents.running.load(Ordering::SeqCst),
                                    "sessionActions": { "queuedCount": 0 },
                                    "progressNote": "halfway through the task",
                                    "toolUseCount": 3,
                                })
                            });
                            if command.get("taskObservation").and_then(Value::as_str)
                                == Some("factory")
                            {
                                if let Some(object) = state.as_object_mut() {
                                    object.insert(
                                        "outstandingBackgroundJobs".to_string(),
                                        json!(child_subagents
                                            .background_jobs
                                            .load(Ordering::SeqCst)),
                                    );
                                }
                            }
                            response_success(Some(&id), command_type, Some(state))
                        }
                        "list_agent_peers" => {
                            let snapshot = peers.lock().unwrap().clone();
                            if let Some(gate) = child_subagents
                                .peer_gate
                                .as_ref()
                                .filter(|gate| gate.armed.swap(false, Ordering::SeqCst))
                            {
                                gate.copied.notify_one();
                                gate.release.notified().await;
                            }
                            response_success(
                                Some(&id),
                                command_type,
                                Some(json!({ "peers": snapshot })),
                            )
                        }
                        "get_last_assistant_text"
                            if matches!(child, FakeChild::LeavesBeforeAnswerCapture) =>
                        {
                            gone.store(true, Ordering::SeqCst);
                            response_failure(
                                Some(&id),
                                command_type,
                                "Unknown active session: child-live",
                                None,
                            )
                        }
                        "get_last_assistant_text" => {
                            // The settle capture: with the knob set, the
                            // worker leaves right after its final answer.
                            if matches!(child, FakeChild::LeavesAfterSettle) {
                                gone.store(true, Ordering::SeqCst);
                            }
                            // Every answer read counts; the late-text
                            // variant's FIRST read races the worker's
                            // answer hand-off and reads no text (a None
                            // capture), later reads answer.
                            let reads = child_subagents.answer_reads.fetch_add(1, Ordering::SeqCst);
                            if matches!(child, FakeChild::TextLate) && reads == 0 {
                                response_success(Some(&id), command_type, Some(json!({})))
                            } else {
                                response_success(
                                    Some(&id),
                                    command_type,
                                    Some(json!({ "text": "the child final answer" })),
                                )
                            }
                        }
                        "abort" => {
                            if child_subagents.abort_fails.load(Ordering::SeqCst) {
                                response_failure(
                                    Some(&id),
                                    command_type,
                                    "abort refused by the fake supervisor",
                                    None,
                                )
                            } else {
                                response_success(Some(&id), command_type, None)
                            }
                        }
                        "kill" => {
                            let _ = kill_tx.send(command.clone());
                            if let Some(gate) = &child_subagents.kill_gate {
                                gate.release.notified().await;
                            }
                            match *kill_behavior {
                                FakeKill::Success => {
                                    response_success(Some(&id), command_type, None)
                                }
                                FakeKill::SuccessAfterMs(ms) => {
                                    tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
                                    response_success(Some(&id), command_type, None)
                                }
                                FakeKill::UnknownSession => response_failure(
                                    Some(&id),
                                    command_type,
                                    "Unknown active session: child-live",
                                    None,
                                ),
                                FakeKill::Failure | FakeKill::FailureAfterMs(_) => {
                                    if let FakeKill::FailureAfterMs(ms) = *kill_behavior {
                                        tokio::time::sleep(std::time::Duration::from_millis(ms))
                                            .await;
                                    }
                                    response_failure(
                                        Some(&id),
                                        command_type,
                                        "kill refused by the fake supervisor",
                                        None,
                                    )
                                }
                            }
                        }
                        "follow_up" => {
                            let _ = follow_up_tx.send(command.clone());
                            response_success(
                                Some(&id),
                                command_type,
                                Some(json!({ "queued": true })),
                            )
                        }
                        other => response_failure(Some(&id), other, "unexpected command", None),
                    };
                    let mut line = serde_json::to_string(&response).unwrap();
                    line.push('\n');
                    if writer.write_all(line.as_bytes()).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
}

async fn sessions_with_fake_supervisor(
    follow_up_tx: mpsc::UnboundedSender<Value>,
    idle_delay_ms: u64,
    kill_behavior: FakeKill,
    child: FakeChild,
) -> (SupervisorChildSessions, mpsc::UnboundedReceiver<Value>) {
    sessions_with_fake_child_subagents(
        follow_up_tx,
        idle_delay_ms,
        kill_behavior,
        child,
        Arc::new(FakeChildSubagents::default()),
    )
    .await
}

/// The fake child's own subagents: whether one still runs (the child
/// reports `hasRunningSubagents`, and a `waitForRlmQuiescence` idle wait
/// holds until it finishes), how many such waits started, and how many
/// `get_last_assistant_text` reads the child link answered (the
/// late-text variant scripts its first read empty off the count).
#[derive(Default)]
struct FakeChildSubagents {
    running: AtomicBool,
    quiescent_waits: std::sync::atomic::AtomicUsize,
    wait_for_idle_requests: AtomicU32,
    answer_reads: AtomicU32,
    background_jobs: AtomicU32,
    /// The fake answers `abort` with a real refusal (the cancel path's
    /// failed-abort lane).
    abort_fails: AtomicBool,
    live_state: std::sync::Mutex<Option<Value>>,
    /// One-shot `get_state` answers served in order before `live_state`.
    scripted_states: std::sync::Mutex<std::collections::VecDeque<Value>>,
    peer_gate: Option<Arc<FakePeerGate>>,
    /// Holds the task `prompt` in flight: the worker has not accepted it yet.
    prompt_gate: Option<Arc<FakePeerGate>>,
    /// Holds one `get_state` answer: the worker has not answered yet.
    state_gate: Option<Arc<FakePeerGate>>,
    /// Holds kill confirmation so tests control the retirement window.
    kill_gate: Option<Arc<FakePeerGate>>,
}

#[derive(Default)]
struct FakePeerGate {
    armed: AtomicBool,
    copied: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

/// [`sessions_with_fake_supervisor`] whose child reports its own running
/// subagents from `child_subagents` (a grandchild still running).
async fn sessions_with_fake_child_subagents(
    follow_up_tx: mpsc::UnboundedSender<Value>,
    idle_delay_ms: u64,
    kill_behavior: FakeKill,
    child: FakeChild,
    child_subagents: Arc<FakeChildSubagents>,
) -> (SupervisorChildSessions, mpsc::UnboundedReceiver<Value>) {
    let socket = std::env::temp_dir().join(format!(
        "pa-rlm-watch-{}.sock",
        uuid::Uuid::new_v4().simple()
    ));
    let (kill_tx, kill_rx) = mpsc::unbounded_channel();
    spawn_fake_supervisor(
        socket.clone(),
        follow_up_tx,
        idle_delay_ms,
        kill_tx,
        FakeSupervisorScript {
            kill: kill_behavior,
            child,
            child_subagents,
            peers: Arc::new(std::sync::Mutex::new(Vec::new())),
        },
    )
    .await;
    let link = Arc::new(crate::supervisor_link::SupervisorLink::new(socket));
    let sessions = SupervisorChildSessions::new(
        link,
        std::env::temp_dir(),
        "parent-live".to_string(),
        std::sync::Arc::new(crate::model_allowlist::ModelRefusalTelemetry::new(
            std::env::temp_dir(),
            /*telemetry_disabled*/ true,
        )),
        String::new(),
    );
    // A live parent carries its resolved model on the identity; the
    // spawn path resolves the child's model from it.
    sessions.set_identity(ParentIdentity {
        model: Some("mock/mock-1".to_string()),
        cwd: Some(std::env::temp_dir().to_string_lossy().to_string()),
        ..ParentIdentity::with_default_depth()
    });
    (sessions, kill_rx)
}

async fn spawn_child(sessions: &SupervisorChildSessions) -> RlmSpawnHandle {
    sessions
        .spawn(RlmSpawnRequest {
            prompt: "f20 child task".to_string(),
            name: Some("f20-worker".to_string()),
            model: None,
            thinking: None,
            cwd: None,
            kind: RlmSpawnKind::Subagent,
            spawned_by_request_id: None,
            factory: None,
        })
        .await
        .expect("spawn must succeed against the fake supervisor")
}

#[tokio::test]
async fn collect_reports_factory_task_work_separately_from_turn_settlement() {
    let (follow_up_tx, _follow_up_rx) = mpsc::unbounded_channel();
    let child_state = Arc::new(FakeChildSubagents::default());
    child_state.background_jobs.store(1, Ordering::SeqCst);
    let (sessions, _kill_rx) = sessions_with_fake_child_subagents(
        follow_up_tx,
        0,
        FakeKill::Success,
        FakeChild::Healthy,
        Arc::clone(&child_state),
    )
    .await;
    let handle = sessions
        .spawn(RlmSpawnRequest {
            prompt: "f20 child task".to_string(),
            name: Some("f20-worker".to_string()),
            model: None,
            thinking: None,
            kind: RlmSpawnKind::Subagent,
            cwd: None,
            spawned_by_request_id: None,
            factory: Some(pa_core::session_engine::rlm_host::RlmFactoryTag {
                run_id: "run".to_string(),
                spec_id: "spec".to_string(),
                state_id: "state".to_string(),
                contract: None,
            }),
        })
        .await
        .expect("spawn must succeed against the fake supervisor");

    let busy = sessions
        .collect(vec![handle.rlm_child_id.clone()], 10_000, false)
        .await
        .expect("collect the still-busy factory task");
    assert!(
        busy[0].settled,
        "the assistant turn remains terminal: {busy:?}"
    );
    assert_eq!(busy[0].factory_task_busy, Some(true));

    child_state.background_jobs.store(0, Ordering::SeqCst);
    let settled = sessions
        .collect(vec![handle.rlm_child_id.clone()], 10_000, false)
        .await
        .expect("collect after background completion delivery");
    assert!(
        settled[0].settled,
        "the child turn stays settled: {settled:?}"
    );
    assert_eq!(settled[0].factory_task_busy, Some(false));

    // The completion notice's follow-up turn still works in the checkout.
    *child_state.live_state.lock().unwrap() =
        Some(json!({ "isStreaming": true, "sessionActions": { "queuedCount": 0 } }));
    let follow_up = sessions
        .collect(vec![handle.rlm_child_id], 10_000, false)
        .await
        .expect("collect during the follow-up turn");
    assert!(follow_up[0].settled, "the run never reopens: {follow_up:?}");
    assert_eq!(follow_up[0].factory_task_busy, Some(true));
}

/// A refresh whose direct read was idle but whose settle re-check sees the
/// child busy again records the factory task as busy, never the stale idle.
#[tokio::test]
async fn an_idle_read_that_the_recheck_sees_busy_records_factory_task_busy() {
    let (follow_up_tx, _follow_up_rx) = mpsc::unbounded_channel();
    let child_state = Arc::new(FakeChildSubagents::default());
    // A parked idle wait keeps the settle watcher out of the scripted reads.
    let (sessions, _kill_rx) = sessions_with_fake_child_subagents(
        follow_up_tx,
        10_000,
        FakeKill::Success,
        FakeChild::Healthy,
        Arc::clone(&child_state),
    )
    .await;
    sessions
        .spawn(RlmSpawnRequest {
            prompt: "f20 child task".to_string(),
            name: Some("f20-worker".to_string()),
            model: None,
            thinking: None,
            kind: RlmSpawnKind::Subagent,
            cwd: None,
            spawned_by_request_id: None,
            factory: Some(pa_core::session_engine::rlm_host::RlmFactoryTag {
                run_id: "run".to_string(),
                spec_id: "spec".to_string(),
                state_id: "state".to_string(),
                contract: None,
            }),
        })
        .await
        .expect("spawn must succeed against the fake supervisor");
    let record = Arc::clone(&sessions.inner.children.lock().await[0]);
    assert!(
        super::host::wait_for_prompt_state(
            &record,
            super::host::PromptWait::Admission,
            Some(Instant::now() + Duration::from_secs(10)),
        )
        .await,
        "the spawned task prompt must be admitted"
    );
    child_state.scripted_states.lock().unwrap().extend([
        json!({ "isStreaming": false, "sessionActions": { "queuedCount": 0 } }),
        json!({ "isStreaming": true, "sessionActions": { "queuedCount": 0 } }),
    ]);

    assert!(
        sessions.inner.refresh_record(&record).await,
        "the re-check saw it busy"
    );
    assert_eq!(record.lock().await.factory_task_busy, Some(true));
}

/// The task-activity write is part of the direct read: while one refresh
/// holds the record for it, the next refresh cannot start its worker round
/// trip. The unreachable arm proves a failed read also records its
/// unverified `None` inside the direct-observation lock.
#[tokio::test]
async fn factory_task_activity_is_written_inside_the_direct_observation() {
    let (follow_up_tx, _follow_up_rx) = mpsc::unbounded_channel();
    let gate = Arc::new(FakePeerGate::default());
    let child_state = Arc::new(FakeChildSubagents {
        state_gate: Some(Arc::clone(&gate)),
        ..FakeChildSubagents::default()
    });
    // A parked idle wait keeps the settle watcher out of the gate.
    let (sessions, _kill_rx) = sessions_with_fake_child_subagents(
        follow_up_tx,
        10_000,
        FakeKill::Success,
        FakeChild::Unreachable,
        child_state,
    )
    .await;
    let handle = sessions
        .spawn(RlmSpawnRequest {
            prompt: "f20 child task".to_string(),
            name: Some("f20-worker".to_string()),
            model: None,
            thinking: None,
            kind: RlmSpawnKind::Subagent,
            cwd: None,
            spawned_by_request_id: None,
            factory: Some(pa_core::session_engine::rlm_host::RlmFactoryTag {
                run_id: "run".to_string(),
                spec_id: "spec".to_string(),
                state_id: "state".to_string(),
                contract: None,
            }),
        })
        .await
        .expect("spawn must succeed against the fake supervisor");
    let record = Arc::clone(&sessions.inner.children.lock().await[0]);
    let direct_observation = Arc::clone(&record.lock().await.direct_observation);
    assert!(
        super::host::wait_for_prompt_state(
            &record,
            super::host::PromptWait::Admission,
            Some(Instant::now() + Duration::from_secs(10)),
        )
        .await,
        "the spawned task prompt must be admitted"
    );
    record.lock().await.factory_task_busy = Some(true);

    gate.armed.store(true, Ordering::SeqCst);
    let collect = {
        let sessions = sessions.clone();
        let child_id = handle.rlm_child_id.clone();
        tokio::spawn(async move { sessions.collect(vec![child_id], 0, false).await })
    };
    gate.copied.notified().await;
    // Hold the record so the refresh parks on its task-activity write while
    // still holding the direct observation.
    let record_guard = record.lock().await;
    gate.release.notify_one();
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(
        direct_observation.try_lock().is_err(),
        "the task-activity write must finish before the direct observation releases"
    );
    drop(record_guard);
    let results = collect
        .await
        .expect("collect task")
        .expect("collect the unreachable child");
    assert_eq!(results[0].factory_task_busy, None);
    assert_eq!(record.lock().await.factory_task_busy, None);
}

#[tokio::test]
async fn ordinary_child_collection_ignores_factory_task_observation() {
    let (follow_up_tx, _follow_up_rx) = mpsc::unbounded_channel();
    let child_state = Arc::new(FakeChildSubagents::default());
    child_state.background_jobs.store(1, Ordering::SeqCst);
    let (sessions, _kill_rx) = sessions_with_fake_child_subagents(
        follow_up_tx,
        0,
        FakeKill::Success,
        FakeChild::Healthy,
        child_state,
    )
    .await;
    let handle = spawn_child(&sessions).await;

    let results = sessions
        .collect(vec![handle.rlm_child_id], 10_000, false)
        .await
        .expect("collect ordinary child");
    assert!(
        results[0].settled,
        "ordinary child turn semantics stay unchanged: {results:?}"
    );
    assert_eq!(results[0].factory_task_busy, None);
}

#[tokio::test]
async fn a_deleted_factory_child_confirms_task_quiescence() {
    let (follow_up_tx, _follow_up_rx) = mpsc::unbounded_channel();
    let (sessions, _kill_rx) =
        sessions_with_fake_supervisor(follow_up_tx, 0, FakeKill::Success, FakeChild::Healthy).await;
    let handle = sessions
        .spawn(RlmSpawnRequest {
            prompt: "f20 child task".to_string(),
            name: Some("f20-worker".to_string()),
            model: None,
            thinking: None,
            kind: RlmSpawnKind::Subagent,
            cwd: None,
            spawned_by_request_id: None,
            factory: Some(pa_core::session_engine::rlm_host::RlmFactoryTag {
                run_id: "run".to_string(),
                spec_id: "spec".to_string(),
                state_id: "state".to_string(),
                contract: None,
            }),
        })
        .await
        .expect("spawn factory child");

    sessions
        .delete_subagent(handle.rlm_child_id.clone())
        .await
        .expect("confirm factory actor deletion");
    let results = sessions
        .collect(vec![handle.rlm_child_id], 0, false)
        .await
        .expect("collect factory deletion receipt");
    assert_eq!(results[0].status, "cancelled");
    assert_eq!(results[0].factory_task_busy, Some(false));
}

#[tokio::test]
async fn a_factory_child_settles_without_a_parent_notice() {
    let (follow_up_tx, mut follow_up_rx) = mpsc::unbounded_channel();
    let (sessions, _kill_rx) =
        sessions_with_fake_supervisor(follow_up_tx, 0, FakeKill::Success, FakeChild::Healthy).await;
    sessions
        .spawn(RlmSpawnRequest {
            prompt: "f20 child task".to_string(),
            name: Some("f20-worker".to_string()),
            model: None,
            thinking: None,
            kind: RlmSpawnKind::Subagent,
            cwd: None,
            spawned_by_request_id: None,
            factory: Some(pa_core::session_engine::rlm_host::RlmFactoryTag {
                run_id: "run".to_string(),
                spec_id: "spec".to_string(),
                state_id: "state".to_string(),
                contract: None,
            }),
        })
        .await
        .expect("spawn must succeed against the fake supervisor");
    sessions.notify_turn_done();

    // The factory's own signal still reports the settle.
    let results = sessions
        .collect(Vec::new(), 10_000, false)
        .await
        .expect("collect");
    assert_eq!(results[0].status, "done");
    let notice =
        tokio::time::timeout(std::time::Duration::from_millis(500), follow_up_rx.recv()).await;
    assert!(
        notice.is_err(),
        "a factory child must not notify the parent: {notice:?}"
    );
}

/// [`sessions_with_fake_supervisor`] whose fake answers `list_agent_peers`
/// from `peers`: the supervisor's pushed worker roster that the live roster
/// read joins each child row onto.
async fn sessions_with_roster_peers(
    peers: Arc<std::sync::Mutex<Vec<Value>>>,
    idle_delay_ms: u64,
) -> (SupervisorChildSessions, mpsc::UnboundedReceiver<Value>) {
    let socket = std::env::temp_dir().join(format!(
        "pa-rlm-peers-{}.sock",
        uuid::Uuid::new_v4().simple()
    ));
    let (kill_tx, kill_rx) = mpsc::unbounded_channel();
    spawn_fake_supervisor(
        socket.clone(),
        mpsc::unbounded_channel().0,
        idle_delay_ms,
        kill_tx,
        FakeSupervisorScript {
            kill: FakeKill::Success,
            child: FakeChild::Healthy,
            child_subagents: Arc::new(FakeChildSubagents::default()),
            peers,
        },
    )
    .await;
    let link = Arc::new(crate::supervisor_link::SupervisorLink::new(socket));
    let sessions = SupervisorChildSessions::new(
        link,
        std::env::temp_dir(),
        "parent-live".to_string(),
        std::sync::Arc::new(crate::model_allowlist::ModelRefusalTelemetry::new(
            std::env::temp_dir(),
            /*telemetry_disabled*/ true,
        )),
        String::new(),
    );
    sessions.set_identity(ParentIdentity {
        model: Some("mock/mock-1".to_string()),
        cwd: Some(std::env::temp_dir().to_string_lossy().to_string()),
        ..ParentIdentity::with_default_depth()
    });
    (sessions, kill_rx)
}

#[tokio::test]
async fn roster_snapshot_does_not_wait_for_a_slow_child_worker() {
    let (follow_up_tx, _follow_up_rx) = mpsc::unbounded_channel();
    let (sessions, _kill_rx) =
        sessions_with_fake_supervisor(follow_up_tx, 1_000, FakeKill::Success, FakeChild::Healthy)
            .await;
    sessions
        .push_test_child(RlmChildIdentity {
            rlm_child_id: "child-id".to_string(),
            active_session_id: "child-live".to_string(),
            session_id: Some("child-file".to_string()),
            session_name: "slow-child".to_string(),
        })
        .await;
    let roster = tokio::time::timeout(Duration::from_millis(250), sessions.list_subagents())
        .await
        .expect("the roster read never waits on the slow child worker")
        .expect("roster snapshot");
    assert_eq!(roster.len(), 1);
    assert_eq!(roster[0].status, "running");
}

/// #4 A1/A2: a running child's row carries its latest accepted note and its
/// tool-call count within one roster read — the supervisor's pushed worker
/// roster joined onto the registry row (the watcher's 60s slice is too
/// coarse to be the source; TS bumps the child's counter per
/// `tool_execution_start` and omits a zero count).
#[tokio::test]
async fn a_running_childs_roster_row_carries_its_live_note_and_tool_count() {
    let peers = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (sessions, _kill_rx) = sessions_with_roster_peers(peers.clone(), 5_000).await;
    let handle = spawn_child(&sessions).await;
    *peers.lock().unwrap() = vec![json!({
        "activeSessionId": "child-live",
        "rlmChildId": handle.rlm_child_id.clone(),
        "progressNote": "halfway through the task",
        "toolUseCount": 3,
    })];
    let roster = sessions.list_subagents().await.expect("child roster");
    assert_eq!(roster[0].status, "running");
    assert_eq!(
        roster[0].progress_note.as_deref(),
        Some("halfway through the task"),
        "the row joins the pushed roster's live note: {roster:?}"
    );
    assert_eq!(
        roster[0].tool_use_count,
        Some(3),
        "the row joins the pushed roster's live count: {roster:?}"
    );
}

/// #4: `collect` rows carry the same count: the refresh's `get_state`
/// round trip (already in flight for the busy verdict) observes the child's
/// live summary onto the record.
#[tokio::test]
async fn a_collect_row_counts_the_childs_tool_calls() {
    let peers = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (sessions, _kill_rx) = sessions_with_roster_peers(peers, 5_000).await;
    sessions
        .push_test_child(RlmChildIdentity {
            rlm_child_id: "sub-collect".to_string(),
            active_session_id: "child-live".to_string(),
            session_id: Some("child-file".to_string()),
            session_name: "counted-child".to_string(),
        })
        .await;
    let results = sessions
        .collect(Vec::new(), 0, false)
        .await
        .expect("collect");
    assert_eq!(results[0].status, "done");
    assert_eq!(
        results[0].tool_uses,
        Some(3),
        "the collect row reads the observed count: {results:?}"
    );
}

/// The collect row carries the child's own usage fold (the live summary's
/// `usage` object): token counts and cost land on the envelope, and a
/// summary without usage keeps them absent.
#[tokio::test]
async fn a_collect_row_carries_the_childs_usage_telemetry() {
    let (follow_up_tx, _follow_up_rx) = mpsc::unbounded_channel();
    let child_state = Arc::new(FakeChildSubagents::default());
    *child_state.live_state.lock().unwrap() = Some(json!({
        "isStreaming": false,
        "hasRunningSubagents": false,
        "sessionActions": { "queuedCount": 0 },
        "toolUseCount": 4,
        "usage": { "inputTokens": 1_200, "outputTokens": 340, "cost": 0.42 },
    }));
    let (sessions, _kill_rx) = sessions_with_fake_child_subagents(
        follow_up_tx,
        0,
        FakeKill::Success,
        FakeChild::Healthy,
        child_state,
    )
    .await;
    sessions
        .push_test_child(RlmChildIdentity {
            rlm_child_id: "sub-usage".to_string(),
            active_session_id: "child-live".to_string(),
            session_id: Some("child-file".to_string()),
            session_name: "spending-child".to_string(),
        })
        .await;
    let results = sessions
        .collect(Vec::new(), 0, false)
        .await
        .expect("collect");
    assert_eq!(results[0].tool_uses, Some(4));
    assert_eq!(results[0].input_tokens, Some(1_200));
    assert_eq!(results[0].output_tokens, Some(340));
    assert_eq!(results[0].cost_usd, Some(0.42));
    // No parent session file roots a board here, so the contribution
    // count stays absent.
    assert_eq!(results[0].board_posts, None);
}

/// The collect row counts the child's swarm-board contributions (its posts
/// plus votes) off the tree's board file, read once per collect call, and
/// stays absent while the tree has no board.
#[tokio::test]
async fn a_collect_row_counts_the_childs_board_contributions() {
    let peers = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (sessions, _kill_rx) = sessions_with_roster_peers(peers, 5_000).await;
    // A durable parent session file roots the tree the board lives in.
    let dir = tempfile::TempDir::new().unwrap();
    let sessions_root = dir.path().join("agent").join("sessions");
    std::fs::create_dir_all(&sessions_root).unwrap();
    let mut parent =
        pa_core::session::manager::SessionManager::persisted(dir.path(), &sessions_root);
    parent.new_session(&pa_core::session::manager::NewSessionOptions::default());
    parent.flush_now().unwrap();
    let parent_file = parent.get_session_file().unwrap();
    sessions.set_identity(ParentIdentity {
        model: Some("mock/mock-1".to_string()),
        cwd: Some(std::env::temp_dir().to_string_lossy().to_string()),
        session_file: Some(parent_file.display().to_string()),
        ..ParentIdentity::with_default_depth()
    });
    sessions
        .push_test_child(RlmChildIdentity {
            rlm_child_id: "sub-board".to_string(),
            active_session_id: "child-live".to_string(),
            session_id: Some("child-file".to_string()),
            session_name: "board-child".to_string(),
        })
        .await;
    // Before any board exists the count stays absent.
    let results = sessions
        .collect(Vec::new(), 0, false)
        .await
        .expect("collect");
    assert_eq!(results[0].board_posts, None);

    let board = pa_core::session_engine::swarm_board::swarm_board_path(Some(parent_file))
        .expect("the parent file roots a board path");
    let author = |session_id: &str| pa_core::session_engine::swarm_board::BoardAuthor {
        name: Some(session_id.to_string()),
        session_id: session_id.to_string(),
    };
    pa_core::session_engine::swarm_board::board_post(
        &board,
        &author("child-file"),
        "ops",
        "first",
        None,
        None,
    )
    .unwrap();
    pa_core::session_engine::swarm_board::board_post(
        &board,
        &author("child-file"),
        "ops",
        "second",
        None,
        None,
    )
    .unwrap();
    pa_core::session_engine::swarm_board::board_post(
        &board,
        &author("another-session"),
        "ops",
        "not mine",
        None,
        None,
    )
    .unwrap();
    pa_core::session_engine::swarm_board::board_vote(
        &board,
        &author("child-file"),
        "p1",
        "yes",
        "",
    )
    .unwrap();

    let results = sessions
        .collect(Vec::new(), 0, false)
        .await
        .expect("collect");
    assert_eq!(
        results[0].board_posts,
        Some(3),
        "two posts plus one vote: {results:?}"
    );
}

/// An old list reply must not undo a newer direct child observation, even
/// when that direct read settled the child before the list reply arrived.
#[tokio::test]
async fn a_delayed_roster_reply_keeps_the_newer_settled_observation() {
    let dir = tempfile::TempDir::new().unwrap();
    let socket = dir.path().join("sup.sock");
    let gate = Arc::new(FakePeerGate::default());
    gate.armed.store(true, Ordering::SeqCst);
    let state = Arc::new(FakeChildSubagents {
        peer_gate: Some(Arc::clone(&gate)),
        ..FakeChildSubagents::default()
    });
    let peers = Arc::new(std::sync::Mutex::new(vec![json!({
        "activeSessionId": "child-live",
        "workerInstanceId": "instance-1",
        "rosterDeltaSequence": 3,
        "progressNote": "older note",
        "toolUseCount": 3,
    })]));
    *state.live_state.lock().unwrap() = Some(json!({
        "workerInstanceId": "instance-1",
        "rosterDeltaSequence": 4,
        "isStreaming": false,
        "progressNote": "newer note",
        "toolUseCount": 4,
    }));
    spawn_fake_supervisor(
        socket.clone(),
        mpsc::unbounded_channel().0,
        0,
        mpsc::unbounded_channel().0,
        FakeSupervisorScript {
            kill: FakeKill::Success,
            child: FakeChild::Healthy,
            child_subagents: state,
            peers: Arc::clone(&peers),
        },
    )
    .await;
    let sessions = SupervisorChildSessions::new(
        Arc::new(crate::supervisor_link::SupervisorLink::new(socket)),
        dir.path().to_path_buf(),
        "parent-live".to_string(),
        Arc::new(crate::model_allowlist::ModelRefusalTelemetry::new(
            dir.path().to_path_buf(),
            /*telemetry_disabled*/ true,
        )),
        String::new(),
    );
    sessions
        .push_test_child(RlmChildIdentity {
            rlm_child_id: "child-id".to_string(),
            active_session_id: "child-live".to_string(),
            session_id: Some("child-file".to_string()),
            session_name: "worker".to_string(),
        })
        .await;
    let listing = {
        let sessions = sessions.clone();
        tokio::spawn(async move { sessions.list_subagents().await.unwrap() })
    };
    gate.copied.notified().await;
    let collected = sessions.collect(Vec::new(), 0, false).await.unwrap();
    assert_eq!(collected[0].tool_uses, Some(4));
    gate.release.notify_one();
    let roster = listing.await.unwrap();
    assert_eq!(
        (roster[0].tool_use_count, roster[0].progress_note.as_deref()),
        (Some(4), Some("newer note")),
    );
    // Completed rows do not read peers again: the accepted observation
    // must survive even when no further direct refresh is requested.
    let roster = sessions.list_subagents().await.unwrap();
    assert_eq!(roster[0].tool_use_count, Some(4));
}

/// A later roster request may still read older pushed state. Sequence
/// wins over request order; a replacement worker may legitimately reset.
#[tokio::test]
async fn child_observations_order_worker_sequences_and_allow_recovery_resets() {
    let peers = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (sessions, _kill_rx) = sessions_with_roster_peers(peers, 0).await;
    sessions
        .push_test_child(RlmChildIdentity {
            rlm_child_id: "child-id".to_string(),
            active_session_id: "child-live".to_string(),
            session_id: Some("child-file".to_string()),
            session_name: "worker".to_string(),
        })
        .await;
    let record = sessions.inner.children.lock().await[0].clone();
    let direct_observation = Arc::clone(&record.lock().await.direct_observation);
    let direct = direct_observation.lock().await;
    sessions
        .inner
        .observe_live_state(
            &record,
            &json!({
                "workerInstanceId": "initial-roster",
                "rosterDeltaSequence": 99,
                "toolUseCount": 99,
            }),
            0,
            ChildObservationSource::Roster,
        )
        .await;
    assert!(record.lock().await.live_observation.is_none());
    drop(direct);
    for (request_order, instance, sequence, count, note, source, expected) in [
        (
            1,
            "i1",
            4,
            4,
            "new",
            ChildObservationSource::Direct,
            (Some(4), Some("new")),
        ),
        (
            2,
            "i1",
            3,
            3,
            "old",
            ChildObservationSource::Roster,
            (Some(4), Some("new")),
        ),
        (
            3,
            "i1",
            4,
            5,
            "pushed",
            ChildObservationSource::Roster,
            (Some(4), Some("new")),
        ),
        (
            4,
            "i1",
            4,
            4,
            "equal",
            ChildObservationSource::Direct,
            (Some(4), Some("equal")),
        ),
        (
            5,
            "i1",
            5,
            6,
            "advanced",
            ChildObservationSource::Roster,
            (Some(6), Some("advanced")),
        ),
        (
            6,
            "i2",
            0,
            1,
            "recovered",
            ChildObservationSource::Direct,
            (Some(1), Some("recovered")),
        ),
        (
            8,
            "i1",
            99,
            99,
            "retired",
            ChildObservationSource::Roster,
            (Some(1), Some("recovered")),
        ),
    ] {
        sessions
            .inner
            .observe_live_state(
                &record,
                &json!({
                    "workerInstanceId": instance,
                    "rosterDeltaSequence": sequence,
                    "toolUseCount": count,
                    "progressNote": note,
                }),
                request_order,
                source,
            )
            .await;
        let record = record.lock().await;
        assert_eq!(
            (record.tool_use_count, record.progress_note.as_deref()),
            expected,
        );
    }
    sessions
        .inner
        .observe_live_state(
            &record,
            &json!({ "workerInstanceId": "i3", "rosterDeltaSequence": 0 }),
            7,
            ChildObservationSource::Direct,
        )
        .await;
    let record = record.lock().await;
    assert_eq!(
        (record.tool_use_count, &record.progress_note),
        (None, &None)
    );
}

#[tokio::test]
async fn a_settled_child_without_a_reply_delivers_the_terminal_notice() {
    let (follow_up_tx, mut follow_up_rx) = mpsc::unbounded_channel();
    let (sessions, _kill_rx) =
        sessions_with_fake_supervisor(follow_up_tx, 0, FakeKill::Success, FakeChild::Healthy).await;
    let handle = spawn_child(&sessions).await;
    // The worker releases the detached prompt at its turn boundary.
    sessions.notify_turn_done();

    let follow_up = tokio::time::timeout(std::time::Duration::from_secs(10), follow_up_rx.recv())
        .await
        .expect("the watcher must deliver the notice")
        .expect("the follow_up channel stays open");
    assert_eq!(follow_up["type"], "follow_up");
    assert_eq!(follow_up["activeSessionId"], "parent-live");
    let custom = &follow_up["customMessage"];
    assert_eq!(custom["role"], "custom");
    assert_eq!(custom["customType"], "rlm_child_terminal_notice");
    assert!(
        follow_up["rlmNoticeNonce"].as_str().is_some(),
        "the notice carries the one-shot capability the parent's queue admission consumes"
    );
    assert_eq!(
        custom["content"],
        "[child-exited: no-reply child:f20-worker]\n\nLast assistant text: the child final answer"
    );
    assert_eq!(custom["details"]["childId"], handle.rlm_child_id);
    assert_eq!(custom["details"]["sessionName"], "f20-worker");
    // Exactly one notice lands: the watcher delivers once.
    let extra =
        tokio::time::timeout(std::time::Duration::from_millis(300), follow_up_rx.recv()).await;
    assert!(extra.is_err(), "no second notice may arrive");
}

/// A spawn admitted while the parent is idle (a background kernel task: a
/// factory run resumed or advanced between turns) has no turn to wait
/// for: the task prompt goes out at once and the run settles.
#[tokio::test]
async fn a_child_spawned_while_the_parent_is_idle_runs_without_a_turn_boundary() {
    let (follow_up_tx, mut follow_up_rx) = mpsc::unbounded_channel();
    let (sessions, _kill_rx) =
        sessions_with_fake_supervisor(follow_up_tx, 0, FakeKill::Success, FakeChild::Healthy).await;
    spawn_child(&sessions).await;

    let notice = tokio::time::timeout(Duration::from_secs(10), follow_up_rx.recv())
        .await
        .expect("an idle parent's child must not wait for a parent turn boundary")
        .expect("the follow_up channel stays open");
    assert_eq!(
        notice["customMessage"]["customType"],
        "rlm_child_terminal_notice"
    );
}

/// A spawn admitted mid-turn normally holds its task prompt until that parent
/// turn completes, unless a positive collect releases it first.
#[tokio::test]
async fn a_child_spawned_mid_turn_prompts_after_the_parent_turn_completes() {
    let (follow_up_tx, _follow_up_rx) = mpsc::unbounded_channel();
    let gate = Arc::new(FakePeerGate {
        armed: AtomicBool::new(true),
        ..FakePeerGate::default()
    });
    let (sessions, _kill_rx) = sessions_with_fake_child_subagents(
        follow_up_tx,
        0,
        FakeKill::Success,
        FakeChild::Healthy,
        Arc::new(FakeChildSubagents {
            prompt_gate: Some(Arc::clone(&gate)),
            ..FakeChildSubagents::default()
        }),
    )
    .await;
    sessions.notify_turn_started();
    spawn_child(&sessions).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(300), gate.copied.notified())
            .await
            .is_err(),
        "the task prompt must wait for the spawning turn"
    );

    sessions.notify_turn_done();
    tokio::time::timeout(Duration::from_secs(10), gate.copied.notified())
        .await
        .expect("the turn boundary releases the task prompt");
    gate.release.notify_one();
}

/// The recursion budget bounds subagents only: at a maxed-out depth (a
/// depth-2 leaf under the default max of 2) an ordinary spawn refuses
/// with the depth-limit error, while a refinement child (`refine_child`)
/// still admits — refinement is its parent's one-shot
/// refinement run, so refusing it at the limit would lock every depth-2
/// session out of `refine.run()` and the compaction-triggered
/// refinement. Red when the `!refine_child` skip is lost: the ordinary
/// half fails on the admit, the refine half fails on the refusal.
#[tokio::test]
async fn a_refine_child_spawns_past_the_recursion_limit_while_an_ordinary_child_refuses() {
    let (follow_up_tx, _follow_up_rx) = mpsc::unbounded_channel();
    let (sessions, _kill_rx) =
        sessions_with_fake_supervisor(follow_up_tx, 0, FakeKill::Success, FakeChild::Healthy).await;
    sessions.set_identity(ParentIdentity {
        rlm_depth: 2,
        model: Some("mock/mock-1".to_string()),
        cwd: Some(std::env::temp_dir().to_string_lossy().to_string()),
        ..ParentIdentity::with_default_depth()
    });
    // The ordinary spawn refuses at the limit.
    let error = sessions
        .spawn(RlmSpawnRequest {
            prompt: "depth-2 leaf task".to_string(),
            name: Some("d2-worker".to_string()),
            model: None,
            thinking: None,
            cwd: None,
            spawned_by_request_id: None,
            kind: RlmSpawnKind::Subagent,
            factory: None,
        })
        .await
        .expect_err("the ordinary spawn must refuse at the limit");
    assert!(
        error
            .to_string()
            .contains("RLM recursion depth limit reached"),
        "the refusal names the gate: {error}"
    );
    // The refinement child admits past the same limit and runs.
    let mut outcomes = refine_outcomes(&sessions);
    spawn_refine_child(&sessions).await;
    next_refine_outcome(&mut outcomes, Duration::from_secs(10)).await;
}

/// A refinement child spawns nothing — no subagent, decision child, or
/// refinement child: its children would be ordinary sessions that can
/// write the harness, so only the refinement's parent commits harness
/// edits. Red when any spawn kind admits under a refinement identity.
#[tokio::test]
async fn a_refinement_child_refuses_every_spawn() {
    let (follow_up_tx, _follow_up_rx) = mpsc::unbounded_channel();
    let (sessions, _kill_rx) =
        sessions_with_fake_supervisor(follow_up_tx, 0, FakeKill::Success, FakeChild::Healthy).await;
    sessions.set_identity(ParentIdentity {
        rlm_depth: 1,
        model: Some("mock/mock-1".to_string()),
        cwd: Some(std::env::temp_dir().to_string_lossy().to_string()),
        refine_child: true,
        ..ParentIdentity::with_default_depth()
    });
    for kind in [
        RlmSpawnKind::Subagent,
        RlmSpawnKind::Decision,
        RlmSpawnKind::Refine,
    ] {
        let error = sessions
            .spawn(RlmSpawnRequest {
                prompt: "a refinement child's spawn".to_string(),
                name: None,
                model: None,
                thinking: None,
                cwd: None,
                spawned_by_request_id: None,
                kind,
                factory: None,
            })
            .await
            .expect_err("a refinement child's spawn must refuse");
        assert!(
            error.to_string().contains("refinement child cannot spawn"),
            "the {kind:?} refusal names the gate: {error}"
        );
    }
    assert!(
        sessions.list_subagents().await.expect("roster").is_empty(),
        "nothing was admitted"
    );
}

/// The spawn-wait polarity, refinement half: a refinement child's prompt
/// waits for its parent's release, never a turn boundary — the parent
/// engine spawns it off-turn (`/refine` included), so a boundary would idle
/// the child for its whole budget. Red when the turn wait comes back (the refinement
/// child idles behind a boundary that never fires).
#[tokio::test]
async fn a_refine_childs_prompt_waits_for_its_release_not_the_turn_boundary() {
    let (follow_up_tx, _follow_up_rx) = mpsc::unbounded_channel();
    let (sessions, _kill_rx) =
        sessions_with_fake_supervisor(follow_up_tx, 0, FakeKill::Success, FakeChild::Healthy).await;
    sessions.notify_turn_started();
    let mut outcomes = refine_outcomes(&sessions);
    // No boundary ever fires: the release alone sends the prompt, and the
    // child's run ends.
    spawn_refine_child(&sessions).await;
    next_refine_outcome(&mut outcomes, Duration::from_secs(10)).await;
}

/// A refinement child's settle hands its final message to the refine
/// terminal hook as the proposal — never a terminal notice into the parent
/// conversation, even when the child messaged its parent — and the
/// registry retires the one-shot record on its own: the engine never polls
/// for it. Red when the notice still rides the follow-up route, when a
/// child that messaged its parent skips the hook, or when the retire is
/// dropped (the completed record lingers like an ordinary subagent's row).
#[tokio::test]
async fn a_refine_child_settle_reaches_the_refine_hook_and_retires_the_record() {
    let (follow_up_tx, mut follow_up_rx) = mpsc::unbounded_channel();
    let (sessions, _kill_rx) =
        sessions_with_fake_supervisor(follow_up_tx, 0, FakeKill::Success, FakeChild::Healthy).await;
    let mut outcomes = refine_outcomes(&sessions);
    let handle = spawn_refine_child(&sessions).await;
    sessions.mark_replied("child-live").await;
    let (rlm_child_id, outcome) = next_refine_outcome(&mut outcomes, Duration::from_secs(10)).await;
    assert_eq!(rlm_child_id, handle.rlm_child_id);
    assert_eq!(
        outcome,
        RefineChildOutcome::Answered("the child final answer".to_string()),
        "the finished run's final message is the proposal"
    );
    // The settle retired the record: the roster empties on its own.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let rows = sessions
            .list_subagents()
            .await
            .expect("the roster read succeeds");
        if rows.is_empty() {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the settled refinement child never retired; rows: {rows:?}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    assert!(
        follow_up_rx.try_recv().is_err(),
        "a refinement child's end never reaches the parent conversation"
    );
}

/// A refinement child whose worker dies mid-run (the unreachable give-up)
/// hands the failure to the refine terminal hook, never the failure row.
/// Red when `settle_failed` still delivers the generic child-failure notice.
#[tokio::test(start_paused = true)]
async fn an_unreachable_refine_child_hands_its_failure_to_the_refine_hook() {
    tokio::spawn(async {
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        loop {
            tick.tick().await;
        }
    });
    let (follow_up_tx, mut follow_up_rx) = mpsc::unbounded_channel();
    let (sessions, _kill_rx) =
        sessions_with_fake_supervisor(follow_up_tx, 0, FakeKill::Success, FakeChild::Unreachable)
            .await;
    let mut outcomes = refine_outcomes(&sessions);
    let handle = spawn_refine_child(&sessions).await;
    let (rlm_child_id, outcome) =
        next_refine_outcome(&mut outcomes, Duration::from_secs(3_600)).await;
    assert_eq!(rlm_child_id, handle.rlm_child_id);
    assert_eq!(
        outcome,
        RefineChildOutcome::Failed(Some("Child worker unreachable".to_string()))
    );
    assert!(
        follow_up_rx.try_recv().is_err(),
        "no child-failure notice reaches the parent conversation"
    );
}

/// A user cancel suppresses an ordinary child's terminal notice, but a
/// refinement child's cancel still reaches the refine terminal hook, so its
/// refinement fails instead of staying in flight. Red when the cancel path
/// skips the hook.
#[tokio::test]
async fn a_cancelled_refine_child_reaches_the_refine_hook() {
    let (follow_up_tx, mut follow_up_rx) = mpsc::unbounded_channel();
    let (sessions, _kill_rx) =
        sessions_with_fake_supervisor(follow_up_tx, 60_000, FakeKill::Success, FakeChild::Healthy)
            .await;
    let mut outcomes = refine_outcomes(&sessions);
    let handle = spawn_refine_child(&sessions).await;
    assert!(sessions.cancel_child_run(&handle.rlm_child_id).await);
    let (_, outcome) = next_refine_outcome(&mut outcomes, Duration::from_secs(10)).await;
    assert_eq!(
        outcome,
        RefineChildOutcome::Failed(Some("Cancelled by user".to_string()))
    );
    assert!(
        follow_up_rx.try_recv().is_err(),
        "no terminal notice reaches the parent conversation"
    );
}

/// A `collect` that lands while the task prompt is still in flight reads
/// the child's pre-prompt idle worker: the child is still running, never a
/// `done` settle with no answer (the factory settled its verifier before
/// the verifier's turn ran).
#[tokio::test]
async fn a_collect_while_the_task_prompt_is_in_flight_does_not_settle_the_child() {
    let (follow_up_tx, mut follow_up_rx) = mpsc::unbounded_channel();
    let gate = Arc::new(FakePeerGate {
        armed: AtomicBool::new(true),
        ..FakePeerGate::default()
    });
    let (sessions, _kill_rx) = sessions_with_fake_child_subagents(
        follow_up_tx,
        0,
        FakeKill::Success,
        FakeChild::Healthy,
        Arc::new(FakeChildSubagents {
            prompt_gate: Some(Arc::clone(&gate)),
            ..FakeChildSubagents::default()
        }),
    )
    .await;
    let handle = spawn_child(&sessions).await;
    sessions.notify_turn_done();
    gate.copied.notified().await;

    let in_flight = sessions
        .collect(vec![handle.rlm_child_id.clone()], 0, false)
        .await
        .expect("collect while the prompt is in flight");
    assert!(
        !in_flight[0].settled,
        "a child whose task prompt is not accepted yet must not settle: {:?}",
        in_flight[0].status
    );

    gate.release.notify_one();
    tokio::time::timeout(Duration::from_secs(10), follow_up_rx.recv())
        .await
        .expect("the run settles once the prompt lands")
        .expect("follow_up channel open");
    let settled = sessions
        .collect(vec![handle.rlm_child_id.clone()], 0, false)
        .await
        .expect("collect after the settle");
    assert_eq!(settled[0].status, "done");
    assert_eq!(
        settled[0].answer_text.as_deref(),
        Some("the child final answer")
    );
}

/// A `collect` that reads the one idle snapshot between the task prompt's
/// admission and the turn pop (the worker reads idle once, then busy) keeps
/// the child running: no `done` verdict lands before the settle grace.
#[tokio::test]
async fn a_collect_reading_the_admission_idle_window_keeps_the_child_running() {
    let (follow_up_tx, _follow_up_rx) = mpsc::unbounded_channel();
    let child_subagents = Arc::new(FakeChildSubagents::default());
    child_subagents.live_state.lock().unwrap().replace(json!({
        "isStreaming": true,
        "hasRunningSubagents": false,
        "sessionActions": { "queuedCount": 0 },
    }));
    child_subagents
        .scripted_states
        .lock()
        .unwrap()
        .push_back(json!({
            "isStreaming": false,
            "hasRunningSubagents": false,
            "sessionActions": { "queuedCount": 0 },
        }));
    // A slow idle wait parks the watcher, so the collect makes the first
    // state read after the admission.
    let (sessions, _kill_rx) = sessions_with_fake_child_subagents(
        follow_up_tx,
        10_000,
        FakeKill::Success,
        FakeChild::Healthy,
        Arc::clone(&child_subagents),
    )
    .await;
    let handle = spawn_child(&sessions).await;
    let record = Arc::clone(&sessions.inner.children.lock().await[0]);
    let deadline = Instant::now() + Duration::from_secs(10);
    assert!(
        super::host::wait_for_prompt_state(
            &record,
            super::host::PromptWait::Admission,
            Some(deadline),
        )
        .await,
        "the task prompt never admitted"
    );

    let results = sessions
        .collect(vec![handle.rlm_child_id.clone()], 0, false)
        .await
        .expect("collect the admitted child");
    assert!(
        child_subagents.scripted_states.lock().unwrap().is_empty(),
        "the collect must read the admission idle snapshot"
    );
    assert_eq!(
        (results[0].status, results[0].settled),
        ("running", false),
        "a child that went busy after one idle read is still running"
    );
}

/// The settle grace holds back the verdict only for a BUSY child: a worker
/// that leaves inside the grace (the idle passivation's stop, a crash) still
/// settles, and the settle tail (notice, funnel) still runs.
#[tokio::test]
async fn a_worker_leaving_inside_the_settle_grace_keeps_the_verdict() {
    let (follow_up_tx, mut follow_up_rx) = mpsc::unbounded_channel();
    let (sessions, _kill_rx) = sessions_with_fake_supervisor(
        follow_up_tx,
        0,
        FakeKill::Success,
        FakeChild::LeavesAfterSettle,
    )
    .await;
    let settled = sessions.settle_notified();
    spawn_child(&sessions).await;
    sessions.notify_turn_done();

    tokio::time::timeout(Duration::from_secs(10), settled)
        .await
        .expect("the settle funnel fires although the worker left");
    assert!(!sessions.any_running().await);
    let roster = sessions.list_subagents().await.expect("child roster");
    assert_eq!(roster[0].status, "completed");
    let notice = follow_up_rx
        .try_recv()
        .expect("the no-reply notice is still owed");
    assert!(notice["customMessage"]["content"]
        .as_str()
        .is_some_and(|content| content.contains("the child final answer")));
}

#[tokio::test]
async fn a_worker_leaving_before_the_answer_capture_settles_with_the_file_answer() {
    let (follow_up_tx, mut follow_up_rx) = mpsc::unbounded_channel();
    let (sessions, _kill_rx) = sessions_with_fake_supervisor(
        follow_up_tx,
        0,
        FakeKill::Success,
        FakeChild::LeavesBeforeAnswerCapture,
    )
    .await;
    let settled = sessions.settle_notified();
    spawn_child(&sessions).await;
    sessions.notify_turn_done();

    tokio::time::timeout(Duration::from_secs(10), settled)
        .await
        .expect("the settle funnel fires although the worker left");
    let roster = sessions.list_subagents().await.expect("child roster");
    assert_eq!(roster[0].status, "completed");
    assert_eq!(
        roster[0].answer_preview.as_deref(),
        Some("the child final answer")
    );
    let notice = follow_up_rx.try_recv().expect("the no-reply notice");
    assert!(notice["customMessage"]["content"]
        .as_str()
        .is_some_and(|content| content.contains("the child final answer")));
}

#[tokio::test]
async fn child_updates_surface_through_the_sink() {
    let (follow_up_tx, _follow_up_rx) = mpsc::unbounded_channel();
    let (sessions, _kill_rx) =
        sessions_with_fake_supervisor(follow_up_tx, 0, FakeKill::Success, FakeChild::Healthy).await;
    let rows: Arc<std::sync::Mutex<Vec<Value>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink_rows = Arc::clone(&rows);
    sessions.set_child_update_sink(Arc::new(move |child| {
        sink_rows.lock().unwrap().push(child);
    }));
    let settled = sessions.settle_notified();
    let handle = spawn_child(&sessions).await;
    sessions.notify_turn_done();
    tokio::time::timeout(Duration::from_secs(10), settled)
        .await
        .expect("the child settles");
    let result = sessions
        .delete_subagent(handle.rlm_child_id.clone())
        .await
        .expect("the settled child deletes");
    assert_eq!(result.outcome, Some("deleted"));
    let rows = rows.lock().unwrap().clone();
    assert!(
        rows.iter().any(|row| {
            row["id"] == json!(handle.rlm_child_id)
                && row["status"] == json!("running")
                && row["sessionName"] == json!("f20-worker")
                && row["model"] == json!("mock/mock-1")
                && row["sessionDir"].is_string()
        }),
        "the admission row carries the snapshot: {rows:?}"
    );
    assert!(
        rows.iter().any(|row| {
            row["id"] == json!(handle.rlm_child_id)
                && row["status"] == json!("done")
                && row["answerPreview"] == json!("the child final answer")
        }),
        "the settle row carries the terminal status: {rows:?}"
    );
    assert!(
        rows.iter().any(|row| {
            row["id"] == json!(handle.rlm_child_id)
                && row["status"] == json!("cancelled")
                && row["error"] == json!("Deleted by parent orchestrator")
        }),
        "the delete surfaces the removal row: {rows:?}"
    );
}

/// A cancelled run's watcher settle leaves the display `running`, so a
/// restart relists the child as `error` instead of `completed`.
#[tokio::test]
async fn a_cancelled_child_keeps_its_display_running_through_the_watcher_settle() {
    let (follow_up_tx, _follow_up_rx) = mpsc::unbounded_channel();
    let (sessions, _kill_rx) =
        sessions_with_fake_supervisor(follow_up_tx, 500, FakeKill::Success, FakeChild::Healthy)
            .await;
    let (hook_tx, mut hook_rx) = mpsc::unbounded_channel();
    sessions.set_settle_hook(Arc::new(move || {
        let _ = hook_tx.send(());
    }));
    let handle = spawn_child(&sessions).await;
    let display_file = Path::new(&handle.session_dir).join("rlm-subagent.json");
    std::fs::write(
        &display_file,
        json!({ "type": "rlm_subagent", "childId": handle.rlm_child_id,
                "sessionDir": handle.session_dir, "status": "running" })
        .to_string(),
    )
    .unwrap();
    sessions.notify_turn_done();
    assert!(sessions.cancel_child_run(&handle.rlm_child_id).await);
    // One settle hook from the cancel, one from the watcher's settle tail.
    for _ in 0..2 {
        tokio::time::timeout(Duration::from_secs(10), hook_rx.recv())
            .await
            .expect("both settle hooks fire")
            .expect("hook channel open");
    }
    let display = crate::rlm_ledger::read_rlm_subagent_display(Path::new(&handle.session_dir))
        .expect("display entry stays readable");
    assert_eq!(display.status, "running");
}

/// The decision spawn resolves its model from the child's eventual cwd,
/// never the parent's: project-scoped settings (`<cwd>/.prime/agent/settings.json`)
/// can name a different `decisionModel` in the two directories, and the
/// child's engine reads its own cwd — the admission must agree.
#[tokio::test]
async fn a_decision_spawn_resolves_the_model_from_the_child_cwd() {
    let tmp = tempfile::tempdir().unwrap();
    let agent_dir = tmp.path().join("agent");
    let parent_cwd = tmp.path().join("parent");
    let child_cwd = tmp.path().join("child");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::create_dir_all(parent_cwd.join(".prime/agent")).unwrap();
    std::fs::create_dir_all(child_cwd.join(".prime/agent")).unwrap();
    std::fs::write(
        agent_dir.join("models.json"),
        r#"{ "providers": { "fixture-decisions": {
            "baseUrl": "https://fixture.example", "apiKey": "fixture-key", "api": "mock",
            "models": [
                { "id": "parent-model", "input": ["text"] },
                { "id": "child-model", "input": ["text"] }
            ]
        } } }"#,
    )
    .unwrap();
    std::fs::write(
        parent_cwd.join(".prime/agent/settings.json"),
        json!({ "decisionModel": "fixture-decisions/parent-model" }).to_string(),
    )
    .unwrap();
    std::fs::write(
        child_cwd.join(".prime/agent/settings.json"),
        json!({ "decisionModel": "fixture-decisions/child-model" }).to_string(),
    )
    .unwrap();
    let socket = tmp.path().join("decision-cwd.sock");
    let (follow_up_tx, _follow_up_rx) = mpsc::unbounded_channel();
    let (kill_tx, _kill_rx) = mpsc::unbounded_channel();
    spawn_fake_supervisor(
        socket.clone(),
        follow_up_tx,
        0,
        kill_tx,
        FakeSupervisorScript {
            kill: FakeKill::Success,
            child: FakeChild::Healthy,
            child_subagents: Arc::new(FakeChildSubagents::default()),
            peers: Arc::new(std::sync::Mutex::new(Vec::new())),
        },
    )
    .await;
    let sessions = SupervisorChildSessions::new(
        Arc::new(crate::supervisor_link::SupervisorLink::new(socket)),
        agent_dir.clone(),
        "parent-live".to_string(),
        std::sync::Arc::new(crate::model_allowlist::ModelRefusalTelemetry::new(
            agent_dir, /*telemetry_disabled*/ true,
        )),
        String::new(),
    );
    sessions.set_identity(ParentIdentity {
        model: Some("mock/mock-1".to_string()),
        cwd: Some(parent_cwd.to_string_lossy().to_string()),
        ..ParentIdentity::with_default_depth()
    });
    let handle = sessions
        .spawn(RlmSpawnRequest {
            prompt: "kickoff".to_string(),
            name: Some("f20-worker".to_string()),
            model: None,
            thinking: None,
            kind: RlmSpawnKind::Decision,
            cwd: Some(child_cwd.to_string_lossy().to_string()),
            spawned_by_request_id: None,
            factory: None,
        })
        .await
        .expect("the decision spawn resolves through the child cwd");
    assert_eq!(
        handle.model, "fixture-decisions/child-model",
        "the decision model comes from the child's project settings, not the parent's"
    );
    let _ = sessions.delete_subagent(handle.rlm_child_id).await;
}

/// A decision child's spawn task is a readiness handshake, not its run:
/// the watcher's settle tail withholds the ledger display's completed
/// flip for it — a completed display would stop the update roster from
/// reviving a child meant to serve decisions.
#[tokio::test]
async fn a_decision_child_keeps_its_display_running_through_the_watcher_settle() {
    let (follow_up_tx, _follow_up_rx) = mpsc::unbounded_channel();
    let (sessions, _kill_rx) =
        sessions_with_fake_supervisor(follow_up_tx, 0, FakeKill::Success, FakeChild::Healthy).await;
    let display_dir = tempfile::tempdir().unwrap();
    let display_file = display_dir.path().join("rlm-subagent.json");
    std::fs::write(
        &display_file,
        json!({ "type": "rlm_subagent", "childId": "child-id",
                "sessionDir": display_dir.path(), "status": "running" })
        .to_string(),
    )
    .unwrap();
    let record = Arc::new(Mutex::new(ChildRecord {
        rlm_child_id: "child-id".to_string(),
        session_name: "lane".to_string(),
        active_session_id: "child-live".to_string(),
        session_id: Some("child-file".to_string()),
        session_dir: display_dir.path().to_string_lossy().to_string(),
        model: String::new(),
        label: "task".to_string(),
        started_at_ms: 0,
        run: RunState::reseeded(RunVerdict::Done),
        decision_child: true,
        answer_preview: Some("Decision child ready.".to_string()),
        answer_text: Some("Decision child ready.".to_string()),
        answer_captured: true,
        replied_since_task: true,
        progress_note: None,
        tool_use_count: None,
        input_tokens: None,
        output_tokens: None,
        cost_usd: None,
        live_observation: None,
        direct_observation: Arc::new(Mutex::new(())),
        notice_delivered: false,
        factory: false,
        factory_task_busy: None,
        refine_child: false,
        retirement: Retirement::live(),
        session_file: Some(
            display_dir
                .path()
                .join("session.jsonl")
                .display()
                .to_string(),
        ),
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
    let (settle_tx, mut settle_rx) = mpsc::unbounded_channel();
    sessions.set_settle_hook(Arc::new(move || {
        let _ = settle_tx.send(());
    }));
    tokio::time::timeout(
        Duration::from_secs(10),
        sessions.inner.watch_child_settle(&record),
    )
    .await
    .expect("the watcher settles the record");
    tokio::time::timeout(Duration::from_secs(10), settle_rx.recv())
        .await
        .expect("the watcher's settle hook fires")
        .expect("hook channel open");
    let display = crate::rlm_ledger::read_rlm_subagent_display(display_dir.path())
        .expect("display entry stays readable");
    assert_eq!(
        display.status, "running",
        "a decision child meant to serve never completes its ledger display"
    );
}

/// The `follow_up` carries exactly the TS failure row (`createRlmChildFailureMessage`).
fn assert_failure_row(follow_up: &Value, child_id: &str, error: &str) {
    let custom = &follow_up["customMessage"];
    let timestamp = custom["timestamp"].as_u64().expect("failure row timestamp");
    let expected = create_rlm_child_failure_message(child_id, "f20-worker", error, timestamp);
    assert_eq!(
        *custom,
        serde_json::to_value(AgentMessage::Custom(expected)).unwrap()
    );
}

/// A child whose task prompt cannot be routed settles `error`, delivers
/// the TS failure row and releases the owed continuation.
#[tokio::test]
async fn a_child_whose_task_prompt_cannot_be_routed_delivers_the_failure_notice() {
    let (follow_up_tx, mut follow_up_rx) = mpsc::unbounded_channel();
    let (sessions, mut kill_rx) =
        sessions_with_fake_supervisor(follow_up_tx, 0, FakeKill::Success, FakeChild::PromptFails)
            .await;
    let (hook_tx, mut hook_rx) = mpsc::unbounded_channel();
    sessions.set_settle_hook(Arc::new(move || {
        let _ = hook_tx.send(());
    }));
    let handle = spawn_child(&sessions).await;
    // The worker releases the detached prompt at its turn boundary.
    sessions.notify_turn_done();

    let follow_up = tokio::time::timeout(Duration::from_secs(10), follow_up_rx.recv())
        .await
        .expect("the failed child must deliver its failure notice")
        .expect("the follow_up channel stays open");
    assert_failure_row(
        &follow_up,
        &handle.rlm_child_id,
        "prompt RLM child session child-live: refused by the fake supervisor",
    );
    let entries = sessions.list_subagents().await.expect("child roster");
    assert_eq!(entries[0].status, "error");
    tokio::time::timeout(Duration::from_secs(10), hook_rx.recv())
        .await
        .expect("the failed child releases the owed continuation")
        .expect("hook channel open");
    assert!(
        !sessions.any_running().await,
        "the failed run must mark settled: an unsettled run parks the quiescence barrier"
    );
    let kill = kill_rx.try_recv().expect("the unadmitted child is killed");
    assert_eq!(kill["activeSessionId"], "child-live");
    // Exactly one failure row lands: the claim admits one writer.
    let extra = tokio::time::timeout(Duration::from_millis(300), follow_up_rx.recv()).await;
    assert!(extra.is_err(), "no second notice may arrive");
}

/// #3366: a child whose model calls all failed settles `error`, not
/// `done`: the parent receives the failure row carrying the provider
/// error (not the no-reply notice), and the roster and the collect
/// envelope report the error with its text.
#[tokio::test]
async fn a_child_whose_final_turn_failed_settles_as_an_error() {
    let (follow_up_tx, mut follow_up_rx) = mpsc::unbounded_channel();
    let (sessions, _kill_rx) = sessions_with_fake_supervisor(
        follow_up_tx,
        0,
        FakeKill::Success,
        FakeChild::FinalTurnFails,
    )
    .await;
    let handle = spawn_child(&sessions).await;
    sessions.notify_turn_done();

    let follow_up = tokio::time::timeout(Duration::from_secs(10), follow_up_rx.recv())
        .await
        .expect("the failed child must deliver its failure notice")
        .expect("the follow_up channel stays open");
    let error = "\u{26a0} Error: Retry failed after 3 attempts: 429 Provider returned error";
    assert_failure_row(&follow_up, &handle.rlm_child_id, error);
    let entries = sessions.list_subagents().await.expect("child roster");
    assert_eq!(entries[0].status, "error");
    let results = sessions
        .collect(vec![handle.rlm_child_id.clone()], 0, false)
        .await
        .expect("collect the failed child");
    assert_eq!(
        (results[0].status, results[0].error.as_deref()),
        ("error", Some(error))
    );
    // Exactly one notice lands: the watcher delivers once.
    let extra = tokio::time::timeout(Duration::from_millis(300), follow_up_rx.recv()).await;
    assert!(extra.is_err(), "no second notice may arrive");
}

/// A child that replied before its final model call failed (the cleanup
/// call after the reply, #3366) sends the parent no failure row on top of
/// its answer; the roster still reports the error.
#[tokio::test]
async fn a_replied_child_whose_final_turn_failed_sends_no_failure_row() {
    let (follow_up_tx, mut follow_up_rx) = mpsc::unbounded_channel();
    let (sessions, _kill_rx) = sessions_with_fake_supervisor(
        follow_up_tx,
        250,
        FakeKill::Success,
        FakeChild::FinalTurnFails,
    )
    .await;
    spawn_child(&sessions).await;
    sessions.mark_replied("child-live").await;
    sessions.notify_turn_done();

    let extra = tokio::time::timeout(Duration::from_secs(2), follow_up_rx.recv()).await;
    assert!(extra.is_err(), "a replied child must not deliver a notice");
    let entries = sessions.list_subagents().await.expect("child roster");
    assert_eq!(entries[0].status, "error");
}

/// Route the registry's refinement-child terminal outcomes into a channel
/// (the engine's refine terminal hook).
fn refine_outcomes(
    sessions: &SupervisorChildSessions,
) -> mpsc::UnboundedReceiver<(String, RefineChildOutcome)> {
    let (tx, rx) = mpsc::unbounded_channel();
    sessions.set_refine_terminal_hook(Arc::new(move |active_session_id, outcome| {
        let _ = tx.send((active_session_id.to_string(), outcome));
    }));
    rx
}

/// Spawn a refinement child and release its held task prompt (the
/// engine's admission does both once the flight is recorded).
async fn spawn_refine_child(sessions: &SupervisorChildSessions) -> RlmSpawnHandle {
    let handle = sessions
        .spawn(RlmSpawnRequest {
            prompt: "refinement planning pass".to_string(),
            name: None,
            model: None,
            thinking: None,
            cwd: None,
            spawned_by_request_id: None,
            kind: RlmSpawnKind::Refine,
            factory: None,
        })
        .await
        .expect("the refinement child spawn must succeed against the fake supervisor");
    sessions.release_child_prompt(&handle.rlm_child_id).await;
    handle
}

async fn next_refine_outcome(
    outcomes: &mut mpsc::UnboundedReceiver<(String, RefineChildOutcome)>,
    budget: Duration,
) -> (String, RefineChildOutcome) {
    tokio::time::timeout(budget, outcomes.recv())
        .await
        .expect("the refinement child's terminal outcome reaches the hook")
        .expect("the outcome channel stays open")
}

/// An unreachable child delivers the failure row, not the no-reply notice.
/// A short tick keeps the paused clock's auto-advance from firing link
/// deadlines while the real-socket round trips are in flight.
#[tokio::test(start_paused = true)]
async fn an_unreachable_child_delivers_the_failure_notice_instead_of_no_reply() {
    tokio::spawn(async {
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        loop {
            tick.tick().await;
        }
    });
    let (follow_up_tx, mut follow_up_rx) = mpsc::unbounded_channel();
    let (sessions, _kill_rx) =
        sessions_with_fake_supervisor(follow_up_tx, 0, FakeKill::Success, FakeChild::Unreachable)
            .await;
    let handle = spawn_child(&sessions).await;
    sessions.notify_turn_done();

    let follow_up = tokio::time::timeout(Duration::from_secs(3_600), follow_up_rx.recv())
        .await
        .expect("the unreachable child must deliver its failure notice")
        .expect("follow_up channel open");
    assert_failure_row(&follow_up, &handle.rlm_child_id, "Child worker unreachable");
    // Exactly one failure row lands: the give-up claims once.
    let extra = tokio::time::timeout(Duration::from_millis(300), follow_up_rx.recv()).await;
    assert!(extra.is_err(), "no second notice may arrive");
}

/// Hand-off into the unreachable give-up's poll: the fake parks the
/// give-up poll, the test lands the reader's verdict, the fake releases
/// the poll. Only the lost-claim test uses these.
static GIVE_UP_POLL: tokio::sync::Notify = tokio::sync::Notify::const_new();
static VERDICT_LANDED: tokio::sync::Notify = tokio::sync::Notify::const_new();

/// A reader's refresh can settle the child between the watcher's settle
/// read and its unreachable give-up claim: the claim keeps that verdict,
/// and the watcher still runs its settle tail.
#[tokio::test(start_paused = true)]
async fn a_verdict_landing_inside_the_unreachable_give_up_still_runs_the_settle_tail() {
    tokio::spawn(async {
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        loop {
            tick.tick().await;
        }
    });
    let (follow_up_tx, mut follow_up_rx) = mpsc::unbounded_channel();
    let (sessions, _kill_rx) = sessions_with_fake_supervisor(
        follow_up_tx,
        0,
        FakeKill::Success,
        FakeChild::UnreachableUntilVerdict,
    )
    .await;
    let settled = sessions.settle_notified();
    spawn_child(&sessions).await;
    sessions.notify_turn_done();

    GIVE_UP_POLL.notified().await;
    {
        // What a `collect`'s `refresh_record` writes when the worker
        // answers idle.
        let record = Arc::clone(&sessions.inner.children.lock().await[0]);
        let mut record = record.lock().await;
        record.run.apply(RunEvent::IdleRead {
            final_turn_error: None,
        });
    }
    VERDICT_LANDED.notify_one();

    tokio::time::timeout(Duration::from_secs(3_600), settled)
        .await
        .expect("the settle funnel fires for the reader's verdict");
    assert!(!sessions.any_running().await, "the run must mark settled");
    let notice = follow_up_rx
        .try_recv()
        .expect("the verdict's no-reply notice is still owed");
    assert_eq!(
        notice["customMessage"]["customType"],
        "rlm_child_terminal_notice"
    );
}

/// A child that already replied still delivers the failure row when its
/// task prompt fails: TS sends the catch-arm row regardless of reply
/// count (`agent-session.ts:13026-13045`).
#[tokio::test]
async fn a_replied_child_whose_prompt_fails_still_delivers_the_failure_row() {
    let (follow_up_tx, mut follow_up_rx) = mpsc::unbounded_channel();
    let (sessions, _kill_rx) =
        sessions_with_fake_supervisor(follow_up_tx, 0, FakeKill::Success, FakeChild::PromptFails)
            .await;
    let handle = spawn_child(&sessions).await;
    sessions.mark_replied("child-live").await;
    sessions.notify_turn_done();

    let follow_up = tokio::time::timeout(Duration::from_secs(10), follow_up_rx.recv())
        .await
        .expect("the replied child must still deliver the failure row")
        .expect("follow_up channel open");
    assert_failure_row(
        &follow_up,
        &handle.rlm_child_id,
        "prompt RLM child session child-live: refused by the fake supervisor",
    );
    let extra = tokio::time::timeout(Duration::from_millis(300), follow_up_rx.recv()).await;
    assert!(extra.is_err(), "no second notice may arrive");
}

/// A parent counts as running while any descendant runs: the child's own
/// turn is done, but while it reports a running grandchild the parent's
/// row stays `running` and the registry keeps the parent's summary busy;
/// once the grandchild finishes, the child settles and the parent is
/// quiet again.
#[tokio::test]
async fn a_child_with_a_running_grandchild_keeps_the_parent_running() {
    let (follow_up_tx, _follow_up_rx) = mpsc::unbounded_channel();
    let grandchild = Arc::new(FakeChildSubagents {
        running: AtomicBool::new(true),
        ..FakeChildSubagents::default()
    });
    let (sessions, _kill_rx) = sessions_with_fake_child_subagents(
        follow_up_tx,
        0,
        FakeKill::Success,
        FakeChild::Healthy,
        Arc::clone(&grandchild),
    )
    .await;
    assert!(!sessions.has_running_children());
    let mut running = sessions.subscribe_running();
    let settled = sessions.settle_notified();
    spawn_child(&sessions).await;
    assert!(running.has_changed().unwrap());
    assert!(*running.borrow_and_update());
    sessions.notify_turn_done();

    // The child is idle on its own, but its grandchild still runs: the
    // watcher's idle wait holds for the child's whole subtree.
    wait_for_quiescent_wait(&grandchild).await;
    let roster = sessions.list_subagents().await.expect("child roster");
    assert_eq!(roster[0].status, "running");
    assert!(sessions.has_running_children());

    grandchild.running.store(false, Ordering::SeqCst);
    tokio::time::timeout(Duration::from_secs(10), settled)
        .await
        .expect("the child settles once its grandchild finished");
    let roster = sessions.list_subagents().await.expect("child roster");
    assert_eq!(roster[0].status, "completed");
    assert!(!sessions.has_running_children());
    assert!(running.has_changed().unwrap());
}

/// A `collect` with a timeout waits out a child whose own turn ended but
/// whose grandchild still runs, instead of answering `running` at once.
#[tokio::test]
async fn collect_with_a_timeout_waits_for_a_running_grandchild() {
    let (follow_up_tx, _follow_up_rx) = mpsc::unbounded_channel();
    let grandchild = Arc::new(FakeChildSubagents {
        running: AtomicBool::new(true),
        ..FakeChildSubagents::default()
    });
    let (sessions, _kill_rx) = sessions_with_fake_child_subagents(
        follow_up_tx,
        0,
        FakeKill::Success,
        FakeChild::Healthy,
        Arc::clone(&grandchild),
    )
    .await;
    let handle = spawn_child(&sessions).await;
    sessions.notify_turn_done();
    wait_for_quiescent_wait(&grandchild).await;

    let finish = Arc::clone(&grandchild);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        finish.running.store(false, Ordering::SeqCst);
    });
    let results = sessions
        .collect(vec![handle.rlm_child_id.clone()], 10_000, false)
        .await
        .expect("collect the child");
    assert_eq!(results[0].status, "done");
    assert!(!grandchild.running.load(Ordering::SeqCst));
}

/// A minimal supervisor for the `wait_any` collect tests: one independent
/// running flag per child active-session id, so child A can settle while
/// child B still runs. Only the commands a `collect` round trip uses are
/// answered (`get_state`, `wait_for_idle`, `get_last_assistant_text`,
/// `follow_up`).
async fn sessions_with_independent_children(
    running: Vec<(&'static str, Arc<AtomicBool>)>,
    stalled: &'static [&'static str],
) -> (SupervisorChildSessions, Arc<AtomicU32>) {
    let socket = std::env::temp_dir().join(format!(
        "pa-rlm-wait-any-{}.sock",
        uuid::Uuid::new_v4().simple()
    ));
    let running: Vec<(String, Arc<AtomicBool>)> = running
        .into_iter()
        .map(|(id, flag)| (id.to_string(), flag))
        .collect();
    // Bind before the accept loop spawns: a current-thread test runtime
    // only runs the spawned task at a real yield, so a lazily bound
    // listener would leave the first worker round trip connecting to a
    // socket that does not exist yet.
    let listener = bind_transport(&socket).await.unwrap();
    let stall_reads = Arc::new(AtomicU32::new(0));
    let stall_reads_task = Arc::clone(&stall_reads);
    tokio::spawn(async move {
        loop {
            let Ok(stream) = listener.accept().await else {
                return;
            };
            let running = running.clone();
            let stall_reads_task = Arc::clone(&stall_reads_task);
            tokio::spawn(async move {
                let (reader, mut writer) = stream.split();
                let mut reader = BufReader::new(reader);
                writer
                    .write_all(
                        b"{\"type\":\"daemon_hello\",\"protocol\":{\"name\":\"prime-agent.daemon\",\"version\":7}}\n",
                    )
                    .await
                    .unwrap();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap() == 0 {
                        return;
                    }
                    let value: Value = serde_json::from_str(line.trim()).unwrap();
                    let id = value["id"].as_str().unwrap_or_default().to_string();
                    let command = value["command"].clone();
                    let command_type: &str = command["type"].as_str().unwrap_or_default();
                    let target = command["activeSessionId"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string();
                    let flag = running
                        .iter()
                        .find(|(known, _)| known == &target)
                        .map(|(_, flag)| Arc::clone(flag));
                    let response = match command_type {
                        "get_state" => {
                            if stalled.contains(&target.as_str()) {
                                // A stalled worker: the round trip never
                                // answers, so a caller that blocks behind it
                                // hangs until its own timeout. The count
                                // lets a test observe the stall is reached.
                                stall_reads_task.fetch_add(1, Ordering::SeqCst);
                                continue;
                            }
                            response_success(
                                Some(&id),
                                command_type,
                                Some(json!({
                                    "isStreaming": flag
                                        .as_ref()
                                        .is_some_and(|flag| flag.load(Ordering::SeqCst)),
                                    "hasRunningSubagents": false,
                                    "sessionActions": { "queuedCount": 0 },
                                })),
                            )
                        }
                        "wait_for_idle" => {
                            if let Some(flag) = flag {
                                while flag.load(Ordering::SeqCst) {
                                    tokio::time::sleep(Duration::from_millis(20)).await;
                                }
                            }
                            response_success(Some(&id), command_type, None)
                        }
                        "get_last_assistant_text" => response_success(
                            Some(&id),
                            command_type,
                            Some(json!({ "text": "the child final answer" })),
                        ),
                        "follow_up" => response_success(
                            Some(&id),
                            command_type,
                            Some(json!({ "queued": true })),
                        ),
                        other => response_failure(Some(&id), other, "unexpected command", None),
                    };
                    let mut line = serde_json::to_string(&response).unwrap();
                    line.push('\n');
                    if writer.write_all(line.as_bytes()).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    let sessions = SupervisorChildSessions::new(
        Arc::new(crate::supervisor_link::SupervisorLink::new(socket)),
        std::env::temp_dir(),
        "parent-live".to_string(),
        std::sync::Arc::new(crate::model_allowlist::ModelRefusalTelemetry::new(
            std::env::temp_dir(),
            /*telemetry_disabled*/ true,
        )),
        String::new(),
    );
    sessions.set_identity(ParentIdentity {
        model: Some("mock/mock-1".to_string()),
        cwd: Some(std::env::temp_dir().to_string_lossy().to_string()),
        ..ParentIdentity::with_default_depth()
    });
    (sessions, stall_reads)
}

/// Push one admitted child whose worker reads running from its flag.
async fn push_flagged_child(sessions: &SupervisorChildSessions, child_id: &str, active: &str) {
    sessions
        .push_test_child(RlmChildIdentity {
            rlm_child_id: child_id.to_string(),
            active_session_id: active.to_string(),
            session_id: Some(format!("{child_id}-file")),
            session_name: child_id.to_string(),
        })
        .await;
}

/// `wait_any=true` returns as soon as the FIRST selected child settles:
/// child A's settle wakes the parked collect while child B still runs.
#[tokio::test]
async fn collect_wait_any_returns_on_the_first_settlement() {
    let running_a = Arc::new(AtomicBool::new(true));
    let running_b = Arc::new(AtomicBool::new(true));
    let (sessions, _stall_reads) = sessions_with_independent_children(
        vec![
            ("wait-a", Arc::clone(&running_a)),
            ("wait-b", Arc::clone(&running_b)),
        ],
        &[],
    )
    .await;
    push_flagged_child(&sessions, "sub-a", "wait-a").await;
    push_flagged_child(&sessions, "sub-b", "wait-b").await;

    let mut collect = {
        let sessions = sessions.clone();
        tokio::spawn(async move {
            sessions
                .collect(vec!["sub-a".to_string(), "sub-b".to_string()], 60_000, true)
                .await
                .expect("collect wait_any")
        })
    };
    // Both children still run: the collect stays parked on the settle
    // barrier instead of answering a snapshot.
    tokio::time::timeout(Duration::from_millis(500), &mut collect)
        .await
        .expect_err("the collect must wait while every selected child runs");

    running_a.store(false, Ordering::SeqCst);
    sessions.settle_test_child("wait-a").await;
    let woken = tokio::time::Instant::now();
    let results = tokio::time::timeout(Duration::from_secs(10), &mut collect)
        .await
        .expect("the first settlement must wake the collect")
        .expect("collect wait_any");
    assert!(
        woken.elapsed() < Duration::from_secs(5),
        "wait_any returned on the first settlement, not the deadline"
    );
    let by_id = |id: &str| {
        results
            .iter()
            .find(|row| row.rlm_child_id == id)
            .unwrap_or_else(|| panic!("missing {id} in {results:?}"))
    };
    assert_eq!(by_id("sub-a").status, "done");
    assert!(by_id("sub-a").settled);
    assert_eq!(by_id("sub-b").status, "running");
    assert!(!by_id("sub-b").settled);
    assert!(running_b.load(Ordering::SeqCst));
}

/// The default `wait_any=false` keeps the wait-for-all behavior: settling
/// child A alone does not answer the collect; child B's settle does.
#[tokio::test]
async fn collect_wait_any_false_waits_for_every_selected_child() {
    let running_a = Arc::new(AtomicBool::new(true));
    let running_b = Arc::new(AtomicBool::new(true));
    let (sessions, _stall_reads) = sessions_with_independent_children(
        vec![
            ("wait-a", Arc::clone(&running_a)),
            ("wait-b", Arc::clone(&running_b)),
        ],
        &[],
    )
    .await;
    push_flagged_child(&sessions, "sub-a", "wait-a").await;
    push_flagged_child(&sessions, "sub-b", "wait-b").await;

    let mut collect = {
        let sessions = sessions.clone();
        tokio::spawn(async move {
            sessions
                .collect(
                    vec!["sub-a".to_string(), "sub-b".to_string()],
                    60_000,
                    false,
                )
                .await
                .expect("collect wait-for-all")
        })
    };
    running_a.store(false, Ordering::SeqCst);
    sessions.settle_test_child("wait-a").await;
    tokio::time::timeout(Duration::from_millis(500), &mut collect)
        .await
        .expect_err("one settled child must not answer a wait-for-all collect");

    running_b.store(false, Ordering::SeqCst);
    sessions.settle_test_child("wait-b").await;
    let results = tokio::time::timeout(Duration::from_secs(10), &mut collect)
        .await
        .expect("the last settlement answers the collect")
        .expect("collect wait-for-all");
    assert!(results.iter().all(|row| row.settled));
}

/// `wait_any=true` with nothing selected answers at once: no live child,
/// no deleted tombstone — the selected set is fixed at entry, so no later
/// spawn can settle the wait and the collect must not wait out the
/// timeout for an empty snapshot.
#[tokio::test]
async fn collect_wait_any_without_selected_targets_returns_before_the_timeout() {
    let (sessions, _stall_reads) = sessions_with_independent_children(vec![], &[]).await;

    let started = Instant::now();
    let results = sessions
        .collect(vec![], 60_000, true)
        .await
        .expect("collect wait_any with nothing selected");
    assert!(results.is_empty());
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "collect(vec![], wait_any=true) waited {:?} with nothing selected",
        started.elapsed()
    );
}

/// `wait_any=true` answers an already-settled child at once from its
/// cached settlement: the wait loop checks the cached run state before
/// it parks and never polls the workers, so a selected sibling whose
/// worker never answers cannot hold the return.
#[tokio::test]
async fn collect_wait_any_answers_a_settled_child_behind_a_stalled_worker() {
    let running_a = Arc::new(AtomicBool::new(false));
    let (sessions, _stall_reads) =
        sessions_with_independent_children(vec![("wait-a", Arc::clone(&running_a))], &["stall-b"])
            .await;
    push_flagged_child(&sessions, "sub-a", "wait-a").await;
    push_flagged_child(&sessions, "sub-b", "stall-b").await;
    // sub-a settled before the collect starts; sub-b's worker never
    // answers a get_state round trip.
    sessions.settle_test_child("wait-a").await;

    let started = Instant::now();
    let results = sessions
        .collect(vec!["sub-a".to_string(), "sub-b".to_string()], 2_000, true)
        .await
        .expect("collect wait_any behind a stalled worker");
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "wait_any waited {:?} behind a stalled worker while a selected child was already settled",
        started.elapsed()
    );
    let by_id = |id: &str| {
        results
            .iter()
            .find(|row| row.rlm_child_id == id)
            .unwrap_or_else(|| panic!("missing {id} in {results:?}"))
    };
    assert_eq!(by_id("sub-a").status, "done");
    assert!(by_id("sub-a").settled);
    assert_eq!(by_id("sub-b").status, "running");
}

/// Wait until the settle watcher parks in the child's subtree idle wait.
async fn wait_for_quiescent_wait(child_subagents: &FakeChildSubagents) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while child_subagents.quiescent_waits.load(Ordering::SeqCst) == 0 {
        assert!(
            Instant::now() < deadline,
            "the watcher never waited for the child's subtree"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// One child row exists and is running before the close tests run.
async fn one_running_child(sessions: &SupervisorChildSessions) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let entries = sessions.list_subagents().await.expect("child roster");
        if let Some(row) = entries.first() {
            assert_eq!(row.status, "running");
            return;
        }
        assert!(Instant::now() < deadline, "child row never appeared");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// `close_children`: every tracked child is stopped through the supervisor — a plain stop, no
/// delete marker; the registry empties, and no terminal notice is owed.
#[tokio::test]
async fn close_children_stops_the_child_and_clears_the_roster() {
    let (follow_up_tx, mut follow_up_rx) = mpsc::unbounded_channel();
    // A long idle keeps the child mid-run while the close fires, so the
    // settle watcher is parked instead of raced.
    let (sessions, mut kill_rx) =
        sessions_with_fake_supervisor(follow_up_tx, 10_000, FakeKill::Success, FakeChild::Healthy)
            .await;
    spawn_child(&sessions).await;
    sessions.notify_turn_done();
    one_running_child(&sessions).await;

    sessions
        .close_children(ChildCloseReason::Killed)
        .await
        .expect("close children");

    // The stop carried no delete marker: the spawn edge survives (TS
    // `closeSessionOnce` archives; only `recordRlmSubagentDeletion`
    // tombstones).
    let kill = kill_rx
        .recv()
        .await
        .expect("the close must stop the child through the supervisor");
    assert_eq!(kill["type"], "kill");
    assert!(
        !kill.to_string().contains("rlmLedgerDelete"),
        "the replacement close is a stop, not a delete"
    );
    let entries = sessions.list_subagents().await.expect("child roster");
    assert!(
        entries.is_empty(),
        "the closed child stays listed: {entries:?}"
    );
    let extra = tokio::time::timeout(Duration::from_millis(300), follow_up_rx.recv()).await;
    assert!(extra.is_err(), "a closed child must not deliver a notice");
}

#[tokio::test]
async fn close_children_treats_an_already_gone_child_as_a_no_op() {
    let (follow_up_tx, _follow_up_rx) = mpsc::unbounded_channel();
    let (sessions, _kill_rx) = sessions_with_fake_supervisor(
        follow_up_tx,
        10_000,
        FakeKill::UnknownSession,
        FakeChild::Healthy,
    )
    .await;
    spawn_child(&sessions).await;
    sessions.notify_turn_done();
    one_running_child(&sessions).await;

    sessions
        .close_children(ChildCloseReason::Killed)
        .await
        .expect("an already-gone child must not fail the close");

    let entries = sessions.list_subagents().await.expect("child roster");
    assert!(
        entries.is_empty(),
        "the gone child stays listed: {entries:?}"
    );
}

#[tokio::test]
async fn close_children_keeps_a_failed_child_tracked() {
    let (follow_up_tx, _follow_up_rx) = mpsc::unbounded_channel();
    let (sessions, _kill_rx) =
        sessions_with_fake_supervisor(follow_up_tx, 10_000, FakeKill::Failure, FakeChild::Healthy)
            .await;
    spawn_child(&sessions).await;
    sessions.notify_turn_done();
    one_running_child(&sessions).await;

    let error = sessions
        .close_children(ChildCloseReason::Killed)
        .await
        .expect_err("a real close failure must propagate");
    assert!(
        format!("{error:#}").contains("kill refused"),
        "the close error must surface the kill failure: {error:#}"
    );

    let entries = sessions.list_subagents().await.expect("child roster");
    assert_eq!(entries.len(), 1, "the failed child stays tracked for retry");
}

/// A failed close must not poison the cancel record (PR #3680 review
/// finding): a real kill failure undoes the pre-kill settle, so the
/// still-live child stays `running` on the roster and a later successful
/// stop still records the parent -> child cancel edge (the failed attempt
/// never reached the recorder's dedup).
#[tokio::test]
async fn a_failed_close_leaves_the_child_running_and_can_still_record_its_cancel() {
    let (follow_up_tx, _follow_up_rx) = mpsc::unbounded_channel();
    let (sessions, _kill_rx) =
        sessions_with_fake_supervisor(follow_up_tx, 10_000, FakeKill::Failure, FakeChild::Healthy)
            .await;
    let (recorder, ledger_path, _dir) = seeded_parent_recorder();
    sessions.set_semantic_edges(Some(recorder));
    let handle = spawn_child(&sessions).await;
    sessions.notify_turn_done();
    one_running_child(&sessions).await;

    let error = sessions
        .close_children(ChildCloseReason::Killed)
        .await
        .expect_err("a real close failure must propagate");
    assert!(
        format!("{error:#}").contains("kill refused"),
        "the close error must surface the kill failure: {error:#}"
    );

    // The kill never landed, so the pre-kill settle is undone: the
    // still-live child is not misreported cancelled.
    let entries = sessions.list_subagents().await.expect("child roster");
    assert_eq!(entries.len(), 1, "the failed child stays tracked for retry");
    assert_eq!(
        entries[0].status, "running",
        "a failed close must not mark the still-live child cancelled: {entries:?}"
    );
    assert!(
        cancelled_lines(&ledger_path).is_empty(),
        "a failed close records no cancel edge: {:?}",
        cancelled_lines(&ledger_path)
    );

    // A later successful stop still records the edge: the failed attempt
    // did not burn the at-most-once claim.
    assert!(sessions.cancel_child_run(&handle.rlm_child_id).await);
    assert_eq!(
        cancelled_lines(&ledger_path),
        vec![(
            "parent-lead".to_string(),
            "child-file".to_string(),
            "parent-request-1".to_string(),
            ChildCancelledReason::UserCancel
        )],
        "the retry records the cancel edge the failed close could not"
    );
}

/// A delete-killed live run never records a clean return beside its cancel
/// line (PR #3680 review finding, the delete twin of the close case): the
/// delete settles the row `cancelled` before its kill, so a settle watcher
/// that wakes inside the delete's in-flight window cannot refresh the
/// killed run back to `done` and append a `child_returned` after the cancel
/// line.
#[tokio::test]
async fn a_deleted_live_child_never_records_a_clean_return() {
    let (follow_up_tx, _follow_up_rx) = mpsc::unbounded_channel();
    let child_subagents = Arc::new(FakeChildSubagents::default());
    // A live grandchild holds the watcher's wait slice open until the test
    // releases it inside the delete's in-flight window.
    child_subagents.running.store(true, Ordering::SeqCst);
    let (sessions, mut kill_rx) = sessions_with_fake_child_subagents(
        follow_up_tx,
        100,
        FakeKill::SuccessAfterMs(2_000),
        FakeChild::Healthy,
        Arc::clone(&child_subagents),
    )
    .await;
    let (recorder, ledger_path, _dir) = seeded_parent_recorder();
    sessions.set_semantic_edges(Some(recorder));
    let (hook_tx, mut hook_rx) = mpsc::unbounded_channel();
    sessions.set_settle_hook(Arc::new(move || {
        let _ = hook_tx.send(());
    }));
    let handle = spawn_child(&sessions).await;
    // The child committed one request before the delete cut it short (its
    // own ledger carries the line the parent's return recording reads).
    std::fs::create_dir_all(&handle.session_dir).expect("child session dir");
    let mut child_ledger = String::new();
    child_ledger.push_str("{\"type\":\"session_registered\",\"session_id\":\"child-file\"}");
    child_ledger.push('\n');
    child_ledger.push_str("{\"type\":\"request_finished\",\"request_id\":\"child-request-1\"}");
    child_ledger.push('\n');
    std::fs::write(
        Path::new(&handle.session_dir).join("semantic-edges.jsonl"),
        child_ledger,
    )
    .expect("write the child ledger");
    sessions.notify_turn_done();
    // Wait until the watcher is provably parked inside its held quiescence
    // wait (the fake counts them), never on one still starting.
    let parked = Instant::now() + Duration::from_secs(10);
    while child_subagents.quiescent_waits.load(Ordering::SeqCst) == 0 {
        assert!(
            Instant::now() < parked,
            "the watcher never parked in its wait slice"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // The delete reads the live row (and settles it `cancelled`) before it
    // sends the kill; the kill answers only after its delay. Waiting for
    // the kill therefore proves the pre-kill settle landed, and releasing
    // the parked watcher now puts its refresh inside the delete's window.
    let delete_sessions = sessions.clone();
    let child_id = handle.rlm_child_id.clone();
    let delete = tokio::spawn(async move { delete_sessions.delete_subagent(child_id).await });
    let kill = kill_rx.recv().await.expect("the delete reaches the kill");
    assert_eq!(kill["type"], "kill");
    child_subagents.running.store(false, Ordering::SeqCst);
    // The watcher parks while the delete owns the terminal edge (the kill
    // window holds the `retiring` mark), so the hook fires exactly once:
    // the delete's own `finish_retirement`. A watcher that ran its settle
    // tail into the window would fire here too and deliver the terminal
    // notice before the delete's cancel overwrites the verdict.
    tokio::time::timeout(Duration::from_secs(15), hook_rx.recv())
        .await
        .expect("the delete fires the settle hook")
        .expect("hook channel open");
    assert!(
        hook_rx.try_recv().is_err(),
        "the watcher must not fire the settle hook inside the delete's kill window"
    );
    delete
        .await
        .expect("the delete task joins")
        .expect("delete the running child");

    assert_eq!(
        cancelled_lines(&ledger_path),
        vec![(
            "parent-lead".to_string(),
            "child-file".to_string(),
            "parent-request-1".to_string(),
            ChildCancelledReason::ParentDelete
        )],
        "the delete's kill records the cancel line"
    );
    assert!(
        returned_children(&ledger_path).is_empty(),
        "a deleted live child never records a child_returned line: {:?}",
        returned_children(&ledger_path)
    );
}

/// A failed delete must not poison the cancel record (PR #3680 review
/// finding): the pre-kill settle is undone on a real kill failure, so the
/// still-live child stays `running` and a later confirmed cancel still
/// records the parent -> child edge.
#[tokio::test]
async fn a_failed_delete_leaves_the_child_running_and_can_still_record_its_cancel() {
    let (follow_up_tx, _follow_up_rx) = mpsc::unbounded_channel();
    let (sessions, _kill_rx) =
        sessions_with_fake_supervisor(follow_up_tx, 10_000, FakeKill::Failure, FakeChild::Healthy)
            .await;
    let (recorder, ledger_path, _dir) = seeded_parent_recorder();
    sessions.set_semantic_edges(Some(recorder));
    let handle = spawn_child(&sessions).await;

    let error = sessions
        .delete_subagent(handle.rlm_child_id.clone())
        .await
        .expect_err("a real delete failure must propagate");
    assert!(
        format!("{error:#}").contains("kill refused"),
        "the delete error must surface the kill failure: {error:#}"
    );

    // The kill never landed, so the pre-kill settle is undone: the
    // still-live child is not misreported cancelled.
    let entries = sessions.list_subagents().await.expect("child roster");
    assert_eq!(entries.len(), 1, "the failed child stays tracked for retry");
    assert_eq!(
        entries[0].status, "running",
        "a failed delete must not mark the still-live child cancelled: {entries:?}"
    );
    assert!(
        cancelled_lines(&ledger_path).is_empty(),
        "a failed delete records no cancel edge: {:?}",
        cancelled_lines(&ledger_path)
    );

    // A later confirmed stop still records the edge: the failed attempt
    // did not burn the at-most-once claim.
    assert!(sessions.cancel_child_run(&handle.rlm_child_id).await);
    assert_eq!(
        cancelled_lines(&ledger_path),
        vec![(
            "parent-lead".to_string(),
            "child-file".to_string(),
            "parent-request-1".to_string(),
            ChildCancelledReason::UserCancel
        )],
        "the retry records the cancel edge the failed delete could not"
    );
}

/// A failed delete leaves the child watched (PR #3680 review finding): the
/// delete mark is cleared, so the watcher survives and the still-live run's
/// later natural settle still lands its return edge.
#[tokio::test]
async fn a_failed_delete_leaves_the_child_watched_and_its_later_return_able_to_land() {
    let (follow_up_tx, _follow_up_rx) = mpsc::unbounded_channel();
    let child_subagents = Arc::new(FakeChildSubagents::default());
    // A live grandchild keeps the run unsettled (and so its watcher alive)
    // until the test releases it.
    child_subagents.running.store(true, Ordering::SeqCst);
    let (sessions, _kill_rx) = sessions_with_fake_child_subagents(
        follow_up_tx,
        100,
        FakeKill::Failure,
        FakeChild::Healthy,
        Arc::clone(&child_subagents),
    )
    .await;
    let (recorder, ledger_path, _dir) = seeded_parent_recorder();
    sessions.set_semantic_edges(Some(recorder));
    let handle = spawn_child(&sessions).await;
    // The child committed one request: the return recording reads it from
    // the child's own ledger.
    std::fs::create_dir_all(&handle.session_dir).expect("child session dir");
    let mut child_ledger = String::new();
    child_ledger.push_str("{\"type\":\"session_registered\",\"session_id\":\"child-file\"}");
    child_ledger.push('\n');
    child_ledger.push_str("{\"type\":\"request_finished\",\"request_id\":\"child-request-1\"}");
    child_ledger.push('\n');
    std::fs::write(
        Path::new(&handle.session_dir).join("semantic-edges.jsonl"),
        child_ledger,
    )
    .expect("write the child ledger");
    sessions.notify_turn_done();
    one_running_child(&sessions).await;

    let error = sessions
        .delete_subagent(handle.rlm_child_id.clone())
        .await
        .expect_err("a real delete failure must propagate");
    assert!(
        format!("{error:#}").contains("kill refused"),
        "the delete error must surface the kill failure: {error:#}"
    );

    // The child finishes naturally afterwards: its watcher is still live,
    // so the return edge lands instead of being dropped by a stale mark.
    child_subagents.running.store(false, Ordering::SeqCst);
    let deadline = Instant::now() + Duration::from_secs(10);
    while returned_children(&ledger_path).is_empty() {
        assert!(
            Instant::now() < deadline,
            "the settled child never recorded its return: {:?}",
            returned_children(&ledger_path)
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        returned_children(&ledger_path),
        vec!["child-file".to_string()],
        "the failed delete must not drop the child's terminal edge"
    );
}

/// A run that settles inside a failed delete's kill window must not lose
/// its return edge (PR #3680 review finding): the watcher parks while the
/// kill is pending, so the refused kill leaves it alive to settle the run
/// normally once the mark clears. A watcher that ran its settle tail into
/// the window would exit before the failure lands, stranding a settled row
/// with no watcher and no ledger line.
#[tokio::test]
async fn a_child_settling_inside_a_failed_deletes_kill_window_still_lands_its_return() {
    let (follow_up_tx, _follow_up_rx) = mpsc::unbounded_channel();
    let child_subagents = Arc::new(FakeChildSubagents::default());
    // A live grandchild holds the watcher's wait slice open until the test
    // releases it inside the delete's in-flight kill window.
    child_subagents.running.store(true, Ordering::SeqCst);
    let (sessions, mut kill_rx) = sessions_with_fake_child_subagents(
        follow_up_tx,
        100,
        FakeKill::FailureAfterMs(1_500),
        FakeChild::Healthy,
        Arc::clone(&child_subagents),
    )
    .await;
    let (recorder, ledger_path, _dir) = seeded_parent_recorder();
    sessions.set_semantic_edges(Some(recorder));
    let handle = spawn_child(&sessions).await;
    // The child committed one request: the return recording reads it from
    // the child's own ledger.
    std::fs::create_dir_all(&handle.session_dir).expect("child session dir");
    let mut child_ledger = String::new();
    child_ledger.push_str("{\"type\":\"session_registered\",\"session_id\":\"child-file\"}");
    child_ledger.push('\n');
    child_ledger.push_str("{\"type\":\"request_finished\",\"request_id\":\"child-request-1\"}");
    child_ledger.push('\n');
    std::fs::write(
        Path::new(&handle.session_dir).join("semantic-edges.jsonl"),
        child_ledger,
    )
    .expect("write the child ledger");
    sessions.notify_turn_done();
    // Wait until the watcher is provably parked inside its held quiescence
    // wait (the fake counts them), never on one still starting.
    let parked = Instant::now() + Duration::from_secs(10);
    while child_subagents.quiescent_waits.load(Ordering::SeqCst) == 0 {
        assert!(
            Instant::now() < parked,
            "the watcher never parked in its wait slice"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // The delete sets `retiring` and sends the kill; the fake holds its
    // refusal, so releasing the watcher now puts its refresh inside the
    // delete's kill window: the run settles while the kill is pending.
    let delete_sessions = sessions.clone();
    let child_id = handle.rlm_child_id.clone();
    let delete = tokio::spawn(async move { delete_sessions.delete_subagent(child_id).await });
    let kill = kill_rx.recv().await.expect("the delete reaches the kill");
    assert_eq!(kill["type"], "kill");
    child_subagents.running.store(false, Ordering::SeqCst);

    let error = delete
        .await
        .expect("the delete task joins")
        .expect_err("the refused kill must fail the delete");
    assert!(
        format!("{error:#}").contains("kill refused"),
        "the delete error must surface the kill failure: {error:#}"
    );
    assert!(
        cancelled_lines(&ledger_path).is_empty(),
        "a failed delete records no cancel edge: {:?}",
        cancelled_lines(&ledger_path)
    );

    // The watcher survived the window (it parked instead of running its
    // tail into it), so the run's natural settle still lands its return
    // edge. A watcher that exited inside the window would leave this line
    // forever absent.
    let deadline = Instant::now() + Duration::from_secs(10);
    while returned_children(&ledger_path).is_empty() {
        assert!(
            Instant::now() < deadline,
            "a run settling inside a failed delete's kill window never recorded its return: {:?}",
            returned_children(&ledger_path)
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        returned_children(&ledger_path),
        vec!["child-file".to_string()],
        "the parked watcher settles the run once the delete fails"
    );
}

#[tokio::test]
async fn a_replied_child_gets_no_terminal_notice() {
    let (follow_up_tx, mut follow_up_rx) = mpsc::unbounded_channel();
    // A slow idle wait keeps the child "running" while the test marks
    // the reply.
    let (sessions, _kill_rx) =
        sessions_with_fake_supervisor(follow_up_tx, 250, FakeKill::Success, FakeChild::Healthy)
            .await;
    let handle = spawn_child(&sessions).await;
    assert!(!handle.rlm_child_id.is_empty());
    sessions.mark_replied("child-live").await;
    sessions.notify_turn_done();

    let extra = tokio::time::timeout(std::time::Duration::from_secs(2), follow_up_rx.recv()).await;
    assert!(extra.is_err(), "a replied child must not deliver a notice");
}

/// A parent recorder over a fresh ledger seeded with one started request:
/// the replay restores the in-flight turn, so the registry's cancel sites
/// anchor the `child_cancelled` line to it (the same wire a live parent
/// session would carry mid-turn).
fn seeded_parent_recorder() -> (
    std::sync::Arc<SemanticEdgeRecorder>,
    PathBuf,
    tempfile::TempDir,
) {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let ledger_path = dir.path().join("semantic-edges.jsonl");
    let registered = SemanticEdgeLedgerEvent::SessionRegistered {
        session_id: "parent-lead".to_string(),
        parent_session_id: None,
        spawned_by_request_id: None,
    };
    let started = SemanticEdgeLedgerEvent::RequestStarted {
        request_id: "parent-request-1".to_string(),
        session_id: "parent-lead".to_string(),
        compaction_id: None,
    };
    std::fs::write(
        &ledger_path,
        format!(
            "{}\n{}\n",
            serde_json::to_string(&registered).expect("serialize the registered line"),
            serde_json::to_string(&started).expect("serialize the started line")
        ),
    )
    .expect("write the seeded ledger");
    let recorder = std::sync::Arc::new(SemanticEdgeRecorder::open(SemanticEdgeIdentity {
        session_id: "parent-lead".to_string(),
        ledger_path: Some(ledger_path.clone()),
        parent_session_id: None,
        spawned_by_request_id: None,
    }));
    (recorder, ledger_path, dir)
}

/// The `child_cancelled` lines of one parent ledger: (parent, child,
/// cancelling request, which parent-side action cancelled the run).
fn cancelled_lines(path: &Path) -> Vec<(String, String, String, ChildCancelledReason)> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<SemanticEdgeLedgerEvent>(line.trim()).ok())
        .filter_map(|event| match event {
            SemanticEdgeLedgerEvent::ChildCancelled {
                session_id,
                child_session_id,
                request_id,
                reason,
            } => Some((session_id, child_session_id, request_id, reason)),
            _ => None,
        })
        .collect()
}

/// A user-cancelled run records the cancel edge (nano-rlm #202's
/// `agent.cancel` gap): one parent -> child line anchored to the
/// parent's in-flight request, never a clean disappearance.
#[tokio::test]
async fn a_cancelled_run_records_the_cancel_edge_on_the_parent_ledger() {
    let (follow_up_tx, _follow_up_rx) = mpsc::unbounded_channel();
    let (sessions, _kill_rx) =
        sessions_with_fake_supervisor(follow_up_tx, 10_000, FakeKill::Success, FakeChild::Healthy)
            .await;
    let (recorder, ledger_path, _dir) = seeded_parent_recorder();
    sessions.set_semantic_edges(Some(recorder));
    let handle = spawn_child(&sessions).await;

    assert!(sessions.cancel_child_run(&handle.rlm_child_id).await);

    assert_eq!(
        cancelled_lines(&ledger_path),
        vec![(
            "parent-lead".to_string(),
            "child-file".to_string(),
            "parent-request-1".to_string(),
            ChildCancelledReason::UserCancel
        )],
        "the cancel lands as a parent -> child edge anchored to the cancelling request"
    );
}

/// A delete that kills a live run records the cancel edge (nano-rlm
/// #202's delete gap): a deleted child leaves a cancel line, not a clean
/// disappearance.
#[tokio::test]
async fn a_deleted_running_child_records_the_cancel_edge_on_the_parent_ledger() {
    let (follow_up_tx, _follow_up_rx) = mpsc::unbounded_channel();
    let (sessions, _kill_rx) =
        sessions_with_fake_supervisor(follow_up_tx, 10_000, FakeKill::Success, FakeChild::Healthy)
            .await;
    let (recorder, ledger_path, _dir) = seeded_parent_recorder();
    sessions.set_semantic_edges(Some(recorder));
    let handle = spawn_child(&sessions).await;

    let deleted = sessions
        .delete_subagent(handle.rlm_child_id.clone())
        .await
        .expect("delete the running child");
    assert_eq!(deleted.outcome, Some("deleted"));

    assert_eq!(
        cancelled_lines(&ledger_path),
        vec![(
            "parent-lead".to_string(),
            "child-file".to_string(),
            "parent-request-1".to_string(),
            ChildCancelledReason::ParentDelete
        )],
        "the running child's delete lands as a parent -> child cancel edge"
    );
}

/// A settled child's delete leaves its return alone (PR #3680 review
/// finding): the delete marks only a LIVE run, so a `done` child torn down
/// inside its settle grace still records its `child_returned` edge, and no
/// `child_cancelled` line is written for it.
#[tokio::test]
async fn a_deleted_settled_child_still_records_its_return() {
    let (follow_up_tx, _follow_up_rx) = mpsc::unbounded_channel();
    let (sessions, _kill_rx) =
        sessions_with_fake_supervisor(follow_up_tx, 0, FakeKill::Success, FakeChild::Healthy).await;
    let (recorder, ledger_path, _dir) = seeded_parent_recorder();
    sessions.set_semantic_edges(Some(recorder));
    let handle = spawn_child(&sessions).await;
    // The child committed one request: the return recording reads it.
    std::fs::create_dir_all(&handle.session_dir).expect("child session dir");
    let mut child_ledger = String::new();
    child_ledger.push_str("{\"type\":\"session_registered\",\"session_id\":\"child-file\"}");
    child_ledger.push('\n');
    child_ledger.push_str("{\"type\":\"request_finished\",\"request_id\":\"child-request-1\"}");
    child_ledger.push('\n');
    std::fs::write(
        Path::new(&handle.session_dir).join("semantic-edges.jsonl"),
        child_ledger,
    )
    .expect("write the child ledger");
    sessions.notify_turn_done();
    // The watcher's refresh settles the row `done`; the tail that records
    // the return follows the settle grace.
    let settled = Instant::now() + Duration::from_secs(10);
    loop {
        let entries = sessions.list_subagents().await.expect("child roster");
        if entries.iter().any(|entry| entry.status == "completed") {
            break;
        }
        assert!(Instant::now() < settled, "child never settled: {entries:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Delete inside the grace window: the run already settled, so no cancel
    // is owed and the return must still land.
    sessions
        .delete_subagent(handle.rlm_child_id.clone())
        .await
        .expect("delete the settled child");

    let deadline = Instant::now() + Duration::from_secs(10);
    while returned_children(&ledger_path).is_empty() {
        assert!(
            Instant::now() < deadline,
            "the deleted settled child never recorded its return"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        returned_children(&ledger_path),
        vec!["child-file".to_string()],
        "a settled child's delete leaves its return edge alone"
    );
    assert!(
        cancelled_lines(&ledger_path).is_empty(),
        "a settled child's delete records no cancel line: {:?}",
        cancelled_lines(&ledger_path)
    );
}

/// Only a cut-short run cancels: a delete of an already-settled child
/// records no cancel line (its return line already stands).
#[tokio::test]
async fn a_deleted_settled_child_records_no_cancel_edge() {
    let (follow_up_tx, _follow_up_rx) = mpsc::unbounded_channel();
    let (sessions, _kill_rx) =
        sessions_with_fake_supervisor(follow_up_tx, 0, FakeKill::Success, FakeChild::Healthy).await;
    let (recorder, ledger_path, _dir) = seeded_parent_recorder();
    sessions.set_semantic_edges(Some(recorder));
    let handle = spawn_child(&sessions).await;
    sessions.notify_turn_done();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let entries = sessions.list_subagents().await.expect("child roster");
        if entries.iter().any(|entry| entry.status == "completed") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "child never settled: {entries:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    sessions
        .delete_subagent(handle.rlm_child_id.clone())
        .await
        .expect("delete the settled child");

    assert_eq!(
        cancelled_lines(&ledger_path),
        Vec::new(),
        "a settled child's delete records no cancel edge"
    );
}

/// A close that kills a live run records the cancel edge (nano-rlm
/// #202's killed-child gap): a killed child leaves a cancel line on the
/// parent's ledger, not a clean disappearance.
#[tokio::test]
async fn a_closed_running_child_records_the_cancel_edge_on_the_parent_ledger() {
    let (follow_up_tx, _follow_up_rx) = mpsc::unbounded_channel();
    let (sessions, _kill_rx) =
        sessions_with_fake_supervisor(follow_up_tx, 10_000, FakeKill::Success, FakeChild::Healthy)
            .await;
    let (recorder, ledger_path, _dir) = seeded_parent_recorder();
    sessions.set_semantic_edges(Some(recorder));
    let _handle = spawn_child(&sessions).await;

    sessions
        .close_children(ChildCloseReason::Killed)
        .await
        .expect("close the running child");

    assert_eq!(
        cancelled_lines(&ledger_path),
        vec![(
            "parent-lead".to_string(),
            "child-file".to_string(),
            "parent-request-1".to_string(),
            ChildCancelledReason::CloseKilled
        )],
        "the close's kill lands as a parent -> child cancel edge"
    );
}

/// A daemon lifecycle close (Shutdown: the daemon stops; Replaced: an
/// upgrade) kills running children but records NO `child_cancelled` line
/// (PR #3680 review finding): the close walk is not a parent action, so a
/// permanent cancel line anchored to the parent's stale last request would
/// mislabel every restart or upgrade as a parent cancel — and the
/// at-most-once dedup would make it permanent. Only the session-kill
/// close (`Killed`) is the parent's cancel.
#[tokio::test]
async fn a_lifecycle_close_records_no_cancel_line() {
    for reason in [ChildCloseReason::Shutdown, ChildCloseReason::Replaced] {
        let (follow_up_tx, _follow_up_rx) = mpsc::unbounded_channel();
        let (sessions, _kill_rx) = sessions_with_fake_supervisor(
            follow_up_tx,
            10_000,
            FakeKill::Success,
            FakeChild::Healthy,
        )
        .await;
        let (recorder, ledger_path, _dir) = seeded_parent_recorder();
        sessions.set_semantic_edges(Some(recorder));
        let _handle = spawn_child(&sessions).await;

        sessions
            .close_children(reason)
            .await
            .expect("close the running child");

        assert!(
            cancelled_lines(&ledger_path).is_empty(),
            "a lifecycle close records no cancel line: {:?}",
            cancelled_lines(&ledger_path)
        );
        assert!(
            returned_children(&ledger_path).is_empty(),
            "a lifecycle close records no return line either: {:?}",
            returned_children(&ledger_path)
        );
        // The close still tore the live child down.
        let entries = sessions.list_subagents().await.expect("child roster");
        assert!(
            entries.is_empty() || entries.iter().all(|entry| entry.status == "cancelled"),
            "the lifecycle close tore the running child down: {entries:?}"
        );
    }
}

/// The `child_returned` lines of one parent ledger: the child session ids.
fn returned_children(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<SemanticEdgeLedgerEvent>(line.trim()).ok())
        .filter_map(|event| match event {
            SemanticEdgeLedgerEvent::ChildReturned {
                child_session_id, ..
            } => Some(child_session_id),
            _ => None,
        })
        .collect()
}

/// A refused abort leaves the child live and records no cancel edge (PR
/// #3680 review finding): the ledger mirrors the confirmed effect only, and
/// the row is left live so a later confirmed cancel can still record the
/// parent -> child edge.
#[tokio::test]
async fn a_refused_abort_leaves_the_child_running_and_a_later_cancel_records_the_edge() {
    let (follow_up_tx, _follow_up_rx) = mpsc::unbounded_channel();
    let child_subagents = Arc::new(FakeChildSubagents::default());
    child_subagents.abort_fails.store(true, Ordering::SeqCst);
    let (sessions, _kill_rx) = sessions_with_fake_child_subagents(
        follow_up_tx,
        10_000,
        FakeKill::Success,
        FakeChild::Healthy,
        Arc::clone(&child_subagents),
    )
    .await;
    let (recorder, ledger_path, _dir) = seeded_parent_recorder();
    sessions.set_semantic_edges(Some(recorder));
    let (hook_tx, mut hook_rx) = mpsc::unbounded_channel();
    sessions.set_settle_hook(Arc::new(move || {
        let _ = hook_tx.send(());
    }));
    let rows: Arc<std::sync::Mutex<Vec<Value>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink_rows = Arc::clone(&rows);
    sessions.set_child_update_sink(Arc::new(move |child| {
        sink_rows.lock().unwrap().push(child);
    }));
    let handle = spawn_child(&sessions).await;

    assert!(
        !sessions.cancel_child_run(&handle.rlm_child_id).await,
        "a refused abort answers the confirmed effect: the cancel did not happen"
    );

    // The refused abort never reached the child: the row stays live, so a
    // still-running child is not misreported cancelled.
    let entries = sessions.list_subagents().await.expect("child roster");
    assert_eq!(
        entries[0].status, "running",
        "a refused abort must leave the live child running: {entries:?}"
    );
    assert_eq!(
        cancelled_lines(&ledger_path),
        Vec::new(),
        "a refused abort records no cancel line"
    );
    // And nothing is released: the quiescence barrier still sees the live
    // child, so no settle hook may fire.
    assert!(
        sessions.any_running().await,
        "a refused abort must leave the run unsettled"
    );
    // The restored row is republished: subscribers must not keep showing a
    // live child as cancelled.
    {
        let published = rows.lock().unwrap();
        assert_eq!(
            published.last().and_then(|row| row["status"].as_str()),
            Some("running"),
            "the refused abort must republish the live row: {published:?}"
        );
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(300), hook_rx.recv())
            .await
            .is_err(),
        "a refused abort must not fire the settle hook"
    );

    // A later confirmed cancel records the edge the refused attempt could
    // not: the settle undo left the row live for the retry.
    child_subagents.abort_fails.store(false, Ordering::SeqCst);
    assert!(
        sessions.cancel_child_run(&handle.rlm_child_id).await,
        "the retry claims the still-live row"
    );
    assert_eq!(
        cancelled_lines(&ledger_path),
        vec![(
            "parent-lead".to_string(),
            "child-file".to_string(),
            "parent-request-1".to_string(),
            ChildCancelledReason::UserCancel
        )],
        "the confirmed retry records the cancel edge"
    );
    tokio::time::timeout(Duration::from_secs(5), hook_rx.recv())
        .await
        .expect("the confirmed cancel fires the settle hook")
        .expect("hook channel open");
}

/// A close-killed live run never records a clean return beside its cancel
/// line (PR #3680 review finding): the settle watcher is parked inside
/// its wait slice when the close kills the child, and its post-kill
/// refresh used to re-mark the killed run `done` — appending a
/// `child_returned` line after the cancel line. The close now settles
/// the row `cancelled`, so the parked watcher's tail records nothing.
/// A registry-set `cancelled` survives the watcher's grace re-check (PR
/// #3680 review finding): the watcher parks mid-slice while a user cancel
/// settles the row with its abort in flight; a busy child at the grace
/// re-check used to wipe the registry's settle, refresh the still-live run
/// back to `done`, and record a clean `child_returned` beside the cancel
/// line. The grace re-check now runs before a verdict is written and never
/// wipes one, so the registry's cancelled stands: the cut-short run never
/// records a return, and the roster keeps reporting it cancelled.
#[tokio::test]
async fn a_cancelled_rows_settle_survives_the_watcher_grace_recheck() {
    let (follow_up_tx, _follow_up_rx) = mpsc::unbounded_channel();
    let child_subagents = Arc::new(FakeChildSubagents::default());
    // The child reads busy for the whole cancel window: the parked watcher
    // provably hits its grace re-check with the row already settled
    // `cancelled` by the registry and the child still busy — the exact
    // wipe window.
    child_subagents.live_state.lock().unwrap().replace(json!({
        "isStreaming": true,
        "hasRunningSubagents": false,
        "sessionActions": { "queuedCount": 0 },
    }));
    let (sessions, _kill_rx) = sessions_with_fake_child_subagents(
        follow_up_tx,
        100,
        FakeKill::Success,
        FakeChild::Healthy,
        Arc::clone(&child_subagents),
    )
    .await;
    let (recorder, ledger_path, _dir) = seeded_parent_recorder();
    sessions.set_semantic_edges(Some(recorder));
    let (hook_tx, mut hook_rx) = mpsc::unbounded_channel();
    sessions.set_settle_hook(Arc::new(move || {
        let _ = hook_tx.send(());
    }));
    let handle = spawn_child(&sessions).await;
    // The child committed one request before the cancel cut it short (the
    // wrongly-recorded return would read this line).
    std::fs::create_dir_all(&handle.session_dir).expect("child session dir");
    let mut child_ledger = String::new();
    child_ledger.push_str("{\"type\":\"session_registered\",\"session_id\":\"child-file\"}");
    child_ledger.push('\n');
    child_ledger.push_str("{\"type\":\"request_finished\",\"request_id\":\"child-request-1\"}");
    child_ledger.push('\n');
    std::fs::write(
        Path::new(&handle.session_dir).join("semantic-edges.jsonl"),
        child_ledger,
    )
    .expect("write the child ledger");
    sessions.notify_turn_done();

    assert!(
        sessions.cancel_child_run(&handle.rlm_child_id).await,
        "the confirmed cancel claims the running child"
    );

    // Hold the busy state through at least two post-cancel watcher slices
    // (each wait_for_idle is one slice): every post-cancel slice observes
    // the registry-set `cancelled` while the child still reads busy — the
    // exact grace re-check window — so the buggy unconditional wipe fires
    // here deterministically. Only then let the run read idle.
    let slices_before_cancel = child_subagents.quiescent_waits.load(Ordering::SeqCst);
    let cancelled_and_busy = Instant::now() + Duration::from_secs(15);
    while child_subagents.quiescent_waits.load(Ordering::SeqCst) < slices_before_cancel + 2 {
        assert!(
            Instant::now() < cancelled_and_busy,
            "the watcher never re-checked the cancelled row while busy"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    child_subagents.live_state.lock().unwrap().take();

    // The cancel path fires the hook, the watcher's settle tail fires it
    // again once the child reads idle; the second fire bounds the tail.
    let mut hook_fires = 0;
    while hook_fires < 2 {
        tokio::time::timeout(Duration::from_secs(15), hook_rx.recv())
            .await
            .expect("the cancel and the watcher's tail each fire the hook")
            .expect("hook channel open");
        hook_fires += 1;
    }

    assert_eq!(
        cancelled_lines(&ledger_path),
        vec![(
            "parent-lead".to_string(),
            "child-file".to_string(),
            "parent-request-1".to_string(),
            ChildCancelledReason::UserCancel
        )],
        "the confirmed cancel records exactly one cancel line"
    );
    assert!(
        returned_children(&ledger_path).is_empty(),
        "a cancel-cut run never records a child_returned line: {:?}",
        returned_children(&ledger_path)
    );
    let entries = sessions.list_subagents().await.expect("child roster");
    assert_eq!(
        entries[0].status, "cancelled",
        "the cancelled row stays cancelled after the watcher's pass: {entries:?}"
    );
}

/// A confirmed cancel does not always stop the run (an abort that reached the
/// idle worker before its task turn started): a cancelled row whose child
/// reads idle once and then busy keeps its watcher, so the settle tail waits
/// for the run to stop.
#[tokio::test]
async fn a_cancelled_child_reading_idle_once_keeps_its_watcher() {
    let (follow_up_tx, _follow_up_rx) = mpsc::unbounded_channel();
    let child_subagents = Arc::new(FakeChildSubagents::default());
    child_subagents.live_state.lock().unwrap().replace(json!({
        "isStreaming": true,
        "hasRunningSubagents": false,
        "sessionActions": { "queuedCount": 0 },
    }));
    let (sessions, _kill_rx) = sessions_with_fake_child_subagents(
        follow_up_tx,
        100,
        FakeKill::Success,
        FakeChild::Healthy,
        Arc::clone(&child_subagents),
    )
    .await;
    let (hook_tx, mut hook_rx) = mpsc::unbounded_channel();
    sessions.set_settle_hook(Arc::new(move || {
        let _ = hook_tx.send(());
    }));
    let handle = spawn_child(&sessions).await;
    assert!(sessions.cancel_child_run(&handle.rlm_child_id).await);
    tokio::time::timeout(Duration::from_secs(5), hook_rx.recv())
        .await
        .expect("the confirmed cancel fires the settle hook")
        .expect("hook channel open");

    child_subagents
        .scripted_states
        .lock()
        .unwrap()
        .push_back(json!({
            "isStreaming": false,
            "hasRunningSubagents": false,
            "sessionActions": { "queuedCount": 0 },
        }));
    let deadline = Instant::now() + Duration::from_secs(10);
    while !child_subagents.scripted_states.lock().unwrap().is_empty() {
        assert!(
            Instant::now() < deadline,
            "the watcher never read the idle blip"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // The watcher's next idle-wait slice proves it kept watching.
    let slices = child_subagents.quiescent_waits.load(Ordering::SeqCst);
    while child_subagents.quiescent_waits.load(Ordering::SeqCst) == slices {
        assert!(
            Instant::now() < deadline,
            "the watcher stopped watching the still-running cancelled child"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        hook_rx.try_recv().is_err(),
        "the settle tail must wait for the cancelled run to stop"
    );
}

#[tokio::test]
async fn a_close_killed_child_never_records_a_clean_return() {
    let (follow_up_tx, _follow_up_rx) = mpsc::unbounded_channel();
    let child_subagents = Arc::new(FakeChildSubagents::default());
    // A live grandchild holds the watcher's wait slice open indefinitely,
    // so the close provably lands on a watcher parked mid-wait.
    child_subagents.running.store(true, Ordering::SeqCst);
    let (sessions, _kill_rx) = sessions_with_fake_child_subagents(
        follow_up_tx,
        100,
        FakeKill::Success,
        FakeChild::Healthy,
        Arc::clone(&child_subagents),
    )
    .await;
    let (recorder, ledger_path, _dir) = seeded_parent_recorder();
    sessions.set_semantic_edges(Some(recorder));
    let (hook_tx, mut hook_rx) = mpsc::unbounded_channel();
    sessions.set_settle_hook(Arc::new(move || {
        let _ = hook_tx.send(());
    }));
    let handle = spawn_child(&sessions).await;
    // The child committed one request before the close cut it short (its
    // own ledger carries the line the parent's return recording reads).
    std::fs::create_dir_all(&handle.session_dir).expect("child session dir");
    let mut child_ledger = String::new();
    child_ledger.push_str("{\"type\":\"session_registered\",\"session_id\":\"child-file\"}");
    child_ledger.push('\n');
    child_ledger.push_str("{\"type\":\"request_finished\",\"request_id\":\"child-request-1\"}");
    child_ledger.push('\n');
    std::fs::write(
        Path::new(&handle.session_dir).join("semantic-edges.jsonl"),
        child_ledger,
    )
    .expect("write the child ledger");
    sessions.notify_turn_done();
    // Wait until the watcher is provably parked inside its held quiescence
    // wait (the fake counts them), never on one still starting.
    let parked = Instant::now() + Duration::from_secs(10);
    while child_subagents.quiescent_waits.load(Ordering::SeqCst) == 0 {
        assert!(
            Instant::now() < parked,
            "the watcher never parked in its wait slice"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    sessions
        .close_children(ChildCloseReason::Killed)
        .await
        .expect("close the running child");
    // Release the parked watcher: its wait slice answers, its refresh runs,
    // and its settle tail fires the hook — the return recording precedes
    // the hook in that tail, so the hook bounds the assertion.
    child_subagents.running.store(false, Ordering::SeqCst);
    tokio::time::timeout(Duration::from_secs(15), hook_rx.recv())
        .await
        .expect("the parked watcher runs its settle tail")
        .expect("hook channel open");

    assert_eq!(
        cancelled_lines(&ledger_path),
        vec![(
            "parent-lead".to_string(),
            "child-file".to_string(),
            "parent-request-1".to_string(),
            ChildCancelledReason::CloseKilled
        )],
        "the close's kill records the cancel line"
    );
    assert!(
        returned_children(&ledger_path).is_empty(),
        "a close-killed run never records a child_returned line: {:?}",
        returned_children(&ledger_path)
    );
}

/// A target whose delete receipt already returned resolves immediately to the settled cancelled
/// envelope without spending the timeout budget; unknown selectors keep erroring.
#[tokio::test]
async fn collect_answers_a_just_deleted_target_with_the_cancelled_envelope() {
    let (follow_up_tx, _follow_up_rx) = mpsc::unbounded_channel();
    let (sessions, _kill_rx) =
        sessions_with_fake_supervisor(follow_up_tx, 0, FakeKill::Success, FakeChild::Healthy).await;
    let handle = spawn_child(&sessions).await;
    sessions.notify_turn_done();
    // The child settles with its final answer before the delete.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let entries = sessions.list_subagents().await.expect("child roster");
        if entries.iter().any(|entry| entry.status == "completed") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "child never settled: {entries:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    sessions
        .delete_subagent(handle.rlm_child_id.clone())
        .await
        .expect("delete the settled child");

    let results = sessions
        .collect(vec![handle.rlm_child_id.clone()], 0, false)
        .await
        .expect("collect the deleted child by id");
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].rlm_child_id, handle.rlm_child_id);
    assert_eq!(results[0].session_name.as_deref(), Some("f20-worker"));
    assert_eq!(results[0].status, "cancelled");
    assert!(results[0].settled);
    assert_eq!(results[0].factory_task_busy, None);
    assert_eq!(
        results[0].error.as_deref(),
        Some("Deleted by parent orchestrator")
    );
    let results = sessions
        .collect(vec!["f20-worker".to_string()], 0, false)
        .await
        .expect("collect the deleted child by name");
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].rlm_child_id, handle.rlm_child_id);
    assert_eq!(results[0].status, "cancelled");
    assert!(results[0].settled);
    let missing = sessions
        .collect(vec!["ghost".to_string()], 0, false)
        .await
        .expect_err("an unknown selector still errors");
    assert_eq!(
        missing.to_string(),
        "No direct RLM child matches \"ghost\" in the current parent session"
    );
    // Retirement is idempotent (the M5 class): a re-delete of the same
    // selector answers from the tombstone with the row's status at its
    // delete, never the old "no longer resolves" miss.
    let redeleted = sessions
        .delete_subagent("f20-worker".to_string())
        .await
        .expect("the re-delete of a retired child is idempotent");
    assert_eq!(redeleted.outcome, Some("deleted"));
    assert_eq!(redeleted.subagent.status, "completed");
    assert_eq!(redeleted.subagent.session_name, "f20-worker");
    // A genuinely unknown selector keeps its miss.
    let gone = sessions
        .delete_subagent("ghost".to_string())
        .await
        .expect_err("an unknown selector still errors");
    assert_eq!(
        gone.to_string(),
        "No direct RLM subagent matches \"ghost\" in the current parent session"
    );
}

/// The M5 pin: a settled (terminal) child's delete releases its name slot —
/// a same-name spawn admits again — and the delete of a settled child
/// returns the terminal row instead of erroring.
#[tokio::test]
async fn a_deleted_settled_child_releases_its_name_slot_and_deletes_idempotently() {
    let (follow_up_tx, _follow_up_rx) = mpsc::unbounded_channel();
    let (sessions, _kill_rx) =
        sessions_with_fake_supervisor(follow_up_tx, 0, FakeKill::Success, FakeChild::Healthy).await;
    let handle = spawn_child(&sessions).await;
    sessions.notify_turn_done();
    // The child settles before the delete (a terminal-status row).
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let entries = sessions.list_subagents().await.expect("child roster");
        if entries.iter().any(|entry| entry.status == "completed") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "child never settled: {entries:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let deleted = sessions
        .delete_subagent(handle.rlm_child_id.clone())
        .await
        .expect("delete the settled child");
    assert_eq!(deleted.subagent.status, "completed");

    // The name slot is released: the supervisor admits a same-name spawn.
    let respawned = spawn_child(&sessions).await;
    assert_eq!(respawned.name, "f20-worker");

    // Deleting a child whose run was cancelled (the factory's stop pass)
    // reports the cancelled row, and a second delete of it is idempotent.
    // The cancel lands before the turn-done notification, so the respawned
    // child is provably still running when it is cut short.
    assert!(
        sessions.cancel_child_run(&respawned.rlm_child_id).await,
        "cancel the respawned child"
    );
    let cancelled_delete = sessions
        .delete_subagent(respawned.rlm_child_id.clone())
        .await
        .expect("delete the cancelled child");
    assert_eq!(cancelled_delete.subagent.status, "cancelled");
    let again = sessions
        .delete_subagent(respawned.rlm_child_id.clone())
        .await
        .expect("the second delete of the cancelled child is idempotent");
    assert_eq!(again.subagent.status, "cancelled");
}

/// The exit capture (the M4 seam): an unreachable child settles `error`
/// through the give-up, but its last assistant text still lands on the row —
/// the live read first, the durable session file second — so the parent-side
/// reader (the factory's provisional answer) sees the child's final say, not
/// a bare failure row.
#[tokio::test(start_paused = true)]
async fn a_failed_settle_captures_the_childs_last_assistant_text() {
    tokio::spawn(async {
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        loop {
            tick.tick().await;
        }
    });
    let (follow_up_tx, _follow_up_rx) = mpsc::unbounded_channel();
    let (sessions, _kill_rx) =
        sessions_with_fake_supervisor(follow_up_tx, 0, FakeKill::Success, FakeChild::Unreachable)
            .await;
    let handle = spawn_child(&sessions).await;
    let settled = sessions.settle_notified();
    sessions.notify_turn_done();
    tokio::time::timeout(Duration::from_secs(3_600), settled)
        .await
        .expect("the unreachable give-up settles the child as failed");
    let results = sessions
        .collect(vec![handle.rlm_child_id.clone()], 0, false)
        .await
        .expect("collect the failed child");
    assert_eq!(results[0].status, "error");
    assert_eq!(
        results[0].answer_preview.as_deref(),
        Some("the child final answer"),
        "the exit capture preserved the last assistant text on the failed row"
    );
    assert_eq!(
        results[0].answer_text.as_deref(),
        Some("the child final answer"),
        "the binding lane carries the exit capture"
    );
}

/// Review finding (PR #3462): a `None` first answer capture (the settle
/// raced the worker's answer hand-off) FROZE the row empty — the capture fill
/// only ran while the settle verdict was unset, so no later refresh could
/// deliver the text and every re-collect answered the same empty envelope. The
/// fill now runs on every refresh: it writes only when the fresh round trip
/// produced a text AND the row has no answer yet.
#[tokio::test]
async fn a_none_first_answer_capture_recovers_on_a_later_collect() {
    let (follow_up_tx, _follow_up_rx) = mpsc::unbounded_channel();
    let (sessions, _kill_rx) =
        sessions_with_fake_supervisor(follow_up_tx, 0, FakeKill::Success, FakeChild::TextLate)
            .await;
    let handle = spawn_child(&sessions).await;
    sessions.notify_turn_done();
    // The watcher's settle refresh consumed the empty first answer read and
    // settled the child with no captured answer.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let entries = sessions.list_subagents().await.expect("child roster");
        if entries.iter().any(|entry| entry.status == "completed") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "child never settled: {entries:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // A later collect refreshes the row and the answer lands: the settle
    // verdict is one-shot, the capture is not.
    let results = sessions
        .collect(vec![handle.rlm_child_id.clone()], 0, false)
        .await
        .expect("collect the settled child");
    assert_eq!(results[0].status, "done");
    assert_eq!(
        results[0].answer_text.as_deref(),
        Some("the child final answer"),
        "the late answer must land after the empty first capture"
    );
    assert_eq!(
        results[0].answer_preview.as_deref(),
        Some("the child final answer")
    );
}

/// The collect envelope carries the settled child's full final answer as its
/// binding lane (the factory's output capture binds the whole fenced JSON from
/// it), while the roster preview stays the compact form; the deleted envelope's
/// binding lane is empty (the tombstone only keeps the preview).
#[tokio::test]
async fn collect_carries_the_full_answer_text_of_a_settled_child() {
    let (follow_up_tx, _follow_up_rx) = mpsc::unbounded_channel();
    let (sessions, _kill_rx) =
        sessions_with_fake_supervisor(follow_up_tx, 0, FakeKill::Success, FakeChild::Healthy).await;
    let handle = spawn_child(&sessions).await;
    sessions.notify_turn_done();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let entries = sessions.list_subagents().await.expect("child roster");
        if entries.iter().any(|entry| entry.status == "completed") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "child never settled: {entries:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let results = sessions
        .collect(vec![handle.rlm_child_id.clone()], 0, false)
        .await
        .expect("collect the settled child");
    assert_eq!(
        results[0].answer_preview.as_deref(),
        Some("the child final answer")
    );
    assert_eq!(
        results[0].answer_text.as_deref(),
        Some("the child final answer"),
        "the binding lane carries the full final answer"
    );
    sessions
        .delete_subagent(handle.rlm_child_id.clone())
        .await
        .expect("delete the settled child");
    let deleted = sessions
        .collect(vec![handle.rlm_child_id.clone()], 0, false)
        .await
        .expect("collect the deleted child");
    assert_eq!(
        deleted[0].answer_preview.as_deref(),
        Some("the child final answer")
    );
    assert_eq!(
        deleted[0].answer_text, None,
        "the tombstone carries no binding lane"
    );
}

/// The inactive delete (a settled retained child) leaves the same tombstone as the live delete, so
/// `collect` answers a just-deleted selector with the settled cancelled envelope.
#[tokio::test]
async fn collect_answers_the_cancelled_envelope_after_an_inactive_delete() {
    let (follow_up_tx, _follow_up_rx) = mpsc::unbounded_channel();
    let (sessions, _kill_rx) =
        sessions_with_fake_supervisor(follow_up_tx, 0, FakeKill::Success, FakeChild::Healthy).await;
    let handle = spawn_child(&sessions).await;
    sessions.notify_turn_done();
    // The inactive delete requires a settled child (a running child
    // answers "running").
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let entries = sessions.list_subagents().await.expect("child roster");
        if entries.iter().any(|entry| entry.status == "completed") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "child never settled: {entries:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let outcome = sessions
        .delete_inactive_subagent(&handle.rlm_child_id)
        .await
        .expect("inactive delete");
    assert_eq!(outcome, "deleted");

    let results = sessions
        .collect(vec![handle.rlm_child_id.clone()], 0, false)
        .await
        .expect("collect the inactive-deleted child");
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].rlm_child_id, handle.rlm_child_id);
    assert_eq!(results[0].status, "cancelled");
    assert!(results[0].settled);
    assert_eq!(
        results[0].error.as_deref(),
        Some("Deleted by parent orchestrator")
    );
}

/// A child that already settled never re-scores as an error when its worker leaves afterward; a
/// still-RUNNING child does (the crash class the error verdict exists for).
#[test]
fn an_already_settled_child_never_re_scores_as_an_unreachable_error() {
    let base = || ChildRecord {
        rlm_child_id: "child-id".to_string(),
        session_name: "lane".to_string(),
        active_session_id: "child-live".to_string(),
        session_id: Some("child-file".to_string()),
        session_dir: "/tmp".to_string(),
        model: String::new(),
        label: "task".to_string(),
        started_at_ms: 0,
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
        factory: false,
        factory_task_busy: None,
        refine_child: false,
        retirement: Retirement::live(),
        session_file: None,
        last_emitted_status: None,
        last_published_outcome: None,
        outcome_publish_lock: std::sync::Arc::new(tokio::sync::Mutex::new(())),
        rename_lock: std::sync::Arc::new(tokio::sync::Mutex::new(())),
    };
    // A running child that goes unreachable is the error class.
    assert!(super::lifecycle::should_mark_error(&base()));
    // A settled child keeps its positive verdict.
    let mut settled = base();
    settled.run.apply(RunEvent::IdleRead {
        final_turn_error: None,
    });
    assert!(
        !super::lifecycle::should_mark_error(&settled),
        "an idle-passivated (or post-settle crashed) child keeps its settled verdict"
    );
    // A parent-closed child and a noticed child never re-score.
    let mut closed = base();
    closed
        .retirement
        .apply(super::retirement::RetirementEvent::BeginClose);
    assert!(!super::lifecycle::should_mark_error(&closed));
    let mut noticed = base();
    noticed.notice_delivered = true;
    assert!(!super::lifecycle::should_mark_error(&noticed));
}

/// The unreachable give-up's exit capture is a wasted round trip when a
/// captured answer already stands (a child that settled, went busy again
/// on a queued continuation, then lost its worker): the record keeps its
/// capture, so the fetched text could never land. The give-up must skip
/// the capture entirely — zero `get_last_assistant_text` reads, the
/// standing capture unchanged.
#[tokio::test]
async fn the_unreachable_give_up_skips_the_exit_capture_when_a_capture_stands() {
    let (follow_up_tx, _follow_up_rx) = mpsc::unbounded_channel();
    let child_subagents = Arc::new(FakeChildSubagents::default());
    let (sessions, _kill_rx) = sessions_with_fake_child_subagents(
        follow_up_tx,
        0,
        FakeKill::Success,
        FakeChild::Unreachable,
        Arc::clone(&child_subagents),
    )
    .await;
    let record = Arc::new(tokio::sync::Mutex::new(ChildRecord {
        rlm_child_id: "child-id".to_string(),
        session_name: "lane".to_string(),
        active_session_id: "child-live".to_string(),
        session_id: Some("child-file".to_string()),
        session_dir: "/tmp".to_string(),
        model: String::new(),
        label: "task".to_string(),
        started_at_ms: 0,
        run: RunState::admitted(),
        decision_child: false,
        answer_preview: Some("the captured say".to_string()),
        answer_text: Some("the captured say".to_string()),
        answer_captured: true,
        replied_since_task: false,
        progress_note: None,
        tool_use_count: None,
        input_tokens: None,
        output_tokens: None,
        cost_usd: None,
        live_observation: None,
        direct_observation: Arc::new(Mutex::new(())),
        notice_delivered: false,
        factory: false,
        factory_task_busy: None,
        refine_child: false,
        retirement: Retirement::live(),
        session_file: Some(
            std::env::temp_dir()
                .join(format!(
                    "pa-rlm-watch-skip-{}.jsonl",
                    uuid::Uuid::new_v4().simple()
                ))
                .to_string_lossy()
                .to_string(),
        ),
        last_emitted_status: None,
        last_published_outcome: None,
        outcome_publish_lock: std::sync::Arc::new(tokio::sync::Mutex::new(())),
        rename_lock: std::sync::Arc::new(tokio::sync::Mutex::new(())),
    }));
    let claimed = sessions
        .inner
        .settle_failed(&record, "Child worker unreachable".to_string())
        .await;
    assert!(claimed, "the give-up claims the settle");
    assert_eq!(
        child_subagents.answer_reads.load(Ordering::SeqCst),
        0,
        "no exit-capture round trip may run while a captured answer stands"
    );
    let record = record.lock().await;
    assert_eq!(record.run.status(), "error");
    assert_eq!(record.answer_preview.as_deref(), Some("the captured say"));
    assert_eq!(record.answer_text.as_deref(), Some("the captured say"));
    assert!(record.answer_captured);
}

#[test]
fn a_close_takes_over_a_delete_interrupted_before_its_kill_outcome() {
    use super::retirement::RetirementEvent;
    let mut retirement = Retirement::live();
    retirement.apply(RetirementEvent::BeginDelete);
    assert!(retirement.apply(RetirementEvent::BeginClose));
    assert!(retirement.closed_by_parent());
}

#[tokio::test]
async fn semantic_edge_child_roots_include_live_and_deleted_children() {
    use super::retirement::{RetirementEvent, RetirementIntent};

    let (follow_up_tx, _follow_up_rx) = mpsc::unbounded_channel();
    let child_subagents = Arc::new(FakeChildSubagents::default());
    let (sessions, _kill_rx) = sessions_with_fake_child_subagents(
        follow_up_tx,
        0,
        FakeKill::Success,
        FakeChild::Unreachable,
        child_subagents,
    )
    .await;

    let live = Arc::new(tokio::sync::Mutex::new(ChildRecord {
        rlm_child_id: "sub-live".to_string(),
        session_name: "live".to_string(),
        active_session_id: "active-live".to_string(),
        session_id: Some("sess-live".to_string()),
        session_dir: "/tmp/semantic-edges-live".to_string(),
        model: String::new(),
        label: "live".to_string(),
        started_at_ms: 0,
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
    let deleted = Arc::new(tokio::sync::Mutex::new(ChildRecord {
        rlm_child_id: "sub-deleted".to_string(),
        session_name: "deleted".to_string(),
        active_session_id: "active-deleted".to_string(),
        session_id: Some("sess-deleted".to_string()),
        session_dir: "/tmp/semantic-edges-deleted".to_string(),
        model: String::new(),
        label: "deleted".to_string(),
        started_at_ms: 0,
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
    {
        let mut children = sessions.inner.children.lock().await;
        children.push(Arc::clone(&live));
        children.push(Arc::clone(&deleted));
    }

    // Retire `deleted` through `finish_retirement`: it leaves `child_snapshots()`
    // but must remain visible to `semantic_edge_child_roots()`.
    {
        let mut row = deleted.lock().await;
        assert!(row.retirement.apply(RetirementEvent::BeginDelete));
        assert!(row
            .retirement
            .apply(RetirementEvent::KillConfirmed(RetirementIntent::Delete {
                was_running: true,
            })));
    }
    sessions.inner.finish_retirement(&deleted).await;

    let snapshots = sessions.child_snapshots().await;
    assert_eq!(snapshots.len(), 1);
    assert_eq!(snapshots[0]["id"], json!("sub-live"));

    let roots = sessions.semantic_edge_child_roots().await;
    assert_eq!(
        roots,
        vec![
            (
                PathBuf::from("/tmp/semantic-edges-live"),
                Some("sess-live".to_string()),
            ),
            (
                PathBuf::from("/tmp/semantic-edges-deleted"),
                Some("sess-deleted".to_string()),
            ),
        ]
    );
}

#[cfg(unix)]
#[tokio::test]
async fn publish_child_outcome_retries_after_failure_and_serializes_concurrent_updates() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;

    let dir = tempfile::tempdir().unwrap();
    let socket_path = dir.path().join("mock-supervisor.sock");
    let link = Arc::new(crate::supervisor_link::SupervisorLink::new(
        socket_path.clone(),
    ));
    let sessions = SupervisorChildSessions::new(
        link,
        dir.path().join("agent"),
        "parent-1".to_string(),
        Arc::new(crate::model_allowlist::ModelRefusalTelemetry::new(
            dir.path().join("agent"),
            true,
        )),
        "tok-1".to_string(),
    );
    let record = Arc::new(Mutex::new(ChildRecord {
        rlm_child_id: "c-order".to_string(),
        session_name: "ordered".to_string(),
        active_session_id: "a-order".to_string(),
        session_id: Some("s-order".to_string()),
        session_dir: dir.path().to_string_lossy().to_string(),
        model: "p/m".to_string(),
        label: "ordered".to_string(),
        started_at_ms: 0,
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
        factory: false,
        factory_task_busy: None,
        refine_child: false,
        retirement: Retirement::live(),
        session_file: Some(dir.path().join("child.jsonl").to_string_lossy().to_string()),
        last_emitted_status: None,
        last_published_outcome: None,
        outcome_publish_lock: std::sync::Arc::new(tokio::sync::Mutex::new(())),
        rename_lock: std::sync::Arc::new(tokio::sync::Mutex::new(())),
    }));

    // 1. Seed a prior cached acknowledgement, then publish before any supervisor
    //    listens: the failed RPC must clear `last_published_outcome` so a retry
    //    or rollback to a prior state still delivers (and must not spawn any
    //    background sleep-retry task).
    record.lock().await.last_published_outcome = Some(PublishedChildOutcome {
        epoch: 0,
        active_session_id: "a-order".to_string(),
        session_file: Some(dir.path().join("child.jsonl").to_string_lossy().to_string()),
        session_id: Some("s-order".to_string()),
        outcome: pa_types::daemon::agent_roster::ChildOutcomeSummary {
            task_state: "cancelled".to_string(),
            replied_since_task: false,
            answer_preview: None,
            error: None,
        },
    });
    assert!(!sessions.inner.publish_child_outcome_once(&record).await);
    assert!(
        record.lock().await.last_published_outcome.is_none(),
        "failed publish must clear cached acknowledgement for retry/rollback"
    );

    // 2. Start a concurrent mock supervisor that spawns a handler per accepted
    //    connection so a second connection is accepted immediately even while
    //    the first RPC is held open on `release_first_rx`. Without
    //    `outcome_publish_lock`, the concurrent `completed` publish connects
    //    and is recorded immediately, driving `received.len()` and
    //    `max_in_flight` to 2.
    let listener = UnixListener::bind(&socket_path).unwrap();
    let (first_seen_tx, first_seen_rx) = tokio::sync::oneshot::channel::<()>();
    let (release_first_tx, release_first_rx) = tokio::sync::oneshot::channel::<()>();
    let (all_done_tx, all_done_rx) = tokio::sync::oneshot::channel::<()>();
    let received: Arc<std::sync::Mutex<Vec<Value>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let in_flight = Arc::new(AtomicUsize::new(0));
    let max_in_flight = Arc::new(AtomicUsize::new(0));
    let server = tokio::spawn({
        let received = Arc::clone(&received);
        let in_flight = Arc::clone(&in_flight);
        let max_in_flight = Arc::clone(&max_in_flight);
        async move {
            let mut first_seen_tx = Some(first_seen_tx);
            let mut release_first_rx = Some(release_first_rx);
            let mut handlers = Vec::new();
            for req_idx in 0..2 {
                let (stream, _) = listener.accept().await.unwrap();
                let received = Arc::clone(&received);
                let in_flight = Arc::clone(&in_flight);
                let max_in_flight = Arc::clone(&max_in_flight);
                let seen_tx = if req_idx == 0 {
                    first_seen_tx.take()
                } else {
                    None
                };
                let release_rx = if req_idx == 0 {
                    release_first_rx.take()
                } else {
                    None
                };
                handlers.push(tokio::spawn(async move {
                    let current = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                    max_in_flight.fetch_max(current, Ordering::SeqCst);
                    let (read_half, mut write_half) = stream.into_split();
                    write_half
                        .write_all(b"{\"type\":\"daemon_hello\",\"version\":1}\n")
                        .await
                        .unwrap();
                    let mut reader = BufReader::new(read_half);
                    let mut frame = String::new();
                    reader.read_line(&mut frame).await.unwrap();
                    let msg: Value = serde_json::from_str(frame.trim()).unwrap();
                    received.lock().unwrap().push(msg.clone());
                    if let Some(tx) = seen_tx {
                        let _ = tx.send(());
                    }
                    if let Some(rx) = release_rx {
                        let _ = rx.await;
                    }
                    let id = msg.get("id").and_then(Value::as_str).unwrap_or("1");
                    let reply = json!({
                        "type": "response",
                        "id": id,
                        "command": "worker_child_outcome",
                        "success": true,
                    });
                    write_half
                        .write_all(format!("{reply}\n").as_bytes())
                        .await
                        .unwrap();
                    in_flight.fetch_sub(1, Ordering::SeqCst);
                }));
            }
            for handler in handlers {
                handler.await.unwrap();
            }
            let _ = all_done_tx.send(());
        }
    });

    // Launch first publish ("running"); it retries cleanly after the earlier failure.
    let p1 = tokio::spawn({
        let inner = Arc::clone(&sessions.inner);
        let record = Arc::clone(&record);
        async move {
            assert!(inner.publish_child_outcome_once(&record).await);
        }
    });
    first_seen_rx.await.unwrap();

    // While the "running" RPC is held open (and the concurrent accept loop is
    // free to accept connection #2), transition to "completed" and launch a
    // concurrent publish.
    {
        let mut guard = record.lock().await;
        guard.run.apply(RunEvent::IdleRead {
            final_turn_error: None,
        });
    }
    let p2 = tokio::spawn({
        let inner = Arc::clone(&sessions.inner);
        let record = Arc::clone(&record);
        async move {
            assert!(inner.publish_child_outcome_once(&record).await);
        }
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        received.lock().unwrap().len(),
        1,
        "second publish must block on outcome_publish_lock while first RPC is in flight"
    );
    assert_eq!(
        max_in_flight.load(Ordering::SeqCst),
        1,
        "server must never observe overlapping publishes for the same child"
    );

    let _ = release_first_tx.send(());
    p1.await.unwrap();
    p2.await.unwrap();
    tokio::time::timeout(Duration::from_secs(3), all_done_rx)
        .await
        .expect("both serialized publishes handled")
        .unwrap();
    server.await.unwrap();

    assert_eq!(max_in_flight.load(Ordering::SeqCst), 1);
    let messages = received.lock().unwrap();
    let states: Vec<&str> = messages
        .iter()
        .filter_map(|m| m["command"]["outcome"]["taskState"].as_str())
        .collect();
    assert_eq!(states, vec!["running", "completed"]);
    assert_eq!(
        messages[1]["command"]["childSessionFile"],
        json!(dir.path().join("child.jsonl").to_string_lossy())
    );
    assert_eq!(messages[1]["command"]["childSessionId"], json!("s-order"));
}

#[cfg(unix)]
#[tokio::test]
async fn republish_outcomes_after_registration_replays_settled_child_via_background_queue() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;

    let dir = tempfile::tempdir().unwrap();
    let socket_path = dir.path().join("mock-supervisor-republish.sock");
    let listener = UnixListener::bind(&socket_path).unwrap();
    let (first_seen_tx, first_seen_rx) = tokio::sync::oneshot::channel::<()>();
    let (release_first_tx, release_first_rx) = tokio::sync::oneshot::channel::<()>();
    let (done_tx, done_rx) = tokio::sync::oneshot::channel::<Vec<Value>>();
    let server = tokio::spawn(async move {
        let mut received = Vec::new();
        let mut first_seen_tx = Some(first_seen_tx);
        let mut release_first_rx = Some(release_first_rx);
        for req_idx in 0..2 {
            let (stream, _) = listener.accept().await.unwrap();
            let (read_half, mut write_half) = stream.into_split();
            write_half
                .write_all(b"{\"type\":\"daemon_hello\",\"version\":1}\n")
                .await
                .unwrap();
            let mut reader = BufReader::new(read_half);
            let mut frame = String::new();
            reader.read_line(&mut frame).await.unwrap();
            let msg: Value = serde_json::from_str(frame.trim()).unwrap();
            let id = msg
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("1")
                .to_string();
            received.push(msg);
            if req_idx == 0 {
                if let Some(tx) = first_seen_tx.take() {
                    let _ = tx.send(());
                }
                if let Some(rx) = release_first_rx.take() {
                    let _ = rx.await;
                }
            }
            let reply = json!({
                "type": "response",
                "id": id,
                "command": "worker_child_outcome",
                "success": true,
            });
            write_half
                .write_all(format!("{reply}\n").as_bytes())
                .await
                .unwrap();
        }
        let _ = done_tx.send(received);
    });

    let link = Arc::new(crate::supervisor_link::SupervisorLink::new(socket_path));
    let sessions = SupervisorChildSessions::new(
        link,
        dir.path().join("agent"),
        "parent-repub".to_string(),
        Arc::new(crate::model_allowlist::ModelRefusalTelemetry::new(
            dir.path().join("agent"),
            true,
        )),
        "tok-repub".to_string(),
    );
    let mut run = RunState::admitted();
    run.apply(RunEvent::IdleRead {
        final_turn_error: None,
    });
    let record = Arc::new(Mutex::new(ChildRecord {
        rlm_child_id: "c-repub".to_string(),
        session_name: "repub".to_string(),
        active_session_id: "a-repub".to_string(),
        session_id: Some("s-repub".to_string()),
        session_dir: dir.path().to_string_lossy().to_string(),
        model: "p/m".to_string(),
        label: "repub".to_string(),
        started_at_ms: 0,
        run,
        decision_child: false,
        answer_preview: Some("done".to_string()),
        answer_text: None,
        answer_captured: false,
        replied_since_task: true,
        progress_note: None,
        tool_use_count: None,
        input_tokens: None,
        output_tokens: None,
        cost_usd: None,
        live_observation: None,
        direct_observation: Arc::new(Mutex::new(())),
        notice_delivered: false,
        factory: false,
        factory_task_busy: None,
        refine_child: false,
        retirement: Retirement::live(),
        session_file: Some(dir.path().join("repub.jsonl").to_string_lossy().to_string()),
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

    // `emit_child_update` enqueues onto the background consumer and returns
    // immediately even while the supervisor holds the first RPC open.
    tokio::time::timeout(
        Duration::from_millis(200),
        sessions.inner.emit_child_update(&record),
    )
    .await
    .expect("emit_child_update must not block on supervisor RPC");
    first_seen_rx.await.unwrap();
    let _ = release_first_tx.send(());

    // Wait for the first delivery to commit its epoch-0 acknowledgement.
    for _ in 0..100 {
        if record.lock().await.last_published_outcome.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        record
            .lock()
            .await
            .last_published_outcome
            .as_ref()
            .map(|p| p.epoch),
        Some(0)
    );

    // Simulating worker (re-)registration bumps the epoch and replays the
    // settled outcome even though the child record itself did not change.
    sessions.republish_outcomes_after_registration();

    let received = tokio::time::timeout(Duration::from_secs(3), done_rx)
        .await
        .expect("republish delivered within 3s")
        .unwrap();
    server.await.unwrap();
    assert_eq!(received.len(), 2);
    assert_eq!(received[0]["command"]["outcome"]["taskState"], "completed");
    assert_eq!(received[1]["command"]["outcome"]["taskState"], "completed");
    assert_eq!(received[1]["command"]["outcome"]["answerPreview"], "done");
    assert_eq!(received[1]["command"]["outcome"]["repliedSinceTask"], true);
}

/// Regression test for discussion #3783: when a child worker is replaced under a
/// new `activeSessionId`, `observe_live_state` / `child_busy` updates
/// `ChildRecord.active_session_id` so subsequent `watch_child_settle` slices
/// address the new worker ID instead of rebinding the dead ID every 2s, and
/// `mark_replied_with_session` matches replies by durable `sessionId` so no
/// spurious `completed_without_reply` notice fires.
#[cfg(unix)]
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
