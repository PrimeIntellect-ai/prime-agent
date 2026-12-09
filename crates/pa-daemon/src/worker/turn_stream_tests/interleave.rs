#![cfg(unix)]

use super::park::passivation_settings;
use super::*;

struct StopAskProbe {
    socket: PathBuf,
    asks: Arc<Mutex<Vec<Value>>>,
    _dir: tempfile::TempDir,
}

impl StopAskProbe {
    fn spawn() -> Self {
        let dir = tempfile::TempDir::new().expect("probe dir");
        let socket = dir.path().join("probe.sock");
        let listener = tokio::net::UnixListener::bind(&socket).expect("bind probe socket");
        let asks: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&asks);
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let asks = Arc::clone(&sink);
                tokio::spawn(async move {
                    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
                    let (read_half, mut write_half) = stream.into_split();
                    if write_half
                        .write_all(
                            b"{\"type\":\"daemon_hello\",\"protocol\":{\"name\":\"prime-agent.daemon\",\"version\":7}}\n",
                        )
                        .await
                        .is_err()
                    {
                        return;
                    }
                    let mut reader = BufReader::new(read_half);
                    let mut line = String::new();
                    loop {
                        line.clear();
                        match reader.read_line(&mut line).await {
                            Ok(0) | Err(_) => return,
                            Ok(_) => {}
                        }
                        let Ok(value) = serde_json::from_str::<Value>(line.trim()) else {
                            continue;
                        };
                        if value.get("type").and_then(Value::as_str) != Some("command") {
                            continue;
                        }
                        let Some(command) = value.get("command").cloned() else {
                            continue;
                        };
                        let id = value
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        let kind = command
                            .get("type")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        asks.lock().unwrap().push(command);
                        let response = crate::protocol::response_line(
                            &crate::protocol::response_success(Some(&id), &kind, None),
                        );
                        let mut answer = serde_json::to_string(&response).unwrap_or_default();
                        answer.push('\n');
                        if write_half.write_all(answer.as_bytes()).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        Self {
            socket,
            asks,
            _dir: dir,
        }
    }

    fn asks(&self) -> Vec<Value> {
        self.asks.lock().unwrap().clone()
    }
}

struct GateHoldEngine {
    entered: Arc<Notify>,
    release: Arc<Notify>,
    gates: Arc<std::sync::atomic::AtomicUsize>,
}

impl GateHoldEngine {
    fn new() -> Self {
        Self {
            entered: Arc::new(Notify::new()),
            release: Arc::new(Notify::new()),
            gates: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }
    }
}

impl SessionEngine for GateHoldEngine {
    fn run_prompt(
        &self,
        _prompt_index: usize,
        _request: PromptRequest,
        _aborted: &dyn Fn() -> bool,
        emit: &mut dyn FnMut(EngineEvent) -> bool,
    ) {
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

    fn can_passivate_worker(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + '_>> {
        let entered = Arc::clone(&self.entered);
        let release = Arc::clone(&self.release);
        let gates = Arc::clone(&self.gates);
        Box::pin(async move {
            gates.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            entered.notify_waiters();
            release.notified().await;
            true
        })
    }
}

fn interleave_runner(
    engine: &Arc<GateHoldEngine>,
    probe: &StopAskProbe,
) -> (TurnRunner, tempfile::TempDir) {
    let dir = tempfile::TempDir::new().expect("runner dir");
    let agent_dir = dir.path().join("agent");
    passivation_settings(&agent_dir, &json!(1));
    let mut runner = burst_runner(Arc::clone(engine) as Arc<dyn SessionEngine>);
    {
        let mut core = runner.core.lock().unwrap();
        core.cwd = dir.path().to_string_lossy().to_string();
        core.last_activity_ms = crate::util::now_ms().saturating_sub(120_000);
    }
    runner.passivation.agent_dir = agent_dir;
    runner.passivation.link = Arc::new(crate::supervisor_link::SupervisorLink::new(
        probe.socket.clone(),
    ));
    runner.passivation.worker_token = "interleave-worker-token".to_string();
    (runner, dir)
}

async fn drive_the_fire_to_the_gate(
    runner: TurnRunner,
    dir: tempfile::TempDir,
    gate: &GateHoldEngine,
) -> FiredSeam {
    let runner = Arc::new(runner);
    let core = Arc::clone(&runner.core);
    let user_bash = Arc::clone(&runner.user_bash);
    let entered = gate.entered.notified();
    let fired = {
        let fire = Arc::clone(&runner);
        tokio::spawn(async move {
            fire.maybe_request_idle_passivation().await;
        })
    };
    entered.await;
    assert_eq!(
        gate.gates.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the fire must reach the engine gate (the seam probe)"
    );
    FiredSeam {
        core,
        user_bash,
        fired,
        _dir: dir,
    }
}

struct FiredSeam {
    core: Arc<Mutex<SessionCore>>,
    user_bash: Arc<crate::user_bash::UserBash>,
    fired: tokio::task::JoinHandle<()>,
    _dir: tempfile::TempDir,
}

async fn release_the_gate_and_settle(gate: &GateHoldEngine, fired: tokio::task::JoinHandle<()>) {
    gate.release.notify_one();
    fired.await.expect("the fire settles at its own completion");
}

#[tokio::test]
async fn the_unraced_fire_passes_the_gate_and_asks_the_supervisor_to_stop() {
    let probe = StopAskProbe::spawn();
    let gate = Arc::new(GateHoldEngine::new());
    let (runner, dir) = interleave_runner(&gate, &probe);
    let seam = drive_the_fire_to_the_gate(runner, dir, &gate).await;
    release_the_gate_and_settle(&gate, seam.fired).await;
    let asks = probe.asks();
    assert_eq!(
        asks.len(),
        1,
        "the unraced fire must ask exactly once: {asks:?}"
    );
    assert_eq!(
        asks[0].get("type").and_then(Value::as_str),
        Some("worker_idle_passivation")
    );
    assert_eq!(
        asks[0].get("workerToken").and_then(Value::as_str),
        Some("interleave-worker-token")
    );
    assert_eq!(asks[0].get("idleMinutes").and_then(Value::as_u64), Some(1));
}

#[tokio::test]
async fn a_client_attaching_at_the_gate_cancels_the_stop() {
    let probe = StopAskProbe::spawn();
    let gate = Arc::new(GateHoldEngine::new());
    let (runner, dir) = interleave_runner(&gate, &probe);
    let seam = drive_the_fire_to_the_gate(runner, dir, &gate).await;
    seam.core
        .lock()
        .unwrap()
        .attached_client_ids
        .push("late-client".to_string());
    release_the_gate_and_settle(&gate, seam.fired).await;
    assert!(
        probe.asks().is_empty(),
        "a client attaching at the gate must cancel the stop: {:?}",
        probe.asks()
    );
    assert!(
        seam.core
            .lock()
            .unwrap()
            .attached_client_ids
            .iter()
            .any(|id| id.as_str() == "late-client"),
        "the racing client's hold must survive the canceled stop"
    );
}

#[tokio::test]
async fn lane_work_parking_at_the_gate_cancels_the_stop() {
    let probe = StopAskProbe::spawn();
    let gate = Arc::new(GateHoldEngine::new());
    let (runner, dir) = interleave_runner(&gate, &probe);
    let seam = drive_the_fire_to_the_gate(runner, dir, &gate).await;
    let parked_steer = QueuedItem {
        priority: QueuePriority::Human,
        preview: None,
        message: "the racing steer".to_string(),
        custom_message: None,
        agent_message: None,
        queue_key: None,
        admission_id: None,
        images: Vec::new(),
        done: None,
        queue_visible: true,
        policy: TurnPolicy::Queued,
        forced_batch: false,
    };
    {
        let mut core = seam.core.lock().unwrap();
        core.steering.push_back(parked_steer);
        core.pending_next_turn
            .push(json!({ "type": "user", "text": "the replayed prefix row" }));
    }
    release_the_gate_and_settle(&gate, seam.fired).await;
    assert!(
        probe.asks().is_empty(),
        "lane work parking at the gate must cancel the stop: {:?}",
        probe.asks()
    );
    let core = seam.core.lock().unwrap();
    assert_eq!(
        core.steering.len(),
        1,
        "the racing steer must survive the canceled stop"
    );
    assert_eq!(
        core.pending_next_turn.len(),
        1,
        "the racing replay prefix must survive the canceled stop"
    );
}

#[tokio::test]
async fn a_manual_compaction_starting_at_the_gate_cancels_the_stop() {
    let probe = StopAskProbe::spawn();
    let gate = Arc::new(GateHoldEngine::new());
    let (runner, dir) = interleave_runner(&gate, &probe);
    let seam = drive_the_fire_to_the_gate(runner, dir, &gate).await;
    seam.core.lock().unwrap().compacting = true;
    release_the_gate_and_settle(&gate, seam.fired).await;
    assert!(
        probe.asks().is_empty(),
        "a compaction starting at the gate must cancel the stop: {:?}",
        probe.asks()
    );
}

#[tokio::test]
async fn an_input_suspension_engaging_at_the_gate_cancels_the_stop() {
    let probe = StopAskProbe::spawn();
    let gate = Arc::new(GateHoldEngine::new());
    let (runner, dir) = interleave_runner(&gate, &probe);
    let seam = drive_the_fire_to_the_gate(runner, dir, &gate).await;
    seam.core.lock().unwrap().queued_input_suspended = true;
    release_the_gate_and_settle(&gate, seam.fired).await;
    assert!(
        probe.asks().is_empty(),
        "a suspension engaging at the gate must cancel the stop: {:?}",
        probe.asks()
    );
}

#[tokio::test]
async fn a_user_bash_admitted_at_the_gate_cancels_the_stop() {
    let probe = StopAskProbe::spawn();
    let gate = Arc::new(GateHoldEngine::new());
    let (runner, dir) = interleave_runner(&gate, &probe);
    let seam = drive_the_fire_to_the_gate(runner, dir, &gate).await;
    let awaited = seam.user_bash.begin_awaited();
    assert!(
        seam.user_bash.is_running(),
        "the probe: the bash hold is live at the seam"
    );
    release_the_gate_and_settle(&gate, seam.fired).await;
    assert!(
        probe.asks().is_empty(),
        "a bash admitted at the gate must cancel the stop: {:?}",
        probe.asks()
    );
    drop(awaited);
}

#[tokio::test]
async fn a_shutdown_starting_at_the_gate_cancels_the_stop() {
    let probe = StopAskProbe::spawn();
    let gate = Arc::new(GateHoldEngine::new());
    let (runner, dir) = interleave_runner(&gate, &probe);
    let seam = drive_the_fire_to_the_gate(runner, dir, &gate).await;
    seam.core.lock().unwrap().shutdown_requested = true;
    release_the_gate_and_settle(&gate, seam.fired).await;
    assert!(
        probe.asks().is_empty(),
        "a shutdown starting at the gate must cancel the stop ask: {:?}",
        probe.asks()
    );
}

async fn interleave_worker() -> (Arc<Worker>, tempfile::TempDir) {
    let dir = tempfile::TempDir::new().expect("worker dir");
    let config = WorkerConfig {
        socket_path: dir.path().join("worker.sock"),
        supervisor_socket_path: PathBuf::new(),
        token: "token".to_string(),
        worker_instance_id: String::new(),
        active_session_id: "interleave-worker".to_string(),
        agent_dir: dir.path().join("agent"),
        recovery_journal_path: dir.path().join("recovery.jsonl"),
        telemetry_disabled: None,
        script: Some(json!({ "responses": [] })),
    };
    let worker = Arc::new(Worker::new(config, None));
    let created = worker
        .dispatch(
            "create",
            &json!({ "noSession": true, "cwd": dir.path().to_string_lossy(), "name": "interleave" }),
        )
        .await;
    assert!(created.success, "the worker's create failed: {created:?}");
    (worker, dir)
}

async fn wait_for(mut predicate: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !predicate() {
        assert!(
            std::time::Instant::now() < deadline,
            "the probed state never arrived"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

async fn wait_for_event(
    events: &mut tokio::sync::broadcast::Receiver<Arc<OutboundFrame>>,
    event_type: &str,
) -> Value {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        let frame =
            tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), events.recv())
                .await
                .expect("the event never arrived")
                .expect("the event stream stays live");
        if frame.outbound_type != "session_event" {
            continue;
        }
        let Ok(outbound) = serde_json::from_slice::<Value>(&frame.payload) else {
            continue;
        };
        if outbound["event"]["type"].as_str() == Some(event_type) {
            return outbound["event"].clone();
        }
    }
}

#[tokio::test]
async fn the_shutdown_gate_refuses_a_bash_admitted_inside_the_stop() {
    let (worker, _dir) = interleave_worker().await;
    worker.core.lock().unwrap().compacting = true;
    let stopping = {
        let worker = Arc::clone(&worker);
        tokio::spawn(async move { worker.dispatch("shutdown", &json!({})).await })
    };
    {
        let core_set = Arc::clone(&worker.core);
        wait_for(move || core_set.lock().unwrap().shutdown_requested).await;
    }
    let raced = worker
        .dispatch("execute_bash", &json!({ "command": "sleep 30" }))
        .await;
    assert!(
        !raced.success,
        "a bash admitted inside the stop must be refused: {raced:?}"
    );
    assert!(
        raced
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("shutting down"),
        "the refusal names the shutdown gate: {raced:?}"
    );
    assert!(
        !worker.user_bash.is_running(),
        "no bash child may spawn behind the stop's abort"
    );
    worker.core.lock().unwrap().compacting = false;
    worker.idle_notify.notify_waiters();
    let stopped = tokio::time::timeout(std::time::Duration::from_secs(15), stopping)
        .await
        .expect("the shutdown settles")
        .expect("the shutdown task joins");
    assert!(stopped.success, "the graceful stop answers: {stopped:?}");
}

#[tokio::test]
async fn a_bash_admitted_before_the_gate_is_aborted_by_the_stop() {
    let (worker, _dir) = interleave_worker().await;
    let mut events = worker.events.subscribe();
    let started = worker
        .dispatch("execute_bash", &json!({ "command": "sleep 30" }))
        .await;
    assert!(
        started.success,
        "the bash admits before the gate: {started:?}"
    );
    wait_for_event(&mut events, "bash_start").await;
    assert!(
        worker.user_bash.is_running(),
        "the probe: the bash child is live before the stop"
    );
    let stopped = worker.dispatch("shutdown", &json!({})).await;
    assert!(stopped.success, "the graceful stop answers: {stopped:?}");
    let ended = wait_for_event(&mut events, "bash_end").await;
    assert_eq!(
        ended.get("cancelled").and_then(Value::as_bool),
        Some(true),
        "the stop must abort the running user bash: {ended}"
    );
    assert!(
        !worker.user_bash.is_running(),
        "the aborted bash releases the slot"
    );
}

#[tokio::test]
async fn the_close_beats_the_late_attach_registration() {
    let (worker, _dir) = interleave_worker().await;
    worker.release_session_attachments("late-conn", true);
    assert!(
        worker
            .released_attach_tokens
            .lock()
            .unwrap()
            .contains("late-conn"),
        "the probe: the token is dead before the late registration"
    );
    let response = worker.handle_attach(&json!({
        "clientId": "late-client",
        "connectionToken": "late-conn",
    }));
    assert!(
        response.success,
        "the attach itself still answers: {response:?}"
    );
    assert!(
        !worker
            .core
            .lock()
            .unwrap()
            .attached_client_ids
            .iter()
            .any(|id| id.as_str() == "late-client"),
        "the late registration must not recreate the unowned core hold"
    );
    assert!(
        worker
            .session_attachments
            .lock()
            .unwrap()
            .get("late-conn")
            .is_none(),
        "the dead token's registry entry stays empty"
    );
}

#[tokio::test]
async fn a_routed_attach_without_a_token_keeps_the_core_retain() {
    let (worker, _dir) = interleave_worker().await;
    let response = worker.handle_attach(&json!({ "clientId": "supervisor-routed" }));
    assert!(response.success, "the routed attach answers: {response:?}");
    assert!(
        worker
            .core
            .lock()
            .unwrap()
            .attached_client_ids
            .iter()
            .any(|id| id.as_str() == "supervisor-routed"),
        "the supervisor-routed attach keeps its core retain"
    );
}

#[tokio::test]
async fn the_registration_beats_the_close_and_the_release_frees_the_hold() {
    let (worker, _dir) = interleave_worker().await;
    let response = worker.handle_attach(&json!({
        "clientId": "client-1",
        "connectionToken": "conn-1",
    }));
    assert!(response.success, "the live attach answers: {response:?}");
    assert!(
        worker
            .core
            .lock()
            .unwrap()
            .attached_client_ids
            .iter()
            .any(|id| id.as_str() == "client-1"),
        "the live attach retains the core hold"
    );
    worker.release_session_attachments("conn-1", true);
    assert!(
        worker.core.lock().unwrap().attached_client_ids.is_empty(),
        "the close frees the core hold"
    );
    assert!(
        worker
            .session_attachments
            .lock()
            .unwrap()
            .get("conn-1")
            .is_none(),
        "the close frees the registry entry"
    );
    assert!(
        worker
            .released_attach_tokens
            .lock()
            .unwrap()
            .contains("conn-1"),
        "the close marks the token dead"
    );
}

#[tokio::test]
async fn the_detach_is_not_final_the_reattach_registers_and_the_close_releases() {
    let (worker, _dir) = interleave_worker().await;
    let attach = worker.handle_attach(&json!({
        "clientId": "client-1",
        "connectionToken": "conn-1",
    }));
    assert!(attach.success, "the first attach answers: {attach:?}");
    worker.release_session_attachments("conn-1", false);
    assert!(
        !worker
            .released_attach_tokens
            .lock()
            .unwrap()
            .contains("conn-1"),
        "the probe: the detach leaves the token live"
    );
    let again = worker.handle_attach(&json!({
        "clientId": "client-1",
        "connectionToken": "conn-1",
    }));
    assert!(again.success, "the re-attach answers: {again:?}");
    assert!(
        worker
            .session_attachments
            .lock()
            .unwrap()
            .get("conn-1")
            .is_some_and(|ids| ids.iter().any(|id| id == "client-1")),
        "the re-attach re-registers on the live token"
    );
    worker.release_session_attachments("conn-1", true);
    assert!(
        worker.core.lock().unwrap().attached_client_ids.is_empty(),
        "the close after the re-attach still frees the core hold"
    );
}

#[tokio::test]
async fn a_shared_client_id_survives_one_connection_close_while_the_other_holds() {
    let (worker, _dir) = interleave_worker().await;
    let first = worker.handle_attach(&json!({
        "clientId": "shared-client",
        "connectionToken": "conn-a",
    }));
    let second = worker.handle_attach(&json!({
        "clientId": "shared-client",
        "connectionToken": "conn-b",
    }));
    assert!(first.success && second.success, "both attaches answer");
    worker.release_session_attachments("conn-a", true);
    assert!(
        worker
            .core
            .lock()
            .unwrap()
            .attached_client_ids
            .iter()
            .any(|id| id.as_str() == "shared-client"),
        "the shared id survives one connection's close"
    );
    worker.release_session_attachments("conn-b", true);
    assert!(
        worker.core.lock().unwrap().attached_client_ids.is_empty(),
        "the last holder's close frees the shared id"
    );
}

#[tokio::test]
async fn the_released_token_set_caps_at_8192() {
    let (worker, _dir) = interleave_worker().await;
    for index in 0..8193 {
        worker.release_session_attachments(&format!("cap-{index}"), true);
    }
    let len = worker.released_attach_tokens.lock().unwrap().len();
    assert!(
        len <= 8192,
        "the released-token set must cap on overflow (len {len})"
    );
    assert!(
        worker
            .released_attach_tokens
            .lock()
            .unwrap()
            .contains("cap-8192"),
        "the overflowing release must survive the clear"
    );
    assert!(
        !worker.register_session_attach("cap-8192", "late-client"),
        "a late registration on the overflowing token is rejected"
    );
}
