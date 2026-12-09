use crate::auth_panel::PrimeTeamPick;
use crate::keybindings::KeybindingsManager;
use crate::menu_panel::search_field_plain_row;
use crate::onboarding::{highlight_wash, wrap_words, OnboardingDecision};
use crate::onboarding_choice::OnboardingChoice;
use crate::search_input::SearchInput;
use crate::theme::{Theme, ThemeColor};
use crate::{Line, Span};
use ratatui::style::Modifier;
use tokio::sync::oneshot;

pub(crate) const PRIME_DEFAULT_PROMPT: &str =
    "Prime Inference is your default. Connect other providers, or continue.";
pub(crate) const PRIME_DEFAULT_CONTINUE_LABEL: &str = "Continue with Prime Inference (default)";
pub(crate) const CURRENT_MODEL_PROMPT: &str =
    "Signed in to Prime Inference. Connect other providers, or continue.";
pub(crate) const CURRENT_MODEL_CONTINUE_LABEL: &str = "Continue with your current model";
pub(crate) const PROVIDERS_SEARCH_PLACEHOLDER: &str = "Search providers";
pub(crate) const PROVIDERS_NOTE: &str = "You can add providers anytime with /login.";
pub(crate) const LOGIN_ACTION_LABEL: &str = "Log in with Prime Intellect";
pub(crate) const PRIME_LOGIN_HEADING: &str = "Login with Prime Intellect";
pub(crate) const API_KEY_PROMPT: &str = "Enter API key:";

const WELCOME_DESCRIPTION_PARAGRAPHS: [&str; 2] = [
    "A self-improving RLM harness with persistent context, recursive subagents, and direct swarm communication.",
    "It learns from its history by refining its own memories, skills, prompts, and subagent specifications.",
];
const WELCOME_DESCRIPTION_WIDTH: usize = 56;
const MIN_HIGHLIGHT_WIDTH: usize = 30;
const HIGHLIGHT_TRAILING: usize = 6;

const MARKER_WIDTH: usize = 2;
const MIN_ROW_WIDTH: usize = 34;
const ROW_TRAILING: usize = 6;
const VISIBLE_ROWS: usize = 6;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderPickerOption {
    pub id: String,
    pub name: String,
    pub connected: bool,
    pub available: bool,
}

#[derive(Debug, Clone, Copy)]
struct RowMarks {
    connected: bool,
    selected: bool,
    available: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderPick {
    Continue,
    Provider(String),
    Cancelled,
}

#[derive(Debug)]
pub struct ProviderPicker {
    options: Vec<ProviderPickerOption>,
    prime_default: bool,
    search: SearchInput,
    selected: usize,
    scroll_top: usize,
}

impl ProviderPicker {
    #[must_use]
    pub fn new(options: Vec<ProviderPickerOption>, prime_default: bool) -> Self {
        ProviderPicker {
            options,
            prime_default,
            search: SearchInput::new(),
            selected: 0,
            scroll_top: 0,
        }
    }

    pub fn handle_key(&mut self, key: &str, kb: &KeybindingsManager) -> Option<ProviderPick> {
        if kb.matches(key, "tui.select.up") {
            self.move_selection(-1);
            return None;
        }
        if kb.matches(key, "tui.select.down") {
            self.move_selection(1);
            return None;
        }
        if kb.matches(key, "tui.select.confirm") {
            if self.selected == 0 {
                return Some(ProviderPick::Continue);
            }
            let filtered = self.filtered();
            let item = filtered.get(self.selected - 1)?;
            if !item.available {
                return None;
            }
            return Some(ProviderPick::Provider(item.id.clone()));
        }
        if kb.matches(key, "tui.select.cancel") {
            return Some(ProviderPick::Cancelled);
        }
        self.search.handle_key(key, kb);
        self.selected = self.selected.min(self.filtered().len());
        self.scroll_top = 0;
        None
    }

    pub fn handle_paste(&mut self, text: &str) {
        self.search.paste(&crate::menu_panel::scrub_controls(text));
        self.selected = self.selected.min(self.filtered().len());
        self.scroll_top = 0;
    }

    fn filtered(&self) -> Vec<&ProviderPickerOption> {
        let query = self.search.value().trim().to_lowercase();
        if query.is_empty() {
            return self.options.iter().collect();
        }
        self.options
            .iter()
            .filter(|option| {
                option.name.to_lowercase().contains(&query)
                    || option.id.to_lowercase().contains(&query)
            })
            .collect()
    }

    fn move_selection(&mut self, delta: i32) {
        let filtered = self.filtered().len();
        let next = self.selected as i64 + i64::from(delta);
        if next < 0 || next > filtered as i64 {
            return;
        }
        self.selected = next as usize;
        if self.selected >= 1 {
            let item_index = self.selected - 1;
            if item_index < self.scroll_top {
                self.scroll_top = item_index;
            } else if item_index >= self.scroll_top + VISIBLE_ROWS {
                self.scroll_top = item_index - VISIBLE_ROWS + 1;
            }
        }
    }

    #[must_use]
    pub fn render(&self, theme: &Theme, width: usize) -> Vec<Line> {
        let width = width.max(1);
        let filtered = self.filtered();
        let max_scroll = filtered.len().saturating_sub(VISIBLE_ROWS);
        let scroll_top = self.scroll_top.min(max_scroll);
        let row_width = self.row_width(width);
        let mut lines: Vec<Line> = vec![padded(width)];
        lines.push(indented(theme, width, self.prompt(), ThemeColor::Text));
        lines.push(padded(width));
        lines.push(search_field_plain_row(
            theme,
            width,
            self.search.value(),
            self.search.cursor(),
            true,
            PROVIDERS_SEARCH_PLACEHOLDER,
        ));
        lines.push(padded(width));
        lines.push(Self::row(
            theme,
            width,
            row_width,
            self.continue_label(),
            RowMarks {
                connected: false,
                selected: self.selected == 0,
                available: true,
            },
        ));
        let end = (scroll_top + VISIBLE_ROWS).min(filtered.len());
        for (index, item) in filtered.iter().enumerate().take(end).skip(scroll_top) {
            let label = if item.available {
                item.name.clone()
            } else {
                format!("{} · not available", item.name)
            };
            lines.push(Self::row(
                theme,
                width,
                row_width,
                &label,
                RowMarks {
                    connected: item.connected,
                    selected: self.selected == index + 1,
                    available: item.available,
                },
            ));
        }
        let remaining = filtered.len() - end;
        if remaining > 0 || scroll_top > 0 {
            let hint = if remaining > 0 {
                format!("{remaining} more below")
            } else {
                "top of list".to_string()
            };
            lines.push(indented(
                theme,
                width,
                &format!("  {hint}"),
                ThemeColor::Dim,
            ));
        }
        lines.push(padded(width));
        lines.push(indented(theme, width, PROVIDERS_NOTE, ThemeColor::Dim));
        lines
    }

    fn row(theme: &Theme, width: usize, row_width: usize, label: &str, marks: RowMarks) -> Line {
        let RowMarks {
            connected,
            selected,
            available,
        } = marks;
        let name = format!("{}{}", if selected { "> " } else { "  " }, label);
        let mark = if connected { "  \u{2713}" } else { "" };
        let pad = " ".repeat(
            row_width
                .saturating_sub(crate::width::str_width(&name) + crate::width::str_width(mark)),
        );
        let wash = highlight_wash(theme);
        let mut line: Line = vec![Span::raw(" ")];
        let label_color = if available {
            ThemeColor::Text
        } else {
            ThemeColor::Muted
        };
        if selected {
            let mut washed_name = Span::styled(
                name,
                theme.fg_style(label_color).add_modifier(Modifier::BOLD),
            );
            washed_name.style = washed_name.style.bg(wash);
            line.push(washed_name);
            if connected {
                let mut washed_mark = Span::styled(mark, theme.fg_style(ThemeColor::Success));
                washed_mark.style = washed_mark.style.bg(wash);
                line.push(washed_mark);
            }
            let mut washed_pad = Span::styled(pad, theme.fg_style(ThemeColor::Dim));
            washed_pad.style = washed_pad.style.bg(wash);
            line.push(washed_pad);
        } else {
            line.push(Span::styled(name, theme.fg_style(ThemeColor::Muted)));
            if connected {
                line.push(Span::styled(mark, theme.fg_style(ThemeColor::Success)));
            }
            line.push(Span::styled(pad, theme.fg_style(ThemeColor::Dim)));
        }

        let line = crate::width::truncate_line(&line, width, "");
        pad_to(line, width)
    }

    fn prompt(&self) -> &'static str {
        if self.prime_default {
            PRIME_DEFAULT_PROMPT
        } else {
            CURRENT_MODEL_PROMPT
        }
    }

    fn continue_label(&self) -> &'static str {
        if self.prime_default {
            PRIME_DEFAULT_CONTINUE_LABEL
        } else {
            CURRENT_MODEL_CONTINUE_LABEL
        }
    }

    fn row_width(&self, width: usize) -> usize {
        let longest = self
            .options
            .iter()
            .map(|option| {
                crate::width::str_width(&option.name) + if option.connected { 3 } else { 0 }
            })
            .chain([crate::width::str_width(self.continue_label())])
            .max()
            .unwrap_or(0);
        (MARKER_WIDTH + longest + ROW_TRAILING)
            .max(MIN_ROW_WIDTH)
            .min(width.saturating_sub(1).max(1))
    }
}

#[derive(Debug)]
pub enum OnboardingPanel {
    Auth {
        panel: std::boxed::Box<crate::auth_panel::AuthPanel>,
        heading: Option<String>,
    },
    Providers(ProviderPicker),
    Question(OnboardingChoice),
    TeamQuestion {
        choice: OnboardingChoice,
        teams: Vec<crate::auth_panel::PrimeTeamOption>,
        reply: Option<oneshot::Sender<PrimeTeamPick>>,
    },
}

impl OnboardingPanel {
    #[must_use]
    pub fn heading(&self) -> Option<&str> {
        match self {
            OnboardingPanel::Auth { heading, .. } => heading.as_deref(),
            _ => None,
        }
    }

    pub(crate) fn render(
        &mut self,
        theme: &Theme,
        width: usize,
        kb: &KeybindingsManager,
    ) -> Vec<Line> {
        match self {
            OnboardingPanel::Auth { panel, .. } => panel.render(theme, width, kb),
            OnboardingPanel::Providers(picker) => picker.render(theme, width),
            OnboardingPanel::Question(choice) | OnboardingPanel::TeamQuestion { choice, .. } => {
                choice.render(theme, width)
            }
        }
    }

    pub(crate) fn handle_key(
        &mut self,
        key: &str,
        kb: &KeybindingsManager,
        osc_sink: &mut crate::clipboard::OscSink,
    ) -> Option<OnboardingDecision> {
        match self {
            OnboardingPanel::Auth { panel, .. } => {
                panel.handle_key(key, kb, osc_sink);
                None
            }
            OnboardingPanel::Providers(picker) => {
                picker.handle_key(key, kb).map(OnboardingDecision::Pick)
            }
            OnboardingPanel::Question(choice) => {
                if kb.matches(key, "tui.select.cancel") {
                    return Some(OnboardingDecision::Cancelled);
                }
                if kb.matches(key, "tui.select.up") {
                    choice.move_selection(-1);
                    return None;
                }
                if kb.matches(key, "tui.select.down") {
                    choice.move_selection(1);
                    return None;
                }
                if kb.matches(key, "tui.select.confirm") {
                    return Some(OnboardingDecision::Selected(choice.selected()));
                }
                None
            }
            OnboardingPanel::TeamQuestion {
                choice,
                teams,
                reply,
            } => {
                if kb.matches(key, "tui.select.cancel") {
                    if let Some(reply) = reply.take() {
                        let _ = reply.send(PrimeTeamPick::Cancelled);
                    }
                    return None;
                }
                if kb.matches(key, "tui.select.up") {
                    choice.move_selection(-1);
                    return None;
                }
                if kb.matches(key, "tui.select.down") {
                    choice.move_selection(1);
                    return None;
                }
                if kb.matches(key, "tui.select.confirm") {
                    if let Some(reply) = reply.take() {
                        let _ = reply.send(Self::choice_pick(choice.selected(), teams));
                    }
                }
                None
            }
        }
    }

    pub fn handle_paste(&mut self, text: &str) {
        match self {
            OnboardingPanel::Auth { panel, .. } => panel.handle_paste(text),
            OnboardingPanel::Providers(picker) => picker.handle_paste(text),
            OnboardingPanel::Question(_) | OnboardingPanel::TeamQuestion { .. } => {}
        }
    }

    fn choice_pick(selected: usize, teams: &[crate::auth_panel::PrimeTeamOption]) -> PrimeTeamPick {
        if selected == 0 {
            return PrimeTeamPick::PersonalAccount;
        }
        teams
            .get(selected - 1)
            .cloned()
            .map_or(PrimeTeamPick::PersonalAccount, PrimeTeamPick::Team)
    }
}

pub(crate) fn welcome_rows(theme: &Theme, width: usize) -> Vec<Line> {
    let wrap = WELCOME_DESCRIPTION_WIDTH
        .min(width.saturating_sub(1))
        .max(1);
    let mut lines: Vec<Line> = vec![padded(width)];
    for (index, paragraph) in WELCOME_DESCRIPTION_PARAGRAPHS.iter().enumerate() {
        if index > 0 {
            lines.push(padded(width));
        }
        for row in wrap_words(paragraph, wrap) {
            lines.push(indented(theme, width, &row, ThemeColor::Muted));
        }
    }
    lines.push(padded(width));
    lines
}

pub(crate) fn welcome_action_row(theme: &Theme, width: usize) -> Line {
    let band = MIN_HIGHLIGHT_WIDTH
        .max(MARKER_WIDTH + crate::width::str_width(LOGIN_ACTION_LABEL) + HIGHLIGHT_TRAILING)
        .min(width.saturating_sub(2).max(1));
    let content = format!("> {LOGIN_ACTION_LABEL}");
    let pad = band.saturating_sub(crate::width::str_width(&content));
    let mut washed = Span::styled(
        format!("{content}{}", " ".repeat(pad)),
        theme
            .fg_style(ThemeColor::Text)
            .add_modifier(Modifier::BOLD),
    );
    washed.style = washed.style.bg(highlight_wash(theme));

    let line = crate::width::truncate_line(&vec![Span::raw(" "), washed], width, "");
    pad_to(line, width)
}

fn indented(theme: &Theme, width: usize, text: &str, tone: ThemeColor) -> Line {
    pad_to(vec![Span::raw(" "), theme.fg_span(tone, text)], width)
}

fn padded(width: usize) -> Line {
    pad_to(Vec::new(), width)
}

fn pad_to(mut line: Line, width: usize) -> Line {
    let used = crate::width::spans_width(&line);
    if used < width {
        line.push(Span::raw(" ".repeat(width - used)));
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::{ColorMode, Theme};

    fn theme() -> Theme {
        Theme::builtin("prime", ColorMode::TrueColor)
    }

    fn options(count: usize) -> Vec<ProviderPickerOption> {
        (0..count)
            .map(|index| ProviderPickerOption {
                id: format!("provider-{index}"),
                name: format!("Provider {index}"),
                connected: index == 0,
                available: true,
            })
            .collect()
    }

    fn kb() -> KeybindingsManager {
        KeybindingsManager::new()
    }

    fn row_text(line: &Line) -> String {
        line.iter().map(|span| span.content.clone()).collect()
    }

    #[test]
    fn the_welcome_action_row_matches_the_ts_band() {
        let row = welcome_action_row(&theme(), 80);
        let text = row_text(&row);
        assert!(
            text.starts_with(&format!(" > {LOGIN_ACTION_LABEL}")),
            "the bold action label: {text:?}"
        );
        assert_eq!(crate::width::str_width(&text), 80, "the row fills the pane");
    }

    #[test]
    fn the_welcome_paragraphs_wrap_at_the_ts_width() {
        let rows = welcome_rows(&theme(), 80);
        assert_eq!(rows.len(), 7);
        let text: Vec<String> = rows.iter().map(row_text).collect();
        assert!(
            text.iter().any(|row| row.contains("persistent context")),
            "the first paragraph renders: {text:?}"
        );
        assert!(
            text.iter().any(|row| row.contains("refining its own")),
            "the second paragraph wraps at the TS width: {text:?}"
        );
    }

    #[test]
    fn the_picker_pins_the_continue_row_and_marks_connected() {
        let picker = ProviderPicker::new(
            vec![
                ProviderPickerOption {
                    id: "one".to_string(),
                    name: "One".to_string(),
                    connected: true,
                    available: true,
                },
                ProviderPickerOption {
                    id: "two".to_string(),
                    name: "Two".to_string(),
                    connected: false,
                    available: true,
                },
            ],
            true,
        );
        let rows = picker.render(&theme(), 60);
        let text: Vec<String> = rows.iter().map(row_text).collect();
        assert!(
            text.iter()
                .any(|row| row.contains(PRIME_DEFAULT_CONTINUE_LABEL)),
            "the continue row: {text:?}"
        );
        assert!(
            text.iter()
                .any(|row| row.contains("One") && row.contains('\u{2713}'.to_string().as_str())),
            "the connected check rides its row: {text:?}"
        );
    }

    #[test]
    fn the_picker_marks_unavailable_rows_inert() {
        let mut picker = ProviderPicker::new(
            vec![ProviderPickerOption {
                id: "anthropic".to_string(),
                name: "Anthropic".to_string(),
                connected: false,
                available: false,
            }],
            true,
        );
        let rows = picker.render(&theme(), 60);
        let text: Vec<String> = rows.iter().map(row_text).collect();
        assert!(
            text.iter()
                .any(|row| row.contains("Anthropic · not available")),
            "the unavailable row carries the inline annotation: {text:?}"
        );
        picker.handle_key("down", &kb());
        assert!(
            picker.handle_key("enter", &kb()).is_none(),
            "Enter on an unavailable row is inert"
        );
    }

    #[test]
    fn the_picker_answers_the_three_row_kinds() {
        let mut picker = ProviderPicker::new(options(1), true);
        let kb = kb();
        assert_eq!(
            picker.handle_key("enter", &kb),
            Some(ProviderPick::Continue)
        );
        picker.handle_key("down", &kb);
        assert_eq!(
            picker.handle_key("enter", &kb),
            Some(ProviderPick::Provider("provider-0".to_string()))
        );
        assert_eq!(
            picker.handle_key("escape", &kb),
            Some(ProviderPick::Cancelled)
        );
    }

    #[test]
    fn a_typed_query_filters_the_rows_and_resets_the_scroll() {
        let mut picker = ProviderPicker::new(options(10), true);
        let kb = kb();
        for _ in 0..9 {
            picker.handle_key("down", &kb);
        }
        picker.handle_key("7", &kb);
        let rows = picker.render(&theme(), 60);
        let text: Vec<String> = rows.iter().map(row_text).collect();
        assert!(
            text.iter().any(|row| row.contains("Provider 7")),
            "the match renders: {text:?}"
        );
        assert!(
            !text.iter().any(|row| row.contains("Provider 0")),
            "the filter hides the non-matches: {text:?}"
        );
    }
}
