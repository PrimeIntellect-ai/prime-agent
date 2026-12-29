//! Mermaid diagrams drawn in the terminal: the Factory view's own
//! `stateDiagram-v2` / `flowchart TB` graphs, and the high-value
//! coding-agent chat families (`sequenceDiagram`, `classDiagram`,
//! `erDiagram`, `mindmap`, `pie`, `timeline`, `gitGraph`). Each family
//! has its own small parser + Unicode renderer under `mermaid/`; the
//! top-level enum and dispatcher are here. Diagram types the renderer
//! does not draw (`sankey-beta`, `quadrantChart`, …) answer
//! [`Mermaid::Unsupported`]; chat falls back to the raw code block,
//! Factory view keeps the placeholder notice.

mod class;
mod er;
mod flowchart;
mod gitgraph;
mod label;
mod mindmap;
mod pie;
mod sequence;
mod timeline;

use super::blocks::block_diagram;
use super::diagram::{FactoryState, FactoryTransition};
use crate::theme::{Theme, ThemeColor};
use crate::{Line, Span};

/// One mermaid block: the `stateDiagram` / `flowchart` block-diagram
/// family, each of the new chat families parsed into its own data
/// model, or a diagram type the renderer does not draw.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Mermaid {
    Diagram {
        states: Vec<FactoryState>,
        transitions: Vec<FactoryTransition>,
    },
    Sequence(sequence::SequenceModel),
    Class(class::ClassModel),
    Er(er::ErModel),
    Mindmap(mindmap::Mindmap),
    Pie(pie::Pie),
    Timeline(timeline::Timeline),
    GitGraph(gitgraph::GitGraph),
    /// A type the renderer does not draw, by its type word
    /// (`quadrantChart`, `sankey-beta`, …).
    Unsupported(String),
}

/// The diagram's type word: the first word of the first line that is not
/// blank or a `%%` comment (`stateDiagram-v2`'s `stateDiagram`,
/// `flowchart TB`'s `flowchart`).
fn kind_word(text: &str) -> Option<&str> {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with("%%"))
        .and_then(|line| line.split_whitespace().next())
}

/// Parse one mermaid block. `stateDiagram`, `flowchart`/`graph`, and the
/// seven chat families answer their own parsed variant; any other type
/// answers [`Mermaid::Unsupported`] by its type word, and text with no
/// type word answers `None` (an empty fence renders nothing).
pub(crate) fn parse_mermaid(text: &str) -> Option<Mermaid> {
    let kind = kind_word(text)?;
    if kind.starts_with("stateDiagram") {
        return Some(flowchart::parse_state_diagram(text));
    }
    if kind == "flowchart" || kind == "graph" {
        return Some(flowchart::parse_flowchart(text));
    }
    let parsed = match kind {
        "sequenceDiagram" => sequence::parse(text).map(Mermaid::Sequence),
        "classDiagram" => class::parse(text).map(Mermaid::Class),
        "erDiagram" => er::parse(text).map(Mermaid::Er),
        "mindmap" => mindmap::parse(text).map(Mermaid::Mindmap),
        "pie" => pie::parse(text).map(Mermaid::Pie),
        "timeline" => timeline::parse(text).map(Mermaid::Timeline),
        "gitGraph" | "gitGraph:" => gitgraph::parse(text).map(Mermaid::GitGraph),
        _ => return Some(Mermaid::Unsupported(kind.to_string())),
    };
    // A supported family with no parseable body answers `None` so chat
    // falls back to the raw code block (the Factory view path never
    // observes this: supported families always carry content).
    parsed.or_else(|| Some(Mermaid::Unsupported(kind.to_string())))
}

fn render(theme: &Theme, mermaid: &Mermaid, max_width: Option<usize>) -> Vec<Line> {
    match mermaid {
        Mermaid::Diagram {
            states,
            transitions,
        } => block_diagram(theme, states, transitions, None, None).lines,
        Mermaid::Sequence(model) => sequence::render(theme, model, max_width),
        Mermaid::Class(model) => class::render(theme, model, max_width),
        Mermaid::Er(model) => er::render(theme, model, max_width),
        Mermaid::Mindmap(model) => mindmap::render(theme, model),
        Mermaid::Pie(model) => pie::render(theme, model, max_width),
        Mermaid::Timeline(model) => timeline::render(theme, model),
        Mermaid::GitGraph(model) => gitgraph::render(theme, model),
        Mermaid::Unsupported(_) => Vec::new(),
    }
}

/// One mermaid block's rows in the Factory file view: the parsed diagram
/// painted through its renderer, the one-line placeholder for a type the
/// renderer does not draw, and nothing for a block with no graph.
/// Mermaid source text never reaches the rows.
pub(super) fn mermaid_block_lines(theme: &Theme, text: &str) -> Vec<Line> {
    if text.len() > MAX_MERMAID_SOURCE_BYTES {
        return vec![vec![
            Span::raw("  "),
            theme.fg_span(ThemeColor::Muted, "[mermaid block too large]".to_string()),
        ]];
    }
    match parse_mermaid(text) {
        Some(Mermaid::Unsupported(kind)) => vec![vec![
            Span::raw("  "),
            theme.fg_span(ThemeColor::Muted, format!("[mermaid {kind} not rendered]")),
        ]],
        Some(mermaid) => render(theme, &mermaid, None),
        None => Vec::new(),
    }
}

/// Upper bounds for Mermaid diagrams so oversized or adversarial LLM fences
/// cannot allocate gigabytes of padding before per-line truncation runs. The
/// chat path falls back to the raw code block; the Factory path shows a
/// one-line notice.
const MAX_MERMAID_SOURCE_BYTES: usize = 16 * 1024;
const MAX_CHAT_MERMAID_STATES: usize = 48;
const MAX_CHAT_MERMAID_TRANSITIONS: usize = 96;

/// Chat-markdown mermaid: the SAME parser + renderer the factory view
/// uses, returning `Some(lines)` only when the fence parses to a
/// supported diagram, the renderer paints at least one line, and every
/// line fits in `width` (an exact `== width` fit renders; `> width`
/// falls back so the box borders never wrap into gibberish).
/// Unparseable, unsupported, or empty fences answer `None` so chat
/// renders the raw code block instead of the factory view's
/// `[mermaid ... not rendered]` placeholder.
pub(crate) fn chat_mermaid_lines(theme: &Theme, text: &str, width: usize) -> Option<Vec<Line>> {
    if text.len() > MAX_MERMAID_SOURCE_BYTES {
        return None;
    }
    let mermaid = parse_mermaid(text)?;
    if matches!(mermaid, Mermaid::Unsupported(_)) {
        return None;
    }
    let lines = match &mermaid {
        Mermaid::Diagram {
            states,
            transitions,
        } => {
            if states.is_empty()
                || states.len() > MAX_CHAT_MERMAID_STATES
                || transitions.len() > MAX_CHAT_MERMAID_TRANSITIONS
            {
                return None;
            }
            let diagram = block_diagram(theme, states, transitions, None, None);
            if diagram.too_large {
                return None;
            }
            diagram.lines
        }
        _ => render(theme, &mermaid, Some(width)),
    };
    if lines.is_empty() {
        return None;
    }
    if lines
        .iter()
        .any(|line| crate::width::line_width(line) > width)
    {
        return None;
    }
    Some(lines)
}

/// One rendered piece of a Markdown file: prose, or a `` ```mermaid `` fence.
pub(super) enum FileSegment {
    Text(String),
    Mermaid(String),
}

/// Split a Markdown file on its `` ```mermaid `` blocks, read by the same
/// block parse `render_markdown` renders the prose with: each block is one
/// diagram, and the source around them is prose.
pub(super) fn split_mermaid_fences(text: &str) -> Vec<FileSegment> {
    let lines: Vec<&str> = text.lines().collect();
    let mut segments = Vec::new();
    let mut prose_from = 0;
    for (range, code) in crate::markdown::fenced_code_blocks(text, "mermaid") {
        push_prose(&mut segments, &lines[prose_from..range.start]);
        segments.push(FileSegment::Mermaid(code));
        prose_from = range.end;
    }
    push_prose(&mut segments, &lines[prose_from..]);
    segments
}

/// Prose lines join the split as one segment, unless they are all blank.
fn push_prose(segments: &mut Vec<FileSegment>, lines: &[&str]) {
    if lines.iter().all(|line| line.trim().is_empty()) {
        return;
    }
    let mut prose = String::new();
    for line in lines {
        prose.push_str(line);
        prose.push('\n');
    }
    segments.push(FileSegment::Text(prose));
}

#[cfg(test)]
mod tests;
