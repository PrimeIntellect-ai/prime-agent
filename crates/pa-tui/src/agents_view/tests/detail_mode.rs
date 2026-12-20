//! The agents-view row modes: `details` adds the token split and the context columns after Age
//! (dropped one at a time as the pane narrows), `all` adds the spawn programs of open subagent
//! lists; `ctrl+o` cycles them and saves its own setting.

use super::*;
use crate::client_settings::ClientSettings;
use crate::theme::ThemeColor;

/// One live top-level session with spend (total and own equal: no children) and a context.
fn session(id: &str, name: &str, context: Option<(u64, u64)>) -> serde_json::Value {
    let mut summary = parent_summary(id);
    summary["sessionName"] = serde_json::json!(name);
    let usage = serde_json::json!({
        "inputTokens": 3_000_000, "outputTokens": 41_000, "cacheReadTokens": 2_900_000, "cost": 12.4
    });
    summary["usage"] = usage.clone();
    summary["totalUsage"] = usage;
    if let Some((tokens, window)) = context {
        summary["contextTokens"] = serde_json::json!(tokens);
        summary["contextWindow"] = serde_json::json!(window);
    }
    summary
}

/// Four sessions: low, warning, and error context shares, plus a fresh one with no spend.
fn detail_mode() -> AgentsViewMode {
    let mut fresh = parent_summary("z");
    fresh["sessionName"] = serde_json::json!("fresh");
    let mut mode = fresh_mode(vec![
        roster_entry("a", "idle", &session("a", "low", Some((30_000, 200_000)))),
        roster_entry("b", "idle", &session("b", "warn", Some((148_000, 200_000)))),
        roster_entry("c", "idle", &session("c", "crit", Some((186_000, 200_000)))),
        roster_entry("z", "idle", &fresh),
    ]);
    mode.detail_mode = AgentsDetailMode::Details;
    mode
}

fn line_with<'a>(lines: &'a [Line], needle: &str) -> (usize, &'a Line) {
    lines
        .iter()
        .enumerate()
        .find(|(_, line)| flat(line).contains(needle))
        .unwrap_or_else(|| panic!("no line holds {needle:?}"))
}

fn span_color(line: &Line, text: &str) -> Option<ratatui::style::Color> {
    line.iter()
        .find(|span| span.content.trim_end().ends_with(text))
        .and_then(|span| span.style.fg)
}

/// The flat line holding `needle`.
fn text_with(lines: &[Line], needle: &str) -> String {
    flat(line_with(lines, needle).1)
}

#[test]
fn details_append_the_token_and_context_columns_and_keep_the_concise_columns_in_place() {
    let mut mode = detail_mode();
    // The selection band repaints its row; keep it on the fresh session.
    mode.selected = mode
        .rows
        .iter()
        .position(|row| row.title == "fresh")
        .expect("the fresh row");
    mode.detail_mode = AgentsDetailMode::Concise;
    let (concise, _) = mode.render_frame(180, 30);
    mode.detail_mode = AgentsDetailMode::Details;
    let (detail, _) = mode.render_frame(180, 30);
    assert_eq!(concise.len(), detail.len(), "one line per row");
    let legend = text_with(&detail, "Session");
    assert!(
        legend.contains("Age    In  Out  Cached  Total"),
        "{legend:?}"
    );
    assert!(legend.trim_end().ends_with("Context"), "{legend:?}");
    for name in ["low", "warn", "crit", "fresh"] {
        let concise_row = text_with(&concise, name);
        let detail_row = text_with(&detail, name);
        assert!(
            detail_row.starts_with(concise_row.trim_end()),
            "{concise_row:?} -> {detail_row:?}"
        );
    }
    let crit = text_with(&detail, "crit");
    assert!(
        crit.contains("100k  41k    2.9M   3.0M  186k/200k (93%)"),
        "{crit:?}"
    );
    let fresh = text_with(&detail, "fresh");
    assert!(fresh.trim_end().ends_with('\u{2014}'), "{fresh:?}");
    assert_eq!(fresh.matches('\u{2013}').count(), 4, "{fresh:?}");
    let color = |color: ThemeColor| mode.theme.fg_style(color).fg;
    for (name, context, expected) in [
        ("low", "30k/200k (15%)", color(ThemeColor::Muted)),
        ("warn", "148k/200k (74%)", color(ThemeColor::Warning)),
        ("crit", "186k/200k (93%)", color(ThemeColor::Error)),
    ] {
        assert_eq!(
            span_color(line_with(&detail, name).1, context),
            expected,
            "{name}"
        );
    }
}

/// A narrowing pane drops the columns one at a time (Cached, Out, In, Total), and the name
/// column narrows to keep Context on an 80-column pane.
#[test]
fn narrowing_panes_drop_the_detail_columns_one_at_a_time() {
    let mut mode = detail_mode();
    let chain = [
        "In Out Cached Total Context",
        "In Out Total Context",
        "In Total Context",
        "Total Context",
        "Context",
    ];
    let mut seen = Vec::new();
    for width in (80..=180).rev() {
        let (lines, _) = mode.render_frame(width, 30);
        assert!(lines.iter().all(|line| str_width(&flat(line)) <= width));
        let legend = text_with(&lines, "Session");
        let headings = legend
            .split_whitespace()
            .skip_while(|heading| *heading != "Age")
            .skip(1)
            .collect::<Vec<_>>()
            .join(" ");
        let at = chain
            .iter()
            .position(|columns| *columns == headings)
            .unwrap_or_else(|| panic!("{width}: {legend:?}"));
        if seen.last() != Some(&at) {
            seen.push(at);
        }
    }
    assert_eq!(seen, [0, 1, 2, 3, 4], "each column drops on its own");
    let (lines, _) = mode.render_frame(80, 30);
    assert!(text_with(&lines, "crit")
        .trim_end()
        .ends_with("186k/200k (93%)"));
}

/// A daemon that predates the cache split reports no `cacheReadTokens`: Cached reads `—` and
/// In keeps the whole published input.
#[test]
fn an_older_daemon_without_the_cache_split_shows_no_cached_count() {
    let mut old = session("o", "older", None);
    let usage =
        serde_json::json!({ "inputTokens": 3_000_000, "outputTokens": 41_000, "cost": 12.4 });
    old["usage"] = usage.clone();
    old["totalUsage"] = usage;
    let mut mode = fresh_mode(vec![roster_entry("o", "idle", &old)]);
    mode.detail_mode = AgentsDetailMode::Details;
    let (lines, _) = mode.render_frame(180, 30);
    let row = text_with(&lines, "older");
    assert!(row.contains("3.0M  41k       \u{2014}   3.0M"), "{row:?}");
}

fn mode_with_settings(
    settings: std::sync::Arc<crate::client_settings::ThemeStubSettings>,
) -> AgentsViewMode {
    let mut mode = AgentsViewMode::new(AgentsViewOptions {
        socket_path: PathBuf::from("/tmp/agents-view-test.sock"),
        cwd: PathBuf::from("/tmp"),
        session_dir: None,
        theme: "prime".to_string(),
        theme_context: crate::theme::ThemeLoadContext::default(),
        theme_resolution: None,
        version: "0.0.0".to_string(),
        anchor_session_id: None,
        origin_active_session_id: None,
        scope: None,
        query: None,
        expanded_ancestors: Vec::new(),
        selected_row_identity: None,
        selected_key: None,
        status_message: None,
        keybindings: crate::keybindings::KeybindingsManager::new(),
        show_hardware_cursor: false,
        incident_notice_state: None,
        client_settings: Some(settings),
        create_config: serde_json::json!({}),
    });
    mode.roster = vec![
        roster_entry("p", "idle", &parent_summary("p")),
        roster_entry("c", "running", &child_summary("c", "p", "worker one")),
    ];
    mode.rebuild_rows();
    mode
}

#[test]
fn ctrl_o_cycles_and_saves_the_mode_apart_from_the_chat_detail() {
    let settings = std::sync::Arc::new(crate::client_settings::ThemeStubSettings::new(
        None,
        crate::theme::ThemeLoadContext::default(),
    ));
    settings
        .set_agents_view_detail("details")
        .expect("the stub saves");
    let mut mode = mode_with_settings(settings.clone());
    assert_eq!(
        mode.detail_mode,
        AgentsDetailMode::Details,
        "opens at the saved mode"
    );
    assert!(flat(&mode.render_hints(200, None)).ends_with("Ctrl+O all"));
    mode.handle_key("ctrl+o");
    assert_eq!(mode.detail_mode, AgentsDetailMode::All);
    assert!(flat(&mode.render_hints(200, None)).ends_with("Ctrl+O concise"));
    mode.handle_key("ctrl+o");
    assert_eq!(mode.detail_mode, AgentsDetailMode::Concise);
    // Tab stays unbound in the view.
    mode.handle_key("tab");
    assert_eq!(mode.detail_mode, AgentsDetailMode::Concise);
    // A query stays, and the cycle still works.
    mode.handle_key("p");
    mode.handle_key("ctrl+o");
    assert_eq!(mode.detail_mode, AgentsDetailMode::Details);
    assert_eq!(mode.query, "p");
    assert_eq!(
        *settings.detail_writes.lock().expect("writes"),
        [
            "agentsViewDetail=details",
            "agentsViewDetail=all",
            "agentsViewDetail=concise",
            "agentsViewDetail=details"
        ]
    );
    // The reply composer keeps its draft armed through the cycle; the rename composer's editor
    // owns the key.
    let mut mode = mode_with_settings(settings.clone());
    mode.handle_key("space");
    mode.handle_key("ctrl+o");
    assert!(matches!(mode.composer, Composer::Reply(_)));
    assert_eq!(mode.detail_mode, AgentsDetailMode::All);
    let mut mode = mode_with_settings(settings);
    mode.handle_key("ctrl+r");
    mode.handle_key("ctrl+o");
    assert!(matches!(mode.composer, Composer::Rename(_)));
    assert_eq!(mode.detail_mode, AgentsDetailMode::All);
}

/// The `all` mode shows each open list's spawn programs (capped, padded, never selected); a
/// closed list stays closed.
#[test]
fn all_mode_shows_the_spawn_programs_of_open_lists() {
    let mut mode = mode_with_parent_and_child();
    mode.roster[1]["summary"]["spawnCode"] = serde_json::json!(
        "line0\nline1\nline2\nline3\nline4\nline5\nline6\nline7\nline8\nline9\nline10\nline11\n"
    );
    mode.handle_key("ctrl+o");
    mode.handle_key("ctrl+o");
    assert_eq!(mode.detail_mode, AgentsDetailMode::All);
    assert!(
        mode.rows.iter().all(|row| row.kind != RowKind::Code),
        "the list is closed"
    );
    let summary = mode.rows[1].clone();
    mode.toggle_subagent_list(&summary);
    let after_summary: Vec<(RowKind, String)> = mode.rows[2..]
        .iter()
        .map(|row| (row.kind, row.title.clone()))
        .collect();
    let mut expected = vec![(RowKind::Code, String::new())];
    for index in 0..10 {
        expected.push((RowKind::Code, format!("line{index}")));
    }
    expected.push((RowKind::Code, "\u{2026} +2 more lines".to_string()));
    expected.push((RowKind::Code, String::new()));
    expected.push((RowKind::Subagent, "worker one".to_string()));
    assert_eq!(
        after_summary, expected,
        "the program rows precede the child"
    );
    mode.selected = 1;
    mode.handle_key("down");
    assert_eq!(
        mode.rows[mode.selected].title, "worker one",
        "the code rows are not selectable"
    );
    mode.handle_key("ctrl+o");
    assert!(mode.rows.iter().all(|row| row.kind != RowKind::Code));
    assert!(mode.rows[1].expanded, "the list stays open");
}
