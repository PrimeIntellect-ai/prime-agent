use super::*;

fn spawn_record_witness(tag: &str) -> (Arc<Supervisor>, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("pa-spawnrec-{tag}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let agent_dir = dir.join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    let supervisor = Arc::new(
        Supervisor::new(SupervisorOptions {
            socket_path: dir.join("daemon.sock"),
            agent_dir,
        })
        .expect("supervisor"),
    );
    supervisor.pin_worker_connect_budget_for_tests(Duration::from_millis(1));
    (supervisor, dir)
}

#[tokio::test]
async fn a_known_resident_registration_writes_nothing_to_disk() {
    let dir = std::env::temp_dir().join(format!("pa-regskip-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let agent_dir = dir.join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    let supervisor = Arc::new(
        Supervisor::new(SupervisorOptions {
            socket_path: dir.join("daemon.sock"),
            agent_dir: agent_dir.clone(),
        })
        .expect("supervisor"),
    );
    let descriptor_path = dir.join("w-regskip.json");
    let descriptor: DaemonWorkerDescriptor = serde_json::from_value(serde_json::json!({
        "version": 2,
        "workerId": "w-regskip",
        "pid": 4242,
        "socketPath": "/tmp/w-regskip.sock",
        "recoveryJournalPath": "/tmp/none.jsonl",
        "supervisorSocketPath": "/tmp/none.sock",
        "authenticationToken": "reg-token",
        "rootActiveSessionId": "w-regskip",
        "createdAt": "2026-10-01T00:00:00Z",
        "updatedAt": "2026-10-01T00:00:00Z",
        "lifecycle": "starting",
        "createCommand": {},
        "consecutiveFailures": 0,
    }))
    .expect("descriptor");
    crate::descriptor::persist_worker_at(
        &descriptor_path,
        &descriptor,
        crate::descriptor::TempSync::Unsynced,
    )
    .expect("the spawn record lands");
    let spawn_record = std::fs::read(&descriptor_path).expect("the spawn record is on disk");
    let resident =
        ResidentWorker::new("w-regskip".to_string(), descriptor, descriptor_path.clone());
    supervisor.registry.insert(Arc::clone(&resident)).await;

    let command = DaemonCommand::WorkerRegister {
        id: None,
        active_session_id: "w-regskip".to_string(),
        session_id: None,
        socket_path: "/tmp/w-regskip-live.sock".to_string(),
        worker_instance_id: "inst-live".to_string(),
        token: "reg-token".to_string(),
        pid: 4242,
        rest: Map::default(),
    };
    let response = supervisor
        .handle_worker_register("r1", "worker_register", &command)
        .await;
    assert!(
        response.success,
        "the registration itself succeeds: {response:?}"
    );

    let after = std::fs::read(&descriptor_path).expect("the spawn record stays readable");
    assert_eq!(
        after, spawn_record,
        "the registration must not write the descriptor"
    );

    let descriptor = resident.descriptor.lock().await;
    assert_eq!(descriptor.lifecycle, DaemonWorkerLifecycle::Ready);
    assert_eq!(
        descriptor.socket_path, "/tmp/w-regskip-live.sock",
        "the live socket refreshes in memory"
    );
    assert_eq!(
        descriptor.worker_instance_id.as_deref(),
        Some("inst-live"),
        "the live instance id refreshes in memory"
    );
}

#[tokio::test]
async fn a_relaunch_spawn_record_serves_the_durable_persist() {
    let (supervisor, dir) = spawn_record_witness("relaunch");
    let descriptor_path = dir.join("w-relaunch.json");
    let descriptor: DaemonWorkerDescriptor = serde_json::from_value(serde_json::json!({
        "version": 2,
        "workerId": "w-relaunch",
        "pid": 4242,
        "socketPath": dir.join("w-relaunch.sock").to_string_lossy(),
        "recoveryJournalPath": "/tmp/w-relaunch.recovery.jsonl",
        "supervisorSocketPath": "/tmp/none.sock",
        "authenticationToken": "spawnrec-token",
        "rootActiveSessionId": "w-relaunch",
        "createdAt": "2026-10-01T00:00:00Z",
        "updatedAt": "2026-10-01T00:00:00Z",
        "lifecycle": "ready",
        "createCommand": {},
        "consecutiveFailures": 0,
    }))
    .expect("descriptor");
    let resident = ResidentWorker::new(
        "w-relaunch".to_string(),
        descriptor,
        descriptor_path.clone(),
    );
    supervisor.registry.insert(Arc::clone(&resident)).await;

    let _ = crate::descriptor::atomic_write_probe::take_under(&descriptor_path);
    let outcome = supervisor.relaunch_worker(&resident).await;
    assert!(
        outcome.is_err(),
        "no live worker: the relaunch fails at the probe, after the spawn record served"
    );
    let writes = crate::descriptor::atomic_write_probe::take_under(&descriptor_path);
    let spawn_records: Vec<_> = writes
        .iter()
        .filter(|(path, _)| path == &descriptor_path)
        .collect();
    assert!(
        !spawn_records.is_empty(),
        "the relaunch wrote its spawn record"
    );
    assert!(
        spawn_records
            .iter()
            .all(|(_, sync)| matches!(sync, TempSync::Synced)),
        "the relaunch's spawn record is the synced persist: {spawn_records:?}"
    );
    // The record's content is the spawn-time `Starting` state either
    // class writes; the durability class is the probe's business.
    let persisted: DaemonWorkerDescriptor = serde_json::from_str(
        &std::fs::read_to_string(&descriptor_path).expect("the spawn record is readable"),
    )
    .expect("parse the spawn record");
    assert_eq!(persisted.lifecycle, DaemonWorkerLifecycle::Starting);
    assert!(persisted.pid > 0, "the spawned pid rides the record");

    let first_path = persisted
        .orphan_process_journal_path
        .expect("first journal");
    std::fs::write(&first_path, "").expect("old generation journal");
    assert!(supervisor.relaunch_worker(&resident).await.is_err());
    let replacement: DaemonWorkerDescriptor =
        serde_json::from_slice(&std::fs::read(&descriptor_path).expect("replacement spawn record"))
            .expect("parse replacement");
    let replacement_path = replacement
        .orphan_process_journal_path
        .as_ref()
        .expect("replacement journal");
    assert_ne!(&first_path, replacement_path, "each spawn owns its journal");
    let launch_env = crate::descriptor::worker_launch_env(
        &supervisor.options.agent_dir,
        &supervisor.options.socket_path.to_string_lossy(),
        "replacement-nonce",
        &replacement,
    );
    assert_eq!(
        launch_env.get(pa_core::kernel::orphan_journal::ORPHAN_PROCESS_JOURNAL_ENV),
        Some(replacement_path),
        "the persisted replacement path is the worker launch environment",
    );
    let retained = b"replacement-owned journal records\n";
    std::fs::write(replacement_path, retained).expect("replacement journal");
    pa_core::kernel::orphan_journal::reap_worker_orphan_processes(
        Path::new(&first_path),
        i32::try_from(persisted.pid).expect("worker pid"),
    );
    assert!(
        !Path::new(&first_path).exists(),
        "the old journal was swept"
    );
    assert_eq!(std::fs::read(replacement_path).unwrap(), retained);
}

#[tokio::test]
async fn a_spawn_record_persist_failure_kills_the_child_and_fails_the_launch() {
    let (supervisor, dir) = spawn_record_witness("persistfail");
    let descriptor_path = dir.join("w-persistfail.json");
    std::fs::create_dir(&descriptor_path).unwrap();
    let descriptor: DaemonWorkerDescriptor = serde_json::from_value(serde_json::json!({
        "version": 2,
        "workerId": "w-persistfail",
        "pid": 0,
        "socketPath": dir.join("w-persistfail.sock").to_string_lossy(),
        "recoveryJournalPath": "/tmp/w-persistfail.recovery.jsonl",
        "supervisorSocketPath": "/tmp/none.sock",
        "authenticationToken": "spawnrec-token",
        "rootActiveSessionId": "w-persistfail",
        "createdAt": "2026-10-01T00:00:00Z",
        "updatedAt": "2026-10-01T00:00:00Z",
        "lifecycle": "ready",
        "createCommand": {},
        "consecutiveFailures": 0,
    }))
    .expect("descriptor");
    let resident = ResidentWorker::new(
        "w-persistfail".to_string(),
        descriptor,
        descriptor_path.clone(),
    );
    supervisor.registry.insert(Arc::clone(&resident)).await;
    let outcome = supervisor.relaunch_worker(&resident).await;
    let error = format!(
        "{:#}",
        outcome.expect_err("the launch fails at the spawn record")
    );
    assert!(
        error.contains("persist spawned worker identity"),
        "the launch owns the spawn-record failure: {error}"
    );
    let pid = resident.descriptor.lock().await.pid;
    assert!(pid > 0, "the child's pid was recorded before the persist");
    assert!(
        !crate::lease::is_process_alive(pid as u32).unwrap_or(true),
        "the failed-launch child is killed"
    );
}

#[tokio::test]
async fn a_fresh_create_spawn_record_keeps_the_unsynced_shape() {
    let (supervisor, dir) = spawn_record_witness("freshcreate");
    let create = DaemonCommand::Create {
        id: None,
        session_path: Some(dir.join("s.jsonl").to_string_lossy().to_string()),
        continue_recent: None,
        no_session: None,
        name: Some("faux".to_string()),
        config: None,
        telemetry_disabled: None,
        runtime_metadata: None,
        lifecycle: None,
        env: None,
        launch_env: None,
        rest: Map::default(),
    };

    let _ = crate::descriptor::atomic_write_probe::take_under(&supervisor.descriptor_dir);
    let outcome = supervisor
        .launch_worker(&create, None, RosterFamilySeedOwner::Registration)
        .await;
    assert!(
        outcome.is_err(),
        "no live worker: the fresh launch fails at the probe"
    );
    let writes = crate::descriptor::atomic_write_probe::take_under(&supervisor.descriptor_dir);
    let spawn_records: Vec<_> = writes
        .iter()
        .filter(|(path, _)| path.starts_with(&supervisor.descriptor_dir))
        .collect();
    assert!(
        !spawn_records.is_empty(),
        "the fresh create wrote its spawn record"
    );
    assert!(
        spawn_records
            .iter()
            .all(|(_, sync)| matches!(sync, TempSync::Unsynced)),
        "the fresh create's spawn record stays the unsynced TS shape: {spawn_records:?}"
    );
}
