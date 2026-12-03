//! Observe the production failover rebind before a successful response can restore it.
use super::*;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

const DEADLINE: Duration = Duration::from_secs(20);

/// Read one complete provider request, with bounded accept and IO waits.
fn request(listener: &TcpListener) -> TcpStream {
    listener.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + DEADLINE;
    let stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(Instant::now() < deadline, "provider request never arrived");
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(error) => panic!("accept provider request: {error}"),
        }
    };
    stream.set_nonblocking(false).unwrap();
    stream.set_read_timeout(Some(DEADLINE)).unwrap();
    stream.set_write_timeout(Some(DEADLINE)).unwrap();
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut content_length = 0;
    loop {
        let mut line = String::new();
        assert!(
            reader.read_line(&mut line).unwrap() > 0,
            "incomplete request"
        );
        if line == "\r\n" {
            break;
        }
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            content_length = value.trim().parse().unwrap();
        }
    }
    let mut body = vec![0; content_length];
    reader.read_exact(&mut body).unwrap();
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["model"], "mock-1");
    stream
}

#[test]
#[allow(clippy::too_many_lines)] // One real primary-failure / held-backup / restore episode.
fn failover_rebinds_model_facts_before_the_backup_can_restore_primary() {
    let dir = tempfile::TempDir::new().unwrap();
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    let primary = TcpListener::bind("127.0.0.1:0").unwrap();
    let backup = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut providers = Map::new();
    for (name, listener, input, window) in [
        ("facts-primary", &primary, json!(["text"]), 128_000),
        ("facts-backup", &backup, json!(["text", "image"]), 64_000),
    ] {
        providers.insert(
            name.to_string(),
            json!({
                "api": "openai-completions",
                "baseUrl": format!("http://{}/v1", listener.local_addr().unwrap()),
                "apiKey": "sk-facts-test",
                "models": [{
                    "id": "mock-1", "name": name, "api": "openai-completions",
                    "input": input, "contextWindow": window, "maxTokens": 4096
                }]
            }),
        );
    }
    std::fs::write(
        agent_dir.join("models.json"),
        json!({"providers": providers}).to_string(),
    )
    .unwrap();
    std::fs::write(
        agent_dir.join("settings.json"),
        json!({
            "retry": {"enabled": true, "maxRetries": 1, "baseDelayMs": 1,
                "failover": {"enabled": true, "maxRetries": 1, "baseDelayMs": 1}}
        })
        .to_string(),
    )
    .unwrap();
    let engine = Arc::new(
        AgentSessionEngine::new(AgentEngineConfig {
            cwd: dir.path().to_path_buf(),
            agent_dir,
            provider: Some("facts-primary".to_string()),
            model: Some("mock-1".to_string()),
            api_key: None,
            thinking: None,
            session_dir: None,
            session_file: None,
            faux_script: None,
            supervisor_link: None,
            telemetry_disabled: Some(true),
            cron_store: None,
            queued_steering_probe: None,
        })
        .unwrap(),
    );
    // The worker registers the engine's own arc: the live-auth resolver
    // upgrades it per provider call.
    engine.register_arc();
    let model = engine.resolve_model().unwrap();
    engine.ensure_core_session(&model).unwrap();
    let core = engine.session.blocking_lock().as_ref().unwrap().clone();
    let primary_facts = core.turn_boundary.bound().unwrap();
    assert_eq!(primary_facts.model_info.provider, "facts-primary");
    assert_eq!(primary_facts.context_window, Some(128_000));
    std::thread::scope(|scope| {
        // Own the sender inside the scope body so an assertion failure releases the server.
        let (arrived_tx, arrived_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let primary_server = scope.spawn(move || {
            for _ in 0..2 {
                let mut stream = request(&primary);
                let body = r#"{"error":{"message":"mock provider overloaded","type":"server_error","code":500}}"#;
                write!(stream, "HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            }
        });
        let backup_server = scope.spawn(move || {
            let mut stream = request(&backup);
            arrived_tx.send(()).unwrap();
            // No headers or SSE bytes until the actual bound facts have been inspected.
            // A failed assertion drops the sender, releasing this owned server on unwind.
            if release_rx.recv_timeout(DEADLINE).is_err() {
                return;
            }
            let chunk = json!({
                "id": "facts-test", "object": "chat.completion.chunk", "created": 1,
                "model": "mock-1", "choices": [{"index": 0,
                    "delta": {"role": "assistant", "content": "backup completed"},
                    "finish_reason": "stop"}]
            });
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {chunk}\n\ndata: [DONE]\n\n").unwrap();
        });
        let running = Arc::clone(&engine);
        let turn = scope.spawn(move || {
            let mut events = Vec::new();
            admit(
                &running,
                "exercise actual provider failover".to_string(),
                &mut events,
            );
            events
        });
        arrived_rx
            .recv_timeout(DEADLINE)
            .expect("backup request must arrive after primary failures");
        let held_facts = core.turn_boundary.bound().unwrap();
        assert_eq!(
            (held_facts.model_info.clone(), held_facts.context_window),
            (
                pa_core::session_engine::turn_boundary::ModelInfo {
                    id: "mock-1".to_string(),
                    provider: "facts-backup".to_string(),
                    input: vec![
                        pa_types::ai::ModelInput::Text,
                        pa_types::ai::ModelInput::Image
                    ],
                },
                Some(64_000)
            ),
            "real model.info and compact.status runtime must rebind before backup success"
        );
        release_tx.send(()).unwrap();
        let events = turn.join().unwrap();
        assert_eq!(
            assistant_texts(&events).last().map(String::as_str),
            Some("backup completed"),
            "the released backup must finish the real turn"
        );
        let restored = core.turn_boundary.bound().unwrap();
        assert_eq!(
            (restored.model_info.clone(), restored.context_window),
            (
                primary_facts.model_info.clone(),
                primary_facts.context_window
            ),
            "successful backup response restores the primary facts"
        );
        primary_server.join().unwrap();
        backup_server.join().unwrap();
    });
}

#[test]
// One real retry-wait / mid-turn switch / failed-route exclusion episode.
#[allow(clippy::too_many_lines)]
fn mid_turn_set_model_during_retry_wait_excludes_failed_route_and_keeps_selection() {
    let dir = tempfile::TempDir::new().unwrap();
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    let primary = TcpListener::bind("127.0.0.1:0").unwrap();
    let backup = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut providers = Map::new();
    for (name, listener) in [("race-primary", &primary), ("race-backup", &backup)] {
        providers.insert(
            name.to_string(),
            json!({
                "api": "openai-completions",
                "baseUrl": format!("http://{}/v1", listener.local_addr().unwrap()),
                "apiKey": "sk-race-test",
                "models": [{
                    "id": "mock-1", "name": name, "api": "openai-completions",
                    "input": ["text"], "contextWindow": 128_000, "maxTokens": 4096
                }]
            }),
        );
    }
    std::fs::write(
        agent_dir.join("models.json"),
        json!({"providers": providers}).to_string(),
    )
    .unwrap();
    std::fs::write(
        agent_dir.join("settings.json"),
        json!({
            "retry": {"enabled": true, "maxRetries": 1, "baseDelayMs": 1,
                "failover": {"enabled": true, "maxRetries": 1, "baseDelayMs": 1}}
        })
        .to_string(),
    )
    .unwrap();
    let engine = Arc::new(
        AgentSessionEngine::new(AgentEngineConfig {
            cwd: dir.path().to_path_buf(),
            agent_dir,
            provider: Some("race-primary".to_string()),
            model: Some("mock-1".to_string()),
            api_key: None,
            thinking: None,
            session_dir: None,
            session_file: None,
            faux_script: None,
            supervisor_link: None,
            telemetry_disabled: Some(true),
            cron_store: None,
            queued_steering_probe: None,
        })
        .unwrap(),
    );
    engine.register_arc();
    let model = engine.resolve_model().unwrap();
    engine.ensure_core_session(&model).unwrap();
    let core = engine.session.blocking_lock().as_ref().unwrap().clone();

    let primary_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let backup_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let stop_servers = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let serve_500 = |listener: TcpListener,
                     hits: Arc<std::sync::atomic::AtomicUsize>,
                     stop: Arc<std::sync::atomic::AtomicBool>| {
        listener.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + DEADLINE;
        while !stop.load(std::sync::atomic::Ordering::SeqCst) && Instant::now() < deadline {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    stream.set_nonblocking(false).unwrap();
                    stream.set_read_timeout(Some(DEADLINE)).unwrap();
                    stream.set_write_timeout(Some(DEADLINE)).unwrap();
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut content_length = 0;
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                            break;
                        }
                        if let Some(value) =
                            line.to_ascii_lowercase().strip_prefix("content-length:")
                        {
                            content_length = value.trim().parse().unwrap();
                        }
                    }
                    let mut body = vec![0; content_length];
                    let _ = reader.read_exact(&mut body);
                    let resp = r#"{"error":{"message":"mock provider overloaded","type":"server_error","code":500}}"#;
                    let _ = write!(
                        stream,
                        "HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp}",
                        resp.len()
                    );
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("accept provider request: {error}"),
            }
        }
    };

    let events = std::thread::scope(|scope| {
        let p_hits = Arc::clone(&primary_hits);
        let p_stop = Arc::clone(&stop_servers);
        let p_thread = scope.spawn(move || serve_500(primary, p_hits, p_stop));
        let b_hits = Arc::clone(&backup_hits);
        let b_stop = Arc::clone(&stop_servers);
        let b_thread = scope.spawn(move || serve_500(backup, b_hits, b_stop));

        let mut events = Vec::new();
        let mut switched_mid_wait = false;
        let switch_engine = Arc::clone(&engine);
        engine.run_prompt(
            0,
            PromptRequest {
                batch: Vec::new(),
                images: Vec::new(),
                message: "mid-turn set_model during retry wait".to_string(),
                source: "user".to_string(),
                agent_message_id: None,
                custom_message: None,
            },
            &|| false,
            &mut |event| {
                // Switch to the sole candidate right before the quick retry sleep runs.
                if !switched_mid_wait
                    && matches!(
                        event,
                        EngineEvent::AutoRetryStart {
                            reason: pa_core::session_engine::auto_retry::RetryStartReason::Quick,
                            ..
                        }
                    )
                {
                    switched_mid_wait = true;
                    let eng = Arc::clone(&switch_engine);
                    let ok = std::thread::spawn(move || {
                        eng.switch_model(EngineModelSelection {
                            provider: Some("race-backup".to_string()),
                            model: Some("mock-1".to_string()),
                            api_key: None,
                            thinking: None,
                        })
                    })
                    .join()
                    .unwrap();
                    assert!(ok, "mid-turn switch_model to race-backup must succeed");
                }
                events.push(event);
                true
            },
        );
        stop_servers.store(true, std::sync::atomic::Ordering::SeqCst);
        p_thread.join().unwrap();
        b_thread.join().unwrap();
        events
    });

    assert_eq!(
        primary_hits.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "primary served only the initial attempt before user switched"
    );
    assert_eq!(
        backup_hits.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "failed user-selected route must not be re-dispatched as its own backup with zero delay"
    );
    assert!(
        !events.iter().any(|event| matches!(
            event,
            EngineEvent::AutoRetryStart {
                reason: pa_core::session_engine::auto_retry::RetryStartReason::Backup { .. },
                ..
            }
        )),
        "must not emit a backup failover onto the route that just failed: {events:?}"
    );
    assert_eq!(engine.session_model().unwrap().provider, "race-backup");
    let target = engine
        .provider_target
        .read()
        .expect("provider target lock")
        .clone()
        .expect("provider target");
    assert_eq!(target.model.provider, "race-backup");
    assert_eq!(
        core.turn_boundary.bound().unwrap().model_info.provider,
        "race-backup"
    );
}

#[test]
// One real held-backup / mid-turn switch / failover-restore episode.
#[allow(clippy::too_many_lines)]
fn mid_turn_set_model_during_backup_attempt_survives_failover_restore() {
    let dir = tempfile::TempDir::new().unwrap();
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    let primary = TcpListener::bind("127.0.0.1:0").unwrap();
    let backup = TcpListener::bind("127.0.0.1:0").unwrap();
    let user_choice = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut providers = Map::new();
    for (name, listener, model_id) in [
        ("restore-primary", &primary, "mock-1"),
        ("restore-backup", &backup, "mock-1"),
        ("user-choice", &user_choice, "mock-2"),
    ] {
        providers.insert(
            name.to_string(),
            json!({
                "api": "openai-completions",
                "baseUrl": format!("http://{}/v1", listener.local_addr().unwrap()),
                "apiKey": "sk-restore-test",
                "models": [{
                    "id": model_id, "name": name, "api": "openai-completions",
                    "input": ["text"], "contextWindow": 128_000, "maxTokens": 4096
                }]
            }),
        );
    }
    std::fs::write(
        agent_dir.join("models.json"),
        json!({"providers": providers}).to_string(),
    )
    .unwrap();
    std::fs::write(
        agent_dir.join("settings.json"),
        json!({
            "retry": {"enabled": true, "maxRetries": 1, "baseDelayMs": 1,
                "failover": {"enabled": true, "maxRetries": 1, "baseDelayMs": 1}}
        })
        .to_string(),
    )
    .unwrap();
    let engine = Arc::new(
        AgentSessionEngine::new(AgentEngineConfig {
            cwd: dir.path().to_path_buf(),
            agent_dir,
            provider: Some("restore-primary".to_string()),
            model: Some("mock-1".to_string()),
            api_key: None,
            thinking: None,
            session_dir: None,
            session_file: None,
            faux_script: None,
            supervisor_link: None,
            telemetry_disabled: Some(true),
            cron_store: None,
            queued_steering_probe: None,
        })
        .unwrap(),
    );
    engine.register_arc();
    let model = engine.resolve_model().unwrap();
    engine.ensure_core_session(&model).unwrap();
    let core = engine.session.blocking_lock().as_ref().unwrap().clone();

    std::thread::scope(|scope| {
        let (arrived_tx, arrived_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let primary_server = scope.spawn(move || {
            for _ in 0..2 {
                let mut stream = request(&primary);
                let body = r#"{"error":{"message":"mock provider overloaded","type":"server_error","code":500}}"#;
                write!(stream, "HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            }
        });
        let backup_server = scope.spawn(move || {
            let mut stream = request(&backup);
            arrived_tx.send(()).unwrap();
            if release_rx.recv_timeout(DEADLINE).is_err() {
                return;
            }
            let chunk = json!({
                "id": "restore-test", "object": "chat.completion.chunk", "created": 1,
                "model": "mock-1", "choices": [{"index": 0,
                    "delta": {"role": "assistant", "content": "backup done"},
                    "finish_reason": "stop"}]
            });
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {chunk}\n\ndata: [DONE]\n\n").unwrap();
        });
        let running = Arc::clone(&engine);
        let turn = scope.spawn(move || {
            let mut events = Vec::new();
            admit(
                &running,
                "mid-turn switch while backup is in flight".to_string(),
                &mut events,
            );
            events
        });
        arrived_rx
            .recv_timeout(DEADLINE)
            .expect("backup request must arrive");
        assert!(
            engine.switch_model(EngineModelSelection {
                provider: Some("user-choice".to_string()),
                model: Some("mock-2".to_string()),
                api_key: None,
                thinking: None,
            }),
            "user mid-turn switch_model must succeed"
        );
        release_tx.send(()).unwrap();
        let events = turn.join().unwrap();
        assert_eq!(
            assistant_texts(&events).last().map(String::as_str),
            Some("backup done")
        );
        let retry_end_restored = events.iter().find_map(|event| match event {
            EngineEvent::AutoRetryEnd { restored_model, .. } => Some(restored_model.clone()),
            _ => None,
        });
        assert_eq!(
            retry_end_restored,
            Some(None),
            "failover settle must not report restoring primary after user switched mid-turn"
        );
        assert_eq!(engine.session_model().unwrap().provider, "user-choice");
        assert_eq!(engine.session_model().unwrap().id, "mock-2");
        let target = engine
            .provider_target
            .read()
            .expect("provider target lock")
            .clone()
            .expect("provider target");
        assert_eq!(
            (target.model.provider.as_str(), target.model.id.as_str()),
            ("user-choice", "mock-2"),
            "failover restore must not overwrite provider_target after user switch"
        );
        let bound = core.turn_boundary.bound().unwrap();
        assert_eq!(
            (
                bound.model_info.provider.as_str(),
                bound.model_info.id.as_str()
            ),
            ("user-choice", "mock-2"),
            "failover restore must not overwrite model facts after user switch"
        );
        let agent = engine
            .built_handles()
            .expect("turn agent built")
            .turn_agent
            .clone();
        let agent_model = engine.runtime.block_on(async { agent.state().await.model });
        assert_eq!(
            (agent_model.provider.as_str(), agent_model.id.as_str()),
            ("user-choice", "mock-2"),
            "failover restore must not overwrite agent model after user switch"
        );
        primary_server.join().unwrap();
        backup_server.join().unwrap();
    });
}

#[derive(Clone, Copy)]
enum FailoverFencePhase {
    FailoverSwitch,
    MessageEndRestore,
    SettleRestore,
}

#[derive(Clone, Copy)]
enum MockProviderResponse {
    Ok,
    ServerError,
}

fn serve_mock_provider(
    listener: &TcpListener,
    response: MockProviderResponse,
    stop: &std::sync::atomic::AtomicBool,
) {
    listener.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + DEADLINE;
    while !stop.load(std::sync::atomic::Ordering::SeqCst) && Instant::now() < deadline {
        match listener.accept() {
            Ok((mut stream, _)) => {
                stream.set_nonblocking(false).unwrap();
                stream.set_read_timeout(Some(DEADLINE)).unwrap();
                stream.set_write_timeout(Some(DEADLINE)).unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut content_length = 0;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        content_length = value.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0; content_length];
                let _ = reader.read_exact(&mut body);
                let payload: Value = serde_json::from_slice(&body).unwrap_or_default();
                let req_model = payload["model"].as_str().unwrap_or("mock-1");
                match response {
                    MockProviderResponse::Ok => {
                        let chunk = json!({
                            "id": "fence-test", "object": "chat.completion.chunk", "created": 1,
                            "model": req_model, "choices": [{"index": 0,
                                "delta": {"role": "assistant", "content": "done"},
                                "finish_reason": "stop"}]
                        });
                        let _ = write!(
                            stream,
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {chunk}\n\ndata: [DONE]\n\n"
                        );
                    }
                    MockProviderResponse::ServerError => {
                        let resp = r#"{"error":{"message":"mock provider overloaded","type":"server_error","code":500}}"#;
                        let _ = write!(
                            stream,
                            "HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp}",
                            resp.len()
                        );
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(error) => panic!("accept provider request: {error}"),
        }
    }
}

// One real failover episode per phase verifying reload_lock covers every session-model write.
#[allow(clippy::too_many_lines)]
fn assert_failover_transition_fenced(phase: FailoverFencePhase) {
    struct StopOnDrop(Arc<std::sync::atomic::AtomicBool>);
    impl Drop for StopOnDrop {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    let dir = tempfile::TempDir::new().unwrap();
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    let primary = TcpListener::bind("127.0.0.1:0").unwrap();
    let backup = TcpListener::bind("127.0.0.1:0").unwrap();
    let user_choice = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut providers = Map::new();
    for (name, listener, model_id) in [
        ("fence-primary", &primary, "mock-1"),
        ("fence-backup", &backup, "mock-1"),
        ("user-choice", &user_choice, "mock-2"),
    ] {
        providers.insert(
            name.to_string(),
            json!({
                "api": "openai-completions",
                "baseUrl": format!("http://{}/v1", listener.local_addr().unwrap()),
                "apiKey": "sk-fence-test",
                "models": [{
                    "id": model_id, "name": name, "api": "openai-completions",
                    "input": ["text"], "contextWindow": 128_000, "maxTokens": 4096
                }]
            }),
        );
    }
    std::fs::write(
        agent_dir.join("models.json"),
        json!({"providers": providers}).to_string(),
    )
    .unwrap();
    std::fs::write(
        agent_dir.join("settings.json"),
        json!({
            "retry": {"enabled": true, "maxRetries": 1, "baseDelayMs": 1,
                "failover": {"enabled": true, "maxRetries": 1, "baseDelayMs": 1}}
        })
        .to_string(),
    )
    .unwrap();
    let engine = Arc::new(
        AgentSessionEngine::new(AgentEngineConfig {
            cwd: dir.path().to_path_buf(),
            agent_dir,
            provider: Some("fence-primary".to_string()),
            model: Some("mock-1".to_string()),
            api_key: None,
            thinking: None,
            session_dir: None,
            session_file: None,
            faux_script: None,
            supervisor_link: None,
            telemetry_disabled: Some(true),
            cron_store: None,
            queued_steering_probe: None,
        })
        .unwrap(),
    );
    engine.register_arc();
    let model = engine.resolve_model().unwrap();
    engine.ensure_core_session(&model).unwrap();
    let core = engine.session.blocking_lock().as_ref().unwrap().clone();
    let agent = Arc::clone(core.session.agent());

    // Subscribed after pa-core's persist_event and before run_model_turn's
    // restore_subscription, so pausing here holds persistence right before the
    // failover transition writes its model_change row.
    let (gate_hit_tx, gate_hit_rx) = mpsc::channel::<()>();
    let (gate_release_tx, gate_release_rx) = tokio::sync::oneshot::channel::<()>();
    let gate_tx = Arc::new(std::sync::Mutex::new(Some(gate_hit_tx)));
    let gate_rx = Arc::new(tokio::sync::Mutex::new(Some(gate_release_rx)));
    let error_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let _gate_sub = engine.runtime.block_on(async {
        agent
            .subscribe(move |event, _signal| {
                let gate_tx = Arc::clone(&gate_tx);
                let gate_rx = Arc::clone(&gate_rx);
                let error_count = Arc::clone(&error_count);
                Box::pin(async move {
                    let trigger = match phase {
                        FailoverFencePhase::FailoverSwitch => {
                            matches!(event, pa_agent::types::AgentEvent::AgentEnd { .. })
                                && error_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                                    == 1
                        }
                        FailoverFencePhase::MessageEndRestore => matches!(
                            event,
                            pa_agent::types::AgentEvent::MessageEnd {
                                message: pa_agent::types::AgentMessage::Standard(
                                    pa_agent::types::Message::Assistant(ref assistant),
                                ),
                            } if !matches!(
                                assistant.stop_reason,
                                pa_agent::types::StopReason::Error
                                    | pa_agent::types::StopReason::Aborted
                            )
                        ),
                        FailoverFencePhase::SettleRestore => {
                            matches!(event, pa_agent::types::AgentEvent::AgentEnd { .. })
                                && error_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                                    == 3
                        }
                    };
                    if trigger {
                        if let Some(tx) = gate_tx.lock().unwrap().take() {
                            let _ = tx.send(());
                        }
                        if let Some(rx) = gate_rx.lock().await.take() {
                            let _ = rx.await;
                        }
                    }
                    Ok(())
                })
            })
            .await
    });

    let backup_response = match phase {
        FailoverFencePhase::FailoverSwitch | FailoverFencePhase::MessageEndRestore => {
            MockProviderResponse::Ok
        }
        FailoverFencePhase::SettleRestore => MockProviderResponse::ServerError,
    };
    let expected_mid_provider = match phase {
        FailoverFencePhase::FailoverSwitch => "fence-backup",
        FailoverFencePhase::MessageEndRestore | FailoverFencePhase::SettleRestore => {
            "fence-primary"
        }
    };
    let stop_servers = Arc::new(std::sync::atomic::AtomicBool::new(false));
    std::thread::scope(|scope| {
        let _stop_guard = StopOnDrop(Arc::clone(&stop_servers));
        let p_stop = Arc::clone(&stop_servers);
        let p_thread = scope.spawn(move || {
            serve_mock_provider(&primary, MockProviderResponse::ServerError, &p_stop);
        });
        let b_stop = Arc::clone(&stop_servers);
        let b_thread = scope.spawn(move || serve_mock_provider(&backup, backup_response, &b_stop));
        let u_stop = Arc::clone(&stop_servers);
        let u_thread = scope.spawn(move || {
            serve_mock_provider(&user_choice, MockProviderResponse::Ok, &u_stop);
        });

        let running = Arc::clone(&engine);
        let turn = scope.spawn(move || {
            let mut events = Vec::new();
            admit(
                &running,
                "exercise reload_lock fence across failover writes".to_string(),
                &mut events,
            );
            events
        });

        let switch_thread = {
            gate_hit_rx
                .recv_timeout(DEADLINE)
                .expect("failover gate must fire");
            let persistence = core.session.shared_persistence();
            let persist_guard = engine.runtime.block_on(persistence.lock());
            let _ = gate_release_tx.send(());
            let deadline = Instant::now() + DEADLINE;
            while core.turn_boundary.bound().unwrap().model_info.provider != expected_mid_provider {
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for failover transition to rebind facts to {expected_mid_provider}"
                );
                std::thread::sleep(Duration::from_millis(2));
            }
            let fence_held = engine.reload_lock.try_lock().is_err();
            let switch_engine = Arc::clone(&engine);
            let handle = scope.spawn(move || {
                assert!(
                    switch_engine.switch_model(EngineModelSelection {
                        provider: Some("user-choice".to_string()),
                        model: Some("mock-2".to_string()),
                        api_key: None,
                        thinking: None,
                    }),
                    "concurrent mid-turn switch_model must succeed"
                );
            });
            drop(persist_guard);
            (handle, fence_held)
        };

        let (switch_thread, fence_held) = switch_thread;
        switch_thread.join().unwrap();
        let _events = turn.join().unwrap();
        assert!(
            fence_held,
            "failover transition must keep reload_lock held across agent/facts/persistence writes"
        );
        stop_servers.store(true, std::sync::atomic::Ordering::SeqCst);
        p_thread.join().unwrap();
        b_thread.join().unwrap();
        u_thread.join().unwrap();
    });

    assert_eq!(engine.session_model().unwrap().provider, "user-choice");
    assert_eq!(engine.session_model().unwrap().id, "mock-2");
    let target = engine
        .provider_target
        .read()
        .expect("provider target lock")
        .clone()
        .expect("provider target");
    assert_eq!(
        (target.model.provider.as_str(), target.model.id.as_str()),
        ("user-choice", "mock-2")
    );
    let bound = core.turn_boundary.bound().unwrap();
    assert_eq!(
        (
            bound.model_info.provider.as_str(),
            bound.model_info.id.as_str()
        ),
        ("user-choice", "mock-2")
    );
    let agent_model = engine.runtime.block_on(async { agent.state().await.model });
    assert_eq!(
        (agent_model.provider.as_str(), agent_model.id.as_str()),
        ("user-choice", "mock-2")
    );
    let last_model_change = engine.runtime.block_on(async {
        core.session
            .shared_persistence()
            .lock()
            .await
            .get_entries()
            .into_iter()
            .rev()
            .find_map(|entry| {
                if let pa_types::session::FileEntry::ModelChange { payload, .. } = entry {
                    Some((payload.provider, payload.model_id))
                } else {
                    None
                }
            })
    });
    assert_eq!(
        last_model_change,
        Some(("user-choice".to_string(), "mock-2".to_string())),
        "in-memory persistence must end on the user's selected model"
    );

    // Verify `switch_model` itself keeps `reload_lock` held across its session
    // model and facts updates rather than releasing it after bumping generation.
    if matches!(phase, FailoverFencePhase::FailoverSwitch) {
        let before_gen = engine
            .model_switch_generation
            .load(std::sync::atomic::Ordering::SeqCst);
        std::thread::scope(|scope| {
            let session_guard = engine.session.blocking_lock();
            let switch_engine = Arc::clone(&engine);
            let handle = scope.spawn(move || {
                assert!(switch_engine.switch_model(EngineModelSelection {
                    provider: Some("fence-primary".to_string()),
                    model: Some("mock-1".to_string()),
                    api_key: None,
                    thinking: None,
                }));
            });
            let deadline = Instant::now() + DEADLINE;
            while engine
                .model_switch_generation
                .load(std::sync::atomic::Ordering::SeqCst)
                == before_gen
            {
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for switch_model to bump model_switch_generation"
                );
                std::thread::sleep(Duration::from_millis(2));
            }
            let fence_held = engine.reload_lock.try_lock().is_err();
            drop(session_guard);
            handle.join().unwrap();
            assert!(
                fence_held,
                "switch_model must keep reload_lock held until session model and facts writes finish"
            );
        });
    }
}

#[test]
fn failover_switch_and_restore_serialize_with_mid_turn_switch_model_under_reload_lock() {
    assert_failover_transition_fenced(FailoverFencePhase::FailoverSwitch);
    assert_failover_transition_fenced(FailoverFencePhase::MessageEndRestore);
    assert_failover_transition_fenced(FailoverFencePhase::SettleRestore);
}
