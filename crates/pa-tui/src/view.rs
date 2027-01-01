//! Interactive agent view: fullscreen chat frame — a pinned top bar, a
//! scrollable transcript window (splash, chat rows, loader), and a dock.
//! The session loop folds events into the view; this module owns row
//! geometry and scroll behavior only.

use crate::chat::{ChatEntry, CompactionState, Detail, WorkingState};
use crate::chrome::{conversation_detail_status, ChromeState};
use crate::editor::Editor;
use crate::session::TranscriptItem;
use crate::theme::Theme;
use crate::Line;

pub(crate) fn clamp_scroll(total: usize, visible: usize, scroll: usize) -> usize {
    scroll.min(total.saturating_sub(visible))
}

pub(crate) mod click;
pub(crate) mod editor_surface;
mod expansion;
mod flush;
mod frame;
mod geometry;
mod handoff;
mod layout;
pub(crate) mod lazy;
mod panels;
mod restyle;
mod rows;

use layout::EntryLayout;

/// Minimum transcript rows when the dock would crowd them out.
pub const FULLSCREEN_MIN_TRANSCRIPT_ROWS: usize = 3;

/// A `/share` gist upload in flight: the spinner rows that replace the
/// editor while `gh gist create` runs.
#[derive(Debug, Clone)]
pub struct ShareLoader {
    pub message: String,
}

impl ShareLoader {
    #[must_use]
    pub fn new() -> Self {
        ShareLoader {
            message: "Creating gist...".to_string(),
        }
    }
}

impl Default for ShareLoader {
    fn default() -> Self {
        Self::new()
    }
}

/// A panel that owns the frame (in place of the editor dock) while it is open.
pub(crate) enum Overlay {
    /// The onboarding splash: covers the whole pane while its own input loop drives it.
    Onboarding(crate::onboarding::OnboardingScreen),
    /// The `/model` picker.
    ModelPicker(crate::model_picker::ModelPicker),
    /// The `/effort` inline picker (TS `ThinkingSelectorComponent` seam).
    ChoicePicker(crate::choice_picker::ChoicePicker),
    /// The `/mcp` connections view.
    Mcp(crate::mcp_view::McpView),
    /// The machines page: every library machine, with the runs nested under it — the activity
    /// dock's factory group's destination.
    Library(crate::factory_view::LibraryView),
    /// A run page, over the machines page it was opened from: its close returns to that page (a
    /// rebind drops the page underneath).
    Factory {
        run: crate::factory_view::FactoryView,
        page: Option<Box<crate::factory_view::LibraryView>>,
    },
    /// The `/heartbeats` inline management view (TS `HeartbeatManagerComponent`).
    Heartbeats(crate::heartbeats_picker::HeartbeatsPicker),
    Goal(crate::goal_surface::GoalPanel),
    Bash(crate::bash_view::BashView),
    /// The read-only info panel (operator directive 2026-09-26: the `/context`-family displays
    /// dock instead of flooding the transcript).
    Info(crate::info_panel::InfoPanel),
    Tree(crate::tree_selector::TreeSelector),
    Fork(crate::user_message_selector::UserMessageSelector),
    /// A `/share` upload in flight.
    ShareLoader(ShareLoader),
    /// A yes/no question and the action its `Yes` runs.
    Confirm {
        panel: crate::confirm::ConfirmPanel,
        pending: crate::session_ui::PendingConfirm,
    },
    ProviderAuth(crate::provider_auth::ProviderAuthSelector),
    AuthPanel(crate::auth_panel::AuthPanel),
    /// The `/reload` progress box.
    Reload(String),
    Settings(crate::settings_menu::SettingsMenu),
}

pub struct AgentView {
    pub theme: Theme,
    /// The chat markdown fenced-code indent (`markdown.codeBlockIndent`;
    /// default two spaces).
    pub code_block_indent: String,
    /// `markdown.mermaid` (`off`/`final`/`streaming`): the chat markdown
    /// mermaid rendering mode the assistant text blocks render under. A
    /// live `/settings` change updates this and invalidates the layout
    /// cache (`LayoutOptions`).
    pub mermaid_mode: crate::markdown::MermaidMode,
    pub editor: Editor,
    pub chrome: ChromeState,
    /// Queued input parked behind the running turn (steering/follow-up
    /// lanes); renders as the dim strip above the prompt dock.
    pub queued: crate::queued::QueuedMessages,
    pub queue_selected: Option<crate::queued::QueueSelectionItem>,
    pub chat: Vec<ChatEntry>,
    /// In-flight bash cards held above the execution indicator while the
    /// agent streams; they flush into the transcript when the turn ends.
    pub pending_bash: Vec<crate::bash_card::BashExecutionCard>,
    pub detail: Detail,
    pub working: Option<WorkingState>,
    /// A compaction run in flight: replaces the working loader from
    /// `compaction_start` to `compaction_end`.
    pub compaction: Option<CompactionState>,
    /// Bumped on every `compaction_start`: a backgrounded abort outcome
    /// addresses the exact loader it was sent for.
    pub compaction_generation: u64,
    pub(crate) update_progress: crate::update_progress::UpdateProgress,
    /// Animation frame for spinners and the working icon.
    pub pulse_frame: usize,
    /// When the current working loader started (elapsed label).
    pub working_since: Option<std::time::Instant>,
    pub retry: Option<crate::chat::RetryState>,
    /// The one panel that owns the frame while open; `None` is the bare editor dock. One field holds
    /// it, so two panels can never be open at once, and keys, render, paste, mouse and cursor all
    /// dispatch on the same value.
    pub(crate) overlay: Option<Overlay>,
    pub side_pane: Option<crate::side_question::SideQuestionPane>,
    /// The transcript search session: while set, the search input dock
    /// replaces the editor and highlights matches in the transcript window.
    pub transcript_search: Option<crate::transcript_search::TranscriptSearch>,
    /// The `terminal.showImages` setting (default true): image blocks
    /// render metadata rows when set, `[Image: ...]` placeholders otherwise.
    pub show_images: bool,
    /// The `showHardwareCursor` setting (TS default false): frame paints
    /// never drag a visible cursor across the pane.
    pub show_hardware_cursor: bool,
    /// The brand splash never renders while set (operator ruling 2026-09-26, zero layout
    /// shift): an opening non-empty transcript suppresses it.
    pub splash_suppressed: bool,
    /// An older history page is on its way: a marker row stands above the first entry.
    pub(crate) older_history_loading: bool,
    pub(crate) scroll_top: usize,
    following: bool,
    /// The transcript-tail offset of the last composed frame: scroll
    /// deltas page from here, not from zero.
    pub(crate) last_max_scroll: usize,
    /// Rows of the terminal the editor should lay out against.
    terminal_rows: u16,
    /// Cursor cell within the last dock render: (dock row, column).
    dock_cursor: Option<(usize, usize)>,
    pub(crate) window_rows: usize,
    /// Whether the last frame's window reached the tail (operator
    /// directive 2026-09-26): the follow hint shows only then.
    pub(crate) window_shows_tail: bool,
    /// A detail change `resolve_sparse_geometry` consumed before its
    /// first composition: the next build re-derives the follow state.
    pub(crate) detail_transition: bool,
    /// The hovered screen cell, while its row is a clickable card row
    /// (operator directive 2026-09-26); revalidated every frame.
    pub(crate) hover_pos: Option<(usize, usize)>,
    /// Rendered rows per chat entry and detail mode: a frame re-renders only entries invalidated
    /// since the last frame, so a transcript-scale frame pays full layout once per entry/detail.
    entry_layout: Vec<[Option<EntryLayout>; 3]>,
    entry_heights: Vec<[Option<(bool, usize)>; 3]>,
    sparse_window: Option<lazy::SparseWindow>,
    sparse_enabled: bool,
    /// The height of the entry an in-place mutation is about to change:
    /// consumed by `mark_entry_stale` for the sparse tail bookkeeping.
    sparse_mutation: Option<(usize, Option<usize>, Option<bool>)>,
    sparse_entries: std::collections::BTreeSet<usize>,
    /// The cross-view layout handoff (see `view::handoff`): consumed by
    /// the first layout preparation, dropped by every chat mutation.
    pending_handoff: Option<handoff::LayoutHandoff>,
    /// How many first-draw windows this view served from an adopted
    /// layout handoff: the verifiers assert the reuse happened.
    pub(crate) handoff_seeds: u32,
    /// Entries whose card a click flipped away from the level's
    /// tool-output expansion (see `view/expansion.rs`).
    toggled_cards: std::collections::BTreeSet<usize>,
    /// Entries whose edit diff rows a click flipped away from the level's edit-diff expansion.
    toggled_diffs: std::collections::BTreeSet<usize>,
    /// Finished visible assistant entries whose metadata line a click
    /// flipped away from the level default (shown only at `Detail::All`).
    toggled_assistant_meta: std::collections::BTreeSet<usize>,
    /// Per-assistant-entry markdown block caches: a streaming message re-renders every frame, so
    /// settled blocks replay from the cache. `RefCell` because the layout pass borrows immutably.
    md_caches:
        std::cell::RefCell<std::collections::HashMap<usize, crate::markdown::MarkdownBlockCache>>,
    /// The width the cached rows were laid out for.
    pub(crate) layout_width: usize,
    /// Rendering options that affect cached entry rows.
    layout_options: Option<layout::LayoutOptions>,
    /// Row texts of the inline frame at the last main-screen flush: the
    /// next flush diffs against this, so exits never duplicate scrollback.
    flushed_frame: Vec<String>,
    pub(crate) frame_rows: usize,
    /// The last composed frame's clickable link ranges: the click
    /// dispatch resolves a screen cell to its URL through these.
    pub(crate) frame_links: Vec<crate::hyperlinks::LinkRange>,
    /// In-app mouse text selection state: anchor/head points, the mode,
    /// and the frame snapshot.
    pub(crate) selection: crate::selection::SelectionState,
    /// The selection restyle cache: re-styles only the rows the selection
    /// change touched.
    pub(crate) selection_restyle: restyle::SelectionRestyle,
    /// The last composed frame's clickable geometry (view/click.rs):
    /// recorded during the frame composition; cleared by the inline compose.
    pub(crate) click: click::ClickSurface,
    /// The ephemeral action toasts (the top-right auto-dismiss overlay;
    /// a sanctioned divergence from TS — see `toast`).
    pub toasts: crate::toast::Toasts,
}

/// Clip the editor selection to one rendered chunk (the chunk of `source_line` starting at
/// `source_start`): `None` when the selection does not touch this chunk.
fn chunk_selection(
    selection: Option<((usize, usize), (usize, usize))>,
    source_line: usize,
    source_start: usize,
    text: &str,
) -> Option<(usize, usize)> {
    let ((start_line, start_col), (end_line, end_col)) = selection?;
    if source_line < start_line || source_line > end_line {
        return None;
    }
    let chunk_chars = text.chars().count();
    let lo = if source_line == start_line {
        start_col.saturating_sub(source_start)
    } else {
        0
    };
    let hi = if source_line == end_line {
        end_col.saturating_sub(source_start)
    } else {
        chunk_chars
    };
    let hi = hi.min(chunk_chars);
    let lo = lo.min(chunk_chars);
    (lo < hi).then_some((lo, hi))
}

impl AgentView {
    pub(crate) fn transition_update_progress(
        &mut self,
        event: crate::update_progress::UpdateProgressEvent,
    ) -> anyhow::Result<crate::update_progress::UpdateProgressTransition> {
        let transition = self.update_progress.clone().transition(event)?;
        self.update_progress = transition.next.clone();
        Ok(transition)
    }

    /// Agent messages, tool calls, bash executions, and shell completions
    /// render flush against each other.
    pub(super) fn is_compact_neighbor(entry: &ChatEntry) -> bool {
        entry.is_envelope_row() || matches!(entry, ChatEntry::BashExecution(_))
    }

    /// TS `precededByToolActivity`: the nearest entry before `index` that renders rows is
    /// a compact neighbor.
    pub(super) fn preceded_by_tool_activity(&self, index: usize) -> bool {
        self.chat[..index]
            .iter()
            .rev()
            .find(|entry| !self.renders_nothing(entry))
            .is_some_and(Self::is_compact_neighbor)
    }

    /// The entry paints at the transcript's top: no entry before it renders rows.
    pub(super) fn paints_first(&self, index: usize) -> bool {
        self.chat[..index]
            .iter()
            .rev()
            .find(|entry| !self.renders_nothing(entry))
            .is_none()
    }

    /// An entry with no rows at the current detail level (a bare `rlm.end_turn()` cell, or
    /// mail hidden in Collapsed mode): the spacing rules look through it as if it were absent.
    pub(super) fn renders_nothing(&self, entry: &ChatEntry) -> bool {
        match entry {
            ChatEntry::Tool(card) => crate::tool_card::renders_nothing(card),
            ChatEntry::AgentMessage(row) => row.expanded_only && !self.detail.show_thinking(),
            ChatEntry::InboxNotice(_) => !self.detail.show_thinking(),
            _ => false,
        }
    }

    /// The bash card's mount rule (TS `suppressLeadingSpace`): no leading spacer when the
    /// nearest visible entry above is an agent message.
    pub(super) fn bash_suppresses_leading_space(&self, index: usize) -> bool {
        self.chat[..index]
            .iter()
            .rev()
            .find(|entry| !self.renders_nothing(entry))
            .is_some_and(|entry| matches!(entry, ChatEntry::AgentMessage(_)))
    }

    /// One paste routed by the open overlay: the overlay's own input takes it, the input-less
    /// overlays consume it, and the bare dock's editor takes it when nothing is open.
    /// Returns whether an overlay took or consumed the paste.
    pub fn route_paste(&mut self, text: &str) -> bool {
        match self.overlay.as_mut() {
            None => false,
            Some(Overlay::ModelPicker(picker)) => {
                picker.paste(text);
                true
            }
            Some(Overlay::ChoicePicker(picker)) => {
                picker.paste(text);
                true
            }
            Some(Overlay::Mcp(mcp)) => {
                mcp.paste(text);
                true
            }
            Some(Overlay::Tree(selector)) => {
                selector.paste(text);
                true
            }
            Some(Overlay::ProviderAuth(auth)) => {
                auth.paste(text);
                true
            }
            Some(Overlay::Settings(menu)) => {
                menu.paste(text);
                true
            }
            // The auth panel's mounted input takes it: never the hidden editor, where a later
            // Enter could submit the secret as a prompt.
            Some(Overlay::AuthPanel(panel)) => {
                panel.handle_paste(text);
                true
            }
            // The input-less frame owners never leave a paste to the editor behind.
            Some(
                Overlay::Onboarding(_)
                | Overlay::Library(_)
                | Overlay::Factory { .. }
                | Overlay::Heartbeats(_)
                | Overlay::Bash(_)
                | Overlay::Goal(_)
                | Overlay::Info(_)
                | Overlay::Fork(_)
                | Overlay::Confirm { .. }
                | Overlay::ShareLoader(_)
                | Overlay::Reload(_),
            ) => true,
        }
    }

    /// The open run page, over the machines page or alone.
    pub(crate) fn run_page(&self) -> Option<&crate::factory_view::FactoryView> {
        match &self.overlay {
            Some(Overlay::Factory { run, .. }) => Some(run),
            _ => None,
        }
    }

    pub(crate) fn run_page_mut(&mut self) -> Option<&mut crate::factory_view::FactoryView> {
        match &mut self.overlay {
            Some(Overlay::Factory { run, .. }) => Some(run),
            _ => None,
        }
    }

    /// The machines page: open, or under the run page opened from it (its folds keep landing
    /// there, so the close returns to current rows).
    pub(crate) fn machines_page(&self) -> Option<&crate::factory_view::LibraryView> {
        match &self.overlay {
            Some(Overlay::Library(page)) => Some(page),
            Some(Overlay::Factory {
                page: Some(page), ..
            }) => Some(page),
            _ => None,
        }
    }

    pub(crate) fn machines_page_mut(&mut self) -> Option<&mut crate::factory_view::LibraryView> {
        match &mut self.overlay {
            Some(Overlay::Library(page)) => Some(page),
            Some(Overlay::Factory {
                page: Some(page), ..
            }) => Some(page),
            _ => None,
        }
    }

    /// Close the open overlay when `is_kind` names it: an async settle (an upload, a reload, a
    /// login flow, a rebind) closes only its own panel, never one the user opened since.
    pub(crate) fn close_overlay_if(&mut self, is_kind: impl FnOnce(&Overlay) -> bool) {
        if self.overlay.as_ref().is_some_and(is_kind) {
            self.overlay = None;
        }
    }

    #[must_use]
    pub fn new(theme: Theme) -> Self {
        Self {
            theme,
            code_block_indent: "  ".to_string(),
            mermaid_mode: crate::markdown::MermaidMode::default(),
            editor: Editor::new(),
            chrome: ChromeState::default(),
            queued: crate::queued::QueuedMessages::default(),
            queue_selected: None,
            chat: Vec::new(),
            pending_bash: Vec::new(),
            // A chat starts at the collapsed conversation-detail level
            // (operator directive 2026-09-28): only thinking is hidden.
            detail: Detail::Overview,
            working: None,
            compaction: None,
            compaction_generation: 0,
            update_progress: crate::update_progress::UpdateProgress::Idle,
            pulse_frame: 0,
            working_since: None,
            retry: None,
            overlay: None,
            side_pane: None,
            transcript_search: None,
            show_images: true,
            show_hardware_cursor: false,
            splash_suppressed: false,
            older_history_loading: false,
            scroll_top: 0,
            following: true,
            last_max_scroll: 0,
            terminal_rows: 24,
            dock_cursor: None,
            window_rows: 0,
            window_shows_tail: false,
            detail_transition: false,
            hover_pos: None,
            toasts: crate::toast::Toasts::default(),
            entry_layout: Vec::new(),
            entry_heights: Vec::new(),
            sparse_window: None,
            sparse_enabled: true,
            sparse_entries: std::collections::BTreeSet::new(),
            toggled_cards: std::collections::BTreeSet::new(),
            toggled_diffs: std::collections::BTreeSet::new(),
            toggled_assistant_meta: std::collections::BTreeSet::new(),
            md_caches: std::cell::RefCell::new(std::collections::HashMap::new()),
            layout_width: 0,
            layout_options: None,
            flushed_frame: Vec::new(),
            frame_rows: 0,
            frame_links: Vec::new(),
            selection: crate::selection::SelectionState::default(),
            selection_restyle: restyle::SelectionRestyle::default(),
            sparse_mutation: None,
            pending_handoff: None,
            handoff_seeds: 0,
            click: click::ClickSurface::default(),
        }
    }

    pub fn terminal_rows(&self) -> u16 {
        self.terminal_rows
    }

    pub fn set_terminal_rows(&mut self, rows: u16) {
        self.terminal_rows = rows;
    }

    /// Append one chat component (no cached layout yet). A paused window
    /// folds the append into its tail bookkeeping, never a geometry resolve.
    pub fn push_entry(&mut self, entry: ChatEntry) {
        self.pending_handoff = None;
        self.chat.push(entry);
        self.entry_layout.push([None, None, None]);
        self.sparse_note_append();
    }

    pub fn chat_len(&self) -> usize {
        self.chat.len()
    }

    /// Pop the LAST chat entry with its cached layout (SANCTIONED
    /// DIVERGENCE from TS, operator ruling 2026-09-23: the retry collapse
    /// drops the superseded failed attempt's error row).
    pub fn pop_chat_entry(&mut self) -> Option<ChatEntry> {
        self.pending_handoff = None;
        let index = self.chat.len().checked_sub(1)?;
        if self.sparse_window_is_tail_anchored() && self.layout_width > 0 {
            let rows = self.count_entry_rows(index, self.layout_width);
            self.sparse_tail_delta(-(rows as isize), index);
        }
        self.md_caches.borrow_mut().remove(&index);
        self.sparse_entries.remove(&index);
        self.toggled_cards.remove(&index);
        self.toggled_diffs.remove(&index);
        self.toggled_assistant_meta.remove(&index);
        self.entry_heights.pop();
        self.entry_layout.pop();
        self.chat.pop()
    }

    /// Replace the text and tone of the status entry at `index` in place;
    /// `false` when the entry is not a status row.
    pub fn update_status_row(
        &mut self,
        index: usize,
        text: &str,
        kind: crate::chat::StatusKind,
    ) -> bool {
        self.prepare_entry_mutation(index);
        let Some(ChatEntry::Status {
            text: slot,
            kind: kind_slot,
        }) = self.chat.get_mut(index)
        else {
            return false;
        };
        *slot = text.to_string();
        *kind_slot = kind;
        self.mark_entry_stale(index);
        true
    }

    /// Append a replay transcript item (mapped onto chat components). A
    /// tool result completes the pending tool card with the same id.
    pub fn push(&mut self, item: TranscriptItem) {
        if let TranscriptItem::ToolResult {
            tool_call_id,
            tool_name,
            text,
            content,
            details,
            is_error,
        } = &item
        {
            let pending = self.chat.iter().rposition(|entry| {
                matches!(entry, ChatEntry::Tool(card) if card.id == *tool_call_id && card.result.is_none())
            });
            if let Some(index) = pending {
                // The result settles IN PLACE: the card's rows can grow
                // when it lands, so the sparse fold must be prepared first.
                self.prepare_entry_mutation(index);
                if let Some(ChatEntry::Tool(card)) = self.chat.get_mut(index) {
                    card.started = true;
                    // Replayed cards never saw the live execution: the
                    // timing collapses to the rebuild instant.
                    let now = std::time::Instant::now();
                    card.started_at = Some(now);
                    card.ended_at = Some(now);
                    card.result = Some(crate::chat::ToolResultView {
                        content: if content.is_empty() {
                            vec![serde_json::json!({ "type": "text", "text": text })]
                        } else {
                            content.clone()
                        },
                        details: details.clone(),
                        is_error: *is_error,
                    });
                    card.result_partial = false;
                }
                self.mark_entry_stale(index);
                return;
            }
            let view = crate::chat::ToolResultView {
                content: if content.is_empty() {
                    vec![serde_json::json!({ "type": "text", "text": text })]
                } else {
                    content.clone()
                },
                details: details.clone(),
                is_error: *is_error,
            };
            self.push_entry(ChatEntry::Tool(Box::new(crate::chat::ToolCallCard {
                id: tool_call_id.clone(),
                name: tool_name.clone(),
                args: serde_json::Value::Null,
                started: true,
                result: Some(view),
                ..Default::default()
            })));
            return;
        }
        self.push_entry(item_to_entry(item));
    }

    pub fn prepend_entries(&mut self, entries: Vec<ChatEntry>) {
        let count = entries.len();
        if count == 0 {
            return;
        }
        self.pending_handoff = None;
        let seam_before = if self.layout_width > 0 && !self.chat.is_empty() {
            self.count_entry_rows(0, self.layout_width)
        } else {
            0
        };
        self.reanchor_paused_window_for_prepend();
        let cursor_spacing_before = self.prepend_cursor_spacing(0);
        self.splice_chat(0..0, entries);
        self.note_prepended_entries(count, seam_before, cursor_spacing_before);
    }

    /// Replace `range`, which lies below the viewport, with `entries`: a paused
    /// viewport keeps its rows.
    pub fn replace_entries(&mut self, range: std::ops::Range<usize>, entries: Vec<ChatEntry>) {
        self.pending_handoff = None;
        let width = self.layout_width;
        // The entry after the range re-measures too: its spacing follows its neighbor.
        let follower = usize::from(range.end < self.chat.len());
        let rows = |view: &Self, from: usize, to: usize| -> usize {
            (from..to)
                .map(|index| view.count_entry_rows(index, width))
                .sum()
        };
        let before = if width > 0 {
            rows(self, range.start, range.end + follower)
        } else {
            0
        };
        let start = range.start;
        let inserted = entries.len();
        self.splice_chat(range, entries);
        if width > 0 {
            let after = rows(self, start, start + inserted + follower);
            self.sparse_tail_delta(after as isize - before as isize, start);
        }
    }

    /// Drop the first `count` entries, which lie above the viewport: the window
    /// re-anchors to the tail, which they do not touch.
    pub fn drop_leading_entries(&mut self, count: usize) {
        if count == 0 {
            return;
        }
        self.pending_handoff = None;
        self.reanchor_paused_window_for_prepend();
        let cursor_spacing_before = self.prepend_cursor_spacing(0);
        self.splice_chat(0..count, Vec::new());
        self.note_dropped_entries(count, cursor_spacing_before);
    }

    /// Splice the chat and every per-entry cache keyed by its index.
    fn splice_chat(&mut self, range: std::ops::Range<usize>, entries: Vec<ChatEntry>) {
        let inserted = entries.len();
        let removed = range.len();
        let shift = |index: usize| -> Option<usize> {
            if index < range.start {
                Some(index)
            } else if index < range.end {
                None
            } else {
                Some(index - removed + inserted)
            }
        };
        if let Some((index, rows, spacing)) = self.sparse_mutation {
            self.sparse_mutation = shift(index).map(|index| (index, rows, spacing));
        }
        {
            let mut caches = self.md_caches.borrow_mut();
            let shifted: std::collections::HashMap<usize, crate::markdown::MarkdownBlockCache> =
                caches
                    .drain()
                    .filter_map(|(index, cache)| Some((shift(index)?, cache)))
                    .collect();
            *caches = shifted;
        }
        self.sparse_entries = self
            .sparse_entries
            .iter()
            .filter_map(|i| shift(*i))
            .collect();
        self.toggled_cards = self
            .toggled_cards
            .iter()
            .filter_map(|i| shift(*i))
            .collect();
        self.toggled_diffs = self
            .toggled_diffs
            .iter()
            .filter_map(|i| shift(*i))
            .collect();
        self.toggled_assistant_meta = self
            .toggled_assistant_meta
            .iter()
            .filter_map(|i| shift(*i))
            .collect();
        self.entry_layout.splice(
            range.clone(),
            std::iter::repeat_n([None, None, None], inserted),
        );
        self.entry_heights.splice(
            range.clone(),
            std::iter::repeat_n([None, None, None], inserted),
        );
        self.chat.splice(range, entries);
    }

    /// The first and last chat entries the last frame showed.
    pub(crate) fn visible_entries(&self) -> Option<(usize, usize)> {
        let entries = self
            .click
            .window_sections
            .iter()
            .map(|section| section.entry);
        Some((entries.clone().min()?, entries.max()?))
    }

    /// Drop the whole transcript and its cached layout (a fresh snapshot
    /// rebuild re-renders every row).
    pub fn clear_chat(&mut self) {
        self.pending_handoff = None;
        self.sparse_enabled = true;
        self.sparse_entries.clear();
        self.toggled_cards.clear();
        self.toggled_diffs.clear();
        self.toggled_assistant_meta.clear();
        self.sparse_window = None;
        self.chat.clear();
        self.entry_layout.clear();
        self.entry_heights.clear();
        self.md_caches.borrow_mut().clear();
        self.pending_bash.clear();
        self.older_history_loading = false;
    }

    /// Prepare an in-place mutation of one entry: capture its current
    /// height for `mark_entry_stale`'s tail bookkeeping fold.
    pub fn prepare_entry_mutation(&mut self, index: usize) {
        self.pending_handoff = None;
        if self.layout_width > 0 {
            let rows = self
                .sparse_window_is_tail_anchored()
                .then(|| self.count_entry_rows(index, self.layout_width));
            let cursor_spacing = self.prepend_cursor_spacing(0);
            if rows.is_some() || cursor_spacing.is_some() {
                self.sparse_mutation = Some((index, rows, cursor_spacing));
            }
        }
    }

    /// Mark one chat entry's cached rows stale: the next frame lays it out again. A mutated
    /// entry changes every LATER spacing-driven row, so those go stale too.
    pub fn mark_entry_stale(&mut self, index: usize) {
        self.pending_handoff = None;
        if let Some((pending, before, cursor_spacing)) = self.sparse_mutation.take() {
            if pending == index && self.layout_width > 0 {
                if let Some(before) = before {
                    let after = self.count_entry_rows(index, self.layout_width);
                    self.sparse_tail_delta(after as isize - before as isize, index);
                }
                self.adjust_cursor_for_spacing(cursor_spacing);
            }
        }
        if let Some(slot) = self.entry_layout.get_mut(index) {
            *slot = [None, None, None];
        }
        if let Some(slot) = self.entry_heights.get_mut(index) {
            *slot = [None, None, None];
        }
        for (offset, entry) in self.chat.iter().enumerate().skip(index + 1) {
            if entry.is_envelope_row() || matches!(entry, ChatEntry::BashExecution(_)) {
                if let Some(slot) = self.entry_layout.get_mut(offset) {
                    *slot = [None, None, None];
                }
                if let Some(slot) = self.entry_heights.get_mut(offset) {
                    *slot = [None, None, None];
                }
            }
        }
    }

    /// The conversation-detail label for the prompt-context row.
    fn detail_label(&self) -> String {
        let key = self.editor.keybindings().display_or("app.tools.expand", "");
        conversation_detail_status(
            self.detail.tool_output_expanded(),
            self.detail.show_thinking(),
            &key,
        )
    }

    /// Scroll the transcript window: scrolling up pauses following and
    /// reaching the bottom resumes it.
    pub fn scroll_by(&mut self, delta: isize) {
        if let Some(window) = &mut self.sparse_window {
            window.scroll_by(delta);
            self.following = window.at_tail();
            return;
        }
        let base = if self.following {
            self.last_max_scroll
        } else {
            self.scroll_top
        };
        self.scroll_top = (base as isize + delta).max(0) as usize;
        self.following = self.scroll_top >= self.last_max_scroll;
        if self.following {
            self.scroll_top = self.last_max_scroll;
        }
    }

    /// Jump to the transcript start; an empty transcript keeps following.
    pub fn scroll_to_top(&mut self) {
        if self.has_selection() {
            self.resolve_sparse_geometry();
        }
        self.sparse_window = Some(lazy::SparseWindow::top(self.detail, self.layout_width));
        self.scroll_top = 0;
        self.following = self.chat.is_empty();
    }

    pub fn scroll_to_bottom(&mut self) {
        if self.has_selection() {
            self.resolve_sparse_geometry();
        }
        self.sparse_window = None;
        self.scroll_top = self.last_max_scroll;
        self.following = true;
    }

    pub fn follow(&mut self) {
        self.sparse_window = None;
        self.following = true;
    }

    /// One page of the transcript window: the window minus one row, at
    /// least one.
    pub fn page_size(&self) -> usize {
        self.window_rows.saturating_sub(1).max(1)
    }

    pub fn is_following(&self) -> bool {
        self.following
    }

    pub fn scroll_info(&mut self) -> ScrollInfo {
        self.resolve_sparse_geometry();
        ScrollInfo {
            following: self.following,
            lines_above: self.scroll_top,
            lines_below: self.last_max_scroll.saturating_sub(self.scroll_top),
        }
    }

    /// Render the scrollable transcript: splash rows, chat rows, and the
    /// working loader (the full compose; fullscreen composes only its window).
    pub fn render_transcript(&mut self, width: usize) -> Vec<Line> {
        let layout = self.layout_pass(width);
        self.transcript_window(&layout, 0, usize::MAX)
    }

    /// Open transcript search, capturing current scroll position.
    pub fn open_transcript_search(&mut self) {
        let lines = self.render_transcript(self.layout_width.max(80));
        let mut search = crate::transcript_search::TranscriptSearch::new(self.scroll_top);
        search.recompute_matches(&lines, self.scroll_top);
        self.transcript_search = Some(search);
        self.jump_to_current_match();
    }

    /// Close transcript search, optionally restoring the initial scroll position.
    pub fn close_transcript_search(&mut self, restore: bool) {
        if restore {
            if let Some(search) = &self.transcript_search {
                self.scroll_top = search.initial_scroll_top;
            }
        }
        self.transcript_search = None;
    }

    /// Advance to the next match.
    pub fn transcript_search_next(&mut self) {
        if let Some(search) = self.transcript_search.as_mut() {
            search.next_match();
        }
        self.jump_to_current_match();
    }

    /// Move to the previous match.
    pub fn transcript_search_prev(&mut self) {
        if let Some(search) = self.transcript_search.as_mut() {
            search.prev_match();
        }
        self.jump_to_current_match();
    }

    /// Recompute matches after query edit.
    pub fn update_transcript_search(&mut self) {
        let lines = self.render_transcript(self.layout_width.max(80));
        if let Some(search) = self.transcript_search.as_mut() {
            search.recompute_matches(&lines, self.scroll_top);
        }
        self.jump_to_current_match();
    }

    /// Jump viewport to current match.
    pub fn jump_to_current_match(&mut self) {
        let Some(search) = &self.transcript_search else {
            return;
        };
        let Some(curr_idx) = search.current_match else {
            return;
        };
        let Some(loc) = search.matches.get(curr_idx) else {
            return;
        };
        let window_height = self.page_size();
        let target = loc.line_index.saturating_sub(window_height / 3);
        self.scroll_top = target.min(self.last_max_scroll);
        self.following = false;
    }

    /// Highlight active and inactive search matches on visible rows.
    pub(crate) fn apply_search_highlights(&self, rows: &mut [Line], start: usize) {
        let Some(search) = &self.transcript_search else {
            return;
        };
        if search.matches.is_empty() {
            return;
        }
        let current_match_idx = search.current_match;
        for (offset, line) in rows.iter_mut().enumerate() {
            let abs_line = start + offset;
            let mut matches_on_line: Vec<(usize, &crate::transcript_search::MatchLocation)> =
                search
                    .matches
                    .iter()
                    .enumerate()
                    .filter(|(_, m)| m.line_index == abs_line)
                    .collect();
            if matches_on_line.is_empty() {
                continue;
            }
            matches_on_line.reverse();
            for (idx, m) in matches_on_line {
                let is_current = current_match_idx == Some(idx);
                *line = crate::transcript_search::highlight_search_match(
                    line,
                    m.col_start,
                    m.col_end,
                    is_current,
                );
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScrollInfo {
    pub following: bool,
    pub lines_above: usize,
    pub lines_below: usize,
}

fn item_to_entry(item: TranscriptItem) -> ChatEntry {
    match item {
        TranscriptItem::UserMessage { text } => ChatEntry::User { text },
        TranscriptItem::SystemNote { text } => ChatEntry::Status {
            text,
            kind: crate::chat::StatusKind::Info,
        },
        TranscriptItem::Assistant {
            blocks,
            has_tool_calls,
        } => ChatEntry::Assistant(Box::new(crate::chat::AssistantMessage {
            blocks,
            has_tool_calls,
            streaming: false,
            error: None,
            aborted: false,
            ..Default::default()
        })),
        TranscriptItem::ToolCall {
            id,
            name,
            arguments,
        } => ChatEntry::Tool(Box::new(crate::chat::ToolCallCard {
            id,
            name,
            args: serde_json::from_str(&arguments).unwrap_or(serde_json::Value::Null),
            started: false,
            ..Default::default()
        })),
        // A replayed tool result normally folds onto its pending card through `AgentView::push`;
        // this arm keeps a standalone card when unmatched.
        TranscriptItem::ToolResult {
            tool_call_id,
            tool_name,
            text,
            content,
            details,
            is_error,
        } => ChatEntry::Tool(Box::new(crate::chat::ToolCallCard {
            id: tool_call_id,
            name: tool_name,
            args: serde_json::Value::Null,
            started: true,
            result: Some(crate::chat::ToolResultView {
                content: if content.is_empty() {
                    vec![serde_json::json!({ "type": "text", "text": text })]
                } else {
                    content
                },
                details,
                is_error,
            }),
            ..Default::default()
        })),
        TranscriptItem::BashExecution {
            command,
            output,
            exit_code,
            cancelled,
            truncated,
            full_output_path,
            excluded,
        } => {
            // The same component the live events render, completed over
            // the recorded output.
            let mut card = crate::bash_card::BashExecutionCard::settled(&command, excluded);
            card.append_output(&output);
            card.set_complete(exit_code, cancelled, truncated, full_output_path);
            ChatEntry::BashExecution(Box::new(card))
        }
        TranscriptItem::ModelChange { model_id, .. } => ChatEntry::Status {
            text: format!("\u{2699} {model_id}"),
            kind: crate::chat::StatusKind::Info,
        },
        TranscriptItem::CustomRow { entry } => entry,
    }
}

#[cfg(test)]
mod prepend_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod chunk_selection_tests {
    use super::chunk_selection;

    /// A fully-covered line highlights to the chunk's own end (the
    /// chunk-local length), not `chunk length - source start`.
    #[test]
    fn wrapped_chunks_on_fully_covered_lines_highlight_to_their_end() {
        let sel = Some(((0, 10), (2, 5)));
        let range = chunk_selection(sel, 1, 20, "wrapped text");
        assert_eq!(range, Some((0, 12)), "the whole chunk highlights");
        let range = chunk_selection(sel, 2, 0, "abcde");
        assert_eq!(range, Some((0, 5)));
        let range = chunk_selection(sel, 2, 6, "fgh");
        assert_eq!(range, None);
        let range = chunk_selection(sel, 0, 0, "01234567890123456789");
        assert_eq!(range, Some((10, 20)));
        let range = chunk_selection(sel, 0, 10, "0123456789");
        assert_eq!(
            range,
            Some((0, 10)),
            "the selection starts at this chunk's start"
        );
        let range = chunk_selection(sel, 0, 5, "01234");
        assert_eq!(range, None, "the selection starts after this chunk ends");
    }
}

#[cfg(test)]
mod clamp_scroll_tests {
    use super::clamp_scroll;

    #[test]
    fn clamps_unsigned_scroll_without_raising_zero_visible_rows() {
        assert_eq!(clamp_scroll(100, 10, 90), 90);
        assert_eq!(clamp_scroll(100, 10, 99), 90);
        assert_eq!(clamp_scroll(4, 10, 3), 0);
        assert_eq!(clamp_scroll(100, 0, 120), 100);
        assert_eq!(clamp_scroll(0, 0, 120), 0);
    }
}
