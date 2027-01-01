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
        if let Some((head, tail)) = line.split_once('{') {
            let Some(name) = parse_entity_name(head.trim()) else {
                continue;
            };
            // `ENTITY { attr }` on one line finishes its body on the same
            // line; without a closing `}` here, the block stays open.
            if let Some((body, _)) = tail.split_once('}') {
                let mut entity = Entity {
                    name,
                    attributes: Vec::new(),
                };
                for member in body.split(';') {
                    let member = member.trim();
                    if member.is_empty() {
                        continue;
                    }
                    if let Some(attr) = parse_attribute(member) {
                        entity.attributes.push(attr);
                    }
                }
                entities.push(entity);
            } else {
                open = Some(Entity {
                    name,
                    attributes: Vec::new(),
                });
            }
            continue;
        }
        if let Some(name) = parse_entity_name(line) {
            ensure_entity(&mut entities, &name);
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

/// An entity name is either a bare identifier (`CUSTOMER`) or a quoted
/// string (`"ORDER ITEM"`). Returns the decoded name without the quotes.
fn parse_entity_name(text: &str) -> Option<String> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    if let Some(inner) = text.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        if inner.is_empty() {
            return None;
        }
        return Some(decode_label(inner));
    }
    if text.chars().all(is_entity_name_char) {
        return Some(decode_label(text));
    }
    None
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

const GLYPH_CHARS: &[char] = &['|', 'o', '{', '}', '-', '.'];

/// Locate the crow's-foot glyph in a relationship line body. Scans every
/// maximal run of glyph characters outside `"..."`-quoted spans, and for
/// each run returns the first sub-span whose cardinality parses on both
/// sides. Among the glyph characters only lowercase `o` doubles as a name
/// character in standard identifiers, so an ambiguous leading or trailing
/// `o` may belong to an unquoted entity name (`photo||--||user`) rather
/// than to the glyph; shrinking from that side resolves the ambiguity.
fn find_relationship_glyph(body: &str) -> Option<(usize, usize)> {
    let mut in_quote = false;
    let mut iter = body.char_indices().peekable();
    while let Some((i, ch)) = iter.next() {
        if ch == '"' {
            in_quote = !in_quote;
            continue;
        }
        if in_quote || !GLYPH_CHARS.contains(&ch) {
            continue;
        }
        let start = i;
        let mut end = i + ch.len_utf8();
        while let Some(&(j, nc)) = iter.peek() {
            if GLYPH_CHARS.contains(&nc) {
                end = j + nc.len_utf8();
                iter.next();
            } else {
                break;
            }
        }
        if let Some(span) = valid_glyph_span(body, start, end) {
            return Some(span);
        }
    }
    None
}

fn valid_glyph_span(body: &str, start: usize, end: usize) -> Option<(usize, usize)> {
    // In compact relationships (`photo||--||user`, `A o|--|| order`), an
    // entity name ending or starting with `'o'` can merge into the glyph run.
    // Try trimming leading and/or trailing `'o'` bytes in both orders (keeping
    // the longest valid glyph first) so a valid leading `'o'` cardinality is
    // never peeled before trying a trailing `'o'` trim.
    let leading_o = body[start..end].bytes().take_while(|&b| b == b'o').count();
    let trailing_o = body[start..end]
        .bytes()
        .rev()
        .take_while(|&b| b == b'o')
        .count();
    let mut best: Option<(usize, usize)> = None;
    for l in 0..=leading_o {
        for r in 0..=trailing_o {
            let s = start + l;
            let e = end.saturating_sub(r);
            if s >= e {
                continue;
            }
            let glyph = &body[s..e];
            if !glyph.contains(['-', '.']) {
                continue;
            }
            let (left, right) = split_glyph(glyph);
            if !cardinality(left).is_empty()
                && !cardinality(right).is_empty()
                && best.is_none_or(|(bs, be)| (e - s) > (be - bs))
            {
                best = Some((s, e));
            }
        }
    }
    best
}

/// A relationship line: `LEFT <glyph> RIGHT [: label]`. The glyph is any
/// mix of `|`, `o`, `{`, `}` with `-` or `.` between them, and carries
/// at least one `-` or `.` so bare tokens never read as relationships.
/// Endpoints may be bare identifiers or `"..."`-quoted names, with or
/// without whitespace around the glyph.
fn parse_relationship(line: &str) -> Option<Relationship> {
    let (body, label) = line.split_once(':').map_or((line, None), |(body, label)| {
        (body, Some(decode_label(label.trim())))
    });
    let body = body.trim();
    let (start, end) = find_relationship_glyph(body)?;
    let glyph = &body[start..end];
    let left = parse_entity_name(body[..start].trim())?;
    let right = parse_entity_name(body[end..].trim())?;
    Some(Relationship {
        left,
        right,
        glyph: glyph.to_string(),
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

/// `||--o{` → "1 to 0..*"; dashed (`..`) lines are non-identifying
/// relationships in Mermaid ER, not optional cardinalities.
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
        out.push_str(", non-identifying");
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
