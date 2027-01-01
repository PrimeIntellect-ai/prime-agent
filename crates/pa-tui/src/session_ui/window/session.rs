use anyhow::Result;
use pa_types::daemon::{DaemonCommand, TranscriptPage};
use serde_json::{Map, Value};

use super::{
    LoadedPage, PageKind, ReaderAnchor, RebuildPages, SessionUi, TranscriptPageNote,
    TranscriptRebuild, CHUNK_MESSAGES,
};
use crate::chat::{ChatEntry, StatusKind};
use crate::view::AgentView;

impl SessionUi {
    /// Whether the viewport needs a page that is not yet in flight.
    pub(crate) fn wants_transcript_page(&self, view: &AgentView) -> bool {
        self.window.next_page(view).is_some()
    }

    /// Start the page the viewport needs, if any. Runs at the loop top after a paint,
    /// so the visible range is the painted one.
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

    /// The follow key and the exit flush: a resident run cut off from the tail drops.
    pub(crate) fn collapse_transcript_window(&mut self, view: &mut AgentView) {
        let dropped = self.window.collapse_to_tail(view);
        if dropped > 0 {
            view.older_history_loading = false;
            self.shift_tail_indices(-(dropped as isize));
            self.dirty = true;
        }
    }

    /// The session's chat indices all point into the tail: rows changing above it
    /// move them.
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

    /// Where the paused reader sits, captured before a transcript replace.
    pub(crate) fn reader_anchor(&self, view: &AgentView) -> Option<ReaderAnchor> {
        let (entry, row) = view.reader_position()?;
        self.window.reader_anchor(entry, row)
    }

    /// Reload the anchor's chunk on the (re)attached session while the old rows are still on
    /// screen. `None` when the anchor needs no page or the old branch no longer holds it.
    pub(crate) async fn load_reader_anchor(
        &self,
        anchor: Option<&ReaderAnchor>,
    ) -> Option<LoadedPage> {
        self.reader_anchor_fetch(anchor).await
    }

    /// [`Self::load_reader_anchor`] over a client clone.
    fn reader_anchor_fetch(
        &self,
        anchor: Option<&ReaderAnchor>,
    ) -> impl std::future::Future<Output = Option<LoadedPage>> + Send + 'static {
        let target = match anchor {
            Some(ReaderAnchor::Chunk { leaf_id, page, .. }) => {
                Some((leaf_id.clone(), page.clone()))
            }
            _ => None,
        };
        let client = self.client.clone();
        let active_session_id = self.active_session_id.clone();
        async move {
            let (leaf_id, page) = target?;
            // The UI request budget bounds it, and a late page follows the tail instead.
            tokio::time::timeout(
                std::time::Duration::from_millis(super::UI_REQUEST_TIMEOUT_MS),
                fetch_page(&client, active_session_id, leaf_id, page),
            )
            .await
            .ok()?
            .ok()
        }
    }

    /// Put the reader back on their entry in the rebuilt view; follow the tail when their place
    /// is gone (another branch, a tail that moved past it).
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

    /// Rebuild the view from a re-attach snapshot, keeping a paused reader on their entry.
    pub(crate) async fn resync_view(&mut self, anchor: Option<ReaderAnchor>, view: &mut AgentView) {
        let loaded = self.load_reader_anchor(anchor.as_ref()).await;
        self.rebuild_view(view, &super::RebuildKind::Resync);
        self.restore_reader(anchor, loaded, view);
    }

    /// Re-read the transcript tail and replace the view with it (the navigation,
    /// fork, import, and reload rebuilds), keeping a paused reader on their entry while
    /// the branch still holds it. Best effort: a failed fetch keeps the view.
    pub(crate) async fn rebuild_transcript(&mut self, view: &mut AgentView) {
        let (rebuild, pages) = self.begin_transcript_rebuild(view);
        let pages = pages.await;
        self.finish_transcript_rebuild(rebuild, pages, view);
    }

    /// [`Self::rebuild_transcript`] off the UI loop; `then` runs once the rebuilt transcript
    /// landed.
    pub(in crate::session_ui) fn spawn_transcript_rebuild<F>(
        &mut self,
        view: &mut AgentView,
        then: F,
    ) where
        F: FnOnce(&mut SessionUi, &mut AgentView) + Send + 'static,
    {
        let (rebuild, pages) = self.begin_transcript_rebuild(view);
        self.run_off_loop("Loading the transcript…", async move {
            let pages = pages.await;
            move |ui: &mut SessionUi, view: &mut AgentView| {
                ui.finish_transcript_rebuild(rebuild, pages, view);
                then(ui, view);
            }
        });
    }

    /// Fence the window and fetch the rebuild's pages over a client clone: the tail, and the
    /// paused reader's anchor page (validated against the old branch, independent of the tail).
    fn begin_transcript_rebuild(
        &mut self,
        view: &mut AgentView,
    ) -> (
        TranscriptRebuild,
        impl std::future::Future<Output = RebuildPages> + Send + 'static,
    ) {
        let rebuild = TranscriptRebuild {
            anchor: self.reader_anchor(view),
            incomplete_history: self.window.incomplete(),
        };
        self.window.retire();
        view.older_history_loading = false;
        self.last_status_index = None;
        self.pressed_click = None;
        let client = self.client.clone();
        let active_session_id = self.active_session_id.clone();
        let anchor_page = self.reader_anchor_fetch(rebuild.anchor.as_ref());
        let pages = async move {
            let (data, anchor_page) = tokio::join!(
                super::ui_request(
                    &client,
                    DaemonCommand::GetMessages {
                        id: None,
                        active_session_id,
                        page: Some(TranscriptPage::End {
                            before: None,
                            limit: CHUNK_MESSAGES,
                        }),
                        capabilities: Some(crate::session_ui::attach_capabilities()),
                        rest: Map::default(),
                    },
                ),
                anchor_page,
            );
            let leaf_id = data
                .as_ref()
                .ok()
                .and_then(|data| data.get("historyLeafId"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            let tail = match data {
                Ok(data) => parse_page(data).await.ok(),
                Err(_) => None,
            };
            RebuildPages {
                leaf_id,
                tail,
                anchor_page,
            }
        };
        (rebuild, pages)
    }

    fn finish_transcript_rebuild(
        &mut self,
        rebuild: TranscriptRebuild,
        pages: RebuildPages,
        view: &mut AgentView,
    ) {
        let Some(page) = pages.tail else {
            // The resident rows may no longer match the branch: page no further.
            self.window.failed = true;
            if rebuild.incomplete_history {
                view.push_entry(ChatEntry::Status {
                    text: "Transcript refresh failed; displayed history may be incomplete or stale. Reopen the session to retry.".to_string(),
                    kind: StatusKind::Warning,
                });
                self.dirty = true;
            }
            return;
        };
        self.window.reset(
            pages.leaf_id,
            page.first_id.filter(|_| page.more),
            page.seam,
        );
        view.clear_chat();
        for entry in page.entries {
            view.push_entry(entry);
        }
        self.restore_reader(rebuild.anchor, pages.anchor_page, view);
    }
}

/// One display-transcript page validated against the attached branch `leaf_id`.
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
    // A read-only request can safely retry once on a live link. Keep
    // the same cursor; a second failure must not masquerade as an empty page.
    let data = match client.request_ok(command.clone()).await {
        Ok(data) => data,
        Err(error) if crate::daemon_client::is_daemon_timeout(&error) => return Err(error),
        Err(_) => client.request_ok(command).await?,
    };
    // Require the echo so workers that ignore the anchor fail closed.
    if data.get("historyLeafId").and_then(Value::as_str) != Some(leaf_id.as_str()) {
        return Err(anyhow::anyhow!("unverified history branch anchor"));
    }
    parse_page(data).await
}

/// Decode a page response off the UI thread.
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
