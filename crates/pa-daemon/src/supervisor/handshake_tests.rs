//! The worker-connection boundary oracles: the handshake owns its channel
//! privately until the auth answer installs it for routing — the TS
//! `pendingClient`/`worker.client` boundary — and a lost connection fails
//! its in-flight routes (one family per module).

use super::*;

/// A worker socket the test drives by hand: it stands in for the real worker on the
/// far side of `connect_worker`, so the oracles hold the handshake at exact points.
struct FakeWorkerSocket {
    // The listener is held so the bound socket path stays owned by the
    // test for the connection's whole lifetime.
    #[allow(dead_code)]
    listener: Box<dyn pa_types::platform::transport::TransportListener>,
    read_half: Box<dyn pa_types::platform::transport::AsyncReadHalf>,
    write_half: Box<dyn pa_types::platform::transport::AsyncWriteHalf>,
}

async fn bind_fake_worker(
    socket_path: &Path,
) -> Box<dyn pa_types::platform::transport::TransportListener> {
    pa_types::platform::transport::bind_transport(socket_path)
        .await
        .expect("bind fake worker socket")
}

/// Accept the connection `connect_worker` dials (its probe already
/// succeeded), once the connect task is in flight.
async fn accept_fake_worker(
    listener: Box<dyn pa_types::platform::transport::TransportListener>,
) -> FakeWorkerSocket {
    let stream = listener.accept().await.expect("accept fake worker");
    let (read_half, write_half) = stream.split();
    FakeWorkerSocket {
        listener,
        read_half,
        write_half,
    }
}

/// Read the next private frame the supervisor sent (its header carries the
/// request id the test's answer must echo).
async fn read_supervisor_frame(socket: &mut FakeWorkerSocket) -> crate::framing::PrivateFrame {
    let mut reader = PrivateFrameReader::new(&mut socket.read_half, DEFAULT_PRIVATE_FRAME_LIMITS);
    reader
        .read_frame()
        .await
        .expect("the supervisor's frame")
        .expect("the connection stays open")
}

/// Answer one request the way the real worker does: the response frame
/// with the line-serialized [`DaemonResponse`] as its payload.
async fn answer_supervisor_frame(socket: &mut FakeWorkerSocket, request_id: &str, command: &str) {
    let payload = crate::protocol::response_line_bytes(&DaemonResponse {
        id: None,
        command: command.to_string(),
        success: true,
        data: Some(json!({ "capabilities": ["agent_roster"] })),
        error: None,
        error_info: None,
    });
    write_frame(
        &mut socket.write_half,
        &json!({
            "kind": "outbound",
            "requestId": request_id,
            "outboundType": "response",
        }),
        &payload,
        DEFAULT_PRIVATE_FRAME_LIMITS,
    )
    .await
    .expect("write the auth answer");
}

#[tokio::test]
async fn handshake_channel_stays_private_until_auth_answers() {
    let dir = Path::new("/tmp").join(format!("pa-handshake-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    pa_core::platform::perms::restrict_dir(&dir).unwrap();
    let socket_path = dir.join("worker.sock");
    let agent_dir = dir.join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    let supervisor = Arc::new(
        Supervisor::new(SupervisorOptions {
            socket_path: dir.join("daemon.sock"),
            agent_dir: agent_dir.clone(),
        })
        .expect("supervisor"),
    );
    let descriptor: DaemonWorkerDescriptor = serde_json::from_value(serde_json::json!({
        "version": 2,
        "workerId": "w-handshake",
        "pid": 4242,
        "socketPath": socket_path.to_string_lossy(),
        "recoveryJournalPath": "/tmp/none.jsonl",
        "supervisorSocketPath": "/tmp/none.sock",
        "authenticationToken": "handshake-token",
        "rootActiveSessionId": "none",
        "createdAt": "2026-09-23T00:00:00Z",
        "updatedAt": "2026-09-23T00:00:00Z",
        "lifecycle": "ready",
        "createCommand": {},
        "consecutiveFailures": 0,
    }))
    .expect("descriptor");
    let resident = ResidentWorker::new(
        "w-handshake".to_string(),
        descriptor,
        dir.join("w-handshake.json"),
    );
    supervisor.registry.insert(Arc::clone(&resident)).await;

    let listener = bind_fake_worker(&socket_path).await;
    let connect = {
        let supervisor = Arc::clone(&supervisor);
        let resident = Arc::clone(&resident);
        tokio::spawn(async move {
            supervisor
                .connect_worker(&resident, worker_connect_deadline())
                .await
        })
    };
    let mut fake = accept_fake_worker(listener).await;
    // The handshake's auth frame is the FIRST thing on the wire.
    let frame = read_supervisor_frame(&mut fake).await;
    assert_eq!(frame.header.get("commandType"), Some(&json!("worker_auth")));

    // MID-HANDSHAKE (served-path): the resident has no routable channel.
    assert!(
        resident.cmd_tx.lock().await.is_none(),
        "the handshake channel is private until the auth answers"
    );

    // The auth answer installs the channel (the worker.client boundary).
    let request_id = frame
        .header
        .get("requestId")
        .and_then(Value::as_str)
        .expect("request id")
        .to_string();
    answer_supervisor_frame(&mut fake, &request_id, "worker_auth").await;
    connect
        .await
        .expect("the connect task lives")
        .expect("the handshake completes");
    assert!(
        resident.cmd_tx.lock().await.is_some(),
        "the answered handshake installs the channel for routing"
    );
    // The old-worker shape: the answer advertised no scoped-abort
    // capability, so the resident must not accept scoped aborts (an
    // adopted older worker would treat one as the full queue-suspending
    // abort).
    assert!(
        !resident
            .background_cell_abort_capable
            .load(std::sync::atomic::Ordering::SeqCst),
        "the resident reads the scoped-abort capability off the worker's own answer"
    );
}

/// The worker's `worker_auth` answer — not the supervisor's own hello —
/// gates the scoped abort: a worker that advertises
/// `background_cell_abort` flips the resident's flag, so the routing
/// boundary can refuse scoped aborts for every worker that did not.
#[tokio::test]
async fn the_scoped_abort_gate_reads_the_workers_own_advertisement() {
    let dir = std::env::temp_dir().join(format!("pa-handshake-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    pa_core::platform::perms::restrict_dir(&dir).unwrap();
    let socket_path = dir.join("worker.sock");
    let agent_dir = dir.join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    let supervisor = Arc::new(
        Supervisor::new(SupervisorOptions {
            socket_path: dir.join("daemon.sock"),
            agent_dir: agent_dir.clone(),
        })
        .expect("supervisor"),
    );
    let descriptor: DaemonWorkerDescriptor = serde_json::from_value(serde_json::json!({
        "version": 2,
        "workerId": "w-scoped-abort",
        "pid": 4343,
        "socketPath": socket_path.to_string_lossy(),
        "recoveryJournalPath": "/tmp/none.jsonl",
        "supervisorSocketPath": "/tmp/none.sock",
        "authenticationToken": "handshake-token",
        "rootActiveSessionId": "none",
        "createdAt": "2026-09-23T00:00:00Z",
        "updatedAt": "2026-09-23T00:00:00Z",
        "lifecycle": "ready",
        "createCommand": {},
        "consecutiveFailures": 0,
    }))
    .expect("descriptor");
    let resident = ResidentWorker::new(
        "w-scoped-abort".to_string(),
        descriptor,
        dir.join("w-scoped-abort.json"),
    );
    supervisor.registry.insert(Arc::clone(&resident)).await;
    let listener = bind_fake_worker(&socket_path).await;
    let connect = {
        let supervisor = Arc::clone(&supervisor);
        let resident = Arc::clone(&resident);
        tokio::spawn(async move {
            supervisor
                .connect_worker(&resident, worker_connect_deadline())
                .await
        })
    };
    let mut fake = accept_fake_worker(listener).await;
    let frame = read_supervisor_frame(&mut fake).await;
    let request_id = frame
        .header
        .get("requestId")
        .and_then(Value::as_str)
        .expect("request id")
        .to_string();
    // The new-worker answer: the scoped-abort capability is present.
    let payload = crate::protocol::response_line_bytes(&DaemonResponse {
        id: None,
        command: "worker_auth".to_string(),
        success: true,
        data: Some(json!({
            "capabilities": ["agent_roster", "background_cell_abort"]
        })),
        error: None,
        error_info: None,
    });
    write_frame(
        &mut fake.write_half,
        &json!({
            "kind": "outbound",
            "requestId": request_id,
            "outboundType": "response",
        }),
        &payload,
        DEFAULT_PRIVATE_FRAME_LIMITS,
    )
    .await
    .expect("write the auth answer");
    connect
        .await
        .expect("the connect task lives")
        .expect("the handshake completes");
    assert!(
        resident
            .background_cell_abort_capable
            .load(std::sync::atomic::Ordering::SeqCst),
        "the advertising worker may receive scoped aborts"
    );
}

/// A tombstoned stop's entire silent-peer authentication uses the strict
/// one-second budget, closes both transport halves, and drops its pending slot.
#[tokio::test]
async fn silent_peer_stop_auth_closes_socket_without_leaving_pending() {
    run_silent_peer_auth(false).await;
}

#[tokio::test]
async fn cancelled_auth_closes_socket_without_leaving_pending() {
    run_silent_peer_auth(true).await;
}

async fn run_silent_peer_auth(cancel_connect: bool) {
    let dir = crate::test_support::restricted_temp_dir();
    let socket_path = dir.path().join("worker.sock");
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    let supervisor = Arc::new(
        Supervisor::new(SupervisorOptions {
            socket_path: dir.path().join("daemon.sock"),
            agent_dir,
        })
        .expect("supervisor"),
    );
    let descriptor: DaemonWorkerDescriptor = serde_json::from_value(json!({
        "version": 2, "workerId": "w-silent", "pid": 4242,
        "socketPath": socket_path.to_string_lossy(),
        "recoveryJournalPath": "/tmp/none.jsonl", "supervisorSocketPath": "/tmp/none.sock",
        "authenticationToken": "silent-token", "rootActiveSessionId": "none",
        "createdAt": "2026-09-23T00:00:00Z", "updatedAt": "2026-09-23T00:00:00Z",
        "lifecycle": "ready", "createCommand": {}, "consecutiveFailures": 0,
    }))
    .expect("descriptor");
    let resident = ResidentWorker::new(
        "w-silent".to_string(),
        descriptor,
        dir.path().join("w-silent.json"),
    );
    let listener = bind_fake_worker(&socket_path).await;
    let deadline = tokio::time::Instant::now() + Duration::from_millis(150);
    let connect = {
        let supervisor = Arc::clone(&supervisor);
        let resident = Arc::clone(&resident);
        tokio::spawn(async move {
            supervisor
                .connect_worker_for_stop(&resident, deadline)
                .await
        })
    };
    let mut fake = accept_fake_worker(listener).await;
    let frame = read_supervisor_frame(&mut fake).await;
    assert_eq!(frame.header.get("commandType"), Some(&json!("worker_auth")));
    if cancel_connect {
        connect.abort();
        assert!(connect.await.is_err(), "connect future must be cancelled");
        tokio::time::timeout(Duration::from_secs(1), async {
            while !resident.pending.lock().await.is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("cancelled auth pending cleanup");
    } else {
        let result = tokio::time::timeout(Duration::from_secs(1), connect)
            .await
            .expect("strict deadline")
            .expect("join");
        assert!(result.is_err(), "silent peer must time out");
    }
    assert!(
        resident.pending.lock().await.is_empty(),
        "auth pending slot must be cleared"
    );
    let mut reader = PrivateFrameReader::new(&mut fake.read_half, DEFAULT_PRIVATE_FRAME_LIMITS);
    let closed = tokio::time::timeout(Duration::from_secs(1), reader.read_frame())
        .await
        .expect("peer must close promptly")
        .expect("clean EOF");
    assert!(closed.is_none(), "failed auth must close the socket");
}

/// A registration that lands mid-handshake must not kill the launch:
/// the registration's roster refresh routes onto its own authenticated
/// channel once the handshake installs it, while the handshake's
/// `worker_auth` keeps the unauthenticated connection to itself until
/// the answer arrives. Served-path:
/// the wire carries EXACTLY the auth frame (no route rides the private
/// channel), the registration itself succeeds, and the launch completes.
#[tokio::test]
async fn a_mid_handshake_registration_cannot_kill_the_handshake() {
    let dir = Path::new("/tmp").join(format!("pa-wedge-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    pa_core::platform::perms::restrict_dir(&dir).unwrap();
    let socket_path = dir.join("worker.sock");
    let agent_dir = dir.join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    let supervisor = Arc::new(
        Supervisor::new(SupervisorOptions {
            socket_path: dir.join("daemon.sock"),
            agent_dir: agent_dir.clone(),
        })
        .expect("supervisor"),
    );
    let descriptor: DaemonWorkerDescriptor = serde_json::from_value(serde_json::json!({
        "version": 2,
        "workerId": "w-wedge",
        "pid": 4242,
        "socketPath": socket_path.to_string_lossy(),
        "recoveryJournalPath": "/tmp/none.jsonl",
        "supervisorSocketPath": "/tmp/none.sock",
        "authenticationToken": "wedge-token",
        "rootActiveSessionId": "none",
        "createdAt": "2026-09-23T00:00:00Z",
        "updatedAt": "2026-09-23T00:00:00Z",
        "lifecycle": "ready",
        "createCommand": {},
        "consecutiveFailures": 0,
    }))
    .expect("descriptor");
    let resident = ResidentWorker::new("w-wedge".to_string(), descriptor, dir.join("w-wedge.json"));
    supervisor.registry.insert(Arc::clone(&resident)).await;

    let listener = bind_fake_worker(&socket_path).await;
    let connect = {
        let supervisor = Arc::clone(&supervisor);
        let resident = Arc::clone(&resident);
        tokio::spawn(async move {
            supervisor
                .connect_worker(&resident, worker_connect_deadline())
                .await
        })
    };
    let mut fake = accept_fake_worker(listener).await;
    let frame = read_supervisor_frame(&mut fake).await;
    assert_eq!(frame.header.get("commandType"), Some(&json!("worker_auth")));
    let request_id = frame
        .header
        .get("requestId")
        .and_then(Value::as_str)
        .expect("request id")
        .to_string();

    // The registration lands while the handshake is still in flight.
    let command = DaemonCommand::WorkerRegister {
        id: None,
        active_session_id: "w-wedge".to_string(),
        session_id: None,
        socket_path: socket_path.to_string_lossy().to_string(),
        worker_instance_id: String::new(),
        token: "wedge-token".to_string(),
        pid: 4242,
        rest: Map::default(),
    };
    let response = supervisor
        .handle_worker_register("r1", "worker_register", &command)
        .await;
    assert!(
        response.success,
        "the mid-handshake registration itself succeeds: {response:?}"
    );
    assert!(
        resident.cmd_tx.lock().await.is_none(),
        "the registration installs no channel of its own"
    );

    // SERVED-PATH: the wire carries exactly the handshake — the refresh found no channel,
    // so no `get_state` raced the auth frame.
    let raced =
        tokio::time::timeout(Duration::from_millis(100), read_supervisor_frame(&mut fake)).await;
    assert!(
        raced.is_err(),
        "no route may ride the private handshake channel"
    );

    // The launch completes: the handshake answers and installs.
    answer_supervisor_frame(&mut fake, &request_id, "worker_auth").await;
    connect
        .await
        .expect("the connect task lives")
        .expect("the handshake survives the mid-flight registration");
    assert!(
        resident.cmd_tx.lock().await.is_some(),
        "the answered handshake installs the channel for routing"
    );
}

/// The install guard's TOCTOU pin: a stale connect that passed its
/// epoch check before a newer connection installed must never
/// overwrite the newer channel — the recheck happens under the channel
/// lock, so the stale install is dropped and the newer channel stays
/// routable.
#[tokio::test]
async fn a_stale_epoch_never_overwrites_the_installed_channel() {
    let dir = std::env::temp_dir().join(format!("pa-install-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let descriptor: DaemonWorkerDescriptor = serde_json::from_value(serde_json::json!({
        "version": 2,
        "workerId": "w-install",
        "pid": 0,
        "socketPath": "/tmp/none.sock",
        "recoveryJournalPath": "/tmp/none.jsonl",
        "supervisorSocketPath": "/tmp/none.sock",
        "authenticationToken": "install-token",
        "rootActiveSessionId": "none",
        "createdAt": "2026-09-23T00:00:00Z",
        "updatedAt": "2026-09-23T00:00:00Z",
        "lifecycle": "ready",
        "createCommand": {},
        "consecutiveFailures": 0,
    }))
    .expect("descriptor");
    let resident = ResidentWorker::new(
        "w-install".to_string(),
        descriptor,
        dir.join("w-install.json"),
    );
    let (newer_tx, mut newer_rx) =
        mpsc::channel::<WorkerRequest>(crate::backpressure::WORKER_INFLIGHT_CAPACITY);
    let (stale_tx, _stale_rx) =
        mpsc::channel::<WorkerRequest>(crate::backpressure::WORKER_INFLIGHT_CAPACITY);

    // The stale epoch is a real issued one (an epoch-0 oracle would pass a guard that
    // only rejects the never-issued epoch, leaving the live stale interleaving unexercised).
    let stale_epoch = resident.begin_connection();
    // The newer connection installs first; the stale connect's epoch is
    // now superseded.
    let newer_epoch = resident.begin_connection();
    resident
        .install_command_channel(newer_epoch, newer_tx)
        .await;
    assert!(
        resident.cmd_tx.lock().await.is_some(),
        "the newer connection installs"
    );

    // The stale connect installs last (the TOCTOU window: its pre-lock check passed
    // before the newer install) — under the lock the recheck drops it.
    resident
        .install_command_channel(stale_epoch, stale_tx)
        .await;
    let routed = {
        let cmd_tx = resident.cmd_tx.lock().await;
        cmd_tx
            .as_ref()
            .expect("the channel stays installed")
            .clone()
    };
    routed
        .send(WorkerRequest {
            request_id: "r1".to_string(),
            command_type: "get_state".to_string(),
            payload: json!({}),
            committed: None,
        })
        .await
        .expect("the newer channel routes");
    let frame = tokio::time::timeout(Duration::from_secs(2), newer_rx.recv())
        .await
        .expect("the newer channel answers")
        .expect("the channel stays open");
    assert_eq!(frame.command_type, "get_state");
}

/// A connection that ended before its handshake installed (the worker died right
/// after answering auth) must not install its dead channel afterwards: the loss
/// ends the epoch, so a crashed worker never reads as connected.
#[tokio::test]
async fn an_ended_connection_never_installs_its_channel() {
    let dir = crate::test_support::restricted_temp_dir();
    let descriptor: DaemonWorkerDescriptor = serde_json::from_value(json!({
        "version": 2, "workerId": "w-ended", "pid": 0, "socketPath": "/tmp/none.sock",
        "recoveryJournalPath": "/tmp/none.jsonl", "supervisorSocketPath": "/tmp/none.sock",
        "authenticationToken": "ended-token", "rootActiveSessionId": "none",
        "createdAt": "2026-11-07T00:00:00Z", "updatedAt": "2026-11-07T00:00:00Z",
        "lifecycle": "ready", "createCommand": {}, "consecutiveFailures": 0,
    }))
    .expect("descriptor");
    let resident = ResidentWorker::new(
        "w-ended".to_string(),
        descriptor,
        dir.path().join("w-ended.json"),
    );
    let (cmd_tx, _cmd_rx) =
        mpsc::channel::<WorkerRequest>(crate::backpressure::WORKER_INFLIGHT_CAPACITY);
    let epoch = resident.begin_connection();
    resident.note_connection_lost(epoch).await;
    resident.install_command_channel(epoch, cmd_tx).await;
    assert!(
        resident.cmd_tx.lock().await.is_none(),
        "the ended connection installs no channel"
    );
}

/// A lost worker connection fails its in-flight routes right away (TS
/// `notifyClosed` -> `rejectAll`): the reader drains the connection's reply
/// slots when the socket ends, so a route waiting on the worker's answer
/// cannot outlive the connection it was sent on.
#[tokio::test]
async fn a_lost_worker_connection_fails_its_in_flight_route() {
    let dir = Path::new("/tmp").join(format!("pa-lost-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    pa_core::platform::perms::restrict_dir(&dir).unwrap();
    let socket_path = dir.join("worker.sock");
    let agent_dir = dir.join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    let supervisor = Arc::new(
        Supervisor::new(SupervisorOptions {
            socket_path: dir.join("daemon.sock"),
            agent_dir,
        })
        .expect("supervisor"),
    );
    let descriptor: DaemonWorkerDescriptor = serde_json::from_value(serde_json::json!({
        "version": 2,
        "workerId": "w-lost",
        "pid": 4242,
        "socketPath": socket_path.to_string_lossy(),
        "recoveryJournalPath": "/tmp/none.jsonl",
        "supervisorSocketPath": "/tmp/none.sock",
        "authenticationToken": "lost-token",
        "rootActiveSessionId": "none",
        "createdAt": "2026-09-23T00:00:00Z",
        "updatedAt": "2026-09-23T00:00:00Z",
        "lifecycle": "ready",
        "createCommand": {},
        "consecutiveFailures": 0,
    }))
    .expect("descriptor");
    let resident = ResidentWorker::new("w-lost".to_string(), descriptor, dir.join("w-lost.json"));
    supervisor.registry.insert(Arc::clone(&resident)).await;

    let listener = bind_fake_worker(&socket_path).await;
    let connect = {
        let supervisor = Arc::clone(&supervisor);
        let resident = Arc::clone(&resident);
        tokio::spawn(async move {
            supervisor
                .connect_worker(&resident, worker_connect_deadline())
                .await
        })
    };
    let mut fake = accept_fake_worker(listener).await;
    let frame = read_supervisor_frame(&mut fake).await;
    assert_eq!(frame.header.get("commandType"), Some(&json!("worker_auth")));
    let request_id = frame
        .header
        .get("requestId")
        .and_then(Value::as_str)
        .expect("request id")
        .to_string();
    answer_supervisor_frame(&mut fake, &request_id, "worker_auth").await;
    connect
        .await
        .expect("the connect task lives")
        .expect("the handshake completes");

    // A turn-long route in flight on the live connection.
    let route = {
        let supervisor = Arc::clone(&supervisor);
        let resident = Arc::clone(&resident);
        tokio::spawn(async move {
            supervisor
                .route_command_typed(
                    &resident,
                    "prompt_and_wait",
                    json!({ "activeSessionId": "w-lost", "message": "go" }),
                    super::routing::WORKER_REQUEST_TIMEOUT_MS,
                    RouteAdmission::ClientRequest,
                )
                .await
        })
    };
    let frame = read_supervisor_frame(&mut fake).await;
    assert_eq!(
        frame.header.get("commandType"),
        Some(&json!("prompt_and_wait"))
    );
    drop(fake);
    let error = tokio::time::timeout(Duration::from_secs(5), route)
        .await
        .expect("the lost connection fails the in-flight route")
        .expect("the route task lives")
        .expect_err("the drained route fails");
    assert_eq!(error.to_string(), super::routing::WORKER_SOCKET_CLOSED);
}

/// A crashed worker's lost connection takes its command channel with it: a
/// `retry_worker` arriving while the crash path is still in its backoff must
/// relaunch the worker, never answer success over the dead one. The relaunch
/// here fails at its probe (nothing listens), so the retry reports the failure
/// and the descriptor names the relaunch's spawn instead of `ready`.
#[tokio::test]
async fn a_retry_after_a_lost_connection_relaunches_the_worker() {
    let dir = crate::test_support::restricted_temp_dir();
    let socket_path = dir.path().join("worker.sock");
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    let supervisor = Arc::new(
        Supervisor::new(SupervisorOptions {
            socket_path: dir.path().join("daemon.sock"),
            agent_dir,
        })
        .expect("supervisor"),
    );
    let descriptor: DaemonWorkerDescriptor = serde_json::from_value(json!({
        "version": 2, "workerId": "w-crash", "pid": 4242,
        "socketPath": socket_path.to_string_lossy(),
        "recoveryJournalPath": "/tmp/none.jsonl", "supervisorSocketPath": "/tmp/none.sock",
        "authenticationToken": "crash-token", "rootActiveSessionId": "w-crash",
        "createdAt": "2026-11-07T00:00:00Z", "updatedAt": "2026-11-07T00:00:00Z",
        "lifecycle": "ready", "createCommand": {}, "consecutiveFailures": 0,
    }))
    .expect("descriptor");
    let resident = ResidentWorker::new(
        "w-crash".to_string(),
        descriptor,
        dir.path().join("w-crash.json"),
    );
    supervisor.registry.insert(Arc::clone(&resident)).await;

    let listener = bind_fake_worker(&socket_path).await;
    let connect = {
        let supervisor = Arc::clone(&supervisor);
        let resident = Arc::clone(&resident);
        tokio::spawn(async move {
            supervisor
                .connect_worker(&resident, worker_connect_deadline())
                .await
        })
    };
    let mut fake = accept_fake_worker(listener).await;
    let frame = read_supervisor_frame(&mut fake).await;
    let request_id = frame
        .header
        .get("requestId")
        .and_then(Value::as_str)
        .expect("request id")
        .to_string();
    answer_supervisor_frame(&mut fake, &request_id, "worker_auth").await;
    connect
        .await
        .expect("the connect task lives")
        .expect("the handshake completes");

    // The worker process dies: its socket closes and the reader pump sees EOF.
    drop(fake);
    let mut route_state = resident.route_state_watcher();
    tokio::time::timeout(
        Duration::from_secs(5),
        route_state.wait_for(|state| !state.connected),
    )
    .await
    .expect("the lost connection is observed")
    .expect("the resident lives");

    supervisor.pin_worker_connect_budget_for_tests(Duration::from_millis(1));
    let command = DaemonCommand::RetryWorker {
        id: None,
        active_session_id: "w-crash".to_string(),
        rest: Map::default(),
    };
    let (lines, _) = supervisor
        .handle_retry_worker(&command, "client-1", "rt-1", "retry_worker")
        .await;
    assert_eq!(
        lines[0]["success"],
        json!(false),
        "a retry over a dead worker must not answer success: {lines:?}"
    );
    let descriptor = resident.descriptor.lock().await;
    assert_ne!(
        descriptor.pid, 4242,
        "the retry relaunched the worker (the spawn record names the new pid)"
    );
    assert_ne!(descriptor.lifecycle, DaemonWorkerLifecycle::Ready);
}
