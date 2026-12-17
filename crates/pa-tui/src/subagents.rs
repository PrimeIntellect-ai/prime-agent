//! The subagent-family data layer shared by the session view's summary
//! box and the agents view's scoped mode: which roster entries descend
//! from a session, and how their statuses classify. Pure functions over
//! `roster_subscribe` wire entries.

use serde_json::Value;

use pa_types::daemon::agent_roster::{classify_summary_value, AgentRosterStatus};

/// One session's family-addressing identity: the keys its child rows
/// reference it by.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SessionIdentity {
    pub active_session_id: Option<String>,
    pub session_id: Option<String>,
    pub session_file: Option<String>,
}

impl SessionIdentity {
    #[must_use]
    pub fn new(
        active_session_id: Option<String>,
        session_id: Option<String>,
        session_file: Option<String>,
    ) -> Self {
        Self {
            active_session_id,
            session_id,
            session_file,
        }
    }

    /// The keys this session is referenced by as a parent (the same
    /// `active:`/`session:`/`file:` vocabulary the roster rows speak).
    pub(crate) fn keys(&self) -> Vec<String> {
        let mut keys = Vec::new();
        if let Some(id) = self.active_session_id.as_deref() {
            keys.push(format!("active:{id}"));
        }
        if let Some(id) = self.session_id.as_deref() {
            keys.push(format!("session:{id}"));
        }
        if let Some(path) = self.session_file.as_deref() {
            keys.push(crate::agents_view_state::file_identity(path));
        }
        keys
    }
}

/// Live descendant counts of one session's subtree, with the
/// operator's 2026-09-25 running split: `running_direct` counts
/// immediately-running children, `running_nested` the deeper ones.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SubagentCounts {
    pub total: usize,
    pub running: usize,
    pub running_direct: usize,
    pub running_nested: usize,
    pub idle: usize,
    pub inactive: usize,
}

fn get_str<'a>(value: &'a Value, field: &str) -> Option<&'a str> {
    value
        .get(field)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
}

/// The parent-reference keys of one summary: `active:<id>`,
/// `session:<id>`, `file:<path>` over the parent fields.
pub(crate) fn summary_parent_keys(summary: &Value) -> Vec<String> {
    let mut keys = Vec::new();
    if let Some(id) = get_str(summary, "parentActiveSessionId") {
        keys.push(format!("active:{id}"));
    }
    if let Some(id) = get_str(summary, "parentSessionId") {
        keys.push(format!("session:{id}"));
    }
    if let Some(path) = get_str(summary, "parentSessionPath") {
        keys.push(crate::agents_view_state::file_identity(path));
    }
    keys
}

/// The keys a session is referenced by as a parent.
pub(crate) fn summary_identity_keys(summary: &Value) -> Vec<String> {
    let mut keys = Vec::new();
    if let Some(id) = get_str(summary, "activeSessionId") {
        keys.push(format!("active:{id}"));
    }
    if let Some(id) = get_str(summary, "sessionId") {
        keys.push(format!("session:{id}"));
    }
    if let Some(path) = get_str(summary, "sessionFile") {
        keys.push(crate::agents_view_state::file_identity(path));
    }
    keys
}

/// Whether a summary is a spawned subagent (TS `isSubagentSummary`): the
/// runtime kind decides when present; summaries from daemons that predate
/// it still carry subagent linkage and never surface as top-level agents.
/// Whether a summary belongs to a Decision API child (`decisionChild`):
/// the agents view hides these System 1 children from the user; their
/// spend still rolls into the parent's cost.
pub(crate) fn is_decision_child_summary(summary: &Value) -> bool {
    summary
        .get("decisionChild")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

pub(crate) fn is_subagent_summary(summary: &Value) -> bool {
    match summary.get("runtimeKind").and_then(Value::as_str) {
        Some(kind) => kind == "subagent",
        None => [
            "rlmChildId",
            "rlmParentNodeId",
            "parentActiveSessionId",
            "parentSessionId",
            "parentSessionPath",
        ]
        .iter()
        .any(|field| {
            summary
                .get(*field)
                .and_then(Value::as_str)
                .is_some_and(|value| !value.is_empty())
        }),
    }
}

/// Whether `child` carries a spawn-consistent parent binding to the
/// session whose file is `parent_file` at `parent_depth`: its
/// `parentSessionPath` names that file and it runs exactly one level
/// below it. A fork's source binding sits at the SAME depth and is a
/// sibling, never a parent. Any runtime counts, so a session a user
/// created under a parent (the scoped agents view's new action) is that
/// parent's child exactly like a spawned one.
pub(crate) fn depth_consistent_binding(
    child: &Value,
    parent_file: Option<&str>,
    parent_depth: Option<u64>,
) -> bool {
    let Some(depth) = child
        .get("rlmDepth")
        .and_then(Value::as_u64)
        .filter(|depth| *depth > 0)
    else {
        return false;
    };
    let Some(parent_path) = child
        .get("parentSessionPath")
        .and_then(Value::as_str)
        .filter(|path| !path.is_empty())
    else {
        return false;
    };
    // The binding compares the SAME file's two Windows string forms (the
    // raw summary form against the ledger's verbatim form), so it folds
    // through the shared normalizer - an exact compare detaches the
    // ledger's children exactly where the forest's keys do.
    let parent_file = parent_file.map(crate::agents_view_state::normalize_session_file_path);
    let normalized_path = crate::agents_view_state::normalize_session_file_path(parent_path);
    parent_file.as_deref() == Some(normalized_path.as_str()) && parent_depth == Some(depth - 1)
}

/// Every row whose summary descends from `parent`, breadth-first over the
/// parent linkage, with each row's depth below `parent` (TS
/// `collectSubagentDescendantSummaries`): child rows link through their
/// parent keys, and each linked row extends the walk with its own
/// identity keys so deeper descendants stay reachable. The depth pairs
/// the direct/nested running counts (depth 1 = a direct child).
///
/// Operator ruling (2026-09-28, a deliberate TS divergence - "agents and
/// users should be seen as equal collaborators working on the same
/// project"): a LIVE top-level session with a depth-consistent parent
/// binding (the scoped agents view's new action) links exactly like a
/// spawned subagent, and linked rows extend the walk with themselves as
/// the binding owner. A same-depth binding is a fork (a sibling, never a
/// child); a message-less draft stays out of the walk, exactly as the
/// agents view hides it.
#[must_use]
pub fn descendant_positions_with_depth(
    summaries: &[&Value],
    parent: &SessionIdentity,
) -> Vec<(usize, usize)> {
    let mut by_parent_key: std::collections::HashMap<String, Vec<usize>> =
        std::collections::HashMap::new();
    for (position, summary) in summaries.iter().enumerate() {
        for key in summary_parent_keys(summary) {
            by_parent_key.entry(key).or_default().push(position);
        }
    }
    let root_keys: std::collections::HashSet<String> = parent.keys().into_iter().collect();
    // The binding owner at the root is the session's own roster row; a
    // session missing from the roster it subscribed to keeps subagent-only
    // links.
    let root_owner = summaries.iter().copied().find(|summary| {
        summary_identity_keys(summary)
            .iter()
            .any(|key| root_keys.contains(key))
    });
    let mut queue: Vec<(String, usize, Option<&Value>)> = parent
        .keys()
        .into_iter()
        .map(|key| (key, 0, root_owner))
        .collect();
    let mut positions: Vec<(usize, usize)> = Vec::new();
    let mut linked: std::collections::HashSet<usize> = std::collections::HashSet::new();
    let mut index = 0;
    while index < queue.len() {
        // The owned copy ends the slice borrow before the extend
        // mutates the queue.
        let (key, owner_depth, owner) = queue[index].clone();
        for position in by_parent_key.get(&key).into_iter().flatten() {
            let candidate = summaries[*position];
            let links = is_subagent_summary(candidate)
                || (get_str(candidate, "lifecycle") == Some("live")
                    && owner.is_some_and(|owner| {
                        depth_consistent_binding(
                            candidate,
                            get_str(owner, "sessionFile"),
                            owner.get("rlmDepth").and_then(Value::as_u64),
                        )
                    }));
            if links && linked.insert(*position) {
                positions.push((*position, owner_depth + 1));
                queue.extend(
                    summary_identity_keys(candidate)
                        .into_iter()
                        .map(|key| (key, owner_depth + 1, Some(candidate))),
                );
            }
        }
        index += 1;
    }
    positions
}

/// The roster entries that descend from `parent`, with each entry's
/// depth below it (1 = a direct child).
///
/// # Panics
///
/// Cannot panic: the `expect` re-reads the `"summary"` key the filter kept.
#[must_use]
pub fn descendant_entries_with_depth<'a>(
    roster: &'a [Value],
    parent: &SessionIdentity,
) -> Vec<(&'a Value, usize)> {
    let with_summaries: Vec<&'a Value> = roster
        .iter()
        .filter(|entry| entry.get("summary").is_some())
        .collect();
    let summaries: Vec<&'a Value> = with_summaries
        .iter()
        .map(|entry| entry.get("summary").expect("filtered"))
        .collect();
    descendant_positions_with_depth(&summaries, parent)
        .into_iter()
        .map(|(position, depth)| (with_summaries[position], depth))
        .collect()
}

/// The roster status of one entry: the supervisor's classification,
/// with the shared formula as the fallback (TS `rosterStatus ??
/// classifySessionRosterStatus`).
#[must_use]
pub fn entry_status(entry: &Value) -> AgentRosterStatus {
    match get_str(entry, "status") {
        Some("running") => AgentRosterStatus::Running,
        Some("idle") => AgentRosterStatus::Idle,
        Some("inactive") => AgentRosterStatus::Inactive,
        _ => entry
            .get("summary")
            .map_or(AgentRosterStatus::Idle, |summary| {
                classify_summary_value(
                    summary,
                    entry
                        .get("queuedChild")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                )
            }),
    }
}

/// Count the live subagent descendants of one session (TS
/// `countRosterSubagentStatuses`; callers that mix saved catalog rows
/// filter their input). The running split rides the depths: depth 1
/// direct, deeper nested (the operator's 2026-09-28 one-number readout).
#[must_use]
pub fn count_descendants(roster: &[Value], parent: &SessionIdentity) -> SubagentCounts {
    let mut counts = SubagentCounts::default();
    for (entry, depth) in descendant_entries_with_depth(roster, parent) {
        // The Decision API child's summary (`decisionChild`): a System 1
        // server, not an interactive agent — the user never sees or
        // manages it, so it never counts in the user-facing readout.
        if entry.get("summary").is_some_and(is_decision_child_summary) {
            continue;
        }
        counts.total += 1;
        match entry_status(entry) {
            AgentRosterStatus::Running => {
                counts.running += 1;
                if depth == 1 {
                    counts.running_direct += 1;
                } else {
                    counts.running_nested += 1;
                }
            }
            AgentRosterStatus::Idle => counts.idle += 1,
            AgentRosterStatus::Inactive => counts.inactive += 1,
        }
    }
    counts
}

/// The session's whole-family spend: its roster row's published
/// `totalUsage` (own plus every descendant's), the same number the agents
/// view bills the row. `None` when the roster holds no row for the session.
pub(crate) fn family_cost(roster: &[Value], session: &SessionIdentity) -> Option<f64> {
    let keys = session.keys();
    roster
        .iter()
        .filter_map(|entry| entry.get("summary"))
        .find(|summary| {
            summary_identity_keys(summary)
                .iter()
                .any(|key| keys.contains(key))
        })
        .map(|summary| {
            summary
                .get("totalUsage")
                .and_then(|usage| usage.get("cost"))
                .and_then(Value::as_f64)
                .unwrap_or(0.0)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn entry(agent_id: &str, summary: &Value, status: &str) -> Value {
        json!({ "agentId": agent_id, "summary": summary, "status": status })
    }

    fn parent_summary(id: &str) -> Value {
        json!({
            "sessionId": id,
            "activeSessionId": format!("{id}-live"),
            "sessionFile": format!("/sessions/{id}.jsonl"),
            "runtimeKind": "top-level",
        })
    }

    fn child_summary(id: &str, parent_id: &str, runtime_kind: &str) -> Value {
        json!({
            "sessionId": id,
            "activeSessionId": format!("{id}-live"),
            "sessionFile": format!("/sessions/{id}.jsonl"),
            "runtimeKind": runtime_kind,
            "parentActiveSessionId": format!("{parent_id}-live"),
            "parentSessionId": parent_id,
            "parentSessionPath": format!("/sessions/{parent_id}.jsonl"),
        })
    }

    #[test]
    fn direct_and_deep_descendants_count() {
        let mut gc1_summary = child_summary("gc1", "c1", "subagent");
        gc1_summary["parentActiveSessionId"] = json!("c1-live");
        gc1_summary["parentSessionId"] = json!("c1");
        gc1_summary["parentSessionPath"] = json!("/sessions/c1.jsonl");
        let roster = vec![
            entry("parent", &parent_summary("p1"), "idle"),
            entry("c1", &child_summary("c1", "p1", "subagent"), "running"),
            entry("c2", &child_summary("c2", "p1", "subagent"), "idle"),
            entry("gc1", &gc1_summary, "inactive"),
            entry("other", &parent_summary("p2"), "running"),
        ];
        let counts = count_descendants(
            &roster,
            &SessionIdentity::new(
                Some("p1-live".to_string()),
                Some("p1".to_string()),
                Some("/sessions/p1.jsonl".to_string()),
            ),
        );
        assert_eq!(counts.total, 3);
        assert_eq!(counts.running, 1);
        assert_eq!(counts.running_direct, 1);
        assert_eq!(counts.running_nested, 0);
        assert_eq!(counts.idle, 1);
        assert_eq!(counts.inactive, 1);
    }

    #[test]
    fn background_wake_work_counts_a_descendant_as_running() {
        // A child whose LLM turn ended while a background bash job or a
        // detached cell still runs reports wake work, not streaming.
        let mut working = child_summary("c1", "p1", "subagent");
        working["activity"] = json!("working");
        working["isStreaming"] = json!(false);
        working["hasBackgroundWakeWork"] = json!(true);
        let roster = vec![
            entry("parent", &parent_summary("p1"), "idle"),
            json!({ "agentId": "c1", "summary": working }),
        ];
        let counts = count_descendants(
            &roster,
            &SessionIdentity::new(
                Some("p1-live".to_string()),
                Some("p1".to_string()),
                Some("/sessions/p1.jsonl".to_string()),
            ),
        );
        assert_eq!(counts.total, 1);
        assert_eq!(counts.running, 1);
        assert_eq!(counts.idle, 0);

        // Even a lagging activity field must not drop the child to idle
        // while the wake work is still in flight.
        let mut lagging = child_summary("c2", "p1", "subagent");
        lagging["activity"] = json!("idle");
        lagging["hasBackgroundWakeWork"] = json!(true);
        assert_eq!(
            entry_status(&json!({ "agentId": "c2", "summary": lagging })),
            AgentRosterStatus::Running
        );
    }

    #[test]
    fn decision_children_never_count() {
        let mut decision = child_summary("dc", "p1", "subagent");
        decision["decisionChild"] = json!(true);
        let roster = vec![
            entry("parent", &parent_summary("p1"), "idle"),
            entry("c1", &child_summary("c1", "p1", "subagent"), "running"),
            entry("dc", &decision, "running"),
        ];
        let counts = count_descendants(
            &roster,
            &SessionIdentity::new(
                Some("p1-live".to_string()),
                Some("p1".to_string()),
                Some("/sessions/p1.jsonl".to_string()),
            ),
        );
        assert_eq!(counts.total, 1);
        assert_eq!(counts.running, 1);
    }

    #[test]
    fn running_split_counts_direct_and_nested() {
        let mut roster = vec![
            entry("parent", &parent_summary("p1"), "idle"),
            entry("c1", &child_summary("c1", "p1", "subagent"), "running"),
            entry("c2", &child_summary("c2", "p1", "subagent"), "idle"),
        ];
        for name in ["gc1", "gc2"] {
            let grandchild = child_summary(name, "c1", "subagent");
            roster.push(entry(name, &grandchild, "running"));
        }
        let counts = count_descendants(
            &roster,
            &SessionIdentity::new(
                Some("p1-live".to_string()),
                Some("p1".to_string()),
                Some("/sessions/p1.jsonl".to_string()),
            ),
        );
        assert_eq!(counts.total, 4);
        assert_eq!(counts.running, 3);
        assert_eq!(counts.running_direct, 1);
        assert_eq!(counts.running_nested, 2);
        assert_eq!(
            counts.running,
            counts.running_direct + counts.running_nested
        );
    }

    #[test]
    fn family_cost_is_the_rows_published_total() {
        let summary = |id: &str, depth: u32, usage_cost: f64, total_cost: f64| {
            json!({
                "sessionId": id,
                "lifecycle": "live",
                "activeSessionId": format!("{id}-live"),
                "sessionFile": format!("/sessions/{id}.jsonl"),
                "runtimeKind": "top-level",
                "rlmDepth": depth,
                "usage": { "cost": usage_cost },
                "totalUsage": { "cost": total_cost },
            })
        };
        let root = summary("root", 0, 1.75, 2.30);
        let mut child = summary("child", 1, 0.30, 0.55);
        child["runtimeKind"] = json!("subagent");
        child["rlmChildId"] = json!("child-a");
        child["parentActiveSessionId"] = json!("root-live");
        child["parentSessionId"] = json!("root");
        // The grandchild links by its durable session id alone (its
        // parent is no longer live), the shape a ledger-seeded row has.
        let mut grandchild = summary("grand", 2, 0.25, 0.25);
        grandchild["runtimeKind"] = json!("subagent");
        grandchild["rlmChildId"] = json!("child-b");
        grandchild["parentSessionId"] = json!("child");
        grandchild["parentSessionPath"] = json!("/sessions/child.jsonl");
        let roster = vec![
            entry("root", &root, "idle"),
            entry("child", &child, "running"),
            entry("grand", &grandchild, "idle"),
        ];
        let identity = SessionIdentity::new(
            Some("root-live".to_string()),
            Some("root".to_string()),
            Some("/sessions/root.jsonl".to_string()),
        );
        assert_eq!(family_cost(&roster, &identity), Some(2.30));
        // Pinned against the agents-view row itself, not a second copy
        // of the formula.
        let records = crate::agents_view_state::reconcile_unified_sessions(&roster, &[], None);
        let rollups = crate::agents_view_forest::compute_rollups(&records);
        let rows = crate::agents_view_forest::build_rows(
            &records,
            None,
            &std::collections::HashSet::new(),
            &std::collections::HashSet::new(),
            &rollups,
            &crate::agents_view_forest::ActivityCounts::default(),
            None,
        );
        let row = rows
            .iter()
            .find(|row| row.kind == crate::agents_view_forest::RowKind::Agent)
            .expect("the root's agent row");
        assert_eq!(
            family_cost(&roster, &identity),
            Some(row.cost),
            "the title and the agents-view row agree"
        );
        // The total never depends on which descendant rows the roster holds.
        assert_eq!(family_cost(&roster[..1], &identity), Some(2.30));
        assert_eq!(
            family_cost(
                &roster,
                &SessionIdentity::new(None, Some("missing".to_string()), None)
            ),
            None
        );
    }

    /// One top-level session summary bound to `parent` (the user-created
    /// child's shape: no spawn ids, a depth-consistent parent binding).
    fn top_level(id: &str, rlm_depth: u64, parent: &str, lifecycle: &str) -> Value {
        json!({
            "sessionId": id,
            "activeSessionId": format!("{id}-live"),
            "sessionFile": format!("/sessions/{id}.jsonl"),
            "runtimeKind": "top-level",
            "lifecycle": lifecycle,
            "rlmDepth": rlm_depth,
            "parentSessionPath": parent,
        })
    }

    /// The operator's 2026-09-28 ruling (agents and users are equal
    /// collaborators): a live top-level session bound one level below
    /// `parent` counts exactly like a spawned subagent; a same-depth fork
    /// and a message-less draft never do.
    #[test]
    fn a_bound_session_counts_as_a_child_and_a_fork_or_draft_does_not() {
        let mut root = parent_summary("p1");
        root["rlmDepth"] = json!(0);
        let mut spawned = child_summary("c1", "p1", "subagent");
        spawned["rlmDepth"] = json!(1);
        let roster = vec![
            entry("p1", &root, "idle"),
            entry("c1", &spawned, "idle"),
            entry(
                "u1",
                &top_level("u1", 1, "/sessions/p1.jsonl", "live"),
                "running",
            ),
            entry(
                "u2",
                &top_level("u2", 2, "/sessions/c1.jsonl", "live"),
                "running",
            ),
            entry(
                "f1",
                &top_level("f1", 0, "/sessions/p1.jsonl", "live"),
                "running",
            ),
            entry(
                "d1",
                &top_level("d1", 1, "/sessions/p1.jsonl", "draft"),
                "idle",
            ),
        ];
        assert_eq!(
            count_descendants(
                &roster,
                &SessionIdentity::new(
                    Some("p1-live".to_string()),
                    Some("p1".to_string()),
                    Some("/sessions/p1.jsonl".to_string()),
                ),
            ),
            SubagentCounts {
                total: 3,
                running: 2,
                running_direct: 1,
                running_nested: 1,
                idle: 1,
                inactive: 0,
            }
        );
    }

    #[test]
    fn missing_status_falls_back_to_the_formula() {
        let roster = vec![json!({
            "agentId": "c1",
            "summary": {
                "sessionId": "c1",
                "activeSessionId": "c1-live",
                "runtimeKind": "subagent",
                "parentActiveSessionId": "p1-live",
                "activity": "working",
                "isSessionActive": true,
            }
        })];
        let counts = count_descendants(
            &roster,
            &SessionIdentity::new(Some("p1-live".to_string()), Some("p1".to_string()), None),
        );
        assert_eq!(counts.running, 1);
    }
}
