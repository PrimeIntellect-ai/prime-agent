//! Shared Google stream-chunk processing: the single Rust implementation of the chunk handler the
//! TS duplicates across `google.ts` and `google-vertex.ts` — text/thinking part transitions with
//! thought-signature retention, function-call tool calls, finish-reason mapping, and usage
//! accounting.

use serde_json::{Map, Value};

use crate::event_stream::{AssistantMessageEvent, AssistantMessageEventWriter};
use crate::models::calculate_cost;
use crate::providers::google_shared::{
    is_thinking_part, map_google_stop_reason, GOOGLE_SERVER_TOOL_CALL_ID_KEY,
};
use crate::types::{
    AssistantContent, AssistantMessage, Model, StopReason, TextContent, ThinkingContent, ToolCall,
    Usage, UsageCost,
};

/// Streaming state shared by the Gemini and Vertex providers.
pub struct GoogleStreamState {
    /// Currently open block kind ("text" or "thinking").
    current_kind: Option<&'static str>,
    tool_call_counter: u64,
}

impl GoogleStreamState {
    pub fn new() -> Self {
        Self {
            current_kind: None,
            tool_call_counter: 0,
        }
    }

    fn close_current_block(
        &mut self,
        output: &AssistantMessage,
        writer: &AssistantMessageEventWriter,
    ) {
        let Some(kind) = self.current_kind.take() else {
            return;
        };
        let Some(index) = output.content.len().checked_sub(1) else {
            return;
        };
        match kind {
            "text" => writer.push(AssistantMessageEvent::TextEnd {
                content_index: index as u64,
                content: match &output.content[index] {
                    AssistantContent::Text(text) => text.text.clone(),
                    _ => String::new(),
                },
                partial: output.clone(),
            }),
            _ => writer.push(AssistantMessageEvent::ThinkingEnd {
                content_index: index as u64,
                content: match &output.content[index] {
                    AssistantContent::Thinking(thinking) => thinking.thinking.clone(),
                    _ => String::new(),
                },
                partial: output.clone(),
            }),
        }
    }

    /// Process one streamed `GenerateContentResponse` chunk.
    // Long by design: mirrors the provider's stream shape.
    #[allow(clippy::too_many_lines)]
    pub fn handle_chunk(
        &mut self,
        chunk: &Value,
        model: &Model,
        output: &mut AssistantMessage,
        writer: &AssistantMessageEventWriter,
    ) -> Result<(), String> {
        use AssistantMessageEvent;
        if output.response_id.is_none() {
            if let Some(id) = chunk.get("responseId").and_then(|value| value.as_str()) {
                output.response_id = Some(id.to_string());
            }
        }
        let candidate = chunk
            .get("candidates")
            .and_then(|value| value.as_array())
            .and_then(|candidates| candidates.first())
            .cloned();

        if let Some(candidate) = &candidate {
            if let Some(parts) = candidate
                .get("content")
                .and_then(|content| content.get("parts"))
                .and_then(|value| value.as_array())
            {
                for part in parts {
                    if let Some(text) = part.get("text").and_then(|value| value.as_str()) {
                        let is_thinking = is_thinking_part(part);
                        let signature = part
                            .get("thoughtSignature")
                            .and_then(Value::as_str)
                            .filter(|signature| !signature.is_empty());
                        // A signed part must keep its own boundary, even when its text is empty.
                        let can_merge = signature.is_none()
                            && match output.content.last() {
                                Some(AssistantContent::Thinking(thinking)) => {
                                    self.current_kind == Some("thinking")
                                        && is_thinking
                                        && thinking.thinking_signature.is_none()
                                }
                                Some(AssistantContent::Text(text)) => {
                                    self.current_kind == Some("text")
                                        && !is_thinking
                                        && text.text_signature.is_none()
                                }
                                Some(AssistantContent::ToolCall(_)) | None => false,
                            };
                        if !can_merge {
                            self.close_current_block(output, writer);
                            if is_thinking {
                                output
                                    .content
                                    .push(AssistantContent::Thinking(ThinkingContent {
                                        thinking: String::new(),
                                        thinking_signature: None,
                                        redacted: None,
                                        rest: Map::default(),
                                    }));
                                self.current_kind = Some("thinking");
                                writer.push(AssistantMessageEvent::ThinkingStart {
                                    content_index: (output.content.len() - 1) as u64,
                                    partial: output.clone(),
                                });
                            } else {
                                output.content.push(AssistantContent::Text(TextContent {
                                    text: String::new(),
                                    text_signature: None,
                                    rest: Map::default(),
                                }));
                                self.current_kind = Some("text");
                                writer.push(AssistantMessageEvent::TextStart {
                                    content_index: (output.content.len() - 1) as u64,
                                    partial: output.clone(),
                                });
                            }
                        }
                        let index = output.content.len() - 1;
                        if is_thinking {
                            if let Some(AssistantContent::Thinking(thinking)) =
                                output.content.get_mut(index)
                            {
                                thinking.thinking.push_str(text);
                                thinking.thinking_signature = signature.map(str::to_string);
                            }
                            writer.push(AssistantMessageEvent::ThinkingDelta {
                                content_index: index as u64,
                                delta: text.to_string(),
                                partial: output.clone(),
                            });
                        } else {
                            if let Some(AssistantContent::Text(text_block)) =
                                output.content.get_mut(index)
                            {
                                text_block.text.push_str(text);
                                text_block.text_signature = signature.map(str::to_string);
                            }
                            writer.push(AssistantMessageEvent::TextDelta {
                                content_index: index as u64,
                                delta: text.to_string(),
                                partial: output.clone(),
                            });
                        }
                    }

                    if part.get("functionCall").is_some() {
                        self.close_current_block(output, writer);
                        let function_call =
                            part.get("functionCall").cloned().unwrap_or(Value::Null);
                        let provided_id = function_call
                            .get("id")
                            .and_then(|value| value.as_str())
                            .filter(|id| !id.is_empty());
                        let needs_new_id = match provided_id {
                            None => true,
                            Some(id) => output.content.iter().any(|block| {
                                matches!(block, AssistantContent::ToolCall(tool_call) if tool_call.id == id)
                            }),
                        };
                        let (tool_call_id, server_issued_id) = if needs_new_id {
                            self.tool_call_counter += 1;
                            (
                                format!(
                                    "{}_{}_{}",
                                    function_call
                                        .get("name")
                                        .and_then(|value| value.as_str())
                                        .unwrap_or_default(),
                                    crate::utils_inner::diagnostics::now_ms(),
                                    self.tool_call_counter
                                ),
                                false,
                            )
                        } else {
                            (provided_id.unwrap_or_default().to_string(), true)
                        };

                        let mut rest = Map::default();
                        if server_issued_id {
                            rest.insert(GOOGLE_SERVER_TOOL_CALL_ID_KEY.into(), Value::Bool(true));
                        }

                        let tool_call = ToolCall {
                            id: tool_call_id,
                            name: function_call
                                .get("name")
                                .and_then(|value| value.as_str())
                                .unwrap_or_default()
                                .to_string(),
                            arguments: function_call
                                .get("args")
                                .and_then(|value| value.as_object())
                                .cloned()
                                .unwrap_or_default(),
                            thought_signature: part
                                .get("thoughtSignature")
                                .and_then(|value| value.as_str())
                                .map(std::string::ToString::to_string),
                            rest,
                        };

                        let arguments_json = Value::Object(tool_call.arguments.clone()).to_string();
                        output
                            .content
                            .push(AssistantContent::ToolCall(tool_call.clone()));
                        let index = (output.content.len() - 1) as u64;
                        writer.push(AssistantMessageEvent::ToolcallStart {
                            content_index: index,
                            partial: output.clone(),
                        });
                        writer.push(AssistantMessageEvent::ToolcallDelta {
                            content_index: index,
                            delta: arguments_json,
                            partial: output.clone(),
                        });
                        writer.push(AssistantMessageEvent::ToolcallEnd {
                            content_index: index,
                            tool_call,
                            partial: output.clone(),
                        });
                    }
                }
            }

            if let Some(finish_reason) = candidate
                .get("finishReason")
                .and_then(|value| value.as_str())
            {
                output.stop_reason = map_google_stop_reason(finish_reason)?;
                let has_tool_call = output
                    .content
                    .iter()
                    .any(|block| matches!(block, AssistantContent::ToolCall(_)));
                if has_tool_call {
                    output.stop_reason = StopReason::ToolUse;
                }
                if output.stop_reason == StopReason::Error {
                    output.stop_reason_raw = Some(finish_reason.to_string());
                }
            }
        }

        if let Some(usage_metadata) = chunk.get("usageMetadata") {
            let get = |field: &str| {
                usage_metadata
                    .get(field)
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0)
            };
            let prompt_tokens = get("promptTokenCount");
            let tool_use_tokens = get("toolUsePromptTokenCount");
            let cached_tokens = get("cachedContentTokenCount");
            // Google lists tool-use tokens separately from promptTokenCount (inside
            // totalTokenCount only); they are input tokens fed back as tool results (#4455).
            output.usage = Usage {
                input: prompt_tokens.saturating_sub(cached_tokens) + tool_use_tokens,
                output: get("candidatesTokenCount") + get("thoughtsTokenCount"),
                cache_read: cached_tokens,
                cache_write: 0,
                total_tokens: get("totalTokenCount"),
                cost: UsageCost::default(),
            };
            calculate_cost(model, &mut output.usage, None);
        }

        Ok(())
    }

    /// Close any remaining open block at end of stream.
    pub fn finish(&mut self, output: &AssistantMessage, writer: &AssistantMessageEventWriter) {
        self.close_current_block(output, writer);
    }
}

impl Default for GoogleStreamState {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event_stream::{create_assistant_message_event_stream, initial_assistant_message};
    use crate::providers::google_shared::convert_messages;
    use crate::types::{Context, Message};
    use serde_json::json;

    #[test]
    fn signed_parts_survive_replay_without_merging() {
        for (provider, api) in [
            ("google", "google-generative-ai"),
            ("google-vertex", "google-vertex"),
        ] {
            let model: Model = serde_json::from_value(json!({
                "id": "gemini-3-pro-preview", "name": "Gemini", "provider": provider, "api": api,
                "baseUrl": "https://unused.invalid", "reasoning": true, "input": ["text"],
                "contextWindow": 10000, "maxTokens": 100,
                "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0}
            }))
            .unwrap();
            let parts = vec![
                json!({"text": "First.", "thoughtSignature": "c2lnQQ=="}),
                json!({"text": "Second.", "thoughtSignature": "c2lnQg=="}),
                json!({"text": "Unsigned."}),
                json!({"text": "", "thoughtSignature": "c2lnQw=="}),
                json!({"thought": true, "text": "", "thoughtSignature": "c2lnRA=="}),
            ];
            let mut state = GoogleStreamState::new();
            let mut output = initial_assistant_message(api, provider, &model.id);
            let (writer, _stream) = create_assistant_message_event_stream();
            for part in &parts {
                state
                    .handle_chunk(
                        &json!({"candidates": [{"content": {"parts": [part]}}]}),
                        &model,
                        &mut output,
                        &writer,
                    )
                    .unwrap();
            }
            state.finish(&output, &writer);
            let replay = convert_messages(
                &model,
                &Context {
                    system_prompt: None,
                    messages: vec![Message::Assistant(output)],
                    tools: None,
                },
            );
            assert_eq!(
                replay,
                vec![json!({"role": "model", "parts": parts})],
                "{provider}"
            );
        }
    }

    /// Discussion #4455: Google lists tool-use tokens separately from `promptTokenCount` (inside
    /// `totalTokenCount` only); they are input tokens fed back as tool results.
    #[test]
    fn tool_use_prompt_tokens_count_as_input() {
        let model: Model = serde_json::from_value(json!({
            "id": "gemini-3-pro-preview", "name": "Gemini", "provider": "google",
            "api": "google-generative-ai", "baseUrl": "https://unused.invalid",
            "reasoning": true, "input": ["text"], "contextWindow": 10000, "maxTokens": 100,
            "cost": {"input": 2, "output": 1, "cacheRead": 0, "cacheWrite": 0}
        }))
        .unwrap();
        let (writer, _stream) = create_assistant_message_event_stream();
        let mut state = GoogleStreamState::new();
        let mut output = initial_assistant_message(&model.api, &model.provider, &model.id);

        // A published Gemini usage sample: 149 = 70 prompt + 79 tool-use input tokens.
        state
            .handle_chunk(
                &json!({
                    "candidates": [],
                    "usageMetadata": {
                        "promptTokenCount": 70,
                        "candidatesTokenCount": 53,
                        "thoughtsTokenCount": 199,
                        "toolUsePromptTokenCount": 79,
                        "totalTokenCount": 401
                    }
                }),
                &model,
                &mut output,
                &writer,
            )
            .unwrap();
        assert_eq!(
            (
                output.usage.input,
                output.usage.output,
                output.usage.total_tokens
            ),
            (149, 252, 401)
        );
        assert!((output.usage.cost.input.as_f64() - 0.000_298).abs() < 1e-12);

        // Cache hits still leave ordinary input only, with tool-use tokens added on top.
        state
            .handle_chunk(
                &json!({
                    "candidates": [],
                    "usageMetadata": {
                        "promptTokenCount": 70,
                        "candidatesTokenCount": 53,
                        "thoughtsTokenCount": 199,
                        "toolUsePromptTokenCount": 79,
                        "cachedContentTokenCount": 30,
                        "totalTokenCount": 401
                    }
                }),
                &model,
                &mut output,
                &writer,
            )
            .unwrap();
        assert_eq!(output.usage.input, 119);
        assert_eq!(output.usage.cache_read, 30);
    }

    fn gemini_test_model(id: &str, provider: &str) -> Model {
        serde_json::from_value(json!({
            "id": id,
            "name": id,
            "provider": provider,
            "api": "google-generative-ai",
            "baseUrl": "https://unused.invalid",
            "reasoning": true,
            "input": ["text"],
            "contextWindow": 1_000_000,
            "maxTokens": 8192,
            "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0}
        }))
        .unwrap()
    }

    fn text_tool_result(id: &str, name: &str, text: &str, is_error: bool) -> Message {
        use crate::types::{ToolResultMessage, UserOrToolContent};
        Message::ToolResult(ToolResultMessage {
            tool_call_id: id.into(),
            tool_name: name.into(),
            content: vec![UserOrToolContent::Text(TextContent {
                text: text.into(),
                text_signature: None,
                rest: Map::default(),
            })],
            details: None,
            is_error,
            timestamp: 1,
            rest: Map::default(),
        })
    }

    #[test]
    fn native_gemini_preserves_server_issued_tool_call_ids_across_resume() {
        let model = gemini_test_model("gemini-4-neon", "google");
        let mut state = GoogleStreamState::new();
        let mut output = initial_assistant_message(&model.api, &model.provider, &model.id);
        let (writer, _stream) = create_assistant_message_event_stream();
        state
            .handle_chunk(
                &json!({
                    "candidates": [{
                        "index": 0,
                        "content": {
                            "role": "model",
                            "parts": [
                                {
                                    "functionCall": {"id": "server_A", "name": "lookup", "args": {"value": 1}},
                                    "thoughtSignature": "c3ludGhldGljLWZpeHR1cmU="
                                },
                                {
                                    "functionCall": {"id": "server_B", "name": "lookup", "args": {"value": 2}}
                                }
                            ]
                        },
                        "finishReason": "STOP"
                    }]
                }),
                &model,
                &mut output,
                &writer,
            )
            .unwrap();
        state.finish(&output, &writer);

        let messages = vec![
            Message::Assistant(output),
            text_tool_result("server_A", "lookup", "tool failed", true),
            text_tool_result("server_B", "lookup", "ok", false),
        ];
        // Simulate JSONL save and --resume.
        let resumed: Vec<Message> =
            serde_json::from_str(&serde_json::to_string(&messages).unwrap()).unwrap();

        let replay = convert_messages(
            &model,
            &Context {
                system_prompt: None,
                messages: resumed.clone(),
                tools: None,
            },
        );
        let model_parts = replay[0]["parts"].as_array().unwrap();
        assert_eq!(model_parts[0]["functionCall"]["id"], json!("server_A"));
        assert_eq!(
            model_parts[0]["thoughtSignature"],
            json!("c3ludGhldGljLWZpeHR1cmU=")
        );
        assert_eq!(model_parts[1]["functionCall"]["id"], json!("server_B"));
        assert!(model_parts[1].get("thoughtSignature").is_none());

        let response_parts = replay[1]["parts"].as_array().unwrap();
        assert_eq!(
            response_parts[0]["functionResponse"]["id"],
            json!("server_A")
        );
        assert_eq!(
            response_parts[0]["functionResponse"]["response"],
            json!({"error": "tool failed"})
        );
        assert_eq!(
            response_parts[1]["functionResponse"]["id"],
            json!("server_B")
        );
        assert_eq!(
            response_parts[1]["functionResponse"]["response"],
            json!({"output": "ok"})
        );

        // Cross-provider isolation: a different provider must not echo the first provider's IDs.
        let other = gemini_test_model("gemini-4-neon", "google-other");
        let other_replay = convert_messages(
            &other,
            &Context {
                system_prompt: None,
                messages: resumed,
                tools: None,
            },
        );
        for part in other_replay[0]["parts"].as_array().unwrap() {
            assert!(part["functionCall"].get("id").is_none());
        }
        for part in other_replay[1]["parts"].as_array().unwrap() {
            assert!(part["functionResponse"].get("id").is_none());
        }
    }

    #[test]
    fn native_gemini_omits_locally_generated_tool_call_ids_on_replay() {
        let model = gemini_test_model("gemini-4-neon", "google");
        let mut state = GoogleStreamState::new();
        let mut output = initial_assistant_message(&model.api, &model.provider, &model.id);
        let (writer, _stream) = create_assistant_message_event_stream();
        state
            .handle_chunk(
                &json!({
                    "candidates": [{
                        "index": 0,
                        "content": {
                            "role": "model",
                            "parts": [
                                {"functionCall": {"name": "lookup", "args": {"value": 1}}},
                                {"functionCall": {"name": "lookup", "args": {"value": 2}}}
                            ]
                        },
                        "finishReason": "STOP"
                    }]
                }),
                &model,
                &mut output,
                &writer,
            )
            .unwrap();
        state.finish(&output, &writer);
        let local_ids: Vec<String> = output
            .content
            .iter()
            .filter_map(|block| match block {
                AssistantContent::ToolCall(tc) => Some(tc.id.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(local_ids.len(), 2);

        let replay = convert_messages(
            &model,
            &Context {
                system_prompt: None,
                messages: vec![
                    Message::Assistant(output),
                    text_tool_result(&local_ids[0], "lookup", "r1", false),
                    text_tool_result(&local_ids[1], "lookup", "r2", false),
                ],
                tools: None,
            },
        );
        for part in replay[0]["parts"].as_array().unwrap() {
            assert!(part["functionCall"].get("id").is_none());
        }
        for part in replay[1]["parts"].as_array().unwrap() {
            assert!(part["functionResponse"].get("id").is_none());
        }
    }
}
