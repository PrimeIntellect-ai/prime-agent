use std::io::BufRead;
use std::path::Path;

use pa_types::session::{AgentMessage, CustomMessage};
use serde_json::Value;

pub const SESSION_FORKED_CUSTOM_TYPE: &str = "session_forked";

fn normalized_log_path(path: &Path) -> String {
    path.display().to_string().replace('\\', "/")
}

fn is_regular_file(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|meta| meta.is_file())
}

#[must_use]
pub fn notice_message(active_log: &Path, origin_log: &Path) -> CustomMessage {
    let active = normalized_log_path(active_log);
    let origin = normalized_log_path(origin_log);
    CustomMessage {
        custom_type: SESSION_FORKED_CUSTOM_TYPE.to_string(),
        content: pa_types::ai::UserContent::Text(format!(
            "<harness_notice kind=\"session_forked\">\n\
             This session was forked from {origin}.\n\
             Current active conversation log (supersedes any earlier conversation log path): {active}\n\
             </harness_notice>"
        )),
        display: false,
        details: Some(serde_json::json!({
            "activeConversationLog": active,
            "originConversationLog": origin,
        })),
        timestamp: crate::session_engine::refine::now_millis(),
        rest: serde_json::Map::default(),
    }
}

fn details_match_active(details: Option<&Value>, active: &str) -> bool {
    details
        .and_then(|value| value.get("activeConversationLog"))
        .and_then(Value::as_str)
        == Some(active)
}

#[must_use]
pub fn has_notice_for_log(existing_messages: &[AgentMessage], active_log: &Path) -> bool {
    let active = normalized_log_path(active_log);
    if existing_messages.iter().any(|message| {
        matches!(
            message,
            AgentMessage::Custom(custom)
                if custom.custom_type == SESSION_FORKED_CUSTOM_TYPE
                    && details_match_active(custom.details.as_ref(), &active)
        )
    }) {
        return true;
    }
    if !is_regular_file(active_log) {
        return false;
    }
    let Ok(file) = std::fs::File::open(active_log) else {
        return false;
    };
    for line in std::io::BufReader::new(file).lines().map_while(Result::ok) {
        if !line.contains(SESSION_FORKED_CUSTOM_TYPE) {
            continue;
        }
        let Ok(row) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let custom_type = row
            .get("customType")
            .and_then(Value::as_str)
            .or_else(|| row.pointer("/message/customType").and_then(Value::as_str));
        if custom_type != Some(SESSION_FORKED_CUSTOM_TYPE) {
            continue;
        }
        let details = row
            .get("details")
            .or_else(|| row.pointer("/message/details"));
        if details_match_active(details, &active) {
            return true;
        }
    }
    false
}

/// Whether `session_file` already contains persisted conversation history
/// (messages, compactions, or branch summaries). Used to distinguish real
/// transcript forks (`fork_from`) from freshly created parented sessions
/// (e.g. RPC `new_session` with `parent_session`) that have no inherited
/// prompt prefix to preserve.
#[must_use]
pub fn has_persisted_conversation_history(session_file: &Path) -> bool {
    if !is_regular_file(session_file) {
        return false;
    }
    let Ok(file) = std::fs::File::open(session_file) else {
        return false;
    };
    for line in std::io::BufReader::new(file).lines().map_while(Result::ok) {
        let Ok(row) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if matches!(
            row.get("type").and_then(Value::as_str),
            Some("message" | "compaction" | "branch_summary")
        ) {
            return true;
        }
    }
    false
}
