use super::{layout::EntryLayout, layout::EntryRows, layout::RowPack, AgentView};
use crate::chat::Detail;

const HUGE_PACKED_ROWS: usize = 8192;

use crate::Line;

#[cfg(test)]
thread_local! {
    pub(super) static SPLASH_RENDERS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static TAIL_RENDERS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
#[path = "lazy_tests.rs"]
mod tests;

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
    pub(super) fn sparse_window_is_tail_anchored(&self) -> bool {
        self.sparse_window
            .is_some_and(|window| matches!(window.anchor, Anchor::Tail(_)))
    }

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
                let above = match window.cursor {
                    Some((section, _)) => index + 1 < section,
                    None => index + 1 < self.chat.len(),
                };
                if !self.following {
                    window.anchor = Anchor::Tail((distance as isize + delta).max(0) as usize);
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

    pub(super) fn prepend_cursor_spacing(&self, prepended: usize) -> Option<bool> {
        let (section, _) = self.sparse_window?.cursor?;
        let index = section.checked_sub(1)? + prepended;
        self.chat.get(index)?.is_envelope_row().then(|| {
            self.conversation_leading(index, self.entry_detail(index).tool_output_expanded())
        })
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

    pub(crate) fn reader_position(&self) -> Option<(usize, usize)> {
        if self.following {
            return None;
        }
        let (section, row) = self.sparse_window?.cursor?;
        (1..=self.chat.len())
            .contains(&section)
            .then(|| (section - 1, row))
    }

    pub(crate) fn viewport_at_top(&self) -> bool {
        self.sparse_window
            .is_some_and(|window| matches!(window.cursor, Some((0, _) | (1, 0))))
    }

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

    pub(super) fn note_dropped_entries(&mut self, count: usize) {
        if let Some(window) = &mut self.sparse_window {
            window.cursor = window.cursor.and_then(|(section, row)| {
                Some((section.checked_sub(count).filter(|s| *s > 0)?, row))
            });
        }
    }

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
        let mut section_rows = |view: &mut Self, section: usize| {
            if section == 0 {
                let splash = splash.get_or_insert_with(|| {
                    #[cfg(test)]
                    SPLASH_RENDERS.with(|count| count.set(count.get() + 1));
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
        self.click.window_sections.clear();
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
            self.window_shows_tail = self.scroll_top >= self.last_max_scroll;
            if self.detail_transition {
                self.detail_transition = false;
                if !self.following && self.window_shows_tail {
                    self.following = true;
                }
            }
            return (rows, self.scroll_top);
        }
        let mut window = self.sparse_window.expect("sparse window established above");
        if !self.following && height != self.window_rows {
            if let Anchor::Tail(distance) = &mut window.anchor {
                *distance = distance
                    .saturating_add(self.window_rows)
                    .saturating_sub(height);
            }
        }
        self.prepare_layout(width);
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
        let mut section_rows = |view: &mut Self, section: usize| -> EntryRows {
            if section == 0 {
                let splash = splash.get_or_insert_with(|| {
                    #[cfg(test)]
                    SPLASH_RENDERS.with(|count| count.set(count.get() + 1));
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
        let mut shows_tail = false;
        let mut filled_to_section_end = false;
        while rows.len() < height && section <= last {
            let source = section_rows(self, section);
            let from = row.min(source.len());
            let to = from.saturating_add(height - rows.len()).min(source.len());
            let before = rows.len();
            rows.extend(source.range(from, to));
            filled_to_section_end = to == source.len();
            shows_tail = section == last && to == source.len();
            if before < rows.len() && section >= 1 && section < last {
                let edit_diff_rows = self.entry_edit_diff_rows(section - 1);
                self.click.record_window_section(
                    section - 1,
                    from,
                    before,
                    rows.len(),
                    edit_diff_rows,
                );
            }
            section += 1;
            row = 0;
        }
        if rows.len() == height && section <= last && filled_to_section_end {
            let mut peek = section;
            while peek <= last && section_rows(self, peek).is_empty() {
                peek += 1;
            }
            shows_tail = peek > last;
        }
        if rows.len() < height && matches!(window.anchor, Anchor::Top(_)) && !self.chat.is_empty() {
            if self.has_selection() {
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
            if let Some(packed) = RowPack::pack(&rows) {
                let packed = std::sync::Arc::new(packed);
                self.entry_layout[index][detail] = Some(EntryLayout {
                    spacing,
                    rows: packed.clone(),
                });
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
