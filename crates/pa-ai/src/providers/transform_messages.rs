//! Message normalization shared by providers.

use std::collections::{HashMap, HashSet};

use serde_json::Map;

use crate::providers::tool_result_metadata::ToolResultMetadata;
use crate::types::{
    AssistantContent, AssistantMessage, Message, Model, ModelExt, StopReason, TextContent,
    ToolCall, ToolResultMessage, UserMessage, UserMessageContent, UserOrToolContent,
};

const NON_VISION_USER_IMAGE_PLACEHOLDER: &str = "(image omitted: model does not support images)";
const NON_VISION_TOOL_IMAGE_PLACEHOLDER: &str =
    "(tool image omitted: model does not support images)";
const NON_VIDEO_USER_VIDEO_PLACEHOLDER: &str = "(video omitted: model does not support video)";
const NON_VIDEO_TOOL_VIDEO_PLACEHOLDER: &str = "(tool video omitted: model does not support video)";

fn replace_images_with_placeholder(
    content: &[UserOrToolContent],
    placeholder: &str,
) -> Vec<UserOrToolContent> {
    let mut result: Vec<UserOrToolContent> = Vec::new();
    let mut previous_was_placeholder = false;
    for block in content {
        if let UserOrToolContent::Image(_) = block {
            if !previous_was_placeholder {
                result.push(UserOrToolContent::Text(TextContent {
                    text: placeholder.to_string(),
                    text_signature: None,
                    rest: Map::default(),
                }));
            }
            previous_was_placeholder = true;
            continue;
        }
        previous_was_placeholder =
            matches!(block, UserOrToolContent::Text(text) if text.text == placeholder);
        result.push(block.clone());
    }
    result
}

pub(crate) fn downgrade_unsupported_images(messages: &[Message], model: &Model) -> Vec<Message> {
    if model.supports_image_input() {
        return messages.to_vec();
    }
    messages
        .iter()
        .map(|msg| match msg {
            Message::User(user) => {
                let UserMessageContent::Blocks(blocks) = &user.content else {
                    return msg.clone();
                };
                Message::User(UserMessage {
                    content: UserMessageContent::Blocks(replace_images_with_placeholder(
                        blocks,
                        NON_VISION_USER_IMAGE_PLACEHOLDER,
                    )),
                    ..user.clone()
                })
            }
            Message::ToolResult(tool_result) => Message::ToolResult(ToolResultMessage {
                content: replace_images_with_placeholder(
                    &tool_result.content,
                    NON_VISION_TOOL_IMAGE_PLACEHOLDER,
                ),
                ..tool_result.clone()
            }),
            other @ Message::Assistant(_) => other.clone(),
        })
        .collect()
}

fn replace_videos_with_placeholder(
    content: &[UserOrToolContent],
    placeholder: &str,
) -> Vec<UserOrToolContent> {
    let mut result: Vec<UserOrToolContent> = Vec::new();
    let mut previous_was_placeholder = false;
    for block in content {
        if let UserOrToolContent::Video(_) = block {
            if !previous_was_placeholder {
                result.push(UserOrToolContent::Text(TextContent {
                    text: placeholder.to_string(),
                    text_signature: None,
                    rest: Map::default(),
                }));
            }
            previous_was_placeholder = true;
            continue;
        }
        previous_was_placeholder =
            matches!(block, UserOrToolContent::Text(text) if text.text == placeholder);
        result.push(block.clone());
    }
    result
}

/// Videos reach only models that declare `"video"` input; every other model gets a placeholder.
fn downgrade_unsupported_videos(messages: Vec<Message>, model: &Model) -> Vec<Message> {
    if model.supports_video_input() {
        return messages;
    }
    messages
        .iter()
        .map(|msg| match msg {
            Message::User(user) => {
                let UserMessageContent::Blocks(blocks) = &user.content else {
                    return msg.clone();
                };
                Message::User(UserMessage {
                    content: UserMessageContent::Blocks(replace_videos_with_placeholder(
                        blocks,
                        NON_VIDEO_USER_VIDEO_PLACEHOLDER,
                    )),
                    ..user.clone()
                })
            }
            Message::ToolResult(tool_result) => Message::ToolResult(ToolResultMessage {
                content: replace_videos_with_placeholder(
                    &tool_result.content,
                    NON_VIDEO_TOOL_VIDEO_PLACEHOLDER,
                ),
                ..tool_result.clone()
            }),
            other @ Message::Assistant(_) => other.clone(),
        })
        .collect()
}

/// A tool call without a function name: some gateways synthesize a
/// `tool_calls` entry from a model's native tool-call template and lose the
/// name (often the id too). Nothing can execute it, and strict providers
/// reject every request that replays it (`tool_calls[N] is missing a
/// function name`), which would leave the session failing on every turn.
fn is_unnamed_tool_call(tool_call: &ToolCall) -> bool {
    tool_call.name.trim().is_empty()
}

/// Name given to the calls of a turn whose every tool call came without a function name. Strict
/// providers accept it on replay, and the agent loop answers it with a `Tool unknown_tool not found`
/// error, so the model learns its call was malformed and can retry in the same turn.
pub(crate) const UNNAMED_TOOL_CALL: &str = "unknown_tool";

/// Repair the tool calls a provider streamed without a function name in a finished assistant
/// message, before it reaches the agent loop or the session file. A nameless call beside named
/// calls is dropped: the turn goes on through the named ones. When a tool-use turn has only
/// nameless calls, they are named [`UNNAMED_TOOL_CALL`] and given a stable id instead, so the turn
/// keeps going with an error result rather than ending silently.
pub(crate) fn repair_unnamed_tool_calls(output: &mut AssistantMessage) {
    let has_named_call = output.content.iter().any(
        |block| matches!(block, AssistantContent::ToolCall(tool_call) if !is_unnamed_tool_call(tool_call)),
    );
    if !has_named_call && output.stop_reason == StopReason::ToolUse {
        let timestamp = output.timestamp;
        for (index, block) in output.content.iter_mut().enumerate() {
            if let AssistantContent::ToolCall(tool_call) = block {
                tool_call.name = UNNAMED_TOOL_CALL.to_string();
                if tool_call.id.is_empty() {
                    tool_call.id = format!("call_unnamed_{timestamp}_{index}");
                }
            }
        }
        return;
    }
    output.content.retain(
        |block| !matches!(block, AssistantContent::ToolCall(tool_call) if is_unnamed_tool_call(tool_call)),
    );
}

type Normalizer<'a> = dyn Fn(&str, &Model, &AssistantMessage) -> Option<String> + 'a;

/// Tool-call ID normalization plus synthetic tool results for unanswered calls, dropping errored
/// assistant turns (TS `transformMessages`). Unnamed tool calls already stored in a session (written
/// before the stream dropped them) are stripped here, and their results go with them as orphans, so
/// a session poisoned by one replays again. With `in_band_tool_result_metadata`, each tool result
/// that carries execution metadata gets its [`ToolResultMetadata::tag`] appended to its text;
/// providers that send the metadata out of band pass `false`.
// Long by design: mirrors the provider's stream shape.
#[allow(clippy::too_many_lines)]
pub fn transform_messages_with_normalizer(
    messages: &[Message],
    model: &Model,
    in_band_tool_result_metadata: bool,
    normalize_tool_call_id: &Normalizer<'_>,
) -> Vec<Message> {
    let mut tool_call_id_map: HashMap<String, String> = HashMap::new();
    let image_aware =
        downgrade_unsupported_videos(downgrade_unsupported_images(messages, model), model);

    // `None` marks a dropped unnamed-only assistant turn: it still ends the previous turn's pending
    // calls, so its own results cannot be replayed against an earlier call that reused the id.
    let transformed: Vec<Option<Message>> = image_aware
        .iter()
        .map(|msg| match msg {
            Message::User(_) => Some(msg.clone()),
            Message::ToolResult(tool_result) => {
                let mut result = tool_result.clone();
                if let Some(normalized) = tool_call_id_map.get(&tool_result.tool_call_id) {
                    result.tool_call_id.clone_from(normalized);
                }
                if in_band_tool_result_metadata {
                    if let Some(metadata) = ToolResultMetadata::from_message(tool_result) {
                        metadata.append_tag(&mut result.content);
                    }
                }
                Some(Message::ToolResult(result))
            }
            Message::Assistant(assistant) => {
                let is_same_model = assistant.provider == model.provider
                    && assistant.api == model.api
                    && assistant.model == model.id;

                let transformed_content: Vec<AssistantContent> = assistant
                    .content
                    .iter()
                    .flat_map(|block| match block {
                        AssistantContent::Thinking(thinking) => {
                            let redacted = thinking.redacted.unwrap_or(false);
                            if redacted {
                                return if is_same_model {
                                    vec![block.clone()]
                                } else {
                                    vec![]
                                };
                            }
                            if is_same_model && thinking.thinking_signature.is_some() {
                                return vec![block.clone()];
                            }
                            if thinking.thinking.trim().is_empty() {
                                return vec![];
                            }
                            if is_same_model {
                                return vec![block.clone()];
                            }
                            if model.api == "openai-completions" && model.reasoning {
                                return vec![AssistantContent::Thinking(
                                    crate::types::ThinkingContent {
                                        thinking: thinking.thinking.clone(),
                                        thinking_signature: None,
                                        redacted: None,
                                        rest: Map::default(),
                                    },
                                )];
                            }
                            vec![AssistantContent::Text(TextContent {
                                text: thinking.thinking.clone(),
                                text_signature: None,
                                rest: Map::default(),
                            })]
                        }
                        AssistantContent::Text(_) => vec![block.clone()],
                        AssistantContent::ToolCall(tool_call)
                            if is_unnamed_tool_call(tool_call) =>
                        {
                            vec![]
                        }
                        AssistantContent::ToolCall(tool_call) => {
                            let mut normalized: ToolCall = tool_call.clone();
                            if !is_same_model && tool_call.thought_signature.is_some() {
                                normalized.thought_signature = None;
                            }
                            if !is_same_model {
                                if let Some(normalizer) =
                                    normalize_tool_call_id(&tool_call.id, model, assistant)
                                {
                                    if normalizer != tool_call.id {
                                        tool_call_id_map
                                            .insert(tool_call.id.clone(), normalizer.clone());
                                        normalized.id = normalizer;
                                    }
                                }
                            }
                            vec![AssistantContent::ToolCall(normalized)]
                        }
                    })
                    .collect();

                // A turn that held nothing but unnamed tool calls has nothing left to replay.
                if transformed_content.is_empty()
                    && assistant.content.iter().any(|block| {
                        matches!(block, AssistantContent::ToolCall(tool_call) if is_unnamed_tool_call(tool_call))
                    })
                {
                    return None;
                }
                Some(Message::Assistant(crate::types::AssistantMessage {
                    content: transformed_content,
                    ..assistant.clone()
                }))
            }
        })
        .collect();

    // This preserves thinking signatures and satisfies API requirements
    let mut result: Vec<Message> = Vec::new();
    let mut pending_tool_calls: Vec<ToolCall> = Vec::new();
    let mut existing_tool_result_ids: HashSet<String> = HashSet::new();
    // Epoch millis fit u64 for ~584 million years; the u128 duration's millis are the timestamp's convention.
    #[allow(clippy::cast_possible_truncation)]
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);

    let insert_synthetic_tool_results =
        |result: &mut Vec<Message>, pending: &mut Vec<ToolCall>, existing: &mut HashSet<String>| {
            for tool_call in pending.drain(..) {
                if !existing.contains(&tool_call.id) {
                    result.push(Message::ToolResult(ToolResultMessage {
                        tool_call_id: tool_call.id.clone(),
                        tool_name: tool_call.name.clone(),
                        content: vec![UserOrToolContent::Text(TextContent {
                            text: "No result provided".to_string(),
                            text_signature: None,
                            rest: Map::default(),
                        })],
                        details: None,
                        is_error: true,
                        timestamp: now,
                        rest: Map::default(),
                    }));
                }
            }
            existing.clear();
        };

    for msg in transformed {
        let Some(msg) = msg else {
            insert_synthetic_tool_results(
                &mut result,
                &mut pending_tool_calls,
                &mut existing_tool_result_ids,
            );
            continue;
        };
        match &msg {
            Message::Assistant(assistant) => {
                insert_synthetic_tool_results(
                    &mut result,
                    &mut pending_tool_calls,
                    &mut existing_tool_result_ids,
                );

                // Skip errored/aborted assistant messages entirely. These are incomplete turns that
                // shouldn't be replayed.
                if matches!(
                    assistant.stop_reason,
                    StopReason::Error | StopReason::Aborted
                ) {
                    continue;
                }

                let tool_calls: Vec<ToolCall> = assistant
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        AssistantContent::ToolCall(tool_call) => Some(tool_call.clone()),
                        _ => None,
                    })
                    .collect();
                if !tool_calls.is_empty() {
                    pending_tool_calls = tool_calls;
                    existing_tool_result_ids.clear();
                }
                result.push(msg);
            }
            Message::ToolResult(tool_result) => {
                if !pending_tool_calls
                    .iter()
                    .any(|tool_call| tool_call.id == tool_result.tool_call_id)
                {
                    continue;
                }
                existing_tool_result_ids.insert(tool_result.tool_call_id.clone());
                result.push(msg);
            }
            Message::User(_) => {
                insert_synthetic_tool_results(
                    &mut result,
                    &mut pending_tool_calls,
                    &mut existing_tool_result_ids,
                );
                result.push(msg);
            }
        }
    }

    insert_synthetic_tool_results(
        &mut result,
        &mut pending_tool_calls,
        &mut existing_tool_result_ids,
    );

    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Usage;

    fn user(text: &str) -> Message {
        Message::User(UserMessage {
            content: UserMessageContent::Text(text.to_string()),
            timestamp: 0,
            rest: Map::default(),
        })
    }

    fn assistant_with_tool_call(id: &str) -> Message {
        Message::Assistant(crate::types::AssistantMessage {
            content: vec![AssistantContent::ToolCall(ToolCall {
                id: id.to_string(),
                name: "echo".to_string(),
                arguments: Map::default(),
                thought_signature: None,
                rest: Map::default(),
            })],
            api: "openai-completions".into(),
            provider: "test".into(),
            model: "m".into(),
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

    fn test_model() -> Model {
        Model {
            id: "m".into(),
            name: "m".into(),
            api: "openai-completions".into(),
            provider: "test".into(),
            base_url: "http://localhost".into(),
            reasoning: false,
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
        }
    }

    #[test]
    fn inserts_synthetic_tool_results_for_unanswered_calls() {
        let messages = vec![
            user("hi"),
            assistant_with_tool_call("call-1"),
            user("again"),
        ];
        let transformed =
            transform_messages_with_normalizer(&messages, &test_model(), true, &|_, _, _| None);
        // tool call assistant, synthetic result, then the user message
        assert_eq!(transformed.len(), 4);
        assert!(matches!(&transformed[0], crate::types::Message::User(_)));
        match &transformed[2] {
            Message::ToolResult(result) => {
                assert_eq!(result.tool_call_id, "call-1");
                assert!(result.is_error);
                assert!(matches!(&result.content[0],
                    UserOrToolContent::Text(text) if text.text == "No result provided"));
            }
            other => panic!("expected synthetic tool result, got {other:?}"),
        }
    }

    #[test]
    fn drops_errored_assistant_turns() {
        let Message::Assistant(mut assistant) = assistant_with_tool_call("call-1") else {
            unreachable!()
        };
        assistant.stop_reason = StopReason::Error;
        let messages = vec![user("hi"), Message::Assistant(assistant)];
        let transformed =
            transform_messages_with_normalizer(&messages, &test_model(), true, &|_, _, _| None);
        assert_eq!(transformed.len(), 1);
    }

    #[test]
    fn keeps_matched_tool_results_and_drops_orphans() {
        let messages = vec![
            assistant_with_tool_call("call-1"),
            Message::ToolResult(ToolResultMessage {
                tool_call_id: "call-1".into(),
                tool_name: "echo".into(),
                content: vec![],
                details: None,
                is_error: false,
                timestamp: 1,
                rest: Map::default(),
            }),
            Message::ToolResult(ToolResultMessage {
                tool_call_id: "orphan".into(),
                tool_name: "echo".into(),
                content: vec![],
                details: None,
                is_error: false,
                timestamp: 2,
                rest: Map::default(),
            }),
        ];
        let transformed =
            transform_messages_with_normalizer(&messages, &test_model(), true, &|_, _, _| None);
        assert_eq!(transformed.len(), 2);
    }

    fn tool_call(id: &str, name: &str) -> AssistantContent {
        AssistantContent::ToolCall(ToolCall {
            id: id.to_string(),
            name: name.to_string(),
            arguments: Map::default(),
            thought_signature: None,
            rest: Map::default(),
        })
    }

    fn text(text: &str) -> AssistantContent {
        AssistantContent::Text(TextContent {
            text: text.to_string(),
            text_signature: None,
            rest: Map::default(),
        })
    }

    fn assistant(content: Vec<AssistantContent>, stop_reason: StopReason) -> AssistantMessage {
        let Message::Assistant(assistant) = assistant_with_tool_call("unused") else {
            unreachable!()
        };
        AssistantMessage {
            content,
            stop_reason,
            ..assistant
        }
    }

    fn tool_result(id: &str, name: &str, text: &str) -> Message {
        Message::ToolResult(ToolResultMessage {
            tool_call_id: id.into(),
            tool_name: name.into(),
            content: vec![UserOrToolContent::Text(TextContent {
                text: text.into(),
                text_signature: None,
                rest: Map::default(),
            })],
            details: None,
            is_error: true,
            timestamp: 0,
            rest: Map::default(),
        })
    }

    #[test]
    fn a_session_poisoned_by_an_unnamed_tool_call_replays_without_it() {
        // The #3742 transcript: the gateway left the call without a name or id, the
        // loop answered `Tool  not found`, and both rows were persisted.
        let named = tool_call("call-1", "bash");
        let messages = vec![
            user("hi"),
            Message::Assistant(assistant(
                vec![text("probing"), tool_call("", "")],
                StopReason::ToolUse,
            )),
            tool_result("", "", "Tool  not found"),
            Message::Assistant(assistant(vec![tool_call("", "")], StopReason::ToolUse)),
            tool_result("", "", "Tool  not found"),
            Message::Assistant(assistant(
                vec![named.clone(), tool_call("call-2", " ")],
                StopReason::ToolUse,
            )),
            tool_result("call-1", "bash", "ok"),
            tool_result("call-2", " ", "Tool   not found"),
            user("again"),
        ];
        let transformed =
            transform_messages_with_normalizer(&messages, &test_model(), true, &|_, _, _| None);
        let expected = vec![
            user("hi"),
            Message::Assistant(assistant(vec![text("probing")], StopReason::ToolUse)),
            Message::Assistant(assistant(vec![named], StopReason::ToolUse)),
            tool_result("call-1", "bash", "ok"),
            user("again"),
        ];
        assert_eq!(transformed, expected);
    }

    #[test]
    fn a_dropped_unnamed_turn_does_not_answer_an_earlier_call_with_the_same_id() {
        let named = tool_call("call-1", "bash");
        let messages = vec![
            user("hi"),
            Message::Assistant(assistant(vec![named.clone()], StopReason::ToolUse)),
            tool_result("call-1", "bash", "ok"),
            Message::Assistant(assistant(
                vec![tool_call("call-1", "")],
                StopReason::ToolUse,
            )),
            tool_result("call-1", "", "Tool  not found"),
            user("again"),
        ];
        let transformed =
            transform_messages_with_normalizer(&messages, &test_model(), true, &|_, _, _| None);
        let expected = vec![
            user("hi"),
            Message::Assistant(assistant(vec![named], StopReason::ToolUse)),
            tool_result("call-1", "bash", "ok"),
            user("again"),
        ];
        assert_eq!(transformed, expected);
    }

    #[test]
    fn cross_model_switch_to_openai_completions_reasoning_preserves_thinking_without_foreign_sig() {
        let target = Model {
            id: "intellect-4".into(),
            name: "INTELLECT-4".into(),
            provider: "prime-inference".into(),
            api: "openai-completions".into(),
            reasoning: true,
            ..test_model()
        };
        let sources = [
            (
                "glm-4.7",
                "prime-inference",
                "openai-completions",
                Some("reasoning"),
            ),
            (
                "claude-opus-4-6",
                "anthropic",
                "anthropic-messages",
                Some("anthropic-sig"),
            ),
            (
                "intellect-4-free",
                "prime-inference",
                "openai-completions",
                None,
            ),
        ];
        for (src_id, src_prov, src_api, sig) in sources {
            let mut msg = assistant(
                vec![
                    AssistantContent::Thinking(crate::types::ThinkingContent {
                        thinking: "INTERNAL_COT".into(),
                        thinking_signature: sig.map(str::to_string),
                        redacted: None,
                        rest: Map::default(),
                    }),
                    text("Visible reply."),
                ],
                StopReason::Stop,
            );
            msg.model = src_id.into();
            msg.provider = src_prov.into();
            msg.api = src_api.into();
            let out = transform_messages_with_normalizer(
                &[Message::Assistant(msg)],
                &target,
                false,
                &|_, _, _| None,
            );
            let Message::Assistant(replayed) = &out[0] else {
                panic!("expected assistant message");
            };
            assert_eq!(replayed.content.len(), 2);
            match &replayed.content[0] {
                AssistantContent::Thinking(t) => {
                    assert_eq!(t.thinking, "INTERNAL_COT");
                    assert_eq!(t.thinking_signature, None);
                }
                other => panic!("expected Thinking block for {src_id}, got {other:?}"),
            }
            assert!(
                matches!(&replayed.content[1], AssistantContent::Text(t) if t.text == "Visible reply.")
            );
        }
    }
}
