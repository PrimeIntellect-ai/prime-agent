//! The attached session's pending `rlm.ask_user_choice` questions. The
//! attach snapshot's `pendingUserChoices` seeds the queue; the
//! `user_choice_requested` and `user_choice_settled` events keep it current.
//! The oldest question shows in the editor dock through the confirm
//! selector, its options numbered from 1.

use std::collections::VecDeque;

use serde_json::Value;

use crate::confirm::{ConfirmAction, ConfirmPanel};
use crate::keybindings::KeybindingsManager;
use crate::theme::Theme;
use crate::Line;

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

/// The pending questions, oldest first; the first one is shown.
#[derive(Debug, Default)]
pub struct UserChoicePanel {
    pending: VecDeque<PendingChoice>,
    /// The shown question's selector, rebuilt whenever the front changes.
    selector: Option<ConfirmPanel>,
    /// The shown question's answer is on its way: keys stay inert until
    /// its settle arrives.
    answering: bool,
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

    /// One key id: a digit picks that option, the confirm selector's keys
    /// move, pick, or cancel. Returns the answer to send; every key is inert
    /// while an answer is on its way.
    pub fn handle_key(&mut self, kb: &KeybindingsManager, id: &str) -> Option<UserChoiceReply> {
        if self.answering {
            return None;
        }
        let choice = self.pending.front()?;
        let selector = self.selector.as_mut()?;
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

    /// The shown question's rows; `None` when nothing is pending.
    #[must_use]
    pub fn render(
        &self,
        theme: &Theme,
        width: usize,
        kb: &KeybindingsManager,
    ) -> Option<Vec<Line>> {
        self.selector
            .as_ref()
            .map(|selector| selector.render(theme, width, kb))
    }

    fn show_front(&mut self) {
        self.answering = false;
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
        let theme = Theme::builtin("prime", crate::theme::ColorMode::TrueColor);
        panel
            .render(&theme, 80, &kb())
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
}
