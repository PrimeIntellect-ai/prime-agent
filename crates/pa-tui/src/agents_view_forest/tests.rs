use super::*;
use crate::agents_view_state::reconcile_unified_sessions;
use crate::bash_view::ShellCounts;
use crate::factory_view::{FactoryCounts, FactoryRunCounts};
use serde_json::json;
use std::collections::{HashMap, HashSet};

fn roster_entry(agent: &str, status: &str, summary: &serde_json::Value) -> serde_json::Value {
    json!({ "agentId": agent, "status": status, "summary": summary })
}

fn parent_summary(id: &str) -> serde_json::Value {
    json!({
        "sessionId": id,
        "lifecycle": "live",
        "activeSessionId": format!("{id}-live"),
        "sessionFile": format!("/x/{id}.jsonl"),
        "runtimeKind": "top-level",
        "sessionName": format!("{id} name"),
        "messageCount": 2,
    })
}

fn child_summary(id: &str, parent: &str, name: &str) -> serde_json::Value {
    json!({
        "sessionId": id,
        "lifecycle": "live",
        "activeSessionId": format!("{id}-live"),
        "sessionFile": format!("/x/{id}.jsonl"),
        "runtimeKind": "subagent",
        "rlmChildId": format!("child-{id}"),
        "parentActiveSessionId": format!("{parent}-live"),
        "parentSessionId": parent,
        "parentSessionPath": format!("/x/{parent}.jsonl"),
        "sessionName": name,
        "messageCount": 1,
    })
}

fn rows_for(
    roster: &[serde_json::Value],
    scope: Option<&AgentsViewScope>,
    expanded: &[&str],
) -> Vec<AgentsViewRow> {
    rows_with_activity(roster, scope, expanded, &HashMap::new())
}

fn rows_with_activity(
    roster: &[serde_json::Value],
    scope: Option<&AgentsViewScope>,
    expanded: &[&str],
    activity: &HashMap<String, SessionActivity>,
) -> Vec<AgentsViewRow> {
    let records = reconcile_unified_sessions(roster, &[], None);
    let rollups = compute_rollups(&records);
    let expanded: HashSet<String> = expanded.iter().map(ToString::to_string).collect();
    build_rows(
        &records,
        scope,
        &expanded,
        &HashSet::default(),
        &rollups,
        &ActivityCounts {
            live: activity.clone(),
            ..ActivityCounts::default()
        },
        None,
    )
}

#[test]
fn an_opened_child_nests_under_its_parent() {
    let mut opened = parent_summary("opened");
    opened["rlmDepth"] = json!(1);
    opened["parentSessionPath"] = json!("/x/parent.jsonl");
    opened["sessionName"] = json!("opened child");
    let mut parent = parent_summary("parent");
    parent["rlmDepth"] = json!(0);
    let roster = vec![
        roster_entry("parent", "idle", &parent),
        roster_entry("opened", "idle", &opened),
    ];
    let rows = rows_for(&roster, None, &[]);
    assert_eq!(
        rows.iter().filter(|row| row.kind == RowKind::Agent).count(),
        1,
        "the parent is the only agent row: {rows:?}"
    );
    let parent_row = rows
        .iter()
        .find(|row| row.kind == RowKind::Agent)
        .expect("the parent row");
    assert_eq!(
        parent_row.descendant_count, 1,
        "the opened child rides the parent's aggregate: {rows:?}"
    );
    assert!(
        rows.iter().any(|row| {
            row.kind == RowKind::SubagentSummary && row.title == "1 subagent · 0 running"
        }),
        "the parent's ONE line labels the aggregate: {rows:?}"
    );
    let rows = rows_for(&roster, None, &["file:/x/parent.jsonl"]);
    let child = rows
        .iter()
        .find(|row| row.title == "opened child")
        .expect("the expanded list renders the opened child");
    assert_eq!(child.kind, RowKind::Subagent);
    assert_eq!(
        child.parent_identity.as_deref(),
        Some("file:/x/parent.jsonl")
    );
}

#[test]
fn a_fork_of_a_child_stays_a_sibling_row() {
    let mut source = parent_summary("source");
    source["rlmDepth"] = json!(1);
    let mut fork = parent_summary("fork");
    fork["rlmDepth"] = json!(1);
    fork["parentSessionPath"] = json!("/x/source.jsonl");
    fork["sessionName"] = json!("forked chat");
    let roster = vec![
        roster_entry("source", "idle", &source),
        roster_entry("fork", "idle", &fork),
    ];
    let rows = rows_for(&roster, None, &[]);
    assert_eq!(
        rows.iter()
            .filter(|row| row.kind == RowKind::Agent && row.title != "source name")
            .count(),
        1,
        "the fork renders as its own top-level row: {rows:?}"
    );
    assert!(
        !rows.iter().any(|row| row.kind == RowKind::SubagentSummary),
        "the source's aggregate never counts the fork: {rows:?}"
    );
}

#[test]
fn session_model_reads_every_wire_shape() {
    let bare = json!({"model": "internal/glm-5.3-fast", "thinkingLevel": "high"});
    assert_eq!(session_model(&bare), "glm-5.3-fast:high");
    let live = json!({
        "model": {"id": "internal/glm-5.3-fast", "name": "GLM", "provider": "prime-inference"},
        "thinkingLevel": "high",
    });
    assert_eq!(session_model(&live), "glm-5.3-fast:high");
    let seeded = json!({
        "model": {"provider": "prime-inference", "modelId": "internal/glm-5.3-fast"},
        "thinkingLevel": "high",
    });
    assert_eq!(session_model(&seeded), "glm-5.3-fast:high");
    let off = json!({
        "model": {"id": "internal/glm-5.3-fast"},
        "thinkingLevel": "off",
    });
    assert_eq!(session_model(&off), "glm-5.3-fast");
    assert_eq!(session_model(&json!({})), "-");
    assert_eq!(
        session_model(&json!({"model": {"provider": "p"}, "thinkingLevel": "high"})),
        "-",
        "an empty id stays empty — never a `p/`-style blob"
    );
}

#[test]
fn parent_with_child_renders_the_summary_row_and_nested_child() {
    let roster = vec![
        roster_entry("p", "idle", &parent_summary("p")),
        roster_entry("c", "running", &child_summary("c", "p", "worker one")),
    ];
    let rows = rows_for(&roster, None, &[]);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].kind, RowKind::Agent);
    assert_eq!(rows[1].kind, RowKind::SubagentSummary);
    assert_eq!(rows[1].identity, "subagents:file:/x/p.jsonl");
    assert_eq!(rows[1].parent_identity.as_deref(), Some("file:/x/p.jsonl"));
    assert_eq!(rows[1].title, "1 subagent · 1 running");
    assert!(!rows[1].expanded);
    assert_eq!(rows[0].descendant_count, 1);
    assert_eq!(rows[0].running_subagent_count, 1);
    let rows = rows_for(&roster, None, &["file:/x/p.jsonl"]);
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[1].title, "1 subagent · 1 running");
    assert!(rows[1].expanded);
    assert_eq!(rows[2].kind, RowKind::Subagent);
    assert_eq!(rows[2].depth, 1);
    assert_eq!(rows[2].title, "worker one");
    assert_eq!(rows[2].parent_identity.as_deref(), Some("file:/x/p.jsonl"));
}

#[test]
fn deeper_descendants_roll_up_and_nest_recursively() {
    let mut grandchild = child_summary("gc", "c", "grandchild");
    grandchild["rlmChildId"] = json!("child-gc");
    let roster = vec![
        roster_entry("p", "idle", &parent_summary("p")),
        roster_entry("c", "idle", &child_summary("c", "p", "worker one")),
        roster_entry("gc", "running", &grandchild),
    ];
    let rows = rows_for(&roster, None, &[]);
    assert_eq!(rows[0].descendant_count, 2);
    assert_eq!(rows[0].running_subagent_count, 1);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1].kind, RowKind::SubagentSummary);
    assert_eq!(rows[1].title, "2 subagents · 1 running");
    let rows = rows_for(&roster, None, &["file:/x/p.jsonl"]);
    assert_eq!(
        rows.iter()
            .map(|row| (row.kind, row.depth))
            .collect::<Vec<_>>(),
        vec![
            (RowKind::Agent, 0),
            (RowKind::SubagentSummary, 1),
            (RowKind::Subagent, 1),
            (RowKind::SubagentSummary, 2),
        ]
    );
    assert_eq!(rows[3].title, "1 subagent · 1 running");
    assert_eq!(rows[3].parent_identity, Some(rows[2].identity.clone()));
    let child_identity = rows
        .iter()
        .find(|row| row.title == "worker one")
        .expect("the child row")
        .identity
        .clone();
    let rows = rows_for(&roster, None, &["file:/x/p.jsonl", child_identity.as_str()]);
    assert_eq!(rows.len(), 5);
    assert_eq!(rows[4].kind, RowKind::Subagent);
    assert_eq!(rows[4].depth, 2);
    assert_eq!(rows[4].title, "grandchild");
}

/// A Decision API child (`decisionChild`) renders no row and never counts in
/// the user-facing subagent readout; the parent still bills its published
/// total, which includes the hidden System 1 server's spend.
#[test]
fn a_decision_child_hides_but_its_spend_still_rolls_up() {
    let mut decision = child_summary("dc", "p", "system 1");
    decision["decisionChild"] = json!(true);
    decision["totalUsage"] = json!({ "cost": 0.5 });
    let mut worker = child_summary("c", "p", "worker one");
    worker["totalUsage"] = json!({ "cost": 0.25 });
    let mut parent = parent_summary("p");
    parent["totalUsage"] = json!({ "cost": 0.75 });
    let roster = vec![
        roster_entry("p", "idle", &parent),
        roster_entry("c", "running", &worker),
        roster_entry("dc", "running", &decision),
    ];
    let rows = rows_for(&roster, None, &["file:/x/p.jsonl"]);
    assert!(
        !rows.iter().any(|row| row.title == "system 1"),
        "the decision child renders no row"
    );
    assert!(rows.iter().any(|row| row.title == "worker one"));
    let summary = rows
        .iter()
        .find(|row| row.kind == RowKind::SubagentSummary)
        .expect("the summary row");
    assert_eq!(summary.title, "1 subagent · 1 running");
    let parent = rows
        .iter()
        .find(|row| row.kind == RowKind::Agent)
        .expect("the agent row");
    assert!((parent.cost - 0.75).abs() < 1e-9, "cost {}", parent.cost);
}

#[test]
fn summary_rows_stay_count_only() {
    let mut glm_one = child_summary("c1", "p", "worker one");
    glm_one["model"] = json!("internal/glm-5.3-fast");
    let mut opus = child_summary("c3", "p", "worker three");
    opus["model"] = json!("anthropic/claude-opus-4-6");
    let mut grandchild = child_summary("gc", "c3", "grandkid");
    grandchild["rlmChildId"] = json!("child-gc");
    grandchild["model"] = json!("anthropic/claude-opus-4-6");
    let roster = vec![
        roster_entry("p", "idle", &parent_summary("p")),
        roster_entry("c1", "idle", &glm_one),
        roster_entry("c2", "idle", &child_summary("c2", "p", "worker two")),
        roster_entry("c3", "idle", &opus),
        roster_entry("gc", "idle", &grandchild),
    ];
    let rows = rows_for(&roster, None, &[]);
    let summary = rows
        .iter()
        .find(|row| row.kind == RowKind::SubagentSummary)
        .expect("summary row");
    assert_eq!(summary.title, "4 subagents · 0 running");
    assert!(summary.model.is_empty(), "no model rides the summary row");
    let rows = rows_for(&roster, None, &["file:/x/p.jsonl"]);
    let child = rows
        .iter()
        .find(|row| row.title == "worker one")
        .expect("child row");
    assert_eq!(child.model, "glm-5.3-fast");
    let nested = rows
        .iter()
        .find(|row| row.kind == RowKind::SubagentSummary && row.depth == 2)
        .expect("nested summary row");
    assert_eq!(nested.title, "1 subagent · 0 running");
    let mut gc = child_summary("gc", "c", "grandkid");
    gc["rlmChildId"] = json!("child-gc");
    gc["model"] = json!("anthropic/claude-opus-4-6");
    let mut ggc = child_summary("ggc", "gc", "great-grandkid");
    ggc["rlmChildId"] = json!("child-ggc");
    ggc["model"] = json!("openai/gpt-5.6-sol");
    let roster = vec![
        roster_entry("p", "idle", &parent_summary("p")),
        roster_entry("c", "idle", &child_summary("c", "p", "worker one")),
        roster_entry("gc", "idle", &gc),
        roster_entry("ggc", "idle", &ggc),
    ];
    let rows = rows_for(&roster, None, &[]);
    let summary = rows
        .iter()
        .find(|row| row.kind == RowKind::SubagentSummary)
        .expect("summary row");
    assert_eq!(summary.title, "3 subagents · 0 running");
    assert_eq!(rows[0].descendant_count, 3);
}

#[test]
fn idle_descendants_aggregate_into_the_summary_row() {
    let mut grandchild = child_summary("gc", "c", "grandchild");
    grandchild["rlmChildId"] = json!("child-gc");
    let roster = vec![
        roster_entry("p", "idle", &parent_summary("p")),
        roster_entry("c", "idle", &child_summary("c", "p", "worker one")),
        roster_entry("gc", "idle", &grandchild),
    ];
    let rows = rows_for(&roster, None, &[]);
    assert_eq!(rows[1].title, "2 subagents · 0 running");
    let rows = rows_for(&roster, None, &["file:/x/p.jsonl"]);
    let child_summary_row = rows
        .iter()
        .find(|row| row.kind == RowKind::SubagentSummary && row.depth == 2)
        .expect("child summary row");
    assert_eq!(child_summary_row.title, "1 subagent · 0 running");
}

#[test]
fn running_descendants_aggregate_into_the_summary_row() {
    let mut grandchild = child_summary("gc", "c", "grandchild");
    grandchild["rlmChildId"] = json!("child-gc");
    let roster = vec![
        roster_entry("p", "idle", &parent_summary("p")),
        roster_entry("c", "running", &child_summary("c", "p", "worker one")),
        roster_entry("gc", "running", &grandchild),
    ];
    let rows = rows_for(&roster, None, &[]);
    assert_eq!(rows.len(), 2, "ONE line, never a second per-status line");
    assert_eq!(rows[1].title, "2 subagents · 2 running");
}

#[test]
fn the_merged_line_expands_to_the_full_roster_running_first() {
    let mut roster = vec![roster_entry("p", "idle", &parent_summary("p"))];
    for n in 1..=6 {
        roster.push(roster_entry(
            &format!("r{n}"),
            "running",
            &child_summary(&format!("r{n}"), "p", &format!("runner {n}")),
        ));
    }
    for n in 1..=40 {
        roster.push(roster_entry(
            &format!("i{n}"),
            "inactive",
            &child_summary(&format!("i{n}"), "p", &format!("old worker {n}")),
        ));
    }
    let rows = rows_for(&roster, None, &[]);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1].kind, RowKind::SubagentSummary);
    assert_eq!(rows[1].title, "46 subagents · 6 running");
    assert!(!rows[1].expanded);
    let rows = rows_for(&roster, None, &["file:/x/p.jsonl"]);
    assert_eq!(rows.len(), 48);
    assert!(rows[1].expanded);
    let children = &rows[2..48];
    assert!(
        children
            .iter()
            .take(6)
            .all(|row| row.kind == RowKind::Subagent && row.section == Section::Running),
        "the six runners render first, in their running state: {rows:?}"
    );
    assert!(
        children
            .iter()
            .skip(6)
            .all(|row| row.section != Section::Running),
        "the historical workers follow the runners: {rows:?}"
    );
    assert!(
        children.iter().any(|row| row.title == "old worker 40"),
        "the historical agents stay discoverable in the one group: {rows:?}"
    );
}

#[test]
fn the_expanded_group_renders_each_agent_once() {
    let mut grandchild = child_summary("gc", "c2", "grandkid");
    grandchild["rlmChildId"] = json!("child-gc");
    let roster = vec![
        roster_entry("p", "idle", &parent_summary("p")),
        roster_entry("c", "running", &child_summary("c", "p", "worker one")),
        roster_entry("c2", "idle", &child_summary("c2", "p", "worker two")),
        roster_entry("gc", "running", &grandchild),
    ];
    let first_pass = rows_for(&roster, None, &["file:/x/p.jsonl"]);
    let worker_two = first_pass
        .iter()
        .find(|row| row.title == "worker two")
        .expect("the idle child renders in the merged group")
        .identity
        .clone();
    let rows = rows_for(&roster, None, &["file:/x/p.jsonl", worker_two.as_str()]);
    let mut seen: HashSet<String> = HashSet::new();
    for row in &rows {
        assert!(
            seen.insert(row.identity.clone()),
            "the row {row:?} renders more than once"
        );
    }
    assert!(
        rows.iter().any(|row| row.title == "grandkid"),
        "the running grandchild renders in place: {rows:?}"
    );
}

#[test]
fn selection_pins_a_stale_activity_identity_to_its_kind() {
    let roster = vec![roster_entry("p", "idle", &parent_summary("p"))];
    let counts = activity(&[("p-live", 2, 1, 0)]);
    let rows = rows_with_activity(&roster, None, &[], &counts);
    let key = SelectionKey {
        session_id: Some("p".to_string()),
        active_session_id: Some("p-live".to_string()),
    };
    let index = resolve_selection(&rows, 0, Some("shells:file:/x/OLD.jsonl"), Some(&key));
    assert_eq!(rows[index].kind, RowKind::Shells);
    let index = resolve_selection(&rows, 0, Some("factory:file:/x/OLD.jsonl"), Some(&key));
    assert_eq!(rows[index].kind, RowKind::FactoryRuns);
}

#[test]
fn a_vanished_activity_line_falls_back_to_its_sessions_row() {
    let roster = vec![
        roster_entry("p", "idle", &parent_summary("p")),
        roster_entry("q", "idle", &parent_summary("q")),
    ];
    let rows = rows_for(&roster, None, &[]);
    let q_index = rows
        .iter()
        .position(|row| row.title == "q name")
        .expect("the second agent row");
    let key = SelectionKey {
        session_id: Some("p".to_string()),
        active_session_id: Some("p-live".to_string()),
    };
    let index = resolve_selection(&rows, q_index, Some("shells:file:/x/p.jsonl"), Some(&key));
    assert_eq!(rows[index].kind, RowKind::Agent);
    assert_eq!(rows[index].title, "p name");
}

#[test]
fn selection_pins_the_one_summary_line_identity() {
    let roster = vec![
        roster_entry("p", "idle", &parent_summary("p")),
        roster_entry("c", "running", &child_summary("c", "p", "worker one")),
        roster_entry("i", "idle", &child_summary("i", "p", "old worker")),
    ];
    let collapsed = rows_for(&roster, None, &[]);
    let key = SelectionKey {
        session_id: Some("p".to_string()),
        active_session_id: Some("p-live".to_string()),
    };
    let index = resolve_selection(&collapsed, 0, Some("subagents:file:/x/p.jsonl"), Some(&key));
    assert_eq!(collapsed[index].kind, RowKind::SubagentSummary);
    assert_eq!(collapsed[index].title, "2 subagents · 1 running");
    let index = resolve_selection(
        &collapsed,
        0,
        Some("subagents-inactive:file:/x/p.jsonl"),
        Some(&key),
    );
    assert_eq!(collapsed[index].kind, RowKind::Agent);
}

#[test]
fn the_selection_restores_onto_the_merged_group() {
    let roster = vec![
        roster_entry("p", "idle", &parent_summary("p")),
        roster_entry("c", "running", &child_summary("c", "p", "worker one")),
        roster_entry("i", "idle", &child_summary("i", "p", "old worker")),
    ];
    let collapsed = rows_for(&roster, None, &[]);
    let carried = "subagents:file:/x/p.jsonl";
    let index = resolve_selection(
        &collapsed,
        0,
        Some(carried),
        Some(&SelectionKey {
            session_id: Some("p".to_string()),
            active_session_id: Some("p-live".to_string()),
        }),
    );
    assert_eq!(collapsed[index].identity, carried);
    let expanded = rows_for(&roster, None, &["file:/x/p.jsonl"]);
    let index = resolve_selection(
        &expanded,
        0,
        Some(carried),
        Some(&SelectionKey {
            session_id: Some("p".to_string()),
            active_session_id: Some("p-live".to_string()),
        }),
    );
    assert_eq!(expanded[index].kind, RowKind::SubagentSummary);
    assert_eq!(expanded[index].identity, carried);
    assert!(expanded[index].expanded);
    let index = resolve_selection(
        &expanded,
        0,
        None,
        Some(&SelectionKey {
            session_id: Some("i".to_string()),
            active_session_id: Some("i-live".to_string()),
        }),
    );
    assert_eq!(expanded[index].title, "old worker");
    assert_eq!(expanded[index].kind, RowKind::Subagent);
}

#[test]
fn scoped_rows_lift_direct_children_and_exclude_the_root() {
    let roster = vec![
        roster_entry("p", "idle", &parent_summary("p")),
        roster_entry("c", "running", &child_summary("c", "p", "worker one")),
    ];
    let scope = AgentsViewScope {
        session_id: Some("p".to_string()),
        active_session_id: Some("p-live".to_string()),
        session_name: None,
    };
    let records = reconcile_unified_sessions(&roster, &[], None);
    let subtree = scope_to_subtree(&records, &scope).expect("subtree");
    assert_eq!(subtree.len(), 2);
    let rows = rows_for(&roster, Some(&scope), &[]);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].kind, RowKind::Agent);
    assert_eq!(rows[0].title, "worker one");
    assert!(scope_ancestors(&records, &scope).is_empty());
    assert_eq!(
        scope_root(&records, &scope),
        Some(ScopeRoot {
            child_depth: 1,
            session_file: Some("/x/p.jsonl".to_string()),
            cwd: None,
        })
    );
    assert!(has_session_children(
        &records,
        &SelectionKey {
            session_id: Some("p".to_string()),
            active_session_id: Some("p-live".to_string()),
        }
    ));
}

/// A parent whose only children are hidden Decision API servers (`decisionChild`)
/// renders no child rows, so it must not arm the expand affordance either.
#[test]
fn a_decision_child_never_arms_the_expand_affordance() {
    let mut decision = child_summary("dc", "p", "system 1");
    decision["decisionChild"] = json!(true);
    let key = SelectionKey {
        session_id: Some("p".to_string()),
        active_session_id: Some("p-live".to_string()),
    };
    let only_hidden = reconcile_unified_sessions(
        &[
            roster_entry("p", "idle", &parent_summary("p")),
            roster_entry("dc", "running", &decision),
        ],
        &[],
        None,
    );
    assert!(
        !has_session_children(&only_hidden, &key),
        "the hidden child renders no row, so the parent cannot expand"
    );
    let with_visible = reconcile_unified_sessions(
        &[
            roster_entry("p", "idle", &parent_summary("p")),
            roster_entry("dc", "running", &decision),
            roster_entry("c", "running", &child_summary("c", "p", "worker one")),
        ],
        &[],
        None,
    );
    assert!(
        has_session_children(&with_visible, &key),
        "a visible child still arms the affordance"
    );
}

#[test]
fn a_root_with_an_empty_session_file_binds_nothing() {
    let roster = vec![roster_entry("p", "idle", &{
        let mut summary = parent_summary("p");
        summary["sessionFile"] = json!("");
        summary
    })];
    let scope = AgentsViewScope {
        session_id: Some("p".to_string()),
        active_session_id: Some("p-live".to_string()),
        session_name: None,
    };
    let records = reconcile_unified_sessions(&roster, &[], None);
    assert_eq!(
        scope_root(&records, &scope),
        Some(ScopeRoot {
            child_depth: 1,
            session_file: None,
            cwd: None,
        })
    );
}

#[test]
fn saved_child_nests_under_its_saved_parent() {
    let saved = vec![
        json!({
            "id": "parent",
            "path": "/x/parent.jsonl",
            "name": "root agent",
            "firstMessage": "orchestrate",
            "messageCount": 1,
        }),
        json!({
            "id": "child",
            "path": "/x/child.jsonl",
            "parentSessionPath": "/x/parent.jsonl",
            "rlmDepth": 1,
            "name": "saved child",
            "firstMessage": "do the work",
            "messageCount": 1,
        }),
    ];
    let records = reconcile_unified_sessions(&[], &saved, None);
    let rollups = compute_rollups(&records);
    let rows = build_rows(
        &records,
        None,
        &std::collections::HashSet::default(),
        &HashSet::default(),
        &rollups,
        &ActivityCounts::default(),
        None,
    );
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].kind, RowKind::Agent);
    assert_eq!(rows[0].title, "root agent");
    assert_eq!(rows[1].title, "1 subagent · 0 running");
    let expanded: HashSet<String> = [rows[0].identity.clone()].into_iter().collect();
    let rows = build_rows(
        &records,
        None,
        &expanded,
        &HashSet::default(),
        &rollups,
        &ActivityCounts::default(),
        None,
    );
    assert_eq!(rows[2].title, "saved child");
    assert_eq!(rows[2].kind, RowKind::Subagent);
}

#[test]
fn forked_sessions_stay_top_level() {
    let mut fork = child_summary("f", "p", "forked chat");
    fork["runtimeKind"] = json!("top-level");
    let roster = vec![
        roster_entry("p", "idle", &parent_summary("p")),
        roster_entry("f", "idle", &fork),
    ];
    let rows = rows_for(&roster, None, &[]);
    assert_eq!(rows[0].descendant_count, 0);
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|row| row.kind == RowKind::Agent));
}

#[test]
fn ancestor_ids_walk_the_row_chain_root_most_first() {
    let roster = vec![
        roster_entry("p", "idle", &parent_summary("p")),
        roster_entry("c", "idle", &child_summary("c", "p", "worker one")),
    ];
    let rows = rows_for(&roster, None, &["file:/x/p.jsonl"]);
    assert_eq!(
        ancestor_session_ids(&rows, rows[2].parent_identity.as_deref()),
        vec!["p".to_string()]
    );
    assert!(ancestor_session_ids(&rows, None).is_empty());
}

#[test]
fn selection_resolves_identity_then_keys_and_pins_summary_rows() {
    let roster = vec![
        roster_entry("p", "idle", &parent_summary("p")),
        roster_entry("c", "running", &child_summary("c", "p", "worker one")),
    ];
    let collapsed = rows_for(&roster, None, &[]);
    let index = resolve_selection(&collapsed, 0, Some("file:/x/p.jsonl"), None);
    assert_eq!(index, 0);
    let index = resolve_selection(
        &collapsed,
        0,
        Some("subagents:file:/x/p.jsonl"),
        Some(&SelectionKey {
            session_id: Some("p".to_string()),
            active_session_id: Some("p-live".to_string()),
        }),
    );
    assert_eq!(collapsed[index].kind, RowKind::SubagentSummary);
    let expanded = rows_for(&roster, None, &["file:/x/p.jsonl"]);
    let index = resolve_selection(
        &expanded,
        0,
        None,
        Some(&SelectionKey {
            session_id: None,
            active_session_id: Some("c-live".to_string()),
        }),
    );
    assert_eq!(expanded[index].title, "worker one");
    assert_eq!(resolve_selection(&collapsed, 1, None, None), 1);
}

/// Every row bills its published `totalUsage` (own plus every descendant's,
/// deleted ones included); the summary line bills the total minus the own
/// spend, whatever descendant rows the roster holds.
#[test]
fn rows_bill_the_published_total() {
    let mut parent = parent_summary("p");
    parent["usage"] = json!({ "cost": 0.5 });
    parent["totalUsage"] = json!({ "cost": 1.25 });
    let mut child = child_summary("c", "p", "worker");
    child["usage"] = json!({ "cost": 0.25 });
    child["totalUsage"] = json!({ "cost": 0.25 });
    let roster = vec![
        roster_entry("p", "idle", &parent),
        roster_entry("c", "idle", &child),
    ];
    let rows = rows_for(&roster, None, &[]);
    assert!((rows[0].cost - 1.25).abs() < f64::EPSILON);
    assert_eq!(rows[0].descendant_count, 1);
    let summary = rows
        .iter()
        .find(|row| row.identity == "subagents:file:/x/p.jsonl")
        .expect("the ONE line");
    assert!((summary.cost - 0.75).abs() < f64::EPSILON);
    let alone = rows_for(&roster[..1], None, &[]);
    assert!((alone[0].cost - 1.25).abs() < f64::EPSILON);
}

#[test]
fn an_active_query_ranks_hits_globally_ancestors_sink_last() {
    // With a query active the list is one flat, globally ranked run: the scored child hit renders
    // by relevance, the unscored ancestor sinks below every scored row, keeping the parent linkage.
    let mut orch_summary = parent_summary("orch");
    orch_summary["sessionName"] = json!("zebra worker");
    let roster = vec![
        roster_entry("orch", "running", &orch_summary),
        roster_entry(
            "kid",
            "running",
            &child_summary("kid", "orch", "policy sweep"),
        ),
        roster_entry(
            "cache",
            "idle",
            &json!({
                "sessionId": "cache",
                "lifecycle": "live",
                "sessionName": "sweep cache",
                "messageCount": 2,
            }),
        ),
        roster_entry(
            "weep",
            "idle",
            &json!({
                "sessionId": "weep",
                "lifecycle": "live",
                "sessionName": "siberian weeping pine",
                "messageCount": 2,
            }),
        ),
    ];
    let records = reconcile_unified_sessions(&roster, &[], None);
    let filtered = crate::agents_view_state::filter_unified_sessions(
        &records,
        &crate::agents_view_state::parse_search_query("sweep"),
    );
    let by_name = |name: &str| {
        filtered
            .iter()
            .find(|record| crate::agents_view_state::record_search_text(record).name == name)
            .unwrap_or_else(|| panic!("missing record {name}"))
    };
    assert!(by_name("policy sweep").search_score.is_some());
    assert!(by_name("sweep cache").search_score.is_some());
    assert!(by_name("siberian weeping pine").search_score.is_some());
    assert_eq!(by_name("zebra worker").search_score, None);
    let rollups: HashMap<String, Rollup> = HashMap::new();
    let mut expanded = HashSet::new();
    expanded.insert("file:/x/orch.jsonl".to_string());
    let rows = build_rows(
        &filtered,
        None,
        &expanded,
        &HashSet::default(),
        &rollups,
        &ActivityCounts::default(),
        None,
    );
    let titles: Vec<&str> = rows.iter().map(|row| row.title.as_str()).collect();
    assert_eq!(
        titles,
        vec![
            "sweep cache",
            "policy sweep",
            "siberian weeping pine",
            "zebra worker",
        ],
        "hits rank globally by relevance; the retained ancestor sinks last"
    );
    assert!(
        rows.iter().all(|row| row.kind != RowKind::SubagentSummary),
        "the flat query list carries no expander summaries"
    );
    assert!(
        rows.iter().all(|row| row.depth == 0),
        "the flat query list renders unindented"
    );
    let kid = rows
        .iter()
        .find(|row| row.title == "policy sweep")
        .expect("the child hit is present");
    assert_eq!(kid.kind, RowKind::Subagent);
    assert_eq!(
        kid.parent_identity.as_deref(),
        Some("file:/x/orch.jsonl"),
        "the child keeps its ancestor linkage"
    );
}

#[test]
fn equal_scores_break_ties_by_recency_not_section() {
    let roster = vec![
        roster_entry(
            "old",
            "running",
            &json!({
                "sessionId": "old",
                "lifecycle": "live",
                "sessionName": "sweep alpha",
                "lastActivityAt": "2024-01-01T00:00:00.000Z",
                "created": "2024-01-01T00:00:00.000Z",
                "messageCount": 2,
            }),
        ),
        roster_entry(
            "new",
            "idle",
            &json!({
                "sessionId": "new",
                "lifecycle": "live",
                "sessionName": "sweep beta",
                "lastActivityAt": "2025-01-01T00:00:00.000Z",
                "created": "2025-01-01T00:00:00.000Z",
                "messageCount": 2,
            }),
        ),
    ];
    let records = reconcile_unified_sessions(&roster, &[], None);
    let filtered = crate::agents_view_state::filter_unified_sessions(
        &records,
        &crate::agents_view_state::parse_search_query("sweep"),
    );
    assert_eq!(filtered.len(), 2);
    let rollups: HashMap<String, Rollup> = HashMap::new();
    let rows = build_rows(
        &filtered,
        None,
        &std::collections::HashSet::default(),
        &HashSet::default(),
        &rollups,
        &ActivityCounts::default(),
        None,
    );
    assert_eq!(
        rows[0].title, "sweep beta",
        "recency breaks score ties before section grouping"
    );
    assert_eq!(rows[1].title, "sweep alpha");
}

#[test]
fn the_summary_line_cost_is_zero_when_nothing_bills() {
    let mut grandchild = child_summary("gc", "r1", "grandkid");
    grandchild["rlmChildId"] = json!("child-gc");
    let roster = vec![
        roster_entry("p", "idle", &parent_summary("p")),
        roster_entry("r1", "running", &child_summary("r1", "p", "runner")),
        roster_entry("gc", "running", &grandchild),
    ];
    let rows = rows_for(&roster, None, &[]);
    let summary = rows
        .iter()
        .find(|row| row.identity == "subagents:file:/x/p.jsonl")
        .expect("the ONE line");
    assert_eq!(summary.title, "2 subagents · 2 running");
    assert!((summary.cost - 0.0).abs() < f64::EPSILON);
    let lone = rows_for(
        &[roster_entry("p", "idle", &parent_summary("p"))],
        None,
        &[],
    );
    assert_eq!(lone.len(), 1);
    assert_eq!(lone[0].kind, RowKind::Agent);
}

#[test]
fn a_nested_line_counts_its_own_subtree() {
    let runner = child_summary("r1", "p", "runner");
    let mut grandchild = child_summary("gc", "r1", "grandkid");
    grandchild["rlmChildId"] = json!("child-gc");
    let idle_child = child_summary("i1", "p", "idle worker");
    let roster = vec![
        roster_entry("p", "idle", &parent_summary("p")),
        roster_entry("r1", "running", &runner),
        roster_entry("gc", "running", &grandchild),
        roster_entry("i1", "idle", &idle_child),
    ];
    let rows = rows_for(&roster, None, &["file:/x/p.jsonl"]);
    let child_identity = rows
        .iter()
        .find(|row| row.title == "runner")
        .expect("the child row renders inside the expanded group")
        .identity
        .clone();
    let nested = rows
        .iter()
        .find(|row| row.identity == format!("{SUMMARY_ROW_PREFIX}{child_identity}"))
        .expect("the child's own line");
    assert_eq!(nested.title, "1 subagent · 1 running");
    let root = rows
        .iter()
        .find(|row| row.identity == "subagents:file:/x/p.jsonl")
        .expect("the root's line");
    assert_eq!(root.title, "3 subagents · 2 running");
}

#[test]
fn one_dropdown_renders_the_full_fleet_roster() {
    let mut roster = vec![roster_entry("p", "idle", &parent_summary("p"))];
    roster.push(roster_entry(
        "r1",
        "running",
        &child_summary("r1", "p", "runner one"),
    ));
    roster.push(roster_entry(
        "r2",
        "running",
        &child_summary("r2", "p", "runner two"),
    ));
    for n in 1..=331 {
        roster.push(roster_entry(
            &format!("i{n}"),
            "inactive",
            &child_summary(&format!("i{n}"), "p", &format!("old worker {n}")),
        ));
    }
    let rows = rows_for(&roster, None, &[]);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1].kind, RowKind::SubagentSummary);
    assert_eq!(rows[1].title, "333 subagents · 2 running");
    assert_eq!(rows[1].identity, "subagents:file:/x/p.jsonl");
    assert!(!rows[1].expanded);
    let rows = rows_for(&roster, None, &["file:/x/p.jsonl"]);
    assert_eq!(rows.len(), 335, "the parent, the line, all 333 children");
    assert!(rows[1].expanded);
    let children = &rows[2..];
    assert_eq!(children.len(), 333);
    assert_eq!(
        children
            .iter()
            .filter(|row| row.section == Section::Running)
            .count(),
        2,
        "the two runners render with their running state"
    );
    assert!(
        children
            .iter()
            .take(2)
            .all(|row| row.section == Section::Running),
        "the runners render FIRST: {children:?}"
    );
    assert!(
        children
            .iter()
            .skip(2)
            .all(|row| row.section != Section::Running),
        "the 331 historical workers follow: {children:?}"
    );
    let mut seen: HashSet<String> = HashSet::new();
    for row in children {
        assert!(
            seen.insert(row.identity.clone()),
            "the row {row:?} renders more than once"
        );
    }
}

#[test]
fn a_ledger_child_nests_across_the_windows_path_forms() {
    let raw_parent = r"C:\Users\kevin\.prime\agent\sessions\0f1e2-parent.jsonl";
    let verbatim_parent = r"\\?\C:\Users\kevin\.prime\agent\sessions\0f1e2-parent.jsonl";
    let verbatim_child =
        r"\\?\C:\Users\kevin\.prime\agent\session-artifacts\0f1e2-parent\sub-1\c1.jsonl";
    let mut parent = parent_summary("0f1e2-parent");
    parent["sessionFile"] = json!(raw_parent);
    let mut seeded = child_summary("c1", "0f1e2-parent", "worker one");
    seeded["sessionFile"] = json!(verbatim_child);
    seeded["parentSessionPath"] = json!(verbatim_parent);
    seeded["parentActiveSessionId"] = serde_json::Value::Null;
    seeded["parentSessionId"] = serde_json::Value::Null;
    seeded["rlmDepth"] = json!(1);
    let roster = vec![
        roster_entry("0f1e2-parent", "idle", &parent),
        roster_entry("seeded-c1", "inactive", &seeded),
    ];
    let saved = vec![
        json!({ "id": "0f1e2-parent", "path": raw_parent }),
        json!({
            "id": "c1",
            "path": verbatim_child,
            "parentSessionPath": verbatim_parent,
            "rlmDepth": 1,
        }),
    ];
    let records = reconcile_unified_sessions(&roster, &saved, None);
    let rollups = compute_rollups(&records);
    let rows = build_rows(
        &records,
        None,
        &HashSet::default(),
        &HashSet::default(),
        &rollups,
        &ActivityCounts::default(),
        None,
    );
    assert_eq!(
        rows.iter().filter(|row| row.kind == RowKind::Agent).count(),
        1,
        "the ledger child nests under its parent through the split: {rows:?}"
    );
    assert!(
        rows.iter()
            .any(|row| row.kind == RowKind::SubagentSummary && row.title.starts_with("1 subagent")),
        "the parent's summary line counts the child: {rows:?}"
    );
}

fn activity(entries: &[(&str, usize, usize, usize)]) -> HashMap<String, SessionActivity> {
    entries
        .iter()
        .map(|&(active, shells, running, paused)| {
            (
                active.to_string(),
                SessionActivity {
                    shells: ShellCounts {
                        running: shells,
                        persistent: 0,
                    },
                    factory: FactoryCounts {
                        specs: 0,
                        runs: FactoryRunCounts { running, paused },
                    },
                },
            )
        })
        .collect()
}

#[test]
fn activity_lines_follow_each_nodes_subagents_block() {
    let mut grandchild = child_summary("gc", "c1", "grandchild");
    grandchild["rlmChildId"] = json!("child-gc");
    let roster = vec![
        roster_entry("p", "idle", &parent_summary("p")),
        roster_entry("c1", "running", &child_summary("c1", "p", "first child")),
        roster_entry("c2", "idle", &child_summary("c2", "p", "second child")),
        roster_entry("gc", "idle", &grandchild),
    ];
    let counts = activity(&[
        ("p-live", 2, 1, 0),
        ("c1-live", 1, 0, 0),
        ("c2-live", 0, 0, 0),
    ]);
    let rows = rows_with_activity(&roster, None, &["file:/x/p.jsonl"], &counts);
    let first_child = rows
        .iter()
        .find(|row| row.title == "first child")
        .expect("the first child row")
        .identity
        .clone();
    let rows = rows_with_activity(
        &roster,
        None,
        &["file:/x/p.jsonl", first_child.as_str()],
        &counts,
    );
    assert_eq!(
        rows.iter()
            .map(|row| (row.kind, row.depth, row.title.as_str()))
            .collect::<Vec<_>>(),
        vec![
            (RowKind::Agent, 0, "p name"),
            (RowKind::SubagentSummary, 1, "3 subagents · 1 running"),
            (RowKind::Subagent, 1, "first child"),
            (RowKind::SubagentSummary, 2, "1 subagent · 0 running"),
            (RowKind::Subagent, 2, "grandchild"),
            (RowKind::Shells, 2, "$ 1 shell"),
            (RowKind::Subagent, 1, "second child"),
            (RowKind::Shells, 1, "$ 2 shells"),
            (
                RowKind::FactoryRuns,
                1,
                "\u{2699} 0 machines \u{b7} 1 running"
            ),
        ]
    );
    let shells = &rows[7];
    assert_eq!(shells.identity, "shells:file:/x/p.jsonl");
    assert_eq!(shells.parent_identity.as_deref(), Some("file:/x/p.jsonl"));
    assert_eq!(rows[8].identity, "factory:file:/x/p.jsonl");
    assert!(shells.selectable());
}

#[test]
fn activity_lines_without_subagents_and_without_counts() {
    let roster = vec![
        roster_entry("a", "idle", &parent_summary("a")),
        roster_entry("b", "idle", &parent_summary("b")),
    ];
    let specs_only = SessionActivity {
        factory: FactoryCounts {
            specs: 2,
            ..FactoryCounts::default()
        },
        ..SessionActivity::default()
    };
    let counts = HashMap::from([("a-live".to_string(), specs_only)]);
    let rows = rows_with_activity(&roster, None, &[], &counts);
    let titles: Vec<&str> = rows.iter().map(|row| row.title.as_str()).collect();
    let a = titles
        .iter()
        .position(|title| *title == "a name")
        .expect("a row");
    assert_eq!(titles[a + 1], "\u{2699} 2 machines \u{b7} 0 running");
    assert_eq!(
        rows.len(),
        3,
        "b has no lines and a has no shells line: {titles:?}"
    );
}

fn shells_lines(rows: &[AgentsViewRow]) -> Vec<(&str, &str)> {
    rows.iter()
        .filter(|row| row.kind == RowKind::Shells)
        .map(|row| (row.identity.as_str(), row.title.as_str()))
        .collect()
}

#[test]
fn a_live_shells_line_counts_its_persistent_shells() {
    let roster = vec![
        roster_entry("a", "idle", &parent_summary("a")),
        roster_entry("b", "idle", &parent_summary("b")),
    ];
    let shells = |running, persistent| SessionActivity {
        shells: ShellCounts {
            running,
            persistent,
        },
        ..SessionActivity::default()
    };
    let records = reconcile_unified_sessions(&roster, &[], None);
    let rows = build_rows(
        &records,
        None,
        &HashSet::default(),
        &HashSet::default(),
        &compute_rollups(&records),
        &ActivityCounts {
            live: HashMap::from([
                ("a-live".to_string(), shells(2, 1)),
                ("b-live".to_string(), shells(2, 0)),
            ]),
            persistent_shells: HashMap::from([(
                "a".to_string(),
                ShellCounts {
                    running: 1,
                    persistent: 1,
                },
            )]),
        },
        None,
    );
    let mut lines = shells_lines(&rows);
    lines.sort_unstable();
    assert_eq!(
        lines,
        vec![
            ("shells:file:/x/a.jsonl", "$ 2 shells · 1 persistent"),
            ("shells:file:/x/b.jsonl", "$ 2 shells"),
        ]
    );
}

#[test]
fn a_node_without_kernel_shells_shows_its_live_persistent_shells() {
    let roster = vec![roster_entry("live", "idle", &parent_summary("live"))];
    let saved = vec![
        json!({ "id": "gone", "path": "/x/gone.jsonl", "messageCount": 2 }),
        json!({ "id": "live", "path": "/x/live.jsonl", "messageCount": 2 }),
    ];
    let records = reconcile_unified_sessions(&roster, &saved, None);
    let persistent = |shells| ShellCounts {
        running: shells,
        persistent: shells,
    };
    let rows = build_rows(
        &records,
        None,
        &HashSet::default(),
        &HashSet::default(),
        &compute_rollups(&records),
        &ActivityCounts {
            live: HashMap::new(),
            persistent_shells: HashMap::from([
                ("gone".to_string(), persistent(2)),
                ("live".to_string(), persistent(1)),
            ]),
        },
        None,
    );
    let mut lines = shells_lines(&rows);
    lines.sort_unstable();
    assert_eq!(
        lines,
        vec![
            ("shells:file:/x/gone.jsonl", "$ 2 shells · 2 persistent"),
            ("shells:file:/x/live.jsonl", "$ 1 shell · 1 persistent"),
        ]
    );
}

#[test]
fn an_inactive_node_shows_its_stored_factory_specs() {
    let roster = vec![roster_entry("live", "idle", &parent_summary("live"))];
    let saved = vec![
        json!({ "id": "gone", "path": "/x/gone.jsonl", "messageCount": 2, "factorySpecs": 2 }),
        json!({ "id": "live", "path": "/x/live.jsonl", "messageCount": 2, "factorySpecs": 5 }),
    ];
    let records = reconcile_unified_sessions(&roster, &saved, None);
    let rows = build_rows(
        &records,
        None,
        &HashSet::default(),
        &HashSet::default(),
        &compute_rollups(&records),
        &ActivityCounts::default(),
        None,
    );
    let factory_lines: Vec<(&str, &str)> = rows
        .iter()
        .filter(|row| row.kind == RowKind::FactoryRuns)
        .map(|row| (row.identity.as_str(), row.title.as_str()))
        .collect();
    assert_eq!(
        factory_lines,
        vec![(
            "factory:file:/x/gone.jsonl",
            "\u{2699} 2 machines \u{b7} 0 running"
        )]
    );
}

#[test]
fn the_factory_line_counts_paused_runs_apart_from_running_ones() {
    let roster = vec![roster_entry("a", "idle", &parent_summary("a"))];
    let line = |running, paused| {
        rows_with_activity(
            &roster,
            None,
            &[],
            &activity(&[("a-live", 0, running, paused)]),
        )
        .into_iter()
        .filter(|row| row.kind == RowKind::FactoryRuns)
        .map(|row| row.title)
        .collect::<Vec<_>>()
    };
    assert_eq!(
        line(0, 1),
        vec!["\u{2699} 0 machines \u{b7} 0 running \u{b7} 1 paused"]
    );
    assert_eq!(
        line(2, 1),
        vec!["\u{2699} 0 machines \u{b7} 2 running \u{b7} 1 paused"]
    );
    assert_eq!(line(1, 0), vec!["\u{2699} 0 machines \u{b7} 1 running"]);
}
