use super::{AssistantMessage, ChatEntry, MessageBlock, ToolCallCard, ToolResultView, Value};

pub fn apply_streamed_tool_card(
    view: &mut crate::view::AgentView,
    id: &str,
    name: &str,
    args: &Value,
) {
    if id.is_empty() || name.is_empty() {
        return;
    }
    let card_index = view.chat.iter().rposition(
        |entry| matches!(entry, ChatEntry::Tool(card) if card.id == id && !card.aborted),
    );
    match card_index {
        Some(index) => {
            view.prepare_entry_mutation(index);
            if let Some(ChatEntry::Tool(card)) = view.chat.get_mut(index) {
                card.name = name.to_string();
                card.args = args.clone();
            }
            view.mark_entry_stale(index);
        }
        None => view.push_entry(ChatEntry::Tool(Box::new(ToolCallCard {
            id: id.to_string(),
            name: name.to_string(),
            args: args.clone(),
            started: false,
            ..Default::default()
        }))),
    }
}

pub fn settle_pending_tool_cards<S: std::hash::BuildHasher + Default>(
    view: &mut crate::view::AgentView,
    pending: &mut std::collections::HashSet<String, S>,
    aborted: &mut std::collections::HashSet<String, S>,
    text: &str,
) {
    for tool_call_id in pending.drain() {
        let card_index = view
            .chat
            .iter()
            .rposition(|entry| matches!(entry, ChatEntry::Tool(card) if card.id == tool_call_id));
        if card_index.is_some_and(
            |index| matches!(&view.chat[index], ChatEntry::Tool(card) if card.ended_at.is_some()),
        ) {
            continue;
        }
        aborted.insert(tool_call_id.clone());
        if let Some(index) = card_index {
            view.prepare_entry_mutation(index);
            if let Some(ChatEntry::Tool(card)) = view.chat.get_mut(index) {
                let result = card.result.get_or_insert_with(|| ToolResultView {
                    content: vec![serde_json::json!({ "type": "text", "text": text })],
                    details: serde_json::Value::Null,
                    is_error: true,
                });
                result.is_error = true;
                card.result_partial = false;
                card.ended_at = Some(std::time::Instant::now());
                card.aborted = true;
                view.mark_entry_stale(index);
            }
        }
    }
}

pub fn apply_tool_execution_start(
    view: &mut crate::view::AgentView,
    tool_call_id: &str,
    tool_name: &str,
    args: Value,
) {
    let card_index = view.chat.iter().rposition(
        |entry| matches!(entry, ChatEntry::Tool(card) if card.id == tool_call_id && !card.aborted),
    );
    if let Some(index) = card_index {
        view.prepare_entry_mutation(index);
        if let Some(ChatEntry::Tool(card)) = view.chat.get_mut(index) {
            card.started = true;
            card.started_at = Some(std::time::Instant::now());
            if card.name.is_empty() && !tool_name.is_empty() {
                card.name = tool_name.to_string();
            }
            if !args.is_null() {
                card.args = args;
            }
            view.mark_entry_stale(index);
        }
        return;
    }
    view.push_entry(ChatEntry::Tool(Box::new(ToolCallCard {
        id: tool_call_id.to_string(),
        name: tool_name.to_string(),
        args,
        started: true,
        started_at: Some(std::time::Instant::now()),
        ..Default::default()
    })));
}

pub struct AssistantErrorRow {
    pub text: String,
    pub aborted: bool,
}

#[must_use]
pub fn is_superseded_attempt_row(entry: &ChatEntry) -> bool {
    matches!(
        entry,
        ChatEntry::Assistant(assistant)
            if assistant
                .error
                .as_deref()
                .is_some_and(|text| text.starts_with("Error: "))
                && !assistant.aborted
                && assistant.blocks.is_empty()
                && !assistant.has_tool_calls
    )
}

pub fn assistant_error_row(
    message: &Value,
    tool_calls: &[(String, String, Value)],
) -> Option<AssistantErrorRow> {
    let stop_reason = message.get("stopReason").and_then(Value::as_str);
    match stop_reason {
        Some("aborted") => Some(AssistantErrorRow {
            text: message
                .get("errorMessage")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty() && *text != "Request was aborted")
                .unwrap_or("Operation aborted")
                .to_string(),
            aborted: true,
        }),
        Some("error") if tool_calls.is_empty() => Some(AssistantErrorRow {
            text: format!(
                "Error: {}",
                message
                    .get("errorMessage")
                    .and_then(Value::as_str)
                    .filter(|text| !text.is_empty())
                    .unwrap_or("Unknown error")
            ),
            aborted: false,
        }),
        Some("length") if tool_calls.is_empty() => {
            let (blocks, _) = assistant_message_parts(message);
            let has_text = blocks
                .iter()
                .any(|block| matches!(block, MessageBlock::Text(text) if !text.trim().is_empty()));
            if has_text {
                return None;
            }
            let has_thinking = blocks.iter().any(
                |block| matches!(block, MessageBlock::Thinking(text) if !text.trim().is_empty()),
            );
            let output_tokens = message
                .get("usage")
                .and_then(|usage| usage.get("output"))
                .and_then(Value::as_u64)
                .filter(|tokens| *tokens > 0);
            let text = match (has_thinking, output_tokens) {
                (true, Some(tokens)) => format!(
                    "Response truncated at the output token limit after {tokens} output tokens of reasoning with no visible reply. Lower thinking effort or continue in a follow-up."
                ),
                (true, None) => "Response truncated at the output token limit during reasoning with no visible reply. Lower thinking effort or continue in a follow-up.".to_string(),
                (false, Some(tokens)) => format!(
                    "Response truncated at the output token limit ({tokens} output tokens) with no visible reply or completed tool call. Compact or continue in a follow-up."
                ),
                (false, None) => "Response truncated at the output token limit with no visible reply or completed tool call. Compact or continue in a follow-up.".to_string(),
            };
            Some(AssistantErrorRow {
                text,
                aborted: false,
            })
        }
        _ => None,
    }
}

#[must_use]
pub fn assistant_value_to_entries(message: &Value) -> Vec<ChatEntry> {
    let (blocks, tool_calls) = assistant_message_parts(message);
    let error = assistant_error_row(message, &tool_calls);
    if blocks.is_empty() && tool_calls.is_empty() && error.is_none() {
        return Vec::new();
    }
    let mut entries = Vec::new();
    if !blocks.is_empty() || error.is_some() {
        entries.push(ChatEntry::Assistant(Box::new(AssistantMessage {
            blocks,
            has_tool_calls: !tool_calls.is_empty(),
            streaming: false,
            error: error.as_ref().map(|row| row.text.clone()),
            aborted: error.as_ref().is_some_and(|row| row.aborted),
        })));
    }
    for (id, name, args) in tool_calls {
        entries.push(ChatEntry::Tool(Box::new(ToolCallCard {
            id,
            name,
            args,
            started: false,
            ..Default::default()
        })));
    }
    entries
}

pub fn assistant_message_parts(
    message: &Value,
) -> (Vec<MessageBlock>, Vec<(String, String, Value)>) {
    let mut blocks = Vec::new();
    let mut tool_calls = Vec::new();
    match message.get("content") {
        Some(Value::String(text)) => {
            if !text.is_empty() {
                blocks.push(MessageBlock::Text(text.clone()));
            }
        }
        Some(Value::Array(array)) => {
            for block in array {
                let block_type = block.get("type").and_then(Value::as_str);
                match block_type {
                    Some("thinking") => {
                        let thinking = block.get("thinking").and_then(Value::as_str);
                        if let Some(thinking) = thinking.filter(|text| !text.trim().is_empty()) {
                            blocks.push(MessageBlock::Thinking(thinking.to_string()));
                        }
                    }
                    Some("text") => {
                        let text = block.get("text").and_then(Value::as_str);
                        if let Some(text) = text.filter(|text| !text.trim().is_empty()) {
                            blocks.push(MessageBlock::Text(text.to_string()));
                        }
                    }
                    Some("toolCall") => {
                        tool_calls.push((
                            block
                                .get("id")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string(),
                            block
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string(),
                            block.get("arguments").cloned().unwrap_or(Value::Null),
                        ));
                    }
                    None => {
                        let text = block.get("text").and_then(Value::as_str);
                        if let Some(text) = text.filter(|text| !text.is_empty()) {
                            blocks.push(MessageBlock::Text(text.to_string()));
                        }
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
    (blocks, tool_calls)
}
