// Pedantic-gate dispositions as src/lib.rs (large_futures/too_many_lines/casts).
#![allow(
    clippy::large_futures,
    clippy::too_many_lines,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss
)]

//! The cell wait budget backgrounds, never interrupts: a cell that outlives
//! its budget returns early with the partial output and a detach marker, the
//! cell keeps running, and its completion arrives through the background
//! sink. The namespace survives and the turn continues.
#![cfg(unix)]

use std::path::PathBuf;

use pa_agent::scripted::{tool_call_turn_steps, ScriptedProvider, ScriptedTurn};
use pa_core::session::manager::SessionManager;
use pa_core::session_engine::engine::{create_session, SessionEngineConfig};
use serde_json::{json, Value};

/// The kernel Python with prime-agent-runtime installed (the interpreter the
/// TS product's kernel venv bootstraps). Skipped (with a note) on machines
/// without a live install; `PA_CORE_KERNEL_PYTHON` points at an explicit one.
fn kernel_python() -> Option<PathBuf> {
    if let Some(explicit) = std::env::var_os("PA_CORE_KERNEL_PYTHON") {
        let explicit = PathBuf::from(explicit);
        assert!(
            explicit.exists(),
            "PA_CORE_KERNEL_PYTHON {} not found",
            explicit.display()
        );
        return Some(explicit);
    }
    let candidate = PathBuf::from(std::env::var("HOME").map_or_else(
        |_| "/home/ubuntu/.prime/agent/kernel-venv/bin/python".to_string(),
        |home| format!("{home}/.prime/agent/kernel-venv/bin/python"),
    ));
    if candidate.exists() {
        return Some(candidate);
    }
    eprintln!(
        "kernel python {} not found; skipping live kernel test",
        candidate.display()
    );
    None
}

/// Scoped process-env overrides: applied on construction, restored on drop.
struct EnvOverride {
    saved: Vec<(String, Option<String>)>,
}

impl EnvOverride {
    fn apply(pairs: &[(&str, Option<String>)]) -> Self {
        let saved = pairs
            .iter()
            .map(|(key, _)| ((*key).to_string(), std::env::var(key).ok()))
            .collect();
        for (key, value) in pairs {
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
        EnvOverride { saved }
    }
}

impl Drop for EnvOverride {
    fn drop(&mut self) {
        for (key, value) in &self.saved {
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
    }
}

fn scripted_model() -> pa_agent::types::Model {
    serde_json::from_value(json!({
        "id": "faux-1", "name": "Faux", "api": "test", "provider": "faux",
        "baseUrl": "http://localhost", "reasoning": false,
        "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0 },
        "contextWindow": 200_000, "maxTokens": 4_000
    }))
    .expect("faux loop model")
}

/// The `(details.status, text)` of the tool result for `call_id` in the session rows.
fn tool_result(entries: &Value, call_id: &str) -> (String, String) {
    let message = entries
        .as_array()
        .expect("entries array")
        .iter()
        .filter_map(|entry| entry.get("message"))
        .find(|message| message["role"] == "toolResult" && message["toolCallId"] == call_id)
        .unwrap_or_else(|| panic!("no tool result for {call_id}: {entries}"));
    let text = message["content"]
        .as_array()
        .expect("content array")
        .iter()
        .filter_map(|block| block["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let status = message["details"]["status"]
        .as_str()
        .unwrap_or_else(|| panic!("no details.status for {call_id}: {message}"))
        .to_string();
    (status, text)
}

type Outcomes =
    std::sync::Arc<std::sync::Mutex<Vec<pa_core::kernel::shared::BackgroundCellOutcome>>>;

/// The embedding `run_cells` wires: the daemon worker's own sinks, or the
/// daemonless print host's (`prime-agent -p`) in-process notice lane.
#[derive(Clone, Copy)]
enum Embedding {
    /// The daemon worker: `on_background_cell` admits completions through
    /// the worker's notice seam; the session is daemon-backed.
    DaemonWorker,
    /// The daemonless print host: no worker and no cell wake, but the
    /// embedding's kernel-notice wake registers the in-process lane, so
    /// the engine defaults the background-cell sink onto it (T-0328).
    DaemonlessPrint,
}

/// One live-kernel session that ran `calls` (one `python_repl` call per
/// scripted turn) in a single prompt. The engine stays alive so backgrounded
/// cells keep running; their outcomes land in `outcomes` (the worker lane)
/// or fire `wake_fires` (the print lane).
struct CellRun {
    _dir: tempfile::TempDir,
    _env: EnvOverride,
    engine: pa_core::session_engine::engine::SessionEngine,
    provider: std::sync::Arc<ScriptedProvider>,
    entries: Value,
    outcomes: Outcomes,
    wake_fires: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    wake_notify: std::sync::Arc<tokio::sync::Notify>,
}

impl CellRun {
    /// Wait (event-driven, bounded) for the print lane's wake to fire at least once.
    async fn wait_for_wake(&self, timeout: std::time::Duration) {
        tokio::time::timeout(timeout, async {
            loop {
                let notified = self.wake_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if self.wake_fires.load(std::sync::atomic::Ordering::SeqCst) > 0 {
                    return;
                }
                notified.await;
            }
        })
        .await
        .expect("the backgrounded cell's completion never fired the print lane's wake");
    }

    /// The session rows as JSON, re-read from the live engine so rows a
    /// follow-up prompt admits are visible.
    async fn entries(&self) -> Value {
        serde_json::to_value(self.engine.session.entries().await).expect("entries json")
    }

    /// Run one more prompt through the retained scripted provider.
    async fn prompt(&self, message: &str) {
        tokio::time::timeout(
            std::time::Duration::from_secs(240),
            self.engine
                .session
                .prompt(message, pa_core::session_engine::PromptOptions::default()),
        )
        .await
        .expect("the follow-up prompt must settle")
        .expect("prompt");
    }
}

async fn run_cells(
    kernel_python: &std::path::Path,
    embedding: Embedding,
    calls: Vec<(&str, Value)>,
) -> CellRun {
    let dir = tempfile::tempdir().expect("temp dir");
    let agent_dir = dir.path().join("agent");
    let sessions_dir = agent_dir.join("sessions");
    std::fs::create_dir_all(&sessions_dir).expect("sessions dir");
    let cwd = dir.path().join("project");
    std::fs::create_dir_all(&cwd).expect("project dir");

    let env = EnvOverride::apply(&[
        (
            "PRIME_AGENT_KERNEL_PYTHON",
            Some(kernel_python.display().to_string()),
        ),
        ("PRIME_AGENT_CODING_AGENT_DIR", None),
        ("PRIME_API_KEY", None),
    ]);

    let mut session = SessionManager::in_memory(&cwd);
    session.materialize_session_file(Some(sessions_dir));

    let model = scripted_model();
    let provider = std::sync::Arc::new(ScriptedProvider::new(model.clone()));
    for (call_id, args) in calls {
        provider.push_turn(ScriptedTurn::Events(tool_call_turn_steps(
            &model,
            None,
            vec![(call_id, "python_repl", args)],
        )));
    }
    provider.push_text_turn("done");

    let outcomes: Outcomes = std::sync::Arc::default();
    let sink = std::sync::Arc::clone(&outcomes);
    let wake_fires = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let wake_notify = std::sync::Arc::new(tokio::sync::Notify::new());
    // The embedding's wiring: the worker brings its own completion sink; the
    // print host brings only the kernel-notice wake (the engine defaults the
    // background-cell sink onto that lane).
    let (daemonless, on_background_cell, bash_notice_wake) = match embedding {
        Embedding::DaemonWorker => {
            let worker_sink: pa_core::kernel::shared::BackgroundCellCallback =
                std::sync::Arc::new(move |outcome| {
                    sink.lock().unwrap().push(outcome);
                });
            (false, Some(worker_sink), None)
        }
        Embedding::DaemonlessPrint => {
            let fires = std::sync::Arc::clone(&wake_fires);
            let notify = std::sync::Arc::clone(&wake_notify);
            let print_wake: pa_core::session_engine::bash_notices::BashNoticeWake =
                std::sync::Arc::new(move || {
                    fires.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    notify.notify_waiters();
                });
            (true, None, Some(print_wake))
        }
    };

    let engine = create_session(SessionEngineConfig {
        on_late_sent_agent_message: None,
        board_post_hook: None,
        semantic_edges: None,
        cron_store: None,
        steering_mode: None,
        follow_up_mode: None,
        factory_child: false,
        refine_child: false,
        factory_contract: None,
        cwd: cwd.clone(),
        agent_dir,
        model: Some(model),
        thinking_level: None,
        subagent_effort: None,
        stream_fn: Some(provider.stream_fn()),
        tools: Vec::new(),
        custom_system_prompt: None,
        prompt_guidelines: Vec::new(),
        session_manager: Some(session),
        extra_host_handlers: None,
        conversation_log_path: None,
        additional_skill_paths: Vec::new(),
        additional_prompt_paths: Vec::new(),
        extra_builtin_skill_overrides: Vec::new(),
        rlm_subagent_host: None,
        usage_store: None,

        inbox: None,
        progress_note_emit: None,
        rlm_depth: None,
        daemonless,
        telemetry: None,
        model_info: None,
        mcp_manager: None,
        kernel_ready_gate: None,
        prewarm_ipython_kernel: None,
        on_background_work_settled: None,
        cell_wake: None,
        on_background_cell,
        bash_notice_wake,
        queued_goal_context_purge: None,
        queued_steering_probe: None,
        should_stop_after_turn: None,
        image_model_router: None,
    })
    .await
    .expect("create_session");

    tokio::time::timeout(
        std::time::Duration::from_secs(240),
        engine.session.prompt(
            "run the cells",
            pa_core::session_engine::PromptOptions::default(),
        ),
    )
    .await
    .expect("the turn must not wait out the whole sleep")
    .expect("prompt");

    let entries = serde_json::to_value(engine.session.entries().await).expect("entries json");
    CellRun {
        _dir: dir,
        _env: env,
        engine,
        provider,
        entries,
        outcomes,
        wake_fires,
        wake_notify,
    }
}

/// Wait (bounded) for the one background-cell outcome.
async fn background_outcome(outcomes: &Outcomes) -> pa_core::kernel::shared::BackgroundCellOutcome {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if let Some(outcome) = outcomes.lock().unwrap().pop() {
            return outcome;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the background completion never fired"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn a_cell_past_its_wait_budget_auto_backgrounds_and_the_turn_continues() {
    let Some(kernel_python) = kernel_python() else {
        return;
    };
    let run = run_cells(
        &kernel_python,
        Embedding::DaemonWorker,
        vec![
            ("call-1", json!({ "code": "x = 41" })),
            (
                "call-2",
                json!({ "code": "import time\nprint('before')\ntime.sleep(3)\nprint('after')", "timeout": 1 }),
            ),
            ("call-3", json!({ "code": "print(x + 1)" })),
        ],
    )
    .await;

    // The over-budget cell returns early: ok, with the partial output and the
    // backgrounded note naming the cell; it is never an interrupt error.
    let (status, text) = tool_result(&run.entries, "call-2");
    assert_eq!(status, "ok", "{text}");
    assert!(text.contains("before"), "{text}");
    assert!(text.contains("auto-backgrounded"), "{text}");
    assert!(!text.contains("interrupted after"), "{text}");
    assert!(!text.contains("<ipython_kernel_reset>"), "{text}");

    // The turn continued and the namespace is intact.
    let (status, text) = tool_result(&run.entries, "call-3");
    assert_eq!(status, "ok", "{text}");
    assert!(text.contains("42"), "{text}");

    // The cell kept running to completion in the background: the sink sees
    // its full output and an ok status.
    let outcome = background_outcome(&run.outcomes).await;
    assert_eq!(
        outcome.reason,
        pa_core::kernel::shared::DetachReason::WaitBudget(1_000)
    );
    assert_eq!(
        outcome.result.status,
        pa_core::kernel::shared::ExecuteStatus::Ok
    );
    assert!(outcome.result.stdout.contains("after"), "{outcome:?}");
}

/// A backgrounded cell waiting at an await point no longer locks the kernel:
/// the next cell runs at once beside it, and the backgrounded cell's
/// `[cell-done]` notice still carries its output tail.
#[tokio::test]
async fn a_new_cell_runs_beside_a_backgrounded_cell_that_awaits() {
    let Some(kernel_python) = kernel_python() else {
        return;
    };
    let run = run_cells(
        &kernel_python,
        Embedding::DaemonWorker,
        vec![
            ("call-1", json!({ "code": "x = 41" })),
            (
                "call-2",
                json!({ "code": "import asyncio\nprint('before')\nawait asyncio.sleep(4)\nprint('after')", "timeout": 1 }),
            ),
            ("call-3", json!({ "code": "print(x + 1)" })),
        ],
    )
    .await;

    let (status, text) = tool_result(&run.entries, "call-2");
    assert_eq!(status, "ok", "{text}");
    assert!(text.contains("auto-backgrounded"), "{text}");
    let (status, text) = tool_result(&run.entries, "call-3");
    assert_eq!(status, "ok", "{text}");
    assert!(text.contains("42"), "{text}");
    // The turn ended while the backgrounded cell still awaited: call-3 never
    // waited for it to settle.
    assert!(
        run.outcomes.lock().unwrap().is_empty(),
        "the backgrounded cell settled before the next cell ran"
    );

    let outcome = background_outcome(&run.outcomes).await;
    let notice =
        pa_core::session_engine::bash_notices::KernelNotice::background_cell_completion(&outcome);
    let text = serde_json::to_value(&notice.row.content).expect("notice content");
    let text = text.as_str().expect("a text-only notice");
    assert!(
        text.starts_with("<harness_notice kind=\"cell_completed\" id=\""),
        "{text}"
    );
    assert!(text.contains("status=\"ok\""), "{text}");
    assert!(text.ends_with("before\nafter\n</harness_notice>"), "{text}");
}

/// T-0328: the daemonless print host (`prime-agent -p`) honors the cell
/// wait budget. The budget used to arm only in daemon-backed sessions, so
/// there a `python_repl(timeout: 2)` call on a 30-second cell held the
/// whole turn for the cell's full duration (the Terminal-Bench run spun
/// 840s on a 90s timeout). The print host's in-process notice lane is a
/// completion lane, so the budget arms there too: the call returns at its
/// budget with the auto-background note while the cell keeps running.
#[tokio::test]
async fn a_daemonless_print_session_honors_the_cell_wait_budget() {
    let Some(kernel_python) = kernel_python() else {
        return;
    };
    let started = std::time::Instant::now();
    let run = run_cells(
        &kernel_python,
        Embedding::DaemonlessPrint,
        vec![(
            "call-1",
            json!({ "code": "import asyncio
print('before')
await asyncio.sleep(30)
print('CELL_END_MARK')", "timeout": 2 }),
        )],
    )
    .await;

    // The call settled at its ~2s budget, never the cell's 30s end: the
    // whole prompt (kernel boot included) finishes far short of the sleep.
    let (status, text) = tool_result(&run.entries, "call-1");
    assert_eq!(status, "ok", "{text}");
    assert!(text.contains("before"), "{text}");
    assert!(text.contains("auto-backgrounded"), "{text}");
    assert!(text.contains("2s wait budget"), "{text}");
    assert!(!text.contains("CELL_END_MARK"), "{text}");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(20),
        "the call must settle at its budget, not the cell's 30s sleep: {:?}",
        started.elapsed()
    );

    assert!(
        run.engine.has_background_cells(),
        "detached cell must keep has_background_cells() true until completion settles"
    );

    // The detached cell's completion rides the in-process lane: its wake
    // fires when the cell settles (bounded by the 30s sleep).
    run.wait_for_wake(std::time::Duration::from_secs(40)).await;
}

/// The print lane delivers an auto-backgrounded cell's completion: the wake
/// the embedding supplies fires when the cell settles, and the steered
/// `[cell-done]` row admits on the next prompt (a short sleep keeps this
/// lane check quick; the budget-return itself is covered above).
#[tokio::test]
async fn a_daemonless_print_session_delivers_the_backgrounded_cell_completion() {
    let Some(kernel_python) = kernel_python() else {
        return;
    };
    let run = run_cells(
        &kernel_python,
        Embedding::DaemonlessPrint,
        vec![(
            "call-1",
            json!({ "code": "import asyncio
print('lane-before')
await asyncio.sleep(3)
print('lane-after')", "timeout": 1 }),
        )],
    )
    .await;

    let (status, text) = tool_result(&run.entries, "call-1");
    assert_eq!(status, "ok", "{text}");
    assert!(text.contains("auto-backgrounded"), "{text}");

    assert!(
        run.engine.has_background_cells(),
        "detached cell must keep has_background_cells() true while sleeping"
    );

    // The completion (3s, past the prompt's end) fires the lane's wake...
    run.wait_for_wake(std::time::Duration::from_secs(15)).await;
    // ...and its [cell-done] row admits on the next prompt.
    run.provider.push_text_turn("collect the notice");
    run.prompt("collect the notice").await;
    assert!(
        !run.engine.has_background_cells(),
        "has_background_cells() must clear once the detached cell completes"
    );
    let entries = run.entries().await;
    let text = serde_json::to_string(&entries).expect("entries json");
    assert!(text.contains("cell_completed"), "{text}");
    assert!(text.contains("lane-after"), "{text}");
}

/// The text blocks of one `python_repl` call, joined.
async fn repl_call(tool: &pa_core::ToolDefinition, args: Value) -> anyhow::Result<String> {
    let result = (tool.execute)("call", args, None, None).await?;
    Ok(result
        .content
        .iter()
        .filter_map(|block| match block {
            pa_core::ToolContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n"))
}

/// The next background-cell completion, bounded.
async fn next_outcome(
    outcomes: &mut tokio::sync::mpsc::UnboundedReceiver<
        pa_core::kernel::shared::BackgroundCellOutcome,
    >,
) -> pa_core::kernel::shared::BackgroundCellOutcome {
    tokio::time::timeout(std::time::Duration::from_secs(10), outcomes.recv())
        .await
        .expect("a background completion")
        .expect("the provisioner is alive")
}

/// The cell id an auto-background note names.
fn backgrounded_cell(text: &str) -> String {
    text.split("auto-backgrounded (cell ")
        .nth(1)
        .and_then(|rest| rest.split(')').next())
        .unwrap_or_else(|| panic!("no auto-background note: {text}"))
        .to_string()
}

/// Release a real detached cell only after its call returns, then carry its
/// late display attachments through the notice, loop, and provider boundary.
#[tokio::test]
async fn detached_cell_media_reaches_the_provider_boundary() {
    use pa_core::kernel::provisioner::{
        IpythonKernelProvisioner as KernelProvisioner, IpythonKernelProvisionerOptions,
    };

    let Some(kernel_python) = kernel_python() else {
        return;
    };
    let dir = tempfile::tempdir().expect("temp dir");
    let go = dir.path().join("go");
    let (outcome_tx, mut outcome_rx) = tokio::sync::mpsc::unbounded_channel();
    let provisioner = KernelProvisioner::new(
        dir.path(),
        IpythonKernelProvisionerOptions {
            python: Some(kernel_python),
            cell_timeout_ms: Some(60_000),
            on_background_cell: Some(std::sync::Arc::new(move |outcome| {
                let _ = outcome_tx.send(outcome);
            })),
            ..Default::default()
        },
    );
    let tool = pa_core::create_ipython_tool_definition(
        "",
        pa_core::IpythonToolOptions {
            provisioner: std::sync::Arc::new(provisioner),
            on_late_sent_agent_message: None,
            spin_detector: None,
        },
    );
    let code = format!(
        "import asyncio, os\nfrom rlm import emit\nwhile not os.path.exists({:?}):\n    await asyncio.sleep(0.05)\nprint('media ready')\nfor mime_type, data in [('video/mp4', 'bXA0'), ('image/png', 'cG5n'), ('video/webm', 'd2VibQ==')]:\n    emit({{'application/vnd.prime-agent.attachment+json': {{'mime_type': mime_type, 'data': data}}}})",
        go.display().to_string(),
    );
    let cell_id = backgrounded_cell(
        &repl_call(&tool, json!({ "code": code, "timeout": 1 }))
            .await
            .expect("the cell auto-backgrounds"),
    );
    std::fs::write(&go, "").expect("release the detached cell");
    let outcome = next_outcome(&mut outcome_rx).await;
    assert_eq!(outcome.cell_id, cell_id);
    assert_eq!(
        outcome.result.status,
        pa_core::kernel::shared::ExecuteStatus::Ok
    );
    let notice =
        pa_core::session_engine::bash_notices::KernelNotice::background_cell_completion(&outcome);
    let expected = json!([
        {
            "type": "text",
            "text": format!(
                "<harness_notice kind=\"cell_completed\" id=\"{cell_id}\" status=\"ok\" duration=\"{}.{:01}s\">\nmedia ready\n</harness_notice>",
                outcome.result.duration_ms / 1_000,
                (outcome.result.duration_ms % 1_000) / 100,
            ),
        },
        { "type": "image", "data": "cG5n", "mimeType": "image/png" },
        { "type": "video", "data": "bXA0", "mimeType": "video/mp4" },
        { "type": "video", "data": "d2VibQ==", "mimeType": "video/webm" },
    ]);
    assert_eq!(serde_json::to_value(&notice.row.content).unwrap(), expected);
    let row: pa_agent::types::AgentMessage = serde_json::from_value(
        serde_json::to_value(pa_types::session::AgentMessage::Custom(notice.row)).unwrap(),
    )
    .unwrap();
    let converted = pa_core::session_engine::messages::loop_convert_to_llm(vec![row]);
    let [message] = converted.as_slice() else {
        panic!("the detached completion must reach the provider: {converted:?}");
    };
    let provider: pa_types::ai::Message =
        serde_json::from_value(serde_json::to_value(message).unwrap()).unwrap();
    let pa_types::ai::Message::User(user) = provider else {
        panic!("expected provider user message");
    };
    assert_eq!(serde_json::to_value(user.content).unwrap(), expected);
}

/// `stop_cell` stops only the named backgrounded cell and runs the call's
/// code once the stop settled: a blocking cell stops on its interrupt while
/// an awaiting cell beside it keeps running, and a cell that ignores the
/// interrupt restarts the kernel before the code runs.
#[tokio::test]
async fn stop_cell_stops_only_the_named_backgrounded_cell_then_runs_the_code() {
    use pa_core::kernel::provisioner::{
        IpythonKernelProvisioner as KernelProvisioner, IpythonKernelProvisionerOptions,
    };
    let Some(kernel_python) = kernel_python() else {
        return;
    };
    let dir = tempfile::tempdir().expect("temp dir");
    let go = dir.path().join("go");
    let (outcome_tx, mut outcome_rx) = tokio::sync::mpsc::unbounded_channel();
    let provisioner = KernelProvisioner::new(
        dir.path(),
        IpythonKernelProvisionerOptions {
            python: Some(kernel_python),
            cell_timeout_ms: Some(60_000),
            on_background_cell: Some(std::sync::Arc::new(move |outcome| {
                let _ = outcome_tx.send(outcome);
            })),
            ..Default::default()
        },
    );
    let tool = pa_core::create_ipython_tool_definition(
        "",
        pa_core::IpythonToolOptions {
            provisioner: std::sync::Arc::new(provisioner),
            on_late_sent_agent_message: None,
            spin_detector: None,
        },
    );

    repl_call(&tool, json!({ "code": "x = 41" })).await.unwrap();
    let awaiter = backgrounded_cell(
        &repl_call(
            &tool,
            json!({ "code": format!("import asyncio, os\nwhile not os.path.exists({:?}):\n    await asyncio.sleep(0.05)\nprint('awaiter done')", go.display().to_string()), "timeout": 1 }),
        )
        .await
        .unwrap(),
    );
    let blocker = backgrounded_cell(
        &repl_call(
            &tool,
            json!({ "code": "import time\ntime.sleep(120)", "timeout": 1 }),
        )
        .await
        .unwrap(),
    );

    let text = repl_call(
        &tool,
        json!({ "code": "print(x + 1)", "stop_cell": blocker }),
    )
    .await
    .unwrap();
    assert_eq!(text.trim_end(), format!("Stopped cell '{blocker}'.\n42"));
    // The awaiting cell cannot settle before the release below, so the first
    // completion is the stopped cell's.
    let stopped = next_outcome(&mut outcome_rx).await;
    assert_eq!(stopped.cell_id, blocker);
    assert_eq!(
        stopped.result.error.map(|error| error.ename).as_deref(),
        Some("KeyboardInterrupt")
    );

    let refusal = repl_call(
        &tool,
        json!({ "code": "print('ran')", "stop_cell": blocker }),
    )
    .await
    .unwrap_err();
    assert_eq!(
        refusal.to_string(),
        format!("No running backgrounded cell '{blocker}', so this cell did not run.")
    );

    std::fs::write(&go, "").expect("release the awaiting cell");
    let completion = next_outcome(&mut outcome_rx).await;
    assert_eq!(completion.cell_id, awaiter);
    assert_eq!(
        completion.result.status,
        pa_core::kernel::shared::ExecuteStatus::Ok
    );
    assert!(
        completion.result.stdout.contains("awaiter done"),
        "{completion:?}"
    );

    let stubborn = backgrounded_cell(
        &repl_call(
            &tool,
            json!({ "code": "import time\ntry:\n    time.sleep(120)\nexcept KeyboardInterrupt:\n    while True:\n        time.sleep(0.05)", "timeout": 1 }),
        )
        .await
        .unwrap(),
    );
    let text = repl_call(
        &tool,
        json!({ "code": "print('fresh')", "stop_cell": stubborn }),
    )
    .await
    .unwrap();
    assert!(
        text.starts_with(&format!(
            "Cell '{stubborn}' ignored the interrupt; the kernel restarted and unsnapshotted state was lost.\n<ipython_kernel_reset>"
        )),
        "{text}"
    );
    assert!(
        text.trim_end()
            .ends_with("</ipython_kernel_reset>\n\nfresh"),
        "{text}"
    );
}
