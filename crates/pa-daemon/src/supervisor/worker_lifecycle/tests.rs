use super::*;

fn supervisor_in(dir: &Path) -> Arc<Supervisor> {
    let agent_dir = dir.join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    Arc::new(
        Supervisor::new(crate::supervisor::SupervisorOptions {
            socket_path: dir.join("daemon.sock"),
            agent_dir,
        })
        .expect("supervisor"),
    )
}

fn reaped_pid() -> u32 {
    let mut child = std::process::Command::new("true")
        .spawn()
        .expect("spawn true");
    let pid = child.id();
    let _ = child.wait();
    pid
}

#[tokio::test]
async fn the_provably_gone_retire_removes_the_recovery_journal() {
    let dir = tempfile::tempdir().expect("temp dir");
    let supervisor = supervisor_in(dir.path());
    let descriptor_dir = supervisor.descriptor_dir.clone();
    let pid = reaped_pid();
    let journal_path = descriptor_dir.join("w-gone.recovery.jsonl");
    std::fs::write(&journal_path, "{}\n").expect("journal");
    let unowned_journal = descriptor_dir.join("w-unowned.recovery.jsonl");
    let unknown_journal = descriptor_dir.join("w-unknown.recovery.jsonl");
    let retained = b"{\"queued\":\"durable work\"}\n";
    std::fs::write(&unowned_journal, retained).expect("unowned journal");
    std::fs::write(&unknown_journal, retained).expect("unknown journal");
    std::fs::write(descriptor_dir.join("w-unknown.json"), "not json")
        .expect("unverifiable descriptor");
    // A failed journal read must survive descriptor retirement for retry.
    let orphan_path = descriptor_dir.join("w-gone.orphans.jsonl");
    let unreadable = [0xff, 0xfe];
    std::fs::write(&orphan_path, unreadable).expect("orphan journal");
    let descriptor: DaemonWorkerDescriptor = serde_json::from_value(json!({
        "orphanProcessJournalPath": orphan_path.to_string_lossy(),
        "version": 2,
        "workerId": "w-gone",
        "pid": pid,
        "socketPath": "/tmp/w-gone.sock",
        "recoveryJournalPath": journal_path.to_string_lossy(),
        "supervisorSocketPath": supervisor.options.socket_path.to_string_lossy(),
        "authenticationToken": "token",
        "rootActiveSessionId": "w-gone",
        "createdAt": "2026-10-07T00:00:00Z",
        "updatedAt": "2026-10-07T00:00:00Z",
        "lifecycle": "ready",
        "createCommand": {},
        "consecutiveFailures": 0,
    }))
    .expect("descriptor");
    let descriptor_path = descriptor_dir.join("w-gone.json");
    persist_worker(&descriptor_path, &descriptor).expect("descriptor persisted");
    let resident = ResidentWorker::new("w-gone".to_string(), descriptor, descriptor_path.clone());

    assert!(supervisor.retire_worker_after_stop(&resident, false).await);

    assert!(
        !journal_path.exists(),
        "the journal dies with the descriptor"
    );
    assert!(!descriptor_path.exists());
    assert_eq!(std::fs::read(orphan_path).unwrap(), unreadable);
    assert_eq!(std::fs::read(unowned_journal).unwrap(), retained);
    assert_eq!(std::fs::read(unknown_journal).unwrap(), retained);
}
#[tokio::test]
async fn retirement_reports_unlink_failure_and_keeps_pending_identity_for_retry() {
    let dir = tempfile::tempdir().expect("temp dir");
    let supervisor = supervisor_in(dir.path());
    let descriptor_path = supervisor.descriptor_dir.join("w-retire.json");
    // No recorded identity means this fixture never reaches a signal
    // carrier. A directory forces an unlink error even when run as root.
    let descriptor: DaemonWorkerDescriptor = serde_json::from_value(json!({
        "version": 2,
        "workerId": "w-retire",
        "pid": 0,
        "socketPath": dir.path().join("worker.sock"),
        "recoveryJournalPath": dir.path().join("recovery.jsonl"),
        "supervisorSocketPath": supervisor.options.socket_path,
        "authenticationToken": "token",
        "rootActiveSessionId": "w-retire",
        "createdAt": "2026-10-07T00:00:00Z",
        "updatedAt": "2026-10-07T00:00:00Z",
        "lifecycle": "ready",
        "createCommand": {},
        "consecutiveFailures": 0,
    }))
    .expect("descriptor");
    std::fs::create_dir(&descriptor_path).expect("blocked descriptor path");
    crate::descriptor::write_identity_pending(
        &descriptor_path,
        "moved-session",
        "moved.jsonl",
        "2026-10-07T00:00:01Z",
    )
    .expect("pending identity");
    let resident = ResidentWorker::new("w-retire".to_string(), descriptor, descriptor_path.clone());

    assert!(!supervisor.retire_worker_after_stop(&resident, false).await);
    assert!(descriptor_path.is_dir());
    assert!(crate::descriptor::read_identity_pending(&descriptor_path).is_some());

    std::fs::remove_dir(&descriptor_path).expect("unblock descriptor path");
    persist_worker(&descriptor_path, &*resident.descriptor.lock().await)
        .expect("descriptor persisted for retry");
    assert!(supervisor.retire_worker_after_stop(&resident, false).await);
    assert!(!descriptor_path.exists());
    assert!(crate::descriptor::read_identity_pending(&descriptor_path).is_none());
    assert!(supervisor.retire_worker_after_stop(&resident, false).await);
}

#[tokio::test]
async fn a_live_worker_keeps_its_orphan_journal() {
    let dir = tempfile::tempdir().expect("temp dir");
    let supervisor = supervisor_in(dir.path());
    let orphan_path = supervisor.descriptor_dir.join("w-live.orphans.jsonl");
    std::fs::write(&orphan_path, "").expect("orphan journal");
    let descriptor: DaemonWorkerDescriptor = serde_json::from_value(json!({
        "version": 2,
        "workerId": "w-live",
        "pid": std::process::id(),
        "socketPath": "/tmp/w-live.sock",
        "recoveryJournalPath": "/tmp/w-live.recovery.jsonl",
        "orphanProcessJournalPath": orphan_path.to_string_lossy(),
        "supervisorSocketPath": supervisor.options.socket_path.to_string_lossy(),
        "authenticationToken": "token",
        "rootActiveSessionId": "w-live",
        "createdAt": "2026-10-07T00:00:00Z",
        "updatedAt": "2026-10-07T00:00:00Z",
        "lifecycle": "ready",
        "createCommand": {},
        "consecutiveFailures": 0,
    }))
    .expect("descriptor");
    let resident = ResidentWorker::new(
        "w-live".to_string(),
        descriptor,
        supervisor.descriptor_dir.join("w-live.json"),
    );
    supervisor.reap_dead_worker_orphans(&resident).await;
    assert_eq!(std::fs::read(orphan_path).unwrap(), b"");
}
