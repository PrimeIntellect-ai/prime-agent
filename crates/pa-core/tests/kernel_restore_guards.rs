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
use std::path::{Path, PathBuf};
use std::time::Duration;

use pa_core::kernel::bootstrap::build_rlm_bootstrap_code;
use pa_core::kernel::manager::{KernelStartOptions, ReplKernelManager};
use pa_core::kernel::shared::{
    ExecuteOptions, ExecuteStatus, HostRequestHandlers, KernelManagerOptions,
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
        "kernel python {} not found; skipping live restore test",
        candidate.display()
    );
    None
}

fn test_options(
    snapshot_dir: Option<&Path>,
    debounce_ms: Option<u64>,
) -> Option<KernelManagerOptions> {
    let python = kernel_python()?;
    Some(KernelManagerOptions {
        python: Some(python),
        cwd: Some(std::env::temp_dir()),
        env: HashMap::new(),
        session_id: Some("restore-guards-test".to_string()),
        host_handlers: HostRequestHandlers::new(),
        python_skills: Vec::new(),
        snapshot: snapshot_dir.map(|dir| KernelSnapshotConfig {
            path: snapshot_path_in(dir),
            manifest_path: manifest_path_in(dir),
            max_bytes: None,
            max_variable_bytes: None,
            debounce_ms,
        }),
        bootstrap_code: Some(build_rlm_bootstrap_code(&[], false)),
        stderr_log_path: None,
        on_background_work_settled: None,
        pending_detached_completions: None,
    })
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

fn file_bytes(path: &Path) -> Vec<u8> {
    std::fs::read(path).expect("read file")
}

async fn wait_out_debounce(ms: u64) {
    tokio::time::sleep(Duration::from_millis(ms)).await;
}

#[tokio::test]
async fn restored_functions_run_against_live_namespace_globals() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let Some(writer_options) = test_options(Some(dir.path()), None) else {
        return;
    };

    let writer = ReplKernelManager::new(writer_options);
    writer
        .start(KernelStartOptions::default())
        .await
        .expect("kernel must start");
    let defined = execute(
        &writer,
        "G = 1\ndef reader():\n    return G\ndef prober():\n    return late",
    )
    .await;
    assert_eq!(defined.status, ExecuteStatus::Ok);
    let snapshot = writer.snapshot_state().await.expect("snapshot");
    assert!(snapshot.saved.iter().any(|name| name == "reader"));
    writer.kill();

    let Some(reader_options) = test_options(Some(dir.path()), None) else {
        return;
    };
    let reader = ReplKernelManager::new(reader_options);
    reader
        .start(KernelStartOptions::default())
        .await
        .expect("kernel must start");
    let restore = reader.restore_state().await.expect("restore");
    assert!(restore.restored.iter().any(|name| name == "reader"));
    assert!(restore.restored.iter().any(|name| name == "prober"));

    let live = execute(&reader, "G = 2\nreader()").await;
    assert_eq!(
        live.status,
        ExecuteStatus::Ok,
        "reader cell: {:?}",
        live.stderr
    );
    assert_eq!(live.result.as_deref(), Some("2"));

    let late = execute(&reader, "late = 'live'\nprober()").await;
    assert_eq!(
        late.status,
        ExecuteStatus::Ok,
        "prober cell: {:?}",
        late.error.map(|e| e.evalue)
    );
    assert_eq!(late.result.as_deref(), Some("'live'"));

    let shutdown = reader.shutdown(KernelShutdownOptions::default()).await;
    assert!(shutdown.is_ok());
}

#[tokio::test]
async fn post_restore_auto_snapshot_skips_until_a_real_cell_changes_the_namespace() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let snapshot_path = snapshot_path_in(dir.path());
    let manifest_path = manifest_path_in(dir.path());

    let Some(writer_options) = test_options(Some(dir.path()), None) else {
        return;
    };
    let writer = ReplKernelManager::new(writer_options);
    writer
        .start(KernelStartOptions::default())
        .await
        .expect("kernel must start");
    let defined = execute(&writer, "restored_var = 'from-disk'").await;
    assert_eq!(defined.status, ExecuteStatus::Ok);
    let _ = writer
        .shutdown(KernelShutdownOptions {
            snapshot: true,
            drain_host_requests: true,
        })
        .await;
    assert!(
        snapshot_path.exists(),
        "the dispose flush wrote the payload"
    );
    assert!(
        manifest_path.exists(),
        "the dispose flush wrote the manifest"
    );

    let Some(reader_options) = test_options(Some(dir.path()), Some(50)) else {
        return;
    };
    let reader = ReplKernelManager::new(reader_options);
    reader
        .start(KernelStartOptions::default())
        .await
        .expect("kernel must start");
    let restore = reader.restore_state().await.expect("restore");
    assert!(restore.restored.iter().any(|name| name == "restored_var"));

    let bootstrap_code = build_rlm_bootstrap_code(&[], false);
    let bootstrap = reader
        .execute(&bootstrap_code, ExecuteOptions::default())
        .await
        .expect("bootstrap execute must not fail");
    assert_eq!(bootstrap.status, ExecuteStatus::Ok);
    reader.mark_restored_namespace_fresh();

    let payload_before = file_bytes(&snapshot_path);
    let manifest_before = file_bytes(&manifest_path);
    wait_out_debounce(400).await;
    assert_eq!(
        file_bytes(&snapshot_path),
        payload_before,
        "the unchanged namespace must not be re-snapshotted"
    );
    assert_eq!(file_bytes(&manifest_path), manifest_before);

    let changed = execute(&reader, "user_var = 7").await;
    assert_eq!(changed.status, ExecuteStatus::Ok);
    wait_out_debounce(400).await;
    let manifest: serde_json::Value =
        serde_json::from_slice(&file_bytes(&manifest_path)).expect("manifest json");
    let saved = manifest
        .get("savedNames")
        .and_then(|names| names.as_array())
        .expect("savedNames");
    let names: Vec<&str> = saved.iter().filter_map(|name| name.as_str()).collect();
    assert!(names.contains(&"restored_var"));
    assert!(names.contains(&"user_var"));

    let shutdown = reader.shutdown(KernelShutdownOptions::default()).await;
    assert!(shutdown.is_ok());
}

#[tokio::test]
async fn failed_restore_keeps_the_on_disk_payload_through_the_debounced_snapshot() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let snapshot_path = snapshot_path_in(dir.path());
    let manifest_path = manifest_path_in(dir.path());
    std::fs::write(&snapshot_path, b"not-a-snapshot").expect("write bad payload");

    let Some(reader_options) = test_options(Some(dir.path()), Some(50)) else {
        return;
    };
    let reader = ReplKernelManager::new(reader_options);
    reader
        .start(KernelStartOptions::default())
        .await
        .expect("kernel must start");
    assert!(
        reader.restore_state().await.is_none(),
        "the unloadable payload must fail the restore"
    );

    let pass = execute(&reader, "pass").await;
    assert_eq!(pass.status, ExecuteStatus::Ok);
    reader.mark_restored_namespace_fresh();

    wait_out_debounce(400).await;
    assert_eq!(
        file_bytes(&snapshot_path),
        b"not-a-snapshot".to_vec(),
        "the debounced snapshot must not clobber the on-disk payload"
    );
    assert!(
        !manifest_path.exists(),
        "no manifest may be written for a skipped snapshot"
    );

    let _ = reader
        .shutdown(KernelShutdownOptions {
            snapshot: true,
            drain_host_requests: true,
        })
        .await;
    assert_eq!(
        file_bytes(&snapshot_path),
        b"not-a-snapshot".to_vec(),
        "the dispose flush must not clobber the on-disk payload"
    );
    assert!(
        !manifest_path.exists(),
        "no manifest may be written by the guarded dispose flush"
    );
}

fn v2_record(name: &str, blob: &[u8]) -> Vec<u8> {
    let mut record = Vec::new();
    record.extend_from_slice(&(name.len() as u32).to_le_bytes());
    record.extend_from_slice(name.as_bytes());
    record.extend_from_slice(&(blob.len() as u64).to_le_bytes());
    record.extend_from_slice(blob);
    record
}

#[tokio::test]
async fn partial_restore_keeps_the_fuller_on_disk_payload_through_the_dispose_flush() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let snapshot_path = snapshot_path_in(dir.path());
    let manifest_path = manifest_path_in(dir.path());
    let magic = b"PRIME-AGENT-KERNEL-SNAPSHOT-V2\n";
    let good_blob: &[u8] = &[0x80, 0x04, b'K', 0x07, b'.'];
    let bad_blob: &[u8] = &[
        0x80, 0x00, b'n', b'o', b't', b'-', b'a', b'-', b'p', b'i', b'c', b'k', b'l', b'e',
    ];
    let mut payload = magic.to_vec();
    payload.extend(v2_record("good", good_blob));
    payload.extend(v2_record("bad", bad_blob));
    std::fs::write(&snapshot_path, &payload).expect("write v2 payload");

    let Some(options) = test_options(Some(dir.path()), Some(50)) else {
        return;
    };
    let manager = ReplKernelManager::new(options);
    manager
        .start(KernelStartOptions::default())
        .await
        .expect("kernel must start");
    let restore = manager.restore_state().await.expect("partial restore");
    assert!(restore.restored.iter().any(|name| name == "good"));
    assert!(
        restore.failed.iter().any(|skip| skip.name == "bad"),
        "the unloadable record must be reported: {:?}",
        restore.failed
    );

    let _ = manager
        .shutdown(KernelShutdownOptions {
            snapshot: true,
            drain_host_requests: true,
        })
        .await;
    assert_eq!(
        file_bytes(&snapshot_path),
        payload,
        "the partial namespace must not replace the fuller on-disk payload"
    );
    assert!(
        !manifest_path.exists(),
        "no manifest may be written by the guarded dispose flush"
    );
}

#[tokio::test]
async fn failed_restore_keeps_the_on_disk_payload_through_the_dispose_flush() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let snapshot_path = snapshot_path_in(dir.path());
    let manifest_path = manifest_path_in(dir.path());
    std::fs::write(&snapshot_path, b"not-a-snapshot").expect("write bad payload");

    let Some(options) = test_options(Some(dir.path()), Some(50)) else {
        return;
    };
    let manager = ReplKernelManager::new(options);
    manager
        .start(KernelStartOptions::default())
        .await
        .expect("kernel must start");
    assert!(
        manager.restore_state().await.is_none(),
        "the unloadable payload must fail the restore"
    );

    let _ = manager
        .shutdown(KernelShutdownOptions {
            snapshot: true,
            drain_host_requests: true,
        })
        .await;
    assert_eq!(
        file_bytes(&snapshot_path),
        b"not-a-snapshot".to_vec(),
        "the dispose flush must not clobber the on-disk payload"
    );
    assert!(
        !manifest_path.exists(),
        "no manifest may be written by the guarded dispose flush"
    );
}

#[tokio::test]
async fn zero_debounce_after_a_failed_restore_still_cannot_clobber_the_payload() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let snapshot_path = snapshot_path_in(dir.path());
    let manifest_path = manifest_path_in(dir.path());
    std::fs::write(&snapshot_path, b"not-a-snapshot").expect("write bad payload");

    let Some(options) = test_options(Some(dir.path()), Some(0)) else {
        return;
    };
    let reader = ReplKernelManager::new(options);
    reader
        .start(KernelStartOptions::default())
        .await
        .expect("kernel must start");
    assert!(reader.restore_state().await.is_none());
    let pass = execute(&reader, "pass").await;
    assert_eq!(pass.status, ExecuteStatus::Ok);
    reader.mark_restored_namespace_fresh();
    wait_out_debounce(400).await;

    assert_eq!(
        file_bytes(&snapshot_path),
        b"not-a-snapshot".to_vec(),
        "the zero-debounce auto-snapshot must not clobber the on-disk payload"
    );
    assert!(!manifest_path.exists());

    let changed = execute(&reader, "user_var = 7").await;
    assert_eq!(changed.status, ExecuteStatus::Ok);
    wait_out_debounce(400).await;
    let manifest: serde_json::Value =
        serde_json::from_slice(&file_bytes(&manifest_path)).expect("manifest json");
    let saved = manifest
        .get("savedNames")
        .and_then(|names| names.as_array())
        .expect("savedNames");
    assert!(
        saved.iter().any(|name| name.as_str() == Some("user_var")),
        "the user cell's snapshot ran after the boot hold expired"
    );

    let shutdown = reader.shutdown(KernelShutdownOptions::default()).await;
    assert!(shutdown.is_ok());
}
