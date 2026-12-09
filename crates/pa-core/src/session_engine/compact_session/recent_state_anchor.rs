use super::{message_from_entry, AgentMessage, FileEntry};

const RECENT_STATE_ANCHOR_MAX_CHARS: usize = 2_000;

pub(super) fn extract_recent_state_anchor(
    entries: &[FileEntry],
    kept_start: usize,
    kept_end: usize,
) -> Option<String> {
    for entry in entries[kept_start..kept_end].iter().rev() {
        let Some(AgentMessage::Assistant(assistant)) = message_from_entry(entry) else {
            continue;
        };
        let text = assistant
            .content
            .iter()
            .filter_map(|block| match block {
                pa_types::ai::AssistantContentBlock::Text(text) => Some(text.text.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
            .trim()
            .to_string();
        if text.is_empty() {
            continue;
        }
        let chars = text.chars().count();
        return Some(if chars > RECENT_STATE_ANCHOR_MAX_CHARS {
            text.chars()
                .skip(chars - RECENT_STATE_ANCHOR_MAX_CHARS)
                .collect()
        } else {
            text
        });
    }
    None
}
