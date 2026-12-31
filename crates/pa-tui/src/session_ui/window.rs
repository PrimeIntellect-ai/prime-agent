//! The transcript window: the resident run of display-transcript chunks above the
//! live tail. A chunk loads before the viewport reaches the resident edge, and the
//! chunk farthest from the viewport is evicted, so the view holds a bounded slice of
//! a session of any length. The tail (the attach rows plus live appends) is never
//! evicted.

use std::collections::VecDeque;

use pa_types::daemon::TranscriptPage;
#[cfg(all(test, unix))]
use serde_json::Value;

use super::{last_assistant_text_of, ui_request, RebuildKind, SessionUi, UI_REQUEST_TIMEOUT_MS};
use crate::chat::{ChatEntry, StatusKind};
use crate::snapshot::BackfillSeam;
use crate::view::AgentView;

mod session;

/// Messages per page request.
pub(crate) const CHUNK_MESSAGES: usize = 256;
/// Fetched chunks resident above the tail.
const RESIDENT_CHUNKS: usize = 8;
/// A page loads once the viewport is this many entries from the resident edge.
const PREFETCH_ENTRIES: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PageKind {
    /// Above the resident run.
    Older,
    /// Between the resident run and the tail (closing the gap).
    Newer,
    /// The session's first page, replacing the resident run.
    Head,
}

pub(crate) struct TranscriptPageNote {
    pub epoch: u64,
    pub kind: PageKind,
    pub request: TranscriptPage,
    pub page: std::result::Result<LoadedPage, String>,
}

pub(crate) struct LoadedPage {
    entries: Vec<ChatEntry>,
    seam: BackfillSeam,
    first_id: Option<String>,
    last_id: Option<String>,
    more: bool,
}

struct Chunk {
    first_id: String,
    last_id: String,
    entries: usize,
    seam: BackfillSeam,
    /// The request that loaded the chunk: replaying it on the same branch reloads the same rows.
    page: TranscriptPage,
}

/// Where a paused reader sits, captured before the transcript is replaced so the rebuilt view
/// can put them back.
pub(crate) enum ReaderAnchor {
    /// Inside the tail: restorable while the rebuilt tail starts at the same row.
    Tail {
        tail_first_id: String,
        entry: usize,
        row: usize,
    },
    /// Inside a resident chunk: its page is reloaded, validated against the old branch.
    Chunk {
        leaf_id: String,
        page: TranscriptPage,
        /// The tail's first row when the chunk joined the tail directly.
        joins_tail: Option<String>,
        start_resident: bool,
        entry: usize,
        row: usize,
    },
}

#[derive(Default)]
pub(crate) struct TranscriptWindow {
    /// The attached branch: every page request is validated against it.
    leaf_id: Option<String>,
    /// The tail's oldest row; `None` when nothing older than the tail exists.
    tail_first_id: Option<String>,
    tail_seam: BackfillSeam,
    chunks: VecDeque<Chunk>,
    /// The oldest resident row is the session's first.
    start_resident: bool,
    /// Rows between the resident chunks and the tail are evicted; one status row
    /// marks the boundary.
    gap: bool,
    head_requested: bool,
    /// A page failed: no more pages until the next reset.
    failed: bool,
    /// Scroll-up rows owed to the older page: it applies them when it lands.
    pending_scroll_up: usize,
    epoch: u64,
    /// Dropping the handle aborts the in-flight page; the epoch fences a note
    /// that was already queued.
    fetch: Option<tokio_util::task::AbortOnDropHandle<()>>,
}

impl TranscriptWindow {
    /// Start over on a freshly replaced transcript: the view holds only the tail.
    pub(crate) fn reset(
        &mut self,
        leaf_id: Option<String>,
        tail_first_id: Option<String>,
        tail_seam: BackfillSeam,
    ) {
        let epoch = self.epoch.wrapping_add(1);
        *self = Self {
            start_resident: tail_first_id.is_none(),
            leaf_id,
            tail_first_id,
            tail_seam,
            epoch,
            ..Self::default()
        };
    }

    /// Fence the in-flight page without touching the resident rows.
    pub(crate) fn retire(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        self.fetch = None;
    }

    /// Abandon the in-flight page; a note that already arrived still applies.
    pub(crate) fn retire_fetch(&mut self) {
        self.fetch = None;
    }

    /// Whether history the view does not hold exists (or is being loaded).
    pub(crate) fn incomplete(&self) -> bool {
        !self.start_resident || self.gap || self.fetch.is_some()
    }

    /// The top key: the session's first page replaces the resident run.
    pub(crate) fn request_head(&mut self) {
        self.head_requested = !self.start_resident;
        self.pending_scroll_up = 0;
    }

    fn resident_entries(&self) -> usize {
        self.chunks.iter().map(|chunk| chunk.entries).sum()
    }

    fn tail_start(&self) -> usize {
        self.resident_entries() + usize::from(self.gap)
    }

    /// The page the viewport needs next, if any.
    fn next_page(&self, view: &AgentView) -> Option<(PageKind, TranscriptPage)> {
        if self.fetch.is_some() || self.failed {
            return None;
        }
        let tail_first_id = self.tail_first_id.clone()?;
        if self.head_requested {
            let page = TranscriptPage::Start {
                after: None,
                until: Some(tail_first_id),
                limit: CHUNK_MESSAGES,
            };
            return Some((PageKind::Head, page));
        }
        let (first, last) = view.visible_entries()?;
        if !self.start_resident && first < PREFETCH_ENTRIES {
            let before = self
                .chunks
                .front()
                .map_or(tail_first_id, |chunk| chunk.first_id.clone());
            let page = TranscriptPage::End {
                before: Some(before),
                limit: CHUNK_MESSAGES,
            };
            return Some((PageKind::Older, page));
        }
        let back = self.chunks.back()?;
        if self.gap && last + PREFETCH_ENTRIES >= self.resident_entries() {
            let page = TranscriptPage::Start {
                after: Some(back.last_id.clone()),
                until: Some(tail_first_id),
                limit: CHUNK_MESSAGES,
            };
            return Some((PageKind::Newer, page));
        }
        None
    }

    /// Fold a loaded page into the view. Returns how many entries the rows above
    /// the tail grew by (negative when they shrank).
    fn apply(
        &mut self,
        kind: PageKind,
        request: TranscriptPage,
        page: LoadedPage,
        view: &mut AgentView,
    ) -> isize {
        let (Some(first_id), Some(last_id)) = (page.first_id, page.last_id) else {
            match kind {
                PageKind::Older | PageKind::Head => self.start_resident = true,
                PageKind::Newer => self.gap = false,
            }
            self.head_requested = false;
            return 0;
        };
        let mut entries = page.entries;
        // A page that reaches the tail joins it, as an older page joins what lies below.
        if kind != PageKind::Older && !page.more {
            crate::snapshot::join_backfilled_entries(&mut entries, self.tail_seam);
        }
        let chunk = |entries: usize| Chunk {
            first_id,
            last_id,
            entries,
            seam: page.seam,
            page: request,
        };
        match kind {
            PageKind::Older => {
                let top_seam = self.chunks.front().map_or(self.tail_seam, |top| top.seam);
                crate::snapshot::join_backfilled_entries(&mut entries, top_seam);
                let count = entries.len();
                view.prepend_entries(entries);
                self.chunks.push_front(chunk(count));
                self.start_resident = !page.more;
                let mut grown = count as isize;
                if self.chunks.len() > RESIDENT_CHUNKS {
                    grown += self.evict_newest(view);
                }
                if self.pending_scroll_up > 0 {
                    view.scroll_by(-(std::mem::take(&mut self.pending_scroll_up) as isize));
                }
                grown
            }
            PageKind::Newer => {
                let at = self.resident_entries();
                // The page joins the chunk it continues: a restored or head chunk never met
                // the rows after it.
                let superseded = self.chunks.back_mut().map_or(0, |back| {
                    let rows = &view.chat[at - back.entries..at];
                    let superseded = crate::snapshot::superseded_by_seam(rows, page.seam);
                    back.entries -= superseded;
                    superseded
                });
                let count = entries.len();
                if page.more {
                    entries.push(gap_row());
                }
                view.replace_entries(at - superseded..at + 1, entries);
                self.chunks.push_back(chunk(count));
                self.gap = page.more;
                let mut grown = count as isize - isize::from(!page.more) - superseded as isize;
                if self.chunks.len() > RESIDENT_CHUNKS {
                    let oldest = self.chunks.pop_front().map_or(0, |chunk| chunk.entries);
                    view.drop_leading_entries(oldest);
                    self.start_resident = false;
                    grown -= oldest as isize;
                }
                grown
            }
            PageKind::Head => {
                let replaced = self.tail_start();
                let count = entries.len();
                if page.more {
                    entries.push(gap_row());
                }
                let inserted = entries.len();
                view.drop_leading_entries(replaced);
                view.prepend_entries(entries);
                view.scroll_to_top();
                self.chunks = VecDeque::from([chunk(count)]);
                self.gap = page.more;
                self.start_resident = true;
                self.head_requested = false;
                inserted as isize - replaced as isize
            }
        }
    }

    /// Scroll the viewport; a scroll up at the top of the resident rows, while older history is
    /// still to load, is owed to the older page.
    pub(crate) fn scroll(&mut self, delta: isize, view: &mut AgentView) {
        if delta < 0 && view.viewport_at_top() && !self.start_resident && !self.failed {
            self.pending_scroll_up += delta.unsigned_abs();
        } else {
            self.pending_scroll_up = 0;
            view.scroll_by(delta);
        }
    }

    /// A selection auto-scroll drops the owed rows.
    pub(crate) fn scroll_selection(
        &mut self,
        direction: isize,
        col: usize,
        view: &mut AgentView,
    ) -> bool {
        self.pending_scroll_up = 0;
        view.scroll_selection(direction, col)
    }

    /// Evict the chunk next to the tail, leaving the gap row in its place.
    fn evict_newest(&mut self, view: &mut AgentView) -> isize {
        let Some(newest) = self.chunks.pop_back() else {
            return 0;
        };
        let at = self.resident_entries();
        if self.gap {
            view.replace_entries(at..at + newest.entries, Vec::new());
            -(newest.entries as isize)
        } else {
            view.replace_entries(at..at + newest.entries, vec![gap_row()]);
            self.gap = true;
            1 - newest.entries as isize
        }
    }

    /// The anchor of a reader paused with row `row` of `entry` at the viewport top.
    fn reader_anchor(&self, entry: usize, row: usize) -> Option<ReaderAnchor> {
        let tail_start = self.tail_start();
        if entry >= tail_start {
            // Without an older-history anchor nothing ties the tail to its rebuilt successor.
            return Some(ReaderAnchor::Tail {
                tail_first_id: self.tail_first_id.clone()?,
                entry: entry - tail_start,
                row,
            });
        }
        let mut start = 0;
        for (index, chunk) in self.chunks.iter().enumerate() {
            if entry < start + chunk.entries {
                let last = index + 1 == self.chunks.len();
                return Some(ReaderAnchor::Chunk {
                    leaf_id: self.leaf_id.clone()?,
                    page: chunk.page.clone(),
                    joins_tail: (last && !self.gap)
                        .then(|| self.tail_first_id.clone())
                        .flatten(),
                    start_resident: index == 0 && self.start_resident,
                    entry: entry - start,
                    row,
                });
            }
            start += chunk.entries;
        }
        None
    }

    /// Put a reloaded anchor chunk above the freshly reset tail. Returns how many entries
    /// the rows above the tail grew by; `None` when the page came back empty.
    fn restore_chunk(
        &mut self,
        page: TranscriptPage,
        loaded: LoadedPage,
        joins_tail: Option<&str>,
        start_resident: bool,
        view: &mut AgentView,
    ) -> Option<isize> {
        let (Some(first_id), Some(last_id)) = (loaded.first_id, loaded.last_id) else {
            return None;
        };
        let joins = joins_tail.is_some() && joins_tail == self.tail_first_id.as_deref();
        let mut entries = loaded.entries;
        if joins {
            crate::snapshot::join_backfilled_entries(&mut entries, self.tail_seam);
        }
        let count = entries.len();
        if !joins {
            entries.push(gap_row());
        }
        let inserted = entries.len();
        view.prepend_entries(entries);
        self.chunks = VecDeque::from([Chunk {
            first_id,
            last_id,
            entries: count,
            seam: loaded.seam,
            page,
        }]);
        self.gap = !joins;
        self.start_resident = start_resident;
        Some(inserted as isize)
    }

    /// Drop a disjoint resident run, leaving the contiguous tail. Returns how many
    /// entries the rows above the tail shrank by.
    fn collapse_to_tail(&mut self, view: &mut AgentView) -> usize {
        self.pending_scroll_up = 0;
        if !self.gap {
            return 0;
        }
        let dropped = self.tail_start();
        view.drop_leading_entries(dropped);
        self.chunks.clear();
        self.gap = false;
        self.start_resident = false;
        self.retire();
        dropped
    }
}

fn gap_row() -> ChatEntry {
    ChatEntry::Status {
        text: "Loading newer history\u{2026}".to_string(),
        kind: StatusKind::Info,
    }
}

/// A transcript rebuild's view-side state, captured before its pages are fetched.
pub(super) struct TranscriptRebuild {
    anchor: Option<ReaderAnchor>,
    incomplete_history: bool,
}

/// A transcript rebuild's fetched pages.
pub(super) struct RebuildPages {
    leaf_id: Option<String>,
    /// The decoded tail page; `None` when the fetch or its decode failed.
    tail: Option<LoadedPage>,
    anchor_page: Option<LoadedPage>,
}
#[cfg(all(test, unix))]
mod tests;
