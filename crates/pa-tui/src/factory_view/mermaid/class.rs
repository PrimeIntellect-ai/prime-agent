//! `classDiagram` — `class Foo { +field: T; +method() }` blocks with
//! optional `<<stereotype>>`, bare `class Name` declarations, and
//! relationships (`<|--`, `-->`, `..>`, etc., with cardinality strings
//! and `: label`). Classes render as multi-row Unicode boxes laid out
//! side by side; relationships follow as a labeled list.

use super::label::decode_label;
use crate::theme::{Theme, ThemeColor};
use crate::{Line, Span};

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ClassModel {
    classes: Vec<ClassBlock>,
    relationships: Vec<Relationship>,
}

#[derive(Debug, Clone, PartialEq)]
struct ClassBlock {
    name: String,
    stereotype: Option<String>,
    fields: Vec<String>,
    methods: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
struct Relationship {
    left: String,
    right: String,
    arrow: String,
    left_card: Option<String>,
    right_card: Option<String>,
    label: Option<String>,
}

const ARROWS: &[&str] = &[
    "<|--", "--|>", "<|..", "..|>", "*--", "--*", "o--", "--o", "<--", "-->", "<..", "..>", "..",
    "--",
];

pub(super) fn parse(text: &str) -> Option<ClassModel> {
    let mut classes: Vec<ClassBlock> = Vec::new();
    let mut relationships: Vec<Relationship> = Vec::new();
    let mut past_header = false;
    let mut block: Option<ClassBlock> = None;
    for raw in text.lines() {
        let line = raw.trim();
        if !past_header {
            if line.starts_with("classDiagram") {
                past_header = true;
            }
            continue;
        }
        if line.is_empty() || line.starts_with("%%") {
            continue;
        }
        if let Some(open) = block.as_mut() {
            if line.starts_with('}') {
                classes.push(block.take().unwrap());
                continue;
            }
            if let Some(stereo) = strip_stereotype(line) {
                open.stereotype = Some(stereo);
                continue;
            }
            let member = decode_label(line.trim_end_matches([';', '$', '*']));
            if member.contains('(') {
                open.methods.push(member);
            } else {
                open.fields.push(member);
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("class ") {
            let (name, rest) = split_name(rest);
            let name = decode_label(name);
            if rest.starts_with('{') {
                block = Some(ClassBlock {
                    name,
                    stereotype: None,
                    fields: Vec::new(),
                    methods: Vec::new(),
                });
            } else if !name.is_empty() {
                ensure_class(&mut classes, &name);
            }
            continue;
        }
        if let Some(rel) = parse_relationship(line) {
            ensure_class(&mut classes, &rel.left);
            ensure_class(&mut classes, &rel.right);
            relationships.push(rel);
        }
    }
    // Merge duplicate class blocks (an inline `class X` or a relationship
    // may create an empty stub before the `class X { ... }` block fills
    // in members).
    let mut unique: Vec<ClassBlock> = Vec::new();
    for block in classes {
        if let Some(existing) = unique.iter_mut().find(|b| b.name == block.name) {
            if existing.stereotype.is_none() {
                existing.stereotype = block.stereotype;
            }
            if existing.fields.is_empty() {
                existing.fields = block.fields;
            }
            if existing.methods.is_empty() {
                existing.methods = block.methods;
            }
        } else {
            unique.push(block);
        }
    }
    (!unique.is_empty()).then_some(ClassModel {
        classes: unique,
        relationships,
    })
}

fn ensure_class(classes: &mut Vec<ClassBlock>, name: &str) {
    if !classes.iter().any(|block| block.name == name) {
        classes.push(ClassBlock {
            name: name.to_string(),
            stereotype: None,
            fields: Vec::new(),
            methods: Vec::new(),
        });
    }
}

fn split_name(rest: &str) -> (&str, &str) {
    let mut end = rest.len();
    for (at, ch) in rest.char_indices() {
        if ch.is_whitespace() || ch == '{' {
            end = at;
            break;
        }
    }
    let name = rest[..end].trim();
    let tail = rest[end..].trim_start();
    (name, tail)
}

fn strip_stereotype(line: &str) -> Option<String> {
    let rest = line.strip_prefix("<<")?;
    let end = rest.find(">>")?;
    Some(decode_label(&rest[..end]))
}

fn parse_relationship(line: &str) -> Option<Relationship> {
    for arrow in ARROWS {
        if let Some(index) = line.find(arrow) {
            let left_side = line[..index].trim();
            let right_side = line[index + arrow.len()..].trim();
            let (left, left_card) = split_cardinality(left_side);
            let (rest, label) = right_side
                .split_once(':')
                .map_or((right_side, None), |(a, b)| {
                    (a.trim(), Some(decode_label(b.trim())))
                });
            let (right, right_card) = split_cardinality(rest);
            if left.is_empty() || right.is_empty() {
                return None;
            }
            return Some(Relationship {
                left: decode_label(left),
                right: decode_label(right),
                arrow: (*arrow).to_string(),
                left_card,
                right_card,
                label,
            });
        }
    }
    None
}

/// `A "1"` → (`A`, `1`): a cardinality string trails the token in its
/// own pair of quotes.
fn split_cardinality(text: &str) -> (&str, Option<String>) {
    let text = text.trim();
    if let Some((name, rest)) = text.rsplit_once(' ') {
        let rest = rest.trim();
        if rest.starts_with('"') && rest.ends_with('"') && rest.len() >= 2 {
            return (name.trim(), Some(rest[1..rest.len() - 1].to_string()));
        }
    }
    if let Some((rest, name)) = text.split_once(' ') {
        let rest = rest.trim();
        if rest.starts_with('"') && rest.ends_with('"') && rest.len() >= 2 {
            return (name.trim(), Some(rest[1..rest.len() - 1].to_string()));
        }
    }
    (text, None)
}

pub(super) fn render(theme: &Theme, model: &ClassModel, max_width: Option<usize>) -> Vec<Line> {
    let boxes: Vec<(usize, Vec<Line>)> = model
        .classes
        .iter()
        .map(|block| render_class_box(theme, block))
        .collect();
    let mut lines = super::label::pack_boxes_into_rows(boxes, max_width);
    if !model.relationships.is_empty() {
        if !lines.is_empty() {
            lines.push(Vec::new());
        }
        lines.push(vec![
            Span::raw("  "),
            theme.fg_span(ThemeColor::Muted, "Relationships:".to_string()),
        ]);
        for rel in &model.relationships {
            lines.push(render_relationship(theme, rel));
        }
    }
    lines
}

fn render_class_box(theme: &Theme, block: &ClassBlock) -> (usize, Vec<Line>) {
    let mut rows: Vec<(&str, RowKind)> = Vec::new();
    rows.push((block.name.as_str(), RowKind::Title));
    if let Some(stereo) = &block.stereotype {
        rows.push((stereo.as_str(), RowKind::Stereotype));
    }
    let has_fields = !block.fields.is_empty();
    let has_methods = !block.methods.is_empty();
    if has_fields {
        rows.push(("", RowKind::Separator));
        for f in &block.fields {
            rows.push((f.as_str(), RowKind::Member));
        }
    }
    if has_methods {
        rows.push(("", RowKind::Separator));
        for m in &block.methods {
            rows.push((m.as_str(), RowKind::Member));
        }
    }
    let inner_width = rows
        .iter()
        .map(|(text, kind)| match kind {
            RowKind::Separator => 0,
            RowKind::Stereotype => crate::width::str_width(text) + 4,
            _ => crate::width::str_width(text),
        })
        .max()
        .unwrap_or(0)
        .max(1);
    let total_width = inner_width + 2;
    let mut lines = Vec::new();
    lines.push(border(theme, '┌', '─', '┐', total_width));
    for (text, kind) in &rows {
        match kind {
            RowKind::Separator => lines.push(border(theme, '├', '─', '┤', total_width)),
            RowKind::Title => lines.push(center_row(theme, text, inner_width, ThemeColor::Accent)),
            RowKind::Stereotype => {
                let framed = format!("«{text}»");
                lines.push(center_row(theme, &framed, inner_width, ThemeColor::Muted));
            }
            RowKind::Member => lines.push(left_row(theme, text, inner_width, ThemeColor::Text)),
        }
    }
    lines.push(border(theme, '└', '─', '┘', total_width));
    (total_width, lines)
}

enum RowKind {
    Title,
    Stereotype,
    Separator,
    Member,
}

fn border(theme: &Theme, left: char, fill: char, right: char, width: usize) -> Line {
    let inner = fill.to_string().repeat(width.saturating_sub(2));
    vec![theme.fg_span(ThemeColor::BorderMuted, format!("{left}{inner}{right}"))]
}

fn center_row(theme: &Theme, text: &str, inner: usize, color: ThemeColor) -> Line {
    let w = crate::width::str_width(text);
    let pad = inner.saturating_sub(w);
    let left_pad = pad / 2;
    let right_pad = pad - left_pad;
    vec![
        theme.fg_span(ThemeColor::BorderMuted, "│".to_string()),
        Span::raw(" ".repeat(left_pad)),
        theme.fg_span(color, text.to_string()),
        Span::raw(" ".repeat(right_pad)),
        theme.fg_span(ThemeColor::BorderMuted, "│".to_string()),
    ]
}

fn left_row(theme: &Theme, text: &str, inner: usize, color: ThemeColor) -> Line {
    let w = crate::width::str_width(text);
    let pad = inner.saturating_sub(w);
    vec![
        theme.fg_span(ThemeColor::BorderMuted, "│".to_string()),
        theme.fg_span(color, text.to_string()),
        Span::raw(" ".repeat(pad)),
        theme.fg_span(ThemeColor::BorderMuted, "│".to_string()),
    ]
}

fn render_relationship(theme: &Theme, rel: &Relationship) -> Line {
    let mut spans = vec![
        Span::raw("    "),
        theme.fg_span(ThemeColor::Text, rel.left.clone()),
    ];
    if let Some(card) = &rel.left_card {
        spans.push(Span::raw(" "));
        spans.push(theme.fg_span(ThemeColor::Muted, format!("\"{card}\"")));
    }
    spans.push(Span::raw(" "));
    spans.push(theme.fg_span(ThemeColor::Accent, rel.arrow.clone()));
    spans.push(Span::raw(" "));
    if let Some(card) = &rel.right_card {
        spans.push(theme.fg_span(ThemeColor::Muted, format!("\"{card}\" ")));
    }
    spans.push(theme.fg_span(ThemeColor::Text, rel.right.clone()));
    if let Some(label) = &rel.label {
        spans.push(theme.fg_span(ThemeColor::Muted, format!(" : {label}")));
    }
    spans
}
