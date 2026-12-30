//! Sparse fullscreen windows. Unknown global row totals are resolved
//! only for callers that require absolute coordinates.
use super::{layout::EntryLayout, layout::EntryRows, layout::RowPack, AgentView};
use crate::chat::Detail;

/// Row count above which the freed heap is returned to the OS
/// immediately; only a resumed session's pad-scale row sets cross this.
const HUGE_PACKED_ROWS: usize = 8192;

use crate::Line;

#[cfg(test)]
thread_local! {
    /// Splash renders the last sparse walk spent (the lazy end-section
    /// verifier).
    pub(super) static SPLASH_RENDERS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Tail renders the last sparse walk spent (see [`SPLASH_RENDERS`]).
    pub(super) static TAIL_RENDERS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
#[path = "lazy_tests.rs"]
mod tests;

// Private selection coordinates increase down the screen while tail-relative
// distances increase upwards. Never returned as global transcript metadata.
pub(crate) const TAIL_SELECTION_ORIGIN: usize = usize::MAX / 2;

#[derive(Clone, Copy)]
enum Anchor {
    Tail(usize),
    Top(usize),
}

#[derive(Clone, Copy)]
pub(super) struct SparseWindow {
    anchor: Anchor,
    detail: Detail,
    width: usize,
    visible_rows: usize,
    cursor: Option<(usize, usize)>,
    pending: isize,
}

impl SparseWindow {
    pub(super) fn top(detail: Detail, width: usize) -> Self {
        Self {
            anchor: Anchor::Top(0),
            detail,
            width,
            visible_rows: 0,
            cursor: None,
            pending: 0,
        }
    }

    pub(super) fn at_tail(&self) -> bool {
        matches!(self.anchor, Anchor::Tail(0))
    }

    pub(super) fn scroll_by(&mut self, delta: isize) {
        self.anchor = match self.anchor {
            Anchor::Tail(distance) => {
                let next = distance.saturating_add_signed(delta.saturating_neg());
                self.pending = self
                    .pending
                    .saturating_add(distance as isize - next as isize);
                Anchor::Tail(next)
            }
            Anchor::Top(offset) => {
                let next = offset.saturating_add_signed(delta);
                self.pending = self.pending.saturating_add(next as isize - offset as isize);
                Anchor::Top(next)
            }
        };
    }
}

impl AgentView {
    /// Whether the sparse window anchors to the transcript end
    /// (tail-relative selection coordinates) or to an absolute row.
    pub(super) fn sparse_window_is_tail_anchored(&self) -> bool {
        self.sparse_window
            .is_some_and(|window| matches!(window.anchor, Anchor::Tail(_)))
    }

    /// Fold a chat append or entry growth of `delta` rows at entry `index` into the sparse window's
    /// bookkeeping (TS keeps `scrollTop` while content changes): a paused window stays on its
    /// absolute row while the scroll room grows.
    pub(super) fn sparse_tail_delta(&mut self, delta: isize, index: usize) {
        if delta == 0 {
            return;
        }
        let Some(mut window) = self.sparse_window else {
            return;
        };
        self.last_max_scroll = (self.last_max_scroll as isize + delta).max(0) as usize;
        match window.anchor {
            Anchor::Top(_) => {}
            Anchor::Tail(distance) => {
                // Whether the growth sits above the window's first visible entry: the cursor's
                // section, or the tail entry without a cursor.
                let above = match window.cursor {
                    Some((section, _)) => index + 1 < section,
                    None => index + 1 < self.chat.len(),
                };
                if !self.following {
                    window.anchor = Anchor::Tail((distance as isize + delta).max(0) as usize);
                    // The cursor still points at the content it was placed on; growth above the
                    // window shifted it down, so the window start re-walks to it.
                    if above && window.cursor.is_some() {
                        window.pending = window.pending.saturating_sub(delta);
                    }
                }
                if !above {
                    self.shift_tail_selection_points(delta);
                }
            }
        }
        self.sparse_window = Some(window);
    }

    pub(super) fn reanchor_paused_window_for_prepend(&mut self) {
        let Some(mut window) = self.sparse_window.take() else {
            if !self.following && self.layout_width > 0 && !self.chat.is_empty() {
                let sparse = self.sparse_enabled;
                let old_rows = self.layout_pass(self.layout_width).total;
                self.sparse_enabled = sparse;
                if self.has_selection() {
                    self.rebase_top_selection_to_tail(old_rows);
                }
                let distance = old_rows
                    .saturating_sub(self.scroll_top)
                    .saturating_sub(self.window_rows);
                self.sparse_window = Some(SparseWindow {
                    anchor: Anchor::Tail(distance),
                    detail: self.detail,
                    width: self.layout_width,
                    visible_rows: 0,
                    cursor: None,
                    pending: 0,
                });
            }
            return;
        };
        let Anchor::Top(offset) = window.anchor else {
            self.sparse_window = Some(window);
            return;
        };
        let sparse = self.sparse_enabled;
        let old_rows = self.layout_pass(self.layout_width).total;
        self.sparse_enabled = sparse;
        if self.has_selection() {
            self.rebase_top_selection_to_tail(old_rows);
        }
        window.anchor = Anchor::Tail(
            old_rows
                .saturating_sub(offset)
                .saturating_sub(self.window_rows),
        );
        self.sparse_window = Some(window);
    }

    pub(super) fn cursor_leading_space(&self, index: usize) -> Option<bool> {
        match self.chat.get(index)? {
            crate::chat::ChatEntry::BashExecution(_) => {
                Some(!self.bash_suppresses_leading_space(index))
            }
            entry if entry.is_envelope_row() => Some(
                self.conversation_leading(index, self.entry_detail(index).tool_output_expanded()),
            ),
            _ => None,
        }
    }

    /// A spacing-driven cursor can look past hidden entries to the prepended head, even
    /// when it is not on the first entry. Only its leading blank can change; report it
    /// without measuring the history.
    pub(super) fn prepend_cursor_spacing(&self, prepended: usize) -> Option<bool> {
        let (section, _) = self.sparse_window?.cursor?;
        let index = section.checked_sub(1)? + prepended;
        self.cursor_leading_space(index)
    }

    pub(super) fn adjust_cursor_for_spacing(&mut self, before: Option<bool>) {
        let after = self.prepend_cursor_spacing(0);
        if let (Some(before), Some(after)) = (before, after) {
            if let Some(window) = &mut self.sparse_window {
                if let Some((section, row)) = window.cursor {
                    let row = (row + usize::from(after)).saturating_sub(usize::from(before));
                    window.cursor = Some((section, row));
                }
            }
        }
    }

    pub(super) fn note_prepended_entries(
        &mut self,
        count: usize,
        seam_before: usize,
        cursor_spacing_before: Option<bool>,
    ) {
        if self.layout_width == 0 {
            return;
        }
        let cursor_spacing_after = self.prepend_cursor_spacing(count);
        let Some(mut window) = self.sparse_window.take() else {
            return;
        };
        // The old first entry's rows: the seam entry's count keeps the
        // window's cursor on its absolute row.
        let seam = (self.chat.len() > count).then_some(count);
        let seam_after = seam.map_or(0, |index| self.count_entry_rows(index, self.layout_width));
        window.cursor = match (window.cursor.take(), seam) {
            (Some((0, _)), Some(seam)) => Some((seam + 1, seam_after.saturating_sub(seam_before))),
            (Some((0, row)), None) => Some((0, row)),
            (Some((1, row)), Some(seam)) => {
                Some((seam + 1, (row + seam_after).saturating_sub(seam_before)))
            }
            (Some((section, row)), _) => {
                let row = match cursor_spacing_before.zip(cursor_spacing_after) {
                    Some((before, after)) => {
                        (row + usize::from(after)).saturating_sub(usize::from(before))
                    }
                    None => row,
                };
                Some((section + count, row))
            }
            (None, _) => None,
        };
        self.sparse_window = Some(window);
    }

    /// The chat entry and its row at the top of a paused viewport; `None` while following or
    /// when the top is the splash or the tail section.
    pub(crate) fn reader_position(&self) -> Option<(usize, usize)> {
        if self.following {
            return None;
        }
        let (section, row) = self.sparse_window?.cursor?;
        (1..=self.chat.len())
            .contains(&section)
            .then(|| (section - 1, row))
    }

    /// Whether the last frame's top sat at or above the first entry's first row: scrolling up
    /// reveals no resident entry.
    pub(crate) fn viewport_at_top(&self) -> bool {
        self.sparse_window
            .is_some_and(|window| matches!(window.cursor, Some((0, _) | (1, 0))))
    }

    /// Pause the viewport with row `row` of entry `index` at its top.
    pub(crate) fn scroll_to_entry(&mut self, index: usize, row: usize) {
        if self.layout_width == 0 {
            return;
        }
        let sparse = self.sparse_enabled;
        let offset = self.layout_pass(self.layout_width).entry_start(index) + row;
        self.sparse_enabled = sparse;
        self.sparse_window = None;
        self.scroll_top = offset;
        self.following = false;
    }

    /// `count` leading entries above the window dropped: the cursor's entry moved up.
    pub(super) fn note_dropped_entries(
        &mut self,
        count: usize,
        cursor_spacing_before: Option<bool>,
    ) {
        let shifted = self
            .sparse_window
            .and_then(|window| window.cursor)
            .and_then(|(section, row)| Some((section.checked_sub(count).filter(|s| *s > 0)?, row)));
        let cursor_spacing_after =
            shifted.and_then(|(section, _)| self.cursor_leading_space(section - 1));
        if let Some(window) = &mut self.sparse_window {
            window.cursor = shifted.map(|(section, row)| {
                let row = match cursor_spacing_before.zip(cursor_spacing_after) {
                    Some((before, after)) => {
                        (row + usize::from(after)).saturating_sub(usize::from(before))
                    }
                    None => row,
                };
                (section, row)
            });
        }
    }

    /// The delta of a just-appended entry, countable because the push
    /// landed.
    pub(super) fn sparse_note_append(&mut self) {
        let Some(window) = self.sparse_window else {
            return;
        };
        if window.width == 0 {
            return;
        }
        let rows = self.count_entry_rows(self.chat.len() - 1, window.width);
        self.sparse_tail_delta(rows as isize, self.chat.len() - 1);
    }

    pub(crate) fn selection_window_start(&self) -> usize {
        match self.sparse_window.map(|window| window.anchor) {
            Some(Anchor::Tail(distance)) => TAIL_SELECTION_ORIGIN
                .saturating_sub(distance)
                .saturating_sub(self.sparse_window.unwrap().visible_rows),
            Some(Anchor::Top(offset)) => offset,
            None => self.scroll_top,
        }
    }

    /// Extract a logical row range from the exact sparse cursor: the coordinate origin cancels
    /// in the displacement, so tail selections need no transcript-wide layout pass.
    pub(crate) fn sparse_selection_rows(
        &mut self,
        start: usize,
        height: usize,
    ) -> Option<Vec<Line>> {
        let window = self.sparse_window?;
        if window.detail != self.detail || window.width != self.layout_width {
            return None;
        }
        let (mut section, mut row) = window.cursor?;
        let origin = self.selection_window_start();
        let mut movement = if start >= origin {
            isize::try_from(start - origin).ok()?
        } else {
            isize::try_from(origin - start).ok()?.checked_neg()?
        }
        .checked_add(window.pending)?;
        let last = self.chat.len() + 1;
        let mut splash: Option<std::sync::Arc<Vec<Line>>> = None;
        let mut tail: Option<std::sync::Arc<Vec<Line>>> = None;
        // The end sections render only when the walk reaches them.
        let mut section_rows = |view: &mut Self, section: usize| {
            if section == 0 {
                let splash = splash.get_or_insert_with(|| {
                    #[cfg(test)]
                    SPLASH_RENDERS.with(|count| count.set(count.get() + 1));
                    // An empty top section: the sparse walker skips zero-row sections like an
                    // empty tail.
                    std::sync::Arc::new(view.top_section_rows(window.width))
                });
                EntryRows::Fresh(splash.clone())
            } else if section == last {
                let tail = tail.get_or_insert_with(|| {
                    #[cfg(test)]
                    TAIL_RENDERS.with(|count| count.set(count.get() + 1));
                    std::sync::Arc::new(view.render_transcript_tail(window.width))
                });
                EntryRows::Fresh(tail.clone())
            } else {
                view.sparse_entry_rows(section - 1, window.width)
            }
        };
        while movement < 0 {
            let step = row.min(movement.unsigned_abs());
            row -= step;
            movement += step as isize;
            if movement == 0 || section == 0 {
                break;
            }
            section -= 1;
            row = section_rows(self, section).len();
        }
        while movement > 0 {
            let count = section_rows(self, section).len();
            let step = count.saturating_sub(row).min(movement as usize);
            row += step;
            movement -= step as isize;
            if movement == 0 || section == last {
                break;
            }
            section += 1;
            row = 0;
        }
        let mut rows = Vec::new();
        while rows.len() < height && section <= last {
            let source = section_rows(self, section);
            let from = row.min(source.len());
            let to = from.saturating_add(height - rows.len()).min(source.len());
            rows.extend(source.range(from, to));
            section += 1;
            row = 0;
        }
        Some(rows)
    }

    pub(crate) fn resolve_sparse_geometry(&mut self) {
        let Some(window) = self.sparse_window.take() else {
            return;
        };
        self.sparse_enabled = false;
        // A window resolved while its detail went stale carries the mode exit to the next
        // composition's dense arm (operator directive 2026-09-26).
        self.detail_transition = self.detail_transition || window.detail != self.detail;
        let detail = self.detail;
        self.detail = window.detail;
        let layout = crate::image_component::with_fullscreen_image_fallback(|| {
            self.layout_pass(window.width)
        });
        let total = layout.total;
        self.detail = detail;
        if matches!(window.anchor, Anchor::Tail(_)) {
            self.resolve_tail_selection(total);
        }
        self.last_max_scroll = total.saturating_sub(self.window_rows);
        self.scroll_top = match window.anchor {
            Anchor::Tail(distance) => self.last_max_scroll.saturating_sub(distance),
            Anchor::Top(offset) => offset.min(self.last_max_scroll),
        };
    }

    pub(super) fn visible_transcript_window(
        &mut self,
        width: usize,
        height: usize,
    ) -> (Vec<Line>, usize) {
        self.image_window_rows = height;
        // The window build restarts the click surface's section
        // recording: a fresh window's spans replace the last frame's.
        self.click.window_sections.clear();
        // A paused width change preserves the reference's absolute row
        // offset; a paused detail change keeps the walked cursor.
        if self.sparse_window.is_some_and(|window| {
            !self.following && (window.width != width
                || matches!(window.anchor, Anchor::Tail(distance) if height > self.window_rows.saturating_add(distance)))
        }) {
            self.resolve_sparse_geometry();
        }
        if self.following
            && self.sparse_enabled
            && (!self.has_selection()
                || self
                    .sparse_window
                    .is_none_or(|window| matches!(window.anchor, Anchor::Tail(_))))
        {
            self.sparse_window = Some(SparseWindow {
                anchor: Anchor::Tail(0),
                detail: self.detail,
                width,
                visible_rows: 0,
                cursor: None,
                pending: 0,
            });
        }
        if self.sparse_window.is_none() {
            let layout = self.layout_pass(width);
            self.last_max_scroll = layout.total.saturating_sub(height);
            self.scroll_top = if self.following {
                self.last_max_scroll
            } else {
                self.scroll_top.min(self.last_max_scroll)
            };
            let rows = self.transcript_window(&layout, self.scroll_top, height);
            let (section, row) = layout.cursor_at(self.scroll_top);
            self.sparse_window = Some(SparseWindow {
                anchor: Anchor::Top(self.scroll_top),
                detail: self.detail,
                width,
                visible_rows: rows.len(),
                cursor: Some((section, row)),
                pending: 0,
            });
            self.sparse_enabled = true;
            // Only visible entries acquired Lines; exact heights remain cached.
            self.window_shows_tail = self.scroll_top >= self.last_max_scroll;
            // The mode exit's dense arm: the clamped scroll already sits at the bottom when
            // the transition collapsed the layout past the paused offset.
            if self.detail_transition {
                self.detail_transition = false;
                if !self.following && self.window_shows_tail {
                    self.following = true;
                }
            }
            return (rows, self.scroll_top);
        }
        // Run `prepare_layout` BEFORE copying `self.sparse_window`: image
        // fingerprint refreshes inside `prepare_layout` fold height deltas
        // into `self.sparse_window`, and copying earlier would overwrite
        // those adjustments with a stale snapshot when writing back.
        self.prepare_layout(width);
        let mut window = self.sparse_window.expect("sparse window established above");
        if !self.following && height != self.window_rows {
            if let Anchor::Tail(distance) = &mut window.anchor {
                *distance = distance
                    .saturating_add(self.window_rows)
                    .saturating_sub(height);
            }
        }
        let detail_transition = window.detail != self.detail;
        window.detail = self.detail;
        window.width = width;
        let mut touched = Vec::new();
        let mut splash: Option<std::sync::Arc<Vec<Line>>> = None;
        let mut tail: Option<std::sync::Arc<Vec<Line>>> = None;
        let last = self.chat.len() + 1;
        let (mut section, mut row, mut movement) = if let Some((section, row)) = window.cursor {
            (section, row, window.pending)
        } else {
            match window.anchor {
                // The cursorless tail window walks down from the end, so
                // its tail section is in view: render it now.
                Anchor::Tail(distance) => {
                    let rows = tail.get_or_insert_with(|| {
                        #[cfg(test)]
                        TAIL_RENDERS.with(|count| count.set(count.get() + 1));
                        std::sync::Arc::new(self.render_transcript_tail(width))
                    });
                    (
                        last,
                        rows.len(),
                        -(height.saturating_add(distance) as isize),
                    )
                }
                Anchor::Top(offset) => (0, 0, offset as isize),
            }
        };
        // The end sections render only when a walk reaches them.
        let mut section_rows = |view: &mut Self, section: usize| -> EntryRows {
            if section == 0 {
                let splash = splash.get_or_insert_with(|| {
                    #[cfg(test)]
                    SPLASH_RENDERS.with(|count| count.set(count.get() + 1));
                    // An empty top section: the sparse walker skips zero-row sections like an
                    // empty tail.
                    std::sync::Arc::new(view.top_section_rows(width))
                });
                return EntryRows::Fresh(splash.clone());
            }
            if section == last {
                let tail = tail.get_or_insert_with(|| {
                    #[cfg(test)]
                    TAIL_RENDERS.with(|count| count.set(count.get() + 1));
                    std::sync::Arc::new(view.render_transcript_tail(width))
                });
                return EntryRows::Fresh(tail.clone());
            }
            touched.push(section - 1);
            view.sparse_entry_rows(section - 1, width)
        };
        while movement < 0 {
            let step = row.min(movement.unsigned_abs());
            row -= step;
            movement += step as isize;
            if movement == 0 || section == 0 {
                break;
            }
            section -= 1;
            row = section_rows(self, section).len();
        }
        while movement > 0 {
            let count = section_rows(self, section).len();
            let step = count.saturating_sub(row).min(movement as usize);
            row += step;
            movement -= step as isize;
            if movement == 0 || section == last {
                break;
            }
            section += 1;
            row = 0;
        }
        if movement < 0 {
            match &mut window.anchor {
                Anchor::Tail(distance) => {
                    *distance = distance.saturating_sub(movement.unsigned_abs());
                }
                Anchor::Top(offset) => *offset = offset.saturating_sub(movement.unsigned_abs()),
            }
        }
        window.pending = 0;
        window.cursor = Some((section, row));
        let mut rows = Vec::with_capacity(height);
        // Whether the fill consumed through the tail section's end
        // (the walk's own bottom signal).
        let mut shows_tail = false;
        // Whether the last consumed section ended exactly at the
        // window's bottom (the height-exact boundary).
        let mut filled_to_section_end = false;
        while rows.len() < height && section <= last {
            let source = section_rows(self, section);
            let from = row.min(source.len());
            let to = from.saturating_add(height - rows.len()).min(source.len());
            let before = rows.len();
            rows.extend(source.range(from, to));
            filled_to_section_end = to == source.len();
            shows_tail = section == last && to == source.len();
            // The entry's visible span feeds the click surface's window
            // map — bounded by the rows on screen.
            if before < rows.len() && section >= 1 && section < last {
                self.click
                    .record_window_section(section - 1, from, before, rows.len());
            }
            section += 1;
            row = 0;
        }
        // The height-exact boundary: the window filled through a section's end, so the sections
        // below decide the bottom signal — an empty tail leaves the window at the transcript end.
        if rows.len() == height && section <= last && filled_to_section_end {
            let mut peek = section;
            while peek <= last && section_rows(self, peek).is_empty() {
                peek += 1;
            }
            shows_tail = peek > last;
        }
        // A top-origin window reaching the tail needs the same bottom
        // clamp as the full renderer. Re-anchor once, not per draw.
        if rows.len() < height && matches!(window.anchor, Anchor::Top(_)) && !self.chat.is_empty() {
            if self.has_selection() {
                // The walk ran out of content: the transcript's total is the window's start plus
                // the rows it walked, so the selection rebases onto the tail frame without an
                // exact geometry pass.
                let Anchor::Top(offset) = window.anchor else {
                    unreachable!("the branch matched a top anchor");
                };
                let total = offset + rows.len();
                self.rebase_top_selection_to_tail(total);
                self.sparse_window = Some(SparseWindow {
                    anchor: Anchor::Tail(0),
                    detail: self.detail,
                    width,
                    visible_rows: 0,
                    cursor: None,
                    pending: 0,
                });
                self.following = true;
                return self.visible_transcript_window(width, height);
            }
            self.sparse_window = Some(SparseWindow {
                anchor: Anchor::Tail(0),
                detail: self.detail,
                width,
                visible_rows: 0,
                cursor: None,
                pending: 0,
            });
            self.following = true;
            return self.visible_transcript_window(width, height);
        }
        rows.truncate(height);
        window.visible_rows = rows.len();
        self.sparse_window = Some(window);
        self.window_shows_tail = shows_tail;
        // The mode-exit follow-state recompute (operator directive 2026-09-26): a paused window
        // whose re-walked rows reach the tail is at the bottom.
        if detail_transition && !self.following && shows_tail {
            self.following = true;
        }
        let start = match window.anchor {
            Anchor::Tail(distance) => TAIL_SELECTION_ORIGIN
                .saturating_sub(distance)
                .saturating_sub(rows.len()),
            Anchor::Top(offset) => offset,
        };
        (rows, start)
    }

    pub(super) fn sparse_entry_rows(&mut self, index: usize, width: usize) -> EntryRows {
        #[cfg(test)]
        super::layout::ENTRY_VISITS.with(|count| count.set(count.get() + 1));
        self.sparse_entries.insert(index);
        let detail = match self.detail {
            Detail::Overview => 0,
            Detail::Details => 1,
            Detail::All => 2,
        };
        let entry = &self.chat[index];
        // TS `precededByToolActivity` = the compact set.
        let preceded_by_tool = self.preceded_by_tool_activity(index);
        let spacing = self.entry_spacing(index, entry, self.paints_first(index), preceded_by_tool);
        if Self::entry_cacheable(entry) {
            if let Some(layout) = &self.entry_layout[index][detail] {
                if layout.spacing == spacing {
                    return EntryRows::Packed(layout.rows.clone());
                }
            }
        }
        let rows = std::sync::Arc::new(self.render_entry(
            index,
            entry,
            width,
            self.paints_first(index),
            preceded_by_tool,
        ));
        if Self::entry_cacheable(entry) {
            // The cache is storage, not output: rows stay resident for
            // the process lifetime, so they store packed.
            if let Some(packed) = RowPack::pack(&rows) {
                let packed = std::sync::Arc::new(packed);
                self.entry_layout[index][detail] = Some(EntryLayout {
                    spacing,
                    rows: packed.clone(),
                });
                // A huge entry's rendered rows are the transcript's biggest single transient, so
                // the rows drop BEFORE the trim; the gate keeps ordinary entries from paying one.
                let huge = rows.len() >= HUGE_PACKED_ROWS;
                drop(rows);
                if huge {
                    pa_types::memory_release::trim_freed_heap();
                }
                return EntryRows::Packed(packed);
            }
        }
        EntryRows::Fresh(rows)
    }
}
