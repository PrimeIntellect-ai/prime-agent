//! The data assembly and the input surface: the unified records, the row rebuild (the
//! reconciled roster+catalog with the query filter), the roster update apply, the saved-catalog
//! stream reconcile, and the selection/key/mouse dispatch residue.
use super::{
    build_rows, compute_rollups, filter_by_session_ids, filter_empty_sessions,
    filter_unified_sessions, parse_search_query, reconcile_unified_sessions, resolve_selection,
    scope_ancestors, scope_root, scope_to_subtree, subtree_contains, AgentsDetailMode,
    AgentsViewMode, AgentsViewRow, AgentsViewScope, Composer, OpenedRow, PathBuf,
    PressedMouseClick, RowKind, SavedCatalogRequest, SavedMore, ScopeRoot, SelectionEdge,
    SelectionKey, SessionSelection, Value, ANCHOR_LOADING_HINT, SAVED_CATALOG_PAGE_FILES,
};

impl AgentsViewMode {
    pub(super) fn records(&self) -> Vec<crate::agents_view_state::UnifiedRecord> {
        let scope_root_session = self
            .options
            .scope
            .as_ref()
            .and_then(|scope| scope.session_id.as_deref());
        reconcile_unified_sessions(&self.roster, &self.saved, scope_root_session)
    }

    /// Rebuild rows from the current roster, catalog, and query. A scoped run lists the scope
    /// root's subtree with the root's own row excluded; a gone scope root falls back.
    pub(super) fn rebuild_rows(&mut self) {
        let identity = self.rows.get(self.selected).map(|row| row.identity.clone());
        let records = self.records();
        // A scope frame whose root is gone drops, with the nearest fallback surfaced as a
        // status message.
        let mut scope_active = false;
        let scoped = match &self.options.scope {
            Some(scope) if !self.scope_dropped => {
                if let Some(scoped) = scope_to_subtree(&records, scope) {
                    scope_active = true;
                    self.scope_root = scope_root(&records, scope);
                    Some(scoped)
                } else {
                    self.scope_root = None;
                    self.scope_dropped = true;
                    self.set_status("Scope is no longer available; returned to the global view");
                    None
                }
            }
            _ => None,
        };
        self.scope_active = scope_active;
        let working: &[_] = match &scoped {
            Some(scoped) => scoped,
            None => &records,
        };
        // The empty-catalog filter preserves the anchor and the scope root; the search filter
        // keeps ancestors so a match never orphans its parent row.
        let mut preserved = Vec::new();
        if let Some(anchor) = self.options.anchor_session_id.as_deref() {
            preserved.push(anchor);
        }
        if let Some(scope) = self.options.scope.as_ref() {
            if let Some(session) = scope.session_id.as_deref() {
                preserved.push(session);
            }
        }
        let filtered = filter_empty_sessions(working, &preserved);
        let filtered = if self.query.trim().is_empty() {
            filtered
        } else if self.content_search.enabled {
            // Until the first scan lands the list is empty and says it is searching.
            self.content_search
                .matches()
                .map(|ids| filter_by_session_ids(&filtered, ids))
                .unwrap_or_default()
        } else {
            let parsed = parse_search_query(self.query.trim());
            filter_unified_sessions(&filtered, &parsed)
        };
        // The rollup runs over the full reconciled set, so a filter never changes a row's total.
        let rollups = compute_rollups(&records);
        let mut rows = build_rows(
            &filtered,
            self.options.scope.as_ref(),
            &self.expanded_parents,
            self.detail_mode == AgentsDetailMode::All,
            &rollups,
            &self.session_activity,
            self.options.anchor_session_id.as_deref(),
        );
        // The entry anchor's row may be nested: add its ancestors to the expansion below so this
        // pass reveals it.
        if let (true, Some(anchor)) = (
            self.anchor_selection_pending,
            self.options.anchor_session_id.as_deref(),
        ) {
            let anchor_scope = AgentsViewScope {
                session_id: Some(anchor.to_string()),
                active_session_id: None,
                session_name: None,
            };
            let outside_scope = scope_active
                && self
                    .options
                    .scope
                    .as_ref()
                    .and_then(|scope| scope.session_id.as_deref())
                    .and_then(|root| subtree_contains(&records, root, &anchor_scope))
                    == Some(false);
            if outside_scope {
                // An anchor whose full lineage misses the scope root never lists here.
                self.end_anchor_wait();
            } else {
                self.pending_ancestors
                    .get_or_insert_with(Vec::new)
                    .extend(scope_ancestors(&records, &anchor_scope));
            }
        }
        // Re-expand the drilled-in row's ancestors: a nested row appears only once its parent is
        // expanded (expand-and-rebuild until a pass reveals nothing new).
        if let Some(wanted) = self.pending_ancestors.take() {
            let mut added = true;
            while added {
                added = false;
                for row in &rows {
                    if !matches!(row.kind, RowKind::Agent | RowKind::Subagent) {
                        continue;
                    }
                    let session_id = row.summary.get("sessionId").and_then(Value::as_str);
                    if session_id.is_some_and(|id| wanted.iter().any(|w| w == id)) {
                        // The drilled row sits under the ONE merged line, so the reveal opens it.
                        if self.expanded_parents.insert(row.identity.clone()) {
                            added = true;
                        }
                    }
                }
                if added {
                    rows = build_rows(
                        &filtered,
                        self.options.scope.as_ref(),
                        &self.expanded_parents,
                        self.detail_mode == AgentsDetailMode::All,
                        &rollups,
                        &self.session_activity,
                        self.options.anchor_session_id.as_deref(),
                    );
                }
            }
        }
        // The machine-wide persistent shells head the unscoped, unsearched list.
        if !scope_active && self.query.trim().is_empty() {
            rows.splice(0..0, self.persistent_shell_rows(&records));
        }
        // Keep the selection on the same row across rebuilds, falling back to the carried
        // identity/key.
        self.selected = resolve_selection(
            &rows,
            self.selected,
            identity.as_deref().or(self.selected_identity.as_deref()),
            self.selected_key.as_ref(),
        );
        // The entry anchor lands the selection on its session's row once it appears. A carried row
        // keyed to the anchor session also counts (a persistent shell row, an unattachable child
        // opened through its root). The sync below pins the landing for later rebuilds.
        if let (true, Some(anchor)) = (
            self.anchor_selection_pending,
            self.options.anchor_session_id.as_deref(),
        ) {
            let on_anchor = |row: &AgentsViewRow| {
                row.selectable()
                    && row.summary.get("sessionId").and_then(Value::as_str) == Some(anchor)
            };
            let carried_on_anchor = self
                .selected_key
                .as_ref()
                .and_then(|key| key.session_id.as_deref())
                == Some(anchor);
            let is_carried = |row: &AgentsViewRow| {
                self.selected_identity.as_deref() == Some(row.identity.as_str())
            };
            let landed = match rows.get(self.selected) {
                Some(row) if on_anchor(row) || (carried_on_anchor && is_carried(row)) => {
                    Some(self.selected)
                }
                _ => rows.iter().position(on_anchor),
            };
            if let Some(index) = landed {
                self.selected = index;
                self.end_anchor_wait();
            }
        }
        self.rows = rows;
        if let Some(view) = self.shell_view.as_mut() {
            view.apply_activities(super::persistent_shells::activities(
                &self.persistent_shells,
                &self.rows,
            ));
        }
        // The armed confirm only rides a row the list still carries under the session key it
        // armed with: a removed, re-created, or re-keyed row retires it.
        if let Some(pending) = &self.pending_delete {
            let still_there = self.rows.iter().any(|row| row.identity == pending.identity);
            let unchanged_key = self
                .rows
                .iter()
                .find(|row| row.identity == pending.identity)
                .map(|row| self.armed_session_key(row))
                .is_some_and(|key| key == pending.session_key);
            if !still_there || !unchanged_key {
                self.pending_delete = None;
            }
        }
        self.sync_selected_row_state();
    }

    /// Apply one roster push (`changed` upserts, `removed` deletes,
    /// `resync` replaces the whole roster).
    pub(super) fn apply_roster_update(
        &mut self,
        changed: Vec<Value>,
        removed: Vec<String>,
        resync: bool,
    ) {
        if resync {
            self.roster.clear();
        }
        for entry in changed {
            let Some(agent_id) = entry.get("agentId").and_then(Value::as_str) else {
                continue;
            };
            if let Some(existing) = self
                .roster
                .iter_mut()
                .find(|row| row.get("agentId").and_then(Value::as_str) == Some(agent_id))
            {
                *existing = entry;
            } else {
                self.roster.push(entry);
            }
        }
        for agent_id in removed {
            self.roster.retain(|row| {
                row.get("agentId").and_then(Value::as_str) != Some(agent_id.as_str())
            });
        }
        self.rebuild_rows();
    }

    /// Track the selected row's identity and key: they survive rebuilds, and EVERY selection move
    /// refreshes them (a stale key would win the active-session-id fallback on the next rebuild).
    pub(super) fn sync_selected_row_state(&mut self) {
        if let Some(row) = self.rows.get(self.selected) {
            self.selected_identity = Some(row.identity.clone());
            self.selected_key = Some(crate::agents_view_forest::selection_key(&row.summary));
        } else {
            self.selected_identity = None;
            self.selected_key = None;
        }
    }

    /// Move the selection by `delta` selectable rows, refreshing the carried identity/key. The
    /// first move is an explicit user choice: it cancels the entry anchor's wait.
    pub(super) fn move_selection(&mut self, delta: isize) {
        self.anchor_selection_pending = false;
        self.search_return = None;
        self.clear_anchor_loading_hint();
        let selectable: Vec<usize> = self
            .rows
            .iter()
            .enumerate()
            .filter(|(_, row)| row.selectable())
            .map(|(index, _)| index)
            .collect();
        if selectable.is_empty() {
            self.selected = 0;
            self.sync_selected_row_state();
            return;
        }
        let current = selectable
            .iter()
            .position(|index| *index == self.selected)
            .unwrap_or(0);
        let next = (current as isize + delta).clamp(0, selectable.len() as isize - 1) as usize;
        self.selected = selectable[next];
        self.sync_selected_row_state();
        // The reply stays armed only while the selection sits on the targeted row.
        self.disarm_reply_off_selected();
    }

    /// Jump the selection to the first or last selectable row (`home`/`end` and their ctrl/super
    /// variants), with `move_selection`'s contract.
    pub(super) fn move_selection_to(&mut self, edge: SelectionEdge) {
        self.anchor_selection_pending = false;
        self.search_return = None;
        self.clear_anchor_loading_hint();
        let selectable: Vec<usize> = self
            .rows
            .iter()
            .enumerate()
            .filter(|(_, row)| row.selectable())
            .map(|(index, _)| index)
            .collect();
        self.selected = match edge {
            SelectionEdge::First => selectable.first().copied(),
            SelectionEdge::Last => selectable.last().copied(),
        }
        .unwrap_or(0);
        self.sync_selected_row_state();
        // The list-edge jumps are moves too: the reply disarms when the selection
        // leaves the row.
        self.disarm_reply_off_selected();
    }

    /// Open the selected row: the summary row toggles its list, a nested child drills into its
    /// transcript with its ancestor chain, and a top-level agent opens its session.
    ///
    /// While the entry anchor still waits, opening would confirm an arbitrary row, so the open
    /// waits: a direction key or row click cancels the wait.
    pub(super) fn end_anchor_wait(&mut self) {
        self.anchor_selection_pending = false;
        self.clear_anchor_loading_hint();
    }

    /// Buffer one streamed saved row: the loop flushes the batch in its reconcile window, never
    /// per row.
    pub(super) fn buffer_saved_stream_item(&mut self, session: Value) {
        self.saved_stream.push(session);
    }

    /// Flush the streamed batch into the catalog. Returns whether the catalog changed.
    pub(super) fn flush_saved_stream(&mut self) -> bool {
        if self.saved_stream.is_empty() {
            return false;
        }
        let rows = std::mem::take(&mut self.saved_stream);
        self.upsert_saved(rows);
        self.rebuild_rows();
        self.settle_pending_shell_open();
        true
    }

    /// Upsert rows into the catalog by path first, then durable id, so a superseded fetch's late
    /// frames or a page that repeats a row never duplicate it. Paths deleted this run stay out.
    pub(super) fn upsert_saved(&mut self, rows: Vec<Value>) {
        for row in rows {
            let path = row.get("path").and_then(Value::as_str);
            if path.is_some_and(|path| self.deleted_saved_paths.contains(path)) {
                continue;
            }
            let durable_id = row.get("id").and_then(Value::as_str);
            let existing = self.saved.iter().position(|saved| {
                path.is_some_and(|path| saved.get("path").and_then(Value::as_str) == Some(path))
                    || durable_id
                        .is_some_and(|id| saved.get("id").and_then(Value::as_str) == Some(id))
            });
            match existing {
                Some(index) => self.saved[index] = row,
                None => self.saved.push(row),
            }
        }
    }

    /// The next fetch of the unfolded store, as its cursor and file limit: a search wants the
    /// whole rest, a selection within a page step of the list's end wants the next page. A
    /// failed fetch waits for the query-change retry.
    pub(super) fn next_saved_fetch(&mut self) -> Option<SavedCatalogRequest> {
        // The search fetch runs once per view: a non-empty query (or a
        // scoped shell open) that has not yet pulled passive descendants
        // across every root queues one bulk fetch. The guard prevents a
        // second keystroke from firing the walk twice. Once drained
        // (`passive_children_loaded_all`), the full catalog is in hand
        // and the fetch is retired.
        let needs_passive_scope =
            !self.query.trim().is_empty() || self.pending_shell_open.is_some();
        let blocked_by_failure =
            self.full_passive_fetch_failed && self.pending_shell_open.is_none();
        if needs_passive_scope
            && !self.passive_children_loaded_all
            && !self.full_passive_fetch_in_flight
            && !blocked_by_failure
        {
            self.full_passive_fetch_in_flight = true;
            self.full_passive_fetch_failed = false;
            return Some(SavedCatalogRequest {
                cursor: None,
                limit: None,
                include_passive_children: Some(true),
                root_session_file: None,
            });
        }
        // Lazy fetches the Agents view queues on expand run before any
        // cursor walk. A root whose passive children already loaded (via
        // a previous targeted fetch or the full-passive search fetch)
        // skips the queue below.
        while let Some(root_file) = self.lazy_root_fetches.first() {
            if self.passive_children_loaded_all || self.loaded_lazy_roots.contains(root_file) {
                self.lazy_root_fetches.remove(0);
                continue;
            }
            let root_file = self.lazy_root_fetches.remove(0);
            return Some(SavedCatalogRequest {
                cursor: None,
                limit: None,
                include_passive_children: None,
                root_session_file: Some(root_file),
            });
        }
        let more = self
            .saved_more
            .as_ref()
            .filter(|_| !self.saved_fetch_failed)?;
        if self.anchor_selection_pending {
            return Some(SavedCatalogRequest {
                cursor: Some(more.cursor.clone()),
                limit: Some(SAVED_CATALOG_PAGE_FILES),
                include_passive_children: Some(false),
                root_session_file: None,
            });
        }
        if !self.saved_page_requested {
            return None;
        }
        let last = self
            .rows
            .iter()
            .rposition(AgentsViewRow::selectable)
            .unwrap_or(0);
        (self.selected + self.page_step() >= last).then(|| SavedCatalogRequest {
            cursor: Some(more.cursor.clone()),
            limit: Some(SAVED_CATALOG_PAGE_FILES),
            include_passive_children: Some(false),
            root_session_file: None,
        })
    }

    /// A targeted family fetch landed: mark the root as loaded so a
    /// second expand does not re-fire the walk, and clear the daemon's
    /// pre-load `descendantCount` stamp so rollups reflect the loaded subtree.
    pub(super) fn finish_targeted_fetch(&mut self, root_session_file: &str) {
        self.loaded_lazy_roots.insert(root_session_file.to_string());
        let target_norm = crate::agents_view_state::normalize_session_file_path(root_session_file);
        let target_canon = std::fs::canonicalize(root_session_file).ok();
        // A resident root's `sessionFile` can spell the path differently from
        // the saved catalog row's `path`; match its durable `sessionId` too.
        let target_session_id: Option<String> = self
            .roster
            .iter()
            .find(|entry| {
                entry
                    .get("sessionFile")
                    .and_then(Value::as_str)
                    .is_some_and(|file| {
                        crate::agents_view_state::normalize_session_file_path(file) == target_norm
                    })
            })
            .and_then(|entry| entry.get("sessionId").and_then(Value::as_str))
            .map(str::to_string);
        for saved in &mut self.saved {
            let path_matches = saved
                .get("path")
                .or_else(|| saved.get("sessionFile"))
                .and_then(Value::as_str)
                .is_some_and(|path| {
                    crate::agents_view_state::normalize_session_file_path(path) == target_norm
                        || target_canon.as_ref().is_some_and(|canon| {
                            std::fs::canonicalize(path).ok().as_ref() == Some(canon)
                        })
                });
            let id_matches = target_session_id
                .as_deref()
                .is_some_and(|id| saved.get("id").and_then(Value::as_str) == Some(id));
            if path_matches || id_matches {
                if let Some(object) = saved.as_object_mut() {
                    object.remove("descendantCount");
                }
            }
        }
    }

    /// The one-shot full-passive fetch landed: subsequent searches skip
    /// the walk, already-loaded root markers absorb into it, and the
    /// response's `more` replaces the paged cursor (the walk drained the
    /// store when `more` is `None`).
    pub(super) fn finish_full_passive_fetch(&mut self, more: Option<SavedMore>) {
        self.full_passive_fetch_in_flight = false;
        self.passive_children_loaded_all = more.is_none();
        self.full_passive_fetch_failed = false;
        self.saved_catalog_loaded = true;
        if self.passive_children_loaded_all {
            self.loaded_lazy_roots.clear();
            for saved in &mut self.saved {
                if let Some(object) = saved.as_object_mut() {
                    object.remove("descendantCount");
                }
            }
        }
        self.saved_more = more;
        self.saved_fetch_failed = false;
        self.rebuild_rows();
        self.settle_carried_anchor();
        self.settle_pending_shell_open();
    }

    pub(super) fn settle_carried_anchor(&mut self) {
        if self.saved_more.is_none() {
            self.end_anchor_wait();
        }
    }

    pub(super) fn finish_saved_page(&mut self, more: Option<SavedMore>) {
        self.saved_more = more;
        if self.saved_more.is_none() {
            self.end_anchor_wait();
        }
        self.settle_pending_shell_open();
    }

    /// Drop the unflushed stream batch: the terminal response replaces the catalog wholesale, and
    /// a terminal failure keeps the last good rows.
    pub(super) fn drop_saved_stream(&mut self) {
        self.saved_stream.clear();
    }

    /// The saved-catalog fetch settled on a terminal failure: the entry anchor's wait and a
    /// pending shell open end with it (their rows can only arrive through this fetch).
    pub(super) fn settle_anchor_wait_on_saved_failure(&mut self) {
        self.end_anchor_wait();
        self.pending_shell_open = None;
    }

    /// One search edit (TS `queryChanged`). The rebuilt list selects its
    /// first row, the top-ranked hit, instead of following the previous
    /// row (a lower-ranked hit, or an index clamped onto the last hit when
    /// that row was filtered out). The first keystroke remembers the
    /// selected session, and the edit that clears the query returns to it
    /// while it is still listed, else to the top. Searching is an explicit
    /// choice, so it ends the entry anchor's wait (TS `syncSelectedRowState`).
    ///
    /// TS `rearmSavedSearchFetch`: a terminal saved-catalog failure re-arms
    /// on the next query change. The loop owns the client, so the mode only
    /// records the intent; `take_saved_fetch_rearm` hands it to the loop
    /// AND consumes the failure: at most one retry is ever armed, so two
    /// concurrent `list_saved_sessions` scans (whose completions can
    /// arrive out of order) never race a stale failure over a newer
    /// success.
    pub(super) fn query_changed(&mut self, was_empty: bool) {
        self.content_search
            .arm(self.query.trim(), tokio::time::Instant::now());
        self.saved_query_rearm = self.saved_fetch_failed;
        // Any explicit query change rearms the full-passive fetch
        // (a previously-failed fetch retries on the next search).
        self.full_passive_fetch_failed = false;
        self.end_anchor_wait();
        if was_empty {
            self.search_return = self
                .selected_identity
                .clone()
                .zip(self.selected_key.clone());
        }
        self.rebuild_rows();
        if !self.query.is_empty() {
            self.selected = self
                .rows
                .iter()
                .position(AgentsViewRow::selectable)
                .unwrap_or(0);
        } else if let Some((identity, key)) = self.search_return.take() {
            self.selected = resolve_selection(&self.rows, 0, Some(&identity), Some(&key));
        }
        self.sync_selected_row_state();
    }

    /// A landed saved-catalog snapshot: the authoritative array replaces the stream's rows, with
    /// this run's deleted paths filtered out (a slow fetch never restores a deleted row).
    pub(super) fn apply_saved_loaded(&mut self, sessions: Vec<Value>) {
        self.saved = sessions
            .into_iter()
            .filter(|saved| {
                saved
                    .get("path")
                    .and_then(Value::as_str)
                    .is_none_or(|path| !self.deleted_saved_paths.contains(path))
            })
            .collect();
        self.saved_fetch_failed = false;
        // The flow's next view run reuses the settled catalog without a fetch.
        self.saved_catalog_loaded = true;
    }

    /// Whether the loop must re-fetch the first saved-catalog page (one retry per terminal
    /// failure). A failed continuation's retry resumes its cursor through `next_saved_fetch`
    /// instead, so the pages already loaded stay.
    pub(super) fn take_saved_fetch_rearm(&mut self) -> bool {
        let rearm = std::mem::take(&mut self.saved_query_rearm);
        if rearm {
            self.saved_fetch_failed = false;
        }
        // The search's full-passive fetch (fired below via
        // `next_saved_fetch` when the query goes non-empty) supersedes
        // the cold-open retry: the one walk loads roots and passive
        // descendants together, so a separate rearm would run twice.
        let full_passive_pending = (!self.query.trim().is_empty()
            || self.pending_shell_open.is_some())
            && !self.passive_children_loaded_all;
        rearm && self.saved_more.is_none() && !full_passive_pending
    }

    /// The loading hint belongs to the wait alone: ending the wait by either arm drops it, so the
    /// status line returns to the flow's own notice, never a stale loading message.
    pub(super) fn clear_anchor_loading_hint(&mut self) {
        if self.status_text() == Some(ANCHOR_LOADING_HINT) {
            self.status = None;
        }
    }

    /// The selection page step: the page keys move by the terminal rows minus the fixed frame
    /// chrome (splash, search prompt, hints), floored at 4 rows.
    pub(super) fn page_step(&self) -> usize {
        self.last_height.saturating_sub(9).max(4).max(1)
    }

    /// Step the row mode and save it as the global `agentsViewDetail` setting, so the next view
    /// opens in it. A failed save lands only in the settings store's diagnostics. The rebuild
    /// adds or drops the spawn-program rows the `all` mode shows in open lists.
    pub(super) fn cycle_detail_mode(&mut self) {
        self.detail_mode = self.detail_mode.next();
        self.actions.push("detail_cycled");
        if let Some(settings) = &self.options.client_settings {
            let _ = settings.set_agents_view_detail(self.detail_mode.wire_name());
        }
        self.rebuild_rows();
    }

    /// Handle one key id. Every action dispatches through the effective keybindings in TS
    /// dispatch order, so a user override moves both the handler and the hint — the same contract
    /// as the session view (#184).
    pub(super) fn handle_key(&mut self, key: &str) {
        // Every key that reaches the view is handled, whichever surface consumes it (the
        // force-quit guard counts the Ctrl+C presses; an exit re-arms it from the loop's break).
        self.exit_guard.note_key_handled(key);
        // A sticky line clears on any keypress (the transient lines ride their own
        // expiry).
        self.clear_sticky_status();
        if self.shell_view.is_some() {
            self.handle_shell_view_key(key);
            return;
        }
        let was_armed = self.exit_armed;
        // The notice panel: any key closes it (the refusal's ways out stay copy-pasteable while
        // it is up), except the exit key, which falls through so the double-press exit convention
        // keeps working with the panel open.
        if self.notice.is_some() && !self.keybindings.matches(key, "app.clear") {
            self.notice = None;
            return;
        }
        self.notice = None;
        // Any other key clears the exit hint and the stop-or-delete confirm.
        self.exit_armed = false;
        let was_delete_armed = self.pending_delete.take();
        let has_query = !self.query.is_empty();
        // The armed composer owns every key before the app-level handlers; the draft
        // comes out owned, and an unarmed Search parks nothing.
        match std::mem::replace(&mut self.composer, Composer::Search) {
            Composer::Rename(rename) => {
                self.handle_rename_key(rename, key);
                return;
            }
            Composer::Reply(reply) => {
                self.handle_reply_key(reply, was_delete_armed, key);
                return;
            }
            Composer::Search => {}
        }
        // `app.clear` (default ctrl+c): the first press arms the exit hint, a second press while
        // armed exits.
        if self.keybindings.matches(key, "app.clear") {
            if was_armed {
                self.running = false;
            } else {
                self.exit_armed = true;
            }
            return;
        }
        // Esc dismisses the incident notice while it is the only thing to cancel (an empty search
        // prompt). An armed delete confirmation is the more dangerous state: Esc cancels it (the
        // take() above) and keeps the notice; without a visible notice, Esc keeps its back/exit
        // meaning.
        if was_delete_armed.is_none()
            && !has_query
            && self.keybindings.matches(key, "tui.select.cancel")
            && self.dismiss_incident_notice()
        {
            return;
        }
        // `app.agents.searchContent` (default ctrl+g): switch the search between titles and
        // message text; the typed query stays.
        if self.keybindings.matches(key, "app.agents.searchContent") {
            self.toggle_content_search();
            return;
        }
        // `app.agents.detail` (default ctrl+o): cycle the row mode (concise, details, all) and
        // save it; the query and the selection stay.
        if self.keybindings.matches(key, "app.agents.detail") {
            self.cycle_detail_mode();
            return;
        }
        // `app.agents.rename` (default ctrl+r, empty editor only, before the delete arm):
        // enter the rename composer.
        if !has_query && self.keybindings.matches(key, "app.agents.rename") {
            self.enter_rename_mode();
            return;
        }
        // `app.agents.delete` (default ctrl+x, empty editor only): the first press arms the
        // confirm (the hint reads "stop" for live work, "delete" otherwise), the second press on
        // the same row executes, any other key clears the arm.
        if !has_query && self.keybindings.matches(key, "app.agents.delete") {
            self.confirm_delete_for_selected(was_delete_armed);
            return;
        }
        // `app.agents.reply` (default space, empty editor only): arm the reply over
        // the selected row; the same target disarms, and a space with a query is
        // search text.
        if !has_query && self.keybindings.matches(key, "app.agents.reply") {
            self.toggle_reply();
            return;
        }
        // TS `app.agents.new` (default ctrl+n): start a session; a plain
        // "n" is search text like any other character. Scoped (the
        // operator's 2026-09-28 directive, a deliberate TS divergence -
        // TS always starts a root session): the session starts under the
        // scope root, one level below it and in its directory, so it
        // lists in this view and the agents-back return lands here. A
        // root with no session file (a `--no-session` root) has nothing
        // to bind and starts a root session.
        if self.keybindings.matches(key, "app.agents.new") {
            let (selection, rlm_depth, cwd) = match self.scope_root.clone() {
                Some(ScopeRoot {
                    child_depth,
                    session_file: Some(file),
                    cwd,
                }) => (
                    SessionSelection::NewChild {
                        parent_session_file: PathBuf::from(file),
                        rlm_depth: child_depth,
                    },
                    Some(child_depth),
                    cwd,
                ),
                Some(ScopeRoot {
                    session_file: None, ..
                })
                | None => (SessionSelection::New, None, None),
            };
            self.opened = Some(OpenedRow {
                selection,
                expanded_ancestors: Vec::new(),
                selected_row_identity: String::new(),
                selected_key: SelectionKey::default(),
                rlm_depth,
                has_children: false,
                status_message: None,
                cwd,
                panel: None,
            });
            self.running = false;
            return;
        }
        // `app.agents.factory` (default ctrl+f, empty editor only): open the factory page through
        // the selected row's session.
        if !has_query && self.keybindings.matches(key, "app.agents.factory") {
            self.open_factory_for_selected();
            return;
        }
        // `app.agents.expand` (default alt+right, search empty): toggle the selected parent's
        // list when it has children.
        if !has_query && self.keybindings.matches(key, "app.agents.expand") {
            let selected = self.rows.get(self.selected).cloned();
            if let Some(row) = selected {
                if row.kind == RowKind::SubagentSummary || row.descendant_count > 0 {
                    self.toggle_subagent_list(&row);
                }
            }
            return;
        }
        // `app.agents.open` (right) and the editor submit (enter) both open the selection; the
        // summary row toggles its list instead.
        if self.keybindings.matches(key, "app.agents.open")
            || self.keybindings.matches(key, "tui.select.confirm")
        {
            self.open_selected();
            return;
        }
        if self.keybindings.matches(key, "tui.select.up") {
            self.move_selection(-1);
            return;
        }
        if self.keybindings.matches(key, "tui.select.down") {
            self.saved_page_requested = true;
            self.move_selection(1);
            return;
        }
        if self.keybindings.matches(key, "tui.select.pageUp") {
            self.move_selection(-(self.page_step() as isize));
            return;
        }
        if self.keybindings.matches(key, "tui.select.pageDown") {
            self.saved_page_requested = true;
            self.move_selection(self.page_step() as isize);
            return;
        }
        // The list-edge jump keys (operator directive, no TS counterpart): one-row up/down is
        // too slow on a large forest, so home/end and their ctrl/super variants select the
        // first/last row (the search editor keeps `ctrl+a`/`ctrl+e` for its own line ends).
        if self.keybindings.matches(key, "tui.select.top") {
            self.move_selection_to(SelectionEdge::First);
            return;
        }
        if self.keybindings.matches(key, "tui.select.bottom") {
            self.saved_page_requested = true;
            self.move_selection_to(SelectionEdge::Last);
            return;
        }
        // The scoped view's parent key (default left): with an empty search it hands the
        // terminal back to the scope root's session and pops the scope; the global view has no
        // hierarchy parent and consumes the key without opening a chat.
        if !has_query && self.keybindings.matches(key, "app.agents.back") {
            if self.scope_active {
                self.open_scope_root(true);
            }
            return;
        }
        if self.keybindings.matches(key, "app.input.clear") {
            if !self.query.is_empty() {
                self.query.clear();
                self.query_changed(false);
            } else if self.scope_active {
                self.open_scope_root(false);
            } else {
                self.open_origin_session();
            }
            return;
        }
        // `app.exit` (default ctrl+d, empty editor): leave the view without opening a session.
        if !has_query && self.keybindings.matches(key, "app.exit") {
            self.running = false;
            return;
        }
        // Editor text keys: backspace deletes the last character, ctrl+u clears the line, and
        // any single character is search text.
        if self
            .keybindings
            .matches(key, "tui.editor.deleteCharBackward")
        {
            // A no-op edit on an empty query changes nothing: the
            // re-arm's expensive retry must not fire behind it.
            if self.query.pop().is_some() {
                self.query_changed(false);
            }
            return;
        }
        if self
            .keybindings
            .matches(key, "tui.editor.deleteToLineStart")
        {
            if !self.query.is_empty() {
                self.query.clear();
                self.query_changed(false);
            }
            return;
        }
        // TS `Editor.handleInput`'s `deleteWordBackward` (ctrl+w / alt+backspace).
        if self
            .keybindings
            .matches(key, "tui.editor.deleteWordBackward")
        {
            if truncate_trailing_word(&mut self.query) {
                self.query_changed(false);
            }
            return;
        }
        // The printable decode the editor uses (`decode_printable`):
        // the space arrives as the `space` key id (TS parseKey maps the
        // raw space there), and the shift+letter ids decode to their
        // characters.
        if let Some(text) = crate::editor::decode_printable(key) {
            let was_empty = self.query.is_empty();
            self.query.push_str(&text);
            self.query_changed(was_empty);
        }
    }

    /// Materialize the armed composer's parked suggestion request: `getSuggestions`
    /// resolves after the keystroke batch, so the host materializes it (the chat's
    /// `materialize_editor_autocomplete`). Search and provider-less editors park
    /// nothing.
    pub(super) fn materialize_composer_autocomplete(&mut self) {
        match &mut self.composer {
            Composer::Search => {}
            Composer::Rename(rename) => rename.editor.materialize_autocomplete(),
            Composer::Reply(reply) => reply.editor.materialize_autocomplete(),
        }
    }

    /// One paste (bracketed, or the reader's coalesced marker-less burst — tmux ≤3.2
    /// forwards pastes without markers, and Enter submits, so a line-by-line burst
    /// would submit per line): the armed composer's editor takes it; the search field
    /// ignores it.
    pub(super) fn handle_paste(&mut self, text: &str) {
        match std::mem::replace(&mut self.composer, Composer::Search) {
            Composer::Search => {}
            Composer::Rename(mut rename) => {
                rename.editor.handle_paste(text);
                let _ = rename.editor.take_events();
                self.composer = Composer::Rename(rename);
            }
            Composer::Reply(mut reply) => {
                reply.editor.handle_paste(text);
                let _ = reply.editor.take_events();
                self.composer = Composer::Reply(reply);
            }
        }
    }

    /// One mouse report, scoped to the view's rows: a plain left press always re-records the row
    /// under it, a drag kills the pending click, and a plain release on the same row selects and
    /// opens that row — the Enter action with its own preamble (a showing notice panel consumes
    /// the click, the exit hint and the stop-or-delete confirm clear with it). The clicked row is
    /// an explicit user choice: it ends the entry anchor's wait, so the open targets the clicked
    /// row. Wheel turns and other buttons are consumed without a dispatch (the view's window is
    /// selection-centered, not scroll-driven).
    pub(super) fn handle_mouse(&mut self, event: &crate::mouse::MouseEvent) {
        if !crate::mouse_tracking::active() {
            return;
        }
        if let Some(view) = self.shell_view.as_mut() {
            // Mouse movement is semantic: remapped keyboard arrows must not
            // change it, and clicks must not reach hidden session rows.
            if let Some(delta) = crate::mouse::wheel_scroll_delta(event) {
                for _ in 0..delta.unsigned_abs() {
                    match view.scroll_output(delta.signum()) {
                        crate::bash_view::BashViewAction::None => {}
                        action => self.pending_shell_action = Some(action),
                    }
                }
            }
            return;
        }
        // A buttonless motion report is the hover (operator directive 2026-09-29, `?1003` any-event
        // tracking): the row under the mouse carries the light hover band while it resolves to a
        // session row. Motion never disturbs the click grammar: a pending press keeps its row
        // (only a left-button drag marks it).
        if event.button == crate::mouse::BUTTON_NONE && event.motion {
            let row = event.y.saturating_sub(1) as usize;
            let hover = self
                .click_rows
                .iter()
                .any(|(click_row, _)| *click_row == row)
                .then_some(row);
            self.hover_row = hover;
            return;
        }
        if event.button != crate::mouse::BUTTON_LEFT {
            return;
        }
        // Modifier presses stay inert — this view has no selection surface to offer (a stale
        // pending click dies with them).
        if event.shift || event.alt || event.ctrl {
            self.pressed_click = None;
            return;
        }
        let row = event.y.saturating_sub(1) as usize;
        if event.press {
            // A fresh plain press always re-records its row: a release lost to a focus change
            // or a touch cancel must never pin the next tap to the old row. A motion report while
            // pressed only marks the drag.
            if event.motion {
                if let Some(pressed) = self.pressed_click.as_mut() {
                    pressed.dragged = true;
                }
            } else {
                self.pressed_click = Some(PressedMouseClick {
                    row,
                    dragged: false,
                });
            }
            return;
        }
        let Some(pressed) = self.pressed_click.take() else {
            return;
        };
        if pressed.dragged || pressed.row != row {
            return;
        }
        let Some((_, index)) = self.click_rows.iter().find(|(r, _)| *r == row) else {
            return;
        };
        // The click runs the Enter action's preamble: a showing notice panel consumes it, and the
        // exit hint and the stop-or-delete confirm clear with it, so a later ctrl+x re-arms over
        // the clicked row instead of executing a stale arm.
        if self.notice.is_some() {
            self.notice = None;
            return;
        }
        self.exit_armed = false;
        self.pending_delete = None;
        self.selected = *index;
        self.search_return = None;
        // A click is an explicit user choice like a direction key: it
        // ends the entry anchor's wait, so the open below targets the
        // clicked row, never the loading hint.
        self.anchor_selection_pending = false;
        self.clear_anchor_loading_hint();
        self.sync_selected_row_state();
        // The click moves the selection like a direction key, so the keyboard rule
        // applies before the open: the composer never stays armed against a row the
        // highlight left.
        self.disarm_reply_off_selected();
        self.open_selected();
    }
}

/// Delete the query's trailing word run plus the whitespace before it
/// (TS `Editor.deleteWordBackwards` with the caret at the text's end —
/// this view's query is append-only, so the caret always sits there):
/// the search input's punctuation-aware walk, so a dotted query
/// ("error.rs") loses its trailing word run and keeps "error." — a
/// whitespace-only scan would take the whole dotted word. Returns
/// whether anything was deleted: a no-op edit re-arms nothing.
fn truncate_trailing_word(query: &mut String) -> bool {
    let chars: Vec<char> = query.chars().collect();
    let start = crate::search_input::word_walk_start(query);
    if start == chars.len() {
        return false;
    }
    *query = chars[..start].iter().collect();
    true
}
