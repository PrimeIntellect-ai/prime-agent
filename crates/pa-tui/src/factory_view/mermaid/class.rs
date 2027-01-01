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
    "<|--|>", "<|..|>", "<-->", "<|--", "--|>", "<|..", "..|>", "*--", "--*", "o--", "--o", "<--",
    "-->", "<..", "..>", "..", "--",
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
            // An unclosed block that sees a new top-level statement (another
            // `class`, a `<<stereotype>>` line, or a relationship) is treated
            // as implicitly closed so later declarations are not stored as
            // members of the previous class. The `contains(['-', '.'])` check
            // is a cheap fast-reject: every arrow in `ARROWS` has at least one
            // dash or dot, so a member line without either cannot be a
            // relationship and skips the quadratic-feeling ARROWS scan.
            let maybe_arrow = line.contains(['-', '.']);
            if line.starts_with("class ")
                || parse_annotation_line(line).is_some()
                || (maybe_arrow && parse_relationship(line).is_some())
            {
                classes.push(block.take().unwrap());
                // fall through to top-level handling below
            } else {
                push_member(open, line);
                continue;
            }
        }
        if let Some(rest) = line.strip_prefix("class ") {
            let (name, rest) = split_name(rest);
            let name = decode_label(name);
            if name.is_empty() {
                continue;
            }
            // `class Shape <<interface>>` attaches the stereotype to the class
            // without a `{ ... }` body; the inline-body branch also supports
            // `class Shape <<interface>> { ... }`.
            let (stereotype, rest) = take_stereotype_suffix(rest);
            if let Some(stereo) = &stereotype {
                set_stereotype(&mut classes, &name, stereo.clone());
            }
            if let Some(body) = rest.strip_prefix('{') {
                // `class Foo { +a; +b() }` on one line finishes its body on
                // the same line; without a closing `}` here, the block stays
                // open and later lines keep filling it in.
                if let Some((inline_body, _)) = body.split_once('}') {
                    let mut cb = ClassBlock {
                        name,
                        stereotype: None,
                        fields: Vec::new(),
                        methods: Vec::new(),
                    };
                    for part in split_members(inline_body) {
                        let part = part.trim();
                        if !part.is_empty() {
                            push_member(&mut cb, part);
                        }
                    }
                    classes.push(cb);
                } else {
                    block = Some(ClassBlock {
                        name,
                        stereotype: None,
                        fields: Vec::new(),
                        methods: Vec::new(),
                    });
                }
            } else {
                ensure_class(&mut classes, &name);
            }
            continue;
        }
        if let Some((stereo, name)) = parse_annotation_line(line) {
            if !name.is_empty() {
                set_stereotype(&mut classes, &name, stereo);
            }
            continue;
        }
        if line.contains(['-', '.']) {
            if let Some(rel) = parse_relationship(line) {
                ensure_class(&mut classes, &rel.left);
                ensure_class(&mut classes, &rel.right);
                relationships.push(rel);
                continue;
            }
        }
        // `BankAccount : +balance` is a standalone member declaration: attach
        // the member to the named class (creating an empty stub if needed).
        // Require a single-token identifier on the left so directives like
        // `style Foo fill:#fff`, `click Foo "..."`, or `note for Foo "..."`
        // never invent bogus classes.
        if !line.contains(':') {
            continue;
        }
        let (name_part, member_part) = split_label(line);
        if let Some(member) = member_part {
            let raw_name = name_part.trim();
            if raw_name.is_empty()
                || raw_name.contains(char::is_whitespace)
                || matches!(
                    raw_name,
                    "style"
                        | "classDef"
                        | "click"
                        | "note"
                        | "link"
                        | "cssClass"
                        | "callback"
                        | "direction"
                        | "namespace"
                )
            {
                continue;
            }
            let name = decode_label(raw_name);
            let member = member.trim();
            if !name.is_empty() && !member.is_empty() {
                ensure_class(&mut classes, &name);
                if let Some(block) = classes.iter_mut().find(|b| b.name == name) {
                    push_member(block, member);
                }
            }
        }
    }
    if let Some(cb) = block.take() {
        classes.push(cb);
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
            existing.fields.extend(block.fields);
            existing.methods.extend(block.methods);
        } else {
            unique.push(block);
        }
    }
    (!unique.is_empty()).then_some(ClassModel {
        classes: unique,
        relationships,
    })
}

/// Split an inline class body on `;` separators that are NOT the closing
/// `;` of a Mermaid HTML-style entity (`#lt;`, `#34;`, `#x22;`), so a
/// member like `+value: #lt;T#gt;` survives the split as one piece.
fn split_members(body: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0_usize;
    for (i, ch) in body.char_indices() {
        if ch != ';' {
            continue;
        }
        if ends_with_entity(&body[start..=i]) {
            continue;
        }
        out.push(&body[start..i]);
        start = i + 1;
    }
    if start < body.len() {
        out.push(&body[start..]);
    }
    out
}

fn push_member(block: &mut ClassBlock, line: &str) {
    if let Some(stereo) = strip_stereotype(line) {
        block.stereotype = Some(stereo);
        return;
    }
    // Trim classifier suffixes (`$` static, `*` abstract) and a terminating
    // `;` on the raw text, then decode. Checking entity shape on the final
    // `;` keeps a label ending in `#gt;` from losing its `>` to the trim,
    // and trimming raw classifiers avoids stripping a decoded `$` the author
    // wrote as `#36;`.
    let mut raw = line;
    if ends_with_entity(raw) {
        // Keep the entity terminator; classifier trim then doesn't apply.
    } else {
        raw = raw.trim_end_matches(';');
        raw = raw.trim_end_matches(['$', '*']);
    }
    let member = decode_label(raw);
    if member.is_empty() {
        return;
    }
    if member.contains('(') {
        block.methods.push(member);
    } else {
        block.fields.push(member);
    }
}

/// `text` ends with a Mermaid HTML-style entity `#...;` (named, numeric, or
/// hex): the final `;` belongs to the entity rather than being a statement
/// terminator the trim should strip.
fn ends_with_entity(text: &str) -> bool {
    let Some(stripped) = text.strip_suffix(';') else {
        return false;
    };
    let Some(hash) = stripped.rfind('#') else {
        return false;
    };
    let code = &stripped[hash + 1..];
    if code.is_empty() || code.contains('#') {
        return false;
    }
    if let Some(hex) = code.strip_prefix(['x', 'X']) {
        !hex.is_empty() && hex.chars().all(|c| c.is_ascii_hexdigit())
    } else if code.chars().all(|c| c.is_ascii_digit()) {
        true
    } else {
        matches!(code, "quot" | "amp" | "lt" | "gt" | "nbsp")
    }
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

/// Peel a trailing `<<stereotype>>` off a `class Name <<stereo>> ...`
/// declaration; returns the stereotype (if any) and the remaining tail
/// (typically empty or an opening `{` for an inline body).
fn take_stereotype_suffix(rest: &str) -> (Option<String>, &str) {
    let rest = rest.trim_start();
    let Some(after) = rest.strip_prefix("<<") else {
        return (None, rest);
    };
    let Some(end) = after.find(">>") else {
        return (None, rest);
    };
    let stereo = decode_label(&after[..end]);
    (Some(stereo), after[end + 2..].trim_start())
}

/// A standalone annotation line `<<stereotype>> Name`: picks the stereotype
/// out and returns the following class name, so `<<interface>> Shape`
/// attaches the stereotype to the named class.
fn parse_annotation_line(line: &str) -> Option<(String, String)> {
    let after = line.strip_prefix("<<")?;
    let end = after.find(">>")?;
    let stereo = decode_label(&after[..end]);
    let tail = after[end + 2..].trim();
    if tail.is_empty() {
        return None;
    }
    let (name, _) = split_name(tail);
    Some((stereo, decode_label(name)))
}

fn set_stereotype(classes: &mut Vec<ClassBlock>, name: &str, stereo: String) {
    ensure_class(classes, name);
    if let Some(block) = classes.iter_mut().find(|b| b.name == name) {
        if block.stereotype.is_none() {
            block.stereotype = Some(stereo);
        }
    }
}

/// Split `line` into `(head, label)` at the first `:` outside a `"..."`
/// quoted cardinality so a label separator inside quotes is not mistaken
/// for the real one.
fn split_label(line: &str) -> (&str, Option<&str>) {
    let mut in_quote = false;
    for (i, ch) in line.char_indices() {
        match ch {
            '"' => in_quote = !in_quote,
            ':' if !in_quote => return (&line[..i], Some(&line[i + 1..])),
            _ => {}
        }
    }
    (line, None)
}

/// Half-open byte ranges inside `text` covered by `"..."` strings.
fn quoted_spans(text: &str) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut open: Option<usize> = None;
    for (i, ch) in text.char_indices() {
        if ch != '"' {
            continue;
        }
        match open {
            Some(start) => {
                spans.push((start, i + ch.len_utf8()));
                open = None;
            }
            None => open = Some(i),
        }
    }
    if let Some(start) = open {
        spans.push((start, text.len()));
    }
    spans
}

fn in_quoted(spans: &[(usize, usize)], pos: usize) -> bool {
    spans.iter().any(|(s, e)| pos >= *s && pos < *e)
}

/// Find the leftmost occurrence of `arrow` in `head` that sits outside any
/// quoted span and has whitespace (or the start/end of `head`) on both
/// sides. Mermaid requires whitespace around relationship arrows, and the
/// boundary check keeps a class name containing `--` from hijacking the
/// scan.
fn find_arrow_in_head(head: &str, arrow: &str, quoted: &[(usize, usize)]) -> Option<usize> {
    let mut search_from = 0;
    while let Some(rel) = head[search_from..].find(arrow) {
        let at = search_from + rel;
        let end = at + arrow.len();
        let before_ok = at == 0
            || head[..at]
                .chars()
                .next_back()
                .is_some_and(char::is_whitespace);
        let after_ok =
            end == head.len() || head[end..].chars().next().is_some_and(char::is_whitespace);
        if before_ok && after_ok && !in_quoted(quoted, at) {
            return Some(at);
        }
        search_from = at + arrow.chars().next().map_or(1, char::len_utf8);
    }
    None
}

fn parse_relationship(line: &str) -> Option<Relationship> {
    // The arrow sits between the two endpoints, before any `: label`.
    // Matching the leftmost whitespace-bounded occurrence (and the longest
    // arrow on ties) keeps `: implements <|--` from being read as the arrow,
    // skips `..` inside a quoted cardinality like `"0..1"`, and avoids
    // matching `--` inside a class name such as `Order--Item --> Customer`.
    let (head, label_src) = split_label(line);
    let quoted = quoted_spans(head);
    let (index, arrow) = ARROWS
        .iter()
        .filter_map(|arrow| find_arrow_in_head(head, arrow, &quoted).map(|at| (at, *arrow)))
        .min_by_key(|(at, arrow)| (*at, std::cmp::Reverse(arrow.len())))?;
    let label = label_src.map(|b| decode_label(b.trim()));
    let left_side = head[..index].trim();
    let right_side = head[index + arrow.len()..].trim();
    let (left, left_card) = split_cardinality(left_side);
    let (right, right_card) = split_cardinality(right_side);
    if left.is_empty() || right.is_empty() {
        return None;
    }
    Some(Relationship {
        left: decode_label(left),
        right: decode_label(right),
        arrow: arrow.to_string(),
        left_card,
        right_card,
        label,
    })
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
