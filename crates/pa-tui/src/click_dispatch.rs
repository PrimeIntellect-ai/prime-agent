use crate::session_ui::SessionUi;
use crate::view::click::ClickAction;
use crate::view::AgentView;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PressedClick {
    pub(crate) row: usize,
    pub(crate) action: ClickAction,
}

impl SessionUi {
    pub(crate) fn record_pressed_click(
        &mut self,
        view: &AgentView,
        event: &crate::mouse::MouseEvent,
    ) {
        let row = event.y.saturating_sub(1) as usize;
        let col = event.x.saturating_sub(1) as usize;
        let plain = !event.motion
            && !event.shift
            && !event.alt
            && !event.ctrl
            && self.pressed_hyperlink.is_none();
        self.pressed_click = plain
            .then(|| view.click_target_at(row, col))
            .flatten()
            .map(|action| PressedClick { row, action });
    }

    /// Returns `true` when an interactive click target ran.
    pub(crate) fn dispatch_plain_click(&mut self, view: &mut AgentView, row: usize) -> bool {
        let Some(pressed) = self.pressed_click.take() else {
            return false;
        };
        if self.left_mouse_dragged || pressed.row != row {
            return false;
        }
        match pressed.action {
            ClickAction::ToggleCardExpansion(entry) => {
                self.track_click("transcript");
                view.toggle_card_expansion(entry);
                self.dirty = true;
            }
            ClickAction::ToggleEditDiffs(entry) => {
                self.track_click("transcript");
                view.toggle_edit_diffs(entry);
                self.dirty = true;
            }
            ClickAction::PlaceCaret {
                row,
                col,
                content_width,
            } => {
                self.track_click("editor");
                view.editor.place_cursor_from_click(content_width, row, col);
                self.dirty = true;
            }
            ClickAction::SelectModelRow(position) => {
                if let Some(crate::view::Overlay::ModelPicker(picker)) = view.overlay.as_mut() {
                    self.track_click("picker");
                    picker.select_filtered(position);
                    self.dirty = true;
                }
            }
            ClickAction::SelectChoiceRow(position) => {
                if let Some(crate::view::Overlay::ChoicePicker(picker)) = view.overlay.as_mut() {
                    self.track_click("picker");
                    picker.select_position(position);
                    self.dirty = true;
                }
            }
            // An open panel keeps the frame: replacing it from the dock would skip its own close
            // (a login flow's cancel, a parked model sign-in).
            ClickAction::OpenDockGroup(group) => {
                if view.overlay.is_none() {
                    self.track_click("dock");
                    self.open_dock_group_from_click(group, view);
                }
            }
            ClickAction::OpenAgentsView => {
                if view.editor.get_text().trim().is_empty() {
                    self.track_click("hint");
                    self.open_agents_view_from_hint(view);
                }
            }
        }
        true
    }

    pub(crate) fn cycle_detail(&mut self, view: &mut AgentView) {
        view.cycle_detail();
        self.save_chat_detail(view);
        if let Some(pane) = view.side_pane.as_mut() {
            pane.expanded = view.detail == crate::chat::Detail::All;
        }
        self.dirty = true;
    }
}
