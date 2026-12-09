#![allow(
    clippy::large_futures,
    clippy::too_many_lines,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss
)]
#![cfg(unix)]

mod script;

use script::write_executable;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use pa_core::kernel::provisioner::{IpythonKernelProvisioner, IpythonKernelProvisionerOptions};
use pa_core::kernel::shared::{
    host_handler, ExecuteOptions, ExecuteStatus, HostRequestHandlers, KernelShutdownOptions,
};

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
        "kernel python {} not found; skipping live stop-revive test",
        candidate.display()
    );
    None
}

#[tokio::test]
async fn stop_kernel_flushes_the_snapshot_and_the_next_ensure_revives_it() {
    let Some(python) = kernel_python() else {
        return;
    };
    let dir = tempfile::TempDir::new().unwrap();
    let artifacts = dir.path().join("artifacts");
    std::fs::create_dir_all(&artifacts).unwrap();
    let provisioner = IpythonKernelProvisioner::new(
        dir.path(),
        IpythonKernelProvisionerOptions {
            python: Some(python),
            snapshot_dir: Some(artifacts.clone()),
            ..Default::default()
        },
    );
    let first = provisioner.ensure(None, None).await.unwrap();
    let written = first
        .execute("marker = 2483", ExecuteOptions::default())
        .await
        .unwrap();
    assert_eq!(written.status, ExecuteStatus::Ok);
    provisioner
        .stop_kernel(Some(KernelShutdownOptions {
            snapshot: true,
            drain_host_requests: true,
        }))
        .await;
    assert!(
        provisioner.manager().is_none(),
        "the stop released the kernel"
    );
    assert!(
        artifacts.join("kernel-state.dill").exists(),
        "the stop flushed the namespace snapshot"
    );
    let revived = provisioner.ensure(None, None).await.unwrap();
    let check = revived
        .execute("marker", ExecuteOptions::default())
        .await
        .unwrap();
    assert_eq!(check.status, ExecuteStatus::Ok);
    assert_eq!(check.result.as_deref(), Some("2483"));
}

#[tokio::test]
async fn stop_kernel_without_a_kernel_is_a_no_op_and_stays_revivable() {
    let Some(python) = kernel_python() else {
        return;
    };
    let dir = tempfile::TempDir::new().unwrap();
    let artifacts = dir.path().join("artifacts");
    std::fs::create_dir_all(&artifacts).unwrap();
    let provisioner = IpythonKernelProvisioner::new(
        dir.path(),
        IpythonKernelProvisionerOptions {
            python: Some(python),
            snapshot_dir: Some(artifacts),
            ..Default::default()
        },
    );
    provisioner
        .stop_kernel(Some(KernelShutdownOptions {
            snapshot: true,
            drain_host_requests: true,
        }))
        .await;
    assert!(provisioner.manager().is_none());
    let manager = provisioner.ensure(None, None).await.unwrap();
    let result = manager
        .execute("1 + 1", ExecuteOptions::default())
        .await
        .unwrap();
    assert_eq!(result.status, ExecuteStatus::Ok);
}

#[tokio::test]
async fn revival_waits_for_in_flight_stop_before_booting() {
    let Some(python) = kernel_python() else {
        return;
    };
    let dir = tempfile::TempDir::new().unwrap();
    let artifacts = dir.path().join("artifacts");
    std::fs::create_dir_all(&artifacts).unwrap();
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let entered_tx = Arc::new(Mutex::new(Some(entered_tx)));
    let (release_tx, release_rx) = tokio::sync::watch::channel(false);
    let mut handlers = HostRequestHandlers::new();
    handlers.register(
        "rlm.find_models",
        host_handler({
            let entered_tx = Arc::clone(&entered_tx);
            move |_| {
                let entered_tx = Arc::clone(&entered_tx);
                let mut release_rx = release_rx.clone();
                async move {
                    let entered = { entered_tx.lock().unwrap().take() };
                    if let Some(tx) = entered {
                        let _ = tx.send(());
                        let _ = release_rx.wait_for(|released| *released).await;
                    }
                    Ok(serde_json::json!({"models": []}))
                }
            }
        }),
    );
    let provisioner = IpythonKernelProvisioner::new(
        dir.path(),
        IpythonKernelProvisionerOptions {
            python: Some(python),
            snapshot_dir: Some(artifacts.clone()),
            host_handlers: handlers,
            ..Default::default()
        },
    );
    let first = provisioner.ensure(None, None).await.unwrap();
    let first_cell = tokio::spawn(async move {
        first
            .execute("await rlm.find_models('hold')", ExecuteOptions::default())
            .await
    });
    tokio::time::timeout(Duration::from_secs(10), entered_rx)
        .await
        .expect("host request must enter before stop")
        .expect("host request signal");
    let stop = tokio::spawn({
        let provisioner = provisioner.clone();
        async move { provisioner.stop_kernel(None).await }
    });
    tokio::time::timeout(Duration::from_secs(10), async {
        while provisioner.manager().is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("stop claimed the prior manager");
    let boot_saw_release = Arc::new(Mutex::new(None::<bool>));
    let released = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (waiting_tx, waiting_rx) = tokio::sync::oneshot::channel();
    let waiting_tx = Arc::new(Mutex::new(Some(waiting_tx)));
    let progress: pa_core::kernel::bootstrap::KernelBootstrapProgressHandler = Arc::new({
        let boot_saw_release = Arc::clone(&boot_saw_release);
        let released = Arc::clone(&released);
        move |message| match message {
            "Waiting for the previous kernel to stop..." => {
                if let Some(tx) = waiting_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
            }
            "Starting Python kernel..." => {
                boot_saw_release
                    .lock()
                    .unwrap()
                    .get_or_insert(released.load(std::sync::atomic::Ordering::SeqCst));
            }
            _ => {}
        }
    });
    let revival = tokio::spawn({
        let provisioner = provisioner.clone();
        async move { provisioner.ensure(Some(progress), None).await }
    });
    tokio::time::timeout(Duration::from_secs(10), waiting_rx)
        .await
        .expect("revival boot must park on the predecessor-stop gate")
        .expect("waiting signal");
    assert!(
        boot_saw_release.lock().unwrap().is_none(),
        "revival boot crossed the predecessor-stop gate"
    );
    released.store(true, std::sync::atomic::Ordering::SeqCst);
    let _ = release_tx.send(true);
    tokio::time::timeout(Duration::from_secs(15), stop)
        .await
        .expect("stop settled after releasing host work")
        .unwrap();
    let revived = tokio::time::timeout(Duration::from_secs(15), revival)
        .await
        .expect("revival settled after stop")
        .unwrap()
        .unwrap();
    assert_eq!(
        *boot_saw_release.lock().unwrap(),
        Some(true),
        "revival boot started only after the stop's held host request was released"
    );
    let result = revived
        .execute("1 + 1", ExecuteOptions::default())
        .await
        .unwrap();
    assert_eq!(result.status, ExecuteStatus::Ok);
    let _ = first_cell.await;
}

#[tokio::test]
async fn superseding_stop_after_kill_cannot_deadlock_the_revival_gate() {
    let Some(python) = kernel_python() else {
        return;
    };
    let dir = tempfile::TempDir::new().unwrap();
    let count = dir.path().join("starts");
    let wrapped = counting_kernel(dir.path(), &python, &count);
    let artifacts = dir.path().join("artifacts");
    std::fs::create_dir_all(&artifacts).unwrap();
    let provisioner = IpythonKernelProvisioner::new(
        dir.path(),
        IpythonKernelProvisionerOptions {
            python: Some(wrapped),
            snapshot_dir: Some(artifacts),
            ..Default::default()
        },
    );
    let (stage_tx, stage_rx) = tokio::sync::oneshot::channel();
    let stage_tx = Arc::new(Mutex::new(Some(stage_tx)));
    let progress: pa_core::kernel::bootstrap::KernelBootstrapProgressHandler =
        Arc::new(move |message| {
            if !message.starts_with("Waiting for the previous kernel to stop") {
                if let Some(tx) = stage_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
            }
        });
    let doomed = tokio::spawn({
        let provisioner = provisioner.clone();
        let progress = progress.clone();
        async move { provisioner.ensure(Some(progress), None).await }
    });
    tokio::time::timeout(Duration::from_secs(30), stage_rx)
        .await
        .expect("the first boot reached its first stage")
        .expect("stage signal");
    let first_stop = tokio::spawn({
        let provisioner = provisioner.clone();
        async move { provisioner.stop_kernel(None).await }
    });
    tokio::task::yield_now().await;
    provisioner.kill();
    let revival = tokio::spawn({
        let provisioner = provisioner.clone();
        async move { provisioner.ensure(None, None).await }
    });
    tokio::task::yield_now().await;
    let second_stop = tokio::spawn({
        let provisioner = provisioner.clone();
        async move { provisioner.stop_kernel(None).await }
    });
    tokio::task::yield_now().await;
    let settled = tokio::time::timeout(Duration::from_secs(30), doomed)
        .await
        .expect("the doomed boot settled")
        .unwrap();
    assert!(
        settled.is_err(),
        "a boot doomed by kill() must settle as a failure"
    );
    tokio::time::timeout(Duration::from_secs(30), first_stop)
        .await
        .expect("the first stop settled (no wait cycle)")
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), second_stop)
        .await
        .expect("the second stop settled")
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), revival)
        .await
        .expect("the revival settled")
        .unwrap()
        .unwrap();
    assert!(provisioner.manager().is_none());
    assert!(!provisioner.has_running_kernel());
    let fresh = tokio::time::timeout(Duration::from_secs(30), provisioner.ensure(None, None))
        .await
        .expect("a fresh ensure booted after the cycle")
        .unwrap();
    let result = fresh
        .execute("1 + 1", ExecuteOptions::default())
        .await
        .unwrap();
    assert_eq!(result.status, ExecuteStatus::Ok);
    assert_eq!(
        starts(&count),
        3,
        "the doomed boot, the revival, the fresh boot - nothing else"
    );
}

fn counting_kernel(
    dir: &std::path::Path,
    python: &std::path::Path,
    count: &std::path::Path,
) -> PathBuf {
    let wrapper = dir.join("counting-python");
    write_executable(
        &wrapper,
        &format!(
            "#!/bin/sh\nprintf x >> '{}'\nexec '{}' \"$@\"\n",
            count.display(),
            python.display()
        ),
    );
    wrapper
}

fn starts(count: &std::path::Path) -> u64 {
    count.metadata().map_or(0, |m| m.len())
}
