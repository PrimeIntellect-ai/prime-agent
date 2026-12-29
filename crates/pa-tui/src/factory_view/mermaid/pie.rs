//! `pie` — a title and `"label" : value` slices. Renders as a horizontal
//! bar per slice, sized by share, with the label, raw value, and
//! percentage. The widest bar is at most 24 columns, so a chat width of
//! around 60 columns comfortably fits.

use super::label::decode_label;
use crate::theme::{Theme, ThemeColor};
use crate::{Line, Span};

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Pie {
    title: Option<String>,
    slices: Vec<(String, f64)>,
}

/// `pie`: a `title` line and `"label" : value` rows. The `showData`
/// directive is accepted and ignored; the renderer always shows raw
/// values and percentages.
pub(super) fn parse(text: &str) -> Option<Pie> {
    let mut title = None;
    let mut slices = Vec::new();
    let mut past_header = false;
    for line in text.lines().map(str::trim) {
        if !past_header {
            if let Some(rest) = line.strip_prefix("pie") {
                past_header = true;
                // Mermaid commonly writes the title on the header line
                // (`pie title Pets adopted`); fall through if it does.
                if let Some(rest) = rest.trim_start().strip_prefix("title") {
                    title = Some(decode_label(rest.trim()));
                }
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
        let Some((label, value)) = split_label_value(line) else {
            continue;
        };
        let Ok(value) = value.trim().parse::<f64>() else {
            continue;
        };
        if label.is_empty() || !value.is_finite() || value < 0.0 {
            continue;
        }
        slices.push((decode_label(&label), value));
    }
    let total: f64 = slices.iter().map(|(_, value)| *value).sum();
    (!slices.is_empty() && total.is_finite() && total > 0.0).then_some(Pie { title, slices })
}

/// Split a slice row into its label and value. A quoted label can carry
/// `:` characters of its own, so find the closing `"` before locating the
/// value separator; an unquoted label splits on the first `:` as before.
fn split_label_value(line: &str) -> Option<(String, &str)> {
    if let Some(quoted) = line.strip_prefix('"') {
        let close = quoted.find('"')?;
        let value = quoted[close + 1..].trim_start().strip_prefix(':')?;
        return Some((quoted[..close].trim().to_string(), value));
    }
    let (label, value) = line.split_once(':')?;
    Some((label.trim().trim_matches('"').trim().to_string(), value))
}

const BAR_DEFAULT: usize = 24;
const BAR_MIN: usize = 12;
const BAR_MAX: usize = 48;

pub(super) fn render(theme: &Theme, pie: &Pie, max_width: Option<usize>) -> Vec<Line> {
    let total: f64 = pie.slices.iter().map(|(_, value)| value).sum();
    if total <= 0.0 {
        return Vec::new();
    }
    let label_width = pie
        .slices
        .iter()
        .map(|(label, _)| crate::width::str_width(label))
        .max()
        .unwrap_or(0);
    let value_width = pie
        .slices
        .iter()
        .map(|(_, value)| format_value(*value).len())
        .max()
        .unwrap_or(0);
    let mut lines = Vec::new();
    if let Some(title) = &pie.title {
        lines.push(vec![
            Span::raw("  "),
            theme.fg_span(ThemeColor::Accent, title.clone()),
            theme.fg_span(
                ThemeColor::Muted,
                format!("  (total {})", format_value(total)),
            ),
        ]);
        lines.push(Vec::new());
    }
    // Fixed columns: 2 (indent) + label + 2 + value + 2 + bar + 2 + 6 (percent).
    let fixed_cols = 2 + label_width + 2 + value_width + 2 + 2 + 6;
    let bar_max = max_width.map_or(BAR_DEFAULT, |avail| {
        avail.saturating_sub(fixed_cols).clamp(BAR_MIN, BAR_MAX)
    });
    for (label, value) in &pie.slices {
        let share = value / total;
        let bar_len = (share * bar_max as f64).round() as usize;
        let percent = format!("{:>5.1}%", share * 100.0);
        let bar: String = "█".repeat(bar_len.max(usize::from(*value > 0.0)));
        lines.push(vec![
            Span::raw("  "),
            theme.fg_span(ThemeColor::Text, pad_right(label, label_width)),
            Span::raw("  "),
            theme.fg_span(
                ThemeColor::Muted,
                pad_left(&format_value(*value), value_width),
            ),
            Span::raw("  "),
            theme.fg_span(ThemeColor::Accent, bar),
            Span::raw("  "),
            theme.fg_span(ThemeColor::Muted, percent),
        ]);
    }
    lines
}

fn format_value(value: f64) -> String {
    if value.fract() == 0.0 {
        // Format the rounded `f64` directly: casting to `i64` would
        // saturate at `i64::MAX` for finite values above it and print
        // the saturation sentinel instead of the real number. Checking
        // `fract` rather than an absolute epsilon avoids rounding a
        // tiny nonzero slice (e.g. `0.000001`) to `0`.
        format!("{value:.0}")
    } else {
        format!("{value}")
    }
}

fn pad_right(text: &str, width: usize) -> String {
    let w = crate::width::str_width(text);
    if w >= width {
        text.to_string()
    } else {
        format!("{text}{}", " ".repeat(width - w))
    }
}

fn pad_left(text: &str, width: usize) -> String {
    let w = crate::width::str_width(text);
    if w >= width {
        text.to_string()
    } else {
        format!("{}{text}", " ".repeat(width - w))
    }
}
