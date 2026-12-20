//! Anthropic Messages streaming provider: request headers and options here, message/tool conversion
//! in [`convert`], params assembly in [`params`], and the SSE streaming core in [`stream`].
//! OAuth/Claude-Code header modes, beta headers, and adaptive vs budget-based thinking selection
//! live here.

use serde_json::{json, Map, Value};

use crate::env_api_keys::get_env_api_key;
use crate::event_stream::{
    create_assistant_message_event_stream, AssistantMessageEvent, AssistantMessageEventStream,
};
use crate::models::clamp_thinking_level;
use crate::providers::simple_options::{adjust_max_tokens_for_thinking, build_base_options};
use crate::registry::Provider;
use crate::types::{
    AssistantMessage, CacheRetention, Context, Model, ModelExt, ModelThinkingLevel,
    SimpleStreamOptions, StopReason, StreamOptions, Tool, Usage,
};
use crate::utils_inner::diagnostics::now_ms;

mod convert;
mod params;
mod stream;

pub use stream::stream_anthropic;

#[cfg(test)]
mod stream_tests;

pub const API_ANTHROPIC_MESSAGES: &str = "anthropic-messages";

/// Claude Code version mimicked in OAuth mode. The API gates newer models on the claimed client
/// version (e.g. claude-opus-5.5 requires >= 2.280), so keep this at or above the latest released
/// Claude Code.
const CLAUDE_CODE_VERSION: &str = "2.1.281";
const FINE_GRAINED_TOOL_STREAMING_BETA: &str = "fine-grained-tool-streaming-2025-05-14";
const INTERLEAVED_THINKING_BETA: &str = "interleaved-thinking-2025-05-14";

const CLAUDE_CODE_TOOLS: [&str; 17] = [
    "Read",
    "Write",
    "Edit",
    "Bash",
    "Grep",
    "Glob",
    "AskUserQuestion",
    "EnterPlanMode",
    "ExitPlanMode",
    "KillShell",
    "NotebookEdit",
    "Skill",
    "Task",
    "TaskOutput",
    "TodoWrite",
    "WebFetch",
    "WebSearch",
];

pub(crate) fn to_claude_code_name(name: &str) -> String {
    CLAUDE_CODE_TOOLS
        .iter()
        .find(|tool| tool.eq_ignore_ascii_case(name))
        .map_or_else(|| name.to_string(), std::string::ToString::to_string)
}

pub(crate) fn from_claude_code_name(name: &str, tools: Option<&[Tool]>) -> String {
    if let Some(tools) = tools {
        if let Some(matched) = tools
            .iter()
            .find(|tool| tool.name.eq_ignore_ascii_case(name))
        {
            return matched.name.clone();
        }
    }
    name.to_string()
}

/// Effort levels for adaptive thinking.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnthropicEffort {
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl AnthropicEffort {
    pub fn as_str(self) -> &'static str {
        match self {
            AnthropicEffort::Low => "low",
            AnthropicEffort::Medium => "medium",
            AnthropicEffort::High => "high",
            AnthropicEffort::Xhigh => "xhigh",
            AnthropicEffort::Max => "max",
        }
    }
}

/// Thinking display mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // full TS option surface; variants set by callers
pub enum AnthropicThinkingDisplay {
    Summarized,
    Omitted,
}

impl AnthropicThinkingDisplay {
    pub fn as_str(self) -> &'static str {
        match self {
            AnthropicThinkingDisplay::Summarized => "summarized",
            AnthropicThinkingDisplay::Omitted => "omitted",
        }
    }
}

/// Tool selection passed to the API.
#[derive(Clone, Debug, PartialEq)]
#[allow(dead_code)] // full TS option surface; variants set by callers
pub enum AnthropicToolChoice {
    Auto,
    Any,
    None,
    Tool { name: String },
}

impl AnthropicToolChoice {
    fn to_json(&self) -> Value {
        match self {
            AnthropicToolChoice::Auto => json!({ "type": "auto" }),
            AnthropicToolChoice::Any => json!({ "type": "any" }),
            AnthropicToolChoice::None => json!({ "type": "none" }),
            AnthropicToolChoice::Tool { name } => json!({ "type": "tool", "name": name }),
        }
    }
}

/// Provider-native options.
#[derive(Clone, Default)]
pub struct AnthropicOptions {
    pub base: StreamOptions,
    pub thinking_enabled: Option<bool>,
    pub thinking_budget_tokens: Option<u64>,
    pub effort: Option<AnthropicEffort>,
    pub thinking_display: Option<AnthropicThinkingDisplay>,
    pub interleaved_thinking: Option<bool>,
    pub tool_choice: Option<AnthropicToolChoice>,
}

/// Resolved anthropic compat (`Required<AnthropicMessagesCompat>`).
pub struct ResolvedAnthropicCompat {
    pub supports_eager_tool_input_streaming: bool,
    pub supports_long_cache_retention: bool,
    /// Unsigned thinking is dropped from replayed history instead of replayed as a `thinking`
    /// block. Claude rejects a thinking block without a valid signature; Anthropic-compatible
    /// endpoints that never sign (`MiMo`, Kimi, `DeepSeek`) expect their reasoning passed back.
    pub requires_thinking_signature: bool,
}

/// Whether `model` is a Claude model, whichever provider routes it.
fn is_claude_model(model: &Model) -> bool {
    model.provider == "anthropic" || model.id.to_ascii_lowercase().contains("claude")
}

pub fn get_anthropic_compat(model: &Model) -> ResolvedAnthropicCompat {
    let compat = model.compat_kind().and_then(|kind| match kind {
        crate::types::CompatKind::AnthropicMessages(compat) => Some(compat),
        _ => None,
    });
    ResolvedAnthropicCompat {
        supports_eager_tool_input_streaming: compat
            .as_ref()
            .and_then(|c| c.supports_eager_tool_input_streaming)
            .unwrap_or(true),
        supports_long_cache_retention: compat
            .as_ref()
            .and_then(|c| c.supports_long_cache_retention)
            .unwrap_or(true),
        requires_thinking_signature: compat
            .as_ref()
            .and_then(|c| c.requires_thinking_signature)
            .unwrap_or_else(|| is_claude_model(model)),
    }
}

pub(crate) fn resolve_cache_retention(cache_retention: Option<CacheRetention>) -> CacheRetention {
    if let Some(retention) = cache_retention {
        return retention;
    }
    if std::env::var("PI_CACHE_RETENTION").as_deref() == Ok("long") {
        return CacheRetention::Long;
    }
    CacheRetention::Short
}

/// `cache_control` payload derived from the retention preference.
pub struct CacheControl {
    pub ttl: Option<&'static str>,
}

impl CacheControl {
    fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("type".into(), json!("ephemeral"));
        if let Some(ttl) = self.ttl {
            map.insert("ttl".into(), json!(ttl));
        }
        Value::Object(map)
    }

    fn duration(&self) -> &'static str {
        if self.ttl == Some("1h") {
            "1h"
        } else {
            "5m"
        }
    }
}

pub(crate) fn get_cache_control(
    model: &Model,
    cache_retention: Option<CacheRetention>,
) -> (CacheRetention, Option<CacheControl>) {
    let retention = resolve_cache_retention(cache_retention);
    if retention == CacheRetention::None {
        return (retention, None);
    }
    let ttl = if retention == CacheRetention::Long
        && get_anthropic_compat(model).supports_long_cache_retention
    {
        Some("1h")
    } else {
        None
    };
    (retention, Some(CacheControl { ttl }))
}

/// Fable/Mythos models — and Claude Opus 5.5 — think every turn and reject an explicit `thinking:
/// {type: "disabled"}` (and any sampling params) with a 400.
pub(crate) fn is_always_on_adaptive_thinking_model(model_id: &str) -> bool {
    model_id.contains("fable-5")
        || model_id.contains("mythos-5")
        || model_id.contains("mythos-preview")
        || model_id.contains("opus-5-5")
        || model_id.contains("opus-5.5")
}

/// The `thinking` payload a model needs when thinking is OFF.
///
/// `None` for a model that thinks every turn: it takes no field, and an
/// explicit `disabled` is a 400. Sonnet 5.5 rejects `disabled` too but does
/// accept `between_tools`, which is how it turns thinking off between tool
/// calls - the value Anthropic's own error names.
pub(crate) fn thinking_disabled_payload(model_id: &str) -> Option<serde_json::Value> {
    if is_always_on_adaptive_thinking_model(model_id) {
        return None;
    }
    if model_id.contains("sonnet-5-5") || model_id.contains("sonnet-5.5") {
        return Some(json!({ "type": "between_tools" }));
    }
    Some(json!({ "type": "disabled" }))
}

/// Check if a model supports adaptive thinking (Opus 4.6+, Sonnet 4.6+, Haiku 5+). Haiku 5.x
/// rejects `thinking: {type: "enabled", budget_tokens}` with a 400, like the other 5.x families.
pub(crate) fn supports_adaptive_thinking(model_id: &str) -> bool {
    model_id.contains("opus-4-6")
        || model_id.contains("opus-4.6")
        || model_id.contains("opus-5")
        || model_id.contains("opus-4-7")
        || model_id.contains("opus-4.7")
        || model_id.contains("opus-4-8")
        || model_id.contains("opus-4.8")
        || model_id.contains("sonnet-4-6")
        || model_id.contains("sonnet-4.6")
        || model_id.contains("sonnet-5")
        || model_id.contains("haiku-5")
        || model_id.contains("fable-5")
        || model_id.contains("mythos-5")
        || model_id.contains("mythos-preview")
}

fn map_thinking_level_to_effort(
    model: &Model,
    level: Option<ModelThinkingLevel>,
) -> Result<AnthropicEffort, String> {
    let effective = level.map(|level| clamp_thinking_level(model, level));
    if let Some(effective_level) = effective {
        if let Some(mapped) = model
            .thinking_level_map_value(effective_level)
            .and_then(Option::<&String>::cloned)
        {
            return match mapped.to_ascii_lowercase().as_str() {
                "low" => Ok(AnthropicEffort::Low),
                "medium" => Ok(AnthropicEffort::Medium),
                "high" => Ok(AnthropicEffort::High),
                "xhigh" => Ok(AnthropicEffort::Xhigh),
                "max" => Ok(AnthropicEffort::Max),
                _ => Err(format!(
                    "Invalid thinkingLevelMap target '{mapped}' for model '{}' level '{}' (supported Anthropic effort values: low, medium, high, xhigh, max)",
                    model.id,
                    effective_level.wire_name()
                )),
            };
        }
    }
    Ok(match effective {
        Some(ModelThinkingLevel::Minimal | ModelThinkingLevel::Low) => AnthropicEffort::Low,
        Some(ModelThinkingLevel::Medium) => AnthropicEffort::Medium,
        Some(ModelThinkingLevel::Xhigh) => AnthropicEffort::Xhigh,
        Some(ModelThinkingLevel::Max) => AnthropicEffort::Max,
        _ => AnthropicEffort::High,
    })
}

pub(crate) fn is_oauth_token(api_key: &str) -> bool {
    api_key.contains("sk-ant-oat")
}

pub(crate) fn should_use_fine_grained_tool_streaming_beta(
    model: &Model,
    context: &Context,
) -> bool {
    context
        .tools
        .as_ref()
        .is_some_and(|tools| !tools.is_empty())
        && !get_anthropic_compat(model).supports_eager_tool_input_streaming
}

pub(crate) fn merge_headers(sources: &[Option<Map<String, Value>>]) -> Map<String, Value> {
    let mut merged = Map::new();
    for source in sources.iter().flatten() {
        for (key, value) in source {
            merged.insert(key.clone(), value.clone());
        }
    }
    merged
}

pub(crate) fn headers_to_pairs(headers: &Map<String, Value>) -> Vec<(String, String)> {
    headers
        .iter()
        .filter_map(|(key, value)| match value {
            Value::String(text) => Some((key.clone(), text.clone())),
            _ => None,
        })
        .collect()
}

/// Build the request headers for the messages endpoint, mirroring the SDK client configurations
/// (OAuth/Claude Code mode, cloudflare gateway, github-copilot, plain API key).
pub(crate) fn build_request_headers(
    model: &Model,
    api_key: &str,
    interleaved_thinking: bool,
    use_fine_grained_tool_streaming_beta: bool,
    options_headers: Option<&std::collections::HashMap<String, String>>,
    session_id: Option<&str>,
) -> (Vec<(String, String)>, bool) {
    let is_oauth = is_oauth_token(api_key);
    let needs_interleaved_beta = interleaved_thinking && !supports_adaptive_thinking(&model.id);
    let mut beta_features: Vec<&str> = Vec::new();
    if use_fine_grained_tool_streaming_beta {
        beta_features.push(FINE_GRAINED_TOOL_STREAMING_BETA);
    }
    if needs_interleaved_beta {
        beta_features.push(INTERLEAVED_THINKING_BETA);
    }
    let beta_header = if beta_features.is_empty() {
        None
    } else {
        Some(beta_features.join(","))
    };

    let model_headers: Option<Map<String, Value>> = model.headers.as_ref().map(|headers| {
        headers
            .iter()
            .map(|(key, value)| (key.clone(), json!(value)))
            .collect()
    });
    let options_headers_json: Option<Map<String, Value>> = options_headers.map(|headers| {
        headers
            .iter()
            .map(|(key, value)| (key.clone(), json!(value)))
            .collect()
    });

    let default_headers = match model.provider.as_str() {
        "cloudflare-ai-gateway" => {
            let mut headers = Map::new();
            headers.insert("accept".into(), json!("application/json"));
            headers.insert(
                "anthropic-dangerous-direct-browser-access".into(),
                json!("true"),
            );
            headers.insert(
                "cf-aig-authorization".into(),
                json!(format!("Bearer {api_key}")),
            );
            headers.insert("x-api-key".into(), Value::Null);
            headers.insert("Authorization".into(), Value::Null);
            if let Some(beta) = &beta_header {
                headers.insert("anthropic-beta".into(), json!(beta));
            }
            merge_headers(&[Some(headers), model_headers, options_headers_json])
        }
        "github-copilot" => {
            let mut headers = Map::new();
            headers.insert("accept".into(), json!("application/json"));
            headers.insert(
                "anthropic-dangerous-direct-browser-access".into(),
                json!("true"),
            );
            if let Some(beta) = &beta_header {
                headers.insert("anthropic-beta".into(), json!(beta));
            }
            merge_headers(&[Some(headers), model_headers, options_headers_json])
        }
        _ => {
            let mut headers = Map::new();
            headers.insert("accept".into(), json!("application/json"));
            headers.insert(
                "anthropic-dangerous-direct-browser-access".into(),
                json!("true"),
            );
            if is_oauth {
                headers.insert(
                    "anthropic-beta".into(),
                    json!(["claude-code-20250219", "oauth-2025-04-20"]
                        .iter()
                        .chain(beta_features.iter())
                        .copied()
                        .collect::<Vec<_>>()
                        .join(",")),
                );
                headers.insert(
                    "user-agent".into(),
                    json!(format!("claude-cli/{CLAUDE_CODE_VERSION}")),
                );
                headers.insert("x-app".into(), json!("cli"));
            } else if let Some(beta) = &beta_header {
                headers.insert("anthropic-beta".into(), json!(beta));
            }
            merge_headers(&[Some(headers), model_headers, options_headers_json])
        }
    };

    let mut pairs = headers_to_pairs(&default_headers);
    crate::providers::opencode_headers::apply(&mut pairs, &model.provider, session_id);
    // The Anthropic SDK always sends the API version; mirror it.
    pairs.insert(0, ("anthropic-version".into(), "2023-06-01".into()));
    if model.provider == "cloudflare-ai-gateway" || model.provider == "github-copilot" || is_oauth {
        pairs.push(("Authorization".into(), format!("Bearer {api_key}")));
    } else {
        pairs.push(("x-api-key".into(), api_key.to_string()));
    }
    (pairs, is_oauth)
}

fn error_stream(model: &Model, error_message: String) -> AssistantMessageEventStream {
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
        error_message: Some(error_message),
        timestamp: now_ms(),
        rest: Map::default(),
    };
    writer.push(AssistantMessageEvent::Error {
        reason: crate::types::ErrorStopReason::Error,
        error: message.clone(),
    });
    writer.end(Some(message));
    reader
}

pub fn stream_simple_anthropic(
    model: &Model,
    context: &Context,
    options: Option<&SimpleStreamOptions>,
) -> AssistantMessageEventStream {
    let api_key = options
        .and_then(|options| options.base.api_key.clone())
        .filter(|key| !key.is_empty())
        .or_else(|| get_env_api_key(&model.provider));
    let Some(api_key) = api_key else {
        return error_stream(
            model,
            format!("No API key for provider: {}", model.provider),
        );
    };

    let base = build_base_options(model, options, Some(&api_key));
    let reasoning = options.and_then(|options| options.reasoning);
    if reasoning.is_none() || reasoning == Some(ModelThinkingLevel::Off) {
        let mut anthropic_options = AnthropicOptions::from_base(base);
        anthropic_options.thinking_enabled = Some(false);
        return stream_anthropic(model, context, Some(&anthropic_options));
    }

    // Adaptive thinking models use effort; older models use budgets.
    if supports_adaptive_thinking(&model.id) {
        let effort = match map_thinking_level_to_effort(model, reasoning) {
            Ok(effort) => effort,
            Err(message) => return error_stream(model, message),
        };
        let mut anthropic_options = AnthropicOptions::from_base(base);
        anthropic_options.thinking_enabled = Some(true);
        anthropic_options.effort = Some(effort);
        return stream_anthropic(model, context, Some(&anthropic_options));
    }

    let budgets = options.and_then(|options| options.thinking_budgets.as_ref());
    let ceiling = crate::stream::thinking_max_tokens_ceiling(model, context);
    let adjusted = match adjust_max_tokens_for_thinking(
        base.max_tokens.unwrap_or(0),
        ceiling,
        reasoning.expect("checked above"),
        budgets,
    ) {
        Ok(adjusted) => adjusted,
        Err(message) => return error_stream(model, message),
    };
    let mut anthropic_options = AnthropicOptions::from_base(base);
    anthropic_options.base.max_tokens = Some(adjusted.0);
    anthropic_options.thinking_enabled = Some(true);
    anthropic_options.thinking_budget_tokens = Some(adjusted.1);
    stream_anthropic(model, context, Some(&anthropic_options))
}

impl AnthropicOptions {
    pub fn from_base(base: StreamOptions) -> Self {
        Self {
            base,
            thinking_enabled: None,
            thinking_budget_tokens: None,
            effort: None,
            thinking_display: None,
            interleaved_thinking: None,
            tool_choice: None,
        }
    }
}

/// Registry provider for the `anthropic-messages` API.
pub struct AnthropicMessagesProvider;

impl Provider for AnthropicMessagesProvider {
    fn api(&self) -> &str {
        API_ANTHROPIC_MESSAGES
    }

    fn stream(
        &self,
        model: &Model,
        context: &Context,
        options: Option<&StreamOptions>,
    ) -> AssistantMessageEventStream {
        let options = options.map(|base| AnthropicOptions::from_base(base.clone()));
        stream_anthropic(model, context, options.as_ref())
    }

    fn stream_simple(
        &self,
        model: &Model,
        context: &Context,
        options: Option<&SimpleStreamOptions>,
    ) -> AssistantMessageEventStream {
        stream_simple_anthropic(model, context, options)
    }
}

#[cfg(test)]
mod always_on_adaptive_thinking_tests {
    use super::is_always_on_adaptive_thinking_model;

    /// Which ids take always-on adaptive thinking: those reject `thinking: disabled` and sampling
    /// params, the rest still accept them.
    #[test]
    fn always_on_adaptive_thinking_follows_the_model_id() {
        for (id, always_on) in [
            ("claude-fable-5", true),
            ("claude-mythos-5", true),
            ("claude-opus-5-5", true),
            ("anthropic/claude-opus-5.5", true),
            ("claude-opus-5", false),
            ("claude-sonnet-5", false),
        ] {
            assert_eq!(is_always_on_adaptive_thinking_model(id), always_on, "{id}");
        }
    }
}

#[cfg(test)]
mod subscription_identity_tests {
    use super::build_request_headers;
    use crate::types::{zero_model_cost, Model, ModelInput};

    // TS #2645's wire-contract assertions (anthropic-thinking-disable.test.ts): subscription
    // requests claim the Claude Code client identity, and the claimed version must stay at or above
    // what the API's model gates require (the opus-5.5 family rejects anything below 2.280).
    fn test_model() -> Model {
        Model {
            id: "claude-opus-5-5".into(),
            name: "Claude Opus 5.5".into(),
            api: "anthropic-messages".into(),
            provider: "anthropic".into(),
            base_url: "https://api.anthropic.com".into(),
            reasoning: false,
            thinking_level_map: None,
            input: vec![ModelInput::Text],
            cost: zero_model_cost(),
            context_window: 200_000,
            max_tokens: 32_000,
            max_tokens_explicit: false,
            featured: None,
            headers: None,
            compat: None,
            serving: None,
        }
    }

    #[test]
    fn oauth_requests_claim_the_claude_code_identity() {
        let (headers, is_oauth) =
            build_request_headers(&test_model(), "sk-ant-oat-test", false, false, None, None);
        assert!(is_oauth);
        let header = |name: &str| {
            headers
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.as_str())
        };
        let user_agent = header("user-agent").expect("the OAuth request sends a user-agent");
        assert!(user_agent.starts_with("claude-cli/"), "got {user_agent}");
        assert_eq!(header("x-app"), Some("cli"));
        let beta = header("anthropic-beta").expect("the OAuth request sends the claude-code beta");
        assert!(beta.contains("claude-code-20250219"));
    }

    #[tokio::test]
    async fn thinking_budget_folding_clamps_to_available_context_window() {
        use crate::types::{
            Context, Message, ModelThinkingLevel, SimpleStreamOptions, StreamOptions, UserMessage,
            UserMessageContent,
        };
        use serde_json::{Map, Value};

        let mut model = test_model();
        model.id = "claude-sonnet-4-5".into();
        model.reasoning = true;
        model.context_window = 20_000;
        model.max_tokens = 65_536;
        model.base_url = "http://127.0.0.1:9".into();

        // ~10_000 estimated input tokens -> 10_000 room left in a 20_000 context window.
        let context = Context {
            system_prompt: None,
            messages: vec![Message::User(UserMessage {
                content: UserMessageContent::Text("x".repeat(40_000)),
                timestamp: 0,
                rest: Map::default(),
            })],
            tools: None,
        };

        let captured = std::sync::Arc::new(std::sync::Mutex::new(None::<Value>));
        let signal = tokio_util::sync::CancellationToken::new();
        let options = SimpleStreamOptions {
            base: StreamOptions {
                api_key: Some("sk-ant-test".into()),
                signal: Some(signal.clone()),
                on_payload: Some(std::sync::Arc::new({
                    let captured = std::sync::Arc::clone(&captured);
                    move |payload: Value, _model: &Model| {
                        *captured.lock().unwrap() = Some(payload);
                        signal.cancel();
                        None
                    }
                })),
                ..Default::default()
            },
            reasoning: Some(ModelThinkingLevel::High),
            thinking_budgets: None,
        };

        crate::stream::stream_simple(&model, &context, Some(options))
            .expect("anthropic-messages provider is registered")
            .collect()
            .await;

        let payload = captured.lock().unwrap().take().expect("payload captured");
        assert_eq!(
            payload["max_tokens"].as_u64(),
            Some(10_000),
            "combined max_tokens must not overflow available context window: {payload}"
        );
        assert_eq!(
            payload["thinking"]["budget_tokens"].as_u64(),
            Some(10_000 - 1_024),
            "thinking budget shrinks to keep valid response room: {payload}"
        );
    }
}

#[cfg(test)]
mod thinking_map_tests {
    use super::*;

    #[tokio::test]
    async fn thinking_level_map_rejects_unrecognized_target_and_honors_aliases() {
        let mut model = serde_json::from_value::<Model>(json!({
            "id": "claude-haiku-5-5",
            "name": "Claude Haiku 5.5",
            "api": "anthropic-messages",
            "provider": "anthropic",
            "baseUrl": "http://127.0.0.1:9",
            "reasoning": true,
            "input": ["text"],
            "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0 },
            "contextWindow": 200_000,
            "maxTokens": 8192
        }))
        .unwrap();
        model.thinking_level_map = Some(std::collections::BTreeMap::from([
            (ModelThinkingLevel::Low, Some("LOW".to_string())),
            (ModelThinkingLevel::Minimal, Some("minimal".to_string())),
            (ModelThinkingLevel::Medium, Some("low".to_string())),
            (ModelThinkingLevel::High, Some("loow".to_string())),
            (ModelThinkingLevel::Xhigh, Some("high".to_string())),
            (ModelThinkingLevel::Max, Some("xhigh".to_string())),
        ]));

        assert_eq!(
            map_thinking_level_to_effort(&model, Some(ModelThinkingLevel::Low)),
            Ok(AnthropicEffort::Low)
        );
        assert_eq!(
            map_thinking_level_to_effort(&model, Some(ModelThinkingLevel::Medium)),
            Ok(AnthropicEffort::Low)
        );
        assert_eq!(
            map_thinking_level_to_effort(&model, Some(ModelThinkingLevel::Xhigh)),
            Ok(AnthropicEffort::High)
        );
        assert_eq!(
            map_thinking_level_to_effort(&model, Some(ModelThinkingLevel::Max)),
            Ok(AnthropicEffort::Xhigh)
        );

        for (level, bad_value) in [
            (ModelThinkingLevel::High, "loow"),
            (ModelThinkingLevel::Minimal, "minimal"),
        ] {
            let mut opts = SimpleStreamOptions::default();
            opts.base.api_key = Some("sk-ant-test".to_string());
            opts.reasoning = Some(level);
            let result = stream_simple_anthropic(&model, &Context::default(), Some(&opts))
                .result()
                .await;
            assert_eq!(result.stop_reason, StopReason::Error);
            let err = result.error_message.expect("error message present");
            assert!(err.contains("claude-haiku-5-5"), "missing model id: {err}");
            assert!(err.contains(level.wire_name()), "missing level key: {err}");
            assert!(err.contains(bad_value), "missing bad value: {err}");
        }
    }
}
