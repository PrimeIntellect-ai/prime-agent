use std::path::Path;

use pa_types::session::{CustomMessage, FileEntry};
use serde_json::Value;

use crate::session::manager::SessionManager;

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

fn branch_has_notice(entries: &[&FileEntry], active: &str) -> bool {
    entries.iter().any(|entry| {
        matches!(
            entry,
            FileEntry::CustomMessage { payload, .. }
                if payload.custom_type == SESSION_FORKED_CUSTOM_TYPE
                    && details_match_active(payload.details.as_ref(), active)
        )
    })
}

/// Whether the active branch of `session` already contains a `session_forked`
/// notice for `active_log`.
///
/// Inspects the active branch (`get_branch(None)`) rather than scanning raw
/// lines on disk, so:
/// - Notices before a compaction on the active branch are still detected (no
///   duplicate after compaction).
/// - Notices on an abandoned sibling branch after moving the leaf are ignored
///   so the new active branch receives its notice.
/// - Daemon workers that pass an in-memory `SessionManager` hydrate the active
///   branch from `active_log` on disk when it is a regular file.
#[must_use]
pub fn has_notice_on_active_branch(session: &SessionManager, active_log: &Path) -> bool {
    let active = normalized_log_path(active_log);
    if session.get_session_file().is_some() {
        return branch_has_notice(&session.get_branch(None), &active);
    }
    let in_memory_branch = session.get_branch(None);
    if !in_memory_branch.is_empty() {
        return branch_has_notice(&in_memory_branch, &active);
    }
    if !is_regular_file(active_log) {
        return false;
    }
    let session_dir = active_log.parent().unwrap_or_else(|| Path::new("."));
    let reopened = SessionManager::open(session.get_cwd(), session_dir, active_log);
    branch_has_notice(&reopened.get_branch(None), &active)
}
