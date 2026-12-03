// Pedantic-gate dispositions as src/lib.rs (large_futures/too_many_lines/casts).
#![allow(clippy::large_futures, clippy::too_many_lines)]
// The live kernel targets are unix-only, like their siblings.
#![cfg(unix)]

//! Verifier: `rlm.ask_user_choice` over a REAL kernel and the session
//! wiring's host handlers. The tests answer, time out, cancel, interrupt,
//! and detach a pending choice through the worker-scoped broker, and read
//! the session log entries and worker events it produces.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use pa_core::kernel::cancellation::AbortSignal;
use pa_core::kernel::provisioner::{IpythonKernelProvisioner, IpythonKernelProvisionerOptions};
use pa_core::kernel::shared::{BackgroundCellOutcome, ExecuteOptions, ExecuteResult};
use pa_core::session::manager::SessionManager;
use pa_core::session_engine::runtime_wiring::{wire_session_runtime, RlmWiring};
use pa_core::session_engine::user_choice::{UserChoiceAnswer, UserChoiceBroker};
use pa_types::session::FileEntry;
use serde_json::{json, Value};

/// The kernel Python with prime-agent-runtime installed (see
/// `kernel_snapshot_resume.rs`); skipped with a note when absent.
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
        "kernel python {} not found; skipping live user choice test",
        candidate.display()
    );
    None
}

struct Harness {
    _dir: tempfile::TempDir,
    provisioner: IpythonKernelProvisioner,
    broker: Arc<UserChoiceBroker>,
    session: Arc<tokio::sync::Mutex<SessionManager>>,
    events: Arc<Mutex<Vec<Value>>>,
}

fn harness(python: PathBuf, broker: Option<Arc<UserChoiceBroker>>) -> Harness {
    let dir = tempfile::TempDir::new().unwrap();
    let events = Arc::new(Mutex::new(Vec::new()));
    if let Some(broker) = &broker {
        let sink = Arc::clone(&events);
        broker.set_emit(Arc::new(move |event| sink.lock().unwrap().push(event)));
    }
    let wiring = wire_session_runtime(
        SessionManager::in_memory(dir.path()),
        dir.path(),
        RlmWiring {
            user_choices: broker.clone(),
            ..RlmWiring::default()
        },
        None,
        None,
    );
    let provisioner = IpythonKernelProvisioner::new(
        dir.path(),
        IpythonKernelProvisionerOptions {
            python: Some(python),
            host_handlers: wiring.handlers,
            ..Default::default()
        },
    );
    Harness {
        _dir: dir,
        provisioner,
        broker: broker.unwrap_or_default(),
        session: wiring.session,
        events,
    }
}

impl Harness {
    async fn run(&self, code: &str, options: ExecuteOptions) -> ExecuteResult {
        let manager = self.provisioner.ensure(None, None).await.unwrap();
        tokio::time::timeout(Duration::from_secs(60), manager.execute(code, options))
            .await
            .expect("the cell settles")
            .unwrap()
    }

    /// The id of the first choice the broker holds, once one is pending.
    async fn pending_choice_id(&self) -> String {
        for _ in 0..600 {
            if let Some(request) = self.broker.pending_requests().first() {
                return request["choiceId"].as_str().unwrap().to_string();
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("no choice became pending");
    }

    /// The `user_choice*` custom entries in log order, without their timestamps.
    async fn choice_entries(&self) -> Vec<(String, Value)> {
        self.session
            .lock()
            .await
            .retained_entries()
            .iter()
            .filter_map(|entry| match entry {
                FileEntry::Custom { payload, .. }
                    if payload.custom_type.starts_with("user_choice") =>
                {
                    let mut data = payload.data.clone().unwrap();
                    let fields = data.as_object_mut().unwrap();
                    fields.remove("requestedAtMs");
                    fields.remove("settledAtMs");
                    Some((payload.custom_type.clone(), data))
                }
                _ => None,
            })
            .collect()
    }

    fn event_types(&self) -> Vec<String> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .map(|event| event["type"].as_str().unwrap().to_string())
            .collect()
    }
}

fn error_of(result: &ExecuteResult) -> (String, String) {
    let error = result.error.as_ref().expect("the cell raised");
    (error.ename.clone(), error.evalue.clone())
}

#[tokio::test]
async fn ask_user_choice_without_broker_is_not_available() {
    let Some(python) = kernel_python() else {
        return;
    };
    let harness = harness(python, None);
    let result = harness
        .run(
            "await rlm.ask_user_choice('Pick one', ['A', 'B'])",
            ExecuteOptions::default(),
        )
        .await;
    assert_eq!(
        error_of(&result),
        (
            "RuntimeError".to_string(),
            "host request type \"rlm.ask_user_choice\" is not available in this session"
                .to_string()
        )
    );
}

#[tokio::test]
async fn answer_returns_index_and_persists_request_then_settle() {
    let Some(python) = kernel_python() else {
        return;
    };
    let harness = Arc::new(harness(python, Some(Arc::default())));
    let answering = {
        let harness = Arc::clone(&harness);
        tokio::spawn(async move {
            let choice_id = harness.pending_choice_id().await;
            harness
                .broker
                .answer(
                    &choice_id,
                    UserChoiceAnswer::Index(1),
                    Some("tui-1".to_string()),
                    &harness.session,
                )
                .await
                .unwrap();
            // The answer returns once the settle entry is written, before
            // the kernel reply reaches the cell.
            (choice_id, harness.choice_entries().await)
        })
    };
    let result = harness
        .run(
            "await rlm.ask_user_choice('Pick one', ['A', 'B'])",
            ExecuteOptions::default(),
        )
        .await;
    assert_eq!(result.result.as_deref(), Some("1"), "{:?}", result.error);
    let (choice_id, entries_at_answer) = answering.await.unwrap();
    let expected = vec![
        (
            "user_choice".to_string(),
            json!({
                "choiceId": choice_id,
                "question": "Pick one",
                "options": ["A", "B"],
                "deadlineMs": null,
            }),
        ),
        (
            "user_choice_settled".to_string(),
            json!({
                "choiceId": choice_id,
                "outcome": "chosen",
                "index": 1,
                "clientId": "tui-1",
            }),
        ),
    ];
    assert_eq!(entries_at_answer, expected);
    assert_eq!(harness.choice_entries().await, expected);
    assert_eq!(
        harness.event_types(),
        ["user_choice_requested", "user_choice_settled"]
    );
    assert!(harness.broker.pending_requests().is_empty());
}

#[tokio::test]
async fn timeout_settles_once_and_late_answer_is_not_pending() {
    let Some(python) = kernel_python() else {
        return;
    };
    let harness = harness(python, Some(Arc::default()));
    let result = harness
        .run(
            "await rlm.ask_user_choice('Pick one', ['A', 'B'], timeout_s=0.2)",
            ExecuteOptions::default(),
        )
        .await;
    assert_eq!(
        error_of(&result),
        (
            "TimeoutError".to_string(),
            "ask_user_choice: no answer within 0.2s".to_string()
        )
    );
    let entries = harness.choice_entries().await;
    let choice_id = entries[0].1["choiceId"].as_str().unwrap().to_string();
    let late = harness
        .broker
        .answer(
            &choice_id,
            UserChoiceAnswer::Index(0),
            None,
            &harness.session,
        )
        .await
        .unwrap_err();
    assert_eq!(
        late.to_string(),
        format!("user choice \"{choice_id}\" is not pending")
    );
    assert_eq!(
        entries[1],
        (
            "user_choice_settled".to_string(),
            json!({ "choiceId": choice_id, "outcome": "timeout" })
        )
    );
    assert_eq!(entries.len(), 2);
}

#[tokio::test]
async fn cancel_paths_settle_with_reason() {
    let Some(python) = kernel_python() else {
        return;
    };
    let harness = Arc::new(harness(python, Some(Arc::default())));
    // A client cancel raises `UserChoiceCancelled` in the cell.
    let cancelling = {
        let harness = Arc::clone(&harness);
        tokio::spawn(async move {
            let choice_id = harness.pending_choice_id().await;
            harness
                .broker
                .answer(&choice_id, UserChoiceAnswer::Cancel, None, &harness.session)
                .await
                .unwrap();
        })
    };
    let result = harness
        .run(
            "await rlm.ask_user_choice('Pick one', ['A', 'B'])",
            ExecuteOptions::default(),
        )
        .await;
    cancelling.await.unwrap();
    assert_eq!(
        error_of(&result),
        (
            "UserChoiceCancelled".to_string(),
            "ask_user_choice: cancelled (user)".to_string()
        )
    );

    // A cell interrupt re-raises the interrupt and withdraws the question.
    let signal = AbortSignal::new();
    let interrupting = {
        let harness = Arc::clone(&harness);
        let signal = signal.clone();
        tokio::spawn(async move {
            let choice_id = harness.pending_choice_id().await;
            signal.abort();
            choice_id
        })
    };
    let result = harness
        .run(
            "await rlm.ask_user_choice('Pick again', ['A', 'B'])",
            ExecuteOptions {
                signal: Some(signal),
                ..ExecuteOptions::default()
            },
        )
        .await;
    let choice_id = interrupting.await.unwrap();
    assert_eq!(error_of(&result).0, "KeyboardInterrupt");
    assert!(harness.broker.pending_requests().is_empty());
    let entries = harness.choice_entries().await;
    assert_eq!(
        entries.last().unwrap(),
        &(
            "user_choice_settled".to_string(),
            json!({ "choiceId": choice_id, "outcome": "cancelled", "reason": "interrupted" })
        )
    );
}

#[tokio::test]
async fn detached_choice_keeps_worker_resident_and_answer_lands_as_cell_done() {
    let Some(python) = kernel_python() else {
        return;
    };
    let harness = harness(python, Some(Arc::default()));
    let (outcome_tx, mut outcome_rx) = tokio::sync::mpsc::unbounded_channel();
    let result = harness
        .run(
            "await rlm.ask_user_choice('Pick one', ['A', 'B'])",
            ExecuteOptions {
                cell_timeout_ms: Some(300),
                on_background_cell: Some(Arc::new(move |outcome: BackgroundCellOutcome| {
                    let _ = outcome_tx.send(outcome);
                })),
                ..ExecuteOptions::default()
            },
        )
        .await;
    assert!(
        result.detached.is_some(),
        "the wait budget detaches the cell"
    );
    // The residency gates read this count: a pending choice keeps the
    // worker from passivating.
    assert_eq!(harness.provisioner.background_work_count(), 1);
    let choice_id = harness.pending_choice_id().await;
    harness
        .broker
        .answer(
            &choice_id,
            UserChoiceAnswer::Index(1),
            None,
            &harness.session,
        )
        .await
        .unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(30), outcome_rx.recv())
        .await
        .expect("the background completion arrives")
        .unwrap();
    assert_eq!(outcome.result.result.as_deref(), Some("1"));
}

/// A kernel that dies mid-question settles the choice `cancelled/
/// interrupted`: the exit cleanup aborts the in-flight host request task,
/// the ask's drop guard settles the question, and the recording lands in
/// the session log — the next answer finds nothing pending.
#[tokio::test]
async fn a_kernel_that_dies_mid_ask_settles_the_choice_as_interrupted() {
    let Some(python) = kernel_python() else {
        return;
    };
    let harness = harness(python, Some(Arc::default()));
    let (outcome_tx, _outcome_rx) = tokio::sync::mpsc::unbounded_channel();
    let result = harness
        .run(
            r"import os, signal, threading, time

def _die():
    time.sleep(2.0)
    os.kill(os.getpid(), signal.SIGKILL)

threading.Thread(target=_die, daemon=True).start()
await rlm.ask_user_choice('Pick one', ['A', 'B'])",
            ExecuteOptions {
                cell_timeout_ms: Some(300),
                on_background_cell: Some(Arc::new(move |outcome: BackgroundCellOutcome| {
                    let _ = outcome_tx.send(outcome);
                })),
                ..ExecuteOptions::default()
            },
        )
        .await;
    assert!(
        result.detached.is_some(),
        "the wait budget detaches the cell"
    );
    let choice_id = harness.pending_choice_id().await;

    // The kernel dies; the exit cleanup aborts the ask's host task, the
    // guard settles the question, and the recording lands.
    let mut settled = None;
    for _ in 0..1200 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let rows = harness.choice_entries().await;
        if rows.len() >= 2 {
            settled = Some(rows);
            break;
        }
    }
    let settled = settled.expect("the dead kernel's ask settled within 60s");
    assert!(
        harness.broker.pending_requests().is_empty(),
        "the guard withdrew the dead kernel's question"
    );
    assert_eq!(
        settled,
        vec![
            (
                "user_choice".to_string(),
                json!({
                    "choiceId": choice_id,
                    "question": "Pick one",
                    "options": ["A", "B"],
                    "deadlineMs": null,
                }),
            ),
            (
                "user_choice_settled".to_string(),
                json!({
                    "choiceId": choice_id,
                    "outcome": "cancelled",
                    "reason": "interrupted",
                }),
            ),
        ]
    );
}
