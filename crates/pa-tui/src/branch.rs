use crate::{Line, Span};

pub(crate) const BRANCH_GUTTER: &str = "\u{2570}\u{2500} ";

pub(crate) const BRANCH_CONTINUATION: &str = "   ";

pub(crate) const BRANCH_INDENT: &str = "    ";

pub(crate) fn branch_content_width(width: usize) -> usize {
    width.saturating_sub(4).max(1)
}

pub(crate) fn branch_rows(lines: Vec<Line>, theme: &crate::theme::Theme) -> Vec<Line> {
    let dim = theme.fg_style(crate::theme::ThemeColor::Dim);
    let mut first_content = true;
    lines
        .into_iter()
        .map(|mut line| {
            let use_gutter =
                first_content && line.iter().any(|span| !span.content.trim().is_empty());
            if use_gutter {
                first_content = false;
            }
            let mut row: Line = vec![Span::raw(" ")];
            if use_gutter {
                row.push(Span::styled(BRANCH_GUTTER.to_string(), dim));
            } else {
                row.push(Span::raw(BRANCH_CONTINUATION.to_string()));
            }
            row.append(&mut line);
            row
        })
        .collect()
}

pub(crate) fn split_line_on_newlines(line: &Line) -> Vec<Line> {
    let mut rows: Vec<Line> = Vec::new();
    let mut current: Line = Vec::new();
    for span in line {
        let mut pieces = span.content.as_str().split('\n');
        let first = pieces.next().unwrap_or_default();
        current.push(Span::styled(first.to_string(), span.style));
        for piece in pieces {
            rows.push(std::mem::take(&mut current));
            current.push(Span::styled(piece.to_string(), span.style));
        }
    }
    rows.push(current);
    rows
}

pub(crate) fn branch_block(line: &Line, theme: &crate::theme::Theme, width: usize) -> Vec<Line> {
    let flat: String = line.iter().map(|span| span.content.as_str()).collect();
    if flat.trim().is_empty() {
        return Vec::new();
    }
    let content_width = branch_content_width(width);
    let mut wrapped: Vec<Line> = Vec::new();
    for source in split_line_on_newlines(line) {
        wrapped.extend(crate::width::wrap_line(&source, content_width));
    }
    branch_rows(wrapped, theme)
        .into_iter()
        .map(|row| crate::width::truncate_line(&row, width, ""))
        .collect()
}

pub(crate) fn branch_block_count(text: &str, width: usize) -> usize {
    if text.trim().is_empty() {
        return 0;
    }
    crate::width::wrapped_text_count(text, branch_content_width(width))
}

pub(crate) fn branch_markdown(
    text: &str,
    style: &crate::markdown::MarkdownStyle,
    theme: &crate::theme::Theme,
    width: usize,
) -> Vec<Line> {
    branch_rows(
        crate::markdown::render_markdown(text, branch_content_width(width), style),
        theme,
    )
    .into_iter()
    .map(|row| crate::width::truncate_line(&row, width, ""))
    .collect()
}

pub(crate) fn branch_markdown_count(
    text: &str,
    style: &crate::markdown::MarkdownStyle,
    width: usize,
) -> usize {
    crate::markdown::markdown_row_count(text, branch_content_width(width), style)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::{ColorMode, Theme};

    fn theme() -> Theme {
        Theme::builtin("prime", ColorMode::TrueColor)
    }

    fn flat(rows: &[Line]) -> Vec<String> {
        rows.iter()
            .map(|row| row.iter().map(|span| span.content.as_str()).collect())
            .collect()
    }

    #[test]
    fn block_hangs_first_row_on_the_gutter() {
        let line = vec![Span::raw("one two three four five six seven")];
        let rows = branch_block(&line, &theme(), 24);
        assert_eq!(
            flat(&rows),
            vec![" \u{2570}\u{2500} one two three four", "    five six seven"]
        );
    }

    #[test]
    fn block_splits_newlines_and_keeps_span_styles() {
        let line = vec![
            Span::styled(
                "Created".to_string(),
                theme().fg_style(crate::theme::ThemeColor::Success),
            ),
            Span::raw(" local memory `x`\nsecond line"),
        ];
        let rows = branch_block(&line, &theme(), 40);
        assert_eq!(flat(&rows).len(), 2);
        assert_eq!(rows[0][2].content, "Created");
        assert_eq!(
            rows[0][2].style,
            theme().fg_style(crate::theme::ThemeColor::Success)
        );
        assert_eq!(flat(&rows)[1].trim_start(), "second line");
    }

    #[test]
    fn gutter_hangs_off_the_first_nonblank_row() {
        let line = vec![Span::raw("\nthe session story")];
        let rows = branch_block(&line, &theme(), 40);
        let flat = flat(&rows);
        assert_eq!(
            flat[0], "    ",
            "the blank row carries the continuation: {flat:?}"
        );
        assert_eq!(flat[1], " \u{2570}\u{2500} the session story");
    }

    #[test]
    fn empty_block_renders_nothing() {
        assert!(branch_block(&vec![Span::raw("   ")], &theme(), 40).is_empty());
        assert!(branch_block(&Vec::new(), &theme(), 40).is_empty());
        assert_eq!(branch_block_count("  ", 40), 0);
    }

    #[test]
    fn count_matches_the_painted_rows() {
        let theme = theme();
        for text in [
            "",
            "one",
            "a\nb\nc",
            "word ".repeat(40).as_str(),
            "\n",
            "  \n  x",
        ] {
            for width in 0..40usize {
                let line = vec![Span::raw(text)];
                assert_eq!(
                    branch_block(&line, &theme, width).len(),
                    branch_block_count(text, width),
                    "text={text:?} width={width}"
                );
            }
        }
    }

    #[test]
    fn markdown_block_counts_and_clips() {
        let theme = theme();
        let style = crate::markdown::MarkdownStyle::from_theme(&theme);
        for text in [
            "",
            "  \n\n",
            "one",
            "## Heading\nbody",
            "| a | b |\n|---|---|\n| wide | 界 |",
            "```rust\nfn main() {}\n```",
            "word ".repeat(40).as_str(),
        ] {
            for width in 0..40usize {
                let rows = branch_markdown(text, &style, &theme, width);
                assert_eq!(
                    rows.len(),
                    branch_markdown_count(text, &style, width),
                    "text={text:?} width={width}"
                );
                for row in &rows {
                    let used: usize = row
                        .iter()
                        .map(|span| crate::width::str_width(&span.content))
                        .sum();
                    assert!(
                        used <= width,
                        "text={text:?} width={width} row is {used} wide"
                    );
                }
            }
        }
    }
}
