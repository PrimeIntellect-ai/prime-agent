//! The spawn-record durability oracles: the descriptor writes around a
//! worker's create and relaunch — the fresh create's unsynced spawn
//! record, the relaunch's synced one, and the known-resident
//! registration's in-memory refresh — witnessed on the REAL launch
//! paths through the atomic-write probe (the durability class is not
//! observable in the persisted bytes).

use super::*;

/// The witness supervisor for the launch oracles: a per-test uuid
/// tempdir whose descriptor dir is the probe's drain root, with the
/// launch-probe budget pinned to 1 ms. No live worker ever answers —
/// the launch fails at the probe, after the spawn record served.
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

/// A known-resident registration refreshes the resident's descriptor in
/// memory and writes nothing to disk: the spawn record stays the on-disk
/// state until the create-completion persist owns the next durable
/// write.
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
    // The spawn record in the fresh-create shape (the atomic rename,
    // no fsync), from the same descriptor value the resident owns.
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

    // DISK: byte-identical to the spawn record — the registration writes
    // nothing; the create-completion persist owns the next durable state.
    let after = std::fs::read(&descriptor_path).expect("the spawn record stays readable");
    assert_eq!(
        after, spawn_record,
        "the registration must not write the descriptor"
    );

    // MEMORY: the resident's live identity still refreshes (the routing
    // surfaces read it) — the registration is not a no-op, only its
    // durable write is gone.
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

/// A relaunch REPLACES an established, already-durable descriptor, so
/// its spawn record is the synced persist — a torn unsynced replacement
/// could lose the descriptor's whole payload (the recovery journal
/// pointer and the durable create command the next boot's revival
/// replays). The oracle drives the real relaunch path; it fails at the
/// worker probe (nothing listens on the per-test socket), after the
/// spawn record served.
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
        .filter(|(path, _, _)| path == &descriptor_path)
        .collect();
    assert!(
        !spawn_records.is_empty(),
        "the relaunch wrote its spawn record"
    );
    assert!(
        spawn_records
            .iter()
            .all(|(_, sync, _)| matches!(sync, TempSync::Synced)),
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

/// A spawn record that cannot land (the descriptor path is occupied) must
/// fail the launch and kill the spawned child: a lost record is how a
/// successor boot adopts a stale or recycled pid as a live worker. On the
/// unfixed tree the persist failure is discarded and the launch only fails
/// later, at the connect probe, with no spawn record behind it.
#[tokio::test]
async fn a_spawn_record_persist_failure_kills_the_child_and_fails_the_launch() {
    let (supervisor, dir) = spawn_record_witness("persistfail");
    let descriptor_path = dir.join("w-persistfail.json");
    // The spawn record's destination is occupied: the atomic persist fails.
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
    // The spawned child is dead: the descriptor named it before the persist.
    let pid = resident.descriptor.lock().await.pid;
    assert!(pid > 0, "the child's pid was recorded before the persist");
    assert!(
        !crate::lease::is_process_alive(pid as u32).unwrap_or(true),
        "the failed-launch child is killed"
    );
}

/// A fresh create's spawn record keeps the unsynced TS `persistWorker`
/// shape (TS's `writeFileAtomicSync` fsync is opt-in and the descriptor
/// family never requests it); the create-completion persist
/// (`launch_worker`'s post-create write) re-establishes the durable
/// write as the metadata-survival barrier. The oracle drives the real
/// launch path; it fails at the worker probe (no live worker), after
/// the spawn record served.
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
        .filter(|(path, _, _)| path.starts_with(&supervisor.descriptor_dir))
        .collect();
    assert!(
        !spawn_records.is_empty(),
        "the fresh create wrote its spawn record"
    );
    assert!(
        spawn_records
            .iter()
            .all(|(_, sync, _)| matches!(sync, TempSync::Unsynced)),
        "the fresh create's spawn record stays the unsynced TS shape: {spawn_records:?}"
    );
}

/// A create config's `boardPath` (the `--no-session` tree's shared ephemeral
/// board) rides the durable create command's rest, so a respawned daemon
/// child keeps the tree's board instead of minting a fresh one.
#[tokio::test]
async fn a_create_config_board_path_survives_into_the_durable_create_command() {
    let (supervisor, dir) = spawn_record_witness("boardpath");
    let board = dir.join("swarm-board.json");
    let create = DaemonCommand::Create {
        id: None,
        session_path: None,
        continue_recent: None,
        no_session: Some(true),
        name: Some("boardtree".to_string()),
        config: Some(serde_json::json!({
            "boardPath": board.to_string_lossy(),
        })),
        telemetry_disabled: None,
        runtime_metadata: None,
        lifecycle: None,
        env: None,
        launch_env: None,
        rest: Map::default(),
    };

    // The failed launch deletes its descriptor file, so the spawn record's
    // content is only observable through the atomic-write probe.
    let _ = crate::descriptor::atomic_write_probe::take_under(&supervisor.descriptor_dir);
    let outcome = supervisor
        .launch_worker(&create, None, RosterFamilySeedOwner::Registration)
        .await;
    let launch_error = outcome
        .err()
        .map(|error| format!("{error:#}"))
        .expect("no live worker: the fresh launch fails at the probe");
    let spawn_records =
        crate::descriptor::atomic_write_probe::take_under(&supervisor.descriptor_dir);
    assert!(
        !spawn_records.is_empty(),
        "the fresh create wrote its spawn record (launch error: {launch_error})"
    );
    let carried = spawn_records.iter().any(|(_, _, content)| {
        let value: serde_json::Value = serde_json::from_str(content).expect("descriptor json");
        value["createCommand"]["boardPath"] == serde_json::json!(board.to_string_lossy())
    });
    assert!(
        carried,
        "the durable create command must carry the tree's boardPath: {spawn_records:?}"
    );
}

/// A passivated child of a `--no-session` tree wakes from the spawn ledger
/// onto the tree's board: the wake create replays the resident parent's
/// durable `boardPath`, so the revived child does not fall back to a board
/// derived from its own session file.
#[tokio::test]
async fn a_ledger_child_wake_replays_the_parent_board_path() {
    let (supervisor, dir) = spawn_record_witness("wakeboard");
    let artifacts = dir.join("artifacts");
    std::fs::create_dir_all(&artifacts).unwrap();
    std::fs::create_dir_all(dir.join("agent").join("sessions")).unwrap();
    let parent_file = artifacts.join("parent.jsonl");
    let child_file = artifacts.join("kid.jsonl");
    std::fs::write(&parent_file, "{\"type\":\"session\",\"id\":\"parent\"}\n").unwrap();
    std::fs::write(
        &child_file,
        "{\"type\":\"session\",\"version\":3,\"id\":\"kid\",\"timestamp\":\"t\",\"cwd\":\"/c\",\"rlmDepth\":2}\n",
    )
    .unwrap();
    let board = dir.join("tree-board").join("swarm-board.json");
    let parent: DaemonWorkerDescriptor = serde_json::from_value(serde_json::json!({
        "version": 2,
        "workerId": "w-parent",
        "pid": 4242,
        "socketPath": "/tmp/none.sock",
        "recoveryJournalPath": "/tmp/none.jsonl",
        "supervisorSocketPath": "/tmp/none.sock",
        "authenticationToken": "token",
        "rootActiveSessionId": "w-parent",
        "sessionFile": parent_file.to_string_lossy(),
        "createdAt": "2026-10-01T00:00:00Z",
        "updatedAt": "2026-10-01T00:00:00Z",
        "lifecycle": "ready",
        "createCommand": { "boardPath": board.to_string_lossy() },
        "consecutiveFailures": 0,
    }))
    .expect("descriptor");
    supervisor
        .registry
        .insert(ResidentWorker::new(
            "w-parent".to_string(),
            parent,
            dir.join("w-parent.json"),
        ))
        .await;
    supervisor
        .rlm_spawn_ledger_for(None)
        .await
        .expect("the spawn ledger resolves")
        .append_spawn(&crate::rlm_ledger::RlmSpawnInput {
            child_id: "sub-kid".to_string(),
            parent: parent_file.to_string_lossy().into_owned(),
            child: child_file.to_string_lossy().into_owned(),
            depth: 2,
            name: "kid".to_string(),
            factory: None,
            decision_child: false,
            refine_child: false,
            subagent_effort: None,
        })
        .expect("the spawn edge appends");

    let _ = crate::descriptor::atomic_write_probe::take_under(&supervisor.descriptor_dir);
    let outcome = supervisor
        .wake_saved_target(
            &anyhow::anyhow!("Unknown active session: sub-kid"),
            "sub-kid",
            None,
            None,
        )
        .await;
    assert!(
        matches!(outcome, crate::messaging::WakeOutcome::Failed(_)),
        "no live worker: the wake launch fails at the probe"
    );
    let spawn_records =
        crate::descriptor::atomic_write_probe::take_under(&supervisor.descriptor_dir);
    let replayed = spawn_records.iter().any(|(_, _, content)| {
        let value: serde_json::Value = serde_json::from_str(content).expect("descriptor json");
        value["createCommand"]["boardPath"] == serde_json::json!(board.to_string_lossy())
    });
    assert!(
        replayed,
        "the wake create must carry the parent's boardPath: {spawn_records:?}"
    );
}
