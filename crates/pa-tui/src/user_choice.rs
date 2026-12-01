//! The attached session's pending `rlm.ask_user_choice` questions. The
//! attach snapshot's `pendingUserChoices` seeds the queue; the
//! `user_choice_requested` and `user_choice_settled` events keep it current.
//! The oldest question shows in the editor dock through the confirm
//! selector, its options numbered from 1.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::Value;

use crate::confirm::{ConfirmAction, ConfirmPanel};
use crate::keybindings::KeybindingsManager;
use crate::menu_panel::{hint_row, key_hint, menu_row};
use crate::theme::Theme;
use crate::{Line, Span};

/// One pending question as the worker announced it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingChoice {
    pub choice_id: String,
    pub question: String,
    pub options: Vec<String>,
}

impl PendingChoice {
    /// Decode a `user_choice_requested` payload; `None` without a choice id.
    #[must_use]
    pub fn from_wire(value: &Value) -> Option<Self> {
        let choice_id = value.get("choiceId").and_then(Value::as_str)?;
        Some(PendingChoice {
            choice_id: choice_id.to_string(),
            question: value
                .get("question")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            options: value
                .get("options")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .map(|option| option.as_str().unwrap_or_default().to_string())
                .collect(),
        })
    }
}

/// How a key press answers the shown question.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UserChoiceAnswer {
    /// The 0-based option index.
    Index(u64),
    Cancel,
}

/// The `answer_user_choice` a key press asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserChoiceReply {
    pub choice_id: String,
    pub answer: UserChoiceAnswer,
}

/// One answered question's `answer_user_choice` outcome, reported back to
/// the UI loop: `error` is set when the daemon refused the answer or the
/// request failed, so the loop can re-enable the still-pending question.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnswerOutcome {
    pub choice_id: String,
    pub error: Option<String>,
}

/// The pending questions, oldest first; the first one is shown.
#[derive(Debug, Default)]
pub struct UserChoicePanel {
    pending: VecDeque<PendingChoice>,
    /// The shown question's selector, rebuilt whenever the front changes.
    selector: Option<ConfirmPanel>,
    /// The shown question's answer is on its way: keys stay inert until
    /// its settle arrives.
    answering: bool,
    /// Scroll offset into omitted multiline question lines in the compact view.
    message_scroll: usize,
    /// Upper scroll bound from the latest layout (updated on render and when
    /// the front choice changes).
    max_message_scroll: AtomicUsize,
}

impl UserChoicePanel {
    /// Replace the queue with an attach snapshot's pending set.
    pub fn replace(&mut self, pending: Vec<PendingChoice>) {
        self.pending = pending.into();
        self.show_front();
    }

    /// A `user_choice_requested` event: queue the question once.
    pub fn request(&mut self, choice: PendingChoice) {
        if self
            .pending
            .iter()
            .any(|pending| pending.choice_id == choice.choice_id)
        {
            return;
        }
        self.pending.push_back(choice);
        if self.selector.is_none() {
            self.show_front();
        }
    }

    /// A `user_choice_settled` event: drop the question; a settled shown
    /// question gives the dock to the next one.
    pub fn settle(&mut self, choice_id: &str) {
        let shown = self
            .pending
            .front()
            .is_some_and(|pending| pending.choice_id == choice_id);
        self.pending
            .retain(|pending| pending.choice_id != choice_id);
        if shown {
            self.show_front();
        }
    }

    #[must_use]
    pub fn is_shown(&self) -> bool {
        self.selector.is_some()
    }

    /// A failed answer re-enables the still-shown question: without this,
    /// the `answering` latch would swallow every key until a settle that
    /// a rejected request never triggers.
    pub fn answer_failed(&mut self, choice_id: &str) {
        if self
            .pending
            .front()
            .is_some_and(|pending| pending.choice_id == choice_id)
        {
            self.answering = false;
        }
    }

    /// One key id: a digit picks that option, page keys scroll omitted
    /// multiline question details in the compact view, and the confirm
    /// selector's keys move, pick, or cancel. Returns the answer to send;
    /// every key is inert while an answer is on its way.
    pub fn handle_key(&mut self, kb: &KeybindingsManager, id: &str) -> Option<UserChoiceReply> {
        if self.answering {
            return None;
        }
        let choice = self.pending.front()?;
        let selector = self.selector.as_mut()?;
        if kb.matches(id, "tui.select.pageUp") {
            let max_scroll = self.max_message_scroll.load(Ordering::Relaxed);
            self.message_scroll = self.message_scroll.min(max_scroll).saturating_sub(1);
            return None;
        }
        if kb.matches(id, "tui.select.pageDown") {
            let max_scroll = self.max_message_scroll.load(Ordering::Relaxed);
            self.message_scroll = (self.message_scroll + 1).min(max_scroll);
            return None;
        }
        let digit = id
            .parse::<usize>()
            .ok()
            .filter(|digit| (1..=9).contains(digit) && *digit <= choice.options.len());
        let answer = match digit {
            Some(digit) => UserChoiceAnswer::Index(digit as u64 - 1),
            None => match selector.handle_key(kb, id) {
                ConfirmAction::Select(_) => UserChoiceAnswer::Index(selector.selected() as u64),
                ConfirmAction::Cancel => UserChoiceAnswer::Cancel,
                ConfirmAction::None => return None,
            },
        };
        self.answering = true;
        Some(UserChoiceReply {
            choice_id: choice.choice_id.clone(),
            answer,
        })
    }

    /// The shown question's rows; `None` when nothing is pending. Rows
    /// beyond `budget` would be front-cropped off the dock (the crop keeps
    /// the trailing rows), which can hide the highlighted option while
    /// Enter still submits it — so an over-budget question re-renders as
    /// a compact panel that keeps both the highlighted option and
    /// scrollable access to multiline question details visible.
    #[must_use]
    pub fn render(
        &self,
        theme: &Theme,
        width: usize,
        kb: &KeybindingsManager,
        budget: usize,
    ) -> Option<Vec<Line>> {
        let selector = self.selector.as_ref()?;
        let rows = selector.render(theme, width, kb);
        if rows.len() <= budget {
            self.max_message_scroll.store(0, Ordering::Relaxed);
            return Some(rows);
        }
        // The confirm chrome: blank + title + message + blank + options +
        // blank + hint — five rows besides the message lines and options.
        let body_budget = budget.saturating_sub(5);
        let options = selector.options();
        let selected = selector.selected().min(options.len() - 1);
        if body_budget == 0 {
            // The dock cannot hold the chrome at all: option rows alone,
            // windowed to the budget with the highlighted option inside —
            // the crop keeps trailing rows, so the highlight rides them.
            self.max_message_scroll.store(0, Ordering::Relaxed);
            return Some(bare_option_rows(
                theme,
                width,
                options,
                selected,
                budget.max(1),
            ));
        }
        let (title, message_lines) = self.front_title_and_message();
        // Reserve at least one row for multiline detail lines whenever the
        // body budget holds both a detail row and an option row, and give any
        // leftover option rows back to the detail window.
        let max_options = if message_lines.is_empty() || body_budget < 2 {
            body_budget
        } else {
            body_budget - 1
        };
        let shown_options = options.len().min(max_options);
        let message_budget = body_budget.saturating_sub(shown_options);
        let start = selected
            .saturating_sub(shown_options - 1)
            .min(options.len() - shown_options);
        let window: Vec<String> = options[start..start + shown_options].to_vec();
        let (compact_title, compact_message, detail_range) = if message_lines.is_empty() {
            self.max_message_scroll.store(0, Ordering::Relaxed);
            (title, String::new(), None)
        } else if message_budget == 0 {
            // Only one body row fits (budget == 6): keep the highlighted
            // option and let page keys cycle the title slot across every
            // line of the question.
            let max_scroll = message_lines.len();
            self.max_message_scroll.store(max_scroll, Ordering::Relaxed);
            let scroll = self.message_scroll.min(max_scroll);
            let line = if scroll == 0 {
                title
            } else {
                message_lines[scroll - 1]
            };
            let range = format!("{}/{}", scroll + 1, message_lines.len() + 1);
            (line, String::new(), Some(range))
        } else {
            let max_scroll = message_lines.len().saturating_sub(message_budget);
            self.max_message_scroll.store(max_scroll, Ordering::Relaxed);
            let scroll = self.message_scroll.min(max_scroll);
            let end = (scroll + message_budget).min(message_lines.len());
            let visible = &message_lines[scroll..end];
            let range = (message_lines.len() > visible.len()).then(|| {
                if scroll + 1 == end {
                    format!("{}/{}", scroll + 1, message_lines.len())
                } else {
                    format!("{}-{end}/{}", scroll + 1, message_lines.len())
                }
            });
            (title, visible.join("\n"), range)
        };
        let mut compact = ConfirmPanel::with_options(compact_title, &compact_message, window);
        compact.select(selected - start);
        let mut rendered = compact.render(theme, width, kb);
        if let Some(range) = detail_range {
            if let Some(last) = rendered.last_mut() {
                *last = hint_row(theme, width, &compact_detail_hint(kb, &range));
            }
        }
        Some(rendered)
    }

    /// The shown question's title and its non-empty detail lines (lines after
    /// the first), matching [`ConfirmPanel::with_options`].
    fn front_title_and_message(&self) -> (&str, Vec<&str>) {
        self.pending.front().map_or(("", Vec::new()), |choice| {
            let (title, rest) = choice
                .question
                .split_once('\n')
                .unwrap_or((choice.question.as_str(), ""));
            let lines = rest
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .collect();
            (title, lines)
        })
    }

    fn show_front(&mut self) {
        self.answering = false;
        self.message_scroll = 0;
        let max_scroll = self.front_title_and_message().1.len().saturating_sub(1);
        self.max_message_scroll.store(max_scroll, Ordering::Relaxed);
        self.selector = self.pending.front().map(|choice| {
            let (title, message) = choice
                .question
                .split_once('\n')
                .unwrap_or((choice.question.as_str(), ""));
            let options = choice
                .options
                .iter()
                .enumerate()
                .map(|(index, option)| format!("{}. {option}", index + 1))
                .collect();
            ConfirmPanel::with_options(title, message, options)
        });
    }
}

fn compact_detail_hint(kb: &KeybindingsManager, range: &str) -> String {
    let details_label = format!("details ({range})");
    let details = key_hint(
        kb,
        &["tui.select.pageUp", "tui.select.pageDown"],
        &details_label,
    )
    .unwrap_or(details_label);
    [
        key_hint(kb, &["tui.select.up", "tui.select.down"], "navigate"),
        Some(details),
        key_hint(kb, &["tui.select.confirm"], "select"),
        key_hint(kb, &["tui.select.cancel"], "close"),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<String>>()
    .join(" \u{b7} ")
}

/// The option rows alone, for a dock too short for the compact chrome:
/// `count` rows windowed so the highlighted option sits inside them (the
/// frame's front crop keeps trailing rows, so the highlight rides them).
fn bare_option_rows(
    theme: &Theme,
    width: usize,
    options: &[String],
    selected: usize,
    count: usize,
) -> Vec<Line> {
    let count = count.min(options.len()).max(1);
    let start = selected
        .saturating_sub(count - 1)
        .min(options.len() - count);
    (start..start + count)
        .map(|index| {
            menu_row(
                theme,
                width,
                vec![Span::raw(options[index].clone())],
                &[],
                index == selected,
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn kb() -> KeybindingsManager {
        KeybindingsManager::new()
    }

    fn choice(choice_id: &str, question: &str, options: &[&str]) -> PendingChoice {
        PendingChoice::from_wire(&json!({
            "type": "user_choice_requested",
            "choiceId": choice_id,
            "question": question,
            "options": options,
        }))
        .unwrap()
    }

    fn rendered(panel: &UserChoicePanel) -> Vec<String> {
        rendered_with_budget(panel, 40)
    }

    fn rendered_with_budget(panel: &UserChoicePanel, budget: usize) -> Vec<String> {
        let theme = Theme::builtin("prime", crate::theme::ColorMode::TrueColor);
        panel
            .render(&theme, 80, &kb(), budget)
            .unwrap_or_default()
            .iter()
            .map(|line| line.iter().map(|span| span.content.as_str()).collect())
            .collect()
    }

    fn answer(choice_id: &str, answer: UserChoiceAnswer) -> Option<UserChoiceReply> {
        Some(UserChoiceReply {
            choice_id: choice_id.to_string(),
            answer,
        })
    }

    #[test]
    fn a_pending_choice_renders_its_question_and_numbered_options() {
        let mut panel = UserChoicePanel::default();
        panel.request(choice("c1", "Which color?", &["Red", "Blue"]));
        let rows = rendered(&panel);
        assert!(rows.iter().any(|row| row.contains("Which color?")));
        assert!(rows.iter().any(|row| row.contains("› 1. Red")));
        assert!(rows.iter().any(|row| row.contains("  2. Blue")));
    }

    #[test]
    fn a_digit_answers_with_its_option_index() {
        let mut panel = UserChoicePanel::default();
        panel.request(choice("c1", "Which?", &["a", "b", "c"]));
        assert_eq!(panel.handle_key(&kb(), "4"), None);
        assert_eq!(
            panel.handle_key(&kb(), "2"),
            answer("c1", UserChoiceAnswer::Index(1))
        );
    }

    #[test]
    fn enter_answers_with_the_highlighted_option() {
        let mut panel = UserChoicePanel::default();
        panel.request(choice("c1", "Which?", &["a", "b", "c"]));
        assert_eq!(panel.handle_key(&kb(), "down"), None);
        assert_eq!(panel.handle_key(&kb(), "down"), None);
        assert_eq!(
            panel.handle_key(&kb(), "enter"),
            answer("c1", UserChoiceAnswer::Index(2))
        );
    }

    #[test]
    fn the_cancel_key_sends_cancel() {
        let mut panel = UserChoicePanel::default();
        panel.request(choice("c1", "Which?", &["a"]));
        assert_eq!(
            panel.handle_key(&kb(), "escape"),
            answer("c1", UserChoiceAnswer::Cancel)
        );
    }

    #[test]
    fn keys_are_inert_while_the_answer_is_in_flight() {
        let mut panel = UserChoicePanel::default();
        panel.request(choice("c1", "Which?", &["a", "b"]));
        assert!(panel.handle_key(&kb(), "1").is_some());
        assert_eq!(panel.handle_key(&kb(), "2"), None);
        assert_eq!(panel.handle_key(&kb(), "enter"), None);
        assert_eq!(panel.handle_key(&kb(), "escape"), None);
        assert!(panel.is_shown());
    }

    #[test]
    fn a_settle_pops_the_shown_choice_and_shows_the_next() {
        let mut panel = UserChoicePanel::default();
        panel.request(choice("c1", "First?", &["a"]));
        panel.request(choice("c2", "Second?", &["x", "y"]));
        assert!(panel.handle_key(&kb(), "1").is_some());
        panel.settle("c1");
        let rows = rendered(&panel);
        assert!(rows.iter().any(|row| row.contains("Second?")));
        assert!(!rows.iter().any(|row| row.contains("First?")));
        assert_eq!(
            panel.handle_key(&kb(), "2"),
            answer("c2", UserChoiceAnswer::Index(1))
        );
        panel.settle("c2");
        assert!(!panel.is_shown());
        assert!(rendered(&panel).is_empty());
    }

    /// A short dock budget keeps the highlighted option visible: the
    /// frame front-crops over-budget docks, which would otherwise hide
    /// the option Enter submits.
    #[test]
    fn a_short_dock_budget_keeps_the_highlighted_option_visible() {
        let mut panel = UserChoicePanel::default();
        let options = [
            "opt1", "opt2", "opt3", "opt4", "opt5", "opt6", "opt7", "opt8", "opt9",
        ];
        panel.request(choice("c1", "Which?", &options));
        // Navigate the highlight down past what a 9-row budget can show.
        for _ in 0..6 {
            assert_eq!(panel.handle_key(&kb(), "down"), None);
        }
        let rows = rendered_with_budget(&panel, 9);
        assert!(
            rows.len() <= 9,
            "the compact panel fits the budget: {rows:?}"
        );
        let highlighted = rows
            .iter()
            .find(|row| row.contains('›'))
            .expect("one highlighted option");
        assert!(
            highlighted.contains("opt7"),
            "the highlight is visible: {highlighted}"
        );
    }

    /// A dock too short for even the compact chrome (a small terminal
    /// height minus the prompt-context and footer rows) still shows the
    /// highlighted option: the render degrades to bare option rows
    /// windowed around the highlight instead of leaning on the frame's
    /// front crop, which keeps only trailing rows.
    #[test]
    fn a_dock_too_short_for_the_chrome_still_shows_the_highlight() {
        let mut panel = UserChoicePanel::default();
        let options = ["opt1", "opt2", "opt3", "opt4"];
        panel.request(choice("c1", "Which?", &options));
        for _ in 0..2 {
            assert_eq!(panel.handle_key(&kb(), "down"), None);
        }
        for budget in [1, 2, 3, 4, 5] {
            let rows = rendered_with_budget(&panel, budget);
            assert!(
                rows.len() <= budget.max(1),
                "the bare window fits the budget {budget}: {rows:?}"
            );
            let highlighted = rows
                .iter()
                .find(|row| row.contains('›'))
                .expect("one highlighted option");
            assert!(
                highlighted.contains("opt3"),
                "the highlight is visible at budget {budget}: {highlighted}"
            );
        }
    }

    /// A failed answer re-enables the still-pending question, so a
    /// rejected `answer_user_choice` cannot wedge the dock.
    #[test]
    fn a_failed_answer_re_enables_the_pending_question() {
        let mut panel = UserChoicePanel::default();
        panel.request(choice("c1", "Which?", &["a", "b"]));
        assert!(panel.handle_key(&kb(), "1").is_some());
        assert_eq!(panel.handle_key(&kb(), "2"), None, "the latch holds");
        panel.answer_failed("c1");
        assert_eq!(
            panel.handle_key(&kb(), "2"),
            answer("c1", UserChoiceAnswer::Index(1)),
            "the keys answer again"
        );
    }

    /// A multiline question that exceeds the dock budget keeps detail lines
    /// visible and lets the user page through omitted lines without losing
    /// the highlighted option.
    #[test]
    fn compact_view_preserves_and_scrolls_multiline_question_details() {
        let mut panel = UserChoicePanel::default();
        panel.request(choice(
            "c1",
            "Deploy release?\nTarget: production\nRegion: us-east-1\nCluster: prod-01",
            &["Deploy", "Abort"],
        ));
        // Full render needs 5 chrome + 3 detail + 2 option = 10 rows.
        // At budget 8, compact view gets 2 options + 1 scrollable detail row.
        let rows = rendered_with_budget(&panel, 8);
        assert!(rows.len() <= 8, "fits budget: {rows:?}");
        assert!(rows.iter().any(|row| row.contains("Deploy release?")));
        assert!(rows.iter().any(|row| row.contains("Target: production")));
        assert!(rows.iter().any(|row| row.contains("details (1/3)")));
        assert!(rows.iter().any(|row| row.contains("› 1. Deploy")));

        // PageDown reveals the next omitted detail line without answering.
        assert_eq!(panel.handle_key(&kb(), "pageDown"), None);
        let rows = rendered_with_budget(&panel, 8);
        assert!(rows.len() <= 8, "fits budget: {rows:?}");
        assert!(rows.iter().any(|row| row.contains("Region: us-east-1")));
        assert!(rows.iter().any(|row| row.contains("details (2/3)")));

        assert_eq!(panel.handle_key(&kb(), "pageDown"), None);
        let rows = rendered_with_budget(&panel, 8);
        assert!(rows.iter().any(|row| row.contains("Cluster: prod-01")));
        assert!(rows.iter().any(|row| row.contains("details (3/3)")));

        // PageUp returns immediately from the bottom without extra presses.
        assert_eq!(panel.handle_key(&kb(), "pageDown"), None);
        assert_eq!(panel.handle_key(&kb(), "pageUp"), None);
        let rows = rendered_with_budget(&panel, 8);
        assert!(rows.iter().any(|row| row.contains("Region: us-east-1")));

        // Options still answer normally after scrolling details.
        assert_eq!(panel.handle_key(&kb(), "down"), None);
        assert_eq!(
            panel.handle_key(&kb(), "enter"),
            answer("c1", UserChoiceAnswer::Index(1))
        );
    }

    /// Even at the tightest compact chrome budget (6 rows: 5 chrome + 1
    /// option), multiline detail lines remain reachable via page keys.
    #[test]
    fn compact_view_at_minimum_chrome_budget_cycles_question_lines() {
        let mut panel = UserChoicePanel::default();
        panel.request(choice(
            "c1",
            "Deploy release?\nTarget: production\nRegion: us-east-1",
            &["Deploy", "Abort"],
        ));
        let rows = rendered_with_budget(&panel, 6);
        assert!(rows.len() <= 6, "fits budget: {rows:?}");
        assert!(rows.iter().any(|row| row.contains("Deploy release?")));
        assert!(rows.iter().any(|row| row.contains("details (1/3)")));
        assert!(rows.iter().any(|row| row.contains("› 1. Deploy")));

        assert_eq!(panel.handle_key(&kb(), "pageDown"), None);
        let rows = rendered_with_budget(&panel, 6);
        assert!(rows.len() <= 6, "fits budget: {rows:?}");
        assert!(rows.iter().any(|row| row.contains("Target: production")));
        assert!(rows.iter().any(|row| row.contains("details (2/3)")));

        assert_eq!(panel.handle_key(&kb(), "pageDown"), None);
        let rows = rendered_with_budget(&panel, 6);
        assert!(rows.iter().any(|row| row.contains("Region: us-east-1")));
        assert!(rows.iter().any(|row| row.contains("details (3/3)")));
    }
}
