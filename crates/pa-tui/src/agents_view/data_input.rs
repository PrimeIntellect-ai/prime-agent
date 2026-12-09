use super::{
    build_rows, compute_rollups, filter_by_session_ids, filter_empty_sessions,
    filter_unified_sessions, parse_search_query, reconcile_unified_sessions, resolve_selection,
    scope_ancestors, scope_root, scope_to_subtree, subtree_contains, AgentsViewMode, AgentsViewRow,
    AgentsViewScope, Composer, OpenedRow, PathBuf, PressedMouseClick, RowKind, SavedMore,
    ScopeRoot, SelectionEdge, SelectionKey, SessionSelection, Value, ANCHOR_LOADING_HINT,
    SAVED_CATALOG_PAGE_FILES,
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

    pub(super) fn rebuild_rows(&mut self) {
        let identity = self.rows.get(self.selected).map(|row| row.identity.clone());
        let records = self.records();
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
        let rollups = compute_rollups(&records);
        let mut rows = build_rows(
            &filtered,
            self.options.scope.as_ref(),
            &self.expanded_parents,
            &self.program_shown_parents,
            &rollups,
            &self.session_activity,
            self.options.anchor_session_id.as_deref(),
        );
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
                self.end_anchor_wait();
            } else {
                self.pending_ancestors
                    .get_or_insert_with(Vec::new)
                    .extend(scope_ancestors(&records, &anchor_scope));
            }
        }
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
                        &self.program_shown_parents,
                        &rollups,
                        &self.session_activity,
                        self.options.anchor_session_id.as_deref(),
                    );
                }
            }
        }
        if !scope_active && self.query.trim().is_empty() {
            rows.splice(0..0, self.persistent_shell_rows(&records));
        }
        self.selected = resolve_selection(
            &rows,
            self.selected,
            identity.as_deref().or(self.selected_identity.as_deref()),
            self.selected_key.as_ref(),
        );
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

    pub(super) fn sync_selected_row_state(&mut self) {
        if let Some(row) = self.rows.get(self.selected) {
            self.selected_identity = Some(row.identity.clone());
            self.selected_key = Some(crate::agents_view_forest::selection_key(&row.summary));
        } else {
            self.selected_identity = None;
            self.selected_key = None;
        }
    }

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
        self.disarm_reply_off_selected();
    }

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
        self.disarm_reply_off_selected();
    }

    pub(super) fn end_anchor_wait(&mut self) {
        self.anchor_selection_pending = false;
        self.clear_anchor_loading_hint();
    }

    pub(super) fn buffer_saved_stream_item(&mut self, session: Value) {
        self.saved_stream.push(session);
    }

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

    pub(super) fn next_saved_fetch(&self) -> Option<(String, Option<u64>)> {
        let more = self
            .saved_more
            .as_ref()
            .filter(|_| !self.saved_fetch_failed)?;
        if !self.query.trim().is_empty() || self.pending_shell_open.is_some() {
            return Some((more.cursor.clone(), None));
        }
        if self.anchor_selection_pending {
            return Some((more.cursor.clone(), Some(SAVED_CATALOG_PAGE_FILES)));
        }
        if !self.saved_page_requested {
            return None;
        }
        let last = self
            .rows
            .iter()
            .rposition(AgentsViewRow::selectable)
            .unwrap_or(0);
        (self.selected + self.page_step() >= last)
            .then(|| (more.cursor.clone(), Some(SAVED_CATALOG_PAGE_FILES)))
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

    pub(super) fn drop_saved_stream(&mut self) {
        self.saved_stream.clear();
    }

    pub(super) fn settle_anchor_wait_on_saved_failure(&mut self) {
        self.end_anchor_wait();
        self.pending_shell_open = None;
    }

    pub(super) fn query_changed(&mut self, was_empty: bool) {
        self.content_search
            .arm(self.query.trim(), tokio::time::Instant::now());
        self.saved_query_rearm = self.saved_fetch_failed;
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
        self.saved_catalog_loaded = true;
    }

    pub(super) fn take_saved_fetch_rearm(&mut self) -> bool {
        let rearm = std::mem::take(&mut self.saved_query_rearm);
        if rearm {
            self.saved_fetch_failed = false;
        }
        rearm && self.saved_more.is_none()
    }

    pub(super) fn clear_anchor_loading_hint(&mut self) {
        if self.status_text() == Some(ANCHOR_LOADING_HINT) {
            self.status = None;
        }
    }

    pub(super) fn page_step(&self) -> usize {
        self.last_height.saturating_sub(9).max(4).max(1)
    }

    pub(super) fn handle_key(&mut self, key: &str) {
        self.exit_guard.note_key_handled(key);
        self.clear_sticky_status();
        if self.shell_view.is_some() {
            self.handle_shell_view_key(key);
            return;
        }
        let was_armed = self.exit_armed;
        if self.notice.is_some() && !self.keybindings.matches(key, "app.clear") {
            self.notice = None;
            return;
        }
        self.notice = None;
        self.exit_armed = false;
        let was_delete_armed = self.pending_delete.take();
        let has_query = !self.query.is_empty();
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
        if self.keybindings.matches(key, "app.clear") {
            if was_armed {
                self.running = false;
            } else {
                self.exit_armed = true;
            }
            return;
        }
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
        if !has_query && self.keybindings.matches(key, "app.agents.rename") {
            self.enter_rename_mode();
            return;
        }
        if !has_query && self.keybindings.matches(key, "app.agents.delete") {
            self.confirm_delete_for_selected(was_delete_armed);
            return;
        }
        if !has_query && self.keybindings.matches(key, "app.agents.reply") {
            self.toggle_reply();
            return;
        }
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
        if !has_query && self.keybindings.matches(key, "app.agents.program") {
            self.cycle_program_for_selected();
            return;
        }
        if !has_query && self.keybindings.matches(key, "app.agents.factory") {
            self.open_factory_for_selected();
            return;
        }
        if !has_query && self.keybindings.matches(key, "app.agents.expand") {
            let selected = self.rows.get(self.selected).cloned();
            if let Some(row) = selected {
                if row.kind == RowKind::SubagentSummary || row.descendant_count > 0 {
                    self.toggle_subagent_list(&row);
                }
            }
            return;
        }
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
        if self.keybindings.matches(key, "tui.select.top") {
            self.move_selection_to(SelectionEdge::First);
            return;
        }
        if self.keybindings.matches(key, "tui.select.bottom") {
            self.saved_page_requested = true;
            self.move_selection_to(SelectionEdge::Last);
            return;
        }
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
                self.running = false;
            }
            return;
        }
        if !has_query && self.keybindings.matches(key, "app.exit") {
            self.running = false;
            return;
        }
        if self
            .keybindings
            .matches(key, "tui.editor.deleteCharBackward")
        {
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
        if self
            .keybindings
            .matches(key, "tui.editor.deleteWordBackward")
        {
            if truncate_trailing_word(&mut self.query) {
                self.query_changed(false);
            }
            return;
        }
        if let Some(text) = crate::editor::decode_printable(key) {
            let was_empty = self.query.is_empty();
            self.query.push_str(&text);
            self.query_changed(was_empty);
        }
    }

    pub(super) fn materialize_composer_autocomplete(&mut self) {
        match &mut self.composer {
            Composer::Search => {}
            Composer::Rename(rename) => rename.editor.materialize_autocomplete(),
            Composer::Reply(reply) => reply.editor.materialize_autocomplete(),
        }
    }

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

    pub(super) fn handle_mouse(&mut self, event: &crate::mouse::MouseEvent) {
        if !crate::mouse_tracking::active() {
            return;
        }
        if let Some(view) = self.shell_view.as_mut() {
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
        if event.shift || event.alt || event.ctrl {
            self.pressed_click = None;
            return;
        }
        let row = event.y.saturating_sub(1) as usize;
        if event.press {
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
        if self.notice.is_some() {
            self.notice = None;
            return;
        }
        self.exit_armed = false;
        self.pending_delete = None;
        self.selected = *index;
        self.search_return = None;
        self.anchor_selection_pending = false;
        self.clear_anchor_loading_hint();
        self.sync_selected_row_state();
        self.disarm_reply_off_selected();
        self.open_selected();
    }
}

fn truncate_trailing_word(query: &mut String) -> bool {
    let chars: Vec<char> = query.chars().collect();
    let start = crate::search_input::word_walk_start(query);
    if start == chars.len() {
        return false;
    }
    *query = chars[..start].iter().collect();
    true
}
