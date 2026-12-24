//! `OpenAI` Completions conversion: reasoning-details signatures, messages, and tools.

use serde_json::{json, Map, Value};

use crate::models::{calculate_cost, CostOverrides};
use crate::providers::openai_completions::{
    decode_reasoning_details, decode_tool_call_extra_content, ResolvedCompat,
};
use crate::providers::tool_result_metadata::ToolResultMetadata;
use crate::providers::transform_messages::transform_messages_with_normalizer;
use crate::types::{
    AssistantContent, Context, MessageExt, Model, ModelInput, StopReason, TextContent,
    ThinkingContent, Tool, ToolCall, Usage, UsageCost, UserMessageContent, UserOrToolContent,
};
use crate::utils_inner::sanitize_unicode::sanitize_surrogates;

/// Convert a conversation into Chat Completions `messages` params, including tool-result bridging
/// and image replay.
// Long by design: mirrors the provider's stream shape.
#[allow(clippy::too_many_lines)]
pub fn convert_messages(model: &Model, context: &Context, compat: &ResolvedCompat) -> Vec<Value> {
    use crate::types::Message;
    let mut params: Vec<Value> = Vec::new();

    let transformed = transform_messages_with_normalizer(
        &context.messages,
        model,
        !compat.supports_tool_result_metadata,
        &|id, model, _| Some(normalize_tool_call_id(id, model)),
    );

    if let Some(system_prompt) = &context.system_prompt {
        let use_developer_role = model.reasoning && compat.supports_developer_role;
        let role = if use_developer_role {
            "developer"
        } else {
            "system"
        };
        params.push(json!({
            "role": role,
            "content": sanitize_surrogates(system_prompt),
        }));
    }

    let mut last_role: Option<&'static str> = None;
    let mut index = 0usize;
    while index < transformed.len() {
        let msg = &transformed[index];
        // Some providers don't allow user messages directly after tool results.
        if compat.requires_assistant_after_tool_result
            && last_role == Some("toolResult")
            && matches!(msg, Message::User(_))
        {
            params.push(json!({
                "role": "assistant",
                "content": "I have processed the tool results.",
            }));
        }

        match msg {
            Message::User(user) => match &user.content {
                UserMessageContent::Text(text) => params.push(json!({
                    "role": "user",
                    "content": sanitize_surrogates(text),
                })),
                UserMessageContent::Blocks(blocks) => {
                    let content_blocks: Vec<Value> = blocks
                        .iter()
                        .map(|item| match crate::types::user_block_payload(item) {
                            crate::types::UserBlockPayload::Text(text) => json!({
                                "type": "text",
                                "text": sanitize_surrogates(text),
                            }),
                            crate::types::UserBlockPayload::Image { data, mime_type } => json!({
                                "type": "image_url",
                                "image_url": { "url": format!("data:{mime_type};base64,{data}") },
                            }),
                            crate::types::UserBlockPayload::Video { data, mime_type } => json!({
                                "type": "video_url",
                                "video_url": { "url": format!("data:{mime_type};base64,{data}") },
                            }),
                            crate::types::UserBlockPayload::Opaque(json) => json!({
                                "type": "text",
                                "text": sanitize_surrogates(&json),
                            }),
                        })
                        .collect();
                    if content_blocks.is_empty() {
                        index += 1;
                        continue;
                    }
                    params.push(json!({
                        "role": "user",
                        "content": content_blocks,
                    }));
                }
            },
            Message::Assistant(assistant) => {
                let mut assistant_msg = Map::new();
                assistant_msg.insert("role".into(), json!("assistant"));
                // Some providers don't accept null content; use empty string instead.
                assistant_msg.insert(
                    "content".into(),
                    if compat.requires_assistant_after_tool_result {
                        json!("")
                    } else {
                        Value::Null
                    },
                );

                let text_blocks: Vec<&TextContent> = assistant
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        AssistantContent::Text(text) if !text.text.trim().is_empty() => Some(text),
                        _ => None,
                    })
                    .collect();
                let assistant_text = text_blocks
                    .iter()
                    .map(|block| sanitize_surrogates(&block.text))
                    .collect::<String>();

                let replay_reasoning_details: Vec<Value> = assistant
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        AssistantContent::Thinking(thinking) => {
                            decode_reasoning_details(thinking.thinking_signature.as_deref())
                        }
                        _ => None,
                    })
                    .flatten()
                    .collect();
                if !replay_reasoning_details.is_empty() {
                    assistant_msg
                        .insert("reasoning_details".into(), json!(replay_reasoning_details));
                }

                let non_empty_thinking_blocks: Vec<&ThinkingContent> = assistant
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        AssistantContent::Thinking(thinking)
                            if decode_reasoning_details(thinking.thinking_signature.as_deref())
                                .is_none()
                                && !thinking.thinking.trim().is_empty() =>
                        {
                            Some(thinking)
                        }
                        _ => None,
                    })
                    .collect();

                if !non_empty_thinking_blocks.is_empty() {
                    if compat.requires_thinking_as_text {
                        let thinking_text = non_empty_thinking_blocks
                            .iter()
                            .map(|block| sanitize_surrogates(&block.thinking))
                            .collect::<Vec<_>>()
                            .join("\n\n");
                        assistant_msg.insert(
                            "content".into(),
                            json!([{
                                "type": "text",
                                "text": thinking_text,
                            }]),
                        );
                        for block in &text_blocks {
                            assistant_msg["content"]
                                .as_array_mut()
                                .expect("content is an array")
                                .push(json!({
                                    "type": "text",
                                    "text": sanitize_surrogates(&block.text),
                                }));
                        }
                    } else {
                        // Always send assistant text as a plain string.
                        if !assistant_text.is_empty() {
                            assistant_msg.insert("content".into(), json!(assistant_text));
                        }

                        let reasoning_text = non_empty_thinking_blocks
                            .iter()
                            .map(|block| sanitize_surrogates(&block.thinking))
                            .collect::<Vec<_>>()
                            .join("\n");
                        let reasoning_field =
                            if compat.requires_reasoning_content_on_assistant_messages {
                                Some("reasoning_content")
                            } else {
                                non_empty_thinking_blocks[0]
                                    .thinking_signature
                                    .as_deref()
                                    .or(model.reasoning.then_some("reasoning_content"))
                            };
                        match reasoning_field {
                            Some(field) => {
                                assistant_msg.insert(field.to_string(), json!(reasoning_text));
                            }
                            None => {
                                assistant_msg.insert(
                                    "content".into(),
                                    if assistant_text.is_empty() {
                                        json!(reasoning_text)
                                    } else {
                                        json!(format!("{reasoning_text}\n\n{assistant_text}"))
                                    },
                                );
                            }
                        }
                    }
                } else if !assistant_text.is_empty() {
                    assistant_msg.insert("content".into(), json!(assistant_text));
                }

                let tool_calls: Vec<&ToolCall> = assistant
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        AssistantContent::ToolCall(tool_call) => Some(tool_call),
                        _ => None,
                    })
                    .collect();
                if !tool_calls.is_empty() {
                    assistant_msg.insert(
                        "tool_calls".into(),
                        json!(tool_calls
                            .iter()
                            .map(|tool_call| {
                                let mut serialized = json!({
                                    "id": tool_call.id,
                                    "type": "function",
                                    "function": {
                                        "name": tool_call.name,
                                        "arguments": serde_json::Value::Object(tool_call.arguments.clone()).to_string(),
                                    },
                                });
                                if let Some(extra_content) = decode_tool_call_extra_content(
                                    tool_call.thought_signature.as_deref(),
                                ) {
                                    if let Some(obj) = serialized.as_object_mut() {
                                        obj.insert("extra_content".into(), extra_content);
                                    }
                                }
                                serialized
                            })
                            .collect::<Vec<_>>()),
                    );
                    let reasoning_details: Vec<Value> = tool_calls
                        .iter()
                        .filter_map(|tool_call| {
                            let signature = tool_call.thought_signature.as_deref()?;
                            if decode_tool_call_extra_content(Some(signature)).is_some() {
                                return None;
                            }
                            serde_json::from_str(signature).ok()
                        })
                        .collect();
                    if !reasoning_details.is_empty() && replay_reasoning_details.is_empty() {
                        assistant_msg.insert("reasoning_details".into(), json!(reasoning_details));
                    }
                }
                if compat.requires_reasoning_content_on_assistant_messages
                    && model.reasoning
                    && !assistant_msg.contains_key("reasoning_content")
                {
                    assistant_msg.insert("reasoning_content".into(), json!(""));
                }
                if !replay_reasoning_details.is_empty()
                    && assistant_msg.get("content") == Some(&Value::Null)
                    && !assistant_msg.contains_key("tool_calls")
                {
                    assistant_msg.insert("content".into(), json!(""));
                }
                // Reasoning-only turns can hit the output limit before any answer or tool call.
                let content_value = assistant_msg.get("content");
                let has_content = match content_value {
                    Some(Value::Null) | None => false,
                    Some(Value::String(text)) => !text.is_empty(),
                    Some(Value::Array(array)) => !array.is_empty(),
                    Some(_) => true,
                };
                if !has_content
                    && !assistant_msg.contains_key("tool_calls")
                    && replay_reasoning_details.is_empty()
                    && non_empty_thinking_blocks.is_empty()
                {
                    index += 1;
                    continue;
                }
                params.push(Value::Object(assistant_msg));
            }
            Message::ToolResult(_) => {
                let mut image_blocks: Vec<Value> = Vec::new();
                let mut video_blocks: Vec<Value> = Vec::new();
                let mut j = index;
                while j < transformed.len() {
                    let Message::ToolResult(tool_msg) = &transformed[j] else {
                        break;
                    };

                    let text_result = tool_msg
                        .content
                        .iter()
                        .filter_map(|block| match block {
                            UserOrToolContent::Text(text) => Some(text.text.clone()),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    let has_images = tool_msg
                        .content
                        .iter()
                        .any(|block| matches!(block, UserOrToolContent::Image(_)));
                    let has_videos = tool_msg
                        .content
                        .iter()
                        .any(|block| matches!(block, UserOrToolContent::Video(_)));

                    let has_text = !text_result.is_empty();
                    let mut tool_result_msg = Map::new();
                    tool_result_msg.insert("role".into(), json!("tool"));
                    tool_result_msg.insert(
                        "content".into(),
                        json!(sanitize_surrogates(if has_text {
                            text_result.as_str()
                        } else if has_images {
                            "(see attached image)"
                        } else if has_videos {
                            "(see attached video)"
                        } else {
                            ""
                        })),
                    );
                    tool_result_msg.insert("tool_call_id".into(), json!(tool_msg.tool_call_id));
                    if compat.requires_tool_result_name && !tool_msg.tool_name.is_empty() {
                        tool_result_msg.insert("name".into(), json!(tool_msg.tool_name));
                    }
                    if compat.supports_tool_result_metadata {
                        if let Some(metadata) = ToolResultMetadata::from_message(tool_msg) {
                            tool_result_msg.insert("metadata".into(), metadata.to_json());
                        }
                    }
                    params.push(Value::Object(tool_result_msg));

                    if has_images
                        && model
                            .input
                            .iter()
                            .any(|mode| matches!(mode, ModelInput::Image))
                    {
                        for block in &tool_msg.content {
                            if let UserOrToolContent::Image(image) = block {
                                image_blocks.push(json!({
                                    "type": "image_url",
                                    "image_url": { "url": format!("data:{};base64,{}", image.mime_type, image.data) },
                                }));
                            }
                        }
                    }
                    if has_videos
                        && model
                            .input
                            .iter()
                            .any(|mode| matches!(mode, ModelInput::Video))
                    {
                        for block in &tool_msg.content {
                            if let UserOrToolContent::Video(video) = block {
                                video_blocks.push(json!({
                                    "type": "video_url",
                                    "video_url": { "url": format!("data:{};base64,{}", video.mime_type, video.data) },
                                }));
                            }
                        }
                    }
                    j += 1;
                }

                index = j;
                if image_blocks.is_empty() && video_blocks.is_empty() {
                    last_role = Some("toolResult");
                } else {
                    if compat.requires_assistant_after_tool_result {
                        params.push(json!({
                            "role": "assistant",
                            "content": "I have processed the tool results.",
                        }));
                    }
                    let mut content_items = vec![json!({
                        "type": "text",
                        "text": if video_blocks.is_empty() {
                            "Attached image(s) from tool result:"
                        } else {
                            "Attached media from tool result:"
                        },
                    })];
                    content_items.extend(image_blocks);
                    content_items.extend(video_blocks);
                    params.push(json!({
                        "role": "user",
                        "content": content_items,
                    }));
                    last_role = Some("user");
                }
                continue;
            }
        }

        last_role = Some(msg.role());
        index += 1;
    }

    params
}

/// Normalize a tool call ID for providers that reject long/pipe-separated IDs.
pub fn normalize_tool_call_id(id: &str, model: &Model) -> String {
    if id.contains('|') {
        let call_id = id.split('|').next().unwrap_or("");
        call_id
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .take(40)
            .collect()
    } else if model.provider == "openai" {
        id.chars().take(40).collect()
    } else {
        id.to_string()
    }
}

pub fn convert_tools(tools: &[Tool], compat: &ResolvedCompat) -> Vec<Value> {
    tools
        .iter()
        .map(|tool| {
            let mut function = Map::new();
            function.insert("name".into(), json!(tool.name));
            function.insert("description".into(), json!(tool.description));
            function.insert("parameters".into(), tool.parameters.clone());
            // Only include strict if provider supports it. Some reject unknown fields.
            if compat.supports_strict_mode {
                function.insert("strict".into(), json!(false));
            }
            json!({
                "type": "function",
                "function": Value::Object(function),
            })
        })
        .collect()
}

/// Whether the usage object carries the `OpenRouter` usage-accounting fields (`cost`,
/// `is_byok`, `cost_details`). Their presence marks the response as the `OpenRouter` (or a
/// gateway-forwarded) usage API, whose documented shape treats `cached_tokens` and
/// `cache_write_tokens` as independent counters.
fn openrouter_usage_fields(raw_usage: &Value) -> bool {
    raw_usage.get("cost").is_some()
        || raw_usage.get("is_byok").is_some()
        || raw_usage.get("cost_details").is_some()
}

pub(crate) fn parse_chunk_usage(
    raw_usage: &Value,
    model: &Model,
    cache_write_cost: Option<f64>,
) -> Usage {
    let get_u64 = |value: &Value| value.as_u64().unwrap_or(0);
    let prompt_tokens = raw_usage.get("prompt_tokens").map_or(0, get_u64);
    let reported_cached_tokens = raw_usage
        .get("prompt_tokens_details")
        .and_then(|details| details.get("cached_tokens"))
        .map(get_u64)
        .or_else(|| raw_usage.get("prompt_cache_hit_tokens").map(get_u64))
        .unwrap_or(0);
    let cache_write_tokens = raw_usage
        .get("prompt_tokens_details")
        .and_then(|details| details.get("cache_write_tokens"))
        .map_or(0, get_u64);

    // Normalize to the provider-layer usage accounting semantics:
    // - cacheRead: hits from cache created by previous requests only
    // - cacheWrite: tokens written to cache in this request
    // OpenRouter documents cached_tokens (reads) and cache_write_tokens as independent counters,
    // both included in prompt_tokens (#4454). Other gateways fold current writes into
    // cached_tokens. The two shapes overlap arithmetically: a folded report also fits the
    // independent one whenever the writes do not exceed the uncached prompt, so arithmetic
    // alone cannot classify it. Read the counters as independent only with positive evidence:
    // the folded shape is impossible (a folded count includes the writes, so cached_tokens <
    // cache_write_tokens cannot be folded), or the response carries OpenRouter's
    // usage-accounting fields (cost / is_byok / cost_details), whose documented counter shape
    // is the independent one. Otherwise unfold writes from the read count, which never bills
    // the written tokens as reads.
    let independent_counters = reported_cached_tokens < cache_write_tokens
        || (reported_cached_tokens
            .checked_add(cache_write_tokens)
            .is_some_and(|reads_and_writes| reads_and_writes <= prompt_tokens)
            && openrouter_usage_fields(raw_usage));
    let cache_read_tokens = if independent_counters {
        reported_cached_tokens
    } else {
        reported_cached_tokens.saturating_sub(cache_write_tokens)
    };

    let input = prompt_tokens
        .saturating_sub(cache_read_tokens)
        .saturating_sub(cache_write_tokens);
    // OpenAI completion_tokens already includes reasoning_tokens.
    let output_tokens = raw_usage.get("completion_tokens").map_or(0, get_u64);
    let mut usage = Usage {
        input,
        output: output_tokens,
        cache_read: cache_read_tokens,
        cache_write: cache_write_tokens,
        total_tokens: input + output_tokens + cache_read_tokens + cache_write_tokens,
        cost: UsageCost::default(),
    };
    calculate_cost(
        model,
        &mut usage,
        cache_write_cost
            .map(|cache_write| CostOverrides {
                cache_write: Some(cache_write),
            })
            .as_ref(),
    );
    // A provider that reports `usage.cost` (OpenRouter, and gateways such as LiteLLM in front of
    // it) already priced the request at the endpoint and service tier that served it
    // (https://openrouter.ai/docs/api-reference/overview). Trust it over the catalog-rate
    // estimate, whichever provider it came through, scaling the component breakdown to match.
    let reported_cost = reported_cost(raw_usage);
    // Token counts sit far below f64's 2^53 exact-integer range; the cost apportioning math is f64 by design.
    #[allow(clippy::cast_precision_loss)]
    if let Some(reported_cost) = reported_cost {
        if usage.cost.total.as_f64() > 0.0 {
            let scale = reported_cost / usage.cost.total.as_f64();
            usage.cost.input = (usage.cost.input.as_f64() * scale).into();
            usage.cost.output = (usage.cost.output.as_f64() * scale).into();
            usage.cost.cache_read = (usage.cost.cache_read.as_f64() * scale).into();
            usage.cost.cache_write = (usage.cost.cache_write.as_f64() * scale).into();
        } else if usage.total_tokens > 0 {
            // No catalog rates to apportion by: attribute by token counts instead.
            let total_tokens = usage.total_tokens as f64;
            usage.cost.input = (reported_cost * usage.input as f64 / total_tokens).into();
            usage.cost.output = (reported_cost * usage.output as f64 / total_tokens).into();
            usage.cost.cache_read = (reported_cost * usage.cache_read as f64 / total_tokens).into();
            usage.cost.cache_write =
                (reported_cost * usage.cache_write as f64 / total_tokens).into();
        }
        usage.cost.total = reported_cost.into();
    }
    usage
}

/// The user's real spend as reported in `usage`, or `None` to keep the catalog estimate. The
/// field follows `OpenRouter`'s shape, which gateways forward or reproduce: `usage.cost` only
/// carries what was charged to the account's credits, so for BYOK requests (just `OpenRouter`'s
/// fee) real spend is the upstream provider's bill plus that fee. A missing cost, or a cost of 0
/// (which can mean not-billed-via-credits, e.g. `:free` endpoints, rather than free), keeps the
/// catalog estimate.
fn reported_cost(raw_usage: &Value) -> Option<f64> {
    let credits = raw_usage
        .get("cost")
        .and_then(Value::as_f64)
        .filter(|cost| *cost > 0.0);
    if raw_usage.get("is_byok").and_then(Value::as_bool) == Some(true) {
        let upstream = raw_usage
            .get("cost_details")
            .and_then(|details| details.get("upstream_inference_cost"))
            .and_then(Value::as_f64);
        return upstream
            .filter(|upstream| *upstream > 0.0)
            .map(|upstream| upstream + credits.unwrap_or(0.0));
    }
    credits
}

pub(crate) fn map_stop_reason(reason: &str) -> (StopReason, Option<String>) {
    match reason {
        "stop" | "end" => (StopReason::Stop, None),
        "length" => (StopReason::Length, None),
        "function_call" | "tool_calls" => (StopReason::ToolUse, None),
        "content_filter" => (
            StopReason::Error,
            Some("Provider finish_reason: content_filter".to_string()),
        ),
        "network_error" => (
            StopReason::Error,
            Some("Provider finish_reason: network_error".to_string()),
        ),
        other => (
            StopReason::Error,
            Some(format!("Provider finish_reason: {other}")),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{ModelCost, ModelInput};
    use pa_types::JsNumber;

    fn model(provider: &str, input: f64, output: f64) -> Model {
        Model {
            id: "m".into(),
            name: "m".into(),
            api: "openai-completions".into(),
            provider: provider.into(),
            base_url: "http://localhost".into(),
            reasoning: false,
            thinking_level_map: None,
            input: vec![ModelInput::Text],
            cost: ModelCost {
                input: JsNumber::from(input),
                output: JsNumber::from(output),
                cache_read: JsNumber::from(0.0),
                cache_write: JsNumber::from(0.0),
            },
            context_window: 128_000,
            max_tokens: 8192,
            max_tokens_explicit: false,
            featured: None,
            headers: None,
            compat: None,
            serving: None,
        }
    }

    #[test]
    fn reasoning_only_turn_survives_replay() {
        let model = model("prime-inference", 0.0, 0.0);
        for field in crate::providers::openai_completions::REASONING_FIELDS {
            let mut output = crate::event_stream::initial_assistant_message(
                &model.api,
                &model.provider,
                &model.id,
            );
            output.content = vec![AssistantContent::Thinking(ThinkingContent {
                thinking: "Unfinished reasoning.".into(),
                thinking_signature: Some(field.into()),
                redacted: None,
                rest: Map::default(),
            })];
            output.stop_reason = StopReason::Length;
            let replay = convert_messages(
                &model,
                &Context {
                    system_prompt: None,
                    messages: vec![crate::types::Message::Assistant(output)],
                    tools: None,
                },
                &crate::providers::openai_completions::get_compat(&model),
            );
            assert_eq!(
                replay,
                vec![json!({
                    "role": "assistant", "content": null, field: "Unfinished reasoning."
                })]
            );
        }
    }

    enum ByokBilling {
        NotByok,
        FeeOnly,
        WithUpstreamBill(f64),
    }

    // Test-only helper; adapting its signature and call sites would churn test fixtures.
    #[allow(clippy::needless_pass_by_value)]
    fn raw_usage(cost: f64, byok: ByokBilling) -> Value {
        let mut raw = json!({
            "prompt_tokens": 50_000,
            "completion_tokens": 50_000,
            "total_tokens": 100_000,
            "cost": cost,
        });
        match byok {
            ByokBilling::NotByok => {}
            ByokBilling::FeeOnly => raw["is_byok"] = json!(true),
            ByokBilling::WithUpstreamBill(upstream) => {
                raw["is_byok"] = json!(true);
                raw["cost_details"] = json!({ "upstream_inference_cost": upstream });
            }
        }
        raw
    }

    #[test]
    fn openrouter_byok_upstream_cost_replaces_catalog_estimate() {
        let priced = model("openrouter", 0.5, 0.5);
        // Credits charged by OpenRouter plus the upstream provider's bill.
        let usage = parse_chunk_usage(
            &raw_usage(0.003, ByokBilling::WithUpstreamBill(0.2)),
            &priced,
            None,
        );
        assert!((usage.cost.input.as_f64() - 0.1015).abs() < 1e-9);
        assert!((usage.cost.output.as_f64() - 0.1015).abs() < 1e-9);
        assert!((usage.cost.total.as_f64() - 0.203).abs() < 1e-9);

        // BYOK credits without the upstream bill are only OpenRouter's fee, and a cost of 0 can
        // mean not billed via credits (:free endpoints): both keep the catalog estimate.
        for raw in [
            raw_usage(0.003, ByokBilling::FeeOnly),
            raw_usage(0.0, ByokBilling::NotByok),
        ] {
            let usage = parse_chunk_usage(&raw, &priced, None);
            assert!((usage.cost.total.as_f64() - 0.05).abs() < 1e-9);
        }

        // Without catalog rates the reported cost is apportioned by tokens.
        let unpriced = model("openrouter", 0.0, 0.0);
        let raw = json!({"prompt_tokens": 40_000, "completion_tokens": 10_000, "total_tokens": 50_000, "cost": 0.15});
        let usage = parse_chunk_usage(&raw, &unpriced, None);
        assert!((usage.cost.input.as_f64() - 0.12).abs() < 1e-9);
        assert!((usage.cost.output.as_f64() - 0.03).abs() < 1e-9);
        assert!((usage.cost.cache_read.as_f64() - 0.0).abs() < 1e-9);
        assert!((usage.cost.total.as_f64() - 0.15).abs() < 1e-9);
    }

    /// Discussion #3483: a gateway in front of `OpenRouter` (e.g. `LiteLLM`) reports the same
    /// `usage.cost`; it replaces the catalog estimate whatever the provider is called.
    #[test]
    fn any_provider_uses_its_reported_cost() {
        let priced = model("litellm", 0.5, 0.5);
        let usage = parse_chunk_usage(&raw_usage(0.07, ByokBilling::NotByok), &priced, None);
        assert!((usage.cost.input.as_f64() - 0.035).abs() < 1e-9);
        assert!((usage.cost.output.as_f64() - 0.035).abs() < 1e-9);
        assert!((usage.cost.total.as_f64() - 0.07).abs() < 1e-9);
    }

    fn video_context(model: &Model, role: &str) -> Context {
        let video = json!({"type": "video", "data": "AAAA", "mimeType": "video/mp4"});
        let mut messages = Vec::new();
        if role == "toolResult" {
            let mut assistant = crate::event_stream::initial_assistant_message(
                &model.api,
                &model.provider,
                &model.id,
            );
            assistant.content = vec![AssistantContent::ToolCall(ToolCall {
                id: "call_1".into(),
                name: "python_repl".into(),
                arguments: Map::default(),
                thought_signature: None,
                rest: Map::default(),
            })];
            assistant.stop_reason = StopReason::ToolUse;
            messages.push(crate::types::Message::Assistant(assistant));
        }
        messages.push(
            serde_json::from_value(json!({
                "role": role, "toolCallId": "call_1", "toolName": "python_repl", "isError": false,
                "content": [{"type": "text", "text": "Watch clip"}, video], "timestamp": 1,
            }))
            .expect("video message"),
        );
        Context {
            system_prompt: None,
            messages,
            tools: None,
        }
    }

    #[test]
    fn video_is_serialized_from_user_and_tool_result_messages() {
        let mut model = model("intercept", 0.0, 0.0);
        model.input.push(ModelInput::Video);
        for role in ["user", "toolResult"] {
            let params = convert_messages(
                &model,
                &video_context(&model, role),
                &crate::providers::openai_completions::get_compat(&model),
            );
            let mut content = vec![
                json!({"type": "text", "text": "Watch clip"}),
                json!({"type": "video_url", "video_url": {"url": "data:video/mp4;base64,AAAA"}}),
            ];
            if role == "toolResult" {
                assert_eq!(
                    params[params.len() - 2],
                    json!({
                        "role": "tool", "content": "Watch clip", "tool_call_id": "call_1",
                    })
                );
                content[0] = json!({"type": "text", "text": "Attached media from tool result:"});
            }
            assert_eq!(
                params.last(),
                Some(&json!({"role": "user", "content": content}))
            );
        }
    }

    #[test]
    fn videos_become_placeholders_without_declared_video_input() {
        let mut model = model("intercept", 0.0, 0.0);
        model.input.push(ModelInput::Image); // Image capability alone does not permit video.
        for role in ["user", "toolResult"] {
            let params = convert_messages(
                &model,
                &video_context(&model, role),
                &crate::providers::openai_completions::get_compat(&model),
            );
            let expected = if role == "user" {
                json!({"role": "user", "content": [
                    {"type": "text", "text": "Watch clip"},
                    {"type": "text", "text": "(video omitted: model does not support video)"}]})
            } else {
                json!({"role": "tool", "tool_call_id": "call_1",
                    "content": "Watch clip
(tool video omitted: model does not support video)"})
            };
            assert_eq!(params.last(), Some(&expected));
            assert!(!Value::Array(params).to_string().contains("video_url"));
        }
    }

    /// Tool-result execution metadata rides the content as a tag by default, and a `metadata`
    /// field beside clean content when the endpoint declares `supportsToolResultMetadata`.
    #[test]
    fn tool_result_execution_metadata_is_in_band_unless_declared_out_of_band() {
        let mut model = model("intercept", 0.0, 0.0);
        let mut context = video_context(&model, "toolResult");
        let crate::types::Message::ToolResult(result) = &mut context.messages[1] else {
            unreachable!();
        };
        result.content.truncate(1);
        result.details = Some(json!({"status": "ok", "durationMs": 42, "kernelRestarted": true}));

        let in_band = convert_messages(
            &model,
            &context,
            &crate::providers::openai_completions::get_compat(&model),
        );
        assert_eq!(
            in_band.last(),
            Some(&json!({
                "role": "tool", "tool_call_id": "call_1",
                "content": "Watch clip\n<tool_metadata status=\"ok\" duration=\"42ms\" lines=\"1\" kernel_restarted=\"true\"/>",
            }))
        );

        model.compat = Some(crate::types::ModelCompat::from_kind(
            crate::types::CompatKind::OpenAiCompletions(Box::new(
                crate::types::OpenAiCompletionsCompat {
                    supports_tool_result_metadata: Some(true),
                    ..Default::default()
                },
            )),
        ));
        let out_of_band = convert_messages(
            &model,
            &context,
            &crate::providers::openai_completions::get_compat(&model),
        );
        assert_eq!(
            out_of_band.last(),
            Some(&json!({
                "role": "tool", "tool_call_id": "call_1", "content": "Watch clip",
                "metadata": {"status": "ok", "duration_ms": 42, "lines": 1, "kernel_restarted": true},
            }))
        );
    }

    /// Discussion #4454: `OpenRouter` documents `cached_tokens` (reads) and `cache_write_tokens`
    /// as independent counters, both included in `prompt_tokens`. The parser must keep the
    /// reported read count instead of subtracting writes from it.
    #[test]
    fn independent_cache_counters_keep_reported_reads() {
        let priced = cache_priced_model();
        let raw = json!({
            "prompt_tokens": 12000,
            "completion_tokens": 100,
            "prompt_tokens_details": {"cached_tokens": 4000, "cache_write_tokens": 7000}
        });
        let usage = parse_chunk_usage(&raw, &priced, None);
        assert_eq!(
            (
                usage.input,
                usage.cache_read,
                usage.cache_write,
                usage.output,
                usage.total_tokens
            ),
            (1000, 4000, 7000, 100, 12100)
        );
        // $2/M ordinary + $0.10/M reads + $2.50/M writes = $0.01990 input-side.
        assert!((usage.cost.total.as_f64() - 0.019_9).abs() < 1e-12);
    }

    /// Discussion #4454: a gateway that folds current writes into `cached_tokens` cannot satisfy
    /// the independent shape (reads + writes would exceed `prompt_tokens`); it keeps the existing
    /// unfolding of writes from the read count.
    #[test]
    fn combined_cache_counters_still_unfold_writes() {
        let priced = cache_priced_model();
        // 11,000 combined reads+writes with 7,000 writes and only 100 ordinary input tokens.
        let raw = json!({
            "prompt_tokens": 11100,
            "completion_tokens": 100,
            "prompt_tokens_details": {"cached_tokens": 11000, "cache_write_tokens": 7000}
        });
        let usage = parse_chunk_usage(&raw, &priced, None);
        assert_eq!(
            (usage.input, usage.cache_read, usage.cache_write),
            (100, 4000, 7000)
        );
    }

    /// A gateway that folds current writes into `cached_tokens` still fits the independent
    /// arithmetic whenever the writes do not exceed the uncached prompt; without `OpenRouter`
    /// usage fields the counters must be unfolded so the writes are never billed as reads
    /// (cursor review on #4465).
    #[test]
    fn folded_counters_within_the_prompt_budget_unfold_writes() {
        let priced = cache_priced_model();
        // 10 combined reads+writes with 10 writes and 90 ordinary input tokens.
        let raw = json!({
            "prompt_tokens": 100,
            "completion_tokens": 10,
            "prompt_tokens_details": {"cached_tokens": 10, "cache_write_tokens": 10}
        });
        let usage = parse_chunk_usage(&raw, &priced, None);
        assert_eq!(
            (usage.input, usage.cache_read, usage.cache_write),
            (90, 0, 10)
        );
        // 90 ordinary + 10 written, nothing at the read rate: $0.000205 input-side.
        assert!((usage.cost.total.as_f64() - 0.000_205).abs() < 1e-12);
    }

    /// The same folded-looking numbers carry `OpenRouter` usage-accounting fields: its
    /// documented shape is independent, so the reported read count is kept as-is.
    #[test]
    fn openrouter_usage_fields_keep_independent_counters_within_the_budget() {
        let priced = cache_priced_model();
        let raw = json!({
            "prompt_tokens": 101_000,
            "completion_tokens": 50,
            "prompt_tokens_details": {"cached_tokens": 100_000, "cache_write_tokens": 1_000},
            "cost": 0.05
        });
        let usage = parse_chunk_usage(&raw, &priced, None);
        assert_eq!(
            (usage.input, usage.cache_read, usage.cache_write),
            (0, 100_000, 1_000)
        );
        // The reported cost replaces the catalog estimate.
        assert!((usage.cost.total.as_f64() - 0.05).abs() < 1e-12);
    }

    /// `OpenRouter`'s documented usage shape with cache writes and no reads: the written tokens
    /// stay inside `prompt_tokens`, so ordinary input is the remainder.
    #[test]
    fn cache_writes_without_reads_leave_ordinary_remainder() {
        let priced = cache_priced_model();
        let raw = json!({
            "prompt_tokens": 194,
            "completion_tokens": 2,
            "prompt_tokens_details": {"cached_tokens": 0, "cache_write_tokens": 100}
        });
        let usage = parse_chunk_usage(&raw, &priced, None);
        assert_eq!(
            (
                usage.input,
                usage.cache_read,
                usage.cache_write,
                usage.total_tokens
            ),
            (94, 0, 100, 196)
        );
    }

    /// Distinct input/read/write rates for the counter-normalization tests ($2 / $0.10 / $2.50
    /// per million tokens, output free).
    fn cache_priced_model() -> Model {
        Model {
            cost: crate::types::ModelCost {
                input: JsNumber::from(2.0),
                output: JsNumber::from(0.0),
                cache_read: JsNumber::from(0.1),
                cache_write: JsNumber::from(2.5),
            },
            ..model("openrouter", 0.0, 0.0)
        }
    }

    #[test]
    fn signatureless_and_cross_model_thinking_routes_to_reasoning_content_on_reasoning_models() {
        let mut target = cache_priced_model();
        target.id = "intellect-4".into();
        target.name = "INTELLECT-4".into();
        target.api = "openai-completions".into();
        target.provider = "prime-inference".into();
        target.reasoning = true;

        let make_assistant = |src_model: &str, src_prov: &str, src_api: &str, sig: Option<&str>| {
            crate::types::Message::Assistant(crate::types::AssistantMessage {
                content: vec![
                    AssistantContent::Thinking(ThinkingContent {
                        thinking: "STEP_BY_STEP_COT".into(),
                        thinking_signature: sig.map(str::to_string),
                        redacted: None,
                        rest: Map::default(),
                    }),
                    AssistantContent::Text(TextContent {
                        text: "Clean answer.".into(),
                        text_signature: None,
                        rest: Map::default(),
                    }),
                ],
                api: src_api.into(),
                provider: src_prov.into(),
                model: src_model.into(),
                response_id: None,
                response_model: None,
                usage: Usage::default(),
                stop_reason: StopReason::Stop,
                stop_reason_raw: None,
                error_message: None,
                diagnostics: None,
                timestamp: 1,
                rest: Map::default(),
            })
        };

        let ctx = Context {
            system_prompt: None,
            messages: vec![
                make_assistant("intellect-4", "prime-inference", "openai-completions", None),
                make_assistant(
                    "claude-opus-4-6",
                    "anthropic",
                    "anthropic-messages",
                    Some("foreign-sig"),
                ),
                make_assistant(
                    "glm-4.7",
                    "prime-inference",
                    "openai-completions",
                    Some("reasoning"),
                ),
            ],
            tools: None,
        };

        let mut compat = crate::providers::openai_completions::get_compat(&target);
        compat.requires_reasoning_content_on_assistant_messages = false;
        compat.requires_thinking_as_text = false;
        let out = convert_messages(&target, &ctx, &compat);
        assert_eq!(out.len(), 3);
        for msg in &out {
            assert_eq!(msg["content"], "Clean answer.");
            assert_eq!(msg["reasoning_content"], "STEP_BY_STEP_COT");
        }

        // Non-reasoning model preserves existing content fallback.
        let mut non_reasoning = target.clone();
        non_reasoning.reasoning = false;
        let out_non = convert_messages(&non_reasoning, &ctx, &compat);
        assert_eq!(out_non.len(), 3);
        assert!(out_non[0]["content"]
            .as_str()
            .unwrap()
            .contains("STEP_BY_STEP_COT"));
        assert!(out_non[0].get("reasoning_content").is_none());

        // requires_thinking_as_text preserves array text-block fallback.
        let mut compat_as_text = compat;
        compat_as_text.requires_thinking_as_text = true;
        let out_as_text = convert_messages(&target, &ctx, &compat_as_text);
        assert!(out_as_text[0]["content"].is_array());
        assert_eq!(out_as_text[0]["content"][0]["text"], "STEP_BY_STEP_COT");
    }
}
