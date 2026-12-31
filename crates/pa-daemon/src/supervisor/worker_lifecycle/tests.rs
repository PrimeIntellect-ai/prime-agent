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

#[tokio::test]
async fn publish_session_closed_reaches_both_supervisor_and_direct_subscribers() {
    let dir = tempfile::tempdir().expect("temp dir");
    let supervisor = Supervisor::new(crate::supervisor::SupervisorOptions {
        socket_path: dir.path().join("daemon.sock"),
        agent_dir: dir.path().join("agent"),
    })
    .expect("supervisor");

    let (sup_tx, mut sup_rx) = tokio::sync::mpsc::channel(1);
    let (dir_tx, mut dir_rx) = tokio::sync::mpsc::channel(1);
    let sup_client =
        crate::supervisor::subscribers::ClientSubscriptions::new("c-sup".into(), sup_tx.clone());
    let dir_client =
        crate::supervisor::subscribers::ClientSubscriptions::new("c-dir".into(), dir_tx.clone());

    sup_client.attach(&supervisor.session_subscribers, "sess-1");
    dir_client.attach_direct(&supervisor.direct_session_subscribers, "sess-1");

    supervisor.publish_session_event(
        "sess-1",
        &std::sync::Arc::new(json!({ "type": "session_event" })),
    );
    assert!(sup_rx.try_recv().is_ok());
    assert!(dir_rx.try_recv().is_err());

    // Saturate both capacity-1 queues so plain try_send would drop session_closed.
    sup_tx
        .try_send(std::sync::Arc::new(json!({ "type": "filler" })))
        .expect("fill supervisor queue");
    dir_tx
        .try_send(std::sync::Arc::new(json!({ "type": "filler" })))
        .expect("fill direct queue");

    let supervisor = std::sync::Arc::new(supervisor);
    let publisher = {
        let supervisor = std::sync::Arc::clone(&supervisor);
        tokio::spawn(async move {
            supervisor
                .publish_session_closed(
                    "sess-1",
                    crate::protocol::DaemonSessionClosedReason::Killed,
                )
                .await;
        })
    };
    tokio::task::yield_now().await;
    // Drain the filler frames so publish_guaranteed delivers session_closed without dropping it.
    assert_eq!(sup_rx.recv().await.unwrap()["type"], "filler");
    assert_eq!(dir_rx.recv().await.unwrap()["type"], "filler");
    publisher.await.expect("publish_session_closed completed");

    let sup_frame = sup_rx
        .try_recv()
        .expect("supervisor subscriber received session_closed after backpressure");
    let dir_frame = dir_rx
        .try_recv()
        .expect("direct subscriber received session_closed after backpressure");
    for frame in [sup_frame, dir_frame] {
        assert_eq!(frame["type"], "session_closed");
        assert_eq!(frame["activeSessionId"], "sess-1");
        assert_eq!(frame["reason"], "killed");
    }
}

#[tokio::test]
async fn finish_plain_kill_stop_preserves_kill_close_reason_from_rest() {
    let dir = tempfile::tempdir().expect("temp dir");
    let agent_dir = dir.path().join("agent");
    let sessions_dir = agent_dir.join("sessions");
    std::fs::create_dir_all(&sessions_dir).expect("sessions dir");
    let supervisor = Arc::new(
        Supervisor::new(crate::supervisor::SupervisorOptions {
            socket_path: dir.path().join("daemon.sock"),
            agent_dir: agent_dir.clone(),
        })
        .expect("supervisor"),
    );

    let reaped_pid = || -> (u32, Option<String>) {
        let mut cmd = if cfg!(windows) {
            let mut c = std::process::Command::new("cmd");
            c.args(["/C", "exit", "0"]);
            c
        } else {
            std::process::Command::new("true")
        };
        let mut child = cmd.spawn().expect("spawn short-lived process");
        let pid = child.id();
        let start_id = crate::lease::get_process_start_id(pid);
        let _ = child.wait();
        (pid, start_id)
    };

    for (index, (rest_json, expected)) in [
        (json!({ "rlmCloseReason": "shutdown" }), "shutdown"),
        (json!({ "rlmCloseReason": "replaced" }), "replaced"),
        (json!({ "rlmCloseReason": "" }), "killed"),
        (json!({}), "killed"),
    ]
    .into_iter()
    .enumerate()
    {
        let (pid, process_start_id) = reaped_pid();
        let worker_id = format!("w-reason-{index}");

        let descriptor = pa_types::daemon::DaemonWorkerDescriptor {
            version: 1,
            worker_id: worker_id.clone(),
            pid: u64::from(pid),
            process_start_id,
            socket_path: dir
                .path()
                .join(format!("{worker_id}.sock"))
                .to_string_lossy()
                .into_owned(),
            recovery_journal_path: dir
                .path()
                .join(format!("{worker_id}.journal.jsonl"))
                .to_string_lossy()
                .into_owned(),
            orphan_process_journal_path: None,
            supervisor_socket_path: dir
                .path()
                .join("daemon.sock")
                .to_string_lossy()
                .into_owned(),
            authentication_token: "token".to_string(),
            worker_instance_id: None,
            root_active_session_id: worker_id.clone(),
            owner_client_id: None,
            root_session_id: Some(format!("sess-{index}")),
            session_file: None,
            session_dir: Some(sessions_dir.to_string_lossy().into_owned()),
            telemetry_disabled: None,
            created_at: "t".to_string(),
            updated_at: "t".to_string(),
            lifecycle: pa_types::daemon::DaemonWorkerLifecycle::Ready,
            create_command: pa_types::daemon::DurableDaemonCreateCommand {
                session_path: None,
                no_session: None,
                rest: Map::default(),
            },
            consecutive_failures: 0,
            stop_requested_at: None,
            archive_on_stop: None,
            last_failure_at: None,
            last_error: None,
            rest: Map::default(),
        };
        let descriptor_path = supervisor.descriptor_dir.join(format!("{worker_id}.json"));
        crate::descriptor::persist_worker(&descriptor_path, &descriptor)
            .expect("persist descriptor");
        let resident = ResidentWorker::new(worker_id.clone(), descriptor, descriptor_path);
        supervisor.registry.insert(resident.clone()).await;

        let (sup_tx, mut sup_rx) = tokio::sync::mpsc::channel(4);
        let (dir_tx, mut dir_rx) = tokio::sync::mpsc::channel(4);
        let sup_client = crate::supervisor::subscribers::ClientSubscriptions::new(
            format!("c-sup-{index}"),
            sup_tx,
        );
        let dir_client = crate::supervisor::subscribers::ClientSubscriptions::new(
            format!("c-dir-{index}"),
            dir_tx,
        );
        sup_client.attach(&supervisor.session_subscribers, &worker_id);
        dir_client.attach_direct(&supervisor.direct_session_subscribers, &worker_id);

        let rest = rest_json.as_object().expect("rest map");
        assert!(
            supervisor.finish_plain_kill_stop(&resident, rest).await,
            "finish_plain_kill_stop must succeed for {expected}"
        );

        for frame in [
            sup_rx.try_recv().expect("supervisor session_closed"),
            dir_rx.try_recv().expect("direct session_closed"),
        ] {
            assert_eq!(frame["type"], "session_closed");
            assert_eq!(frame["activeSessionId"], worker_id);
            assert_eq!(frame["reason"], expected);
        }
    }
}
