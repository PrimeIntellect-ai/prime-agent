use super::*;

/// A worker registering while the blocking artifact scan is in flight
/// owns its job before the passive path can write to the shared store.
#[tokio::test(start_paused = true)]
async fn a_worker_registered_during_the_scan_gets_its_heartbeat_manage() {
    use crate::registry::{ResidentWorker, WorkerReply};
    use crate::supervisor::subscribers::ClientSubscriptions;
    use pa_types::daemon::DaemonWorkerDescriptor;

    let dir = tempfile::tempdir().expect("temp dir");
    let agent_dir = dir.path().join("agent");
    let sessions_dir = agent_dir.join("sessions");
    std::fs::create_dir_all(&sessions_dir).expect("sessions dir");
    let session_file = sessions_dir.join("mid-scan.jsonl");
    std::fs::write(
        &session_file,
        [
            json!({
                "type": "session", "version": 3, "id": "mid-scan",
                "timestamp": "2026-10-04T00:00:00.000Z", "cwd": "/c",
            }),
            json!({
                "type": "session_state", "id": "mid-scan",
                "timestamp": "2026-10-04T00:00:01.000Z",
                "state": { "status": "active" },
            }),
        ]
        .iter()
        .map(std::string::ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n")
            + "\n",
    )
    .expect("session file");
    let artifacts = agent_dir.join("session-artifacts").join("mid-scan");
    std::fs::create_dir_all(&artifacts).expect("artifacts partition");
    let job_file = artifacts.join("scheduled-jobs.json");
    let artifact = json!({
        "jobs": [{
            "id": "hb-mid", "status": "active",
            "activeSessionId": "mid-scan", "sessionId": "mid-scan",
            "sessionFile": session_file.display().to_string(),
            "cwd": dir.path().display().to_string(), "prompt": "heartbeat",
            "schedule": { "kind": "interval", "expression": "", "intervalMs": 60000 },
            "createdAt": "2026-10-04T00:00:02.000Z",
            "updatedAt": "2026-10-04T00:00:02.000Z",
            "nextRunAt": "2026-10-04T00:01:02.000Z",
        }],
    })
    .to_string();
    std::fs::write(&job_file, &artifact).expect("scheduled jobs");
    let supervisor = Arc::new(
        Supervisor::new(crate::supervisor::SupervisorOptions {
            socket_path: dir.path().join("daemon.sock"),
            agent_dir: agent_dir.clone(),
        })
        .expect("supervisor"),
    );

    let old_files: HashSet<String> = supervisor
        .registry
        .session_files()
        .await
        .iter()
        .map(|file| canonical_session_file_string(file))
        .collect();
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (continue_tx, continue_rx) = std::sync::mpsc::channel();
    let scan = tokio::task::spawn_blocking(move || {
        started_tx.send(()).expect("scan start");
        continue_rx.recv().expect("resume scan");
        Supervisor::scan_passive_candidates(&agent_dir, /*include_inactive*/ false)
    });
    started_rx.await.expect("scan started");

    let mut descriptor = json!({
        "version": 2, "workerId": "mid-scan", "pid": 0,
        "socketPath": "/tmp/none.sock",
        "recoveryJournalPath": "/tmp/none.jsonl",
        "supervisorSocketPath": "/tmp/none.sock",
        "authenticationToken": "test", "rootActiveSessionId": "mid-scan",
        "createdAt": "2026-10-04T00:00:00Z",
        "updatedAt": "2026-10-04T00:00:00Z",
        "lifecycle": "ready", "createCommand": {}, "consecutiveFailures": 0,
    });
    descriptor["sessionFile"] = json!(session_file.to_string_lossy());
    let descriptor: DaemonWorkerDescriptor =
        serde_json::from_value(descriptor).expect("descriptor");
    let worker = ResidentWorker::new(
        "mid-scan".to_string(),
        descriptor,
        dir.path().join("worker.json"),
    );
    let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::channel(1);
    worker
        .install_command_channel(worker.begin_connection(), cmd_tx)
        .await;
    worker.transition(crate::registry::WorkerTransition::SessionReady);
    supervisor.registry.insert(Arc::clone(&worker)).await;
    continue_tx.send(()).expect("resume scan");

    let candidates = scan.await.expect("blocking scan");
    assert_eq!(candidates.len(), 1);
    assert!(
        supervisor
            .classify_passive_candidates(candidates, &old_files)
            .await
            .is_empty(),
        "the pre-registration snapshot must not make a live job passive"
    );

    let (seen_tx, seen_rx) = tokio::sync::oneshot::channel();
    let responder = Arc::clone(&worker);
    tokio::spawn(async move {
        let request = cmd_rx.recv().await.expect("forwarded heartbeat_manage");
        seen_tx
            .send(request.command_type.clone())
            .expect("forward observed");
        let reply = responder.pending.lock().await.remove(&request.request_id);
        assert!(
            reply
                .expect("pending forward")
                .send(WorkerReply::Typed(response_success(
                    Some(&request.request_id),
                    &request.command_type,
                    None,
                )))
                .is_ok(),
            "send worker reply"
        );
    });
    let command: DaemonCommand = serde_json::from_value(json!({
        "type": "heartbeat_manage", "activeSessionId": "mid-scan",
        "jobId": "hb-mid", "action": "pause",
    }))
    .expect("heartbeat_manage command");
    let (queue, _receiver) = tokio::sync::mpsc::channel(1);
    let attached = ClientSubscriptions::new("client".to_string(), queue);
    let (response, _) = supervisor
        .handle_heartbeat_manage_catalog(
            &command,
            "client",
            &attached,
            "manage-1",
            "heartbeat_manage",
            None,
        )
        .await;
    assert_eq!(
        tokio::time::timeout(std::time::Duration::from_secs(1), seen_rx)
            .await
            .expect("worker did not receive the forward")
            .expect("worker saw forward"),
        "heartbeat_manage"
    );
    assert_eq!(response[0]["success"], true);
    assert_eq!(
        std::fs::read_to_string(job_file).expect("read artifact"),
        artifact
    );
}

/// The passive-catalog warmup (the input-latency lane): the boot's
/// warm scan stores the snapshot with NO read anywhere, and the first
/// catalog read serves that stored snapshot instead of scanning the
/// artifacts tree inline. The second half is the discriminating
/// observable: after the warm snapshot lands, the fixture's
/// `scheduled-jobs.json` is deleted behind the daemon's back, and the
/// first read STILL answers the warm row — a read that scanned inline
/// at that moment would see the deleted fixture and answer nothing.
#[tokio::test]
async fn the_passive_catalog_warms_at_boot_and_the_first_read_serves_the_snapshot() {
    let dir = tempfile::tempdir().expect("temp dir");
    let agent_dir = dir.path().join("agent");
    let sessions_dir = agent_dir.join("sessions");
    std::fs::create_dir_all(&sessions_dir).expect("sessions dir");
    let session_file = sessions_dir.join("warm-1.jsonl");
    let session_lines = [
        json!({
            "type": "session", "version": 3, "id": "warm-1",
            "timestamp": "2026-10-04T00:00:00.000Z", "cwd": "/c",
        }),
        json!({
            "type": "session_state", "id": "warm-1",
            "timestamp": "2026-10-04T00:00:01.000Z",
            "state": { "status": "active" },
        }),
    ];
    std::fs::write(
        &session_file,
        session_lines
            .iter()
            .map(std::string::ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n",
    )
    .expect("session file");
    let artifacts = agent_dir.join("session-artifacts").join("warm-1");
    std::fs::create_dir_all(&artifacts).expect("artifacts partition");
    std::fs::write(
        artifacts.join("scheduled-jobs.json"),
        json!({
            "jobs": [{
                "id": "hb-1",
                "status": "active",
                "activeSessionId": "warm-1",
                "sessionId": "warm-1",
                "sessionFile": session_file.display().to_string(),
                "cwd": dir.path().display().to_string(),
                "prompt": "the warm heartbeat",
                "schedule": { "kind": "interval", "expression": "", "intervalMs": 60000 },
                "createdAt": "2026-10-04T00:00:02.000Z",
                "updatedAt": "2026-10-04T00:00:02.000Z",
                "nextRunAt": "2026-10-04T00:01:02.000Z",
            }],
        })
        .to_string(),
    )
    .expect("scheduled jobs");

    let supervisor = Arc::new(
        Supervisor::new(crate::supervisor::SupervisorOptions {
            socket_path: dir.path().join("daemon.sock"),
            agent_dir: agent_dir.clone(),
        })
        .expect("supervisor"),
    );

    // The boot warmup (what `serve` spawns beside its other boot
    // passes): the scan runs with no catalog read anywhere.
    supervisor.spawn_passive_catalog_warmup();

    // The warm snapshot lands on its own: one row, the fixture's
    // heartbeat. No `heartbeats_list`/`cron_list` was issued.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let warm_rows = supervisor
            .passive_catalog
            .lock()
            .unwrap()
            .as_ref()
            .map(|snapshot| snapshot.rows.len());
        if warm_rows == Some(1) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the boot warmup never stored the passive snapshot"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    // The first read must serve the stored snapshot, not a fresh
    // scan: the fixture's artifact vanishes behind the daemon's back
    // (no mutation was issued, so no invalidation owes a re-scan),
    // and the read still answers the warm row.
    std::fs::remove_file(artifacts.join("scheduled-jobs.json")).expect("delete fixture");
    let rows = supervisor.passive_catalog_rows(false).await;
    assert_eq!(
        rows.len(),
        1,
        "the first read must serve the warm snapshot instead of rescanning"
    );
    assert_eq!(rows[0].job.id, "hb-1");
    assert_eq!(rows[0].job.session_file, session_file.display().to_string());
}

/// The boot warmup's adopt-pass ordering (the pre-bar review's race
/// finding): the warmup's scan consults the registry's live-worker
/// filter, so it must wait out the boot's adopt pass — a scan that
/// raced adoption would cache the just-adopted worker's artifacts as
/// a passive row and serve the stale row for the snapshot's refresh
/// window (adoption never invalidates the catalog). The pin: with the
/// adopt signal unfired the snapshot never lands; once the signal
/// fires, it does.
#[tokio::test]
async fn the_boot_warmup_waits_out_the_adopt_pass_before_scanning() {
    let dir = tempfile::tempdir().expect("temp dir");
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(agent_dir.join("sessions")).expect("sessions dir");
    let supervisor = Arc::new(
        Supervisor::new(crate::supervisor::SupervisorOptions {
            socket_path: dir.path().join("daemon.sock"),
            agent_dir: agent_dir.clone(),
        })
        .expect("supervisor"),
    );

    let (adoption_tx, adoption_rx) = tokio::sync::watch::channel(false);

    // The negative pin is on the WAITER itself, not on the scan's
    // downstream effect: with the signal unfired the helper must stay
    // pending for the whole window (a helper that returned early
    // would finish in microseconds — the window catches it
    // deterministically; a correct helper can only return on the
    // signal or the sender's death, neither of which happens here).
    let mut waiter = {
        let supervisor = Arc::clone(&supervisor);
        let mut adoption_rx = adoption_rx;
        tokio::spawn(async move {
            Supervisor::wait_for_adoption_signal(&mut adoption_rx).await;
            supervisor.spawn_passive_catalog_warmup();
        })
    };
    let still_waiting =
        tokio::time::timeout(std::time::Duration::from_millis(150), &mut waiter).await;
    assert!(
        still_waiting.is_err(),
        "the warmup helper returned before the adopt pass signaled"
    );

    // The adopt pass settles: the waiter completes and the scan
    // lands (the positive pin is a poll with a real deadline — a
    // failure names the missing snapshot).
    adoption_tx.send(true).expect("signal adoption");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while supervisor.passive_catalog.lock().unwrap().is_none() {
        assert!(
            std::time::Instant::now() < deadline,
            "the warmup never scanned after the adopt pass signaled"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    tokio::time::timeout(std::time::Duration::from_secs(5), waiter)
        .await
        .expect("the warmup waiter never completed")
        .expect("the warmup task");
}

#[tokio::test]
async fn cron_list_catalog_reuses_cache_until_cron_snapshot_invalidated() {
    use crate::registry::{ResidentWorker, WorkerReply};
    use pa_types::daemon::DaemonWorkerDescriptor;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let dir = tempfile::tempdir().expect("temp dir");
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(agent_dir.join("sessions")).expect("sessions dir");
    let supervisor = Arc::new(
        Supervisor::new(crate::supervisor::SupervisorOptions {
            socket_path: dir.path().join("daemon.sock"),
            agent_dir: agent_dir.clone(),
        })
        .expect("supervisor"),
    );

    let session_file = agent_dir.join("sessions/sess-cron-cache.jsonl");
    let descriptor: DaemonWorkerDescriptor = serde_json::from_value(json!({
        "version": 2,
        "workerId": "w-cron-cache",
        "pid": std::process::id(),
        "socketPath": dir.path().join("w-cron-cache.sock").to_string_lossy(),
        "recoveryJournalPath": dir.path().join("w-cron-cache.recovery.jsonl").to_string_lossy(),
        "supervisorSocketPath": dir.path().join("daemon.sock").to_string_lossy(),
        "authenticationToken": "test",
        "rootActiveSessionId": "sess-cron-cache",
        "sessionFile": session_file.to_string_lossy(),
        "createdAt": "2026-12-25T00:00:00Z",
        "updatedAt": "2026-12-25T00:00:00Z",
        "lifecycle": "ready",
        "createCommand": {},
        "consecutiveFailures": 0,
    }))
    .expect("descriptor");
    let resident = ResidentWorker::new(
        "w-cron-cache".into(),
        descriptor,
        dir.path().join("w-cron-cache.descriptor.json"),
    );
    let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::channel(8);
    resident
        .install_command_channel(resident.begin_connection(), cmd_tx)
        .await;
    resident.transition(crate::registry::WorkerTransition::SessionReady);
    supervisor.registry.insert(Arc::clone(&resident)).await;

    let forward_count = Arc::new(AtomicUsize::new(0));
    let job_json = json!({
        "id": "job-plain-1",
        "status": "active",
        "activeSessionId": "sess-cron-cache",
        "sessionId": "sess-cron-cache",
        "sessionFile": session_file.to_string_lossy(),
        "cwd": dir.path().to_string_lossy(),
        "prompt": "job-A",
        "schedule": { "kind": "cron", "expression": "20 9 * * *" },
        "source": "cron",
        "createdAt": "2026-12-25T00:00:00.000Z",
        "updatedAt": "2026-12-25T00:00:00.000Z",
        "nextRunAt": "2026-12-25T09:20:00.000Z",
    });

    let responder = {
        let resident = Arc::clone(&resident);
        let forward_count = Arc::clone(&forward_count);
        tokio::spawn(async move {
            while let Some(request) = cmd_rx.recv().await {
                let call = forward_count.fetch_add(1, Ordering::SeqCst) + 1;
                let jobs = if call == 1 {
                    vec![]
                } else {
                    vec![job_json.clone()]
                };
                let resp = response_success(
                    Some(&request.request_id),
                    &request.command_type,
                    Some(json!({ "jobs": jobs })),
                );
                if let Some(tx) = resident.pending.lock().await.remove(&request.request_id) {
                    let _ = tx.send(WorkerReply::Typed(resp));
                }
            }
        })
    };

    let list_cmd = DaemonCommand::CronList {
        id: None,
        active_session_id: None,
        include_inactive: Some(false),
        rest: Map::default(),
    };

    let (lines1, _) = supervisor
        .handle_cron_list_catalog(&list_cmd, "c1", "cmd-1", "cron_list")
        .await;
    assert_eq!(lines1[0]["data"]["jobs"].as_array().unwrap().len(), 0);
    assert_eq!(forward_count.load(Ordering::SeqCst), 1);

    let (lines2, _) = supervisor
        .handle_cron_list_catalog(&list_cmd, "c1", "cmd-2", "cron_list")
        .await;
    assert_eq!(lines2[0]["data"]["jobs"].as_array().unwrap().len(), 0);
    assert_eq!(forward_count.load(Ordering::SeqCst), 1);

    resident.invalidate_cron_snapshot();
    assert_eq!(
        resident
            .heartbeat_snapshot_generation
            .load(Ordering::SeqCst),
        0
    );
    let (lines3, _) = supervisor
        .handle_cron_list_catalog(&list_cmd, "c1", "cmd-3", "cron_list")
        .await;
    assert_eq!(lines3[0]["data"]["jobs"].as_array().unwrap().len(), 1);
    assert_eq!(lines3[0]["data"]["jobs"][0]["id"], "job-plain-1");
    assert_eq!(forward_count.load(Ordering::SeqCst), 2);

    responder.abort();
}
