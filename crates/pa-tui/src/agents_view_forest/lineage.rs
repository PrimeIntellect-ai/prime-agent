use std::collections::{HashMap, HashSet};

use serde_json::Value;

use super::{AgentsViewScope, Rollup, SelectionKey};
use crate::agents_view_state::{summary_for_record, UnifiedRecord};
use crate::subagents::{depth_consistent_binding, is_subagent_summary, summary_parent_keys};

/// The record hierarchy: every record by its aliases, and each record's children by parent
/// linkage.
struct RecordIndex {
    by_key: HashMap<String, usize>,
    children_by_parent: HashMap<usize, Vec<usize>>,
}

/// Build the record hierarchy.
fn build_record_index(records: &[UnifiedRecord]) -> RecordIndex {
    let mut by_key: HashMap<String, usize> = HashMap::new();
    for (index, record) in records.iter().enumerate() {
        for alias in &record.aliases {
            by_key.insert(alias.clone(), index);
        }
    }
    let mut children_by_parent: HashMap<usize, Vec<usize>> = HashMap::new();
    for (index, _) in records.iter().enumerate() {
        let Some(parent) = find_parent_index(records, &by_key, index) else {
            continue;
        };
        if parent == index {
            continue;
        }
        children_by_parent.entry(parent).or_default().push(index);
    }
    RecordIndex {
        by_key,
        children_by_parent,
    }
}

/// The record one parent-reference key list resolves to (daemon summary keys first, then the
/// saved catalog's parent path).
fn find_parent_index(
    records: &[UnifiedRecord],
    by_key: &HashMap<String, usize>,
    index: usize,
) -> Option<usize> {
    parent_keys(&records[index])
        .iter()
        .find_map(|key| by_key.get(key).copied())
        .filter(|parent| *parent != index)
}

/// Every parent-reference key of one record: daemon summary keys first, then the saved catalog's
/// parent path.
fn parent_keys(record: &UnifiedRecord) -> Vec<String> {
    let mut keys = parent_reference_keys(record);
    if let Some(saved) = &record.saved {
        if let Some(parent_path) = saved.get("parentSessionPath").and_then(Value::as_str) {
            if !parent_path.is_empty() {
                keys.push(crate::agents_view_state::file_identity(parent_path));
            }
        }
    }
    keys
}

/// The parent-reference keys of one record's daemon summary.
fn parent_reference_keys(record: &UnifiedRecord) -> Vec<String> {
    record
        .daemon
        .as_ref()
        .map(summary_parent_keys)
        .unwrap_or_default()
}

/// The `parent` record's session file, live summary first, saved catalog
/// row second (both serve absolute paths; an empty string is absent — a
/// `--no-session` worker's in-memory store publishes one, and every other
/// TUI accessor of the fact reads it the same way).
fn parent_record_file(parent: &UnifiedRecord) -> Option<&str> {
    parent
        .daemon
        .as_ref()
        .and_then(|daemon| daemon.get("sessionFile"))
        .and_then(Value::as_str)
        .filter(|file| !file.is_empty())
        .or_else(|| {
            parent
                .saved
                .as_ref()
                .and_then(|saved| saved.get("path"))
                .and_then(Value::as_str)
                .filter(|file| !file.is_empty())
        })
}

/// The set of `(normalized_session_file, rlmDepth)` facts for every record on the set, keyed by
/// the file path a child's `parentSessionPath` compares against. A depth-consistent parent lookup
/// resolves in O(1) against this set instead of the O(N) per-record scan
/// [`depth_consistent_parent`] runs.
pub(super) fn parent_depth_facts(records: &[UnifiedRecord]) -> HashSet<(String, u64)> {
    records
        .iter()
        .filter_map(|record| {
            let file = parent_record_file(record)?;
            let depth = record
                .daemon
                .as_ref()
                .and_then(|daemon| daemon.get("rlmDepth"))
                .and_then(Value::as_u64)
                .or_else(|| {
                    record
                        .saved
                        .as_ref()
                        .and_then(|saved| saved.get("rlmDepth"))
                        .and_then(Value::as_u64)
                })?;
            Some((
                crate::agents_view_state::normalize_session_file_path(file),
                depth,
            ))
        })
        .collect()
}

/// True when `daemon` carries a depth-consistent parent binding against a record in `facts` —
/// the `records.iter().any(depth_consistent_parent)` scan rows previously ran per record.
pub(super) fn has_depth_consistent_parent(daemon: &Value, facts: &HashSet<(String, u64)>) -> bool {
    let depth = daemon
        .get("rlmDepth")
        .and_then(Value::as_u64)
        .filter(|depth| *depth > 0);
    let parent_path = daemon
        .get("parentSessionPath")
        .and_then(Value::as_str)
        .filter(|path| !path.is_empty());
    let (Some(depth), Some(parent_path)) = (depth, parent_path) else {
        return false;
    };
    let normalized = crate::agents_view_state::normalize_session_file_path(parent_path);
    facts.contains(&(normalized, depth - 1))
}

/// Whether `parent` sits exactly one level above `child`'s live summary: a fork's source binding
/// sits at the SAME depth and is a sibling, never a parent.
pub(super) fn depth_consistent_parent(daemon: &Value, parent: &UnifiedRecord) -> bool {
    let parent_depth = parent
        .daemon
        .as_ref()
        .and_then(|daemon| daemon.get("rlmDepth"))
        .and_then(Value::as_u64)
        .or_else(|| {
            parent
                .saved
                .as_ref()
                .and_then(|saved| saved.get("rlmDepth"))
                .and_then(Value::as_u64)
        });
    depth_consistent_binding(daemon, parent_record_file(parent), parent_depth)
}

/// The daemon-stamped `descendantCount` on a saved root (the catalog's
/// compact RLM descendant tally, zero when absent): the rollup falls back
/// to it when the row's own passive children have not been pulled yet.
pub(super) fn reported_descendant_count(record: &UnifiedRecord) -> Option<usize> {
    record
        .saved
        .as_ref()
        .and_then(|saved| saved.get("descendantCount"))
        .and_then(Value::as_u64)
        .map(|count| count as usize)
}

/// Whether `child` rolls up under `parent`: agent lineage only — a branched/forked session links
/// to its source but is a sibling chat, so it never nests or double-books totals. Resident
/// children carry the subagent runtime kind; saved children go by depth.
pub(super) fn is_subagent_descendant(child: &UnifiedRecord, parent: &UnifiedRecord) -> bool {
    if let Some(daemon) = &child.daemon {
        return is_subagent_summary(daemon) || depth_consistent_parent(daemon, parent);
    }
    let child_depth = child
        .saved
        .as_ref()
        .and_then(|saved| saved.get("rlmDepth"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let parent_depth = parent
        .daemon
        .as_ref()
        .and_then(|daemon| daemon.get("rlmDepth"))
        .and_then(Value::as_u64)
        .or_else(|| {
            parent
                .saved
                .as_ref()
                .and_then(|saved| saved.get("rlmDepth"))
                .and_then(Value::as_u64)
        })
        .unwrap_or(0);
    child_depth > parent_depth
}

/// Roll descendant counts over the whole hierarchy, keyed by record identity
/// so filters never change a row's totals. Spend is not rolled up: each row
/// publishes its own `totalUsage` (own plus every descendant's).
#[must_use]
pub fn compute_rollups(records: &[UnifiedRecord]) -> HashMap<String, Rollup> {
    let index = build_record_index(records);
    // Roots first, then breadth-first: the bottom-up pass below sees every
    // child before its parent.
    let mut order: Vec<usize> = records
        .iter()
        .enumerate()
        .filter(|(position, _)| find_parent_index(records, &index.by_key, *position).is_none())
        .map(|(position, _)| position)
        .collect();
    // A growing `order` needs a re-evaluated bound: a `0..order.len()` range captures the roots'
    // length once, and every depth-2+ descendant would silently drop out of the rollup walk.
    let mut slot = 0;
    while slot < order.len() {
        for child in index
            .children_by_parent
            .get(&order[slot])
            .into_iter()
            .flatten()
        {
            order.push(*child);
        }
        slot += 1;
    }
    let mut rollups = vec![Rollup::default(); records.len()];
    for position in order.iter().rev() {
        let mut rollup = Rollup::default();
        for child in index.children_by_parent.get(position).into_iter().flatten() {
            if !is_subagent_descendant(&records[*child], &records[*position]) {
                continue;
            }
            // The count skips the hidden Decision API child
            // (`decisionChild`), so `N subagents` never counts servers the
            // user cannot see or manage.
            let decision_child = records[*child]
                .daemon
                .as_ref()
                .is_some_and(crate::subagents::is_decision_child_summary);
            if !decision_child {
                rollup.descendant_count += 1 + rollups[*child].descendant_count;
            }
        }
        // The cold Agents view opens with a root's passive children still
        // unloaded: the daemon stamps `descendantCount` on each root so
        // the badge and expand indicator render before the lazy fetch
        // resolves. Loaded children always win (an in-flight delete can
        // outpace the daemon's stamp).
        if let Some(stamped) = reported_descendant_count(&records[*position]) {
            rollup.descendant_count = rollup.descendant_count.max(stamped);
        }
        rollups[*position] = rollup;
    }
    order.clear();
    records
        .iter()
        .enumerate()
        .map(|(position, record)| (record.identity.clone(), rollups[position]))
        .collect()
}

/// The record a scope key resolves to (active id first, then session id).
fn scope_root_index(records: &[UnifiedRecord], scope: &AgentsViewScope) -> Option<usize> {
    if let Some(active) = &scope.active_session_id {
        if let Some(position) = records.iter().position(|record| {
            summary_for_record(record)
                .get("activeSessionId")
                .and_then(Value::as_str)
                == Some(active.as_str())
        }) {
            return Some(position);
        }
    }
    scope.session_id.as_ref().and_then(|session| {
        records.iter().position(|record| {
            summary_for_record(record)
                .get("sessionId")
                .and_then(Value::as_str)
                == Some(session.as_str())
        })
    })
}

/// Restrict records to the scoped root and every descendant (the root itself is included —
/// row building excludes it from the visible roots). `None` when the scope root is not in the
/// record set.
#[must_use]
pub fn scope_to_subtree(
    records: &[UnifiedRecord],
    scope: &AgentsViewScope,
) -> Option<Vec<UnifiedRecord>> {
    let index = build_record_index(records);
    let root = scope_root_index(records, scope)?;
    let mut retained: HashSet<usize> = HashSet::new();
    let mut queue = vec![root];
    let mut cursor = 0;
    while cursor < queue.len() {
        let current = queue[cursor];
        cursor += 1;
        if !retained.insert(current) {
            continue;
        }
        queue.extend(index.children_by_parent.get(&current).into_iter().flatten());
    }
    Some(
        records
            .iter()
            .enumerate()
            .filter(|(position, _)| retained.contains(position))
            .map(|(_, record)| record.clone())
            .collect(),
    )
}

/// Session ids of the scope root's own ancestors, root-most first.
pub fn scope_ancestors(records: &[UnifiedRecord], scope: &AgentsViewScope) -> Vec<String> {
    let index = build_record_index(records);
    let Some(mut current) = scope_root_index(records, scope) else {
        return Vec::new();
    };
    let mut visited: HashSet<usize> = HashSet::new();
    let mut ancestors: Vec<String> = Vec::new();
    while let Some(parent) = find_parent_index(records, &index.by_key, current) {
        if !visited.insert(parent) {
            break;
        }
        ancestors.insert(
            0,
            summary_for_record(&records[parent])
                .get("sessionId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        );
        current = parent;
    }
    ancestors
}

/// Whether `anchor` sits in the subtree of the session `root`. `None` while the record set cannot
/// tell: the anchor is unknown, or its parent chain ends on a parent that has not loaded yet.
pub(crate) fn subtree_contains(
    records: &[UnifiedRecord],
    root: &str,
    anchor: &AgentsViewScope,
) -> Option<bool> {
    let index = build_record_index(records);
    let mut current = scope_root_index(records, anchor)?;
    let mut visited: HashSet<usize> = HashSet::new();
    while visited.insert(current) {
        if summary_for_record(&records[current])
            .get("sessionId")
            .and_then(Value::as_str)
            == Some(root)
        {
            return Some(true);
        }
        if parent_keys(&records[current]).is_empty() {
            return Some(false);
        }
        current = find_parent_index(records, &index.by_key, current)?;
    }
    None
}

/// Whether the session has direct children on the record set.
#[must_use]
pub fn has_session_children(records: &[UnifiedRecord], key: &SelectionKey) -> bool {
    let index = build_record_index(records);
    let root = records.iter().position(|record| {
        let summary = summary_for_record(record);
        let active = summary.get("activeSessionId").and_then(Value::as_str);
        let session = summary.get("sessionId").and_then(Value::as_str);
        match (&key.active_session_id, &key.session_id) {
            (Some(active_key), _) if Some(active_key.as_str()) == active => true,
            (None, Some(session_key)) if Some(session_key.as_str()) == session => true,
            _ => false,
        }
    });
    root.is_some_and(|root| {
        index.children_by_parent.get(&root).is_some_and(|children| {
            // The Decision API child (`decisionChild`) renders no row: an
            // invisible child never arms the expand affordance, so a parent
            // whose only children are hidden System 1 servers reports no
            // children.
            children.iter().any(|child| {
                !records[*child]
                    .daemon
                    .as_ref()
                    .is_some_and(crate::subagents::is_decision_child_summary)
            })
        })
    })
}

/// The scope root's facts the scoped view renders and creates with:
/// `child_depth` is the root's `rlmDepth + 1` (TS `getAgentsViewDepth`) —
/// the view's depth label and the depth a session created in this scope
/// runs at; `session_file` is the root's file exactly as the forest links
/// children to it ([`parent_record_file`]); `cwd` is the root's directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ScopeRoot {
    pub(crate) child_depth: u32,
    pub(crate) session_file: Option<String>,
    pub(crate) cwd: Option<String>,
}

/// The scope root's facts, `None` when the root is not in the record set.
pub(crate) fn scope_root(records: &[UnifiedRecord], scope: &AgentsViewScope) -> Option<ScopeRoot> {
    scope_root_index(records, scope).map(|root| {
        let summary = summary_for_record(&records[root]);
        // `rlmDepth` rides the wire as a u32 (the create check enforces
        // it); an out-of-range value falls back to the root's 0.
        let root_depth = summary
            .get("rlmDepth")
            .and_then(Value::as_u64)
            .and_then(|depth| u32::try_from(depth).ok())
            .unwrap_or(0);
        ScopeRoot {
            child_depth: root_depth + 1,
            session_file: parent_record_file(&records[root]).map(str::to_string),
            cwd: summary
                .get("cwd")
                .and_then(Value::as_str)
                .filter(|cwd| !cwd.is_empty())
                .map(str::to_string),
        }
    })
}
