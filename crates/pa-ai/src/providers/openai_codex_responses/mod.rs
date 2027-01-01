//! `OpenAI` Codex Responses streaming provider (`openai-codex-responses`): the `ChatGPT` backend
//! Codex endpoint over WebSocket (session-cached connections with connection-anchored continuation
//! deltas, SSE fallback on transport failures) and plain SSE.

use serde_json::{json, Map, Value};

use crate::env_api_keys::get_env_api_key;
use crate::event_stream::{
    create_assistant_message_event_stream, AssistantMessageEvent, AssistantMessageEventStream,
    AssistantMessageEventWriter,
};
use crate::models::clamp_thinking_level;
use crate::providers::openai_codex_responses::errors::{
    append_transport_failure_diagnostic, apply_codex_service_tier_pricing,
    is_stale_codex_continuation_error, map_codex_event, parse_error_response,
    resolve_codex_service_tier, CodexProtocolError, CodexStreamError, MappedCodexEvent,
};
use crate::providers::openai_codex_responses::request::{
    build_sse_headers, build_websocket_headers, create_codex_request_id, extract_account_id,
    resolve_codex_url, resolve_codex_websocket_url,
};
use crate::providers::openai_codex_responses::session::{
    clear_continuation, is_websocket_sse_fallback_active, record_request_stats,
    record_websocket_failure, record_websocket_sse_fallback, take_continuation_for,
};
use crate::providers::openai_codex_responses::websocket::{
    acquire_websocket, build_cached_websocket_request_body, release_connection, ContinuationState,
};
use crate::providers::openai_responses_shared::{
    convert_responses_messages, convert_responses_tools, ConvertResponsesMessagesOptions,
    ConvertResponsesToolsOptions, ReasoningSummary, ResponsesStreamHooks, ResponsesStreamProcessor,
    OPENAI_TOOL_CALL_PROVIDERS,
};
use crate::providers::simple_options::build_base_options;
use crate::registry::Provider;
use crate::types::{
    done_reason, error_reason, AssistantMessage, Context, Model, ModelThinkingLevel, ServiceTier,
    SimpleStreamOptions, StopReason, StreamOptions, Transport, Usage,
};
use crate::utils_inner::diagnostics::now_ms;
use crate::utils_inner::http::{send, HttpResponse, RequestOptions};
use crate::utils_inner::json_parse::parse_json_with_repair;
use crate::utils_inner::sse::SseDecoder;
use crate::utils_inner::stream_failure::{record_stream_failure, ProviderError};

mod errors;
pub(crate) mod request;
pub(crate) mod session;
pub(crate) mod websocket;

pub const API_OPENAI_CODEX_RESPONSES: &str = "openai-codex-responses";

/// Provider-native options.
#[derive(Clone, Default)]
pub struct OpenAICodexResponsesOptions {
    pub base: StreamOptions,
    pub reasoning_effort: Option<ModelThinkingLevel>,
    pub reasoning_summary: Option<ReasoningSummary>,
    /// Overrides `base.service_tier` when set.
    pub service_tier: Option<ServiceTier>,
    pub text_verbosity: Option<CodexTextVerbosity>,
}

impl OpenAICodexResponsesOptions {
    pub fn from_base(base: StreamOptions) -> Self {
        Self {
            base,
            reasoning_effort: None,
            reasoning_summary: None,
            service_tier: None,
            text_verbosity: None,
        }
    }
}

fn resolve_codex_request_service_tier(
    model: &Model,
    options: &OpenAICodexResponsesOptions,
) -> Option<ServiceTier> {
    options
        .service_tier
        .or(options.base.service_tier)
        .filter(|tier| !(*tier == ServiceTier::Flex && is_chatgpt_codex_backend(model)))
}

/// `textVerbosity` request option.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // full TS option surface; variants set by callers
pub enum CodexTextVerbosity {
    Low,
    Medium,
    High,
}

impl CodexTextVerbosity {
    pub fn as_str(self) -> &'static str {
        match self {
            CodexTextVerbosity::Low => "low",
            CodexTextVerbosity::Medium => "medium",
            CodexTextVerbosity::High => "high",
        }
    }
}

/// `reasoningSummary` option; the TS also accepts raw string forms ("on"/"off"/null).
fn reasoning_summary_value(summary: Option<ReasoningSummary>) -> &'static str {
    match summary {
        Some(ReasoningSummary::Auto) | None => "auto",
        Some(ReasoningSummary::Detailed) => "detailed",
        Some(ReasoningSummary::Concise) => "concise",
    }
}

pub fn stream_openai_codex_responses(
    model: &Model,
    context: &Context,
    options: Option<&OpenAICodexResponsesOptions>,
) -> AssistantMessageEventStream {
    let options = options.cloned();
    let model = model.clone();
    let context = context.clone();
    let (writer, reader) = create_assistant_message_event_stream();

    tokio::spawn(async move {
        let mut output = AssistantMessage {
            content: Vec::new(),
            api: API_OPENAI_CODEX_RESPONSES.to_string(),
            provider: model.provider.clone(),
            model: model.id.clone(),
            response_model: None,
            response_id: None,
            diagnostics: None,
            usage: Usage::default(),
            stop_reason: StopReason::Stop,
            stop_reason_raw: None,
            error_message: None,
            timestamp: now_ms(),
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
                // The TS provider surfaces `error.message` verbatim (including the usage-limit
                // friendly text), not the classified stream-failure rewrite other providers apply.
                output.error_message = Some(error.to_string());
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
    options: Option<&OpenAICodexResponsesOptions>,
    output: &mut AssistantMessage,
    writer: &AssistantMessageEventWriter,
) -> Result<(), ProviderError> {
    let options = options.cloned().unwrap_or_default();
    let api_key = options
        .base
        .api_key
        .clone()
        .filter(|key| !key.is_empty())
        .or_else(|| get_env_api_key(&model.provider))
        .ok_or_else(|| {
            ProviderError::Message(format!("No API key for provider: {}", model.provider))
        })?;

    if options
        .base
        .signal
        .as_ref()
        .is_some_and(tokio_util::sync::CancellationToken::is_cancelled)
    {
        return Err(ProviderError::Aborted);
    }

    let account_id = extract_account_id(&api_key).map_err(|message| {
        ProviderError::Message(format!("Failed to extract accountId from token: {message}"))
    })?;

    let mut body = build_request_body(model, context, &options);
    if let Some(on_payload) = &options.base.on_payload {
        if let Some(next) = on_payload(body.clone(), model) {
            body = next;
        }
    }

    let session_id = options.base.session_id.clone();
    let websocket_request_id = session_id.clone().unwrap_or_else(create_codex_request_id);
    let sse_headers = build_sse_headers(
        model.headers.as_ref(),
        options.base.headers.as_ref(),
        &account_id,
        &api_key,
        session_id.as_deref(),
    );
    let websocket_headers = build_websocket_headers(
        model.headers.as_ref(),
        options.base.headers.as_ref(),
        &account_id,
        &api_key,
        &websocket_request_id,
    );
    let body_json = body.to_string();
    let transport = options.base.transport.unwrap_or(Transport::Auto);
    let websocket_disabled_for_session =
        transport != Transport::Sse && is_websocket_sse_fallback_active(session_id.as_deref());
    if websocket_disabled_for_session {
        record_websocket_sse_fallback(session_id.as_deref());
    }

    if transport != Transport::Sse && !websocket_disabled_for_session {
        let mut websocket_started = false;
        // Retry a stale previous_response_id once on a fresh connection (the failed attempt's
        // cleanup dropped the cached one); the retry resends the full request body.
        let mut chain_reset_retried = false;
        loop {
            let attempt = run_websocket_attempt(
                model,
                &options,
                &body,
                &websocket_headers,
                output,
                writer,
                &mut websocket_started,
            )
            .await;
            match attempt {
                Ok(()) => {
                    if options
                        .base
                        .signal
                        .as_ref()
                        .is_some_and(tokio_util::sync::CancellationToken::is_cancelled)
                    {
                        return Err(ProviderError::Aborted);
                    }
                    return Ok(());
                }
                Err(error) => {
                    let aborted = options
                        .base
                        .signal
                        .as_ref()
                        .is_some_and(tokio_util::sync::CancellationToken::is_cancelled);
                    // Only reset the chain while nothing was streamed yet: after the first event
                    // the retry would duplicate "start"/content events.
                    if !aborted
                        && !websocket_started
                        && !chain_reset_retried
                        && is_stale_codex_continuation_error(&error)
                    {
                        chain_reset_retried = true;
                        // A failed attempt may have supplied response metadata before rejecting the
                        // continuation; do not retain that dead anchor (TS #2374).
                        output.response_id = None;
                        continue;
                    }
                    if aborted || error.is_non_transport_error() {
                        return Err(error.into_provider_error());
                    }
                    // Aborts and non-transport errors were handled above; only transport failures
                    // reach the SSE fallback.
                    let transport_error = match &error {
                        CodexStreamError::Transport(transport) => transport,
                        CodexStreamError::Api(_) | CodexStreamError::Protocol(_) => {
                            return Err(error.into_provider_error());
                        }
                        CodexStreamError::Aborted => return Err(error.into_provider_error()),
                    };
                    append_transport_failure_diagnostic(
                        output,
                        transport_error,
                        transport_debug_name(transport),
                        websocket_started,
                        body_json.len(),
                    );
                    record_websocket_failure(session_id.as_deref(), &error);
                    if websocket_started {
                        return Err(error.into_provider_error());
                    }
                    record_websocket_sse_fallback(session_id.as_deref());
                    break;
                }
            }
        }
    }

    if options
        .base
        .signal
        .as_ref()
        .is_some_and(tokio_util::sync::CancellationToken::is_cancelled)
    {
        return Err(ProviderError::Aborted);
    }

    let url = resolve_codex_url(&model.base_url);
    let mut response: HttpResponse = send(RequestOptions {
        method: reqwest::Method::POST,
        url,
        headers: sse_headers,
        body: Some(body_json),
        signal: options.base.signal.clone(),
        timeout_ms: options.base.timeout_ms,
        connection: crate::utils_inner::stream_failure::ConnectionErrorProfile::RawFetch,
        transport: crate::utils_inner::http::Transport::Http1,
    })
    .await?;

    if let Some(on_response) = &options.base.on_response {
        on_response(
            crate::types::ProviderResponse {
                status: response.status,
                // Collected into the ordered map: the hook payload can serialize, and the HTTP
                // header arrival order is not a stable serialization order.
                headers: response.headers.clone().into_iter().collect(),
            },
            model,
        );
    }

    if response.status >= 400 {
        let api_error = parse_error_response(&mut response).await;
        return Err(api_error.into_provider_error());
    }

    writer.push(AssistantMessageEvent::Start {
        partial: output.clone(),
    });
    run_sse_stream(&mut response, model, &options, output, writer).await?;

    if options
        .base
        .signal
        .as_ref()
        .is_some_and(tokio_util::sync::CancellationToken::is_cancelled)
    {
        return Err(ProviderError::Aborted);
    }

    Ok(())
}

/// Whether one parsed Codex WebSocket event can produce assistant output: lifecycle,
/// telemetry, and vendor metadata stay internal and never mark the attempt user-visible.
fn is_codex_visible_response_event(event: &Value) -> bool {
    let Some(event_type) = event.get("type").and_then(Value::as_str) else {
        return false;
    };
    // `response.done` normalizes to `response.completed` before the TS classifier sees a mapped
    // event, so the raw-type check here must accept it too (a terminal-only stream still starts
    // visibly).
    event_type == "response.completed"
        || event_type == "response.done"
        || event_type == "response.incomplete"
        || event_type.starts_with("response.output_")
        || event_type.starts_with("response.reasoning_")
        || event_type.starts_with("response.content_")
        || event_type.starts_with("response.refusal.")
        || event_type.starts_with("response.function_")
}

/// One WebSocket attempt.
#[allow(clippy::too_many_arguments)]
// Long by design: mirrors the provider's stream shape.
#[allow(clippy::too_many_lines)]
async fn run_websocket_attempt(
    model: &Model,
    options: &OpenAICodexResponsesOptions,
    body: &Value,
    websocket_headers: &[(String, String)],
    output: &mut AssistantMessage,
    writer: &AssistantMessageEventWriter,
    websocket_started: &mut bool,
) -> Result<(), CodexStreamError> {
    let session_id = options.base.session_id.as_deref();
    let url = resolve_codex_websocket_url(&model.base_url);
    let connection = acquire_websocket(
        &url,
        websocket_headers,
        session_id,
        options.base.signal.clone(),
    )
    .await?;

    let use_cached_context = matches!(
        options.base.transport,
        Some(Transport::WebsocketCached | Transport::Auto) | None
    );
    // ChatGPT Codex Responses rejects `store: true` ("Store must be set to false"). WebSocket
    // continuation still works via connection-scoped previous_response_id state.
    let full_body = body;
    let continuation = if use_cached_context && connection.cached {
        take_continuation_for(
            session_id.expect("cached connections are session-scoped"),
            connection.connection_id,
        )
    } else {
        None
    };
    let request_body = build_cached_websocket_request_body(
        continuation.as_ref(),
        full_body,
        connection.connection_id,
    );
    if let Some(session_id) = session_id {
        record_request_stats(
            session_id,
            connection.reused,
            use_cached_context,
            &request_body,
        );
    }

    let sent = connection
        .send_request(&request_body, options.base.signal.clone())
        .await;

    let mut keep_connection = true;
    let start_partial = output.clone();
    let process = async {
        // A failed send releases the connection through the error arm below, like a failed stream.
        let mut events = sent?;
        let model_id = model.id.clone();
        let hooks = ResponsesStreamHooks {
            request_service_tier: resolve_codex_request_service_tier(model, options),
            resolve_service_tier: Some(Box::new(resolve_codex_service_tier)),
            apply_service_tier_pricing: Some(Box::new(move |usage, service_tier| {
                apply_codex_service_tier_pricing(usage, service_tier.as_deref(), &model_id);
            })),
        };
        let mut start_emitted = false;
        let mut processor = ResponsesStreamProcessor::new(model, output, writer, hooks);
        // The TS catch settles partial tool calls before the error event carries the message.
        let streamed: Result<(), CodexStreamError> = async {
            while let Some(event) = events.recv().await {
                match event {
                    websocket::WorkerEvent::Event(event) => {
                        // Codex can emit lifecycle, telemetry, or vendor metadata before rejecting
                        // a stale continuation; keep the attempt retryable until a visible event
                        // arrives.
                        if !start_emitted && is_codex_visible_response_event(&event) {
                            start_emitted = true;
                            *websocket_started = true;
                            writer.push(AssistantMessageEvent::Start {
                                partial: start_partial.clone(),
                            });
                        }
                        let mapped = map_codex_event_retaining_usage(event, &mut processor)?;
                        processor.handle_event(&mapped.event)?;
                        if mapped.done {
                            break;
                        }
                    }
                    websocket::WorkerEvent::Terminal(result) => {
                        result?;
                        break;
                    }
                }
            }
            processor.finish()?;
            Ok(())
        }
        .await;
        if streamed.is_err() {
            processor.settle_partial_tool_calls();
        }
        streamed
    }
    .await;

    match process {
        Ok(()) => {
            if options
                .base
                .signal
                .as_ref()
                .is_some_and(tokio_util::sync::CancellationToken::is_cancelled)
            {
                keep_connection = false;
            } else if use_cached_context && connection.cached && output.response_id.is_some() {
                let response_items = convert_responses_messages(
                    model,
                    &Context {
                        messages: vec![assistant_as_message(output)],
                        tools: None,
                        system_prompt: None,
                    },
                    &OPENAI_TOOL_CALL_PROVIDERS,
                    ConvertResponsesMessagesOptions {
                        include_system_prompt: false,
                    },
                )
                .into_iter()
                .filter(|item| {
                    item.get("type").and_then(Value::as_str) != Some("function_call_output")
                })
                .collect::<Vec<_>>();
                let continuation = ContinuationState {
                    last_request_body: full_body.clone(),
                    last_response_id: output.response_id.clone().unwrap_or_default(),
                    last_response_items: response_items,
                    connection_id: connection.connection_id,
                };
                release_connection(connection, keep_connection, Some(continuation)).await;
                return Ok(());
            }
            release_connection(connection, keep_connection, None).await;
            Ok(())
        }
        Err(error) => {
            if connection.cached {
                clear_continuation(session_id.unwrap_or_default(), connection.connection_id);
            }
            release_connection(connection, false, None).await;
            Err(error)
        }
    }
}

/// Rebuild an `AssistantMessage` as a `Message` for continuation-item conversion (the TS passes `{
/// messages: [output] }` directly).
fn assistant_as_message(output: &AssistantMessage) -> crate::types::Message {
    crate::types::Message::Assistant(output.clone())
}

/// SSE decoding + shared processor with codex hooks.
async fn run_sse_stream(
    response: &mut HttpResponse,
    model: &Model,
    options: &OpenAICodexResponsesOptions,
    output: &mut AssistantMessage,
    writer: &AssistantMessageEventWriter,
) -> Result<(), ProviderError> {
    let model_id = model.id.clone();
    let hooks = ResponsesStreamHooks {
        request_service_tier: resolve_codex_request_service_tier(model, options),
        resolve_service_tier: Some(Box::new(resolve_codex_service_tier)),
        apply_service_tier_pricing: Some(Box::new(move |usage, service_tier| {
            apply_codex_service_tier_pricing(usage, service_tier.as_deref(), &model_id);
        })),
    };
    let mut processor = ResponsesStreamProcessor::new(model, output, writer, hooks);
    // The TS catch settles partial tool calls before the error event carries the message.
    let stream_result: Result<(), ProviderError> = async {
        let mut decoder = SseDecoder::new();
        loop {
            let Some(chunk) = response.next_text().await? else {
                break;
            };
            process_sse_chunk(&chunk, &mut decoder, model, &mut processor)?;
        }
        for sse in decoder.finish() {
            if sse.data.trim().is_empty() || sse.data.trim() == "[DONE]" {
                continue;
            }
            let event = parse_json_with_repair(&sse.data).map_err(|error| {
                CodexStreamError::Protocol(CodexProtocolError {
                    message: format!("Invalid Codex SSE JSON: {error}"),
                    payload: Some(Value::String(sse.data.clone())),
                })
                .into_provider_error()
            })?;
            let mapped = map_codex_event_retaining_usage(event, &mut processor)
                .map_err(CodexStreamError::into_provider_error)?;
            processor.handle_event(&mapped.event)?;
        }
        processor.finish()?;
        Ok(())
    }
    .await;
    if stream_result.is_err() {
        processor.settle_partial_tool_calls();
    }
    stream_result
}

/// Map one Codex stream event, first retaining a `response.failed` event's reported usage on
/// the output message: the mapper turns that event into the stream error, so without this the
/// failed turn's billed usage would be dropped with it (#4501).
fn map_codex_event_retaining_usage(
    event: Value,
    processor: &mut ResponsesStreamProcessor<'_>,
) -> Result<MappedCodexEvent, CodexStreamError> {
    processor.record_failed_response_usage(&event);
    map_codex_event(event)
}

fn process_sse_chunk(
    chunk: &str,
    decoder: &mut SseDecoder,
    _model: &Model,
    processor: &mut ResponsesStreamProcessor<'_>,
) -> Result<(), ProviderError> {
    for sse in decoder.push_text(chunk) {
        if sse.data.trim().is_empty() || sse.data.trim() == "[DONE]" {
            continue;
        }
        let event = parse_json_with_repair(&sse.data).map_err(|error| {
            CodexStreamError::Protocol(CodexProtocolError {
                message: format!("Invalid Codex SSE JSON: {error}"),
                payload: Some(Value::String(sse.data.clone())),
            })
            .into_provider_error()
        })?;
        let mapped = map_codex_event_retaining_usage(event, processor)
            .map_err(CodexStreamError::into_provider_error)?;
        processor.handle_event(&mapped.event)?;
        if mapped.done {
            return Ok(());
        }
    }
    Ok(())
}

fn parse_gpt_version(model_id: &str) -> Option<(u32, u32)> {
    let bare = model_id.rsplit_once('/').map_or(model_id, |(_, id)| id);
    let lower = bare.to_ascii_lowercase();
    let rest = lower.strip_prefix("gpt-")?;
    let major_end = rest
        .find(|ch: char| !ch.is_ascii_digit())
        .unwrap_or(rest.len());
    if major_end == 0 {
        return None;
    }
    let major: u32 = rest[..major_end].parse().ok()?;
    let after_major = &rest[major_end..];
    if let Some(after_dot) = after_major.strip_prefix('.') {
        let minor_end = after_dot
            .find(|ch: char| !ch.is_ascii_digit())
            .unwrap_or(after_dot.len());
        if minor_end == 0 {
            return None;
        }
        let minor: u32 = after_dot[..minor_end].parse().ok()?;
        let trailing = &after_dot[minor_end..];
        if !trailing.is_empty() && !trailing.starts_with(['-', '_', '.']) {
            return None;
        }
        return Some((major, minor));
    }
    if !after_major.is_empty() && !after_major.starts_with(['-', '_']) {
        return None;
    }
    Some((major, 0))
}

/// GPT-6.2 and later Responses models place top-level `instructions` after
/// `input` outside prompt-cache breakpoints, so reusable system guidance must
/// be sent as an initial `developer` input item instead (discussion #4255).
fn uses_developer_input_for_system_prompt(model: &Model) -> bool {
    parse_gpt_version(&model.id)
        .is_some_and(|(major, minor)| major > 6 || (major == 6 && minor >= 2))
}

fn build_request_body(
    model: &Model,
    context: &Context,
    options: &OpenAICodexResponsesOptions,
) -> Value {
    let mut messages = convert_responses_messages(
        model,
        context,
        &OPENAI_TOOL_CALL_PROVIDERS,
        ConvertResponsesMessagesOptions {
            include_system_prompt: false,
        },
    );
    let guidance = context
        .system_prompt
        .clone()
        .unwrap_or_else(|| "You are a helpful assistant.".to_string());

    let mut body = Map::new();
    body.insert("model".into(), json!(model.id));
    body.insert("store".into(), json!(false));
    body.insert("stream".into(), json!(true));
    if uses_developer_input_for_system_prompt(model) {
        messages.insert(
            0,
            json!({
                "role": "developer",
                "content": [{
                    "type": "input_text",
                    "text": crate::utils_inner::sanitize_unicode::sanitize_surrogates(&guidance),
                }],
            }),
        );
    } else {
        body.insert("instructions".into(), json!(guidance));
    }
    body.insert("input".into(), Value::Array(messages));
    body.insert(
        "text".into(),
        json!({
            "verbosity": options.text_verbosity.unwrap_or(CodexTextVerbosity::Low).as_str(),
        }),
    );
    body.insert("include".into(), json!(["reasoning.encrypted_content"]));
    if let Some(session_id) = &options.base.session_id {
        body.insert("prompt_cache_key".into(), json!(session_id));
    }
    body.insert("tool_choice".into(), json!("auto"));
    body.insert("parallel_tool_calls".into(), json!(true));

    if let Some(temperature) = options.base.temperature {
        body.insert("temperature".into(), json!(temperature));
    }
    if let Some(service_tier) = resolve_codex_request_service_tier(model, options) {
        body.insert("service_tier".into(), json!(service_tier_str(service_tier)));
    }
    if let Some(tools) = &context.tools {
        if !tools.is_empty() {
            body.insert(
                "tools".into(),
                Value::Array(convert_responses_tools(
                    tools,
                    ConvertResponsesToolsOptions { strict: None },
                )),
            );
        }
    }

    if let Some(reasoning_effort) = options.reasoning_effort {
        let mapped = model
            .thinking_level_map
            .as_ref()
            .and_then(|map| map.get(&reasoning_effort))
            .cloned()
            .flatten();
        let effort = match reasoning_effort {
            ModelThinkingLevel::Off => mapped.or_else(|| Some("none".to_string())),
            _ => mapped.or_else(|| Some(thinking_level_wire_name(reasoning_effort).to_string())),
        }
        .filter(|effort| {
            !effort.eq_ignore_ascii_case("none") || supports_codex_reasoning_effort_none(model)
        });
        if let Some(effort) = effort {
            body.insert(
                "reasoning".into(),
                json!({
                    "effort": effort,
                    "summary": reasoning_summary_value(options.reasoning_summary),
                }),
            );
        }
    }

    Value::Object(body)
}

/// Whether `model` targets the `ChatGPT` Codex subscription backend
/// (`https://chatgpt.com/backend-api/...`), derived from [`request::resolve_codex_url`].
fn is_chatgpt_codex_backend(model: &Model) -> bool {
    let resolved = request::resolve_codex_url(&model.base_url);
    let Ok(url) = url::Url::parse(&resolved) else {
        return false;
    };
    let Some(host) = url.host_str() else {
        return false;
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    let is_chatgpt_host = host == "chatgpt.com"
        || host
            .strip_suffix(".chatgpt.com")
            .is_some_and(|prefix| !prefix.is_empty());
    if !is_chatgpt_host {
        return false;
    }
    let path = url.path().to_ascii_lowercase();
    path == "/backend-api" || path.starts_with("/backend-api/")
}

fn is_astra_or_sol_model(model: &Model) -> bool {
    let id = model.id.to_ascii_lowercase();
    id.contains("astra") || id.contains("sol")
}

/// The `ChatGPT` Codex backend rejects literal `reasoning.effort: "none"` on
/// Astra and Sol models (discussion #4256), which a custom `thinking_level_map`
/// can produce for a non-`Off` thinking level. Non-`ChatGPT` gateways keep
/// caller-supplied `"none"`.
fn supports_codex_reasoning_effort_none(model: &Model) -> bool {
    !is_chatgpt_codex_backend(model) || !is_astra_or_sol_model(model)
}

fn service_tier_str(tier: ServiceTier) -> &'static str {
    match tier {
        ServiceTier::Auto => "auto",
        ServiceTier::Default => "default",
        ServiceTier::Flex => "flex",
        ServiceTier::Scale => "scale",
        ServiceTier::Priority => "priority",
    }
}

/// Wire name for a thinking level (matches `ModelThinkingLevel` serde).
fn thinking_level_wire_name(level: ModelThinkingLevel) -> &'static str {
    match level {
        ModelThinkingLevel::Off => "off",
        ModelThinkingLevel::Minimal => "minimal",
        ModelThinkingLevel::Low => "low",
        ModelThinkingLevel::Medium => "medium",
        ModelThinkingLevel::High => "high",
        ModelThinkingLevel::Xhigh => "xhigh",
        ModelThinkingLevel::Max => "max",
    }
}

/// Debug name for the transport in diagnostics.
fn transport_debug_name(transport: Transport) -> &'static str {
    match transport {
        Transport::Sse => "sse",
        Transport::Websocket => "websocket",
        Transport::WebsocketCached => "websocket-cached",
        Transport::Auto => "auto",
    }
}

fn resolve_simple_codex_reasoning_effort(
    model: &Model,
    reasoning: Option<ModelThinkingLevel>,
) -> Option<ModelThinkingLevel> {
    let clamped = reasoning.map(|level| clamp_thinking_level(model, level))?;
    if clamped == ModelThinkingLevel::Off {
        // Keep `Off` only when `thinkingLevelMap` explicitly maps `off` to a
        // string so custom endpoints can send it while unmapped `Off` omits
        // `reasoning`.
        let has_explicit_off_mapping = model
            .thinking_level_map
            .as_ref()
            .and_then(|map| map.get(&ModelThinkingLevel::Off))
            .and_then(Option::as_ref)
            .is_some();
        return has_explicit_off_mapping.then_some(ModelThinkingLevel::Off);
    }
    Some(clamped)
}

pub fn stream_simple_openai_codex_responses(
    model: &Model,
    context: &Context,
    options: Option<&SimpleStreamOptions>,
) -> AssistantMessageEventStream {
    let api_key = options
        .and_then(|options| options.base.api_key.clone())
        .filter(|key| !key.is_empty())
        .or_else(|| get_env_api_key(&model.provider));
    let Some(api_key) = api_key else {
        let (writer, reader) = create_assistant_message_event_stream();
        let message = AssistantMessage {
            content: Vec::new(),
            api: model.api.clone(),
            provider: model.provider.clone(),
            model: model.id.clone(),
            response_model: None,
            response_id: None,
            diagnostics: None,
            usage: Usage::default(),
            stop_reason: StopReason::Error,
            stop_reason_raw: None,
            error_message: Some(format!("No API key for provider: {}", model.provider)),
            timestamp: now_ms(),
            rest: Map::default(),
        };
        writer.push(AssistantMessageEvent::Error {
            reason: crate::types::ErrorStopReason::Error,
            error: message.clone(),
        });
        writer.end(Some(message));
        return reader;
    };

    let base = build_base_options(model, options, Some(&api_key));
    let reasoning = options.and_then(|options| options.reasoning);
    let reasoning_effort = resolve_simple_codex_reasoning_effort(model, reasoning);

    let stream_options = OpenAICodexResponsesOptions {
        base,
        reasoning_effort,
        ..Default::default()
    };
    stream_openai_codex_responses(model, context, Some(&stream_options))
}

/// Registry provider for the `openai-codex-responses` API.
pub struct OpenAICodexResponsesProvider;

impl Provider for OpenAICodexResponsesProvider {
    fn api(&self) -> &str {
        API_OPENAI_CODEX_RESPONSES
    }

    fn stream(
        &self,
        model: &Model,
        context: &Context,
        options: Option<&StreamOptions>,
    ) -> AssistantMessageEventStream {
        let options = options.map(|base| OpenAICodexResponsesOptions::from_base(base.clone()));
        stream_openai_codex_responses(model, context, options.as_ref())
    }

    fn stream_simple(
        &self,
        model: &Model,
        context: &Context,
        options: Option<&SimpleStreamOptions>,
    ) -> AssistantMessageEventStream {
        stream_simple_openai_codex_responses(model, context, options)
    }
}

#[cfg(test)]
mod tests;
