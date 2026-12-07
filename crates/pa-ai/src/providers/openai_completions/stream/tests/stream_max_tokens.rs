//! The #755 output-budget wire pin: the request body carries an explicitly
//! configured `maxTokens` unchanged (issue #755's captured bodies; the TS
//! fix PR's `max-tokens.test.ts` behavior, pinned at the provider wire).

use super::*;
use std::sync::{Arc, Mutex};

/// The reporter's model (issue #755: a vLLM-served GLM configured in
/// models.json with `"maxTokens": 131072` and the OpenAI-completions
/// compat the captured bodies show). The `maxTokensExplicit` flag is what
/// the models.json parse attaches to a configured value.
fn glm_model() -> Value {
    glm_model_at(131_072, true)
}

/// A GLM fixture with an explicit output ceiling and explicitness flag
/// (discussion [#4104](https://github.com/PrimeIntellect-ai/prime-agent/discussions/4104):
/// the `DeepSeek` shape advertises 8 192).
fn glm_model_at(max_tokens: u64, explicit: bool) -> Value {
    json!({
        "id": "glm-5.2", "name": "GLM 5.2", "api": "openai-completions",
        "provider": "glm-h200", "reasoning": true, "input": ["text"],
        "cost": { "input": 0.0, "output": 0.0, "cacheRead": 0.0, "cacheWrite": 0.0 },
        "contextWindow": 393_216, "maxTokens": max_tokens,
        "compat": {
            "supportsDeveloperRole": false, "supportsReasoningEffort": false,
            "maxTokensField": "max_tokens", "thinkingFormat": "qwen-chat-template"
        },
        "maxTokensExplicit": explicit,
    })
}

/// Serve one SSE response body for the provider's POST, capturing the raw
/// request bytes it sent (the issue's logging-proxy capture, in-process).
async fn serve_sse_capturing(body: String) -> (SocketAddr, Arc<Mutex<Vec<u8>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let captured: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&captured);
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        let mut chunk = [0u8; 4096];
        let mut head_end = None;
        let mut content_length = 0usize;
        loop {
            let read = socket.read(&mut chunk).await.unwrap();
            if read == 0 {
                break;
            }
            request.extend_from_slice(&chunk[..read]);
            if head_end.is_none() {
                if let Some(pos) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                    head_end = Some(pos + 4);
                    let head = String::from_utf8_lossy(&request[..pos]).to_lowercase();
                    content_length = head
                        .lines()
                        .find_map(|line| {
                            line.strip_prefix("content-length:")
                                .and_then(|value| value.trim().parse().ok())
                        })
                        .unwrap_or(0);
                }
            }
            if let Some(end) = head_end {
                if request.len() >= end + content_length {
                    break;
                }
            }
        }
        *sink.lock().unwrap() = request;
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        socket.write_all(response.as_bytes()).await.unwrap();
    });
    (addr, captured)
}

/// One SSE body ending in the terminal marker, over `chunks`.
fn sse_body(chunks: &[Value]) -> String {
    use std::fmt::Write as _;
    let mut body = String::new();
    for chunk in chunks {
        let _ = write!(body, "data: {chunk}\n\n");
    }
    let _ = write!(body, "data: [DONE]\n\n");
    body
}

/// The captured POST body as JSON (the request head stripped).
fn request_body_json(request: &[u8]) -> Value {
    let text = String::from_utf8_lossy(request);
    let (_, body) = text
        .split_once("\r\n\r\n")
        .expect("the captured request carries its head");
    serde_json::from_str(body).expect("the captured request body is JSON")
}

/// Stream one minimal completion against `model` and return the JSON body
/// the provider put on the wire.
async fn wire_body_for(model: Value) -> Value {
    let body = sse_body(&[json!({
        "id": "m", "object": "chat.completion.chunk", "model": model["id"],
        "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }],
        "usage": { "prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2 }
    })]);
    let (addr, captured) = serve_sse_capturing(body).await;
    let mut model = model;
    model["baseUrl"] = json!(format!("http://{addr}"));
    let model: Model = serde_json::from_value(model).unwrap();
    // The product path: the daemon's stream call goes through the SIMPLE
    // provider entry (`build_base_options` fills the per-model default
    // output budget there), so this is the request shape a real turn sends.
    let simple = crate::types::SimpleStreamOptions {
        base: crate::types::StreamOptions {
            api_key: Some("test".into()),
            ..Default::default()
        },
        ..Default::default()
    };
    let mut reader = crate::providers::openai_completions::stream_simple_openai_completions(
        &model,
        &Context {
            system_prompt: None,
            messages: vec![],
            tools: None,
        },
        Some(&simple),
    );
    loop {
        match reader.next_event().await.unwrap() {
            AssistantMessageEvent::Done { .. } => break,
            AssistantMessageEvent::Error { error, .. } => {
                panic!("stream failed: {:?}", error.error_message)
            }
            _ => {}
        }
    }
    let request = captured.lock().unwrap().clone();
    request_body_json(&request)
}

#[tokio::test]
async fn an_explicitly_configured_max_tokens_reaches_the_wire_unchanged() {
    // Issue #755's exact configuration: a models.json entry asking for
    // `"maxTokens": 131072`. The configured cap reaches the provider
    // unchanged — the captured body must not show the silent 32000.
    let body = wire_body_for(glm_model()).await;
    assert_eq!(body["max_tokens"], json!(131_072));
}

/// Stream one minimal completion through the facade (`stream_simple`, the
/// seam every request crosses) with an explicit per-request output budget
/// and return the JSON body the provider put on the wire.
async fn facade_wire_body_for(model: Value, max_tokens: u64) -> Value {
    let body = sse_body(&[json!({
        "id": "m", "object": "chat.completion.chunk", "model": model["id"],
        "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }],
        "usage": { "prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2 }
    })]);
    let (addr, captured) = serve_sse_capturing(body).await;
    let mut model = model;
    model["baseUrl"] = json!(format!("http://{addr}"));
    let model: Model = serde_json::from_value(model).unwrap();
    let simple = crate::types::SimpleStreamOptions {
        base: crate::types::StreamOptions {
            api_key: Some("test".into()),
            max_tokens: Some(max_tokens),
            ..Default::default()
        },
        ..Default::default()
    };
    let mut reader = crate::stream_simple(
        &model,
        &Context {
            system_prompt: None,
            messages: vec![],
            tools: None,
        },
        Some(simple),
    )
    .unwrap();
    loop {
        match reader.next_event().await.unwrap() {
            AssistantMessageEvent::Done { .. } => break,
            AssistantMessageEvent::Error { error, .. } => {
                panic!("stream failed: {:?}", error.error_message)
            }
            _ => {}
        }
    }
    let request = captured.lock().unwrap().clone();
    request_body_json(&request)
}

#[tokio::test]
async fn an_excessive_request_budget_clamps_to_the_advertised_max_tokens() {
    // Discussion #4104: a DeepSeek-style catalog entry advertising an
    // 8 192 output ceiling. A per-request budget above it (the compaction
    // summary's `0.8 x reserveTokens`, a pinned turn budget) fails
    // provider validation with a HarnessError, so the facade clamps the
    // budget to the advertised ceiling before the request leaves.
    let body = facade_wire_body_for(glm_model_at(8_192, false), 32_000).await;
    assert_eq!(body["max_tokens"], json!(8_192));
    // The catalog default (min(model maxTokens, 32000)) is already at or
    // below the ceiling: an unset budget sends at most the ceiling.
    let body = wire_body_for(glm_model_at(8_192, false)).await;
    assert_eq!(body["max_tokens"], json!(8_192));
    // A request below the ceiling is never raised to it.
    let body = facade_wire_body_for(glm_model_at(8_192, false), 4_096).await;
    assert_eq!(body["max_tokens"], json!(4_096));
    // A model declaring no max output leaves the request alone.
    let body = facade_wire_body_for(glm_model_at(0, false), 32_000).await;
    assert_eq!(body["max_tokens"], json!(32_000));
}
