//! `OpenAI` Completions streaming core: chunk-driven block state
//! (`text/thinking/toolcalls/reasoning_details`), SSE decoding, and the provider stream function.

use std::collections::HashMap;

use serde_json::{json, Map, Value};

use crate::cache_pricing::{get_anthropic_cache_write_cost, has_standard_anthropic_cache_pricing};
use crate::env_api_keys::get_env_api_key;
use crate::event_stream::{
    create_assistant_message_event_stream, AssistantMessageEvent, AssistantMessageEventStream,
    AssistantMessageEventWriter,
};
use crate::providers::openai_completions::convert::{map_stop_reason, parse_chunk_usage};
use crate::providers::openai_completions::errors::{
    openai_http_error, openai_stream_error, openrouter_raw_metadata,
};
use crate::providers::openai_completions::get_compat_cache_control;
use crate::providers::openai_completions::params::{build_headers, build_params};
use crate::providers::openai_completions::{
    encode_reasoning_details, encode_tool_call_extra_content, get_compat, resolve_cache_retention,
    OpenAICompletionsOptions, REASONING_FIELDS,
};
use crate::providers::openai_responses_hooks::apply_service_tier_pricing;
use crate::providers::transform_messages::repair_unnamed_tool_calls;
use crate::types::{
    done_reason, error_reason, AssistantContent, AssistantMessage, CacheRetention, Context, Model,
    StopReason, TextContent, ThinkingContent, ToolCall, Usage,
};
use crate::utils_inner::http::{send, HttpResponse, RequestOptions};
use crate::utils_inner::json_parse::{
    parse_json_with_repair, parse_streaming_json, StreamingJsonAccumulator,
};
use crate::utils_inner::sse::{ServerSentEvent, SseDecoder};
use crate::utils_inner::stream_failure::{
    record_stream_failure, stream_drop_failure, OpenStreamBlock, ProviderError,
};

struct StreamingState {
    output: AssistantMessage,
    text_block: Option<usize>,
    thinking_block: Option<usize>,
    tool_call_blocks_by_index: HashMap<u64, usize>,
    tool_call_blocks_by_id: HashMap<String, usize>,
    tool_call_partial_args: HashMap<usize, StreamingJsonAccumulator>,
    reasoning_details: Vec<(u64, Map<String, Value>)>,
    next_reasoning_details_index: u64,
    reasoning_details_block: Option<usize>,
    response_service_tier: Option<String>,
    /// The stop signal arrived in a chunk (`choices[0].finish_reason`).
    saw_finish_reason: bool,
    /// The SSE terminal marker (`data: [DONE]`) arrived.
    saw_done_marker: bool,
}

impl StreamingState {
    fn new(output: AssistantMessage) -> Self {
        Self {
            output,
            text_block: None,
            thinking_block: None,
            tool_call_blocks_by_index: HashMap::new(),
            tool_call_blocks_by_id: HashMap::new(),
            tool_call_partial_args: HashMap::new(),
            reasoning_details: Vec::new(),
            next_reasoning_details_index: 0,
            reasoning_details_block: None,
            response_service_tier: None,
            saw_finish_reason: false,
            saw_done_marker: false,
        }
    }

    fn ensure_text_block(&mut self, writer: &AssistantMessageEventWriter) -> usize {
        if let Some(index) = self.text_block {
            return index;
        }
        self.output
            .content
            .push(AssistantContent::Text(TextContent {
                text: String::new(),
                text_signature: None,
                rest: Map::default(),
            }));
        let index = self.output.content.len() - 1;
        self.text_block = Some(index);
        writer.push(AssistantMessageEvent::TextStart {
            content_index: index as u64,
            partial: self.output.clone(),
        });
        index
    }

    fn ensure_thinking_block(
        &mut self,
        thinking_signature: &str,
        writer: &AssistantMessageEventWriter,
    ) -> usize {
        if let Some(index) = self.thinking_block {
            return index;
        }
        self.output
            .content
            .push(AssistantContent::Thinking(ThinkingContent {
                thinking: String::new(),
                thinking_signature: Some(thinking_signature.to_string()),
                redacted: None,
                rest: Map::default(),
            }));
        let index = self.output.content.len() - 1;
        self.thinking_block = Some(index);
        writer.push(AssistantMessageEvent::ThinkingStart {
            content_index: index as u64,
            partial: self.output.clone(),
        });
        index
    }

    fn ensure_tool_call_block(
        &mut self,
        stream_index: Option<u64>,
        id: Option<&str>,
        writer: &AssistantMessageEventWriter,
    ) -> usize {
        let mut block =
            stream_index.and_then(|index| self.tool_call_blocks_by_index.get(&index).copied());
        if block.is_none() {
            if let Some(id) = id {
                block = self.tool_call_blocks_by_id.get(id).copied();
            }
        }
        if let Some(index) = block {
            if let Some(stream_index) = stream_index {
                self.tool_call_blocks_by_index.insert(stream_index, index);
            }
            if let Some(id) = id {
                self.tool_call_blocks_by_id.insert(id.to_string(), index);
            }
            return index;
        }
        self.output
            .content
            .push(AssistantContent::ToolCall(ToolCall {
                id: id.unwrap_or("").to_string(),
                name: String::new(),
                arguments: Map::default(),
                thought_signature: None,
                rest: Map::default(),
            }));
        let index = self.output.content.len() - 1;
        if let Some(stream_index) = stream_index {
            self.tool_call_blocks_by_index.insert(stream_index, index);
        }
        if let Some(id) = id {
            self.tool_call_blocks_by_id.insert(id.to_string(), index);
        }
        writer.push(AssistantMessageEvent::ToolcallStart {
            content_index: index as u64,
            partial: self.output.clone(),
        });
        index
    }
}

/// Extract a Gemini OpenAI-compatible `thought_signature` from a streamed
/// `delta.tool_calls[i]` object (`extra_content.google.thought_signature`,
/// `extra_content.vertex.thought_signature`, or flat `thought_signature`).
fn extract_tool_call_extra_content(tool_call: &Value) -> Option<Value> {
    if let Some(extra) = tool_call.get("extra_content").and_then(Value::as_object) {
        for namespace in ["google", "vertex"] {
            if let Some(sig) = extra
                .get(namespace)
                .and_then(|entry| entry.get("thought_signature"))
                .and_then(Value::as_str)
                .filter(|sig| !sig.is_empty())
            {
                return Some(json!({ namespace: { "thought_signature": sig } }));
            }
        }
    }
    if let Some(sig) = tool_call
        .get("thought_signature")
        .and_then(Value::as_str)
        .filter(|sig| !sig.is_empty())
    {
        return Some(json!({ "google": { "thought_signature": sig } }));
    }
    None
}

/// Finish all open blocks, emitting `*_end` events (port of `finishBlock`).
fn finish_blocks(state: &mut StreamingState, writer: &AssistantMessageEventWriter) {
    for index in 0..state.output.content.len() {
        match &state.output.content[index] {
            AssistantContent::Text(text) => writer.push(AssistantMessageEvent::TextEnd {
                content_index: index as u64,
                content: text.text.clone(),
                partial: state.output.clone(),
            }),
            AssistantContent::Thinking(thinking) => {
                writer.push(AssistantMessageEvent::ThinkingEnd {
                    content_index: index as u64,
                    content: thinking.thinking.clone(),
                    partial: state.output.clone(),
                });
            }
            AssistantContent::ToolCall(_) => {
                let partial_args = state.tool_call_partial_args.remove(&index);
                let arguments = partial_args.as_ref().map_or_else(
                    || json!({}),
                    |accumulator| parse_streaming_json(Some(accumulator.text())),
                );
                let arguments = arguments.as_object().cloned().unwrap_or_default();
                if let AssistantContent::ToolCall(tool_call) = &mut state.output.content[index] {
                    tool_call.arguments = arguments;
                }
                let tool_call = match &state.output.content[index] {
                    AssistantContent::ToolCall(tool_call) => tool_call.clone(),
                    _ => unreachable!("index points at a tool call"),
                };
                writer.push(AssistantMessageEvent::ToolcallEnd {
                    content_index: index as u64,
                    tool_call,
                    partial: state.output.clone(),
                });
            }
        }
    }
}

/// Handle one parsed SSE chunk. Returns the chunk value for testability.
// Long by design: mirrors the provider's stream shape.
#[allow(clippy::too_many_lines)]
fn handle_chunk(
    chunk: &Value,
    model: &Model,
    cache_write_cost: Option<f64>,
    state: &mut StreamingState,
    writer: &AssistantMessageEventWriter,
) {
    if !chunk.is_object() {
        return;
    }
    if let Some(id) = chunk.get("id").and_then(|value| value.as_str()) {
        if state.output.response_id.is_none() {
            state.output.response_id = Some(id.to_string());
        }
    }
    if let Some(service_tier) = chunk.get("service_tier").and_then(|value| value.as_str()) {
        state.response_service_tier = Some(service_tier.to_string());
    }
    if let Some(chunk_model) = chunk.get("model").and_then(|value| value.as_str()) {
        if !chunk_model.is_empty()
            && chunk_model != model.id
            && state.output.response_model.is_none()
        {
            state.output.response_model = Some(chunk_model.to_string());
        }
    }
    if let Some(usage) = chunk.get("usage") {
        if usage.is_object() {
            state.output.usage = parse_chunk_usage(usage, model, cache_write_cost);
        }
    }

    let Some(choice) = chunk
        .get("choices")
        .and_then(|choices| choices.as_array())
        .and_then(|choices| choices.first())
    else {
        return;
    };

    // Fallback: some providers (e.g., Moonshot) return usage in choice.usage.
    if !chunk.get("usage").is_some_and(serde_json::Value::is_object) {
        if let Some(usage) = choice.get("usage") {
            if usage.is_object() {
                state.output.usage = parse_chunk_usage(usage, model, cache_write_cost);
            }
        }
    }

    if let Some(finish_reason) = choice.get("finish_reason").and_then(|value| value.as_str()) {
        state.saw_finish_reason = true;
        let (stop_reason, error_message) = map_stop_reason(finish_reason);
        state.output.stop_reason = stop_reason;
        if error_message.is_some() {
            state.output.error_message = error_message;
        }
    }

    let Some(delta) = choice.get("delta").and_then(|value| value.as_object()) else {
        return;
    };

    // Some endpoints return reasoning in reasoning_content (llama.cpp), or reasoning (other openai
    // compatible endpoints). Use the first non-empty reasoning field to avoid duplication.
    let mut found_reasoning_field: Option<(&str, &str)> = None;
    for field in REASONING_FIELDS {
        if let Some(value) = delta.get(field).and_then(|value| value.as_str()) {
            if !value.is_empty() {
                found_reasoning_field = Some((field, value));
                break;
            }
        }
    }
    if let Some((field, reasoning_delta)) = found_reasoning_field {
        let index = state.ensure_thinking_block(field, writer);
        if let Some(AssistantContent::Thinking(thinking)) = state.output.content.get_mut(index) {
            thinking.thinking.push_str(reasoning_delta);
        }
        writer.push(AssistantMessageEvent::ThinkingDelta {
            content_index: index as u64,
            delta: reasoning_delta.to_string(),
            partial: state.output.clone(),
        });
    }

    if let Some(content) = delta.get("content").and_then(|value| value.as_str()) {
        if !content.is_empty() {
            let index = state.ensure_text_block(writer);
            if let Some(AssistantContent::Text(text)) = state.output.content.get_mut(index) {
                text.text.push_str(content);
            }
            writer.push(AssistantMessageEvent::TextDelta {
                content_index: index as u64,
                delta: content.to_string(),
                partial: state.output.clone(),
            });
        }
    }

    if let Some(tool_calls) = delta.get("tool_calls").and_then(|value| value.as_array()) {
        for tool_call in tool_calls {
            let stream_index = tool_call.get("index").and_then(serde_json::Value::as_u64);
            // An empty id counts as absent, as TS's truthiness check treats it.
            let id = tool_call
                .get("id")
                .and_then(|value| value.as_str())
                .filter(|id| !id.is_empty());
            let index = state.ensure_tool_call_block(stream_index, id, writer);
            if let Some(AssistantContent::ToolCall(block)) = state.output.content.get_mut(index) {
                if block.id.is_empty() {
                    if let Some(id) = id {
                        block.id = id.to_string();
                        state.tool_call_blocks_by_id.insert(id.to_string(), index);
                    }
                }
                if block.name.is_empty() {
                    if let Some(name) = tool_call
                        .get("function")
                        .and_then(|function| function.get("name"))
                        .and_then(|value| value.as_str())
                    {
                        block.name = name.to_string();
                    }
                }
                if let Some(extra_content) = extract_tool_call_extra_content(tool_call) {
                    block.thought_signature = Some(encode_tool_call_extra_content(&extra_content));
                }
            }
            let mut delta_text = String::new();
            if let Some(arguments) = tool_call
                .get("function")
                .and_then(|function| function.get("arguments"))
                .and_then(|value| value.as_str())
            {
                delta_text = arguments.to_string();
                let parsed = state
                    .tool_call_partial_args
                    .entry(index)
                    .or_default()
                    .append(arguments);
                if let Some(parsed) = parsed {
                    if let Some(AssistantContent::ToolCall(block)) =
                        state.output.content.get_mut(index)
                    {
                        block.arguments = parsed.as_object().cloned().unwrap_or_default();
                    }
                }
            }
            writer.push(AssistantMessageEvent::ToolcallDelta {
                content_index: index as u64,
                delta: delta_text,
                partial: state.output.clone(),
            });
        }
    }

    // Structured reasoning details (e.g., encrypted reasoning + tool binding).
    if let Some(reasoning_details) = delta
        .get("reasoning_details")
        .and_then(|value| value.as_array())
    {
        for detail in reasoning_details {
            let Some(detail_object) = detail.as_object() else {
                continue;
            };
            let explicit_index = detail.get("index").and_then(serde_json::Value::as_u64);
            let index = explicit_index.unwrap_or(state.next_reasoning_details_index);
            state.next_reasoning_details_index = state.next_reasoning_details_index.max(index + 1);
            // Details are keyed by (type, index): Gemini streams a `reasoning.text` and a
            // `reasoning.encrypted` detail both at index 0, and they must replay as two records.
            // A fragment without a `type` continues the latest detail at its index.
            let detail_type = detail.get("type").and_then(Value::as_str);
            if let Some((_, merged)) =
                state
                    .reasoning_details
                    .iter_mut()
                    .rev()
                    .find(|(existing_index, existing)| {
                        let existing_type = existing.get("type").and_then(Value::as_str);
                        *existing_index == index
                            && (detail_type.is_none()
                                || existing_type.is_none()
                                || detail_type == existing_type)
                    })
            {
                for (key, value) in detail_object {
                    if let (
                        Some(Value::String(previous)),
                        Value::String(fragment),
                        "text" | "summary",
                    ) = (merged.get_mut(key), value, key.as_str())
                    {
                        previous.push_str(fragment);
                    } else {
                        merged.insert(key.clone(), value.clone());
                    }
                }
            } else {
                state.reasoning_details.push((index, detail_object.clone()));
            }

            if detail_type == Some("reasoning.encrypted") {
                if let (Some(id), Some(data)) = (
                    detail.get("id").and_then(|value| value.as_str()),
                    detail.get("data").filter(|value| !value.is_null()),
                ) {
                    let _ = data;
                    for block in &mut state.output.content {
                        if let AssistantContent::ToolCall(tool_call) = block {
                            if tool_call.id == id && tool_call.thought_signature.is_none() {
                                tool_call.thought_signature = Some(detail.to_string());
                            }
                        }
                    }
                }
            }
        }
        // The signature is encoded once at stream end (and on the error path) by
        // `encode_reasoning_details_signature`, not per delta.
        if !state.reasoning_details.is_empty() && state.reasoning_details_block.is_none() {
            state
                .output
                .content
                .push(AssistantContent::Thinking(ThinkingContent {
                    thinking: String::new(),
                    thinking_signature: None,
                    redacted: Some(true),
                    rest: Map::default(),
                }));
            let index = state.output.content.len() - 1;
            state.reasoning_details_block = Some(index);
            writer.push(AssistantMessageEvent::ThinkingStart {
                content_index: index as u64,
                partial: state.output.clone(),
            });
        }
    }
}

/// Encode the merged reasoning-details signature once at stream end and on the error path, not on
/// every `reasoning_details` delta (TS `encodeReasoningDetailsSignature`).
fn encode_reasoning_details_signature(state: &mut StreamingState) {
    let Some(block_index) = state.reasoning_details_block else {
        return;
    };
    let mut sorted = state.reasoning_details.clone();
    sorted.sort_by_key(|(index, _)| *index);
    let details: Vec<Value> = sorted
        .into_iter()
        .map(|(_, detail)| Value::Object(detail))
        .collect();
    if let Some(AssistantContent::Thinking(thinking)) = state.output.content.get_mut(block_index) {
        thinking.thinking_signature = Some(encode_reasoning_details(&details));
    }
}

/// Port of the TS catch settle: finalize tool-call blocks whose parsed preview may lag the
/// accumulated text under the growth throttle.
fn settle_partial_tool_calls(state: &mut StreamingState) {
    for (index, accumulator) in &mut state.tool_call_partial_args {
        let Some(AssistantContent::ToolCall(block)) = state.output.content.get_mut(*index) else {
            continue;
        };
        if let Some(parsed) = accumulator.flush() {
            block.arguments = parsed.as_object().cloned().unwrap_or_default();
        }
    }
}

fn error_to_message(error: &ProviderError) -> String {
    let mut message = match error {
        ProviderError::StreamFailure(failure) => failure.message.clone(),
        other => other.to_string(),
    };
    // Some providers via OpenRouter give additional information in this field.
    if let Some(raw_metadata) = openrouter_raw_metadata(error) {
        message.push('\n');
        message.push_str(&raw_metadata);
    }
    message
}

pub fn stream_openai_completions(
    model: &Model,
    context: &Context,
    options: Option<&OpenAICompletionsOptions>,
) -> AssistantMessageEventStream {
    let options = options.cloned();
    let model = model.clone();
    let context = context.clone();
    let (writer, reader) = create_assistant_message_event_stream();

    tokio::spawn(async move {
        let mut output = AssistantMessage {
            content: Vec::new(),
            api: model.api.clone(),
            provider: model.provider.clone(),
            model: model.id.clone(),
            response_model: None,
            response_id: None,
            diagnostics: None,
            usage: Usage::default(),
            stop_reason: StopReason::Stop,
            stop_reason_raw: None,
            error_message: None,
            timestamp: crate::utils_inner::diagnostics::now_ms(),
            rest: Map::default(),
        };

        let result = run_stream(&model, &context, options.as_ref(), &mut output, &writer).await;
        match result {
            Ok(()) => {
                writer.push(AssistantMessageEvent::Done {
                    reason: done_reason(output.stop_reason),
                    message: output,
                });
                writer.end(None);
            }
            Err(error) => {
                output.stop_reason = if error == ProviderError::Aborted {
                    StopReason::Aborted
                } else {
                    StopReason::Error
                };
                output.error_message = Some(error_to_message(&error));
                record_stream_failure(
                    (&model.provider, &model.id, &model.api),
                    &mut output,
                    &error,
                );
                writer.push(AssistantMessageEvent::Error {
                    reason: error_reason(output.stop_reason),
                    error: output.clone(),
                });
                writer.end(Some(output));
            }
        }
    });

    reader
}

// Long by design: mirrors the provider's stream shape.
#[allow(clippy::too_many_lines)]
async fn run_stream(
    model: &Model,
    context: &Context,
    options: Option<&OpenAICompletionsOptions>,
    output: &mut AssistantMessage,
    writer: &AssistantMessageEventWriter,
) -> Result<(), ProviderError> {
    let base_options = options
        .map(|options| options.base.clone())
        .unwrap_or_default();
    let api_key = base_options
        .api_key
        .clone()
        .or_else(|| get_env_api_key(&model.provider))
        .unwrap_or_default();
    let compat = get_compat(model);
    let cache_retention = resolve_cache_retention(base_options.cache_retention);
    let cache_control = get_compat_cache_control(&compat, cache_retention);
    let cache_write_cost = if cache_control.is_some() && has_standard_anthropic_cache_pricing(model)
    {
        Some(get_anthropic_cache_write_cost(
            model.cost.input.as_f64(),
            if cache_control.as_ref().and_then(|control| control.ttl) == Some("1h") {
                "1h"
            } else {
                "5m"
            },
            None,
        ))
    } else {
        None
    };
    let cache_session_id = if cache_retention == CacheRetention::None {
        None
    } else {
        base_options.session_id.clone()
    };

    let mut params = build_params(
        model,
        context,
        options,
        &compat,
        cache_retention,
        cache_control.as_ref(),
    );
    if let Some(on_payload) = &base_options.on_payload {
        if let Some(next) = on_payload(params.clone(), model) {
            params = next;
        }
    }

    let url = format!("{}/chat/completions", model.base_url.trim_end_matches('/'));
    let headers = build_headers(
        model,
        &api_key,
        base_options.headers.as_ref(),
        cache_session_id.as_deref(),
        &compat,
        base_options.session_id.as_deref(),
    );

    let mut response: HttpResponse = send(RequestOptions {
        method: reqwest::Method::POST,
        url,
        headers,
        body: Some(params.to_string()),
        signal: base_options.signal.clone(),
        timeout_ms: base_options.timeout_ms,
        connection: crate::utils_inner::stream_failure::ConnectionErrorProfile::Sdk,
        transport: crate::utils_inner::http::Transport::Http1,
    })
    .await?;

    if let Some(on_response) = &base_options.on_response {
        on_response(
            crate::types::ProviderResponse {
                status: response.status,
                headers: response.headers.clone().into_iter().collect(),
            },
            model,
        );
    }

    // The TS provider goes through the `openai` SDK, which throws on every non-OK status (2xx only)
    // and whose `APIError` message the provider surfaces verbatim as the assistant message's error
    // message.
    if !(200..300).contains(&response.status) {
        let body = response
            .read_text_bounded(crate::utils_inner::http::MAX_ERROR_BODY_BYTES)
            .await
            .unwrap_or_default();
        return Err(openai_http_error(
            Some(response.status),
            &body,
            response.headers.clone(),
        ));
    }

    writer.push(AssistantMessageEvent::Start {
        partial: output.clone(),
    });

    let mut state = StreamingState::new(output.clone());
    if let Err(error) =
        read_stream(&mut response, model, cache_write_cost, &mut state, writer).await
    {
        // TS catch: encode the reasoning-details signature, then settle the partial tool
        // calls before the error event carries the message.
        encode_reasoning_details_signature(&mut state);
        settle_partial_tool_calls(&mut state);
        repair_unnamed_tool_calls(&mut state.output);
        *output = state.output;
        return Err(error);
    }
    // The multiplier table is OpenAI's own; gateways price tiers per endpoint
    // (OpenRouter reports its cost in usage instead, see parse_chunk_usage).
    if model.provider == "openai" {
        apply_service_tier_pricing(
            &mut state.output.usage,
            state.response_service_tier.as_deref(),
            &model.id,
        );
    }

    encode_reasoning_details_signature(&mut state);
    finish_blocks(&mut state, writer);
    // After the `*_end` events, so the content indices already streamed to
    // the client stay valid; the final message is what the session stores.
    repair_unnamed_tool_calls(&mut state.output);
    *output = state.output;

    if base_options
        .signal
        .as_ref()
        .is_some_and(tokio_util::sync::CancellationToken::is_cancelled)
    {
        return Err(ProviderError::Aborted);
    }
    if output.stop_reason == StopReason::Aborted {
        return Err(ProviderError::Aborted);
    }
    if output.stop_reason == StopReason::Error {
        return Err(ProviderError::Message(
            output
                .error_message
                .clone()
                .unwrap_or_else(|| "Provider returned an error stop reason".to_string()),
        ));
    }
    // The drop: the provider ended the stream without its terminal marker —
    // no stop signal (`finish_reason`), no `[DONE]`, no error frame. A
    // healthy completion always carries one; an end without one means the
    // response was cut off mid-flight, so the turn must not settle as a
    // completed (partial or empty) message. Classified as the retryable
    // `stream_drop` failure: the auto-retry arms re-issue the same request,
    // and the exhaustion discloses instead of the silent empty turn.
    if !state.saw_finish_reason && !state.saw_done_marker {
        return Err(ProviderError::StreamFailure(stream_drop_failure(
            open_stream_block(output),
        )));
    }

    Ok(())
}

/// Read the SSE body into `state` until the `[DONE]` marker or the end of the body.
async fn read_stream(
    response: &mut HttpResponse,
    model: &Model,
    cache_write_cost: Option<f64>,
    state: &mut StreamingState,
    writer: &AssistantMessageEventWriter,
) -> Result<(), ProviderError> {
    let mut decoder = SseDecoder::new();
    while let Some(text) = response.next_text().await? {
        for event in decoder.push_text(&text)? {
            if mark_done_marker(&event, state) {
                // A held-open body past [DONE] never EOFs; the marker
                // ends the stream.
                return Ok(());
            }
            handle_event(&event, response, model, cache_write_cost, state, writer)?;
        }
    }
    for event in decoder.finish()? {
        if mark_done_marker(&event, state) {
            continue;
        }
        handle_event(&event, response, model, cache_write_cost, state, writer)?;
    }
    Ok(())
}

/// Handle one SSE event. A chunk carrying an `error` object fails the request, as the `openai`
/// SDK's stream reader throws on `data.error`.
fn handle_event(
    event: &ServerSentEvent,
    response: &HttpResponse,
    model: &Model,
    cache_write_cost: Option<f64>,
    state: &mut StreamingState,
    writer: &AssistantMessageEventWriter,
) -> Result<(), ProviderError> {
    let Some(chunk) = parse_sse_event_data(event) else {
        return Ok(());
    };
    if let Some(error) = chunk.get("error").filter(|error| error.is_object()) {
        return Err(openai_stream_error(error, response.headers.clone()));
    }
    handle_chunk(&chunk, model, cache_write_cost, state, writer);
    Ok(())
}

/// Record the SSE terminal marker (`data: [DONE]`); `true` when the event
/// carried it.
fn mark_done_marker(event: &ServerSentEvent, state: &mut StreamingState) -> bool {
    if event.data.trim() == "[DONE]" {
        state.saw_done_marker = true;
        true
    } else {
        false
    }
}

/// The block a dropped stream was inside when the connection ended.
fn open_stream_block(output: &AssistantMessage) -> OpenStreamBlock {
    match output.content.last() {
        Some(AssistantContent::Thinking(_)) => OpenStreamBlock::Thinking,
        Some(AssistantContent::Text(_)) => OpenStreamBlock::Text,
        Some(AssistantContent::ToolCall(_)) => OpenStreamBlock::ToolCall,
        None => OpenStreamBlock::None,
    }
}

/// Parse the JSON payload of an SSE event; `None` for `[DONE]` and comments.
#[cfg(test)]
#[path = "stream_bench.rs"]
mod stream_bench;

/// The stream-drop pins (the SSE fixtures that end without a stop signal).
#[cfg(test)]
#[path = "stream_drop.rs"]
mod stream_drop;

fn parse_sse_event_data(event: &ServerSentEvent) -> Option<Value> {
    if event.data.trim() == "[DONE]" {
        return None;
    }
    match parse_json_with_repair(&event.data) {
        Ok(value) => Some(value),
        Err(_) => Some(parse_streaming_json(Some(&event.data))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[path = "stream_pins.rs"]
    mod stream_pins;

    // The #755 output-budget wire pins (the captured request bodies).
    #[path = "stream_max_tokens.rs"]
    mod stream_max_tokens;

    // The wire-level pins (the request head on the wire) live in their
    // own child module with this file's test harness.
    #[path = "stream_wire.rs"]
    mod stream_wire;

    // The nameless-tool-call pins (#3742): calls the provider streamed
    // without a function name.
    #[path = "stream_tool_call_name.rs"]
    mod stream_tool_call_name;

    /// Serve one SSE response body for the provider's POST and return the
    /// bound address.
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

    /// Run the provider stream against the SSE body and return the final assistant message.
    async fn stream_final_message(mut model: Value, body: String) -> AssistantMessage {
        let addr = serve_sse(body).await;
        model["baseUrl"] = json!(format!("http://{addr}"));
        let model: Model = serde_json::from_value(model).unwrap();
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
        loop {
            let event = reader.next_event().await.unwrap();
            if let AssistantMessageEvent::Done { message, .. } = event {
                return message;
            }
            if let AssistantMessageEvent::Error { error, .. } = event {
                panic!("stream failed: {:?}", error.error_message);
            }
        }
    }

    fn completions_model(id: &str, provider: &str, input: f64, output: f64) -> Value {
        json!({
            "id": id,
            "name": id,
            "api": "openai-completions",
            "provider": provider,
            "reasoning": false,
            "input": ["text"],
            "cost": { "input": input, "output": output, "cacheRead": 0.0, "cacheWrite": 0.0 },
            "contextWindow": 128_000,
            "maxTokens": 8192,
        })
    }

    // Captured chat-completions chunk shapes: OpenAI echoes `service_tier` on the chunks that
    // served the request; the final usage-only chunk carries the token accounting.
    const TIERED_CONTENT_CHUNK: &str = "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"model\":\"gpt-5.5\",\"service_tier\":\"priority\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Hi\"},\"finish_reason\":null}]}\n\n";
    const USAGE_CHUNK: &str = "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"model\":\"gpt-5.5\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":1000000,\"completion_tokens\":1000000,\"total_tokens\":2000000,\"prompt_tokens_details\":{\"cached_tokens\":0}}}\n\n";
    const DONE: &str = "data: [DONE]\n\n";

    fn tier_on_usage_sse(tier: &str) -> String {
        let content = "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Hi\"}}]}\n\n";
        let usage = format!("data: {{\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"service_tier\":\"{tier}\",\"choices\":[],\"usage\":{{\"prompt_tokens\":1000000,\"completion_tokens\":1000000,\"total_tokens\":2000000,\"prompt_tokens_details\":{{\"cached_tokens\":0}}}}}}\n\n");
        format!("{content}{usage}{DONE}")
    }

    // Captured OpenRouter chunk shapes: the gateway echoes the upstream model and tier, and reports
    // billing in the final usage chunk.
    fn openrouter_sse(usage_fields: &str) -> String {
        let content = "data: {\"id\":\"gen-01\",\"object\":\"chat.completion.chunk\",\"model\":\"anthropic/claude-fable-5\",\"service_tier\":\"priority\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Hi\"}}]}\n\n";
        let usage = format!("data: {{\"id\":\"gen-01\",\"object\":\"chat.completion.chunk\",\"choices\":[],\"usage\":{{\"prompt_tokens\":50000,\"completion_tokens\":50000,\"total_tokens\":100000,\"prompt_tokens_details\":{{\"cached_tokens\":0}}{usage_fields}}}}}\n\n");
        format!("{content}{usage}{DONE}")
    }

    #[tokio::test]
    async fn openai_priority_tier_captured_from_earlier_chunk() {
        let model = completions_model("gpt-5.5", "openai", 1.25, 10.0);
        let message =
            stream_final_message(model, format!("{TIERED_CONTENT_CHUNK}{USAGE_CHUNK}{DONE}")).await;
        assert_eq!(message.usage.input, 1_000_000);
        assert_eq!(message.usage.output, 1_000_000);
        assert!((message.usage.cost.input.as_f64() - 3.125).abs() < 1e-9);
        assert!((message.usage.cost.output.as_f64() - 25.0).abs() < 1e-9);
        assert!((message.usage.cost.total.as_f64() - 28.125).abs() < 1e-9);
    }

    #[tokio::test]
    async fn openai_priority_tier_doubles_other_models() {
        let model = completions_model("gpt-5.6", "openai", 1.25, 10.0);
        let message = stream_final_message(model, tier_on_usage_sse("priority")).await;
        assert!((message.usage.cost.input.as_f64() - 2.5).abs() < 1e-9);
        assert!((message.usage.cost.output.as_f64() - 20.0).abs() < 1e-9);
        assert!((message.usage.cost.total.as_f64() - 22.5).abs() < 1e-9);
    }

    #[tokio::test]
    async fn openai_flex_tier_halves_cost() {
        let model = completions_model("gpt-5.5", "openai", 1.25, 10.0);
        let message = stream_final_message(model, tier_on_usage_sse("flex")).await;
        assert!((message.usage.cost.input.as_f64() - 0.625).abs() < 1e-9);
        assert!((message.usage.cost.output.as_f64() - 5.0).abs() < 1e-9);
        assert!((message.usage.cost.total.as_f64() - 5.625).abs() < 1e-9);
    }

    #[tokio::test]
    async fn openai_default_tier_keeps_catalog_cost() {
        let model = completions_model("gpt-5.5", "openai", 1.25, 10.0);
        let message = stream_final_message(model, tier_on_usage_sse("default")).await;
        assert!((message.usage.cost.input.as_f64() - 1.25).abs() < 1e-9);
        assert!((message.usage.cost.output.as_f64() - 10.0).abs() < 1e-9);
        assert!((message.usage.cost.total.as_f64() - 11.25).abs() < 1e-9);
    }

    #[tokio::test]
    async fn gateway_service_tier_not_applied_to_openrouter() {
        let model = completions_model("anthropic/claude-fable-5", "openrouter", 0.5, 0.5);
        let message = stream_final_message(model, openrouter_sse("")).await;
        assert!((message.usage.cost.input.as_f64() - 0.025).abs() < 1e-9);
        assert!((message.usage.cost.output.as_f64() - 0.025).abs() < 1e-9);
        assert!((message.usage.cost.total.as_f64() - 0.05).abs() < 1e-9);
    }

    #[tokio::test]
    async fn openrouter_reported_cost_scales_catalog_estimate() {
        let model = completions_model("anthropic/claude-fable-5", "openrouter", 0.5, 0.5);
        let message =
            stream_final_message(model, openrouter_sse(",\"cost\":0.07,\"is_byok\":false")).await;
        assert!((message.usage.cost.input.as_f64() - 0.035).abs() < 1e-9);
        assert!((message.usage.cost.output.as_f64() - 0.035).abs() < 1e-9);
        assert!((message.usage.cost.total.as_f64() - 0.07).abs() < 1e-9);
    }

    #[tokio::test]
    async fn openrouter_byok_cost_adds_upstream_bill() {
        let model = completions_model("anthropic/claude-fable-5", "openrouter", 0.5, 0.5);
        let message = stream_final_message(
            model,
            openrouter_sse(",\"cost\":0.003,\"is_byok\":true,\"cost_details\":{\"upstream_inference_cost\":0.2}"),
        )
        .await;
        // Credits charged by OpenRouter plus the upstream provider's bill.
        assert!((message.usage.cost.total.as_f64() - 0.203).abs() < 1e-9);
        assert!((message.usage.cost.input.as_f64() - 0.1015).abs() < 1e-9);
        assert!((message.usage.cost.output.as_f64() - 0.1015).abs() < 1e-9);
    }
}
