use std::collections::{HashMap, HashSet};

use serde_json::Value;

use super::lineage::{has_depth_consistent_parent, is_subagent_descendant, parent_depth_facts};
use super::{
    session_model, session_title, ActivityCounts, AgentsViewRow, AgentsViewScope, Rollup, RowKind,
    RowTokens, SessionActivity, SUMMARY_ROW_PREFIX,
};
use crate::agents_view_state::{
    is_unnamed_empty, now_ms, relative_age, section_rank, summary_for_record, Section,
    UnifiedRecord,
};
use crate::bash_view::ShellCounts;
use crate::subagents::{
    is_decision_child_summary, is_subagent_summary, summary_identity_keys, summary_parent_keys,
};

struct BaseRow {
    kind: RowKind,
    section: Section,
    identity: String,
    summary: Value,
    title: String,
    model: String,
    age: String,
    /// The session's published total (own plus every descendant's).
    total_cost: f64,
    /// Every descendant's spend: the total minus the own spend.
    descendant_cost: f64,
    /// The token splits of the same two spends.
    total_tokens: Option<RowTokens>,
    descendant_tokens: Option<RowTokens>,
    descendant_count: usize,
    running_subagent_count: usize,
    /// The session's own shells and factory counts (never subtree-aggregated).
    activity: SessionActivity,
    record: usize,
    search_score: Option<f64>,
}

/// Build the session-list rows (plus the operator's one-line subagent summary): top-level
/// agents, each with its ONE subagents line expanding to the whole roster in one group, running
/// rows first; a scope excludes its root and lifts its direct children to top-level rows.
pub(crate) fn build_rows<S: std::hash::BuildHasher + Default>(
    records: &[UnifiedRecord],
    scope: Option<&AgentsViewScope>,
    expanded: &HashSet<String, S>,
    show_programs: bool,
    rollups: &HashMap<String, Rollup, S>,
    activity: &ActivityCounts,
    anchor: Option<&str>,
) -> Vec<AgentsViewRow> {
    let now = now_ms();
    // The summary clone and the O(N²) parent scan each row previously paid
    // (`summary_for_record` clones the daemon summary and enriches saved fields; the agent-kind
    // check scanned every record) are hoisted to one pre-pass: `summaries` caches the enrich
    // and `parent_facts` turns the inner scan into an O(1) lookup.
    let summaries: Vec<Value> = records.iter().map(summary_for_record).collect();
    let parent_facts = parent_depth_facts(records);
    // The scope root's keys, used to lift its direct children to top-level rows.
    let scope_root = scope.and_then(|scope| {
        records
            .iter()
            .enumerate()
            .find(|(index, _)| {
                let summary = &summaries[*index];
                let session = summary.get("sessionId").and_then(Value::as_str);
                let active = summary.get("activeSessionId").and_then(Value::as_str);
                scope.session_id.as_deref() == session
                    || scope.active_session_id.as_deref() == active
            })
            .map(|(root, _)| (root, records[root].aliases.clone()))
    });
    let is_direct_scope_child = |summary: &Value| {
        scope_root.as_ref().is_some_and(|(_, keys)| {
            summary_parent_keys(summary)
                .iter()
                .any(|key| keys.contains(key))
        })
    };
    let mut base: Vec<BaseRow> = Vec::with_capacity(records.len());
    for (position, record) in records.iter().enumerate() {
        let summary = &summaries[position];
        // The Decision API child (`decisionChild`): a System 1 server the
        // user never interacts with — no row renders, while its record
        // stays in the rollups so the parent's spend still covers it.
        if is_decision_child_summary(summary) {
            continue;
        }
        let kind = if !is_direct_scope_child(summary)
            && (is_subagent_summary(summary) || has_depth_consistent_parent(summary, &parent_facts))
        {
            RowKind::Subagent
        } else {
            RowKind::Agent
        };
        let age = relative_age(
            if summary
                .get("activeSessionId")
                .and_then(Value::as_str)
                .is_some()
            {
                summary
                    .get("created")
                    .and_then(Value::as_str)
                    .or_else(|| summary.get("modified").and_then(Value::as_str))
            } else {
                summary
                    .get("modified")
                    .and_then(Value::as_str)
                    .or_else(|| summary.get("created").and_then(Value::as_str))
            },
            now,
        );
        let rollup = rollups.get(&record.identity).copied().unwrap_or_default();
        let model = session_model(summary);
        let live = match summary.get("activeSessionId").and_then(Value::as_str) {
            Some(active) => activity.live.get(active).copied().unwrap_or_default(),
            // Without a live kernel, the catalog row's stored factory specs.
            None => SessionActivity {
                shells: ShellCounts::default(),
                factory: crate::factory_view::FactoryCounts {
                    specs: record
                        .saved
                        .as_ref()
                        .map_or(0, crate::factory_view::stored_spec_count),
                    runs: crate::factory_view::FactoryRunCounts::default(),
                },
            },
        };
        // Persistent shells count from the daemon list only; the kernel adds its other shells.
        let persistent = summary
            .get("sessionId")
            .and_then(Value::as_str)
            .and_then(|session_id| activity.persistent_shells.get(session_id))
            .map_or(0, |shells| shells.persistent);
        let activity = SessionActivity {
            shells: ShellCounts {
                running: live.shells.running - live.shells.persistent + persistent,
                persistent,
            },
            ..live
        };
        base.push(BaseRow {
            kind,
            section: record.section,
            search_score: record.search_score,
            identity: record.identity.clone(),
            title: session_title(summary),
            model,
            age,
            total_cost: summary_cost(summary, "totalUsage"),
            descendant_cost: (summary_cost(summary, "totalUsage") - summary_cost(summary, "usage"))
                .max(0.0),
            total_tokens: summary.get("totalUsage").map(RowTokens::of),
            descendant_tokens: summary.get("totalUsage").and_then(|total| {
                let own = summary.get("usage").map(RowTokens::of).unwrap_or_default();
                Some(RowTokens::of(total).saturating_sub(own)).filter(|tokens| tokens.total > 0)
            }),
            descendant_count: rollup.descendant_count,
            running_subagent_count: 0,
            activity,
            summary: summary.clone(),
            record: position,
        });
    }
    // Parent linkage: a subagent row nests under the first row its parent keys resolve to.
    let by_summary_key: HashMap<String, usize> = base
        .iter()
        .enumerate()
        .flat_map(|(index, row)| {
            summary_identity_keys(&row.summary)
                .into_iter()
                .map(move |key| (key, index))
        })
        .collect();
    let mut children_by_parent: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut parent_by_child: HashMap<usize, usize> = HashMap::new();
    let mut nested: HashSet<usize> = HashSet::new();
    for index in 0..base.len() {
        if base[index].kind != RowKind::Subagent {
            continue;
        }
        let parent = summary_parent_keys(&base[index].summary)
            .iter()
            .find_map(|key| by_summary_key.get(key).copied())
            .filter(|parent| *parent != index);
        let Some(parent) = parent else {
            // Saved catalogs stream progressively, so a child can arrive before its parent: keep
            // it reachable as a root until the parent record appears.
            base[index].kind = RowKind::Agent;
            continue;
        };
        // A branched/forked session links to its source but is a top-level chat in its own
        // right, so it must not nest (nor count in the expander).
        if !is_subagent_descendant(&records[base[index].record], &records[base[parent].record]) {
            base[index].kind = RowKind::Agent;
            continue;
        }
        nested.insert(index);
        children_by_parent.entry(parent).or_default().push(index);
        parent_by_child.insert(index, parent);
    }
    // Busy-descendant tally from the live rows, iterative over the parent forest so deep chains
    // cannot overflow. The traversal is dynamically bounded — every row appended during the walk
    // is itself traversed — so a chain of any depth folds before its parent.
    let mut tally_order: Vec<usize> = (0..base.len())
        .filter(|index| !nested.contains(index))
        .collect();
    let mut position = 0;
    while position < tally_order.len() {
        for child in children_by_parent
            .get(&tally_order[position])
            .into_iter()
            .flatten()
        {
            tally_order.push(*child);
        }
        position += 1;
    }
    for index in tally_order.iter().rev() {
        let mut running = 0;
        for child in children_by_parent.get(index).into_iter().flatten() {
            running += usize::from(base[*child].section == Section::Running)
                + base[*child].running_subagent_count;
        }
        base[*index].running_subagent_count = running;
    }
    // An active query renders the picker as one flat, globally ranked run: every hit and every
    // retained ancestor gets one row (no nesting, no `N subagents` summaries), hits rank by
    // relevance and recency, unscored ancestors sink below every hit.
    if records.iter().any(|record| record.search_score.is_some()) {
        let scope_root_record = scope_root.as_ref().map(|(root, _)| *root);
        let mut flat: Vec<usize> = (0..base.len())
            .filter(|index| Some(base[*index].record) != scope_root_record)
            .collect();
        flat.sort_by(|a, b| compare_base(&base[*a], &base[*b], anchor));
        return flat
            .into_iter()
            .map(|index| {
                let parent = parent_by_child
                    .get(&index)
                    .map(|parent| base[*parent].identity.as_str());
                agents_row(&base[index], 0, parent)
            })
            .collect();
    }
    // Flatten: roots in list order, each followed by its summary row and, when expanded, its
    // children.
    let roots: Vec<usize> = (0..base.len())
        .filter(|index| !nested.contains(index))
        .collect();
    let mut visible_roots: Vec<usize> = roots
        .iter()
        .copied()
        .filter(|index| Some(base[*index].record) != scope_root.as_ref().map(|(root, _)| *root))
        .collect();
    visible_roots.sort_by(|a, b| compare_base(&base[*a], &base[*b], anchor));
    let forest = RowForest {
        base: &base,
        children_by_parent: &children_by_parent,
        expanded,
        show_programs,
        anchor,
    };
    let mut rows: Vec<AgentsViewRow> = Vec::new();
    for root in visible_roots {
        forest.emit(root, 0, None, &mut rows);
    }
    rows
}

struct RowForest<'a, S: std::hash::BuildHasher + Default> {
    base: &'a [BaseRow],
    children_by_parent: &'a HashMap<usize, Vec<usize>>,
    expanded: &'a HashSet<String, S>,
    /// The spawn programs render inside every open list (the `all` row mode).
    show_programs: bool,
    anchor: Option<&'a str>,
}

impl<S: std::hash::BuildHasher + Default> RowForest<'_, S> {
    /// Emit one row, then its subagents block, then its shells and factory lines (after the
    /// block, so an expanded summary line stays directly above its children).
    fn emit(
        &self,
        index: usize,
        depth: usize,
        parent_identity: Option<&str>,
        rows: &mut Vec<AgentsViewRow>,
    ) {
        let row = &self.base[index];
        rows.push(agents_row(row, depth, parent_identity));
        if let Some(children) = self.children_by_parent.get(&index) {
            self.emit_subagents(row, children, depth, rows);
        }
        rows.extend(activity_rows(row, depth + 1));
    }

    /// The ONE summary line, then its expanded children: the line expands to the FULL roster in
    /// one group, the running children first.
    fn emit_subagents(
        &self,
        row: &BaseRow,
        children: &[usize],
        depth: usize,
        rows: &mut Vec<AgentsViewRow>,
    ) {
        if children.is_empty() {
            return;
        }
        let is_expanded = self.expanded.contains(&row.identity);
        rows.push(merged_summary_row(row, depth + 1, is_expanded));
        if !is_expanded {
            return;
        }
        let mut sorted = children.to_vec();
        sorted.sort_by(|a, b| compare_base(&self.base[*a], &self.base[*b], self.anchor));
        // One group, one order (the operator's contract): the running rows first — the
        // partition is explicit rather than left to the comparator's section ordering.
        let (running_kids, other_kids): (Vec<usize>, Vec<usize>) = sorted
            .iter()
            .copied()
            .partition(|child| self.base[*child].section == Section::Running);
        let ordered: Vec<usize> = running_kids.into_iter().chain(other_kids).collect();
        // While the program shows, each spawn cell's code renders once above the children it
        // launched; hidden keeps the flat running-first order.
        let groups: Vec<(Option<&str>, Vec<usize>)> = if self.show_programs {
            let mut groups: Vec<(Option<&str>, Vec<usize>)> = Vec::new();
            for child in ordered {
                let code = spawn_code(&self.base[child].summary);
                match groups.iter_mut().find(|(group, _)| *group == code) {
                    Some((_, kids)) => kids.push(child),
                    None => groups.push((code, vec![child])),
                }
            }
            groups
        } else {
            vec![(None, ordered)]
        };
        for (group_index, (code, kids)) in groups.into_iter().enumerate() {
            if let Some(code) = code {
                rows.extend(spawn_code_rows(row, code, depth + 1, group_index));
            }
            for child in kids {
                self.emit(child, depth + 1, Some(&row.identity), rows);
            }
        }
    }
}

/// One spend field's cost on a session summary (`usage` own, `totalUsage`
/// own plus descendants); a session without billable work omits it.
fn summary_cost(summary: &Value, field: &str) -> f64 {
    summary
        .get(field)
        .and_then(|usage| usage.get("cost"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0)
}

/// One session row's rendered fields (the display-side slice the layout
/// and the open action read).
fn agents_row(row: &BaseRow, depth: usize, parent_identity: Option<&str>) -> AgentsViewRow {
    AgentsViewRow {
        kind: row.kind,
        section: row.section,
        identity: row.identity.clone(),
        parent_identity: parent_identity.map(str::to_string),
        summary: row.summary.clone(),
        title: row.title.clone(),
        model: row.model.clone(),
        cost: row.total_cost,
        age: row.age.clone(),
        depth,
        descendant_count: row.descendant_count,
        running_subagent_count: row.running_subagent_count,
        expanded: false,
        tokens: row.total_tokens,
        context_tokens: row.summary.get("contextTokens").and_then(Value::as_u64),
        context_window: row.summary.get("contextWindow").and_then(Value::as_u64),
    }
}

/// The subagents line under one agent (the operator's 2026-09-28 one-dropdown directive):
/// `"{total} subagents · {running} running"` — `total` = the FULL descendant roster, `running` =
/// the running subset — expanding to the whole roster in one group, the running rows first (a
/// sanctioned divergence: TS titles one `"{n} subagents running"` line). The line reuses its
/// parent's summary so the open action and selection keys resolve the parent; the `cost` cell is
/// the whole descendant tree's spend (TS pins `recursiveCost: 0` there, a deliberate divergence).
fn merged_summary_row(parent: &BaseRow, depth: usize, expanded: bool) -> AgentsViewRow {
    let total = parent.descendant_count;
    let running = parent.running_subagent_count;
    AgentsViewRow {
        kind: RowKind::SubagentSummary,
        section: parent.section,
        identity: format!("{SUMMARY_ROW_PREFIX}{}", parent.identity),
        parent_identity: Some(parent.identity.clone()),
        summary: parent.summary.clone(),
        title: format!(
            "{total} subagent{} \u{b7} {running} running",
            if total == 1 { "" } else { "s" }
        ),
        model: String::new(),
        cost: parent.descendant_cost,
        age: String::new(),
        depth,
        descendant_count: 0,
        running_subagent_count: running,
        expanded,
        tokens: parent.descendant_tokens,
        context_tokens: None,
        context_window: None,
    }
}

/// The node's own `$ N shells[ · M persistent]` and `⚙ N machines · M running[ · K paused]` lines,
/// each only when one of its counts is nonzero.
/// Like the summary line they reuse the parent's summary, so the open action resolves the parent.
fn activity_rows(parent: &BaseRow, depth: usize) -> Vec<AgentsViewRow> {
    let line = |kind: RowKind, prefix: &str, title: String| AgentsViewRow {
        kind,
        section: parent.section,
        identity: format!("{prefix}{}", parent.identity),
        parent_identity: Some(parent.identity.clone()),
        summary: parent.summary.clone(),
        title,
        model: String::new(),
        cost: 0.0,
        age: String::new(),
        depth,
        descendant_count: 0,
        running_subagent_count: 0,
        expanded: false,
        tokens: None,
        context_tokens: None,
        context_window: None,
    };
    let SessionActivity { shells, factory } = parent.activity;
    let mut rows = Vec::new();
    if shells.running > 0 {
        let persistent = if shells.persistent > 0 {
            format!(" · {} persistent", shells.persistent)
        } else {
            String::new()
        };
        rows.push(line(
            RowKind::Shells,
            super::SHELLS_ROW_PREFIX,
            format!(
                "$ {} shell{}{persistent}",
                shells.running,
                if shells.running == 1 { "" } else { "s" }
            ),
        ));
    }
    if let Some(label) = factory.label() {
        rows.push(line(
            RowKind::FactoryRuns,
            super::FACTORY_ROW_PREFIX,
            format!("\u{2699} {label}"),
        ));
    }
    rows
}

/// The summary's `spawnCode` is a string with a non-blank trim — the ONE predicate and the
/// value the program rows render, never a second read.
fn spawn_code(summary: &Value) -> Option<&str> {
    let code = summary.get("spawnCode").and_then(Value::as_str)?;
    (!code.trim().is_empty()).then_some(code)
}

/// The program body's row cap, so a long spawn cell cannot flood the view.
const MAX_SPAWN_CODE_LINES: usize = 10;

/// One spawn cell's program as read-only rows: the code's lines (stripped, capped, the remainder
/// counted), wrapped in blank pad rows, the code line in `title` (never selected or searched).
fn spawn_code_rows(
    parent: &BaseRow,
    code: &str,
    depth: usize,
    group_index: usize,
) -> Vec<AgentsViewRow> {
    let make_row = |title: &str, line_index: &str| AgentsViewRow {
        kind: RowKind::Code,
        section: parent.section,
        identity: format!("code:{}:{group_index}:{line_index}", parent.identity),
        parent_identity: Some(parent.identity.clone()),
        summary: parent.summary.clone(),
        title: title.to_string(),
        model: String::new(),
        cost: 0.0,
        age: String::new(),
        depth,
        descendant_count: 0,
        running_subagent_count: 0,
        expanded: false,
        tokens: None,
        context_tokens: None,
        context_window: None,
    };
    // Strip the trailing whitespace editors leave, then split into lines — the cap reads the
    // first lines and counts the rest from the one iterator, with no intermediate collection.
    let mut lines = code.trim_end().split('\n');
    let mut rows: Vec<AgentsViewRow> = Vec::new();
    // A blank panel line above and below pads the program into a clean block.
    rows.push(make_row("", "pad-top"));
    for (line_index, line) in lines.by_ref().take(MAX_SPAWN_CODE_LINES).enumerate() {
        rows.push(make_row(line, &line_index.to_string()));
    }
    let hidden = lines.count();
    if hidden > 0 {
        rows.push(make_row(
            &format!(
                "\u{2026} +{hidden} more {}",
                if hidden == 1 { "line" } else { "lines" }
            ),
            "more",
        ));
    }
    rows.push(make_row("", "pad-bottom"));
    rows
}

/// Section rank, then unnamed empty sessions sink, then recency, then title, then session id.
fn compare_base(a: &BaseRow, b: &BaseRow, anchor: Option<&str>) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    fn get_str<'a>(summary: &'a Value, field: &str) -> Option<&'a str> {
        summary
            .get(field)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
    }
    let timestamp = |summary: &Value, field: &str| {
        get_str(summary, field).map_or(0, |value| {
            crate::agents_view_state::timestamp_ms(Some(value))
        })
    };
    // Search hits rank relevance first: the score decides before anything else, retained
    // ancestors sink below every hit; section grouping only orders rows the query did not rank.
    if let (Some(left), Some(right)) = (a.search_score, b.search_score) {
        let by_score = left.total_cmp(&right);
        if by_score != Ordering::Equal {
            return by_score;
        }
        let activity =
            timestamp(&b.summary, "lastActivityAt").cmp(&timestamp(&a.summary, "lastActivityAt"));
        if activity != Ordering::Equal {
            return activity;
        }
        let created = timestamp(&b.summary, "created").cmp(&timestamp(&a.summary, "created"));
        if created != Ordering::Equal {
            return created;
        }
        return finalize_base(a, b);
    }
    if a.search_score.is_some() != b.search_score.is_some() {
        // The scored hit renders before the retained ancestor.
        return b.search_score.is_some().cmp(&a.search_score.is_some());
    }
    let section = section_rank(a.section).cmp(&section_rank(b.section));
    if section != Ordering::Equal {
        return section;
    }
    // Unnamed message-less rows sink to the bottom of their section (anchor exempt).
    let empty = |row: &BaseRow| {
        is_unnamed_empty(&row.summary) && get_str(&row.summary, "sessionId") != anchor
    };
    let empty_rank = empty(a).cmp(&empty(b));
    if empty_rank != Ordering::Equal {
        return empty_rank;
    }
    if a.section != Section::Running {
        let busy = u8::from(b.running_subagent_count > 0);
        let busy_a = u8::from(a.running_subagent_count > 0);
        let busy_diff = busy.cmp(&busy_a);
        if busy_diff != Ordering::Equal {
            return busy_diff;
        }
        let activity =
            timestamp(&b.summary, "lastActivityAt").cmp(&timestamp(&a.summary, "lastActivityAt"));
        if activity != Ordering::Equal {
            return activity;
        }
    }
    let created = timestamp(&b.summary, "created").cmp(&timestamp(&a.summary, "created"));
    if created != Ordering::Equal {
        return created;
    }
    finalize_base(a, b)
}

/// The shared final tiebreaks: title, then session id.
fn finalize_base(a: &BaseRow, b: &BaseRow) -> std::cmp::Ordering {
    fn session_id(row: &BaseRow) -> Option<&str> {
        row.summary
            .get("sessionId")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
    }
    let title = a.title.cmp(&b.title);
    if title != std::cmp::Ordering::Equal {
        return title;
    }
    session_id(a).cmp(&session_id(b))
}
