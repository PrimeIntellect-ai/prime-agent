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
mod tests {
    use super::*;

    #[test]
    fn additional_headers_override_model_headers() {
        let mut model_headers = std::collections::BTreeMap::new();
        model_headers.insert("x-model".to_string(), "a".to_string());
        let mut additional = std::collections::HashMap::new();
        additional.insert("x-model".to_string(), "b".to_string());
        let headers =
            build_sse_headers(Some(&model_headers), Some(&additional), "acct", "tok", None);
        let value = headers
            .iter()
            .find(|(key, _)| key == "x-model")
            .map(|(_, value)| value.as_str())
            .unwrap();
        assert_eq!(value, "b");
    }

    use crate::types::{
        Message, ModelInput, TextContent, ToolResultMessage, UserMessage, UserMessageContent,
        UserOrToolContent,
    };

    fn codex_wire_model() -> Model {
        Model {
            id: "gpt-5.1-codex".into(),
            name: "gpt-5.1-codex".into(),
            api: "openai-codex-responses".into(),
            provider: "openai-codex".into(),
            base_url: "https://chatgpt.com/backend-api".into(),
            reasoning: true,
            thinking_level_map: None,
            input: vec![ModelInput::Text],
            cost: crate::types::zero_model_cost(),
            context_window: 400_000,
            max_tokens: 128_000,
            max_tokens_explicit: false,
            featured: None,
            headers: None,
            compat: None,
            serving: None,
        }
    }

    /// Replay a codex wire turn that issues one function call and return the recorded assistant
    /// message. `item_id` omits the `fc_` item id, the degenerate shape that produced the
    /// `[ApiParam][invalid_id]` rejection on the follow-up turn.
    fn replay_codex_tool_call_turn(model: &Model, item_id: Option<&str>) -> AssistantMessage {
        let function_call_item = |arguments: &str| {
            let mut item = Map::new();
            item.insert("type".into(), json!("function_call"));
            item.insert("call_id".into(), json!("call_abc"));
            if let Some(item_id) = item_id {
                item.insert("id".into(), json!(item_id));
            }
            item.insert("name".into(), json!("bash"));
            item.insert("arguments".into(), json!(arguments));
            Value::Object(item)
        };
        let events = vec![
            json!({"type": "response.created", "response": {"id": "resp_1"}}),
            json!({
                "type": "response.output_item.added",
                "output_index": 0,
                "item": {"type": "reasoning", "id": "rs_1", "summary": []},
            }),
            json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": {
                    "type": "reasoning",
                    "id": "rs_1",
                    "summary": [],
                    "encrypted_content": "enc",
                },
            }),
            json!({
                "type": "response.output_item.added",
                "output_index": 1,
                "item": function_call_item(""),
            }),
            json!({
                "type": "response.function_call_arguments.delta",
                "output_index": 1,
                "delta": "{\"cmd\":",
            }),
            json!({
                "type": "response.function_call_arguments.delta",
                "output_index": 1,
                "delta": " \"ls\"}",
            }),
            json!({
                "type": "response.function_call_arguments.done",
                "output_index": 1,
                "arguments": "{\"cmd\":\"ls\"}",
            }),
            json!({
                "type": "response.output_item.done",
                "output_index": 1,
                "item": function_call_item("{\"cmd\":\"ls\"}"),
            }),
            json!({
                "type": "response.completed",
                "response": {
                    "id": "resp_1",
                    "status": "completed",
                    "usage": {
                        "input_tokens": 10,
                        "output_tokens": 5,
                        "input_tokens_details": {"cached_tokens": 0},
                        "output_tokens_details": {"reasoning_tokens": 0},
                    },
                },
            }),
        ];
        let mut output = AssistantMessage {
            content: Vec::new(),
            api: "openai-codex-responses".into(),
            provider: "openai-codex".into(),
            model: model.id.clone(),
            response_model: None,
            response_id: None,
            diagnostics: None,
            usage: Usage::default(),
            stop_reason: StopReason::Stop,
            stop_reason_raw: None,
            error_message: None,
            timestamp: 0,
            rest: Map::default(),
        };
        let (writer, _stream) = AssistantMessageEventStream::new();
        let mut processor = ResponsesStreamProcessor::new(
            model,
            &mut output,
            &writer,
            ResponsesStreamHooks::default(),
        );
        for event in events {
            let mapped = map_codex_event(event).expect("codex event mapping");
            processor.handle_event(&mapped.event).expect("stream event");
        }
        processor.finish().expect("stream finish");
        output
    }

    fn followup_request_input(
        model: &Model,
        output: AssistantMessage,
        tool_call_id: &str,
    ) -> Vec<Value> {
        let context = Context {
            system_prompt: Some("You are a helpful assistant.".into()),
            messages: vec![
                Message::User(UserMessage {
                    content: UserMessageContent::Text("run ls".into()),
                    timestamp: 0,
                    rest: Map::default(),
                }),
                Message::Assistant(output),
                Message::ToolResult(ToolResultMessage {
                    tool_call_id: tool_call_id.into(),
                    tool_name: "bash".into(),
                    content: vec![UserOrToolContent::Text(TextContent {
                        text: "ok".into(),
                        text_signature: None,
                        rest: Map::default(),
                    })],
                    details: None,
                    is_error: false,
                    timestamp: 0,
                    rest: Map::default(),
                }),
            ],
            tools: None,
        };
        let body = build_request_body(model, &context, &OpenAICodexResponsesOptions::default());
        body.get("input")
            .and_then(Value::as_array)
            .cloned()
            .expect("request input items")
    }

    fn assert_no_empty_ids(items: &[Value]) {
        for item in items {
            for key in ["id", "call_id"] {
                if let Some(Value::String(id)) = item.get(key) {
                    assert!(!id.is_empty(), "empty {key} in item: {item}");
                }
            }
        }
    }

    fn function_call_item(items: &[Value]) -> &Value {
        items
            .iter()
            .find(|item| item.get("type").and_then(Value::as_str) == Some("function_call"))
            .unwrap_or_else(|| panic!("missing function_call item in {items:?}"))
    }

    /// The follow-up request replays the recorded rows and every input item carries valid ids (the
    /// dogfood bug sent `input[2].id: ""`, rejected with `[ApiParam][invalid_id]`).
    #[test]
    fn codex_tool_call_followup_request_carries_valid_ids() {
        let model = codex_wire_model();
        let output = replay_codex_tool_call_turn(&model, Some("fc_123"));
        // The recorded rows carry the `call_id|item_id` encoding and the streamed arguments.
        let tool_call = match output.content.last() {
            Some(crate::types::AssistantContent::ToolCall(tool_call)) => tool_call,
            other => panic!("expected a recorded tool call, got {other:?}"),
        };
        assert_eq!(tool_call.id, "call_abc|fc_123");
        assert_eq!(tool_call.arguments["cmd"], json!("ls"));
        let items = followup_request_input(&model, output, "call_abc|fc_123");
        assert_no_empty_ids(&items);
        assert_eq!(
            items[0].get("role"),
            Some(&json!("user")),
            "expected the user row first: {items:?}"
        );
        let function_call = function_call_item(&items);
        assert_eq!(function_call.get("id"), Some(&json!("fc_123")));
        assert_eq!(function_call.get("call_id"), Some(&json!("call_abc")));
    }

    /// Degenerate wire shape: `function_call` items without an `fc_` item id. The recorded tool
    /// call id carries an empty item segment; the follow-up request must omit the `id` key (never
    /// `id: ""`).
    #[test]
    fn codex_followup_omits_missing_item_id_instead_of_sending_empty() {
        let model = codex_wire_model();
        let output = replay_codex_tool_call_turn(&model, None);
        let recorded_id = match output.content.last() {
            Some(crate::types::AssistantContent::ToolCall(tool_call)) => tool_call.id.clone(),
            other => panic!("expected a recorded tool call, got {other:?}"),
        };
        assert_eq!(recorded_id, "call_abc|");
        let items = followup_request_input(&model, output, &recorded_id);
        assert_no_empty_ids(&items);
        let function_call = function_call_item(&items);
        assert!(
            function_call.get("id").is_none(),
            "expected no item id on the degenerate replay: {function_call:?}"
        );
        assert_eq!(function_call.get("call_id"), Some(&json!("call_abc")));
    }

    // TS #2374: the stale-chain retry gate arms on real output only.
    #[test]
    fn codex_visible_event_classifier() {
        let visible = [
            "response.completed",
            "response.done",
            "response.incomplete",
            "response.output_item.added",
            "response.output_text.delta",
            "response.reasoning_summary_part.added",
            "response.content_part.added",
            "response.refusal.delta",
            "response.function_call_arguments.delta",
        ];
        for event_type in visible {
            let event = json!({ "type": event_type });
            assert!(
                is_codex_visible_response_event(&event),
                "{event_type} must be visible"
            );
        }
        let internal = [
            "response.created",
            "response.in_progress",
            "codex.response.metadata",
            "responsesapi.websocket_timing",
            "error",
        ];
        for event_type in internal {
            let event = json!({ "type": event_type });
            assert!(
                !is_codex_visible_response_event(&event),
                "{event_type} must stay internal"
            );
        }
        // A missing type is not output.
        assert!(!is_codex_visible_response_event(&json!({ "other": 1 })));
    }

    /// A mock Codex websocket server: one listener serving connections sequentially,
    /// each answering its scripted requests; the `response.create` bodies are captured so
    /// tests can assert the continuation anchoring.
    struct ScriptedCodexServer {
        port: u16,
        sent_bodies: std::sync::Arc<std::sync::Mutex<Vec<Value>>>,
    }

    fn codex_response_events(response_id: &str, message_id: &str, text: &str) -> Vec<Value> {
        vec![
            json!({ "type": "response.created", "response": { "id": response_id } }),
            json!({
                "type": "response.output_item.added",
                "output_index": 0,
                "item": { "type": "message", "id": message_id, "role": "assistant", "status": "in_progress", "content": [] },
            }),
            json!({
                "type": "response.content_part.added",
                "output_index": 0,
                "content_index": 0,
                "part": { "type": "output_text", "text": "" },
            }),
            json!({
                "type": "response.output_text.delta",
                "output_index": 0,
                "content_index": 0,
                "delta": text,
            }),
            // No `output_index` on the done item (the recorded-turn shape): the processor retires
            // the slot keyed by the done event's own index before reading it back, so a done event
            // carrying one would skip the item's text-signature capture.
            json!({
                "type": "response.output_item.done",
                "item": { "type": "message", "id": message_id, "role": "assistant", "status": "completed", "content": [{ "type": "output_text", "text": text }] },
            }),
            json!({
                "type": "response.completed",
                "response": {
                    "id": response_id,
                    "status": "completed",
                    "usage": { "input_tokens": 5, "output_tokens": 3, "total_tokens": 8 },
                },
            }),
        ]
    }

    fn codex_error_events(code: &str, message: &str) -> Vec<Value> {
        vec![json!({ "type": "error", "code": code, "message": message })]
    }

    /// Read one masked websocket frame from the client (the request body).
    async fn read_client_frame(
        socket: &mut tokio::net::TcpStream,
    ) -> anyhow::Result<Option<(u8, Vec<u8>)>> {
        use tokio::io::AsyncReadExt;
        let mut header = [0u8; 2];
        match socket.read_exact(&mut header).await {
            Ok(_) => {}
            Err(_) => return Ok(None),
        }
        let opcode = header[0] & 0x0F;
        let masked = header[1] & 0x80 != 0;
        let mut length = u64::from(header[1] & 0x7F);
        if length == 126 {
            let mut extended = [0u8; 2];
            socket.read_exact(&mut extended).await?;
            length = u64::from(u16::from_be_bytes(extended));
        } else if length == 127 {
            let mut extended = [0u8; 8];
            socket.read_exact(&mut extended).await?;
            length = u64::from_be_bytes(extended);
        }
        let mut mask = [0u8; 4];
        if masked {
            socket.read_exact(&mut mask).await?;
        }
        // The mocked client frame's wire length (u64) is the vec's usize sizing; test frames are tiny.
        #[allow(clippy::cast_possible_truncation)]
        let mut payload = vec![0u8; length as usize];
        socket.read_exact(&mut payload).await?;
        if masked {
            for (index, byte) in payload.iter_mut().enumerate() {
                *byte ^= mask[index % 4];
            }
        }
        Ok(Some((opcode, payload)))
    }

    /// Write one unmasked websocket text frame (server -> client events).
    async fn write_server_frame(
        socket: &mut tokio::net::TcpStream,
        payload: &Value,
    ) -> anyhow::Result<()> {
        use tokio::io::AsyncWriteExt;
        let body = serde_json::to_string(payload)?;
        let mut frame = vec![0x81u8];
        let length = body.len();
        // The guards bound the wire length fields (< 126 for u8, < 65_536 for u16).
        #[allow(clippy::cast_possible_truncation)]
        if length < 126 {
            frame.push(length as u8);
        } else if length < 65_536 {
            frame.push(126);
            frame.extend_from_slice(&(length as u16).to_be_bytes());
        } else {
            frame.push(127);
            frame.extend_from_slice(&(length as u64).to_be_bytes());
        }
        frame.extend_from_slice(body.as_bytes());
        socket.write_all(&frame).await?;
        Ok(())
    }

    /// Spawn the scripted server: `scripts[connection][request]` is the event list the server
    /// answers that request with. A connection whose scripts are exhausted is held until the client
    /// closes it.
    async fn spawn_scripted_codex_server(scripts: Vec<Vec<Vec<Value>>>) -> ScriptedCodexServer {
        use base64::Engine as _;
        use sha1::Digest as _;
        use tokio::io::AsyncWriteExt as _;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("mock bind");
        let port = listener.local_addr().unwrap().port();
        let sent_bodies = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sent_bodies_handle = std::sync::Arc::clone(&sent_bodies);
        tokio::spawn(async move {
            let serve = async move {
                for connection_scripts in scripts {
                    let (mut socket, _) = listener.accept().await.expect("mock accept");
                    let mut head = Vec::new();
                    let mut byte = [0u8; 1];
                    while !head.ends_with(b"\r\n\r\n") {
                        use tokio::io::AsyncReadExt;
                        socket.read_exact(&mut byte).await.expect("mock head");
                        head.push(byte[0]);
                    }
                    let head_text = String::from_utf8_lossy(&head).to_string();
                    let key = head_text
                        .lines()
                        .find_map(|line| {
                            line.split_once(": ")
                                .filter(|(name, _)| name.eq_ignore_ascii_case("sec-websocket-key"))
                                .map(|(_, value)| value.trim().to_string())
                        })
                        .expect("upgrade key");
                    let accept =
                        base64::engine::general_purpose::STANDARD.encode(sha1::Sha1::digest(
                            format!("{key}{}", "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").as_bytes(),
                        ));
                    socket
                        .write_all(
                            format!(
                                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
                            )
                            .as_bytes(),
                        )
                        .await
                        .expect("mock write");
                    let mut request_number = 0usize;
                    loop {
                        // One frame per iteration: requests answer their script in order; a close
                        // frame ends the connection (answered, so the close handshake completes).
                        let Some((opcode, payload)) = read_client_frame(&mut socket).await? else {
                            break;
                        };
                        if opcode == 8 {
                            socket.write_all(&[0x88, 0x02, 0x03, 0xE8]).await?;
                            break;
                        }
                        request_number += 1;
                        let body: Value = serde_json::from_slice(&payload).expect("request json");
                        sent_bodies_handle.lock().expect("bodies").push(body);
                        if let Some(script) = connection_scripts.get(request_number - 1) {
                            for event in script {
                                write_server_frame(&mut socket, event).await?;
                            }
                            // A script that ends in an error closes the connection: the client's
                            // read loop needs the close to finish its terminal bookkeeping.
                            let ends_in_error = script
                                .last()
                                .and_then(|event| event.get("type"))
                                .and_then(Value::as_str)
                                == Some("error");
                            if ends_in_error {
                                socket.write_all(&[0x88, 0x02, 0x03, 0xE8]).await?;
                            }
                        }
                    }
                }
                Ok::<(), anyhow::Error>(())
            };
            let _ = serve.await;
        });
        ScriptedCodexServer { port, sent_bodies }
    }

    fn mock_codex_token() -> String {
        use base64::Engine as _;
        let header = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(json!({ "alg": "RS256", "typ": "JWT" }).to_string());
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
            json!({ "https://api.openai.com/auth": { "chatgpt_account_id": "acct_mock" } })
                .to_string(),
        );
        format!("{header}.{payload}.sig")
    }

    fn codex_test_options(
        _server: &ScriptedCodexServer,
        session_id: &str,
    ) -> OpenAICodexResponsesOptions {
        OpenAICodexResponsesOptions {
            base: StreamOptions {
                api_key: Some(mock_codex_token()),
                transport: Some(Transport::WebsocketCached),
                session_id: Some(session_id.to_string()),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn codex_test_model(port: u16) -> Model {
        Model {
            base_url: format!("http://127.0.0.1:{port}"),
            ..codex_wire_model()
        }
    }

    fn codex_test_context(text: &str) -> Context {
        Context {
            system_prompt: Some("You are a helpful assistant.".to_string()),
            messages: vec![crate::types::Message::User(crate::types::UserMessage {
                content: crate::types::UserMessageContent::Text(text.to_string()),
                timestamp: 1,
                rest: Map::default(),
            })],
            tools: None,
        }
    }

    /// The follow-up turn's context: the full conversation (the first user row, the first assistant
    /// row, then the new user row).
    fn codex_followup_context(first: &AssistantMessage, text: &str) -> Context {
        Context {
            system_prompt: Some("You are a helpful assistant.".to_string()),
            messages: vec![
                crate::types::Message::User(crate::types::UserMessage {
                    content: crate::types::UserMessageContent::Text("Say hello".to_string()),
                    timestamp: 1,
                    rest: Map::default(),
                }),
                crate::types::Message::Assistant(first.clone()),
                crate::types::Message::User(crate::types::UserMessage {
                    content: crate::types::UserMessageContent::Text(text.to_string()),
                    timestamp: 2,
                    rest: Map::default(),
                }),
            ],
            tools: None,
        }
    }

    /// The first text block of a streamed assistant message.
    fn codex_message_text(message: &AssistantMessage) -> Option<String> {
        message.content.iter().find_map(|content| match content {
            crate::types::AssistantContent::Text(text) => Some(text.text.clone()),
            _ => None,
        })
    }

    /// Lifecycle and vendor metadata events before a stale `previous_response_id` rejection
    /// keep the attempt retryable; the provider retries once on a fresh socket with the full
    /// request body.
    #[tokio::test]
    async fn recovers_stale_chain_after_metadata_events() {
        let server = spawn_scripted_codex_server(vec![
            // Connection 1: request 1 completes (the cached chain anchor), request 2 rejects the
            // stale continuation after metadata events.
            vec![
                codex_response_events("resp_1", "msg_1", "Hello"),
                vec![
                    json!({ "type": "response.created", "response": { "id": "resp_stale" } }),
                    json!({ "type": "response.in_progress", "response": { "id": "resp_stale" } }),
                    json!({ "type": "codex.response.metadata", "headers": {} }),
                    json!({ "type": "responsesapi.websocket_timing", "elapsed_ms": 1 }),
                    codex_error_events(
                        "previous_response_not_found",
                        "Previous response with id 'resp_1' not found.",
                    )
                    .remove(0),
                ],
            ],
            // Connection 2: the chain-reset retry on a fresh socket.
            vec![codex_response_events("resp_2", "msg_2", "Done")],
        ])
        .await;
        let model = codex_test_model(server.port);
        let session_id = format!("session-chain-reset-metadata-{}", std::process::id());
        let options = codex_test_options(&server, &session_id);
        let first =
            stream_openai_codex_responses(&model, &codex_test_context("Say hello"), Some(&options))
                .result()
                .await;
        assert_eq!(
            codex_message_text(&first).as_deref(),
            Some("Hello"),
            "the first turn completes and anchors the chain"
        );
        assert_eq!(first.response_id.as_deref(), Some("resp_1"));
        let second_stream = stream_openai_codex_responses(
            &model,
            &codex_followup_context(&first, "Now finish"),
            Some(&options),
        );
        let events = second_stream.collect().await;
        let second = events
            .iter()
            .rev()
            .find_map(|event| match event {
                AssistantMessageEvent::Done { message, .. } => Some(message.clone()),
                AssistantMessageEvent::Error { error, .. } => Some(error.clone()),
                _ => None,
            })
            .expect("terminal event");
        assert_eq!(second.stop_reason, StopReason::Stop);
        assert_eq!(codex_message_text(&second).as_deref(), Some("Done"));
        assert_eq!(second.response_id.as_deref(), Some("resp_2"));
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, AssistantMessageEvent::Start { .. }))
                .count(),
            1
        );
        assert!(matches!(
            events.last(),
            Some(AssistantMessageEvent::Done { .. })
        ));

        let bodies = server.sent_bodies.lock().expect("bodies").clone();
        assert_eq!(bodies.len(), 3, "two requests + one retry: {bodies:?}");
        assert_eq!(
            bodies[1].get("previous_response_id"),
            Some(&json!("resp_1"))
        );
        assert!(
            bodies[2].get("previous_response_id").is_none(),
            "the retry sends the full context without the dead anchor: {bodies:?}"
        );
        // The metadata-supplied stale response id must not survive into the surfaced message.
        assert_eq!(second.response_id.as_deref(), Some("resp_2"));
    }

    /// The second half of the TS #2374 fix: when the chain-reset retry also fails, the surfaced
    /// error carries no dead continuation anchor.
    #[tokio::test]
    async fn retry_failure_surfaces_no_stale_response_id() {
        let server = spawn_scripted_codex_server(vec![
            vec![
                codex_response_events("resp_1", "msg_1", "Hello"),
                vec![
                    json!({ "type": "response.created", "response": { "id": "resp_stale" } }),
                    codex_error_events(
                        "previous_response_not_found",
                        "Previous response with id 'resp_1' not found.",
                    )
                    .remove(0),
                ],
            ],
            vec![codex_error_events(
                "previous_response_not_found",
                "Previous response with id 'resp_9' not found.",
            )],
        ])
        .await;
        let model = codex_test_model(server.port);
        let session_id = format!("session-chain-reset-retry-fail-{}", std::process::id());
        let options = codex_test_options(&server, &session_id);
        let first =
            stream_openai_codex_responses(&model, &codex_test_context("Say hello"), Some(&options))
                .result()
                .await;
        assert_eq!(first.stop_reason, StopReason::Stop);

        let second = stream_openai_codex_responses(
            &model,
            &codex_followup_context(&first, "Now finish"),
            Some(&options),
        )
        .result()
        .await;
        assert_eq!(second.stop_reason, StopReason::Error);
        assert_eq!(
            second.error_message.as_deref(),
            Some("Codex error: Previous response with id 'resp_9' not found.")
        );
        assert!(
            second.response_id.is_none(),
            "the dead continuation anchor must not survive the surfaced error"
        );
        let bodies = server.sent_bodies.lock().expect("bodies").clone();
        assert_eq!(bodies.len(), 3, "two requests + one retry: {bodies:?}");
        assert!(
            bodies[2].get("previous_response_id").is_none(),
            "the retry sends the full context: {bodies:?}"
        );
    }

    /// A reused session WebSocket serves each request under that request's own abort signal
    /// (#3618). The first request's token fires when its stream is dropped; the follow-up turn on
    /// the same connection must still complete, chain onto the first response, and carry the same
    /// session cache key.
    #[tokio::test]
    async fn reused_connection_follow_up_ignores_the_first_requests_cancelled_signal() {
        let server = spawn_scripted_codex_server(vec![vec![
            codex_response_events("resp_1", "msg_1", "Hello"),
            codex_response_events("resp_2", "msg_2", "Done"),
        ]])
        .await;
        let model = codex_test_model(server.port);
        let session_id = format!("session-reuse-own-signal-{}", std::process::id());
        let first_signal = tokio_util::sync::CancellationToken::new();
        let mut first_options = codex_test_options(&server, &session_id);
        first_options.base.signal = Some(first_signal.clone());
        let first = stream_openai_codex_responses(
            &model,
            &codex_test_context("Say hello"),
            Some(&first_options),
        )
        .result()
        .await;
        assert_eq!(codex_message_text(&first).as_deref(), Some("Hello"));
        // The session layer cancels a finished request's token when its stream is dropped.
        first_signal.cancel();

        let mut second_options = codex_test_options(&server, &session_id);
        second_options.base.signal = Some(tokio_util::sync::CancellationToken::new());
        let second = stream_openai_codex_responses(
            &model,
            &codex_followup_context(&first, "Now finish"),
            Some(&second_options),
        )
        .result()
        .await;
        assert_eq!(
            (second.stop_reason, codex_message_text(&second).as_deref()),
            (StopReason::Stop, Some("Done")),
            "the follow-up completes: {:?}",
            second.error_message
        );

        let bodies = server.sent_bodies.lock().expect("bodies").clone();
        assert_eq!(
            bodies.len(),
            2,
            "both requests ride one connection: {bodies:?}"
        );
        assert_eq!(
            bodies[1].get("previous_response_id"),
            Some(&json!("resp_1"))
        );
        let cache_keys: Vec<_> = bodies
            .iter()
            .map(|body| body.get("prompt_cache_key").cloned())
            .collect();
        assert_eq!(cache_keys, vec![Some(json!(session_id)); 2]);
    }

    /// A request aborted after it acquired the session's cached connection but before its
    /// `response.create` went out still releases the connection: the session's next turn rides a
    /// cached connection again, so the turn after it continues the chain.
    #[tokio::test]
    async fn an_abort_before_the_send_releases_the_cached_connection() {
        let server = spawn_scripted_codex_server(vec![
            vec![codex_response_events("resp_1", "msg_1", "Hello")],
            vec![
                codex_response_events("resp_3", "msg_3", "Hello again"),
                codex_response_events("resp_4", "msg_4", "Done"),
            ],
        ])
        .await;
        let model = codex_test_model(server.port);
        let session_id = format!("session-abort-before-send-{}", std::process::id());
        let options = codex_test_options(&server, &session_id);
        let first =
            stream_openai_codex_responses(&model, &codex_test_context("Say hello"), Some(&options))
                .result()
                .await;
        assert_eq!(first.stop_reason, StopReason::Stop);

        // The abort lands after the provider's entry check, while the payload is being built: the
        // attempt still acquires the idle cached connection and fails in `send_request`.
        let signal = tokio_util::sync::CancellationToken::new();
        let mut aborted_options = codex_test_options(&server, &session_id);
        aborted_options.base.signal = Some(signal.clone());
        aborted_options.base.on_payload = Some(std::sync::Arc::new(move |_, _| {
            signal.cancel();
            None
        }));
        let aborted = stream_openai_codex_responses(
            &model,
            &codex_followup_context(&first, "Now finish"),
            Some(&aborted_options),
        )
        .result()
        .await;
        assert_eq!(aborted.stop_reason, StopReason::Aborted);
        assert!(
            !session::session_state()
                .lock()
                .expect("session state")
                .connections
                .get(&session_id)
                .is_some_and(|entry| entry.busy),
            "the aborted request must not leave the session's connection busy"
        );

        let third =
            stream_openai_codex_responses(&model, &codex_test_context("Say hello"), Some(&options))
                .result()
                .await;
        assert_eq!(third.response_id.as_deref(), Some("resp_3"));
        let fourth = stream_openai_codex_responses(
            &model,
            &codex_followup_context(&third, "Now finish"),
            Some(&options),
        )
        .result()
        .await;
        assert_eq!(codex_message_text(&fourth).as_deref(), Some("Done"));
        let bodies = server.sent_bodies.lock().expect("bodies").clone();
        assert_eq!(
            bodies.len(),
            3,
            "the aborted request never reached the server: {bodies:?}"
        );
        assert_eq!(
            bodies[2].get("previous_response_id"),
            Some(&json!("resp_3")),
            "the turn after the abort continues the chain"
        );
    }

    #[test]
    fn gpt_6_2_codex_sends_reusable_system_prompt_as_initial_developer_input_item() {
        let mut model = codex_wire_model();
        model.id = "gpt-6.2-sol".into();

        // Explicit system prompt: goes into input[0] as role="developer" (input_text),
        // without duplicating it in top-level "instructions".
        let context = Context {
            system_prompt: Some("Reusable session guidance.".into()),
            messages: vec![Message::User(crate::types::UserMessage {
                content: UserMessageContent::Text("hello".into()),
                timestamp: 1,
                rest: Map::default(),
            })],
            tools: None,
        };
        let body = build_request_body(&model, &context, &OpenAICodexResponsesOptions::default());
        assert!(
            body.get("instructions").is_none(),
            "GPT-6.2 reusable guidance must not duplicate into top-level instructions: {body}"
        );
        let input = body["input"].as_array().expect("input array");
        assert_eq!(input.len(), 2);
        assert_eq!(
            input[0],
            json!({
                "role": "developer",
                "content": [{ "type": "input_text", "text": "Reusable session guidance." }]
            })
        );
        assert_eq!(input[1]["role"], json!("user"));

        // Default fallback when system_prompt is None stays preserved in input[0].
        let fallback_context = Context {
            system_prompt: None,
            messages: context.messages.clone(),
            tools: None,
        };
        let fallback_body = build_request_body(
            &model,
            &fallback_context,
            &OpenAICodexResponsesOptions::default(),
        );
        assert!(fallback_body.get("instructions").is_none());
        assert_eq!(
            fallback_body["input"][0],
            json!({
                "role": "developer",
                "content": [{ "type": "input_text", "text": "You are a helpful assistant." }]
            })
        );

        // Older Codex models retain top-level instructions unchanged.
        let older = codex_wire_model();
        let older_body =
            build_request_body(&older, &context, &OpenAICodexResponsesOptions::default());
        assert_eq!(
            older_body.get("instructions"),
            Some(&json!("Reusable session guidance."))
        );
        assert_eq!(older_body["input"][0]["role"], json!("user"));
    }

    #[test]
    fn uses_developer_input_matches_gpt_6_2_and_later_versions_numerically() {
        let matches_id = |id: &str| {
            let mut model = codex_wire_model();
            model.id = id.into();
            uses_developer_input_for_system_prompt(&model)
        };
        for expected_true in [
            "gpt-6.2",
            "gpt-6.2-sol",
            "gpt-6.3-astra",
            "gpt-6.10",
            "gpt-6.20-mini",
            "gpt-7",
            "gpt-7.0",
            "gpt-7.0-mini",
            "openai-codex/gpt-6.3-astra",
            "GPT-6.3-ASTRA",
        ] {
            assert!(
                matches_id(expected_true),
                "{expected_true} should use developer input for system prompt"
            );
        }
        for expected_false in [
            "gpt-6.1",
            "gpt-6.1-mini",
            "gpt-6.0",
            "gpt-6",
            "gpt-6-mini",
            "gpt-5.4",
            "gpt-4o",
            "gpt-6o",
            "gpt-6.",
            "o3",
            "o4-mini",
        ] {
            assert!(
                !matches_id(expected_false),
                "{expected_false} must not use developer input for system prompt"
            );
        }

        let mut astra = codex_wire_model();
        astra.id = "gpt-6.3-astra".into();
        let context = Context {
            system_prompt: Some("Reusable session guidance.".into()),
            messages: vec![Message::User(crate::types::UserMessage {
                content: UserMessageContent::Text("hello".into()),
                timestamp: 1,
                rest: Map::default(),
            })],
            tools: None,
        };
        let body = build_request_body(&astra, &context, &OpenAICodexResponsesOptions::default());
        assert!(body.get("instructions").is_none(), "got: {body}");
        assert_eq!(
            body["input"][0],
            json!({
                "role": "developer",
                "content": [{ "type": "input_text", "text": "Reusable session guidance." }]
            })
        );
        assert_eq!(body["input"][1]["role"], json!("user"));
    }

    #[test]
    fn gpt_6_2_developer_prefix_integrates_with_websocket_continuation_and_fallback() {
        let mut model = codex_wire_model();
        model.id = "gpt-6.2-sol".into();
        let turn1 = Context {
            system_prompt: Some("Stable guidance.".into()),
            messages: vec![Message::User(crate::types::UserMessage {
                content: UserMessageContent::Text("turn 1".into()),
                timestamp: 1,
                rest: Map::default(),
            })],
            tools: None,
        };
        let body1 = build_request_body(&model, &turn1, &OpenAICodexResponsesOptions::default());
        let continuation = ContinuationState {
            last_request_body: body1,
            last_response_id: "resp_1".into(),
            last_response_items: Vec::new(),
            connection_id: 7,
        };

        // Unchanged developer prefix + new user turn -> sends delta only, no duplicate developer item.
        let mut turn2 = turn1;
        turn2
            .messages
            .push(Message::User(crate::types::UserMessage {
                content: UserMessageContent::Text("turn 2".into()),
                timestamp: 2,
                rest: Map::default(),
            }));
        let body2 = build_request_body(&model, &turn2, &OpenAICodexResponsesOptions::default());
        let ws2 = build_cached_websocket_request_body(Some(&continuation), &body2, 7);
        assert_eq!(ws2.get("previous_response_id"), Some(&json!("resp_1")));
        let delta_input = ws2["input"].as_array().expect("delta input");
        assert_eq!(delta_input.len(), 1);
        assert_eq!(delta_input[0]["role"], json!("user"));

        // Edited developer prefix -> falls back to full input without previous_response_id.
        let mut edited = turn2;
        edited.system_prompt = Some("Changed guidance.".into());
        let body_edited =
            build_request_body(&model, &edited, &OpenAICodexResponsesOptions::default());
        let ws_edited = build_cached_websocket_request_body(Some(&continuation), &body_edited, 7);
        assert!(ws_edited.get("previous_response_id").is_none());
        let full_input = ws_edited["input"].as_array().expect("full input");
        assert_eq!(full_input.len(), 3);
        assert_eq!(full_input[0]["role"], json!("developer"));
    }

    #[test]
    fn chatgpt_codex_backend_filters_mapped_none_effort_for_astra_and_sol() {
        let context = Context {
            system_prompt: Some("Reply briefly.".into()),
            messages: vec![Message::User(crate::types::UserMessage {
                content: UserMessageContent::Text("hi".into()),
                timestamp: 1,
                rest: Map::default(),
            })],
            tools: None,
        };
        let mapped_none = std::collections::BTreeMap::from([(
            ModelThinkingLevel::Minimal,
            Some("none".to_string()),
        )]);
        let options = OpenAICodexResponsesOptions {
            reasoning_effort: Some(ModelThinkingLevel::Minimal),
            ..Default::default()
        };

        // Astra and Sol on the ChatGPT Codex backend (default empty base_url or explicit URL)
        // omit mapped "none" reasoning effort.
        for (model_id, base_url) in [
            ("gpt-6.2-astra", ""),
            ("gpt-6.2-sol", "https://chatgpt.com/backend-api"),
            ("gpt-6.2-sol", "https://api.chatgpt.com/backend-api/codex"),
        ] {
            let mut model = codex_wire_model();
            model.id = model_id.into();
            model.base_url = base_url.into();
            model.thinking_level_map = Some(mapped_none.clone());
            let body = build_request_body(&model, &context, &options);
            assert!(
                body.get("reasoning").is_none(),
                "{model_id} at {base_url:?} must omit mapped reasoning.effort: none"
            );
        }

        // Non-none effort on Astra/Sol is preserved.
        let mut astra_low = codex_wire_model();
        astra_low.id = "gpt-6.2-astra".into();
        let low_options = OpenAICodexResponsesOptions {
            reasoning_effort: Some(ModelThinkingLevel::Low),
            ..Default::default()
        };
        let low_body = build_request_body(&astra_low, &context, &low_options);
        assert_eq!(low_body["reasoning"]["effort"], json!("low"));

        // Non-Astra/Sol models and non-ChatGPT gateways (including lookalike hosts or other paths)
        // preserve mapped "none".
        for (model_id, base_url) in [
            ("gpt-5.4", "https://chatgpt.com/backend-api"),
            ("gpt-6.2-astra", "https://api.example.com/v1"),
            ("gpt-6.2-astra", "https://evil-chatgpt.com/backend-api"),
            ("gpt-6.2-sol", "https://chatgpt.com/other/codex"),
        ] {
            let mut model = codex_wire_model();
            model.id = model_id.into();
            model.base_url = base_url.into();
            model.thinking_level_map = Some(mapped_none.clone());
            let body = build_request_body(&model, &context, &options);
            assert_eq!(
                body["reasoning"]["effort"],
                json!("none"),
                "{model_id} at {base_url:?} should preserve mapped none effort"
            );
        }
    }

    /// A wire model priced at the discussion #4501 fixture rates.
    fn codex_rated_wire_model() -> Model {
        Model {
            cost: crate::types::ModelCost {
                input: 2.0.into(),
                output: 10.0.into(),
                cache_read: 0.1.into(),
                cache_write: 2.5.into(),
            },
            ..codex_wire_model()
        }
    }

    /// The discussion #4501 failed-response fixture: a `response.failed` event whose response
    /// still reports billed usage.
    fn codex_failed_response_events() -> Vec<Value> {
        vec![
            json!({ "type": "response.created", "response": { "id": "resp_fixture" } }),
            json!({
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
            }),
        ]
    }

    fn assert_failed_usage_retained(message: &AssistantMessage) {
        // 700 ordinary input, 200 cache reads, 100 cache writes, 50 output (#4451 split).
        assert_eq!(
            (
                message.usage.input,
                message.usage.cache_read,
                message.usage.cache_write,
                message.usage.output
            ),
            (700, 200, 100, 50),
            "the failed turn keeps its reported usage"
        );
        assert_eq!(message.usage.total_tokens, 1050);
        // $2/M input + $10/M output + $0.10/M reads + $2.50/M writes = $0.00217.
        assert!(
            (message.usage.cost.total.as_f64() - 0.00217).abs() < 1e-12,
            "cost: {}",
            message.usage.cost.total.as_f64()
        );
    }

    /// Discussion #4501 over SSE: the mapper still surfaces the Codex API error unchanged
    /// while the failed response's reported usage stays on the message.
    #[test]
    fn codex_sse_failed_response_retains_reported_usage() {
        let model = codex_rated_wire_model();
        let mut output = AssistantMessage {
            content: Vec::new(),
            api: "openai-codex-responses".into(),
            provider: "openai-codex".into(),
            model: model.id.clone(),
            response_model: None,
            response_id: None,
            diagnostics: None,
            usage: Usage::default(),
            stop_reason: StopReason::Stop,
            stop_reason_raw: None,
            error_message: None,
            timestamp: 0,
            rest: Map::default(),
        };
        let (writer, _stream) = AssistantMessageEventStream::new();
        let mut processor = ResponsesStreamProcessor::new(
            &model,
            &mut output,
            &writer,
            ResponsesStreamHooks::default(),
        );
        let mut decoder = SseDecoder::new();
        let events = codex_failed_response_events();
        let body = serde_json::to_string(&events.last().cloned().unwrap()).unwrap();
        let chunk = format!("event: response.failed\ndata: {body}\n\n");
        let result = process_sse_chunk(&chunk, &mut decoder, &model, &mut processor);
        let Err(ProviderError::Http(http)) = &result else {
            panic!("expected the codex api error, got {result:?}");
        };
        assert_eq!(http.message, "fixture failure");
        assert_eq!(http.provider_error_type.as_deref(), Some("server_error"));
        assert_failed_usage_retained(&output);
    }

    /// Discussion #4501 over WebSocket (the transport the cached session path uses): the
    /// failed turn's error message keeps the provider-reported usage and its cost.
    #[tokio::test]
    async fn codex_websocket_failed_response_retains_reported_usage() {
        let server = spawn_scripted_codex_server(vec![vec![codex_failed_response_events()]]).await;
        let model = Model {
            base_url: format!("http://127.0.0.1:{}", server.port),
            ..codex_rated_wire_model()
        };
        let session_id = format!("session-failed-usage-{}", std::process::id());
        let options = codex_test_options(&server, &session_id);
        let result =
            stream_openai_codex_responses(&model, &codex_test_context("Say hello"), Some(&options))
                .result()
                .await;
        assert_eq!(result.stop_reason, StopReason::Error);
        assert_eq!(result.error_message.as_deref(), Some("fixture failure"));
        assert_failed_usage_retained(&result);
    }

    #[tokio::test]
    async fn stream_simple_forwards_service_tier_and_drops_flex_on_chatgpt_codex() {
        let capture = |model: &Model, tier: Option<ServiceTier>| {
            let model = model.clone();
            async move {
                let captured = std::sync::Arc::new(std::sync::Mutex::new(None::<Value>));
                let captured_for_hook = std::sync::Arc::clone(&captured);
                let signal = tokio_util::sync::CancellationToken::new();
                let signal_for_hook = signal.clone();
                let mut options = SimpleStreamOptions::default();
                options.base.api_key = Some(mock_codex_token());
                options.base.service_tier = tier;
                options.base.signal = Some(signal);
                options.base.on_payload = Some(std::sync::Arc::new(move |payload, _| {
                    *captured_for_hook.lock().unwrap() = Some(payload);
                    signal_for_hook.cancel();
                    None
                }));
                let result = stream_simple_openai_codex_responses(
                    &model,
                    &codex_test_context("hi"),
                    Some(&options),
                )
                .result()
                .await;
                assert_eq!(result.stop_reason, StopReason::Aborted);
                let payload = captured
                    .lock()
                    .unwrap()
                    .clone()
                    .expect("on_payload captured outgoing JSON");
                payload
            }
        };

        let mut model = codex_test_model(1);
        model.id = "gpt-5.5".to_string();
        model.base_url = "https://chatgpt.com/backend-api".to_string();

        assert_eq!(
            capture(&model, Some(ServiceTier::Priority)).await["service_tier"],
            json!("priority")
        );
        assert_eq!(
            capture(&model, Some(ServiceTier::Default)).await["service_tier"],
            json!("default")
        );
        assert!(capture(&model, Some(ServiceTier::Flex))
            .await
            .get("service_tier")
            .is_none());
        assert!(capture(&model, None).await.get("service_tier").is_none());

        let override_opts = OpenAICodexResponsesOptions {
            base: StreamOptions {
                service_tier: Some(ServiceTier::Priority),
                ..Default::default()
            },
            service_tier: Some(ServiceTier::Default),
            ..Default::default()
        };
        assert_eq!(
            resolve_codex_request_service_tier(&model, &override_opts),
            Some(ServiceTier::Default)
        );
        assert_eq!(
            resolve_codex_request_service_tier(
                &model,
                &OpenAICodexResponsesOptions {
                    service_tier: Some(ServiceTier::Flex),
                    ..Default::default()
                },
            ),
            None
        );
    }

    #[tokio::test]
    async fn simple_stream_honors_explicit_off_thinking_level_map_on_custom_endpoints() {
        let capture = |model: &Model, reasoning: Option<ModelThinkingLevel>| {
            let model = model.clone();
            async move {
                let captured = std::sync::Arc::new(std::sync::Mutex::new(None::<Value>));
                let captured_for_hook = std::sync::Arc::clone(&captured);
                let signal = tokio_util::sync::CancellationToken::new();
                let signal_for_hook = signal.clone();
                let mut options = SimpleStreamOptions::default();
                options.base.api_key = Some(mock_codex_token());
                options.base.signal = Some(signal);
                options.reasoning = reasoning;
                options.base.on_payload = Some(std::sync::Arc::new(move |payload, _| {
                    *captured_for_hook.lock().unwrap() = Some(payload);
                    signal_for_hook.cancel();
                    None
                }));
                let result = stream_simple_openai_codex_responses(
                    &model,
                    &Context {
                        system_prompt: Some("sys".into()),
                        messages: vec![Message::User(UserMessage {
                            content: UserMessageContent::Text("hi".into()),
                            timestamp: 0,
                            rest: Map::default(),
                        })],
                        tools: None,
                    },
                    Some(&options),
                )
                .result()
                .await;
                assert_eq!(result.stop_reason, StopReason::Aborted);
                let payload = captured
                    .lock()
                    .unwrap()
                    .clone()
                    .expect("on_payload captured outgoing JSON");
                payload
            }
        };

        let mut custom = codex_test_model(1);
        custom.id = "example-reasoner".to_string();
        custom.base_url = "http://127.0.0.1:9/v1".to_string();
        custom.thinking_level_map = Some(std::collections::BTreeMap::from([
            (ModelThinkingLevel::Off, Some("none".to_string())),
            (ModelThinkingLevel::Minimal, Some("none".to_string())),
            (ModelThinkingLevel::Low, Some("low".to_string())),
        ]));

        assert_eq!(
            capture(&custom, Some(ModelThinkingLevel::Off)).await["reasoning"]["effort"],
            json!("none")
        );
        assert_eq!(
            capture(&custom, Some(ModelThinkingLevel::Minimal)).await["reasoning"]["effort"],
            json!("none")
        );
        assert_eq!(
            capture(&custom, Some(ModelThinkingLevel::Low)).await["reasoning"]["effort"],
            json!("low")
        );
        assert!(capture(&custom, None).await.get("reasoning").is_none());

        // Omitted `off` key continues omitting `reasoning`.
        let mut unmapped_off = custom.clone();
        unmapped_off.thinking_level_map = Some(std::collections::BTreeMap::from([(
            ModelThinkingLevel::Low,
            Some("low".to_string()),
        )]));
        assert!(capture(&unmapped_off, Some(ModelThinkingLevel::Off))
            .await
            .get("reasoning")
            .is_none());

        // Explicit `off: null` keeps `off` unavailable and clamps to the lowest supported level.
        let mut null_off = custom.clone();
        null_off.thinking_level_map = Some(std::collections::BTreeMap::from([
            (ModelThinkingLevel::Off, None),
            (ModelThinkingLevel::Minimal, None),
            (ModelThinkingLevel::Low, Some("low".to_string())),
        ]));
        assert_eq!(
            capture(&null_off, Some(ModelThinkingLevel::Off)).await["reasoning"]["effort"],
            json!("low")
        );

        // Existing ChatGPT Astra/Sol guard still omits literal `"none"`.
        let mut chatgpt_astra = custom.clone();
        chatgpt_astra.id = "gpt-6.3-astra".to_string();
        chatgpt_astra.base_url = "https://chatgpt.com/backend-api".to_string();
        assert!(capture(&chatgpt_astra, Some(ModelThinkingLevel::Off))
            .await
            .get("reasoning")
            .is_none());
    }
}
