use super::*;
use serde_json::json;
use std::sync::Arc;

fn worker_config(dir: &std::path::Path) -> crate::worker::WorkerConfig {
    crate::worker::WorkerConfig {
        socket_path: dir.join("worker.sock"),
        supervisor_socket_path: std::path::PathBuf::new(),
        token: "token".to_string(),
        worker_instance_id: String::new(),
        active_session_id: "switch-session".to_string(),
        agent_dir: dir.join("agent"),
        recovery_journal_path: dir.join("recovery.jsonl"),
        telemetry_disabled: None,
        script: Some(json!({ "responses": ["ack"] })),
    }
}

async fn created_worker() -> Arc<Worker> {
    let dir = std::env::temp_dir().join(format!("pa-worker-sw-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let worker = Arc::new(Worker::new(worker_config(&dir), None));
    let created = worker
        .dispatch("create", &json!({ "noSession": true, "cwd": dir }))
        .await;
    assert!(created.success, "create failed: {created:?}");
    worker
}

/// The connection state carries the settings-seeded defaults: service tier "default"
/// (not "auto"), steering "all" (queued steers co-deliver as ONE turn),
/// follow-up "one-at-a-time".
#[tokio::test]
async fn connection_state_seeds_the_settings_switches() {
    let worker = created_worker().await;
    let response = worker
        .dispatch(
            "get_connection_state",
            &json!({ "activeSessionId": "switch-session" }),
        )
        .await;
    let data = response.data.expect("data");
    assert_eq!(data["serviceTier"], json!("default"));
    assert_eq!(
        data["steeringMode"],
        json!("all"),
        "the product default batches the parked steering prefix"
    );
    assert_eq!(
        data["followUpMode"],
        json!("one-at-a-time"),
        "the follow-up default keeps the TS one-per-turn behavior"
    );
}

/// One provider with `count` mock models, all auth-configured.
fn models_fixture(dir: &std::path::Path, count: usize) {
    std::fs::create_dir_all(dir.join("agent")).expect("agent dir");
    let models: Vec<Value> = (1..=count)
        .map(|index| {
            json!({
                "id": format!("mock-{index}"), "name": format!("Mock {index}"),
                "api": "openai-completions", "baseUrl": "http://127.0.0.1:9/v1",
                "contextWindow": 128_000, "maxTokens": 4096, "reasoning": true,
            })
        })
        .collect();
    std::fs::write(
        dir.join("agent").join("models.json"),
        json!({
            "providers": {
                "prime-inference": {
                    "api": "openai-completions",
                    "baseUrl": "http://127.0.0.1:9/v1",
                    "apiKey": "sk-test",
                    "models": models,
                }
            }
        })
        .to_string(),
    )
    .expect("write models.json");
}

#[tokio::test]
async fn cycle_model_on_a_non_switching_engine_fails_like_set_model() {
    let dir = std::env::temp_dir().join(format!("pa-worker-cm2-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    models_fixture(&dir, 2);
    let worker = Arc::new(Worker::new(worker_config(&dir), None));
    let created = worker
        .dispatch("create", &json!({ "noSession": true, "cwd": dir }))
        .await;
    assert!(created.success);
    let response = worker
        .dispatch(
            "cycle_model",
            &json!({ "activeSessionId": "switch-session" }),
        )
        .await;
    assert!(!response.success);
    assert_eq!(response.command, "cycle_model");
    assert_eq!(
        response.error.as_deref(),
        Some("This session does not support model switching")
    );
}

#[tokio::test]
async fn cycle_model_refuses_models_outside_the_allowlist() {
    let dir = std::env::temp_dir().join(format!("pa-worker-cm3-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    models_fixture(&dir, 2);
    std::fs::create_dir_all(dir.join("agent")).unwrap();
    std::fs::write(
        dir.join("agent").join("settings.json"),
        json!({ "allowedModels": ["no-such-provider/*"] }).to_string(),
    )
    .unwrap();
    let worker = Arc::new(Worker::new(worker_config(&dir), None));
    let created = worker
        .dispatch("create", &json!({ "noSession": true, "cwd": dir }))
        .await;
    assert!(created.success);
    let response = worker
        .dispatch(
            "cycle_model",
            &json!({ "activeSessionId": "switch-session" }),
        )
        .await;
    assert!(!response.success);
    assert_eq!(response.command, "cycle_model");
    let error = response.error.expect("refusal message");
    assert!(
        error.contains("blocked by the daemon model allowlist"),
        "{error}"
    );
    assert!(
        !error.contains("does not support model switching"),
        "{error}"
    );
}

#[tokio::test]
async fn cycle_thinking_level_without_reasoning_answers_null() {
    let worker = created_worker().await;
    let response = worker
        .dispatch(
            "cycle_thinking_level",
            &json!({ "activeSessionId": "switch-session" }),
        )
        .await;
    assert!(response.success);
    assert_eq!(response.data, Some(Value::Null));
}

/// The durable row keeps the REQUESTED tier while an unsupported request clamps to
/// `default` in the active state.
#[tokio::test]
async fn set_service_tier_records_the_durable_row() {
    let worker = created_worker().await;
    let tier_rows = |worker: &Worker| {
        worker
            .core
            .lock()
            .unwrap()
            .store
            .as_ref()
            .map(|store| {
                store
                    .entries()
                    .iter()
                    .filter(|entry| entry.type_ == "service_tier_change")
                    .map(|entry| entry.fields.clone())
                    .collect::<Vec<serde_json::Value>>()
            })
            .unwrap_or_default()
    };
    let baseline = tier_rows(&worker).len();
    let response = worker
        .dispatch(
            "set_service_tier",
            &json!({ "activeSessionId": "switch-session", "serviceTier": "priority" }),
        )
        .await;
    assert!(response.success, "failed: {response:?}");
    // The scripted engine reports no model: priority clamps to default
    // in the active state...
    let state = worker
        .dispatch(
            "get_connection_state",
            &json!({ "activeSessionId": "switch-session" }),
        )
        .await;
    assert_eq!(state.data.expect("data")["serviceTier"], json!("default"));
    // ...but the durable row keeps the requested tier, so resuming on
    // a capable model re-applies it.
    let rows = tier_rows(&worker);
    assert_eq!(rows.len(), baseline + 1, "one new preference row");
    assert_eq!(
        rows.last().and_then(|row| row.get("serviceTier")),
        Some(&json!("priority"))
    );
    let response = worker
        .dispatch(
            "set_service_tier",
            &json!({ "activeSessionId": "switch-session", "serviceTier": "priority" }),
        )
        .await;
    assert!(response.success);
    assert_eq!(tier_rows(&worker).len(), baseline + 1);
    let response = worker
        .dispatch(
            "set_service_tier",
            &json!({ "activeSessionId": "switch-session", "serviceTier": "flex" }),
        )
        .await;
    assert!(response.success, "failed: {response:?}");
    let rows = tier_rows(&worker);
    assert_eq!(rows.len(), baseline + 2);
    assert_eq!(
        rows.last().and_then(|row| row.get("serviceTier")),
        Some(&json!("flex"))
    );
    let response = worker
        .dispatch(
            "set_service_tier",
            &json!({ "activeSessionId": "switch-session" }),
        )
        .await;
    assert!(!response.success);
}

/// On the scripted engine (no model) the restored preference re-clamps the tier to `default`.
#[tokio::test]
async fn replacement_reseed_restores_the_tier_preference() {
    let worker = created_worker().await;
    worker.reseed_service_tier_for_replacement();
    let (preference, active) = {
        let core = worker.core.lock().unwrap();
        (core.service_tier, core.active_service_tier)
    };
    assert_eq!(preference, Some(ServiceTier::Default));
    assert_eq!(active, Some(ServiceTier::Default));
    {
        let mut core = worker.core.lock().unwrap();
        if let Some(store) = core.store.as_mut() {
            let _ =
                store.persist_entry("service_tier_change", json!({ "serviceTier": "priority" }));
        }
    }
    worker.reseed_service_tier_for_replacement();
    let (preference, active) = {
        let core = worker.core.lock().unwrap();
        (core.service_tier, core.active_service_tier)
    };
    assert_eq!(preference, Some(ServiceTier::Priority));
    assert_eq!(active, Some(ServiceTier::Default));
    let state = worker
        .dispatch(
            "get_connection_state",
            &json!({ "activeSessionId": "switch-session" }),
        )
        .await;
    assert_eq!(state.data.expect("data")["serviceTier"], json!("default"));
}

#[tokio::test]
async fn set_transport_persists_the_setting() {
    let dir = std::env::temp_dir().join(format!("pa-worker-tr-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(dir.join("agent")).unwrap();
    let worker = Arc::new(Worker::new(worker_config(&dir), None));
    let created = worker
        .dispatch("create", &json!({ "noSession": true, "cwd": dir }))
        .await;
    assert!(created.success);
    for (wire, expected) in [
        ("websocket", pa_core::settings::TransportSetting::WebSocket),
        (
            "websocket-cached",
            pa_core::settings::TransportSetting::WebSocketCached,
        ),
    ] {
        let response = worker
            .dispatch(
                "set_transport",
                &json!({ "activeSessionId": "switch-session", "transport": wire }),
            )
            .await;
        assert!(response.success, "failed: {response:?}");
        let settings = pa_core::settings::SettingsManager::create(&dir, dir.join("agent"));
        assert_eq!(settings.get_transport(), expected);
    }
    let response = worker
        .dispatch(
            "set_transport",
            &json!({ "activeSessionId": "switch-session", "transport": "teleport" }),
        )
        .await;
    assert!(!response.success);
}

#[tokio::test]
async fn queue_mode_switches_update_the_state() {
    let worker = created_worker().await;
    for (command, field) in [
        ("set_steering_mode", "steeringMode"),
        ("set_follow_up_mode", "followUpMode"),
    ] {
        let response = worker
            .dispatch(
                command,
                &json!({ "activeSessionId": "switch-session", "mode": "one-at-a-time" }),
            )
            .await;
        assert!(response.success, "{command} failed: {response:?}");
        let state = worker
            .dispatch(
                "get_connection_state",
                &json!({ "activeSessionId": "switch-session" }),
            )
            .await;
        assert_eq!(state.data.expect("data")[field], json!("one-at-a-time"));
        let response = worker
            .dispatch(
                command,
                &json!({ "activeSessionId": "switch-session", "mode": "bogus" }),
            )
            .await;
        assert!(!response.success);
        let response = worker
            .dispatch(
                command,
                &json!({ "activeSessionId": "switch-session", "mode": "all" }),
            )
            .await;
        assert!(response.success);
    }
}

#[tokio::test]
async fn set_auto_retry_persists_the_toggle() {
    let dir = std::env::temp_dir().join(format!("pa-worker-ar-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(dir.join("agent")).unwrap();
    let worker = Arc::new(Worker::new(worker_config(&dir), None));
    let created = worker
        .dispatch("create", &json!({ "noSession": true, "cwd": dir }))
        .await;
    assert!(created.success);
    let response = worker
        .dispatch(
            "set_auto_retry",
            &json!({ "activeSessionId": "switch-session", "enabled": false }),
        )
        .await;
    assert!(response.success, "failed: {response:?}");
    let settings = pa_core::settings::SettingsManager::create(&dir, dir.join("agent"));
    let policy = settings.get_provider_retry_policy();
    assert!(!policy.enabled);
}

#[tokio::test]
async fn set_auto_compaction_persists_the_toggle() {
    let dir = std::env::temp_dir().join(format!("pa-worker-ac-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(dir.join("agent")).unwrap();
    let worker = Arc::new(Worker::new(worker_config(&dir), None));
    let created = worker
        .dispatch("create", &json!({ "noSession": true, "cwd": dir }))
        .await;
    assert!(created.success);
    let state = worker
        .dispatch(
            "get_connection_state",
            &json!({ "activeSessionId": "switch-session" }),
        )
        .await;
    // TS default: auto-compaction is on until the user opts out.
    assert_eq!(
        state.data.expect("data")["autoCompactionEnabled"],
        json!(true)
    );
    let response = worker
        .dispatch(
            "set_auto_compaction",
            &json!({ "activeSessionId": "switch-session", "enabled": false }),
        )
        .await;
    assert!(response.success, "failed: {response:?}");
    let state = worker
        .dispatch(
            "get_connection_state",
            &json!({ "activeSessionId": "switch-session" }),
        )
        .await;
    assert_eq!(
        state.data.expect("data")["autoCompactionEnabled"],
        json!(false)
    );
    let settings = pa_core::settings::SettingsManager::create(&dir, dir.join("agent"));
    assert!(!settings.get_compaction_enabled());
    // A restarted session re-seeds the flag from the persisted setting.
    let worker = Arc::new(Worker::new(worker_config(&dir), None));
    let created = worker
        .dispatch("create", &json!({ "noSession": true, "cwd": dir }))
        .await;
    assert!(created.success);
    let state = worker
        .dispatch(
            "get_connection_state",
            &json!({ "activeSessionId": "switch-session" }),
        )
        .await;
    assert_eq!(
        state.data.expect("data")["autoCompactionEnabled"],
        json!(false)
    );
}

/// The threshold `compaction_start` events since the last drain.
fn threshold_compaction_starts(
    subscription: &mut tokio::sync::broadcast::Receiver<Arc<crate::worker::OutboundFrame>>,
) -> usize {
    let mut count = 0;
    while let Ok(frame) = subscription.try_recv() {
        if frame.outbound_type != "session_event" {
            continue;
        }
        let outbound: Value = serde_json::from_slice(&frame.payload).unwrap_or_default();
        if outbound["event"]["type"] == "compaction_start"
            && outbound["event"]["reason"] == "threshold"
        {
            count += 1;
        }
    }
    count
}

/// The toggle reaches an already-built session: the threshold arm follows
/// it at the next turn boundary in both directions. The reserve leaves a
/// threshold of 1616 tokens on the faux model (128k window, 16k output
/// budget), below any real turn, so every turn is due while the toggle is on.
#[allow(clippy::await_holding_lock)] // the faux registry is process-global: the guard must span the async flow
#[tokio::test]
async fn set_auto_compaction_reaches_the_built_session() {
    let _faux = crate::agent_engine::tests::FAUX_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = tempfile::TempDir::new().unwrap();
    std::fs::create_dir_all(dir.path().join("agent")).unwrap();
    std::fs::write(
            dir.path().join("agent").join("settings.json"),
            json!({ "compaction": { "enabled": false, "reserveTokens": 110_000, "keepRecentTokens": 10 } })
                .to_string(),
        )
        .unwrap();
    let mut config = worker_config(dir.path());
    config.script = Some(json!({
        "engine": "faux",
        "responses": vec!["reply"; 8],
    }));
    let worker = Arc::new(Worker::new(config, None));
    let created = worker
        .dispatch("create", &json!({ "noSession": true, "cwd": dir.path() }))
        .await;
    assert!(created.success, "create failed: {created:?}");
    let mut subscription = worker.events.subscribe();
    for (enabled, message, compacts) in [
        (None, "first", false),
        (Some(true), "second", true),
        (Some(false), "third", false),
    ] {
        if let Some(enabled) = enabled {
            let toggled = worker
                .dispatch(
                    "set_auto_compaction",
                    &json!({ "activeSessionId": "switch-session", "enabled": enabled }),
                )
                .await;
            assert!(toggled.success, "toggle failed: {toggled:?}");
        }
        let turn = worker
            .dispatch(
                "prompt_and_wait",
                &json!({ "activeSessionId": "switch-session", "message": message }),
            )
            .await;
        assert!(turn.success, "the {message} turn failed: {turn:?}");
        assert_eq!(
            threshold_compaction_starts(&mut subscription) > 0,
            compacts,
            "the {message} turn's threshold compaction (toggle {enabled:?})"
        );
    }
}

#[tokio::test]
async fn set_auto_compaction_fails_without_flipping_on_a_failed_save() {
    let dir = std::env::temp_dir().join(format!("pa-worker-acf-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    // A file where the agent dir would be: the settings save cannot create agent/settings.json.
    std::fs::write(dir.join("agent"), b"not a directory").unwrap();
    let worker = Arc::new(Worker::new(worker_config(&dir), None));
    let created = worker
        .dispatch("create", &json!({ "noSession": true, "cwd": dir }))
        .await;
    assert!(created.success);
    let response = worker
        .dispatch(
            "set_auto_compaction",
            &json!({ "activeSessionId": "switch-session", "enabled": false }),
        )
        .await;
    assert!(!response.success, "must fail: {response:?}");
    let state = worker
        .dispatch(
            "get_connection_state",
            &json!({ "activeSessionId": "switch-session" }),
        )
        .await;
    assert_eq!(
        state.data.expect("data")["autoCompactionEnabled"],
        json!(true)
    );
}

#[tokio::test]
async fn abort_retry_answers_success() {
    let worker = created_worker().await;
    let response = worker
        .dispatch(
            "abort_retry",
            &json!({ "activeSessionId": "switch-session" }),
        )
        .await;
    assert!(response.success, "failed: {response:?}");
}
