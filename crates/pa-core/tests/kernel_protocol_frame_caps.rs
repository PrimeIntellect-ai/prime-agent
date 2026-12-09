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
use std::time::{Duration, Instant};

use pa_core::kernel::manager::{KernelStartOptions, ReplKernelManager};
use pa_core::kernel::shared::{
    ExecuteOptions, ExecuteStatus, HostRequestHandlers, KernelManagerOptions, KernelShutdownOptions,
};

fn fake_runtime_path() -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/protocol_caps_kernel.py")
}

fn manager(python: std::path::PathBuf) -> ReplKernelManager {
    ReplKernelManager::new(KernelManagerOptions {
        python: Some(python),
        cwd: Some(std::env::temp_dir()),
        env: HashMap::new(),
        session_id: Some("protocol-caps-test".to_string()),
        host_handlers: HostRequestHandlers::new(),
        python_skills: Vec::new(),
        snapshot: None,
        bootstrap_code: None,
        stderr_log_path: None,
        on_background_work_settled: None,
        pending_detached_completions: None,
    })
}

#[tokio::test]
async fn oversized_unterminated_protocol_line_poisons_and_repairs() {
    let manager = manager(fake_runtime_path());
    manager
        .start(KernelStartOptions::default())
        .await
        .expect("fake kernel must start");

    let corrupt = manager
        .execute("corrupt-huge-line", ExecuteOptions::default())
        .await;
    let error = corrupt.expect_err("the oversized line must fail the request");
    assert!(
        error.to_string().contains("oversized protocol line"),
        "unexpected error: {error:#}"
    );

    let follow = manager.execute("42", ExecuteOptions::default()).await;
    let follow = follow.expect("follow-up execute must not fail");
    assert_eq!(follow.status, ExecuteStatus::Ok);
    assert_eq!(follow.result, None);

    let shutdown = manager.shutdown(KernelShutdownOptions::default()).await;
    assert!(shutdown.is_ok());
}

#[tokio::test]
async fn normal_protocol_lines_still_stream_through_the_bounded_reader() {
    let manager = manager(fake_runtime_path());
    manager
        .start(KernelStartOptions::default())
        .await
        .expect("fake kernel must start");
    for i in 0..50 {
        let result = manager
            .execute(&format!("cell-{i}"), ExecuteOptions::default())
            .await
            .expect("execute must not fail");
        assert_eq!(result.status, ExecuteStatus::Ok);
    }
    let unicode = manager
        .execute("unicode-blank-frame", ExecuteOptions::default())
        .await
        .expect("Unicode blank line must not poison the reader");
    assert_eq!(
        (unicode.status, unicode.stdout.as_str()),
        (ExecuteStatus::Ok, "big")
    );
    let _ = tokio::time::timeout(
        Duration::from_secs(10),
        manager.shutdown(KernelShutdownOptions::default()),
    )
    .await;
}

#[tokio::test]
async fn multi_mib_blank_protocol_line_is_read_in_linear_time() {
    let manager = manager(fake_runtime_path());
    manager
        .start(KernelStartOptions::default())
        .await
        .expect("fake kernel must start");
    let started = Instant::now();
    let result = manager
        .execute("big-frame", ExecuteOptions::default())
        .await
        .expect("execute must not fail");
    let elapsed = started.elapsed();
    assert_eq!(
        (result.status, result.stdout.as_str()),
        (ExecuteStatus::Ok, "big")
    );
    assert!(
        elapsed < Duration::from_secs(3),
        "31 MiB blank line took {elapsed:?}"
    );
    assert!(manager
        .shutdown(KernelShutdownOptions::default())
        .await
        .is_ok());
}
