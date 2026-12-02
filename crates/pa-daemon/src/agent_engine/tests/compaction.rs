//! The compaction tests (threshold/requested/manual compaction, telemetry, the
//! durable outcome rows, the /compact command).
use super::*;

/// The faux model's per-request output budget (maxTokens `16_384` under the
/// `32_000` request cap): threshold fixtures subtract it from the window
/// alongside the headroom (the combined input+output ceiling).
const FAUX_REQUEST_BUDGET: u64 = 16_384;

/// The automatic threshold compaction at the turn boundary. The faux
/// provider estimates usage from the serialized context, so the headroom
/// sits halfway between a baseline turn and the baseline plus the big prompt.
#[test]
fn threshold_crossing_auto_compacts_with_the_event_pair() {
    let (probe, _probe_dir) = faux_engine_with_settings(
        &serde_json::json!({ "responses": [{"text": "seed reply"}] }),
        1,
    );
    let mut probe_events: Vec<EngineEvent> = Vec::new();
    admit(&probe, "seed turn".to_string(), &mut probe_events);
    let baseline = probe_events
        .iter()
        .find_map(|event| match event {
            EngineEvent::AssistantMessage(message) => message["usage"]["totalTokens"].as_u64(),
            _ => None,
        })
        .expect("probe turn produced usage");
    assert!(
        baseline < 100_000,
        "the probe baseline is implausibly large: {baseline}"
    );
    drop(probe);

    // ~12k tokens of deterministic extra context on the crossing turn.
    let big_prompt = format!("seed turn {} crossing", "x".repeat(48_000));
    let big_tokens = (48_000 + "seed turn  crossing".len() as u64).div_ceil(4);
    // The headroom sits between the two turns' usage (the f14 battery
    // shape: reserveTokens so exactly the seeded crossing fires).
    let headroom = baseline + big_tokens / 2;
    let (engine, _engine_dir) = faux_engine_with_settings(
        &serde_json::json!({
            "responses": [
                {"text": "seed reply"},
                {"text": "crossing reply"},
                {"text": "the summary"},
            ],
        }),
        128_000u64
            .saturating_sub(FAUX_REQUEST_BUDGET + headroom)
            .max(1),
    );

    let mut events: Vec<EngineEvent> = Vec::new();
    admit(&engine, "seed turn".to_string(), &mut events);
    assert_eq!(
        assistant_texts(&events),
        vec!["seed reply".to_string()],
        "the seed turn answered"
    );
    assert!(
        !events.iter().any(|event| matches!(
            event,
            EngineEvent::CompactionStart { .. } | EngineEvent::Compaction { .. }
        )),
        "no compaction below the headroom"
    );
    admit(&engine, big_prompt, &mut events);
    let assistant_index = events
        .iter()
        .rposition(|event| matches!(event, EngineEvent::AssistantMessage(_)))
        .expect("assistant message emitted");
    let start_index = events
        .iter()
        .position(|event| {
            matches!(event, EngineEvent::CompactionStart { event } if event["reason"] == "threshold")
        })
        .expect("threshold compaction_start emitted");
    assert!(
        start_index > assistant_index,
        "the check fires at the settled turn boundary"
    );
    let EngineEvent::CompactionStart { event } = &events[start_index] else {
        unreachable!();
    };
    assert_eq!(
        event,
        &serde_json::json!({ "type": "compaction_start", "reason": "threshold" })
    );
    let compaction_index = events
        .iter()
        .position(|event| matches!(event, EngineEvent::Compaction { .. }))
        .expect("compaction_end emitted");
    let EngineEvent::Compaction { entry, event } = &events[compaction_index] else {
        unreachable!();
    };
    assert!(compaction_index > start_index);
    assert_eq!(event["reason"], "threshold");
    assert_eq!(event["result"]["summary"], "the summary");
    assert_eq!(
        event["result"]["details"],
        serde_json::json!({ "readFiles": [], "modifiedFiles": [] })
    );
    assert!(entry["firstKeptEntryId"].is_string());
    // Exactly one pair: the pre-turn check sees no built session, the
    // post-turn check fires once.
    let start_count = events
        .iter()
        .filter(|event| matches!(event, EngineEvent::CompactionStart { .. }))
        .count();
    let end_count = events
        .iter()
        .filter(|event| matches!(event, EngineEvent::Compaction { .. }))
        .count();
    assert_eq!((start_count, end_count), (1, 1));
}

/// The compaction summarizer stays on the session's provider when a
/// fresh resolution drifts mid-session (R8). The settings default changes
/// under the built session, so `resolve_model` lands on a dead provider —
/// but the threshold arm follows `session_model`.
#[test]
fn threshold_compaction_stays_on_the_session_provider_after_a_resolution_drift() {
    let dir = tempfile::TempDir::new().unwrap();
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    let script = json!({
        "responses": [
            {"text": "seed reply"},
            {"text": "crossing reply"},
            {"text": "the drifted summary"},
        ],
    });
    let parsed = pa_ai::faux::script::parse_faux_script(&script).expect("faux script parses");
    let registration = pa_ai::faux::script::register_faux_provider_from_script(&parsed);
    // The registry catalog: the faux model, and the drift model — an
    // openai-completions endpoint nothing serves, so a request fails.
    std::fs::write(
        agent_dir.join("models.json"),
        json!({
            "providers": {
                "faux": {
                    "api": registration.api,
                    "baseUrl": "http://localhost:0",
                    "apiKey": "sk-faux",
                    "models": [{
                        "id": "faux-1",
                        "name": "Faux Model",
                        "contextWindow": 128_000,
                        "maxTokens": 16384,
                    }],
                },
                "drift": {
                    "api": "openai-completions",
                    "baseUrl": "http://127.0.0.1:9",
                    "apiKey": "sk-drift",
                    "models": [{
                        "id": "drift-1",
                        "name": "Drift Model",
                        "contextWindow": 128_000,
                        "maxTokens": 16384,
                    }],
                },
            }
        })
        .to_string(),
    )
    .unwrap();
    let write_settings = |default_provider: &str, default_model: &str, reserve_tokens: u64| {
        std::fs::write(
            agent_dir.join("settings.json"),
            json!({
                "defaultProvider": default_provider,
                "defaultModel": default_model,
                "compaction": {
                    "enabled": true,
                    "reserveTokens": reserve_tokens,
                    "keepRecentTokens": 10,
                },
            })
            .to_string(),
        )
        .unwrap();
    };
    let new_engine = || {
        let engine = std::sync::Arc::new(
            AgentSessionEngine::new(AgentEngineConfig {
                cwd: dir.path().to_path_buf(),
                agent_dir: agent_dir.clone(),
                provider: None,
                model: None,
                api_key: None,
                thinking: None,
                session_dir: None,
                session_file: None,
                faux_script: None,
                supervisor_link: None,
                telemetry_disabled: None,
                cron_store: None,
                queued_steering_probe: None,
            })
            .unwrap(),
        );
        // The worker registers the engine's own arc: the live-auth
        // resolver upgrades it per provider call.
        engine.register_arc();
        engine
    };
    write_settings("faux", "faux-1", 1);
    let probe = new_engine();
    let mut probe_events: Vec<EngineEvent> = Vec::new();
    admit(&probe, "seed turn".to_string(), &mut probe_events);
    let baseline = probe_events
        .iter()
        .find_map(|event| match event {
            EngineEvent::AssistantMessage(message) => message["usage"]["totalTokens"].as_u64(),
            _ => None,
        })
        .expect("probe turn produced usage");
    assert!(baseline < 100_000, "implausible baseline: {baseline}");
    drop(probe);

    // The combined input+output ceiling sits between the two turns'
    // usage (the 16_384 output budget is part of it).
    let big_prompt = format!("seed turn {} crossing", "x".repeat(48_000));
    let big_tokens = (48_000 + "seed turn  crossing".len() as u64).div_ceil(4);
    let headroom = baseline + big_tokens / 2;
    let reserve = 128_000u64
        .saturating_sub(FAUX_REQUEST_BUDGET + headroom)
        .max(1);
    write_settings("faux", "faux-1", reserve);
    registration.set_responses(parsed.responses);
    let engine = new_engine();
    let mut events: Vec<EngineEvent> = Vec::new();
    admit(&engine, "seed turn".to_string(), &mut events);
    assert_eq!(assistant_texts(&events), vec!["seed reply".to_string()]);
    assert!(
        !events.iter().any(|event| matches!(
            event,
            EngineEvent::CompactionStart { .. } | EngineEvent::Compaction { .. }
        )),
        "no compaction below the threshold"
    );

    // The mid-session resolution drift: the settings default changes
    // under the built session; the live model stays.
    write_settings("drift", "drift-1", reserve);
    let drifted = engine.resolve_model().expect("the drift model resolves");
    assert_eq!(
        (drifted.provider.as_str(), drifted.id.as_str()),
        ("drift", "drift-1")
    );
    let session = engine.session_model().expect("the session model resolves");
    assert_eq!(
        (session.provider.as_str(), session.id.as_str()),
        ("faux", "faux-1")
    );

    // The threshold arm compacts on the session's provider: the
    // summarizer runs through the faux provider, never the drift model.
    let calls_before_crossing = registration.call_count();
    let mut crossing_events: Vec<EngineEvent> = Vec::new();
    admit(&engine, big_prompt, &mut crossing_events);
    let starts = crossing_events
        .iter()
        .filter(
            |event| matches!(event, EngineEvent::CompactionStart { event } if event["reason"] == "threshold"),
        )
        .count();
    let ends = crossing_events
        .iter()
        .filter(|event| matches!(event, EngineEvent::Compaction { .. }))
        .count();
    assert_eq!((starts, ends), (1, 1));
    let summary = crossing_events
        .iter()
        .find_map(|event| match event {
            EngineEvent::Compaction { event, .. } => {
                event["result"]["summary"].as_str().map(str::to_string)
            }
            _ => None,
        })
        .expect("the compaction end carries the summarizer's text");
    assert_eq!(summary, "the drifted summary");
    assert_eq!(
        registration.call_count(),
        calls_before_crossing + 2,
        "the crossing turn and the summarizer ran on the session provider"
    );
    assert_eq!(
        assistant_texts(&crossing_events),
        vec!["crossing reply".to_string()]
    );
    // The summarizer followed the live target's key too (the R8
    // seam's key arm): every request carried the faux key.
    let keys = registration.received_api_keys();
    assert_eq!(keys.len() as u64, registration.call_count());
    assert!(
        keys.iter().all(|key| key.as_deref() == Some("sk-faux")),
        "every call followed the live target's key"
    );
    assert!(matches!(
        crossing_events.last(),
        Some(EngineEvent::Done(Ok(())))
    ));
}

#[test]
fn retire_clears_the_provider_target_for_the_replacement_build() {
    let dir = tempfile::TempDir::new().unwrap();
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    let script = json!({ "responses": [{"text": "seed reply"}] });
    let parsed = pa_ai::faux::script::parse_faux_script(&script).expect("faux script parses");
    let registration = pa_ai::faux::script::register_faux_provider_from_script(&parsed);
    std::fs::write(
        agent_dir.join("models.json"),
        json!({
            "providers": {
                "faux": {
                    "api": registration.api, "baseUrl": "http://localhost:0", "apiKey": "sk-faux",
                    "models": [{
                        "id": "faux-1", "name": "Faux Model",
                        "contextWindow": 128_000, "maxTokens": 16384,
                    }],
                },
                "drift": {
                    "api": registration.api, "baseUrl": "http://localhost:0", "apiKey": "sk-drift",
                    "models": [{
                        "id": "drift-1", "name": "Drift Model",
                        "contextWindow": 128_000, "maxTokens": 16384,
                    }],
                },
            }
        })
        .to_string(),
    )
    .unwrap();
    let write_settings = |default_provider: &str, default_model: &str| {
        std::fs::write(
            agent_dir.join("settings.json"),
            json!({
                "defaultProvider": default_provider,
                "defaultModel": default_model,
            })
            .to_string(),
        )
        .unwrap();
    };
    let new_engine = || {
        let engine = std::sync::Arc::new(
            AgentSessionEngine::new(AgentEngineConfig {
                cwd: dir.path().to_path_buf(),
                agent_dir: agent_dir.clone(),
                provider: None,
                model: None,
                api_key: None,
                thinking: None,
                session_dir: None,
                session_file: None,
                faux_script: None,
                supervisor_link: None,
                telemetry_disabled: None,
                cron_store: None,
                queued_steering_probe: None,
            })
            .unwrap(),
        );
        // The worker registers the engine's own arc: the live-auth
        // resolver upgrades it per provider call.
        engine.register_arc();
        engine
    };
    write_settings("faux", "faux-1");
    let engine = new_engine();
    let mut events: Vec<EngineEvent> = Vec::new();
    admit(&engine, "seed turn".to_string(), &mut events);
    let model = engine.session_model().expect("the session model resolves");
    assert_eq!(
        (model.provider.as_str(), model.id.as_str()),
        ("faux", "faux-1")
    );

    write_settings("drift", "drift-1");
    engine
        .runtime
        .block_on(async { engine.retire_session_runtime().await });
    assert!(engine
        .runtime
        .block_on(async { engine.session.lock().await.is_none() }));

    let model = engine
        .session_model()
        .expect("the replacement model resolves");
    assert_eq!(
        (model.provider.as_str(), model.id.as_str()),
        ("drift", "drift-1"),
        "the retired session's provider target must not outlive it"
    );
}

/// End the session telemetry (flushing every queued event) and read
/// one named event's properties from the transparency mirror.
fn mirror_telemetry_properties(
    engine: &AgentSessionEngine,
    dir: &std::path::Path,
    name: &str,
) -> Vec<Value> {
    {
        let guard = engine.session.blocking_lock();
        let telemetry = guard
            .as_ref()
            .and_then(|core| core.telemetry.as_ref())
            .expect("the faux engine has telemetry installed");
        engine
            .runtime
            .block_on(async { telemetry.end().await })
            .expect("telemetry end flushes");
    }
    let mirror = std::fs::read_to_string(dir.join("agent").join("telemetry.jsonl"))
        .expect("the telemetry mirror exists");
    mirror
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|event| event["name"] == name)
        .map(|event| event["properties"].clone())
        .collect()
}

#[test]
#[cfg_attr(
    not(debug_assertions),
    ignore = "release builds send to the real endpoint"
)]
fn threshold_compaction_counts_into_the_run_telemetry() {
    let _telemetry = super::telemetry_opt_in();
    let (probe, _probe_dir) = faux_engine_with_settings(
        &serde_json::json!({ "responses": [{"text": "seed reply"}] }),
        1,
    );
    let mut probe_events: Vec<EngineEvent> = Vec::new();
    admit(&probe, "seed turn".to_string(), &mut probe_events);
    let baseline = probe_events
        .iter()
        .find_map(|event| match event {
            EngineEvent::AssistantMessage(message) => message["usage"]["totalTokens"].as_u64(),
            _ => None,
        })
        .expect("probe turn produced usage");
    drop(probe);

    let big_prompt = format!("seed turn {} crossing", "x".repeat(48_000));
    let big_tokens = (48_000 + "seed turn  crossing".len() as u64).div_ceil(4);
    let headroom = baseline + big_tokens / 2;
    let (engine, dir) = faux_engine_with_settings(
        &serde_json::json!({
            "responses": [
                {"text": "seed reply"},
                {"text": "crossing reply"},
                {"text": "the summary"},
            ],
        }),
        128_000u64
            .saturating_sub(FAUX_REQUEST_BUDGET + headroom)
            .max(1),
    );
    let mut events: Vec<EngineEvent> = Vec::new();
    admit(&engine, "seed turn".to_string(), &mut events);
    admit(&engine, big_prompt, &mut events);
    assert!(
        events
            .iter()
            .any(|event| matches!(event, EngineEvent::Compaction { .. })),
        "the crossing turn compacted"
    );
    let runs = mirror_telemetry_properties(&engine, dir.path(), "agent run completed");
    assert_eq!(runs.len(), 2, "one run per admitted prompt");
    assert_eq!(runs[0]["compaction_count"], serde_json::json!(0));
    assert_eq!(
        runs[1]["compaction_count"],
        serde_json::json!(1),
        "the threshold compaction counted into the open run"
    );
    let ended = mirror_telemetry_properties(&engine, dir.path(), "agent session ended");
    assert_eq!(ended.len(), 1);
    assert_eq!(ended[0]["compaction_count"], serde_json::json!(1));
}

#[test]
#[cfg_attr(
    not(debug_assertions),
    ignore = "release builds send to the real endpoint"
)]
fn requested_compaction_counts_into_the_run_telemetry() {
    let _telemetry = super::telemetry_opt_in();
    // A tiny reserve keeps the threshold arm silent (TS reserve 1 means
    // the context must nearly fill the window).
    let (engine, dir) = faux_engine_with_settings(
        &serde_json::json!({
            "responses": [
                {"text": "seed reply"},
                {"text": "second reply"},
                {"text": "the summary"},
            ]
        }),
        1,
    );
    let mut events: Vec<EngineEvent> = Vec::new();
    admit(
        &engine,
        format!("turn one {}", "x".repeat(48_000)),
        &mut events,
    );
    {
        let guard = engine.session.blocking_lock();
        let core = guard.as_deref().expect("session built");
        engine
            .runtime
            .block_on(async { core.turn_boundary.schedule_compaction(None).await });
    }
    // The second turn carries enough tokens that the keep-recent cut
    // leaves the first turn summarizable (a tiny prompt cuts past it
    // and the compaction skips as too short).
    admit(
        &engine,
        format!("turn two {}", "x".repeat(2_000)),
        &mut events,
    );
    assert!(
        events.iter().any(|event| matches!(
            event,
            EngineEvent::Compaction { event, .. } if event["reason"] == "requested"
        )),
        "the requested compaction ran"
    );
    let runs = mirror_telemetry_properties(&engine, dir.path(), "agent run completed");
    assert_eq!(runs.len(), 2, "one run per admitted prompt");
    assert_eq!(runs[0]["compaction_count"], serde_json::json!(0));
    assert_eq!(
        runs[1]["compaction_count"],
        serde_json::json!(1),
        "the requested compaction counted into the open run"
    );
    let ended = mirror_telemetry_properties(&engine, dir.path(), "agent session ended");
    assert_eq!(ended[0]["compaction_count"], serde_json::json!(1));
}

#[test]
#[cfg_attr(
    not(debug_assertions),
    ignore = "release builds send to the real endpoint"
)]
fn manual_wire_compaction_counts_into_the_run_telemetry() {
    let _telemetry = super::telemetry_opt_in();
    let (engine, dir) = faux_engine_with_settings(
        &serde_json::json!({
            "responses": [
                {"text": "seed reply"},
                {"text": "second reply"},
                {"text": "the summary"},
            ]
        }),
        1,
    );
    let mut events: Vec<EngineEvent> = Vec::new();
    admit(
        &engine,
        format!("turn one {}", "x".repeat(48_000)),
        &mut events,
    );
    admit(
        &engine,
        format!("turn two {}", "x".repeat(2_000)),
        &mut events,
    );
    let controller = std::sync::Arc::new(pa_agent::abort::AbortController::new());
    let signal = controller.signal();
    let outcome = engine.run_compaction(
        crate::engine::CompactionRequest {
            custom_instructions: None,
        },
        &signal,
    );
    assert!(
        matches!(outcome, crate::engine::CompactionOutcome::Compacted { .. }),
        "the manual compaction ran"
    );
    let runs = mirror_telemetry_properties(&engine, dir.path(), "agent run completed");
    assert_eq!(runs.len(), 2, "one run per admitted prompt");
    assert_eq!(runs[0]["compaction_count"], serde_json::json!(0));
    assert_eq!(
        runs[1]["compaction_count"],
        serde_json::json!(1),
        "the manual wire compaction counted into the open run"
    );
    let ended = mirror_telemetry_properties(&engine, dir.path(), "agent session ended");
    assert_eq!(ended[0]["compaction_count"], serde_json::json!(1));
}

/// The `compaction_outcome` rows an unsuccessful auto-compaction
/// records, with the indices of the disclosure pair and the end event
/// (TS `_endCompactionUnsuccessfully`).
fn outcome_row_and_end_event(
    events: &[EngineEvent],
    expected_reason: &str,
    expected_outcome: &str,
    expected_message: &str,
    expected_severity: &str,
) -> (usize, Value) {
    let row_index = events
        .iter()
        .position(|event| {
            matches!(event, EngineEvent::CustomMessage(row) if row["customType"] == "compaction_outcome")
        })
        .expect("the outcome row was broadcast as a custom message");
    let row = match &events[row_index] {
        EngineEvent::CustomMessage(row) => row.clone(),
        _ => unreachable!("matched above"),
    };
    assert_eq!(row["role"], "custom", "the row is a custom message");
    assert_eq!(row["customType"], "compaction_outcome");
    assert_eq!(row["content"], serde_json::json!(expected_message));
    assert_eq!(row["display"], serde_json::json!(true));
    assert_eq!(
        row["details"],
        serde_json::json!({
            "reason": expected_reason,
            "outcome": expected_outcome,
        })
    );
    let end_index = events[row_index + 1..]
        .iter()
        .position(|event| {
            matches!(event, EngineEvent::Compaction { event, .. } if event["type"] == "compaction_end")
        })
        .map(|offset| offset + row_index + 1)
        .expect("the settled compaction_end follows the row");
    let event = match &events[end_index] {
        EngineEvent::Compaction { event, .. } => event.clone(),
        _ => unreachable!("matched above"),
    };
    assert_eq!(event["reason"], serde_json::json!(expected_reason));
    assert_eq!(event["errorMessage"], serde_json::json!(expected_message));
    assert_eq!(event["errorSeverity"], serde_json::json!(expected_severity));
    assert_eq!(event["aborted"], serde_json::json!(false));
    assert_eq!(event["willRetry"], serde_json::json!(false));
    assert!(
        event.get("result").is_none(),
        "no result on an unsuccessful compaction"
    );
    (row_index, event)
}

#[test]
fn threshold_skip_records_the_durable_outcome_row() {
    let (probe, _probe_dir) = faux_engine_with_settings(
        &serde_json::json!({ "responses": [{"text": "seed reply"}] }),
        1,
    );
    let mut probe_events: Vec<EngineEvent> = Vec::new();
    admit(&probe, "seed turn".to_string(), &mut probe_events);
    let baseline = probe_events
        .iter()
        .find_map(|event| match event {
            EngineEvent::AssistantMessage(message) => message["usage"]["totalTokens"].as_u64(),
            _ => None,
        })
        .expect("probe turn produced usage");
    drop(probe);

    // One big crossing turn whose only summarizable history is itself:
    // the threshold fires, and the compaction skips (too short).
    let big_prompt = format!("seed turn {} crossing", "x".repeat(48_000));
    let big_tokens = (48_000 + "seed turn  crossing".len() as u64).div_ceil(4);
    let headroom = baseline + big_tokens / 2;
    let (engine, _engine_dir) = faux_engine_with_settings(
        &serde_json::json!({ "responses": [{"text": "crossing reply"}] }),
        128_000u64
            .saturating_sub(FAUX_REQUEST_BUDGET + headroom)
            .max(1),
    );
    let mut events: Vec<EngineEvent> = Vec::new();
    admit(&engine, big_prompt, &mut events);
    assert_eq!(
        assistant_texts(&events),
        vec!["crossing reply".to_string()],
        "the crossing turn answered"
    );
    let skip_message =
        "Auto-compaction skipped: Session is too short to compact — try again once it grows";
    let (row_index, _) =
        outcome_row_and_end_event(&events, "threshold", "skipped", skip_message, "warning");
    let start_index = events
        .iter()
        .position(|event| {
            matches!(event, EngineEvent::CompactionStart { event } if event["reason"] == "threshold")
        })
        .expect("threshold compaction_start emitted");
    assert!(
        row_index > start_index,
        "the disclosure pair goes out after the start event"
    );
    assert!(outcome_row_in_entries(&engine));
    assert!(outcome_row_in_live_context(&engine));
    let guard = engine.session.blocking_lock();
    let core = guard.as_deref().expect("session built");
    let persistence = core.session.shared_persistence();
    let has_compaction_entry = engine.runtime.block_on(async {
        persistence
            .lock()
            .await
            .get_entries()
            .iter()
            .any(|entry| matches!(entry, pa_types::session::FileEntry::Compaction { .. }))
    });
    assert!(
        !has_compaction_entry,
        "a skipped compaction persists no compaction entry"
    );
}

#[test]
fn requested_compaction_skip_records_the_durable_outcome_row() {
    let dir = tempfile::TempDir::new().unwrap();
    let engine = AgentSessionEngine::new(AgentEngineConfig {
        cwd: dir.path().to_path_buf(),
        agent_dir: dir.path().join("agent"),
        provider: None,
        model: None,
        api_key: None,
        thinking: None,
        session_dir: None,
        session_file: None,
        faux_script: Some(
            serde_json::json!({ "responses": [{"text": "seed reply"}, {"text": "second reply"}] })
                .to_string(),
        ),
        supervisor_link: None,
        telemetry_disabled: None,
        cron_store: None,
        queued_steering_probe: None,
    })
    .unwrap();
    let engine = std::sync::Arc::new(engine);
    // The worker registers the engine's own arc: the live-auth resolver
    // upgrades it per provider call.
    engine.register_arc();
    let mut events: Vec<EngineEvent> = Vec::new();
    admit(&engine, "turn one".to_string(), &mut events);
    // Schedule a requested compaction (the `compact.run` write path):
    // the boundary consumes it after the next turn settles.
    {
        let guard = engine.session.blocking_lock();
        let core = guard.as_deref().expect("session built");
        engine
            .runtime
            .block_on(async { core.turn_boundary.schedule_compaction(None).await });
    }
    admit(&engine, "turn two".to_string(), &mut events);
    assert_eq!(
        assistant_texts(&events),
        vec!["seed reply".to_string(), "second reply".to_string()],
        "both turns answered"
    );
    outcome_row_and_end_event(
        &events,
        "requested",
        "skipped",
        "Requested compaction skipped: Session is too short to compact — try again once it grows",
        "warning",
    );
    assert!(outcome_row_in_entries(&engine));
    assert!(outcome_row_in_live_context(&engine));
}

#[test]
fn threshold_compaction_aborted_mid_run_records_the_cancelled_outcome() {
    let (probe, _probe_dir) = faux_engine_with_settings(
        &serde_json::json!({ "responses": [{"text": "seed reply"}] }),
        1,
    );
    let mut probe_events: Vec<EngineEvent> = Vec::new();
    admit(&probe, "seed turn".to_string(), &mut probe_events);
    let baseline = probe_events
        .iter()
        .find_map(|event| match event {
            EngineEvent::AssistantMessage(message) => message["usage"]["totalTokens"].as_u64(),
            _ => None,
        })
        .expect("probe turn produced usage");
    drop(probe);

    let big_prompt = format!("seed turn {} crossing", "x".repeat(48_000));
    let big_tokens = (48_000 + "seed turn  crossing".len() as u64).div_ceil(4);
    let headroom = baseline + big_tokens / 2;
    let (engine, _engine_dir) = faux_engine_with_settings(
        &serde_json::json!({
            "responses": [
                {"text": "seed reply"},
                {"text": "crossing reply"},
                // The summarizer held in flight: the abort lands while
                // the request is open.
                {"text": "the summary", "delayMs": 30_000},
            ],
        }),
        128_000u64
            .saturating_sub(FAUX_REQUEST_BUDGET + headroom)
            .max(1),
    );
    let engine = std::sync::Arc::new(engine);
    let mut seed_events: Vec<EngineEvent> = Vec::new();
    admit(&engine, "seed turn".to_string(), &mut seed_events);
    assert!(
        !seed_events
            .iter()
            .any(|event| matches!(event, EngineEvent::CompactionStart { .. })),
        "the seed turn stays below the headroom"
    );

    let events = admit_aborting_at_compaction_start(&engine, big_prompt);
    assert_cancelled_end_event(&events, "threshold", "Compaction cancelled");
    assert!(outcome_row_in_entries(&engine));
    assert!(outcome_row_in_live_context(&engine));
    assert!(
        !compaction_entry_in_entries(&engine),
        "the aborted threshold compaction never commits"
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event, EngineEvent::Done(Ok(())))),
        "the turn settles after the cancelled compaction"
    );
}

#[test]
fn requested_compaction_aborted_mid_run_records_the_cancelled_outcome() {
    // A tiny reserve keeps the threshold check silent while the
    // 10-token keep-recent budget leaves the turns summarizable.
    let (engine, _engine_dir) = faux_engine_with_settings(
        &serde_json::json!({
            "responses": [
                {"text": "seed reply"},
                {"text": "second reply"},
                            {"text": "the summary", "delayMs": 30_000},
            ],
        }),
        1_000,
    );
    let engine = std::sync::Arc::new(engine);
    let mut seed_events: Vec<EngineEvent> = Vec::new();
    admit(&engine, "turn one".to_string(), &mut seed_events);
    {
        let guard = engine.session.blocking_lock();
        let core = guard.as_deref().expect("session built");
        engine
            .runtime
            .block_on(async { core.turn_boundary.schedule_compaction(None).await });
    }

    // A padded second turn keeps the cut's kept tail over the
    // 10-token keep-recent budget, leaving the first turn summarizable.
    let padded_turn_two = format!("turn two {}", "y".repeat(400));
    let events = admit_aborting_at_compaction_start(&engine, padded_turn_two);
    let start_reason = events
        .iter()
        .find_map(|event| match event {
            EngineEvent::CompactionStart { event } => Some(event["reason"].clone()),
            _ => None,
        })
        .expect("the requested compaction_start event");
    assert_eq!(start_reason, serde_json::json!("requested"));
    assert_cancelled_end_event(&events, "requested", "Requested compaction cancelled");
    assert!(outcome_row_in_entries(&engine));
    assert!(outcome_row_in_live_context(&engine));
    assert!(
        !compaction_entry_in_entries(&engine),
        "the aborted requested compaction never commits"
    );
    {
        let guard = engine.session.blocking_lock();
        let core = guard.as_deref().expect("session built");
        assert!(!engine
            .runtime
            .block_on(async { core.turn_boundary.compaction_scheduled().await }));
    }
    assert!(
        events
            .iter()
            .any(|event| matches!(event, EngineEvent::Done(Ok(())))),
        "the turn settles after the cancelled compaction"
    );
}

#[test]
fn threshold_below_the_headroom_stays_silent() {
    let dir = tempfile::TempDir::new().unwrap();
    let engine = AgentSessionEngine::new(AgentEngineConfig {
        cwd: dir.path().to_path_buf(),
        agent_dir: dir.path().join("agent"),
        provider: None,
        model: None,
        api_key: None,
        thinking: None,
        session_dir: None,
        session_file: None,
        faux_script: Some(
            serde_json::json!({ "responses": [{"text": "plain reply"}] }).to_string(),
        ),
        supervisor_link: None,
        telemetry_disabled: None,
        cron_store: None,
        queued_steering_probe: None,
    })
    .unwrap();
    let engine = std::sync::Arc::new(engine);
    // The worker registers the engine's own arc: the live-auth resolver
    // upgrades it per provider call.
    engine.register_arc();
    let mut events: Vec<EngineEvent> = Vec::new();
    engine.run_prompt(
        0,
        PromptRequest {
            batch: Vec::new(),
            images: Vec::new(),
            message: "a small turn".to_string(),
            source: "user".to_string(),
            agent_message_id: None,
            custom_message: None,
        },
        &|| false,
        &mut |event| {
            events.push(event);
            true
        },
    );
    assert_eq!(assistant_texts(&events), vec!["plain reply".to_string()]);
    assert!(
        !events.iter().any(|event| matches!(
            event,
            EngineEvent::CompactionStart { .. } | EngineEvent::Compaction { .. }
        )),
        "no compaction events below the headroom"
    );
}

/// The wire events one `/compact` produced, in order.
#[cfg(test)]
fn compaction_events(events: &[EngineEvent]) -> Vec<serde_json::Value> {
    events
        .iter()
        .filter_map(|event| match event {
            EngineEvent::CompactionStart { event } | EngineEvent::Compaction { event, .. } => {
                Some(event.clone())
            }
            _ => None,
        })
        .collect()
}

#[test]
fn compact_session_command_emits_the_ts_event_pair_on_a_skip() {
    let (_engine, events) = run_prompts(
        &serde_json::json!({ "responses": ["unused"] }),
        &["/compact"],
    );
    // The echo row precedes the events (TS `_executeSelectedSessionCommand`
    // records it before the queue runs the command); a skip records no
    // result row.
    let rows = custom_rows(&events);
    assert_eq!(rows.len(), 1, "echo only, no result row: {rows:?}");
    assert_eq!(rows[0]["customType"], "session_slash_command");
    assert_eq!(rows[0]["content"], "/compact");
    let compaction = compaction_events(&events);
    assert_eq!(compaction.len(), 2, "start + end: {compaction:?}");
    assert_eq!(
        compaction[0],
        serde_json::json!({ "type": "compaction_start", "reason": "manual" })
    );
    assert_eq!(
        compaction[1],
        serde_json::json!({
            "type": "compaction_end",
            "reason": "manual",
            "aborted": false,
            "willRetry": false,
            "errorMessage": "Session is too short to compact \u{2014} try again once it grows",
            "errorSeverity": "warning",
        })
    );
    assert_eq!(events.last(), Some(&EngineEvent::Done(Ok(()))));
}

#[test]
fn compact_session_command_emits_the_result_on_success() {
    // Two big turns (~12k tokens each) push the history past the
    // keep-recent budget. The crossing rides the second turn's USER
    // message — a cut inside a turn would make TWO summarizer wire
    // calls (TS parity), which this single-summary script does not serve.
    let filler = "history ".repeat(6_000); // ~48k chars = ~12k tokens each
    let big_second = format!("second {}", "padded ".repeat(6_000)); // ~10.5k tokens
    let (_engine, events) = run_prompts(
        &serde_json::json!({
            "responses": [
                { "text": filler },
                { "text": filler },
                { "text": "## Summary\nthe session story" },
            ]
        }),
        &["first", &big_second, "/compact focus on the goal"],
    );
    let compaction = compaction_events(&events);
    assert_eq!(compaction.len(), 2, "{compaction:?}");
    assert_eq!(
        compaction[0],
        serde_json::json!({
            "type": "compaction_start",
            "reason": "manual",
            "customInstructions": "focus on the goal",
        })
    );
    let end = &compaction[1];
    assert_eq!(end["type"], "compaction_end");
    assert_eq!(end["reason"], "manual");
    assert_eq!(end["aborted"], false);
    assert_eq!(end["customInstructions"], "focus on the goal");
    let result = end["result"].as_object().expect("the result payload");
    assert_eq!(result["summary"], "## Summary\nthe session story");
    assert!(result["tokensBefore"].as_u64().unwrap_or_default() > 0);
    // The TS dataKeys on the wire result (the live golden,
    // `tests/goldens/compaction-live-ts.json`): summary, firstKeptEntryId,
    // tokensBefore, details — the file-op lists verbatim from the durable
    // entry, and the summarizer usage never rides the wire.
    let mut result_keys: Vec<&str> = result.keys().map(String::as_str).collect();
    result_keys.sort_unstable();
    assert_eq!(
        result_keys,
        ["details", "firstKeptEntryId", "summary", "tokensBefore"],
        "CompactionResult key set"
    );
    assert_eq!(
        result["details"],
        serde_json::json!({ "readFiles": [], "modifiedFiles": [] })
    );
    assert!(result.get("usage").is_none());
    // The durable rows stay minimal (TS's queued `/compact` catch arm
    // records no result row): the echo row is the only custom row —
    // except the kernel-dependent `ipython_state` notice, scoped out of
    // this assertion.
    let rows: Vec<_> = custom_rows(&events)
        .into_iter()
        .filter(|row| row["customType"] != "ipython_state")
        .collect();
    assert_eq!(rows.len(), 1, "the /compact echo only: {rows:?}");
    assert_eq!(rows[0]["customType"], "session_slash_command");
}

#[test]
fn threshold_crossing_inside_one_run_compacts_before_the_next_model_turn() {
    let (engine, _dir) = faux_engine_with_settings(
        &json!({
            "responses": [
                {"text":"seed reply"},
                {"content":[{"type":"text","text":"x".repeat(80_000)}, {"type":"toolCall","id":"synthetic-call","name":"synthetic_missing_tool","arguments":{}}]},
                {"text":"history summary"},
                {"text":"prefix summary"},
                {"text":"task finished"}
            ]
        }),
        128_000 - FAUX_REQUEST_BUDGET - 20_000,
    );
    let mut events = Vec::new();
    admit(&engine, "seed".into(), &mut events);
    events.clear();
    admit(&engine, "continue task".into(), &mut events);
    let compaction = events
        .iter()
        .position(|event| matches!(event, EngineEvent::CompactionStart { .. }))
        .expect("threshold crossed inside run");
    let assistants: Vec<_> = events
        .iter()
        .enumerate()
        .filter_map(|(index, event)| {
            matches!(event, EngineEvent::AssistantMessage(_)).then_some(index)
        })
        .collect();
    assert_eq!(assistants.len(), 2, "one tool turn and one final turn");
    assert!(
        assistants[0] < compaction && compaction < assistants[1],
        "compaction must precede the next ordinary model call"
    );
    assert_eq!(
        assistant_texts(&events).last().map(String::as_str),
        Some("task finished")
    );
}

#[test]
fn failed_mid_run_compaction_resumes_without_retrying_each_tool_round() {
    let tool_turn = json!({"content":[{"type":"text","text":"x".repeat(80_000)}, {"type":"toolCall","id":"synthetic-call","name":"synthetic_missing_tool","arguments":{}}]});
    let (engine, _dir) = faux_engine_with_settings(
        &json!({
            "responses": [
                {"text":"seed reply"}, tool_turn,
                {"text":"", "stopReason":"error", "errorMessage":"synthetic summary failure"},
                {"text":"prefix summary"}, tool_turn,
                {"text":"task finished"}
            ]
        }),
        128_000 - FAUX_REQUEST_BUDGET - 20_000,
    );
    let mut events = Vec::new();
    admit(&engine, "seed".into(), &mut events);
    events.clear();
    admit(&engine, "continue task".into(), &mut events);
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, EngineEvent::CompactionStart { .. }))
            .count(),
        1
    );
    assert_eq!(
        assistant_texts(&events).last().map(String::as_str),
        Some("task finished")
    );
    assert!(events
        .iter()
        .any(|event| matches!(event, EngineEvent::Done(Ok(())))));
    let core = engine.session.blocking_lock().clone().unwrap();
    let entries = engine
        .runtime
        .block_on(async { core.session.shared_persistence().lock().await.get_entries() });
    let user_prompts: Vec<_> = entries
        .iter()
        .filter_map(|entry| match entry {
            pa_types::session::FileEntry::Message {
                message: pa_types::session::AgentMessage::User(user),
                ..
            } => Some(user.content.text()),
            _ => None,
        })
        .collect();
    assert_eq!(user_prompts, ["seed", "continue task"]);
}

/// A not-due recheck after a threshold yield keeps the in-run threshold
/// machinery armed: the suppression is reserved for a summary attempt
/// that failed to commit (cursor: "Recheck mismatch disables further
/// compaction").
#[test]
fn a_not_due_recheck_keeps_threshold_checks_armed() {
    use crate::auto_compaction::AutoCompactionRun;
    assert!(
        AutoCompactionRun::NotDue.continues_threshold_checks(),
        "a not-due recheck is not a failed summary"
    );
    assert!(
        AutoCompactionRun::Compacted.continues_threshold_checks(),
        "a committed summary keeps checking"
    );
    assert!(
        !AutoCompactionRun::Ran.continues_threshold_checks(),
        "a failed or skipped summary suppresses the rest of the run"
    );
}

#[test]
fn low_custom_percentage_compacts_real_history_once_and_then_makes_progress() {
    let (engine, dir) = faux_engine_with_settings(
        &serde_json::json!({
            "responses": vec![serde_json::json!({"text": "short response"}); 80],
        }),
        16_384,
    );
    // The faux provider's conversation-scoped prompt cache reports a rewritten
    // prompt as both input and cache-write tokens, so the first turn after a
    // compaction reads about twice the retained history. Keep that doubled
    // reading below the 50_001 retention floor (10_000 + 2 * 20_000 + 1): the
    // reserve buys headroom over the prompt/tool overhead, which grows with
    // the checkout path (the skill locations are absolute) and with the
    // bundled skill inventory the system prompt carries.
    std::fs::write(
        dir.path().join("agent/settings.json"),
        serde_json::json!({"compaction": {
            "enabled": true, "thresholdPercent": 5,
            "reserveTokens": 20_000, "keepRecentTokens": 10_000
        }})
        .to_string(),
    )
    .unwrap();
    let engine = std::sync::Arc::new(engine);
    engine.register_arc();
    let mut events = Vec::new();
    let mut compacted = false;
    for turn in 0..30 {
        admit(
            &engine,
            format!("turn {turn} {}", "x".repeat(12_000)),
            &mut events,
        );
        if let Some(EngineEvent::Compaction { event, entry }) = events
            .iter()
            .find(|event| matches!(event, EngineEvent::Compaction { .. }))
        {
            assert!(event["result"]["summary"]
                .as_str()
                .unwrap()
                .contains("short response"));
            assert!(entry["firstKeptEntryId"].is_string());
            compacted = true;
            break;
        }
    }
    assert!(compacted, "the 5% setting ran an actual compaction");
    let usage = events
        .iter()
        .filter_map(|event| match event {
            EngineEvent::AssistantMessage(message) => message["usage"]["totalTokens"].as_u64(),
            _ => None,
        })
        .next_back()
        .unwrap();
    assert!(
        usage < 95_232,
        "compaction occurred before the unchanged default trigger"
    );
    for turn in 0..4 {
        admit(&engine, format!("short continuation {turn}"), &mut events);
    }
    let starts = events
        .iter()
        .filter(|event| matches!(event, EngineEvent::CompactionStart { .. }))
        .count();
    let ends = events
        .iter()
        .filter(|event| matches!(event, EngineEvent::Compaction { .. }))
        .count();
    assert_eq!(
        (starts, ends),
        (1, 1),
        "short turns do not recompact retained history"
    );
    assert_eq!(
        assistant_texts(&events).last().map(String::as_str),
        Some("short response")
    );

    // The autonomous mirror shares the same live getter rather than a copied refresh.
    let mut settings =
        pa_core::settings::SettingsManager::create(dir.path(), dir.path().join("agent"));
    settings.set_compaction_threshold_percent(75.0).unwrap();
    let mirror = engine.live_handles().unwrap().autonomous_boundary.clone();
    let session = mirror.session.upgrade().unwrap();
    assert_eq!(
        session.session.compaction_settings(),
        pa_core::session_engine::compaction::CompactionSettings {
            threshold_percent: 75.0,
            reserve_tokens: 20_000,
            keep_recent_tokens: 10_000,
            ..Default::default()
        }
    );
}

/// Read one full HTTP/1.1 request (headers + Content-Length body) from a blocking loopback socket.
fn read_http_request(stream: &mut std::net::TcpStream) {
    use std::io::{BufRead, BufReader, Read};
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(10)))
        .unwrap();
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut content_length: usize = 0;
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).unwrap();
        assert!(n > 0, "incomplete HTTP request");
        if line == "\r\n" {
            break;
        }
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            content_length = value.trim().parse().unwrap();
        }
    }
    let mut body = vec![0u8; content_length];
    reader.read_exact(&mut body).unwrap();
}

/// Serve one normal OpenAI-completions SSE reply on `stream`.
fn reply_sse_text(stream: &mut std::net::TcpStream, text: &str) {
    use std::io::Write;
    let chunk = serde_json::json!({
        "id": "mock-turn",
        "object": "chat.completion.chunk",
        "created": 1,
        "model": "mock-compact",
        "choices": [{
            "index": 0,
            "delta": { "role": "assistant", "content": text },
            "finish_reason": "stop"
        }]
    });
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {chunk}\n\ndata: [DONE]\n\n"
    )
    .unwrap();
    stream.flush().unwrap();
}

/// Build an `AgentSessionEngine` wired to a loopback `openai-completions` HTTP mock with
/// `keepRecentTokens: 10` so two short turns are immediately compactable.
fn loopback_compaction_engine(
    base_url: &str,
) -> (std::sync::Arc<AgentSessionEngine>, tempfile::TempDir) {
    let dir = tempfile::TempDir::new().unwrap();
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::write(
        agent_dir.join("models.json"),
        serde_json::json!({
            "providers": {
                "mock": {
                    "api": "openai-completions",
                    "baseUrl": base_url,
                    "apiKey": "sk-mock",
                    "models": [{
                        "id": "mock-compact",
                        "name": "Mock Compact",
                        "api": "openai-completions",
                        "contextWindow": 128_000,
                        "maxTokens": 4096
                    }]
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        agent_dir.join("settings.json"),
        serde_json::json!({
            "defaultProvider": "mock",
            "defaultModel": "mock-compact",
            "compaction": {
                "enabled": false,
                "reserveTokens": 1000,
                "keepRecentTokens": 10
            }
        })
        .to_string(),
    )
    .unwrap();
    let engine = AgentSessionEngine::new(AgentEngineConfig {
        cwd: dir.path().to_path_buf(),
        agent_dir,
        provider: Some("mock".to_string()),
        model: Some("mock-compact".to_string()),
        api_key: Some("sk-mock".to_string()),
        thinking: None,
        session_dir: None,
        session_file: None,
        faux_script: None,
        supervisor_link: None,
        telemetry_disabled: Some(true),
        cron_store: None,
        queued_steering_probe: None,
    })
    .unwrap();
    let engine = std::sync::Arc::new(engine);
    engine.register_arc();
    (engine, dir)
}

/// Regression for T-0159: aborting an in-flight `/compact` (both via prompt
/// slash command and via `run_compaction`) cancels the summarizer HTTP request
/// immediately — compaction settles as aborted in <500ms even when the mock
/// server never replies, and the mock server observes the HTTP connection
/// dropped/closed promptly.
#[test]
fn abort_compaction_cancels_in_flight_http_summarizer_immediately() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::time::{Duration, Instant};

    for send_partial_delta in [false, true] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        let (engine, _dir) = loopback_compaction_engine(&base_url);

        // Two requests serve the seed turns; the 3rd request is the `/compact`
        // prompt summarizer, and the 4th is the wire `run_compaction` summarizer.
        let (prompt_req_tx, prompt_req_rx) = std::sync::mpsc::channel::<()>();
        let (wire_req_tx, wire_req_rx) = std::sync::mpsc::channel::<()>();
        let (prompt_closed_tx, prompt_closed_rx) = std::sync::mpsc::channel::<Instant>();
        let (wire_closed_tx, wire_closed_rx) = std::sync::mpsc::channel::<Instant>();

        let server = std::thread::spawn(move || {
            // 1-2: seed turns so the session has summarizable history.
            for reply in ["seed reply one", "seed reply two"] {
                let (mut stream, _) = listener.accept().unwrap();
                read_http_request(&mut stream);
                reply_sse_text(&mut stream, reply);
            }
            // 3-4: held-open summarizer requests that never send `[DONE]` or close on their own.
            for (req_tx, closed_tx) in [
                (prompt_req_tx, prompt_closed_tx),
                (wire_req_tx, wire_closed_tx),
            ] {
                let (mut stream, _) = listener.accept().unwrap();
                read_http_request(&mut stream);
                if send_partial_delta {
                    let delta = serde_json::json!({
                        "id": "mock-summary",
                        "object": "chat.completion.chunk",
                        "created": 1,
                        "model": "mock-compact",
                        "choices": [{
                            "index": 0,
                            "delta": { "role": "assistant", "content": "partial summary" },
                            "finish_reason": null
                        }]
                    });
                    write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {delta}\n\n"
                    )
                    .unwrap();
                    stream.flush().unwrap();
                }
                req_tx.send(()).unwrap();
                // Wait for the client to drop/close the HTTP connection.
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut byte = [0u8; 1];
                let closed = matches!(stream.read(&mut byte), Ok(0) | Err(_));
                assert!(closed, "server expected client to close HTTP connection");
                closed_tx.send(Instant::now()).unwrap();
            }
        });

        // Seed two turns past `keepRecentTokens: 10`.
        let mut seed_events = Vec::new();
        admit(
            &engine,
            format!("first turn {}", "alpha ".repeat(40)),
            &mut seed_events,
        );
        admit(
            &engine,
            format!("second turn {}", "beta ".repeat(40)),
            &mut seed_events,
        );

        // Case 1: `/compact` sent as a prompt, aborted via `abort_auto_compaction`
        // (the `abort_compaction` command's path for `/compact`).
        let prompt_engine = std::sync::Arc::clone(&engine);
        let prompt_handle = std::thread::spawn(move || {
            let mut events = Vec::new();
            admit(&prompt_engine, "/compact".to_string(), &mut events);
            events
        });
        prompt_req_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("/compact summarizer HTTP request reached mock server");
        let abort_started = Instant::now();
        engine.abort_auto_compaction();

        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let join_prompt = std::thread::spawn(move || {
            let events = prompt_handle.join().unwrap();
            let _ = done_tx.send(events);
        });
        let events = done_rx
            .recv_timeout(Duration::from_millis(500))
            .expect("/compact settled promptly as aborted without waiting for provider");
        join_prompt.join().unwrap();
        assert!(
            abort_started.elapsed() < Duration::from_millis(500),
            "/compact abort settle took {:?} (send_partial_delta={send_partial_delta})",
            abort_started.elapsed()
        );
        let closed_at = prompt_closed_rx
            .recv_timeout(Duration::from_millis(500))
            .expect("mock server saw /compact HTTP connection drop promptly");
        assert!(
            closed_at.saturating_duration_since(abort_started) < Duration::from_millis(500),
            "HTTP connection drop took {:?}",
            closed_at.saturating_duration_since(abort_started)
        );
        let ends = compaction_events(&events);
        let end = ends
            .iter()
            .rev()
            .find(|event| event["type"] == "compaction_end")
            .expect("compaction_end emitted");
        assert_eq!(end["reason"], "manual");
        assert_eq!(end["aborted"], true);
        assert!(
            !compaction_entry_in_entries(&engine),
            "aborted /compact never commits"
        );

        // Case 2: wire `compact` command (`run_compaction`), aborted via its `AbortController`.
        let controller = std::sync::Arc::new(pa_agent::abort::AbortController::new());
        let signal = controller.signal();
        let wire_engine = std::sync::Arc::clone(&engine);
        let wire_handle = std::thread::spawn(move || {
            wire_engine.run_compaction(
                crate::engine::CompactionRequest {
                    custom_instructions: None,
                },
                &signal,
            )
        });
        wire_req_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("wire compact summarizer HTTP request reached mock server");
        let wire_abort_started = Instant::now();
        controller.abort();

        let (wire_done_tx, wire_done_rx) = std::sync::mpsc::channel();
        let join_wire = std::thread::spawn(move || {
            let outcome = wire_handle.join().unwrap();
            let _ = wire_done_tx.send(outcome);
        });
        let outcome = wire_done_rx
            .recv_timeout(Duration::from_millis(500))
            .expect("wire compact settled promptly as aborted without waiting for provider");
        join_wire.join().unwrap();
        assert!(
            matches!(outcome, crate::engine::CompactionOutcome::Aborted),
            "expected Aborted outcome, got {outcome:?}"
        );
        assert!(
            wire_abort_started.elapsed() < Duration::from_millis(500),
            "wire compact abort settle took {:?}",
            wire_abort_started.elapsed()
        );
        let wire_closed_at = wire_closed_rx
            .recv_timeout(Duration::from_millis(500))
            .expect("mock server saw wire compact HTTP connection drop promptly");
        assert!(
            wire_closed_at.saturating_duration_since(wire_abort_started)
                < Duration::from_millis(500),
            "wire compact HTTP connection drop took {:?}",
            wire_closed_at.saturating_duration_since(wire_abort_started)
        );
        assert!(
            !compaction_entry_in_entries(&engine),
            "aborted wire compact never commits"
        );

        server.join().unwrap();
    }
}
