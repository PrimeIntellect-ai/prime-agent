//! Bedrock Converse request conversion: messages, system prompt, tool config, and model-capability
//! classification.

use base64::Engine as _;
use serde_json::{json, Map, Value};

use crate::models::clamp_thinking_level;
use crate::providers::transform_messages::transform_messages_with_normalizer;
use crate::types::{
    AssistantContent, CacheRetention, Context, Message, Model, ModelThinkingLevel, Tool,
    UserMessageContent,
};
use crate::utils_inner::sanitize_unicode::sanitize_surrogates;

pub(crate) fn get_model_match_candidates(model_id: &str, model_name: Option<&str>) -> Vec<String> {
    let mut values = vec![model_id.to_string()];
    if let Some(name) = model_name {
        values.push(name.to_string());
    }
    values
        .iter()
        .flat_map(|value| {
            let lower = value.to_lowercase();
            let dashed = lower.replace(
                |c: char| c.is_whitespace() || c == '_' || c == '.' || c == ':',
                "-",
            );
            [lower, dashed]
        })
        .collect()
}

/// Adaptive thinking support (Opus 4.6+, Sonnet 4.6+, Haiku 5+).
pub fn supports_adaptive_thinking(model_id: &str, model_name: Option<&str>) -> bool {
    get_model_match_candidates(model_id, model_name)
        .iter()
        .any(|s| {
            s.contains("opus-4-6")
                || s.contains("opus-4-7")
                || s.contains("opus-4-8")
                || s.contains("opus-5")
                || s.contains("sonnet-4-6")
                || s.contains("sonnet-5")
                || s.contains("haiku-5")
                || s.contains("fable-5")
                || s.contains("mythos-5")
                || s.contains("mythos-preview")
        })
}

/// Fable/Mythos models — and Claude Opus 5.5 — think every turn and reject sampling params with a
/// 400.
pub fn supports_always_on_adaptive_thinking(model_id: &str, model_name: Option<&str>) -> bool {
    get_model_match_candidates(model_id, model_name)
        .iter()
        .any(|s| {
            s.contains("fable-5")
                || s.contains("mythos-5")
                || s.contains("mythos-preview")
                || s.contains("opus-5-5")
                || s.contains("opus-5.5")
        })
}

pub fn is_anthropic_claude_model(model: &Model) -> bool {
    let id = model.id.to_lowercase();
    let name = model.name.to_lowercase();
    id.contains("anthropic.claude")
        || id.contains("anthropic/claude")
        || name.contains("anthropic.claude")
        || name.contains("anthropic/claude")
        || name.contains("claude")
}

pub fn supports_prompt_caching(model: &Model) -> bool {
    let candidates = get_model_match_candidates(&model.id, Some(&model.name));
    let has_claude_ref = candidates.iter().any(|s| s.contains("claude"));
    if !has_claude_ref {
        // Application inference profiles don't contain the model name in the ARN. Allow users to
        // force cache points via environment variable.
        return std::env::var("AWS_BEDROCK_FORCE_CACHE").as_deref() == Ok("1");
    }
    candidates.iter().any(|s| {
        s.contains("-4-")
            || s.contains("claude-3-7-sonnet")
            || s.contains("claude-3-5-haiku")
            || claude_generation(s).is_some_and(|generation| generation >= 5)
    })
}

/// The generation number in a `claude-<family>-<generation>` id (`claude-opus-5-5` is 5), so Claude 5
/// and later models are recognised without listing each release.
fn claude_generation(candidate: &str) -> Option<u32> {
    ["fable", "mythos", "opus", "sonnet", "haiku"]
        .iter()
        .find_map(|family| {
            let marker = format!("claude-{family}-");
            let start = candidate.find(&marker)? + marker.len();
            let digits: String = candidate[start..]
                .chars()
                .take_while(char::is_ascii_digit)
                .collect();
            digits.parse().ok()
        })
}

pub fn supports_thinking_signature(model: &Model) -> bool {
    is_anthropic_claude_model(model)
}

/// Bedrock tool-use IDs are `[a-zA-Z0-9_-]{1,64}`.
pub fn normalize_tool_call_id(id: &str) -> String {
    let sanitized: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if sanitized.len() > 64 {
        sanitized[..64].to_string()
    } else {
        sanitized
    }
}

/// Validates the mime type and passes the base64 bytes straight through (the AWS JSON protocol
/// transmits blobs as base64).
fn create_image_block(mime_type: &str, data: &str) -> Value {
    let format = match mime_type {
        "image/jpeg" | "image/jpg" => "jpeg",
        "image/png" => "png",
        "image/gif" => "gif",
        "image/webp" => "webp",
        other => panic!("Unknown image type: {other}"),
    };
    // Fail fast on invalid base64 so the request never leaves with bad bytes.
    if base64::engine::general_purpose::STANDARD
        .decode(data)
        .is_err()
    {
        panic!("Invalid base64 image data for Bedrock image block");
    }
    json!({
        "format": format,
        "source": { "bytes": data },
    })
}

pub fn build_system_prompt(
    system_prompt: Option<&str>,
    model: &Model,
    cache_retention: CacheRetention,
) -> Option<Vec<Value>> {
    let system_prompt = system_prompt?;
    let mut blocks = vec![json!({ "text": sanitize_surrogates(system_prompt) })];

    if cache_retention != CacheRetention::None && supports_prompt_caching(model) {
        let mut cache_point = Map::new();
        cache_point.insert("type".into(), json!("default"));
        if cache_retention == CacheRetention::Long {
            cache_point.insert("ttl".into(), json!("1h"));
        }
        blocks.push(json!({ "cachePoint": Value::Object(cache_point) }));
    }

    Some(blocks)
}

/// Bedrock Converse rejects consecutive user messages ("A conversation must alternate between user
/// and assistant roles"). A user turn that follows another one joins it: this happens when an
/// assistant reply with no content (a turn ended with no text) is dropped, or when a user message
/// follows tool results. Tool results always follow their assistant turn, so they open their own
/// user turn.
fn push_user_turn(result: &mut Vec<Value>, mut content: Vec<Value>) {
    if let Some(blocks) = result
        .last_mut()
        .filter(|message| message["role"] == "user")
        .and_then(|message| message["content"].as_array_mut())
    {
        blocks.append(&mut content);
        return;
    }
    result.push(json!({ "role": "user", "content": content }));
}

// Long by design: mirrors the provider's stream shape.
#[allow(clippy::too_many_lines)]
pub fn convert_messages(
    context: &Context,
    model: &Model,
    cache_retention: CacheRetention,
) -> Vec<Value> {
    let mut result: Vec<Value> = Vec::new();
    let transformed =
        transform_messages_with_normalizer(&context.messages, model, true, &|id, _, _| {
            Some(normalize_tool_call_id(id))
        });

    let mut i = 0usize;
    while i < transformed.len() {
        match &transformed[i] {
            Message::User(user) => {
                let content_blocks: Vec<Value> = match &user.content {
                    UserMessageContent::Text(text) => {
                        vec![json!({ "text": sanitize_surrogates(text) })]
                    }
                    UserMessageContent::Blocks(blocks) => blocks
                        .iter()
                        .map(|c| match crate::types::user_block_payload(c) {
                            crate::types::UserBlockPayload::Text(text) => {
                                json!({ "text": sanitize_surrogates(text) })
                            }
                            crate::types::UserBlockPayload::Image { data, mime_type } => {
                                json!({ "image": create_image_block(mime_type, data) })
                            }
                            crate::types::UserBlockPayload::Video { .. } => {
                                json!({ "text": crate::types::UNSUPPORTED_VIDEO_PLACEHOLDER })
                            }
                            crate::types::UserBlockPayload::Opaque(json) => {
                                json!({ "text": sanitize_surrogates(&json) })
                            }
                        })
                        .collect(),
                };
                push_user_turn(&mut result, content_blocks);
                i += 1;
            }
            Message::Assistant(assistant) => {
                // Bedrock rejects messages with empty content arrays.
                if assistant.content.is_empty() {
                    i += 1;
                    continue;
                }
                let mut content_blocks: Vec<Value> = Vec::new();
                for c in &assistant.content {
                    match c {
                        AssistantContent::Text(text) => {
                            if !text.text.trim().is_empty() {
                                content_blocks
                                    .push(json!({ "text": sanitize_surrogates(&text.text) }));
                            }
                        }
                        AssistantContent::ToolCall(call) => {
                            content_blocks.push(json!({
                                "toolUse": {
                                    "toolUseId": call.id,
                                    "name": call.name,
                                    "input": call.arguments,
                                }
                            }));
                        }
                        AssistantContent::Thinking(thinking) => {
                            let signature = thinking
                                .thinking_signature
                                .as_deref()
                                .filter(|signature| !signature.trim().is_empty());
                            if thinking.redacted.unwrap_or(false) {
                                if let Some(data) = signature {
                                    content_blocks.push(json!({
                                        "reasoningContent": { "redactedContent": data }
                                    }));
                                }
                                continue;
                            }
                            // Omitted thinking has no text, but its signature must be replayed.
                            if thinking.thinking.trim().is_empty() && signature.is_none() {
                                continue;
                            }
                            // Only Anthropic models support the signature field in reasoningText.
                            // For other models we omit it to avoid: "This model doesn't support the
                            // reasoningContent.reasoningText.signature field".
                            if supports_thinking_signature(model) {
                                // Signatures arrive after thinking deltas. If a partial or
                                // externally persisted message lacks a signature, Bedrock rejects
                                // the replayed reasoning block. Fall back to plain text, matching
                                // Anthropic.
                                match signature {
                                    None => {
                                        content_blocks.push(json!({
                                            "text": sanitize_surrogates(&thinking.thinking)
                                        }));
                                    }
                                    Some(signature) => {
                                        content_blocks.push(json!({
                                            "reasoningContent": {
                                                "reasoningText": {
                                                    "text": sanitize_surrogates(&thinking.thinking),
                                                    "signature": signature,
                                                }
                                            }
                                        }));
                                    }
                                }
                            } else {
                                content_blocks.push(json!({
                                    "reasoningContent": {
                                        "reasoningText": { "text": sanitize_surrogates(&thinking.thinking) }
                                    }
                                }));
                            }
                        }
                    }
                }
                if !content_blocks.is_empty() {
                    result.push(json!({ "role": "assistant", "content": content_blocks }));
                }
                i += 1;
            }
            Message::ToolResult(_) => {
                // Collect all consecutive toolResult messages into a single user message: Bedrock
                // requires all tool results in one message.
                let mut tool_results: Vec<Value> = Vec::new();
                let mut j = i;
                while j < transformed.len() {
                    let Message::ToolResult(current) = &transformed[j] else {
                        break;
                    };
                    tool_results.push(json!({
                        "toolResult": {
                            "toolUseId": current.tool_call_id,
                            "content": current.content.iter().map(|c| match crate::types::user_block_payload(c) {
                                crate::types::UserBlockPayload::Text(text) => {
                                    json!({ "text": sanitize_surrogates(text) })
                                }
                                crate::types::UserBlockPayload::Image { data, mime_type } => {
                                    json!({ "image": create_image_block(mime_type, data) })
                                }
                                crate::types::UserBlockPayload::Video { .. } => {
                                    json!({ "text": crate::types::UNSUPPORTED_VIDEO_PLACEHOLDER })
                                }
                                crate::types::UserBlockPayload::Opaque(json) => {
                                    json!({ "text": sanitize_surrogates(&json) })
                                }
                            }).collect::<Vec<Value>>(),
                            "status": if current.is_error { "error" } else { "success" },
                        }
                    }));
                    j += 1;
                }
                i = j;
                result.push(json!({ "role": "user", "content": tool_results }));
            }
        }
    }

    // Add a cache point to the last user message for supported Claude models when caching is
    // enabled.
    if cache_retention != CacheRetention::None
        && supports_prompt_caching(model)
        && !result.is_empty()
    {
        let last = result.last_mut().expect("checked non-empty");
        if last.get("role").and_then(Value::as_str) == Some("user") {
            let mut cache_point = Map::new();
            cache_point.insert("type".into(), json!("default"));
            if cache_retention == CacheRetention::Long {
                cache_point.insert("ttl".into(), json!("1h"));
            }
            last.get_mut("content")
                .and_then(Value::as_array_mut)
                .expect("user messages always carry content")
                .push(json!({ "cachePoint": Value::Object(cache_point) }));
        }
    }

    result
}

pub fn convert_tool_config(
    tools: Option<&[Tool]>,
    tool_choice: Option<&BedrockToolChoice>,
) -> Option<Value> {
    let tools = tools?;
    if tools.is_empty() {
        return None;
    }
    if matches!(tool_choice, Some(BedrockToolChoice::None)) {
        return None;
    }

    let bedrock_tools: Vec<Value> = tools
        .iter()
        .map(|tool| {
            json!({
                "toolSpec": {
                    "name": tool.name,
                    "description": tool.description,
                    "inputSchema": { "json": tool.parameters },
                }
            })
        })
        .collect();

    let bedrock_tool_choice = match tool_choice {
        Some(BedrockToolChoice::Auto) => Some(json!({ "auto": {} })),
        Some(BedrockToolChoice::Any) => Some(json!({ "any": {} })),
        Some(BedrockToolChoice::Tool { name }) => Some(json!({ "tool": { "name": name } })),
        _ => None,
    };

    let mut config = Map::new();
    config.insert("tools".into(), Value::Array(bedrock_tools));
    if let Some(choice) = bedrock_tool_choice {
        config.insert("toolChoice".into(), choice);
    }
    Some(Value::Object(config))
}

/// Tool selection.
#[allow(dead_code)] // full TS option surface; variants set by callers
#[derive(Clone, Debug, PartialEq)]
pub enum BedrockToolChoice {
    Auto,
    Any,
    None,
    Tool { name: String },
}

pub fn map_thinking_level_to_effort(
    model: &Model,
    level: ModelThinkingLevel,
) -> Result<&'static str, String> {
    let effective = clamp_thinking_level(model, level);
    let mapped = model
        .thinking_level_map
        .as_ref()
        .and_then(|map| map.get(&effective))
        .and_then(std::clone::Clone::clone);
    if let Some(raw) = mapped {
        return match raw.to_ascii_lowercase().as_str() {
            "low" => Ok("low"),
            "medium" => Ok("medium"),
            "high" => Ok("high"),
            "xhigh" => Ok("xhigh"),
            "max" => Ok("max"),
            _ => Err(format!(
                "Invalid thinkingLevelMap target '{raw}' for model '{}' level '{}' (supported Bedrock effort values: low, medium, high, xhigh, max)",
                model.id,
                effective.wire_name()
            )),
        };
    }
    Ok(match effective {
        ModelThinkingLevel::Minimal | ModelThinkingLevel::Low => "low",
        ModelThinkingLevel::Medium => "medium",
        ModelThinkingLevel::High | ModelThinkingLevel::Off => "high",
        ModelThinkingLevel::Xhigh => "xhigh",
        ModelThinkingLevel::Max => "max",
    })
}

pub fn map_stop_reason(reason: Option<&str>) -> crate::types::StopReason {
    use crate::types::StopReason;
    match reason {
        Some("end_turn" | "stop_sequence") => StopReason::Stop,
        Some("max_tokens" | "model_context_window_exceeded") => StopReason::Length,
        Some("tool_use") => StopReason::ToolUse,
        _ => StopReason::Error,
    }
}

#[cfg(test)]
mod supports_adaptive_thinking_tests {
    use super::supports_adaptive_thinking;

    /// Discussion #3710: Haiku 5.x rejects budget-based thinking, so it must take the adaptive path.
    #[test]
    fn bedrock_haiku_5_uses_adaptive_thinking() {
        assert!(supports_adaptive_thinking(
            "us.anthropic.claude-haiku-5-5-v1",
            Some("Claude Haiku 5.5")
        ));
        assert!(!supports_adaptive_thinking(
            "us.anthropic.claude-haiku-4-5-v1",
            Some("Claude Haiku 4.5")
        ));
    }
}

#[cfg(test)]
mod supports_always_on_adaptive_thinking_tests {
    use super::supports_always_on_adaptive_thinking;

    /// Which Bedrock ids take always-on adaptive thinking (and so drop sampling params).
    #[test]
    fn bedrock_always_on_adaptive_thinking_follows_the_model_id() {
        for (id, name, always_on) in [
            (
                "us.anthropic.claude-opus-5-5-v1",
                Some("Claude Opus 5.5"),
                true,
            ),
            ("anthropic.claude-fable-5", None, true),
            (
                "us.anthropic.claude-opus-5-v1",
                Some("Claude Opus 5"),
                false,
            ),
        ] {
            assert_eq!(
                supports_always_on_adaptive_thinking(id, name),
                always_on,
                "{id}"
            );
        }
    }
}

#[cfg(test)]
mod prompt_caching_gate_tests {
    use super::*;

    fn model_with_id(id: &str) -> Model {
        Model {
            id: id.into(),
            name: id.into(),
            api: crate::providers::bedrock::API_BEDROCK_CONVERSE_STREAM.to_string(),
            provider: "amazon-bedrock".into(),
            base_url: "https://bedrock-runtime.us-west-2.amazonaws.com".into(),
            reasoning: true,
            thinking_level_map: None,
            input: vec![crate::types::ModelInput::Text],
            cost: crate::types::zero_model_cost(),
            context_window: 200_000,
            max_tokens: 8192,
            max_tokens_explicit: false,
            featured: None,
            headers: None,
            compat: None,
            serving: None,
        }
    }

    #[test]
    fn claude_5_and_later_get_cache_points_like_the_4_family() {
        for id in [
            "global.anthropic.claude-sonnet-5-5",
            "global.anthropic.claude-opus-5-5",
            "global.anthropic.claude-opus-5",
            "us.anthropic.claude-sonnet-5",
            "global.anthropic.claude-fable-5-1",
            "us.anthropic.claude-opus-5-5-v1:0",
            "us.anthropic.claude-opus-4-6-v1",
            "global.anthropic.claude-haiku-4-5-20251001-v1:0",
            "global.anthropic.claude-opus-10-0",
        ] {
            assert!(supports_prompt_caching(&model_with_id(id)), "{id}");
        }
        for id in [
            "anthropic.claude-3-haiku-20240307-v1:0",
            "anthropic.claude-v2:1",
            "anthropic.claude-3-5-sonnet-20240620-v1:0",
        ] {
            assert!(!supports_prompt_caching(&model_with_id(id)), "{id}");
        }
    }
}

#[cfg(test)]
mod convert_messages_tests {
    use serde_json::{json, Value};

    use super::convert_messages;
    use crate::types::{CacheRetention, Context, Message, Model};

    fn model() -> Model {
        Model {
            id: "us.anthropic.claude-opus-5-5-v1".into(),
            name: "Claude Opus 5.5".into(),
            api: "bedrock-converse-stream".into(),
            provider: "amazon-bedrock".into(),
            base_url: String::new(),
            reasoning: true,
            thinking_level_map: None,
            input: vec![crate::types::ModelInput::Text],
            cost: crate::types::zero_model_cost(),
            context_window: 200_000,
            max_tokens: 8192,
            max_tokens_explicit: false,
            featured: None,
            headers: None,
            compat: None,
            serving: None,
        }
    }

    fn assistant(content: &Value) -> Value {
        json!({
            "role": "assistant",
            "content": content,
            "api": "bedrock-converse-stream",
            "provider": "amazon-bedrock",
            "model": "us.anthropic.claude-opus-5-5-v1",
            "usage": {
                "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 0,
                "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0 },
            },
            "stopReason": "stop",
            "timestamp": 2,
        })
    }

    fn convert(messages: Vec<Value>) -> Vec<Value> {
        let messages: Vec<Message> = messages
            .into_iter()
            .map(|message| serde_json::from_value(message).unwrap())
            .collect();
        convert_messages(
            &Context {
                system_prompt: None,
                messages,
                tools: None,
            },
            &model(),
            CacheRetention::None,
        )
    }

    /// `rlm.end_turn()` ends a turn on a tool result, so the next request's history is
    /// `[..., toolResult, user]`. The tool results and the next prompt must join one user
    /// turn (tool results first): Bedrock Converse rejects two user messages in a row.
    #[test]
    fn a_user_message_after_an_ended_turns_tool_results_joins_their_turn() {
        let converted = convert(vec![
            json!({ "role": "user", "content": "run it", "timestamp": 1 }),
            assistant(&json!([
                { "type": "toolCall", "id": "call_1", "name": "python_repl", "arguments": { "code": "await rlm.end_turn()" } },
            ])),
            json!({
                "role": "toolResult",
                "toolCallId": "call_1",
                "toolName": "python_repl",
                "content": [{ "type": "text", "text": "turn ended" }],
                "isError": false,
                "timestamp": 3,
            }),
            json!({ "role": "user", "content": "next turn", "timestamp": 4 }),
        ]);
        assert_eq!(
            converted,
            vec![
                json!({ "role": "user", "content": [{ "text": "run it" }] }),
                json!({
                    "role": "assistant",
                    "content": [{ "toolUse": { "toolUseId": "call_1", "name": "python_repl", "input": { "code": "await rlm.end_turn()" } } }],
                }),
                json!({
                    "role": "user",
                    "content": [
                        { "toolResult": { "toolUseId": "call_1", "content": [{ "text": "turn ended" }], "status": "success" } },
                        { "text": "next turn" },
                    ],
                }),
            ]
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bedrock_thinking_level_map_rejects_unrecognized_target_and_honors_aliases() {
        let mut model = serde_json::from_value::<Model>(json!({
            "id": "anthropic.claude-haiku-5-5",
            "name": "Claude Haiku 5.5",
            "api": "bedrock-converse-stream",
            "provider": "amazon-bedrock",
            "baseUrl": "https://bedrock-runtime.us-east-1.amazonaws.com",
            "reasoning": true,
            "input": ["text"],
            "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0 },
            "contextWindow": 200_000,
            "maxTokens": 8192
        }))
        .unwrap();
        model.thinking_level_map = Some(std::collections::BTreeMap::from([
            (ModelThinkingLevel::Xhigh, Some("high".to_string())),
            (ModelThinkingLevel::Max, Some("xhigh".to_string())),
            (ModelThinkingLevel::Low, Some("LOW".to_string())),
            (ModelThinkingLevel::High, Some("loow".to_string())),
        ]));
        assert_eq!(
            map_thinking_level_to_effort(&model, ModelThinkingLevel::Xhigh),
            Ok("high")
        );
        assert_eq!(
            map_thinking_level_to_effort(&model, ModelThinkingLevel::Max),
            Ok("xhigh")
        );
        assert_eq!(
            map_thinking_level_to_effort(&model, ModelThinkingLevel::Low),
            Ok("low")
        );
        let err = map_thinking_level_to_effort(&model, ModelThinkingLevel::High)
            .expect_err("unrecognized explicit target must fail");
        assert!(
            err.contains("anthropic.claude-haiku-5-5"),
            "missing model id: {err}"
        );
        assert!(err.contains("high"), "missing level key: {err}");
        assert!(err.contains("loow"), "missing bad value: {err}");
    }
}
