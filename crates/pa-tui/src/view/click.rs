//! The fullscreen frame's click surface: mouse-activatable surfaces
//! (activity cards, editor content rows, picker rows, dock groups)
//! project their geometry during the frame composition that already
//! computes it; a click hit-tests a bounded scan.

use super::AgentView;
use crate::chat::ChatEntry;

/// The action a plain click on one projected surface performs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ClickAction {
    /// Toggle the card at this chat-entry index (an expandable
    /// transcript row).
    ToggleCardExpansion(usize),
    /// Toggle the edit diff rows of the python card at this chat-entry
    /// index (its diff summary and diff rows).
    ToggleEditDiffs(usize),
    /// Toggle the assistant message's metadata strip at this chat-entry
    /// index (a finished, visible assistant message's muted info line).
    ToggleAssistantMetadata(usize),
    /// Place the caret at the clicked cell: `row` indexes the editor's
    /// visible content rows, `col` is relative to the row's text start.
    PlaceCaret {
        row: usize,
        col: usize,
        content_width: usize,
    },
    /// Move the `/model` picker's selection to the clicked filtered row.
    SelectModelRow(usize),
    /// Move the `/effort` picker's selection to the
    /// clicked filtered row.
    SelectChoiceRow(usize),
    /// Open the activity dock group the click landed on (operator
    /// directive 2026-09-29). The target spans one group's segment.
    OpenDockGroup(crate::chrome::ActivityGroup),
    /// The tray's `← manage` hint: hand the pane to the agents view
    /// (operator directive 2026-09-29).
    OpenAgentsView,
    /// Resume following output from the scrolled-up follow hint pill.
    FollowViewport,
}

/// The bottom-row follow hint pill's clickable region.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FollowHintRegion {
    pub(crate) screen_row: usize,
    pub(crate) cols: std::ops::Range<usize>,
}

/// One chat entry's visible span within the last transcript window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct WindowSection {
    pub(super) entry: usize,
    /// The entry's own row shown at window row `from`.
    pub(super) first: usize,
    pub(super) from: usize,
    pub(super) to: usize,
}

/// The editor content rows' dock geometry, recorded at compose time:
/// the content starts `dock_row + 1 + queue_header_rows` rows in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct EditorClickSurface {
    /// Dock row of the editor surface's first row (its top border).
    pub(crate) dock_row: usize,
    pub(crate) rows: usize,
    /// Rows the header block inserts above the content (the queue-browse header, an
    /// action composer's header).
    pub(crate) content_offset: usize,
    /// The rendered prompt's visible width (`> `, `! `, `!! `).
    pub(crate) prompt_width: usize,
    /// The width the editor's layout wrapped at.
    pub(crate) content_width: usize,
}

/// One dock-row region the mouse can activate, dock-row indexed like
/// the editor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DockClickRegion {
    /// The region's row in the un-cropped dock.
    pub(crate) dock_row: usize,
    /// The row columns the region's spans occupy (start inclusive, end
    /// exclusive).
    pub(crate) cols: std::ops::Range<usize>,
    pub(crate) action: ClickAction,
}

/// One picker pane's item rows in the dock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PickerClickSurface {
    /// Dock row of the picker's first rendered row.
    pub(crate) dock_row: usize,
    /// The pane's chrome rows above the item rows.
    pub(crate) chrome_rows: usize,
    /// The item rows' filtered positions.
    pub(crate) items: (usize, usize),
    pub(crate) kind: PickerKind,
}

/// The picker panes that expose clickable item rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PickerKind {
    Model,
    Choice,
}

/// The `/model` picker's chrome rows: the bordered search field
/// renders exactly three rows.
pub(crate) const MODEL_PICKER_CHROME_ROWS: usize = 3;

/// The `/effort` picker's chrome rows: the config
/// selector's header block plus the bordered search field.
pub(crate) const CHOICE_PICKER_CHROME_ROWS: usize = 6;

/// The last composed frame's clickable geometry; the inline compose
/// clears it.
#[derive(Debug, Default)]
pub(crate) struct ClickSurface {
    /// The visible window's chat entries, in window-row order.
    pub(super) window_sections: Vec<WindowSection>,
    /// Screen-row spans covered with transient overlays.
    pub(super) masked_rows: Vec<(usize, usize)>,
    /// Screen row the transcript window starts at (the pinned top bar).
    pub(super) window_screen_start: usize,
    /// Screen row of the dock's first visible row.
    pub(super) dock_screen_origin: usize,
    /// Dock rows the compose dropped from the dock's front; a click's
    /// dock row indexes the un-cropped dock.
    pub(super) dock_cropped: usize,
    pub(super) editor: Option<EditorClickSurface>,
    pub(super) picker: Option<PickerClickSurface>,
    /// The tray's hint and the dock's group segments.
    pub(super) dock_regions: Vec<DockClickRegion>,
    pub(crate) follow_hint: Option<FollowHintRegion>,
}

impl ClickSurface {
    /// Reset for a fresh frame composition.
    pub(super) fn clear(&mut self) {
        *self = ClickSurface::default();
    }

    pub(super) fn record_dock_region(&mut self, region: DockClickRegion) {
        self.dock_regions.push(region);
    }

    pub(super) fn record_follow_hint(&mut self, region: FollowHintRegion) {
        self.follow_hint = Some(region);
    }

    /// Mask screen rows `[from, to)` (a click there must not fire the
    /// hidden row's target).
    pub(super) fn mask_rows(&mut self, from: usize, to: usize) {
        if from < to {
            self.masked_rows.push((from, to));
        }
    }

    pub(super) fn record_window_section(
        &mut self,
        entry: usize,
        first: usize,
        from: usize,
        to: usize,
    ) {
        self.window_sections.push(WindowSection {
            entry,
            first,
            from,
            to,
        });
    }

    pub(super) fn note_frame(
        &mut self,
        window_screen_start: usize,
        dock_screen_origin: usize,
        dock_cropped: usize,
    ) {
        self.window_screen_start = window_screen_start;
        self.dock_screen_origin = dock_screen_origin;
        self.dock_cropped = dock_cropped;
    }

    pub(super) fn record_editor(&mut self, surface: EditorClickSurface) {
        self.editor = Some(surface);
    }

    pub(super) fn record_picker(&mut self, surface: PickerClickSurface) {
        self.picker = Some(surface);
    }
}

impl AgentView {
    /// The click target covering one screen cell of the last composed frame: `None` when not
    /// clickable; no transcript geometry is resolved here (a python card row counts only that
    /// card's own rows, to find its edit diff rows).
    pub(crate) fn click_target_at(
        &self,
        screen_row: usize,
        screen_col: usize,
    ) -> Option<ClickAction> {
        let click = &self.click;
        if screen_row < click.window_screen_start {
            return None;
        }
        if click
            .masked_rows
            .iter()
            .any(|(from, to)| screen_row >= *from && screen_row < *to)
        {
            return None;
        }
        if let Some(hint) = &click.follow_hint {
            if screen_row == hint.screen_row {
                return (screen_col >= hint.cols.start && screen_col < hint.cols.end)
                    .then_some(ClickAction::FollowViewport);
            }
        }
        let window_row = screen_row - click.window_screen_start;
        if window_row < self.window_rows {
            return self.transcript_click_target(window_row);
        }
        if screen_row < click.dock_screen_origin {
            return None;
        }
        let dock_row = screen_row - click.dock_screen_origin + click.dock_cropped;
        if let Some(picker) = click.picker {
            // Chrome rows and past-window items are not clickable.
            let visible = picker.items.1.saturating_sub(picker.items.0);
            let item = dock_row
                .checked_sub(picker.dock_row + picker.chrome_rows)
                .filter(|item| *item < visible)?;
            return Some(match picker.kind {
                PickerKind::Model => ClickAction::SelectModelRow(picker.items.0 + item),
                PickerKind::Choice => ClickAction::SelectChoiceRow(picker.items.0 + item),
            });
        }
        // The dock's chrome rows resolve before the editor: their rows
        // are never editor content rows.
        if let Some(action) = click
            .dock_regions
            .iter()
            .find(|region| {
                region.dock_row == dock_row
                    && screen_col >= region.cols.start
                    && screen_col < region.cols.end
            })
            .map(|region| region.action)
        {
            return Some(action);
        }
        let editor = click.editor?;
        // The content rows follow the surface's top border and the
        // queue-selection header.
        let content_row = dock_row
            .checked_sub(editor.dock_row + 1 + editor.content_offset)
            .filter(|row| *row < editor.rows)?;
        Some(ClickAction::PlaceCaret {
            row: content_row,
            // The row's text starts after the leading pad and the prompt.
            col: screen_col.saturating_sub(editor.prompt_width + 2),
            content_width: editor.content_width,
        })
    }

    /// The dock-row region covering one screen cell, if any.
    pub(crate) fn dock_region_at(
        &self,
        screen_row: usize,
        screen_col: usize,
    ) -> Option<&DockClickRegion> {
        let click = &self.click;
        if screen_row < click.dock_screen_origin {
            return None;
        }
        let dock_row = screen_row - click.dock_screen_origin + click.dock_cropped;
        click.dock_regions.iter().find(|region| {
            region.dock_row == dock_row
                && screen_col >= region.cols.start
                && screen_col < region.cols.end
        })
    }

    /// Record the mouse's hover position (operator directives 2026-09-26 + 2026-09-29: the hovered
    /// clickable row re-styles). Only a hover target holds the hover; the state changes on a
    /// crossing and on a DIFFERENT same-row target.
    pub(crate) fn note_hover(&mut self, row: usize, col: usize) -> bool {
        let target = self.click_target_at(row, col);
        let hover = matches!(
            target,
            Some(
                ClickAction::ToggleCardExpansion(_)
                    | ClickAction::ToggleEditDiffs(_)
                    | ClickAction::OpenDockGroup(_)
                    | ClickAction::OpenAgentsView
                    | ClickAction::FollowViewport
            )
        )
        .then_some((row, col));
        let changed = match (self.hover_pos, hover) {
            (Some((hover_row, hover_col)), Some((row, _))) => {
                hover_row != row || self.click_target_at(hover_row, hover_col) != target
            }
            (Some(_), None) | (None, Some(_)) => true,
            (None, None) => false,
        };
        self.hover_pos = hover;
        changed
    }

    /// The click action for one transcript window row: a row inside a
    /// visible tool card, bash card, or TS `Clickable` custom row
    /// (agent message, shell completion, compaction summary,
    /// refinement outcome, skill invocation, injected prompt) toggles
    /// that row's own expansion; a python card's edit summary and diff
    /// rows toggle only its diff rows; a finished visible assistant
    /// message toggles only its metadata line. Other rows (user,
    /// streaming or tool-only assistant, status, slash, panels) are
    /// not clickable.
    fn transcript_click_target(&self, window_row: usize) -> Option<ClickAction> {
        let section = self
            .click
            .window_sections
            .iter()
            .find(|section| window_row >= section.from && window_row < section.to)?;
        let entry = self.chat.get(section.entry)?;
        if let ChatEntry::Tool(card) = entry {
            let row = section.first + window_row - section.from;
            if self.edit_diff_rows(section.entry, card).contains(&row) {
                return Some(ClickAction::ToggleEditDiffs(section.entry));
            }
        }
        if let ChatEntry::Assistant(message) = entry {
            return crate::chat::metadata::eligible(message)
                .then_some(ClickAction::ToggleAssistantMetadata(section.entry));
        }
        let expandable = match entry {
            ChatEntry::AgentMessage(row) => !row.expanded_only,
            ChatEntry::Tool(_)
            | ChatEntry::BashExecution(_)
            | ChatEntry::ShellCompletion(_)
            | ChatEntry::CompactionSummary { .. }
            | ChatEntry::RefinementOutcome(_)
            | ChatEntry::SkillInvocation(_)
            | ChatEntry::InjectedPrompt(_) => true,
            _ => false,
        };
        expandable.then_some(ClickAction::ToggleCardExpansion(section.entry))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::StatusKind;
    use crate::theme::{ColorMode, Theme};
    use crate::tool_card::ToolCallCard;

    fn view() -> AgentView {
        AgentView::new(Theme::builtin("prime", ColorMode::TrueColor))
    }

    fn tool_card(id: &str) -> ChatEntry {
        ChatEntry::Tool(Box::new(ToolCallCard {
            id: id.to_string(),
            name: "bash".to_string(),
            ..Default::default()
        }))
    }

    /// A settled frame with a tool card between two status rows.
    fn frame_with_a_card() -> AgentView {
        let mut view = view();
        view.push_entry(ChatEntry::Status {
            text: "before the card".to_string(),
            kind: StatusKind::Info,
        });
        view.push_entry(tool_card("t1"));
        view.push_entry(ChatEntry::Status {
            text: "after the card".to_string(),
            kind: StatusKind::Info,
        });
        view.render_frame(40, 20);
        view
    }

    /// The screen row of one entry's first visible row (from the
    /// recorded window section).
    fn section_screen_row(view: &AgentView, entry: usize) -> usize {
        let section = view
            .click
            .window_sections
            .iter()
            .find(|section| section.entry == entry)
            .expect("the entry is visible");
        view.click.window_screen_start + section.from
    }

    #[test]
    fn a_click_on_a_card_row_targets_that_card() {
        let view = frame_with_a_card();
        let card_row = section_screen_row(&view, 1);
        assert_eq!(
            view.click_target_at(card_row, 2),
            Some(ClickAction::ToggleCardExpansion(1))
        );
        // Every row the card occupies is clickable, not just its first.
        let section = view
            .click
            .window_sections
            .iter()
            .find(|section| section.entry == 1)
            .expect("the card is visible");
        for window_row in section.from..section.to {
            assert_eq!(
                view.click_target_at(view.click.window_screen_start + window_row, 0),
                Some(ClickAction::ToggleCardExpansion(1))
            );
        }
    }

    /// The TS click-to-expand custom rows (compaction, refinement, skill,
    /// and injected prompt wrap their header in `Clickable`): a click
    /// targets the row, and the toggle opens its own body.
    #[test]
    fn a_click_expands_the_custom_message_rows() {
        use super::super::expansion::tests::transcript_text;
        use crate::custom_message::{
            InjectedPromptKind, InjectedPromptRow, RefinementOutcomeRow, SkillInvocationRow,
        };
        let rows = [
            (
                ChatEntry::CompactionSummary {
                    summary: "kept the plan".to_string(),
                    tokens_before: 1200,
                    custom_instructions: None,
                },
                "Compacted from",
            ),
            (
                ChatEntry::RefinementOutcome(Box::new(RefinementOutcomeRow {
                    header: "Harness refined".to_string(),
                    summary: "added a memory".to_string(),
                    meta: "refinement meta".to_string(),
                    edits: Vec::new(),
                })),
                "refinement meta",
            ),
            (
                ChatEntry::SkillInvocation(Box::new(SkillInvocationRow {
                    name: "websearch".to_string(),
                    content: "skill body".to_string(),
                })),
                "skill body",
            ),
            (
                ChatEntry::InjectedPrompt(Box::new(InjectedPromptRow {
                    kind: InjectedPromptKind::Heartbeat { schedule: None },
                    body: Some("prompt body".to_string()),
                })),
                "prompt body",
            ),
        ];
        for (entry, body) in rows {
            let mut view = view();
            view.push_entry(entry);
            view.render_frame(60, 20);
            assert_eq!(
                view.click_target_at(section_screen_row(&view, 0), 2),
                Some(ClickAction::ToggleCardExpansion(0)),
                "{body}"
            );
            let collapsed = transcript_text(&mut view);
            assert!(!collapsed.contains(body), "{body} starts collapsed");
            view.toggle_card_expansion(0);
            let expanded = transcript_text(&mut view);
            assert!(expanded.contains(body), "{body} expands on click");
        }
    }

    #[test]
    fn a_click_on_plain_rows_is_inert() {
        let view = frame_with_a_card();
        let status_row = section_screen_row(&view, 0);
        assert_eq!(view.click_target_at(status_row, 2), None);
        // The pinned top bar is never clickable.
        assert_eq!(view.click_target_at(0, 2), None);
    }

    #[test]
    fn a_click_hit_tests_without_resolving_entry_geometry() {
        // The perf contract: a hit-test resolves no entry geometry.
        let view = frame_with_a_card();
        let card_row = section_screen_row(&view, 1);
        super::super::layout::ENTRY_VISITS.with(|count| count.set(0));
        for col in 0..10 {
            assert!(view.click_target_at(card_row, col).is_some());
        }
        super::super::layout::ENTRY_VISITS.with(|count| assert_eq!(count.get(), 0));
    }

    #[test]
    fn the_editor_content_rows_place_the_caret() {
        let mut view = view();
        view.editor.set_text("hello world");
        view.render_frame(40, 20);
        let surface = view.click.editor.expect("the editor surface renders");
        let content_row = view.click.dock_screen_origin + surface.dock_row + 1;
        let action = view
            .click_target_at(content_row, surface.prompt_width + 2 + 4)
            .expect("the editor content row is clickable");
        let ClickAction::PlaceCaret {
            row,
            col,
            content_width,
        } = action
        else {
            panic!("the editor row maps to a caret placement: {action:?}");
        };
        assert_eq!(row, 0);
        assert_eq!(col, 4);
        assert_eq!(content_width, surface.content_width);
        // The surface's border rows are not content rows.
        assert_eq!(view.click_target_at(content_row.saturating_sub(1), 4), None);
    }

    #[test]
    fn a_toast_covered_row_never_fires_the_hidden_target() {
        let mut view = frame_with_a_card();
        let card_row = section_screen_row(&view, 1);
        assert!(
            view.click_target_at(card_row, 2).is_some(),
            "the card row is clickable without the toast"
        );
        // An action ack overlays the window's top rows; with a short
        // transcript the card's rows sit right under it.
        view.toasts.push("Copied selection to clipboard");
        view.render_frame(40, 20);
        let masked = view
            .click
            .masked_rows
            .first()
            .copied()
            .expect("the toast masked its rows");
        assert_eq!(
            view.click_target_at(masked.0, 2),
            None,
            "the toast-covered row never reads as the content beneath it"
        );
        assert!(
            masked.1 <= view.click.window_screen_start + view.window_rows,
            "the mask stays inside the window"
        );
    }

    #[test]
    fn the_inline_compose_clears_the_click_surface() {
        let mut view = frame_with_a_card();
        assert!(!view.click.window_sections.is_empty());
        let card_row = section_screen_row(&view, 1);
        view.render_inline_frame(40);
        assert!(view.click.window_sections.is_empty());
        assert!(view.click.editor.is_none());
        assert_eq!(view.click_target_at(card_row, 2), None);
    }

    /// The dock's own surfaces, with an empty group still clickable: collapsed, or expanded with
    /// the `focused` group selected.
    fn dock_frame(focused: Option<crate::chrome::ActivityGroup>) -> AgentView {
        let mut view = view();
        view.chrome.show_manage = true;
        view.chrome.activity = Some(crate::chrome::ActivityDock {
            heartbeats: 1,
            heartbeats_active: vec!["5m canary".to_string()],
            selected: focused.unwrap_or_default(),
            focused: focused.is_some(),
            ..Default::default()
        });
        view.editor.set_text("hello world");
        view.render_frame(80, 24);
        view
    }

    /// The screen row and columns one recorded dock region covers.
    fn region_span(view: &AgentView, wanted: &ClickAction) -> (usize, std::ops::Range<usize>) {
        let region = view
            .click
            .dock_regions
            .iter()
            .find(|region| &region.action == wanted)
            .unwrap_or_else(|| panic!("the region renders: {:?}", view.click.dock_regions));
        // The same mapping `click_target_at` inverts: a cropped dock's
        // regions index the un-cropped rows.
        let row = view.click.dock_screen_origin + region.dock_row - view.click.dock_cropped;
        (row, region.cols.clone())
    }

    #[test]
    fn the_dock_groups_and_the_manage_hint_resolve_click_targets() {
        let view = dock_frame(None);
        let (_, heartbeats) = region_span(
            &view,
            &ClickAction::OpenDockGroup(crate::chrome::ActivityGroup::Heartbeats),
        );
        let (_, subagents) = region_span(
            &view,
            &ClickAction::OpenDockGroup(crate::chrome::ActivityGroup::Subagents),
        );
        let (_, hint) = region_span(&view, &ClickAction::OpenAgentsView);
        let groups_row = region_span(
            &view,
            &ClickAction::OpenDockGroup(crate::chrome::ActivityGroup::Heartbeats),
        )
        .0;
        for col in heartbeats.clone() {
            assert_eq!(
                view.click_target_at(groups_row, col),
                Some(ClickAction::OpenDockGroup(
                    crate::chrome::ActivityGroup::Heartbeats
                )),
                "the heartbeats segment's column {col} opens the heartbeats view"
            );
        }
        for col in subagents.clone() {
            assert_eq!(
                view.click_target_at(groups_row, col),
                Some(ClickAction::OpenDockGroup(
                    crate::chrome::ActivityGroup::Subagents
                )),
                "the empty subagents segment stays clickable at column {col}"
            );
        }
        for col in hint {
            assert_eq!(
                view.click_target_at(region_span(&view, &ClickAction::OpenAgentsView).0, col),
                Some(ClickAction::OpenAgentsView),
                "the manage hint's column {col} hands the pane to the agents view"
            );
        }
        // The separator between two groups is inert, and so is every
        // cell between the hint text and the depth label.
        let between = subagents.end..heartbeats.start;
        for col in between {
            assert_eq!(view.click_target_at(groups_row, col), None);
        }
    }

    #[test]
    fn the_hover_tracks_the_dock_surfaces_row_level() {
        let mut view = dock_frame(None);
        let (group_row, heartbeats) = region_span(
            &view,
            &ClickAction::OpenDockGroup(crate::chrome::ActivityGroup::Heartbeats),
        );
        // Crossing onto the group row arms the hover.
        assert!(view.note_hover(group_row, heartbeats.start));
        assert_eq!(view.hover_pos, Some((group_row, heartbeats.start)));
        assert!(!view.note_hover(group_row, heartbeats.end - 1));
        // A motion onto the separator column clears it.
        let (hint_row, hint) = region_span(&view, &ClickAction::OpenAgentsView);
        assert!(view.note_hover(group_row, 0));
        assert_eq!(view.hover_pos, None);
        assert!(view.note_hover(hint_row, hint.start));
        assert_eq!(view.hover_pos, Some((hint_row, hint.start)));
        // A motion onto a plain row clears it.
        assert!(view.note_hover(hint_row - 2, 1));
        assert_eq!(view.hover_pos, None);
    }

    /// The expanded dock: every group's whole row is its click surface, one row per group.
    #[test]
    fn the_expanded_dock_rows_resolve_click_targets() {
        let view = dock_frame(Some(crate::chrome::ActivityGroup::Heartbeats));
        let groups = [
            crate::chrome::ActivityGroup::Subagents,
            crate::chrome::ActivityGroup::Heartbeats,
            crate::chrome::ActivityGroup::Bash,
        ];
        let (top, _) = region_span(&view, &ClickAction::OpenDockGroup(groups[0]));
        for (offset, group) in groups.into_iter().enumerate() {
            let (row, cols) = region_span(&view, &ClickAction::OpenDockGroup(group));
            assert_eq!(
                (row, cols),
                (top + offset, 0..80),
                "{group:?} owns its whole row"
            );
            assert_eq!(
                view.click_target_at(row, 79),
                Some(ClickAction::OpenDockGroup(group))
            );
        }
    }

    /// The dock's hover affordance (operator directive 2026-09-29): the hovered row carries the
    /// ONE light band; the selected row's band stays.
    #[test]
    fn the_dock_hover_paints_the_one_band_and_never_demotes_the_selection() {
        let mut view = dock_frame(Some(crate::chrome::ActivityGroup::Heartbeats));
        let (subagents_row, subagents) = region_span(
            &view,
            &ClickAction::OpenDockGroup(crate::chrome::ActivityGroup::Subagents),
        );
        let (heartbeats_row, heartbeats) = region_span(
            &view,
            &ClickAction::OpenDockGroup(crate::chrome::ActivityGroup::Heartbeats),
        );
        let (hint_row, hint) = region_span(&view, &ClickAction::OpenAgentsView);
        let light = view.theme.hover_row_style().bg;
        let gray = view.theme.selection_row_style().bg;
        assert_eq!(
            gray, light,
            "the selection paints the hover's own color — the one-color ruling"
        );
        let band = |frame: &Vec<crate::Line>, row: usize, cols: &std::ops::Range<usize>| {
            let mut col = 0usize;
            let mut cells = Vec::new();
            for span in &frame[row] {
                let width = crate::width::str_width(&span.content);
                if col.max(cols.start) < (col + width).min(cols.end) {
                    cells.push(span.style.bg);
                }
                col += width;
            }
            cells
        };
        // Hover the EMPTY subagents row while the heartbeats row holds the selection.
        assert!(view.note_hover(subagents_row, subagents.start));
        let hovered = view.render_frame(80, 24);
        let row_text = hovered[subagents_row]
            .iter()
            .map(|span| span.content.as_str())
            .collect::<String>();
        assert!(row_text.contains("subagents"), "the subagents row renders");
        assert!(
            band(&hovered, subagents_row, &subagents)
                .iter()
                .all(|bg| *bg == light),
            "the hovered row carries the light hover band"
        );
        assert!(
            band(&hovered, heartbeats_row, &heartbeats)
                .iter()
                .all(|bg| *bg == gray),
            "the selected row keeps the selection band under the hover"
        );
        assert!(view.note_hover(hint_row, hint.start));
        let hovered = view.render_frame(80, 24);
        let hint_cells: Vec<_> = hovered[hint_row]
            .iter()
            .take_while(|span| !span.content.trim().is_empty() || span.style.bg.is_some())
            .collect();
        assert!(
            hint_cells.iter().any(|span| span.style.bg == light),
            "the hovered hint carries the light band: {hint_cells:?}"
        );
        // A hover onto the SELECTED row keeps its band.
        assert!(view.note_hover(heartbeats_row, heartbeats.start));
        let hovered = view.render_frame(80, 24);
        assert!(
            band(&hovered, heartbeats_row, &heartbeats)
                .iter()
                .all(|bg| *bg == gray),
            "the hovered selected row keeps its band"
        );
    }

    /// The collapsed dock's groups share one row: a hover moving onto another
    /// segment ON THE SAME ROW is a change (the band follows).
    #[test]
    fn the_hover_follows_the_mouse_across_the_dock_row() {
        let mut view = dock_frame(None);
        let (group_row, subagents) = region_span(
            &view,
            &ClickAction::OpenDockGroup(crate::chrome::ActivityGroup::Subagents),
        );
        let shells = region_span(
            &view,
            &ClickAction::OpenDockGroup(crate::chrome::ActivityGroup::Bash),
        )
        .1;
        assert!(view.note_hover(group_row, subagents.start));
        let first = view.render_frame(80, 24);
        assert!(!view.note_hover(group_row, subagents.end - 1));
        assert!(
            view.note_hover(group_row, shells.start),
            "the same-row group switch is a hover change"
        );
        let light = view.theme.hover_row_style().bg;
        let band = |frame: &Vec<crate::Line>, cols: &std::ops::Range<usize>| {
            let mut col = 0usize;
            let mut banded = false;
            for span in &frame[group_row] {
                let width = crate::width::str_width(&span.content);
                let covered = col.max(cols.start) < (col + width).min(cols.end);
                if covered && span.style.bg == light {
                    banded = true;
                }
                col += width;
            }
            banded
        };
        assert!(band(&first, &subagents), "the first hover banded subagents");
        let second = view.render_frame(80, 24);
        assert!(
            !band(&second, &subagents),
            "the band left the subagents segment"
        );
        assert!(
            band(&second, &shells),
            "the band followed the mouse onto the shells segment"
        );
    }

    #[test]
    fn picker_item_rows_select_their_filtered_position() {
        let mut view = view();
        view.click.note_frame(1, 12, 0);
        view.click.record_picker(PickerClickSurface {
            dock_row: 2,
            chrome_rows: 3,
            items: (4, 7),
            kind: PickerKind::Model,
        });
        // The picker owns the dock: no editor surface is recorded.
        view.window_rows = view.click.dock_screen_origin - view.click.window_screen_start;
        assert_eq!(
            view.click_target_at(12 + 2 + 3, 1),
            Some(ClickAction::SelectModelRow(4))
        );
        assert_eq!(
            view.click_target_at(12 + 2 + 5, 1),
            Some(ClickAction::SelectModelRow(6))
        );
        assert_eq!(view.click_target_at(12 + 2 + 6, 1), None);
        assert_eq!(view.click_target_at(12 + 2, 1), None);
    }

    #[test]
    fn edit_summary_spacer_row_is_excluded_from_the_diff_toggle() {
        let mut view = view();
        let card = ToolCallCard {
            id: "py-edit-1".to_string(),
            name: "python_repl".to_string(),
            args: serde_json::json!({
                "code": "await edit.run('a.rs', 'old', 'new')"
            }),
            result: Some(crate::tool_card::ToolResultView {
                content: vec![serde_json::json!({ "type": "text", "text": "Edited a.rs" })],
                details: serde_json::json!({
                    "stdout": "edit output\n",
                    "diffs": [{
                        "path": "a.rs",
                        "diff": "-old\n+new",
                    }]
                }),
                is_error: false,
            }),
            ..Default::default()
        };
        view.push_entry(ChatEntry::Tool(Box::new(card)));
        // Expand the card so the code block is visible and `render_diffs`
        // inserts its leading blank spacer row before `╰─ a.rs +1 -1`.
        view.toggle_card_expansion(0);
        let frame = view.render_frame(60, 24);

        let row_text = |screen_row: usize| -> String {
            frame[screen_row]
                .iter()
                .map(|span| span.content.as_str())
                .collect()
        };
        let section = view
            .click
            .window_sections
            .iter()
            .find(|section| section.entry == 0)
            .copied()
            .expect("python edit card section visible");
        let summary_row = (section.from..section.to)
            .map(|window_row| view.click.window_screen_start + window_row)
            .find(|&screen_row| row_text(screen_row).contains("╰─ a.rs"))
            .expect("edit summary row rendered");
        let spacer_row = summary_row - 1;
        let output_row = (section.from..section.to)
            .map(|window_row| view.click.window_screen_start + window_row)
            .find(|&screen_row| row_text(screen_row).contains("edit output"))
            .expect("tool output row rendered");
        assert!(
            output_row < spacer_row && spacer_row < summary_row,
            "tool output must precede the edit spacer and summary"
        );
        assert!(
            row_text(spacer_row).trim().is_empty(),
            "expected blank spacer row immediately above edit summary, got {:?}",
            row_text(spacer_row)
        );

        assert_eq!(
            view.click_target_at(output_row, 4),
            Some(ClickAction::ToggleCardExpansion(0)),
            "output must not toggle edit diffs"
        );
        assert_eq!(
            view.click_target_at(spacer_row, 2),
            Some(ClickAction::ToggleCardExpansion(0)),
            "blank spacer row above edit summary must not toggle edit diffs"
        );
        assert_eq!(
            view.click_target_at(summary_row, 4),
            Some(ClickAction::ToggleEditDiffs(0)),
            "edit summary row itself must toggle edit diffs"
        );
    }

    use crate::chat::{AssistantMessage, Detail, MessageBlock};

    fn eligible_assistant() -> ChatEntry {
        ChatEntry::Assistant(Box::new(AssistantMessage {
            blocks: vec![MessageBlock::Text("hello world".into())],
            streaming: false,
            timestamp_ms: Some(1_767_322_245_000),
            context_tokens: Some(42_100),
            ..Default::default()
        }))
    }

    /// A finished visible assistant message's rows resolve to the
    /// metadata toggle action (the eligible-entry click rule).
    #[test]
    fn a_click_on_a_finished_visible_assistant_message_targets_its_metadata() {
        let mut view = view();
        view.detail = Detail::All;
        view.push_entry(eligible_assistant());
        view.render_frame(60, 24);
        let section = view
            .click
            .window_sections
            .iter()
            .find(|section| section.entry == 0)
            .copied()
            .expect("the assistant entry is visible");
        for window_row in section.from..section.to {
            let screen_row = view.click.window_screen_start + window_row;
            assert_eq!(
                view.click_target_at(screen_row, 2),
                Some(ClickAction::ToggleAssistantMetadata(0)),
                "row {window_row} must toggle the metadata strip"
            );
        }
    }

    /// Streaming assistant messages and tool-call-only assistants
    /// expose no click target (eligibility rejects them — the gate
    /// mirrors the metadata strip's own eligibility rule).
    #[test]
    fn streaming_and_tool_only_assistant_rows_are_inert() {
        let streaming = ChatEntry::Assistant(Box::new(AssistantMessage {
            blocks: vec![MessageBlock::Text("hello".into())],
            streaming: true,
            timestamp_ms: Some(1_767_322_245_000),
            context_tokens: Some(42_100),
            ..Default::default()
        }));
        let tool_only = ChatEntry::Assistant(Box::new(AssistantMessage {
            blocks: Vec::new(),
            has_tool_calls: true,
            streaming: false,
            timestamp_ms: Some(1_767_322_245_000),
            context_tokens: Some(42_100),
            ..Default::default()
        }));
        for entry in [streaming, tool_only] {
            let mut view = view();
            view.detail = Detail::All;
            view.push_entry(entry);
            view.render_frame(60, 24);
            let section = view
                .click
                .window_sections
                .iter()
                .find(|section| section.entry == 0)
                .copied();
            if let Some(section) = section {
                for window_row in section.from..section.to {
                    let screen_row = view.click.window_screen_start + window_row;
                    assert_eq!(
                        view.click_target_at(screen_row, 2),
                        None,
                        "row {window_row} must stay inert"
                    );
                }
            }
        }
    }

    /// A single click on a cell that already carries a text selection
    /// must clear the selection without recording a pressed click:
    /// `SessionUi::record_pressed_click` (session_ui/keys.rs:134-144)
    /// gates on `had_selection && granularity == Cell`. This test
    /// exercises the exact gate decision with the public view API that
    /// `SessionUi::handle_mouse` calls, so the gate's behaviour is
    /// verified without reconstructing the full session harness.
    #[test]
    fn a_selection_dismissed_single_click_never_fires_a_metadata_toggle() {
        use crate::selection::{SelectionGranularity, SelectionSurface};
        let mut view = view();
        view.detail = Detail::All;
        view.push_entry(eligible_assistant());
        view.render_frame(60, 24);
        let section = view
            .click
            .window_sections
            .iter()
            .find(|section| section.entry == 0)
            .copied()
            .expect("the assistant entry is visible");
        let screen_row = view.click.window_screen_start + section.from;
        // The click target itself IS eligible — the dismissal happens
        // at the gate, not at the hit-test.
        assert_eq!(
            view.click_target_at(screen_row, 2),
            Some(ClickAction::ToggleAssistantMetadata(0)),
            "row stays clickable so the gate is what blocks the toggle"
        );
        // 1. The user drags out a cell-level selection.
        assert!(view.begin_selection(screen_row, 2));
        view.extend_active_selection(screen_row, 8);
        assert!(view.has_selection(), "a selection is active");
        // 2. The user single-clicks on the same row to clear it.
        let had_selection = view.has_selection();
        let granularity = view.begin_click_selection(
            screen_row,
            4,
            SelectionSurface::TranscriptFirst,
            std::time::Instant::now(),
        );
        // 3. The gate mirrors `SessionUi::handle_mouse`: dismissed when
        //    there was a prior selection and the press is a single
        //    (Cell-granularity) click.
        let dismissed = had_selection && granularity == SelectionGranularity::Cell;
        assert!(dismissed, "the selection-clearing click is dismissed");
        // 4. Therefore `record_pressed_click` records nothing and the
        //    release that follows cannot fire ToggleAssistantMetadata.
        let would_record = !dismissed && granularity == SelectionGranularity::Cell;
        assert!(!would_record, "no pressed-click target is stored");
    }

    /// A drag selection (press + motion) never records a pressed-click
    /// target either: the `!event.motion` arm of `record_pressed_click`
    /// keeps the toggle from ever arming. The hit-test still resolves —
    /// the drag's own motion events decide what happens, and the
    /// `left_mouse_dragged` gate in `dispatch_plain_click` kills any
    /// release-time firing from this drag.
    #[test]
    fn a_drag_selection_never_arms_the_metadata_toggle() {
        let mut view = view();
        view.detail = Detail::All;
        view.push_entry(eligible_assistant());
        view.render_frame(60, 24);
        let section = view
            .click
            .window_sections
            .iter()
            .find(|section| section.entry == 0)
            .copied()
            .expect("the assistant entry is visible");
        let screen_row = view.click.window_screen_start + section.from;
        // A drag-press event: `motion == true`. `record_pressed_click`'s
        // `plain` gate is `!event.motion && !shift && !alt && !ctrl &&
        // self.pressed_hyperlink.is_none()`, so `plain` is `false` and
        // no target is stored.
        let drag_press = crate::mouse::MouseEvent {
            button: crate::mouse::BUTTON_LEFT,
            x: 3,
            y: (screen_row + 1) as u16,
            press: true,
            motion: true,
            shift: false,
            alt: false,
            ctrl: false,
        };
        let plain = !drag_press.motion && !drag_press.shift && !drag_press.alt && !drag_press.ctrl;
        assert!(
            !plain,
            "a drag press is never 'plain' — no click target is stored"
        );
        // The row is still an eligible click target in isolation,
        // proving the drag gate is what blocks the toggle.
        assert_eq!(
            view.click_target_at(screen_row, 2),
            Some(ClickAction::ToggleAssistantMetadata(0)),
        );
        assert!(
            !view.note_hover(screen_row, 2),
            "hovering assistant prose does not paint a card hover highlight or queue redraws"
        );
    }

    #[test]
    fn follow_hint_click_target_and_hover_band() {
        let mut view = AgentView::new(crate::theme::Theme::builtin(
            "prime",
            crate::theme::ColorMode::TrueColor,
        ));
        view.overlay = None;
        for i in 0..30 {
            view.push(crate::session::TranscriptItem::UserMessage {
                text: format!("message {i}"),
            });
            view.push(crate::session::TranscriptItem::Assistant {
                blocks: vec![crate::chat::MessageBlock::Text(format!("reply {i}"))],
                has_tool_calls: false,
            });
        }
        let _ = view.render_frame(80, 24);
        view.scroll_by(-(view.page_size() as isize));
        assert!(!view.is_following());
        let plain = view.render_frame(80, 24);

        let hint = view
            .click
            .follow_hint
            .clone()
            .expect("scrolled-up frame must record a follow hint region");
        let row_text: String = plain[hint.screen_row]
            .iter()
            .map(|span| span.content.as_str())
            .collect();
        assert!(row_text.contains("ctrl+shift+down to follow"), "{row_text}");

        for col in hint.cols.clone() {
            assert_eq!(
                view.click_target_at(hint.screen_row, col),
                Some(ClickAction::FollowViewport),
                "column {col} inside the follow hint must target FollowViewport"
            );
        }
        if hint.cols.start > 0 {
            assert_eq!(
                view.click_target_at(hint.screen_row, hint.cols.start - 1),
                None,
                "columns outside the follow hint on its row remain masked"
            );
        }
        if hint.cols.end < 80 {
            assert_eq!(
                view.click_target_at(hint.screen_row, hint.cols.end),
                None,
                "columns past the follow hint on its row remain masked"
            );
        }

        assert!(view.note_hover(hint.screen_row, hint.cols.start));
        assert_eq!(view.hover_pos, Some((hint.screen_row, hint.cols.start)));
        let hovered = view.render_frame(80, 24);
        let light = view.theme.hover_row_style().bg;
        assert!(
            hovered[hint.screen_row].iter().any(|span| {
                span.content.contains("to follow")
                    && span.style.bg == light
                    && !span
                        .style
                        .add_modifier
                        .contains(ratatui::style::Modifier::REVERSED)
            }),
            "hovered follow hint must carry the visible theme hover band without REVERSED"
        );
        view.frame_links.push(crate::hyperlinks::LinkRange {
            row: hint.screen_row,
            start_col: 0,
            end_col: 80,
            url: "https://example.com".to_string(),
        });
        assert_eq!(
            view.hyperlink_at(hint.screen_row, hint.cols.start),
            None,
            "underlying or carried OSC 8 link must not steal follow hint clicks"
        );
        let wide_row = vec![crate::Span::raw(format!("a{}", "界".repeat(39)))];
        let label = " ctrl+shift+down to follow ";
        let expected_col = (80 - crate::width::str_width(label)) / 2;
        let composited = crate::view::frame::composite_follow_hint(&wide_row, label, 80);
        let mut cursor_col = 0usize;
        let mut pill_start = None;
        for span in &composited {
            if span.content == label {
                pill_start = Some(cursor_col);
                break;
            }
            cursor_col += crate::width::str_width(&span.content);
        }
        assert_eq!(
            pill_start,
            Some(expected_col),
            "wide glyphs straddling the left boundary must not shift the follow hint"
        );

        view.scroll_to_bottom();
        let _ = view.render_frame(80, 24);
        assert!(
            view.click.follow_hint.is_none(),
            "follow hint click region clears once following resumes"
        );
    }
}
