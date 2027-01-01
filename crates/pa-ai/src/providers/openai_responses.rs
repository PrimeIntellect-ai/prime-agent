//! `OpenAI` Responses API streaming provider: session-affinity headers, prompt-cache retention,
//! reasoning params with encrypted-content include, service-tier pricing, and the shared Responses
//! stream processor.

use serde_json::{json, Map, Value};

use crate::env_api_keys::get_env_api_key;
use crate::event_stream::{
    create_assistant_message_event_stream, AssistantMessageEvent, AssistantMessageEventStream,
    AssistantMessageEventWriter,
};
use crate::models::{clamp_thinking_level, supports_thinking};
use crate::providers::openai_responses_shared::{
    apply_service_tier_pricing, convert_responses_messages, convert_responses_tools,
    ConvertResponsesMessagesOptions, ConvertResponsesToolsOptions, ReasoningSummary,
    ResponsesStreamHooks, OPENAI_TOOL_CALL_PROVIDERS,
};
use crate::providers::simple_options::build_base_options;
use crate::registry::Provider;
use crate::types::{
    done_reason, error_reason, AssistantMessage, CacheRetention, Context, Model, ModelExt,
    ModelThinkingLevel, ServiceTier, SimpleStreamOptions, StopReason, StreamOptions, Usage,
};
use crate::utils_inner::diagnostics::now_ms;
use crate::utils_inner::http::{send, HttpResponse, RequestOptions};
use crate::utils_inner::json_parse::{parse_json_with_repair, parse_streaming_json};
use crate::utils_inner::sse::SseDecoder;
use crate::utils_inner::stream_failure::{
    format_stream_failure_message, record_stream_failure, stream_failure_from_stop_reason,
    ProviderError,
};

pub const API_OPENAI_RESPONSES: &str = "openai-responses";

fn resolve_cache_retention(cache_retention: Option<CacheRetention>) -> CacheRetention {
    if let Some(retention) = cache_retention {
        return retention;
    }
    if std::env::var("PI_CACHE_RETENTION").as_deref() == Ok("long") {
        return CacheRetention::Long;
    }
    CacheRetention::Short
}

/// Resolved compat (`Required<OpenAIResponsesCompat>`).
pub struct ResolvedResponsesCompat {
    pub send_session_id_header: bool,
    pub supports_long_cache_retention: bool,
}

pub fn get_responses_compat(model: &Model) -> ResolvedResponsesCompat {
    // TS reads the responses compat directly: the wire object cannot tag its shape, and a
    // shared-key-only object still decodes — every field is optional and unknown keys are ignored,
    // so the responses view of any compat object is lossless for this API.
    let compat = model.compat.as_ref().and_then(|compat| {
        serde_json::from_value::<pa_types::ai::OpenAiResponsesCompat>(compat.raw.clone().into())
            .ok()
    });
    ResolvedResponsesCompat {
        send_session_id_header: compat
            .as_ref()
            .and_then(|c| c.send_session_id_header)
            .unwrap_or(true),
        supports_long_cache_retention: compat
            .as_ref()
            .and_then(|c| c.supports_long_cache_retention)
            .unwrap_or(true),
    }
}

fn get_prompt_cache_retention(
    compat: &ResolvedResponsesCompat,
    cache_retention: CacheRetention,
) -> Option<&'static str> {
    if cache_retention == CacheRetention::Long && compat.supports_long_cache_retention {
        Some("24h")
    } else {
        None
    }
}

/// Provider-native options.
#[derive(Clone, Default)]
pub struct OpenAIResponsesOptions {
    pub base: StreamOptions,
    pub reasoning_effort: Option<ModelThinkingLevel>,
    pub reasoning_summary: Option<ReasoningSummary>,
    /// Overrides `base.service_tier` when set.
    pub service_tier: Option<ServiceTier>,
}

impl OpenAIResponsesOptions {
    pub fn from_base(base: StreamOptions) -> Self {
        Self {
            base,
            reasoning_effort: None,
            reasoning_summary: None,
            service_tier: None,
        }
    }
}

fn resolve_request_service_tier(
    model: &Model,
    options: &OpenAIResponsesOptions,
) -> Option<ServiceTier> {
    // Only native OpenAI Responses endpoints accept OpenAI's service_tier field;
    // GitHub Copilot and custom openai-responses providers may reject the field (400).
    if model.provider != "openai" {
        return None;
    }
    options.service_tier.or(options.base.service_tier)
}

pub fn stream_openai_responses(
    model: &Model,
    context: &Context,
    options: Option<&OpenAIResponsesOptions>,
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
                output.error_message = Some(format_stream_failure_message(&error));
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

fn build_headers(
    model: &Model,
    api_key: &str,
    options: &OpenAIResponsesOptions,
    cache_session_id: Option<&str>,
) -> Vec<(String, String)> {
    let compat = get_responses_compat(model);
    // The default Authorization goes in first so model and caller headers replace it (header names
    // compare case-insensitively) instead of shipping a second Authorization alongside theirs.
    let mut headers: Vec<(String, String)> =
        vec![("Authorization".into(), format!("Bearer {api_key}"))];
    for (name, value) in model.headers.iter().flatten() {
        headers.retain(|(existing, _)| !existing.eq_ignore_ascii_case(name));
        headers.push((name.clone(), value.clone()));
    }
    if let Some(cache_session_id) = cache_session_id {
        if compat.send_session_id_header {
            headers.push(("session_id".into(), cache_session_id.to_string()));
        }
        headers.push(("x-client-request-id".into(), cache_session_id.to_string()));
    }
    if let Some(options_headers) = &options.base.headers {
        for (name, value) in options_headers {
            headers.retain(|(existing, _)| !existing.eq_ignore_ascii_case(name));
            headers.push((name.clone(), value.clone()));
        }
    }
    crate::providers::opencode_headers::apply(
        &mut headers,
        &model.provider,
        options.base.session_id.as_deref(),
    );
    headers
}

fn build_params(model: &Model, context: &Context, options: &OpenAIResponsesOptions) -> Value {
    let messages = convert_responses_messages(
        model,
        context,
        &OPENAI_TOOL_CALL_PROVIDERS,
        ConvertResponsesMessagesOptions::include_system_prompt(),
    );

    let cache_retention = resolve_cache_retention(options.base.cache_retention);
    let compat = get_responses_compat(model);
    let mut params = Map::new();
    params.insert("model".into(), json!(model.id));
    params.insert("input".into(), json!(messages));
    params.insert("stream".into(), json!(true));
    if cache_retention != CacheRetention::None {
        if let Some(session_id) = &options.base.session_id {
            params.insert("prompt_cache_key".into(), json!(session_id));
        }
    }
    if let Some(retention) = get_prompt_cache_retention(&compat, cache_retention) {
        params.insert("prompt_cache_retention".into(), json!(retention));
    }
    params.insert("store".into(), json!(false));

    if let Some(max_tokens) = options.base.max_tokens {
        params.insert("max_output_tokens".into(), json!(max_tokens));
    }
    if let Some(temperature) = options.base.temperature {
        params.insert("temperature".into(), json!(temperature));
    }
    if let Some(service_tier) = resolve_request_service_tier(model, options) {
        params.insert(
            "service_tier".into(),
            serde_json::to_value(service_tier).unwrap_or(Value::Null),
        );
    }
    if let Some(tools) = &context.tools {
        if !tools.is_empty() {
            params.insert(
                "tools".into(),
                json!(convert_responses_tools(
                    tools,
                    ConvertResponsesToolsOptions { strict: None }
                )),
            );
        }
    }
    if supports_thinking(model) {
        if options.reasoning_effort.is_some() || options.reasoning_summary.is_some() {
            let effort = match options.reasoning_effort {
                Some(effort) => model
                    .thinking_level_map_value(effort)
                    .and_then(Option::<&String>::cloned)
                    .unwrap_or_else(|| effort.wire_name().to_string()),
                None => "medium".to_string(),
            };
            let summary = options.reasoning_summary.map_or(
                "auto",
                super::openai_responses_hooks::ReasoningSummary::as_str,
            );
            params.insert(
                "reasoning".into(),
                json!({ "effort": effort, "summary": summary }),
            );
            params.insert("include".into(), json!(["reasoning.encrypted_content"]));
        } else if model.provider != "github-copilot" {
            let off_null = model
                .thinking_level_map_value(ModelThinkingLevel::Off)
                .is_some_and(|value| value.is_none());
            if !off_null {
                let off_value = model
                    .thinking_level_map_value(ModelThinkingLevel::Off)
                    .and_then(Option::<&String>::cloned)
                    .unwrap_or_else(|| "none".to_string());
                params.insert("reasoning".into(), json!({ "effort": off_value }));
            }
        }
        if model.provider == "xai" {
            params.insert("include".into(), json!(["reasoning.encrypted_content"]));
        }
    }

    Value::Object(params)
}

// Long by design: mirrors the provider's stream shape.
#[allow(clippy::too_many_lines)]
async fn run_stream(
    model: &Model,
    context: &Context,
    options: Option<&OpenAIResponsesOptions>,
    output: &mut AssistantMessage,
    writer: &AssistantMessageEventWriter,
) -> Result<(), ProviderError> {
    let options = options.cloned().unwrap_or_default();
    let api_key = options
        .base
        .api_key
        .clone()
        .or_else(|| get_env_api_key(&model.provider))
        .unwrap_or_default();
    let cache_retention = resolve_cache_retention(options.base.cache_retention);
    let cache_session_id = if cache_retention == CacheRetention::None {
        None
    } else {
        options.base.session_id.clone()
    };

    let mut params = build_params(model, context, &options);
    if let Some(on_payload) = &options.base.on_payload {
        if let Some(next) = on_payload(params.clone(), model) {
            params = next;
        }
    }

    let url = format!("{}/responses", model.base_url.trim_end_matches('/'));
    let headers = build_headers(model, &api_key, &options, cache_session_id.as_deref());
    let mut response: HttpResponse = send(RequestOptions {
        method: reqwest::Method::POST,
        url,
        headers,
        body: Some(params.to_string()),
        signal: options.base.signal.clone(),
        timeout_ms: options.base.timeout_ms,
        connection: crate::utils_inner::stream_failure::ConnectionErrorProfile::Sdk,
        transport: crate::utils_inner::http::Transport::Http1,
    })
    .await?;

    if let Some(on_response) = &options.base.on_response {
        on_response(
            crate::types::ProviderResponse {
                status: response.status,
                headers: response.headers.clone().into_iter().collect(),
            },
            model,
        );
    }
    let request_id = response.headers.get("x-request-id").cloned();

    if response.status >= 400 {
        let body = response.read_all_text().await.unwrap_or_default();
        return Err(ProviderError::from_http_status_body(
            response.status,
            &body,
            response.headers.clone(),
        ));
    }

    writer.push(AssistantMessageEvent::Start {
        partial: output.clone(),
    });

    let model_id = model.id.clone();
    let hooks = ResponsesStreamHooks {
        request_service_tier: resolve_request_service_tier(model, &options),
        resolve_service_tier: None,
        apply_service_tier_pricing: Some(Box::new(move |usage, service_tier| {
            apply_service_tier_pricing(usage, service_tier.as_deref(), &model_id);
        })),
    };

    let stream_result: Result<(), ProviderError>;
    {
        let mut processor =
            crate::providers::openai_responses_shared::ResponsesStreamProcessor::new(
                model, output, writer, hooks,
            );
        // The TS try/catch encloses the streaming section and the abort and stop-reason checks; the
        // catch settles partial tool calls before the error event carries the message.
        stream_result = async {
            let mut decoder = SseDecoder::new();
            loop {
                let Some(chunk) = response.next_text().await? else {
                    break;
                };
                for sse in decoder.push_text(&chunk) {
                    if sse.data.trim().is_empty() {
                        continue;
                    }
                    let event = match parse_json_with_repair(&sse.data) {
                        Ok(event) => event,
                        Err(_) => parse_streaming_json(Some(&sse.data)),
                    };
                    processor.handle_event(&event)?;
                }
            }
            for sse in decoder.finish() {
                if sse.data.trim().is_empty() {
                    continue;
                }
                let event = match parse_json_with_repair(&sse.data) {
                    Ok(event) => event,
                    Err(_) => parse_streaming_json(Some(&sse.data)),
                };
                processor.handle_event(&event)?;
            }
            processor.finish()?;
            if options
                .base
                .signal
                .as_ref()
                .is_some_and(tokio_util::sync::CancellationToken::is_cancelled)
            {
                return Err(ProviderError::Aborted);
            }
            if matches!(
                processor.stop_reason(),
                StopReason::Aborted | StopReason::Error
            ) {
                return Err(ProviderError::StreamFailure(
                    stream_failure_from_stop_reason(
                        processor.stop_reason_raw(),
                        request_id.as_deref(),
                    ),
                ));
            }
            Ok(())
        }
        .await;
        if stream_result.is_err() {
            processor.settle_partial_tool_calls();
        }
    }
    stream_result?;

    Ok(())
}

pub fn stream_simple_openai_responses(
    model: &Model,
    context: &Context,
    options: Option<&SimpleStreamOptions>,
) -> AssistantMessageEventStream {
    let api_key = options
        .and_then(|options| options.base.api_key.clone())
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
    let clamped_reasoning = options
        .and_then(|options| options.reasoning)
        .map(|reasoning| clamp_thinking_level(model, reasoning));
    let reasoning_effort = clamped_reasoning.filter(|level| *level != ModelThinkingLevel::Off);
    let stream_options = OpenAIResponsesOptions {
        base,
        reasoning_effort,
        reasoning_summary: None,
        service_tier: None,
    };
    stream_openai_responses(model, context, Some(&stream_options))
}

/// Registry provider for the `openai-responses` API.
pub struct OpenAIResponsesProvider;

impl Provider for OpenAIResponsesProvider {
    fn api(&self) -> &str {
        API_OPENAI_RESPONSES
    }

    fn stream(
        &self,
        model: &Model,
        context: &Context,
        options: Option<&StreamOptions>,
    ) -> AssistantMessageEventStream {
        let options = options.map(|base| OpenAIResponsesOptions::from_base(base.clone()));
        stream_openai_responses(model, context, options.as_ref())
    }

    fn stream_simple(
        &self,
        model: &Model,
        context: &Context,
        options: Option<&SimpleStreamOptions>,
    ) -> AssistantMessageEventStream {
        stream_simple_openai_responses(model, context, options)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A responses-served model with a wire `compat` object (the whole model need not be
    /// responses-shaped for the compat resolution).
    // Test-only helper; adapting its signature and call sites would churn test fixtures.
    #[allow(clippy::needless_pass_by_value)]
    fn compat_model(raw: serde_json::Value) -> Model {
        serde_json::from_value(serde_json::json!({
            "id": "m", "name": "m", "api": "openai-responses", "provider": "xai",
            "baseUrl": "https://api.x.ai/v1", "reasoning": true, "input": ["text"],
            "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0 },
            "contextWindow": 1000, "maxTokens": 100,
            "compat": raw,
        }))
        .unwrap()
    }

    /// An explicit Authorization from the model or the caller (a custom provider's `authHeader:
    /// true` puts one in the caller headers) replaces the default bearer header instead of
    /// shipping beside it, whatever the header name's case.
    #[test]
    fn explicit_authorization_replaces_the_default() {
        let authorizations = |model: &Model, caller: Option<&str>| {
            let options = OpenAIResponsesOptions {
                base: StreamOptions {
                    headers: caller.map(|token| {
                        std::collections::HashMap::from([(
                            "authorization".to_string(),
                            format!("Bearer {token}"),
                        )])
                    }),
                    ..Default::default()
                },
                ..Default::default()
            };
            build_headers(model, "default-key", &options, None)
                .into_iter()
                .filter(|(name, _)| name.eq_ignore_ascii_case("authorization"))
                .collect::<Vec<_>>()
        };
        let mut model = compat_model(serde_json::json!({}));
        assert_eq!(
            authorizations(&model, None),
            vec![(
                "Authorization".to_string(),
                "Bearer default-key".to_string()
            )]
        );
        assert_eq!(
            authorizations(&model, Some("caller-token")),
            vec![(
                "authorization".to_string(),
                "Bearer caller-token".to_string()
            )]
        );
        model.headers = Some(std::collections::BTreeMap::from([(
            "AUTHORIZATION".to_string(),
            "Bearer model-token".to_string(),
        )]));
        assert_eq!(
            authorizations(&model, None),
            vec![(
                "AUTHORIZATION".to_string(),
                "Bearer model-token".to_string()
            )]
        );
    }

    #[test]
    fn the_shared_key_only_compat_decodes_for_responses_models() {
        // TS `getXaiSubscriptionModel`'s compat carries only `supportsLongCacheRetention: false`;
        // the responses provider reads the responses view directly (the wire object cannot tag its
        // shape).
        let model = compat_model(serde_json::json!({ "supportsLongCacheRetention": false }));
        let compat = get_responses_compat(&model);
        assert!(!compat.supports_long_cache_retention);
        assert!(
            compat.send_session_id_header,
            "the absent header flag defaults on"
        );
    }

    /// A `reasoning: false` model whose map addresses levels (the live catalog's
    /// `gpt-5.3-chat-latest` shape, served over the Responses API) is thinking-capable: the
    /// requested effort reaches the request with the map's value. The flag alone must not veto a
    /// route that declares addressable levels.
    #[test]
    fn a_map_addressable_model_sends_the_reasoning_effort_without_the_flag() {
        let model = serde_json::from_value::<Model>(json!({
            "id": "gpt-5.3-chat-latest", "name": "GPT-5.3 Chat (latest)",
            "api": "openai-responses", "provider": "openai",
            "baseUrl": "https://api.openai.com/v1", "reasoning": false,
            "thinkingLevelMap": { "off": null, "xhigh": "xhigh" }, "input": ["text"],
            "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0 },
            "contextWindow": 128_000, "maxTokens": 16_384
        }))
        .unwrap();
        let mut options = OpenAIResponsesOptions::from_base(StreamOptions::default());
        options.reasoning_effort = Some(ModelThinkingLevel::Xhigh);
        let params = build_params(&model, &Context::default(), &options);
        assert_eq!(
            params.get("reasoning"),
            Some(&json!({ "effort": "xhigh", "summary": "auto" }))
        );
    }

    #[tokio::test]
    async fn stream_simple_forwards_service_tier_and_omits_for_github_copilot() {
        let capture = |model: &Model, tier: Option<ServiceTier>| {
            let model = model.clone();
            async move {
                let captured = std::sync::Arc::new(std::sync::Mutex::new(None::<Value>));
                let captured_for_hook = std::sync::Arc::clone(&captured);
                let signal = tokio_util::sync::CancellationToken::new();
                let signal_for_hook = signal.clone();
                let mut options = SimpleStreamOptions::default();
                options.base.api_key = Some("sk-test".to_string());
                options.base.service_tier = tier;
                options.base.signal = Some(signal);
                options.base.on_payload = Some(std::sync::Arc::new(move |payload, _| {
                    *captured_for_hook.lock().unwrap() = Some(payload);
                    signal_for_hook.cancel();
                    None
                }));
                let context = Context {
                    system_prompt: None,
                    messages: vec![crate::types::Message::User(crate::types::UserMessage {
                        content: pa_types::ai::UserContent::Text("hi".to_string()),
                        timestamp: 0,
                        rest: serde_json::Map::new(),
                    })],
                    tools: None,
                };
                let result = stream_simple_openai_responses(&model, &context, Some(&options))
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

        let mut openai_model = compat_model(serde_json::json!({}));
        openai_model.id = "gpt-5.5".to_string();
        openai_model.provider = "openai".to_string();

        assert_eq!(
            capture(&openai_model, Some(ServiceTier::Priority)).await["service_tier"],
            json!("priority")
        );
        assert_eq!(
            capture(&openai_model, Some(ServiceTier::Flex)).await["service_tier"],
            json!("flex")
        );
        assert_eq!(
            capture(&openai_model, Some(ServiceTier::Default)).await["service_tier"],
            json!("default")
        );
        assert!(capture(&openai_model, None)
            .await
            .get("service_tier")
            .is_none());

        let mut copilot_model = openai_model.clone();
        copilot_model.provider = "github-copilot".to_string();
        assert!(capture(&copilot_model, Some(ServiceTier::Priority))
            .await
            .get("service_tier")
            .is_none());
        let copilot_opts = OpenAIResponsesOptions {
            base: StreamOptions {
                service_tier: Some(ServiceTier::Priority),
                ..Default::default()
            },
            service_tier: Some(ServiceTier::Priority),
            ..Default::default()
        };
        assert_eq!(
            resolve_request_service_tier(&copilot_model, &copilot_opts),
            None
        );

        let override_opts = OpenAIResponsesOptions {
            base: StreamOptions {
                service_tier: Some(ServiceTier::Priority),
                ..Default::default()
            },
            service_tier: Some(ServiceTier::Flex),
            ..Default::default()
        };
        assert_eq!(
            resolve_request_service_tier(&openai_model, &override_opts),
            Some(ServiceTier::Flex)
        );
    }

    #[test]
    fn custom_openai_responses_provider_omits_service_tier_for_all_tiers() {
        let custom_model: Model = serde_json::from_value(json!({
            "id": "custom-1", "name": "Custom", "provider": "custom-responses-gateway",
            "api": "openai-responses", "baseUrl": "https://example.invalid/v1",
            "reasoning": false, "input": ["text"], "contextWindow": 10000, "maxTokens": 100,
            "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0}
        }))
        .unwrap();
        let context = Context {
            system_prompt: None,
            messages: vec![],
            tools: None,
        };
        for tier in [
            None,
            Some(ServiceTier::Default),
            Some(ServiceTier::Priority),
            Some(ServiceTier::Flex),
            Some(ServiceTier::Auto),
        ] {
            let mut options = OpenAIResponsesOptions::default();
            options.base.service_tier = tier;
            let body = build_params(&custom_model, &context, &options);
            assert!(
                body.get("service_tier").is_none(),
                "custom openai-responses provider must omit service_tier for {tier:?}: {body}"
            );
        }
    }
}
