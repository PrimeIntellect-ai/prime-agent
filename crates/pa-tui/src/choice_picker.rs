use crate::config_selector::{ConfigSelector, SelectorAction, SelectorKind, SelectorRow};
use crate::effort_picker::level_description;
use crate::keybindings::KeybindingsManager;
use crate::theme::Theme;
use crate::Line;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChoicePurpose {
    Effort,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ChoicePickerAction {
    Apply { purpose: ChoicePurpose, key: String },
    Cancel,
    None,
}

#[derive(Debug)]
pub(crate) struct ChoicePicker {
    selector: ConfigSelector,
    purpose: ChoicePurpose,
    keys: Vec<String>,
}

impl ChoicePicker {
    #[must_use]
    pub fn effort(levels: &[String], current: Option<&str>) -> Self {
        let rows = levels
            .iter()
            .map(|level| (level.clone(), level.clone(), level_description(level)))
            .collect();
        Self::new(ChoicePurpose::Effort, rows, current)
    }

    fn new(
        purpose: ChoicePurpose,
        rows: Vec<(String, String, &str)>,
        current: Option<&str>,
    ) -> Self {
        let kind = match purpose {
            ChoicePurpose::Effort => SelectorKind::Effort,
        };
        let keys: Vec<String> = rows.iter().map(|(key, _, _)| key.clone()).collect();
        let rows = rows
            .into_iter()
            .map(|(key, label, description)| SelectorRow::Item {
                checked: current == Some(key.as_str()),
                key,
                label,
                type_label: description.to_string(),
                path: String::new(),
            })
            .collect();
        let selector = ConfigSelector::with_kind(rows, kind);
        ChoicePicker {
            selector,
            purpose,
            keys,
        }
    }

    pub fn paste(&mut self, text: &str) {
        self.selector.paste(text);
    }

    #[cfg(test)]
    #[must_use]
    pub fn checked(&self, key: &str) -> Option<bool> {
        self.selector.checked(key)
    }

    pub fn handle_key(&mut self, key: &str, kb: &KeybindingsManager) -> ChoicePickerAction {
        if key == "ctrl+c" {
            return ChoicePickerAction::Cancel;
        }
        match self.selector.handle_key(key, kb) {
            Some(SelectorAction::Close | SelectorAction::Exit) => ChoicePickerAction::Cancel,
            Some(SelectorAction::Toggle { key, .. }) => {
                if self.keys.contains(&key) {
                    ChoicePickerAction::Apply {
                        purpose: self.purpose,
                        key,
                    }
                } else {
                    ChoicePickerAction::None
                }
            }
            None => ChoicePickerAction::None,
        }
    }

    #[must_use]
    pub fn render(&self, theme: &Theme, width: usize, kb: &KeybindingsManager) -> Vec<Line> {
        self.selector.render(theme, width, kb)
    }

    #[must_use]
    pub fn visible_window(&self) -> (usize, usize) {
        self.selector.visible_window()
    }

    pub fn select_position(&mut self, position: usize) {
        self.selector.select_position(position);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::{ColorMode, Theme};

    fn kb() -> KeybindingsManager {
        KeybindingsManager::new()
    }

    fn frame_text(picker: &ChoicePicker) -> Vec<String> {
        let theme = Theme::builtin("prime", ColorMode::TrueColor);
        picker
            .render(&theme, 60, &kb())
            .iter()
            .map(|line| line.iter().map(|span| span.content.as_str()).collect())
            .collect()
    }

    fn levels() -> Vec<String> {
        ["off", "low", "medium", "high"]
            .iter()
            .map(ToString::to_string)
            .collect()
    }

    #[test]
    fn enter_applies_the_selected_level_and_escape_cancels() {
        let mut picker = ChoicePicker::effort(&levels(), None);
        assert_eq!(picker.handle_key("down", &kb()), ChoicePickerAction::None);
        assert_eq!(
            picker.handle_key("enter", &kb()),
            ChoicePickerAction::Apply {
                purpose: ChoicePurpose::Effort,
                key: "low".to_string()
            }
        );
        assert_eq!(
            picker.handle_key("escape", &kb()),
            ChoicePickerAction::Cancel
        );
    }

    #[test]
    fn the_effort_frame_lists_levels_and_their_descriptions() {
        let text = frame_text(&ChoicePicker::effort(&levels(), None));
        assert!(text.iter().any(|row| row.contains("Thinking Level")));
        assert!(text.iter().any(|row| row.contains("Moderate reasoning")));
    }
}
