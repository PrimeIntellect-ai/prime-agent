//! Google Generative AI / Vertex shared utilities: message/tool conversion with thought-signature
//! replay, thinking budgets and levels, finish-reason and tool-choice mapping. The shared
//! stream-chunk processor lives in [`crate::providers::google_stream`].

use serde_json::{json, Map, Value};

use crate::providers::transform_messages::transform_messages_with_normalizer;
use crate::types::{AssistantContent, Context, Model, ModelExt, StopReason, ThinkingBudgets, Tool};
use crate::utils_inner::sanitize_unicode::sanitize_surrogates;

#[allow(unused_imports)]
pub use crate::providers::google_stream::GoogleStreamState;

pub const API_GOOGLE_GENERATIVE_AI: &str = "google-generative-ai";
pub const API_GOOGLE_VERTEX: &str = "google-vertex";

/// Thinking level values accepted by Gemini 3+ and Gemini 4 models (`GoogleThinkingLevel`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // full TS option surface; the UNSPECIFIED variant is accepted wire input
pub enum GoogleThinkingLevel {
    ThinkingLevelUnspecified,
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
}

impl GoogleThinkingLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            GoogleThinkingLevel::ThinkingLevelUnspecified => "THINKING_LEVEL_UNSPECIFIED",
            GoogleThinkingLevel::Minimal => "MINIMAL",
            GoogleThinkingLevel::Low => "LOW",
            GoogleThinkingLevel::Medium => "MEDIUM",
            GoogleThinkingLevel::High => "HIGH",
            GoogleThinkingLevel::Xhigh => "XHIGH",
        }
    }
}

/// Budget-based thinking levels in the model-facing thinking surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GoogleBudgetThinkingLevel {
    Minimal,
    Low,
    Medium,
    High,
}

impl GoogleBudgetThinkingLevel {
    fn budget_key(self) -> &'static str {
        match self {
            GoogleBudgetThinkingLevel::Minimal => "minimal",
            GoogleBudgetThinkingLevel::Low => "low",
            GoogleBudgetThinkingLevel::Medium => "medium",
            GoogleBudgetThinkingLevel::High => "high",
        }
    }
}

/// Thinking budget for budget-based Gemini models (-1 = dynamic).
pub fn get_google_thinking_budget(
    model_id: &str,
    effort: GoogleBudgetThinkingLevel,
    custom_budgets: Option<&ThinkingBudgets>,
) -> i64 {
    let custom = match effort {
        GoogleBudgetThinkingLevel::Minimal => custom_budgets.and_then(|b| b.minimal),
        GoogleBudgetThinkingLevel::Low => custom_budgets.and_then(|b| b.low),
        GoogleBudgetThinkingLevel::Medium => custom_budgets.and_then(|b| b.medium),
        GoogleBudgetThinkingLevel::High => custom_budgets.and_then(|b| b.high),
    };
    if let Some(custom) = custom {
        // A custom thinking budget is a token count; the wire field is i64 and `as` is the lenient TS-number mapping.
        #[allow(clippy::cast_possible_wrap)]
        let budget = custom as i64;
        return budget;
    }

    let (minimal, low, medium, high): (i64, i64, i64, i64) = if model_id.contains("2.5-pro") {
        (128, 2048, 8192, 32768)
    } else if model_id.contains("2.5-flash-lite") {
        (512, 2048, 8192, 24576)
    } else if model_id.contains("2.5-flash") {
        (128, 2048, 8192, 24576)
    } else {
        return -1;
    };
    match effort.budget_key() {
        "minimal" => minimal,
        "low" => low,
        "medium" => medium,
        "high" => high,
        _ => -1,
    }
}

/// Whether a streamed Gemini part should be treated as thinking content.
///
/// Protocol note: `thought: true` is the definitive marker; `thoughtSignature` can appear on ANY
/// part type and does NOT indicate thinking content.
pub fn is_thinking_part(part: &Value) -> bool {
    part.get("thought") == Some(&json!(true))
}

// Thought signatures must be base64 for Google APIs (TYPE_BYTES).
fn is_valid_thought_signature(signature: Option<&str>) -> bool {
    let Some(signature) = signature else {
        return false;
    };
    if signature.len() % 4 != 0 {
        return false;
    }
    !signature.is_empty()
        && signature
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/' || b == b'=')
}

/// Retain a thought signature only for the originating provider/model and when it is valid base64.
fn resolve_thought_signature(
    is_same_provider_and_model: bool,
    signature: Option<&str>,
) -> Option<String> {
    if is_same_provider_and_model && is_valid_thought_signature(signature) {
        signature.map(std::string::ToString::to_string)
    } else {
        None
    }
}

/// Whether this Google API model requires tool-call IDs on function calls.
pub fn requires_tool_call_id(model_id: &str) -> bool {
    model_id.starts_with("claude-") || model_id.starts_with("gpt-oss-")
}

fn get_gemini_version(model_id: &str) -> Option<(u64, u64)> {
    let lower = model_id.to_ascii_lowercase();
    let stripped = lower.strip_prefix("gemini").map_or(lower.as_str(), |rest| {
        rest.strip_prefix("-live").unwrap_or(rest)
    });
    let digits = stripped.strip_prefix('-')?;
    let major_len = digits.bytes().take_while(u8::is_ascii_digit).count();
    let major = digits[..major_len].parse::<u64>().ok()?;
    let minor = digits[major_len..]
        .strip_prefix('.')
        .and_then(|after_dot| {
            let minor_len = after_dot.bytes().take_while(u8::is_ascii_digit).count();
            after_dot[..minor_len].parse::<u64>().ok()
        })
        .unwrap_or(0);
    Some((major, minor))
}

fn get_gemini_major_version(model_id: &str) -> Option<u64> {
    get_gemini_version(model_id).map(|(major, _)| major)
}

fn is_thought_compatible_native_gemini_model(model_id: &str) -> bool {
    let lower = model_id.to_ascii_lowercase();
    if !lower.starts_with("gemini-") || lower.contains("embedding") {
        return false;
    }
    !matches!(get_gemini_version(&lower), Some(version) if version < (2, 5))
}

pub(crate) fn is_compatible_native_gemini_switch(
    assistant_provider: &str,
    assistant_api: &str,
    assistant_model: &str,
    target: &Model,
) -> bool {
    assistant_provider == target.provider
        && assistant_api == target.api
        && matches!(
            target.api.as_str(),
            API_GOOGLE_GENERATIVE_AI | API_GOOGLE_VERTEX
        )
        && is_thought_compatible_native_gemini_model(assistant_model)
        && is_thought_compatible_native_gemini_model(&target.id)
}

fn preserves_google_thought_context(
    assistant_provider: &str,
    assistant_api: &str,
    assistant_model: &str,
    target: &Model,
) -> bool {
    if assistant_provider != target.provider || assistant_api != target.api {
        return false;
    }
    assistant_model == target.id
        || is_compatible_native_gemini_switch(
            assistant_provider,
            assistant_api,
            assistant_model,
            target,
        )
}

fn supports_multimodal_function_response(model_id: &str) -> bool {
    match get_gemini_major_version(model_id) {
        Some(version) => version >= 3,
        None => true,
    }
}

/// Convert internal context to Google `contents[]`, preserving replayable signatures only when
/// protocol-valid.
// Long by design: mirrors the provider's stream shape.
#[allow(clippy::too_many_lines)]
pub fn convert_messages(model: &Model, context: &Context) -> Vec<Value> {
    use crate::types::{Message, UserMessageContent, UserOrToolContent};
    let mut contents: Vec<Value> = Vec::new();
    let normalize_tool_call_id = |id: &str| -> String {
        if !requires_tool_call_id(&model.id) {
            return id.to_string();
        }
        id.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .take(64)
            .collect()
    };

    let transformed = transform_messages_with_normalizer(
        &context.messages,
        model,
        true,
        &|id, _model, _source| Some(normalize_tool_call_id(id)),
    );

    for msg in &transformed {
        match msg {
            Message::User(user) => match &user.content {
                UserMessageContent::Text(text) => contents.push(json!({
                    "role": "user",
                    "parts": [{ "text": sanitize_surrogates(text) }],
                })),
                UserMessageContent::Blocks(blocks) => {
                    let parts: Vec<Value> = blocks
                        .iter()
                        .map(|item| match crate::types::user_block_payload(item) {
                            crate::types::UserBlockPayload::Text(text) => {
                                json!({ "text": sanitize_surrogates(text) })
                            }
                            crate::types::UserBlockPayload::Image { data, mime_type } => json!({
                                "inlineData": {
                                    "mimeType": mime_type,
                                    "data": data,
                                },
                            }),
                            crate::types::UserBlockPayload::Video { .. } => {
                                json!({ "text": crate::types::UNSUPPORTED_VIDEO_PLACEHOLDER })
                            }
                            crate::types::UserBlockPayload::Opaque(json) => {
                                json!({ "text": sanitize_surrogates(&json) })
                            }
                        })
                        .collect();
                    if parts.is_empty() {
                        continue;
                    }
                    contents.push(json!({
                        "role": "user",
                        "parts": parts,
                    }));
                }
            },
            Message::Assistant(assistant) => {
                let preserve_thought_context = preserves_google_thought_context(
                    &assistant.provider,
                    &assistant.api,
                    &assistant.model,
                    model,
                );
                let mut parts: Vec<Value> = Vec::new();

                for block in &assistant.content {
                    match block {
                        AssistantContent::Text(text) => {
                            let signature = resolve_thought_signature(
                                preserve_thought_context,
                                text.text_signature.as_deref(),
                            );
                            if text.text.trim().is_empty() && signature.is_none() {
                                continue;
                            }
                            let mut part = Map::new();
                            part.insert("text".into(), json!(sanitize_surrogates(&text.text)));
                            if let Some(signature) = signature {
                                part.insert("thoughtSignature".into(), json!(signature));
                            }
                            parts.push(Value::Object(part));
                        }
                        AssistantContent::Thinking(thinking) => {
                            let signature = resolve_thought_signature(
                                preserve_thought_context,
                                thinking.thinking_signature.as_deref(),
                            );
                            if thinking.thinking.trim().is_empty() && signature.is_none() {
                                continue;
                            }
                            let mut part = Map::new();
                            if preserve_thought_context {
                                part.insert("thought".into(), json!(true));
                                if let Some(signature) = signature {
                                    part.insert("thoughtSignature".into(), json!(signature));
                                }
                            }
                            part.insert(
                                "text".into(),
                                json!(sanitize_surrogates(&thinking.thinking)),
                            );
                            parts.push(Value::Object(part));
                        }
                        AssistantContent::ToolCall(tool_call) => {
                            let mut function_call = Map::new();
                            function_call.insert("name".into(), json!(tool_call.name));
                            function_call
                                .insert("args".into(), Value::Object(tool_call.arguments.clone()));
                            if requires_tool_call_id(&model.id) {
                                function_call.insert("id".into(), json!(tool_call.id));
                            }
                            let mut part = Map::new();
                            part.insert("functionCall".into(), Value::Object(function_call));
                            if let Some(signature) = resolve_thought_signature(
                                preserve_thought_context,
                                tool_call.thought_signature.as_deref(),
                            ) {
                                part.insert("thoughtSignature".into(), json!(signature));
                            }
                            parts.push(Value::Object(part));
                        }
                    }
                }

                if parts.is_empty() {
                    continue;
                }
                contents.push(json!({
                    "role": "model",
                    "parts": parts,
                }));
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
                let image_content: Vec<Value> = if model.supports_image_input() {
                    tool_result
                        .content
                        .iter()
                        .filter_map(|block| match block {
                            UserOrToolContent::Image(image) => Some(json!({
                                "inlineData": {
                                    "mimeType": image.mime_type,
                                    "data": image.data,
                                },
                            })),
                            _ => None,
                        })
                        .collect()
                } else {
                    Vec::new()
                };

                let has_text = !text_result.is_empty();
                let has_images = !image_content.is_empty();
                let model_supports_multimodal_function_response =
                    supports_multimodal_function_response(&model.id);

                // Use "output" for success, "error" for errors per SDK docs.
                let response_value = if has_text {
                    sanitize_surrogates(&text_result)
                } else if has_images {
                    "(see attached image)".to_string()
                } else {
                    String::new()
                };

                let mut function_response = Map::new();
                function_response.insert("name".into(), json!(tool_result.tool_name));
                function_response.insert(
                    "response".into(),
                    if tool_result.is_error {
                        json!({ "error": response_value })
                    } else {
                        json!({ "output": response_value })
                    },
                );
                if has_images && model_supports_multimodal_function_response {
                    function_response.insert("parts".into(), json!(image_content));
                }
                if requires_tool_call_id(&model.id) {
                    function_response.insert("id".into(), json!(tool_result.tool_call_id));
                }
                let function_response_part = json!({
                    "functionResponse": Value::Object(function_response),
                });

                // Cloud Code Assist requires all function responses in a single user turn: merge
                // into the previous one when possible.
                if let Some(last) = contents.last_mut() {
                    let is_user = last.get("role").and_then(|value| value.as_str()) == Some("user");
                    let has_function_response = last
                        .get("parts")
                        .and_then(|value| value.as_array())
                        .is_some_and(|parts| {
                            parts
                                .iter()
                                .any(|part| part.get("functionResponse").is_some())
                        });
                    if is_user && has_function_response {
                        last.get_mut("parts")
                            .and_then(|value| value.as_array_mut())
                            .expect("parts is an array")
                            .push(function_response_part);
                        // For Gemini < 3, images go in a separate user turn.
                        if has_images && !model_supports_multimodal_function_response {
                            contents.push(json!({
                                "role": "user",
                                "parts": [{"text": "Tool result image:"}],
                            }));
                        }
                        continue;
                    }
                }
                contents.push(json!({
                    "role": "user",
                    "parts": [function_response_part],
                }));

                // For Gemini < 3, add images in a separate user message.
                if has_images && !model_supports_multimodal_function_response {
                    contents.push(json!({
                        "role": "user",
                        "parts": [{"text": "Tool result image:"}],
                    }));
                }
            }
        }
    }

    contents
}

const JSON_SCHEMA_META_DECLARATIONS: [&str; 7] = [
    "$schema",
    "$id",
    "$anchor",
    "$dynamicAnchor",
    "$vocabulary",
    "$comment",
    "$defs",
    // "definitions" is the pre-draft-2019-09 equivalent of $defs.
];

fn sanitize_for_openapi(schema: &Value) -> Value {
    match schema {
        Value::Object(map) => {
            let mut result = Map::new();
            for (key, value) in map {
                if JSON_SCHEMA_META_DECLARATIONS.contains(&key.as_str()) || key == "definitions" {
                    continue;
                }
                result.insert(key.clone(), sanitize_for_openapi(value));
            }
            Value::Object(result)
        }
        Value::Array(array) => Value::Array(array.iter().map(sanitize_for_openapi).collect()),
        other => other.clone(),
    }
}

/// Convert tools to Gemini function declarations.
///
/// By default uses `parametersJsonSchema` (full JSON Schema). `use_parameters` switches to the
/// legacy `OpenAPI` `parameters` field (needed for Cloud Code Assist with Claude models).
pub fn convert_tools(tools: &[Tool], use_parameters: bool) -> Option<Vec<Value>> {
    if tools.is_empty() {
        return None;
    }
    Some(vec![json!({
        "functionDeclarations": tools
            .iter()
            .map(|tool| {
                let mut entry = Map::new();
                entry.insert("name".into(), json!(tool.name));
                entry.insert("description".into(), json!(tool.description));
                if use_parameters {
                    entry.insert("parameters".into(), sanitize_for_openapi(&tool.parameters));
                } else {
                    entry.insert("parametersJsonSchema".into(), json!(tool.parameters));
                }
                Value::Object(entry)
            })
            .collect::<Vec<_>>(),
    })])
}

/// Google function-calling modes (`FunctionCallingConfigMode`).
pub fn map_tool_choice(choice: &str) -> &'static str {
    match choice {
        "none" => "NONE",
        "any" => "ANY",
        _ => "AUTO",
    }
}

/// Convert Google finish reasons to the shared stop-reason protocol.
pub fn map_google_stop_reason(reason: &str) -> Result<StopReason, String> {
    match reason {
        "STOP" => Ok(StopReason::Stop),
        "MAX_TOKENS" => Ok(StopReason::Length),
        "BLOCKLIST"
        | "PROHIBITED_CONTENT"
        | "SPII"
        | "SAFETY"
        | "IMAGE_SAFETY"
        | "IMAGE_PROHIBITED_CONTENT"
        | "IMAGE_RECITATION"
        | "IMAGE_OTHER"
        | "RECITATION"
        | "FINISH_REASON_UNSPECIFIED"
        | "OTHER"
        | "LANGUAGE"
        | "MALFORMED_FUNCTION_CALL"
        | "UNEXPECTED_TOOL_CALL"
        | "NO_IMAGE" => Ok(StopReason::Error),
        other => Err(format!("Unhandled stop reason: {other}")),
    }
}

pub fn is_gemma4_model(model_id: &str) -> bool {
    let lower = model_id.to_lowercase();
    lower.contains("gemma-4") || lower.contains("gemma4")
}

pub fn is_gemini3_pro_model(model_id: &str) -> bool {
    regex_is_match(model_id, r"gemini-3(?:\.\d+)?-pro")
}

fn regex_is_match(model_id: &str, pattern: &str) -> bool {
    let regex = regex::Regex::new(pattern).expect("static regex");
    regex.is_match(&model_id.to_lowercase())
}

/// The Gemini thinking level a catalog `thinkingLevelMap` declares for `level`, when the map
/// carries a non-null value naming a Gemini level (case-insensitive: catalogs spell it `low` or
/// `LOW`).
fn mapped_thinking_level(
    model: &Model,
    level: crate::types::ModelThinkingLevel,
) -> Option<GoogleThinkingLevel> {
    let value = model.thinking_level_map_value(level).flatten()?;
    match value.to_ascii_uppercase().as_str() {
        "MINIMAL" => Some(GoogleThinkingLevel::Minimal),
        "LOW" => Some(GoogleThinkingLevel::Low),
        "MEDIUM" => Some(GoogleThinkingLevel::Medium),
        "HIGH" => Some(GoogleThinkingLevel::High),
        "XHIGH" => Some(GoogleThinkingLevel::Xhigh),
        _ => None,
    }
}

/// Whether reasoning for `model` rides `thinkingConfig.thinkingLevel` rather than
/// `thinkingBudget`. Google splits the two by generation: Gemini 2.x and earlier take only
/// `thinkingBudget` and reject `thinkingLevel`, while Gemini 3+, Gemini 4, Gemma 4 and the
/// `-latest` aliases take `thinkingLevel` (Gemini 4 and Gemma 4 answer a budget with a 400). The
/// catalog `thinkingLevelMap` only picks the level, never the route, so a map-less entry (a user
/// `models.json` Gemini 4 on Vertex) still gets levels and a mapped 2.5 entry still gets budgets.
pub fn uses_thinking_levels(model: &Model) -> bool {
    !regex_is_match(&model.id, r"gemini-[12](?:\.\d+)?(?:-|$)")
}

/// Thinking config for disabled reasoning, per model generation.
pub fn get_disabled_thinking_config(model: &Model) -> Value {
    // Gemini 2.x supports disabling via thinkingBudget = 0.
    if !uses_thinking_levels(model) {
        return json!({ "thinkingBudget": 0 });
    }
    // Level-based Gemini keeps thinking on, so off sends the lowest supported level without
    // includeThoughts and the hidden thinking stays invisible. A catalog map names that level
    // when it cannot turn thinking off (`off: null`).
    if let Some(minimum) = pa_types::ai::minimum_reasoning(model) {
        if let Some(level) = mapped_thinking_level(model, minimum) {
            return json!({ "thinkingLevel": level.as_str() });
        }
    }
    // Without a map, Gemma 4 goes down to MINIMAL (it has no LOW); every other level-based Gemini
    // takes LOW, which they all accept.
    if is_gemma4_model(&model.id) {
        return json!({ "thinkingLevel": "MINIMAL" });
    }
    json!({ "thinkingLevel": "LOW" })
}

/// Map a Prime Agent thinking level to a Gemini thinking level: the catalog map's value when it
/// names one, else the per-family default.
pub fn get_thinking_level(
    effort: crate::types::ModelThinkingLevel,
    model: &Model,
) -> GoogleThinkingLevel {
    use crate::types::ModelThinkingLevel;
    if let Some(level) = mapped_thinking_level(model, effort) {
        return level;
    }
    let model_id = model.id.as_str();
    if is_gemini3_pro_model(model_id) {
        return match effort {
            ModelThinkingLevel::Minimal | ModelThinkingLevel::Low => GoogleThinkingLevel::Low,
            _ => GoogleThinkingLevel::High,
        };
    }
    if is_gemma4_model(model_id) {
        return match effort {
            ModelThinkingLevel::Minimal | ModelThinkingLevel::Low => GoogleThinkingLevel::Minimal,
            _ => GoogleThinkingLevel::High,
        };
    }
    match effort {
        // Only Gemma 4 (above) takes MINIMAL without a map; LOW is accepted by every level-based
        // Gemini. XHIGH requires an explicit `thinkingLevelMap` entry because Argon and Carbon
        // only accept LOW/MEDIUM/HIGH.
        ModelThinkingLevel::Minimal | ModelThinkingLevel::Low => GoogleThinkingLevel::Low,
        ModelThinkingLevel::Medium => GoogleThinkingLevel::Medium,
        _ => GoogleThinkingLevel::High,
    }
}

/// Effort level for budget-based models ("off" clamps up to "high" in TS).
pub fn budget_effort(effort: crate::types::ModelThinkingLevel) -> GoogleBudgetThinkingLevel {
    use crate::types::ModelThinkingLevel;
    match effort {
        ModelThinkingLevel::Minimal => GoogleBudgetThinkingLevel::Minimal,
        ModelThinkingLevel::Low => GoogleBudgetThinkingLevel::Low,
        ModelThinkingLevel::Medium => GoogleBudgetThinkingLevel::Medium,
        _ => GoogleBudgetThinkingLevel::High,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thinking_budgets_per_model() {
        assert_eq!(
            get_google_thinking_budget("gemini-2.5-pro", GoogleBudgetThinkingLevel::High, None),
            32768
        );
        assert_eq!(
            get_google_thinking_budget(
                "gemini-2.5-flash",
                GoogleBudgetThinkingLevel::Minimal,
                None
            ),
            128
        );
        assert_eq!(
            get_google_thinking_budget(
                "gemini-2.5-flash-lite",
                GoogleBudgetThinkingLevel::Low,
                None
            ),
            2048
        );
        assert_eq!(
            get_google_thinking_budget("other-model", GoogleBudgetThinkingLevel::High, None),
            -1
        );
    }

    /// Without a level map, Gemini Flash takes LOW for off and minimal: 3.7/3.8 Flash have no
    /// MINIMAL, and LOW is accepted by every Flash.
    #[test]
    fn mapless_gemini_flash_takes_low_for_off_and_minimal() {
        for id in ["gemini-3.7-flash", "gemini-3-flash-preview"] {
            let model = serde_json::from_value::<Model>(json!({
                "id": id, "name": id,
                "api": "google-vertex", "provider": "google-vertex",
                "baseUrl": "https://{location}-aiplatform.googleapis.com",
                "reasoning": true, "input": ["text"],
                "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0 },
                "contextWindow": 1_048_576, "maxTokens": 65_536
            }))
            .unwrap();
            assert_eq!(
                get_disabled_thinking_config(&model),
                json!({ "thinkingLevel": "LOW" }),
                "{id}"
            );
            assert_eq!(
                get_thinking_level(crate::types::ModelThinkingLevel::Minimal, &model),
                GoogleThinkingLevel::Low,
                "{id}"
            );
        }
    }

    #[test]
    fn tool_result_video_becomes_placeholder_for_video_model() {
        let model: Model = serde_json::from_value(json!({
            "id": "gemini-3-pro", "name": "Gemini",
            "api": "google-generative-ai", "provider": "google",
            "baseUrl": "https://example.invalid", "reasoning": false,
            "input": ["text", "video"],
            "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0 },
            "contextWindow": 128_000, "maxTokens": 8192,
        }))
        .unwrap();
        let context: Context = serde_json::from_value(json!({ "messages": [
            {
                "role": "assistant",
                "content": [{ "type": "toolCall", "id": "call_1", "name": "python_repl", "arguments": {} }],
                "api": model.api, "provider": model.provider, "model": model.id,
                "usage": crate::types::Usage::default(), "stopReason": "toolUse", "timestamp": 0,
            },
            {
                "role": "toolResult", "toolCallId": "call_1", "toolName": "python_repl",
                "content": [
                    { "type": "text", "text": "Loaded clip.mp4" },
                    { "type": "video", "data": "AAAA", "mimeType": "video/mp4" },
                ],
                "isError": false, "timestamp": 0,
            },
        ] }))
        .unwrap();

        assert_eq!(
            convert_messages(&model, &context),
            vec![
                json!({ "role": "model", "parts": [{ "functionCall": { "name": "python_repl", "args": {} } }] }),
                json!({ "role": "user", "parts": [{ "functionResponse": {
                    "name": "python_repl",
                    "response": { "output": format!("Loaded clip.mp4\n{}", crate::types::UNSUPPORTED_VIDEO_PLACEHOLDER) },
                } }] }),
            ]
        );
    }

    fn native_google_model(id: &str, provider: &str, api: &str) -> Model {
        serde_json::from_value(json!({
            "id": id,
            "name": id,
            "api": api,
            "provider": provider,
            "baseUrl": "https://unused.invalid",
            "reasoning": true,
            "input": ["text"],
            "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
            "contextWindow": 1_000_000,
            "maxTokens": 8192
        }))
        .unwrap()
    }

    fn signed_assistant_turn(
        model_id: &str,
        provider: &str,
        api: &str,
        sig_prefix: &str,
    ) -> crate::types::Message {
        use crate::types::{
            AssistantMessage, StopReason, TextContent, ThinkingContent, ToolCall, Usage,
        };
        let sig_think = format!("{sig_prefix}dGhpbms=");
        let sig_call = format!("{sig_prefix}Y2FsbA==");
        let sig_empty = format!("{sig_prefix}ZW1wdHk=");
        crate::types::Message::Assistant(AssistantMessage {
            content: vec![
                AssistantContent::Thinking(ThinkingContent {
                    thinking: "plan step".into(),
                    thinking_signature: Some(sig_think),
                    redacted: None,
                    rest: Map::default(),
                }),
                AssistantContent::ToolCall(ToolCall {
                    id: "call_1".into(),
                    name: "lookup".into(),
                    arguments: Map::default(),
                    thought_signature: Some(sig_call),
                    rest: Map::default(),
                }),
                AssistantContent::Text(TextContent {
                    text: String::new(),
                    text_signature: Some(sig_empty),
                    rest: Map::default(),
                }),
            ],
            api: api.into(),
            provider: provider.into(),
            model: model_id.into(),
            response_model: None,
            response_id: None,
            diagnostics: None,
            usage: Usage::default(),
            stop_reason: StopReason::ToolUse,
            stop_reason_raw: None,
            error_message: None,
            timestamp: 1,
            rest: Map::default(),
        })
    }

    fn ok_tool_result(id: &str) -> crate::types::Message {
        use crate::types::{TextContent, ToolResultMessage, UserOrToolContent};
        crate::types::Message::ToolResult(ToolResultMessage {
            tool_call_id: id.into(),
            tool_name: "lookup".into(),
            content: vec![UserOrToolContent::Text(TextContent {
                text: "ok".into(),
                text_signature: None,
                rest: Map::default(),
            })],
            details: None,
            is_error: false,
            timestamp: 2,
            rest: Map::default(),
        })
    }

    #[test]
    fn same_provider_native_gemini_switch_preserves_thought_signatures_and_markers() {
        let neon = native_google_model("gemini-4-neon", "google", API_GOOGLE_GENERATIVE_AI);
        let helium = native_google_model("gemini-helium", "google", API_GOOGLE_GENERATIVE_AI);
        let carbon = native_google_model("gemini-4-carbon", "google", API_GOOGLE_GENERATIVE_AI);
        let hydrogen = native_google_model("gemini-4-hydrogen", "google", API_GOOGLE_GENERATIVE_AI);

        // Unfinished/active tool chain switched Neon -> Helium keeps all signatures & thought:true.
        let neon_turn =
            signed_assistant_turn("gemini-4-neon", "google", API_GOOGLE_GENERATIVE_AI, "bmVv");
        for system_prompt in [
            Some("shared prompt".to_string()),
            Some("helium prompt".to_string()),
        ] {
            let replay = convert_messages(
                &helium,
                &Context {
                    system_prompt,
                    messages: vec![neon_turn.clone(), ok_tool_result("call_1")],
                    tools: None,
                },
            );
            let parts = replay[0]["parts"].as_array().unwrap();
            assert_eq!(parts.len(), 3);
            assert_eq!(parts[0]["thought"], json!(true));
            assert_eq!(parts[0]["thoughtSignature"], json!("bmVvdGhpbms="));
            assert_eq!(parts[1]["thoughtSignature"], json!("bmVvY2FsbA=="));
            assert_eq!(parts[2]["text"], json!(""));
            assert_eq!(parts[2]["thoughtSignature"], json!("bmVvZW1wdHk="));
        }

        // Switching back Neon -> Helium -> Neon preserves both turns' signatures.
        let helium_turn =
            signed_assistant_turn("gemini-helium", "google", API_GOOGLE_GENERATIVE_AI, "aGVs");
        let roundtrip = convert_messages(
            &neon,
            &Context {
                system_prompt: Some("neon prompt".into()),
                messages: vec![
                    neon_turn,
                    ok_tool_result("call_1"),
                    helium_turn,
                    ok_tool_result("call_1"),
                ],
                tools: None,
            },
        );
        assert_eq!(
            roundtrip[0]["parts"][1]["thoughtSignature"],
            json!("bmVvY2FsbA==")
        );
        assert_eq!(roundtrip[2]["parts"][0]["thought"], json!(true));
        assert_eq!(
            roundtrip[2]["parts"][1]["thoughtSignature"],
            json!("aGVsY2FsbA==")
        );

        // Carbon -> Hydrogen also preserves signatures and thought markers.
        let carbon_turn = signed_assistant_turn(
            "gemini-4-carbon",
            "google",
            API_GOOGLE_GENERATIVE_AI,
            "Y2Fy",
        );
        let ch_replay = convert_messages(
            &hydrogen,
            &Context {
                system_prompt: None,
                messages: vec![carbon_turn, ok_tool_result("call_1")],
                tools: None,
            },
        );
        assert_eq!(ch_replay[0]["parts"][0]["thought"], json!(true));
        assert_eq!(
            ch_replay[0]["parts"][1]["thoughtSignature"],
            json!("Y2FyY2FsbA==")
        );
        assert_eq!(carbon.provider, hydrogen.provider);

        // Gemini 2.5 <-> Gemini 4 also preserves signatures and thought markers.
        let flash25 = native_google_model("gemini-2.5-flash", "google", API_GOOGLE_GENERATIVE_AI);
        let neon_to_25 = convert_messages(
            &flash25,
            &Context {
                system_prompt: None,
                messages: vec![
                    signed_assistant_turn(
                        "gemini-4-neon",
                        "google",
                        API_GOOGLE_GENERATIVE_AI,
                        "bmVv",
                    ),
                    ok_tool_result("call_1"),
                ],
                tools: None,
            },
        );
        assert_eq!(neon_to_25[0]["parts"][0]["thought"], json!(true));
        assert_eq!(
            neon_to_25[0]["parts"][1]["thoughtSignature"],
            json!("bmVvY2FsbA==")
        );
    }

    #[test]
    fn custom_gemini_stub_without_reasoning_flag_still_preserves_thoughts() {
        let mut custom_helium =
            native_google_model("gemini-helium", "google", API_GOOGLE_GENERATIVE_AI);
        custom_helium.reasoning = false;
        let neon_to_custom = convert_messages(
            &custom_helium,
            &Context {
                system_prompt: None,
                messages: vec![
                    signed_assistant_turn(
                        "gemini-4-neon",
                        "google",
                        API_GOOGLE_GENERATIVE_AI,
                        "bmVv",
                    ),
                    ok_tool_result("call_1"),
                ],
                tools: None,
            },
        );
        assert_eq!(neon_to_custom[0]["parts"][0]["thought"], json!(true));
        assert_eq!(
            neon_to_custom[0]["parts"][1]["thoughtSignature"],
            json!("bmVvY2FsbA==")
        );
    }

    #[test]
    fn cross_provider_cross_api_and_non_gemini_switches_still_strip_signatures() {
        let neon_turn = signed_assistant_turn(
            "gemini-4-neon",
            "google-a",
            API_GOOGLE_GENERATIVE_AI,
            "bmVv",
        );

        let cases = [
            native_google_model("gemini-helium", "google-b", API_GOOGLE_GENERATIVE_AI),
            native_google_model("gemini-helium", "google-a", API_GOOGLE_VERTEX),
            native_google_model("claude-sonnet-4", "google-a", API_GOOGLE_GENERATIVE_AI),
            native_google_model("gemma-4-31b-it", "google-a", API_GOOGLE_GENERATIVE_AI),
            native_google_model("gemini-1.5-flash", "google-a", API_GOOGLE_GENERATIVE_AI),
            native_google_model("gemini-2.0-flash", "google-a", API_GOOGLE_GENERATIVE_AI),
            native_google_model(
                "gemini-2.0-flash-lite",
                "google-a",
                API_GOOGLE_GENERATIVE_AI,
            ),
            native_google_model("gemini-2-flash", "google-a", API_GOOGLE_GENERATIVE_AI),
            native_google_model(
                "gemini-live-2.0-flash",
                "google-a",
                API_GOOGLE_GENERATIVE_AI,
            ),
        ];
        for target in cases {
            let replay = convert_messages(
                &target,
                &Context {
                    system_prompt: None,
                    messages: vec![neon_turn.clone(), ok_tool_result("call_1")],
                    tools: None,
                },
            );
            let parts = replay[0]["parts"].as_array().unwrap();
            assert_eq!(
                parts.len(),
                2,
                "empty signed text must drop for {}",
                target.id
            );
            assert!(
                parts[0].get("thought").is_none(),
                "thought marker stripped for {}",
                target.id
            );
            assert!(
                parts[0].get("thoughtSignature").is_none(),
                "thinking sig stripped for {}",
                target.id
            );
            assert!(
                parts[1].get("thoughtSignature").is_none(),
                "toolCall sig stripped for {}",
                target.id
            );
        }
    }
}
