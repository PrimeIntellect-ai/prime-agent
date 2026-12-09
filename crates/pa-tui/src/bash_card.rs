use crate::chat::LOADER_FRAMES;
use crate::error_summary::strip_ansi;
use crate::theme::{Theme, ThemeColor};
use crate::width::wrap_text;
use crate::{Line, Span};

const PREVIEW_LINES: usize = 20;

#[derive(Debug, Clone, PartialEq)]
pub struct BashExecutionCard {
    pub id: String,
    pub command: String,
    pub excluded: bool,
    pub output: String,
    pub running: bool,
    pub exit_code: Option<i64>,
    pub cancelled: bool,
    pub error_message: Option<String>,
    pub truncated: bool,
    pub full_output_path: Option<String>,
    pub suppress_leading_space: bool,
}

impl BashExecutionCard {
    #[must_use]
    pub fn new_running(id: &str, command: &str, excluded: bool) -> Self {
        Self {
            id: id.to_string(),
            command: command.to_string(),
            excluded,
            output: String::new(),
            running: true,
            exit_code: None,
            cancelled: false,
            error_message: None,
            truncated: false,
            full_output_path: None,
            suppress_leading_space: false,
        }
    }

    #[must_use]
    pub fn settled(command: &str, excluded: bool) -> Self {
        let mut card = Self::new_running("", command, excluded);
        card.running = false;
        card
    }

    pub fn append_output(&mut self, chunk: &str) {
        let clean = strip_ansi(chunk).replace("\r\n", "\n").replace('\r', "\n");
        self.output.push_str(&clean);
        let keep_from = self.output.floor_char_boundary(
            self.output
                .len()
                .saturating_sub(crate::bash_bang::TAIL_MAX_BYTES + 1),
        );
        self.output.drain(..keep_from);
    }

    pub fn set_complete(
        &mut self,
        exit_code: Option<i64>,
        cancelled: bool,
        truncated: bool,
        full_output_path: Option<String>,
    ) {
        self.running = false;
        self.exit_code = exit_code;
        self.cancelled = cancelled;
        self.truncated = truncated;
        self.full_output_path = full_output_path;
    }

    pub fn set_failed(&mut self, message: &str) {
        self.running = false;
        self.error_message = Some(message.to_string());
    }

    #[must_use]
    pub fn failed(&self) -> bool {
        self.error_message.is_some() || self.exit_code.is_some_and(|code| code != 0)
    }
}

#[must_use]
pub fn render_bash_execution(
    card: &BashExecutionCard,
    frame: usize,
    expanded: bool,
    cancel_hint: &str,
    theme: &Theme,
    width: usize,
) -> Vec<Line> {
    let key_style = if card.excluded {
        theme.fg_style(ThemeColor::Dim)
    } else {
        theme.fg_style(ThemeColor::BashMode)
    };
    let command_style = if card.running && card.output.is_empty() {
        key_style
    } else {
        theme.fg_style(ThemeColor::BashMode)
    };
    let muted = theme.fg_style(ThemeColor::Muted);
    let border =
        |width: usize| -> Line { vec![Span::styled("\u{2500}".repeat(width.max(1)), key_style)] };
    let content_width = width.saturating_sub(2).max(1);
    let mut rows: Vec<Line> = Vec::new();
    rows.push(border(width));
    for wrapped in wrap_text(&format!("$ {}", card.command), content_width) {
        let mut row: Line = vec![Span::raw(" ".to_string())];
        row.extend(
            wrapped
                .into_iter()
                .map(|span| Span::styled(span.content, command_style)),
        );
        rows.push(row);
    }
    let (context, context_truncated) = crate::bash_bang::truncate_tail(&card.output);
    let logical: Vec<&str> = if context.is_empty() {
        Vec::new()
    } else {
        context.split('\n').collect()
    };
    let shown: Vec<&str> = if expanded {
        logical.clone()
    } else if logical.len() > PREVIEW_LINES {
        logical[logical.len() - PREVIEW_LINES..].to_vec()
    } else {
        logical.clone()
    };
    let mut visual: Vec<Line> = Vec::new();
    for line in &shown {
        if line.is_empty() {
            visual.push(Vec::new());
            continue;
        }
        for wrapped in wrap_text(line, content_width) {
            let mut row: Line = vec![Span::raw(" ".to_string())];
            row.extend(
                wrapped
                    .into_iter()
                    .map(|span| Span::styled(span.content, muted)),
            );
            visual.push(row);
        }
    }
    if !visual.is_empty() {
        visual.insert(0, Vec::new());
        if !expanded && visual.len() > PREVIEW_LINES {
            visual = visual.split_off(visual.len() - PREVIEW_LINES);
        }
        rows.extend(visual);
    }
    if card.running {
        rows.push(Vec::new());
        let spinner = LOADER_FRAMES[frame % LOADER_FRAMES.len()];
        rows.push(vec![
            Span::raw(" ".to_string()),
            Span::styled(spinner.to_string(), muted),
            Span::raw(" ".to_string()),
            Span::styled(format!("Running... ({cancel_hint} to cancel)"), muted),
        ]);
    } else {
        let mut parts: Vec<(String, ratatui::style::Style)> = Vec::new();
        if !expanded {
            let hidden = logical.len().saturating_sub(PREVIEW_LINES);
            if hidden > 0 {
                parts.push((format!("... {hidden} more lines"), muted));
            }
        }
        if card.cancelled {
            parts.push((
                "(cancelled)".to_string(),
                theme.fg_style(ThemeColor::Warning),
            ));
        } else if card.failed() {
            let text = match &card.error_message {
                Some(message) => format!("(failed: {message})"),
                None => format!("(exit {})", card.exit_code.unwrap_or_default()),
            };
            parts.push((text, theme.fg_style(ThemeColor::Error)));
        }
        if (card.truncated || context_truncated) && card.full_output_path.is_some() {
            parts.push((
                format!(
                    "Output truncated. Full output: {}",
                    card.full_output_path.as_deref().unwrap_or_default()
                ),
                theme.fg_style(ThemeColor::Warning),
            ));
        }
        if !parts.is_empty() {
            rows.push(Vec::new());
            for (text, style) in parts {
                rows.push(vec![Span::raw(" ".to_string()), Span::styled(text, style)]);
            }
        }
    }
    rows.push(border(width));
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::{ColorMode, Theme};

    fn theme() -> Theme {
        Theme::builtin("prime", ColorMode::TrueColor)
    }

    fn text_of(line: &Line) -> String {
        line.iter().map(|span| span.content.as_str()).collect()
    }

    #[test]
    fn chunks_merge_into_the_open_line() {
        let mut card = BashExecutionCard::new_running("u-1", "echo x", false);
        card.append_output("hel");
        card.append_output("lo\nwor");
        card.append_output("ld\r\n!");
        assert_eq!(card.output, "hello\nworld\n!");
    }

    #[test]
    fn collapsed_preview_keeps_the_last_twenty_visual_lines() {
        let mut card = BashExecutionCard::new_running("u-1", "seq", false);
        for line in 1..=40 {
            card.append_output(&format!("line-{line}\n"));
        }
        card.set_complete(Some(0), false, false, None);
        let rows = render_bash_execution(&card, 0, false, "esc", &theme(), 80);
        let flat: Vec<String> = rows.iter().map(text_of).collect();
        assert_eq!(
            flat.first().map(String::as_str),
            Some("\u{2500}".repeat(80).as_str())
        );
        assert!(flat.contains(&" $ seq".to_string()), "header: {flat:?}");
        assert!(flat.contains(&" line-40".to_string()), "tail: {flat:?}");
        assert!(
            !flat.iter().any(|row| row.contains("line-20")),
            "the older half is hidden: {flat:?}"
        );
        assert!(
            flat.iter().any(|row| row.contains("more lines")),
            "the hidden count names the cut: {flat:?}"
        );
        assert_eq!(
            flat.last().map(String::as_str),
            Some("\u{2500}".repeat(80).as_str())
        );
    }

    #[test]
    fn settled_status_markers_match_the_ts_shape() {
        let mut card = BashExecutionCard::new_running("u-1", "false", false);
        card.set_complete(Some(1), false, false, None);
        let rows = render_bash_execution(&card, 0, false, "esc", &theme(), 80);
        let flat: Vec<String> = rows.iter().map(text_of).collect();
        assert!(flat.contains(&" (exit 1)".to_string()), "{flat:?}");
        assert!(
            !flat.iter().any(|row| row.contains("Output truncated")),
            "no path, no notice: {flat:?}"
        );

        let mut card = BashExecutionCard::new_running("u-1", "sleep", false);
        card.set_complete(None, true, false, None);
        let rows = render_bash_execution(&card, 0, false, "esc", &theme(), 80);
        let flat: Vec<String> = rows.iter().map(text_of).collect();
        assert!(flat.contains(&" (cancelled)".to_string()), "{flat:?}");

        let mut card = BashExecutionCard::new_running("u-1", "big", false);
        card.set_failed("spawn failed");
        let rows = render_bash_execution(&card, 0, false, "esc", &theme(), 80);
        let flat: Vec<String> = rows.iter().map(text_of).collect();
        assert!(
            flat.contains(&" (failed: spawn failed)".to_string()),
            "{flat:?}"
        );
    }

    #[test]
    fn excluded_runs_render_dim_and_the_loader_names_the_cancel_key() {
        let card = BashExecutionCard::new_running("u-1", "secret", true);
        let rows = render_bash_execution(&card, 3, false, "esc", &theme(), 80);
        let flat: Vec<String> = rows.iter().map(text_of).collect();
        assert!(flat.contains(&" $ secret".to_string()), "{flat:?}");
        assert!(
            flat.iter()
                .any(|row| row.contains("Running... (esc to cancel)")),
            "loader: {flat:?}"
        );
        let dim = theme().fg_style(ThemeColor::Dim);
        assert!(rows[0][0].style == dim, "the border is dim for !!");
    }

    #[test]
    fn expanded_card_shows_everything() {
        let mut card = BashExecutionCard::new_running("u-1", "seq", false);
        for line in 1..=30 {
            card.append_output(&format!("line-{line}\n"));
        }
        card.set_complete(Some(0), false, false, None);
        let rows = render_bash_execution(&card, 0, true, "esc", &theme(), 80);
        let flat: Vec<String> = rows.iter().map(text_of).collect();
        assert!(flat.contains(&" line-1".to_string()), "{flat:?}");
        assert!(
            !flat.iter().any(|row| row.contains("more lines")),
            "expanded hides nothing: {flat:?}"
        );
    }

    #[test]
    fn long_streams_retain_a_budget_suffix_and_render_unchanged() {
        let mut card = BashExecutionCard::settled("big", false);
        card.set_complete(Some(0), false, false, Some("/tmp/spill.txt".to_string()));
        let mut full = String::new();
        let phases: [Vec<String>; 3] = [
            (0..6000).map(|n| format!("é line {n}\n")).collect(),
            std::iter::repeat_n("日本".repeat(1000), 20).collect(),
            vec!["\nlast".to_string()],
        ];
        for phase in phases {
            for chunk in phase {
                full.push_str(&chunk);
                card.append_output(&chunk);
                assert!(
                    card.output.len() <= crate::bash_bang::TAIL_MAX_BYTES + 4,
                    "the card keeps only the budget suffix: {}",
                    card.output.len()
                );
            }
            for expanded in [false, true] {
                let reference = BashExecutionCard {
                    output: full.clone(),
                    ..card.clone()
                };
                assert_eq!(
                    render_bash_execution(&card, 0, expanded, "esc", &theme(), 120),
                    render_bash_execution(&reference, 0, expanded, "esc", &theme(), 120),
                    "the trimmed suffix renders the same rows (expanded={expanded})"
                );
            }
        }
    }
}
