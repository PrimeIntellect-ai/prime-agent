//! A same-path reopen builds the replacement engine before the replaced kernel's
//! dispose flushes its final snapshot into the shared artifact dir: the reopened
//! session must still revive that final namespace. An in-memory fork rebuilds in
//! place: a refinement planned on the abandoned branch must not commit onto it.

use std::path::Path;
use std::sync::Arc;

use pa_core::kernel::provisioner::{IpythonKernelProvisioner, KernelReadyGate};
use pa_core::kernel::shared::ExecuteOptions;
use pa_core::session::manager::SessionManager;
use pa_core::session_engine::engine::{create_session, SessionEngineConfig};

use super::{RpcEngineFactory, RpcEngineHandle, RpcEngineRequest, RpcSession};
use crate::rpc::LineWriter;
use crate::test_support::{live_kernel_python, KernelEnvOverride};

async fn engine_handle(
    cwd: &Path,
    agent_dir: &Path,
    manager: SessionManager,
    kernel_ready_gate: Option<KernelReadyGate>,
) -> RpcEngineHandle {
    let model = pa_agent::types::Model {
        id: "reopen-test".into(),
        name: "Reopen test".into(),
        api: "test".into(),
        provider: "test".into(),
        base_url: "http://localhost".into(),
        reasoning: false,
        cost: pa_agent::types::UsageCost::default(),
        context_window: 1_000,
        max_tokens: 100,
        max_tokens_explicit: false,
    };
    let provider = Arc::new(pa_agent::scripted::ScriptedProvider::new(model.clone()));
    provider.push_text_turn("done");
    let engine = create_session(SessionEngineConfig {
        cwd: cwd.to_path_buf(),
        agent_dir: agent_dir.to_path_buf(),
        model: Some(model.clone()),
        stream_fn: Some(provider.stream_fn()),
        session_manager: Some(manager),
        kernel_ready_gate,
        ..Default::default()
    })
    .await
    .expect("the engine builds");
    RpcEngineHandle {
        engine: Arc::new(engine),
        model: pa_types::ai::Model {
            id: model.id,
            name: model.name,
            api: model.api,
            provider: model.provider,
            base_url: model.base_url,
            reasoning: false,
            thinking_level_map: None,
            input: vec![pa_types::ai::ModelInput::Text],
            cost: pa_types::ai::ModelCost {
                input: pa_types::JsNumber::from(0.0),
                output: pa_types::JsNumber::from(0.0),
                cache_read: pa_types::JsNumber::from(0.0),
                cache_write: pa_types::JsNumber::from(0.0),
            },
            context_window: 1_000,
            max_tokens: 100,
            max_tokens_explicit: false,
            featured: None,
            serving: None,
            headers: None,
            compat: None,
        },
        api_key: None,
        provider_target: Arc::default(),
        bash_wake: Arc::default(),
        session_lease: None,
    }
}

fn provisioner(handle: &RpcEngineHandle) -> Arc<IpythonKernelProvisioner> {
    handle
        .engine
        .kernel_provisioner_weak()
        .upgrade()
        .expect("the engine owns its provisioner")
}

fn mkfifo(path: &Path) {
    let status = std::process::Command::new("mkfifo")
        .arg(path)
        .status()
        .expect("mkfifo runs");
    assert!(status.success());
}

#[allow(clippy::await_holding_lock)] // the env override is process-global: the guard must span the async flow
#[tokio::test(flavor = "multi_thread")]
async fn a_same_path_reopen_revives_the_replaced_kernels_final_namespace() {
    let Some(python) = live_kernel_python() else {
        return;
    };
    // The lock guards the env override: acquired first, dropped last, so the
    // restore never races another test's kernel boot inside the critical section.
    let _faux = crate::agent_engine::tests::FAUX_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _env = KernelEnvOverride::apply(&[(
        "PRIME_AGENT_KERNEL_PYTHON",
        Some(python.display().to_string()),
    )]);
    let dir = tempfile::tempdir().expect("tempdir");
    let cwd = dir.path().join("project");
    let agent_dir = dir.path().join("agent");
    let session_dir = agent_dir.join("sessions").join("project");
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::create_dir_all(&session_dir).unwrap();

    let mut manager = SessionManager::persisted(&cwd, &session_dir);
    manager.flush_now().expect("the session file exists");
    let session_path = manager
        .get_session_file()
        .expect("a persisted session has a file")
        .to_path_buf();
    let mut old = engine_handle(&cwd, &agent_dir, manager, None).await;
    old.session_lease = Some(
        crate::lease::acquire_runtime_session_lease(&session_path, &agent_dir)
            .expect("the session lease"),
    );

    // x = 1 reaches the on-disk snapshot; x = 2 lives only in the old kernel: its cell
    // holds until released, so no debounced snapshot carries it before the final flush.
    let kernel = provisioner(&old).ensure(None, None).await.expect("kernel");
    let first = kernel.execute("x = 1", ExecuteOptions::default()).await;
    assert!(first.is_ok());
    assert!(
        kernel.snapshot_state().await.is_some(),
        "x = 1 is snapshotted"
    );
    let entered = dir.path().join("entered");
    let release = dir.path().join("release");
    mkfifo(&entered);
    mkfifo(&release);
    let cell = format!(
        "x = 2\nopen({entered:?}, 'w').close()\nimport asyncio\nawait asyncio.to_thread(lambda: open({release:?}).read())"
    );
    let held = tokio::spawn({
        let kernel = kernel.clone();
        async move { kernel.execute(&cell, ExecuteOptions::default()).await }
    });
    tokio::task::spawn_blocking(move || std::fs::read(entered).expect("the cell entered"))
        .await
        .unwrap();

    let factory: RpcEngineFactory = Arc::new({
        let cwd = cwd.clone();
        let agent_dir = agent_dir.clone();
        let session_dir = session_dir.clone();
        move |request| {
            let cwd = cwd.clone();
            let agent_dir = agent_dir.clone();
            let session_dir = session_dir.clone();
            let release = release.clone();
            Box::pin(async move {
                let RpcEngineRequest::Open {
                    session_path,
                    ready_gate,
                    ..
                } = request
                else {
                    return Err("only the reopen is expected".to_string());
                };
                let gate = ready_gate
                    .ok_or_else(|| "a same-path reopen carries a ready gate".to_string())?;
                let (entered_tx, entered) = tokio::sync::oneshot::channel();
                let entered_tx = Arc::new(std::sync::Mutex::new(Some(entered_tx)));
                let observed: KernelReadyGate = Arc::new(move || {
                    if let Some(tx) = entered_tx.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    gate()
                });
                let manager = SessionManager::open(&cwd, &session_dir, &session_path);
                let handle = engine_handle(&cwd, &agent_dir, manager, Some(observed)).await;
                // The replacement's resume prewarm either restores or waits on the gate
                // before the factory returns.
                let replacement = provisioner(&handle);
                tokio::select! {
                    restored = replacement.ensure(None, None) => {
                        restored.map_err(|error| format!("{error:#}"))?;
                    }
                    _ = entered => {}
                }
                tokio::task::spawn_blocking(move || std::fs::write(release, "go"))
                    .await
                    .unwrap()
                    .map_err(|error| error.to_string())?;
                Ok(handle)
            })
        }
    });
    let session = RpcSession::adopt(old, Some(factory), LineWriter::spawn()).await;
    session
        .replace_locked(RpcEngineRequest::Open {
            session_path,
            reuse_lease: false,
            ready_gate: None,
        })
        .await
        .expect("the same-path reopen succeeds");
    let _ = held.await;

    let revived = provisioner(&*session.handle().await)
        .ensure(None, None)
        .await
        .expect("the reopened kernel");
    let x = revived
        .execute("x", ExecuteOptions::default())
        .await
        .expect("x evaluates");
    assert_eq!(
        x.result.as_deref(),
        Some("2"),
        "the reopened session revived a namespace older than the replaced kernel's final flush"
    );
}

const HELD_PLANNER_API: &str = "test-held-rpc-fork-planner";

/// A planning provider whose request parks until released.
struct HeldPlanner {
    started: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

impl pa_ai::registry::Provider for HeldPlanner {
    fn api(&self) -> &str {
        HELD_PLANNER_API
    }

    fn stream(
        &self,
        _model: &pa_types::ai::Model,
        _context: &pa_ai::types::Context,
        _options: Option<&pa_ai::types::StreamOptions>,
    ) -> pa_ai::AssistantMessageEventStream {
        let (writer, stream) = pa_ai::AssistantMessageEventStream::new();
        let (started, release) = (self.started.clone(), self.release.clone());
        tokio::spawn(async move {
            started.notify_one();
            release.notified().await;
            let message = pa_ai::faux::faux_assistant_text_message(
                r#"{"summary":"planned on the abandoned branch","edits":[]}"#,
                pa_ai::faux::FauxAssistantMessageOptions::default(),
            );
            writer.push(pa_types::ai::AssistantMessageEvent::Done {
                reason: pa_types::ai::DoneStopReason::Stop,
                message: message.clone(),
            });
            writer.end(Some(message));
        });
        stream
    }

    fn stream_simple(
        &self,
        model: &pa_types::ai::Model,
        context: &pa_ai::types::Context,
        _options: Option<&pa_ai::types::SimpleStreamOptions>,
    ) -> pa_ai::AssistantMessageEventStream {
        self.stream(model, context, None)
    }
}

async fn rpc_state(
    handle: RpcEngineHandle,
    cwd: std::path::PathBuf,
    agent_dir: std::path::PathBuf,
    writer: LineWriter,
) -> Arc<crate::rpc::commands::RpcState> {
    let last_goal = handle.engine.goal_state().await;
    Arc::new(crate::rpc::commands::RpcState {
        session: Arc::new(RpcSession::adopt(handle, None, writer.clone()).await),
        writer,
        cwd,
        agent_dir,
        compacting: Arc::default(),
        autonomous: Arc::new(tokio::sync::Mutex::new(
            pa_core::autonomous::create_autonomous_runtime_state(None, None),
        )),
        last_goal: Arc::new(tokio::sync::Mutex::new(last_goal)),
        queue_pump: Arc::default(),
        pump_suspended: Arc::default(),
        model_ops: Arc::default(),
        session_ops: Arc::default(),
    })
}

async fn goal_prompt(state: &Arc<crate::rpc::commands::RpcState>) -> serde_json::Value {
    let goal = crate::rpc::protocol::RpcCommand {
        id: None,
        command: "prompt".to_string(),
        payload: serde_json::json!({"message":"/goal check the marker"}),
    };
    crate::rpc::commands::handle_command(state, goal).await
}

async fn goal_at_admission(shutdown: bool) -> serde_json::Value {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let agent_dir = cwd.join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    let handle = engine_handle(&cwd, &agent_dir, SessionManager::in_memory(&cwd), None).await;
    let engine = Arc::clone(&handle.engine);
    let (tx, mut frames) = tokio::sync::mpsc::unbounded_channel();
    let state = rpc_state(
        handle,
        cwd,
        agent_dir,
        LineWriter {
            tx,
            pending: Arc::default(),
        },
    )
    .await;
    let admission = engine.session.agent().reserve_idle().await;
    let prompt = goal_prompt(&state);
    tokio::pin!(prompt);
    // Wait for the actual publication frame. The reserved slot keeps the
    // continuation from registering until we release it below.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    tokio::select! {
        () = tokio::time::sleep_until(deadline) => panic!("goal publication timed out"),
        response = &mut prompt => panic!("goal settled before admission: {response}"),
        () = async {
            while let Some(frame) = frames.recv().await {
                if frame["type"] == "goal_update" { return; }
            }
            panic!("output closed before goal publication");
        } => {}
    }
    assert!(
        state.session.handle.try_write().is_err(),
        "unprotected goal admission"
    );
    if shutdown {
        state.session.fire_shutdown();
    }
    drop(admission);
    let response = tokio::time::timeout_at(deadline, prompt)
        .await
        .expect("goal continuation did not settle");
    if shutdown {
        while let Ok(frame) = frames.try_recv() {
            assert_ne!(frame["type"], "agent_start", "goal started during shutdown");
        }
    }
    response
}

#[tokio::test]
async fn a_goal_keeps_the_session_until_its_continuation_registers() {
    let response = goal_at_admission(false).await;
    assert_eq!(response["success"], true, "{response}");
}

#[tokio::test]
async fn shutdown_cancels_a_goal_waiting_for_admission() {
    let response = goal_at_admission(true).await;
    assert_eq!(response["success"], false, "{response}");
    assert_eq!(response["error"], "A signal exit is in progress");
}

#[tokio::test]
async fn goal_returns_a_failure_after_registration() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let agent_dir = cwd.join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    let handle = engine_handle(&cwd, &agent_dir, SessionManager::in_memory(&cwd), None).await;
    let _listener = handle
        .engine
        .session
        .agent()
        .subscribe(|event, _| {
            Box::pin(async move {
                if matches!(event, pa_agent::types::AgentEvent::AgentStart) {
                    anyhow::bail!("goal listener failed");
                }
                Ok(())
            })
        })
        .await;
    let state = rpc_state(handle, cwd, agent_dir, LineWriter::spawn()).await;
    state.session.set_prompt_response_pending(true).await;
    let response = goal_prompt(&state).await;
    assert_eq!(response["success"], false, "{response}");
    assert!(
        response["error"]
            .as_str()
            .unwrap()
            .contains("goal listener failed"),
        "{response}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_in_memory_fork_cancels_a_refinement_planned_on_the_abandoned_branch() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cwd = dir.path().join("project");
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::create_dir_all(&agent_dir).unwrap();
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    pa_ai::registry::register_api_provider(
        Arc::new(HeldPlanner {
            started: started.clone(),
            release: release.clone(),
        }),
        Some(HELD_PLANNER_API),
    );
    let mut manager = SessionManager::in_memory(&cwd);
    let forked_entry = manager
        .append_message(pa_types::session::AgentMessage::User(
            pa_types::ai::UserMessage {
                content: pa_types::ai::UserContent::Text("the abandoned branch".to_string()),
                timestamp: 0,
                rest: serde_json::Map::default(),
            },
        ))
        .unwrap();
    let mut handle = engine_handle(&cwd, &agent_dir, manager, None).await;
    handle.model.api = HELD_PLANNER_API.to_string();
    handle.model.context_window = 128_000;
    let engine = Arc::clone(&handle.engine);
    let state = rpc_state(handle, cwd, agent_dir, LineWriter::spawn()).await;
    let command = |command: &str, payload: serde_json::Value| crate::rpc::protocol::RpcCommand {
        id: None,
        command: command.to_string(),
        payload,
    };
    let mut refine = tokio::spawn({
        let state = Arc::clone(&state);
        let refine = command("refine", serde_json::json!({ "global": true }));
        async move { crate::rpc::commands::handle_command(&state, refine).await }
    });
    tokio::select! {
        () = started.notified() => {}
        response = &mut refine => panic!("refine settled before planning: {response:?}"),
    }
    let fork = crate::rpc::commands::handle_command(
        &state,
        command("fork", serde_json::json!({ "entryId": forked_entry })),
    )
    .await;
    assert_eq!(fork["success"], true, "{fork}");
    release.notify_one();
    let refined = refine.await.unwrap();
    assert_eq!(refined["success"], false, "{refined}");
    let persistence = engine.session.shared_persistence();
    assert!(!persistence.lock().await.get_all_entries().iter().any(|entry| matches!(
        entry,
        pa_types::session::FileEntry::CustomMessage { payload, .. }
            if payload.custom_type == pa_core::session_engine::refine::REFINEMENT_OUTCOME_CUSTOM_TYPE
    )));
    pa_ai::registry::unregister_api_providers(HELD_PLANNER_API);
}
