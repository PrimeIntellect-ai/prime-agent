//! Characterization tests for the Anthropic SSE stream, replayed through a
//! local in-process SSE server.

use serde_json::{json, Map};

use crate::event_stream::AssistantMessageEventExt;
use crate::providers::anthropic::{stream_anthropic, AnthropicOptions};
use crate::types::{
    AssistantContent, CacheRetention, Context, Model, StopReason, StreamOptions, ThinkingContent,
    ToolCall, Usage,
};

#[tokio::test]
#[allow(clippy::too_many_lines)] // one inline SSE script plus a whole-value snapshot of every event
async fn stream_events_snapshot_current_content() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut sse = [
        r#"event: message_start
data: {"type":"message_start","message":{"id":"msg_1","usage":{"input_tokens":1,"output_tokens":2}}}"#,
        r#"event: content_block_start
data: {"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#,
        r#"event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"think"}}"#,
        r#"event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig"}}"#,
        r#"event: content_block_stop
data: {"type":"content_block_stop","index":0}"#,
        r#"event: content_block_start
data: {"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"t1","name":"lookup","input":{}}}"#,
        r#"event: content_block_delta
data: {"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"a\":1}"}}"#,
        r#"event: content_block_stop
data: {"type":"content_block_stop","index":1}"#,
        r#"event: message_delta
data: {"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":5}}"#,
        r#"event: message_stop
data: {"type":"message_stop"}"#,
    ]
    .join("\n\n");
    sse.push_str("\n\n");
    tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = vec![0; 8192];
        let _ = socket.read(&mut request).await.unwrap();
        socket
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{sse}",
                    sse.len()
                )
                .as_bytes(),
            )
            .await
            .unwrap();
    });
    let model: Model = serde_json::from_value(json!({
        "id": "claude-test", "name": "Claude Test", "api": "anthropic-messages",
        "provider": "anthropic", "baseUrl": format!("http://{addr}"), "reasoning": false,
        "input": ["text"],
        "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
        "contextWindow": 128_000, "maxTokens": 8192
    }))
    .unwrap();
    let options = AnthropicOptions::from_base(StreamOptions {
        api_key: Some("sk-ant-api-test".into()),
        ..Default::default()
    });
    let mut reader = stream_anthropic(
        &model,
        &Context {
            system_prompt: None,
            messages: vec![],
            tools: None,
        },
        Some(&options),
    );
    let mut events = Vec::new();
    while let Some(event) = reader.next_event().await {
        events.push(event);
    }

    let thinking_base = ThinkingContent {
        thinking: String::new(),
        thinking_signature: Some(String::new()),
        redacted: None,
        rest: Map::default(),
    };
    let thinking_delta = AssistantContent::Thinking(ThinkingContent {
        thinking: "think".into(),
        ..thinking_base.clone()
    });
    let thinking_signed = AssistantContent::Thinking(ThinkingContent {
        thinking: "think".into(),
        thinking_signature: Some("sig".into()),
        ..thinking_base.clone()
    });
    let tool_call_base = ToolCall {
        id: "t1".into(),
        name: "lookup".into(),
        arguments: Map::default(),
        thought_signature: None,
        rest: Map::default(),
    };
    let tool_call_args = AssistantContent::ToolCall(ToolCall {
        arguments: json!({"a": 1}).as_object().cloned().unwrap(),
        ..tool_call_base.clone()
    });
    assert_eq!(
        events
            .iter()
            .map(|event| (event.event_type(), event.partial().content.clone()))
            .collect::<Vec<_>>(),
        vec![
            ("start", vec![]),
            (
                "thinking_start",
                vec![AssistantContent::Thinking(thinking_base)]
            ),
            ("thinking_delta", vec![thinking_delta]),
            ("thinking_end", vec![thinking_signed.clone()]),
            (
                "toolcall_start",
                vec![
                    thinking_signed.clone(),
                    AssistantContent::ToolCall(tool_call_base),
                ],
            ),
            (
                "toolcall_delta",
                vec![thinking_signed.clone(), tool_call_args.clone()]
            ),
            (
                "toolcall_end",
                vec![thinking_signed.clone(), tool_call_args.clone()]
            ),
            ("done", vec![thinking_signed, tool_call_args]),
        ]
    );
    assert_eq!(
        events.last().unwrap().partial().stop_reason,
        StopReason::ToolUse
    );
}

/// Serve one SSE script for the provider's messages POST and hand the
/// captured request head back to the caller (the one-request mock-server
/// harness above, plus the capture).
async fn serve_sse_capturing_head(
    sse: String,
) -> (std::net::SocketAddr, tokio::sync::oneshot::Receiver<String>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (head_tx, head_rx) = tokio::sync::oneshot::channel::<String>();
    tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut captured = String::new();
        let mut buffer = [0u8; 4096];
        loop {
            let read = socket.read(&mut buffer).await.unwrap();
            if read == 0 {
                break;
            }
            captured.push_str(&String::from_utf8_lossy(&buffer[..read]));
            if captured.contains("\r\n\r\n") {
                break;
            }
        }
        let _ = head_tx.send(captured);
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{sse}",
            sse.len()
        );
        socket.write_all(response.as_bytes()).await.unwrap();
    });
    (addr, head_rx)
}

/// The values of one wire header, case-insensitive on the name (HTTP/1.1
/// headers are case-insensitive; a duplicated header shows up twice).
fn wire_header_values(head: &str, name: &str) -> Vec<String> {
    head.lines()
        .skip(1) // the request line: POST /v1/messages HTTP/1.1
        .filter_map(|line| line.split_once(':'))
        .filter(|(key, _)| key.trim().eq_ignore_ascii_case(name))
        .map(|(_, value)| value.trim().to_string())
        .collect()
}

/// Stream the provider against the mock to completion and return the
/// request head it put on the wire.
async fn stream_capture_head(
    options_headers: Option<std::collections::HashMap<String, String>>,
) -> String {
    // The known-green SSE script from the snapshot pin above: a thinking
    // block, a tool call, the delta and stop events.
    let mut sse = [
        r#"event: message_start
data: {"type":"message_start","message":{"id":"msg_1","usage":{"input_tokens":1,"output_tokens":2}}}"#,
        r#"event: content_block_start
data: {"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#,
        r#"event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"think"}}"#,
        r#"event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig"}}"#,
        r#"event: content_block_stop
data: {"type":"content_block_stop","index":0}"#,
        r#"event: content_block_start
data: {"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"t1","name":"lookup","input":{}}}"#,
        r#"event: content_block_delta
data: {"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"a\":1}"}}"#,
        r#"event: content_block_stop
data: {"type":"content_block_stop","index":1}"#,
        r#"event: message_delta
data: {"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":5}}"#,
        r#"event: message_stop
data: {"type":"message_stop"}"#,
    ]
    .join("\n\n");
    sse.push_str("\n\n");

    let (addr, head_rx) = serve_sse_capturing_head(sse).await;
    let model: Model = serde_json::from_value(json!({
        "id": "claude-test", "name": "Claude Test", "api": "anthropic-messages",
        "provider": "anthropic", "baseUrl": format!("http://{addr}"), "reasoning": false,
        "input": ["text"],
        "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
        "contextWindow": 128_000, "maxTokens": 8192
    }))
    .unwrap();
    let options = AnthropicOptions::from_base(StreamOptions {
        api_key: Some("sk-ant-api-test".into()),
        headers: options_headers,
        ..Default::default()
    });
    let mut reader = stream_anthropic(
        &model,
        &Context {
            system_prompt: None,
            messages: vec![],
            tools: None,
        },
        Some(&options),
    );
    while (reader.next_event().await).is_some() {}

    let captured = head_rx.await.unwrap();
    captured
        .split("\r\n\r\n")
        .next()
        .unwrap_or(&captured)
        .to_string()
}

/// Discussion #4453: `message_start` reports the usage counters inside `message.usage` (never flat
/// on `message`), and a later `message_delta` that only repeats `output_tokens` must not lose the
/// startup input and cache counts. The SSE script is Anthropic's documented basic streaming
/// example, extended with startup cache counts.
#[tokio::test]
async fn message_start_usage_is_read_from_message_usage() {
    let mut sse = [
        r#"event: message_start
data: {"type":"message_start","message":{"id":"msg_usage","usage":{"input_tokens":25,"output_tokens":1,"cache_read_input_tokens":100,"cache_creation_input_tokens":200}}}"#,
        r#"event: message_delta
data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":15}}"#,
        r#"event: message_stop
data: {"type":"message_stop"}"#,
    ]
    .join("\n\n");
    sse.push_str("\n\n");

    let usage = stream_final_usage(sse, None).await;
    assert_eq!(
        (
            usage.input,
            usage.output,
            usage.cache_read,
            usage.cache_write,
            usage.total_tokens
        ),
        (25, 15, 100, 200, 340)
    );
    // Configured rates ($3/M input, $15/M output, $0.30/M cache read, $3.75/M cache write).
    assert!((usage.cost.input.as_f64() - 0.000_075).abs() < 1e-12);
    assert!((usage.cost.output.as_f64() - 0.000_225).abs() < 1e-12);
    assert!((usage.cost.cache_read.as_f64() - 0.000_03).abs() < 1e-12);
    assert!((usage.cost.cache_write.as_f64() - 0.000_75).abs() < 1e-12);
    assert!((usage.cost.total.as_f64() - 0.001_08).abs() < 1e-12);
}

/// Discussion #4453: the `cache_creation` 5m/1h breakdown is nested inside `message.usage` too.
/// With cache retention on and standard Anthropic cache pricing, the split blends the cache-write
/// rate applied to `cache_creation_input_tokens`.
#[tokio::test]
async fn message_start_cache_creation_breakdown_blends_write_rate() {
    let mut sse = [
        r#"event: message_start
data: {"type":"message_start","message":{"id":"msg_cache","usage":{"input_tokens":2048,"output_tokens":503,"cache_read_input_tokens":1800,"cache_creation_input_tokens":248,"cache_creation":{"ephemeral_5m_input_tokens":148,"ephemeral_1h_input_tokens":100}}}}"#,
        r#"event: message_stop
data: {"type":"message_stop"}"#,
    ]
    .join("\n\n");
    sse.push_str("\n\n");

    let usage = stream_final_usage(sse, Some(CacheRetention::Short)).await;
    assert_eq!(
        (
            usage.input,
            usage.output,
            usage.cache_read,
            usage.cache_write
        ),
        (2048, 503, 1800, 248)
    );
    // Blended write rate: $3/M * (148 * 1.25 + 100 * 2) / 248 = $4.657258.../M on 248 tokens.
    let blended_write = 3.0 * (148.0 * 1.25 + 100.0 * 2.0) / 248.0;
    assert!(
        (usage.cost.cache_write.as_f64() - 248.0 * blended_write / 1_000_000.0).abs() < 1e-12,
        "cache write cost {}",
        usage.cost.cache_write.as_f64()
    );
    assert!((usage.cost.total.as_f64() - 0.015_384).abs() < 1e-9);
}

/// Stream one SSE script against a priced Claude model to completion and return the final usage.
async fn stream_final_usage(sse: String, cache_retention: Option<CacheRetention>) -> Usage {
    let (addr, _head_rx) = serve_sse_capturing_head(sse).await;
    let model: Model = serde_json::from_value(json!({
        "id": "claude-test", "name": "Claude Test", "api": "anthropic-messages",
        "provider": "anthropic", "baseUrl": format!("http://{addr}"), "reasoning": false,
        "input": ["text"],
        "cost": {"input": 3, "output": 15, "cacheRead": 0.3, "cacheWrite": 3.75},
        "contextWindow": 128_000, "maxTokens": 8192
    }))
    .unwrap();
    let options = AnthropicOptions::from_base(StreamOptions {
        api_key: Some("sk-ant-api-test".into()),
        cache_retention,
        ..Default::default()
    });
    let mut reader = stream_anthropic(
        &model,
        &Context {
            system_prompt: None,
            messages: vec![],
            tools: None,
        },
        Some(&options),
    );
    let mut final_usage = None;
    while let Some(event) = reader.next_event().await {
        final_usage = Some(event.partial().usage);
    }
    final_usage.expect("at least one event")
}
/// The messages POST carries exactly one `content-type: application/json`
/// label; a strict anthropic-compatible frontend 400s without it.
#[tokio::test]
async fn wire_carries_one_content_type_application_json() {
    let head = stream_capture_head(None).await;
    assert_eq!(
        wire_header_values(&head, "content-type"),
        vec!["application/json"],
        "the wire head: {head}"
    );
}

/// A caller-configured content-type (stream-options headers) still wins:
/// the transport stamps its label only when the caller did not provide
/// one, and it never duplicates the header.
#[tokio::test]
async fn wire_caller_content_type_override_wins() {
    let headers = std::collections::HashMap::from([(
        "Content-Type".to_string(),
        "application/vnd.anthropic+json".to_string(),
    )]);
    let head = stream_capture_head(Some(headers)).await;
    assert_eq!(
        wire_header_values(&head, "content-type"),
        vec!["application/vnd.anthropic+json"],
        "the wire head: {head}"
    );
}
