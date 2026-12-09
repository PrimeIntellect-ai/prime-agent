use std::time::{Duration, Instant};

use crate::{Line, Span};
use ratatui::style::Style;

pub const TOAST_TTL: Duration = Duration::from_secs(3);

pub const TOAST_STACK_LIMIT: usize = 3;

#[derive(Debug, Clone)]
struct Toast {
    text: String,
    repeats: usize,
    expires_at: Instant,
}

impl Toast {
    fn new(text: String) -> Self {
        let now = Instant::now();
        Toast {
            text,
            repeats: 1,
            expires_at: expiry(now),
        }
    }

    fn label(&self) -> String {
        if self.repeats > 1 {
            format!(
                "{text} (x{repeats})",
                text = self.text,
                repeats = self.repeats
            )
        } else {
            self.text.clone()
        }
    }
}

fn expiry(now: Instant) -> Instant {
    now.checked_add(TOAST_TTL).unwrap_or(now)
}

#[derive(Debug, Default)]
pub struct Toasts {
    entries: Vec<Toast>,
}

impl Toasts {
    pub fn push(&mut self, text: impl Into<String>) {
        let text = text.into();
        let now = Instant::now();
        if let Some(index) = self
            .entries
            .iter()
            .rposition(|toast| toast.text == text && toast.expires_at > now)
        {
            let mut toast = self.entries.remove(index);
            toast.expires_at = expiry(Instant::now());
            toast.repeats += 1;
            self.entries.push(toast);
        } else {
            self.entries.push(Toast::new(text));
        }
        while self.entries.len() > TOAST_STACK_LIMIT {
            self.entries.remove(0);
        }
    }

    pub fn prune_expired(&mut self, now: Instant) -> bool {
        let before = self.entries.len();
        self.entries.retain(|toast| toast.expires_at > now);
        before != self.entries.len()
    }

    #[must_use]
    pub fn next_expiry(&self) -> Option<Instant> {
        self.entries.iter().map(|toast| toast.expires_at).min()
    }

    pub fn active(&self, now: Instant) -> Vec<String> {
        self.entries
            .iter()
            .filter(|toast| toast.expires_at > now)
            .map(Toast::label)
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn age_by(&mut self, age: Duration) {
        let now = Instant::now();
        for toast in &mut self.entries {
            toast.expires_at = toast.expires_at.checked_sub(age).unwrap_or(now);
        }
    }
}

pub fn overlay_toasts(
    frame: &mut [Line],
    start: usize,
    end: usize,
    toasts: &[String],
    width: usize,
    style: Style,
) {
    let capacity = end.saturating_sub(start);
    let skip = toasts.len().saturating_sub(capacity);
    for (offset, text) in toasts.iter().skip(skip).enumerate() {
        if start + offset >= end {
            break;
        }
        let Some(row) = frame.get_mut(start + offset) else {
            break;
        };
        let pill = format!(" {text} ");
        let pill_width = crate::width::str_width(&pill).min(width);
        let col = width.saturating_sub(pill_width);
        let (markers, rest) = crate::osc133::split_leading_markers(row);
        let mut out: Line = markers;
        let prefix = slice_columns_keeping_escapes(&rest, 0, col);
        out.extend(prefix);
        out.push(Span::raw(crate::hyperlinks::OSC8_CLOSE.to_string()));
        let prefix_width = crate::width::line_width(&out);
        if prefix_width < col {
            out.push(Span::raw(" ".repeat(col - prefix_width)));
        }
        out.push(Span::styled(pill, style));
        let suffix = slice_columns_keeping_escapes(&rest, col.saturating_add(pill_width), width);
        out.extend(suffix);
        if crate::width::line_width(&out) > width {
            out = crate::width::truncate_line(&out, width, "");
        }
        *row = out;
    }
}

fn slice_columns_keeping_escapes(line: &Line, start: usize, length: usize) -> Line {
    use unicode_segmentation::UnicodeSegmentation;
    let mut out: Line = Vec::new();
    let mut col = 0usize;
    let end = start.saturating_add(length);
    'outer: for span in line {
        let mut rest = span.content.as_str();
        while !rest.is_empty() {
            if let Some(len) = crate::width::escape_len(rest) {
                if col >= start && col < end {
                    let escape = &rest[..len];
                    push_slice_text(&mut out, span.style, escape);
                }
                rest = &rest[len..];
                continue;
            }
            let cluster = rest.graphemes(true).next().expect("non-empty rest");
            let cluster_width = crate::width::grapheme_width(cluster);
            let in_range = col >= start && col < end;
            let fits = col.saturating_add(cluster_width) <= end;
            if in_range && fits {
                push_slice_text(&mut out, span.style, cluster);
            }
            col += cluster_width;
            rest = &rest[cluster.len()..];
            if col >= end {
                break 'outer;
            }
        }
    }
    out
}

fn push_slice_text(out: &mut Line, style: ratatui::style::Style, text: &str) {
    if let Some(last) = out.last_mut() {
        if last.style == style {
            last.content.push_str(text);
            return;
        }
    }
    out.push(Span::styled(text.to_string(), style));
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
