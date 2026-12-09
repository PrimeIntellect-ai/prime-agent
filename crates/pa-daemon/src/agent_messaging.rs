use std::path::Path;
use std::sync::Arc;

use serde_json::{json, Value};

use pa_core::session_engine::agent_messaging::{
    AgentFamilyMember, AgentFamilyRelationship, AgentFamilyStatus, AgentMessageController,
    AgentMessageDeliveryStatus, AgentMessageReceipt, AgentMessageSendInput, AgentObserveActivity,
    AgentObserveController, AgentObserveListResult, AgentObserveMessagePreview,
    AgentObserveRecentMessagesResult, AgentObserveSummary, AGENT_OBSERVE_PREVIEW_MAX_CHARS,
};

use crate::supervisor_link::SupervisorLink;

#[derive(Debug, Clone, Default)]
pub(crate) struct FamilyIdentity {
    pub active_session_id: String,
    pub session_id: Option<String>,
    pub session_file: Option<String>,
    pub parent_active_session_id: Option<String>,
    pub parent_session_id: Option<String>,
    pub parent_session_path: Option<String>,
    pub rlm_depth: u64,
}

impl FamilyIdentity {
    pub(crate) fn from_summary(summary: Option<&Value>, active_session_id: &str) -> Self {
        let non_empty = |value: Option<&Value>, key: &str| {
            value
                .and_then(|summary| summary.get(key))
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        };
        let summary_ref = summary;
        FamilyIdentity {
            active_session_id: active_session_id.to_string(),
            session_id: non_empty(summary_ref, "sessionId"),
            session_file: non_empty(summary_ref, "sessionFile"),
            parent_active_session_id: non_empty(summary_ref, "parentActiveSessionId"),
            parent_session_id: non_empty(summary_ref, "parentSessionId"),
            parent_session_path: summary_ref.and_then(parent_binding).map(str::to_string),
            rlm_depth: summary_ref.map_or(0, row_depth),
        }
    }

    fn is_top_level(&self) -> bool {
        self.parent_active_session_id.is_none()
            && self.parent_session_id.is_none()
            && self.parent_session_path.is_none()
    }
}

fn row_str<'a>(row: &'a Value, key: &str) -> Option<&'a str> {
    row.get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
}

fn row_depth(row: &Value) -> u64 {
    row.get("rlmDepth").and_then(Value::as_u64).unwrap_or(0)
}

fn parent_binding(summary: &Value) -> Option<&str> {
    row_str(summary, "parentSessionPath").filter(|_| row_depth(summary) > 0)
}

pub(crate) fn same_session_file(left: &str, right: &str) -> bool {
    let canonical = |path: &str| {
        crate::lease::canonical_session_path(Path::new(path))
            .to_string_lossy()
            .to_string()
    };
    if canonical(left) == canonical(right) {
        return true;
    }
    session_file_id(left).is_some_and(|left_id| session_file_id(right) == Some(left_id))
}

fn session_file_id(path: &str) -> Option<String> {
    let stem = Path::new(path).file_stem()?.to_string_lossy().to_string();
    (!stem.is_empty() && uuid::Uuid::parse_str(&stem).is_ok()).then_some(stem)
}

fn row_is_parent(row: &Value, identity: &FamilyIdentity) -> bool {
    if let Some(parent_id) = identity.parent_session_id.as_deref() {
        if row_str(row, "sessionId") == Some(parent_id) {
            return true;
        }
    }
    if let Some(parent_active) = identity.parent_active_session_id.as_deref() {
        if row_str(row, "activeSessionId").or_else(|| row_str(row, "id")) == Some(parent_active) {
            return true;
        }
    }
    if let Some(parent_path) = identity.parent_session_path.as_deref() {
        if row_str(row, "sessionFile")
            .or_else(|| row_str(row, "sessionPath"))
            .is_some_and(|file| same_session_file(file, parent_path))
        {
            return true;
        }
    }
    false
}

fn row_is_child(row: &Value, identity: &FamilyIdentity) -> bool {
    if identity
        .session_id
        .as_deref()
        .is_some_and(|id| row_str(row, "parentSessionId").is_some_and(|parent| parent == id))
    {
        return true;
    }
    if !identity.active_session_id.is_empty()
        && row_str(row, "parentActiveSessionId") == Some(identity.active_session_id.as_str())
    {
        return true;
    }
    if identity.session_file.as_deref().is_some_and(|file| {
        parent_binding(row).is_some_and(|parent| same_session_file(parent, file))
            && row_depth(row) == identity.rlm_depth + 1
    }) {
        return true;
    }
    false
}

fn row_is_sibling(row: &Value, identity: &FamilyIdentity) -> bool {
    if identity.is_top_level() {
        let subagent_runtime = row_str(row, "runtimeKind").is_some_and(|kind| kind == "subagent");
        return !subagent_runtime
            && row_str(row, "parentSessionId").is_none()
            && row_str(row, "parentActiveSessionId").is_none()
            && parent_binding(row).is_none();
    }
    if let Some(parent_id) = identity.parent_session_id.as_deref() {
        if row_str(row, "parentSessionId") == Some(parent_id) {
            return true;
        }
    }
    if let Some(parent_active) = identity.parent_active_session_id.as_deref() {
        if row_str(row, "parentActiveSessionId") == Some(parent_active) {
            return true;
        }
    }
    if let Some(parent_path) = identity.parent_session_path.as_deref() {
        if parent_binding(row).is_some_and(|path| same_session_file(path, parent_path))
            && row_depth(row) == identity.rlm_depth
        {
            return true;
        }
    }
    false
}

mod message;
mod observe;

pub use message::LinkAgentMessageController;
pub use observe::LinkAgentObserveController;

#[cfg(test)]
mod controller_tests;
