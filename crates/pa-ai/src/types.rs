use tokio_util::sync::CancellationToken;

pub use pa_types::JsNumber;

pub use pa_types::ai::{
    AnthropicMessagesCompat, Api, AssistantContentBlock as AssistantContent, AssistantMessage,
    AssistantMessageDiagnostic, AssistantMessageEvent, CacheControlFormat, CacheRetention,
    CompatKind, Context, DataCollection, DiagnosticCode, DiagnosticErrorInfo, DoneStopReason,
    ErrorStopReason, ImageContent, KnownApi, KnownProvider, MaxTokensField, Message, Model,
    ModelCompat, ModelCost, ModelInput, ModelThinkingLevel, NumOrString, OpenAiCompletionsCompat,
    OpenAiResponsesCompat, OpenRouterMaxPrice, OpenRouterRouting, OpenRouterSort,
    OpenRouterThreshold, Provider, ProviderResponse, ServiceTier, StopReason, TextContent,
    TextSignaturePhase, TextSignatureV1, ThinkingBudgets, ThinkingContent, ThinkingFormat,
    ThinkingLevel, ThinkingLevelMap, Tool, ToolCall, ToolResultMessage, Transport, Usage,
    UsageCost, UserContent as UserMessageContent, UserContentBlock as UserOrToolContent,
    UserMessage, VideoContent,
};

/// JSON tool parameter schema. In the TS reference this is a `TypeBox` schema;
/// here it is stored as the raw JSON value.
pub type JsonSchema = serde_json::Value;

/// Provider payload view of one user/tool-result content block.
///
/// Most provider conversions map a block to either a text part or an image part; only the `OpenAI`
/// Completions conversion sends [`UserBlockPayload::Video`] as a video part, every other provider
/// replaces it with [`UNSUPPORTED_VIDEO_PLACEHOLDER`]. Un-modeled blocks
/// ([`UserOrToolContent::Raw`]: a missing `type` tag or an unknown kind) never reach the prompt as
/// structured parts - a bare text block maps to [`UserBlockPayload::Text`], a bare image block to
/// [`UserBlockPayload::Image`], and anything else to [`UserBlockPayload::Opaque`] (its JSON, as
/// text) so no content is silently dropped from a request.
#[derive(Debug, Clone, PartialEq)]
pub enum UserBlockPayload<'a> {
    Text(&'a str),
    Image { data: &'a str, mime_type: &'a str },
    Video { data: &'a str, mime_type: &'a str },
    Opaque(String),
}

/// Model-facing text standing in for a video block on providers without video input.
pub const UNSUPPORTED_VIDEO_PLACEHOLDER: &str =
    "(video omitted: this provider does not support video input)";

#[must_use]
pub fn user_block_payload(block: &UserOrToolContent) -> UserBlockPayload<'_> {
    if let Some(text) = block.text() {
        return UserBlockPayload::Text(text);
    }
    if let Some((data, mime_type)) = block.image() {
        return UserBlockPayload::Image { data, mime_type };
    }
    if let UserOrToolContent::Video(video) = block {
        return UserBlockPayload::Video {
            data: &video.data,
            mime_type: &video.mime_type,
        };
    }
    // Un-modeled without recognized text/image fields: pass the block JSON through as text so a
    // resumed conversation never silently loses content.
    let json = match serde_json::to_value(block) {
        Ok(value) => value.to_string(),
        Err(error) => format!("{{\"serialize_error\": {error:?}}}"),
    };
    UserBlockPayload::Opaque(json)
}

pub type OnPayloadHook =
    std::sync::Arc<dyn Fn(serde_json::Value, &Model) -> Option<serde_json::Value> + Send + Sync>;

pub type OnResponseHook = std::sync::Arc<dyn Fn(ProviderResponse, &Model) + Send + Sync>;

#[derive(Clone, Default)]
pub struct StreamOptions {
    pub temperature: Option<f64>,
    pub max_tokens: Option<u64>,
    pub signal: Option<CancellationToken>,
    pub api_key: Option<String>,
    pub transport: Option<Transport>,
    pub service_tier: Option<ServiceTier>,
    pub cache_retention: Option<CacheRetention>,
    pub session_id: Option<String>,
    pub on_payload: Option<OnPayloadHook>,
    pub on_response: Option<OnResponseHook>,
    pub headers: Option<std::collections::HashMap<String, String>>,
    pub timeout_ms: Option<u64>,
    pub metadata: Option<std::collections::HashMap<String, serde_json::Value>>,
}

impl std::fmt::Debug for StreamOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamOptions")
            .field("temperature", &self.temperature)
            .field("max_tokens", &self.max_tokens)
            .field("signal", &self.signal.is_some())
            .field("api_key", &self.api_key.as_ref().map(|_| "<set>"))
            .field("transport", &self.transport)
            .field("service_tier", &self.service_tier)
            .field("cache_retention", &self.cache_retention)
            .field("session_id", &self.session_id)
            .field("on_payload", &self.on_payload.is_some())
            .field("on_response", &self.on_response.is_some())
            .field("headers", &self.headers)
            .field("timeout_ms", &self.timeout_ms)
            .field("metadata", &self.metadata)
            .finish()
    }
}

#[derive(Clone, Default, Debug)]
pub struct SimpleStreamOptions {
    pub base: StreamOptions,
    pub reasoning: Option<ModelThinkingLevel>,
    pub thinking_budgets: Option<ThinkingBudgets>,
}

impl SimpleStreamOptions {
    #[must_use]
    pub fn from_base(base: StreamOptions) -> Self {
        Self {
            base,
            reasoning: None,
            thinking_budgets: None,
        }
    }
}

pub trait ModelExt {
    fn compat_kind(&self) -> Option<CompatKind>;
    fn thinking_level_map_value(&self, level: ModelThinkingLevel) -> Option<Option<&String>>;
    fn supports_image_input(&self) -> bool;
    /// Whether the model accepts video input blocks (declared as `"video"` input).
    fn supports_video_input(&self) -> bool;
}

impl ModelExt for Model {
    fn compat_kind(&self) -> Option<CompatKind> {
        self.compat.as_ref().and_then(|compat| compat.kind().ok())
    }

    fn thinking_level_map_value(&self, level: ModelThinkingLevel) -> Option<Option<&String>> {
        self.thinking_level_map
            .as_ref()
            .map(|map| map.get(&level).and_then(|value| value.as_ref()))
    }

    fn supports_image_input(&self) -> bool {
        self.input
            .iter()
            .any(|mode| matches!(mode, ModelInput::Image))
    }

    fn supports_video_input(&self) -> bool {
        self.input
            .iter()
            .any(|mode| matches!(mode, ModelInput::Video))
    }
}

/// Map a [`StopReason`] to the terminal reason of a `done` event.
///
/// # Panics
///
/// Panics for `error`/`aborted`, which only terminate streams through `error` events.
#[must_use]
pub fn done_reason(reason: StopReason) -> DoneStopReason {
    match reason {
        StopReason::Stop => DoneStopReason::Stop,
        StopReason::Length => DoneStopReason::Length,
        StopReason::ToolUse => DoneStopReason::ToolUse,
        reason => panic!("stop reason {reason:?} cannot terminate a done event"),
    }
}

#[must_use]
pub fn error_reason(reason: StopReason) -> ErrorStopReason {
    match reason {
        StopReason::Aborted => ErrorStopReason::Aborted,
        _ => ErrorStopReason::Error,
    }
}

pub trait MessageExt {
    fn role(&self) -> &'static str;
}

impl MessageExt for Message {
    fn role(&self) -> &'static str {
        match self {
            Message::User(_) => "user",
            Message::Assistant(_) => "assistant",
            Message::ToolResult(_) => "toolResult",
        }
    }
}

#[must_use]
pub fn zero_model_cost() -> ModelCost {
    ModelCost {
        input: 0.0.into(),
        output: 0.0.into(),
        cache_read: 0.0.into(),
        cache_write: 0.0.into(),
    }
}

#[must_use]
pub fn zeroed_usage() -> Usage {
    Usage::default()
}

#[must_use]
pub fn usage_total_tokens(usage: &Usage) -> u64 {
    usage.input + usage.output + usage.cache_read + usage.cache_write
}
