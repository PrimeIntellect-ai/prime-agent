//! Public streaming facade.

use std::sync::Arc;

use crate::event_stream::AssistantMessageEventStream;
use crate::providers::simple_options::{default_request_max_tokens, MIN_THINKING_TOKENS};
use crate::registry::{ensure_builtins, get_api_provider};
use crate::types::{
    AssistantMessage, AssistantMessageEvent, Context, Model, ModelExt, ModelInput,
    SimpleStreamOptions, StopReason, StreamOptions, UserMessageContent, UserOrToolContent,
};
use crate::utils_inner::ProviderError;

fn resolve_provider(api: &str) -> Result<Arc<dyn crate::registry::Provider>, ProviderError> {
    ensure_builtins();
    get_api_provider(api)
        .ok_or_else(|| ProviderError::Message(format!("No API provider registered for api: {api}")))
}

fn message_chars(message: &crate::types::Message) -> u64 {
    match message {
        crate::types::Message::User(user) => match &user.content {
            crate::types::UserMessageContent::Text(text) => text.chars().count() as u64,
            crate::types::UserMessageContent::Blocks(blocks) => user_content_block_chars(blocks),
        },
        crate::types::Message::Assistant(assistant) => assistant
            .content
            .iter()
            .map(|block| match block {
                crate::types::AssistantContent::Text(text) => text.text.chars().count() as u64,
                crate::types::AssistantContent::Thinking(thinking) => {
                    thinking.thinking.chars().count() as u64
                }
                crate::types::AssistantContent::ToolCall(call) => {
                    call.name.chars().count() as u64
                        + serde_json::to_string(&call.arguments)
                            .map_or(0, |json| json.chars().count() as u64)
                }
            })
            .sum(),
        crate::types::Message::ToolResult(result) => user_content_block_chars(&result.content),
    }
}

fn message_timestamp(message: &crate::types::Message) -> u64 {
    match message {
        crate::types::Message::User(user) => user.timestamp,
        crate::types::Message::Assistant(assistant) => assistant.timestamp,
        crate::types::Message::ToolResult(result) => result.timestamp,
    }
}

fn calculate_usage_tokens(usage: &crate::types::Usage) -> u64 {
    if usage.total_tokens > 0 {
        usage.total_tokens
    } else {
        usage
            .input
            .saturating_add(usage.output)
            .saturating_add(usage.cache_read)
            .saturating_add(usage.cache_write)
    }
}

/// Estimate a request's input tokens before it is sent: chars/4 over the text the provider will
/// serialize, images at 1,200 tokens each (the session engine's compaction policy, restated:
/// `pa-core` cannot be a dependency here).
fn estimated_input_tokens(context: &Context) -> u64 {
    const TOOL_ENVELOPE_CHARS: u64 = 48;
    let mut chars = context
        .system_prompt
        .as_deref()
        .map_or(0, |text| text.chars().count()) as u64;
    // Tool definitions serialize into every request, so they claim input room like the tool-call
    // arguments below. Providers wrap each schema in their own envelope on the wire, so every tool
    // also counts the widest envelope's chars.
    for tool in context.tools.iter().flatten() {
        chars = chars.saturating_add(
            serde_json::to_string(tool)
                .map_or(0, |json| TOOL_ENVELOPE_CHARS + json.chars().count() as u64),
        );
    }
    for message in &context.messages {
        chars = chars.saturating_add(message_chars(message));
    }
    chars.div_ceil(4)
}

/// Input tokens used to budget an outgoing request against `model.context_window`.
///
/// On an ordinary continuation for the same `(provider, model)` where a prior
/// settled assistant reply carries non-zero provider-reported usage (discussion
/// #4103), anchor on that reported usage (which already covers the system prompt,
/// tools, and messages through that reply) and add only the chars/4 estimate of
/// the unsent trailing messages. Ignore usage anchors from failed/aborted turns,
/// different models, or turns that predate an earlier message in the context
/// (for example a `CompactionSummary` user message whose timestamp is newer than
/// kept pre-compaction turns). Fall back to the full character estimate when no
/// valid anchor exists.
fn budgeted_input_tokens(model: &Model, context: &Context) -> u64 {
    for (index, message) in context.messages.iter().enumerate().rev() {
        let crate::types::Message::Assistant(assistant) = message else {
            continue;
        };
        if matches!(
            assistant.stop_reason,
            crate::types::StopReason::Aborted | crate::types::StopReason::Error
        ) {
            continue;
        }
        if assistant.provider != model.provider || assistant.model != model.id {
            continue;
        }
        let anchor_tokens = calculate_usage_tokens(&assistant.usage);
        if anchor_tokens == 0 {
            continue;
        }
        if context.messages[..index]
            .iter()
            .any(|earlier| message_timestamp(earlier) > assistant.timestamp)
        {
            continue;
        }
        let unsent_delta_chars: u64 = context.messages[index + 1..]
            .iter()
            .map(message_chars)
            .fold(0u64, u64::saturating_add);
        return anchor_tokens.saturating_add(unsent_delta_chars.div_ceil(4));
    }
    estimated_input_tokens(context)
}

/// Text chars plus 4,800 per image (1,200 tokens) — the session engine's
/// per-image estimate; raw blocks count their serialized JSON (`user_block_payload`
/// passes un-modeled blocks through as text, so their bytes reach the prompt).
fn user_content_block_chars(blocks: &[crate::types::UserOrToolContent]) -> u64 {
    blocks
        .iter()
        .map(|block| match block {
            crate::types::UserOrToolContent::Text(text) => text.text.chars().count() as u64,
            crate::types::UserOrToolContent::Image(_) => 4_800,
            crate::types::UserOrToolContent::Video(_) => pa_types::ai::VIDEO_ESTIMATED_TOKENS * 4,
            crate::types::UserOrToolContent::Raw(value) => {
                serde_json::to_string(value).map_or(0, |json| json.chars().count() as u64)
            }
        })
        .sum()
}

/// Remaining output room in `model.context_window` after
/// `budgeted_input_tokens(model, context)`, or `None` when the model's combined
/// ceiling is unknown (`context_window == 0`).
#[must_use]
fn available_output_room(model: &Model, context: &Context) -> Option<u64> {
    if model.context_window == 0 {
        return None;
    }
    Some(
        model
            .context_window
            .saturating_sub(budgeted_input_tokens(model, context)),
    )
}

/// The requested output budget clamped against the model's advertised
/// `maxTokens` ceiling (discussion #4104: a provider rejects a request
/// whose output budget exceeds the advertised ceiling outright) and its
/// combined input+output ceiling: a provider enforcing
/// `input + max_tokens <= contextWindow` rejects an unsatisfiable request
/// outright, so the facade shrinks the output budget to whatever room the
/// budgeted input leaves. Zero room means the input alone fills the
/// window — no budget can save the request, so it stays as sent for the
/// overflow recovery arm.
///
/// The TS facade never clamps; this is a deliberate Rust-side guard.
#[must_use]
pub fn clamped_request_max_tokens(model: &Model, context: &Context, requested: u64) -> u64 {
    let requested = crate::providers::simple_options::clamp_to_model_max_tokens(model, requested);
    let Some(available) = available_output_room(model, context) else {
        return requested; // combined ceiling unknown — leave the request alone
    };
    if requested > available && available > 0 {
        available
    } else {
        requested
    }
}

/// The combined `max_tokens` ceiling for budget-folding thinking providers
/// (Anthropic, Bedrock) against `context`: `model.max_tokens` clamped to
/// whatever room [`available_output_room`] leaves in `model.context_window`,
/// so adding `thinking_budget` on top of the base output budget never
/// overflows the context window.
///
/// When `model.context_window == 0` (combined ceiling unknown) or when the
/// estimated remaining room cannot hold even a minimum valid thinking request
/// (`available <= MIN_THINKING_TOKENS`), the ceiling stays at
/// `model.max_tokens` so the request reaches the provider's overflow recovery
/// arm instead of failing locally with a non-overflow error.
#[must_use]
pub(crate) fn thinking_max_tokens_ceiling(model: &Model, context: &Context) -> u64 {
    if model.max_tokens == 0 {
        return 0;
    }
    let Some(available) = available_output_room(model, context) else {
        return model.max_tokens;
    };
    if available > MIN_THINKING_TOKENS {
        model.max_tokens.min(available)
    } else {
        model.max_tokens
    }
}

/// Clamp the requested output budget against the model's combined
/// input+output ceiling (the facade guard over
/// [`clamped_request_max_tokens`]). Budget-folding thinking providers
/// (Anthropic, Bedrock) fold their thinking budget under
/// [`thinking_max_tokens_ceiling`], so the combined `max_tokens` also
/// respects the remaining context window.
fn clamp_output_budget(model: &Model, context: &Context, options: Option<&mut StreamOptions>) {
    let Some(options) = options else {
        return;
    };
    let Some(requested) = options
        .max_tokens
        .or_else(|| default_request_max_tokens(model))
    else {
        return; // no default budget to clamp
    };
    let sent = clamped_request_max_tokens(model, context, requested);
    if sent != requested {
        options.max_tokens = Some(sent);
    }
}

/// The session-identity header a session-scoped request declares to its inference endpoint.
///
/// The `OTel GenAI` semantics put conversation identity in the client's hands: the client declares
/// its real session id, and the gateway aggregates one session's calls into one trace instead of
/// fabricating a fallback id per request. The Prime Inference gateway keys its trace aggregation on
/// this header.
pub const SESSION_ID_HEADER: &str = "X-PI-Session-Id";

/// The header naming the immediate parent session of a spawned or auxiliary request. It matches the
/// `X-Parent-Session` header the session trace upload sends.
pub const PARENT_SESSION_HEADER: &str = "X-Parent-Session";

/// The header naming the root session of the tree a request belongs to.
pub const ROOT_SESSION_HEADER: &str = "X-Root-Session";

/// Declare the request's session identity and lineage on its caller headers. No session id means no
/// identity header (a session-less one-off probe stays bare rather than carrying a fabricated id);
/// parent and root ids are declared only when set. An explicit caller value wins, like every caller
/// header does over the provider's own.
fn declare_session_identity(options: Option<&mut StreamOptions>) {
    let Some(options) = options else {
        return;
    };
    let declared = [
        (
            SESSION_ID_HEADER,
            options
                .trace_session_id
                .clone()
                .or_else(|| options.session_id.clone()),
        ),
        (PARENT_SESSION_HEADER, options.parent_session_id.clone()),
        (ROOT_SESSION_HEADER, options.root_session_id.clone()),
    ];
    for (name, value) in declared {
        let Some(value) = value else {
            continue;
        };
        let headers = options
            .headers
            .get_or_insert_with(std::collections::HashMap::new);
        // Providers dedupe header names case-insensitively, so a caller entry in any casing is
        // the same header as the injected one: its value always wins instead of racing the
        // injected entry in the provider's header merging.
        if headers.keys().any(|key| key.eq_ignore_ascii_case(name)) {
            continue;
        }
        headers.insert(name.to_string(), value);
    }
}

/// Return `true` when any user or tool-result message in `context` carries an
/// image block.
#[must_use]
pub fn context_contains_images(context: &Context) -> bool {
    context.messages.iter().any(|message| match message {
        crate::types::Message::User(user) => match &user.content {
            UserMessageContent::Blocks(blocks) => blocks
                .iter()
                .any(|block| matches!(block, UserOrToolContent::Image(_))),
            UserMessageContent::Text(_) => false,
        },
        crate::types::Message::ToolResult(result) => result
            .content
            .iter()
            .any(|block| matches!(block, UserOrToolContent::Image(_))),
        crate::types::Message::Assistant(_) => false,
    })
}

/// Return `true` when `message` is an upstream 400/422 rejection indicating the
/// serving model does not accept image/multimodal input (for example when
/// catalog or `models.json` metadata advertises `image` input against a
/// text-only backend checkpoint).
fn text_indicates_text_only_model_rejection(raw: &str) -> bool {
    let lower = raw.to_ascii_lowercase();
    // Explicit model-capability rejection phrases across vLLM, SGLang, llama.cpp,
    // OpenAI, OpenRouter, LiteLLM, Anthropic, Google, and Prime Inference.
    // Deliberately excludes generic format/size/dimension/detail image errors
    // so real vision models are never downgraded to text-only.
    [
        "not a multimodal model",
        "does not support image",
        "does not support vision",
        "does not support multimodal",
        "image input is not supported",
        "image inputs are not supported",
        "images are not supported",
        "image_url is only supported by certain models",
        "image_url is not supported",
        "unsupported content type: image_url",
        "content type 'image_url' is not supported",
        r#"content type "image_url" is not supported"#,
        "multimodal input is not supported",
        "multimodal is not supported",
        "multimodal is not enabled",
        "multimodal is disabled",
        "vision is not supported",
        "vision input is not supported",
        "cannot read images",
        "cannot process images",
    ]
    .iter()
    .any(|phrase| lower.contains(phrase))
}

#[must_use]
pub fn is_unsupported_image_input_error(message: &AssistantMessage) -> bool {
    if message.stop_reason != StopReason::Error {
        return false;
    }
    let failure_diag = message.diagnostics.as_ref().and_then(|diagnostics| {
        diagnostics
            .iter()
            .find(|diagnostic| diagnostic.type_ == "provider_stream_failure")
    });
    let status = failure_diag
        .and_then(|diagnostic| diagnostic.details.as_ref())
        .and_then(|details| details.get("status"))
        .and_then(serde_json::Value::as_u64);
    if let Some(code) = status {
        if code != 400 && code != 422 {
            return false;
        }
    }
    // Check both the user-facing `error_message` AND the raw preserved error
    // inside `provider_stream_failure.error.message` (providers like Google
    // rewrite `error_message` into a generic rejection while preserving the
    // upstream body in the diagnostic).
    let raw_diag_message = failure_diag
        .and_then(|diagnostic| diagnostic.error.as_ref())
        .map(|err| err.message.as_str());
    message
        .error_message
        .as_deref()
        .is_some_and(text_indicates_text_only_model_rejection)
        || raw_diag_message.is_some_and(text_indicates_text_only_model_rejection)
}

fn model_without_image_input(model: &Model) -> Model {
    let mut downgraded = model.clone();
    downgraded
        .input
        .retain(|input| !matches!(input, ModelInput::Image));
    downgraded
}

fn context_without_images(context: &Context, text_only_model: &Model) -> Context {
    Context {
        system_prompt: context.system_prompt.clone(),
        messages: crate::providers::transform_messages::downgrade_unsupported_images(
            &context.messages,
            text_only_model,
        ),
        tools: context.tools.clone(),
    }
}

fn stream_with_image_fallback<F>(
    model: &Model,
    context: &Context,
    signal: Option<tokio_util::sync::CancellationToken>,
    on_image_downgrade: Option<Arc<dyn Fn() + Send + Sync>>,
    start: F,
) -> AssistantMessageEventStream
where
    F: Fn(&Model, &Context, bool) -> AssistantMessageEventStream + Send + 'static,
{
    if !model.supports_image_input() || !context_contains_images(context) {
        return start(model, context, false);
    }
    let primary = start(model, context, false);
    let text_only_model = model_without_image_input(model);
    let retry_context = context_without_images(context, &text_only_model);
    let (writer, reader) = AssistantMessageEventStream::new();
    tokio::spawn(async move {
        let mut primary = primary;
        match primary.next_event().await {
            Some(AssistantMessageEvent::Error { error, .. })
                if is_unsupported_image_input_error(&error)
                    && !signal
                        .as_ref()
                        .is_some_and(tokio_util::sync::CancellationToken::is_cancelled) =>
            {
                if let Some(hook) = on_image_downgrade {
                    hook();
                }
                let mut fallback = start(&text_only_model, &retry_context, true);
                while let Some(event) = fallback.next_event().await {
                    writer.push(event);
                }
                let settled = fallback.result().await;
                writer.end(Some(settled));
            }
            Some(first) => {
                writer.push(first);
                while let Some(event) = primary.next_event().await {
                    writer.push(event);
                }
                let settled = primary.result().await;
                writer.end(Some(settled));
            }
            None => {
                let settled = primary.result().await;
                writer.end(Some(settled));
            }
        }
    });
    reader
}

/// Start streaming a completion for `model` using provider-native options.
///
/// # Errors
///
/// Returns `Err` when no API provider is registered for `model.api`.
pub fn stream(
    model: &Model,
    context: &Context,
    options: Option<StreamOptions>,
) -> Result<AssistantMessageEventStream, ProviderError> {
    let provider = resolve_provider(&model.api)?;
    let signal = options.as_ref().and_then(|opt| opt.signal.clone());
    // Compute `clamp_output_budget` per attempt so a text-only fallback retry
    // is never shrunk by the primary attempt's 4,800-char/image estimate.
    Ok(stream_with_image_fallback(
        model,
        context,
        signal,
        None,
        move |m, ctx, _is_retry| {
            let mut attempt_options = options.clone();
            clamp_output_budget(m, ctx, attempt_options.as_mut());
            declare_session_identity(attempt_options.as_mut());
            provider.stream(m, ctx, attempt_options.as_ref())
        },
    ))
}

/// Await the final assistant message of a provider-native stream.
///
/// # Errors
///
/// Returns `Err` when no API provider is registered for `model.api`.
pub async fn complete(
    model: &Model,
    context: &Context,
    options: Option<StreamOptions>,
) -> Result<AssistantMessage, ProviderError> {
    let stream = stream(model, context, options)?;
    Ok(stream.result().await)
}

/// Start a streaming completion with unified reasoning options (`streamSimple`).
///
/// # Errors
///
/// Returns `Err` when no API provider is registered for `model.api`.
pub fn stream_simple(
    model: &Model,
    context: &Context,
    options: Option<SimpleStreamOptions>,
) -> Result<AssistantMessageEventStream, ProviderError> {
    stream_simple_with_image_downgrade_hook(model, context, options, None)
}

/// Like [`stream_simple`], invoking `on_image_downgrade` if the upstream
/// provider rejects image blocks with an unsupported-multimodal error and the
/// request falls back once to text-only placeholders.
///
/// # Errors
///
/// Returns `Err` when no API provider is registered for `model.api`.
pub fn stream_simple_with_image_downgrade_hook(
    model: &Model,
    context: &Context,
    options: Option<SimpleStreamOptions>,
    on_image_downgrade: Option<Arc<dyn Fn() + Send + Sync>>,
) -> Result<AssistantMessageEventStream, ProviderError> {
    let provider = resolve_provider(&model.api)?;
    let signal = options.as_ref().and_then(|opt| opt.base.signal.clone());
    // Materialize and clamp per attempt so the text-only fallback retry uses
    // the image-stripped context instead of inheriting the primary attempt's
    // image-inflated token clamp.
    Ok(stream_with_image_fallback(
        model,
        context,
        signal,
        on_image_downgrade,
        move |m, ctx, _is_retry| {
            let mut attempt_options = options.clone();
            let simple = attempt_options.get_or_insert_with(SimpleStreamOptions::default);
            clamp_output_budget(m, ctx, Some(&mut simple.base));
            declare_session_identity(Some(&mut simple.base));
            provider.stream_simple(m, ctx, attempt_options.as_ref())
        },
    ))
}

/// Await the final assistant message of a simple stream (`completeSimple`).
///
/// # Errors
///
/// Returns `Err` when no API provider is registered for `model.api`.
pub async fn complete_simple(
    model: &Model,
    context: &Context,
    options: Option<SimpleStreamOptions>,
) -> Result<AssistantMessage, ProviderError> {
    let stream = stream_simple(model, context, options)?;
    Ok(stream.result().await)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{
        AssistantContent, AssistantMessage, ImageContent, TextContent, ThinkingContent, ToolCall,
        ToolResultMessage, Usage, UserMessage, UserMessageContent, UserOrToolContent,
    };
    use serde_json::json;
    use serde_json::Map;

    fn test_model(context_window: u64, max_tokens: u64) -> Model {
        serde_json::from_value(json!({
            "id": "m", "name": "m", "api": "openai-completions", "provider": "p",
            "baseUrl": "http://localhost", "reasoning": false, "input": ["text"],
            "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
            "contextWindow": context_window, "maxTokens": max_tokens,
        }))
        .expect("test model")
    }

    fn text_context(chars: usize) -> Context {
        Context {
            system_prompt: None,
            messages: vec![crate::types::Message::User(UserMessage {
                content: UserMessageContent::Text("x".repeat(chars)),
                timestamp: 0,
                rest: Map::default(),
            })],
            tools: None,
        }
    }

    #[test]
    fn video_budget_leaves_room_for_the_measured_longest_clip() {
        let model = test_model(64_000, 32_000);
        for role in ["user", "toolResult"] {
            let mut context = text_context(80_000); // 20K text tokens
            context.messages.push(
                serde_json::from_value(json!({
                    "role": role, "toolCallId": "c", "toolName": "python_repl", "isError": false,
                    "content": [{"type": "video", "data": "AAAA", "mimeType": "video/mp4"}],
                    "timestamp": 0,
                }))
                .expect("video message"),
            );
            let mut options = StreamOptions {
                max_tokens: Some(32_000),
                ..Default::default()
            };
            clamp_output_budget(&model, &context, Some(&mut options));
            // The old 4,800-token estimate left 32K output tokens, which cannot fit even the
            // measured 12.3K-token clip. The fixed budget reserves more than that workload.
            let output = options.max_tokens.expect("output budget");
            assert!(
                output > 0 && output <= 64_000 - 20_000 - 12_300,
                "{role}: {output}"
            );
        }
    }

    #[test]
    fn thinking_max_tokens_ceiling_clamps_to_available_room_and_keeps_overflow_arm() {
        let context = text_context(20_000); // ~5_000 estimated input tokens
                                            // Room exceeds MIN_THINKING_TOKENS and is tighter than max_tokens -> clamps to room.
        assert_eq!(
            thinking_max_tokens_ceiling(&test_model(10_000, 65_536), &context),
            5_000
        );
        // Room exceeds max_tokens -> keeps max_tokens.
        assert_eq!(
            thinking_max_tokens_ceiling(&test_model(100_000, 16_384), &context),
            16_384
        );
        // Room <= MIN_THINKING_TOKENS -> stays at max_tokens so overflow recovery runs.
        assert_eq!(
            thinking_max_tokens_ceiling(&test_model(5_500, 65_536), &context),
            65_536
        );
        // Unknown combined ceiling or zero max_tokens -> stays at model.max_tokens.
        assert_eq!(
            thinking_max_tokens_ceiling(&test_model(0, 65_536), &context),
            65_536
        );
        assert_eq!(
            thinking_max_tokens_ceiling(&test_model(10_000, 0), &context),
            0
        );
    }

    #[test]
    fn clamp_takes_whatever_room_exists() {
        // (context window, model max output, prompt chars, requested budget, sent budget).
        for (window, max_output, chars, requested, sent) in [
            // A sub-floor budget still fits: the clamp honors exactly the room the estimate
            // leaves (750 estimated input tokens, 250 room).
            (1_000, 40_000, 3_000, Some(400), Some(250)),
            // The input estimate fills the window: no budget can save the request, so it stays as
            // sent for the overflow recovery arm.
            (1_000, 40_000, 4_400, Some(400), Some(400)),
            // No explicit budget: the default min(model.maxTokens, 32000) clamps to the room.
            (1_000, 40_000, 3_600, None, Some(100)),
            // Satisfiable requests pass through; a default that fits never materializes.
            (1_000, 40_000, 3_000, Some(200), Some(200)),
            (100_000, 4_096, 3_000, None, None),
            // An unknown window, or a model declaring no max output, leaves the request alone.
            (0, 40_000, 9_000, Some(400), Some(400)),
            (1_000, 0, 4_200, None, None),
        ] {
            let mut options = StreamOptions {
                max_tokens: requested,
                ..Default::default()
            };
            clamp_output_budget(
                &test_model(window, max_output),
                &text_context(chars),
                Some(&mut options),
            );
            assert_eq!(options.max_tokens, sent, "{window} {max_output} {chars}");
        }

        // Tool schemas eat the output room: the budget clamps to exactly what is left.
        let mut context = text_context(3_000);
        let tool: crate::types::Tool = serde_json::from_value(json!({
            "name": "lookup",
            "description": "x".repeat(400),
            "parameters": {"type": "object"}
        }))
        .expect("tool parses");
        let serialized = serde_json::to_string(&tool).expect("tool serializes");
        context.tools = Some(vec![tool]);
        let mut options = StreamOptions {
            max_tokens: Some(250),
            ..Default::default()
        };
        clamp_output_budget(&test_model(1_000, 40_000), &context, Some(&mut options));
        let room =
            1_000u64.saturating_sub((3_000 + 48 + serialized.chars().count() as u64).div_ceil(4));
        assert_eq!(options.max_tokens, Some(room));
        assert!(room > 0 && room < 250);
    }

    #[test]
    fn excessive_budgets_clamp_to_the_advertised_max_tokens() {
        // (model max output, requested budget, sent budget); the window
        // leaves room for every row, so the advertised ceiling is the only
        // clamp under test.
        for (max_output, requested, sent) in [
            // Discussion #4104: a DeepSeek-style 8 192 output ceiling
            // lowers an excessive request budget instead of letting it
            // fail provider validation with a HarnessError.
            (8_192, 32_000, Some(8_192)),
            // A request below the ceiling is never raised to it.
            (8_192, 4_096, Some(4_096)),
            // A ceiling above the request changes nothing.
            (65_536, 32_000, Some(32_000)),
            // A model declaring no max output leaves the request alone.
            (0, 32_000, Some(32_000)),
        ] {
            let mut options = StreamOptions {
                max_tokens: Some(requested),
                ..Default::default()
            };
            clamp_output_budget(
                &test_model(200_000, max_output),
                &text_context(100),
                Some(&mut options),
            );
            assert_eq!(options.max_tokens, sent, "{max_output} {requested}");
        }
    }

    /// The facade is the seam every model request crosses, so the session identity rides it as a
    /// caller header: a session-scoped call declares `X-PI-Session-Id`, an explicit caller value
    /// wins, and a session-less call fabricates nothing.
    #[tokio::test]
    async fn session_scoped_calls_declare_their_session_identity_header() {
        type Headers = Option<std::collections::HashMap<String, String>>;
        let received: std::sync::Arc<std::sync::Mutex<Vec<Headers>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured = received.clone();
        let factory =
            crate::faux::FauxResponseStep::Factory(std::sync::Arc::new(move |_, options, _, _| {
                captured
                    .lock()
                    .unwrap()
                    .push(options.and_then(|options| options.headers.clone()));
                Ok(crate::faux::faux_assistant_text_message(
                    "ok",
                    crate::faux::FauxAssistantMessageOptions::default(),
                ))
            }));
        let registration =
            crate::faux::register_faux_provider(crate::faux::RegisterFauxProviderOptions {
                api: Some("session-identity-test".to_string()),
                ..Default::default()
            });
        registration.set_responses((0..5).map(|_| factory.clone()).collect());
        let model = registration.get_model();
        let context = Context::default();
        let header = |name: &str, value: &str| {
            std::collections::HashMap::from([(name.to_string(), value.to_string())])
        };

        // A session-scoped call carries the session id the harness persists.
        complete_simple(
            &model,
            &context,
            Some(crate::types::SimpleStreamOptions::from_base(
                crate::types::StreamOptions {
                    session_id: Some("session-1".into()),
                    ..Default::default()
                },
            )),
        )
        .await
        .expect("stream settles");
        // An explicit caller header keeps its own value, whatever casing it carries: providers
        // dedupe header names case-insensitively, so a differently-cased entry must never race
        // the injected one.
        for (name, value) in [
            ("X-PI-Session-Id", "explicit"),
            ("x-pi-session-id", "explicit-lower"),
            ("X-Pi-Session-Id", "explicit-mixed"),
        ] {
            complete_simple(
                &model,
                &context,
                Some(crate::types::SimpleStreamOptions::from_base(
                    crate::types::StreamOptions {
                        session_id: Some("session-1".into()),
                        headers: Some(header(name, value)),
                        ..Default::default()
                    },
                )),
            )
            .await
            .expect("stream settles");
        }
        // A session-less call adds no header.
        complete_simple(
            &model,
            &context,
            Some(crate::types::SimpleStreamOptions::from_base(
                crate::types::StreamOptions::default(),
            )),
        )
        .await
        .expect("stream settles");

        let mut received = received.lock().unwrap();
        assert_eq!(received.pop().flatten(), None);
        assert_eq!(
            received.pop().flatten(),
            Some(header("X-Pi-Session-Id", "explicit-mixed"))
        );
        assert_eq!(
            received.pop().flatten(),
            Some(header("x-pi-session-id", "explicit-lower"))
        );
        assert_eq!(
            received.pop().flatten(),
            Some(header("X-PI-Session-Id", "explicit"))
        );
        assert_eq!(
            received.pop().flatten(),
            Some(header("X-PI-Session-Id", "session-1"))
        );
        registration.unregister();
    }

    /// Lineage rides the same seam as the session identity: a request that names its parent and
    /// root declares `X-Parent-Session` and `X-Root-Session`, a trace identity replaces the
    /// conversation's `X-PI-Session-Id` without touching `session_id`, and an explicit caller
    /// header wins in any casing.
    #[tokio::test]
    async fn lineage_calls_declare_parent_root_and_trace_identity_headers() {
        type Headers = Option<std::collections::HashMap<String, String>>;
        let received: std::sync::Arc<std::sync::Mutex<Vec<Headers>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured = received.clone();
        let factory =
            crate::faux::FauxResponseStep::Factory(std::sync::Arc::new(move |_, options, _, _| {
                captured
                    .lock()
                    .unwrap()
                    .push(options.and_then(|options| options.headers.clone()));
                Ok(crate::faux::faux_assistant_text_message(
                    "ok",
                    crate::faux::FauxAssistantMessageOptions::default(),
                ))
            }));
        let registration =
            crate::faux::register_faux_provider(crate::faux::RegisterFauxProviderOptions {
                api: Some("session-lineage-test".to_string()),
                ..Default::default()
            });
        registration.set_responses((0..3).map(|_| factory.clone()).collect());
        let model = registration.get_model();
        let context = Context::default();
        let headers = |pairs: &[(&str, &str)]| {
            pairs
                .iter()
                .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
                .collect::<std::collections::HashMap<_, _>>()
        };

        // A child declares its own id, its immediate parent, and the root.
        complete_simple(
            &model,
            &context,
            Some(crate::types::SimpleStreamOptions::from_base(
                crate::types::StreamOptions {
                    session_id: Some("child".into()),
                    parent_session_id: Some("parent".into()),
                    root_session_id: Some("root".into()),
                    ..Default::default()
                },
            )),
        )
        .await
        .expect("stream settles");
        // An auxiliary call keeps its conversation as `session_id` but traces under its own id.
        complete_simple(
            &model,
            &context,
            Some(crate::types::SimpleStreamOptions::from_base(
                crate::types::StreamOptions {
                    session_id: Some("conversation".into()),
                    trace_session_id: Some("conversation:aux:summary".into()),
                    parent_session_id: Some("conversation".into()),
                    ..Default::default()
                },
            )),
        )
        .await
        .expect("stream settles");
        // Explicit caller headers win over the declared lineage, whatever casing they carry.
        complete_simple(
            &model,
            &context,
            Some(crate::types::SimpleStreamOptions::from_base(
                crate::types::StreamOptions {
                    session_id: Some("child".into()),
                    parent_session_id: Some("parent".into()),
                    root_session_id: Some("root".into()),
                    headers: Some(headers(&[
                        ("x-parent-session", "explicit-parent"),
                        ("X-ROOT-SESSION", "explicit-root"),
                    ])),
                    ..Default::default()
                },
            )),
        )
        .await
        .expect("stream settles");

        let mut received = received.lock().unwrap();
        assert_eq!(
            received.pop().flatten(),
            Some(headers(&[
                ("X-PI-Session-Id", "child"),
                ("x-parent-session", "explicit-parent"),
                ("X-ROOT-SESSION", "explicit-root"),
            ]))
        );
        assert_eq!(
            received.pop().flatten(),
            Some(headers(&[
                ("X-PI-Session-Id", "conversation:aux:summary"),
                ("X-Parent-Session", "conversation"),
            ]))
        );
        assert_eq!(
            received.pop().flatten(),
            Some(headers(&[
                ("X-PI-Session-Id", "child"),
                ("X-Parent-Session", "parent"),
                ("X-Root-Session", "root"),
            ]))
        );
        registration.unregister();
    }

    #[test]
    fn estimator_counts_text_thinking_tool_calls_and_images() {
        let context = Context {
            system_prompt: Some("1234".to_string()), // 1 token
            messages: vec![
                crate::types::Message::User(UserMessage {
                    content: UserMessageContent::Blocks(vec![
                        UserOrToolContent::Text(TextContent {
                            text: "12345678".to_string(), // 2 tokens
                            text_signature: None,
                            rest: Map::default(),
                        }),
                        UserOrToolContent::Image(ImageContent {
                            data: "QQ==".to_string(),
                            mime_type: "image/png".to_string(),
                            rest: Map::default(),
                        }), // 1,200 tokens
                    ]),
                    timestamp: 0,
                    rest: Map::default(),
                }),
                crate::types::Message::Assistant(AssistantMessage {
                    content: vec![
                        AssistantContent::Thinking(ThinkingContent {
                            thinking: "12345678".to_string(), // 2 tokens
                            thinking_signature: None,
                            redacted: None,
                            rest: Map::default(),
                        }),
                        AssistantContent::ToolCall(ToolCall {
                            id: "c".to_string(),
                            name: "bash".to_string(), // 5 chars
                            arguments: json!({"code": "ls"}).as_object().cloned().unwrap(),
                            // 12 chars
                            thought_signature: None,
                            rest: Map::default(),
                        }),
                    ],
                    api: "openai-completions".into(),
                    provider: "p".into(),
                    model: "m".into(),
                    response_model: None,
                    response_id: None,
                    diagnostics: None,
                    usage: Usage::default(),
                    stop_reason: crate::types::StopReason::Stop,
                    stop_reason_raw: None,
                    error_message: None,
                    timestamp: 0,
                    rest: Map::default(),
                }),
                crate::types::Message::ToolResult(ToolResultMessage {
                    tool_call_id: "c".to_string(),
                    tool_name: "bash".to_string(),
                    content: vec![UserOrToolContent::Text(TextContent {
                        text: "12345678".to_string(), // 2 tokens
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
        // 1 (system) + 2 + 1_200 + 2 + ceil((5 + 12) / 4) = 5 + 1_200 + 2
        assert_eq!(estimated_input_tokens(&context), 1 + 2 + 1_200 + 2 + 5 + 2);
    }

    fn settled_assistant(
        model: &Model,
        total_tokens: u64,
        stop_reason: crate::types::StopReason,
        timestamp: u64,
    ) -> crate::types::Message {
        crate::types::Message::Assistant(crate::types::AssistantMessage {
            content: vec![crate::types::AssistantContent::Text(
                crate::types::TextContent {
                    text: "ack".into(),
                    text_signature: None,
                    rest: serde_json::Map::new(),
                },
            )],
            api: model.api.clone(),
            provider: model.provider.clone(),
            model: model.id.clone(),
            response_model: None,
            response_id: None,
            diagnostics: None,
            usage: crate::types::Usage {
                input: total_tokens.saturating_sub(1),
                output: u64::from(total_tokens > 0),
                cache_read: 0,
                cache_write: 0,
                total_tokens,
                cost: crate::types::UsageCost::default(),
            },
            stop_reason,
            stop_reason_raw: None,
            error_message: None,
            timestamp,
            rest: serde_json::Map::new(),
        })
    }

    fn clamped_for_test(model: &Model, context: &Context, requested: u64) -> u64 {
        let mut opts = StreamOptions {
            max_tokens: Some(requested),
            ..Default::default()
        };
        clamp_output_budget(model, context, Some(&mut opts));
        opts.max_tokens.unwrap_or(requested)
    }

    #[test]
    fn continuation_budgets_from_provider_usage_plus_unsent_delta() {
        // Discussion #4103 repro: 65,536-token window, 4,096 max output.
        // Turn 1 sends 256,936 ASCII 'a' chars (~64,234 char-estimated tokens),
        // leaving room for ~1,302 before tool/system overhead or ~104 with overhead.
        // The provider reports 40,001 actual tokens. On Turn 2 ("ack once more"),
        // budgeting from provider usage + unsent delta (40,001 + 4 = 40,005) leaves
        // 25,531 tokens of headroom, so the full 4,096 output budget survives.
        let model = test_model(65_536, 4_096);
        let turn1 = Context {
            system_prompt: Some("Reply with ack.".into()),
            messages: vec![crate::types::Message::User(crate::types::UserMessage {
                content: crate::types::UserMessageContent::Text("a".repeat(256_936)),
                timestamp: 1,
                rest: serde_json::Map::new(),
            })],
            tools: None,
        };
        assert_eq!(clamped_for_test(&model, &turn1, 4_096), 1_298);

        let mut turn2 = turn1;
        turn2.messages.push(settled_assistant(
            &model,
            40_001,
            crate::types::StopReason::Stop,
            2,
        ));
        turn2
            .messages
            .push(crate::types::Message::User(crate::types::UserMessage {
                content: crate::types::UserMessageContent::Text("ack once more".into()),
                timestamp: 3,
                rest: serde_json::Map::new(),
            }));
        assert_eq!(budgeted_input_tokens(&model, &turn2), 40_005);
        assert_eq!(clamped_for_test(&model, &turn2, 4_096), 4_096);

        // A large unsent delta after the usage anchor still clamps accurately.
        let mut turn2_heavy = turn2.clone();
        turn2_heavy
            .messages
            .push(crate::types::Message::User(crate::types::UserMessage {
                content: crate::types::UserMessageContent::Text("b".repeat(100_000)),
                timestamp: 4,
                rest: serde_json::Map::new(),
            }));
        assert_eq!(budgeted_input_tokens(&model, &turn2_heavy), 65_005);
        assert_eq!(clamped_for_test(&model, &turn2_heavy, 4_096), 531);
    }

    #[test]
    fn continuation_anchor_ignores_error_aborted_model_change_and_pre_compaction_usage() {
        let model = test_model(65_536, 4_096);
        let base_user = crate::types::Message::User(crate::types::UserMessage {
            content: crate::types::UserMessageContent::Text("a".repeat(256_936)),
            timestamp: 10,
            rest: serde_json::Map::new(),
        });
        let follow_up = crate::types::Message::User(crate::types::UserMessage {
            content: crate::types::UserMessageContent::Text("next".into()),
            timestamp: 30,
            rest: serde_json::Map::new(),
        });

        // Error and aborted replies are never valid usage anchors.
        for stop_reason in [
            crate::types::StopReason::Error,
            crate::types::StopReason::Aborted,
        ] {
            let ctx = Context {
                system_prompt: None,
                messages: vec![
                    base_user.clone(),
                    settled_assistant(&model, 40_001, stop_reason, 20),
                    follow_up.clone(),
                ],
                tools: None,
            };
            assert_eq!(
                budgeted_input_tokens(&model, &ctx),
                estimated_input_tokens(&ctx)
            );
        }

        // Usage from a different model/provider is never reused across tokenizers.
        let mut other_model = model.clone();
        other_model.id = "other-model".into();
        let ctx_other = Context {
            system_prompt: None,
            messages: vec![
                base_user,
                settled_assistant(&other_model, 40_001, crate::types::StopReason::Stop, 20),
                follow_up,
            ],
            tools: None,
        };
        assert_eq!(
            budgeted_input_tokens(&model, &ctx_other),
            estimated_input_tokens(&ctx_other)
        );

        // Pre-compaction assistant usage whose timestamp predates an earlier
        // CompactionSummary user message is ignored so post-compaction headroom
        // is not artificially shrunk by stale pre-compaction usage.
        let compaction_summary = crate::types::Message::User(crate::types::UserMessage {
            content: crate::types::UserMessageContent::Text("summary".into()),
            timestamp: 100,
            rest: serde_json::Map::new(),
        });
        let pre_compaction_assistant =
            settled_assistant(&model, 64_500, crate::types::StopReason::Stop, 20);
        let ctx_compacted = Context {
            system_prompt: None,
            messages: vec![
                compaction_summary,
                pre_compaction_assistant,
                crate::types::Message::User(crate::types::UserMessage {
                    content: crate::types::UserMessageContent::Text("continue".into()),
                    timestamp: 101,
                    rest: serde_json::Map::new(),
                }),
            ],
            tools: None,
        };
        assert_eq!(
            budgeted_input_tokens(&model, &ctx_compacted),
            estimated_input_tokens(&ctx_compacted)
        );
        assert_eq!(clamped_for_test(&model, &ctx_compacted, 4_096), 4_096);
    }

    fn error_assistant_with_status(
        status: Option<u64>,
        error_message: &str,
        raw_diag_error: Option<&str>,
    ) -> AssistantMessage {
        let diagnostics = status.map(|code| {
            let mut diag = json!({
                "type": "provider_stream_failure",
                "message": error_message,
                "timestamp": 0,
                "details": { "status": code, "kind": "http_error" }
            });
            if let Some(raw) = raw_diag_error {
                diag["error"] = json!({ "name": "Error", "message": raw });
            }
            vec![serde_json::from_value(diag).expect("diagnostic")]
        });
        AssistantMessage {
            content: Vec::new(),
            api: "openai-completions".to_string(),
            provider: "prime-inference".to_string(),
            model: "INTELLECT-4-RL-v2-860-bf16".to_string(),
            response_model: None,
            response_id: None,
            diagnostics,
            usage: Usage::default(),
            stop_reason: StopReason::Error,
            stop_reason_raw: None,
            error_message: Some(error_message.to_string()),
            timestamp: 0,
            rest: Map::default(),
        }
    }

    fn vision_loopback_model(
        addr: std::net::SocketAddr,
        context_window: u64,
        max_tokens: u64,
    ) -> Model {
        serde_json::from_value(json!({
            "id": "INTELLECT-4-RL-v2-860-bf16",
            "name": "INTELLECT 4",
            "api": "openai-completions",
            "provider": "prime-inference",
            "baseUrl": format!("http://{addr}/v1"),
            "reasoning": false,
            "input": ["text", "image"],
            "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
            "contextWindow": context_window,
            "maxTokens": max_tokens,
        }))
        .expect("vision-claiming model")
    }

    fn tool_result_image_context() -> Context {
        Context {
            system_prompt: None,
            messages: vec![
                crate::types::Message::User(UserMessage {
                    content: UserMessageContent::Text("inspect the rendered gcode".to_string()),
                    timestamp: 1,
                    rest: Map::default(),
                }),
                crate::types::Message::Assistant(AssistantMessage {
                    content: vec![AssistantContent::ToolCall(ToolCall {
                        id: "call_1".to_string(),
                        name: "python_repl".to_string(),
                        arguments: Map::default(),
                        thought_signature: None,
                        rest: Map::default(),
                    })],
                    api: "openai-completions".to_string(),
                    provider: "prime-inference".to_string(),
                    model: "INTELLECT-4-RL-v2-860-bf16".to_string(),
                    response_model: None,
                    response_id: None,
                    diagnostics: None,
                    usage: Usage::default(),
                    stop_reason: StopReason::ToolUse,
                    stop_reason_raw: None,
                    error_message: None,
                    timestamp: 2,
                    rest: Map::default(),
                }),
                crate::types::Message::ToolResult(ToolResultMessage {
                    tool_call_id: "call_1".to_string(),
                    tool_name: "python_repl".to_string(),
                    content: vec![
                        UserOrToolContent::Text(TextContent {
                            text: "Loaded 1 image".to_string(),
                            text_signature: None,
                            rest: Map::default(),
                        }),
                        UserOrToolContent::Image(ImageContent {
                            data: "iVBORw0KGgo=".to_string(),
                            mime_type: "image/png".to_string(),
                            rest: Map::default(),
                        }),
                    ],
                    details: None,
                    is_error: false,
                    timestamp: 3,
                    rest: Map::default(),
                }),
            ],
            tools: None,
        }
    }

    #[test]
    fn unsupported_image_input_classifier_matches_multimodal_rejections_only() {
        for msg in [
            "400 INTELLECT-4-RL-v2-860-bf16 is not a multimodal model",
            "Bad Request: This model does not support image input.",
            "Invalid content type. image_url is only supported by certain models.",
            "Vision is not supported by this checkpoint",
            "Cannot read images on a text-only deployment",
            "Cannot process images for this model",
        ] {
            assert!(
                is_unsupported_image_input_error(&error_assistant_with_status(
                    Some(400),
                    msg,
                    None
                )),
                "expected match for: {msg}"
            );
        }
        // Rewritten error_message (e.g. Google) still matches via preserved
        // `provider_stream_failure.error.message`.
        assert!(is_unsupported_image_input_error(
            &error_assistant_with_status(
                Some(400),
                "Request rejected by provider",
                Some("400 INVALID_ARGUMENT: model does not support image input"),
            )
        ));
        // Format/size/dimension/detail image errors on real vision models must
        // NEVER trigger model-level downgrade.
        for non_match in [
            "maximum context length exceeded",
            "unsupported image format: image/bmp",
            "image dimensions are not supported (max 8192px)",
            "unsupported image detail parameter: ultra",
            "image_url scheme ftp is not supported",
            "image size exceeds 20MB limit",
        ] {
            assert!(
                !is_unsupported_image_input_error(&error_assistant_with_status(
                    Some(400),
                    non_match,
                    None
                )),
                "must NOT downgrade vision model on: {non_match}"
            );
        }
        assert!(!is_unsupported_image_input_error(
            &error_assistant_with_status(Some(500), "not a multimodal model", None)
        ));
        assert!(!is_unsupported_image_input_error(
            &error_assistant_with_status(Some(429), "does not support image input", None)
        ));
    }

    async fn read_http_request_body(stream: &mut tokio::net::TcpStream) -> String {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
        let mut reader = BufReader::new(stream);
        let mut content_length = 0usize;
        loop {
            let mut line = String::new();
            let n = reader.read_line(&mut line).await.expect("read header line");
            if n == 0 || line == "\r\n" || line == "\n" {
                break;
            }
            if let Some((k, v)) = line.split_once(':') {
                if k.eq_ignore_ascii_case("content-length") {
                    content_length = v.trim().parse().unwrap_or(0);
                }
            }
        }
        let mut body = vec![0u8; content_length];
        reader.read_exact(&mut body).await.expect("read body");
        String::from_utf8_lossy(&body).to_string()
    }

    fn ok_sse_response(text: &str) -> String {
        let sse = format!(
            concat!(
                r#"data: {{"id":"chatcmpl-1","object":"chat.completion.chunk","created":1,"model":"INTELLECT-4-RL-v2-860-bf16","choices":[{{"index":0,"delta":{{"role":"assistant","content":"{text}"}},"finish_reason":null}}]}}"#,
                "\n\n",
                r#"data: {{"id":"chatcmpl-1","object":"chat.completion.chunk","created":1,"model":"INTELLECT-4-RL-v2-860-bf16","choices":[{{"index":0,"delta":{{}},"finish_reason":"stop"}}]}}"#,
                "\n\n",
                "data: [DONE]\n\n"
            ),
            text = text
        );
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
            sse.len()
        )
    }

    #[tokio::test]
    async fn stream_simple_recovers_from_multimodal_400_by_retrying_without_images() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::AsyncWriteExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let request_count = Arc::new(AtomicUsize::new(0));
        let seen_bodies: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();

        let server_count = Arc::clone(&request_count);
        let server_bodies = Arc::clone(&seen_bodies);
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut socket, _) = listener.accept().await.expect("accept");
                let body = read_http_request_body(&mut socket).await;
                let idx = server_count.fetch_add(1, Ordering::SeqCst);
                server_bodies.lock().unwrap().push(body);
                if idx == 0 {
                    let err_body = r#"{"error":{"message":"INTELLECT-4-RL-v2-860-bf16 is not a multimodal model"}}"#;
                    let resp = format!(
                        "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{err_body}",
                        err_body.len()
                    );
                    socket.write_all(resp.as_bytes()).await.expect("write 400");
                } else {
                    let resp = ok_sse_response("recovered without image");
                    socket.write_all(resp.as_bytes()).await.expect("write 200");
                }
            }
        });

        // Tight 2,000-token window with 1,500 max_tokens: primary request with
        // 1 image (1,200 estimated tokens) gets clamped below 1,500, while the
        // text-only fallback recomputes on the image-stripped context and keeps
        // the full 1,500 max_tokens!
        let model = vision_loopback_model(addr, 2_000, 1_500);
        let context = tool_result_image_context();

        let downgraded = Arc::new(AtomicUsize::new(0));
        let hook_count = Arc::clone(&downgraded);
        let mut opts = SimpleStreamOptions::default();
        opts.base.api_key = Some("sk-test".to_string());
        opts.base.max_tokens = Some(1_500);
        let stream = stream_simple_with_image_downgrade_hook(
            &model,
            &context,
            Some(opts),
            Some(Arc::new(move || {
                hook_count.fetch_add(1, Ordering::SeqCst);
            })),
        )
        .expect("stream start");
        let settled = stream.result().await;
        server.await.expect("server done");

        assert_eq!(settled.stop_reason, StopReason::Stop, "{settled:?}");
        let reply_text: String = settled
            .content
            .iter()
            .filter_map(|b| match b {
                AssistantContent::Text(t) => Some(t.text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(reply_text, "recovered without image");
        assert_eq!(request_count.load(Ordering::SeqCst), 2);
        assert_eq!(downgraded.load(Ordering::SeqCst), 1);

        let bodies = seen_bodies.lock().unwrap();
        let req0: serde_json::Value = serde_json::from_str(&bodies[0]).expect("req0 json");
        let req1: serde_json::Value = serde_json::from_str(&bodies[1]).expect("req1 json");
        assert!(
            bodies[0].contains("image_url"),
            "first request sent image: {}",
            bodies[0]
        );
        assert!(
            req0["max_tokens"].as_u64().unwrap_or(0) < 1_500,
            "primary request with image was clamped: {req0}"
        );
        assert!(
            !bodies[1].contains("image_url"),
            "fallback request must strip image_url: {}",
            bodies[1]
        );
        assert_eq!(
            req1["max_tokens"].as_u64(),
            Some(1_500),
            "text-only retry must recompute full text-only max_tokens without image inflation: {req1}"
        );
        assert!(
            bodies[1].contains("(tool image omitted: model does not support images)"),
            "fallback request must carry tool image placeholder: {}",
            bodies[1]
        );
    }

    #[tokio::test]
    async fn stream_simple_does_not_retry_unrelated_400_when_images_are_present() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::AsyncWriteExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let request_count = Arc::new(AtomicUsize::new(0));
        let server_count = Arc::clone(&request_count);
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let _ = read_http_request_body(&mut socket).await;
            server_count.fetch_add(1, Ordering::SeqCst);
            let err_body = r#"{"error":{"message":"invalid JSON schema in tool definition"}}"#;
            let resp = format!(
                "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{err_body}",
                err_body.len()
            );
            socket.write_all(resp.as_bytes()).await.expect("write 400");
        });

        let model = vision_loopback_model(addr, 128_000, 4_096);
        let context = Context {
            system_prompt: None,
            messages: vec![crate::types::Message::User(UserMessage {
                content: UserMessageContent::Blocks(vec![UserOrToolContent::Image(ImageContent {
                    data: "iVBORw0KGgo=".to_string(),
                    mime_type: "image/png".to_string(),
                    rest: Map::default(),
                })]),
                timestamp: 1,
                rest: Map::default(),
            })],
            tools: None,
        };

        let mut opts = SimpleStreamOptions::default();
        opts.base.api_key = Some("sk-test".to_string());
        let stream = stream_simple(&model, &context, Some(opts)).expect("stream start");
        let settled = stream.result().await;
        server.await.expect("server done");

        assert_eq!(settled.stop_reason, StopReason::Error);
        assert_eq!(request_count.load(Ordering::SeqCst), 1);
    }
}
