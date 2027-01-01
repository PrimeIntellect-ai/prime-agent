//! Mistral Conversations streaming provider: `chat/completions` SSE streaming with camelCase-free
//! `snake_case` wire keys (verified against the `@mistralai/mistralai` SDK outbound schemas),
//! thinking text-block accumulation, tool-call argument streaming, the `x-affinity` KV-cache
//! header, and usage accounting. Conversion lives in [`convert`], the streaming core in [`stream`].

use serde_json::Map;

use crate::env_api_keys::get_env_api_key;
use crate::event_stream::{
    create_assistant_message_event_stream, AssistantMessageEvent, AssistantMessageEventStream,
};
use crate::models::clamp_thinking_level;
use crate::providers::simple_options::build_base_options;
use crate::registry::Provider;
use crate::types::{
    error_reason, AssistantMessage, Context, Model, ModelThinkingLevel, SimpleStreamOptions,
    StopReason, StreamOptions, Usage,
};
use crate::utils_inner::diagnostics::now_ms;
use serde_json::{json, Value};

mod convert;
mod stream;
#[cfg(test)]
mod wire_tests;

pub use stream::stream_mistral;

pub const API_MISTRAL_CONVERSATIONS: &str = "mistral-conversations";

/// Mistral reasoning-effort values.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MistralReasoningEffort {
    None,
    High,
}

impl MistralReasoningEffort {
    pub fn as_str(self) -> &'static str {
        match self {
            MistralReasoningEffort::None => "none",
            MistralReasoningEffort::High => "high",
        }
    }
}

/// `promptMode` request option; only `reasoning` exists in the API surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MistralPromptMode {
    Reasoning,
}

impl MistralPromptMode {
    pub fn as_str(self) -> &'static str {
        match self {
            MistralPromptMode::Reasoning => "reasoning",
        }
    }
}

/// Tool selection.
#[allow(dead_code)] // full TS option surface; variants set by callers
#[derive(Clone, Debug, PartialEq)]
pub enum MistralToolChoice {
    Auto,
    None,
    Any,
    Required,
    Tool { name: String },
}

impl MistralToolChoice {
    fn to_json(&self) -> Value {
        match self {
            MistralToolChoice::Auto => json!("auto"),
            MistralToolChoice::None => json!("none"),
            MistralToolChoice::Any => json!("any"),
            MistralToolChoice::Required => json!("required"),
            MistralToolChoice::Tool { name } => {
                json!({ "type": "function", "function": { "name": name } })
            }
        }
    }
}

/// Provider-specific request options.
#[derive(Clone, Default)]
pub struct MistralOptions {
    pub base: StreamOptions,
    pub tool_choice: Option<MistralToolChoice>,
    pub prompt_mode: Option<MistralPromptMode>,
    pub reasoning_effort: Option<MistralReasoningEffort>,
}

impl MistralOptions {
    pub fn from_base(base: StreamOptions) -> Self {
        Self {
            base,
            tool_choice: None,
            prompt_mode: None,
            reasoning_effort: None,
        }
    }
}

pub(crate) fn build_request_headers(
    model: &Model,
    options: &MistralOptions,
    api_key: &str,
) -> Vec<(String, String)> {
    // The default authorization goes in first so model and caller headers replace it (header names
    // compare case-insensitively) instead of shipping a second Authorization alongside theirs.
    let mut headers: Vec<(String, String)> =
        vec![("authorization".into(), format!("Bearer {api_key}"))];
    for (name, value) in model.headers.iter().flatten() {
        headers.retain(|(existing, _)| !existing.eq_ignore_ascii_case(name));
        headers.push((name.clone(), value.clone()));
    }
    if let Some(options_headers) = &options.base.headers {
        for (name, value) in options_headers {
            headers.retain(|(existing, _)| !existing.eq_ignore_ascii_case(name));
            headers.push((name.clone(), value.clone()));
        }
    }
    // Mistral infrastructure uses `x-affinity` for KV-cache reuse (prefix caching). Respect
    // explicit caller-provided header values.
    if let Some(session_id) = &options.base.session_id {
        if !headers.iter().any(|(name, _)| name == "x-affinity") {
            headers.push(("x-affinity".into(), session_id.clone()));
        }
    }
    headers
}

fn uses_reasoning_effort(model: &Model) -> bool {
    model.id == "mistral-small-2603"
        || model.id == "mistral-small-latest"
        || model.id == "mistral-medium-3.5"
}

fn uses_prompt_mode_reasoning(model: &Model) -> bool {
    model.reasoning && !uses_reasoning_effort(model)
}

fn map_reasoning_effort(
    model: &Model,
    level: ModelThinkingLevel,
) -> Result<MistralReasoningEffort, String> {
    let mapped = model
        .thinking_level_map
        .as_ref()
        .and_then(|map| map.get(&level))
        .and_then(std::clone::Clone::clone);
    match mapped.as_deref() {
        None => Ok(MistralReasoningEffort::High),
        Some(raw) => match raw.to_ascii_lowercase().as_str() {
            "none" => Ok(MistralReasoningEffort::None),
            "high" => Ok(MistralReasoningEffort::High),
            _ => Err(format!(
                "Invalid thinkingLevelMap target '{raw}' for model '{}' level '{}' (supported Mistral reasoning_effort values: none, high)",
                model.id,
                level.wire_name()
            )),
        },
    }
}

pub fn stream_simple_mistral(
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
        let mut error = AssistantMessage {
            content: Vec::new(),
            api: API_MISTRAL_CONVERSATIONS.to_string(),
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
        let message = error.error_message.clone().unwrap_or_default();
        writer.push(AssistantMessageEvent::Error {
            reason: error_reason(StopReason::Error),
            error: error.clone(),
        });
        error.error_message = Some(message);
        writer.end(Some(error));
        return reader;
    };

    let base = build_base_options(model, options, Some(&api_key));
    let clamped_reasoning = options
        .and_then(|options| options.reasoning)
        .map(|reasoning| clamp_thinking_level(model, reasoning));
    let reasoning = match clamped_reasoning {
        Some(ModelThinkingLevel::Off) | None => None,
        Some(level) => Some(level),
    };
    let should_use_reasoning = model.reasoning && reasoning.is_some();

    let reasoning_effort = match reasoning
        .filter(|_| should_use_reasoning && uses_reasoning_effort(model))
        .map(|level| map_reasoning_effort(model, level))
        .transpose()
    {
        Ok(effort) => effort,
        Err(message) => {
            let (writer, reader) = create_assistant_message_event_stream();
            let error = AssistantMessage {
                content: Vec::new(),
                api: API_MISTRAL_CONVERSATIONS.to_string(),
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

    let stream_options = MistralOptions {
        base,
        tool_choice: None,
        prompt_mode: if should_use_reasoning && uses_prompt_mode_reasoning(model) {
            Some(MistralPromptMode::Reasoning)
        } else {
            None
        },
        reasoning_effort,
    };
    stream_mistral(model, context, Some(&stream_options))
}

/// Registry provider for the `mistral-conversations` API.
pub struct MistralConversationsProvider;

impl Provider for MistralConversationsProvider {
    fn api(&self) -> &str {
        API_MISTRAL_CONVERSATIONS
    }

    fn stream(
        &self,
        model: &Model,
        context: &Context,
        options: Option<&StreamOptions>,
    ) -> AssistantMessageEventStream {
        let options = options.map(|base| MistralOptions::from_base(base.clone()));
        stream_mistral(model, context, options.as_ref())
    }

    fn stream_simple(
        &self,
        model: &Model,
        context: &Context,
        options: Option<&SimpleStreamOptions>,
    ) -> AssistantMessageEventStream {
        stream_simple_mistral(model, context, options)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An explicit Authorization from the model or the caller (a custom provider's `authHeader:
    /// true` puts one in the caller headers) replaces the default bearer header instead of
    /// shipping beside it, whatever the header name's case.
    #[test]
    fn explicit_authorization_replaces_the_default() {
        let authorizations = |model: &Model, caller: Option<&str>| {
            let options = MistralOptions {
                base: StreamOptions {
                    headers: caller.map(|token| {
                        std::collections::HashMap::from([(
                            "Authorization".to_string(),
                            format!("Bearer {token}"),
                        )])
                    }),
                    ..Default::default()
                },
                ..Default::default()
            };
            build_request_headers(model, &options, "default-key")
                .into_iter()
                .filter(|(name, _)| name.eq_ignore_ascii_case("authorization"))
                .collect::<Vec<_>>()
        };
        let mut model = Model {
            id: "mistral-small-2603".into(),
            name: "mistral-small".into(),
            api: "mistral-conversations".into(),
            provider: "mistral".into(),
            base_url: "https://api.mistral.ai".into(),
            reasoning: true,
            thinking_level_map: None,
            input: vec![crate::types::ModelInput::Text],
            cost: crate::types::zero_model_cost(),
            context_window: 128_000,
            max_tokens: 8192,
            max_tokens_explicit: false,
            featured: None,
            headers: None,
            compat: None,
            serving: None,
        };
        assert_eq!(
            authorizations(&model, None),
            vec![(
                "authorization".to_string(),
                "Bearer default-key".to_string()
            )]
        );
        assert_eq!(
            authorizations(&model, Some("caller-token")),
            vec![(
                "Authorization".to_string(),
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
    fn reasoning_effort_uses_thinking_level_map() {
        let model = Model {
            id: "mistral-small-2603".into(),
            name: "mistral-small".into(),
            api: "mistral-conversations".into(),
            provider: "mistral".into(),
            base_url: "https://api.mistral.ai".into(),
            reasoning: true,
            thinking_level_map: None,
            input: vec![crate::types::ModelInput::Text],
            cost: crate::types::zero_model_cost(),
            context_window: 128_000,
            max_tokens: 8192,
            max_tokens_explicit: false,
            featured: None,
            headers: None,
            compat: None,
            serving: None,
        };
        assert!(uses_reasoning_effort(&model));
        assert_eq!(
            map_reasoning_effort(&model, ModelThinkingLevel::High),
            Ok(MistralReasoningEffort::High)
        );
    }

    #[tokio::test]
    async fn reasoning_effort_rejects_unrecognized_target_and_honors_valid_alias() {
        let mut model = Model {
            id: "mistral-small-2603".into(),
            name: "mistral-small".into(),
            api: "mistral-conversations".into(),
            provider: "mistral".into(),
            base_url: "http://127.0.0.1:9".into(),
            reasoning: true,
            thinking_level_map: Some(std::collections::BTreeMap::from([
                (ModelThinkingLevel::High, Some("none".to_string())),
                (ModelThinkingLevel::Xhigh, Some("high".to_string())),
                (ModelThinkingLevel::Max, Some("xhigh".to_string())),
            ])),
            input: vec![crate::types::ModelInput::Text],
            cost: crate::types::zero_model_cost(),
            context_window: 128_000,
            max_tokens: 8192,
            max_tokens_explicit: false,
            featured: None,
            headers: None,
            compat: None,
            serving: None,
        };
        assert_eq!(
            map_reasoning_effort(&model, ModelThinkingLevel::High),
            Ok(MistralReasoningEffort::None)
        );
        assert_eq!(
            map_reasoning_effort(&model, ModelThinkingLevel::Xhigh),
            Ok(MistralReasoningEffort::High)
        );

        let mut opts = SimpleStreamOptions::default();
        opts.base.api_key = Some("test-key".to_string());
        opts.reasoning = Some(ModelThinkingLevel::Max);
        let result = stream_simple_mistral(&model, &Context::default(), Some(&opts))
            .result()
            .await;
        assert_eq!(result.stop_reason, StopReason::Error);
        let err = result.error_message.expect("error message present");
        assert!(
            err.contains("mistral-small-2603"),
            "missing model id: {err}"
        );
        assert!(err.contains("max"), "missing level key: {err}");
        assert!(err.contains("xhigh"), "missing bad value: {err}");

        model.thinking_level_map = Some(std::collections::BTreeMap::from([(
            ModelThinkingLevel::Low,
            Some("NONE".to_string()),
        )]));
        assert_eq!(
            map_reasoning_effort(&model, ModelThinkingLevel::Low),
            Ok(MistralReasoningEffort::None)
        );
    }
}
