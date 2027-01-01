//! In-app mouse text selection, anchored to transcript lines: press starts it, drag extends it,
//! release copies the spanned text through OSC 52; presses outside the window start a frame
//! selection over the dock's selectable spans. Markdown table cell selection is not ported; table
//! rows select as plain text.

use std::time::{Duration, Instant};

use crate::view::AgentView;
use crate::width::{escape_len, grapheme_width, line_width, str_width};
use crate::{Line, Span};
use ratatui::style::{Modifier, Style};

pub(crate) const HEADER_ROWS: usize = 1;

/// Maximum interval between consecutive clicks at the same cell to promote
/// single-click -> word -> line selection.
const CLICK_REPEAT_INTERVAL: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum SelectionGranularity {
    #[default]
    Cell,
    Word,
    Line,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SelectionSurface {
    TranscriptFirst,
    FrameFirst,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ClickRecord {
    time: Instant,
    row: usize,
    col: usize,
    count: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SelectionPoint {
    line: usize,
    col: usize,
}

/// What a selection spans; the TS table-cell mode is not ported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SelectionMode {
    Transcript,
    Frame,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FrameRegion {
    line: usize,
    col: usize,
    width: usize,
}

/// The frame a frame selection started on: extraction reads the text the
/// press saw even if later frames changed.
#[derive(Debug, Clone)]
struct FrameSnapshot {
    rows: Vec<String>,
    regions: Vec<FrameRegion>,
}

/// Ordered selection endpoints: the anchor and head normalized, `None` when they coincide.
fn ordered_selection(
    anchor: Option<SelectionPoint>,
    head: Option<SelectionPoint>,
) -> Option<(SelectionPoint, SelectionPoint)> {
    let (a, b) = (anchor?, head?);
    if a.line == b.line && a.col == b.col {
        return None;
    }
    let flipped = a.line > b.line || (a.line == b.line && a.col > b.col);
    Some(if flipped { (b, a) } else { (a, b) })
}

fn selection_span(
    line: usize,
    start: SelectionPoint,
    end: SelectionPoint,
) -> Option<(usize, usize)> {
    if line < start.line || line > end.line {
        return None;
    }
    let from = if line == start.line { start.col } else { 0 };
    let to = if line == end.line {
        end.col
    } else {
        usize::MAX
    };
    Some((from, to))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WordCharClass {
    Whitespace,
    Word,
    Punct,
}

fn word_grapheme_class(g: &str) -> WordCharClass {
    if g.chars().all(char::is_whitespace) {
        WordCharClass::Whitespace
    } else if g
        .chars()
        .next()
        .is_some_and(|c| c.is_alphanumeric() || c == '_')
        && !g.contains('\u{20e3}')
    {
        WordCharClass::Word
    } else {
        WordCharClass::Punct
    }
}

/// Visible column span `[from, to)` of the word/token covering `col`, or `None` when `col` sits
/// outside the row's visible content (blank line, leading margin, or trailing padding).
fn word_span_at(text: &str, col: usize) -> Option<(usize, usize)> {
    use unicode_segmentation::UnicodeSegmentation;
    let (content_start, content_end) = visible_content_span(text, usize::MAX)?;
    if col < content_start || col >= content_end {
        return None;
    }
    let mut cells: Vec<(usize, usize, WordCharClass)> = Vec::new();
    let mut cursor = 0usize;
    for g in text.graphemes(true) {
        let w = grapheme_width(g);
        if w > 0 {
            cells.push((cursor, cursor + w, word_grapheme_class(g)));
            cursor += w;
        }
    }
    let hit = cells
        .iter()
        .position(|(start, end, _)| col >= *start && col < *end)?;
    let target = cells[hit].2;
    let mut first = hit;
    while first > 0 && cells[first - 1].2 == target && cells[first - 1].0 >= content_start {
        first -= 1;
    }
    let mut last = hit;
    while last + 1 < cells.len() && cells[last + 1].2 == target && cells[last + 1].1 <= content_end
    {
        last += 1;
    }
    Some((cells[first].0, cells[last].1))
}

/// Highlight `[from, to)` columns of a row clamped to its visible content span with per-span
/// reverse video: preserves each span's foreground/background colors, text modifiers, and inline
/// escape markers while skipping blank rows, leading indentation, and trailing padding.
pub(crate) fn highlight_line(line: &Line, from: usize, to: usize) -> Line {
    use unicode_segmentation::UnicodeSegmentation;
    let width = line_width(line);
    let Some((content_start, content_end)) = visible_content_span(&row_text(line), width) else {
        return line.clone();
    };
    let from = from.max(content_start).min(content_end);
    let to = to.min(content_end);
    if to <= from {
        return line.clone();
    }
    let mut out: Line = Vec::with_capacity(line.len() + 2);
    let mut col = 0usize;
    let push_chunk = |out: &mut Line, style: Style, chunk: &str| {
        if chunk.is_empty() {
            return;
        }
        if let Some(last) = out.last_mut() {
            if last.style == style {
                last.content.push_str(chunk);
                return;
            }
        }
        out.push(Span::styled(chunk.to_string(), style));
    };
    for span in line {
        let mut rest = span.content.as_str();
        while !rest.is_empty() {
            if let Some(len) = escape_len(rest) {
                let style = if col > from && col < to {
                    span.style.add_modifier(Modifier::REVERSED)
                } else {
                    span.style
                };
                push_chunk(&mut out, style, &rest[..len]);
                rest = &rest[len..];
                continue;
            }
            let g = rest.graphemes(true).next().expect("non-empty rest");
            let w = grapheme_width(g);
            let style = if col >= from && col < to {
                span.style.add_modifier(Modifier::REVERSED)
            } else {
                span.style
            };
            push_chunk(&mut out, style, g);
            col += w;
            rest = &rest[g.len()..];
        }
    }
    out
}

/// Plain text of a rendered row: styling, OSC zone markers, and hyperlinks stripped, spans joined.
fn row_text(line: &[Span]) -> String {
    let mut stripped = line.to_vec();
    crate::osc133::strip(&mut stripped);
    crate::hyperlinks::strip_osc8(&mut stripped);
    stripped.iter().map(|s| s.content.as_str()).collect()
}

/// Slice plain text by visible column (the text counterpart of
/// [`crate::width::slice_line_by_column`]).
fn slice_text_by_column(text: &str, start: usize, length: usize) -> String {
    use unicode_segmentation::UnicodeSegmentation;
    let mut out = String::new();
    let end = start.saturating_add(length);
    let mut col = 0usize;
    for g in text.graphemes(true) {
        let width = grapheme_width(g);
        if col >= start && col + width <= end {
            out.push_str(g);
        }
        col += width;
        if col >= end {
            break;
        }
    }
    out
}

/// The visible non-whitespace span of a row: the selectable run a dock row offers a frame
/// selection.
fn visible_content_span(text: &str, max_width: usize) -> Option<(usize, usize)> {
    use unicode_segmentation::UnicodeSegmentation;
    if max_width == 0 {
        return None;
    }
    let mut from = None;
    let mut to = 0usize;
    let mut col = 0usize;
    for g in text.graphemes(true) {
        let width = grapheme_width(g);
        let start = col;
        col += width;
        if width > 0 && !g.chars().all(char::is_whitespace) && start < max_width {
            from.get_or_insert(start);
            to = col.min(max_width);
        }
        if col >= max_width {
            break;
        }
    }
    from.map(|from| (from, to))
}

/// Regions a frame selection may cover: every dock row's visible content
/// span; the dock-mounted panes (`/model`, `/effort`, `/tree`, `/fork`) select here too.
fn dock_regions(rows: &[String], first_dock_row: usize, width: usize) -> Vec<FrameRegion> {
    rows.iter()
        .enumerate()
        .skip(first_dock_row)
        .filter_map(|(line, text)| {
            let (col, end) = visible_content_span(text, width)?;
            Some(FrameRegion {
                line,
                col,
                width: end - col,
            })
        })
        .collect()
}

#[derive(Debug, Default)]
pub(crate) struct SelectionState {
    anchor: Option<SelectionPoint>,
    head: Option<SelectionPoint>,
    /// Original press anchor for word/line drags so reversing direction across the start point
    /// stays anchored on the initial word or line.
    anchor_origin: Option<SelectionPoint>,
    anchor_word: Option<(usize, usize)>,
    granularity: SelectionGranularity,
    dragging: bool,
    mode: Option<SelectionMode>,
    frame: Option<FrameSnapshot>,
    frame_text: Vec<String>,
    frame_regions: Vec<FrameRegion>,
    last_click: Option<ClickRecord>,
}

impl SelectionState {
    fn clear_active(&mut self) {
        self.anchor = None;
        self.head = None;
        self.anchor_origin = None;
        self.anchor_word = None;
        self.granularity = SelectionGranularity::Cell;
        self.dragging = false;
        self.mode = None;
        self.frame = None;
    }

    fn clear(&mut self) {
        self.clear_active();
        self.last_click = None;
    }

    fn next_click_granularity(
        &mut self,
        row: usize,
        col: usize,
        now: Instant,
    ) -> SelectionGranularity {
        let count = match self.last_click {
            Some(last)
                if now.saturating_duration_since(last.time) <= CLICK_REPEAT_INTERVAL
                    && row.abs_diff(last.row) <= 1
                    && col.abs_diff(last.col) <= 1 =>
            {
                (last.count + 1).min(3)
            }
            _ => 1,
        };
        self.last_click = Some(ClickRecord {
            time: now,
            row,
            col,
            count,
        });
        match count {
            1 => SelectionGranularity::Cell,
            2 => SelectionGranularity::Word,
            _ => SelectionGranularity::Line,
        }
    }

    /// Whether a pointer drag is in progress: transient overlays sit a drag out so a drag never
    /// reads their rows, while a finalized (persisted) selection allows toasts to render.
    pub(crate) fn is_dragging(&self) -> bool {
        self.dragging
    }

    fn has_selection(&self) -> bool {
        ordered_selection(self.anchor, self.head).is_some()
    }

    fn start_at(
        &mut self,
        line: usize,
        col: usize,
        row_str: &str,
        granularity: SelectionGranularity,
        mode: SelectionMode,
    ) {
        match granularity {
            SelectionGranularity::Cell => {
                let point = SelectionPoint { line, col };
                self.anchor = Some(point);
                self.head = Some(point);
                self.anchor_origin = Some(point);
                self.anchor_word = None;
            }
            SelectionGranularity::Word => {
                if let Some((word_start, word_end)) = word_span_at(row_str, col) {
                    self.anchor = Some(SelectionPoint {
                        line,
                        col: word_start,
                    });
                    self.head = Some(SelectionPoint {
                        line,
                        col: word_end,
                    });
                    self.anchor_origin = Some(SelectionPoint {
                        line,
                        col: word_start,
                    });
                    self.anchor_word = Some((word_start, word_end));
                } else {
                    let point = SelectionPoint { line, col };
                    self.anchor = Some(point);
                    self.head = Some(point);
                    self.anchor_origin = Some(point);
                    self.anchor_word = None;
                }
            }
            SelectionGranularity::Line => {
                self.anchor = Some(SelectionPoint { line, col: 0 });
                self.head = Some(SelectionPoint {
                    line,
                    col: usize::MAX,
                });
                self.anchor_origin = Some(SelectionPoint { line, col: 0 });
                self.anchor_word = None;
            }
        }
        self.granularity = granularity;
        self.dragging = true;
        self.mode = Some(mode);
    }

    fn extend_to(&mut self, line: usize, col: usize, row_str: &str) {
        match self.granularity {
            SelectionGranularity::Cell => {
                self.head = Some(SelectionPoint { line, col });
            }
            SelectionGranularity::Word => {
                let Some(origin) = self.anchor_origin.or(self.anchor) else {
                    return;
                };
                let (anchor_start, anchor_end) =
                    self.anchor_word.unwrap_or((origin.col, origin.col));
                let (head_start, head_end) = word_span_at(row_str, col).unwrap_or((col, col));
                if line > origin.line || (line == origin.line && col >= anchor_start) {
                    self.anchor = Some(SelectionPoint {
                        line: origin.line,
                        col: anchor_start,
                    });
                    self.head = Some(SelectionPoint {
                        line,
                        col: head_end,
                    });
                } else {
                    self.anchor = Some(SelectionPoint {
                        line: origin.line,
                        col: anchor_end,
                    });
                    self.head = Some(SelectionPoint {
                        line,
                        col: head_start,
                    });
                }
            }
            SelectionGranularity::Line => {
                let Some(origin) = self.anchor_origin.or(self.anchor) else {
                    return;
                };
                if line >= origin.line {
                    self.anchor = Some(SelectionPoint {
                        line: origin.line,
                        col: 0,
                    });
                    self.head = Some(SelectionPoint {
                        line,
                        col: usize::MAX,
                    });
                } else {
                    self.anchor = Some(SelectionPoint {
                        line: origin.line,
                        col: usize::MAX,
                    });
                    self.head = Some(SelectionPoint { line, col: 0 });
                }
            }
        }
    }

    fn frame_regions_for_line(regions: &[FrameRegion], line: usize) -> Vec<&FrameRegion> {
        let mut hits: Vec<&FrameRegion> = regions
            .iter()
            .filter(|region| region.line == line && region.width > 0)
            .collect();
        hits.sort_by_key(|region| region.col);
        hits
    }

    /// Inside keeps the column, outside snaps to the nearest edge.
    fn clamp_frame_point(point: SelectionPoint, regions: &[FrameRegion]) -> Option<SelectionPoint> {
        let hits = Self::frame_regions_for_line(regions, point.line);
        let first = *hits.first()?;
        let mut closest = first.col;
        let mut distance = usize::MAX;
        for region in hits {
            let start = region.col;
            let end = region.col + region.width;
            if (start..=end).contains(&point.col) {
                return Some(SelectionPoint {
                    line: point.line,
                    col: point.col.clamp(start, end),
                });
            }
            for edge in [start, end] {
                let next = point.col.abs_diff(edge);
                if next < distance {
                    closest = edge;
                    distance = next;
                }
            }
        }
        Some(SelectionPoint {
            line: point.line,
            col: closest,
        })
    }

    fn is_frame_selectable(point: SelectionPoint, regions: &[FrameRegion]) -> bool {
        regions.iter().any(|region| {
            region.line == point.line
                && point.col >= region.col
                && point.col < region.col + region.width
        })
    }

    /// The spans a frame selection covers on one line: the selection span clipped to each region.
    fn selected_frame_spans(
        line: usize,
        start: SelectionPoint,
        end: SelectionPoint,
        regions: &[FrameRegion],
    ) -> Vec<(usize, usize)> {
        let Some((span_from, span_to)) = selection_span(line, start, end) else {
            return Vec::new();
        };
        Self::frame_regions_for_line(regions, line)
            .iter()
            .filter_map(|region| {
                let from = span_from.max(region.col);
                let to = span_to.min(region.col + region.width);
                (to > from).then_some((from, to))
            })
            .collect()
    }

    fn transcript_highlight_span(&self, line: usize) -> Option<(usize, usize)> {
        if self.mode != Some(SelectionMode::Transcript) {
            return None;
        }
        let (start, end) = ordered_selection(self.anchor, self.head)?;
        selection_span(line, start, end)
    }

    fn frame_highlight_spans(&self, line: usize) -> Vec<(usize, usize)> {
        if self.mode != Some(SelectionMode::Frame) {
            return Vec::new();
        }
        let Some((start, end)) = ordered_selection(self.anchor, self.head) else {
            return Vec::new();
        };
        let regions = match &self.frame {
            Some(snapshot) => &snapshot.regions,
            None => &self.frame_regions,
        };
        Self::selected_frame_spans(line, start, end, regions)
    }

    /// Record a freshly composed frame: the plain row texts the dock regions and frame selections
    /// read.
    fn note_frame(&mut self, rows: Vec<String>, first_dock_row: usize, width: usize) {
        self.frame_regions = dock_regions(&rows, first_dock_row, width);
        self.frame_text = rows;
    }

    /// The text of a finished transcript selection: strips the shared outer margin across
    /// selected rows (preserving relative indentation and interior blank lines), trims trailing
    /// padding, and drops boundary rows with no highlighted content.
    fn extract_transcript_text(
        rows: &[Line],
        start: SelectionPoint,
        end: SelectionPoint,
    ) -> Option<String> {
        struct RowSlice {
            text: String,
            width: usize,
            from: usize,
            to: usize,
            content_start: Option<usize>,
            has_content: bool,
        }
        let entries: Vec<RowSlice> = (start.line..=end.line)
            .filter_map(|line| {
                let (from, to) = selection_span(line, start, end)?;
                let text = row_text(rows.get(line - start.line)?);
                let width = str_width(&text);
                let content = visible_content_span(&text, width);
                let has_content = content.is_some_and(|(cs, ce)| from.max(cs) < to.min(ce));
                Some(RowSlice {
                    text,
                    width,
                    from,
                    to,
                    content_start: content.map(|(cs, _)| cs),
                    has_content,
                })
            })
            .collect();
        let first = entries.iter().position(|row| row.has_content)?;
        let last = entries.iter().rposition(|row| row.has_content)?;
        let slice = &entries[first..=last];
        let common_margin = slice
            .iter()
            .filter(|row| row.has_content)
            .filter_map(|row| row.content_start)
            .min()
            .unwrap_or(0);
        let lines: Vec<String> = slice
            .iter()
            .map(|row| {
                if !row.has_content {
                    return String::new();
                }
                let from = row.from.max(common_margin).min(row.width);
                let to = row.to.min(row.width);
                slice_text_by_column(&row.text, from, to.saturating_sub(from))
                    .trim_end()
                    .to_string()
            })
            .collect();
        let text = lines.join("\n");
        (!text.trim().is_empty()).then_some(text)
    }

    /// The text of a finished frame selection: the snapshot's rows sliced to the covered regions.
    fn extract_frame_text(&self, start: SelectionPoint, end: SelectionPoint) -> Option<String> {
        let snapshot = self.frame.as_ref()?;
        let lines = (start.line..=end.line)
            .filter_map(|line| {
                let spans = Self::selected_frame_spans(line, start, end, &snapshot.regions);
                if spans.is_empty() {
                    return None;
                }
                let row = snapshot.rows.get(line).map_or("", String::as_str);
                let parts: Vec<String> = spans
                    .iter()
                    .map(|(from, to)| slice_text_by_column(row, *from, to - from))
                    .collect();
                Some(parts.join("").trim_end().to_string())
            })
            .collect::<Vec<_>>();
        let text = lines.join("\n");
        (!text.trim().is_empty()).then_some(text)
    }
}

impl AgentView {
    /// Shift tail-relative transcript endpoints by `delta` (content growing below keeps its
    /// selection only when they move with it); top-anchored endpoints never shift.
    pub(crate) fn shift_tail_selection_points(&mut self, delta: isize) {
        if self.selection.mode != Some(SelectionMode::Transcript) {
            return;
        }
        for point in [
            &mut self.selection.anchor,
            &mut self.selection.head,
            &mut self.selection.anchor_origin,
        ]
        .into_iter()
        .flatten()
        {
            // The tail-relative points sit in the TAIL_SELECTION_ORIGIN band, within an `isize` of
            // the integer's ceiling, so the shift works in usize: neither conversion can overflow.
            point.line = if delta >= 0 {
                point.line.saturating_sub(delta as usize)
            } else {
                point.line.saturating_add(delta.unsigned_abs())
            };
        }
    }

    /// Rebase transcript endpoints from Top-anchor (absolute) coordinates onto
    /// the tail frame, the inverse of [`Self::resolve_tail_selection`]: the window
    /// re-anchors to the tail here and the selection keeps its content highlighted.
    pub(crate) fn rebase_top_selection_to_tail(&mut self, total: usize) {
        if self.selection.mode != Some(SelectionMode::Transcript) {
            return;
        }
        for point in [
            &mut self.selection.anchor,
            &mut self.selection.head,
            &mut self.selection.anchor_origin,
        ]
        .into_iter()
        .flatten()
        {
            point.line = crate::view::lazy::TAIL_SELECTION_ORIGIN
                .saturating_sub(total.saturating_sub(point.line));
        }
    }

    /// Map private end-relative selection coordinates to exact transcript rows.
    pub(crate) fn resolve_tail_selection(&mut self, total: usize) {
        if self.selection.mode != Some(SelectionMode::Transcript) {
            return;
        }
        for point in [
            &mut self.selection.anchor,
            &mut self.selection.head,
            &mut self.selection.anchor_origin,
        ]
        .into_iter()
        .flatten()
        {
            point.line = total.saturating_sub(
                crate::view::lazy::TAIL_SELECTION_ORIGIN.saturating_sub(point.line),
            );
        }
    }

    /// The transcript line under a screen row: `None` outside the window
    /// unless clamping, which folds the position onto the nearest window row.
    fn transcript_line_for_screen_row(
        &self,
        screen_row: usize,
        clamp_to_window: bool,
    ) -> Option<usize> {
        if self.window_rows == 0 {
            return None;
        }
        let first = HEADER_ROWS;
        let last = HEADER_ROWS + self.window_rows - 1;
        if !clamp_to_window && !(first..=last).contains(&screen_row) {
            return None;
        }
        let row = screen_row.clamp(first, last);
        Some(self.selection_window_start() + row - HEADER_ROWS)
    }

    /// Begin a click-driven selection with multi-click promotion (single -> cell, double -> word,
    /// triple -> line) on the prioritized surface.
    pub(crate) fn begin_click_selection(
        &mut self,
        screen_row: usize,
        screen_col: usize,
        surface: SelectionSurface,
        now: Instant,
    ) -> SelectionGranularity {
        let granularity = self
            .selection
            .next_click_granularity(screen_row, screen_col, now);
        match surface {
            SelectionSurface::TranscriptFirst => {
                if !self.begin_selection_with_granularity(screen_row, screen_col, granularity) {
                    self.begin_frame_selection_with_granularity(
                        screen_row,
                        screen_col,
                        granularity,
                    );
                }
            }
            SelectionSurface::FrameFirst => {
                if !self.begin_frame_selection_with_granularity(screen_row, screen_col, granularity)
                {
                    self.begin_selection_with_granularity(screen_row, screen_col, granularity);
                }
            }
        }
        granularity
    }

    /// Begin a transcript selection at a screen position: `false` —
    /// selection cleared — when the position is outside the transcript window.
    pub fn begin_selection(&mut self, screen_row: usize, screen_col: usize) -> bool {
        self.begin_selection_with_granularity(screen_row, screen_col, SelectionGranularity::Cell)
    }

    /// Resolve `(logical_line, plain_text)` for a transcript screen row using live transcript
    /// rows so word boundaries stay accurate even after scrolling before the next redraw.
    fn resolve_transcript_row(
        &mut self,
        screen_row: usize,
        clamp_to_window: bool,
    ) -> Option<(usize, String)> {
        let line = self.transcript_line_for_screen_row(screen_row, clamp_to_window)?;
        let fallback_row = if clamp_to_window {
            screen_row.clamp(
                HEADER_ROWS,
                HEADER_ROWS + self.window_rows.saturating_sub(1),
            )
        } else {
            screen_row
        };
        if self.layout_width == 0 {
            let text = self
                .selection
                .frame_text
                .get(fallback_row)
                .cloned()
                .unwrap_or_default();
            return Some((line, text));
        }
        let sparse = crate::image_component::with_fullscreen_image_fallback(|| {
            self.sparse_selection_rows(line, 1)
                .and_then(|rows| rows.into_iter().next())
        });
        if let Some(row) = sparse {
            return Some((line, row_text(&row)));
        }
        self.resolve_sparse_geometry();
        let resolved_line = self.transcript_line_for_screen_row(screen_row, clamp_to_window)?;
        let row = crate::image_component::with_fullscreen_image_fallback(|| {
            let layout = self.layout_pass(self.layout_width);
            self.transcript_window(&layout, resolved_line, 1)
                .into_iter()
                .next()
        });
        let text = row.map_or_else(
            || {
                self.selection
                    .frame_text
                    .get(fallback_row)
                    .cloned()
                    .unwrap_or_default()
            },
            |r| row_text(&r),
        );
        Some((resolved_line, text))
    }

    fn begin_selection_with_granularity(
        &mut self,
        screen_row: usize,
        screen_col: usize,
        granularity: SelectionGranularity,
    ) -> bool {
        let (line, row_str) = if granularity == SelectionGranularity::Word {
            let Some(resolved) = self.resolve_transcript_row(screen_row, false) else {
                self.selection.clear_active();
                return false;
            };
            resolved
        } else {
            let Some(line) = self.transcript_line_for_screen_row(screen_row, false) else {
                self.selection.clear_active();
                return false;
            };
            (line, String::new())
        };
        self.selection.start_at(
            line,
            screen_col,
            &row_str,
            granularity,
            SelectionMode::Transcript,
        );
        self.selection.frame = None;
        true
    }

    /// Extend the active selection to a screen position, clamping into the window like the drag
    /// path.
    fn extend_selection(&mut self, screen_row: usize, screen_col: usize) {
        if !self.selection.dragging
            || self.selection.anchor.is_none()
            || self.selection.mode != Some(SelectionMode::Transcript)
        {
            return;
        }
        let (line, row_str) = if self.selection.granularity == SelectionGranularity::Word {
            let Some(resolved) = self.resolve_transcript_row(screen_row, true) else {
                return;
            };
            resolved
        } else {
            let Some(line) = self.transcript_line_for_screen_row(screen_row, true) else {
                return;
            };
            (line, String::new())
        };
        self.selection.extend_to(line, screen_col, &row_str);
    }

    pub fn extend_active_selection(&mut self, screen_row: usize, screen_col: usize) {
        if !self.selection.dragging {
            return;
        }
        match self.selection.mode {
            Some(SelectionMode::Frame) => self.extend_frame_selection(screen_row, screen_col),
            Some(SelectionMode::Transcript) => self.extend_selection(screen_row, screen_col),
            None => {}
        }
    }

    /// Begin a frame selection at a screen position: `false` — selection
    /// cleared — when the position is not inside a selectable region.
    pub fn begin_frame_selection(&mut self, screen_row: usize, screen_col: usize) -> bool {
        self.begin_frame_selection_with_granularity(
            screen_row,
            screen_col,
            SelectionGranularity::Cell,
        )
    }

    fn begin_frame_selection_with_granularity(
        &mut self,
        screen_row: usize,
        screen_col: usize,
        granularity: SelectionGranularity,
    ) -> bool {
        let height = self.frame_rows;
        if height == 0 {
            self.selection.clear_active();
            return false;
        }
        let row = screen_row.min(height - 1);
        let point = SelectionPoint {
            line: row,
            col: screen_col,
        };
        let selectable = match granularity {
            SelectionGranularity::Cell | SelectionGranularity::Word => {
                SelectionState::is_frame_selectable(point, &self.selection.frame_regions)
            }
            SelectionGranularity::Line => {
                !SelectionState::frame_regions_for_line(&self.selection.frame_regions, row)
                    .is_empty()
            }
        };
        if !selectable {
            self.selection.clear_active();
            return false;
        }
        let row_str = self
            .selection
            .frame_text
            .get(row)
            .cloned()
            .unwrap_or_default();
        self.selection.frame = Some(FrameSnapshot {
            rows: self.selection.frame_text.clone(),
            regions: self.selection.frame_regions.clone(),
        });
        self.selection
            .start_at(row, screen_col, &row_str, granularity, SelectionMode::Frame);
        true
    }

    /// Extend a frame selection, clamping into the snapshot's regions.
    fn extend_frame_selection(&mut self, screen_row: usize, screen_col: usize) {
        if !self.selection.dragging
            || self.selection.anchor.is_none()
            || self.selection.mode != Some(SelectionMode::Frame)
        {
            return;
        }
        let Some(snapshot) = self.selection.frame.clone() else {
            return;
        };
        if snapshot.rows.is_empty() {
            return;
        }
        let row = screen_row.min(snapshot.rows.len() - 1);
        let col = if self.selection.granularity == SelectionGranularity::Line {
            screen_col
        } else {
            let Some(clamped) = SelectionState::clamp_frame_point(
                SelectionPoint {
                    line: row,
                    col: screen_col,
                },
                &snapshot.regions,
            ) else {
                return;
            };
            clamped.col
        };
        let row_str = snapshot.rows.get(row).map_or("", String::as_str);
        self.selection.extend_to(row, col, row_str);
    }

    /// Finish an active drag and return its plain text: `None` when nothing but whitespace is
    /// spanned. A non-empty selection stays highlighted on screen until dismissed; an empty one
    /// clears while preserving multi-click history.
    pub fn end_active_selection(&mut self) -> Option<String> {
        self.selection.dragging = false;
        let text = match self.selection.mode {
            Some(SelectionMode::Transcript) => {
                let sel = ordered_selection(self.selection.anchor, self.selection.head);
                sel.and_then(|(start, end)| {
                    let sparse = crate::image_component::with_fullscreen_image_fallback(|| {
                        self.sparse_selection_rows(start.line, end.line - start.line + 1)
                    });
                    if let Some(rows) = sparse {
                        return SelectionState::extract_transcript_text(&rows, start, end);
                    }
                    self.resolve_sparse_geometry();
                    let (start, end) =
                        ordered_selection(self.selection.anchor, self.selection.head)?;
                    let rows = crate::image_component::with_fullscreen_image_fallback(|| {
                        let layout = self.layout_pass(self.layout_width);
                        self.transcript_window(&layout, start.line, end.line - start.line + 1)
                    });
                    SelectionState::extract_transcript_text(&rows, start, end)
                })
            }
            Some(SelectionMode::Frame) => {
                let sel = ordered_selection(self.selection.anchor, self.selection.head);
                sel.and_then(|(start, end)| self.selection.extract_frame_text(start, end))
            }
            None => None,
        };
        if text.is_none() {
            self.selection.clear_active();
        }
        text
    }

    pub fn clear_selection(&mut self) {
        self.selection.clear();
    }

    pub fn has_selection(&self) -> bool {
        self.selection.has_selection()
    }

    pub(crate) fn is_dragging_selection(&self) -> bool {
        self.selection.is_dragging()
    }

    /// The auto-scroll direction a drag at `screen_row` arms: dragging past
    /// the window edge the head moved towards scrolls that way.
    pub fn selection_auto_scroll_direction(&self, screen_row: usize) -> Option<isize> {
        if !self.selection.dragging || self.selection.mode != Some(SelectionMode::Transcript) {
            return None;
        }
        let (anchor, head) = (self.selection.anchor?, self.selection.head?);
        let first = HEADER_ROWS;
        let last = HEADER_ROWS + self.window_rows.saturating_sub(1);
        if head.line < anchor.line && screen_row <= first && self.selection_window_start() > 0 {
            return Some(-1);
        }
        if head.line > anchor.line
            && screen_row >= last
            && (!self.is_following() || self.scroll_top < self.last_max_scroll)
        {
            return Some(1);
        }
        None
    }

    /// Scroll one step for an auto-scrolling selection, extending the head
    /// onto the edge row; `false` when the window did not move.
    pub fn scroll_selection(&mut self, direction: isize, screen_col: usize) -> bool {
        if !self.selection.dragging || self.selection.mode != Some(SelectionMode::Transcript) {
            return false;
        }
        let previous = self.selection_window_start();
        self.scroll_by(direction);
        if self.selection_window_start() == previous {
            return false;
        }
        let edge = if direction < 0 {
            HEADER_ROWS
        } else {
            HEADER_ROWS + self.window_rows.saturating_sub(1)
        };
        self.extend_selection(edge, screen_col);
        true
    }

    /// The highlighted column span of one transcript line, if any (the selection-diff restyle pairs
    /// this with the cached rows).
    pub(crate) fn transcript_highlight_span(
        &self,
        transcript_line: usize,
    ) -> Option<(usize, usize)> {
        self.selection.transcript_highlight_span(transcript_line)
    }

    /// The URL of the link covering one screen cell of the last composed frame,
    /// or `None` when the position is not over a link.
    pub(crate) fn hyperlink_at(&self, row: usize, col: usize) -> Option<String> {
        if self.click.follow_hint.as_ref().is_some_and(|hint| {
            row == hint.screen_row && col >= hint.cols.start && col < hint.cols.end
        }) {
            return None;
        }
        crate::hyperlinks::url_at(&self.frame_links, row, col)
    }

    /// Apply frame-selection highlights to a freshly composed frame and record its plain rows.
    /// `first_dock_row` bounds where the selectable regions start: the transcript window's bottom
    /// on the session surface, row 0 when a pane (the onboarding splash) owns the frame.
    pub(crate) fn apply_frame_selection(
        &mut self,
        frame: &mut [Line],
        first_dock_row: usize,
        width: usize,
    ) {
        let rows: Vec<String> = frame.iter().map(|line| row_text(line)).collect();
        self.selection.note_frame(rows, first_dock_row, width);
        if self.selection.mode != Some(SelectionMode::Frame) {
            return;
        }
        if self
            .selection
            .frame
            .as_ref()
            .is_some_and(|snapshot| snapshot.rows.len() != frame.len())
        {
            self.selection.clear_active();
            return;
        }
        let Some((start, end)) = ordered_selection(self.selection.anchor, self.selection.head)
        else {
            return;
        };
        for line in start.line..=end.line {
            let spans = self.selection.frame_highlight_spans(line);
            if let Some(row) = frame.get_mut(line) {
                for (from, to) in spans.iter().rev() {
                    *row = highlight_line(row, *from, *to);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::chat::ChatEntry;
    use crate::theme::{ColorMode, Theme};
    use crate::Span;

    fn view() -> AgentView {
        AgentView::new(Theme::builtin("prime", ColorMode::TrueColor))
    }

    fn rendered_row(frame: &[Line], row: usize) -> String {
        row_text(frame.get(row).map_or(&[], Vec::as_slice))
    }

    /// A transcript window row: the top bar sits at row 0, so the first
    /// transcript line lands at row 1.
    #[test]
    fn drag_across_one_transcript_row_copies_it() {
        let mut v = view();
        v.push_entry(ChatEntry::User {
            text: "select this line".to_string(),
        });
        let frame = v.render_frame(80, 12);
        let row = (1..frame.len())
            .find(|row| rendered_row(&frame, *row).contains("select this line"))
            .expect("the user row rendered");
        let col = rendered_row(&frame, row)
            .find("select this line")
            .expect("text present");
        assert!(v.begin_selection(row, col));
        v.extend_active_selection(row, col + 7);
        assert!(v.has_selection());
        let frame = v.render_frame(80, 12);
        let highlighted = frame[row]
            .iter()
            .any(|span| span.style.add_modifier.contains(Modifier::REVERSED));
        assert!(highlighted, "the dragged columns render reversed");
        let text = v.end_active_selection().expect("copied text");
        assert_eq!(text, "select");
        assert!(v.has_selection(), "release keeps the selection highlighted");
        assert!(!v.is_dragging_selection(), "release ends the drag");
        v.clear_selection();
        assert!(!v.has_selection(), "explicit clear dismisses the selection");
    }

    /// A multi-row drag anchors to transcript lines: the span follows the
    /// lines through the window, and the copy carries each row's slice with shared outer margin
    /// stripped.
    #[test]
    fn drag_down_multiple_rows_copies_each_line() {
        let mut v = view();
        v.push_entry(ChatEntry::Status {
            text: "first row".to_string(),
            kind: crate::chat::StatusKind::Info,
        });
        v.push_entry(ChatEntry::Status {
            text: "second row".to_string(),
            kind: crate::chat::StatusKind::Info,
        });
        let frame = v.render_frame(80, 12);
        let first = (1..frame.len())
            .find(|row| rendered_row(&frame, *row).contains("first row"))
            .expect("first row rendered");
        let second = (first..frame.len())
            .find(|row| rendered_row(&frame, *row).contains("second row"))
            .expect("second row rendered");
        assert!(v.begin_selection(first, 3));
        v.extend_active_selection(second, 9);
        // The press's draw records the transcript text the release copies.
        v.render_frame(80, 12);
        let text = v.end_active_selection().expect("copied text");
        assert_eq!(text, "rst row\n\nsecond r");
    }

    #[test]
    fn unseen_dynamic_mutation_preserves_tail_selection() {
        let mut v = view();
        v.push_entry(ChatEntry::Assistant(Box::new(
            crate::chat::AssistantMessage {
                blocks: vec![crate::chat::MessageBlock::Text("old hidden stream".into())],
                has_tool_calls: false,
                streaming: true,
                error: None,
                aborted: false,
                ..Default::default()
            },
        )));
        for index in 0..100 {
            v.push_entry(ChatEntry::Status {
                text: format!("original {index}"),
                kind: crate::chat::StatusKind::Info,
            });
        }
        let frame = v.render_frame(80, 12);
        let row = (1..=v.window_rows)
            .find(|row| rendered_row(&frame, *row).contains("original"))
            .unwrap();
        assert!(v.begin_selection(row, 0));
        v.extend_active_selection(row, 80);
        // The copy keeps the text the drag saw, even though the mutation grew
        // an unseen entry above the window.
        let expected = rendered_row(&frame, row).trim().to_string();
        v.prepare_entry_mutation(0);
        if let ChatEntry::Assistant(message) = &mut v.chat[0] {
            message
                .blocks
                .push(crate::chat::MessageBlock::Text("new\nnew\nnew".into()));
        }
        v.mark_entry_stale(0);
        v.render_frame(80, 12);
        assert_eq!(v.end_active_selection(), Some(expected));
    }

    #[test]
    fn top_window_reaching_tail_keeps_the_selection_highlighted() {
        let mut v = view();
        // A transcript shorter than the window: a Top-anchored walk runs off the end and re-anchors
        // to the tail with the selection active — the release still copies the dragged text.
        v.push_entry(ChatEntry::Status {
            text: "short transcript row".into(),
            kind: crate::chat::StatusKind::Info,
        });
        let frame = v.render_frame(80, 30);
        let row = (1..=v.window_rows)
            .find(|row| rendered_row(&frame, *row).contains("short transcript"))
            .unwrap();
        v.scroll_to_top();
        assert!(v.begin_selection(row, 2));
        v.extend_active_selection(row, 10);
        // The re-anchor frame: the highlight must still cover the row.
        let frame = v.render_frame(80, 30);
        let highlighted = rendered_row(&frame, row);
        assert!(
            highlighted.contains("short transcript"),
            "the selected row stays rendered after the re-anchor: {highlighted:?}"
        );
        let expected = slice_text_by_column(highlighted.trim_end(), 2, 8);
        assert_eq!(v.end_active_selection(), Some(expected));
    }

    #[test]
    fn growing_stream_during_selection_keeps_original_row() {
        let mut v = view();
        for index in 0..30 {
            v.push_entry(ChatEntry::Status {
                text: format!("original {index}"),
                kind: crate::chat::StatusKind::Info,
            });
        }
        v.push_entry(ChatEntry::Assistant(Box::new(
            crate::chat::AssistantMessage {
                blocks: vec![crate::chat::MessageBlock::Text("stream".into())],
                has_tool_calls: false,
                streaming: true,
                error: None,
                aborted: false,
                ..Default::default()
            },
        )));
        let frame = v.render_frame(80, 20);
        let row = (1..=v.window_rows)
            .find(|row| rendered_row(&frame, *row).contains("original"))
            .unwrap();
        assert!(v.begin_selection(row, 0));
        v.extend_active_selection(row, 80);
        let expected = rendered_row(&frame, row).trim().to_string();
        let index = v.chat.len() - 1;
        v.prepare_entry_mutation(index);
        if let ChatEntry::Assistant(message) = &mut v.chat[index] {
            message
                .blocks
                .push(crate::chat::MessageBlock::Text("new\nnew\nnew".into()));
        }
        v.mark_entry_stale(index);
        v.render_frame(80, 20);
        assert_eq!(v.end_active_selection(), Some(expected));
    }

    #[test]
    fn append_during_tail_selection_preserves_original_text() {
        let mut v = view();
        for index in 0..30 {
            v.push_entry(ChatEntry::Status {
                text: format!("original {index}"),
                kind: crate::chat::StatusKind::Info,
            });
        }
        let frame = v.render_frame(80, 12);
        let row = (1..=v.window_rows)
            .find(|row| rendered_row(&frame, *row).contains("original"))
            .unwrap();
        assert!(v.begin_selection(row, 0));
        v.extend_active_selection(row, 80);
        let expected = rendered_row(&frame, row).trim().to_string();
        v.push_entry(ChatEntry::Status {
            text: "new content".into(),
            kind: crate::chat::StatusKind::Info,
        });
        v.render_frame(80, 12);
        v.render_frame(80, 12);
        assert_eq!(v.end_active_selection(), Some(expected));
    }

    #[test]
    fn copy_after_scroll_before_redraw_matches_last_logical_endpoints() {
        let mut v = view();
        let mut oracle = view();
        for index in 0..100 {
            let entry = ChatEntry::Status {
                text: format!("row {index}"),
                kind: crate::chat::StatusKind::Info,
            };
            v.push_entry(entry.clone());
            oracle.push_entry(entry);
        }
        let reference =
            crate::image_component::with_fullscreen_image_fallback(|| oracle.render_transcript(80));
        v.render_frame(80, 12);
        assert!(v.begin_selection(2, 0));
        v.extend_active_selection(4, 80);
        v.scroll_by(-3);
        v.extend_active_selection(2, 0);
        let (mut start, mut end) = ordered_selection(v.selection.anchor, v.selection.head).unwrap();
        start.line = reference.len() - (crate::view::lazy::TAIL_SELECTION_ORIGIN - start.line);
        end.line = reference.len() - (crate::view::lazy::TAIL_SELECTION_ORIGIN - end.line);
        let expected =
            SelectionState::extract_transcript_text(&reference[start.line..=end.line], start, end);
        assert_eq!(v.end_active_selection(), expected);
    }

    #[test]
    fn sparse_copy_across_multiple_tail_frames_matches_full_rows() {
        for reverse in [false, true] {
            let mut v = view();
            let mut oracle = view();
            for index in 0..200 {
                let entry = ChatEntry::Status {
                    text: format!("row {index}: 界 wide text"),
                    kind: crate::chat::StatusKind::Info,
                };
                v.push_entry(entry.clone());
                oracle.push_entry(entry);
            }
            let reference = crate::image_component::with_fullscreen_image_fallback(|| {
                oracle.render_transcript(80)
            });
            v.render_frame(80, 12);
            if reverse {
                v.scroll_by(-50);
                v.render_frame(80, 12);
            }
            assert!(v.begin_selection(2, 2));
            v.scroll_by(if reverse { 35 } else { -35 });
            v.render_frame(80, 12);
            v.render_frame(80, 12);
            v.extend_active_selection(4, 10);
            let (mut start, mut end) =
                ordered_selection(v.selection.anchor, v.selection.head).unwrap();
            start.line = reference.len() - (crate::view::lazy::TAIL_SELECTION_ORIGIN - start.line);
            end.line = reference.len() - (crate::view::lazy::TAIL_SELECTION_ORIGIN - end.line);
            let expected = SelectionState::extract_transcript_text(
                &reference[start.line..=end.line],
                start,
                end,
            );
            assert_eq!(v.end_active_selection(), expected);
        }
    }

    #[test]
    fn copy_across_unseen_window_gap_matches_full_reference() {
        let mut v = view();
        for index in 0..200 {
            v.push_entry(ChatEntry::Status {
                text: format!("row {index}: 界 wide text"),
                kind: crate::chat::StatusKind::Info,
            });
        }
        v.render_frame(80, 12);
        v.scroll_to_top();
        v.render_frame(80, 12);
        assert!(v.begin_selection(2, 2));
        let start = v.selection.anchor.unwrap();
        v.scroll_by(180);
        v.render_frame(80, 12);
        v.extend_active_selection(3, 10);
        let end = v.selection.head.unwrap();
        let reference =
            crate::image_component::with_fullscreen_image_fallback(|| v.render_transcript(80));
        let expected =
            SelectionState::extract_transcript_text(&reference[start.line..=end.line], start, end);
        assert_eq!(v.end_active_selection(), expected);
    }

    /// A press outside the transcript window (the dock) starts no transcript selection.
    #[test]
    fn press_outside_the_window_fails_to_begin() {
        let mut v = view();
        let frame = v.render_frame(80, 12);
        let dock_row = frame.len() - 1;
        assert!(!v.begin_selection(dock_row, 2));
        assert!(!v.has_selection());
    }

    #[test]
    fn dock_press_starts_a_frame_selection() {
        let mut v = view();
        let frame = v.render_frame(80, 12);
        // The editor's prompt row sits in the dock; find its content.
        let (row, col) = (1..frame.len())
            .filter_map(|row| {
                let text = rendered_row(&frame, row);
                let content = text.trim();
                (content.len() > 3).then(|| {
                    let col = text.find(|c: char| !c.is_whitespace()).unwrap_or(0);
                    (row, col)
                })
            })
            .next_back()
            .expect("a dock content row");
        assert!(v.begin_frame_selection(row, col));

        assert!(!v.has_selection());
        v.extend_active_selection(row, col + 4);
        assert!(v.has_selection());
        let text = v.end_active_selection().expect("copied frame text");
        assert!(!text.trim().is_empty(), "the region text copied: {text}");
    }

    /// A frame selection outside every region never begins.
    #[test]
    fn dock_press_on_blank_columns_never_begins() {
        let mut v = view();
        let frame = v.render_frame(80, 40);
        // The blank padding between the window and the dock has no regions.
        let blank = (1..frame.len())
            .find(|row| rendered_row(&frame, *row).trim().is_empty())
            .expect("a blank row");
        assert!(!v.begin_frame_selection(blank, 2));
        assert!(!v.has_selection());
    }

    /// The auto-scroll direction: a head above the anchor held at the top
    /// edge arms upward, below the anchor at the bottom edge arms downward.
    #[test]
    fn auto_scroll_direction_follows_the_dragged_head() {
        let mut v = view();
        for i in 0..20 {
            v.push_entry(ChatEntry::Status {
                text: format!("row {i}"),
                kind: crate::chat::StatusKind::Info,
            });
        }
        v.render_frame(80, 12);
        // Pause the tail so both edges have scroll room.
        v.scroll_by(-4);
        v.render_frame(80, 12);
        let (first, last) = (HEADER_ROWS, HEADER_ROWS + v.window_rows - 1);
        assert_eq!(v.selection_auto_scroll_direction(first), None);
        assert!(v.begin_selection(last - 1, 1));
        v.extend_active_selection(first, 1);
        assert_eq!(v.selection_auto_scroll_direction(first), Some(-1));
        assert_eq!(v.selection_auto_scroll_direction(last), None);
        assert!(v.begin_selection(first + 1, 1));
        v.extend_active_selection(last, 1);
        assert_eq!(v.selection_auto_scroll_direction(last), Some(1));
        v.clear_selection();
        assert_eq!(v.selection_auto_scroll_direction(last), None);
    }

    /// `scroll_selection` scrolls the window and re-aims the head onto the
    /// edge row; a clamped scroll reports no move.
    #[test]
    fn scroll_selection_scrolls_and_reaims_the_head() {
        let mut v = view();
        for i in 0..20 {
            v.push_entry(ChatEntry::Status {
                text: format!("row {i}"),
                kind: crate::chat::StatusKind::Info,
            });
        }
        v.render_frame(80, 12);
        // Pause the tail so scrolling down has room.
        v.scroll_by(-4);
        v.render_frame(80, 12);
        let last = HEADER_ROWS + v.window_rows - 1;
        assert!(v.begin_selection(HEADER_ROWS + 1, 0));
        v.extend_active_selection(last, 0);
        // The press's draw records the transcript text the release copies.
        v.render_frame(80, 12);
        let before = v.selection_window_start();
        assert!(v.scroll_selection(1, 0));
        assert_eq!(
            v.selection_window_start(),
            before + 1,
            "the window scrolled one line down"
        );
        let text = v.end_active_selection().expect("selection text");
        let lines = text.lines().count();
        assert!(lines >= 2, "the head moved onto the new edge row");
        // At the scroll clamp the next step reports no move.
        assert!(v.begin_selection(HEADER_ROWS + 1, 0));
        v.scroll_to_top();
        assert!(!v.scroll_selection(-1, 0), "scroll_top is already zero");
    }

    #[test]
    fn visible_content_span_skips_blank_columns() {
        assert_eq!(visible_content_span("     hi  ", 80), Some((5, 7)));
        assert_eq!(visible_content_span("        ", 80), None);
        assert_eq!(visible_content_span("", 80), None);
        assert_eq!(visible_content_span("abc", 0), None);
        let long = "x".repeat(10);
        assert_eq!(visible_content_span(&long, 4), Some((0, 4)));
    }

    /// Column slicing over plain text keeps the dragged columns only.
    #[test]
    fn slice_text_by_column_cuts_visible_columns() {
        assert_eq!(slice_text_by_column("abcdef", 2, 3), "cde");
        assert_eq!(slice_text_by_column("abcdef", 4, 10), "ef");
        assert_eq!(slice_text_by_column("abcdef", 0, 0), "");
    }

    #[test]
    fn highlight_line_reverses_only_the_span() {
        let line: Line = vec![Span::raw("hello "), Span::raw("world")];
        let out = highlight_line(&line, 3, 9);
        let text = out.iter().map(|s| s.content.as_str()).collect::<String>();
        assert_eq!(text, "hello world");
        let reversed: String = out
            .iter()
            .filter(|s| s.style.add_modifier.contains(Modifier::REVERSED))
            .map(|s| s.content.as_str())
            .collect();
        assert_eq!(reversed, "lo wor");
    }

    /// The onboarding pane owns the whole frame: a press-drag over the mounted login URL copies it,
    /// and a click on the same URL opens it.
    #[test]
    fn onboarding_pane_rows_select_and_its_url_link_resolves() {
        crate::hyperlinks::set_hyperlinks_override(Some(true));
        let mut v = view();
        let mut screen = crate::onboarding::OnboardingScreen::welcome();
        let mut panel = crate::auth_panel::AuthPanel::new("Login to Prime Inference");
        panel.show_auth_url("https://fixture.example/auth".to_string(), None);
        screen.mount_panel(crate::onboarding_flow::OnboardingPanel::Auth {
            panel: std::boxed::Box::new(panel),
            heading: None,
        });
        v.overlay = Some(crate::view::Overlay::Onboarding(screen));
        let frame = v.render_frame(80, 24);
        crate::hyperlinks::set_hyperlinks_override(None);
        let url = "https://fixture.example/auth";
        let row = (0..frame.len())
            .find(|row| rendered_row(&frame, *row).contains(url))
            .expect("the URL row rendered");
        let col = rendered_row(&frame, row)
            .find(url)
            .expect("the URL text present");
        // The pane's rows are frame regions, so a drag over the URL copies its text.
        assert!(v.begin_frame_selection(row, col));
        v.extend_active_selection(row, col + url.len());
        let text = v.end_active_selection().expect("the dragged text");
        assert_eq!(text, url.to_string());
        // The URL's cells carry its OSC 8 target: a click there opens it.
        assert_eq!(v.hyperlink_at(row, col + 4), Some(url.to_string()));
        assert_eq!(
            v.hyperlink_at(row, col.saturating_sub(1)),
            None,
            "before the link"
        );
    }

    #[test]
    fn highlight_line_preserves_span_styles_and_clamps_to_visible_content() {
        use ratatui::style::Color;
        let green = Style::default()
            .fg(Color::Green)
            .add_modifier(Modifier::BOLD);
        let link_style = Style::default()
            .fg(Color::Blue)
            .add_modifier(Modifier::UNDERLINED);
        let row: Line = vec![
            Span::raw("  "),
            Span::styled("code", green),
            Span::raw(" "),
            Span::styled(
                format!(
                    "{}url{}",
                    crate::hyperlinks::osc8_open("https://example.com"),
                    crate::hyperlinks::OSC8_CLOSE
                ),
                link_style,
            ),
            Span::raw("     "),
        ];
        // Selecting the whole row clamps to `[2, 10)` ("code url"), never reversing margin or
        // trailing padding, while keeping each span's own fg/modifiers and OSC 8 escapes.
        let out = highlight_line(&row, 0, usize::MAX);
        let reversed: Vec<(&str, Style)> = out
            .iter()
            .filter(|s| s.style.add_modifier.contains(Modifier::REVERSED))
            .map(|s| (s.content.as_str(), s.style))
            .collect();
        assert_eq!(
            reversed.iter().map(|(c, _)| *c).collect::<String>(),
            format!(
                "code {}url",
                crate::hyperlinks::osc8_open("https://example.com")
            )
        );
        assert_eq!(reversed[0].1, green.add_modifier(Modifier::REVERSED));
        assert_eq!(
            reversed.last().unwrap().1,
            link_style.add_modifier(Modifier::REVERSED)
        );
        // Leading and trailing whitespace stay unreversed.
        assert!(!out[0].style.add_modifier.contains(Modifier::REVERSED));
        assert_eq!(out[0].content, "  ");
        assert!(!out
            .last()
            .unwrap()
            .style
            .add_modifier
            .contains(Modifier::REVERSED));
        assert!(out.last().unwrap().content.ends_with("     "));
        // Hyperlink metadata survives highlighting.
        let ranges = crate::hyperlinks::frame_link_ranges(&[out]);
        assert_eq!(
            crate::hyperlinks::url_at(&ranges, 0, 8),
            Some("https://example.com".to_string())
        );
        // Blank rows are untouched.
        let blank: Line = vec![Span::raw("        ")];
        assert_eq!(highlight_line(&blank, 0, 8), blank);
    }

    #[test]
    fn multi_line_copy_strips_shared_margin_and_keeps_relative_indent() {
        let rows: Vec<Line> = vec![
            vec![Span::raw(" 1. Header          ")],
            vec![Span::raw("   - child item     ")],
            vec![Span::raw("     nested detail  ")],
            vec![Span::raw("                    ")],
            vec![Span::raw(" 2. Next section    ")],
        ];
        let text = SelectionState::extract_transcript_text(
            &rows,
            SelectionPoint { line: 0, col: 0 },
            SelectionPoint { line: 4, col: 20 },
        );
        assert_eq!(
            text.as_deref(),
            Some("1. Header\n  - child item\n    nested detail\n\n2. Next section")
        );
        // Starting past the end of row 0 omits row 0 instead of emitting a leading blank line.
        let trimmed = SelectionState::extract_transcript_text(
            &rows,
            SelectionPoint { line: 0, col: 15 },
            SelectionPoint { line: 2, col: 20 },
        );
        assert_eq!(trimmed.as_deref(), Some("- child item\n  nested detail"));
    }

    #[test]
    fn double_and_triple_click_select_word_and_line_and_persist() {
        let mut v = view();
        v.push_entry(ChatEntry::Status {
            text: "alpha beta gamma".to_string(),
            kind: crate::chat::StatusKind::Info,
        });
        v.push_entry(ChatEntry::Status {
            text: "delta epsilon".to_string(),
            kind: crate::chat::StatusKind::Info,
        });
        let frame = v.render_frame(80, 12);
        let row = (1..frame.len())
            .find(|r| rendered_row(&frame, *r).contains("alpha beta gamma"))
            .expect("first row rendered");
        let beta_col = rendered_row(&frame, row).find("beta").unwrap() + 1;
        let t0 = Instant::now();

        // Click 1: single click without drag copies nothing.
        assert_eq!(
            v.begin_click_selection(row, beta_col, SelectionSurface::TranscriptFirst, t0),
            SelectionGranularity::Cell
        );
        assert_eq!(v.end_active_selection(), None);

        // Click 2 within repeat interval: selects word "beta" and keeps it highlighted.
        assert_eq!(
            v.begin_click_selection(
                row,
                beta_col,
                SelectionSurface::TranscriptFirst,
                t0 + Duration::from_millis(120),
            ),
            SelectionGranularity::Word
        );
        assert_eq!(v.end_active_selection().as_deref(), Some("beta"));
        assert!(v.has_selection());
        assert!(!v.is_dragging_selection());

        // Click 3 within repeat interval: selects the whole line cleanly without outer margin.
        assert_eq!(
            v.begin_click_selection(
                row,
                beta_col,
                SelectionSurface::TranscriptFirst,
                t0 + Duration::from_millis(240),
            ),
            SelectionGranularity::Line
        );
        assert_eq!(
            v.end_active_selection().as_deref(),
            Some("alpha beta gamma")
        );
        assert!(v.has_selection());

        // Double-click in trailing padding selects nothing, and a third click still selects the
        // line.
        v.clear_selection();
        let pad_col = 40;
        let t1 = t0 + Duration::from_secs(2);
        assert_eq!(
            v.begin_click_selection(row, pad_col, SelectionSurface::TranscriptFirst, t1),
            SelectionGranularity::Cell
        );
        assert_eq!(v.end_active_selection(), None);
        assert_eq!(
            v.begin_click_selection(
                row,
                pad_col,
                SelectionSurface::TranscriptFirst,
                t1 + Duration::from_millis(100),
            ),
            SelectionGranularity::Word
        );
        assert_eq!(v.end_active_selection(), None);
        assert_eq!(
            v.begin_click_selection(
                row,
                pad_col,
                SelectionSurface::TranscriptFirst,
                t1 + Duration::from_millis(200),
            ),
            SelectionGranularity::Line
        );
        assert_eq!(
            v.end_active_selection().as_deref(),
            Some("alpha beta gamma")
        );
    }

    #[test]
    fn persisted_selection_keeps_highlight_while_toast_renders() {
        let mut v = view();
        v.push_entry(ChatEntry::Status {
            text: "copy this line".to_string(),
            kind: crate::chat::StatusKind::Info,
        });
        let frame = v.render_frame(80, 12);
        let row = (1..frame.len())
            .find(|r| rendered_row(&frame, *r).contains("copy this line"))
            .unwrap();
        let col = rendered_row(&frame, row).find("copy").unwrap();
        assert!(v.begin_selection(row, col));
        v.extend_active_selection(row, col + 9);
        assert_eq!(v.end_active_selection().as_deref(), Some("copy this"));
        v.toasts.push("Copied selection to clipboard");
        let frame = v.render_frame(80, 12);
        let has_toast = frame
            .iter()
            .any(|line| row_text(line).contains("Copied selection to clipboard"));
        assert!(has_toast, "toast renders once drag ends");
        let reversed: String = frame[row]
            .iter()
            .filter(|span| span.style.add_modifier.contains(Modifier::REVERSED))
            .map(|span| span.content.as_str())
            .collect();
        assert_eq!(reversed, "copy this", "highlight persists alongside toast");
    }

    #[test]
    fn highlight_and_copy_match_grapheme_width_for_keycap_emoji() {
        let row: Line = vec![Span::raw("#\u{fe0f}\u{20e3} abc   ")];
        let out = highlight_line(&row, 0, usize::MAX);
        let reversed: String = out
            .iter()
            .filter(|span| span.style.add_modifier.contains(Modifier::REVERSED))
            .map(|span| span.content.as_str())
            .collect();
        assert_eq!(
            reversed, "#\u{fe0f}\u{20e3} abc",
            "keycap emoji width matches grapheme_width so final char stays highlighted"
        );
        let copied = SelectionState::extract_transcript_text(
            &[row],
            SelectionPoint { line: 0, col: 0 },
            SelectionPoint {
                line: 0,
                col: usize::MAX,
            },
        );
        assert_eq!(copied.as_deref(), Some("#\u{fe0f}\u{20e3} abc"));
    }

    #[test]
    fn word_auto_scroll_uses_newly_revealed_row_word_boundaries() {
        let mut v = view();
        for index in 0..20 {
            let text = if index % 2 == 0 {
                format!("aa bbbbbbbbbbbb_{index}")
            } else {
                format!("cccccccccccc_{index} dd")
            };
            v.push_entry(ChatEntry::Status {
                text,
                kind: crate::chat::StatusKind::Info,
            });
        }
        v.render_frame(80, 12);
        v.scroll_by(-6);
        let frame = v.render_frame(80, 12);
        let last_row = HEADER_ROWS + v.window_rows - 1;
        let anchor_row = (HEADER_ROWS..last_row)
            .find(|r| rendered_row(&frame, *r).contains("aa bbbbbbbbbbbb_"))
            .expect("an even row rendered above the bottom edge");
        let col = rendered_row(&frame, anchor_row).find("aa").unwrap();
        let t0 = Instant::now();
        assert_eq!(
            v.begin_click_selection(anchor_row, col, SelectionSurface::TranscriptFirst, t0),
            SelectionGranularity::Cell
        );
        assert_eq!(v.end_active_selection(), None);
        assert_eq!(
            v.begin_click_selection(
                anchor_row,
                col,
                SelectionSurface::TranscriptFirst,
                t0 + Duration::from_millis(100),
            ),
            SelectionGranularity::Word
        );
        // Drag to bottom edge, then auto-scroll without a redraw onto the next content row whose
        // first word differs in length from the stale cached bottom row.
        v.extend_active_selection(last_row, col + 1);
        let stale_first = rendered_row(&frame, last_row)
            .split_whitespace()
            .next()
            .unwrap_or("")
            .to_string();
        // Status entries alternate content/spacer rows, so 2 lines reaches the next content row
        // (and if `last_row` started on a spacer row, 1 line reaches a content row).
        let steps = if stale_first.is_empty() { 1 } else { 2 };
        for _ in 0..steps {
            assert!(v.scroll_selection(1, col + 1));
        }
        let text = v.end_active_selection().expect("copied text");
        let expected_frame = v.render_frame(80, 12);
        let revealed = rendered_row(&expected_frame, last_row).trim().to_string();
        let expected_first_word = revealed
            .split_whitespace()
            .next()
            .expect("auto-scroll landed on a content row");
        assert_ne!(
            expected_first_word.len(),
            stale_first.len(),
            "revealed row has a different first-word length than stale cached row"
        );
        let last_line = text.lines().last().expect("last selected line");
        assert_eq!(
            last_line, expected_first_word,
            "auto-scroll word selection must resolve boundaries from the revealed row"
        );
    }
}
