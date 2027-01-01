//! `sequenceDiagram` — participants and actors (explicit `participant`
//! declarations and implicit sightings in messages), `autonumber`,
//! messages with solid/dashed heads and async/x variants, self-messages,
//! `Note left of`, `Note right of`, `Note over`, and the control frames
//! (`loop`, `alt`/`else`, `opt`, `par`/`and`, `rect`, `critical`,
//! `break`). Frames render as full-width horizontal rules with the
//! frame label; messages render as labeled horizontal arrows between
//! participant lifelines.

use super::label::decode_label;
use crate::theme::{Theme, ThemeColor};
use crate::{Line, Span};

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SequenceModel {
    participants: Vec<Participant>,
    events: Vec<Event>,
    autonumber: bool,
}

#[derive(Debug, Clone, PartialEq)]
struct Participant {
    id: String,
    display: String,
    actor: bool,
}

#[derive(Debug, Clone, PartialEq)]
enum Event {
    Message {
        from: String,
        to: String,
        arrow: ArrowStyle,
        text: String,
    },
    Note {
        placement: NotePlace,
        text: String,
    },
    FrameOpen {
        kind: &'static str,
        label: String,
    },
    FrameElse {
        keyword: &'static str,
        label: String,
    },
    FrameEnd,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum ArrowStyle {
    SolidOpen,    // ->
    SolidClosed,  // ->>
    DashedOpen,   // -->
    DashedClosed, // -->>
    SolidCross,   // -x
    DashedCross,  // --x
    SolidAsync,   // -)
    DashedAsync,  // --)
}

impl ArrowStyle {
    fn head_right(self) -> &'static str {
        match self {
            ArrowStyle::SolidOpen | ArrowStyle::DashedOpen => ">",
            ArrowStyle::SolidClosed | ArrowStyle::DashedClosed => "▶",
            ArrowStyle::SolidCross | ArrowStyle::DashedCross => "✗",
            ArrowStyle::SolidAsync | ArrowStyle::DashedAsync => "⇢",
        }
    }
    fn head_left(self) -> &'static str {
        match self {
            ArrowStyle::SolidOpen | ArrowStyle::DashedOpen => "<",
            ArrowStyle::SolidClosed | ArrowStyle::DashedClosed => "◀",
            ArrowStyle::SolidCross | ArrowStyle::DashedCross => "✗",
            ArrowStyle::SolidAsync | ArrowStyle::DashedAsync => "⇠",
        }
    }
    fn dashed(self) -> bool {
        matches!(
            self,
            ArrowStyle::DashedOpen
                | ArrowStyle::DashedClosed
                | ArrowStyle::DashedCross
                | ArrowStyle::DashedAsync
        )
    }
}

#[derive(Debug, Clone, PartialEq)]
enum NotePlace {
    Left(String),
    Right(String),
    Over(Vec<String>),
}

const ARROWS: &[(&str, ArrowStyle)] = &[
    ("-->>", ArrowStyle::DashedClosed),
    ("->>", ArrowStyle::SolidClosed),
    ("-->", ArrowStyle::DashedOpen),
    ("->", ArrowStyle::SolidOpen),
    ("--x", ArrowStyle::DashedCross),
    ("-x", ArrowStyle::SolidCross),
    ("--)", ArrowStyle::DashedAsync),
    ("-)", ArrowStyle::SolidAsync),
];

pub(super) fn parse(text: &str) -> Option<SequenceModel> {
    let mut participants: Vec<Participant> = Vec::new();
    let mut events: Vec<Event> = Vec::new();
    let mut autonumber = false;
    let mut past_header = false;
    for raw in text.lines() {
        let line = raw.trim();
        if !past_header {
            if line.starts_with("sequenceDiagram") {
                past_header = true;
            }
            continue;
        }
        if line.is_empty() || line.starts_with("%%") {
            continue;
        }
        if line == "autonumber" {
            autonumber = true;
            continue;
        }
        if let Some(rest) = line.strip_prefix("participant ") {
            add_participant(&mut participants, rest, false);
            continue;
        }
        if let Some(rest) = line.strip_prefix("actor ") {
            add_participant(&mut participants, rest, true);
            continue;
        }
        if let Some(note) = line
            .strip_prefix("Note ")
            .or_else(|| line.strip_prefix("note "))
        {
            if let Some(event) = parse_note(note) {
                events.push(event);
            }
            continue;
        }
        if let Some(event) = parse_frame(line) {
            events.push(event);
            continue;
        }
        if let Some(event) = parse_message(line, &mut participants) {
            events.push(event);
        }
    }
    (!events.is_empty()).then_some(SequenceModel {
        participants,
        events,
        autonumber,
    })
}

fn add_participant(list: &mut Vec<Participant>, rest: &str, actor: bool) {
    let (id, display) = if let Some((id, label)) = rest.split_once(" as ") {
        (id.trim().to_string(), decode_label(label.trim()))
    } else {
        let name = decode_label(rest.trim());
        (name.clone(), name)
    };
    if id.is_empty() {
        return;
    }
    if let Some(existing) = list.iter_mut().find(|p| p.id == id) {
        // A later `participant`/`actor` declaration fills in the alias
        // and actor marker that an implicit earlier sighting missed.
        if display != id {
            existing.display = display;
        }
        existing.actor = existing.actor || actor;
        return;
    }
    list.push(Participant { id, display, actor });
}

fn ensure_participant(list: &mut Vec<Participant>, id: &str) {
    if list.iter().any(|p| p.id == id) {
        return;
    }
    list.push(Participant {
        id: id.to_string(),
        display: id.to_string(),
        actor: false,
    });
}

fn parse_note(rest: &str) -> Option<Event> {
    let (place, body) = rest.split_once(':')?;
    let text = decode_label(body.trim());
    let place = place.trim();
    if let Some(name) = place.strip_prefix("left of ") {
        return Some(Event::Note {
            placement: NotePlace::Left(name.trim().to_string()),
            text,
        });
    }
    if let Some(name) = place.strip_prefix("right of ") {
        return Some(Event::Note {
            placement: NotePlace::Right(name.trim().to_string()),
            text,
        });
    }
    if let Some(names) = place.strip_prefix("over ") {
        let parts: Vec<String> = names
            .split(',')
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty())
            .collect();
        return Some(Event::Note {
            placement: NotePlace::Over(parts),
            text,
        });
    }
    None
}

fn parse_frame(line: &str) -> Option<Event> {
    for kind in ["loop", "alt", "opt", "par", "rect", "critical", "break"] {
        if line == kind {
            return Some(Event::FrameOpen {
                kind,
                label: String::new(),
            });
        }
        if let Some(rest) = line.strip_prefix(&format!("{kind} ")) {
            return Some(Event::FrameOpen {
                kind,
                label: decode_label(rest.trim()),
            });
        }
    }
    if line == "end" {
        return Some(Event::FrameEnd);
    }
    for keyword in ["else", "and"] {
        if line == keyword {
            return Some(Event::FrameElse {
                keyword,
                label: String::new(),
            });
        }
        if let Some(rest) = line.strip_prefix(&format!("{keyword} ")) {
            return Some(Event::FrameElse {
                keyword,
                label: decode_label(rest.trim()),
            });
        }
    }
    None
}

/// Split a message line into `(head, label)` at the first `:` that is not
/// inside a `"..."` quoted participant id. The trimmed label is returned as
/// the body; a line without a label gives an empty body.
fn split_label_outside_quotes(line: &str) -> (&str, &str) {
    let mut in_quote = false;
    for (i, ch) in line.char_indices() {
        match ch {
            '"' => in_quote = !in_quote,
            ':' if !in_quote => return (&line[..i], line[i + 1..].trim()),
            _ => {}
        }
    }
    (line, "")
}

fn parse_message(line: &str, participants: &mut Vec<Participant>) -> Option<Event> {
    // The arrow sits between `from` and `to`, before any `: label`;
    // matching it only in `head` (and picking the leftmost occurrence,
    // longest arrow on ties) keeps a label like `: deprecated -->` from
    // being read as the message arrow instead of the real one. The
    // split skips `:` inside a `"..."`-quoted participant id so an id
    // like `"user:1"` is not cut in two.
    let (head, body) = split_label_outside_quotes(line);
    let (at, arrow_text, arrow) = ARROWS
        .iter()
        .filter_map(|(text, style)| head.find(*text).map(|at| (at, *text, *style)))
        .min_by_key(|(at, text, _)| (*at, std::cmp::Reverse(text.len())))?;
    let from = strip_activation(head[..at].trim()).trim().to_string();
    let to = strip_activation(head[at + arrow_text.len()..].trim())
        .trim()
        .to_string();
    if from.is_empty() || to.is_empty() {
        return None;
    }
    ensure_participant(participants, &from);
    ensure_participant(participants, &to);
    Some(Event::Message {
        from,
        to,
        arrow,
        text: decode_label(body),
    })
}

/// Truncate `text` to at most `width` display columns, honoring multi-column
/// characters so a `👤` or CJK glyph is not split mid-cell.
fn clip_to_width(text: &str, width: usize) -> String {
    let mut used = 0_usize;
    let mut out = String::new();
    for ch in text.chars() {
        let w = crate::width::char_width(ch);
        if used + w > width {
            break;
        }
        out.push(ch);
        used += w;
    }
    out
}

fn strip_activation(text: &str) -> &str {
    let mut text = text.trim();
    while let Some(stripped) = text.strip_prefix('+').or_else(|| text.strip_prefix('-')) {
        text = stripped.trim_start();
    }
    while let Some(stripped) = text.strip_suffix('+').or_else(|| text.strip_suffix('-')) {
        text = stripped.trim_end();
    }
    text
}

// --- Rendering ---

/// One row of a sequence diagram painted on a display-column grid.
/// `None` cells mark trailing columns of wide (2-col) characters like `👤`.
struct RowCanvas {
    cells: Vec<Option<(char, ThemeColor)>>,
}

impl RowCanvas {
    fn new(width: usize) -> Self {
        Self {
            cells: vec![Some((' ', ThemeColor::BorderMuted)); width],
        }
    }

    fn put_char(&mut self, col: usize, ch: char, color: ThemeColor) {
        if col < self.cells.len() {
            self.cells[col] = Some((ch, color));
        }
    }

    fn put_str(&mut self, mut col: usize, text: &str, color: ThemeColor) {
        for ch in text.chars() {
            let w = crate::width::char_width(ch);
            if w == 0 || col >= self.cells.len() {
                continue;
            }
            if col + w > self.cells.len() {
                break;
            }
            self.cells[col] = Some((ch, color));
            for k in 1..w {
                self.cells[col + k] = None;
            }
            col += w;
        }
    }

    fn draw_lifelines(&mut self, layout: &Layout) {
        for &c in &layout.centers {
            self.put_char(c, '│', ThemeColor::BorderMuted);
        }
    }

    fn draw_frame_walls(&mut self, layout: &Layout, open_frames: usize) {
        for depth in 0..open_frames.min(layout.max_frame_depth) {
            let (left, right) = layout.frame_bounds(depth);
            self.put_char(left, '│', ThemeColor::BorderMuted);
            self.put_char(right, '│', ThemeColor::BorderMuted);
        }
    }

    fn into_line(self, theme: &Theme, margin: usize) -> Line {
        let mut spans: Line = Vec::new();
        if margin > 0 {
            spans.push(Span::raw(" ".repeat(margin)));
        }
        let mut run_color: Option<ThemeColor> = None;
        let mut run_text = String::new();
        for cell in self.cells {
            let Some((ch, color)) = cell else {
                continue;
            };
            if ch == ' ' && run_text.is_empty() {
                run_color = None;
                run_text.push(' ');
                continue;
            }
            if run_color == Some(color) || (ch == ' ' && run_color.is_none()) {
                run_text.push(ch);
            } else {
                if !run_text.is_empty() {
                    let flushed = std::mem::take(&mut run_text);
                    spans.push(match run_color {
                        Some(c) => theme.fg_span(c, flushed),
                        None => Span::raw(flushed),
                    });
                }
                run_color = if ch == ' ' { None } else { Some(color) };
                run_text.push(ch);
            }
        }
        if !run_text.is_empty() {
            let trimmed = run_text.trim_end_matches(' ');
            if !trimmed.is_empty() {
                spans.push(match run_color {
                    Some(c) => theme.fg_span(c, trimmed.to_string()),
                    None => Span::raw(trimmed.to_string()),
                });
            }
        }
        spans
    }
}

pub(super) fn render(theme: &Theme, model: &SequenceModel, max_width: Option<usize>) -> Vec<Line> {
    if model.participants.is_empty() {
        return Vec::new();
    }
    let layout = build_layout(model, max_width);
    let mut lines = Vec::new();
    lines.extend(render_participant_row(theme, model, &layout));
    lines.push(lifeline_row(theme, &layout, 0));

    let mut message_seq = 1_usize;
    let mut open_frames = 0_usize;
    for event in &model.events {
        match event {
            Event::Message {
                from,
                to,
                arrow,
                text,
            } => {
                let label = if model.autonumber {
                    let numbered = format!("{message_seq}. {text}");
                    message_seq += 1;
                    numbered
                } else {
                    text.clone()
                };
                lines.extend(render_message(
                    theme,
                    model,
                    &layout,
                    open_frames,
                    from,
                    to,
                    *arrow,
                    &label,
                ));
            }
            Event::Note { placement, text } => {
                lines.extend(render_note(
                    theme,
                    model,
                    &layout,
                    open_frames,
                    placement,
                    text,
                ));
            }
            Event::FrameOpen { kind, label } => {
                let depth = open_frames;
                let display_label = clean_frame_label(kind, label);
                lines.push(render_frame_open(
                    theme,
                    &layout,
                    depth,
                    kind,
                    display_label,
                ));
                open_frames += 1;
            }
            Event::FrameElse { keyword, label } => {
                let depth = open_frames.saturating_sub(1);
                lines.push(render_frame_else(theme, &layout, depth, keyword, label));
            }
            Event::FrameEnd => {
                open_frames = open_frames.saturating_sub(1);
                lines.push(render_frame_end(theme, &layout, open_frames));
            }
        }
    }
    // Close with one clean lifeline tail so the final message/self-loop never
    // looks clipped against the bottom edge.
    lines.push(lifeline_row(theme, &layout, 0));
    lines
}

/// Mermaid `rect rgb(200, 220, 255)` passes a CSS background color; omit the
/// raw color string in terminal Unicode frames so it reads cleanly.
fn clean_frame_label<'a>(kind: &str, label: &'a str) -> &'a str {
    if kind == "rect" {
        let trimmed = label.trim();
        let lower = trimmed.to_ascii_lowercase();
        if lower.starts_with("rgb(") || lower.starts_with("rgba(") || lower.starts_with('#') {
            return "";
        }
    }
    label
}

/// Layout plan: each participant's center column, box widths, nested frame
/// padding, and total painted diagram width.
struct Layout {
    margin: usize,
    max_frame_depth: usize,
    centers: Vec<usize>,
    box_widths: Vec<usize>,
    total: usize,
}

impl Layout {
    fn frame_bounds(&self, depth: usize) -> (usize, usize) {
        let inset = depth * 2;
        let left = inset.min(self.total.saturating_sub(2));
        let right = self.total.saturating_sub(1 + inset).max(left + 1);
        (left, right)
    }
}

const MARGIN: usize = 2;
const GAP: usize = 3;
const MAX_GAP: usize = 24;
const MIN_LANE: usize = 10;
const MAX_TRACKED_FRAME_DEPTH: usize = 6;

fn max_nesting_depth(events: &[Event]) -> usize {
    let mut current = 0_usize;
    let mut max_depth = 0_usize;
    for event in events {
        match event {
            Event::FrameOpen { .. } => {
                current += 1;
                max_depth = max_depth.max(current);
            }
            Event::FrameEnd => {
                current = current.saturating_sub(1);
            }
            _ => {}
        }
    }
    max_depth.min(MAX_TRACKED_FRAME_DEPTH)
}

fn build_layout(model: &SequenceModel, max_width: Option<usize>) -> Layout {
    let max_frame_depth = max_nesting_depth(&model.events);
    let frame_pad = max_frame_depth * 2;
    let widths: Vec<usize> = model
        .participants
        .iter()
        .map(|p| {
            let text = crate::width::str_width(&p.display);
            // `"👤 "` occupies 3 display columns (2-col emoji + space).
            let actor = if p.actor { 3 } else { 0 };
            (text + 4 + actor).max(MIN_LANE)
        })
        .collect();
    let auto_prefix = if model.autonumber {
        let count = model
            .events
            .iter()
            .filter(|event| matches!(event, Event::Message { .. }))
            .count();
        format!("{count}. ").len()
    } else {
        0
    };
    let message_widths = max_message_widths(model, &widths, auto_prefix);
    let box_widths: Vec<usize> = widths
        .iter()
        .zip(message_widths.iter())
        .map(|(a, b)| (*a).max(*b))
        .collect();
    let gap_count = box_widths.len().saturating_sub(1);
    let sum_boxes: usize = box_widths.iter().sum();
    let gap = match (max_width, gap_count) {
        (Some(avail), gaps) if gaps > 0 => {
            let target = avail.saturating_sub(MARGIN + frame_pad * 2);
            if target >= sum_boxes + gaps {
                ((target - sum_boxes) / gaps).clamp(1, MAX_GAP)
            } else {
                1
            }
        }
        _ => GAP,
    };
    let mut centers = Vec::with_capacity(box_widths.len());
    let mut cursor = frame_pad;
    for width in &box_widths {
        let center = cursor + width / 2;
        centers.push(center);
        cursor += width + gap;
    }
    let inner_end = cursor.saturating_sub(gap);
    let total = inner_end + frame_pad;
    Layout {
        margin: MARGIN,
        max_frame_depth,
        centers,
        box_widths,
        total,
    }
}

/// Widen each lane so its message labels, self-message labels, and
/// adjacent `Note` boxes fit without overflowing into neighboring
/// lifelines.
fn max_message_widths(model: &SequenceModel, base: &[usize], auto_prefix: usize) -> Vec<usize> {
    let mut widths = base.to_vec();
    for event in &model.events {
        match event {
            Event::Message { from, to, text, .. } => {
                let Some(from_idx) = model.participants.iter().position(|p| &p.id == from) else {
                    continue;
                };
                let Some(to_idx) = model.participants.iter().position(|p| &p.id == to) else {
                    continue;
                };
                let label_w = crate::width::str_width(text) + auto_prefix;
                if from_idx == to_idx {
                    // A self-message paints `├─╮` then the label starting at
                    // `center + 6`; reserving `2 * (label + 6)` keeps the
                    // label inside its own lane instead of clipping off the
                    // right edge or bleeding into the next lane.
                    widths[from_idx] = widths[from_idx].max(2 * (label_w + 6));
                } else {
                    let idx = from_idx.max(to_idx);
                    widths[idx] = widths[idx].max(label_w + 6);
                }
            }
            Event::Note { placement, text } => {
                let text_w = crate::width::str_width(text);
                match placement {
                    NotePlace::Right(name) => {
                        if let Some(idx) = model.participants.iter().position(|p| &p.id == name) {
                            // The note anchors at `center + 2` and extends by
                            // `label + 3`; doubling keeps the right half of
                            // the lane large enough for it.
                            widths[idx] = widths[idx].max(2 * (text_w + 6));
                        }
                    }
                    NotePlace::Left(name) => {
                        if let Some(idx) = model.participants.iter().position(|p| &p.id == name) {
                            widths[idx] = widths[idx].max(2 * (text_w + 5));
                        }
                    }
                    NotePlace::Over(names) => {
                        let positions: Vec<usize> = names
                            .iter()
                            .filter_map(|n| model.participants.iter().position(|p| &p.id == n))
                            .collect();
                        if let (Some(&first), Some(&last)) =
                            (positions.iter().min(), positions.iter().max())
                        {
                            // A multi-lane `Note over` relies on the gaps
                            // between lanes to widen the span; a single-lane
                            // `Note over` only has its own lane to grow into.
                            if first == last {
                                widths[first] = widths[first].max(text_w + 6);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    widths
}

fn render_participant_row(theme: &Theme, model: &SequenceModel, layout: &Layout) -> Vec<Line> {
    let mut top = RowCanvas::new(layout.total);
    let mut mid = RowCanvas::new(layout.total);
    let mut bot = RowCanvas::new(layout.total);
    for (i, p) in model.participants.iter().enumerate() {
        let width = layout.box_widths[i];
        let center = layout.centers[i];
        let start = center.saturating_sub(width / 2);
        let inner = width.saturating_sub(2);
        let name = format!("{}{}", if p.actor { "👤 " } else { "" }, p.display);
        let name_width = crate::width::str_width(&name);
        let left_pad = inner.saturating_sub(name_width) / 2;

        top.put_char(start, '╭', ThemeColor::BorderMuted);
        for c in 0..inner {
            top.put_char(start + 1 + c, '─', ThemeColor::BorderMuted);
        }
        top.put_char(start + width - 1, '╮', ThemeColor::BorderMuted);

        mid.put_char(start, '│', ThemeColor::BorderMuted);
        mid.put_str(start + 1 + left_pad, &name, ThemeColor::Accent);
        mid.put_char(start + width - 1, '│', ThemeColor::BorderMuted);

        bot.put_char(start, '╰', ThemeColor::BorderMuted);
        for c in 0..inner {
            bot.put_char(start + 1 + c, '─', ThemeColor::BorderMuted);
        }
        bot.put_char(start + width - 1, '╯', ThemeColor::BorderMuted);
    }
    vec![
        top.into_line(theme, layout.margin),
        mid.into_line(theme, layout.margin),
        bot.into_line(theme, layout.margin),
    ]
}

fn lifeline_row(theme: &Theme, layout: &Layout, open_frames: usize) -> Line {
    let mut row = RowCanvas::new(layout.total);
    row.draw_lifelines(layout);
    row.draw_frame_walls(layout, open_frames);
    row.into_line(theme, layout.margin)
}

#[allow(clippy::too_many_arguments)]
fn render_message(
    theme: &Theme,
    model: &SequenceModel,
    layout: &Layout,
    open_frames: usize,
    from: &str,
    to: &str,
    arrow: ArrowStyle,
    label: &str,
) -> Vec<Line> {
    let Some(from_idx) = model.participants.iter().position(|p| p.id == from) else {
        return Vec::new();
    };
    let Some(to_idx) = model.participants.iter().position(|p| p.id == to) else {
        return Vec::new();
    };
    if from_idx == to_idx {
        return render_self_message(theme, layout, open_frames, from_idx, arrow, label);
    }
    let from_c = layout.centers[from_idx];
    let to_c = layout.centers[to_idx];
    let (left, right, head_right) = if from_c < to_c {
        (from_c, to_c, true)
    } else {
        (to_c, from_c, false)
    };

    let mut out = Vec::new();
    // Label sits cleanly centered on its own row above the arrow so text never
    // collides with lifelines or arrowheads.
    if !label.is_empty() {
        let mut label_row = RowCanvas::new(layout.total);
        label_row.draw_lifelines(layout);
        label_row.draw_frame_walls(layout, open_frames);
        let label_w = crate::width::str_width(label);
        let span = right.saturating_sub(left).saturating_sub(1);
        let start = if label_w < span {
            left + 1 + (span - label_w) / 2
        } else {
            left + 1
        };
        label_row.put_str(start, label, ThemeColor::Text);
        out.push(label_row.into_line(theme, layout.margin));
    }

    let mut arrow_row = RowCanvas::new(layout.total);
    arrow_row.draw_lifelines(layout);
    arrow_row.draw_frame_walls(layout, open_frames);
    let dash = if arrow.dashed() { '╌' } else { '─' };
    for col in (left + 1)..right {
        arrow_row.put_char(col, dash, ThemeColor::Accent);
    }
    if head_right {
        arrow_row.put_char(left, '├', ThemeColor::BorderMuted);
        if let Some(head) = arrow.head_right().chars().next() {
            arrow_row.put_char(right.saturating_sub(1), head, ThemeColor::Accent);
        }
        arrow_row.put_char(right, '│', ThemeColor::BorderMuted);
    } else {
        arrow_row.put_char(left, '│', ThemeColor::BorderMuted);
        if let Some(head) = arrow.head_left().chars().next() {
            arrow_row.put_char(left + 1, head, ThemeColor::Accent);
        }
        arrow_row.put_char(right, '┤', ThemeColor::BorderMuted);
    }
    out.push(arrow_row.into_line(theme, layout.margin));
    out
}

fn render_self_message(
    theme: &Theme,
    layout: &Layout,
    open_frames: usize,
    idx: usize,
    arrow: ArrowStyle,
    label: &str,
) -> Vec<Line> {
    let dash = if arrow.dashed() { '╌' } else { '─' };
    let center = layout.centers[idx];
    let elbow = (center + 4).min(layout.total.saturating_sub(1));

    let mut top = RowCanvas::new(layout.total);
    let mut bot = RowCanvas::new(layout.total);
    top.draw_lifelines(layout);
    top.draw_frame_walls(layout, open_frames);
    bot.draw_lifelines(layout);
    bot.draw_frame_walls(layout, open_frames);

    top.put_char(center, '├', ThemeColor::BorderMuted);
    for col in (center + 1)..elbow {
        top.put_char(col, dash, ThemeColor::Accent);
    }
    top.put_char(elbow, '╮', ThemeColor::Accent);
    if !label.is_empty() && elbow + 2 < layout.total {
        let max_w = layout.total - (elbow + 2);
        top.put_str(elbow + 2, &clip_to_width(label, max_w), ThemeColor::Text);
    }

    bot.put_char(center, '│', ThemeColor::BorderMuted);
    if let Some(head) = arrow.head_left().chars().next() {
        bot.put_char(center + 1, head, ThemeColor::Accent);
    }
    for col in (center + 2)..elbow {
        bot.put_char(col, dash, ThemeColor::Accent);
    }
    bot.put_char(elbow, '╯', ThemeColor::Accent);

    vec![
        top.into_line(theme, layout.margin),
        bot.into_line(theme, layout.margin),
    ]
}

fn render_note(
    theme: &Theme,
    model: &SequenceModel,
    layout: &Layout,
    open_frames: usize,
    placement: &NotePlace,
    text: &str,
) -> Vec<Line> {
    let label_width = crate::width::str_width(text);
    let inner_bound_right = if open_frames > 0 {
        layout.frame_bounds(open_frames - 1).1.saturating_sub(1)
    } else {
        layout.total.saturating_sub(1)
    };
    let (anchor_left, anchor_right) = match placement {
        NotePlace::Left(name) => {
            let Some(idx) = model.participants.iter().position(|p| &p.id == name) else {
                return Vec::new();
            };
            let right = layout.centers[idx].saturating_sub(2);
            let left = right.saturating_sub(label_width + 3);
            (left, right)
        }
        NotePlace::Right(name) => {
            let Some(idx) = model.participants.iter().position(|p| &p.id == name) else {
                return Vec::new();
            };
            let left = layout.centers[idx] + 2;
            let right = (left + label_width + 3).min(inner_bound_right);
            (left, right)
        }
        NotePlace::Over(names) => {
            let positions: Vec<usize> = names
                .iter()
                .filter_map(|n| model.participants.iter().position(|p| &p.id == n))
                .map(|i| layout.centers[i])
                .collect();
            if positions.is_empty() {
                return Vec::new();
            }
            let min = *positions.iter().min().unwrap();
            let max = *positions.iter().max().unwrap();
            let span = (max - min).max(label_width + 4);
            let center = usize::midpoint(min, max);
            let left = center.saturating_sub(span / 2);
            let right = (left + span).min(inner_bound_right);
            (left, right)
        }
    };
    if anchor_right <= anchor_left + 1 {
        return Vec::new();
    }
    let inner = anchor_right - anchor_left - 1;
    // When the box has been clamped by a frame wall or the canvas edge,
    // truncate the text to the inner width so it does not paint past the
    // right border into lifelines or neighboring cells.
    let clipped = clip_to_width(text, inner);
    let clipped_width = crate::width::str_width(&clipped);
    let left_pad = inner.saturating_sub(clipped_width) / 2;

    let mut top = RowCanvas::new(layout.total);
    let mut mid = RowCanvas::new(layout.total);
    let mut bot = RowCanvas::new(layout.total);
    for canvas in [&mut top, &mut mid, &mut bot] {
        canvas.draw_lifelines(layout);
        canvas.draw_frame_walls(layout, open_frames);
    }

    top.put_char(anchor_left, '╭', ThemeColor::BorderMuted);
    for col in (anchor_left + 1)..anchor_right {
        top.put_char(col, '─', ThemeColor::BorderMuted);
    }
    top.put_char(anchor_right, '╮', ThemeColor::BorderMuted);

    mid.put_char(anchor_left, '│', ThemeColor::BorderMuted);
    for col in (anchor_left + 1)..anchor_right {
        mid.put_char(col, ' ', ThemeColor::Text);
    }
    mid.put_str(anchor_left + 1 + left_pad, &clipped, ThemeColor::Text);
    mid.put_char(anchor_right, '│', ThemeColor::BorderMuted);

    bot.put_char(anchor_left, '╰', ThemeColor::BorderMuted);
    for col in (anchor_left + 1)..anchor_right {
        bot.put_char(col, '─', ThemeColor::BorderMuted);
    }
    bot.put_char(anchor_right, '╯', ThemeColor::BorderMuted);

    vec![
        top.into_line(theme, layout.margin),
        mid.into_line(theme, layout.margin),
        bot.into_line(theme, layout.margin),
    ]
}

fn render_frame_open(
    theme: &Theme,
    layout: &Layout,
    depth: usize,
    kind: &str,
    label: &str,
) -> Line {
    let mut row = RowCanvas::new(layout.total);
    row.draw_lifelines(layout);
    row.draw_frame_walls(layout, depth);
    let (left, right) = layout.frame_bounds(depth.min(layout.max_frame_depth.saturating_sub(1)));
    row.put_char(left, '╭', ThemeColor::BorderMuted);
    for col in (left + 1)..right {
        row.put_char(col, '─', ThemeColor::BorderMuted);
    }
    row.put_char(right, '╮', ThemeColor::BorderMuted);
    let tag = if label.is_empty() {
        if kind == "rect" {
            String::new()
        } else {
            format!(" {kind} ")
        }
    } else {
        format!(" {kind}: {label} ")
    };
    if !tag.is_empty() && left + 2 < right {
        let max_w = right - (left + 2);
        row.put_str(left + 2, &clip_to_width(&tag, max_w), ThemeColor::Accent);
    }
    row.into_line(theme, layout.margin)
}

fn render_frame_else(
    theme: &Theme,
    layout: &Layout,
    depth: usize,
    keyword: &str,
    label: &str,
) -> Line {
    let mut row = RowCanvas::new(layout.total);
    row.draw_lifelines(layout);
    row.draw_frame_walls(layout, depth);
    let (left, right) = layout.frame_bounds(depth.min(layout.max_frame_depth.saturating_sub(1)));
    row.put_char(left, '├', ThemeColor::BorderMuted);
    for col in (left + 1)..right {
        row.put_char(col, '╌', ThemeColor::BorderMuted);
    }
    row.put_char(right, '┤', ThemeColor::BorderMuted);
    let tag = if label.is_empty() {
        format!(" {keyword} ")
    } else {
        format!(" {keyword}: {label} ")
    };
    if left + 2 < right {
        let max_w = right - (left + 2);
        row.put_str(left + 2, &clip_to_width(&tag, max_w), ThemeColor::Muted);
    }
    row.into_line(theme, layout.margin)
}

fn render_frame_end(theme: &Theme, layout: &Layout, depth: usize) -> Line {
    let mut row = RowCanvas::new(layout.total);
    row.draw_lifelines(layout);
    row.draw_frame_walls(layout, depth);
    let (left, right) = layout.frame_bounds(depth.min(layout.max_frame_depth.saturating_sub(1)));
    row.put_char(left, '╰', ThemeColor::BorderMuted);
    for col in (left + 1)..right {
        row.put_char(col, '─', ThemeColor::BorderMuted);
    }
    row.put_char(right, '╯', ThemeColor::BorderMuted);
    row.into_line(theme, layout.margin)
}
