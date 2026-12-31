//! The chat unit battery: the detail cycle, the user/assistant row
//! geometry, the thinking blocks, the loader/retry rows, and the width math.
use super::*;
use crate::osc133::RowMarkers;
use crate::theme::{ColorMode, Theme, ThemeColor};
use ratatui::style::Modifier;

fn theme() -> Theme {
    Theme::builtin("prime", ColorMode::TrueColor)
}

#[test]
fn backup_switch_loader_renders_the_failover_message() {
    // TS reason "backup": no countdown — the switch re-issues
    // immediately on the backup provider.
    let retry = RetryState {
        attempt: 3,
        max_attempts: 5,
        ends_at: std::time::Instant::now(),
        error_message: "Connection failed".to_string(),
        reason: RetryStartReason::Backup {
            backup_model: "prime-backup/mock-1".to_string(),
        },
    };
    let rows = render_retry(&retry, 0, &theme(), 60);
    let text = rows[1]
        .iter()
        .map(|s| s.content.as_str())
        .collect::<String>();
    assert!(
        text.contains(
            "Primary model unavailable (Connection failed) — retrying on backup model prime-backup/mock-1..."
        ),
        "got: {text}"
    );
}

#[test]
fn retry_loader_renders_countdown() {
    let retry = RetryState {
        attempt: 1,
        max_attempts: 2,
        ends_at: std::time::Instant::now() + std::time::Duration::from_millis(1500),
        error_message: "provider down".to_string(),
        reason: RetryStartReason::Quick,
    };
    let rows = render_retry(&retry, 0, &theme(), 60);
    let text = rows[1]
        .iter()
        .map(|s| s.content.as_str())
        .collect::<String>();
    // The quick-retry line names the error too (the one line the
    // chat shows while the episode runs, updated in place).
    assert!(
        text.contains("provider down — retrying (1/2) in 1s..."),
        "got: {text}"
    );
}

/// The muted pen colors the spinner, and the gap to the label resets to default fg.
#[test]
fn retry_loader_spans_carry_the_ts_sgr_boundaries() {
    let retry = RetryState {
        attempt: 1,
        max_attempts: 2,
        ends_at: std::time::Instant::now() + std::time::Duration::from_millis(1500),
        error_message: "provider down".to_string(),
        reason: RetryStartReason::Quick,
    };
    let t = theme();
    let muted = t.fg_style(ThemeColor::Muted);
    let rows = render_retry(&retry, 0, &t, 60);
    assert_eq!(
        rows[1][..4],
        [
            Span::styled(" ", Style::default()),
            Span::styled(LOADER_FRAMES[0], muted),
            Span::raw(" "),
            Span::styled("provider down — retrying (1/2) in 1s...", muted),
        ]
    );
}

#[test]
fn detail_cycle_visits_all_three_levels() {
    // TS `toggleToolOutputExpansion`: overview -> details -> all -> overview.
    let mut detail = Detail::Overview;
    assert!(!detail.show_thinking());
    assert!(!detail.tool_output_expanded());
    assert!(!detail.edit_diffs_expanded());
    detail = detail.next();
    assert_eq!(detail, Detail::Details);
    assert!(detail.show_thinking());
    assert!(!detail.tool_output_expanded());
    assert!(detail.edit_diffs_expanded());
    detail = detail.next();
    assert_eq!(detail, Detail::All);
    assert!(detail.show_thinking());
    assert!(detail.tool_output_expanded());
    assert!(detail.edit_diffs_expanded());
    detail = detail.next();
    assert_eq!(detail, Detail::Overview);
}

#[test]
fn detail_wire_names_round_trip_with_the_startup_fallback() {
    // The Ctrl+O level persists as the `chatDetail` wire string and
    // reads back; anything unknown is the startup level (operator
    // directive 2026-09-28).
    for detail in [Detail::Overview, Detail::Details, Detail::All] {
        assert_eq!(Detail::from_wire_name(detail.wire_name()), detail);
    }
    assert_eq!(Detail::from_wire_name(""), Detail::Overview);
    assert_eq!(Detail::from_wire_name("verbose"), Detail::Overview);
}

#[test]
fn user_block_renders_box_rows() {
    let rows = render_user_block("Run a quick check.", &theme(), "  ", 60);
    assert_eq!(rows.len(), 3);
    let text = rows[1]
        .iter()
        .map(|s| s.content.as_str())
        .collect::<String>();
    assert_eq!(text.trim(), "Run a quick check.");
    assert_eq!(text.len(), 60);
}

/// The user block's styling tiers: the row background, the
/// `userMessageText` body, and the prompt-highlight token colors.
fn user_block_styles() -> (Style, Style, Style, Style, Style) {
    let theme = theme();
    let bg = theme.bg_style(ThemeBg::UserMessageBg);
    let body = theme.fg_style(ThemeColor::UserMessageText);
    let on_bg = |fg: Style| bg.patch(fg);
    (
        bg,
        on_bg(body),
        on_bg(theme.fg_style(ThemeColor::Accent)),
        on_bg(theme.fg_style(ThemeColor::Success)),
        on_bg(theme.fg_style(ThemeColor::MdLink)),
    )
}

/// One row's runs with adjacent same-style spans merged: the
/// markdown renderer splits words and the restore keeps token runs,
/// so the styled runs — not the span segmentation — are the contract.
fn row_runs(row: &Line) -> Vec<(String, Style)> {
    let mut runs: Vec<(String, Style)> = Vec::new();
    for span in row {
        if let Some((text, style)) = runs.last_mut() {
            if *style == span.style {
                text.push_str(&span.content);
                continue;
            }
        }
        runs.push((span.content.clone(), span.style));
    }
    runs
}

#[test]
fn user_block_keeps_the_link_affordance() {
    crate::hyperlinks::set_hyperlinks_override(Some(false));
    let (bg, body, _, _, _) = user_block_styles();
    let link_url = bg.patch(theme().fg_style(ThemeColor::MdLinkUrl));
    let rows = render_user_block("see [docs](https://x.dev/a)", &theme(), "  ", 60);
    assert_eq!(rows.len(), 3);
    assert_eq!(
        row_runs(&rows[1]),
        vec![
            ("  ".to_string(), bg),
            ("see ".to_string(), body),
            (
                format!(
                    "{}docs{}",
                    crate::hyperlinks::osc8_open("https://x.dev/a"),
                    crate::hyperlinks::OSC8_CLOSE
                ),
                body.add_modifier(ratatui::style::Modifier::UNDERLINED)
            ),
            (" (https://x.dev/a)".to_string(), link_url),
            (" ".repeat(60 - 28), bg),
        ]
    );
    crate::hyperlinks::set_hyperlinks_override(None);
}

#[test]
fn user_block_preserves_markdown_styles_on_its_background() {
    let theme = theme();
    let (bg, body, _, _, _) = user_block_styles();
    let code = bg.patch(theme.fg_style(ThemeColor::MdCode));
    let rows = render_user_block("Plain **bold** *italic* `path.rs`.", &theme, "  ", 60);

    assert_eq!(
        row_runs(&rows[1]),
        vec![
            ("  ".to_string(), bg),
            ("Plain ".to_string(), body),
            ("bold".to_string(), body.add_modifier(Modifier::BOLD)),
            (" ".to_string(), body),
            ("italic".to_string(), body.add_modifier(Modifier::ITALIC)),
            (" ".to_string(), body),
            ("path.rs".to_string(), code),
            (".".to_string(), body),
            (" ".repeat(32), bg),
        ]
    );
}

#[test]
fn user_block_highlights_argument_tokens() {
    // The argument tokens render in their own colors inside the
    // `userMessageText` body.
    let (bg, body, _, success, md_link) = user_block_styles();
    let rows = render_user_block("fix @Cargo.toml --quiet now", &theme(), "  ", 60);
    assert_eq!(rows.len(), 3);
    assert_eq!(
        row_runs(&rows[1]),
        vec![
            ("  ".to_string(), bg),
            ("fix ".to_string(), body),
            ("@Cargo.toml".to_string(), success),
            (" ".to_string(), body),
            ("--quiet".to_string(), md_link),
            (" now".to_string(), body),
            (" ".repeat(60 - 2 - 27), bg),
        ]
    );
}

#[test]
fn user_block_accents_a_recognized_leading_command() {
    // A leading `/name` naming a recognized command masks in accent
    // over the whole command segment; an unrecognized one renders like
    // any other text.
    let (bg, body, accent, _, _) = user_block_styles();
    let rows = render_user_block("/hotkeys", &theme(), "  ", 40);
    assert_eq!(
        row_runs(&rows[1]),
        vec![
            ("  ".to_string(), bg),
            ("/hotkeys".to_string(), accent),
            (" ".repeat(40 - 2 - 8), bg),
        ]
    );
    let rows = render_user_block("/definitely-not-builtin now", &theme(), "  ", 40);
    let styled = row_runs(&rows[1]);
    assert_eq!(
        styled
            .iter()
            .map(|(t, _)| t.as_str())
            .collect::<String>()
            .trim(),
        "/definitely-not-builtin now"
    );
    assert!(
        styled
            .iter()
            .filter(|(_, s)| s != &bg)
            .all(|(_, s)| s == &body),
        "no accent for unrecognized commands: {styled:?}"
    );
}

#[test]
fn user_block_mask_shields_tokens_from_markdown() {
    // The mask exists so markdown cannot eat or emphasize the token
    // text: an `@path` full of asterisks renders verbatim in the token
    // color, and a long token wraps like plain text.
    let (_, _, _, success, _) = user_block_styles();
    let rows = render_user_block("use @a*b_c and more", &theme(), "  ", 60);
    let text: String = rows[1].iter().map(|s| s.content.as_str()).collect();
    assert!(
        text.contains("@a*b_c"),
        "the token renders verbatim: {text:?}"
    );
    assert!(
        row_runs(&rows[1])
            .iter()
            .any(|(t, s)| t == "@a*b_c" && *s == success),
        "the token renders in success color"
    );
}

#[test]
fn user_block_plain_sources_stay_plain() {
    // A source holding literal mask-range characters masks nothing:
    // the token colors would alias the literals.
    let (bg, body, _, _, _) = user_block_styles();
    let rows = render_user_block("look \u{E000} at @file", &theme(), "  ", 60);
    let styled: Vec<(String, Style)> = rows[1]
        .iter()
        .map(|s| (s.content.clone(), s.style))
        .collect();
    assert!(
        styled
            .iter()
            .filter(|(_, s)| s != &bg)
            .all(|(_, s)| s == &body),
        "a literal-mask source renders whole: {styled:?}"
    );
    // More masked graphemes than the placeholder alphabet holds (6400)
    // mask nothing.
    let long = format!("fix {} now", "@x".repeat(3300));
    let rows = render_user_block(&long, &theme(), "  ", 60);
    let offending: Vec<(String, Style)> = rows
        .iter()
        .flatten()
        .filter(|s| !s.content.contains('\u{1b}'))
        .filter(|s| s.style != body && s.style != bg)
        .map(|s| (s.content.clone(), s.style))
        .collect();
    assert!(
        offending.is_empty(),
        "over-capacity sources render whole: {offending:?}"
    );
}

#[test]
fn user_block_carries_zone_markers() {
    let rows = render_user_block("Run a quick check.", &theme(), "  ", 60);
    // The zone-start sequence leads the first block row; the end and
    // final sequences lead the last block row.
    assert!(crate::osc133::row_markers(&rows[0]).start);
    assert!(crate::osc133::row_markers(&rows[2]).end);
    let first: String = rows[0].iter().map(|s| s.content.as_str()).collect();
    assert!(first.starts_with(crate::osc133::ZONE_START));
    let last: String = rows[2].iter().map(|s| s.content.as_str()).collect();
    assert!(last.starts_with(crate::osc133::ZONE_END_PREFIX));
    // Markers are zero-width: marked rows still measure full width.
    assert_eq!(crate::width::line_width(&rows[0]), 60);
}

#[test]
fn assistant_markers_skip_tool_call_messages() {
    let plain = AssistantMessage {
        blocks: vec![MessageBlock::Text("Done.".to_string())],
        has_tool_calls: false,
        streaming: false,
        error: None,
        aborted: false,
        ..Default::default()
    };
    let rows = render_assistant(
        &plain,
        Detail::Overview,
        &theme(),
        "  ",
        60,
        false,
        &mut crate::markdown::MarkdownBlockCache::default(),
        false,
        None,
    );
    assert!(crate::osc133::row_markers(&rows[0]).start);
    assert!(crate::osc133::row_markers(rows.last().unwrap()).end);

    let with_tools = AssistantMessage {
        blocks: vec![MessageBlock::Text("Working.".to_string())],
        has_tool_calls: true,
        streaming: false,
        error: None,
        aborted: false,
        ..Default::default()
    };
    let rows = render_assistant(
        &with_tools,
        Detail::Overview,
        &theme(),
        "  ",
        60,
        false,
        &mut crate::markdown::MarkdownBlockCache::default(),
        false,
        None,
    );
    assert_eq!(crate::osc133::row_markers(&rows[0]), RowMarkers::default());
}

#[test]
fn code_block_indent_rides_the_render_calls() {
    // `markdown.codeBlockIndent`: the settings string flows through
    // render_assistant / render_user_block into every fenced block.
    let message = AssistantMessage {
        blocks: vec![MessageBlock::Text(
            "intro\n\n```\nfn main() {}\n```".to_string(),
        )],
        has_tool_calls: false,
        streaming: false,
        error: None,
        aborted: false,
        ..Default::default()
    };
    let strip_markers = |row: &str| {
        row.replace(crate::osc133::ZONE_END_PREFIX, "")
            .replace(crate::osc133::ZONE_END, "")
            .trim_end()
            .to_string()
    };
    let rows = render_assistant(
        &message,
        Detail::Overview,
        &theme(),
        "    ",
        60,
        false,
        &mut crate::markdown::MarkdownBlockCache::default(),
        false,
        None,
    );
    let flat: Vec<String> = rows
        .iter()
        .map(|line| line.iter().map(|s| s.content.as_str()).collect::<String>())
        .map(|row| strip_markers(&row))
        .collect();
    assert!(
        flat.iter().any(|row| row == "     fn main() {}"),
        "non-default indent applied: {flat:?}"
    );
    // The default (no setting) stays two spaces.
    let rows = render_assistant(
        &message,
        Detail::Overview,
        &theme(),
        "  ",
        60,
        false,
        &mut crate::markdown::MarkdownBlockCache::default(),
        false,
        None,
    );
    let flat: Vec<String> = rows
        .iter()
        .map(|line| line.iter().map(|s| s.content.as_str()).collect::<String>())
        .map(|row| strip_markers(&row))
        .collect();
    assert!(
        flat.iter().any(|row| row == "   fn main() {}"),
        "default indent: {flat:?}"
    );
}

#[test]
fn ipython_card_done_line() {
    let card = ToolCallCard {
        id: "toolu_1".into(),
        name: "ipython".into(),
        args: serde_json::json!({ "code": "print('visual parity ok')" }),
        started: true,
        result: Some(ToolResultView {
            content: vec![serde_json::json!({ "type": "text", "text": "visual parity ok" })],
            details: serde_json::json!({ "status": "ok", "durationMs": 2, "stdout": "visual parity ok\n" }),
            is_error: false,
        }),
        result_partial: false,
        ..Default::default()
    };
    let rows = render_tool_card(
        &card,
        0,
        Detail::Overview,
        Detail::Overview,
        false,
        &theme(),
        100,
        true,
    );
    let text = rows[0]
        .iter()
        .map(|s| s.content.as_str())
        .collect::<String>();
    assert!(
        text.contains("\u{2713} python \u{00b7} print('visual parity ok') \u{00b7} \u{2191} 1 \u{2193} 1 lines"),
        "got: {text}"
    );
}

#[test]
fn assistant_error_row_and_spacers() {
    let message = AssistantMessage {
        blocks: vec![MessageBlock::Text("Running the checks.".into())],
        has_tool_calls: false,
        streaming: false,
        error: Some("Error: request failed after retries".into()),
        aborted: false,
        ..Default::default()
    };
    let rows = render_assistant(
        &message,
        Detail::Overview,
        &theme(),
        "  ",
        60,
        false,
        &mut crate::markdown::MarkdownBlockCache::default(),
        false,
        None,
    );
    let flat: Vec<String> = rows
        .iter()
        .map(|line| line.iter().map(|s| s.content.as_str()).collect())
        .collect();
    assert!(
        flat[0].starts_with(crate::osc133::ZONE_START),
        "leading spacer carries the OSC-133 start marker: {flat:?}"
    );
    assert!(
        flat.iter().any(|row| row.contains("Error: request failed")),
        "got: {flat:?}"
    );
    let message = AssistantMessage {
        blocks: vec![MessageBlock::Text("body".into())],
        has_tool_calls: true,
        streaming: false,
        error: None,
        aborted: false,
        ..Default::default()
    };
    let rows = render_assistant(
        &message,
        Detail::Overview,
        &theme(),
        "  ",
        60,
        true,
        &mut crate::markdown::MarkdownBlockCache::default(),
        false,
        None,
    );
    assert_eq!(rows.last().unwrap().len(), 0, "trailing spacer");
    let message = AssistantMessage {
        blocks: Vec::new(),
        has_tool_calls: true,
        streaming: false,
        error: None,
        aborted: false,
        ..Default::default()
    };
    let rows = render_assistant(
        &message,
        Detail::Overview,
        &theme(),
        "  ",
        60,
        true,
        &mut crate::markdown::MarkdownBlockCache::default(),
        false,
        None,
    );
    assert!(rows.is_empty(), "got: {rows:?}");
}

/// An error whose text ends with the login-recovery suffix renders as ONE merged inline
/// line, error-colored and identical across detail modes (never the collapsible component).
#[test]
fn login_recovery_error_renders_one_merged_inline_line() {
    let theme = theme();
    let error_style = theme.fg_style(ThemeColor::Error);
    let message = AssistantMessage {
        blocks: Vec::new(),
        has_tool_calls: false,
        streaming: false,
        error: Some("Auth failed. \n\nRun /login to update credentials.".into()),
        aborted: false,
        ..Default::default()
    };
    for detail in [Detail::Overview, Detail::Details, Detail::All] {
        let rows = render_assistant(
            &message,
            detail,
            &theme,
            "  ",
            60,
            false,
            &mut crate::markdown::MarkdownBlockCache::default(),
            false,
            None,
        );
        assert_eq!(
            rows,
            vec![
                vec![Span::raw(crate::osc133::ZONE_START)],
                vec![
                    Span::raw(crate::osc133::ZONE_END_PREFIX),
                    Span::raw(" "),
                    Span::styled(
                        "Auth failed. · Run /login to update credentials.",
                        error_style
                    ),
                    Span::raw(" ".repeat(11)),
                ],
            ]
        );
    }
}

/// The exact daemon authentication-failure wording merges: one inline logical line, and
/// the same single line flows across wrapped rows when narrow.
#[test]
fn login_recovery_merges_the_exact_daemon_error_wording() {
    let theme = theme();
    let error_style = theme.fg_style(ThemeColor::Error);
    let message = AssistantMessage {
        blocks: Vec::new(),
        has_tool_calls: false,
        streaming: false,
        error: Some(
            "Authentication failed for \"prime-inference\". Credentials may have expired or network is unavailable.\n\nRun /login to update credentials."
                .into(),
        ),
        aborted: false,
    ..Default::default()
    };
    let merged = "Authentication failed for \"prime-inference\". Credentials may have expired or network is unavailable. · Run /login to update credentials.";
    let rows = render_assistant(
        &message,
        Detail::Overview,
        &theme,
        "  ",
        140,
        false,
        &mut crate::markdown::MarkdownBlockCache::default(),
        false,
        None,
    );
    assert_eq!(
        rows,
        vec![
            vec![Span::raw(crate::osc133::ZONE_START)],
            vec![
                Span::raw(crate::osc133::ZONE_END_PREFIX),
                Span::raw(" "),
                Span::styled(merged, error_style),
                Span::raw(" ".repeat(3)),
            ],
        ]
    );

    let rows = render_assistant(
        &message,
        Detail::Overview,
        &theme,
        "  ",
        60,
        false,
        &mut crate::markdown::MarkdownBlockCache::default(),
        false,
        None,
    );
    let flat: Vec<String> = rows
        .iter()
        .map(|line| {
            line.iter()
                .map(|span| span.content.as_str())
                .collect::<String>()
                .replace(crate::osc133::ZONE_END_PREFIX, "")
                .replace(crate::osc133::ZONE_START, "")
        })
        .collect();
    assert_eq!(flat.len(), 4, "spacer + 3 wrapped rows: {flat:?}");
    assert_eq!(
        flat[1..],
        vec![
            format!(
                " Authentication failed for \"prime-inference\". Credentials{}",
                " ".repeat(3)
            ),
            " may have expired or network is unavailable. · Run /login to".to_string(),
            format!(" update credentials.{}", " ".repeat(40)),
        ]
    );
}

/// Only an end-of-text suffix with a non-empty, single-line base merges.
#[test]
fn login_recovery_fallthroughs_keep_the_normal_error_rows() {
    let theme = theme();
    let error_style = theme.fg_style(ThemeColor::Error);
    let render = |error: &str, detail: Detail| {
        render_assistant(
            &AssistantMessage {
                blocks: Vec::new(),
                has_tool_calls: false,
                streaming: false,
                error: Some(error.to_string()),
                aborted: false,
                ..Default::default()
            },
            detail,
            &theme,
            "  ",
            60,
            false,
            &mut crate::markdown::MarkdownBlockCache::default(),
            false,
            None,
        )
    };
    assert_eq!(
        render("Auth failed.", Detail::Overview)[1],
        vec![
            Span::raw(crate::osc133::ZONE_END_PREFIX),
            Span::raw(" "),
            Span::styled("Auth failed.", error_style),
            Span::raw(" ".repeat(47)),
        ]
    );
    // Multi-line base: the collapsible path applies to the full error.
    let multi = "Auth failed\nfor provider.\n\nRun /login to update credentials.";
    assert_eq!(
        render(multi, Detail::Overview)[1],
        vec![
            Span::raw(crate::osc133::ZONE_END_PREFIX),
            Span::raw(" "),
            Span::styled("Auth failed ", error_style),
            Span::raw(" ".repeat(47)),
        ]
    );
    let flat: Vec<String> = render(multi, Detail::All)
        .iter()
        .map(|line| {
            line.iter()
                .map(|span| span.content.as_str())
                .collect::<String>()
                .replace(crate::osc133::ZONE_END_PREFIX, "")
                .replace(crate::osc133::ZONE_START, "")
        })
        .collect();
    assert_eq!(
        flat,
        vec![
            String::new(),
            format!(" Auth failed{}", " ".repeat(48)),
            format!(" for provider.{}", " ".repeat(46)),
            // The error's empty line pads to a full-width spaces row —
            // never a truly blank row inside the error body.
            " ".repeat(60),
            format!(" Run /login to update credentials.{}", " ".repeat(26)),
        ]
    );
    let trailing = "Auth failed.\n\nRun /login to update credentials.\nProvider degraded.";
    assert_eq!(
        render(trailing, Detail::Overview)[1],
        vec![
            Span::raw(crate::osc133::ZONE_END_PREFIX),
            Span::raw(" "),
            Span::styled("Auth failed. ", error_style),
            Span::raw(" ".repeat(46)),
        ]
    );
}

/// The aborted message renders its "Operation aborted" row inside the component, in the
/// error color with no "Error: " prefix, behind a spacer.
#[test]
fn aborted_assistant_message_renders_the_red_abort_row() {
    let theme = theme();
    let message = AssistantMessage {
        blocks: vec![MessageBlock::Text("Partial answer.".into())],
        has_tool_calls: true,
        streaming: false,
        error: Some("Operation aborted".into()),
        aborted: true,
        ..Default::default()
    };
    let rows = render_assistant(
        &message,
        Detail::Overview,
        &theme,
        "  ",
        60,
        true,
        &mut crate::markdown::MarkdownBlockCache::default(),
        false,
        None,
    );
    let abort_row_index = rows
        .iter()
        .position(|line| {
            line.iter()
                .any(|span| span.content.contains("Operation aborted"))
        })
        .expect("the aborted row never rendered");
    // The row before is the spacer, and the trailing tool spacer
    // follows even after tool activity.
    assert_eq!(
        rows[abort_row_index - 1].len(),
        0,
        "no spacer before the abort row"
    );
    let error_style = theme.fg_style(ThemeColor::Error);
    let abort_text = rows[abort_row_index]
        .iter()
        .find(|span| span.content.contains("Operation aborted"))
        .expect("the abort span");
    assert_eq!(
        abort_text.style, error_style,
        "the abort row is not error-colored"
    );
    assert!(
        !rows[abort_row_index]
            .iter()
            .any(|span| span.content.contains("Error: ")),
        "unexpected error prefix"
    );
    assert_eq!(rows.last().unwrap().len(), 0, "trailing spacer");
    // A provider-supplied abort reason renders instead of the generic
    // text.
    let message = AssistantMessage {
        blocks: Vec::new(),
        has_tool_calls: false,
        streaming: false,
        error: Some("aborted by the user".into()),
        aborted: true,
        ..Default::default()
    };
    let rows = render_assistant(
        &message,
        Detail::Overview,
        &theme,
        "  ",
        60,
        false,
        &mut crate::markdown::MarkdownBlockCache::default(),
        false,
        None,
    );
    assert!(
        rows.iter().any(|line| {
            line.iter()
                .any(|span| span.content.contains("aborted by the user"))
        }),
        "the custom abort reason never rendered: {rows:?}"
    );
}

#[test]
fn loader_line_shape() {
    let working = WorkingState {
        activity: "Writing",
        message: None,
        download: true,
        tokens: 72,
        elapsed_secs: 1,
    };
    let rows = render_loader(&working, 4, &theme(), 100);
    assert_eq!(rows.len(), 2);
    let text = rows[1]
        .iter()
        .map(|s| s.content.as_str())
        .collect::<String>();
    assert!(text.contains("\u{283c} Writing \u{00b7} 1s \u{00b7} \u{2193} 72 tokens"));
}

/// The gap resets to default fg instead of carrying the label color over the gap.
#[test]
fn loader_gap_between_spinner_and_label_is_unstyled() {
    let working = WorkingState {
        activity: "Writing",
        message: None,
        download: true,
        tokens: 72,
        elapsed_secs: 1,
    };
    let t = theme();
    let accent = t.fg_style(ThemeColor::Accent);
    let muted = t.fg_style(ThemeColor::Muted);
    let rows = render_loader(&working, 0, &t, 100);
    assert_eq!(
        rows[1][..4],
        [
            Span::styled(" ", Style::default()),
            Span::styled(LOADER_FRAMES[0], accent),
            Span::raw(" "),
            Span::styled("Writing \u{00b7} 1s \u{00b7} \u{2193} 72 tokens", muted),
        ]
    );
}

/// The loader shows "<message> <elapsed>" and drops the activity label and token count.
#[test]
fn loader_working_message_replaces_the_activity_label() {
    let working = WorkingState {
        activity: "Executing",
        message: Some("\u{203a} setting up python kernel (one-time, ~30s)\u{2026}".into()),
        download: true,
        tokens: 72,
        elapsed_secs: 3,
    };
    let rows = render_loader(&working, 4, &theme(), 100);
    let text = rows[1]
        .iter()
        .map(|s| s.content.as_str())
        .collect::<String>();
    assert!(
        text.contains("\u{283c} \u{203a} setting up python kernel (one-time, ~30s)\u{2026} 3s"),
        "got: {text}"
    );
    assert!(!text.contains("Executing"));
    assert!(!text.contains("72 tokens"));
}

/// "3s" below a minute, then "1m 05s", "1h 02m 03s", "1d 02h 03m 04s".
#[test]
fn elapsed_label_formats_like_ts() {
    assert_eq!(format_working_elapsed(3), "3s");
    assert_eq!(format_working_elapsed(65), "1m 05s");
    assert_eq!(format_working_elapsed(3723), "1h 02m 03s");
    assert_eq!(format_working_elapsed(93784), "1d 02h 03m 04s");
}

/// The live abort row carries the client's retry count and elapsed suffix (the wire row
/// never does).
#[test]
fn live_abort_text_matches_ts() {
    assert_eq!(live_abort_text(0, None), "Operation aborted");
    assert_eq!(live_abort_text(0, Some(3)), "Operation aborted \u{00b7} 3s");
    assert_eq!(
        live_abort_text(1, Some(2)),
        "Aborted after 1 retry attempt \u{00b7} 2s"
    );
    assert_eq!(
        live_abort_text(2, Some(65)),
        "Aborted after 2 retry attempts \u{00b7} 1m 05s"
    );
}

/// The `` ```mermaid `` fence is only Unicode-rendered in assistant text
/// blocks. These tests pin the mode + streaming + width contract and the
/// thinking / unsupported fallback.
mod mermaid_rendering {
    use super::*;
    use crate::chat::assistant_row_count_with_style;
    use crate::chat::render_assistant_with_style;
    use crate::markdown::{MarkdownStyle, MermaidMode};

    const FLOW: &str = "```mermaid\nflowchart TB\nA[\"alpha\"] --> B[\"beta\"]\n```";
    const STATE: &str = "```mermaid\nstateDiagram-v2\n[*] --> entry\nentry --> done\n```";
    const SEQUENCE: &str = "```mermaid\nsequenceDiagram\nA->>B: ping\n```";

    fn text_block(src: &str) -> AssistantMessage {
        AssistantMessage {
            blocks: vec![MessageBlock::Text(src.to_string())],
            has_tool_calls: false,
            streaming: false,
            error: None,
            aborted: false,
            ..Default::default()
        }
    }

    fn style(mode: MermaidMode) -> MarkdownStyle {
        let mut md = MarkdownStyle::from_theme(&theme());
        md.mermaid_mode = mode;
        md
    }

    fn render(message: &AssistantMessage, mode: MermaidMode, width: usize) -> Vec<Vec<Span>> {
        let mut md = style(mode);
        md.message_streaming = message.streaming;
        render_assistant_with_style(
            message,
            Detail::Overview,
            &theme(),
            &md,
            width,
            false,
            &mut crate::markdown::MarkdownBlockCache::default(),
            false,
            None,
        )
    }

    fn row_text(rows: &[Vec<Span>]) -> String {
        rows.iter()
            .map(|row| row.iter().map(|s| s.content.as_str()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// `flowchart` renders as a Unicode box diagram: the painted rows
    /// carry the declaration labels, never the raw `A["alpha"] --> B`
    /// source line.
    #[test]
    fn flowchart_renders_as_a_box_diagram() {
        let msg = text_block(FLOW);
        let rows = render(&msg, MermaidMode::Streaming, 60);
        let text = row_text(&rows);
        assert!(text.contains("alpha"), "{text}");
        assert!(text.contains("beta"), "{text}");
        assert!(
            !text.contains("A[\"alpha\"] --> B"),
            "raw source leaked:\n{text}"
        );
    }

    /// `stateDiagram-v2` renders the same way (same parser + block
    /// renderer): the state ids appear, the source does not.
    #[test]
    fn state_diagram_renders_as_a_box_diagram() {
        let msg = text_block(STATE);
        let rows = render(&msg, MermaidMode::Streaming, 60);
        let text = row_text(&rows);
        assert!(text.contains("entry"), "{text}");
        assert!(text.contains("done"), "{text}");
        assert!(
            !text.contains("entry --> done"),
            "raw source leaked:\n{text}"
        );
    }

    /// `off`: every fence stays a raw code block.
    #[test]
    fn off_keeps_the_raw_code_block() {
        let msg = text_block(FLOW);
        let rows = render(&msg, MermaidMode::Off, 60);
        let text = row_text(&rows);
        assert!(text.contains("flowchart TB"), "{text}");
        assert!(text.contains("A[\"alpha\"] --> B[\"beta\"]"), "{text}");
    }

    /// `final`: raw while streaming, Unicode diagram once the message
    /// settles. The row count follows the paint in both phases.
    #[test]
    fn final_waits_for_the_message_to_settle() {
        let mut msg = text_block(FLOW);
        msg.streaming = true;
        let streaming_rows = render(&msg, MermaidMode::Final, 60);
        let streaming_text = row_text(&streaming_rows);
        assert!(streaming_text.contains("flowchart TB"), "{streaming_text}");

        msg.streaming = false;
        let settled_rows = render(&msg, MermaidMode::Final, 60);
        let settled_text = row_text(&settled_rows);
        assert!(!settled_text.contains("flowchart TB"), "{settled_text}");
        assert!(settled_text.contains("alpha"), "{settled_text}");

        // Row count mirrors render on both sides of the transition.
        let cache = crate::markdown::MarkdownBlockCache::default();
        let mut streaming_md = style(MermaidMode::Final);
        streaming_md.message_streaming = true;
        let streaming_count = assistant_row_count_with_style(
            &{
                let mut m = msg.clone();
                m.streaming = true;
                m
            },
            Detail::Overview,
            &theme(),
            &streaming_md,
            60,
            false,
            &cache,
            false,
            None,
        );
        assert_eq!(streaming_count, streaming_rows.len());
        let settled_count = assistant_row_count_with_style(
            &msg,
            Detail::Overview,
            &theme(),
            &style(MermaidMode::Final),
            60,
            false,
            &cache,
            false,
            None,
        );
        assert_eq!(settled_count, settled_rows.len());
    }

    /// `streaming`: a complete fence renders as a diagram even while
    /// the message is still streaming.
    #[test]
    fn streaming_renders_the_diagram_mid_stream() {
        let mut msg = text_block(FLOW);
        msg.streaming = true;
        let rows = render(&msg, MermaidMode::Streaming, 60);
        let text = row_text(&rows);
        assert!(text.contains("alpha"), "{text}");
        assert!(!text.contains("flowchart TB"), "{text}");
    }

    /// Exact-width fit on the chat mermaid seam: `max_line_width ==
    /// width` renders the diagram; one column narrower falls back so
    /// the box borders never wrap into gibberish.
    #[test]
    fn exact_width_boundary_draws_the_last_fitting_column() {
        let src = "flowchart TB\nA[\"alpha\"] --> B[\"beta\"]\n";
        let probe = crate::factory_view::mermaid::chat_mermaid_lines(&theme(), src, 200)
            .expect("diagram parses + fits at width 200");
        let diagram_width = probe
            .iter()
            .map(|line| crate::width::line_width(line))
            .max()
            .unwrap_or(0);
        assert!(diagram_width > 0);
        assert!(
            crate::factory_view::mermaid::chat_mermaid_lines(&theme(), src, diagram_width)
                .is_some(),
            "exact fit must render"
        );
        assert!(
            crate::factory_view::mermaid::chat_mermaid_lines(
                &theme(),
                src,
                diagram_width.saturating_sub(1)
            )
            .is_none(),
            "one column narrower must fall back"
        );
    }

    /// An unsupported diagram type keeps the raw code block in chat
    /// (the factory view's `[mermaid ... not rendered]` placeholder is
    /// a Factory-only affordance).
    #[test]
    fn unsupported_sequence_diagram_falls_back_to_raw_code() {
        let msg = text_block(SEQUENCE);
        let rows = render(&msg, MermaidMode::Streaming, 60);
        let text = row_text(&rows);
        assert!(text.contains("sequenceDiagram"), "{text}");
        assert!(!text.contains("not rendered"), "{text}");
    }

    /// A mermaid fence inside a thinking block stays a (dim) raw code
    /// block: thinking never opts into mermaid rendering.
    #[test]
    fn thinking_block_keeps_the_raw_code_block() {
        let msg = AssistantMessage {
            blocks: vec![MessageBlock::Thinking(FLOW.to_string())],
            has_tool_calls: false,
            streaming: false,
            error: None,
            aborted: false,
            ..Default::default()
        };
        let rows = render_assistant_with_style(
            &msg,
            Detail::Details,
            &theme(),
            &style(MermaidMode::Streaming),
            60,
            false,
            &mut crate::markdown::MarkdownBlockCache::default(),
            false,
            None,
        );
        let text = row_text(&rows);
        assert!(text.contains("flowchart TB"), "{text}");
        assert!(
            !text.contains("┌"),
            "diagram box leaked into thinking:\n{text}"
        );
    }
}

/// A live `/settings` toggle updates `view.mermaid_mode` and the next
/// frame re-paints: the chat flips from the raw code block to the
/// Unicode diagram without the view being rebuilt. The test drives the
/// flip the way the settings handler does (`view.mermaid_mode = mode`)
/// and re-renders the same assistant message through the public render
/// seam, so it exercises the same observable path.
#[test]
fn live_mermaid_mode_flip_repaints_the_chat_diagram() {
    use crate::markdown::{MarkdownBlockCache, MarkdownStyle, MermaidMode};
    use crate::view::AgentView;

    let mut view = AgentView::new(theme());
    // The startup default is `streaming` (ClientSettings fallback).
    assert_eq!(view.mermaid_mode, MermaidMode::Streaming);

    let message = AssistantMessage {
        blocks: vec![MessageBlock::Text(
            "```mermaid\nflowchart TB\nA[\"alpha\"] --> B[\"beta\"]\n```".to_string(),
        )],
        has_tool_calls: false,
        streaming: false,
        error: None,
        aborted: false,
        ..Default::default()
    };
    let render = |view: &AgentView, cache: &mut MarkdownBlockCache| -> String {
        let mut md = MarkdownStyle::from_theme(&view.theme);
        md.mermaid_mode = view.mermaid_mode;
        md.message_streaming = message.streaming;
        let rows = render_assistant_with_style(
            &message,
            Detail::Overview,
            &view.theme,
            &md,
            60,
            false,
            cache,
            false,
            None,
        );
        rows.iter()
            .map(|row| row.iter().map(|s| s.content.as_str()).collect::<String>())
            .collect::<Vec<_>>()
            .join(
                "
",
            )
    };

    let mut cache = MarkdownBlockCache::default();
    let diagram_text = render(&view, &mut cache);
    assert!(diagram_text.contains("alpha"), "{diagram_text}");
    assert!(!diagram_text.contains("flowchart TB"), "{diagram_text}");

    // The settings handler sets `view.mermaid_mode` and marks the view
    // dirty: the next render picks up the new mode.
    view.mermaid_mode = MermaidMode::Off;
    let raw_text = render(&view, &mut MarkdownBlockCache::default());
    assert!(raw_text.contains("flowchart TB"), "{raw_text}");
    assert!(
        !raw_text.contains("┌"),
        "diagram box should be gone:
{raw_text}"
    );
}

/// `MermaidMode::from_wire_name` maps the three persisted wire values
/// and folds everything else to the `streaming` default.
#[test]
fn mermaid_mode_wire_names_round_trip() {
    use crate::markdown::MermaidMode;
    assert_eq!(MermaidMode::from_wire_name("off"), MermaidMode::Off);
    assert_eq!(MermaidMode::from_wire_name("final"), MermaidMode::Final);
    assert_eq!(
        MermaidMode::from_wire_name("streaming"),
        MermaidMode::Streaming
    );
    assert_eq!(MermaidMode::from_wire_name(""), MermaidMode::Streaming);
    assert_eq!(
        MermaidMode::from_wire_name("unknown"),
        MermaidMode::Streaming
    );
}

// ---- Standalone Markdown image blocks (assistant text only) ----

fn tiny_png_bytes(width: u32, height: u32) -> Vec<u8> {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]);
    bytes.extend_from_slice(&[0, 0, 0, 13]);
    bytes.extend_from_slice(b"IHDR");
    bytes.extend_from_slice(&width.to_be_bytes());
    bytes.extend_from_slice(&height.to_be_bytes());
    bytes.extend_from_slice(&[8, 2, 0, 0, 0, 0, 0, 0, 0]);
    bytes
}

fn write_tiny_png(path: &std::path::Path, width: u32, height: u32) {
    std::fs::write(path, tiny_png_bytes(width, height)).expect("png");
}

fn assistant_text(text: &str) -> AssistantMessage {
    AssistantMessage {
        blocks: vec![MessageBlock::Text(text.to_string())],
        has_tool_calls: false,
        streaming: false,
        error: None,
        aborted: false,
        ..Default::default()
    }
}

fn render_with_cwd(
    message: &AssistantMessage,
    cwd: &std::path::Path,
    width: usize,
    show_images: bool,
) -> (Vec<Line>, usize) {
    render_with_protocol(
        message,
        cwd,
        width,
        show_images,
        crate::terminal_image::ImageProtocol::None,
        (10, 20),
    )
}

fn render_with_protocol(
    message: &AssistantMessage,
    cwd: &std::path::Path,
    width: usize,
    show_images: bool,
    image_protocol: crate::terminal_image::ImageProtocol,
    image_cell_px: (u16, u16),
) -> (Vec<Line>, usize) {
    render_with_protocol_cap(
        message,
        cwd,
        width,
        show_images,
        image_protocol,
        image_cell_px,
        20,
    )
}

fn render_with_protocol_cap(
    message: &AssistantMessage,
    cwd: &std::path::Path,
    width: usize,
    show_images: bool,
    image_protocol: crate::terminal_image::ImageProtocol,
    image_cell_px: (u16, u16),
    image_max_rows: u16,
) -> (Vec<Line>, usize) {
    let mut md = crate::markdown::MarkdownStyle::from_theme(&theme());
    md.code_block_indent = "  ".to_string();
    md.link_base_url = url::Url::from_directory_path(cwd).ok();
    md.show_images = show_images;
    md.image_protocol = Some(image_protocol);
    md.image_cell_px = image_cell_px;
    md.image_max_rows = image_max_rows;
    md.enable_image_blocks = true;
    let mut cache = crate::markdown::MarkdownBlockCache::default();
    let rows = crate::chat::render_assistant_with_style(
        message,
        Detail::Details,
        &theme(),
        &md,
        width,
        false,
        &mut cache,
        false,
        None,
    );
    let count = assistant_row_count(
        message,
        Detail::Details,
        &theme(),
        "  ",
        width,
        false,
        show_images,
        image_protocol,
        image_cell_px,
        image_max_rows,
        url::Url::from_directory_path(cwd).ok().as_ref(),
        &cache,
        false,
        None,
    );
    (rows, count)
}

#[test]
fn standalone_markdown_image_renders_metadata_row_and_matches_geometry() {
    crate::markdown::image_block::clear_cache_for_tests();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("loss.png");
    write_tiny_png(&path, 128, 64);
    let message = assistant_text(&format!(
        "See the plot below.\n\n![Loss curve]({})",
        path.display()
    ));
    let (rows, count) = render_with_cwd(&message, dir.path(), 80, true);
    assert_eq!(rows.len(), count, "paint/count row-parity");
    let text: Vec<String> = rows
        .iter()
        .map(|row| row.iter().map(|s| s.content.as_str()).collect())
        .collect();
    assert!(
        text.iter()
            .any(|r| r.contains("[image/png \u{b7} 128\u{d7}64]")),
        "metadata row missing in {text:?}"
    );
}

#[test]
fn relative_path_and_file_url_resolve_against_the_view_cwd() {
    crate::markdown::image_block::clear_cache_for_tests();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("plot.png");
    write_tiny_png(&path, 32, 24);

    let relative = assistant_text("![plot](plot.png)");
    let (rows, count) = render_with_cwd(&relative, dir.path(), 80, true);
    assert_eq!(rows.len(), count);
    let text: String = rows
        .iter()
        .flat_map(|row| row.iter().map(|s| s.content.as_str()))
        .collect();
    assert!(
        text.contains("[image/png \u{b7} 32\u{d7}24]"),
        "relative: {text}"
    );

    let file_url = assistant_text(&format!("![plot](file://{})", path.display()));
    let (rows, count) = render_with_cwd(&file_url, dir.path(), 80, true);
    assert_eq!(rows.len(), count);
    let text: String = rows
        .iter()
        .flat_map(|row| row.iter().map(|s| s.content.as_str()))
        .collect();
    assert!(
        text.contains("[image/png \u{b7} 32\u{d7}24]"),
        "file://: {text}"
    );
}

#[test]
fn show_images_off_falls_back_to_image_placeholder() {
    crate::markdown::image_block::clear_cache_for_tests();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("loss.png");
    write_tiny_png(&path, 128, 64);
    let message = assistant_text(&format!("![Loss curve]({})", path.display()));
    let (rows, count) = render_with_cwd(&message, dir.path(), 80, false);
    assert_eq!(rows.len(), count);
    let text: String = rows
        .iter()
        .flat_map(|row| row.iter().map(|s| s.content.as_str()))
        .collect();
    assert!(
        text.contains("[Image: Loss curve (loss.png)]"),
        "fallback: {text}"
    );
}

#[test]
fn missing_non_image_and_remote_targets_fall_back_without_metadata_row() {
    crate::markdown::image_block::clear_cache_for_tests();
    let dir = tempfile::tempdir().unwrap();
    let text_path = dir.path().join("notes.png");
    std::fs::write(&text_path, b"not actually an image").unwrap();

    for case in [
        format!(
            "![missing]({})",
            dir.path().join("does_not_exist.png").display()
        ),
        format!("![text]({})", text_path.display()),
        "![remote](https://example.com/x.png)".to_string(),
    ] {
        let msg = assistant_text(&case);
        let (rows, count) = render_with_cwd(&msg, dir.path(), 80, true);
        assert_eq!(rows.len(), count, "row-count parity for {case}");
        let text: String = rows
            .iter()
            .flat_map(|row| row.iter().map(|s| s.content.as_str()))
            .collect();
        assert!(
            !text.contains("\u{d7}"),
            "no WxH metadata in fallback: {case} -> {text}"
        );
    }
}

#[test]
fn thinking_blocks_and_user_messages_never_render_image_placeholders() {
    crate::markdown::image_block::clear_cache_for_tests();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("loss.png");
    write_tiny_png(&path, 64, 32);

    let thinking = AssistantMessage {
        blocks: vec![MessageBlock::Thinking(format!(
            "![Loss curve]({})",
            path.display()
        ))],
        has_tool_calls: false,
        streaming: false,
        error: None,
        aborted: false,
        ..Default::default()
    };
    let (rows, count) = render_with_cwd(&thinking, dir.path(), 80, true);
    assert_eq!(rows.len(), count);
    let text: String = rows
        .iter()
        .flat_map(|row| row.iter().map(|s| s.content.as_str()))
        .collect();
    assert!(
        !text.contains("[image/png"),
        "thinking placeholder leaked: {text}"
    );
    assert!(
        text.contains("Loss curve"),
        "thinking still shows alt text: {text}"
    );

    let user_text = format!("![Loss curve]({})", path.display());
    let mut user_md = crate::markdown::MarkdownStyle::from_theme(&theme());
    user_md.link_base_url = url::Url::from_directory_path(dir.path()).ok();
    user_md.show_images = true;
    // No `enable_image_blocks = true` on user path: the user block
    // helper never sets it.
    let user_rows = crate::chat::render_user_block(&user_text, &theme(), "  ", 80);
    let utext: String = user_rows
        .iter()
        .flat_map(|row| row.iter().map(|s| s.content.as_str()))
        .collect();
    assert!(
        !utext.contains("[image/png"),
        "user placeholder leaked: {utext}"
    );
}

#[test]
fn image_cache_refreshes_when_the_file_is_overwritten_in_place() {
    crate::markdown::image_block::clear_cache_for_tests();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("loss.png");
    write_tiny_png(&path, 100, 50);
    let message = assistant_text(&format!("![plot]({})", path.display()));
    let (rows, _) = render_with_cwd(&message, dir.path(), 80, true);
    let text: String = rows
        .iter()
        .flat_map(|row| row.iter().map(|s| s.content.as_str()))
        .collect();
    assert!(text.contains("100\u{d7}50"), "initial dims: {text}");

    write_tiny_png(&path, 300, 200);
    // Bump mtime into the future so the (len, mtime) cache key strictly
    // advances on filesystems with second-granular timestamps — no sleep.
    std::fs::File::options()
        .write(true)
        .open(&path)
        .and_then(|f| {
            f.set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(5))
        })
        .expect("set_modified");
    let (rows, _) = render_with_cwd(&message, dir.path(), 80, true);
    let text: String = rows
        .iter()
        .flat_map(|row| row.iter().map(|s| s.content.as_str()))
        .collect();
    assert!(text.contains("300\u{d7}200"), "refreshed dims: {text}");
}

#[test]
fn fullscreen_image_fallback_still_renders_the_same_metadata_row() {
    // The port is already fallback-only for the image surface, so the
    // metadata row renders identically whether the guard is active.
    crate::markdown::image_block::clear_cache_for_tests();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("loss.png");
    write_tiny_png(&path, 48, 24);
    let message = assistant_text(&format!("![plot]({})", path.display()));
    let (rows, count) = render_with_cwd(&message, dir.path(), 80, true);
    assert_eq!(rows.len(), count);
    let active_rows = crate::image_component::with_fullscreen_image_fallback(|| {
        render_with_cwd(&message, dir.path(), 80, true).0
    });
    assert_eq!(rows, active_rows);
}

#[test]
fn pixel_mode_reserves_blank_rows_plus_caption_and_matches_row_count() {
    crate::markdown::image_block::clear_cache_for_tests();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("plot.png");
    write_tiny_png(&path, 1280, 720);
    let message = assistant_text(&format!("![Loss curve]({})", path.display()));
    let (rows, count) = render_with_protocol(
        &message,
        dir.path(),
        80,
        true,
        crate::terminal_image::ImageProtocol::Kitty,
        (10, 20),
    );
    assert_eq!(
        rows.len(),
        count,
        "render rows match counted rows in pixel mode"
    );
    // Expect at least a few blank image rows + one caption row + the
    // standard trailing block separator.
    let has_marker = rows.iter().any(|row| {
        row.iter().any(|span| {
            span.content
                .contains(crate::terminal_image::PLACEMENT_MARKER_PREFIX)
        })
    });
    assert!(has_marker, "pixel mode emits a placement marker");
    let text: String = rows
        .iter()
        .flat_map(|row| row.iter().map(|s| s.content.as_str()))
        .collect();
    assert!(
        text.contains("Loss curve"),
        "caption carries the alt text: {text}"
    );
    assert!(
        text.contains("1280\u{d7}720"),
        "caption carries dims: {text}"
    );
}

#[test]
fn pixel_mode_falls_back_when_the_fullscreen_guard_is_active() {
    crate::markdown::image_block::clear_cache_for_tests();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("plot.png");
    write_tiny_png(&path, 640, 480);
    let message = assistant_text(&format!("![plot]({})", path.display()));
    let plain = crate::image_component::with_fullscreen_image_fallback(|| {
        render_with_protocol(
            &message,
            dir.path(),
            80,
            true,
            crate::terminal_image::ImageProtocol::Kitty,
            (10, 20),
        )
    });
    let (rows, count) = plain;
    assert_eq!(rows.len(), count);
    for row in &rows {
        for span in row {
            assert!(
                !span
                    .content
                    .contains(crate::terminal_image::PLACEMENT_MARKER_PREFIX),
                "guarded render never emits a pixel marker"
            );
        }
    }
}

#[test]
fn pixel_mode_falls_back_on_unsupported_mime_for_the_active_protocol() {
    crate::markdown::image_block::clear_cache_for_tests();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("photo.jpg");
    // A minimal JPEG header the sniffer recognises as `image/jpeg`.
    let mut bytes = vec![0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10];
    bytes.extend(*b"JFIF\0");
    bytes.extend(vec![0u8; 64]);
    std::fs::write(&path, &bytes).unwrap();
    let message = assistant_text(&format!("![shot]({})", path.display()));
    let (rows, _) = render_with_protocol(
        &message,
        dir.path(),
        80,
        true,
        crate::terminal_image::ImageProtocol::Kitty,
        (10, 20),
    );
    for row in &rows {
        for span in row {
            assert!(
                !span
                    .content
                    .contains(crate::terminal_image::PLACEMENT_MARKER_PREFIX),
                "JPEG on Kitty falls back; no marker emitted"
            );
        }
    }
}
