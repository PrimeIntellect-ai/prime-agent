//! Mermaid label decoding — shared by every family's text parse.

use crate::{Line, Span};

/// Pack `(box_width, box_lines)` panels side-by-side into horizontal rows that
/// fit `max_width` (with a 2-space left margin and 3-column gaps between boxes),
/// top-aligning boxes of differing heights in each row. When `max_width` is
/// `None`, stacks one box per row.
pub(super) fn pack_boxes_into_rows(
    boxes: Vec<(usize, Vec<Line>)>,
    max_width: Option<usize>,
) -> Vec<Line> {
    const MARGIN: usize = 2;
    const GAP: usize = 3;

    let mut rows: Vec<Vec<(usize, Vec<Line>)>> = Vec::new();
    for (box_width, box_lines) in boxes {
        let fits_current = max_width.is_some_and(|avail| {
            rows.last().is_some_and(|current| {
                let used: usize = current.iter().map(|(w, _)| *w).sum::<usize>()
                    + GAP * current.len().saturating_sub(1);
                MARGIN + used + GAP + box_width <= avail
            })
        });
        if fits_current {
            rows.last_mut().unwrap().push((box_width, box_lines));
        } else {
            rows.push(vec![(box_width, box_lines)]);
        }
    }

    let mut out: Vec<Line> = Vec::new();
    for (row_idx, row) in rows.into_iter().enumerate() {
        if row_idx > 0 {
            out.push(Vec::new());
        }
        let height = row.iter().map(|(_, lines)| lines.len()).max().unwrap_or(0);
        for line_idx in 0..height {
            let mut merged: Line = vec![Span::raw("  ")];
            for (box_idx, (box_width, box_lines)) in row.iter().enumerate() {
                if box_idx > 0 {
                    merged.push(Span::raw("   "));
                }
                if let Some(box_line) = box_lines.get(line_idx) {
                    merged.extend(box_line.iter().cloned());
                } else {
                    merged.push(Span::raw(" ".repeat(*box_width)));
                }
            }
            out.push(merged);
        }
    }
    out
}

/// Decode Mermaid's label escapes — `#34;` (numeric), `#x22;` (hex), and
/// the named `#quot;`/`#amp;`/`#lt;`/`#gt;`/`#nbsp;` — so a generated guard
/// label reads as its text instead of entity codes. A decoded control
/// character becomes a space: the mermaid source is scrubbed at its seam,
/// and an entity must not carry one past it.
pub(super) fn decode_label(text: &str) -> String {
    // Generated foreach labels join their two lines with an HTML break;
    // the terminal renderer reads text, so break to a space.
    let text = text.replace("<br/>", " ");
    let mut out = String::with_capacity(text.len());
    let mut rest = text.as_str();
    while let Some(at) = rest.find('#') {
        out.push_str(&rest[..at]);
        // The candidate ends at the next `;` or `#`: a hash before any
        // semicolon is not an entity, and stopping there keeps the scan
        // linear in the label length.
        let Some(end) = rest[at + 1..]
            .find([';', '#'])
            .map(|offset| at + 1 + offset)
        else {
            out.push_str(&rest[at..]);
            return out;
        };
        let code = &rest[at + 1..end];
        let decoded = if !rest[end..].starts_with(';') {
            None
        } else if let Some(hex) = code.strip_prefix('x').or_else(|| code.strip_prefix('X')) {
            u32::from_str_radix(hex, 16).ok().and_then(char::from_u32)
        } else if !code.is_empty() && code.chars().all(|ch| ch.is_ascii_digit()) {
            code.parse().ok().and_then(char::from_u32)
        } else {
            match code {
                "quot" => Some('"'),
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "nbsp" => Some(' '),
                _ => None,
            }
        };
        if let Some(ch) = decoded {
            out.push(if ch.is_control() { ' ' } else { ch });
            rest = &rest[end + 1..];
        } else {
            // Not an entity: keep the hash and rescan from the next
            // character, so an ordinary hash never eats a later entity.
            out.push('#');
            rest = &rest[at + 1..];
        }
    }
    out.push_str(rest);
    out
}
