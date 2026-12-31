use super::*;
use serde_json::json;
use std::path::Path;

/// Serve one decision synchronously over the fixture dirs.
async fn decide(request: Value, dir: &Path) -> anyhow::Result<ServedDecision> {
    let resolved = resolve_decision_model(dir, dir).map_err(anyhow::Error::msg)?;
    serve_decision_request(request, &resolved).await
}

/// A fixture agent dir: settings.json naming the decision model and a
/// custom registry provider carrying it.
fn fixture_agent_dir(
    dir: &Path,
    decision_model: Option<&str>,
    model_input: &str,
) -> anyhow::Result<()> {
    let settings = match decision_model {
        Some(model) => json!({ "decisionModel": model }),
        None => json!({}),
    };
    std::fs::write(dir.join("settings.json"), settings.to_string())?;
    std::fs::write(
        dir.join("models.json"),
        format!(
            r#"{{ "providers": {{ "fixture-decisions": {{
                    "baseUrl": "https://fixture.example", "apiKey": "fixture-key",
                    "api": "faux-decision", "models": [
                        {{ "id": "decision-model", "input": {model_input} }}
                    ]
                }} }} }}"#
        ),
    )?;
    Ok(())
}

#[tokio::test]
async fn decisions_refuse_while_the_setting_is_missing_or_unusable() {
    let dir = tempfile::tempdir().unwrap();
    fixture_agent_dir(
        dir.path(),
        Some("fixture-decisions/decision-model"),
        r#"["text"]"#,
    )
    .unwrap();
    let request = json!({ "state": {}, "questions": { "action": {
            "type": "choice",
            "criteria": { "left": "go left" }
        } } });
    let error =
        |request: Value| async { decide(request, dir.path()).await.unwrap_err().to_string() };
    // An unset reference and an unresolvable one name the setting.
    fixture_agent_dir(dir.path(), None, r#"["text"]"#).unwrap();
    assert_eq!(
        error(request.clone()).await,
        "decisionModel is not set in settings.json. Set it to the decision model \
             reference (\"provider/model-id\" or a bare id), e.g. \"prime-inference/clef\"."
    );
    fixture_agent_dir(dir.path(), Some("no-such/model"), r#"["text"]"#).unwrap();
    let refusal = error(request.clone()).await;
    assert!(
        refusal.starts_with(
            "decisionModel \"no-such/model\" could not be resolved to an \
                 available, authenticated model."
        ),
        "{refusal}"
    );
    assert!(
        refusal.contains("or authenticate the provider"),
        "the refusal names the recovery: {refusal}"
    );
    // A configured but unauthenticated reference is unusable too: the
    // provider has no key, so the model never becomes available.
    std::fs::write(
        dir.path().join("models.json"),
        r#"{ "providers": { "fixture-decisions": {
                "baseUrl": "https://fixture.example", "api": "faux-decision",
                "models": [ { "id": "decision-model", "input": ["text"] } ]
            } } }"#,
    )
    .unwrap();
    std::fs::write(
        dir.path().join("settings.json"),
        json!({ "decisionModel": "decision-model" }).to_string(),
    )
    .unwrap();
    assert!(
        error(request).await.contains("could not be resolved"),
        "an unauthenticated reference must refuse, not call a provider"
    );
}

#[tokio::test]
async fn decision_requests_validate_before_any_resolution() {
    let dir = tempfile::tempdir().unwrap();
    fixture_agent_dir(
        dir.path(),
        Some("fixture-decisions/decision-model"),
        r#"["text"]"#,
    )
    .unwrap();
    let error =
        |request: Value| async { decide(request, dir.path()).await.unwrap_err().to_string() };
    assert_eq!(
        error(json!("plain text")).await,
        "a decision request needs a request object"
    );
    let good_question = json!({ "type": "choice", "criteria": { "left": "go left" } });
    let with_question =
        |question: Value| json!({ "state": {}, "questions": { "action": question } });
    assert_eq!(
        error(json!({ "state": {}, "questions": { "move": good_question } })).await,
        "a decision request needs a \"questions\" object with an \"action\" question"
    );
    assert_eq!(
        error(with_question(json!({ "type": "rank", "criteria": {} }))).await,
        "the \"action\" question must have type \"choice\", not \"rank\". The Decision API \
             serves one action choice per request."
    );
    assert_eq!(
        error(with_question(json!({ "type": "choice", "criteria": {} }))).await,
        "the \"action\" question's \"criteria\" object is empty; a decision needs actions to \
             choose from"
    );
    assert_eq!(
        error(with_question(
            json!({ "type": "choice", "criteria": { "left": 7 } })
        ))
        .await,
        "the \"criteria\" entry \"left\" must be a string describing when the action applies, \
             not 7"
    );
    assert_eq!(
        error(json!({ "state": {}, "model": "jev-latest" })).await,
        "The decision model comes from the decisionModel setting; the request \
             carries no model (got \"jev-latest\")."
    );
    assert_eq!(
        error(json!({ "state": {}, "hint": true })).await,
        "decision requests carry unsupported fields: \"hint\". Only \"state\", \"questions\", \
             and \"images\" are allowed."
    );
    assert_eq!(
        error(json!({ "questions": { "action": good_question } })).await,
        "a decision request needs a \"state\" value"
    );
    let images = |list: Value| json!({ "state": {}, "questions": { "action": good_question }, "images": list });
    assert_eq!(
        error(images(json!([
            "data:image/png;base64,AA==",
            "not-a-data-url"
        ])))
        .await,
        "decision images must be data URL strings like \"data:image/png;base64,...\""
    );
    let five: Vec<&str> = (0..5).map(|_| "data:image/png;base64,AA==").collect();
    assert_eq!(
        error(images(json!(five))).await,
        "a decision carries at most 4 images, got 5"
    );
}

#[tokio::test]
async fn decisions_refuse_images_on_a_text_only_model() {
    let dir = tempfile::tempdir().unwrap();
    fixture_agent_dir(
        dir.path(),
        Some("fixture-decisions/decision-model"),
        r#"["text"]"#,
    )
    .unwrap();
    let request = json!({ "state": {}, "questions": { "action": {
            "type": "choice", "criteria": { "left": "go left", "right": "go right" }
        } }, "images": [ "data:image/png;base64,AA==" ] });
    let error = decide(request, dir.path()).await.unwrap_err().to_string();
    assert_eq!(
        error,
        "fixture-decisions/decision-model does not accept image input, so decisions cannot \
             carry images. Drop the images, or set decisionModel to a \
             vision-capable model."
    );
}

#[tokio::test]
async fn decisions_refuse_images_while_images_are_blocked() {
    let dir = tempfile::tempdir().unwrap();
    fixture_agent_dir(
        dir.path(),
        Some("fixture-decisions/decision-model"),
        r#"["text", "image"]"#,
    )
    .unwrap();
    let resolved = resolve_decision_model(dir.path(), dir.path()).unwrap();
    crate::settings::SettingsManager::create(dir.path(), dir.path())
        .set_block_images(true)
        .unwrap();
    let request = json!({ "state": {}, "questions": { "action": {
            "type": "choice", "criteria": { "left": "go left", "right": "go right" }
        } }, "images": [ "data:image/png;base64,AA==" ] });
    let error = serve_decision_request(request, &resolved)
        .await
        .unwrap_err()
        .to_string();
    assert_eq!(error, super::super::image_gate::IMAGES_BLOCKED_MESSAGE);
}

/// Each decision resolves its request credential at serve time: a
/// credential another process writes to auth.json after the engine
/// resolved the model (a rotated key, the visible half of the refresh
/// the auth-store tests pin) serves the new value instead of replaying
/// the engine-start key.
#[tokio::test]
async fn each_decision_serves_the_credential_resolved_at_request_time() {
    let registration =
        pa_ai::faux::register_faux_provider(pa_ai::faux::RegisterFauxProviderOptions {
            api: Some("faux-decision-auth".to_string()),
            provider: Some("fixture-decisions".to_string()),
            models: Some(vec![pa_ai::faux::FauxModelDefinition {
                id: "decision-model".to_string(),
                input: Some(vec![ModelInput::Text]),
                ..Default::default()
            }]),
            ..Default::default()
        });
    let dir = tempfile::tempdir().unwrap();
    let models_json = |api_key: &str| {
        format!(
            r#"{{ "providers": {{ "fixture-decisions": {{
                    "baseUrl": "https://fixture.example", "apiKey": "{api_key}",
                    "api": "faux-decision-auth", "models": [
                        {{ "id": "decision-model", "input": ["text"] }}
                    ]
                }} }} }}"#
        )
    };
    std::fs::write(
        dir.path().join("settings.json"),
        json!({ "decisionModel": "decision-model" }).to_string(),
    )
    .unwrap();
    std::fs::write(dir.path().join("models.json"), models_json("fixture-key")).unwrap();
    registration.set_responses(vec![pa_ai::faux::FauxResponseStep::Message(
        pa_ai::faux::faux_assistant_text_message(
            r#"{"action": {"choice": "left"}}"#,
            pa_ai::faux::FauxAssistantMessageOptions::default(),
        ),
    )]);
    registration.set_repeat_last_response(true);
    let request = json!({ "state": {}, "questions": { "action": {
            "type": "choice", "criteria": { "left": "go left" }
        } } });
    // The engine resolves the model ONCE; both decisions serve
    // through the same resolved model, the engine-lifetime shape.
    let resolved = resolve_decision_model(dir.path(), dir.path()).unwrap();
    serve_decision_request(request.clone(), &resolved)
        .await
        .unwrap();
    // Another process stores a key for the provider between the two
    // decisions; the stored credential outranks the models.json key.
    std::fs::write(
        dir.path().join("auth.json"),
        json!({ "fixture-decisions": { "type": "api_key", "key": "fixture-key-rotated" } })
            .to_string(),
    )
    .unwrap();
    serve_decision_request(request, &resolved).await.unwrap();
    // The faux provider records the api key each decision sent.
    assert_eq!(
        registration.received_api_keys(),
        vec![
            Some("fixture-key".to_string()),
            Some("fixture-key-rotated".to_string()),
        ],
        "each decision must send the credential resolved at request time"
    );
}

/// The timeout cancels the in-flight provider request, not just this
/// reader: the request carries a cancellation token (the factory step
/// captures it), and the timeout that drops the completion future
/// cancels it, so the detached provider task stops instead of holding
/// the response and its connection.
#[tokio::test(start_paused = true)]
async fn decision_timeouts_cancel_the_in_flight_provider_request() {
    // A private api name: the faux provider registry is global, so a
    // shared name would race the other decision tests' response queues.
    let registration =
        pa_ai::faux::register_faux_provider(pa_ai::faux::RegisterFauxProviderOptions {
            api: Some("faux-decision-cancel".to_string()),
            provider: Some("fixture-decisions".to_string()),
            models: Some(vec![pa_ai::faux::FauxModelDefinition {
                id: "decision-model".to_string(),
                input: Some(vec![ModelInput::Text]),
                ..Default::default()
            }]),
            // The paced answer streams for far longer than the decision
            // bound, the way a slow body stream does.
            tokens_per_second: Some(0.1),
            ..Default::default()
        });
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("settings.json"),
        json!({ "decisionModel": "decision-model" }).to_string(),
    )
    .unwrap();
    std::fs::write(
        dir.path().join("models.json"),
        r#"{ "providers": { "fixture-decisions": {
                "baseUrl": "https://fixture.example", "apiKey": "fixture-key",
                "api": "faux-decision-cancel", "models": [
                    { "id": "decision-model", "input": ["text"] }
                ]
            } } }"#,
    )
    .unwrap();
    // The factory captures the request's cancellation token and returns
    // an answer whose pacing holds the stream past the bound.
    let captured = std::sync::Arc::new(std::sync::Mutex::new(
        Option::<tokio_util::sync::CancellationToken>::None,
    ));
    let capture_writer = std::sync::Arc::clone(&captured);
    registration.set_responses(vec![pa_ai::faux::FauxResponseStep::Factory(
        std::sync::Arc::new(
            move |_context: &pa_ai::types::Context,
                  options: Option<&pa_ai::types::StreamOptions>,
                  _call: u64,
                  _model: &pa_types::ai::Model| {
                *capture_writer.lock().unwrap() =
                    options.and_then(|options| options.signal.clone());
                Ok(pa_ai::faux::faux_assistant_text_message(
                    r#"{"action": {"choice": "left"}}"#,
                    pa_ai::faux::FauxAssistantMessageOptions::default(),
                ))
            },
        ),
    )]);
    let request = json!({ "state": {}, "questions": { "action": {
            "type": "choice", "criteria": { "left": "go left" }
        } } });
    let error = decide(request, dir.path()).await.unwrap_err().to_string();
    assert_eq!(error, "the decision model request timed out");
    // The completion future is dropped; the token is the only cancellation
    // the detached provider task ever sees, so the timeout must have
    // cancelled it.
    let signal = captured
        .lock()
        .unwrap()
        .clone()
        .expect("the decision request carries a cancellation token");
    assert!(
        signal.is_cancelled(),
        "the decision timeout must cancel the in-flight provider request"
    );
}

/// One decision round trip through the registry resolution and the
/// ordinary chat transports, with the faux provider standing in for
/// the wire: the answer's contract (choice, confidence, probabilities)
/// and the request's reach (actions, state, images, key) are pinned.
#[tokio::test]
async fn decisions_serve_one_round_trip_through_the_registry_and_provider() {
    static FAUX_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let registration = {
        let _guard = FAUX_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        pa_ai::faux::register_faux_provider(pa_ai::faux::RegisterFauxProviderOptions {
            api: Some("faux-decision".to_string()),
            provider: Some("fixture-decisions".to_string()),
            models: Some(vec![pa_ai::faux::FauxModelDefinition {
                id: "decision-model".to_string(),
                input: Some(vec![ModelInput::Text, ModelInput::Image]),
                ..Default::default()
            }]),
            ..Default::default()
        })
    };
    let dir = tempfile::tempdir().unwrap();
    fixture_agent_dir(dir.path(), Some("decision-model"), r#"["text", "image"]"#).unwrap();

    // The served reply names an unrequested action: the refusal proves
    // the criteria reached the parse and the choice check is enforced.
    registration.set_responses(vec![pa_ai::faux::FauxResponseStep::Message(
        pa_ai::faux::faux_assistant_text_message(
            r#"{"action": {"choice": "jump", "confidence": 0.9}}"#,
            pa_ai::faux::FauxAssistantMessageOptions::default(),
        ),
    )]);
    let request = json!({ "state": { "x": 1 }, "questions": { "action": {
            "type": "choice", "instructions": "Track the target",
            "criteria": { "left": "go left", "right": "go right" }
        } } });
    let error = decide(request, dir.path()).await.unwrap_err().to_string();
    assert_eq!(
        error,
        "the decision model chose \"jump\", which is not one of the requested actions: left, \
             right"
    );

    // The good path: a fenced reply with an out-of-range confidence,
    // normalized by the decision path.
    let seen = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let seen_writer = std::sync::Arc::clone(&seen);
    registration.set_responses(vec![pa_ai::faux::FauxResponseStep::Factory(
        std::sync::Arc::new(
            move |context: &pa_ai::types::Context,
                  options: Option<&pa_ai::types::StreamOptions>,
                  _call: u64,
                  model: &pa_types::ai::Model| {
                let mut text = String::new();
                for message in &context.messages {
                    if let pa_types::ai::Message::User(user) = message {
                        match &user.content {
                            pa_types::ai::UserContent::Text(content) => text.push_str(content),
                            pa_types::ai::UserContent::Blocks(blocks) => {
                                for block in blocks {
                                    match block {
                                        pa_types::ai::UserContentBlock::Text(block) => {
                                            text.push_str(&block.text);
                                        }
                                        pa_types::ai::UserContentBlock::Image(_) => {
                                            text.push_str("<image>");
                                        }
                                        pa_types::ai::UserContentBlock::Raw(_)
                                        | pa_types::ai::UserContentBlock::Video(_) => {}
                                    }
                                }
                            }
                        }
                    }
                }
                *seen_writer.lock().unwrap() = text;
                let _ = (options.and_then(|options| options.api_key.clone()), model);
                Ok(pa_ai::faux::faux_assistant_text_message(
                    "```json\n{\"action\": {\"choice\": \"left\", \"confidence\": 1.4, \
                         \"probabilities\": {\"left\": 0.75, \"right\": 0.25}}}\n```",
                    pa_ai::faux::FauxAssistantMessageOptions::default(),
                ))
            },
        ),
    )]);
    let request = json!({ "state": { "x": 1 }, "questions": { "action": {
            "type": "choice", "instructions": "Track the target",
            "criteria": { "left": "go left", "right": "go right" }
        } }, "images": [ "data:image/png;base64,AA==" ] });
    let answer = decide(request, dir.path()).await.unwrap();
    assert_eq!(
        answer.action,
        json!({
            "choice": "left",
            "confidence": 1.0,
            "probabilities": { "left": 0.75, "right": 0.25 }
        })
    );
    let seen = seen.lock().unwrap().clone();
    assert!(seen.contains("Instructions: Track the target"), "{seen}");
    assert!(seen.contains("- left: go left"), "{seen}");
    assert!(seen.contains("- right: go right"), "{seen}");
    assert!(seen.contains("\"x\""), "{seen}");
    assert!(seen.contains("<image>"), "{seen}");
    let received = registration.received_api_keys();
    // The failure message carries nothing derived from the keys
    // (CodeQL: no key material, not even a count of it, in a log).
    let keys_reached_the_provider = received.len() >= 2
        && received
            .iter()
            .all(|key| key.as_deref() == Some("fixture-key"));
    assert!(
        keys_reached_the_provider,
        "the registry-resolved key reaches the provider on every call"
    );
}

/// The fixture registry recipe with the System One decision api pointing
/// at one loopback endpoint, plus the settings reference.
fn write_systemone_registry(dir: &Path, base: &str) -> anyhow::Result<()> {
    std::fs::write(
        dir.join("settings.json"),
        json!({ "decisionModel": "fixture-decisions/systemone-model" }).to_string(),
    )?;
    std::fs::write(
        dir.join("models.json"),
        format!(
            r#"{{ "providers": {{ "fixture-decisions": {{
                    "baseUrl": "{base}", "apiKey": "fixture-key", "api": "systemone",
                    "models": [ {{ "id": "systemone-model", "input": ["text", "image"],
                                  "cost": {{ "input": 300, "output": 600, "cacheRead": 0, "cacheWrite": 0 }} }} ]
                }} }} }}"#
        ),
    )?;
    Ok(())
}

/// The one-request-per-connection loopback fixture: every connection
/// closes after one served request.
async fn systemone_fixture(
    dir: &Path,
    reply: Value,
    seen: std::sync::Arc<std::sync::Mutex<Vec<(String, String, Value)>>>,
) -> anyhow::Result<String> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut raw = Vec::new();
            let mut chunk = [0u8; 4096];
            let (head, body) = loop {
                let read = socket.read(&mut chunk).await.unwrap();
                assert_ne!(read, 0, "the client closed mid-request");
                raw.extend_from_slice(&chunk[..read]);
                let text = String::from_utf8_lossy(&raw).to_string();
                let Some((head, body)) = text.split_once("\r\n\r\n") else {
                    continue;
                };
                let length = head
                    .lines()
                    .find_map(|line| {
                        let line = line.to_ascii_lowercase();
                        line.strip_prefix("content-length:")?.trim().parse().ok()
                    })
                    .unwrap_or(0);
                if body.len() >= length {
                    break (head.to_string(), body.to_string());
                }
            };
            let authorization = head
                .lines()
                .find_map(|line| {
                    let line = line.to_ascii_lowercase();
                    line.strip_prefix("authorization:")
                        .map(|v| v.trim().to_string())
                })
                .unwrap_or_default();
            let request_line = head.lines().next().unwrap_or_default().split(' ');
            let path = request_line
                .into_iter()
                .nth(1)
                .unwrap_or_default()
                .to_string();
            seen.lock().unwrap().push((
                path,
                authorization,
                serde_json::from_str(&body).unwrap_or(Value::Null),
            ));
            let reply = reply.to_string();
            let response = format!(
                "HTTP/1.1 200 Status\r\ncontent-type: application/json\r\n\
                     content-length: {}\r\nconnection: close\r\n\r\n{reply}",
                reply.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        }
    });
    write_systemone_registry(dir, &base)?;
    Ok(base)
}

#[test]
fn decision_answers_parse_leniently_and_validate_the_choice() {
    let criteria = vec![
        ("left".to_string(), "go left".to_string()),
        ("right".to_string(), "go right".to_string()),
    ];
    let plain = parse_decision_answer(
        r#"{"action": {"choice": "right", "confidence": 0.5, "probabilities": {"right": 1}}}"#,
        &criteria,
    )
    .unwrap();
    assert_eq!(plain["choice"], "right");
    assert_eq!(plain["confidence"], 0.5);
    let fenced = parse_decision_answer(
        "prose\n```json\n{\"action\": {\"choice\": \"left\"}}\n```",
        &criteria,
    )
    .unwrap();
    assert_eq!(fenced["choice"], "left");
    assert!(fenced["confidence"].is_null());
    assert!(fenced["probabilities"].is_null());
    for bad in [
        "not json",
        "{}",
        "{\"action\": \"left\"}",
        "{\"action\": {\"choice\": \"up\"}}",
        "{\"action\": {\"choice\": 3}}",
    ] {
        assert!(parse_decision_answer(bad, &criteria).is_err(), "{bad}");
    }
    // Probabilities validate like the choice: a share for an
    // unrequested action, a non-number, and a number outside `0..=1`
    // all refuse instead of passing a degenerate answer through.
    for bad in [
        r#"{"action": {"choice": "right", "probabilities": {"jump": 0.5}}}"#,
        r#"{"action": {"choice": "right", "probabilities": {"right": "half"}}}"#,
        r#"{"action": {"choice": "right", "probabilities": {"right": 1.5}}}"#,
        r#"{"action": {"choice": "right", "probabilities": {"right": -0.1}}}"#,
    ] {
        assert!(parse_decision_answer(bad, &criteria).is_err(), "{bad}");
    }
}

/// One decision over the System One protocol, hermetic: the decision
/// path builds the protocol request, POSTs it to the model's
/// `/systemone` endpoint with the merged auth, and the reply envelope
/// parses through the same answer validation.
#[tokio::test]
async fn decisions_serve_the_systemone_protocol_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let envelope = json!({
        "model": "fixture-decisions/systemone-model",
        // The real endpoint shape (clef's live reply): two token
        // counts, no cost, no Usage fields.
        "usage": {"input_tokens": 11, "output_tokens": 0},
        "answers": {"action": {"choice": "left", "confidence": 0.9, "probabilities": {"left": 0.9, "right": 0.1}}}
    });
    systemone_fixture(dir.path(), envelope.clone(), std::sync::Arc::clone(&seen))
        .await
        .unwrap();
    let request = json!({ "state": {"observation": 1}, "questions": { "action": {
            "type": "choice", "criteria": {"left": "go left", "right": "go right"}
        } }, "images": ["data:image/png;base64,AA=="] });
    let answer = decide(request, dir.path()).await.unwrap();
    assert_eq!(answer.action["choice"], "left", "{answer:?}");
    // The endpoint's two token counts map into the typed Usage the
    // cost ledger bills (the raw shape parses as no usage, so every
    // clef decision would read as a free call), priced through the
    // resolved model.
    assert_eq!((answer.usage.input, answer.usage.output), (11, 0));
    assert!(
        (0.003..0.004).contains(&answer.usage.cost.total.as_f64()),
        "the mapped usage must carry the resolved model's cost: {answer:?}"
    );
    assert_eq!(
        answer.action["probabilities"]["left"], 0.9,
        "the per-option probabilities ride the answer: {answer:?}"
    );
    let requests = seen.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].0, "/systemone");
    assert_eq!(requests[0].1, "bearer fixture-key");
    let body = &requests[0].2;
    assert_eq!(body["model"], "systemone-model");
    assert_eq!(
        body["questions"]["action"]["criteria"],
        json!({"left": "go left", "right": "go right"})
    );
    assert_eq!(
        body["images"],
        json!(["data:image/png;base64,AA=="]),
        "the images ride the protocol request"
    );
}

/// The envelope's `answers` run the same validation as a chat-path
/// reply: a choice outside the requested criteria is refused, so the
/// systemone transport cannot pass an answer through unvalidated. The
/// refused call still spent the endpoint's tokens, so the refusal
/// carries the mapped usage the decision child bills.
#[tokio::test]
async fn systemone_answers_run_the_shared_decision_validation() {
    let dir = tempfile::tempdir().unwrap();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let envelope = json!({
        "model": "fixture-decisions/systemone-model",
        "usage": {"input_tokens": 11, "output_tokens": 3},
        "answers": {"action": {"choice": "up"}}
    });
    systemone_fixture(dir.path(), envelope, std::sync::Arc::clone(&seen))
        .await
        .unwrap();
    let request = json!({ "state": {}, "questions": { "action": {
            "type": "choice", "criteria": {"left": "go left", "right": "go right"}
        } } });
    let error = decide(request, dir.path()).await.unwrap_err();
    assert!(
        error.to_string().contains("chose"),
        "the envelope's choice must be validated against the criteria: {error}"
    );
    let refused = error
        .downcast_ref::<RefusedDecisionReply>()
        .expect("a refused answer carries the call's usage");
    assert_eq!((refused.usage.input, refused.usage.output), (11, 3));
}
