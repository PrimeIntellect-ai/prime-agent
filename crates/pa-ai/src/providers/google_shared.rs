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
pub(crate) const GOOGLE_SERVER_TOOL_CALL_ID_KEY: &str = "googleServerToolCallId";

pub fn requires_tool_call_id(model_id: &str) -> bool {
    model_id.starts_with("claude-") || model_id.starts_with("gpt-oss-")
}

fn has_google_server_tool_call_id(tool_call: &crate::types::ToolCall) -> bool {
    !tool_call.id.is_empty()
        && tool_call
            .rest
            .get(GOOGLE_SERVER_TOOL_CALL_ID_KEY)
            .and_then(Value::as_bool)
            .unwrap_or(false)
}

fn get_gemini_major_version(model_id: &str) -> Option<u64> {
    let lower = model_id.to_lowercase();
    let stripped = lower.strip_prefix("gemini").map_or(lower.as_str(), |rest| {
        rest.strip_prefix("-live").unwrap_or(rest)
    });
    let digits = stripped.strip_prefix('-')?;
    let major: String = digits.chars().take_while(char::is_ascii_digit).collect();
    major.parse().ok()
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
    let mut pending_emitted_tool_call_ids: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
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
            Message::User(user) => {
                pending_emitted_tool_call_ids.clear();
                match &user.content {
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
                                crate::types::UserBlockPayload::Image { data, mime_type } => {
                                    json!({
                                        "inlineData": {
                                            "mimeType": mime_type,
                                            "data": data,
                                        },
                                    })
                                }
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
                }
            }
            Message::Assistant(assistant) => {
                pending_emitted_tool_call_ids.clear();
                let is_same_provider_and_api =
                    assistant.provider == model.provider && assistant.api == model.api;
                let is_same_provider_and_model =
                    assistant.provider == model.provider && assistant.model == model.id;
                let mut parts: Vec<Value> = Vec::new();

                for block in &assistant.content {
                    match block {
                        AssistantContent::Text(text) => {
                            let signature = resolve_thought_signature(
                                is_same_provider_and_model,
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
                                is_same_provider_and_model,
                                thinking.thinking_signature.as_deref(),
                            );
                            if thinking.thinking.trim().is_empty() && signature.is_none() {
                                continue;
                            }
                            // Only keep as thinking block if same provider AND same model;
                            // otherwise convert to plain text.
                            let mut part = Map::new();
                            if is_same_provider_and_model {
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
                            if requires_tool_call_id(&model.id)
                                || (is_same_provider_and_api
                                    && has_google_server_tool_call_id(tool_call))
                            {
                                function_call.insert("id".into(), json!(tool_call.id));
                                *pending_emitted_tool_call_ids
                                    .entry(tool_call.id.clone())
                                    .or_insert(0) += 1;
                            }
                            let mut part = Map::new();
                            part.insert("functionCall".into(), Value::Object(function_call));
                            if let Some(signature) = resolve_thought_signature(
                                is_same_provider_and_model,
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
                let matched_emitted_id = pending_emitted_tool_call_ids
                    .get_mut(&tool_result.tool_call_id)
                    .is_some_and(|remaining| {
                        if *remaining == 0 {
                            false
                        } else {
                            *remaining -= 1;
                            true
                        }
                    });
                if requires_tool_call_id(&model.id) || matched_emitted_id {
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

    #[test]
    fn function_response_omits_id_when_later_turn_reuses_earlier_emitted_id() {
        let model: Model = serde_json::from_value(json!({
            "id": "gemini-4-neon", "name": "Gemini",
            "api": "google-generative-ai", "provider": "google",
            "baseUrl": "https://example.invalid", "reasoning": true,
            "input": ["text"],
            "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0 },
            "contextWindow": 1_000_000, "maxTokens": 8192,
        }))
        .unwrap();
        let context: Context = serde_json::from_value(json!({ "messages": [
            {
                "role": "assistant",
                "content": [{
                    "type": "toolCall",
                    "id": "shared_id",
                    "name": "lookup",
                    "arguments": { "turn": 1 },
                    "googleServerToolCallId": true,
                }],
                "api": "google-generative-ai", "provider": "google", "model": "gemini-4-neon",
                "usage": crate::types::Usage::default(), "stopReason": "toolUse", "timestamp": 1,
            },
            {
                "role": "toolResult", "toolCallId": "shared_id", "toolName": "lookup",
                "content": [{ "type": "text", "text": "r1" }],
                "isError": false, "timestamp": 2,
            },
            {
                "role": "assistant",
                "content": [{
                    "type": "toolCall",
                    "id": "shared_id",
                    "name": "lookup",
                    "arguments": { "turn": 2 },
                    "googleServerToolCallId": true,
                }],
                "api": "google-generative-ai", "provider": "google-other", "model": "gemini-4-neon",
                "usage": crate::types::Usage::default(), "stopReason": "toolUse", "timestamp": 3,
            },
            {
                "role": "toolResult", "toolCallId": "shared_id", "toolName": "lookup",
                "content": [{ "type": "text", "text": "r2" }],
                "isError": false, "timestamp": 4,
            },
            {
                "role": "assistant",
                "content": [{
                    "type": "toolCall",
                    "id": "shared_id",
                    "name": "lookup",
                    "arguments": { "turn": 3 },
                }],
                "api": "google-generative-ai", "provider": "google", "model": "gemini-4-neon",
                "usage": crate::types::Usage::default(), "stopReason": "toolUse", "timestamp": 5,
            },
            {
                "role": "toolResult", "toolCallId": "shared_id", "toolName": "lookup",
                "content": [{ "type": "text", "text": "r3" }],
                "isError": false, "timestamp": 6,
            },
        ] }))
        .unwrap();

        let replay = convert_messages(&model, &context);
        assert_eq!(
            replay[0]["parts"][0]["functionCall"]["id"],
            json!("shared_id")
        );
        assert_eq!(
            replay[1]["parts"][0]["functionResponse"]["id"],
            json!("shared_id")
        );
        assert!(replay[2]["parts"][0]["functionCall"].get("id").is_none());
        assert!(replay[3]["parts"][0]["functionResponse"]
            .get("id")
            .is_none());
        assert!(replay[4]["parts"][0]["functionCall"].get("id").is_none());
        assert!(replay[5]["parts"][0]["functionResponse"]
            .get("id")
            .is_none());
    }

    #[test]
    fn function_response_emits_id_only_up_to_matching_emitted_call_count() {
        let model: Model = serde_json::from_value(json!({
            "id": "gemini-4-neon", "name": "Gemini",
            "api": "google-generative-ai", "provider": "google",
            "baseUrl": "https://example.invalid", "reasoning": true,
            "input": ["text"],
            "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0 },
            "contextWindow": 1_000_000, "maxTokens": 8192,
        }))
        .unwrap();
        let context: Context = serde_json::from_value(json!({ "messages": [
            {
                "role": "assistant",
                "content": [
                    { "type": "toolCall", "id": "dup_id", "name": "lookup", "arguments": {}, "googleServerToolCallId": true },
                    { "type": "toolCall", "id": "dup_id", "name": "lookup", "arguments": {} },
                ],
                "api": "google-generative-ai", "provider": "google", "model": "gemini-4-neon",
                "usage": crate::types::Usage::default(), "stopReason": "toolUse", "timestamp": 1,
            },
            {
                "role": "toolResult", "toolCallId": "dup_id", "toolName": "lookup",
                "content": [{ "type": "text", "text": "r1" }],
                "isError": false, "timestamp": 2,
            },
            {
                "role": "toolResult", "toolCallId": "dup_id", "toolName": "lookup",
                "content": [{ "type": "text", "text": "r2" }],
                "isError": false, "timestamp": 3,
            },
        ] }))
        .unwrap();

        let replay = convert_messages(&model, &context);
        assert_eq!(replay[0]["parts"][0]["functionCall"]["id"], json!("dup_id"));
        assert!(replay[0]["parts"][1]["functionCall"].get("id").is_none());
        assert_eq!(
            replay[1]["parts"][0]["functionResponse"]["id"],
            json!("dup_id")
        );
        assert!(replay[1]["parts"][1]["functionResponse"]
            .get("id")
            .is_none());
    }
}
