use std::collections::VecDeque;

use anyhow::Result;
use pa_types::daemon::{DaemonCommand, TranscriptPage};
use serde_json::{Map, Value};

use super::SessionUi;
use crate::chat::{ChatEntry, StatusKind};
use crate::snapshot::BackfillSeam;
use crate::view::AgentView;

pub(crate) const CHUNK_MESSAGES: usize = 256;
const RESIDENT_CHUNKS: usize = 8;
const PREFETCH_ENTRIES: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PageKind {
    Older,
    Newer,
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
    page: TranscriptPage,
}

pub(crate) enum ReaderAnchor {
    Tail {
        tail_first_id: String,
        entry: usize,
        row: usize,
    },
    Chunk {
        leaf_id: String,
        page: TranscriptPage,
        joins_tail: Option<String>,
        start_resident: bool,
        entry: usize,
        row: usize,
    },
}

#[derive(Default)]
pub(crate) struct TranscriptWindow {
    leaf_id: Option<String>,
    tail_first_id: Option<String>,
    tail_seam: BackfillSeam,
    chunks: VecDeque<Chunk>,
    start_resident: bool,
    gap: bool,
    head_requested: bool,
    failed: bool,
    pending_scroll_up: usize,
    epoch: u64,
    fetch: Option<tokio_util::task::AbortOnDropHandle<()>>,
}

impl TranscriptWindow {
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

    pub(crate) fn retire(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        self.fetch = None;
    }

    pub(crate) fn retire_fetch(&mut self) {
        self.fetch = None;
    }

    pub(crate) fn incomplete(&self) -> bool {
        !self.start_resident || self.gap || self.fetch.is_some()
    }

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

    pub(crate) fn scroll(&mut self, delta: isize, view: &mut AgentView) {
        if delta < 0 && view.viewport_at_top() && !self.start_resident && !self.failed {
            self.pending_scroll_up += delta.unsigned_abs();
        } else {
            self.pending_scroll_up = 0;
            view.scroll_by(delta);
        }
    }

    pub(crate) fn scroll_selection(
        &mut self,
        direction: isize,
        col: usize,
        view: &mut AgentView,
    ) -> bool {
        self.pending_scroll_up = 0;
        view.scroll_selection(direction, col)
    }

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

    fn reader_anchor(&self, entry: usize, row: usize) -> Option<ReaderAnchor> {
        let tail_start = self.tail_start();
        if entry >= tail_start {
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

impl SessionUi {
    pub(crate) fn wants_transcript_page(&self, view: &AgentView) -> bool {
        self.window.next_page(view).is_some()
    }

    pub(crate) fn spawn_transcript_page(&mut self, view: &mut AgentView) {
        let Some((kind, page)) = self.window.next_page(view) else {
            return;
        };
        if kind != PageKind::Newer {
            view.older_history_loading = true;
            self.dirty = true;
        }
        let client = self.client.clone();
        let active_session_id = self.active_session_id.clone();
        let epoch = self.window.epoch;
        let leaf_id = self.window.leaf_id.clone();
        let notes = self.page_notes.clone();
        let task = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
            let loaded = async {
                let leaf_id =
                    leaf_id.ok_or_else(|| anyhow::anyhow!("missing history branch anchor"))?;
                fetch_page(&client, active_session_id, leaf_id, page.clone()).await
            }
            .await
            .map_err(|error| error.to_string());
            let _ = notes.send(TranscriptPageNote {
                epoch,
                kind,
                request: page,
                page: loaded,
            });
        }));
        self.window.fetch = Some(task);
    }

    pub(crate) fn apply_transcript_page(&mut self, note: TranscriptPageNote, view: &mut AgentView) {
        if note.epoch != self.window.epoch {
            return;
        }
        self.window.fetch = None;
        view.older_history_loading = false;
        let page = match note.page {
            Ok(page) => page,
            Err(error) => {
                self.window.failed = true;
                view.push_entry(ChatEntry::Status {
                    text: format!(
                        "History could not be loaded: {error}. Reopen the session to retry."
                    ),
                    kind: StatusKind::Warning,
                });
                self.dirty = true;
                return;
            }
        };
        if self.last_assistant_text.is_none() {
            self.last_assistant_text = super::last_assistant_text_of(&page.entries);
        }
        let grown = self.window.apply(note.kind, note.request, page, view);
        self.shift_tail_indices(grown);
        self.pressed_click = None;
        self.trim_after_frame = true;
        self.dirty = true;
    }

    pub(crate) fn collapse_transcript_window(&mut self, view: &mut AgentView) {
        let dropped = self.window.collapse_to_tail(view);
        if dropped > 0 {
            view.older_history_loading = false;
            self.shift_tail_indices(-(dropped as isize));
            self.dirty = true;
        }
    }

    fn shift_tail_indices(&mut self, delta: isize) {
        for index in [
            &mut self.last_status_index,
            &mut self.streaming_index,
            &mut self.goal_view.last_status_index,
        ]
        .into_iter()
        .flatten()
        {
            *index = index.saturating_add_signed(delta);
        }
    }

    pub(crate) fn reader_anchor(&self, view: &AgentView) -> Option<ReaderAnchor> {
        let (entry, row) = view.reader_position()?;
        self.window.reader_anchor(entry, row)
    }

    pub(crate) async fn load_reader_anchor(
        &self,
        anchor: Option<&ReaderAnchor>,
    ) -> Option<LoadedPage> {
        let Some(ReaderAnchor::Chunk { leaf_id, page, .. }) = anchor else {
            return None;
        };
        let fetch = fetch_page(
            &self.client,
            self.active_session_id.clone(),
            leaf_id.clone(),
            page.clone(),
        );
        tokio::time::timeout(
            std::time::Duration::from_millis(super::UI_REQUEST_TIMEOUT_MS),
            fetch,
        )
        .await
        .ok()?
        .ok()
    }

    pub(crate) fn restore_reader(
        &mut self,
        anchor: Option<ReaderAnchor>,
        loaded: Option<LoadedPage>,
        view: &mut AgentView,
    ) {
        match (anchor, loaded) {
            (
                Some(ReaderAnchor::Tail {
                    tail_first_id,
                    entry,
                    row,
                }),
                _,
            ) if self.window.tail_first_id.as_ref() == Some(&tail_first_id) => {
                view.scroll_to_entry(entry, row);
            }
            (
                Some(ReaderAnchor::Chunk {
                    page,
                    joins_tail,
                    start_resident,
                    entry,
                    row,
                    ..
                }),
                Some(loaded),
            ) => match self.window.restore_chunk(
                page,
                loaded,
                joins_tail.as_deref(),
                start_resident,
                view,
            ) {
                Some(grown) => {
                    self.shift_tail_indices(grown);
                    view.scroll_to_entry(entry, row);
                }
                None => view.follow(),
            },
            _ => view.follow(),
        }
        self.dirty = true;
    }

    pub(crate) async fn resync_view(&mut self, anchor: Option<ReaderAnchor>, view: &mut AgentView) {
        let loaded = self.load_reader_anchor(anchor.as_ref()).await;
        self.rebuild_view(view, &super::RebuildKind::Resync);
        self.restore_reader(anchor, loaded, view);
    }

    pub(crate) async fn rebuild_transcript(&mut self, view: &mut AgentView) {
        let anchor = self.reader_anchor(view);
        let incomplete_history = self.window.incomplete();
        self.window.retire();
        view.older_history_loading = false;
        self.last_status_index = None;
        self.pressed_click = None;
        let (data, anchor_page) = tokio::join!(
            self.bounded_request(
                std::time::Duration::from_millis(super::UI_REQUEST_TIMEOUT_MS),
                DaemonCommand::GetMessages {
                    id: None,
                    active_session_id: self.active_session_id.clone(),
                    page: Some(TranscriptPage::End {
                        before: None,
                        limit: CHUNK_MESSAGES,
                    }),
                    capabilities: Some(crate::session_ui::attach_capabilities()),
                    rest: Map::default(),
                },
            ),
            self.load_reader_anchor(anchor.as_ref()),
        );
        let leaf_id = data
            .as_ref()
            .ok()
            .and_then(|data| data.get("historyLeafId"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let page = match data {
            Ok(data) => parse_page(data).await.ok(),
            Err(_) => None,
        };
        let Some(page) = page else {
            self.window.failed = true;
            if incomplete_history {
                view.push_entry(ChatEntry::Status {
                    text: "Transcript refresh failed; displayed history may be incomplete or stale. Reopen the session to retry.".to_string(),
                    kind: StatusKind::Warning,
                });
                self.dirty = true;
            }
            return;
        };
        self.window
            .reset(leaf_id, page.first_id.filter(|_| page.more), page.seam);
        view.clear_chat();
        for entry in page.entries {
            view.push_entry(entry);
        }
        self.restore_reader(anchor, anchor_page, view);
    }
}

async fn fetch_page(
    client: &crate::daemon_client::DaemonClient,
    active_session_id: String,
    leaf_id: String,
    page: TranscriptPage,
) -> Result<LoadedPage> {
    let command = DaemonCommand::GetMessages {
        id: None,
        active_session_id,
        page: Some(page),
        capabilities: Some(crate::session_ui::attach_capabilities()),
        rest: Map::from_iter([("historyLeafId".to_owned(), Value::String(leaf_id.clone()))]),
    };
    let data = match client.request_ok(command.clone()).await {
        Ok(data) => data,
        Err(error) if crate::daemon_client::is_daemon_timeout(&error) => return Err(error),
        Err(_) => client.request_ok(command).await?,
    };
    if data.get("historyLeafId").and_then(Value::as_str) != Some(leaf_id.as_str()) {
        return Err(anyhow::anyhow!("unverified history branch anchor"));
    }
    parse_page(data).await
}

async fn parse_page(mut data: Value) -> Result<LoadedPage> {
    let Some(Value::Array(messages)) = data.get_mut("messages").map(Value::take) else {
        return Err(anyhow::anyhow!("missing messages in history response"));
    };
    let id = |key: &str| data.get(key).and_then(Value::as_str).map(str::to_owned);
    let (first_id, last_id) = (id("firstEntryId"), id("lastEntryId"));
    let more = data.get("more").and_then(Value::as_bool).unwrap_or(false);
    let (entries, seam) = tokio::task::spawn_blocking(move || {
        crate::snapshot::transcript_with_backfill_seam(&messages)
    })
    .await?;
    Ok(LoadedPage {
        entries,
        seam,
        first_id,
        last_id,
        more,
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::daemon_client::DaemonClient;
    use crate::interactive::SessionSelection;
    use crate::session_ui::ActivityUpdates;
    use serde_json::json;
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::sync::mpsc;

    #[tokio::test]
    async fn a_rebuild_rejects_an_already_queued_backfill_note() {
        tokio::time::timeout(Duration::from_secs(10), async {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("backfill.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            write.write_all(b"{\"type\":\"daemon_hello\",\"protocol\":{\"name\":\"prime-agent.daemon\",\"version\":7},\"serverCapabilities\":[],\"clientId\":\"mock\"}\n").await.unwrap();
            let mut lines = BufReader::new(read).lines();
            while let Some(line) = lines.next_line().await.unwrap() {
                let request: Value = serde_json::from_str(&line).unwrap();
                let kind = request["command"]["type"].as_str().unwrap();
                let data = match kind {
                    "attach" => json!({
                        "activeSessionId": "s1", "snapshot": {
                            "activeSessionId": "s1", "summary": {"id": "s1", "cwd": "/tmp"},
                            "state": {"sessionId": "s1", "cwd": "/tmp", "isStreaming": false, "leafId": "leaf"},
                            "messages": [], "historyBeforeEntryId": "e1", "lastEventSequence": 0,
                        }, "replay": {"status": "complete", "toSequence": 0},
                        "lastEventSequence": 0,
                    }),
                    "get_messages" => {
                        json!({
                            "messages": [{"role": "user", "content": "rebuilt transcript", "timestamp": 1}],
                            "firstEntryId": "e2", "lastEntryId": "e2", "more": false,
                            "historyLeafId": "leaf",
                        })
                    }
                    _ => json!({}),
                };
                let mut reply = serde_json::to_vec(&json!({
                    "type": "response", "id": request["id"], "command": kind,
                    "success": true, "data": data,
                }))
                .unwrap();
                reply.push(b'\n');
                write.write_all(&reply).await.unwrap();
            }
        });
            let mut options =
                crate::interactive::tests::options(crate::interactive::ModelSelection::default());
        options.socket_path = socket.clone();
        options.session = SessionSelection::Attach("s1".to_string());
        let (client, _events) = DaemonClient::connect(&socket).await.unwrap();
        let (page_tx, mut page_rx) = mpsc::unbounded_channel();
        let mut session = SessionUi::open(
            client,
            &options,
            mpsc::unbounded_channel().0,
            mpsc::unbounded_channel().0,
            mpsc::unbounded_channel().0,
            mpsc::unbounded_channel().0,
            mpsc::unbounded_channel().0,
            mpsc::unbounded_channel().0,
            mpsc::unbounded_channel().0,
            mpsc::unbounded_channel().0,
            mpsc::unbounded_channel().0,
            ActivityUpdates {
                heartbeats: mpsc::unbounded_channel().0,
                bash: mpsc::unbounded_channel().0,
                factory: mpsc::unbounded_channel().0,
                library: mpsc::unbounded_channel().0,
                commands: mpsc::unbounded_channel().0,
            },
            page_tx.clone(),
        )
        .await
        .unwrap();
        let old_epoch = session.window.epoch;
        assert!(page_tx
            .send(TranscriptPageNote {
                epoch: old_epoch,
                kind: PageKind::Older,
                request: TranscriptPage::End {
                    before: Some("e1".to_string()),
                    limit: CHUNK_MESSAGES,
                },
                page: Ok(LoadedPage {
                    entries: crate::snapshot::transcript_to_entries(&[
                        json!({"role": "user", "content": "stale history", "timestamp": 0}),
                    ]),
                    seam: BackfillSeam::Preserve,
                    first_id: Some("e0".to_string()),
                    last_id: Some("e0".to_string()),
                    more: false,
                }),
            })
            .is_ok());
        let mut view = AgentView::new(crate::theme::Theme::builtin(
            "prime",
            crate::theme::ColorMode::TrueColor,
        ));
        session.rebuild_transcript(&mut view).await;
        assert_ne!(session.window.epoch, old_epoch);
        assert_eq!(view.chat.len(), 1, "rebuild applied the current transcript");
        let expected = view.chat.clone();
        session.apply_transcript_page(page_rx.try_recv().unwrap(), &mut view);
        assert_eq!(
            view.chat, expected,
            "an obsolete queued page cannot prepend rows after rebuild"
        );
        drop(session);
        server.abort();
        }).await.expect("mock session open, rebuild and stale-note delivery complete within ten seconds");
    }

    #[test]
    fn an_empty_anchor_page_restores_nothing() {
        let mut window = TranscriptWindow::default();
        window.reset(
            Some("leaf".to_string()),
            Some("tail".to_string()),
            BackfillSeam::Preserve,
        );
        let mut view = AgentView::new(crate::theme::Theme::builtin(
            "prime",
            crate::theme::ColorMode::TrueColor,
        ));
        let empty = LoadedPage {
            entries: Vec::new(),
            seam: BackfillSeam::Preserve,
            first_id: None,
            last_id: None,
            more: false,
        };
        let page = TranscriptPage::End {
            before: Some("tail".to_string()),
            limit: CHUNK_MESSAGES,
        };
        assert!(
            window
                .restore_chunk(page, empty, Some("tail"), false, &mut view)
                .is_none(),
            "the reader follows the tail instead of scrolling to a chunk that never came back"
        );
        assert!(view.chat.is_empty() && window.chunks.is_empty());
    }

    #[test]
    fn only_a_tail_with_an_older_history_anchor_restores_a_reader() {
        let mut window = TranscriptWindow::default();
        window.reset(Some("leaf".to_string()), None, BackfillSeam::Preserve);
        assert!(
            window.reader_anchor(3, 0).is_none(),
            "a whole-session tail cannot tell its rebuilt successor from another branch"
        );
        window.reset(
            Some("leaf".to_string()),
            Some("tail".to_string()),
            BackfillSeam::Preserve,
        );
        assert!(matches!(
            window.reader_anchor(3, 0),
            Some(ReaderAnchor::Tail { entry: 3, .. })
        ));
    }

    #[test]
    fn a_page_reaching_the_tail_joins_its_retry_seam() {
        let attempt = json!({
            "role": "assistant", "content": [], "stopReason": "error",
            "errorMessage": "attempt failed", "timestamp": 2,
        });
        let (entries, seam) = crate::snapshot::transcript_with_backfill_seam(&[
            json!({"role": "user", "content": "run", "timestamp": 1}),
            attempt,
        ]);
        let mut window = TranscriptWindow::default();
        window.reset(
            Some("leaf".to_string()),
            Some("tail".to_string()),
            BackfillSeam::RetryOutcome,
        );
        let mut view = AgentView::new(crate::theme::Theme::builtin(
            "prime",
            crate::theme::ColorMode::TrueColor,
        ));
        let page = LoadedPage {
            entries,
            seam,
            first_id: Some("e0".to_string()),
            last_id: Some("e1".to_string()),
            more: false,
        };
        let request = TranscriptPage::Start {
            after: None,
            until: Some("tail".to_string()),
            limit: CHUNK_MESSAGES,
        };
        window.apply(PageKind::Head, request, page, &mut view);
        assert_eq!(
            view.chat,
            vec![ChatEntry::User {
                text: "run".to_string()
            }],
            "the tail's retry outcome supersedes the attempt the head page ends with"
        );
    }

    #[test]
    fn a_newer_page_supersedes_the_failed_attempt_a_restored_chunk_ends_with() {
        let user = |text: &str| json!({"role": "user", "content": text, "timestamp": 1});
        let attempt = json!({
            "role": "assistant", "content": [], "stopReason": "error",
            "errorMessage": "attempt failed", "timestamp": 2,
        });
        let outcome = json!({
            "role": "custom", "customType": "provider_retry_outcome",
            "content": "Recovered after retries", "display": true,
            "details": { "success": true }, "timestamp": 3,
        });
        let answer = json!({
            "role": "assistant", "content": [{"type": "text", "text": "done"}], "timestamp": 4,
        });
        let page = |messages: &[Value], first: &str, last: &str| {
            let (entries, seam) = crate::snapshot::transcript_with_backfill_seam(messages);
            LoadedPage {
                entries,
                seam,
                first_id: Some(first.to_string()),
                last_id: Some(last.to_string()),
                more: false,
            }
        };
        let mut window = TranscriptWindow::default();
        window.reset(
            Some("leaf".to_string()),
            Some("tail".to_string()),
            BackfillSeam::Preserve,
        );
        let mut view = AgentView::new(crate::theme::Theme::builtin(
            "prime",
            crate::theme::ColorMode::TrueColor,
        ));
        view.push_entry(crate::snapshot::transcript_to_entries(&[user("later")]).remove(0));
        let anchor_page = TranscriptPage::End {
            before: Some("e2".to_string()),
            limit: CHUNK_MESSAGES,
        };
        let loaded = page(&[user("run"), attempt.clone()], "e0", "e1");
        let mut grown = window
            .restore_chunk(anchor_page, loaded, None, true, &mut view)
            .expect("a non-empty anchor page restores");
        let request = TranscriptPage::Start {
            after: Some("e1".to_string()),
            until: Some("tail".to_string()),
            limit: CHUNK_MESSAGES,
        };
        let newer = page(&[outcome.clone(), answer.clone()], "e2", "e3");
        grown += window.apply(PageKind::Newer, request, newer, &mut view);
        let full = crate::snapshot::transcript_to_entries(&[
            user("run"),
            attempt,
            outcome,
            answer,
            user("later"),
        ]);
        assert_eq!(
            view.chat, full,
            "the newer page's retry outcome supersedes the attempt the restored chunk ends with"
        );
        assert_eq!(grown, full.len() as isize - 1, "the rows above the tail");
        assert_eq!(window.tail_start(), full.len() - 1);
    }

    #[test]
    fn a_page_up_owed_to_the_older_page_moves_the_view_one_page() {
        let entries = |prefix: &str| -> Vec<ChatEntry> {
            (0..30)
                .map(|index| ChatEntry::User {
                    text: format!("{prefix} {index}"),
                })
                .collect()
        };
        let land = |paint_before_apply: bool| {
            let mut window = TranscriptWindow::default();
            window.reset(
                Some("leaf".to_string()),
                Some("t0".to_string()),
                BackfillSeam::Preserve,
            );
            let mut view = AgentView::new(crate::theme::Theme::builtin(
                "prime",
                crate::theme::ColorMode::TrueColor,
            ));
            view.splash_suppressed = true;
            for entry in entries("tail") {
                view.push_entry(entry);
            }
            view.render_frame(40, 16);
            while !view.viewport_at_top() {
                window.scroll(-(view.page_size() as isize), &mut view);
                view.render_frame(40, 16);
            }
            window.scroll(-(view.page_size() as isize), &mut view);
            if paint_before_apply {
                view.render_frame(40, 16);
            }
            let page = LoadedPage {
                entries: entries("older"),
                seam: BackfillSeam::Preserve,
                first_id: Some("o0".to_string()),
                last_id: Some("o29".to_string()),
                more: true,
            };
            let request = TranscriptPage::End {
                before: Some("t0".to_string()),
                limit: CHUNK_MESSAGES,
            };
            window.apply(PageKind::Older, request, page, &mut view);
            crate::app::render_frame_text(&mut view, 40, 16).join("\n")
        };
        let painted = land(true);
        assert!(
            painted.contains("older 29"),
            "the press at the top scrolls one page into the older rows:\n{painted}"
        );
        assert_eq!(
            land(false),
            painted,
            "a page that lands before the next paint completes the press once"
        );
    }
}
