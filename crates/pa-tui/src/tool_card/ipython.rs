//! The `ipython` tool-call card: a fixed collapsed summary line (marker,
//! language, preview, line counts, duration, error name), per-file edit
//! summaries (with diff rows when edit diffs expand), plus in expanded
//! mode the full cell source and output. The top line never changes with
//! expansion, so toggling detail never shifts the layout.

mod diffs;
mod output;

use diffs::render_diffs;
use output::render_output;
use serde_json::Value;

use super::ipython_details::{
    format_duration, is_agent_message_receipt, is_edit_confirmation, is_end_turn_cell,
    read_background_shell, transcript_reads_summary, BackgroundShell, BashCommands, IpythonDetails,
    IpythonError,
};
use super::layout::RowOutput;
use super::{highlight, ToolCallCard};
use crate::chat::{ChatEntry, Detail};
use crate::code_preview::{
    parse_ipython_bash_cell, preview_bash_command, preview_ipython_code, python_statement_lines,
    CodePreviewLanguage,
};
use crate::error_summary::{normalize_error_details, summarize_error_details};
use crate::theme::{Theme, ThemeColor};
use crate::width::{str_width, truncate_line, wrap_line};
use crate::{Line, Span};

/// The output continuation indent (TS `OUTPUT_INDENT`).
const OUTPUT_INDENT: &str = "   ";

/// The card status (TS `statusKind`).
enum CardStatus {
    Queued,
    Running,
    Done,
    Error,
    Aborted,
}

impl CardStatus {
    fn of(card: &ToolCallCard, details: &IpythonDetails<'_>) -> CardStatus {
        // An interrupted cell never renders as a success: a settled
        // straggler's kept partial can still carry a background shell
        // whose exit code reads Done, and the aborted stamp is the
        // truth the exit code never saw.
        if card.aborted {
            return CardStatus::Aborted;
        }
        let result = card.result.as_ref();
        let is_error = result.is_some_and(|r| r.is_error);
        if !card.result_partial {
            if let Some(background) =
                result.and_then(|r| read_background_shell(cell_code(card), &r.details))
            {
                return match background.exit_code {
                    Some(0) => CardStatus::Done,
                    Some(_) => CardStatus::Error,
                    None => CardStatus::Running,
                };
            }
        }
        let status = details.status;
        if is_error || status == Some("error") {
            return CardStatus::Error;
        }
        if status == Some("aborted") {
            return CardStatus::Aborted;
        }
        let has_result = result.is_some_and(|r| {
            details.stdout.is_some()
                || details.stderr.is_some()
                || details.result.is_some()
                || details.error.is_some()
                || !details.diffs.is_empty()
                || !details.sent_agent_messages.is_empty()
                || !r.content.is_empty()
        });
        if !card.result_partial && (status.is_some() || card.started || has_result) {
            return CardStatus::Done;
        }
        if card.result_partial || card.started {
            CardStatus::Running
        } else {
            CardStatus::Queued
        }
    }
}

/// Whether the cell's final result carries a still-running background
/// shell: the summary line keeps animating — the card's rows must not
/// cache.
pub(crate) fn background_shell_running(card: &ToolCallCard) -> bool {
    if card.result_partial {
        return false;
    }
    card.result
        .as_ref()
        .and_then(|result| read_background_shell(cell_code(card), &result.details))
        .is_some_and(|background| background.exit_code.is_none())
}

fn cell_code(card: &ToolCallCard) -> &str {
    card.args
        .get("code")
        .and_then(Value::as_str)
        .unwrap_or_default()
}

/// Whether the card is a bare `rlm.end_turn()` cell: turn bookkeeping that
/// renders no rows (and so takes no spacing) unless it failed.
pub(crate) fn renders_nothing(card: &ToolCallCard) -> bool {
    let code = cell_code(card).trim_end();
    if !is_end_turn_cell(code) {
        return false;
    }
    let details = card.result.as_ref().map_or_else(
        || IpythonDetails::parse(&Value::Null),
        |result| IpythonDetails::parse(&result.details),
    );
    is_hidden_end_turn(card, code, &details)
}

fn is_hidden_end_turn(card: &ToolCallCard, code: &str, details: &IpythonDetails<'_>) -> bool {
    // A failed or aborted end_turn keeps its card: the error is the news.
    is_end_turn_cell(code)
        && !matches!(
            CardStatus::of(card, details),
            CardStatus::Error | CardStatus::Aborted
        )
}

/// Render the fixed summary line, then expanded code and output before edit
/// summaries. Collapsed cards show edit summaries without code or output.
/// Edit diff rows show when `edit_diffs` is set (the
/// conversation level's, or a click on the card's diff summary). A bare
/// `rlm.end_turn()` cell renders no rows.
#[must_use]
#[allow(
    clippy::too_many_arguments,
    reason = "the card render inputs plus its own edit-diff toggle"
)]
pub fn render(
    card: &ToolCallCard,
    frame: usize,
    detail: Detail,
    level: Detail,
    edit_diffs: bool,
    theme: &Theme,
    width: usize,
    show_images: bool,
) -> Vec<Line> {
    let mut lines = RowOutput::paint();
    layout(
        card,
        frame,
        detail,
        level,
        edit_diffs,
        theme,
        width,
        show_images,
        &mut lines,
    );
    lines.into_lines()
}

#[allow(
    clippy::too_many_arguments,
    reason = "the card render inputs plus its own edit-diff toggle"
)]
pub(super) fn count(
    card: &ToolCallCard,
    frame: usize,
    detail: Detail,
    level: Detail,
    edit_diffs: bool,
    theme: &Theme,
    width: usize,
    show_images: bool,
) -> usize {
    let mut lines = RowOutput::count();
    layout(
        card,
        frame,
        detail,
        level,
        edit_diffs,
        theme,
        width,
        show_images,
        &mut lines,
    );
    lines.len()
}

/// The card's rows that hold its edit summaries and diff rows (the click
/// target that toggles the diff rows); empty when the cell edited nothing.
#[allow(
    clippy::too_many_arguments,
    reason = "the card render inputs plus its own edit-diff toggle"
)]
pub(crate) fn edit_diff_rows(
    card: &ToolCallCard,
    frame: usize,
    detail: Detail,
    level: Detail,
    edit_diffs: bool,
    theme: &Theme,
    width: usize,
    show_images: bool,
) -> std::ops::Range<usize> {
    layout(
        card,
        frame,
        detail,
        level,
        edit_diffs,
        theme,
        width,
        show_images,
        &mut RowOutput::count(),
    )
}

// The paint/count sink rides beside the render inputs so all traversals
// share this single layout, which returns the edit-diff rows' range.
#[allow(clippy::too_many_arguments)]
fn layout(
    card: &ToolCallCard,
    frame: usize,
    detail: Detail,
    level: Detail,
    edit_diffs: bool,
    theme: &Theme,
    width: usize,
    show_images: bool,
    lines: &mut RowOutput,
) -> std::ops::Range<usize> {
    let code = cell_code(card).trim_end();
    let details = card.result.as_ref().map_or_else(
        || IpythonDetails::parse(&Value::Null),
        |result| IpythonDetails::parse(&result.details),
    );
    if is_hidden_end_turn(card, code, &details) {
        return 0..0;
    }
    let background = card
        .result
        .as_ref()
        .and_then(|result| read_background_shell(code, &result.details));

    lines.push(|| {
        collapsed_line(
            card,
            &details,
            background.as_ref(),
            frame,
            theme,
            width,
            code,
        )
    });
    let body_start = lines.len();
    // Edit summaries and transcript reads show even when the cell is
    // collapsed; code and output open up only when expanded. Sent agent
    // messages render no receipt rows: messaging stays out of the terminal.
    let expanded = detail.tool_output_expanded();
    let has_code = expanded && render_code(lines, code, theme, width);
    if expanded {
        render_output(card, &details, lines, has_code, show_images, theme, width);
    }
    let has_body = lines.len() > body_start;
    let diff_rows = render_diffs(lines, details.diffs, has_body, edit_diffs, theme, width);
    render_inbox_messages(lines, &details, level, theme, width);
    render_transcript_reads(lines, &details, expanded, theme, width);
    if !expanded {
        return diff_rows;
    }
    // Image blocks render below the card when shown (TS adds these rows
    // for every tool shell).
    lines.images(card.result.as_ref(), show_images, theme);
    diff_rows
}

/// The fixed marker + summary line (TS `collapsedLine`).
fn collapsed_line(
    card: &ToolCallCard,
    details: &IpythonDetails<'_>,
    background: Option<&BackgroundShell>,
    frame: usize,
    theme: &Theme,
    width: usize,
    code: &str,
) -> Line {
    let muted = theme.fg_style(ThemeColor::Muted);
    let dim = theme.fg_style(ThemeColor::Dim);
    let error = theme.fg_style(ThemeColor::Error);
    let warning = theme.fg_style(ThemeColor::Warning);
    let success = theme.fg_style(ThemeColor::Success);
    let bash_mode = theme.fg_style(ThemeColor::BashMode);

    let dominant = dominant_bash(details, code);
    let preview = preview_ipython_code(code);
    let is_bash_cell = parse_ipython_bash_cell(code).is_some();
    let language_label = if dominant.is_some() {
        "bash".to_string()
    } else {
        match (is_bash_cell, &preview.language) {
            (true, CodePreviewLanguage::Python) => "bash \u{00b7} python".to_string(),
            (true | false, CodePreviewLanguage::Bash) => "bash".to_string(),
            (false, CodePreviewLanguage::Python) => "python".to_string(),
        }
    };

    let marker: Line = match CardStatus::of(card, details) {
        CardStatus::Error => vec![Span::styled("\u{2717}".to_string(), error)],
        CardStatus::Aborted => vec![Span::styled("\u{2717}".to_string(), warning)],
        CardStatus::Done => vec![Span::styled("\u{2713}".to_string(), success)],
        CardStatus::Running => vec![Span::styled(
            super::working_icon(frame).to_string(),
            bash_mode,
        )],
        CardStatus::Queued => vec![Span::styled("\u{25c7}".to_string(), muted)],
    };

    let mut parts: Vec<Line> = Vec::new();
    let mut preview_index: Option<usize> = None;
    let mut marker = marker;
    marker.push(Span::raw(" "));
    marker.push(Span::styled(language_label, muted));
    parts.push(marker);
    if let Some(bash) = dominant {
        let preview = preview_bash_command(bash.first);
        if !preview.text.is_empty() {
            preview_index = Some(parts.len());
            parts.push(vec![Span::styled(preview.text, dim)]);
        }
        if bash.count > 1 {
            parts.push(vec![Span::styled(format!("+{} more", bash.count - 1), dim)]);
        }
    } else if !preview.text.is_empty() {
        preview_index = Some(parts.len());
        parts.push(vec![Span::styled(preview.text, dim)]);
    } else if !card.started {
        parts.push(vec![Span::styled("waiting for code".to_string(), dim)]);
    }
    if let Some(counts) = line_counts(card, details, code) {
        parts.push(vec![Span::styled(counts, dim)]);
    }
    let mut live_timer = false;
    if let Some(duration) = details.duration_ms {
        let label = if background.is_some() {
            format!("cell {}", format_duration(duration))
        } else {
            format_duration(duration)
        };
        parts.push(vec![Span::styled(label, dim)]);
    } else if let Some(started) = card
        .started_at
        .filter(|_| card.ended_at.is_none() || card.aborted)
    {
        let elapsed = card.ended_at.unwrap_or_else(std::time::Instant::now) - started;
        parts.push(vec![Span::styled(
            format_duration(elapsed.as_millis() as f64),
            dim,
        )]);
        live_timer = card.ended_at.is_none();
    }
    if !card.result_partial {
        let error_name = details
            .error
            .as_ref()
            .map(|e| e.ename.to_string())
            .or_else(|| details.error_ename.map(str::to_string));
        if let Some(ename) = error_name {
            parts.push(vec![Span::styled(ename, error)]);
        }
    }
    if let Some(exit_code) = background.and_then(|shell| shell.exit_code) {
        if exit_code != 0 {
            parts.push(vec![Span::styled(format!("exit {exit_code}"), error)]);
        }
    }

    // The live timer is only useful on screen, but the summary clips
    // from the right and the duration slot clips first: while the cell
    // runs, the code preview gives the ticking duration room by
    // shortening (or, if it cannot fit at all, dropping) itself. The
    // settled card keeps its established layout — `durationMs` lands
    // in the same slot, clipped exactly as before.
    if live_timer {
        let separator_width = str_width(" \u{00b7} ");
        let used = parts
            .iter()
            .map(|p| crate::width::line_width(p))
            .sum::<usize>()
            + separator_width * parts.len().saturating_sub(1)
            + 1;
        if used > width {
            let excess = used - width;
            match preview_index {
                Some(index) if crate::width::line_width(&parts[index]) > excess => {
                    let part = &mut parts[index];
                    let target = crate::width::line_width(part) - excess;
                    if let Some(span) = part.first_mut() {
                        span.content = crate::width::truncate_to_width(&span.content, target, "");
                    }
                }
                Some(index) => {
                    parts.remove(index);
                }
                None => {}
            }
        }
    }

    let mut row: Line = vec![Span::raw(" ")];
    for (index, part) in parts.iter().enumerate() {
        if index > 0 {
            row.push(Span::styled(" \u{00b7} ".to_string(), dim));
        }
        row.extend(part.iter().cloned());
    }
    truncate_line(&row, width, "")
}

/// A cell renders as bash when its executed `bash()` lines are at least
/// `1/BASH_DOMINANCE_DIVISOR` of the cell's non-blank lines. 2 means the bash
/// lines are at least as many as the remaining Python lines (B >= P - B):
/// literal commands also appear in the cell source, so P - B estimates
/// the non-bash Python.
const BASH_DOMINANCE_DIVISOR: usize = 2;

fn input_line_count(code: &str) -> usize {
    let body = parse_ipython_bash_cell(code).map_or_else(|| code.to_string(), |cell| cell.body);
    body.lines().filter(|line| !line.trim().is_empty()).count()
}

fn dominant_bash<'a, 'b>(
    details: &'a IpythonDetails<'b>,
    code: &str,
) -> Option<&'a BashCommands<'b>> {
    details
        .bash_commands
        .as_ref()
        .filter(|bash| bash.lines * BASH_DOMINANCE_DIVISOR >= input_line_count(code))
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct BashCellStats {
    pub(crate) bash_lines: usize,
    pub(crate) cell_lines: usize,
    pub(crate) count: usize,
}

/// The bash stats of a settled ipython card that renders as bash.
pub(crate) fn bash_dominated_stats(card: &ToolCallCard) -> Option<BashCellStats> {
    let code = cell_code(card).trim_end();
    let details = IpythonDetails::parse(&card.result.as_ref()?.details);
    let bash = dominant_bash(&details, code)?;
    Some(BashCellStats {
        bash_lines: bash.lines,
        cell_lines: input_line_count(code),
        count: bash.count,
    })
}

/// `\u{2191}in \u{2193}out lines` (TS `lineCounts`): non-empty input
/// lines; output from the structured fields (edits show the diff, so
/// count zero).
fn line_counts(card: &ToolCallCard, details: &IpythonDetails<'_>, code: &str) -> Option<String> {
    let input = input_line_count(code);
    let has_diffs = !details.diffs.is_empty();

    let result = if is_agent_message_receipt(details.result, details.sent_agent_messages) {
        None
    } else {
        details.result
    };
    let structured = [
        details.stdout,
        details.stderr,
        result,
        details.background_output,
    ]
    .into_iter()
    .flatten()
    .filter(|text| !text.trim().is_empty())
    .collect::<Vec<_>>()
    .join("\n");
    let blocks_text = text_from_blocks(card);
    let fallback =
        if is_agent_message_receipt(Some(blocks_text.as_str()), details.sent_agent_messages) {
            String::new()
        } else {
            blocks_text
        };
    let output_text = if structured.trim().is_empty() {
        fallback
    } else {
        structured
    };
    let output = if has_diffs || output_text.trim().is_empty() {
        0
    } else {
        output_text.trim().lines().count()
    };

    let mut segments: Vec<String> = Vec::new();
    if input > 0 {
        segments.push(format!("\u{2191} {input}"));
    }
    if output > 0 {
        segments.push(format!("\u{2193} {output}"));
    }
    if segments.is_empty() {
        None
    } else {
        Some(format!("{} lines", segments.join(" ")))
    }
}

/// The text of the result's text blocks (TS `textFromBlocks`).
fn text_from_blocks(card: &ToolCallCard) -> String {
    card.result
        .as_ref()
        .map(|result| {
            result
                .content
                .iter()
                .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
                .map(|block| {
                    block
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                })
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

/// `True` when the line is a magic `!command` line (TS `MAGIC_LINE_PATTERN`).
fn is_magic_line(statement: &str) -> bool {
    statement.trim_start().starts_with('!')
}

/// The expanded source rows (TS `renderCode`): the first line guttered
/// `\u{2570}\u{2500}`, continuation lines indented; bash cells and magic
/// lines render in bashMode, python lines syntax highlighted.
fn render_code(lines: &mut RowOutput, code: &str, theme: &Theme, width: usize) -> bool {
    if code.is_empty() {
        add_wrapped(
            lines,
            &vec![Span::styled(
                "\u{2570}\u{2500} ".to_string(),
                theme.fg_style(ThemeColor::Dim),
            )],
            &vec![Span::styled(
                "waiting for code".to_string(),
                theme.fg_style(ThemeColor::Muted),
            )],
            width,
        );
        return false;
    }
    let is_bash_cell = parse_ipython_bash_cell(code).is_some();
    let raw_lines: Vec<&str> = code.split('\n').collect();
    let highlighted = if is_bash_cell {
        Vec::new()
    } else {
        highlight::highlight_python(code, &highlight::SyntaxPalette::from_theme(theme))
    };
    let statements = python_statement_lines(code);
    for (index, raw_line) in raw_lines.iter().enumerate() {
        let prefix: Line = if index == 0 {
            vec![Span::styled(
                "\u{2570}\u{2500} ".to_string(),
                theme.fg_style(ThemeColor::Dim),
            )]
        } else {
            vec![Span::raw(OUTPUT_INDENT)]
        };
        let statement = statements.get(index).cloned().unwrap_or_default();
        let magic = is_magic_line(&statement) || parse_ipython_bash_cell(&statement).is_some();
        let body: Line = if is_bash_cell || magic {
            vec![Span::styled(
                (*raw_line).to_string(),
                theme.fg_style(ThemeColor::BashMode),
            )]
        } else {
            highlighted.get(index).cloned().unwrap_or_else(|| {
                vec![Span::styled(
                    (*raw_line).to_string(),
                    theme.fg_style(ThemeColor::MdCodeBlock),
                )]
            })
        };
        let body = if body.is_empty() {
            vec![Span::raw(" ")]
        } else {
            body
        };
        add_wrapped(lines, &prefix, &body, width);
    }
    true
}

/// The messages the cell's `rlm.inbox.read` calls returned, each through the
/// transcript row renderer of the notice it replaced. The transcript hides
/// mail rows in Collapsed mode; an explicit read shows what the model read,
/// and its bodies follow the conversation level.
fn render_inbox_messages(
    lines: &mut RowOutput,
    details: &IpythonDetails<'_>,
    level: Detail,
    theme: &Theme,
    width: usize,
) {
    use crate::custom_message::{geometry, injected_prompt, render};
    let leading = level.tool_output_expanded();
    // The raw `inboxMessages` array is decoded here, on the paint-side path only — a card's
    // count or collapsed pass that walks the rest of the details pays no decode.
    let decoded: Vec<ChatEntry> = details
        .inbox_messages
        .iter()
        .flat_map(super::ipython_details::inbox_message_entries)
        .collect();
    for entry in &decoded {
        match entry {
            ChatEntry::AgentMessage(row) => lines.rows(
                || geometry::agent_message_row_count(row, level, theme, width, leading),
                || render::render_agent_message(row, level, theme, width, leading),
            ),
            ChatEntry::InboxNotice(row) => lines.rows(
                || geometry::inbox_notice_row_count(row, level, theme, width, leading),
                || render::render_inbox_notice(row, level, theme, width, leading),
            ),
            ChatEntry::ShellCompletion(row) => lines.rows(
                || geometry::shell_completion_row_count(row, level, width, leading),
                || render::render_shell_completion(row, level, theme, width, leading),
            ),
            ChatEntry::InjectedPrompt(row) => lines.rows(
                || injected_prompt::count_injected_prompt(row, level, theme, width, leading),
                || injected_prompt::render_injected_prompt(row, level, theme, width, leading),
            ),
            ChatEntry::CustomPanel(row) => lines.rows(
                || geometry::custom_panel_row_count(row, theme, width),
                || render::render_custom_panel(row, theme, width),
            ),
            _ => {}
        }
    }
}

/// One summary row for the cell's `rlm.session.messages` reads; the expanded
/// view sets it off from the code.
fn render_transcript_reads(
    lines: &mut RowOutput,
    details: &IpythonDetails<'_>,
    expanded: bool,
    theme: &Theme,
    width: usize,
) {
    if let Some(summary) = transcript_reads_summary(&details.transcript_reads) {
        if expanded {
            lines.blank();
        }
        lines.push(|| {
            let row: Line = vec![
                Span::raw(" "),
                Span::styled(
                    "\u{2261} transcript".to_string(),
                    theme.fg_style(ThemeColor::Muted),
                ),
                Span::styled(" \u{b7} ".to_string(), theme.fg_style(ThemeColor::Dim)),
                Span::styled(summary, theme.fg_style(ThemeColor::Dim)),
            ];
            truncate_line(&row, width, "\u{2026}")
        });
    }
}

/// One indented card row (TS `addWrapped`): the first wrapped row carries
/// `prefix`, continuation rows the matching indent; each row truncates
/// to the width.
fn add_wrapped(lines: &mut RowOutput, prefix: &Line, body: &Line, width: usize) {
    let prefix_width: usize = prefix.iter().map(|s| str_width(&s.content)).sum();
    let available = width.saturating_sub(1 + prefix_width).max(1);
    if lines.is_counting() {
        lines.add_count(crate::width::wrapped_line_count(body, available).max(1));
        return;
    }
    let wrapped = wrap_line(body, available);
    let mut rows: Vec<Line> = Vec::new();
    if wrapped.is_empty() {
        rows.push(Vec::new());
    } else {
        rows.extend(wrapped);
    }
    for (index, mut row) in rows.into_iter().enumerate() {
        let mut line: Line = vec![Span::raw(" ")];
        if index == 0 {
            line.extend(prefix.iter().cloned());
        } else {
            line.push(Span::raw(" ".repeat(prefix_width)));
        }
        line.append(&mut row);
        lines.push(|| truncate_line(&line, width, ""));
    }
}

#[cfg(test)]
mod tests;
