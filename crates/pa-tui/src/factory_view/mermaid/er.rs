//! `erDiagram` — entity `NAME { type col [PK|FK|UK] ... }` blocks and
//! crow's-foot relationships (`||--o{`, `}|..|{`, etc., optional `:
//! label`). Entities render as labeled Unicode boxes and relationships
//! follow as a labeled list with the crow's-foot glyph preserved.

use super::label::decode_label;
use crate::theme::{Theme, ThemeColor};
use crate::{Line, Span};

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ErModel {
    entities: Vec<Entity>,
    relationships: Vec<Relationship>,
}

#[derive(Debug, Clone, PartialEq)]
struct Entity {
    name: String,
    attributes: Vec<Attribute>,
}

#[derive(Debug, Clone, PartialEq)]
struct Attribute {
    ty: String,
    name: String,
    keys: String,
}

#[derive(Debug, Clone, PartialEq)]
struct Relationship {
    left: String,
    right: String,
    glyph: String,
    label: Option<String>,
}

pub(super) fn parse(text: &str) -> Option<ErModel> {
    let mut entities: Vec<Entity> = Vec::new();
    let mut relationships: Vec<Relationship> = Vec::new();
    let mut past_header = false;
    let mut open: Option<Entity> = None;
    for raw in text.lines() {
        let line = raw.trim();
        if !past_header {
            if line.starts_with("erDiagram") {
                past_header = true;
            }
            continue;
        }
        if line.is_empty() || line.starts_with("%%") {
            continue;
        }
        if let Some(entity) = open.as_mut() {
            if line.starts_with('}') {
                entities.push(open.take().unwrap());
                continue;
            }
            if let Some(attr) = parse_attribute(line) {
                entity.attributes.push(attr);
            }
            continue;
        }
        if let Some(rel) = parse_relationship(line) {
            ensure_entity(&mut entities, &rel.left);
            ensure_entity(&mut entities, &rel.right);
            relationships.push(rel);
            continue;
        }
        if let Some((name, _)) = line.split_once('{') {
            let name = name.trim();
            if !name.is_empty() && name.chars().all(is_entity_name_char) {
                open = Some(Entity {
                    name: decode_label(name),
                    attributes: Vec::new(),
                });
            }
        }
    }
    if entities.is_empty() && relationships.is_empty() {
        return None;
    }
    // Keep each entity only once: a relationship may create an empty
    // stub before the `{ ... }` block fills it in, or after. Pick the
    // one that carries attributes, preserving first-seen order.
    let mut unique: Vec<Entity> = Vec::new();
    for entity in entities {
        if let Some(existing) = unique.iter_mut().find(|e| e.name == entity.name) {
            if existing.attributes.is_empty() {
                existing.attributes = entity.attributes;
            }
        } else {
            unique.push(entity);
        }
    }
    Some(ErModel {
        entities: unique,
        relationships,
    })
}

fn ensure_entity(entities: &mut Vec<Entity>, name: &str) {
    if !entities.iter().any(|entity| entity.name == name) {
        entities.push(Entity {
            name: name.to_string(),
            attributes: Vec::new(),
        });
    }
}

fn is_entity_name_char(ch: char) -> bool {
    ch.is_alphanumeric() || matches!(ch, '_' | '-')
}

fn parse_attribute(line: &str) -> Option<Attribute> {
    let mut parts = line.split_whitespace();
    let ty = parts.next()?.to_string();
    let name = parts.next()?.to_string();
    let keys = parts.collect::<Vec<_>>().join(" ");
    Some(Attribute {
        ty: decode_label(&ty),
        name: decode_label(&name),
        keys,
    })
}

/// A relationship line: `LEFT <glyph> RIGHT [: label]`. The glyph is any
/// mix of `|`, `o`, `{`, `}` with `-` or `.` between them, and carries
/// at least one `-` or `.` so bare tokens never read as relationships.
fn parse_relationship(line: &str) -> Option<Relationship> {
    let (body, label) = line.split_once(':').map_or((line, None), |(body, label)| {
        (body, Some(decode_label(label.trim())))
    });
    let mut parts = body.split_whitespace();
    let left = parts.next()?.to_string();
    let glyph = parts.next()?.to_string();
    let right = parts.collect::<Vec<_>>().join(" ");
    let valid_glyph = glyph
        .chars()
        .all(|ch| matches!(ch, '|' | 'o' | '{' | '}' | '-' | '.'))
        && glyph.chars().any(|ch| ch == '-' || ch == '.');
    if !valid_glyph || left.is_empty() || right.is_empty() {
        return None;
    }
    Some(Relationship {
        left: decode_label(&left),
        right: decode_label(right.trim()),
        glyph,
        label,
    })
}

pub(super) fn render(theme: &Theme, model: &ErModel, max_width: Option<usize>) -> Vec<Line> {
    let boxes: Vec<(usize, Vec<Line>)> = model
        .entities
        .iter()
        .map(|entity| render_entity(theme, entity))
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

fn render_entity(theme: &Theme, entity: &Entity) -> (usize, Vec<Line>) {
    let type_width = entity
        .attributes
        .iter()
        .map(|attr| crate::width::str_width(&attr.ty))
        .max()
        .unwrap_or(0);
    let name_width = entity
        .attributes
        .iter()
        .map(|attr| crate::width::str_width(&attr.name))
        .max()
        .unwrap_or(0);
    let key_width = entity
        .attributes
        .iter()
        .map(|attr| crate::width::str_width(&attr.keys))
        .max()
        .unwrap_or(0);
    let gap = if type_width > 0 && name_width > 0 {
        2
    } else {
        0
    };
    let key_gap = if key_width > 0 { 2 } else { 0 };
    let row_width = type_width + gap + name_width + key_gap + key_width;
    let header_width = crate::width::str_width(&entity.name);
    let inner_width = row_width.max(header_width).max(1);
    let total_width = inner_width + 2;
    let mut lines = Vec::new();
    lines.push(border(theme, '┌', '─', '┐', total_width));
    lines.push(center_row(
        theme,
        &entity.name,
        inner_width,
        ThemeColor::Accent,
    ));
    if !entity.attributes.is_empty() {
        lines.push(border(theme, '├', '─', '┤', total_width));
        for attr in &entity.attributes {
            lines.push(attribute_row(
                theme,
                attr,
                type_width,
                name_width,
                key_width,
                inner_width,
            ));
        }
    }
    lines.push(border(theme, '└', '─', '┘', total_width));
    (total_width, lines)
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

fn attribute_row(
    theme: &Theme,
    attr: &Attribute,
    type_w: usize,
    name_w: usize,
    key_w: usize,
    inner: usize,
) -> Line {
    let ty = pad_right(&attr.ty, type_w);
    let name = pad_right(&attr.name, name_w);
    let keys = pad_right(&attr.keys, key_w);
    let body = if key_w > 0 {
        format!("{ty}  {name}  {keys}")
    } else {
        format!("{ty}  {name}")
    };
    let pad = inner.saturating_sub(crate::width::str_width(&body));
    vec![
        theme.fg_span(ThemeColor::BorderMuted, "│".to_string()),
        theme.fg_span(ThemeColor::Muted, format!("{ty}  ")),
        theme.fg_span(ThemeColor::Text, name),
        if key_w > 0 {
            theme.fg_span(ThemeColor::Accent, format!("  {keys}"))
        } else {
            Span::raw(String::new())
        },
        Span::raw(" ".repeat(pad)),
        theme.fg_span(ThemeColor::BorderMuted, "│".to_string()),
    ]
}

fn pad_right(text: &str, width: usize) -> String {
    let w = crate::width::str_width(text);
    if w >= width {
        text.to_string()
    } else {
        format!("{text}{}", " ".repeat(width - w))
    }
}

fn render_relationship(theme: &Theme, rel: &Relationship) -> Line {
    let gloss = decode_glyph(&rel.glyph);
    let mut spans = vec![
        Span::raw("    "),
        theme.fg_span(ThemeColor::Text, rel.left.clone()),
        Span::raw(" "),
        theme.fg_span(ThemeColor::Accent, rel.glyph.clone()),
        Span::raw(" "),
        theme.fg_span(ThemeColor::Text, rel.right.clone()),
    ];
    if let Some(label) = &rel.label {
        spans.push(theme.fg_span(ThemeColor::Muted, format!(" : {label}")));
    }
    if !gloss.is_empty() {
        spans.push(theme.fg_span(ThemeColor::Muted, format!("   ({gloss})")));
    }
    spans
}

/// `||--o{` → "1 to 0..*"; dashed lines carry an "(optional)" note.
fn decode_glyph(glyph: &str) -> String {
    let dashed = glyph.contains('.');
    let (left, right) = split_glyph(glyph);
    let left_card = cardinality(left);
    let right_card = cardinality(right);
    if left_card.is_empty() || right_card.is_empty() {
        return String::new();
    }
    let mut out = format!("{left_card} to {right_card}");
    if dashed {
        out.push_str(", optional");
    }
    out
}

fn split_glyph(glyph: &str) -> (&str, &str) {
    let mid = glyph.find(['-', '.']).unwrap_or(glyph.len());
    let right_start = glyph.rfind(['-', '.']).map_or(glyph.len(), |at| at + 1);
    (&glyph[..mid], &glyph[right_start..])
}

fn cardinality(part: &str) -> &'static str {
    match part {
        "||" => "1",
        "|o" | "o|" => "0..1",
        "}|" | "|{" => "1..*",
        "}o" | "o{" => "0..*",
        _ => "",
    }
}
