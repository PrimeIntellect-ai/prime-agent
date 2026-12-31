use super::SessionCore;
use crate::session_store::SessionFile;
use serde_json::Value;

/// Whether a delivery's sender is one of THIS session's children, by the
/// sender's recorded durable parent edge; runtime kind alone never decides.
pub(super) fn sender_is_child_of(sender: &Value, core: &SessionCore) -> bool {
    let store = core.store.as_ref();
    sender_parent_edge_is(
        sender,
        store.map(SessionFile::session_id),
        core.active_session_id.as_str(),
        store
            .filter(|store| !store.path.as_os_str().is_empty())
            .map(|store| store.path.as_path()),
    )
}

/// The edge test behind [`sender_is_child_of`], pure over the recipient's
/// durable identity: the sender's parent edge must point back at this session.
pub(super) fn sender_parent_edge_is(
    sender: &Value,
    own_session_id: Option<&str>,
    own_active_session_id: &str,
    own_session_file: Option<&std::path::Path>,
) -> bool {
    let sender_parent = |key: &str| {
        sender
            .get(key)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
    };
    if let Some(parent) = sender_parent("parentSessionId") {
        if own_session_id.is_some_and(|id| id == parent) {
            return true;
        }
    }
    if let Some(parent) = sender_parent("parentActiveSessionId") {
        if parent == own_active_session_id {
            return true;
        }
    }
    if let (Some(parent), Some(file)) = (sender_parent("parentSessionPath"), own_session_file) {
        if crate::agent_messaging::same_session_file(parent, &file.to_string_lossy()) {
            return true;
        }
    }
    false
}
