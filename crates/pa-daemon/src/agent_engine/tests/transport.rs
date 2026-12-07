//! The `transport` setting rides every request of the built session that did
//! not pin a transport, and a live `set_transport` applies from the next one.
use std::sync::{Arc, Mutex};

use pa_agent::stream::{LlmContext, StreamFn, StreamRequestOptions};
use pa_agent::types::Model as AgentModel;
use pa_ai::types::Transport;
use pa_core::settings::TransportSetting;

use super::*;
use crate::engine::SessionEngine;

fn call_stream_once(
    engine: &AgentSessionEngine,
    stream_fn: &StreamFn,
    transport: Option<pa_agent::types::Transport>,
) {
    engine.runtime.block_on(async {
        let mut stream = stream_fn(
            AgentModel::unknown(),
            LlmContext::default(),
            StreamRequestOptions {
                transport,
                ..Default::default()
            },
        )
        .await
        .expect("the stream call succeeds");
        stream.result().await.expect("the stream settles");
    });
}

#[test]
fn unpinned_requests_carry_the_transport_setting_and_follow_a_live_switch() {
    let _faux = FAUX_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = tempfile::TempDir::new().unwrap();
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::write(
        agent_dir.join("models.json"),
        json!({
            "providers": {
                "battery": {
                    "api": "faux", "baseUrl": "http://localhost:0", "apiKey": "sk-config",
                    "models": [{
                        "id": "mock-1", "name": "Mock 1",
                        "contextWindow": 128_000, "maxTokens": 16384,
                    }],
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        agent_dir.join("settings.json"),
        json!({ "transport": "sse" }).to_string(),
    )
    .unwrap();
    let served = Arc::new(Mutex::new(Vec::new()));
    let registration =
        pa_ai::faux::register_faux_provider(pa_ai::faux::RegisterFauxProviderOptions {
            api: Some("faux".to_string()),
            ..Default::default()
        });
    registration.set_repeat_last_response(true);
    let record = Arc::clone(&served);
    registration.set_responses(vec![pa_ai::faux::FauxResponseStep::Factory(Arc::new(
        move |_context, options, _call, _model| {
            record
                .lock()
                .unwrap()
                .push(options.and_then(|options| options.transport));
            Ok(pa_ai::faux::faux_assistant_text_message(
                "ok",
                pa_ai::faux::FauxAssistantMessageOptions::default(),
            ))
        },
    ))]);
    let engine = Arc::new(
        AgentSessionEngine::new(AgentEngineConfig {
            cwd: dir.path().to_path_buf(),
            agent_dir,
            provider: Some("battery".to_string()),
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
        .expect("engine"),
    );
    engine.register_arc();
    let model = engine.resolve_model().expect("the custom model resolves");
    let agent = engine.session_agent(&model).expect("the session builds");
    let stream_fn = agent
        .stream_fn()
        .expect("the built session streams")
        .clone();

    call_stream_once(&engine, &stream_fn, None);
    engine.configure_transport(TransportSetting::WebSocket);
    call_stream_once(&engine, &stream_fn, None);
    call_stream_once(&engine, &stream_fn, Some(pa_agent::types::Transport::Sse));
    engine.configure_transport(TransportSetting::Auto);
    call_stream_once(&engine, &stream_fn, None);

    assert_eq!(
        *served.lock().unwrap(),
        vec![
            Some(Transport::Sse),
            Some(Transport::Websocket),
            Some(Transport::Sse),
            None,
        ],
        "the built setting, the live switch, a pinned request, then Auto"
    );
    registration.unregister();
}
