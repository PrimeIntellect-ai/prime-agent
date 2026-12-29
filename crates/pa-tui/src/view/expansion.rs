//! Per-card expansion (the TS components' private `expanded`):
//! `toggled_cards` holds the indices whose card a click flipped away
//! from the conversation level (XOR), and `toggled_diffs` the python
//! cards whose edit diff rows a click flipped, so new entries,
//! rebuilds, and the Ctrl+O reset need no code.

use super::AgentView;
use crate::chat::Detail;

impl AgentView {
    /// The detail one entry's card renders at: the conversation level,
    /// flipped for the entries a click toggled away from it. Exact for
    /// both sides: the never-toggled entries get `self.detail` (a click
    /// can only toggle the kinds `transcript_click_target` matches),
    /// and the card renderers read this `Detail` only through
    /// `tool_output_expanded()`. The level's other readers never see the
    /// flip: thinking blocks belong to rows no click can toggle, and the
    /// ipython card's edit diffs follow [`Self::entry_edit_diffs`].
    #[must_use]
    pub(super) fn entry_detail(&self, index: usize) -> Detail {
        if self.toggled_cards.contains(&index) {
            if self.detail.tool_output_expanded() {
                Detail::Overview
            } else {
                Detail::All
            }
        } else {
            self.detail
        }
    }

    /// Toggle the clicked card's own expansion. The row change folds into
    /// the tail bookkeeping, so a paused window keeps its absolute row
    /// while the card grows or shrinks.
    pub(crate) fn toggle_card_expansion(&mut self, index: usize) {
        self.resize_toggled(index, index..index + 1, |view| {
            if !view.toggled_cards.remove(&index) {
                view.toggled_cards.insert(index);
            }
        });
    }

    /// Whether one entry's edit diff rows show: the level's edit-diff expansion, flipped for
    /// the python cards whose diff summary a click toggled.
    #[must_use]
    pub(super) fn entry_edit_diffs(&self, index: usize) -> bool {
        self.detail.edit_diffs_expanded() != self.toggled_diffs.contains(&index)
    }

    /// Toggle the clicked python card's edit diff rows, leaving its code and output as they are.
    pub(crate) fn toggle_edit_diffs(&mut self, index: usize) {
        self.resize_toggled(index, index..index + 1, |view| {
            if !view.toggled_diffs.remove(&index) {
                view.toggled_diffs.insert(index);
            }
        });
    }

    /// Whether the assistant entry's metadata strip shows: the level's
    /// default (shown only at `Detail::All`), flipped for the entries a
    /// click toggled.
    #[must_use]
    pub(super) fn entry_assistant_metadata_shown(&self, index: usize) -> bool {
        crate::chat::metadata::level_shows(self.detail)
            != self.toggled_assistant_meta.contains(&index)
    }

    /// Toggle the clicked assistant message's metadata strip, leaving the
    /// message body and any thinking blocks exactly as they are.
    pub(crate) fn toggle_assistant_metadata(&mut self, index: usize) {
        self.resize_toggled(index, index..index + 1, |view| {
            if !view.toggled_assistant_meta.remove(&index) {
                view.toggled_assistant_meta.insert(index);
            }
        });
    }

    /// Apply one click flip to `index` and re-render the `entries` it resizes.
    fn resize_toggled(
        &mut self,
        index: usize,
        entries: std::ops::Range<usize>,
        flip: impl FnOnce(&mut Self),
    ) {
        let width = self.layout_width;
        let rows = |view: &Self| -> Vec<usize> {
            entries
                .clone()
                .map(|entry| view.count_entry_rows(entry, width))
                .collect()
        };
        let before = (self.sparse_window_is_tail_anchored() && width > 0).then(|| rows(self));
        self.sparse_mutation = None;
        flip(self);
        // The stale-mark also clears the run's later members (envelope rows).
        self.mark_entry_stale(index);
        if let Some(before) = before {
            for ((entry, before), after) in entries.clone().zip(before).zip(rows(self)) {
                self.sparse_tail_delta(after as isize - before as isize, entry);
            }
        }
    }

    /// The Ctrl+O cycle (`app.tools.expand`, TS `toggleToolOutputExpansion` +
    /// `applyChatExpansion`): step the conversation level and reset every card to it — the
    /// flips are XOR-ed against the level. The stale-mark is required: a toggled entry's cache
    /// slot holds its flipped rows.
    pub(crate) fn cycle_detail(&mut self) {
        let toggled = std::mem::take(&mut self.toggled_cards);
        for index in toggled
            .into_iter()
            .chain(std::mem::take(&mut self.toggled_diffs))
            .chain(std::mem::take(&mut self.toggled_assistant_meta))
        {
            self.mark_entry_stale(index);
        }
        self.detail = self.detail.next();
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::chat::{ChatEntry, ToolResultView};
    use crate::theme::{ColorMode, Theme};
    use crate::tool_card::ToolCallCard;
    use serde_json::json;

    /// A settled `bash` card whose output out-talls the collapsed preview, so expansion is the
    /// only way its first output lines render.
    pub(in crate::view) fn finished_tool_card(id: &str, line: &str) -> ChatEntry {
        let output = (1..=8)
            .map(|number| format!("{line} {number}"))
            .collect::<Vec<_>>()
            .join("\n");
        ChatEntry::Tool(Box::new(ToolCallCard {
            id: id.to_string(),
            name: "bash".to_string(),
            args: json!({ "command": "echo hi" }),
            started: true,
            started_at: Some(std::time::Instant::now()),
            ended_at: Some(std::time::Instant::now()),
            result: Some(ToolResultView {
                content: vec![json!({ "type": "text", "text": output })],
                details: serde_json::Value::Null,
                is_error: false,
            }),
            result_partial: false,
            aborted: false,
        }))
    }

    pub(in crate::view) fn transcript_text(view: &mut AgentView) -> String {
        view.render_transcript(80)
            .iter()
            .map(|line| line.iter().map(|span| span.content.as_str()).collect())
            .collect::<Vec<String>>()
            .join("\n")
    }

    /// The Ctrl+O cycle resets a toggled card (TS `applyChatExpansion` overwrites every
    /// component's `expanded`): the cleared flip re-renders.
    #[test]
    fn the_detail_cycle_resets_a_toggled_card() {
        let mut view = AgentView::new(Theme::builtin("prime", ColorMode::TrueColor));
        view.push_entry(finished_tool_card("c0", "alpha"));
        view.push_entry(finished_tool_card("c1", "beta"));
        assert_eq!(view.detail, Detail::Overview);
        // The click toggles card 0 alone: its first output lines render,
        // card 1's stay folded.
        view.toggle_card_expansion(0);
        let toggled = transcript_text(&mut view);
        assert!(
            toggled.contains("alpha 1"),
            "the clicked card's own output expanded: {toggled}"
        );
        assert!(
            !toggled.contains("beta 1"),
            "the other card stays collapsed: {toggled}"
        );
        // The cycle resets every card to each new level: `details` keeps
        // the output collapsed, `all` expands every card.
        view.cycle_detail();
        let at_details = transcript_text(&mut view);
        assert_eq!(view.detail, Detail::Details);
        assert!(
            !at_details.contains("alpha 1"),
            "the cycle reset the toggled card: {at_details}"
        );
        view.cycle_detail();
        let at_all = transcript_text(&mut view);
        assert!(
            at_all.contains("alpha 1") && at_all.contains("beta 1"),
            "the `all` level expands every card: {at_all}"
        );
        view.cycle_detail();
        let collapsed = transcript_text(&mut view);
        assert_eq!(view.detail, Detail::Overview);
        assert!(
            !collapsed.contains("alpha 1"),
            "no stale flipped rows survive the cycle: {collapsed}"
        );
    }

    use crate::chat::{AssistantMessage, MessageBlock};

    /// Build a finished, visible assistant message carrying timestamp
    /// and context tokens (the strip's two inputs) so the metadata line
    /// is eligible.
    fn eligible_assistant() -> ChatEntry {
        ChatEntry::Assistant(Box::new(AssistantMessage {
            blocks: vec![MessageBlock::Text("hello".into())],
            streaming: false,
            timestamp_ms: Some(1_767_322_245_000),
            context_tokens: Some(42_100),
            ..Default::default()
        }))
    }

    fn with_context_window(view: &mut AgentView) {
        view.chrome.context = Some(crate::chrome::ContextUsage {
            tokens: 42_100,
            context_window: 200_000,
        });
    }

    /// Overview and Details must render assistant messages exactly as
    /// today — the metadata line is OFF by default outside the `All`
    /// level, so neither the `╰─ ` gutter nor `ctx ` may appear.
    #[test]
    fn overview_and_details_render_assistant_without_metadata_line() {
        for level in [Detail::Overview, Detail::Details] {
            let mut view = AgentView::new(Theme::builtin("prime", ColorMode::TrueColor));
            with_context_window(&mut view);
            view.detail = level;
            view.push_entry(eligible_assistant());
            let text = transcript_text(&mut view);
            assert!(
                !text.contains("\u{2570}\u{2500} "),
                "{level:?} rendered a metadata gutter: {text}"
            );
            assert!(
                !text.contains("ctx "),
                "{level:?} rendered a ctx strip: {text}"
            );
        }
    }

    /// The expanded (`Detail::All`) level shows the metadata line by
    /// default; Ctrl+O (`cycle_detail`) wipes the per-entry toggle so a
    /// user's hand edit never survives into the next cycle.
    #[test]
    fn all_detail_shows_metadata_and_cycle_detail_resets_the_toggle() {
        let mut view = AgentView::new(Theme::builtin("prime", ColorMode::TrueColor));
        with_context_window(&mut view);
        // Advance to Detail::All without going through cycle_detail
        // (two cycles would also work; direct assignment keeps the test
        // focused on the strip visibility).
        view.detail = Detail::All;
        view.push_entry(eligible_assistant());
        let expanded = transcript_text(&mut view);
        assert!(
            expanded.contains(" \u{2570}\u{2500} 2026-01-0"),
            "expanded shows guttered timestamp: {expanded}"
        );
        assert!(
            expanded.contains("ctx 42k/200k (21%)"),
            "expanded shows ctx strip: {expanded}"
        );
        // A click toggles the strip OFF at the `All` level; the view's
        // own helper exercises the exact code the dispatch calls.
        view.toggle_assistant_metadata(0);
        let hidden = transcript_text(&mut view);
        assert!(
            !hidden.contains("\u{2570}\u{2500} "),
            "toggle hides the strip: {hidden}"
        );
        // Ctrl+O clears the toggle AND advances the level — the next
        // level after `All` is `Overview`, where the strip is off by
        // default, so the clear is observable after one more cycle back
        // to `All`.
        view.cycle_detail();
        assert_eq!(view.detail, Detail::Overview);
        assert!(
            view.toggled_assistant_meta.is_empty(),
            "cycle cleared toggles"
        );
        view.cycle_detail();
        view.cycle_detail();
        assert_eq!(view.detail, Detail::All);
        let fresh_all = transcript_text(&mut view);
        assert!(
            fresh_all.contains(" \u{2570}\u{2500} 2026-01-0"),
            "cycle re-shows the strip: {fresh_all}"
        );
    }

    /// A click on an eligible assistant toggles ONLY its metadata strip;
    /// its visible thinking block (rendered from `Detail::Details` up)
    /// stays unchanged, proving the toggle never touches other cards.
    #[test]
    fn toggling_assistant_metadata_leaves_thinking_blocks_alone() {
        let mut view = AgentView::new(Theme::builtin("prime", ColorMode::TrueColor));
        with_context_window(&mut view);
        view.detail = Detail::All;
        view.push_entry(ChatEntry::Assistant(Box::new(AssistantMessage {
            blocks: vec![
                MessageBlock::Thinking("probing".into()),
                MessageBlock::Text("hello".into()),
            ],
            streaming: false,
            timestamp_ms: Some(1_767_322_245_000),
            context_tokens: Some(42_100),
            ..Default::default()
        })));
        let before = transcript_text(&mut view);
        assert!(before.contains("probing"), "thinking rendered: {before}");
        assert!(
            before.contains("\u{2570}\u{2500} "),
            "metadata rendered: {before}"
        );
        view.toggle_assistant_metadata(0);
        let after = transcript_text(&mut view);
        assert!(
            after.contains("probing"),
            "thinking still rendered: {after}"
        );
        assert!(
            !after.contains("\u{2570}\u{2500} "),
            "metadata hidden: {after}"
        );
    }

    /// Streaming and tool-call-only (invisible) messages are never
    /// eligible, so the strip never renders and `transcript_click_target`
    /// does not offer a toggle.
    #[test]
    fn streaming_or_tool_only_assistant_never_shows_metadata() {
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
            let mut view = AgentView::new(Theme::builtin("prime", ColorMode::TrueColor));
            with_context_window(&mut view);
            view.detail = Detail::All;
            view.push_entry(entry);
            let text = transcript_text(&mut view);
            assert!(
                !text.contains("\u{2570}\u{2500} "),
                "no metadata line: {text}"
            );
        }
    }

    /// `count_entry_rows` and `render_entry` must agree on height so
    /// the sparse tail bookkeeping and the proptest invariants hold
    /// (the generic rule for every entry that grows under a toggle).
    #[test]
    fn metadata_toggle_keeps_render_and_count_rows_in_sync() {
        let mut view = AgentView::new(Theme::builtin("prime", ColorMode::TrueColor));
        with_context_window(&mut view);
        view.detail = Detail::Overview;
        view.push_entry(eligible_assistant());
        let before = view.render_frame(60, 24);
        let visible_at_0 = view
            .click
            .window_sections
            .iter()
            .find(|section| section.entry == 0)
            .expect("the entry has a window section");
        let rendered_rows = visible_at_0.to - visible_at_0.from;
        let counted = view.count_entry_rows(0, 60);
        assert!(counted >= rendered_rows, "count fits the visible slice");
        view.toggle_assistant_metadata(0);
        let _after = view.render_frame(60, 24);
        let rendered_after = view
            .click
            .window_sections
            .iter()
            .find(|section| section.entry == 0)
            .expect("the entry stays visible after the toggle")
            .to
            - view
                .click
                .window_sections
                .iter()
                .find(|section| section.entry == 0)
                .unwrap()
                .from;
        let counted_after = view.count_entry_rows(0, 60);
        assert_eq!(
            counted_after, rendered_after,
            "count matches rendered rows after toggle; before={before:?}"
        );
        assert!(
            counted_after > counted,
            "the toggled strip added rows: before={counted}, after={counted_after}"
        );
    }
}
