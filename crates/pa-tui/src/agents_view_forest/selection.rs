use serde_json::Value;

use super::{pinned_row_kind, AgentsViewRow, RowKind, SelectionKey};

pub fn ancestor_session_ids(rows: &[AgentsViewRow], parent_identity: Option<&str>) -> Vec<String> {
    let mut ancestors: Vec<String> = Vec::new();
    let mut parent = parent_identity;
    let mut guard = 0;
    while let Some(identity) = parent {
        guard += 1;
        if guard > rows.len() {
            break;
        }
        let Some(row) = rows
            .iter()
            .find(|row| row.identity == identity)
            .filter(|row| row.kind != RowKind::SubagentSummary)
        else {
            break;
        };
        ancestors.insert(
            0,
            row.summary
                .get("sessionId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        );
        parent = row.parent_identity.as_deref();
    }
    ancestors
}

pub fn resolve_selection(
    rows: &[AgentsViewRow],
    current: usize,
    identity: Option<&str>,
    key: Option<&SelectionKey>,
) -> usize {
    fn find_selectable<F: Fn(&AgentsViewRow) -> bool>(
        rows: &[AgentsViewRow],
        predicate: F,
    ) -> Option<usize> {
        rows.iter()
            .position(|row| row.selectable() && predicate(row))
    }
    if rows.is_empty() {
        return 0;
    }
    let pinned_kind = identity.and_then(pinned_row_kind);
    let preserves_kind = |row: &AgentsViewRow| pinned_kind.is_none_or(|kind| row.kind == kind);
    if let Some(identity) = identity {
        if let Some(index) = find_selectable(rows, |row| row.identity == identity) {
            if rows[index].kind != RowKind::Agent {
                return index;
            }
        }
    }
    if let Some(active) = key.and_then(|key| key.active_session_id.as_deref()) {
        let matches_active = |row: &AgentsViewRow| {
            row.summary
                .get("activeSessionId")
                .or_else(|| row.summary.get("id"))
                .and_then(Value::as_str)
                == Some(active)
        };
        if let Some(index) = find_selectable(rows, |row| preserves_kind(row) && matches_active(row))
        {
            return index;
        }
        if pinned_kind.is_some() {
            if let Some(index) = find_selectable(rows, matches_active) {
                return index;
            }
        }
    }
    if let Some(identity) = identity {
        if let Some(index) = find_selectable(rows, |row| row.identity == identity) {
            return index;
        }
    }
    if let Some(session) = key.and_then(|key| key.session_id.as_deref()) {
        let matches_session = |row: &AgentsViewRow| {
            row.summary.get("sessionId").and_then(Value::as_str) == Some(session)
        };
        if let Some(index) =
            find_selectable(rows, |row| preserves_kind(row) && matches_session(row))
        {
            return index;
        }
        if pinned_kind.is_some() {
            if let Some(index) = find_selectable(rows, matches_session) {
                return index;
            }
        }
    }
    let bounded = current.min(rows.len() - 1);
    if rows[bounded].selectable() {
        return bounded;
    }
    rows.iter()
        .position(AgentsViewRow::selectable)
        .unwrap_or(bounded)
}
