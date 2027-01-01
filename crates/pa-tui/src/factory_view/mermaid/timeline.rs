//! `timeline` — `title`, optional `section`, and `period : event` rows.
//! One `period` can carry several `: event` values, each drawn as its
//! own row sharing the period column. Sections become indented headers.

use super::label::decode_label;
use crate::theme::{Theme, ThemeColor};
use crate::{Line, Span};

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Timeline {
    title: Option<String>,
    rows: Vec<Row>,
}

#[derive(Debug, Clone, PartialEq)]
enum Row {
    Section(String),
    Event { period: String, events: Vec<String> },
}

pub(super) fn parse(text: &str) -> Option<Timeline> {
    let mut title = None;
    let mut rows: Vec<Row> = Vec::new();
    let mut past_header = false;
    for line in text.lines().map(str::trim) {
        if !past_header {
            if line.starts_with("timeline") {
                past_header = true;
            }
            continue;
        }
        if line.is_empty() || line.starts_with("%%") {
            continue;
        }
        if let Some(rest) = line.strip_prefix("title ") {
            title = Some(decode_label(rest.trim()));
            continue;
        }
        if let Some(rest) = line.strip_prefix("section ") {
            rows.push(Row::Section(decode_label(rest.trim())));
            continue;
        }
        let mut parts = line.split(':').map(str::trim);
        let period = parts.next()?.to_string();
        let events: Vec<String> = parts
            .filter(|chunk| !chunk.is_empty())
            .map(decode_label)
            .collect();
        if period.is_empty() || events.is_empty() {
            continue;
        }
        rows.push(Row::Event {
            period: decode_label(&period),
            events,
        });
    }
    let has_event = rows.iter().any(|row| matches!(row, Row::Event { .. }));
    (has_event).then_some(Timeline { title, rows })
}

pub(super) fn render(theme: &Theme, timeline: &Timeline) -> Vec<Line> {
    let period_width = timeline
        .rows
        .iter()
        .filter_map(|row| match row {
            Row::Event { period, .. } => Some(crate::width::str_width(period)),
            Row::Section(_) => None,
        })
        .max()
        .unwrap_or(0);
    let mut lines = Vec::new();
    if let Some(title) = &timeline.title {
        lines.push(vec![
            Span::raw("  "),
            theme.fg_span(ThemeColor::Accent, title.clone()),
        ]);
        lines.push(Vec::new());
    }
    let mut first = true;
    for row in &timeline.rows {
        match row {
            Row::Section(name) => {
                if !first {
                    lines.push(vec![
                        Span::raw("  "),
                        theme.fg_span(ThemeColor::BorderMuted, " ".repeat(period_width + 2) + "│"),
                    ]);
                }
                lines.push(vec![
                    Span::raw("  "),
                    theme.fg_span(ThemeColor::Muted, pad_right("", period_width)),
                    Span::raw("  "),
                    theme.fg_span(ThemeColor::Muted, format!("── {name} ──")),
                ]);
            }
            Row::Event { period, events } => {
                for (i, event) in events.iter().enumerate() {
                    let period_cell = if i == 0 {
                        pad_right(period, period_width)
                    } else {
                        " ".repeat(period_width)
                    };
                    lines.push(vec![
                        Span::raw("  "),
                        theme.fg_span(ThemeColor::Muted, period_cell),
                        Span::raw("  "),
                        theme.fg_span(ThemeColor::Accent, "●".to_string()),
                        Span::raw("  "),
                        theme.fg_span(ThemeColor::Text, event.clone()),
                    ]);
                }
            }
        }
        first = false;
    }
    lines
}

fn pad_right(text: &str, width: usize) -> String {
    let w = crate::width::str_width(text);
    if w >= width {
        text.to_string()
    } else {
        format!("{text}{}", " ".repeat(width - w))
    }
}
