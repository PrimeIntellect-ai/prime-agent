//! The stream-drop pins: the SSE fixtures whose response body ends without
//! the protocol's terminal marker, the in-stream error chunk, and the
//! healthy shapes that must never classify as drops.
//!
//! The silent lane-death class: the provider (the internal glm-5.3 route)
//! ends the response stream mid-block — no stop signal (`finish_reason`),
//! no `[DONE]` marker, no error frame — and the turn must not settle as a
//! completed message. Each dropped shape pins the retryable `stream_drop`
//! failure; each healthy shape pins no drop.

use super::*;
use crate::event_stream::AssistantMessageEventExt;
use serde_json::Value;
use std::net::SocketAddr;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Serve one SSE response body for the provider's POST and return the
/// bound address (one connection per spawned server).
async fn serve_sse(body: String) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = vec![0u8; 8192];
        let _ = socket.read(&mut request).await.unwrap();
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        socket.write_all(response.as_bytes()).await.unwrap();
    });
    addr
}

async fn stream_events(body: String) -> (Vec<&'static str>, AssistantMessageEvent) {
    let addr = serve_sse(body).await;
    let model: Model = serde_json::from_value(json!({
        "id": "glm-test", "name": "GLM test", "api": "openai-completions",
        "provider": "prime-inference", "baseUrl": format!("http://{addr}"),
        "reasoning": true, "input": ["text"],
        "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
        "contextWindow": 131_072, "maxTokens": 8192,
    }))
    .expect("test model");
    let options = OpenAICompletionsOptions::from_base(crate::types::StreamOptions {
        api_key: Some("test".into()),
        ..Default::default()
    });
    let mut reader = stream_openai_completions(
        &model,
        &Context {
            system_prompt: None,
            messages: vec![],
            tools: None,
        },
        Some(&options),
    );
    let mut event_types = Vec::new();
    loop {
        let Some(event) = reader.next_event().await else {
            panic!("stream ended without a terminal event");
        };
        if event.is_terminal() {
            return (event_types, event);
        }
        event_types.push(event.event_type());
    }
}

fn failure_kind(message: &AssistantMessage) -> Option<String> {
    message
        .diagnostics
        .as_ref()?
        .iter()
        .find(|diagnostic| diagnostic.type_ == "provider_stream_failure")
        .and_then(|diagnostic| diagnostic.details.as_ref())
        .and_then(|details| details.get("kind"))
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn thinking_text(message: &AssistantMessage) -> Option<String> {
    match message.content.first() {
        Some(AssistantContent::Thinking(ThinkingContent { thinking, .. })) => {
            Some(thinking.clone())
        }
        _ => None,
    }
}

const THINKING_DELTA: &str = "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"model\":\"glm-test\",\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"Let me work through this step by step. First I\"},\"finish_reason\":null}]}\n\n";

const TEXT_DELTA: &str = "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"model\":\"glm-test\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Here is the first half of\"},\"finish_reason\":null}]}\n\n";

const FINISH: &str = "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"model\":\"glm-test\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n";

const DONE: &str = "data: [DONE]\n\n";

#[tokio::test]
async fn a_stream_dropped_mid_thinking_classifies_as_stream_drop() {
    let (event_types, terminal) = stream_events(THINKING_DELTA.to_string()).await;
    let AssistantMessageEvent::Error { error, .. } = terminal else {
        panic!("a dropped stream must terminate with an error event");
    };
    assert_eq!(
        error.stop_reason,
        StopReason::Error,
        "events: {event_types:?}"
    );
    let error_message = error.error_message.as_deref().unwrap_or_default();
    assert!(error_message.contains("stream_drop"), "{error_message}");
    assert!(error_message.contains("thinking block"), "{error_message}");
    assert_eq!(failure_kind(&error).as_deref(), Some("stream_drop"));
    assert_eq!(
        thinking_text(&error).as_deref(),
        Some("Let me work through this step by step. First I"),
        "the partial thinking block rides the failure"
    );

    let (_, terminal) = stream_events(TEXT_DELTA.to_string()).await;
    let AssistantMessageEvent::Error { error, .. } = terminal else {
        panic!("a dropped stream must terminate with an error event");
    };
    let error_message = error.error_message.as_deref().unwrap_or_default();
    assert!(error_message.contains("text block"), "{error_message}");
    assert_eq!(failure_kind(&error).as_deref(), Some("stream_drop"));
}

#[tokio::test]
async fn an_empty_body_is_a_stream_drop_not_an_empty_turn() {
    let (_, terminal) = stream_events(String::new()).await;
    let AssistantMessageEvent::Error { error, .. } = terminal else {
        panic!("an empty body must terminate with an error event");
    };
    assert_eq!(error.stop_reason, StopReason::Error);
    assert!(error
        .error_message
        .as_deref()
        .unwrap_or_default()
        .contains("before any response content"));
    assert_eq!(failure_kind(&error).as_deref(), Some("stream_drop"));
}

#[tokio::test]
async fn a_finish_reason_or_done_marker_completes() {
    for body in [
        format!("{TEXT_DELTA}{FINISH}"),
        format!("{TEXT_DELTA}{DONE}"),
        format!("{THINKING_DELTA}{FINISH}{DONE}"),
    ] {
        let (_, terminal) = stream_events(body.clone()).await;
        let AssistantMessageEvent::Done { message, .. } = terminal else {
            panic!("the stream must complete: {body}");
        };
        assert_eq!(message.stop_reason, StopReason::Stop);
        assert_eq!(message.error_message, None);
    }
}

/// The Prime Inference rate-limit shape: HTTP 200, then a chunk with no choices and an `error`
/// object. It fails the request as the 429 it stands for (the retryable `rate_limit` kind), also
/// after content streamed, instead of completing an empty turn at the `[DONE]` marker.
const RATE_LIMIT_CHUNK: &str = "data: {\"id\":\"gen-1\",\"object\":\"chat.completion.chunk\",\"model\":\"openai/gpt-6.2-sol\",\"choices\":[],\"error\":{\"code\":429,\"message\":\"Rate limit reached. Please retry shortly.\",\"metadata\":{\"error_type\":\"rate_limit_exceeded\"}}}\n\n";

#[tokio::test]
async fn an_in_stream_error_chunk_fails_the_request_with_its_code() {
    for (body, partial_text) in [
        (format!("{RATE_LIMIT_CHUNK}{DONE}"), None),
        (
            format!("{TEXT_DELTA}{RATE_LIMIT_CHUNK}{DONE}"),
            Some("Here is the first half of"),
        ),
    ] {
        let (_, terminal) = stream_events(body.clone()).await;
        let AssistantMessageEvent::Error { error, .. } = terminal else {
            panic!("an error chunk must terminate with an error event: {body}");
        };
        assert_eq!(error.stop_reason, StopReason::Error);
        assert_eq!(
            error.error_message.as_deref(),
            Some("429 Rate limit reached. Please retry shortly.")
        );
        assert_eq!(failure_kind(&error).as_deref(), Some("rate_limit"));
        let text = error.content.iter().find_map(|block| match block {
            AssistantContent::Text(text) => Some(text.text.as_str()),
            _ => None,
        });
        assert_eq!(text, partial_text);
    }
}

/// Serve the SSE body and hold the connection open: no `Content-Length`,
/// no terminator, no close — body EOF never arrives.
async fn serve_sse_hold_open(body: String) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut socket = socket;
        let mut request = vec![0u8; 8192];
        let _ = socket.read(&mut request).await.unwrap();
        let response = format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n{body}");
        socket.write_all(response.as_bytes()).await.unwrap();
        socket.flush().await.unwrap();
        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
    });
    addr
}

const TOOLCALL_DELTA: &str = r#"data: {"id":"c1","object":"chat.completion.chunk","model":"glm-test","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"ipython","arguments":"{\"code\": \"print(17*23)\"}"}}]},"finish_reason":null}]}

"#;

const TOOLCALLS_FINISH: &str = "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"model\":\"glm-test\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n";

#[tokio::test]
async fn the_done_marker_ends_a_stream_whose_body_stays_open() {
    let body = format!("{TEXT_DELTA}{TOOLCALL_DELTA}{TOOLCALLS_FINISH}{DONE}");
    let addr = serve_sse_hold_open(body).await;
    let model: Model = serde_json::from_value(json!({
        "id": "glm-test", "name": "GLM test", "api": "openai-completions",
        "provider": "prime-inference", "baseUrl": format!("http://{addr}"),
        "reasoning": true, "input": ["text"],
        "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
        "contextWindow": 131_072, "maxTokens": 8192,
    }))
    .expect("test model");
    let options = OpenAICompletionsOptions::from_base(crate::types::StreamOptions {
        api_key: Some("test".into()),
        ..Default::default()
    });
    let mut reader = stream_openai_completions(
        &model,
        &Context {
            system_prompt: None,
            messages: vec![],
            tools: None,
        },
        Some(&options),
    );
    let terminal = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let event = reader
                .next_event()
                .await
                .expect("stream events while the body is held open");
            if event.is_terminal() {
                return event;
            }
        }
    })
    .await
    .expect("the [DONE] marker ends the stream; body EOF never arrives");
    let AssistantMessageEvent::Done { message, .. } = terminal else {
        panic!("a marker-terminated stream must complete, not error");
    };
    assert_eq!(message.stop_reason, StopReason::ToolUse);
    assert_eq!(message.error_message, None);
    assert!(message
        .content
        .iter()
        .any(|block| matches!(block, AssistantContent::ToolCall(call) if call.name == "ipython")));
}
