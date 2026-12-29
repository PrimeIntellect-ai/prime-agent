//! `gitGraph` — `commit`, `branch`, `checkout`/`switch`, `merge` drawn as
//! a column-per-branch lane chart. Lanes appear in the order branches
//! are created; commits become `●`, open lanes keep a `│`, and
//! branch-off and merge rows carry the connector glyphs.

use super::label::decode_label;
use crate::theme::{Theme, ThemeColor};
use crate::{Line, Span};

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct GitGraph {
    lanes: Vec<String>,
    rows: Vec<Row>,
}

#[derive(Debug, Clone, PartialEq)]
enum Row {
    Commit {
        lane: usize,
        label: String,
    },
    Branch {
        from_lane: usize,
        new_lane: usize,
    },
    Merge {
        into_lane: usize,
        from_lane: usize,
        label: String,
    },
}

pub(super) fn parse(text: &str) -> Option<GitGraph> {
    let mut lanes: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut rows: Vec<Row> = Vec::new();
    let mut commit_seq = 1_usize;
    let mut past_header = false;
    for line in text.lines().map(str::trim) {
        if !past_header {
            if line.starts_with("gitGraph") {
                past_header = true;
                lanes.push("main".to_string());
                current = "main".to_string();
            }
            continue;
        }
        if line.is_empty() || line.starts_with("%%") {
            continue;
        }
        let (keyword, rest) = line
            .split_once(char::is_whitespace)
            .map_or((line, ""), |(a, b)| (a, b.trim()));
        match keyword {
            "commit" => {
                let fields = parse_fields(rest);
                let id = fields
                    .get("id")
                    .cloned()
                    .unwrap_or_else(|| format!("c{commit_seq}"));
                let tag = fields.get("tag").cloned();
                let label = match tag {
                    Some(tag) => format!("{id}  [tag: {tag}]"),
                    None => id,
                };
                let lane = lanes.iter().position(|name| name == &current).unwrap_or(0);
                rows.push(Row::Commit { lane, label });
                commit_seq += 1;
            }
            "branch" => {
                let (name, _) = parse_branch_token(rest);
                if name.is_empty() || lanes.iter().any(|lane| lane == &name) {
                    continue;
                }
                let from_lane = lanes.iter().position(|lane| lane == &current).unwrap_or(0);
                // Append new lanes so stored indices in earlier rows stay stable;
                // inserting next to `from_lane` would shift every lane to its right.
                let new_lane = lanes.len();
                lanes.push(name.clone());
                rows.push(Row::Branch {
                    from_lane,
                    new_lane,
                });
                current = name;
            }
            "checkout" | "switch" => {
                let (name, _) = parse_branch_token(rest);
                if lanes.iter().any(|lane| lane == &name) {
                    current = name;
                }
            }
            "merge" => {
                let (name, attrs) = parse_branch_token(rest);
                let Some(from_lane) = lanes.iter().position(|lane| lane == &name) else {
                    continue;
                };
                let into_lane = lanes.iter().position(|lane| lane == &current).unwrap_or(0);
                // `merge release id: "r1" tag: "v1"` carries the same attributes as
                // `commit`; without parsing them the explicit id and tag are lost.
                let fields = parse_fields(attrs);
                let id = fields
                    .get("id")
                    .cloned()
                    .unwrap_or_else(|| format!("merge {name}"));
                let label = match fields.get("tag") {
                    Some(tag) => format!("{id}  [tag: {tag}]"),
                    None => id,
                };
                rows.push(Row::Merge {
                    into_lane,
                    from_lane,
                    label,
                });
                commit_seq += 1;
            }
            // Unsupported history mutation: fall back to raw Mermaid source
            // rather than silently omitting the cherry-picked commit.
            "cherry-pick" => return None,
            _ => {}
        }
    }
    let has_commit = rows
        .iter()
        .any(|row| matches!(row, Row::Commit { .. } | Row::Merge { .. }));
    (has_commit).then_some(GitGraph { lanes, rows })
}

/// Parse a branch name token at the start of `rest`, supporting both bare
/// tokens (`feature`) and double-quoted names with spaces or escaped quotes
/// (`"feature one"`), returning `(name, remaining_attrs)`.
fn parse_branch_token(rest: &str) -> (String, &str) {
    let rest = rest.trim_start();
    if let Some(after) = rest.strip_prefix('"') {
        let (value, tail) = take_quoted(after);
        (decode_label(value.trim()), tail)
    } else {
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        (decode_label(rest[..end].trim()), &rest[end..])
    }
}

/// Consume characters after an opening `"` up to the first unescaped `"`,
/// decoding `\"` and `\\` escapes; stops cleanly at EOL if unterminated.
fn take_quoted(after: &str) -> (String, &str) {
    let mut out = String::new();
    let mut chars = after.char_indices();
    while let Some((idx, ch)) = chars.next() {
        if ch == '\\' {
            if let Some((_, escaped)) = chars.next() {
                out.push(escaped);
            } else {
                out.push('\\');
            }
        } else if ch == '"' {
            return (out, &after[idx + 1..]);
        } else {
            out.push(ch);
        }
    }
    (out, "")
}

/// Parse `key: value` fragments separated by whitespace (`id: "init"
/// tag: "v2"`); `"..."`-quoted values survive their internal spaces.
fn parse_fields(rest: &str) -> std::collections::HashMap<String, String> {
    let mut out = std::collections::HashMap::new();
    let mut rest = rest.trim();
    while let Some(colon) = rest.find(':') {
        let key = rest[..colon].trim().trim_matches(',').trim().to_string();
        rest = rest[colon + 1..].trim_start();
        if key.is_empty() {
            break;
        }
        let (value, remainder) = if let Some(after) = rest.strip_prefix('"') {
            take_quoted(after)
        } else {
            let end = rest
                .find(|ch: char| ch.is_whitespace())
                .unwrap_or(rest.len());
            (rest[..end].to_string(), &rest[end..])
        };
        out.insert(key, decode_label(&value));
        rest = remainder.trim_start_matches([',', ' ', '\t']);
    }
    out
}

const LANE_PITCH: usize = 4;
const LABEL_GAP: usize = 3;

pub(super) fn render(theme: &Theme, graph: &GitGraph) -> Vec<Line> {
    let n_lanes = graph.lanes.len();
    let glyph_width = (n_lanes.saturating_sub(1)) * LANE_PITCH + 1;
    let mut lines = Vec::new();
    // Header: lane names aligned over their lane columns.
    let header = header_row(theme, &graph.lanes);
    lines.push(header);
    // All lanes are considered open after they appear.
    let mut open = vec![false; n_lanes];
    for row in &graph.rows {
        match row {
            Row::Commit { lane, label } => {
                open[*lane] = true;
                let glyphs = commit_row(&open, *lane);
                lines.push(styled_row(theme, &glyphs, label, glyph_width));
            }
            Row::Branch {
                from_lane,
                new_lane,
            } => {
                open[*from_lane] = true;
                open[*new_lane] = true;
                let glyphs = branch_row(&open, *from_lane, *new_lane);
                lines.push(styled_row(theme, &glyphs, "", glyph_width));
            }
            Row::Merge {
                into_lane,
                from_lane,
                label,
            } => {
                open[*into_lane] = true;
                open[*from_lane] = true;
                let glyphs = merge_row(&open, *into_lane, *from_lane);
                lines.push(styled_row(theme, &glyphs, label, glyph_width));
            }
        }
    }
    lines
}

fn header_row(theme: &Theme, lanes: &[String]) -> Line {
    // Lane names sit above the glyph lanes separated by `LABEL_GAP`
    // spaces so a short lane name next to a longer one stays readable.
    // The glyph lanes below are only one column wide each, so the
    // header row paints its own prose independent of the lane pitch.
    let mut name_line = String::new();
    for (i, name) in lanes.iter().enumerate() {
        if i > 0 {
            name_line.push_str(&" ".repeat(LABEL_GAP));
        }
        name_line.push_str(name);
    }
    vec![Span::raw("  "), theme.fg_span(ThemeColor::Muted, name_line)]
}

fn commit_row(open: &[bool], lane: usize) -> String {
    let mut out = String::new();
    for i in 0..open.len() {
        let glyph = if i == lane {
            '●'
        } else if open[i] {
            '│'
        } else {
            ' '
        };
        out.push(glyph);
        if i + 1 < open.len() {
            out.push_str("   ");
        }
    }
    out
}

fn branch_row(open: &[bool], from_lane: usize, new_lane: usize) -> String {
    let (left, right) = (from_lane.min(new_lane), from_lane.max(new_lane));
    let mut out = String::new();
    for i in 0..open.len() {
        let inside = i > left && i < right;
        let glyph = if i == from_lane {
            '├'
        } else if i == new_lane {
            if new_lane > from_lane {
                '╮'
            } else {
                '╭'
            }
        } else if inside && open[i] {
            // An earlier branch lane crossed by this connector stays visible
            // instead of being overwritten with `─`, so unrelated branches no
            // longer look joined.
            '┼'
        } else if inside {
            '─'
        } else if open[i] {
            '│'
        } else {
            ' '
        };
        out.push(glyph);
        if i + 1 < open.len() {
            out.push_str(if i >= left && i < right {
                "───"
            } else {
                "   "
            });
        }
    }
    out
}

fn merge_row(open: &[bool], into_lane: usize, from_lane: usize) -> String {
    let (left, right) = (into_lane.min(from_lane), into_lane.max(from_lane));
    let mut out = String::new();
    for i in 0..open.len() {
        let inside = i > left && i < right;
        let glyph = if i == into_lane {
            '●'
        } else if i == from_lane {
            if from_lane > into_lane {
                '╯'
            } else {
                '╰'
            }
        } else if inside && open[i] {
            '┼'
        } else if inside {
            '─'
        } else if open[i] {
            '│'
        } else {
            ' '
        };
        out.push(glyph);
        if i + 1 < open.len() {
            out.push_str(if i >= left && i < right {
                "───"
            } else {
                "   "
            });
        }
    }
    out
}

fn styled_row(theme: &Theme, glyphs: &str, label: &str, glyph_width: usize) -> Line {
    let w = crate::width::str_width(glyphs);
    let pad = glyph_width.saturating_sub(w);
    let glyphs_padded = format!("{glyphs}{}", " ".repeat(pad));
    if label.is_empty() {
        vec![
            Span::raw("  "),
            theme.fg_span(ThemeColor::BorderMuted, glyphs_padded),
        ]
    } else {
        vec![
            Span::raw("  "),
            theme.fg_span(ThemeColor::BorderMuted, glyphs_padded),
            Span::raw("   "),
            theme.fg_span(ThemeColor::Text, label.to_string()),
        ]
    }
}
