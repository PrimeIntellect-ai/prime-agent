//! `OpenAI` Responses stream event processor: hook types and service-tier pricing live in
//! [`super::openai_responses_hooks`].
//!
//! `handle_event` stays one large function: a 1:1 port of the TS event match, kept whole for
//! traceability to the TS source.

use std::collections::HashMap;

use serde_json::{json, Map, Value};

use crate::event_stream::{AssistantMessageEvent, AssistantMessageEventWriter};
use crate::models::calculate_cost;
pub use crate::providers::openai_responses_hooks::{
    apply_service_tier_pricing, ResponsesStreamHooks,
};
use crate::providers::openai_responses_shared::{
    encode_text_signature_v1, join_responses_message_parts,
};
use crate::types::{
    AssistantContent, AssistantMessage, Model, StopReason, TextContent, TextSignaturePhase,
    ThinkingContent, ToolCall, Usage, UsageCost,
};
use crate::utils_inner::json_parse::{parse_streaming_json, StreamingJsonAccumulator};
use crate::utils_inner::stream_failure::{
    classify_stream_failure, ProviderError, StreamFailureError, StreamFailureInfo,
    StreamFailureKind,
};

/// Streaming slot state for one output item.
struct Slot {
    /// The provider's item object (reasoning/message), kept for replay.
    item: Value,
    /// Scratch for tool-call argument accumulation.
    partial_json: StreamingJsonAccumulator,
    content_index: usize,
}

/// Incremental Responses stream event processor (port of `processResponsesStream`).
pub struct ResponsesStreamProcessor<'a> {
    model: &'a Model,
    output: &'a mut AssistantMessage,
    writer: &'a AssistantMessageEventWriter,
    hooks: ResponsesStreamHooks,
    slots: HashMap<u64, Slot>,
    current_output_index: Option<u64>,
    saw_terminal_response: bool,
}

impl<'a> ResponsesStreamProcessor<'a> {
    pub fn new(
        model: &'a Model,
        output: &'a mut AssistantMessage,
        writer: &'a AssistantMessageEventWriter,
        hooks: ResponsesStreamHooks,
    ) -> Self {
        Self {
            model,
            output,
            writer,
            hooks,
            slots: HashMap::new(),
            current_output_index: None,
            saw_terminal_response: false,
        }
    }

    fn block_kind(&self, content_index: usize) -> Option<&'static str> {
        match self.output.content.get(content_index)? {
            AssistantContent::Text(_) => Some("text"),
            AssistantContent::Thinking(_) => Some("thinking"),
            AssistantContent::ToolCall(_) => Some("toolCall"),
        }
    }

    fn current_slot(&mut self, output_index: Option<u64>) -> Option<&mut Slot> {
        match output_index.or(self.current_output_index) {
            Some(index) => self.slots.get_mut(&index),
            None => None,
        }
    }

    /// Process one parsed stream event. Errors mirror the TS thrown `StreamFailureError`s.
    // Long by design: mirrors the provider's stream shape.
    #[allow(clippy::too_many_lines)]
    pub fn handle_event(&mut self, event: &Value) -> Result<(), ProviderError> {
        let event_type = event
            .get("type")
            .and_then(|value| value.as_str())
            .unwrap_or("");
        let output_index = event
            .get("output_index")
            .and_then(serde_json::Value::as_u64);
        if event.get("output_index").is_some() {
            self.current_output_index = output_index;
        }

        match event_type {
            "response.created" => {
                if let Some(id) = event
                    .get("response")
                    .and_then(|response| response.get("id"))
                    .and_then(|value| value.as_str())
                {
                    self.output.response_id = Some(id.to_string());
                }
            }
            "response.output_item.added" => {
                let content_index = self.output.content.len();
                let item = event.get("item").cloned().unwrap_or(Value::Null);
                let item_type = item
                    .get("type")
                    .and_then(|value| value.as_str())
                    .unwrap_or("");
                match item_type {
                    "reasoning" => {
                        self.output
                            .content
                            .push(AssistantContent::Thinking(ThinkingContent {
                                thinking: String::new(),
                                thinking_signature: None,
                                redacted: None,
                                rest: Map::default(),
                            }));
                        self.writer.push(AssistantMessageEvent::ThinkingStart {
                            content_index: content_index as u64,
                            partial: self.output.clone(),
                        });
                        if let Some(index) = output_index {
                            self.slots.insert(
                                index,
                                Slot {
                                    item,
                                    partial_json: StreamingJsonAccumulator::default(),
                                    content_index,
                                },
                            );
                        }
                    }
                    "message" => {
                        self.output
                            .content
                            .push(AssistantContent::Text(TextContent {
                                text: String::new(),
                                text_signature: None,
                                rest: Map::default(),
                            }));
                        self.writer.push(AssistantMessageEvent::TextStart {
                            content_index: content_index as u64,
                            partial: self.output.clone(),
                        });
                        if let Some(index) = output_index {
                            self.slots.insert(
                                index,
                                Slot {
                                    item,
                                    partial_json: StreamingJsonAccumulator::default(),
                                    content_index,
                                },
                            );
                        }
                    }
                    "function_call" => {
                        let call_id = item
                            .get("call_id")
                            .and_then(|value| value.as_str())
                            .unwrap_or("");
                        let item_id = item
                            .get("id")
                            .and_then(|value| value.as_str())
                            .unwrap_or("");
                        let name = item
                            .get("name")
                            .and_then(|value| value.as_str())
                            .unwrap_or("");
                        let initial_arguments = item
                            .get("arguments")
                            .and_then(|value| value.as_str())
                            .unwrap_or("")
                            .to_string();
                        self.output
                            .content
                            .push(AssistantContent::ToolCall(ToolCall {
                                id: format!("{call_id}|{item_id}"),
                                name: name.to_string(),
                                arguments: Map::default(),
                                thought_signature: None,
                                rest: Map::default(),
                            }));
                        self.writer.push(AssistantMessageEvent::ToolcallStart {
                            content_index: content_index as u64,
                            partial: self.output.clone(),
                        });
                        if let Some(index) = output_index {
                            self.slots.insert(
                                index,
                                Slot {
                                    item,
                                    partial_json: StreamingJsonAccumulator::new(initial_arguments),
                                    content_index,
                                },
                            );
                        }
                    }
                    _ => {}
                }
            }
            "response.reasoning_summary_part.added" => {
                if let Some(slot) = self.current_slot(output_index) {
                    if slot.item.get("type").and_then(|v| v.as_str()) == Some("reasoning") {
                        let summary = slot
                            .item
                            .as_object_mut()
                            .expect("item is an object")
                            .entry("summary".to_string())
                            .or_insert_with(|| json!([]));
                        if let Some(array) = summary.as_array_mut() {
                            array.push(event.get("part").cloned().unwrap_or(Value::Null));
                        }
                    }
                }
            }
            "response.reasoning_summary_text.delta" => {
                let delta = event
                    .get("delta")
                    .and_then(|value| value.as_str())
                    .unwrap_or("");
                let content_index = self
                    .current_slot(output_index)
                    .map(|slot| slot.content_index);
                if let Some(content_index) = content_index {
                    if self.block_kind(content_index) == Some("thinking") {
                        if let Some(slot) = self.current_slot(output_index) {
                            if let Some(item_obj) = slot.item.as_object_mut() {
                                let summary = item_obj
                                    .entry("summary".to_string())
                                    .or_insert_with(|| json!([]));
                                if !summary.is_array() {
                                    *summary = json!([]);
                                }
                                if let Some(parts) = summary.as_array_mut() {
                                    if parts.is_empty() {
                                        parts.push(json!({ "type": "summary_text", "text": "" }));
                                    }
                                    let last_part = parts.last_mut().expect("non-empty summary");
                                    if !last_part.is_object() {
                                        *last_part = json!({ "type": "summary_text", "text": "" });
                                    }
                                    let part_obj =
                                        last_part.as_object_mut().expect("part is an object");
                                    let text_entry = part_obj
                                        .entry("text".to_string())
                                        .or_insert_with(|| json!(""));
                                    if !text_entry.is_string() {
                                        *text_entry = json!("");
                                    }
                                    if let Some(Value::String(text)) = part_obj.get_mut("text") {
                                        text.push_str(delta);
                                    }
                                }
                            }
                        }
                        if let Some(AssistantContent::Thinking(block)) =
                            self.output.content.get_mut(content_index)
                        {
                            block.thinking.push_str(delta);
                        }
                        self.writer.push(AssistantMessageEvent::ThinkingDelta {
                            content_index: content_index as u64,
                            delta: delta.to_string(),
                            partial: self.output.clone(),
                        });
                    }
                }
            }
            "response.reasoning_summary_part.done" => {
                let content_index = self
                    .current_slot(output_index)
                    .map(|slot| slot.content_index);
                if let Some(content_index) = content_index {
                    if self.block_kind(content_index) == Some("thinking") {
                        if let Some(slot) = self.current_slot(output_index) {
                            let summary = slot
                                .item
                                .as_object_mut()
                                .expect("item is an object")
                                .entry("summary".to_string())
                                .or_insert_with(|| json!([]));
                            if let Some(array) = summary.as_array_mut() {
                                if let Some(Value::String(text)) = array
                                    .last_mut()
                                    .and_then(|last_part| last_part.get_mut("text"))
                                {
                                    text.push_str("\n\n");
                                }
                            }
                        }
                        if let Some(AssistantContent::Thinking(block)) =
                            self.output.content.get_mut(content_index)
                        {
                            block.thinking.push_str("\n\n");
                        }
                        self.writer.push(AssistantMessageEvent::ThinkingDelta {
                            content_index: content_index as u64,
                            delta: "\n\n".to_string(),
                            partial: self.output.clone(),
                        });
                    }
                }
            }
            "response.reasoning_text.delta" => {
                let delta = event
                    .get("delta")
                    .and_then(|value| value.as_str())
                    .unwrap_or("");
                let content_index = self
                    .current_slot(output_index)
                    .map(|slot| slot.content_index);
                if let Some(content_index) = content_index {
                    if self.block_kind(content_index) == Some("thinking") {
                        if let Some(AssistantContent::Thinking(block)) =
                            self.output.content.get_mut(content_index)
                        {
                            block.thinking.push_str(delta);
                        }
                        self.writer.push(AssistantMessageEvent::ThinkingDelta {
                            content_index: content_index as u64,
                            delta: delta.to_string(),
                            partial: self.output.clone(),
                        });
                    }
                }
            }
            "response.content_part.added" => {
                if let Some(slot) = self.current_slot(output_index) {
                    if slot.item.get("type").and_then(|value| value.as_str()) == Some("message") {
                        let part_type = event
                            .get("part")
                            .and_then(|part| part.get("type"))
                            .and_then(|value| value.as_str())
                            .unwrap_or("");
                        if part_type == "output_text" || part_type == "refusal" {
                            let content = slot
                                .item
                                .as_object_mut()
                                .expect("item is an object")
                                .entry("content".to_string())
                                .or_insert_with(|| json!([]));
                            if let Some(array) = content.as_array_mut() {
                                array.push(event.get("part").cloned().unwrap_or(Value::Null));
                            }
                        }
                    }
                }
            }
            "response.output_text.delta" => {
                let delta = event
                    .get("delta")
                    .and_then(|value| value.as_str())
                    .unwrap_or("");
                let content_index = self
                    .current_slot(output_index)
                    .map(|slot| slot.content_index);
                if let Some(content_index) = content_index {
                    if self.block_kind(content_index) == Some("text") {
                        let mut append = false;
                        if let Some(slot) = self.current_slot(output_index) {
                            let last_part = slot
                                .item
                                .get_mut("content")
                                .and_then(|content| content.as_array_mut())
                                .and_then(|parts| parts.last_mut());
                            if let Some(last_part) = last_part {
                                if last_part.get("type").and_then(|value| value.as_str())
                                    == Some("output_text")
                                {
                                    if let Some(Value::String(text)) = last_part.get_mut("text") {
                                        text.push_str(delta);
                                        append = true;
                                    }
                                }
                            }
                        }
                        if append {
                            if let Some(AssistantContent::Text(block)) =
                                self.output.content.get_mut(content_index)
                            {
                                block.text.push_str(delta);
                            }
                            self.writer.push(AssistantMessageEvent::TextDelta {
                                content_index: content_index as u64,
                                delta: delta.to_string(),
                                partial: self.output.clone(),
                            });
                        }
                    }
                }
            }
            "response.refusal.delta" => {
                let delta = event
                    .get("delta")
                    .and_then(|value| value.as_str())
                    .unwrap_or("");
                let content_index = self
                    .current_slot(output_index)
                    .map(|slot| slot.content_index);
                if let Some(content_index) = content_index {
                    if self.block_kind(content_index) == Some("text") {
                        let mut append = false;
                        if let Some(slot) = self.current_slot(output_index) {
                            let last_part = slot
                                .item
                                .get_mut("content")
                                .and_then(|content| content.as_array_mut())
                                .and_then(|parts| parts.last_mut());
                            if let Some(last_part) = last_part {
                                if last_part.get("type").and_then(|value| value.as_str())
                                    == Some("refusal")
                                {
                                    if let Some(Value::String(refusal)) =
                                        last_part.get_mut("refusal")
                                    {
                                        refusal.push_str(delta);
                                        append = true;
                                    }
                                }
                            }
                        }
                        if append {
                            if let Some(AssistantContent::Text(block)) =
                                self.output.content.get_mut(content_index)
                            {
                                block.text.push_str(delta);
                            }
                            self.writer.push(AssistantMessageEvent::TextDelta {
                                content_index: content_index as u64,
                                delta: delta.to_string(),
                                partial: self.output.clone(),
                            });
                        }
                    }
                }
            }
            "response.function_call_arguments.delta" => {
                let delta = event
                    .get("delta")
                    .and_then(|value| value.as_str())
                    .unwrap_or("");
                let content_index = self
                    .current_slot(output_index)
                    .map(|slot| slot.content_index);
                if let Some(content_index) = content_index {
                    if self.block_kind(content_index) == Some("toolCall") {
                        let mut parsed: Option<Value> = None;
                        if let Some(slot) = self.current_slot(output_index) {
                            parsed = slot.partial_json.append(delta);
                        }
                        if let Some(parsed) = parsed {
                            if let Some(AssistantContent::ToolCall(tool_call)) =
                                self.output.content.get_mut(content_index)
                            {
                                tool_call.arguments =
                                    parsed.as_object().cloned().unwrap_or_default();
                            }
                        }
                        self.writer.push(AssistantMessageEvent::ToolcallDelta {
                            content_index: content_index as u64,
                            delta: delta.to_string(),
                            partial: self.output.clone(),
                        });
                    }
                }
            }
            "response.function_call_arguments.done" => {
                let arguments = event
                    .get("arguments")
                    .and_then(|value| value.as_str())
                    .unwrap_or("");
                let content_index = self
                    .current_slot(output_index)
                    .map(|slot| slot.content_index);
                if let Some(content_index) = content_index {
                    if self.block_kind(content_index) == Some("toolCall") {
                        let (previous_partial, parsed) = match self.current_slot(output_index) {
                            Some(slot) => {
                                let previous = slot.partial_json.text().to_string();
                                slot.partial_json =
                                    StreamingJsonAccumulator::new(arguments.to_string());
                                (previous, parse_streaming_json(Some(arguments)))
                            }
                            None => (String::new(), parse_streaming_json(Some(arguments))),
                        };
                        if let Some(AssistantContent::ToolCall(tool_call)) =
                            self.output.content.get_mut(content_index)
                        {
                            tool_call.arguments = parsed.as_object().cloned().unwrap_or_default();
                        }
                        if let Some(delta) = arguments.strip_prefix(&previous_partial) {
                            if !delta.is_empty() {
                                self.writer.push(AssistantMessageEvent::ToolcallDelta {
                                    content_index: content_index as u64,
                                    delta: delta.to_string(),
                                    partial: self.output.clone(),
                                });
                            }
                        }
                    }
                }
            }
            "response.output_item.done" => {
                let (content_index, accumulated_arguments) = match self.current_slot(output_index) {
                    Some(slot) => (
                        Some(slot.content_index),
                        slot.partial_json.text().to_string(),
                    ),
                    None => (None, String::new()),
                };
                if let Some(index) = output_index {
                    self.slots.remove(&index);
                }
                let item = event.get("item").cloned().unwrap_or(Value::Null);
                let item_type = item
                    .get("type")
                    .and_then(|value| value.as_str())
                    .unwrap_or("");
                match item_type {
                    "reasoning" => {
                        if let Some(content_index) = content_index {
                            if self.block_kind(content_index) == Some("thinking") {
                                let summary_text = item
                                    .get("summary")
                                    .and_then(|summary| summary.as_array())
                                    .map(|parts| {
                                        parts
                                            .iter()
                                            .filter_map(|part| {
                                                part.get("text").and_then(|t| t.as_str())
                                            })
                                            .collect::<Vec<_>>()
                                            .join("\n\n")
                                    })
                                    .unwrap_or_default();
                                let content_text = item
                                    .get("content")
                                    .and_then(|content| content.as_array())
                                    .map(|parts| {
                                        parts
                                            .iter()
                                            .filter_map(|part| {
                                                part.get("text").and_then(|t| t.as_str())
                                            })
                                            .collect::<Vec<_>>()
                                            .join("\n\n")
                                    })
                                    .unwrap_or_default();
                                let final_text = if !summary_text.is_empty() {
                                    summary_text
                                } else if !content_text.is_empty() {
                                    content_text
                                } else {
                                    match self.output.content.get(content_index) {
                                        Some(AssistantContent::Thinking(block)) => {
                                            block.thinking.clone()
                                        }
                                        _ => String::new(),
                                    }
                                };
                                if let Some(AssistantContent::Thinking(block)) =
                                    self.output.content.get_mut(content_index)
                                {
                                    block.thinking.clone_from(&final_text);
                                    block.thinking_signature = Some(item.to_string());
                                }
                                self.writer.push(AssistantMessageEvent::ThinkingEnd {
                                    content_index: content_index as u64,
                                    content: final_text,
                                    partial: self.output.clone(),
                                });
                            }
                        }
                    }
                    "message" => {
                        if let Some(content_index) = content_index {
                            if self.block_kind(content_index) == Some("text") {
                                let parts = item
                                    .get("content")
                                    .and_then(Value::as_array)
                                    .map(Vec::as_slice);
                                let text =
                                    parts.map(join_responses_message_parts).unwrap_or_default();
                                let signature = encode_text_signature_v1(
                                    item.get("id")
                                        .and_then(|value| value.as_str())
                                        .unwrap_or_default(),
                                    item.get("phase").and_then(|value| value.as_str()).and_then(
                                        |phase| match phase {
                                            "commentary" => Some(TextSignaturePhase::Commentary),
                                            "final_answer" => Some(TextSignaturePhase::FinalAnswer),
                                            _ => None,
                                        },
                                    ),
                                    item.get("status").and_then(Value::as_str),
                                    parts,
                                );
                                if let Some(AssistantContent::Text(block)) =
                                    self.output.content.get_mut(content_index)
                                {
                                    block.text.clone_from(&text);
                                    block.text_signature = Some(signature);
                                }
                                self.writer.push(AssistantMessageEvent::TextEnd {
                                    content_index: content_index as u64,
                                    content: text,
                                    partial: self.output.clone(),
                                });
                            }
                        }
                    }
                    "function_call" => {
                        if let Some(content_index) = content_index {
                            if self.block_kind(content_index) == Some("toolCall") {
                                let arguments_text = item
                                    .get("arguments")
                                    .and_then(|value| value.as_str())
                                    .filter(|text| !text.is_empty())
                                    .unwrap_or(&accumulated_arguments);
                                let arguments = if arguments_text.is_empty() {
                                    json!({})
                                } else {
                                    parse_streaming_json(Some(arguments_text))
                                };
                                let call_id = item
                                    .get("call_id")
                                    .and_then(|value| value.as_str())
                                    .unwrap_or("");
                                let item_id = item
                                    .get("id")
                                    .and_then(|value| value.as_str())
                                    .unwrap_or("");
                                let tool_call = ToolCall {
                                    id: format!("{call_id}|{item_id}"),
                                    name: item
                                        .get("name")
                                        .and_then(|value| value.as_str())
                                        .unwrap_or("")
                                        .to_string(),
                                    arguments: arguments.as_object().cloned().unwrap_or_default(),
                                    thought_signature: None,
                                    rest: Map::default(),
                                };
                                if let Some(AssistantContent::ToolCall(block)) =
                                    self.output.content.get_mut(content_index)
                                {
                                    *block = tool_call.clone();
                                }
                                self.writer.push(AssistantMessageEvent::ToolcallEnd {
                                    content_index: content_index as u64,
                                    tool_call,
                                    partial: self.output.clone(),
                                });
                            } else {
                                // No live block: emit a synthesized tool call.
                                let arguments_text = item
                                    .get("arguments")
                                    .and_then(|value| value.as_str())
                                    .unwrap_or("{}");
                                let arguments = parse_streaming_json(Some(arguments_text))
                                    .as_object()
                                    .cloned()
                                    .unwrap_or_default();
                                let call_id = item
                                    .get("call_id")
                                    .and_then(|value| value.as_str())
                                    .unwrap_or("");
                                let item_id = item
                                    .get("id")
                                    .and_then(|value| value.as_str())
                                    .unwrap_or("");
                                self.output
                                    .content
                                    .push(AssistantContent::ToolCall(ToolCall {
                                        id: format!("{call_id}|{item_id}"),
                                        name: item
                                            .get("name")
                                            .and_then(|value| value.as_str())
                                            .unwrap_or("")
                                            .to_string(),
                                        arguments,
                                        thought_signature: None,
                                        rest: Map::default(),
                                    }));
                                let content_index = self.output.content.len() - 1;
                                let tool_call = match self.output.content.last() {
                                    Some(AssistantContent::ToolCall(tool_call)) => {
                                        tool_call.clone()
                                    }
                                    _ => unreachable!("just pushed a tool call"),
                                };
                                self.writer.push(AssistantMessageEvent::ToolcallEnd {
                                    content_index: content_index as u64,
                                    tool_call,
                                    partial: self.output.clone(),
                                });
                            }
                        }
                    }
                    _ => {}
                }
            }
            "response.completed" | "response.incomplete" => {
                self.saw_terminal_response = true;
                let response = event.get("response").cloned().unwrap_or(Value::Null);
                if self.model.provider == "xai" {
                    if let Some(output_items) =
                        response.get("output").and_then(|value| value.as_array())
                    {
                        for item in output_items {
                            if item.get("type").and_then(|value| value.as_str())
                                != Some("reasoning")
                            {
                                continue;
                            }
                            let encrypted = item.get("encrypted_content");
                            if encrypted.is_none() || encrypted == Some(&Value::Null) {
                                continue;
                            }
                            let item_id = item
                                .get("id")
                                .and_then(|value| value.as_str())
                                .unwrap_or("");
                            for block in &mut self.output.content {
                                let AssistantContent::Thinking(thinking) = block else {
                                    continue;
                                };
                                let Some(signature) = &thinking.thinking_signature else {
                                    continue;
                                };
                                let Ok(mut stored) = serde_json::from_str::<Value>(signature)
                                else {
                                    continue;
                                };
                                if stored.get("id").and_then(|value| value.as_str())
                                    == Some(item_id)
                                    && stored.get("encrypted_content").is_none()
                                {
                                    if let Some(object) = stored.as_object_mut() {
                                        object.insert(
                                            "encrypted_content".into(),
                                            encrypted.cloned().unwrap_or(Value::Null),
                                        );
                                    }
                                    thinking.thinking_signature = Some(stored.to_string());
                                }
                            }
                        }
                    }
                }
                if let Some(id) = response.get("id").and_then(|value| value.as_str()) {
                    self.output.response_id = Some(id.to_string());
                }
                self.record_response_usage(&response);
                let status = response.get("status").and_then(|value| value.as_str());
                self.output.stop_reason = map_responses_stop_reason(status);
                let has_tool_call = self
                    .output
                    .content
                    .iter()
                    .any(|block| matches!(block, AssistantContent::ToolCall(_)));
                if has_tool_call && self.output.stop_reason == StopReason::Stop {
                    self.output.stop_reason = StopReason::ToolUse;
                }
                if self.output.stop_reason == StopReason::Error {
                    if let Some(status) = status {
                        self.output.stop_reason_raw = Some(status.to_string());
                    }
                }
            }
            "error" => {
                return Err(ProviderError::StreamFailure(
                    responses_error_stream_failure(event),
                ));
            }
            "response.failed" => {
                let response = event.get("response").cloned().unwrap_or(Value::Null);
                // A failed response can still bill tokens; keep its reported usage on the
                // error message before the stream error discards the turn (#4501).
                self.record_failed_response_usage(event);
                let error = response.get("error");
                let details = response.get("incomplete_details");
                let provider_error_type = error
                    .and_then(|error| error.get("code"))
                    .and_then(|value| value.as_str())
                    .or_else(|| {
                        details
                            .and_then(|details| details.get("reason"))
                            .and_then(|value| value.as_str())
                    });
                let msg = if let Some(error) = error {
                    format!(
                        "{}: {}",
                        error
                            .get("code")
                            .and_then(|value| value.as_str())
                            .unwrap_or("unknown"),
                        error
                            .get("message")
                            .and_then(|value| value.as_str())
                            .unwrap_or("no message")
                    )
                } else if let Some(reason) = details
                    .and_then(|details| details.get("reason"))
                    .and_then(|value| value.as_str())
                {
                    format!("incomplete: {reason}")
                } else {
                    "Unknown error (no error details in response)".to_string()
                };
                return Err(ProviderError::StreamFailure(StreamFailureError {
                    message: msg,
                    info: StreamFailureInfo {
                        kind: classify_stream_failure(provider_error_type, None),
                        provider_error_type: provider_error_type
                            .map(std::string::ToString::to_string),
                        ..StreamFailureInfo::unknown()
                    },
                }));
            }
            _ => {}
        }

        Ok(())
    }

    /// Record a terminal response's reported usage on the output message: split the token
    /// buckets (#4451), price them at the model's configured rates, then apply the
    /// service-tier hook.
    fn record_response_usage(&mut self, response: &Value) {
        if let Some(usage) = response.get("usage") {
            let input_details = usage.get("input_tokens_details");
            let cached_tokens = input_details
                .and_then(|details| details.get("cached_tokens"))
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
            let cache_write_tokens = input_details
                .and_then(|details| details.get("cache_write_tokens"))
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
            let input_tokens = usage
                .get("input_tokens")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
            // OpenAI includes cached and cache-written tokens in input_tokens; subtract
            // both so each bucket is priced at its own rate (#4451).
            self.output.usage = Usage {
                input: input_tokens
                    .saturating_sub(cached_tokens)
                    .saturating_sub(cache_write_tokens),
                output: usage
                    .get("output_tokens")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0),
                cache_read: cached_tokens,
                cache_write: cache_write_tokens,
                total_tokens: usage
                    .get("total_tokens")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0),
                cost: UsageCost::default(),
            };
        }
        calculate_cost(self.model, &mut self.output.usage, None);
        if let Some(apply) = &self.hooks.apply_service_tier_pricing {
            let response_tier = response
                .get("service_tier")
                .and_then(|value| value.as_str())
                .map(std::string::ToString::to_string);
            let request_tier = self.hooks.request_service_tier.map(|tier| {
                serde_json::to_value(tier)
                    .unwrap_or_default()
                    .as_str()
                    .unwrap_or_default()
                    .to_string()
            });
            let service_tier = match &self.hooks.resolve_service_tier {
                Some(resolve) => resolve(response_tier, request_tier),
                None => response_tier.or(request_tier),
            };
            apply(&mut self.output.usage, service_tier);
        }
    }

    /// Retain a `response.failed` event's reported usage on the output message (#4501): the
    /// stream error still surfaces, but the billed tokens and cost are not dropped with it.
    /// A failed event without a usage object invents none. Codex's mapper converts the event
    /// to its own error before the shared processor sees it, so its transport loops call this
    /// directly.
    pub(crate) fn record_failed_response_usage(&mut self, event: &Value) {
        if event.get("type").and_then(serde_json::Value::as_str) != Some("response.failed") {
            return;
        }
        let Some(response) = event.get("response") else {
            return;
        };
        if !response
            .get("usage")
            .is_some_and(serde_json::Value::is_object)
        {
            return;
        }
        self.record_response_usage(response);
    }

    /// Terminal stop reason of the message under construction (read through the processor so
    /// error-path checks can run while the borrow of the output message lives here).
    pub fn stop_reason(&self) -> StopReason {
        self.output.stop_reason
    }

    /// Raw stop-reason string of the message under construction.
    pub fn stop_reason_raw(&self) -> Option<&str> {
        self.output.stop_reason_raw.as_deref()
    }

    /// The TS catch settle: finalize tool-call blocks whose parsed preview may lag the accumulated
    /// text under the growth throttle. The outer providers call this on their error paths before
    /// the error event carries the message.
    pub fn settle_partial_tool_calls(&mut self) {
        for slot in self.slots.values_mut() {
            let Some(parsed) = slot.partial_json.flush() else {
                continue;
            };
            if let Some(AssistantContent::ToolCall(tool_call)) =
                self.output.content.get_mut(slot.content_index)
            {
                tool_call.arguments = parsed.as_object().cloned().unwrap_or_default();
            }
        }
    }

    /// Check invariants after the stream ended (port of the trailing checks).
    pub fn finish(&self) -> Result<(), ProviderError> {
        if self.model.provider == "xai" && !self.saw_terminal_response {
            return Err(ProviderError::StreamFailure(StreamFailureError {
                message: "xAI Responses stream ended before a terminal response event".to_string(),
                info: StreamFailureInfo {
                    kind: StreamFailureKind::Unknown,
                    ..StreamFailureInfo::unknown()
                },
            }));
        }
        Ok(())
    }
}

fn map_responses_stop_reason(status: Option<&str>) -> StopReason {
    match status {
        None | Some("completed" | "in_progress" | "queued") => StopReason::Stop,
        Some("incomplete") => StopReason::Length,
        Some(_) => StopReason::Error,
    }
}

/// Largest compact-JSON form of a redacted error event kept in a diagnostic, in bytes.
const RESPONSES_ERROR_RAW_SNIPPET_BYTES: usize = 512;

/// Explicit allowlist of safe scalar metadata keys retained when an `error` SSE
/// event carries no recognizable `code`, `message`, or `type`. Unrecognized
/// fields and their values are omitted so raw upstream headers/payloads never
/// leak into RPC error diagnostics.
const RESPONSES_ERROR_SAFE_FIELDS: &[&str] = &[
    "type",
    "code",
    "message",
    "param",
    "status",
    "event_id",
    "sequence_number",
];

struct ResponsesErrorDetails {
    code: Option<String>,
    message: Option<String>,
    error_type: Option<String>,
    param: Option<String>,
}

/// Read one error detail from an error event object, accepting string or numeric values and
/// skipping blank strings and nulls.
fn responses_error_field(object: Option<&Value>, key: &str) -> Option<String> {
    let field = object?.get(key)?;
    match field {
        Value::String(text) if !text.is_empty() => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

/// Collect the diagnostic fields of an `error` SSE event. The `openai` API puts `code`,
/// `message`, and `param` at the top level; gateways often nest them under an `error` object
/// instead. The
/// top-level `type` is the SSE event discriminator, so a nested error type wins there and the
/// bare `error` discriminator is never reported as a provider type.
fn responses_error_details(event: &Value) -> ResponsesErrorDetails {
    let nested = event.get("error").filter(|error| error.is_object());
    ResponsesErrorDetails {
        code: responses_error_field(Some(event), "code")
            .or_else(|| responses_error_field(nested, "code")),
        message: responses_error_field(Some(event), "message")
            .or_else(|| responses_error_field(nested, "message")),
        error_type: responses_error_field(nested, "type")
            .or_else(|| responses_error_field(Some(event), "type"))
            .filter(|error_type| error_type != "error"),
        param: responses_error_field(Some(event), "param")
            .or_else(|| responses_error_field(nested, "param")),
    }
}

fn redact_responses_error_object(
    object: &serde_json::Map<String, Value>,
    allow_nested_error: bool,
) -> serde_json::Map<String, Value> {
    let mut redacted = serde_json::Map::new();
    for &key in RESPONSES_ERROR_SAFE_FIELDS {
        if let Some(value) = object.get(key) {
            if matches!(
                value,
                Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_)
            ) {
                redacted.insert(key.to_string(), value.clone());
            }
        }
    }
    if allow_nested_error {
        if let Some(Value::Object(nested)) = object.get("error") {
            redacted.insert(
                "error".to_string(),
                Value::Object(redact_responses_error_object(nested, false)),
            );
        }
    }
    redacted
}

/// Compact JSON form of the redacted error event, keeping only allowlisted
/// metadata fields and bounded to [`RESPONSES_ERROR_RAW_SNIPPET_BYTES`] so an
/// unrecognized shape still leaves a diagnosable trace without leaking raw
/// unknown fields.
fn responses_error_redacted_snippet(event: &Value) -> Option<String> {
    let redacted = match event.as_object() {
        Some(object) => Value::Object(redact_responses_error_object(object, true)),
        None => Value::Object(serde_json::Map::new()),
    };
    let compact = serde_json::to_string(&redacted).ok()?;
    if compact.len() <= RESPONSES_ERROR_RAW_SNIPPET_BYTES {
        return Some(compact);
    }
    let mut end = RESPONSES_ERROR_RAW_SNIPPET_BYTES;
    while end > 0 && !compact.is_char_boundary(end) {
        end -= 1;
    }
    Some(format!("{}\u{2026}", &compact[..end]))
}

/// Build the stream failure for an `error` SSE event, preserving valid provider code/message
/// values and never rendering a blank diagnostic: an event with no recognizable code, message,
/// or type falls back to a bounded, allowlist-redacted snippet.
fn responses_error_stream_failure(event: &Value) -> StreamFailureError {
    use std::fmt::Write as _;
    let details = responses_error_details(event);
    let raw_snippet = responses_error_redacted_snippet(event);
    let provider_error_type = details.code.clone().or_else(|| details.error_type.clone());
    let mut message = match (&details.code, &details.message) {
        (Some(code), Some(text)) => format!("Error Code {code}: {text}"),
        (Some(code), None) => format!("Error Code {code}"),
        (None, Some(text)) => format!("Error: {text}"),
        (None, None) => String::new(),
    };
    let mut extras: Vec<String> = Vec::new();
    if let Some(error_type) = &details.error_type {
        if message.is_empty() {
            message = format!("Error type {error_type}");
        } else {
            extras.push(format!("type {error_type}"));
        }
    }
    if let Some(param) = &details.param {
        extras.push(format!("param {param}"));
    }
    if message.is_empty() {
        message = format!(
            "Error event with no code or message: {}",
            raw_snippet.as_deref().unwrap_or("{}")
        );
    } else if !extras.is_empty() {
        let _ = write!(message, " ({})", extras.join(", "));
    }
    // A numeric code in the HTTP status range is a gateway echoing that status: feed it to the
    // status arms so rate-limit and server failures classify. Other numeric codes (e.g. `1001`)
    // are gateway-specific and stay unclassified. The code classifies first and a nested error
    // type is the fallback, so a gateway `type` is not ignored whenever a code is present.
    let status = details
        .code
        .as_deref()
        .and_then(|code| code.parse::<u16>().ok())
        .filter(|status| (100..=599).contains(status));
    let kind = match classify_stream_failure(details.code.as_deref(), status) {
        StreamFailureKind::Unknown => {
            classify_stream_failure(details.error_type.as_deref(), status)
        }
        kind => kind,
    };
    StreamFailureError {
        message,
        info: StreamFailureInfo {
            kind,
            provider_error_type,
            status,
            raw: if details.code.is_none() && details.message.is_none() {
                raw_snippet
            } else {
                None
            },
            ..StreamFailureInfo::unknown()
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event_stream::{create_assistant_message_event_stream, initial_assistant_message};
    use crate::providers::openai_responses_shared::{
        convert_responses_messages, ConvertResponsesMessagesOptions, OPENAI_TOOL_CALL_PROVIDERS,
    };
    use crate::types::{Context, Message};

    fn error_event_stream_failure(event: &Value) -> StreamFailureError {
        let model: Model = serde_json::from_value(json!({
            "id": "gpt-5", "name": "GPT-5", "provider": "openai", "api": "openai-responses",
            "baseUrl": "https://unused.invalid", "reasoning": true, "input": ["text"],
            "contextWindow": 10000, "maxTokens": 100,
            "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0}
        }))
        .unwrap();
        let mut output = initial_assistant_message(&model.api, &model.provider, &model.id);
        let (writer, _stream) = create_assistant_message_event_stream();
        let mut processor = ResponsesStreamProcessor::new(
            &model,
            &mut output,
            &writer,
            ResponsesStreamHooks::default(),
        );
        match processor.handle_event(event) {
            Err(ProviderError::StreamFailure(failure)) => failure,
            other => panic!("expected a stream failure, got {other:?}"),
        }
    }

    #[test]
    fn error_event_with_string_code_and_message_keeps_the_diagnostic() {
        let failure = error_event_stream_failure(&json!({
            "type": "error",
            "code": "server_error",
            "message": "The server had an error while processing your request."
        }));
        assert_eq!(
            failure.message,
            "Error Code server_error: The server had an error while processing your request."
        );
        assert_eq!(
            failure.info.provider_error_type.as_deref(),
            Some("server_error")
        );
        assert_eq!(failure.info.kind, StreamFailureKind::ServerError);
        assert_eq!(failure.info.raw, None);
    }

    #[test]
    fn error_event_with_nested_error_fields_preserves_code_and_message() {
        let failure = error_event_stream_failure(&json!({
            "type": "error",
            "error": {"code": 429, "message": "Rate limit exceeded", "type": "rate_limit_error"}
        }));
        assert_eq!(
            failure.message,
            "Error Code 429: Rate limit exceeded (type rate_limit_error)"
        );
        assert_eq!(failure.info.provider_error_type.as_deref(), Some("429"));
        assert_eq!(failure.info.raw, None);
    }

    #[test]
    fn error_event_with_a_numeric_code_is_not_blank() {
        let failure = error_event_stream_failure(&json!({
            "type": "error",
            "code": 429,
            "message": "Too many requests"
        }));
        assert_eq!(failure.message, "Error Code 429: Too many requests");
        assert_eq!(failure.info.provider_error_type.as_deref(), Some("429"));
    }

    #[test]
    fn error_event_with_only_a_nested_type_reports_it() {
        let failure = error_event_stream_failure(&json!({
            "type": "error",
            "error": {"type": "insufficient_quota"}
        }));
        assert_eq!(failure.message, "Error type insufficient_quota");
        assert_eq!(
            failure.info.provider_error_type.as_deref(),
            Some("insufficient_quota")
        );
    }

    #[test]
    fn error_event_with_param_appends_it() {
        let failure = error_event_stream_failure(&json!({
            "type": "error",
            "code": "invalid_request_error",
            "message": "Invalid value for messages",
            "param": "messages"
        }));
        assert_eq!(
            failure.message,
            "Error Code invalid_request_error: Invalid value for messages (param messages)"
        );
    }

    #[test]
    fn error_event_with_no_code_or_message_falls_back_to_the_raw_event() {
        let failure = error_event_stream_failure(&json!({"type": "error"}));
        assert_eq!(
            failure.message,
            "Error event with no code or message: {\"type\":\"error\"}"
        );
        assert_eq!(failure.info.raw.as_deref(), Some("{\"type\":\"error\"}"));
        assert_eq!(failure.info.provider_error_type, None);
    }

    #[test]
    fn error_event_with_blank_and_nested_empty_fields_falls_back_to_the_raw_event() {
        let failure = error_event_stream_failure(&json!({
            "type": "error",
            "code": null,
            "message": null,
            "error": {}
        }));
        assert!(
            failure
                .message
                .starts_with("Error event with no code or message: "),
            "the diagnostic is never blank: {}",
            failure.message
        );
        assert!(
            failure.message.contains("\"error\":{}"),
            "{}",
            failure.message
        );
        assert!(failure.info.raw.is_some());
    }

    #[test]
    fn error_event_with_a_numeric_code_classifies_via_the_status_arm() {
        let failure = error_event_stream_failure(&json!({
            "type": "error",
            "code": 429,
            "message": "Too many requests"
        }));
        assert_eq!(failure.info.kind, StreamFailureKind::RateLimit);
        assert_eq!(failure.info.provider_error_type.as_deref(), Some("429"));
        assert_eq!(failure.info.status, Some(429));

        let failure = error_event_stream_failure(&json!({
            "type": "error",
            "code": 500,
            "message": "Internal server error"
        }));
        assert_eq!(failure.info.kind, StreamFailureKind::ServerError);
        assert_eq!(failure.info.status, Some(500));
    }

    #[test]
    fn error_event_with_a_non_http_numeric_code_stays_unclassified() {
        let failure = error_event_stream_failure(&json!({
            "type": "error",
            "code": 1001,
            "message": "gateway session expired"
        }));
        assert_eq!(failure.info.kind, StreamFailureKind::Unknown);
        assert_eq!(failure.info.status, None);
        assert_eq!(failure.info.provider_error_type.as_deref(), Some("1001"));
    }

    #[test]
    fn error_event_classifies_from_a_nested_type_when_the_code_does_not() {
        let failure = error_event_stream_failure(&json!({
            "type": "error",
            "error": {"code": "upstream_error", "message": "slow down", "type": "rate_limit_error"}
        }));
        assert_eq!(
            failure.message,
            "Error Code upstream_error: slow down (type rate_limit_error)"
        );
        assert_eq!(failure.info.kind, StreamFailureKind::RateLimit);
    }

    #[test]
    fn error_event_raw_fallback_is_bounded_to_512_bytes() {
        let failure = error_event_stream_failure(&json!({
            "type": "error",
            "event_id": "x".repeat(4096)
        }));
        let snippet = failure
            .info
            .raw
            .as_deref()
            .expect("the redacted fallback is retained");
        assert!(
            snippet.len() <= RESPONSES_ERROR_RAW_SNIPPET_BYTES + '\u{2026}'.len_utf8(),
            "the snippet stays bounded: {} bytes",
            snippet.len()
        );
        assert!(snippet.ends_with('\u{2026}'), "{snippet}");
    }

    #[test]
    fn error_event_fallback_redacts_unrecognized_fields() {
        let opaque_top = "SYNTHETIC_TOP_OPAQUE_MARKER_4551";
        let opaque_nested = "SYNTHETIC_NESTED_OPAQUE_MARKER_4551";
        let failure = error_event_stream_failure(&json!({
            "type": "error",
            "event_id": "evt_safe_4551",
            "sequence_number": 7,
            "unrecognized_header": opaque_top,
            "error": {
                "status": 502,
                "opaque_payload": opaque_nested,
            }
        }));
        assert!(
            failure
                .message
                .starts_with("Error event with no code or message: "),
            "diagnostic must stay nonblank: {}",
            failure.message
        );
        assert!(
            failure.message.contains("evt_safe_4551"),
            "allowlisted event_id retained: {}",
            failure.message
        );
        assert!(
            failure.message.contains("\"sequence_number\":7"),
            "allowlisted sequence_number retained: {}",
            failure.message
        );
        assert!(
            failure.message.contains("\"status\":502"),
            "allowlisted nested status retained: {}",
            failure.message
        );
        let raw = failure
            .info
            .raw
            .as_deref()
            .expect("redacted raw fallback present");
        for (label, forbidden) in [
            ("top-level value", opaque_top),
            ("nested value", opaque_nested),
            ("top-level key", "unrecognized_header"),
            ("nested key", "opaque_payload"),
        ] {
            assert!(
                !failure.message.contains(forbidden),
                "message leaked unrecognized {label}"
            );
            assert!(
                !raw.contains(forbidden),
                "info.raw leaked unrecognized {label}"
            );
        }
    }

    #[test]
    fn completed_reasoning_is_preserved_for_replay() {
        let model: Model = serde_json::from_value(json!({
            "id": "gpt-5", "name": "GPT-5", "provider": "openai", "api": "openai-responses",
            "baseUrl": "https://unused.invalid", "reasoning": true, "input": ["text"],
            "contextWindow": 10000, "maxTokens": 100,
            "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0}
        }))
        .unwrap();
        let mut output = initial_assistant_message(&model.api, &model.provider, &model.id);
        let (writer, _stream) = create_assistant_message_event_stream();
        let reasoning = json!({
            "id": "rs_test", "type": "reasoning", "status": "completed",
            "summary": [{"type": "summary_text", "text": "A reasoning summary."}],
            "encrypted_content": "opaque-reasoning"
        });
        {
            let mut processor = ResponsesStreamProcessor::new(
                &model,
                &mut output,
                &writer,
                ResponsesStreamHooks::default(),
            );
            for event in [
                json!({"type": "response.output_item.added", "output_index": 0,
                    "item": {"id": "rs_test", "type": "reasoning", "summary": []}}),
                json!({"type": "response.reasoning_summary_text.delta", "output_index": 0,
                    "summary_index": 0, "delta": "A reasoning summary."}),
                json!({"type": "response.output_item.done", "output_index": 0, "item": reasoning}),
            ] {
                processor.handle_event(&event).unwrap();
            }
        }
        let replay = convert_responses_messages(
            &model,
            &Context {
                system_prompt: None,
                messages: vec![Message::Assistant(output)],
                tools: None,
            },
            &OPENAI_TOOL_CALL_PROVIDERS,
            ConvertResponsesMessagesOptions::default(),
        );
        assert_eq!(replay, vec![reasoning]);
    }

    #[test]
    fn function_call_done_keeps_accumulated_arguments() {
        let model: Model = serde_json::from_value(json!({
            "id": "gpt-5", "name": "GPT-5", "provider": "openai", "api": "openai-responses",
            "baseUrl": "https://unused.invalid", "reasoning": true, "input": ["text"],
            "contextWindow": 10000, "maxTokens": 100,
            "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0}
        }))
        .unwrap();
        let mut output = initial_assistant_message(&model.api, &model.provider, &model.id);
        let (writer, _stream) = create_assistant_message_event_stream();
        {
            let mut processor = ResponsesStreamProcessor::new(
                &model,
                &mut output,
                &writer,
                ResponsesStreamHooks::default(),
            );
            for event in [
                json!({"type": "response.output_item.added", "output_index": 0,
                    "item": {"id": "fc_test", "type": "function_call", "call_id": "call_test",
                        "name": "get_weather", "arguments": ""}}),
                json!({"type": "response.function_call_arguments.delta", "output_index": 0,
                    "delta": "{\"city\":\"Par"}),
                json!({"type": "response.function_call_arguments.delta", "output_index": 0,
                    "delta": "is\"}"}),
                json!({"type": "response.output_item.done", "output_index": 0,
                    "item": {"id": "fc_test", "type": "function_call", "call_id": "call_test",
                        "name": "get_weather", "arguments": ""}}),
            ] {
                processor.handle_event(&event).unwrap();
            }
        }
        match &output.content[0] {
            AssistantContent::ToolCall(tool_call) => {
                assert_eq!(tool_call.name, "get_weather");
                assert_eq!(
                    tool_call.arguments,
                    json!({"city": "Paris"}).as_object().cloned().unwrap()
                );
            }
            other => panic!("expected tool call, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn reasoning_summary_text_delta_lazily_initializes_missing_part_and_text() {
        let model: Model = serde_json::from_value(json!({
            "id": "gpt-5", "name": "GPT-5", "provider": "openai", "api": "openai-responses",
            "baseUrl": "https://unused.invalid", "reasoning": true, "input": ["text"],
            "contextWindow": 10000, "maxTokens": 100,
            "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0}
        }))
        .unwrap();

        // Case 1: delta arrives before any `response.reasoning_summary_part.added`.
        let mut output = initial_assistant_message(&model.api, &model.provider, &model.id);
        let (writer, stream) = create_assistant_message_event_stream();
        {
            let mut processor = ResponsesStreamProcessor::new(
                &model,
                &mut output,
                &writer,
                ResponsesStreamHooks::default(),
            );
            for event in [
                json!({"type": "response.output_item.added", "output_index": 0,
                    "item": {"id": "rs_1", "type": "reasoning", "summary": []}}),
                json!({"type": "response.reasoning_summary_text.delta", "output_index": 0,
                    "summary_index": 0, "delta": "First "}),
                json!({"type": "response.reasoning_summary_text.delta", "output_index": 0,
                    "summary_index": 0, "delta": "thought."}),
            ] {
                processor.handle_event(&event).unwrap();
            }
        }
        writer.end(Some(output.clone()));
        let deltas: Vec<String> = stream
            .collect()
            .await
            .into_iter()
            .filter_map(|event| match event {
                AssistantMessageEvent::ThinkingDelta { delta, .. } => Some(delta),
                _ => None,
            })
            .collect();
        assert_eq!(deltas, vec!["First ", "thought."]);
        match &output.content[0] {
            AssistantContent::Thinking(block) => assert_eq!(block.thinking, "First thought."),
            other => panic!("expected thinking block, got {other:?}"),
        }

        // Case 2: `reasoning_summary_part.added` omits `"text"`.
        let mut output = initial_assistant_message(&model.api, &model.provider, &model.id);
        let (writer, stream) = create_assistant_message_event_stream();
        {
            let mut processor = ResponsesStreamProcessor::new(
                &model,
                &mut output,
                &writer,
                ResponsesStreamHooks::default(),
            );
            for event in [
                json!({"type": "response.output_item.added", "output_index": 0,
                    "item": {"id": "rs_2", "type": "reasoning"}}),
                json!({"type": "response.reasoning_summary_part.added", "output_index": 0,
                    "part": {"type": "summary_text"}}),
                json!({"type": "response.reasoning_summary_text.delta", "output_index": 0,
                    "summary_index": 0, "delta": "Second thought."}),
            ] {
                processor.handle_event(&event).unwrap();
            }
        }
        writer.end(Some(output.clone()));
        let deltas: Vec<String> = stream
            .collect()
            .await
            .into_iter()
            .filter_map(|event| match event {
                AssistantMessageEvent::ThinkingDelta { delta, .. } => Some(delta),
                _ => None,
            })
            .collect();
        assert_eq!(deltas, vec!["Second thought."]);
        match &output.content[0] {
            AssistantContent::Thinking(block) => assert_eq!(block.thinking, "Second thought."),
            other => panic!("expected thinking block, got {other:?}"),
        }
    }

    /// Discussion #4451: a terminal response reports cache reads and cache writes in
    /// `input_tokens_details`, both included in `input_tokens`; each bucket is priced at its own
    /// configured rate instead of billing writes as ordinary input.
    #[test]
    fn completed_usage_prices_reported_cache_reads_and_writes() {
        let model: Model = serde_json::from_value(json!({
            "id": "gpt-5", "name": "GPT-5", "provider": "openai", "api": "openai-responses",
            "baseUrl": "https://unused.invalid", "reasoning": false, "input": ["text"],
            "contextWindow": 10000, "maxTokens": 100,
            "cost": {"input": 2, "output": 0, "cacheRead": 0.1, "cacheWrite": 2.5}
        }))
        .unwrap();
        let mut output = initial_assistant_message(&model.api, &model.provider, &model.id);
        let (writer, _stream) = create_assistant_message_event_stream();
        {
            let mut processor = ResponsesStreamProcessor::new(
                &model,
                &mut output,
                &writer,
                ResponsesStreamHooks::default(),
            );
            processor
                .handle_event(&json!({
                    "type": "response.completed",
                    "response": {
                        "id": "resp_usage",
                        "usage": {
                            "input_tokens": 12000,
                            "output_tokens": 100,
                            "total_tokens": 12100,
                            "input_tokens_details": {"cached_tokens": 4000, "cache_write_tokens": 7000}
                        }
                    }
                }))
                .unwrap();
        }
        assert_eq!(
            (
                output.usage.input,
                output.usage.cache_read,
                output.usage.cache_write,
                output.usage.output
            ),
            (1000, 4000, 7000, 100)
        );
        assert_eq!(output.usage.total_tokens, 12100);
        // $2/M ordinary + $0.10/M reads + $2.50/M writes on the input side = $0.01990.
        assert!((output.usage.cost.input.as_f64() - 0.002).abs() < 1e-12);
        assert!((output.usage.cost.cache_read.as_f64() - 0.000_4).abs() < 1e-12);
        assert!((output.usage.cost.cache_write.as_f64() - 0.017_5).abs() < 1e-12);
        assert!((output.usage.cost.total.as_f64() - 0.019_9).abs() < 1e-12);
    }

    /// Discussion #4501: a `response.failed` event can still carry billed usage; the stream
    /// error surfaces unchanged while the message keeps the reported buckets and their
    /// configured-rate cost.
    #[test]
    fn failed_response_retains_reported_usage_on_stream_error() {
        let model: Model = serde_json::from_value(json!({
            "id": "gpt-5", "name": "GPT-5", "provider": "openai", "api": "openai-responses",
            "baseUrl": "https://unused.invalid", "reasoning": false, "input": ["text"],
            "contextWindow": 10000, "maxTokens": 100,
            "cost": {"input": 2, "output": 10, "cacheRead": 0.1, "cacheWrite": 2.5}
        }))
        .unwrap();
        let mut output = initial_assistant_message(&model.api, &model.provider, &model.id);
        let (writer, _stream) = create_assistant_message_event_stream();
        {
            let mut processor = ResponsesStreamProcessor::new(
                &model,
                &mut output,
                &writer,
                ResponsesStreamHooks::default(),
            );
            let result = processor.handle_event(&json!({
                "type": "response.failed",
                "sequence_number": 1,
                "response": {
                    "id": "resp_fixture",
                    "status": "failed",
                    "error": {"code": "server_error", "message": "fixture failure"},
                    "usage": {
                        "input_tokens": 1000,
                        "input_tokens_details": {"cached_tokens": 200, "cache_write_tokens": 100},
                        "output_tokens": 50,
                        "output_tokens_details": {"reasoning_tokens": 0},
                        "total_tokens": 1050
                    }
                }
            }));
            let Err(ProviderError::StreamFailure(failure)) = result else {
                panic!("expected a stream failure");
            };
            assert_eq!(failure.message, "server_error: fixture failure");
        }
        // 700 ordinary input, 200 cache reads, 100 cache writes, 50 output (#4451 split).
        assert_eq!(
            (
                output.usage.input,
                output.usage.cache_read,
                output.usage.cache_write,
                output.usage.output
            ),
            (700, 200, 100, 50)
        );
        assert_eq!(output.usage.total_tokens, 1050);
        // $2/M input + $10/M output + $0.10/M reads + $2.50/M writes = $0.00217.
        assert!((output.usage.cost.total.as_f64() - 0.00217).abs() < 1e-12);
    }

    /// Discussion #4501: a failed event without a usage object invents none.
    #[test]
    fn failed_response_without_usage_invents_nothing() {
        let model: Model = serde_json::from_value(json!({
            "id": "gpt-5", "name": "GPT-5", "provider": "openai", "api": "openai-responses",
            "baseUrl": "https://unused.invalid", "reasoning": false, "input": ["text"],
            "contextWindow": 10000, "maxTokens": 100,
            "cost": {"input": 2, "output": 10, "cacheRead": 0.1, "cacheWrite": 2.5}
        }))
        .unwrap();
        for response in [
            json!({"id": "resp_a", "status": "failed",
                   "error": {"code": "server_error", "message": "fixture failure"}}),
            json!({"id": "resp_b", "status": "failed", "usage": null,
                   "error": {"code": "server_error", "message": "fixture failure"}}),
        ] {
            let mut output = initial_assistant_message(&model.api, &model.provider, &model.id);
            let (writer, _stream) = create_assistant_message_event_stream();
            let mut processor = ResponsesStreamProcessor::new(
                &model,
                &mut output,
                &writer,
                ResponsesStreamHooks::default(),
            );
            let result = processor.handle_event(&json!({
                "type": "response.failed", "response": response
            }));
            assert!(
                matches!(result, Err(ProviderError::StreamFailure(_))),
                "the stream error still surfaces"
            );
            assert_eq!(output.usage, Usage::default(), "no usage must be invented");
        }
    }
}
