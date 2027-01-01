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
const SESSION_ID_HEADER: &str = "X-PI-Session-Id";

/// Declare the request's session identity on its caller headers. No session id means no header (a
/// session-less one-off probe stays bare rather than carrying a fabricated id); an explicit caller
/// value wins, like every caller header does over the provider's own.
fn declare_session_identity(options: Option<&mut StreamOptions>) {
    let Some(options) = options else {
        return;
    };
    let Some(session_id) = options.session_id.clone() else {
        return;
    };
    let headers = options
        .headers
        .get_or_insert_with(std::collections::HashMap::new);
    // Providers dedupe header names case-insensitively, so a caller entry in any casing is the
    // same header as the injected one: its value always wins instead of racing the injected
    // entry in the provider's header merging.
    if headers
        .keys()
        .any(|key| key.eq_ignore_ascii_case(SESSION_ID_HEADER))
    {
        return;
    }
    headers.insert(SESSION_ID_HEADER.to_string(), session_id);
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
mod tests;
