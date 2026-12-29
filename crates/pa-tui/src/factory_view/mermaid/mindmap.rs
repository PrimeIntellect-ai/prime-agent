//! `mindmap` — an indented tree. Shapes (`root((Title))`, `[rect]`,
//! `(round)`, `((circle))`, `[(db)]`, `{{hex}}`) collapse to the text
//! label; the tree is drawn with Unicode box-drawing characters.

use super::label::decode_label;
use crate::theme::{Theme, ThemeColor};
use crate::{Line, Span};

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Mindmap {
    root: Node,
}

#[derive(Debug, Clone, PartialEq)]
struct Node {
    label: String,
    children: Vec<Node>,
}

pub(super) fn parse(text: &str) -> Option<Mindmap> {
    let mut entries: Vec<(usize, String)> = Vec::new();
    let mut past_header = false;
    for raw in text.lines() {
        let trimmed = raw.trim();
        if !past_header {
            if trimmed.starts_with("mindmap") {
                past_header = true;
            }
            continue;
        }
        if trimmed.is_empty() || trimmed.starts_with("%%") {
            continue;
        }
        let indent = raw.chars().take_while(|ch| ch.is_whitespace()).count();
        entries.push((indent, extract_label(trimmed)));
    }
    if entries.is_empty() {
        return None;
    }
    let root_indent = entries[0].0;
    let root_label = entries[0].1.clone();
    let mut root = Node {
        label: root_label,
        children: Vec::new(),
    };
    // Open-ancestor stack: each entry is `(indent, path-from-root)` of
    // the ancestor at that depth. The root itself sits at depth 0 with
    // an empty path.
    let mut stack: Vec<(usize, Vec<usize>)> = vec![(root_indent, Vec::new())];
    for (indent, label) in entries.into_iter().skip(1) {
        while stack.len() > 1 && indent <= stack.last().unwrap().0 {
            stack.pop();
        }
        let (_, parent_path) = stack.last().unwrap().clone();
        let parent = walk_mut(&mut root, &parent_path);
        parent.children.push(Node {
            label,
            children: Vec::new(),
        });
        let mut child_path = parent_path.clone();
        child_path.push(parent.children.len() - 1);
        stack.push((indent, child_path));
    }
    Some(Mindmap { root })
}

fn walk_mut<'a>(node: &'a mut Node, path: &[usize]) -> &'a mut Node {
    let mut cursor = node;
    for &step in path {
        cursor = &mut cursor.children[step];
    }
    cursor
}

/// Shape wrappers (`root((X))`, `(X)`, `[X]`, `[(X)]`, `((X))`, `{{X}}`)
/// collapse to the text label inside; the wrapper picks the deepest
/// match first (`((X))` before `(X)`).
fn extract_label(text: &str) -> String {
    for (open, close) in [("((", "))"), ("[(", ")]"), ("([", "])"), ("{{", "}}")] {
        if let Some(inner) = strip_paired(text, open, close) {
            return decode_label(inner.trim().trim_matches('"'));
        }
    }
    for (open, close) in [("[", "]"), ("(", ")"), ("{", "}")] {
        if let Some(inner) = strip_paired(text, open, close) {
            return decode_label(inner.trim().trim_matches('"'));
        }
    }
    decode_label(text.trim().trim_matches('"'))
}

fn strip_paired(text: &str, open: &str, close: &str) -> Option<String> {
    let at = text.find(open)?;
    let after = &text[at + open.len()..];
    let end = after.rfind(close)?;
    Some(after[..end].to_string())
}

pub(super) fn render(theme: &Theme, map: &Mindmap) -> Vec<Line> {
    let mut lines = Vec::new();
    lines.push(vec![
        Span::raw("  "),
        theme.fg_span(ThemeColor::Accent, "● ".to_string()),
        theme.fg_span(ThemeColor::Text, map.root.label.clone()),
    ]);
    let n = map.root.children.len();
    for (i, child) in map.root.children.iter().enumerate() {
        render_subtree(theme, child, &[], i + 1 == n, &mut lines);
    }
    lines
}

fn render_subtree(theme: &Theme, node: &Node, trunk: &[bool], last: bool, lines: &mut Vec<Line>) {
    let mut prefix = String::new();
    for carry in trunk {
        prefix.push_str(if *carry { "│   " } else { "    " });
    }
    prefix.push_str(if last { "└── " } else { "├── " });
    lines.push(vec![
        Span::raw("  "),
        theme.fg_span(ThemeColor::BorderMuted, prefix),
        theme.fg_span(ThemeColor::Text, node.label.clone()),
    ]);
    let mut nested = trunk.to_vec();
    nested.push(!last);
    let n = node.children.len();
    for (i, child) in node.children.iter().enumerate() {
        render_subtree(theme, child, &nested, i + 1 == n, lines);
    }
}
