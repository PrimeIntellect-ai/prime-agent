use super::terminal::RESPONSES_ERROR_RAW_SNIPPET_BYTES;
use super::*;
use crate::event_stream::{create_assistant_message_event_stream, initial_assistant_message};
use crate::providers::openai_responses_shared::{
    convert_responses_messages, ConvertResponsesMessagesOptions, OPENAI_TOOL_CALL_PROVIDERS,
};
use crate::types::Usage;
use crate::types::{Context, Message};
use crate::utils_inner::stream_failure::StreamFailureKind;

fn error_event_stream_failure(event: &Value) -> StreamFailureError {
    let model: Model = serde_json::from_value(json!({
        "id": "gpt-5", "name": "GPT-5", "provider": "openai", "api": "openai-responses",
        "baseUrl": "https://unused.invalid", "reasoning": true, "input": ["text"],
        "contextWindow": 10000, "maxTokens": 100,
        "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0}
    }))
    .unwrap();
    let mut output = initial_assistant_message(&model.api, &model.provider, &model.id);
    let (writer, _stream) = create_assistant_message_event_stream();
    let mut processor = ResponsesStreamProcessor::new(
        &model,
        &mut output,
        &writer,
        ResponsesStreamHooks::default(),
    );
    match processor.handle_event(event) {
        Err(ProviderError::StreamFailure(failure)) => failure,
        other => panic!("expected a stream failure, got {other:?}"),
    }
}

#[test]
fn error_event_with_string_code_and_message_keeps_the_diagnostic() {
    let failure = error_event_stream_failure(&json!({
        "type": "error",
        "code": "server_error",
        "message": "The server had an error while processing your request."
    }));
    assert_eq!(
        failure.message,
        "Error Code server_error: The server had an error while processing your request."
    );
    assert_eq!(
        failure.info.provider_error_type.as_deref(),
        Some("server_error")
    );
    assert_eq!(failure.info.kind, StreamFailureKind::ServerError);
    assert_eq!(failure.info.raw, None);
}

#[test]
fn error_event_with_nested_error_fields_preserves_code_and_message() {
    let failure = error_event_stream_failure(&json!({
        "type": "error",
        "error": {"code": 429, "message": "Rate limit exceeded", "type": "rate_limit_error"}
    }));
    assert_eq!(
        failure.message,
        "Error Code 429: Rate limit exceeded (type rate_limit_error)"
    );
    assert_eq!(failure.info.provider_error_type.as_deref(), Some("429"));
    assert_eq!(failure.info.raw, None);
}

#[test]
fn error_event_with_a_numeric_code_is_not_blank() {
    let failure = error_event_stream_failure(&json!({
        "type": "error",
        "code": 429,
        "message": "Too many requests"
    }));
    assert_eq!(failure.message, "Error Code 429: Too many requests");
    assert_eq!(failure.info.provider_error_type.as_deref(), Some("429"));
}

#[test]
fn error_event_with_only_a_nested_type_reports_it() {
    let failure = error_event_stream_failure(&json!({
        "type": "error",
        "error": {"type": "insufficient_quota"}
    }));
    assert_eq!(failure.message, "Error type insufficient_quota");
    assert_eq!(
        failure.info.provider_error_type.as_deref(),
        Some("insufficient_quota")
    );
}

#[test]
fn error_event_with_param_appends_it() {
    let failure = error_event_stream_failure(&json!({
        "type": "error",
        "code": "invalid_request_error",
        "message": "Invalid value for messages",
        "param": "messages"
    }));
    assert_eq!(
        failure.message,
        "Error Code invalid_request_error: Invalid value for messages (param messages)"
    );
}

#[test]
fn error_event_with_no_code_or_message_falls_back_to_the_raw_event() {
    let failure = error_event_stream_failure(&json!({"type": "error"}));
    assert_eq!(
        failure.message,
        "Error event with no code or message: {\"type\":\"error\"}"
    );
    assert_eq!(failure.info.raw.as_deref(), Some("{\"type\":\"error\"}"));
    assert_eq!(failure.info.provider_error_type, None);
}

#[test]
fn error_event_with_blank_and_nested_empty_fields_falls_back_to_the_raw_event() {
    let failure = error_event_stream_failure(&json!({
        "type": "error",
        "code": null,
        "message": null,
        "error": {}
    }));
    assert!(
        failure
            .message
            .starts_with("Error event with no code or message: "),
        "the diagnostic is never blank: {}",
        failure.message
    );
    assert!(
        failure.message.contains("\"error\":{}"),
        "{}",
        failure.message
    );
    assert!(failure.info.raw.is_some());
}

#[test]
fn error_event_with_a_numeric_code_classifies_via_the_status_arm() {
    let failure = error_event_stream_failure(&json!({
        "type": "error",
        "code": 429,
        "message": "Too many requests"
    }));
    assert_eq!(failure.info.kind, StreamFailureKind::RateLimit);
    assert_eq!(failure.info.provider_error_type.as_deref(), Some("429"));
    assert_eq!(failure.info.status, Some(429));

    let failure = error_event_stream_failure(&json!({
        "type": "error",
        "code": 500,
        "message": "Internal server error"
    }));
    assert_eq!(failure.info.kind, StreamFailureKind::ServerError);
    assert_eq!(failure.info.status, Some(500));
}

#[test]
fn error_event_with_a_non_http_numeric_code_stays_unclassified() {
    let failure = error_event_stream_failure(&json!({
        "type": "error",
        "code": 1001,
        "message": "gateway session expired"
    }));
    assert_eq!(failure.info.kind, StreamFailureKind::Unknown);
    assert_eq!(failure.info.status, None);
    assert_eq!(failure.info.provider_error_type.as_deref(), Some("1001"));
}

#[test]
fn error_event_classifies_from_a_nested_type_when_the_code_does_not() {
    let failure = error_event_stream_failure(&json!({
        "type": "error",
        "error": {"code": "upstream_error", "message": "slow down", "type": "rate_limit_error"}
    }));
    assert_eq!(
        failure.message,
        "Error Code upstream_error: slow down (type rate_limit_error)"
    );
    assert_eq!(failure.info.kind, StreamFailureKind::RateLimit);
}

#[test]
fn error_event_raw_fallback_is_bounded_to_512_bytes() {
    let failure = error_event_stream_failure(&json!({
        "type": "error",
        "event_id": "x".repeat(4096)
    }));
    let snippet = failure
        .info
        .raw
        .as_deref()
        .expect("the redacted fallback is retained");
    assert!(
        snippet.len() <= RESPONSES_ERROR_RAW_SNIPPET_BYTES + '\u{2026}'.len_utf8(),
        "the snippet stays bounded: {} bytes",
        snippet.len()
    );
    assert!(snippet.ends_with('\u{2026}'), "{snippet}");
}

#[test]
fn error_event_fallback_redacts_unrecognized_fields() {
    let opaque_top = "SYNTHETIC_TOP_OPAQUE_MARKER_4551";
    let opaque_nested = "SYNTHETIC_NESTED_OPAQUE_MARKER_4551";
    let failure = error_event_stream_failure(&json!({
        "type": "error",
        "event_id": "evt_safe_4551",
        "sequence_number": 7,
        "unrecognized_header": opaque_top,
        "error": {
            "status": 502,
            "opaque_payload": opaque_nested,
        }
    }));
    assert!(
        failure
            .message
            .starts_with("Error event with no code or message: "),
        "diagnostic must stay nonblank: {}",
        failure.message
    );
    assert!(
        failure.message.contains("evt_safe_4551"),
        "allowlisted event_id retained: {}",
        failure.message
    );
    assert!(
        failure.message.contains("\"sequence_number\":7"),
        "allowlisted sequence_number retained: {}",
        failure.message
    );
    assert!(
        failure.message.contains("\"status\":502"),
        "allowlisted nested status retained: {}",
        failure.message
    );
    let raw = failure
        .info
        .raw
        .as_deref()
        .expect("redacted raw fallback present");
    for (label, forbidden) in [
        ("top-level value", opaque_top),
        ("nested value", opaque_nested),
        ("top-level key", "unrecognized_header"),
        ("nested key", "opaque_payload"),
    ] {
        assert!(
            !failure.message.contains(forbidden),
            "message leaked unrecognized {label}"
        );
        assert!(
            !raw.contains(forbidden),
            "info.raw leaked unrecognized {label}"
        );
    }
}

#[test]
fn completed_reasoning_is_preserved_for_replay() {
    let model: Model = serde_json::from_value(json!({
        "id": "gpt-5", "name": "GPT-5", "provider": "openai", "api": "openai-responses",
        "baseUrl": "https://unused.invalid", "reasoning": true, "input": ["text"],
        "contextWindow": 10000, "maxTokens": 100,
        "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0}
    }))
    .unwrap();
    let mut output = initial_assistant_message(&model.api, &model.provider, &model.id);
    let (writer, _stream) = create_assistant_message_event_stream();
    let reasoning = json!({
        "id": "rs_test", "type": "reasoning", "status": "completed",
        "summary": [{"type": "summary_text", "text": "A reasoning summary."}],
        "encrypted_content": "opaque-reasoning"
    });
    {
        let mut processor = ResponsesStreamProcessor::new(
            &model,
            &mut output,
            &writer,
            ResponsesStreamHooks::default(),
        );
        for event in [
            json!({"type": "response.output_item.added", "output_index": 0,
                "item": {"id": "rs_test", "type": "reasoning", "summary": []}}),
            json!({"type": "response.reasoning_summary_text.delta", "output_index": 0,
                "summary_index": 0, "delta": "A reasoning summary."}),
            json!({"type": "response.output_item.done", "output_index": 0, "item": reasoning}),
        ] {
            processor.handle_event(&event).unwrap();
        }
    }
    let replay = convert_responses_messages(
        &model,
        &Context {
            system_prompt: None,
            messages: vec![Message::Assistant(output)],
            tools: None,
        },
        &OPENAI_TOOL_CALL_PROVIDERS,
        ConvertResponsesMessagesOptions::default(),
    );
    assert_eq!(replay, vec![reasoning]);
}

#[test]
fn function_call_done_keeps_accumulated_arguments() {
    let model: Model = serde_json::from_value(json!({
        "id": "gpt-5", "name": "GPT-5", "provider": "openai", "api": "openai-responses",
        "baseUrl": "https://unused.invalid", "reasoning": true, "input": ["text"],
        "contextWindow": 10000, "maxTokens": 100,
        "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0}
    }))
    .unwrap();
    let mut output = initial_assistant_message(&model.api, &model.provider, &model.id);
    let (writer, _stream) = create_assistant_message_event_stream();
    {
        let mut processor = ResponsesStreamProcessor::new(
            &model,
            &mut output,
            &writer,
            ResponsesStreamHooks::default(),
        );
        for event in [
            json!({"type": "response.output_item.added", "output_index": 0,
                "item": {"id": "fc_test", "type": "function_call", "call_id": "call_test",
                    "name": "get_weather", "arguments": ""}}),
            json!({"type": "response.function_call_arguments.delta", "output_index": 0,
                "delta": "{\"city\":\"Par"}),
            json!({"type": "response.function_call_arguments.delta", "output_index": 0,
                "delta": "is\"}"}),
            json!({"type": "response.output_item.done", "output_index": 0,
                "item": {"id": "fc_test", "type": "function_call", "call_id": "call_test",
                    "name": "get_weather", "arguments": ""}}),
        ] {
            processor.handle_event(&event).unwrap();
        }
    }
    match &output.content[0] {
        AssistantContent::ToolCall(tool_call) => {
            assert_eq!(tool_call.name, "get_weather");
            assert_eq!(
                tool_call.arguments,
                json!({"city": "Paris"}).as_object().cloned().unwrap()
            );
        }
        other => panic!("expected tool call, got {other:?}"),
    }
}

#[tokio::test]
async fn reasoning_summary_text_delta_lazily_initializes_missing_part_and_text() {
    let model: Model = serde_json::from_value(json!({
        "id": "gpt-5", "name": "GPT-5", "provider": "openai", "api": "openai-responses",
        "baseUrl": "https://unused.invalid", "reasoning": true, "input": ["text"],
        "contextWindow": 10000, "maxTokens": 100,
        "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0}
    }))
    .unwrap();

    // Case 1: delta arrives before any `response.reasoning_summary_part.added`.
    let mut output = initial_assistant_message(&model.api, &model.provider, &model.id);
    let (writer, stream) = create_assistant_message_event_stream();
    {
        let mut processor = ResponsesStreamProcessor::new(
            &model,
            &mut output,
            &writer,
            ResponsesStreamHooks::default(),
        );
        for event in [
            json!({"type": "response.output_item.added", "output_index": 0,
                "item": {"id": "rs_1", "type": "reasoning", "summary": []}}),
            json!({"type": "response.reasoning_summary_text.delta", "output_index": 0,
                "summary_index": 0, "delta": "First "}),
            json!({"type": "response.reasoning_summary_text.delta", "output_index": 0,
                "summary_index": 0, "delta": "thought."}),
        ] {
            processor.handle_event(&event).unwrap();
        }
    }
    writer.end(Some(output.clone()));
    let deltas: Vec<String> = stream
        .collect()
        .await
        .into_iter()
        .filter_map(|event| match event {
            AssistantMessageEvent::ThinkingDelta { delta, .. } => Some(delta),
            _ => None,
        })
        .collect();
    assert_eq!(deltas, vec!["First ", "thought."]);
    match &output.content[0] {
        AssistantContent::Thinking(block) => assert_eq!(block.thinking, "First thought."),
        other => panic!("expected thinking block, got {other:?}"),
    }

    // Case 2: `reasoning_summary_part.added` omits `"text"`.
    let mut output = initial_assistant_message(&model.api, &model.provider, &model.id);
    let (writer, stream) = create_assistant_message_event_stream();
    {
        let mut processor = ResponsesStreamProcessor::new(
            &model,
            &mut output,
            &writer,
            ResponsesStreamHooks::default(),
        );
        for event in [
            json!({"type": "response.output_item.added", "output_index": 0,
                "item": {"id": "rs_2", "type": "reasoning"}}),
            json!({"type": "response.reasoning_summary_part.added", "output_index": 0,
                "part": {"type": "summary_text"}}),
            json!({"type": "response.reasoning_summary_text.delta", "output_index": 0,
                "summary_index": 0, "delta": "Second thought."}),
        ] {
            processor.handle_event(&event).unwrap();
        }
    }
    writer.end(Some(output.clone()));
    let deltas: Vec<String> = stream
        .collect()
        .await
        .into_iter()
        .filter_map(|event| match event {
            AssistantMessageEvent::ThinkingDelta { delta, .. } => Some(delta),
            _ => None,
        })
        .collect();
    assert_eq!(deltas, vec!["Second thought."]);
    match &output.content[0] {
        AssistantContent::Thinking(block) => assert_eq!(block.thinking, "Second thought."),
        other => panic!("expected thinking block, got {other:?}"),
    }
}

/// Discussion #4451: a terminal response reports cache reads and cache writes in
/// `input_tokens_details`, both included in `input_tokens`; each bucket is priced at its own
/// configured rate instead of billing writes as ordinary input.
#[test]
fn completed_usage_prices_reported_cache_reads_and_writes() {
    let model: Model = serde_json::from_value(json!({
        "id": "gpt-5", "name": "GPT-5", "provider": "openai", "api": "openai-responses",
        "baseUrl": "https://unused.invalid", "reasoning": false, "input": ["text"],
        "contextWindow": 10000, "maxTokens": 100,
        "cost": {"input": 2, "output": 0, "cacheRead": 0.1, "cacheWrite": 2.5}
    }))
    .unwrap();
    let mut output = initial_assistant_message(&model.api, &model.provider, &model.id);
    let (writer, _stream) = create_assistant_message_event_stream();
    {
        let mut processor = ResponsesStreamProcessor::new(
            &model,
            &mut output,
            &writer,
            ResponsesStreamHooks::default(),
        );
        processor
            .handle_event(&json!({
                "type": "response.completed",
                "response": {
                    "id": "resp_usage",
                    "usage": {
                        "input_tokens": 12000,
                        "output_tokens": 100,
                        "total_tokens": 12100,
                        "input_tokens_details": {"cached_tokens": 4000, "cache_write_tokens": 7000}
                    }
                }
            }))
            .unwrap();
    }
    assert_eq!(
        (
            output.usage.input,
            output.usage.cache_read,
            output.usage.cache_write,
            output.usage.output
        ),
        (1000, 4000, 7000, 100)
    );
    assert_eq!(output.usage.total_tokens, 12100);
    // $2/M ordinary + $0.10/M reads + $2.50/M writes on the input side = $0.01990.
    assert!((output.usage.cost.input.as_f64() - 0.002).abs() < 1e-12);
    assert!((output.usage.cost.cache_read.as_f64() - 0.000_4).abs() < 1e-12);
    assert!((output.usage.cost.cache_write.as_f64() - 0.017_5).abs() < 1e-12);
    assert!((output.usage.cost.total.as_f64() - 0.019_9).abs() < 1e-12);
}

/// Discussion #4501: a `response.failed` event can still carry billed usage; the stream
/// error surfaces unchanged while the message keeps the reported buckets and their
/// configured-rate cost.
#[test]
fn failed_response_retains_reported_usage_on_stream_error() {
    let model: Model = serde_json::from_value(json!({
        "id": "gpt-5", "name": "GPT-5", "provider": "openai", "api": "openai-responses",
        "baseUrl": "https://unused.invalid", "reasoning": false, "input": ["text"],
        "contextWindow": 10000, "maxTokens": 100,
        "cost": {"input": 2, "output": 10, "cacheRead": 0.1, "cacheWrite": 2.5}
    }))
    .unwrap();
    let mut output = initial_assistant_message(&model.api, &model.provider, &model.id);
    let (writer, _stream) = create_assistant_message_event_stream();
    {
        let mut processor = ResponsesStreamProcessor::new(
            &model,
            &mut output,
            &writer,
            ResponsesStreamHooks::default(),
        );
        let result = processor.handle_event(&json!({
            "type": "response.failed",
            "sequence_number": 1,
            "response": {
                "id": "resp_fixture",
                "status": "failed",
                "error": {"code": "server_error", "message": "fixture failure"},
                "usage": {
                    "input_tokens": 1000,
                    "input_tokens_details": {"cached_tokens": 200, "cache_write_tokens": 100},
                    "output_tokens": 50,
                    "output_tokens_details": {"reasoning_tokens": 0},
                    "total_tokens": 1050
                }
            }
        }));
        let Err(ProviderError::StreamFailure(failure)) = result else {
            panic!("expected a stream failure");
        };
        assert_eq!(failure.message, "server_error: fixture failure");
    }
    // 700 ordinary input, 200 cache reads, 100 cache writes, 50 output (#4451 split).
    assert_eq!(
        (
            output.usage.input,
            output.usage.cache_read,
            output.usage.cache_write,
            output.usage.output
        ),
        (700, 200, 100, 50)
    );
    assert_eq!(output.usage.total_tokens, 1050);
    // $2/M input + $10/M output + $0.10/M reads + $2.50/M writes = $0.00217.
    assert!((output.usage.cost.total.as_f64() - 0.00217).abs() < 1e-12);
}

/// Discussion #4501: a failed event without a usage object invents none.
#[test]
fn failed_response_without_usage_invents_nothing() {
    let model: Model = serde_json::from_value(json!({
        "id": "gpt-5", "name": "GPT-5", "provider": "openai", "api": "openai-responses",
        "baseUrl": "https://unused.invalid", "reasoning": false, "input": ["text"],
        "contextWindow": 10000, "maxTokens": 100,
        "cost": {"input": 2, "output": 10, "cacheRead": 0.1, "cacheWrite": 2.5}
    }))
    .unwrap();
    for response in [
        json!({"id": "resp_a", "status": "failed",
               "error": {"code": "server_error", "message": "fixture failure"}}),
        json!({"id": "resp_b", "status": "failed", "usage": null,
               "error": {"code": "server_error", "message": "fixture failure"}}),
    ] {
        let mut output = initial_assistant_message(&model.api, &model.provider, &model.id);
        let (writer, _stream) = create_assistant_message_event_stream();
        let mut processor = ResponsesStreamProcessor::new(
            &model,
            &mut output,
            &writer,
            ResponsesStreamHooks::default(),
        );
        let result = processor.handle_event(&json!({
            "type": "response.failed", "response": response
        }));
        assert!(
            matches!(result, Err(ProviderError::StreamFailure(_))),
            "the stream error still surfaces"
        );
        assert_eq!(output.usage, Usage::default(), "no usage must be invented");
    }
}
