//! `OpenAI` Responses API message and tool conversion: reasoning item replay via thinkingSignature,
//! text signatures, foreign tool-call id normalization. The stream event processor lives in
//! [`crate::providers::openai_responses_stream`].

use serde_json::{json, Map, Value};

use crate::providers::transform_messages::transform_messages_with_normalizer;
use crate::types::{
    AssistantContent, AssistantMessage, Context, Model, ModelExt, TextSignaturePhase, Tool,
};
use crate::utils_inner::hash::short_hash;
use crate::utils_inner::sanitize_unicode::sanitize_surrogates;

pub use crate::providers::openai_responses_hooks::ReasoningSummary;
pub use crate::providers::openai_responses_stream::{
    apply_service_tier_pricing, ResponsesStreamHooks, ResponsesStreamProcessor,
};

pub(crate) fn join_responses_message_parts(parts: &[Value]) -> String {
    parts
        .iter()
        .map(|part| match part.get("type").and_then(Value::as_str) {
            Some("output_text") => part.get("text").and_then(Value::as_str).unwrap_or(""),
            Some("refusal") => part.get("refusal").and_then(Value::as_str).unwrap_or(""),
            _ => part
                .get("text")
                .or_else(|| part.get("refusal"))
                .and_then(Value::as_str)
                .unwrap_or(""),
        })
        .collect()
}

fn is_default_single_plain_output_text(parts: &[Value]) -> bool {
    let [part] = parts else {
        return false;
    };
    let Some(obj) = part.as_object() else {
        return false;
    };
    if obj.get("type").and_then(Value::as_str) != Some("output_text") {
        return false;
    }
    obj.iter().all(|(key, value)| match key.as_str() {
        "type" | "text" => true,
        "annotations" | "logprobs" => value.as_array().is_some_and(Vec::is_empty),
        _ => false,
    })
}

pub(crate) fn encode_text_signature_v1(
    id: &str,
    phase: Option<TextSignaturePhase>,
    status: Option<&str>,
    content: Option<&[Value]>,
) -> String {
    let mut payload = Map::new();
    payload.insert("v".into(), json!(1));
    payload.insert("id".into(), json!(id));
    if let Some(phase) = phase {
        payload.insert("phase".into(), json!(phase));
    }
    if let Some(status) = status.filter(|status| !status.is_empty() && *status != "completed") {
        payload.insert("status".into(), json!(status));
    }
    if let Some(parts) =
        content.filter(|parts| !parts.is_empty() && !is_default_single_plain_output_text(parts))
    {
        payload.insert("content".into(), Value::Array(parts.to_vec()));
    }
    Value::Object(payload).to_string()
}

#[derive(Clone, Debug, PartialEq)]
pub struct ParsedTextSignature {
    pub id: String,
    pub phase: Option<TextSignaturePhase>,
    pub status: Option<String>,
    pub content: Option<Vec<Value>>,
}

fn parse_text_signature(signature: Option<&str>) -> Option<ParsedTextSignature> {
    let signature = signature?;
    if signature.starts_with('{') {
        if let Ok(parsed) = serde_json::from_str::<Value>(signature) {
            if parsed.get("v") == Some(&json!(1)) {
                if let Some(id) = parsed.get("id").and_then(|value| value.as_str()) {
                    let phase = match parsed.get("phase").and_then(|value| value.as_str()) {
                        Some("commentary") => Some(TextSignaturePhase::Commentary),
                        Some("final_answer") => Some(TextSignaturePhase::FinalAnswer),
                        _ => None,
                    };
                    let status = parsed
                        .get("status")
                        .and_then(Value::as_str)
                        .filter(|status| !status.is_empty())
                        .map(str::to_string);
                    let content = parsed
                        .get("content")
                        .and_then(Value::as_array)
                        .filter(|parts| !parts.is_empty() && parts.iter().all(Value::is_object))
                        .cloned();
                    return Some(ParsedTextSignature {
                        id: id.to_string(),
                        phase,
                        status,
                        content,
                    });
                }
            }
        }
    }
    Some(ParsedTextSignature {
        id: signature.to_string(),
        phase: None,
        status: None,
        content: None,
    })
}

fn sanitize_replay_content_parts(parts: &[Value]) -> Vec<Value> {
    parts
        .iter()
        .map(|part| {
            let mut cloned = part.clone();
            if let Some(obj) = cloned.as_object_mut() {
                if let Some(text) = obj.get("text").and_then(Value::as_str).map(str::to_string) {
                    obj.insert("text".into(), json!(sanitize_surrogates(&text)));
                }
                if let Some(refusal) = obj
                    .get("refusal")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                {
                    obj.insert("refusal".into(), json!(sanitize_surrogates(&refusal)));
                }
                if obj.get("type").and_then(Value::as_str) == Some("output_text")
                    && !obj.contains_key("annotations")
                {
                    obj.insert("annotations".into(), json!([]));
                }
            }
            cloned
        })
        .collect()
}

/// Providers whose tool-call IDs may carry the `call_id|item_id` Responses encoding natively.
pub const OPENAI_TOOL_CALL_PROVIDERS: [&str; 3] = ["openai", "openai-codex", "opencode"];
pub const AZURE_TOOL_CALL_PROVIDERS: [&str; 4] = [
    "openai",
    "openai-codex",
    "opencode",
    "azure-openai-responses",
];

#[derive(Clone, Copy, Debug, Default)]
pub struct ConvertResponsesMessagesOptions {
    pub include_system_prompt: bool,
}

impl ConvertResponsesMessagesOptions {
    pub fn include_system_prompt() -> Self {
        Self {
            include_system_prompt: true,
        }
    }
}

fn normalize_id_part(part: &str) -> String {
    let sanitized: String = part
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let mut normalized: String = sanitized.chars().take(64).collect();
    while normalized.ends_with('_') {
        normalized.pop();
    }
    normalized
}

fn build_foreign_responses_item_id(item_id: &str) -> String {
    let normalized = format!("fc_{}", short_hash(item_id));
    if normalized.len() > 64 {
        normalized.chars().take(64).collect()
    } else {
        normalized
    }
}

/// Convert a conversation to Responses API `input` items.
// Long by design: mirrors the provider's stream shape.
#[allow(clippy::too_many_lines)]
pub fn convert_responses_messages(
    model: &Model,
    context: &Context,
    allowed_tool_call_providers: &[&str],
    options: ConvertResponsesMessagesOptions,
) -> Vec<Value> {
    use crate::types::{Message, UserMessageContent, UserOrToolContent};
    let mut messages: Vec<Value> = Vec::new();

    let normalize_tool_call_id = |id: &str, source: &AssistantMessage| -> String {
        if !allowed_tool_call_providers.contains(&model.provider.as_str()) {
            return normalize_id_part(id);
        }
        if !id.contains('|') {
            return normalize_id_part(id);
        }
        let (call_id, item_id) = id.split_once('|').unwrap_or((id, ""));
        let normalized_call_id = normalize_id_part(call_id);
        let is_foreign_tool_call = source.provider != model.provider || source.api != model.api;
        let mut normalized_item_id = if is_foreign_tool_call {
            build_foreign_responses_item_id(item_id)
        } else {
            normalize_id_part(item_id)
        };
        // OpenAI Responses API requires item id to start with "fc".
        if !normalized_item_id.starts_with("fc_") {
            normalized_item_id = normalize_id_part(&format!("fc_{normalized_item_id}"));
        }
        format!("{normalized_call_id}|{normalized_item_id}")
    };

    let transformed = transform_messages_with_normalizer(
        &context.messages,
        model,
        true,
        &|id, _model, source| Some(normalize_tool_call_id(id, source)),
    );

    let include_system_prompt = options.include_system_prompt;
    if include_system_prompt {
        if let Some(system_prompt) = &context.system_prompt {
            let role = if model.reasoning {
                "developer"
            } else {
                "system"
            };
            messages.push(json!({
                "role": role,
                "content": sanitize_surrogates(system_prompt),
            }));
        }
    }

    for (msg_index, msg) in transformed.iter().enumerate() {
        match msg {
            Message::User(user) => match &user.content {
                UserMessageContent::Text(text) => messages.push(json!({
                    "role": "user",
                    "content": [{ "type": "input_text", "text": sanitize_surrogates(text) }],
                })),
                UserMessageContent::Blocks(blocks) => {
                    let content_items: Vec<Value> = blocks
                        .iter()
                        .map(|item| match crate::types::user_block_payload(item) {
                            crate::types::UserBlockPayload::Text(text) => json!({
                                "type": "input_text",
                                "text": sanitize_surrogates(text),
                            }),
                            crate::types::UserBlockPayload::Image { data, mime_type } => json!({
                                "type": "input_image",
                                "detail": "auto",
                                "image_url": format!("data:{mime_type};base64,{data}"),
                            }),
                            crate::types::UserBlockPayload::Video { .. } => json!({
                                "type": "input_text",
                                "text": crate::types::UNSUPPORTED_VIDEO_PLACEHOLDER,
                            }),
                            crate::types::UserBlockPayload::Opaque(json) => json!({
                                "type": "input_text",
                                "text": sanitize_surrogates(&json),
                            }),
                        })
                        .collect();
                    if content_items.is_empty() {
                        continue;
                    }
                    messages.push(json!({
                        "role": "user",
                        "content": content_items,
                    }));
                }
            },
            Message::Assistant(assistant) => {
                let mut output: Vec<Value> = Vec::new();
                let is_same_route =
                    assistant.provider == model.provider && assistant.api == model.api;
                let is_different_model = is_same_route && assistant.model != model.id;

                for block in &assistant.content {
                    match block {
                        AssistantContent::Thinking(thinking) => {
                            if let Some(signature) = &thinking.thinking_signature {
                                if let Ok(mut reasoning_item) =
                                    serde_json::from_str::<Value>(signature)
                                {
                                    if model.provider == "xai" {
                                        if let Some(item) = reasoning_item.as_object_mut() {
                                            item.remove("status");
                                        }
                                    }
                                    output.push(reasoning_item);
                                }
                            }
                        }
                        AssistantContent::Text(text) => {
                            let parsed_signature =
                                parse_text_signature(text.text_signature.as_deref());
                            // OpenAI requires id to be max 64 characters and rejects empty ids
                            // ([ApiParam][invalid_id]); a message without a usable signature id
                            // falls back to its index in the converted history.
                            let msg_id = match parsed_signature
                                .as_ref()
                                .filter(|signature| !signature.id.is_empty())
                            {
                                None => format!("msg_{msg_index}"),
                                Some(signature) => {
                                    if signature.id.len() > 64 {
                                        format!("msg_{}", short_hash(&signature.id))
                                    } else {
                                        signature.id.clone()
                                    }
                                }
                            };
                            let has_stale_content = parsed_signature
                                .as_ref()
                                .and_then(|signature| signature.content.as_deref())
                                .is_some_and(|parts| {
                                    join_responses_message_parts(parts) != text.text
                                });
                            let preserved_content = parsed_signature
                                .as_ref()
                                .filter(|_| is_same_route && !has_stale_content)
                                .and_then(|signature| signature.content.as_deref());
                            let message_parts = match preserved_content {
                                Some(parts) => Value::Array(sanitize_replay_content_parts(parts)),
                                None => json!([{
                                    "type": "output_text",
                                    "text": sanitize_surrogates(&text.text),
                                    "annotations": [],
                                }]),
                            };
                            let status = parsed_signature
                                .as_ref()
                                .filter(|_| is_same_route && !has_stale_content)
                                .and_then(|signature| signature.status.as_deref())
                                .unwrap_or("completed");
                            let mut entry = Map::new();
                            entry.insert("type".into(), json!("message"));
                            entry.insert("role".into(), json!("assistant"));
                            entry.insert("content".into(), message_parts);
                            entry.insert("status".into(), json!(status));
                            entry.insert("id".into(), json!(msg_id));
                            if let Some(signature) = &parsed_signature {
                                if let Some(phase) = signature.phase {
                                    entry.insert("phase".into(), json!(phase));
                                }
                            }
                            output.push(Value::Object(entry));
                        }
                        AssistantContent::ToolCall(tool_call) => {
                            // The item id is the `fc_` segment after the `|`. Without a `|` there
                            // is no item id: the `id` key is omitted (an empty id is rejected by
                            // the API with [ApiParam][invalid_id]) and the whole id serves as the
                            // call id.
                            let (call_id, item_id) = match tool_call.id.split_once('|') {
                                Some((call_id, item_id)) => {
                                    (call_id, (!item_id.is_empty()).then_some(item_id))
                                }
                                None => (tool_call.id.as_str(), None),
                            };
                            let mut entry = Map::new();
                            entry.insert("type".into(), json!("function_call"));
                            // For different-model messages, omit the id to avoid pairing validation
                            // against rs_ reasoning items tracked by the provider.
                            let omit_id = item_id.is_none()
                                || (is_different_model
                                    && item_id.is_some_and(|id| id.starts_with("fc_")));
                            if !omit_id {
                                entry.insert("id".into(), json!(item_id.unwrap_or_default()));
                            }
                            entry.insert("call_id".into(), json!(call_id));
                            entry.insert("name".into(), json!(tool_call.name));
                            entry.insert(
                                "arguments".into(),
                                json!(Value::Object(tool_call.arguments.clone()).to_string()),
                            );
                            output.push(Value::Object(entry));
                        }
                    }
                }
                if output.is_empty() {
                    continue;
                }
                messages.extend(output);
            }
            Message::ToolResult(tool_result) => {
                let text_result = tool_result
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        UserOrToolContent::Text(text) => Some(text.text.clone()),
                        UserOrToolContent::Video(_) => {
                            Some(crate::types::UNSUPPORTED_VIDEO_PLACEHOLDER.to_string())
                        }
                        UserOrToolContent::Image(_) | UserOrToolContent::Raw(_) => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                let has_images = tool_result
                    .content
                    .iter()
                    .any(|block| matches!(block, UserOrToolContent::Image(_)));
                let has_text = !text_result.is_empty();
                let call_id = tool_result
                    .tool_call_id
                    .split('|')
                    .next()
                    .unwrap_or_default();

                let output_value = if has_images && model.supports_image_input() {
                    let mut content_parts: Vec<Value> = Vec::new();
                    if has_text {
                        content_parts.push(json!({
                            "type": "input_text",
                            "text": sanitize_surrogates(&text_result),
                        }));
                    }
                    for block in &tool_result.content {
                        if let UserOrToolContent::Image(image) = block {
                            content_parts.push(json!({
                                "type": "input_image",
                                "detail": "auto",
                                "image_url": format!("data:{};base64,{}", image.mime_type, image.data),
                            }));
                        }
                    }
                    json!(content_parts)
                } else {
                    json!(sanitize_surrogates(if has_text {
                        text_result.as_str()
                    } else if has_images {
                        "(see attached image)"
                    } else {
                        ""
                    }))
                };

                messages.push(json!({
                    "type": "function_call_output",
                    "call_id": call_id,
                    "output": output_value,
                }));
            }
        }
    }

    messages
}

#[derive(Clone, Copy, Debug)]
pub struct ConvertResponsesToolsOptions {
    pub strict: Option<bool>,
}

/// Convert tool definitions to Responses API tools.
pub fn convert_responses_tools(
    tools: &[Tool],
    options: ConvertResponsesToolsOptions,
) -> Vec<Value> {
    let strict = options.strict.unwrap_or(false);
    tools
        .iter()
        .map(|tool| {
            json!({
                "type": "function",
                "name": tool.name,
                "description": tool.description,
                "parameters": tool.parameters,
                "strict": strict,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{
        Message, StopReason, TextContent, ToolCall, ToolResultMessage, Usage, UserMessage,
        UserMessageContent, UserOrToolContent,
    };

    fn codex_model() -> Model {
        Model {
            id: "gpt-5.1-codex".into(),
            name: "gpt-5.1-codex".into(),
            api: "openai-codex-responses".into(),
            provider: "openai-codex".into(),
            base_url: "https://chatgpt.com/backend-api".into(),
            reasoning: true,
            thinking_level_map: None,
            input: vec![crate::types::ModelInput::Text],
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

    fn user(text: &str) -> Message {
        Message::User(UserMessage {
            content: UserMessageContent::Text(text.into()),
            timestamp: 0,
            rest: Map::default(),
        })
    }

    fn assistant(content: Vec<AssistantContent>, model_id: &str) -> Message {
        Message::Assistant(AssistantMessage {
            content,
            api: "openai-codex-responses".into(),
            provider: "openai-codex".into(),
            model: model_id.into(),
            response_model: None,
            response_id: None,
            diagnostics: None,
            usage: Usage::default(),
            stop_reason: StopReason::ToolUse,
            stop_reason_raw: None,
            error_message: None,
            timestamp: 0,
            rest: Map::default(),
        })
    }

    fn tool_call(id: &str) -> AssistantContent {
        AssistantContent::ToolCall(ToolCall {
            id: id.into(),
            name: "bash".into(),
            arguments: [("cmd".to_string(), json!("ls"))].into_iter().collect(),
            thought_signature: None,
            rest: Map::default(),
        })
    }

    fn text_block(text: &str, signature: Option<&str>) -> AssistantContent {
        AssistantContent::Text(TextContent {
            text: text.into(),
            text_signature: signature.map(str::to_string),
            rest: Map::default(),
        })
    }

    fn tool_result(tool_call_id: &str) -> Message {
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
        })
    }

    fn convert(model: &Model, messages: Vec<Message>) -> Vec<Value> {
        convert_responses_messages(
            model,
            &Context {
                system_prompt: None,
                messages,
                tools: None,
            },
            &OPENAI_TOOL_CALL_PROVIDERS,
            ConvertResponsesMessagesOptions {
                include_system_prompt: false,
            },
        )
    }

    /// Every input item that carries an `id` or `call_id` must be non-empty: the Responses API
    /// rejects empty ids with `[ApiParam][invalid_id]`.
    fn assert_no_empty_ids(items: &[Value]) {
        for item in items {
            for key in ["id", "call_id"] {
                if let Some(Value::String(id)) = item.get(key) {
                    assert!(!id.is_empty(), "empty {key} in item: {item}");
                }
            }
        }
    }

    /// A tool call without the `call_id|item_id` encoding omits the item `id` entirely and keeps
    /// the whole id as `call_id` (TS evidence: `convertResponsesMessages` with a pipe-less
    /// toolCall.id; the dogfood bug emitted `id: ""` here and the API rejected the turn).
    #[test]
    fn pipe_less_tool_call_id_omits_item_id() {
        let items = convert(
            &codex_model(),
            vec![
                user("hi"),
                assistant(vec![tool_call("call_x")], "gpt-5.1-codex"),
                tool_result("call_x"),
            ],
        );
        assert_no_empty_ids(&items);
        assert_eq!(
            items,
            vec![
                json!({
                    "role": "user",
                    "content": [{ "type": "input_text", "text": "hi" }],
                }),
                json!({
                    "type": "function_call",
                    "call_id": "call_x",
                    "name": "bash",
                    "arguments": "{\"cmd\":\"ls\"}",
                }),
                json!({
                    "type": "function_call_output",
                    "call_id": "call_x",
                    "output": "ok",
                }),
            ]
        );
    }

    /// The `fc_` item id rides only a piped same-model tool call. A different model's call (the
    /// API would pair it against this model's `rs_` items), an empty `fc_` segment and an empty id
    /// omit the item `id` instead of emitting `id: ""` (TS: `itemId = undefined`).
    #[test]
    fn only_a_piped_same_model_tool_call_keeps_its_item_id() {
        for (tool_call_id, model, item_id, call_id) in [
            (
                "call_x|fc_y",
                "gpt-5.1-codex",
                Some(json!("fc_y")),
                json!("call_x"),
            ),
            ("call_x|fc_y", "gpt-5", None, json!("call_x")),
            ("call_x|", "gpt-5.1-codex", None, json!("call_x")),
            ("", "gpt-5.1-codex", None, json!("")),
        ] {
            let items = convert(
                &codex_model(),
                vec![
                    user("hi"),
                    assistant(vec![tool_call(tool_call_id)], model),
                    tool_result(tool_call_id),
                ],
            );
            let function_call = items
                .iter()
                .find(|item| item.get("type").and_then(Value::as_str) == Some("function_call"));
            let Some(function_call) = function_call else {
                panic!("missing function_call item in {items:?}");
            };
            assert_eq!(
                function_call.get("id"),
                item_id.as_ref(),
                "{tool_call_id} {model}"
            );
            assert_eq!(
                function_call.get("call_id"),
                Some(&call_id),
                "{tool_call_id} {model}"
            );
        }
    }

    /// Assistant text without a signature id, or with an empty one (TS `!msgId`), falls back to
    /// its converted history index instead of an empty message id (TS: `msg_${msgIndex}`).
    #[test]
    fn message_without_signature_uses_index_fallback_id() {
        for signature in [None, Some("{\"v\":1,\"id\":\"\"}")] {
            let items = convert(
                &codex_model(),
                vec![
                    user("a"),
                    assistant(vec![text_block("one", signature)], "gpt-5.1-codex"),
                ],
            );
            let message = items
                .iter()
                .find(|item| item.get("type").and_then(Value::as_str) == Some("message"));
            let Some(message) = message else {
                panic!("missing message item in {items:?}");
            };
            assert_eq!(message.get("id"), Some(&json!("msg_1")), "{signature:?}");
        }
    }

    #[test]
    fn tool_result_video_becomes_placeholder_for_video_model() {
        let mut model = codex_model();
        model.input.push(crate::types::ModelInput::Video);
        let mut result = tool_result("call_x");
        let Message::ToolResult(tool_result) = &mut result else {
            unreachable!();
        };
        tool_result.content.push(
            serde_json::from_value(json!({
                "type": "video", "data": "AAAA", "mimeType": "video/mp4",
            }))
            .unwrap(),
        );

        assert_eq!(
            convert(
                &model,
                vec![assistant(vec![tool_call("call_x")], &model.id), result]
            ),
            vec![
                json!({ "type": "function_call", "call_id": "call_x", "name": "bash", "arguments": "{\"cmd\":\"ls\"}" }),
                json!({
                    "type": "function_call_output", "call_id": "call_x",
                    "output": format!("ok\n{}", crate::types::UNSUPPORTED_VIDEO_PLACEHOLDER),
                }),
            ]
        );
    }

    #[test]
    fn tool_result_execution_metadata_is_appended_in_band() {
        let model = codex_model();
        let mut metered = tool_result("call_x");
        let Message::ToolResult(result) = &mut metered else {
            unreachable!();
        };
        result.details = Some(json!({"status": "error", "durationMs": 125_000}));
        let items = convert(
            &model,
            vec![
                assistant(vec![tool_call("call_x"), tool_call("call_y")], &model.id),
                metered,
                tool_result("call_y"),
            ],
        );
        assert_eq!(
            items[2]["output"],
            json!("ok\n<tool_metadata status=\"error\" duration=\"2m 5s\" lines=\"1\"/>")
        );
        assert_eq!(items[3]["output"], json!("ok"));
    }

    fn test_model(api: &str, provider: &str, id: &str) -> Model {
        let mut model = codex_model();
        model.api = api.into();
        model.provider = provider.into();
        model.id = id.into();
        model.name = id.into();
        model
    }

    fn stream_responses_events(model: &Model, events: &[Value]) -> AssistantMessage {
        let (writer, _reader) = crate::event_stream::create_assistant_message_event_stream();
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
            timestamp: 0,
            rest: Map::default(),
        };
        {
            let mut processor = ResponsesStreamProcessor::new(
                model,
                &mut output,
                &writer,
                ResponsesStreamHooks::default(),
            );
            for event in events {
                processor.handle_event(event).expect("handle SSE event");
            }
        }
        output
    }

    #[test]
    fn round_trip_preserves_multi_part_output_text_and_url_citation_annotations() {
        let model = test_model("openai-responses", "openai", "gpt-5.5");
        let original_parts = json!([
            {
                "type": "output_text",
                "text": "One",
                "annotations": [{
                    "type": "url_citation",
                    "start_index": 0,
                    "end_index": 3,
                    "url": "https://example.invalid/",
                    "title": "Test",
                }],
            },
            {
                "type": "output_text",
                "text": "Two",
                "annotations": [],
            },
        ]);
        let assistant = stream_responses_events(
            &model,
            &[
                json!({
                    "type": "response.output_item.added",
                    "output_index": 0,
                    "item": { "type": "message", "id": "msg_multi_1", "role": "assistant", "status": "in_progress", "content": [] },
                }),
                json!({
                    "type": "response.content_part.added",
                    "output_index": 0,
                    "part": { "type": "output_text", "text": "", "annotations": [] },
                }),
                json!({
                    "type": "response.output_text.delta",
                    "output_index": 0,
                    "delta": "One",
                }),
                json!({
                    "type": "response.content_part.added",
                    "output_index": 0,
                    "part": { "type": "output_text", "text": "", "annotations": [] },
                }),
                json!({
                    "type": "response.output_text.delta",
                    "output_index": 0,
                    "delta": "Two",
                }),
                json!({
                    "type": "response.output_item.done",
                    "output_index": 0,
                    "item": {
                        "type": "message",
                        "id": "msg_multi_1",
                        "role": "assistant",
                        "status": "completed",
                        "phase": "final_answer",
                        "content": original_parts,
                    },
                }),
                json!({
                    "type": "response.completed",
                    "response": { "id": "resp_1", "status": "completed" },
                }),
            ],
        );

        // Display text stays joined for TUI/text consumers.
        let AssistantContent::Text(block) = &assistant.content[0] else {
            panic!("expected text block");
        };
        assert_eq!(block.text, "OneTwo");

        // Replaying on the same Responses route preserves both parts, annotations, id, and phase.
        let replayed = convert(&model, vec![Message::Assistant(assistant)]);
        assert_eq!(replayed.len(), 1);
        assert_eq!(replayed[0]["id"], json!("msg_multi_1"));
        assert_eq!(replayed[0]["phase"], json!("final_answer"));
        assert_eq!(replayed[0]["status"], json!("completed"));
        assert_eq!(replayed[0]["content"], original_parts);
    }

    #[test]
    fn round_trip_preserves_refusal_part_type_without_converting_to_output_text() {
        let model = test_model("openai-codex-responses", "openai-codex", "gpt-6.3-astra");
        let refusal_parts = json!([
            {
                "type": "refusal",
                "refusal": "Synthetic refusal",
            }
        ]);
        let assistant = stream_responses_events(
            &model,
            &[
                json!({
                    "type": "response.output_item.added",
                    "output_index": 0,
                    "item": { "type": "message", "id": "msg_refusal_1", "role": "assistant", "status": "in_progress", "content": [] },
                }),
                json!({
                    "type": "response.content_part.added",
                    "output_index": 0,
                    "part": { "type": "refusal", "refusal": "" },
                }),
                json!({
                    "type": "response.refusal.delta",
                    "output_index": 0,
                    "delta": "Synthetic refusal",
                }),
                json!({
                    "type": "response.output_item.done",
                    "output_index": 0,
                    "item": {
                        "type": "message",
                        "id": "msg_refusal_1",
                        "role": "assistant",
                        "status": "completed",
                        "content": refusal_parts,
                    },
                }),
                json!({
                    "type": "response.completed",
                    "response": { "id": "resp_refusal", "status": "completed" },
                }),
            ],
        );

        let AssistantContent::Text(block) = &assistant.content[0] else {
            panic!("expected text block");
        };
        assert_eq!(block.text, "Synthetic refusal");

        let replayed = convert(&model, vec![Message::Assistant(assistant)]);
        assert_eq!(replayed.len(), 1);
        assert_eq!(replayed[0]["id"], json!("msg_refusal_1"));
        assert_eq!(replayed[0]["content"], refusal_parts);
    }

    #[test]
    fn legacy_plain_text_signature_and_single_plain_output_text_stay_backwards_compatible() {
        let model = codex_model();
        let legacy = assistant(
            vec![text_block("legacy reply", Some("msg_legacy_42"))],
            &model.id,
        );
        let replayed = convert(&model, vec![legacy]);
        assert_eq!(replayed.len(), 1);
        assert_eq!(replayed[0]["id"], json!("msg_legacy_42"));
        assert_eq!(replayed[0]["status"], json!("completed"));
        assert_eq!(
            replayed[0]["content"],
            json!([{ "type": "output_text", "text": "legacy reply", "annotations": [] }])
        );

        // Single plain output_text stays compact (no redundant content payload in text_signature).
        let sig = encode_text_signature_v1(
            "msg_plain",
            Some(TextSignaturePhase::Commentary),
            Some("completed"),
            Some(&[json!({ "type": "output_text", "text": "plain", "annotations": [] })]),
        );
        let parsed: Value = serde_json::from_str(&sig).expect("json sig");
        assert!(parsed.get("content").is_none());
        assert!(parsed.get("status").is_none());
    }

    #[test]
    fn single_output_text_with_empty_logprobs_keeps_signature_compact() {
        let encode = |part: Value| -> Value {
            let sig = encode_text_signature_v1("msg_lp", None, None, Some(&[part]));
            serde_json::from_str(&sig).expect("json sig")
        };
        let default_part = json!({
            "type": "output_text",
            "text": "plain",
            "annotations": [],
            "logprobs": [],
        });
        assert!(encode(default_part).get("content").is_none());

        let logprob_part = json!({
            "type": "output_text",
            "text": "plain",
            "annotations": [],
            "logprobs": [{ "token": "plain", "logprob": -0.1 }],
        });
        assert_eq!(
            encode(logprob_part.clone())["content"],
            json!([logprob_part])
        );
    }

    #[test]
    fn preserved_parts_and_status_follow_same_route_and_drop_on_stale_content() {
        let origin_model = test_model("openai-responses", "openai", "gpt-5.5");
        let same_route_other_model = test_model("openai-responses", "openai", "gpt-5.6");
        let other_route_model = test_model("openai-codex-responses", "openai-codex", "gpt-5.5");
        let original_parts = vec![
            json!({
                "type": "output_text",
                "text": "One",
                "annotations": [{
                    "type": "url_citation",
                    "start_index": 0,
                    "end_index": 3,
                    "url": "https://example.invalid/",
                    "title": "Test",
                }],
            }),
            json!({
                "type": "output_text",
                "text": "Two",
                "annotations": [],
            }),
        ];
        let sig = encode_text_signature_v1(
            "msg_route_1",
            Some(TextSignaturePhase::FinalAnswer),
            Some("incomplete"),
            Some(&original_parts),
        );
        let msg = Message::Assistant(AssistantMessage {
            content: vec![text_block("OneTwo", Some(&sig))],
            api: origin_model.api.clone(),
            provider: origin_model.provider.clone(),
            model: origin_model.id.clone(),
            response_model: None,
            response_id: None,
            diagnostics: None,
            usage: Usage::default(),
            stop_reason: StopReason::Length,
            stop_reason_raw: None,
            error_message: None,
            timestamp: 0,
            rest: Map::default(),
        });

        // Same provider + API with a different model id still replays preserved parts and status.
        let same_route_replayed = convert(&same_route_other_model, vec![msg.clone()]);
        assert_eq!(same_route_replayed.len(), 1);
        assert_eq!(
            same_route_replayed[0]["content"],
            Value::Array(original_parts)
        );
        assert_eq!(same_route_replayed[0]["status"], json!("incomplete"));

        // Different provider or API drops preserved parts and status.
        let cross_route_replayed = convert(&other_route_model, vec![msg]);
        assert_eq!(cross_route_replayed.len(), 1);
        assert_eq!(
            cross_route_replayed[0]["content"],
            json!([{ "type": "output_text", "text": "OneTwo", "annotations": [] }])
        );
        assert_eq!(cross_route_replayed[0]["status"], json!("completed"));

        // Rewritten block.text invalidates both preserved parts and non-completed status.
        let mutated = Message::Assistant(AssistantMessage {
            content: vec![text_block("Edited text", Some(&sig))],
            api: origin_model.api.clone(),
            provider: origin_model.provider.clone(),
            model: origin_model.id.clone(),
            response_model: None,
            response_id: None,
            diagnostics: None,
            usage: Usage::default(),
            stop_reason: StopReason::Length,
            stop_reason_raw: None,
            error_message: None,
            timestamp: 0,
            rest: Map::default(),
        });
        let mutated_replayed = convert(&origin_model, vec![mutated]);
        assert_eq!(mutated_replayed.len(), 1);
        assert_eq!(
            mutated_replayed[0]["content"],
            json!([{ "type": "output_text", "text": "Edited text", "annotations": [] }])
        );
        assert_eq!(mutated_replayed[0]["status"], json!("completed"));
    }
}
