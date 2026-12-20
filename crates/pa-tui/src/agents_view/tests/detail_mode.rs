//! The detail row mode: the token split and the context bar on a second line in narrow panes or
//! as columns after Age in wide ones, the `tab` toggle, and its own persisted setting.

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

/// Four sessions: low, warning, and error context bars, plus a fresh one with no spend.
fn detail_mode() -> AgentsViewMode {
    let mut fresh = parent_summary("z");
    fresh["sessionName"] = serde_json::json!("fresh");
    let mut mode = fresh_mode(vec![
        roster_entry("a", "idle", &session("a", "low", Some((30_000, 200_000)))),
        roster_entry("b", "idle", &session("b", "warn", Some((148_000, 200_000)))),
        roster_entry("c", "idle", &session("c", "crit", Some((186_000, 200_000)))),
        roster_entry("z", "idle", &fresh),
    ]);
    mode.detail_mode = AgentsDetailMode::Detail;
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
        .find(|span| span.content.trim() == text)
        .and_then(|span| span.style.fg)
}

#[test]
fn narrow_panes_put_the_metrics_on_a_line_under_each_row() {
    let mut mode = detail_mode();
    let (lines, _) = mode.render_frame(80, 30);
    assert!(lines.iter().all(|line| str_width(&flat(line)) <= 80));
    let warn_color = mode.theme.fg_style(ThemeColor::Warning).fg;
    let error_color = mode.theme.fg_style(ThemeColor::Error).fg;
    let muted_color = mode.theme.fg_style(ThemeColor::Muted).fg;
    for (name, percent, color) in [
        ("low", "15%", muted_color),
        ("warn", "74%", warn_color),
        ("crit", "93%", error_color),
    ] {
        let (row, _) = line_with(&lines, name);
        let metrics = &lines[row + 1];
        let text = flat(metrics);
        assert!(
            text.starts_with("  in 100k · out  41k · cached 2.9M · total 3.0M"),
            "{text:?}"
        );
        assert!(text.trim_end().ends_with(percent), "{text:?}");
        assert_eq!(span_color(metrics, percent), color, "{name}");
    }
    // The fresh session keeps its metrics line: dashes for the spend, an em dash for context.
    let (row, _) = line_with(&lines, "fresh");
    let text = flat(&lines[row + 1]);
    assert!(text.contains("in    \u{2013} ·"), "{text:?}");
    assert!(text.trim_end().ends_with('\u{2014}'), "{text:?}");
    // Both lines of a row are one click target.
    let index = mode
        .click_rows
        .iter()
        .find(|(at, _)| *at == row)
        .map(|(_, i)| *i);
    assert!(index.is_some());
    assert_eq!(
        mode.click_rows
            .iter()
            .find(|(at, _)| *at == row + 1)
            .map(|(_, i)| *i),
        index
    );
}

#[test]
fn wide_panes_append_inline_columns_and_keep_the_concise_columns_in_place() {
    let mut mode = detail_mode();
    mode.detail_mode = AgentsDetailMode::Concise;
    let (concise, _) = mode.render_frame(180, 30);
    mode.detail_mode = AgentsDetailMode::Detail;
    let (detail, _) = mode.render_frame(180, 30);
    assert_eq!(concise.len(), detail.len(), "one line per row");
    let (_, legend) = line_with(&detail, "Session");
    assert!(flat(legend).contains("In   Out  Cached  Total"));
    assert!(flat(legend).trim_end().ends_with("Context"));
    for name in ["low", "warn", "crit", "fresh"] {
        let concise_row = flat(line_with(&concise, name).1);
        let detail_row = flat(line_with(&detail, name).1);
        assert!(
            detail_row.starts_with(concise_row.trim_end()),
            "{concise_row:?} -> {detail_row:?}"
        );
    }
    let crit = flat(line_with(&detail, "crit").1);
    assert!(crit.contains("100k   41k    2.9M   3.0M  "), "{crit:?}");
    assert!(
        crit.contains(
            "\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2501}\u{2578}  93%"
        ),
        "{crit:?}"
    );
}

#[test]
fn a_metrics_line_never_shows_without_its_row() {
    let roster = (0..20)
        .map(|n| {
            let id = format!("s{n:02}");
            roster_entry(&id, "idle", &session(&id, &id, Some((1_000, 200_000))))
        })
        .collect();
    let mut mode = fresh_mode(roster);
    mode.detail_mode = AgentsDetailMode::Detail;
    for selected in 0..mode.rows.len() {
        mode.selected = selected;
        let (lines, _) = mode.render_frame(80, 24);
        let texts: Vec<String> = lines.iter().map(flat).collect();
        let title = &mode.rows[selected].title;
        let at = texts
            .iter()
            .position(|text| text.contains(title.as_str()))
            .expect("the selected row renders");
        assert!(
            texts[at + 1].starts_with("  in "),
            "the selected row keeps its metrics"
        );
        for (index, _) in texts
            .iter()
            .enumerate()
            .filter(|(_, t)| t.starts_with("  in "))
        {
            assert!(
                texts[index - 1].contains("$12.40"),
                "orphan metrics line at {index}"
            );
        }
    }
    assert_eq!(mode.page_step(), (24 - 9) / 2);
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
fn tab_toggles_and_saves_the_mode_apart_from_the_chat_detail() {
    let settings = std::sync::Arc::new(crate::client_settings::ThemeStubSettings::new(
        None,
        crate::theme::ThemeLoadContext::default(),
    ));
    settings
        .set_agents_view_detail("detail")
        .expect("the stub saves");
    let mut mode = mode_with_settings(settings.clone());
    assert_eq!(
        mode.detail_mode,
        AgentsDetailMode::Detail,
        "opens at the saved mode"
    );
    assert!(flat(&mode.render_hints(200, None)).contains("Tab concise"));
    mode.handle_key("tab");
    assert_eq!(mode.detail_mode, AgentsDetailMode::Concise);
    assert!(flat(&mode.render_hints(200, None)).contains("Tab details"));
    // A query stays, and the toggle still works.
    mode.handle_key("p");
    mode.handle_key("tab");
    assert_eq!(mode.detail_mode, AgentsDetailMode::Detail);
    assert_eq!(mode.query, "p");
    assert_eq!(
        *settings.detail_writes.lock().expect("writes"),
        [
            "agentsViewDetail=detail",
            "agentsViewDetail=concise",
            "agentsViewDetail=detail"
        ]
    );
    // The reply and rename composers own tab (autocomplete): no toggle.
    for arm in ["space", "ctrl+r"] {
        let mut mode = mode_with_settings(settings.clone());
        mode.handle_key(arm);
        assert!(!matches!(mode.composer, Composer::Search), "{arm} armed");
        mode.handle_key("tab");
        assert_eq!(mode.detail_mode, AgentsDetailMode::Detail, "{arm}");
    }
    assert_eq!(settings.detail_writes.lock().expect("writes").len(), 3);
}
