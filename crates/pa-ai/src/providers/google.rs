//! Google Generative AI (Gemini API) streaming provider (the `@google/genai` SDK): REST
//! `streamGenerateContent` SSE streaming, thinking config (levels for Gemini 3, budgets for Gemini
//! 2.5), tool config, and usage accounting.

use serde_json::{json, Map, Value};

use crate::env_api_keys::get_env_api_key;
use crate::event_stream::{
    create_assistant_message_event_stream, AssistantMessageEvent, AssistantMessageEventStream,
    AssistantMessageEventWriter,
};
use crate::models::clamp_thinking_level;
use crate::providers::google_shared::{
    budget_effort, convert_messages, convert_tools, get_google_thinking_budget,
    try_get_disabled_thinking_config, try_get_thinking_level, uses_thinking_levels,
    API_GOOGLE_GENERATIVE_AI,
};
use crate::providers::google_stream::GoogleStreamState;
use crate::providers::simple_options::build_base_options;
use crate::registry::Provider;
use crate::types::{
    done_reason, error_reason, AssistantMessage, Context, Model, ModelThinkingLevel,
    SimpleStreamOptions, StopReason, StreamOptions, Usage,
};
use crate::utils_inner::diagnostics::now_ms;
use crate::utils_inner::http::{send, HttpResponse, RequestOptions};
use crate::utils_inner::json_parse::parse_json_with_repair;
use crate::utils_inner::sanitize_unicode::sanitize_surrogates;
use crate::utils_inner::sse::SseDecoder;
use crate::utils_inner::stream_failure::{
    format_stream_failure_message, record_stream_failure, stream_failure_from_stop_reason,
    ProviderError,
};

/// Thinking configuration for the provider options.
#[derive(Clone, Debug, PartialEq)]
pub struct GoogleThinking {
    pub enabled: bool,
    /// -1 for dynamic, 0 to disable.
    pub budget_tokens: Option<i64>,
    pub level: Option<crate::providers::google_shared::GoogleThinkingLevel>,
}

/// Tool selection passed to the API.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // full TS option surface; variants set by callers
pub enum GoogleToolChoice {
    Auto,
    None,
    Any,
}

impl GoogleToolChoice {
    pub fn as_str(self) -> &'static str {
        match self {
            GoogleToolChoice::Auto => "auto",
            GoogleToolChoice::None => "none",
            GoogleToolChoice::Any => "any",
        }
    }
}

/// Provider-native options.
#[derive(Clone, Default)]
pub struct GoogleOptions {
    pub base: StreamOptions,
    pub tool_choice: Option<GoogleToolChoice>,
    pub thinking: Option<GoogleThinking>,
}

impl GoogleOptions {
    pub fn from_base(base: StreamOptions) -> Self {
        Self {
            base,
            tool_choice: None,
            thinking: None,
        }
    }
}

pub fn stream_google(
    model: &Model,
    context: &Context,
    options: Option<&GoogleOptions>,
) -> AssistantMessageEventStream {
    let options = options.cloned();
    let model = model.clone();
    let context = context.clone();
    let (writer, reader) = create_assistant_message_event_stream();

    tokio::spawn(async move {
        let mut output = AssistantMessage {
            content: Vec::new(),
            api: API_GOOGLE_GENERATIVE_AI.to_string(),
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

fn build_params(
    model: &Model,
    context: &Context,
    options: &GoogleOptions,
) -> Result<Value, String> {
    let contents = convert_messages(model, context);

    let mut generation_config = Map::new();
    if let Some(temperature) = options.base.temperature {
        generation_config.insert("temperature".into(), json!(temperature));
    }
    if let Some(max_tokens) = options.base.max_tokens {
        generation_config.insert("maxOutputTokens".into(), json!(max_tokens));
    }

    if let Some(thinking) = &options.thinking {
        if thinking.enabled && model.reasoning {
            let mut thinking_config = Map::new();
            thinking_config.insert("includeThoughts".into(), json!(true));
            if let Some(level) = thinking.level {
                thinking_config.insert("thinkingLevel".into(), json!(level.as_str()));
            } else if let Some(budget) = thinking.budget_tokens {
                thinking_config.insert("thinkingBudget".into(), json!(budget));
            }
            generation_config.insert("thinkingConfig".into(), Value::Object(thinking_config));
        } else if model.reasoning && !thinking.enabled {
            generation_config.insert(
                "thinkingConfig".into(),
                try_get_disabled_thinking_config(model)?,
            );
        }
    }

    let mut body = Map::new();
    body.insert("contents".into(), json!(contents));
    if !generation_config.is_empty() {
        body.insert("generationConfig".into(), Value::Object(generation_config));
    }
    if let Some(system_prompt) = &context.system_prompt {
        body.insert(
            "systemInstruction".into(),
            json!({ "parts": [{ "text": sanitize_surrogates(system_prompt) }] }),
        );
    }
    if let Some(tools) = &context.tools {
        if !tools.is_empty() {
            if let Some(converted) = convert_tools(tools, false) {
                body.insert("tools".into(), json!(converted));
            }
        }
    }
    if context
        .tools
        .as_ref()
        .is_some_and(|tools| !tools.is_empty())
    {
        if let Some(tool_choice) = options.tool_choice {
            body.insert(
                "toolConfig".into(),
                json!({
                    "functionCallingConfig": {
                        "mode": crate::providers::google_shared::map_tool_choice(tool_choice.as_str()),
                    },
                }),
            );
        }
    }

    Ok(Value::Object(body))
}

// Long by design: mirrors the provider's stream shape.
#[allow(clippy::too_many_lines)]
async fn run_stream(
    model: &Model,
    context: &Context,
    options: Option<&GoogleOptions>,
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

    if options
        .base
        .signal
        .as_ref()
        .is_some_and(tokio_util::sync::CancellationToken::is_cancelled)
    {
        return Err(ProviderError::Aborted);
    }

    let mut params = build_params(model, context, &options).map_err(ProviderError::Message)?;
    if let Some(on_payload) = &options.base.on_payload {
        if let Some(next) = on_payload(params.clone(), model) {
            params = next;
        }
    }

    // @google/genai default: https://generativelanguage.googleapis.com with the v1beta version
    // path; a model baseUrl replaces both.
    let (base_url, api_version) = if model.base_url.is_empty() {
        (
            "https://generativelanguage.googleapis.com".to_string(),
            "v1beta".to_string(),
        )
    } else {
        (
            model.base_url.trim_end_matches('/').to_string(),
            String::new(),
        )
    };
    let url = if api_version.is_empty() {
        format!(
            "{}/models/{}:streamGenerateContent?alt=sse",
            base_url, model.id
        )
    } else {
        format!(
            "{}/{api_version}/models/{}:streamGenerateContent?alt=sse",
            base_url, model.id
        )
    };

    let mut headers: Vec<(String, String)> = Vec::new();
    for (name, value) in model.headers.iter().flatten() {
        headers.push((name.clone(), value.clone()));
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
    apply_google_auth_headers(
        &mut headers,
        &api_key,
        resolve_google_user_project().as_deref(),
        is_env_access_token(&api_key),
    );

    let mut response: HttpResponse = send(RequestOptions {
        method: reqwest::Method::POST,
        url,
        headers,
        body: Some(params.to_string()),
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
                headers: response.headers.clone().into_iter().collect(),
            },
            model,
        );
    }

    if response.status >= 400 {
        let body = response.read_all_text().await.unwrap_or_default();
        // The genai `ApiError` carries no `.error` object for the TS classifier (its `code` is
        // numeric): the class name is the provider error type and the classified form carries no
        // detail.
        let mut error =
            ProviderError::from_http_status_body(response.status, &body, response.headers.clone());
        if let ProviderError::Http(http) = &mut error {
            http.sdk_name = Some("ApiError".to_string());
            http.body = None;
            http.request_id = None;
        }
        return Err(error);
    }

    writer.push(AssistantMessageEvent::Start {
        partial: output.clone(),
    });

    let mut state = GoogleStreamState::new();
    let mut decoder = SseDecoder::new();
    loop {
        let Some(chunk) = response.next_text().await? else {
            break;
        };
        for sse in decoder.push_text(&chunk) {
            if sse.data.trim().is_empty() {
                continue;
            }
            let parsed = parse_json_with_repair(&sse.data).map_err(|error| {
                ProviderError::Message(format!("Could not parse Gemini SSE chunk: {error}"))
            })?;
            state
                .handle_chunk(&parsed, model, output, writer)
                .map_err(ProviderError::Message)?;
        }
    }
    for sse in decoder.finish() {
        if sse.data.trim().is_empty() {
            continue;
        }
        let parsed = parse_json_with_repair(&sse.data).map_err(|error| {
            ProviderError::Message(format!("Could not parse Gemini SSE chunk: {error}"))
        })?;
        state
            .handle_chunk(&parsed, model, output, writer)
            .map_err(ProviderError::Message)?;
    }
    state.finish(output, writer);

    if options
        .base
        .signal
        .as_ref()
        .is_some_and(tokio_util::sync::CancellationToken::is_cancelled)
    {
        return Err(ProviderError::Aborted);
    }
    if matches!(output.stop_reason, StopReason::Aborted | StopReason::Error) {
        return Err(ProviderError::StreamFailure(
            stream_failure_from_stop_reason(output.stop_reason_raw.as_deref(), None),
        ));
    }

    Ok(())
}

pub fn stream_simple_google(
    model: &Model,
    context: &Context,
    options: Option<&SimpleStreamOptions>,
) -> AssistantMessageEventStream {
    let api_key = options
        .and_then(|options| options.base.api_key.clone())
        .or_else(|| get_env_api_key(&model.provider));
    let base = match api_key {
        Some(api_key) => build_base_options(model, options, Some(&api_key)),
        None => build_base_options(model, options, None),
    };
    let thinking = match resolve_simple_thinking(model, options) {
        Ok(thinking) => thinking,
        Err(message) => {
            let (writer, reader) = create_assistant_message_event_stream();
            let error = AssistantMessage {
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
                error_message: Some(message),
                timestamp: now_ms(),
                rest: Map::default(),
            };
            writer.push(AssistantMessageEvent::Error {
                reason: error_reason(StopReason::Error),
                error: error.clone(),
            });
            writer.end(Some(error));
            return reader;
        }
    };
    let stream_options = GoogleOptions {
        base,
        tool_choice: None,
        thinking: Some(thinking),
    };
    stream_google(model, context, Some(&stream_options))
}

/// The thinking arm the simple Google streams (Generative AI and Vertex) pick for a model +
/// reasoning level: disabled, level-based, or budget-based. The route follows the Gemini
/// generation (2.x and earlier take budgets, everything newer takes levels); a catalog
/// `thinkingLevelMap` only picks which level is sent.
pub(crate) fn resolve_simple_thinking(
    model: &Model,
    options: Option<&SimpleStreamOptions>,
) -> Result<GoogleThinking, String> {
    let reasoning = options.and_then(|options| options.reasoning);
    if reasoning.is_none() || reasoning == Some(ModelThinkingLevel::Off) {
        return Ok(GoogleThinking {
            enabled: false,
            budget_tokens: None,
            level: None,
        });
    }

    let clamped = reasoning.map(|reasoning| clamp_thinking_level(model, reasoning));
    let effort = clamped.unwrap_or(ModelThinkingLevel::High);

    if uses_thinking_levels(model) {
        return Ok(GoogleThinking {
            enabled: true,
            budget_tokens: None,
            level: Some(try_get_thinking_level(effort, model)?),
        });
    }

    let budgets = options.and_then(|options| options.thinking_budgets.as_ref());
    let budget = get_google_thinking_budget(&model.id, budget_effort(effort), budgets);
    Ok(GoogleThinking {
        enabled: true,
        budget_tokens: Some(budget),
        level: None,
    })
}

fn resolve_google_user_project() -> Option<String> {
    for var in ["GEMINI_USER_PROJECT", "GOOGLE_CLOUD_QUOTA_PROJECT"] {
        if let Ok(value) = std::env::var(var) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn is_env_access_token(credential: &str) -> bool {
    std::env::var("GEMINI_ACCESS_TOKEN").is_ok_and(|token| !token.is_empty() && token == credential)
}

fn apply_google_auth_headers(
    headers: &mut Vec<(String, String)>,
    credential: &str,
    user_project: Option<&str>,
    from_access_token_env: bool,
) {
    let has_auth = headers.iter().any(|(name, _)| {
        name.eq_ignore_ascii_case("authorization") || name.eq_ignore_ascii_case("x-goog-api-key")
    });
    if has_auth {
        return;
    }
    let trimmed = credential.trim();
    let bearer_token = if let Some(rest) = trimmed
        .strip_prefix("Bearer ")
        .or_else(|| trimmed.strip_prefix("bearer "))
    {
        Some(rest.trim())
    } else if trimmed.starts_with("ya29.") || from_access_token_env {
        Some(trimmed)
    } else {
        None
    };

    if let Some(token) = bearer_token {
        headers.push(("Authorization".into(), format!("Bearer {token}")));
        let has_user_project = headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("x-goog-user-project"));
        if !has_user_project {
            if let Some(project) = user_project.map(str::trim).filter(|p| !p.is_empty()) {
                headers.push(("x-goog-user-project".into(), project.to_string()));
            }
        }
    } else {
        headers.push(("x-goog-api-key".into(), credential.to_string()));
    }
}

/// Registry provider for the `google-generative-ai` API.
pub struct GoogleGenerativeAiProvider;

impl Provider for GoogleGenerativeAiProvider {
    fn api(&self) -> &str {
        API_GOOGLE_GENERATIVE_AI
    }

    fn stream(
        &self,
        model: &Model,
        context: &Context,
        options: Option<&StreamOptions>,
    ) -> AssistantMessageEventStream {
        let options = options.map(|base| GoogleOptions::from_base(base.clone()));
        stream_google(model, context, options.as_ref())
    }

    fn stream_simple(
        &self,
        model: &Model,
        context: &Context,
        options: Option<&SimpleStreamOptions>,
    ) -> AssistantMessageEventStream {
        stream_simple_google(model, context, options)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Gemini-4-shaped catalog entry: level-based thinking that cannot be turned off.
    fn level_mapped_model(id: &str) -> Model {
        serde_json::from_value::<Model>(json!({
            "id": id, "name": id,
            "api": "google-generative-ai", "provider": "google",
            "baseUrl": "https://generativelanguage.googleapis.com/v1beta",
            "reasoning": true,
            "thinkingLevelMap": {
                "off": null, "minimal": null, "low": "low", "medium": "medium",
                "high": "high", "xhigh": null, "max": null
            },
            "input": ["text", "image"],
            "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0 },
            "contextWindow": 1_048_576, "maxTokens": 32_768
        }))
        .unwrap()
    }

    fn thinking_config(model: &Model, reasoning: ModelThinkingLevel) -> Value {
        let simple = SimpleStreamOptions {
            reasoning: Some(reasoning),
            ..SimpleStreamOptions::default()
        };
        let options = GoogleOptions {
            base: build_base_options(model, Some(&simple), None),
            tool_choice: None,
            thinking: Some(resolve_simple_thinking(model, Some(&simple)).expect("valid thinking")),
        };
        build_params(model, &Context::default(), &options).expect("valid params")
            ["generationConfig"]["thinkingConfig"]
            .clone()
    }

    /// Models outside the Gemini 3 / Gemma 4 id patterns ride `thinkingLevel` when the catalog
    /// map declares levels: low, medium and high reach the API as distinct levels instead of one
    /// `thinkingBudget: -1`, and off sends the lowest level instead of a `thinkingBudget: 0` the
    /// API rejects for models that cannot disable thinking.
    #[test]
    fn level_mapped_models_use_distinct_thinking_levels_not_budgets() {
        for id in ["gemini-4-argon", "gemini-flash-latest"] {
            let model = level_mapped_model(id);
            let configs = [
                ModelThinkingLevel::Off,
                ModelThinkingLevel::Minimal,
                ModelThinkingLevel::Low,
                ModelThinkingLevel::Medium,
                ModelThinkingLevel::High,
            ]
            .map(|level| thinking_config(&model, level));
            assert_eq!(
                configs,
                [
                    json!({ "thinkingLevel": "LOW" }),
                    json!({ "includeThoughts": true, "thinkingLevel": "LOW" }),
                    json!({ "includeThoughts": true, "thinkingLevel": "LOW" }),
                    json!({ "includeThoughts": true, "thinkingLevel": "MEDIUM" }),
                    json!({ "includeThoughts": true, "thinkingLevel": "HIGH" }),
                ],
                "{id}"
            );
        }
    }

    /// The system prompt goes out as a `Content` object (`{"parts":[{"text":...}]}`), the shape
    /// the Gemini API requires for `systemInstruction`.
    #[test]
    fn system_instruction_is_sent_as_content_parts() {
        let model = level_mapped_model("gemini-4-argon");
        let context = Context {
            system_prompt: Some("You are terse.".into()),
            ..Context::default()
        };
        let params =
            build_params(&model, &context, &GoogleOptions::default()).expect("valid params");
        assert_eq!(
            params["systemInstruction"],
            json!({ "parts": [{ "text": "You are terse." }] })
        );
    }

    /// Gemini 2.5 keeps per-effort budgets and disables with a zero budget. A level map on a 2.5
    /// entry does not move it to `thinkingLevel`, which Google rejects on 2.5 and earlier: the
    /// generation picks the route.
    #[test]
    fn gemini25_keeps_thinking_budgets() {
        let model = serde_json::from_value::<Model>(json!({
            "id": "gemini-2.5-flash", "name": "Gemini 2.5 Flash",
            "api": "google-generative-ai", "provider": "google",
            "baseUrl": "https://generativelanguage.googleapis.com/v1beta",
            "reasoning": true, "input": ["text"],
            "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0 },
            "contextWindow": 1_048_576, "maxTokens": 65_536
        }))
        .unwrap();
        let configs = [
            ModelThinkingLevel::Off,
            ModelThinkingLevel::Low,
            ModelThinkingLevel::Medium,
            ModelThinkingLevel::High,
        ]
        .map(|level| thinking_config(&model, level));
        assert_eq!(
            configs,
            [
                json!({ "thinkingBudget": 0 }),
                json!({ "includeThoughts": true, "thinkingBudget": 2048 }),
                json!({ "includeThoughts": true, "thinkingBudget": 8192 }),
                json!({ "includeThoughts": true, "thinkingBudget": 24576 }),
            ]
        );

        let level_mapped = serde_json::from_value::<Model>(json!({
            "id": "gemini-2.5-pro", "name": "Gemini 2.5 Pro",
            "api": "google-generative-ai", "provider": "google",
            "baseUrl": "https://generativelanguage.googleapis.com/v1beta",
            "reasoning": true,
            "thinkingLevelMap": {
                "off": null, "minimal": "low", "low": "low", "medium": "medium",
                "high": "high", "xhigh": null, "max": null
            },
            "input": ["text"],
            "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0 },
            "contextWindow": 1_048_576, "maxTokens": 65_536
        }))
        .unwrap();
        assert_eq!(
            thinking_config(&level_mapped, ModelThinkingLevel::High),
            json!({ "includeThoughts": true, "thinkingBudget": 32768 })
        );
    }

    #[test]
    fn gemini4_xhigh_requires_explicit_thinking_level_map() {
        // Explicit thinkingLevelMap targeting xhigh emits "XHIGH" (and max clamps to xhigh).
        let mut mapped = level_mapped_model("gemini-4-neon");
        mapped.thinking_level_map = Some(std::collections::BTreeMap::from([
            (ModelThinkingLevel::Off, None),
            (ModelThinkingLevel::Minimal, None),
            (ModelThinkingLevel::Low, Some("low".to_string())),
            (ModelThinkingLevel::Medium, Some("medium".to_string())),
            (ModelThinkingLevel::High, Some("high".to_string())),
            (ModelThinkingLevel::Xhigh, Some("xhigh".to_string())),
            (ModelThinkingLevel::Max, None),
        ]));
        assert_eq!(
            thinking_config(&mapped, ModelThinkingLevel::Xhigh),
            json!({ "includeThoughts": true, "thinkingLevel": "XHIGH" })
        );
        assert_eq!(
            thinking_config(&mapped, ModelThinkingLevel::Max),
            json!({ "includeThoughts": true, "thinkingLevel": "XHIGH" })
        );

        // Unmapped Gemini 4 models never emit XHIGH on fallback (Argon and Carbon reject XHIGH).
        for id in ["gemini-4-argon", "gemini-4-carbon", "gemini-4-neon"] {
            let unmapped = serde_json::from_value::<Model>(json!({
                "id": id, "name": id,
                "api": "google-generative-ai", "provider": "google",
                "baseUrl": "https://generativelanguage.googleapis.com/v1beta",
                "reasoning": true, "input": ["text", "image"],
                "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0 },
                "contextWindow": 1_048_576, "maxTokens": 65_536
            }))
            .unwrap();
            assert_eq!(
                try_get_thinking_level(ModelThinkingLevel::Xhigh, &unmapped).expect("valid level"),
                crate::providers::google_shared::GoogleThinkingLevel::High,
                "{id} unmapped xhigh must fall back to HIGH"
            );
            assert_eq!(
                try_get_thinking_level(ModelThinkingLevel::Max, &unmapped).expect("valid level"),
                crate::providers::google_shared::GoogleThinkingLevel::High,
                "{id} unmapped max must fall back to HIGH"
            );
            assert_eq!(
                thinking_config(&unmapped, ModelThinkingLevel::Xhigh),
                json!({ "includeThoughts": true, "thinkingLevel": "HIGH" }),
                "{id} unmapped thinkingConfig must clamp xhigh to HIGH"
            );
        }
    }

    #[test]
    fn google_auth_headers_route_oauth_bearer_and_api_key_without_duplication() {
        // 1. Standard AI Studio API key -> x-goog-api-key.
        let mut api_headers = Vec::new();
        apply_google_auth_headers(&mut api_headers, "AIzaSy-test-key", Some("proj-1"), false);
        assert_eq!(
            api_headers,
            vec![("x-goog-api-key".to_string(), "AIzaSy-test-key".to_string())]
        );

        // 2. OAuth ya29.* token -> Authorization: Bearer + optional x-goog-user-project.
        let mut ya29_headers = Vec::new();
        apply_google_auth_headers(&mut ya29_headers, "ya29.test-oauth", Some("proj-1"), false);
        assert_eq!(
            ya29_headers,
            vec![
                (
                    "Authorization".to_string(),
                    "Bearer ya29.test-oauth".to_string()
                ),
                ("x-goog-user-project".to_string(), "proj-1".to_string()),
            ]
        );

        // 3. Explicit "Bearer ..." prefix does not double-prefix.
        let mut bearer_headers = Vec::new();
        apply_google_auth_headers(&mut bearer_headers, "Bearer tok-123", None, false);
        assert_eq!(
            bearer_headers,
            vec![("Authorization".to_string(), "Bearer tok-123".to_string())]
        );

        // 4. GEMINI_ACCESS_TOKEN env credential routes as bearer even without ya29. prefix.
        let mut env_headers = Vec::new();
        apply_google_auth_headers(&mut env_headers, "custom-oauth-token", None, true);
        assert_eq!(
            env_headers,
            vec![(
                "Authorization".to_string(),
                "Bearer custom-oauth-token".to_string()
            )]
        );

        // 5. Existing caller Authorization or x-goog-api-key header is preserved without duplication.
        let mut preset = vec![("Authorization".to_string(), "Bearer preset".to_string())];
        apply_google_auth_headers(&mut preset, "AIzaSy-test-key", Some("proj-1"), false);
        assert_eq!(
            preset,
            vec![("Authorization".to_string(), "Bearer preset".to_string())]
        );
    }

    #[test]
    fn compiled_google_gemini4_models_are_registered() {
        for id in ["gemini-4-neon", "gemini-4-hydrogen"] {
            let model = crate::models_generated::get_model("google", id)
                .unwrap_or_else(|| panic!("missing compiled google/{id}"));
            assert_eq!(model.api, API_GOOGLE_GENERATIVE_AI);
            assert!(model.reasoning);
            assert_eq!(
                pa_types::ai::get_supported_thinking_levels(model),
                vec![
                    ModelThinkingLevel::Low,
                    ModelThinkingLevel::Medium,
                    ModelThinkingLevel::High,
                    ModelThinkingLevel::Xhigh,
                ],
                "{id}"
            );
            assert_eq!(
                thinking_config(model, ModelThinkingLevel::Xhigh),
                json!({ "includeThoughts": true, "thinkingLevel": "XHIGH" }),
                "{id}"
            );
            assert_eq!(
                thinking_config(model, ModelThinkingLevel::Max),
                json!({ "includeThoughts": true, "thinkingLevel": "XHIGH" }),
                "{id}"
            );
        }
        for id in ["gemini-4-carbon", "gemini-4-argon"] {
            let model = crate::models_generated::get_model("google", id)
                .unwrap_or_else(|| panic!("missing compiled google/{id}"));
            assert_eq!(model.api, API_GOOGLE_GENERATIVE_AI);
            assert!(model.reasoning);
            assert_eq!(
                pa_types::ai::get_supported_thinking_levels(model),
                vec![
                    ModelThinkingLevel::Low,
                    ModelThinkingLevel::Medium,
                    ModelThinkingLevel::High,
                ],
                "{id}"
            );
            assert_eq!(
                thinking_config(model, ModelThinkingLevel::Xhigh),
                json!({ "includeThoughts": true, "thinkingLevel": "HIGH" }),
                "{id}"
            );
            assert_eq!(
                thinking_config(model, ModelThinkingLevel::Max),
                json!({ "includeThoughts": true, "thinkingLevel": "HIGH" }),
                "{id}"
            );
            assert_eq!(
                try_get_thinking_level(ModelThinkingLevel::Xhigh, model).expect("valid level"),
                crate::providers::google_shared::GoogleThinkingLevel::High,
                "{id}"
            );
            assert_eq!(
                try_get_thinking_level(ModelThinkingLevel::Max, model).expect("valid level"),
                crate::providers::google_shared::GoogleThinkingLevel::High,
                "{id}"
            );
        }
        assert_eq!(
            crate::env_api_keys::get_api_key_env_vars("google"),
            Some(vec!["GEMINI_API_KEY", "GEMINI_ACCESS_TOKEN"])
        );
    }

    #[tokio::test]
    async fn stream_simple_google_rejects_unrecognized_thinking_level_map_target_before_send() {
        let model = serde_json::from_value::<Model>(json!({
            "id": "gemini-helium",
            "name": "Gemini Helium",
            "api": "google-generative-ai",
            "provider": "google",
            "baseUrl": "http://127.0.0.1:9",
            "reasoning": true,
            "input": ["text"],
            "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0 },
            "contextWindow": 1_000_000,
            "maxTokens": 65536,
            "thinkingLevelMap": { "off": null, "xhigh": "xhigh", "max": "max" }
        }))
        .unwrap();
        let mut opts = SimpleStreamOptions::default();
        opts.base.api_key = Some("test-key".to_string());
        opts.reasoning = Some(ModelThinkingLevel::Max);
        let result = stream_simple_google(&model, &Context::default(), Some(&opts))
            .result()
            .await;
        assert_eq!(result.stop_reason, StopReason::Error);
        let err = result.error_message.expect("error message present");
        assert!(err.contains("gemini-helium"), "missing model id: {err}");
        assert!(err.contains("max"), "missing level/value: {err}");
    }
}
