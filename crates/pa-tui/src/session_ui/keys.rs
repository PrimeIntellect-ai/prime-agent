//! The terminal input grammar: key dispatch, mouse reports, paste,
//! selection/auto-scroll, and the input-state seams.
use super::{
    key_event_to_id, AgentView, ChatEntry, ChoicePickerAction, ChoicePurpose, DaemonCommand,
    DockFocusSource, Duration, Instant, KeyEvent, Map, Overlay, QueueBrowseDirection, QueueLane,
    Result, SessionUi, StatusKind, SubmitBehavior,
};

/// How long the Ctrl+C exit hint arms the second-press exit.
const CTRL_C_EXIT_HINT_MS: u64 = 2_000;
/// How long a drag must hold the window edge before auto-scroll starts.
const SELECTION_AUTO_SCROLL_DELAY: Duration = Duration::from_millis(150);

const ESCAPE_REPEAT_WINDOW_MS: std::time::Duration = std::time::Duration::from_millis(500);

/// One armed auto-scroll: the drag's last position and when the scroll window opened.
#[derive(Debug, Clone)]
pub(super) struct SelectionAutoScroll {
    direction: isize,
    row: usize,
    col: usize,
    started: Instant,
}

impl SessionUi {
    pub(crate) fn take_osc_emissions(&mut self) -> Vec<String> {
        match std::mem::replace(&mut self.osc_sink, crate::clipboard::OscSink::Stdout) {
            crate::clipboard::OscSink::Buffer(buffer) => {
                vec![String::from_utf8_lossy(&buffer).into_owned()]
            }
            crate::clipboard::OscSink::Stdout => Vec::new(),
        }
    }

    fn take_escape_repeat_action(&mut self) -> Option<&'static str> {
        let action = self.escape_repeat_action;
        if let Some(until) = self.escape_repeat_until {
            if Instant::now() < until {
                self.escape_repeat_action = None;
                self.escape_repeat_until = None;
                return action;
            }
        }
        self.escape_repeat_action = None;
        self.escape_repeat_until = None;
        None
    }

    fn arm_escape_repeat(&mut self, action: &'static str) {
        self.escape_repeat_action = Some(action);
        self.escape_repeat_until = Some(Instant::now() + ESCAPE_REPEAT_WINDOW_MS);
    }

    pub(super) fn ctrl_c_hint_visible(&self) -> bool {
        self.ctrl_c_hint_until
            .is_some_and(|until| Instant::now() < until)
    }

    fn show_ctrl_c_hint(&mut self) {
        self.ctrl_c_hint_until = Some(Instant::now() + Duration::from_millis(CTRL_C_EXIT_HINT_MS));
    }

    pub(super) fn clear_ctrl_c_hint(&mut self) {
        self.ctrl_c_hint_until = None;
    }

    pub(crate) fn ctrl_c_hint_expiry(&self) -> Option<std::time::Instant> {
        self.ctrl_c_hint_until
            .filter(|until| std::time::Instant::now() < *until)
    }

    pub(crate) fn handle_mouse(&mut self, event: crate::mouse::MouseEvent, view: &mut AgentView) {
        if !crate::mouse_tracking::active() {
            return;
        }
        // The confirm, sign-in, auth, settings and reload panels leave the wheel to the transcript.
        let overlay_focused = view.overlay.as_ref().is_some_and(|overlay| {
            !matches!(
                overlay,
                Overlay::Confirm { .. }
                    | Overlay::ProviderAuth(_)
                    | Overlay::AuthPanel(_)
                    | Overlay::Settings(_)
                    | Overlay::Reload(_)
            )
        });
        let left = event.button == crate::mouse::BUTTON_LEFT;
        let release_was_drag = left && !event.press && self.left_mouse_dragged;
        let row = event.y.saturating_sub(1) as usize;
        let col = event.x.saturating_sub(1) as usize;
        if left && event.press {
            self.left_mouse_dragged = event.motion;
            if !event.motion {
                self.pressed_hyperlink = view.hyperlink_at(row, col);
                self.escape_tree_shortcut_spent = false;
            }
        }
        if let Some(delta) = crate::mouse::wheel_scroll_delta(&event) {
            if !overlay_focused {
                self.window.scroll(delta, view);
                self.dirty = true;
            }
            return;
        }
        if event.button == crate::mouse::BUTTON_NONE && event.motion {
            if view.note_hover(row, col) {
                self.dirty = true;
            }
            return;
        }
        let left_press = event.press && left;
        let mut open_pressed_link = false;
        if left_press && !event.motion {
            self.stop_selection_auto_scroll();
            let had_selection = view.has_selection();
            let surface = if overlay_focused {
                crate::selection::SelectionSurface::FrameFirst
            } else {
                crate::selection::SelectionSurface::TranscriptFirst
            };
            let granularity =
                view.begin_click_selection(row, col, surface, std::time::Instant::now());
            self.dismissed_selection_on_press =
                had_selection && granularity == crate::selection::SelectionGranularity::Cell;
            if !self.dismissed_selection_on_press
                && granularity == crate::selection::SelectionGranularity::Cell
            {
                self.record_pressed_click(view, &event);
            } else {
                self.pressed_click = None;
            }
            self.dirty = true;
        } else if left_press && event.motion {
            self.left_mouse_dragged = true;
            view.extend_active_selection(row, col);
            if !overlay_focused {
                self.update_selection_auto_scroll(view, row, col);
            }
            self.dirty = true;
        } else if left && !event.press {
            self.stop_selection_auto_scroll();
            if view.is_dragging_selection() {
                let text = view.end_active_selection();
                if let Some(text) = text {
                    self.copy_selection(&text, view);
                } else {
                    open_pressed_link =
                        !event.motion && !release_was_drag && !self.dismissed_selection_on_press;
                }
                self.dirty = true;
            } else {
                open_pressed_link =
                    !event.motion && !release_was_drag && !self.dismissed_selection_on_press;
            }
        }
        if open_pressed_link {
            let url = self
                .pressed_hyperlink
                .take()
                .or_else(|| view.hyperlink_at(row, col));
            if let Some(url) = url {
                view.clear_selection();
                self.open_hyperlink(&url);
            } else if !event.shift
                && !event.alt
                && !event.ctrl
                && self.dispatch_plain_click(view, row)
            {
                view.clear_selection();
            }
        }
        if left && !event.press {
            self.left_mouse_dragged = false;
            self.dismissed_selection_on_press = false;
            self.pressed_hyperlink = None;
            self.pressed_click = None;
        }
    }

    fn open_hyperlink(&mut self, url: &str) {
        let Some(href) = crate::hyperlinks::openable_href(url) else {
            return;
        };
        self.opened_urls.push(href.clone());
        if std::io::IsTerminal::is_terminal(&std::io::stdout()) {
            crate::browser::open_in_browser(&href);
        }
    }

    fn copy_selection(&mut self, text: &str, view: &mut AgentView) {
        let lines = text.lines().count().max(1);
        self.copies.push(text.to_string());
        self.track_selection(lines);
        if !std::io::IsTerminal::is_terminal(&std::io::stdout()) {
            self.toast("Copied selection to clipboard", view);
            return;
        }
        match crate::clipboard::copy_to_clipboard(text, &mut self.osc_sink) {
            Ok(crate::clipboard::CopyOutcome::Confirmed) => {
                self.toast("Copied selection to clipboard", view);
            }
            Ok(crate::clipboard::CopyOutcome::Requested) => {
                self.toast(crate::clipboard::CLIPBOARD_REQUESTED, view);
            }
            Err(error) => self.error_row(&error, view),
        }
    }

    fn update_selection_auto_scroll(&mut self, view: &AgentView, row: usize, col: usize) {
        match view.selection_auto_scroll_direction(row) {
            Some(direction) => match &mut self.selection_auto_scroll {
                Some(armed) if armed.direction == direction => {
                    armed.row = row;
                    armed.col = col;
                }
                _ => {
                    self.selection_auto_scroll = Some(SelectionAutoScroll {
                        direction,
                        row,
                        col,
                        started: Instant::now(),
                    });
                }
            },
            None => self.selection_auto_scroll = None,
        }
    }

    pub(crate) fn stop_selection_auto_scroll(&mut self) {
        self.selection_auto_scroll = None;
    }

    pub(crate) fn selection_auto_scroll_armed(&self) -> bool {
        self.selection_auto_scroll.is_some()
    }

    pub(crate) fn selection_auto_scroll_tick(&mut self, view: &mut AgentView) {
        let Some(armed) = self.selection_auto_scroll.clone() else {
            return;
        };
        if Instant::now().duration_since(armed.started) < SELECTION_AUTO_SCROLL_DELAY {
            return;
        }
        if view.selection_auto_scroll_direction(armed.row) != Some(armed.direction)
            || !self
                .window
                .scroll_selection(armed.direction, armed.col, view)
        {
            self.selection_auto_scroll = None;
            return;
        }
        self.dirty = true;
    }

    pub(crate) fn handle_paste(&mut self, text: &str, view: &mut AgentView) {
        if view.has_selection() {
            view.clear_selection();
            self.dirty = true;
        }
        if view.route_paste(text) {
            self.dirty = true;
            return;
        }
        let _ = view.editor.handle_paste(text);
    }

    async fn handle_choice_picker_key(
        &mut self,
        key: KeyEvent,
        view: &mut AgentView,
    ) -> Result<()> {
        let Some(id) = key_event_to_id(&key) else {
            return Ok(());
        };
        let action = match view.overlay.as_mut() {
            Some(Overlay::ChoicePicker(picker)) => {
                Some(picker.handle_key(&id, view.editor.keybindings()))
            }
            _ => None,
        };
        match action {
            Some(ChoicePickerAction::None) | None => {}
            Some(ChoicePickerAction::Cancel) => {
                view.overlay = None;
                self.dirty = true;
            }
            Some(ChoicePickerAction::Apply { purpose, key }) => {
                view.overlay = None;
                self.dirty = true;
                match purpose {
                    ChoicePurpose::Effort => {
                        self.apply_thinking_level(&key, view).await;
                    }
                }
            }
        }
        Ok(())
    }

    pub(crate) async fn handle_key(
        &mut self,
        key: KeyEvent,
        view: &mut AgentView,
        running: &mut bool,
    ) -> Result<()> {
        let id = key_event_to_id(&key);
        // Every key that reaches the session is handled, whichever surface consumes it (the
        // force-quit guard counts the Ctrl+C presses; an exit re-arms it from the loop's break).
        if let Some(id) = &id {
            self.exit_guard.note_key_handled(id);
        }
        // Any non-Escape key re-arms the double-Esc tree shortcut (one shot per input chain);
        // Escape itself never resets, so repeated Escape converges to the inert empty state.
        if id.as_deref().is_some_and(|id| id != "escape") {
            self.escape_tree_shortcut_spent = false;
        }
        // Dismiss a persisted mouse selection before overlays, editor, or app actions: Escape
        // consumes the press; viewport scroll keys keep the highlight anchored; all other keys
        // clear the highlight and continue normally.
        if view.has_selection() {
            let clear_key = id.as_deref() == Some("escape")
                || (view.overlay.is_none()
                    && id.as_deref().is_some_and(|id| {
                        view.editor.keybindings().matches(id, "app.input.clear")
                    }));
            if clear_key {
                view.clear_selection();
                self.clear_ctrl_c_hint();
                self.dirty = true;
                return Ok(());
            }
            let viewport_scroll = view.overlay.is_none()
                && id.as_deref().is_some_and(|id| {
                    let kb = view.editor.keybindings();
                    kb.matches(id, "tui.viewport.pageUp")
                        || kb.matches(id, "tui.viewport.pageDown")
                        || kb.matches(id, "tui.viewport.top")
                        || kb.matches(id, "tui.viewport.follow")
                });
            if !viewport_scroll {
                view.clear_selection();
                self.dirty = true;
            }
        }
        // The open overlay owns the frame: its keys go before the editor, viewport keys, and
        // Ctrl+C. The onboarding pane drives its own input loop, and the reload box takes no keys.
        match view.overlay {
            Some(Overlay::ModelPicker(_)) => return self.handle_model_picker_key(key, view).await,
            Some(Overlay::ChoicePicker(_)) => {
                return self.handle_choice_picker_key(key, view).await
            }
            Some(Overlay::Mcp(_)) => return self.handle_mcp_view_key(key, view),
            Some(Overlay::Factory { .. }) => return self.handle_factory_view_key(key, view).await,
            Some(Overlay::Library(_)) => {
                self.handle_library_view_key(key, view);
                return Ok(());
            }
            Some(Overlay::Heartbeats(_)) => {
                return self.handle_heartbeats_picker_key(key, view).await;
            }
            Some(Overlay::Bash(_)) => return self.handle_bash_view_key(key, view),
            Some(Overlay::Goal(_)) => return self.handle_goal_panel_key(key, view),
            Some(Overlay::Info(_)) => return self.handle_info_panel_key(key, view),
            Some(Overlay::Tree(_)) => return self.handle_tree_selector_key(key, view).await,
            Some(Overlay::Fork(_)) => return self.handle_fork_selector_key(key, view).await,
            Some(Overlay::Confirm { .. }) => return self.handle_confirm_key(key, view).await,
            Some(Overlay::ProviderAuth(_)) => {
                return self.handle_provider_auth_key(key, view).await;
            }
            Some(Overlay::AuthPanel(_)) => return self.handle_auth_panel_key(key, view),
            Some(Overlay::Settings(_)) => return self.handle_settings_menu_key(key, view).await,
            Some(Overlay::ShareLoader(_)) => return self.handle_share_loader_key(key, view),
            None | Some(Overlay::Onboarding(_) | Overlay::Reload(_)) => {}
        }
        let Some(id) = key_event_to_id(&key) else {
            return Ok(());
        };
        // Dispatch order: the transcript viewport keys, then the focused subagent summary line,
        // then the editor, then the app actions in registration order. Every match goes through the
        // effective bindings, so a `keybindings.json` override moves both handler and hint.
        let (page_up, page_down, to_top, follow) = {
            let kb = view.editor.keybindings();
            (
                kb.matches(&id, "tui.viewport.pageUp"),
                kb.matches(&id, "tui.viewport.pageDown"),
                kb.matches(&id, "tui.viewport.top"),
                kb.matches(&id, "tui.viewport.follow"),
            )
        };
        if page_up {
            view.editor.clear_selection();
            self.window.scroll(-(view.page_size() as isize), view);
            self.track_scroll("page_up", view.is_following());
            self.dirty = true;
            return Ok(());
        }
        if page_down {
            view.editor.clear_selection();
            self.window.scroll(view.page_size() as isize, view);
            self.track_scroll("page_down", view.is_following());
            self.dirty = true;
            return Ok(());
        }
        if to_top {
            view.scroll_to_top();
            self.window.request_head();
            self.track_scroll("top", view.is_following());
            self.dirty = true;
            return Ok(());
        }
        if follow {
            self.collapse_transcript_window(view);
            view.scroll_to_bottom();
            self.track_scroll("follow", view.is_following());
            self.dirty = true;
            return Ok(());
        }
        if self.subagents_focused {
            let kb = view.editor.keybindings();
            let open =
                kb.matches(&id, "tui.select.confirm") || kb.matches(&id, "app.subagents.focus");
            let down = kb.matches(&id, "tui.select.down");
            let up = kb.matches(&id, "tui.select.up");
            let back = kb.matches(&id, "tui.select.cancel") || kb.matches(&id, "app.agents.back");
            let expand = kb.matches(&id, "app.tools.expand");
            if open {
                self.open_dock_group_view(view);
                return Ok(());
            }
            let dock = self.activity_dock_state();
            if down || (up && dock.groups()[0] != self.activity_group) {
                let direction = if down {
                    crate::chrome::ActivityDirection::Next
                } else {
                    crate::chrome::ActivityDirection::Prev
                };
                self.activity_group = dock.step(self.activity_group, direction);
                self.update_subagent_summary(view);
                self.dirty = true;
                return Ok(());
            }
            if expand {
                self.cycle_detail(view);
                return Ok(());
            }
            if up || back || id == "left" {
                self.subagents_focused = false;
                self.update_subagent_summary(view);
                self.dirty = true;
                return Ok(());
            }
            if id == "right" {
                self.open_dock_group_view(view);
                return Ok(());
            }
            self.subagents_focused = false;
            self.update_subagent_summary(view);
        }
        if view
            .editor
            .keybindings()
            .matches(&id, "app.clipboard.pasteImage")
        {
            self.handle_clipboard_image_paste(view).await;
            return Ok(());
        }
        if view.editor.keybindings().matches(&id, "app.input.clear") {
            if view.editor.is_showing_autocomplete() || view.editor.has_pending_autocomplete() {
                view.editor.cancel_autocomplete();
                self.clear_ctrl_c_hint();
                return Ok(());
            }
            if view.editor.has_selection() {
                view.editor.clear_selection();
                self.clear_ctrl_c_hint();
                self.dirty = true;
                return Ok(());
            }
            self.clear_ctrl_c_hint();
            if view.side_pane.is_some() {
                self.escape_repeat_action = None;
                self.escape_repeat_until = None;
                self.clear_side_question(true, view);
                return Ok(());
            }
            if self.queue_selection.has_draft() {
                let draft = self.queue_selection.reset();
                view.editor.set_text(&draft);
                self.sync_queue_selection(view);
                self.dirty = true;
                return Ok(());
            }
            if let Some(action) = self.take_escape_repeat_action() {
                if action == "tree" {
                    self.escape_tree_shortcut_spent = true;
                    self.open_tree_selector(view, None).await?;
                } else {
                    view.editor.set_text("");
                }
                self.dirty = true;
                return Ok(());
            }
            let action = if self.turn_active || view.editor.get_text().trim().is_empty() {
                "tree"
            } else {
                "clear"
            };
            if action == "tree" && self.escape_tree_shortcut_spent {
                self.interrupt_running_work(view);
                return Ok(());
            }
            self.arm_escape_repeat(action);
            self.interrupt_running_work(view);
            return Ok(());
        }
        if view.editor.keybindings().matches(&id, "app.exit") && view.editor.get_text().is_empty() {
            self.exit_reason = "ctrl_d";
            *running = false;
            return Ok(());
        }
        let interrupt = view.editor.keybindings().matches(&id, "app.interrupt");
        if interrupt || view.editor.keybindings().matches(&id, "app.clear") {
            if view.editor.is_showing_autocomplete() {
                view.editor.cancel_autocomplete();
                self.clear_ctrl_c_hint();
                return Ok(());
            }
            if self.ctrl_c_hint_visible() && !interrupt {
                self.exit_reason = "ctrl_c_twice";
                *running = false;
                return Ok(());
            }
            if let Some(side_question_id) = self.active_side_question_id.clone() {
                let client = self.client.clone();
                let active_session_id = self.active_session_id.clone();
                let notes = self.notes.clone();
                tokio::spawn(async move {
                    if let Err(error) = client
                        .request_ok(DaemonCommand::AbortSideQuestion {
                            id: None,
                            active_session_id,
                            side_question_id,
                            rest: Map::default(),
                        })
                        .await
                    {
                        let _ = notes.send(format!("the side question abort failed: {error:#}"));
                    }
                });
            }
            self.interrupt_running_work(view);
            self.show_ctrl_c_hint();
            self.dirty = true;
            return Ok(());
        }
        if view.editor.keybindings().matches(&id, "app.suspend") {
            if crate::suspend::supported() {
                self.suspend_requested = true;
            } else {
                self.note("Suspend to background is not supported on Windows", view);
            }
            return Ok(());
        }
        if view.editor.keybindings().matches(&id, "app.model.select") {
            view.editor.cancel_autocomplete();
            self.open_model_picker(view, "").await?;
            self.picker_restored_draft = true;
            self.track_menu_opened("model", "shortcut");
            self.dirty = true;
            return Ok(());
        }
        if view
            .editor
            .keybindings()
            .matches(&id, "app.model.cycleForward")
        {
            self.cycle_model(pa_types::daemon::CycleDirection::Forward, view)
                .await;
            return Ok(());
        }
        if view
            .editor
            .keybindings()
            .matches(&id, "app.model.cycleBackward")
        {
            self.cycle_model(pa_types::daemon::CycleDirection::Backward, view)
                .await;
            return Ok(());
        }
        if view.editor.keybindings().matches(&id, "app.tools.expand") {
            self.cycle_detail(view);
            return Ok(());
        }
        if view
            .editor
            .keybindings()
            .matches(&id, "app.subagents.focus")
        {
            self.focus_subagents_summary(&DockFocusSource::Shortcut, view);
            self.dirty = true;
            return Ok(());
        }
        if view
            .editor
            .keybindings()
            .matches(&id, "app.editor.external")
        {
            match crate::external_editor::editor_command() {
                None => {
                    view.push_entry(ChatEntry::Status {
                        text: "\u{26a0} No editor configured. Set $VISUAL or $EDITOR environment variable."
                            .to_string(),
                        kind: StatusKind::Warning,
                    });
                    self.last_status_index = None;
                    if let Some(telemetry) = self.telemetry.clone() {
                        tokio::spawn(async move {
                            telemetry.external_editor_used("no_editor").await;
                        });
                    }
                }
                Some(command) => {
                    self.external_editor_request = Some(command);
                }
            }
            self.dirty = true;
            return Ok(());
        }
        if view.editor.keybindings().matches(&id, "app.prompt.stash") {
            if self.queue_selection.has_draft() {
                let draft = self.queue_selection.reset();
                view.editor.set_text(&draft);
                self.dirty = true;
            } else if self.queue_selection.is_browsing() {
                self.queue_selection.reset();
                self.dirty = true;
            }
            self.sync_queue_selection(view);
            self.handle_prompt_stash(view);
            return Ok(());
        }
        if view.editor.keybindings().matches(&id, "app.session.new") {
            self.start_new_session(view).await?;
            self.dirty = true;
            return Ok(());
        }
        if view.editor.keybindings().matches(&id, "app.session.resume") {
            if self.return_to_agents_view {
                self.open_agents_view = true;
                self.exit_requested = true;
            } else {
                self.note(
                    "The agents view needs a daemon-hosted session; start normally (without --no-session) to browse sessions",
                    view,
                );
            }
            self.dirty = true;
            return Ok(());
        }
        if view.editor.keybindings().matches(&id, "app.agents.back")
            && view.editor.get_text().trim().is_empty()
        {
            if self.return_to_agents_view {
                self.open_agents_view = true;
                self.exit_requested = true;
            } else {
                self.note(
                    "The agents view needs a daemon-hosted session; start normally (without --no-session) to browse sessions",
                    view,
                );
            }
            self.dirty = true;
            return Ok(());
        }
        if view.editor.get_text().trim().is_empty() {
            let kb = view.editor.keybindings();
            if kb.matches(&id, "app.session.tree") {
                self.open_tree_selector(view, None).await?;
                self.dirty = true;
                return Ok(());
            }
            if kb.matches(&id, "app.session.fork") {
                self.open_fork_selector(view).await?;
                self.dirty = true;
                return Ok(());
            }
        }
        {
            let (older, newer, earlier, later) = {
                let kb = view.editor.keybindings();
                (
                    kb.matches(&id, "app.message.navigateOlder"),
                    kb.matches(&id, "app.message.navigateNewer"),
                    kb.matches(&id, "app.message.moveEarlier"),
                    kb.matches(&id, "app.message.moveLater"),
                )
            };
            if older {
                self.browse_queue_selection(QueueBrowseDirection::Older, view);
                self.dirty = true;
                return Ok(());
            }
            if newer {
                self.browse_queue_selection(QueueBrowseDirection::Newer, view);
                self.dirty = true;
                return Ok(());
            }
            if earlier {
                self.move_queue_selection(-1, view).await?;
                return Ok(());
            }
            if later {
                self.move_queue_selection(1, view).await?;
                return Ok(());
            }
        }
        if view
            .editor
            .keybindings()
            .matches(&id, "app.message.followUp")
        {
            if self.queue_selection.is_browsing() || !view.editor.get_text().trim().is_empty() {
                view.editor.submit();
                for event in view.editor.take_events() {
                    if let crate::editor::EditorEvent::Submitted(text) = event {
                        if self.queue_selection.is_browsing() {
                            self.apply_queue_selection(&text, QueueLane::FollowUp, view)
                                .await?;
                        } else {
                            view.editor.add_to_history(&text);
                            self.submit_prompt(&text, SubmitBehavior::FollowUp, view)
                                .await?;
                        }
                    }
                }
            }
            self.dirty = true;
            return Ok(());
        }
        // Tab in a picker-command argument context opens the command's menu prefilled with the
        // typed partial. An open completion dropdown keeps its own Tab; this is the no-menu path.
        if view.editor.keybindings().matches(&id, "tui.input.tab")
            && !view.editor.is_showing_autocomplete()
        {
            if let Some((command, partial)) = view.editor.picker_argument_context() {
                // A completion request parked by this same press must not materialize
                // a dropdown over the menu on the next tick.
                view.editor.cancel_autocomplete();
                // The menu takes the frame from a queue browse: the next Enter must submit a
                // prompt, not route into apply_queue_selection; ending the browse restores the
                // stashed draft, so a failed menu open loses nothing.
                if matches!(command.as_str(), "model" | "mcp") {
                    if self.queue_selection.has_draft() {
                        let draft = self.queue_selection.reset();
                        view.editor.set_text(&draft);
                        self.picker_restored_draft = true;
                    } else {
                        self.queue_selection.reset();
                    }
                    self.sync_queue_selection(view);
                }
                match command.as_str() {
                    "model" => {
                        self.open_model_picker(view, partial.trim()).await?;
                        if !matches!(view.overlay, Some(Overlay::ModelPicker(_))) {
                            self.picker_restored_draft = false;
                        }
                        self.track_menu_opened("model", "tab");
                        self.dirty = true;
                        return Ok(());
                    }
                    "mcp" => {
                        self.open_mcp_view("/mcp", view, partial.trim()).await?;
                        if !matches!(view.overlay, Some(Overlay::Mcp(_))) {
                            self.picker_restored_draft = false;
                        }
                        self.track_menu_opened("mcp", "tab");
                        self.dirty = true;
                        return Ok(());
                    }
                    _ => {}
                }
            }
        }
        if view
            .editor
            .keybindings()
            .matches(&id, "tui.editor.cursorDown")
            && !view.editor.is_showing_autocomplete()
            && !view.editor.is_history_navigation_active()
            && view.editor.is_cursor_at_end()
            && self.focus_subagents_summary(&DockFocusSource::PromptDown, view)
        {
            view.editor.clear_selection();
            self.dirty = true;
            return Ok(());
        }
        view.editor.handle_input(&id);
        if !view.editor.get_text().is_empty() {
            self.clear_ctrl_c_hint();
        }
        for event in view.editor.take_events() {
            match event {
                crate::editor::EditorEvent::Submitted(text) => {
                    if self.queue_selection.is_browsing() {
                        self.apply_queue_selection(&text, QueueLane::Steering, view)
                            .await?;
                    } else {
                        view.editor.add_to_history(&text);
                        self.submit_prompt(&text, SubmitBehavior::Steer, view)
                            .await?;
                    }
                }
                crate::editor::EditorEvent::ClipboardWrite(text) => {
                    if std::io::IsTerminal::is_terminal(&std::io::stdout()) {
                        match crate::clipboard::copy_to_clipboard(&text, &mut self.osc_sink) {
                            Ok(crate::clipboard::CopyOutcome::Confirmed) => {
                                self.toast("Copied selection to clipboard", view);
                            }
                            Ok(crate::clipboard::CopyOutcome::Requested) => {
                                self.toast(crate::clipboard::CLIPBOARD_REQUESTED, view);
                            }
                            Err(message) => self.error_row(&message, view),
                        }
                    } else {
                        self.toast("Copied selection to clipboard", view);
                    }
                }
                _ => {}
            }
        }
        self.dirty = true;
        Ok(())
    }
}

pub(crate) fn opening_echo_key_claimed(
    kb: &crate::keybindings::KeybindingsManager,
    id: &str,
    editor: &crate::editor::Editor,
) -> bool {
    if kb.matches(id, "tui.viewport.pageUp")
        || kb.matches(id, "tui.viewport.pageDown")
        || kb.matches(id, "tui.viewport.top")
        || kb.matches(id, "tui.viewport.follow")
        || kb.matches(id, "app.clipboard.pasteImage")
        || kb.matches(id, "app.input.clear")
        || kb.matches(id, "app.interrupt")
        || kb.matches(id, "app.clear")
        || kb.matches(id, "app.suspend")
        || kb.matches(id, "app.model.select")
        || kb.matches(id, "app.model.cycleForward")
        || kb.matches(id, "app.model.cycleBackward")
        || kb.matches(id, "app.tools.expand")
        || kb.matches(id, "app.subagents.focus")
        || kb.matches(id, "app.editor.external")
        || kb.matches(id, "app.prompt.stash")
        || kb.matches(id, "app.session.new")
        || kb.matches(id, "app.session.resume")
        || kb.matches(id, "app.message.navigateOlder")
        || kb.matches(id, "app.message.navigateNewer")
        || kb.matches(id, "app.message.moveEarlier")
        || kb.matches(id, "app.message.moveLater")
        || kb.matches(id, "app.message.followUp")
    {
        return true;
    }
    if editor.get_text().trim().is_empty()
        && (kb.matches(id, "app.agents.back")
            || kb.matches(id, "app.session.tree")
            || kb.matches(id, "app.session.fork"))
    {
        return true;
    }
    if kb.matches(id, "tui.input.tab")
        && !editor.is_showing_autocomplete()
        && editor.picker_argument_context().is_some()
    {
        return true;
    }
    kb.matches(id, "tui.editor.cursorDown")
        && !editor.is_showing_autocomplete()
        && !editor.is_history_navigation_active()
        && editor.is_cursor_at_end()
}

#[cfg(test)]
mod opening_echo_claim_tests {
    use super::opening_echo_key_claimed;
    use crate::editor::Editor;
    use crate::keybindings::{KeybindingsConfig, KeybindingsManager};
    use std::collections::BTreeMap;

    fn manager(bindings: &[(&str, &str)]) -> KeybindingsManager {
        let config: KeybindingsConfig = bindings
            .iter()
            .map(|(action, key)| (action.to_string(), vec![key.to_string()]))
            .collect::<BTreeMap<_, _>>();
        KeybindingsManager::with_user_bindings(config)
    }

    fn editor_with(text: &str) -> Editor {
        let mut editor = Editor::new();
        if !text.is_empty() {
            editor.set_text(text);
        }
        editor
    }

    #[test]
    fn default_left_on_the_empty_editor_is_claimed() {
        let kb = KeybindingsManager::new();
        let editor = editor_with("");
        assert!(
            opening_echo_key_claimed(&kb, "left", &editor),
            "left on the empty editor is app.agents.back, not an editor motion"
        );
    }

    #[test]
    fn default_left_with_text_is_not_claimed() {
        let kb = KeybindingsManager::new();
        let editor = editor_with("draft");
        assert!(
            !opening_echo_key_claimed(&kb, "left", &editor),
            "left with text is the editor's cursor motion"
        );
    }

    #[test]
    fn plain_editor_keys_stay_unclaimed_by_default() {
        let kb = KeybindingsManager::new();
        for (id, text) in [
            ("space", ""),
            ("backspace", ""),
            ("delete", ""),
            ("right", ""),
            ("a", ""),
            ("z", "draft"),
        ] {
            let editor = editor_with(text);
            assert!(
                !opening_echo_key_claimed(&kb, id, &editor),
                "{id} must stay the editor fallback under default bindings"
            );
        }
    }

    #[test]
    fn a_user_bound_single_char_action_is_claimed() {
        let kb = manager(&[("app.session.new", "a")]);
        let editor = editor_with("");
        assert!(
            opening_echo_key_claimed(&kb, "a", &editor),
            "a user-bound 'a' must run its action, not type an 'a'"
        );
    }

    #[test]
    fn a_user_bound_space_action_is_claimed() {
        let kb = manager(&[("app.session.new", "space")]);
        let editor = editor_with("");
        assert!(
            opening_echo_key_claimed(&kb, "space", &editor),
            "a user-bound space must run its action"
        );
        let unbound = manager(&[("app.session.new", "f9")]);
        assert!(!opening_echo_key_claimed(&unbound, "space", &editor));
    }

    #[test]
    fn a_rebound_agents_back_frees_left_for_the_editor() {
        let kb = manager(&[("app.agents.back", "alt+left")]);
        let editor = editor_with("");
        assert!(
            !opening_echo_key_claimed(&kb, "left", &editor),
            "with agents.back rebound, left is the editor's cursor motion"
        );
    }

    #[test]
    fn the_always_fire_arms_are_claimed() {
        let kb = KeybindingsManager::new();
        let editor = editor_with("draft");
        for id in [
            "escape",
            "ctrl+c",
            "ctrl+z",
            "ctrl+l",
            "alt+m",
            "ctrl+o",
            "alt+a",
            "ctrl+g",
            "ctrl+s",
            "alt+up",
            "alt+down",
            "alt+enter",
        ] {
            assert!(
                opening_echo_key_claimed(&kb, id, &editor),
                "{id} is an always-fire app arm and must be claimed"
            );
        }
    }

    #[test]
    fn the_empty_editor_session_arms_claim_only_when_empty() {
        let kb = manager(&[("app.session.tree", "ctrl+t")]);
        assert!(opening_echo_key_claimed(&kb, "ctrl+t", &editor_with("")));
        assert!(!opening_echo_key_claimed(
            &kb,
            "ctrl+t",
            &editor_with("draft")
        ));
    }
}
