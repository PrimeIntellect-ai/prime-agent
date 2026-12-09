#![allow(
    clippy::large_futures,
    clippy::too_many_lines,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss
)]
#![cfg(unix)]

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use pa_core::kernel::bootstrap::build_rlm_bootstrap_code;
use pa_core::kernel::manager::{KernelStartOptions, ReplKernelManager};
use pa_core::kernel::shared::{
    ExecuteOptions, ExecuteStatus, HostRequestHandlers, KernelBashCommands, KernelManagerOptions,
    KernelShutdownOptions, KernelSnapshotConfig,
};
use pa_core::kernel::state_snapshot::{manifest_path_in, snapshot_path_in};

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

fn test_options(snapshot_dir: Option<&std::path::Path>) -> Option<KernelManagerOptions> {
    let python = kernel_python()?;
    Some(KernelManagerOptions {
        python: Some(python),
        cwd: Some(std::env::temp_dir()),
        env: HashMap::new(),
        session_id: Some("integration-test".to_string()),
        host_handlers: HostRequestHandlers::new(),
        python_skills: Vec::new(),
        on_background_work_settled: None,
        pending_detached_completions: None,
        snapshot: snapshot_dir.map(|dir| KernelSnapshotConfig {
            path: snapshot_path_in(dir),
            manifest_path: manifest_path_in(dir),
            max_bytes: None,
            max_variable_bytes: None,
            debounce_ms: None,
        }),
        bootstrap_code: Some(build_rlm_bootstrap_code(&[], false)),
        stderr_log_path: None,
    })
}

async fn started_manager(options: KernelManagerOptions) -> ReplKernelManager {
    let bootstrap = options
        .bootstrap_code
        .clone()
        .expect("tests always pass the RLM bootstrap");
    let manager = ReplKernelManager::new(options);
    manager
        .start(KernelStartOptions::default())
        .await
        .expect("kernel must start");
    let result = manager
        .execute(&bootstrap, ExecuteOptions::default())
        .await
        .expect("bootstrap execute must not fail");
    assert_eq!(
        result.status,
        ExecuteStatus::Ok,
        "rlm runtime bootstrap failed: {}",
        result.stderr
    );
    manager
}

async fn execute(
    manager: &ReplKernelManager,
    code: &str,
) -> pa_core::kernel::shared::ExecuteResult {
    let result = manager
        .execute(code, ExecuteOptions::default())
        .await
        .expect("execute must not fail");
    result
}

#[tokio::test]
async fn kernel_state_persists_across_cells_and_turns() {
    let Some(options) = test_options(None) else {
        return;
    };
    let manager = started_manager(options).await;

    let first = execute(&manager, "x = 21\ny = 'hello'\nprint('defined')").await;
    assert_eq!(first.status, ExecuteStatus::Ok);
    assert_eq!(first.stdout.trim(), "defined");
    assert_eq!(
        first.result, None,
        "assignment cells produce no trailing result"
    );

    let second = execute(&manager, "x * 2").await;
    assert_eq!(second.status, ExecuteStatus::Ok);
    assert_eq!(
        second.result.as_deref(),
        Some("42"),
        "trailing expression repr is captured"
    );

    let third = execute(&manager, "_ + 1").await;
    assert_eq!(third.result.as_deref(), Some("43"));

    let fourth = execute(
        &manager,
        "import asyncio\nresult = await asyncio.sleep(0, 'done')\nresult",
    )
    .await;
    assert_eq!(fourth.result.as_deref(), Some("'done'"));

    let error = execute(&manager, "1 / 0").await;
    assert_eq!(error.status, ExecuteStatus::Error);
    let kernel_error = error.error.expect("error cell carries the kernel error");
    assert_eq!(kernel_error.ename, "ZeroDivisionError");
    assert!(!kernel_error.traceback.is_empty());
    let after = execute(&manager, "x").await;
    assert_eq!(after.result.as_deref(), Some("21"));

    let shutdown = manager.shutdown(KernelShutdownOptions::default()).await;
    assert!(shutdown.is_ok());
}

#[tokio::test]
async fn background_thread_output_is_separated_from_cell_output() {
    let Some(options) = test_options(None) else {
        return;
    };
    let manager = started_manager(options).await;
    let first = execute(
        &manager,
        "import threading, time\ndef _bg():\n    time.sleep(0.3)\n    print('late from thread')\nt = threading.Thread(target=_bg); t.start()\nprint('from cell')",
    )
    .await;
    assert_eq!(first.stdout.trim(), "from cell");
    assert_eq!(first.status, ExecuteStatus::Ok);

    let second = execute(&manager, "time.sleep(0.5)").await;
    assert!(
        second
            .background_output
            .as_deref()
            .unwrap_or_default()
            .contains("late from thread"),
        "late thread output surfaces as background output, got {:?}",
        second.background_output
    );
    manager
        .shutdown(KernelShutdownOptions::default())
        .await
        .expect("shutdown");
}

#[tokio::test]
async fn rlm_bootstrap_injects_the_kernel_surface() {
    let Some(base) = test_options(None) else {
        return;
    };
    let options = KernelManagerOptions {
        bootstrap_code: Some(build_rlm_bootstrap_code(&[], false)),
        ..base
    };
    let manager = started_manager(options).await;

    let result = execute(
        &manager,
        "callable(rlm.spawn) and callable(rlm.find_models) and hasattr(rlm, 'harness') and callable(bash) and hasattr(rlm, 'get_harness_state')",
    )
    .await;
    assert_eq!(
        result.status,
        ExecuteStatus::Ok,
        "bootstrap must bind the RLM surface"
    );
    assert_eq!(
        result.result.as_deref(),
        Some("True"),
        "rlm/bash/harness must be usable"
    );

    manager
        .shutdown(KernelShutdownOptions::default())
        .await
        .expect("shutdown");
}

#[tokio::test]
async fn host_requests_round_trip_to_registered_handlers() {
    let mut handlers = HostRequestHandlers::new();
    handlers.register(
        "rlm.find_models",
        pa_core::kernel::shared::host_handler(|payload| async move {
            assert_eq!(payload.data["query"], "glm");
            assert_eq!(payload.data["limit"], 2);
            Ok(serde_json::json!({
                "models": [
                    {"provider": "pi", "id": "glm-5.3", "name": "GLM", "selector": "pi/glm-5.3"}
                ]
            }))
        }),
    );
    let Some(base) = test_options(None) else {
        return;
    };
    let options = KernelManagerOptions {
        host_handlers: handlers,
        bootstrap_code: Some(build_rlm_bootstrap_code(&[], false)),
        ..base
    };
    let manager = started_manager(options).await;

    let result = execute(
        &manager,
        "result = await rlm.find_models('glm', 2)\nresult[0].selector",
    )
    .await;
    assert_eq!(result.status, ExecuteStatus::Ok, "cell: {:?}", result.error);
    assert_eq!(result.result.as_deref(), Some("'pi/glm-5.3'"));

    let error = execute(
        &manager,
        "import rlm\nawait rlm.host_request('nope.custom', {})",
    )
    .await;
    assert_eq!(error.status, ExecuteStatus::Error);
    let message = error
        .error
        .as_ref()
        .map(|kernel_error| kernel_error.evalue.as_str())
        .unwrap_or_default();
    assert!(
        message.contains("not available in this session"),
        "expected the TS unavailable-handler error, got stderr {:?} error {:?}",
        error.stderr,
        error.error
    );

    let ended = execute(&manager, "result = await rlm.end_turn()\nresult").await;
    assert_eq!(ended.status, ExecuteStatus::Ok, "cell: {:?}", ended.error);
    assert_eq!(ended.result.as_deref(), Some("{'endedTurn': True}"));
    assert!(
        ended.ended_turn,
        "the end-turn flag must ride the settled result"
    );

    manager
        .shutdown(KernelShutdownOptions::default())
        .await
        .expect("shutdown");
}

#[tokio::test]
async fn kill9_then_restart_revives_snapshot_and_reports_unserializable() {
    let dir = tempfile::tempdir().expect("tempdir");
    let Some(options) = test_options(Some(dir.path())) else {
        return;
    };
    let manager = started_manager(options).await;

    execute(
        &manager,
        "answer = 42\nitems = ['a', 'b']\nimport socket\nconn = socket.socket()",
    )
    .await;
    execute(&manager, "answer += 0").await;

    let snapshot = tokio::time::timeout(Duration::from_secs(15), manager.snapshot_state())
        .await
        .expect("snapshot must settle")
        .expect("snapshot must run while the kernel is up");
    assert!(
        snapshot.saved.contains(&"answer".to_string()),
        "saved: {:?}",
        snapshot.saved
    );
    assert!(
        snapshot.skipped.iter().any(|skip| skip.name == "conn"),
        "an open socket must be skipped and reported, got: {:?}",
        snapshot.skipped
    );

    let pid = manager.process_id().expect("kernel pid");
    assert!(pid > 0);
    let _ =
        pa_core::platform::process::kill_pid(pid as i32, pa_core::platform::process::Signal::Kill);
    for _ in 0..100 {
        if manager.is_defunct() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(manager.is_defunct(), "killed kernel must settle defunct");

    let Some(options) = test_options(Some(dir.path())) else {
        return;
    };
    let revived = started_manager(options).await;
    let restore = tokio::time::timeout(Duration::from_secs(15), revived.restore_state())
        .await
        .expect("restore must settle");
    let restore = restore.expect("restore must run");
    assert!(
        restore.restored.contains(&"answer".to_string())
            && restore.restored.contains(&"items".to_string()),
        "restored: {:?}",
        restore.restored
    );

    let check = execute(&revived, "answer").await;
    assert_eq!(check.result.as_deref(), Some("42"));
    let items = execute(&revived, "items").await;
    assert_eq!(items.result.as_deref(), Some("['a', 'b']"));
    let missing = execute(&revived, "'conn' in dir()").await;
    assert_eq!(
        missing.result.as_deref(),
        Some("False"),
        "conn must be dropped"
    );

    revived
        .shutdown(KernelShutdownOptions {
            snapshot: true,
            drain_host_requests: true,
        })
        .await
        .expect("shutdown");
}

#[tokio::test]
async fn background_bash_settlement_fires_the_callback_once() {
    let Some(mut options) = test_options(None) else {
        return;
    };
    let settled = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = std::sync::Arc::clone(&settled);
    let settled_notify = std::sync::Arc::new(tokio::sync::Notify::new());
    let notify = std::sync::Arc::clone(&settled_notify);
    options.on_background_work_settled = Some(std::sync::Arc::new(move || {
        counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        notify.notify_one();
    }));
    let manager = started_manager(options).await;

    execute(&manager, "from rlm import bash").await;
    execute(&manager, "live = bash('sleep 600')").await;
    assert!(
        manager.has_background_work(),
        "the handle must register on the activity track"
    );
    assert_eq!(settled.load(std::sync::atomic::Ordering::SeqCst), 0);

    execute(&manager, "live.kill()").await;
    let notified = settled_notify.notified();
    tokio::time::timeout(Duration::from_secs(10), notified)
        .await
        .expect("the settlement callback must fire");
    assert!(
        !manager.has_background_work(),
        "the handle's completion must settle the track"
    );
    assert_eq!(settled.load(std::sync::atomic::Ordering::SeqCst), 1);

    manager
        .shutdown(KernelShutdownOptions::default())
        .await
        .expect("shutdown");
    assert_eq!(settled.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[tokio::test]
async fn kernel_teardown_with_live_handles_settles_the_callback_once() {
    let Some(mut options) = test_options(None) else {
        return;
    };
    let settled = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = std::sync::Arc::clone(&settled);
    options.on_background_work_settled = Some(std::sync::Arc::new(move || {
        counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }));
    let manager = started_manager(options).await;

    execute(&manager, "from rlm import bash").await;
    execute(&manager, "first = bash('sleep 600')").await;
    execute(&manager, "second = bash('sleep 600')").await;
    assert!(manager.has_background_work());
    assert_eq!(settled.load(std::sync::atomic::Ordering::SeqCst), 0);

    manager.kill();
    assert!(!manager.has_background_work());
    assert_eq!(settled.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[tokio::test]
async fn cell_result_summarizes_the_bash_commands_it_ran() {
    let Some(options) = test_options(None) else {
        return;
    };
    let manager = started_manager(options).await;
    execute(&manager, "from rlm import bash").await;

    let result = execute(
        &manager,
        "async def sh(cmd):\n    return await bash(cmd)\nawait sh(\"echo one\\necho two\")\nawait bash(\"true\")",
    )
    .await;

    assert_eq!(result.status, ExecuteStatus::Ok);
    assert_eq!(
        result.bash_commands,
        Some(KernelBashCommands {
            first: "echo one\necho two".to_string(),
            count: 2,
            lines: 3,
        })
    );
    manager
        .shutdown(KernelShutdownOptions::default())
        .await
        .expect("shutdown");
}

#[tokio::test]
async fn graceful_shutdown_flushes_the_final_snapshot() {
    let dir = tempfile::tempdir().expect("tempdir");
    let Some(options) = test_options(Some(dir.path())) else {
        return;
    };
    let manager = started_manager(options).await;
    execute(&manager, "persisted = 'value'\n").await;

    let performed = tokio::time::timeout(
        Duration::from_secs(15),
        manager.shutdown(KernelShutdownOptions {
            snapshot: true,
            drain_host_requests: true,
        }),
    )
    .await
    .expect("shutdown must settle");
    assert!(performed.expect("shutdown result"));

    let Some(options) = test_options(Some(dir.path())) else {
        return;
    };
    let revived = started_manager(options).await;
    let restore = revived
        .restore_state()
        .await
        .expect("restore after graceful shutdown");
    assert!(
        restore.restored.contains(&"persisted".to_string()),
        "graceful shutdown must persist the namespace, got {:?}",
        restore.restored
    );
    revived
        .shutdown(KernelShutdownOptions::default())
        .await
        .expect("shutdown");
}
