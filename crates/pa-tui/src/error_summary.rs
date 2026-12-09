use crate::theme::{Theme, ThemeColor};
use crate::width::{str_width, wrap_line};
use crate::{Line, Span};

#[must_use]
pub fn normalize_error_details(text: &str) -> String {
    let stripped = strip_ansi(text);
    let unified = stripped.replace("\r\n", "\n").replace('\r', "\n");
    unified.trim_end().to_string()
}

#[must_use]
pub fn strip_ansi(text: &str) -> String {
    crate::ansi::strip_ansi(text)
}

#[must_use]
pub fn should_collapse_error_details(text: &str) -> bool {
    normalize_error_details(text).contains('\n')
}

const LOGIN_RECOVERY_MESSAGE: &str = "Run /login to update credentials.";

#[must_use]
pub fn format_inline_login_recovery_message(text: &str) -> Option<String> {
    let normalized = normalize_error_details(text);
    let base = normalized
        .strip_suffix(&format!("\n\n{LOGIN_RECOVERY_MESSAGE}"))?
        .trim_end();
    if base.is_empty() || should_collapse_error_details(base) {
        return None;
    }
    Some(format!("{base} · {LOGIN_RECOVERY_MESSAGE}"))
}

fn starts_stack_context(line: &str) -> bool {
    line.starts_with("Traceback ")
        || (line.starts_with("File ") && line.contains(", line "))
        || (line.starts_with("Cell In[") && line.contains(", line "))
        || line.starts_with("---->")
}

fn is_stack_context_line(raw: &str) -> bool {
    starts_stack_context(raw.trim_start()) || raw.starts_with(' ') || raw.starts_with('\t')
}

#[must_use]
pub fn summarize_error_details(text: &str) -> String {
    let normalized = normalize_error_details(text);
    let lines: Vec<&str> = normalized
        .split('\n')
        .filter(|line| !line.trim().is_empty())
        .collect();
    if lines.is_empty() {
        return "Error".to_string();
    }
    if lines.len() > 1 && starts_stack_context(lines[0].trim()) {
        for line in lines.iter().rev() {
            if !is_stack_context_line(line) {
                return line.trim().to_string();
            }
        }
        return "Error".to_string();
    }
    lines[0].trim().to_string()
}

fn display_content(text: &str, summary: Option<&str>, expanded: bool) -> Option<String> {
    let text = normalize_error_details(text);
    if text.is_empty() {
        return None;
    }
    let collapsed = should_collapse_error_details(&text);
    let content = if collapsed && !expanded {
        let summary = match summary {
            Some(summary) => normalize_error_details(summary),
            None => summarize_error_details(&text),
        };
        format!("{summary} ")
    } else {
        text
    };
    Some(content)
}

pub(crate) fn collapsible_error_row_count(
    text: &str,
    summary: Option<&str>,
    expanded: bool,
    width: usize,
) -> usize {
    let Some(content) = display_content(text, summary, expanded) else {
        return 0;
    };
    content
        .split('\n')
        .map(|raw| {
            let spans = if raw.is_empty() {
                Vec::new()
            } else {
                vec![Span::raw(raw)]
            };
            crate::width::wrapped_line_count(&spans, width.saturating_sub(1).max(1))
        })
        .sum()
}

#[must_use]
pub fn render_collapsible_error(
    text: &str,
    summary: Option<&str>,
    expanded: bool,
    color: ThemeColor,
    theme: &Theme,
    width: usize,
) -> Vec<Line> {
    let Some(content) = display_content(text, summary, expanded) else {
        return Vec::new();
    };
    let style = theme.fg_style(color);
    let content_width = width.saturating_sub(1).max(1);
    let mut out: Vec<Line> = Vec::new();
    for raw in content.split('\n') {
        let styled: Line = if raw.is_empty() {
            Vec::new()
        } else {
            vec![Span::styled(raw.to_string(), style)]
        };
        for mut line in wrap_line(&styled, content_width) {
            let mut row: Line = vec![Span::raw(" ")];
            row.append(&mut line);
            let used: usize = row.iter().map(|s| str_width(&s.content)).sum();
            if used < width {
                row.push(Span::raw(" ".repeat(width - used)));
            }
            out.push(row);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_and_summarize() {
        let text = "Traceback (most recent call last):\n  File \"x.py\", line 1\nValueError: boom";
        assert_eq!(summarize_error_details(text), "ValueError: boom");
        assert!(should_collapse_error_details(text));
        assert!(!should_collapse_error_details("single line"));
        assert_eq!(normalize_error_details("a\r\nb\u{1b}[31m"), "a\nb");
        assert_eq!(
            strip_ansi("\u{1b}]8;;http://x\u{1b}\\link\u{1b}]8;;\u{1b}\\"),
            "link"
        );
    }

    #[test]
    fn inline_login_recovery_merges_suffix_terminated_errors() {
        assert_eq!(
            format_inline_login_recovery_message(
                "Authentication failed for \"prime-inference\". Credentials may have expired or network is unavailable.\n\nRun /login to update credentials."
            )
            .as_deref(),
            Some(
                "Authentication failed for \"prime-inference\". Credentials may have expired or network is unavailable. · Run /login to update credentials."
            )
        );
        assert_eq!(
            format_inline_login_recovery_message(
                "Auth failed. \r\n\r\nRun /login to update credentials.\u{1b}[0m"
            )
            .as_deref(),
            Some("Auth failed. · Run /login to update credentials.")
        );
    }

    #[test]
    fn inline_login_recovery_keeps_the_normal_error_paths() {
        assert_eq!(
            format_inline_login_recovery_message("Authentication failed for \"prime-inference\"."),
            None
        );
        assert_eq!(
            format_inline_login_recovery_message(
                "Auth failed.\n\nRun /login to update credentials.\nProvider degraded."
            ),
            None
        );
        assert_eq!(
            format_inline_login_recovery_message("Run /login to update credentials."),
            None
        );
        assert_eq!(
            format_inline_login_recovery_message("\n\nRun /login to update credentials."),
            None
        );
        assert_eq!(
            format_inline_login_recovery_message(
                "Auth failed\nfor provider.\n\nRun /login to update credentials."
            ),
            None
        );
    }
}
