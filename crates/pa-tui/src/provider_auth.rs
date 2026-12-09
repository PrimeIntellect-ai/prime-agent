use std::pin::Pin;

use crate::fuzzy::fuzzy_filter;
use crate::keybindings::KeybindingsManager;
use crate::menu_panel::{key_hint, menu_row, search_field_lines};
use crate::search_input::SearchInput;
use crate::theme::{Theme, ThemeColor};
use crate::Line;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthType {
    Oauth,
    ApiKey,
}

impl AuthType {
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            AuthType::Oauth => "subscription",
            AuthType::ApiKey => "api key",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthFlow {
    ApiKeyPrompt,
    TerminalFlow,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthStatusIndicator {
    pub style: AuthStatusStyle,
    pub label: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthStatusStyle {
    Success,
    Warning,
    Muted,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderRow {
    pub id: String,
    pub name: String,
    pub auth_type: AuthType,
    pub status: Option<AuthStatusIndicator>,
    pub flow: AuthFlow,
    pub configured: bool,
    pub available: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderAuthOutcome {
    Status(String),
    Error(String),
    Cancelled,
}

pub type ProviderRowsFuture = Pin<Box<dyn std::future::Future<Output = Vec<ProviderRow>> + Send>>;
pub type ProviderAuthFuture =
    Pin<Box<dyn std::future::Future<Output = ProviderAuthOutcome> + Send>>;

pub trait ProviderAuthCommands: Send + Sync {
    fn login_options(&self) -> ProviderRowsFuture;
    fn logout_options(&self) -> ProviderRowsFuture;
    fn login(&self, provider: &ProviderRow, api_key: Option<&str>) -> ProviderAuthFuture;
    fn login_on_panel(
        &self,
        provider: &ProviderRow,
        panel: crate::auth_panel::AuthPanelHandle,
    ) -> ProviderAuthFuture;
    fn logout(&self, provider: &ProviderRow) -> ProviderAuthFuture;
    fn anthropic_subscription_warning(&self) -> ProviderWarningFuture;
}

pub type ProviderWarningFuture =
    Pin<Box<dyn std::future::Future<Output = Option<&'static str>> + Send>>;

#[derive(Clone)]
pub struct ProviderAuthCommandsHandle(pub std::sync::Arc<dyn ProviderAuthCommands>);

impl std::fmt::Debug for ProviderAuthCommandsHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderAuthCommandsHandle").finish()
    }
}

pub const PRIME_INFERENCE_PROVIDER_ID: &str = "prime-inference";
pub const PRIME_INFERENCE_DEFAULT_MODEL_ID: &str = "z-ai/glm-5.3";

pub const OPENAI_CODEX_PROVIDER_ID: &str = "openai-codex";

pub const ANTHROPIC_PROVIDER_ID: &str = "anthropic";
pub const GITHUB_COPILOT_PROVIDER_ID: &str = "github-copilot";
pub const XAI_PROVIDER_ID: &str = "xai";

pub const SUBSCRIPTION_PROVIDER_IDS: [&str; 4] = [
    ANTHROPIC_PROVIDER_ID,
    GITHUB_COPILOT_PROVIDER_ID,
    OPENAI_CODEX_PROVIDER_ID,
    XAI_PROVIDER_ID,
];
const PREFERRED_VISIBLE_PROVIDERS: usize = 8;

const SEARCH_PLACEHOLDER: &str = "Search providers";

const NOT_AVAILABLE_LABEL: &str = "not available";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthSelectorAction {
    None,
    Cancel,
    Login {
        provider: ProviderRow,
        api_key: Option<String>,
    },
    LoginError {
        message: String,
    },
    Logout {
        provider: ProviderRow,
    },
}

enum Mode {
    List,
    Prompt {
        provider: ProviderRow,
        input: SearchInput,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthSelectorKind {
    Login,
    Logout,
}

pub struct ProviderAuthSelector {
    kind: AuthSelectorKind,
    mode: Mode,
    providers: Vec<ProviderRow>,
    filtered: Vec<usize>,
    selected: usize,
    search: SearchInput,
    visible: usize,
}

impl ProviderAuthSelector {
    #[must_use]
    pub fn new(kind: AuthSelectorKind, providers: Vec<ProviderRow>) -> Self {
        let mut selector = ProviderAuthSelector {
            kind,
            mode: Mode::List,
            providers,
            filtered: Vec::new(),
            selected: 0,
            search: SearchInput::new(),
            visible: PREFERRED_VISIBLE_PROVIDERS,
        };
        selector.refilter();
        selector
    }

    pub fn preselect_provider(&mut self, provider_id: &str) {
        if let Some(position) = self
            .filtered
            .iter()
            .position(|index| self.providers[*index].id == provider_id)
        {
            self.selected = position;
        }
    }

    fn title(&self) -> String {
        match &self.mode {
            Mode::Prompt { provider, .. } => format!("Login to {}", provider.name),
            Mode::List if self.is_logout() => "Saved Credentials".to_string(),
            Mode::List => "Providers".to_string(),
        }
    }

    fn subtitle(&self) -> String {
        if self.is_logout() && matches!(self.mode, Mode::List) {
            return "Choose a credential to remove.".to_string();
        }
        String::new()
    }

    fn refilter(&mut self) {
        let query = self.search.value().to_string();
        let rows: Vec<usize> = self
            .providers
            .iter()
            .enumerate()
            .map(|(index, _)| index)
            .collect();
        self.filtered = if query.is_empty() {
            rows
        } else {
            fuzzy_filter(&rows, &query, |index| {
                let provider = &self.providers[*index];
                format!(
                    "{} {} {}",
                    provider.name,
                    provider.id,
                    provider.auth_type.label()
                )
            })
        };
        self.selected = 0;
    }

    fn selected_row(&self) -> Option<ProviderRow> {
        self.filtered
            .get(self.selected)
            .map(|index| self.providers[*index].clone())
    }

    pub fn paste(&mut self, text: &str) {
        match &mut self.mode {
            Mode::Prompt { input, .. } => input.paste(text),
            Mode::List => {
                let previous = self.search.value().to_string();
                self.search.paste(text);
                if self.search.value() != previous {
                    self.refilter();
                }
            }
        }
    }

    pub fn handle_key(&mut self, key: &str, kb: &KeybindingsManager) -> AuthSelectorAction {
        if key == "ctrl+c" {
            return AuthSelectorAction::Cancel;
        }
        match &mut self.mode {
            Mode::Prompt { provider, input } => {
                if kb.matches(key, "tui.select.cancel") {
                    self.mode = Mode::List;
                    return AuthSelectorAction::None;
                }
                if kb.matches(key, "tui.select.confirm") {
                    let key_text = input.value().trim().to_string();
                    let provider = provider.clone();
                    if key_text.is_empty() {
                        return AuthSelectorAction::LoginError {
                            message: format!(
                                "Failed to save API key for {}: API key cannot be empty.",
                                provider.name
                            ),
                        };
                    }
                    self.mode = Mode::List;
                    return AuthSelectorAction::Login {
                        provider,
                        api_key: Some(key_text),
                    };
                }
                input.handle_key(key, kb);
                AuthSelectorAction::None
            }
            Mode::List => {
                if kb.matches(key, "tui.select.cancel") {
                    return AuthSelectorAction::Cancel;
                }
                if kb.matches(key, "tui.select.up") {
                    let count = self.filtered.len();
                    if count > 0 {
                        self.selected = if self.selected == 0 {
                            count - 1
                        } else {
                            self.selected - 1
                        };
                    }
                    return AuthSelectorAction::None;
                }
                if kb.matches(key, "tui.select.down") {
                    let count = self.filtered.len();
                    if count > 0 {
                        self.selected = (self.selected + 1) % count;
                    }
                    return AuthSelectorAction::None;
                }
                if kb.matches(key, "tui.select.pageUp") || kb.matches(key, "tui.select.pageDown") {
                    let direction = if kb.matches(key, "tui.select.pageUp") {
                        -(self.visible as isize)
                    } else {
                        self.visible as isize
                    };
                    if !self.filtered.is_empty() {
                        let target = self.selected as isize + direction;
                        self.selected = target.clamp(0, self.filtered.len() as isize - 1) as usize;
                    }
                    return AuthSelectorAction::None;
                }
                if kb.matches(key, "tui.select.confirm") {
                    return match self.selected_row() {
                        Some(provider) => {
                            if self.is_logout() {
                                AuthSelectorAction::Logout { provider }
                            } else {
                                match provider.flow {
                                    AuthFlow::ApiKeyPrompt => {
                                        self.mode = Mode::Prompt {
                                            provider,
                                            input: SearchInput::new(),
                                        };
                                        AuthSelectorAction::None
                                    }
                                    AuthFlow::TerminalFlow if !provider.available => {
                                        AuthSelectorAction::None
                                    }
                                    AuthFlow::TerminalFlow => AuthSelectorAction::Login {
                                        provider,
                                        api_key: None,
                                    },
                                }
                            }
                        }
                        None => AuthSelectorAction::None,
                    };
                }
                let previous = self.search.value().to_string();
                self.search.handle_key(key, kb);
                if self.search.value() != previous {
                    self.refilter();
                }
                AuthSelectorAction::None
            }
        }
    }

    fn is_logout(&self) -> bool {
        self.kind == AuthSelectorKind::Logout
    }

    pub fn render(&mut self, theme: &Theme, width: usize, kb: &KeybindingsManager) -> Vec<Line> {
        let mut lines: Vec<Line> = Vec::new();
        let framed = self.is_logout() || !matches!(self.mode, Mode::List);
        if framed {
            lines.push(vec![
                theme.fg_span(ThemeColor::BorderMuted, "─".repeat(width.max(1)))
            ]);
            lines.push(vec![
                theme.fg_span(ThemeColor::Muted, format!(" {}", self.title()))
            ]);
            if !self.subtitle().is_empty() {
                lines.push(vec![
                    theme.fg_span(ThemeColor::Muted, format!(" {}", self.subtitle()))
                ]);
            }
        }
        match &self.mode {
            Mode::Prompt { input, .. } => {
                lines.push(Vec::new());
                lines.push(vec![
                    crate::Span::raw(" ".to_string()),
                    theme.fg_span(ThemeColor::Text, "Enter API key:".to_string()),
                ]);
                lines.push(crate::menu_panel::login_field_row(
                    theme,
                    width,
                    input.value(),
                    input.cursor(),
                    true,
                    crate::auth_panel::PASTE_PLACEHOLDER,
                ));
                lines.push(Vec::new());
                lines.push(crate::auth_panel::auth_actions_row(
                    theme, width, kb, true, None,
                ));
                return lines;
            }
            Mode::List => {}
        }
        let mut search = search_field_lines(
            theme,
            width,
            self.search.value(),
            self.search.cursor(),
            false,
            SEARCH_PLACEHOLDER,
        );
        lines.append(&mut search);
        let count = self.filtered.len();
        let visible = self.visible.min(count.max(1));
        let start = if count > visible {
            self.selected
                .saturating_sub(visible / 2)
                .min(count - visible)
        } else {
            0
        };
        let end = (start + visible).min(count);
        for index in start..end {
            let Some(provider) = self.filtered.get(index).map(|i| &self.providers[*i]) else {
                continue;
            };
            let selected = index == self.selected;
            let label = format!("{} · {}", provider.name, provider.auth_type.label());
            let primary = if provider.available {
                vec![crate::Span::raw(label)]
            } else {
                vec![theme.fg_span(ThemeColor::Muted, label)]
            };
            let mut trailing: Vec<String> = provider
                .status
                .as_ref()
                .map(|status| vec![status.label.clone()])
                .unwrap_or_default();
            if !provider.available {
                trailing.push(NOT_AVAILABLE_LABEL.to_string());
            }
            let trailing_refs: Vec<crate::menu_panel::MenuSegment> = trailing
                .iter()
                .map(|segment| crate::menu_panel::MenuSegment::muted(segment))
                .collect();
            let row = menu_row(theme, width, primary, &trailing_refs, selected);
            lines.push(row);
        }
        if start > 0 || end < count {
            lines.push(vec![theme.fg_span(
                ThemeColor::Muted,
                format!("  ({}/{})", self.selected + 1, count),
            )]);
        }
        if count == 0 {
            let message = if self.providers.is_empty() {
                if self.is_logout() {
                    "No providers logged in. Use /login first."
                } else {
                    "No providers available"
                }
            } else {
                "No matching providers"
            };
            lines.push(vec![theme.fg_span(ThemeColor::Muted, message.to_string())]);
        }
        if count > 0 {
            if let Some(provider) = self.selected_row() {
                if let Some(status) = provider.status {
                    lines.push(Vec::new());
                    lines.push(vec![
                        theme.fg_span(ThemeColor::Muted, format!(" {}", status.label))
                    ]);
                }
            }
        }
        let hints = [
            key_hint(kb, &["tui.select.up", "tui.select.down"], "navigate"),
            key_hint(kb, &["tui.select.confirm"], "select"),
            key_hint(kb, &["tui.select.cancel"], "cancel"),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<String>>()
        .join("  ");
        lines.push(vec![theme.fg_span(ThemeColor::Muted, format!("  {hints}"))]);
        if framed {
            lines.push(vec![
                theme.fg_span(ThemeColor::Border, "─".repeat(width.max(1)))
            ]);
        } else {
            lines.push(Vec::new());
        }
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kb() -> KeybindingsManager {
        KeybindingsManager::new()
    }

    fn theme() -> Theme {
        crate::theme::Theme::builtin("prime", crate::theme::ColorMode::TrueColor)
    }

    fn anthropic() -> ProviderRow {
        ProviderRow {
            id: "anthropic".to_string(),
            name: "Anthropic".to_string(),
            auth_type: AuthType::Oauth,
            status: None,
            flow: AuthFlow::TerminalFlow,
            configured: false,
            available: false,
        }
    }

    fn codex() -> ProviderRow {
        ProviderRow {
            id: "openai-codex".to_string(),
            name: "ChatGPT Plus/Pro (Codex Subscription)".to_string(),
            auth_type: AuthType::Oauth,
            status: None,
            flow: AuthFlow::TerminalFlow,
            configured: false,
            available: true,
        }
    }

    fn openai() -> ProviderRow {
        ProviderRow {
            id: "openai".to_string(),
            name: "OpenAI".to_string(),
            auth_type: AuthType::ApiKey,
            status: Some(AuthStatusIndicator {
                style: AuthStatusStyle::Success,
                label: "configured".to_string(),
            }),
            flow: AuthFlow::ApiKeyPrompt,
            configured: true,
            available: true,
        }
    }

    fn linear() -> ProviderRow {
        ProviderRow {
            id: "mcp:linear".to_string(),
            name: "Linear".to_string(),
            auth_type: AuthType::Oauth,
            status: None,
            flow: AuthFlow::TerminalFlow,
            configured: false,
            available: true,
        }
    }

    #[test]
    fn left_and_right_always_edit_the_search() {
        let mut selector =
            ProviderAuthSelector::new(AuthSelectorKind::Login, vec![anthropic(), linear()]);
        assert_eq!(selector.search.value(), "");
        selector.handle_key("right", &kb());
        selector.handle_key("left", &kb());
        assert_eq!(selector.search.value(), "", "the empty filter stays empty");
        assert_eq!(
            selector.filtered.len(),
            2,
            "every row stays in the one list"
        );
        selector.handle_key("l", &kb());
        selector.handle_key("right", &kb());
        assert_eq!(selector.search.value(), "l");
    }

    #[test]
    fn a_paste_filters_the_provider_list() {
        let mut selector =
            ProviderAuthSelector::new(AuthSelectorKind::Login, vec![openai(), anthropic()]);
        selector.paste("open");
        assert_eq!(selector.search.value(), "open");
        assert_eq!(selector.filtered.len(), 1);
    }

    #[test]
    fn a_paste_types_into_the_api_key_prompt() {
        let mut selector = ProviderAuthSelector::new(AuthSelectorKind::Login, vec![openai()]);
        assert_eq!(
            selector.handle_key("enter", &kb()),
            AuthSelectorAction::None
        );
        selector.paste("sk-secret");
        match selector.handle_key("enter", &kb()) {
            AuthSelectorAction::Login { api_key, .. } => {
                assert_eq!(api_key.as_deref(), Some("sk-secret"));
            }
            other => panic!("expected a login submit, got {other:?}"),
        }
    }

    #[test]
    fn enter_on_an_api_key_row_opens_the_prompt() {
        let mut selector =
            ProviderAuthSelector::new(AuthSelectorKind::Login, vec![openai(), anthropic()]);
        assert_eq!(
            selector.handle_key("enter", &kb()),
            AuthSelectorAction::None
        );
        selector.handle_key("k", &kb());
        selector.handle_key("e", &kb());
        selector.handle_key("y", &kb());
        match selector.handle_key("enter", &kb()) {
            AuthSelectorAction::Login { api_key, provider } => {
                assert_eq!(api_key.as_deref(), Some("key"));
                assert_eq!(provider.id, "openai");
            }
            other => panic!("expected a login submit, got {other:?}"),
        }
    }

    #[test]
    fn an_empty_prompted_key_answers_the_ts_error() {
        let mut selector = ProviderAuthSelector::new(AuthSelectorKind::Login, vec![openai()]);
        selector.handle_key("enter", &kb());
        assert_eq!(
            selector.handle_key("enter", &kb()),
            AuthSelectorAction::LoginError {
                message: "Failed to save API key for OpenAI: API key cannot be empty.".to_string()
            }
        );
    }

    #[test]
    fn enter_on_a_terminal_flow_row_hands_the_flow_over() {
        let mut selector = ProviderAuthSelector::new(AuthSelectorKind::Login, vec![linear()]);
        assert_eq!(
            selector.handle_key("enter", &kb()),
            AuthSelectorAction::Login {
                provider: linear(),
                api_key: None,
            }
        );
    }

    #[test]
    fn enter_on_an_unavailable_row_is_inert() {
        let mut selector = ProviderAuthSelector::new(AuthSelectorKind::Login, vec![anthropic()]);
        assert_eq!(
            selector.handle_key("enter", &kb()),
            AuthSelectorAction::None
        );
        assert_eq!(
            selector.handle_key("ctrl+c", &kb()),
            AuthSelectorAction::Cancel,
            "the cancel keys still close the selector"
        );
    }

    #[test]
    fn the_panel_marks_unavailable_rows_before_selection() {
        let codex_signed_in = ProviderRow {
            status: Some(AuthStatusIndicator {
                style: AuthStatusStyle::Success,
                label: "configured".to_string(),
            }),
            ..codex()
        };
        let mut selector =
            ProviderAuthSelector::new(AuthSelectorKind::Login, vec![codex_signed_in, anthropic()]);
        let rows = selector.render(&theme(), 80, &kb());
        let plain = |line: &crate::Line| {
            line.iter()
                .map(|span| span.content.clone())
                .collect::<String>()
        };
        let text: Vec<String> = rows.iter().map(plain).collect();
        assert!(text.iter().any(|row| {
            row.contains("ChatGPT Plus/Pro (Codex Subscription) · subscription")
                && row.contains("configured")
                && !row.contains("not available")
        }));
        let unavailable_row = rows
            .iter()
            .find(|line| plain(line).contains("Anthropic · subscription"))
            .expect("the unavailable row renders");
        assert!(
            plain(unavailable_row).contains("not available"),
            "the annotation rides the trailing cluster: {:?}",
            plain(unavailable_row)
        );
        let name_span = unavailable_row
            .iter()
            .find(|span| span.content.contains("Anthropic"))
            .expect("the unavailable primary carries the name");
        assert!(
            name_span.style.fg.is_some(),
            "the unavailable primary is dimmed (themed), not raw"
        );
        let available_row = rows
            .iter()
            .find(|line| {
                plain(line).contains("ChatGPT Plus/Pro (Codex Subscription) · subscription")
            })
            .expect("the signed-in row renders");
        let name_span = available_row
            .iter()
            .find(|span| span.content.contains("Codex Subscription"))
            .expect("the available primary carries the name");
        assert!(
            name_span.style.fg.is_none(),
            "the available primary is not dimmed"
        );
    }

    #[test]
    fn the_search_filters_over_name_id_and_type() {
        let mut selector =
            ProviderAuthSelector::new(AuthSelectorKind::Login, vec![openai(), anthropic()]);
        for ch in "linear".chars() {
            selector.handle_key(ch.to_string().as_str(), &kb());
        }
        assert!(selector.filtered.is_empty(), "no provider matches");
        for _ in 0.."linear".len() {
            selector.handle_key("backspace", &kb());
        }
        for ch in "openai".chars() {
            selector.handle_key(ch.to_string().as_str(), &kb());
        }
        assert_eq!(selector.filtered.len(), 1);
        assert_eq!(
            selector.handle_key("enter", &kb()),
            AuthSelectorAction::None,
            "the prompt opens on the api-key row"
        );
    }

    #[test]
    fn the_panel_renders_the_ts_chrome() {
        let mut selector =
            ProviderAuthSelector::new(AuthSelectorKind::Login, vec![openai(), linear()]);
        selector.render(&theme(), 80, &kb());
        let rows = selector.render(&theme(), 80, &kb());
        let text = rows
            .iter()
            .map(|line| {
                line.iter()
                    .map(|span| span.content.clone())
                    .collect::<String>()
            })
            .collect::<Vec<_>>();
        assert!(
            text[0].starts_with('─'),
            "the search field's top rule opens the frame: {text:?}"
        );
        assert!(
            text[1].contains("Search providers"),
            "the placeholder row rides directly under the top rule: {text:?}"
        );
        assert!(
            text[2].starts_with('─'),
            "the search field's bottom rule follows: {text:?}"
        );
        assert!(
            !text.iter().any(|row| row.trim() == "Providers"),
            "no title row rides the login menu: {text:?}"
        );
        assert!(!text
            .iter()
            .any(|row| row.contains("Connect with a subscription or API key.")));
        assert!(!text.iter().any(|row| row.contains("MCP Connections")));
        assert!(text.iter().any(|row| row.contains("OpenAI · api key")));
        assert!(
            !text.iter().any(|row| row.contains("tabs")),
            "no tab hint rides the panel: {text:?}"
        );
        assert_eq!(rows.last(), Some(&Vec::new()), "one blank under the hint");
        let hint_index = text
            .iter()
            .position(|row| row.contains("\u{2191}/\u{2193} navigate"))
            .expect("the hint row");
        assert_eq!(
            hint_index,
            text.len() - 2,
            "the hint is the last content row: {text:?}"
        );
    }

    #[test]
    fn the_logout_selector_renders_the_ts_chrome() {
        let mut selector = ProviderAuthSelector::new(AuthSelectorKind::Logout, vec![openai()]);
        let rows = selector.render(&theme(), 80, &kb());
        let text = rows
            .iter()
            .map(|line| {
                line.iter()
                    .map(|span| span.content.clone())
                    .collect::<String>()
            })
            .collect::<Vec<_>>();
        assert!(text.iter().any(|row| row.contains("Saved Credentials")));
        assert!(text
            .iter()
            .any(|row| row.contains("Choose a credential to remove.")));
        assert_eq!(
            selector.handle_key("enter", &kb()),
            AuthSelectorAction::Logout { provider: openai() }
        );
    }

    #[test]
    fn the_api_key_prompt_renders_the_ts_login_dialog_frame() {
        let mut selector = ProviderAuthSelector::new(AuthSelectorKind::Login, vec![openai()]);
        selector.handle_key("enter", &kb());
        let rows = selector.render(&theme(), 80, &kb());
        let text = rows
            .iter()
            .map(|line| {
                line.iter()
                    .map(|span| span.content.clone())
                    .collect::<String>()
            })
            .collect::<Vec<_>>();
        assert!(
            text[0].chars().all(|c| c == '\u{2500}'),
            "the borderMuted rule opens the prompt: {text:?}"
        );
        assert_eq!(text[1], " Login to OpenAI", "the muted one-space title");
        assert_eq!(text[2], "", "the startContent blank");
        assert_eq!(
            text[3], " Enter API key:",
            "the text-coloured section title"
        );
        assert!(
            text[4].starts_with(" > "),
            "the plain `> ` field rides its own row: {text:?}"
        );
        assert!(text[4].contains("Paste value"));
        assert_eq!(text[5], "", "the blank between the field and the actions");
        // The copy key renders with the host platform's `alt` label
        // (macOS: Option, elsewhere: Alt).
        assert_eq!(
            text[6],
            format!(
                " Enter submit  {}+C copy  Esc/Ctrl+C cancel",
                crate::keybindings::host_alt_label()
            ),
            "the TS auth-actions row: {text:?}"
        );
        assert_eq!(text.len(), 7, "no bottom rule rides the prompt: {text:?}");
        assert!(
            !text.iter().any(|row| row.contains("Sign In")),
            "no raw Sign In title: {text:?}"
        );
    }

    #[test]
    fn the_empty_login_list_renders_the_ts_empty_message() {
        let mut selector = ProviderAuthSelector::new(AuthSelectorKind::Login, Vec::new());
        let rows = selector.render(&theme(), 80, &kb());
        let text = rows
            .iter()
            .map(|line| {
                line.iter()
                    .map(|span| span.content.clone())
                    .collect::<String>()
            })
            .collect::<Vec<_>>();
        assert!(text
            .iter()
            .any(|row| row.contains("No providers available")));
    }
}
