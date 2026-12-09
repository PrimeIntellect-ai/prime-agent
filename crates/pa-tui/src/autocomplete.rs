use std::collections::{HashMap, HashSet};

use crate::fuzzy::fuzzy_filter;
use crate::path_token::{self, PathToken, Quoting};
use crate::width::str_width;
use crate::{Line, Span};
use pa_types::slash_commands::SlashCommandRegistry;

mod file_index;
mod fuzzy_file_search;
pub use fuzzy_file_search::FileSearch;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionItem {
    pub value: String,
    pub label: String,
    pub description: Option<String>,
    pub argument_hint: Option<String>,
    pub source_tag: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SuggestionKind {
    SlashCommand,
    File,
    Emoji,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Suggestions {
    pub prefix: String,
    pub kind: Option<SuggestionKind>,
    pub items: Vec<CompletionItem>,
}

#[derive(Debug)]
pub enum SuggestionLookup {
    Ready(Suggestions),
    Searching(FileSearch),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionResult {
    pub lines: Vec<String>,
    pub cursor_line: usize,
    pub cursor_col: usize,
}

pub trait AutocompleteProvider: Send {
    fn get_suggestions(
        &self,
        lines: &[String],
        cursor_line: usize,
        cursor_col: usize,
        force: bool,
    ) -> Option<SuggestionLookup>;
    fn apply_completion(
        &self,
        lines: &[String],
        cursor_line: usize,
        cursor_col: usize,
        item: &CompletionItem,
    ) -> CompletionResult;
    fn should_trigger_file_completion(
        &self,
        _lines: &[String],
        _cursor_line: usize,
        _cursor_col: usize,
    ) -> bool {
        true
    }
    fn set_hidden_commands(&mut self, _hidden: std::collections::HashSet<String>) {}
    fn set_skill_commands(&mut self, _skills: Vec<SlashCommandEntry>) {}
    fn set_argument_completions(&mut self, _command: &'static str, _items: Vec<CompletionItem>) {}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlashKind {
    Name,
    Argument,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlashContext {
    pub kind: SlashKind,
    pub prefix: String,
    pub command_name: Option<String>,
    pub at_prompt_start: bool,
}

#[must_use]
pub fn get_slash_command_context(
    lines: &[String],
    cursor_line: usize,
    cursor_col: usize,
) -> Option<SlashContext> {
    let line: Vec<char> = lines.get(cursor_line)?.chars().collect();
    let before: Vec<char> = line[..cursor_col.min(line.len())].to_vec();
    let trimmed_start: String = before.iter().skip_while(|c| c.is_whitespace()).collect();
    if cursor_line == 0 && trimmed_start.starts_with('/') {
        let trimmed: Vec<char> = trimmed_start.chars().collect();
        let separator_index = trimmed.iter().position(|c| *c == ' ' || *c == '\t');
        let command_token: Vec<char> = match separator_index {
            Some(index) => trimmed[..index].to_vec(),
            None => trimmed.clone(),
        };
        if command_token[1..].contains(&'/') {
            return None;
        }
        return match separator_index {
            None => Some(SlashContext {
                kind: SlashKind::Name,
                prefix: command_token.iter().collect(),
                command_name: None,
                at_prompt_start: true,
            }),
            Some(index) => {
                let command_name: String = command_token[1..].iter().collect();
                if command_name.is_empty() {
                    return None;
                }
                Some(SlashContext {
                    kind: SlashKind::Argument,
                    prefix: trimmed[index + 1..].iter().collect(),
                    command_name: Some(command_name),
                    at_prompt_start: true,
                })
            }
        };
    }
    let token_start = before
        .iter()
        .rposition(|c| *c == ' ' || *c == '\t')
        .map_or(0, |index| index + 1);
    let prefix: String = before[token_start..].iter().collect();
    if !prefix.starts_with('/') || prefix.chars().skip(1).any(|c| c == '/') {
        return None;
    }
    Some(SlashContext {
        kind: SlashKind::Name,
        prefix,
        command_name: None,
        at_prompt_start: false,
    })
}

fn expand_home_path(path: &str) -> String {
    if let Some(rest) = path.strip_prefix("~/") {
        let home = home_dir();
        let expanded = home.join(rest);
        if path.ends_with('/') && !expanded.to_string_lossy().ends_with('/') {
            expanded.to_string_lossy().to_string() + "/"
        } else {
            expanded.to_string_lossy().to_string()
        }
    } else if path == "~" {
        home_dir().to_string_lossy().to_string()
    } else {
        path.to_string()
    }
}

/// The home directory (`HOME`, else the Windows profile chain).
fn home_dir() -> std::path::PathBuf {
    pa_types::platform::home_dir().unwrap_or_default()
}

fn extract_path_token(text: &[char], force_extract: bool) -> Option<PathToken> {
    let token = path_token::path_token_before(text);
    let path = &token.path;
    let wanted = force_extract
        || token.quoting.quote().is_some()
        || path.contains('/')
        || path.starts_with('.')
        || (path.is_empty() && text.last() == Some(&' '));
    wanted.then_some(token)
}

/// A completion value: the path in the typed token's quoting (TS `buildCompletionValue`).
fn build_completion_value(path: &str, is_at_prefix: bool, quoting: Quoting) -> String {
    let prefix = if is_at_prefix { "@" } else { "" };
    format!("{prefix}{}", quoting.render(path, is_at_prefix))
}

#[derive(Debug, Clone)]
pub struct AutocompleteState {
    pub items: Vec<CompletionItem>,
    pub selected_index: usize,
    pub max_visible: usize,
    pub kind: Option<SuggestionKind>,
    pub forced: bool,
}

impl AutocompleteState {
    #[must_use]
    pub fn new(
        items: Vec<CompletionItem>,
        max_visible: usize,
        kind: Option<SuggestionKind>,
    ) -> Self {
        Self {
            items,
            selected_index: 0,
            max_visible: max_visible.clamp(3, 20),
            kind,
            forced: false,
        }
    }

    pub fn set_selected_index(&mut self, index: usize) {
        if !self.items.is_empty() {
            self.selected_index = index.min(self.items.len() - 1);
        }
    }

    pub fn move_up(&mut self) {
        if self.items.is_empty() {
            return;
        }
        self.selected_index = if self.selected_index == 0 {
            self.items.len() - 1
        } else {
            self.selected_index - 1
        };
    }

    pub fn move_down(&mut self) {
        if self.items.is_empty() {
            return;
        }
        self.selected_index = if self.selected_index == self.items.len() - 1 {
            0
        } else {
            self.selected_index + 1
        };
    }

    #[must_use]
    pub fn selected_item(&self) -> Option<CompletionItem> {
        self.items.get(self.selected_index).cloned()
    }

    #[must_use]
    pub fn best_match_index(&self, prefix: &str) -> Option<usize> {
        if prefix.is_empty() {
            return None;
        }
        let mut first_prefix = None;
        for (i, item) in self.items.iter().enumerate() {
            if item.value == prefix {
                return Some(i);
            }
            if first_prefix.is_none() && item.value.starts_with(prefix) {
                first_prefix = Some(i);
            }
        }
        first_prefix
    }

    #[must_use]
    pub fn render(&self, theme: &crate::theme::Theme, width: usize) -> Vec<Line> {
        if self.items.is_empty() {
            return vec![crate::menu_panel::no_match_row(
                theme,
                width,
                "No matching commands",
            )];
        }
        let start = self
            .selected_index
            .saturating_sub(self.max_visible / 2)
            .min(self.items.len().saturating_sub(self.max_visible));
        let end = (start + self.max_visible).min(self.items.len());
        let mut lines: Vec<Line> = Vec::new();
        for (index, item) in self.items[start..end].iter().enumerate() {
            let index = start + index;
            let selected = index == self.selected_index;
            let mut trailing = Vec::new();
            if let Some(hint) = item.argument_hint.as_deref() {
                trailing.push(crate::menu_panel::MenuSegment::muted(hint));
            }
            if let Some(tag) = item.source_tag.as_deref() {
                trailing.push(crate::menu_panel::MenuSegment::muted(tag));
            }
            lines.push(crate::menu_panel::menu_row(
                theme,
                width,
                vec![Span::raw(item.label.clone())],
                &trailing,
                selected,
            ));
        }
        if start > 0 || end < self.items.len() {
            lines.push(crate::menu_panel::scroll_row(
                theme,
                width,
                self.selected_index + 1,
                self.items.len(),
            ));
        }
        if let Some(description) = self
            .items
            .get(self.selected_index)
            .and_then(|item| item.description.as_deref())
            .filter(|d| !d.trim().is_empty())
        {
            let indent = if width >= 4 { "  " } else { "" };
            let content_width = (width.saturating_sub(str_width(indent) + 2)).max(1);
            lines.push(Vec::new());
            for line in crate::width::wrap_text(description, content_width) {
                let text: String = line.iter().map(|s| s.content.as_str()).collect();
                lines.push(vec![
                    Span::raw(indent.to_string()),
                    theme.fg_span(crate::theme::ThemeColor::Muted, format!("{text} ")),
                ]);
            }
        }
        lines
    }
}

pub struct PathCompletionProvider {
    pub base: std::path::PathBuf,
}

impl PathCompletionProvider {
    fn file_suggestions(&self, token: &PathToken) -> Vec<CompletionItem> {
        let raw_prefix = token.path.as_str();
        let expanded_prefix = expand_home_path(raw_prefix);
        let is_root_prefix = raw_prefix.is_empty()
            || raw_prefix == "./"
            || raw_prefix == "../"
            || raw_prefix == "~"
            || raw_prefix == "~/"
            || raw_prefix == "/"
            || (token.at && raw_prefix.is_empty());
        let (search_dir, search_prefix): (std::path::PathBuf, String) =
            if is_root_prefix || raw_prefix.ends_with('/') {
                let dir = if raw_prefix.starts_with('~') || expanded_prefix.starts_with('/') {
                    std::path::PathBuf::from(&expanded_prefix)
                } else {
                    self.base.join(&expanded_prefix)
                };
                (dir, String::new())
            } else {
                let file = expanded_prefix
                    .rsplit('/')
                    .next()
                    .unwrap_or_default()
                    .to_string();
                let raw_dir = match expanded_prefix.rfind('/') {
                    Some(index) if index > 0 => std::path::PathBuf::from(&expanded_prefix[..index]),
                    Some(_) => std::path::PathBuf::from("/"),
                    None => self.base.clone(),
                };
                let dir = if raw_prefix.starts_with('~')
                    || raw_prefix.starts_with('/')
                    || raw_dir.is_absolute()
                {
                    raw_dir
                } else {
                    self.base.join(raw_dir)
                };
                (dir, file)
            };
        let anchor = raw_prefix.rsplit('/').next().unwrap_or_default();
        let dot_anchor = anchor.starts_with('.');
        let Ok(entries) = std::fs::read_dir(&search_dir) else {
            return Vec::new();
        };
        let lower_search = search_prefix.to_lowercase();
        let mut suggestions = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if !name.to_lowercase().starts_with(&lower_search) {
                continue;
            }
            if name.starts_with('.') && !dot_anchor {
                continue;
            }
            let full_path = entry.path();
            let is_directory = full_path.is_dir();
            let relative_path = display_relative_path(raw_prefix, &name);
            let path_value = if is_directory {
                format!("{relative_path}/")
            } else {
                relative_path
            };
            let value = build_completion_value(&path_value, token.at, token.quoting);
            suggestions.push(CompletionItem {
                value,
                source_tag: None,
                label: if is_directory {
                    format!("{name}/")
                } else {
                    name
                },
                description: None,
                argument_hint: None,
            });
        }
        suggestions.sort_by(|a, b| {
            let a_dir = a.value.ends_with('/');
            let b_dir = b.value.ends_with('/');
            match (a_dir, b_dir) {
                (true, false) => std::cmp::Ordering::Less,
                (false, true) => std::cmp::Ordering::Greater,
                _ => a.label.to_lowercase().cmp(&b.label.to_lowercase()),
            }
        });
        suggestions
    }
}

fn display_relative_path(display_prefix: &str, name: &str) -> String {
    if display_prefix.ends_with('/') {
        format!("{display_prefix}{name}")
    } else if display_prefix.contains('/') {
        if let Some(dir) = display_prefix.rsplit_once('/').map(|(dir, _)| dir) {
            if display_prefix.starts_with("~/") {
                if dir == "~" {
                    format!("~/{name}")
                } else {
                    format!("{dir}/{name}")
                }
            } else if display_prefix.starts_with('/') {
                if dir.is_empty() {
                    format!("/{name}")
                } else {
                    format!("{dir}/{name}")
                }
            } else {
                format!("{dir}/{name}")
            }
        } else {
            name.to_string()
        }
    } else if display_prefix.starts_with('~') {
        format!("~/{name}")
    } else {
        name.to_string()
    }
}

/// Apply a file/path completion: replace the typed token (it ends at the cursor) with the
/// item value, adjusting for quoted tokens, directories, and the `@` branch's trailing space.
fn apply_file_completion(
    lines: &[String],
    cursor_line: usize,
    cursor_col: usize,
    item: &CompletionItem,
    token: &PathToken,
) -> CompletionResult {
    let line: Vec<char> = lines[cursor_line].chars().collect();
    let before_prefix: String = line[..token.start].iter().collect();
    let after_cursor: String = line[cursor_col.min(line.len())..].iter().collect();
    // The typed token's closing quote after the cursor belongs to the replaced token, whatever
    // quote the item renders.
    let adjusted_after_cursor = match token.quoting.quote() {
        Some(quote)
            if after_cursor.starts_with(quote)
                && path_token::closes_quote(line.get(cursor_col + 1), token.at) =>
        {
            after_cursor.chars().skip(1).collect()
        }
        _ => after_cursor,
    };
    let is_directory = item.label.ends_with('/');
    let suffix = if token.at && !is_directory { " " } else { "" };
    let cursor_offset = if is_directory && item.value.ends_with(['"', '\'']) {
        item.value.chars().count() - 1
    } else {
        item.value.chars().count()
    };
    let new_line = format!(
        "{before_prefix}{}{suffix}{adjusted_after_cursor}",
        item.value
    );
    let mut new_lines = lines.to_vec();
    new_lines[cursor_line] = new_line;
    CompletionResult {
        lines: new_lines,
        cursor_line,
        cursor_col: before_prefix.chars().count() + cursor_offset + suffix.chars().count(),
    }
}

#[derive(Debug, Clone)]
pub struct SlashCommandEntry {
    pub name: String,
    pub aliases: Vec<String>,
    pub description: Option<String>,
    pub argument_hint: Option<String>,
    pub takes_argument: bool,
    pub source_tag: Option<String>,
}

impl SlashCommandEntry {
    fn search_text(&self) -> String {
        let mut text = self.name.clone();
        for alias in &self.aliases {
            text.push(' ');
            text.push_str(alias);
        }
        text
    }
}

fn autocomplete_source_tag(source_info: &serde_json::Value) -> Option<String> {
    if source_info.is_null() {
        return None;
    }
    let scope_prefix = match source_info.get("scope").and_then(serde_json::Value::as_str) {
        Some("user") => "user",
        Some("project") => "project",
        _ => "temporary",
    };
    let source = source_info
        .get("source")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    if source == "builtin" {
        return Some("builtin".to_string());
    }
    if source == "auto" || source == "local" || source == "cli" {
        return Some(scope_prefix.to_string());
    }
    if let Some(spec) = source.strip_prefix("npm:") {
        return Some(format!("{scope_prefix}:npm:{spec}"));
    }
    Some(scope_prefix.to_string())
}

fn autocomplete_source_label(source_info: &serde_json::Value) -> Option<String> {
    autocomplete_source_tag(source_info).map(|tag| format!("#{tag}"))
}

pub const SKILL_ARGUMENT_HINT: &str = "your request";

pub fn skill_command_entries(commands: &serde_json::Value) -> Vec<SlashCommandEntry> {
    let Some(entries) = commands
        .get("commands")
        .and_then(serde_json::Value::as_array)
    else {
        return Vec::new();
    };
    entries
        .iter()
        .filter(|entry| entry.get("source").and_then(serde_json::Value::as_str) == Some("skill"))
        .filter_map(|entry| {
            let name = entry.get("name").and_then(serde_json::Value::as_str)?;
            Some(SlashCommandEntry {
                name: name.to_string(),
                aliases: Vec::new(),
                description: entry
                    .get("description")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string),
                argument_hint: Some(SKILL_ARGUMENT_HINT.to_string()),
                takes_argument: true,
                source_tag: entry.get("sourceInfo").and_then(autocomplete_source_label),
            })
        })
        .collect()
}

pub struct CombinedAutocompleteProvider {
    commands: Vec<SlashCommandEntry>,
    skill_commands: Vec<SlashCommandEntry>,
    hidden: std::collections::HashSet<String>,
    arguments: std::collections::HashMap<&'static str, Vec<CompletionItem>>,
    paths: PathCompletionProvider,
    file_index: file_index::FileIndex,
}

impl CombinedAutocompleteProvider {
    #[must_use]
    pub fn builtin_entries() -> Vec<SlashCommandEntry> {
        SlashCommandRegistry::builtin()
            .all()
            .iter()
            .map(|command| SlashCommandEntry {
                name: command.name.to_string(),
                aliases: command.aliases.iter().map(ToString::to_string).collect(),
                description: Some(command.description.to_string()),
                argument_hint: command.argument_hint.map(str::to_string),
                takes_argument: command.takes_argument,
                source_tag: None,
            })
            .collect()
    }

    #[must_use]
    pub fn from_registry(base: std::path::PathBuf) -> Self {
        Self::new(Self::builtin_entries(), base)
    }

    #[must_use]
    pub fn new(commands: Vec<SlashCommandEntry>, base: std::path::PathBuf) -> Self {
        Self {
            commands,
            skill_commands: Vec::new(),
            hidden: HashSet::default(),
            arguments: HashMap::default(),
            paths: PathCompletionProvider { base },
            file_index: file_index::FileIndex::new(),
        }
    }

    pub fn start_file_index(&self) {
        self.file_index.start_build(&self.paths.base);
    }

    pub fn set_hidden_commands(&mut self, hidden: std::collections::HashSet<String>) {
        self.hidden = hidden;
    }

    pub fn set_skill_commands(&mut self, skills: Vec<SlashCommandEntry>) {
        self.skill_commands = skills;
    }

    pub fn set_argument_completions(&mut self, command: &'static str, items: Vec<CompletionItem>) {
        self.arguments.insert(command, items);
    }

    fn slash_suggestions(&self, prefix: &str) -> Vec<CompletionItem> {
        let query = prefix.strip_prefix('/').unwrap_or(prefix);
        let commands: Vec<&SlashCommandEntry> = self
            .commands
            .iter()
            .chain(self.skill_commands.iter())
            .filter(|command| !self.hidden.contains(&command.name))
            .collect();
        let scored = fuzzy_filter(&commands, query, |command| command.search_text());
        scored
            .into_iter()
            .map(|command| CompletionItem {
                value: command.name.clone(),
                label: command.name.clone(),
                description: command.description.clone(),
                argument_hint: command.argument_hint.clone(),
                source_tag: command.source_tag.clone(),
            })
            .collect()
    }

    fn apply_slash_completion(
        &self,
        lines: &[String],
        cursor_line: usize,
        cursor_col: usize,
        item: &CompletionItem,
        prefix: &str,
    ) -> CompletionResult {
        let line: Vec<char> = lines[cursor_line].chars().collect();
        let prefix_len = prefix.chars().count();
        let before_prefix: String = line[..cursor_col.saturating_sub(prefix_len).min(line.len())]
            .iter()
            .collect();
        let after_cursor: String = line[cursor_col.min(line.len())..].iter().collect();
        let is_quoted_prefix = prefix.starts_with('"') || prefix.starts_with("@\"");
        let has_leading_quote_after_cursor = after_cursor.starts_with('"');
        let has_trailing_quote_in_item = item.value.ends_with('"');
        let adjusted_after_cursor =
            if is_quoted_prefix && has_trailing_quote_in_item && has_leading_quote_after_cursor {
                after_cursor.chars().skip(1).collect::<String>()
            } else {
                after_cursor
            };
        let takes_argument = self
            .commands
            .iter()
            .chain(self.skill_commands.iter())
            .find(|command| command.name == item.value)
            .is_some_and(|command| command.takes_argument);
        let has_separator_after_cursor =
            adjusted_after_cursor.starts_with(' ') || adjusted_after_cursor.starts_with('\t');
        let separator = if !takes_argument || has_separator_after_cursor {
            ""
        } else {
            " "
        };
        let new_line = format!(
            "{before_prefix}/{}{separator}{adjusted_after_cursor}",
            item.value
        );
        let mut new_lines = lines.to_vec();
        new_lines[cursor_line] = new_line;
        CompletionResult {
            lines: new_lines,
            cursor_line,
            cursor_col: before_prefix.chars().count()
                + item.value.chars().count()
                + if takes_argument { 2 } else { 1 },
        }
    }
}

impl AutocompleteProvider for CombinedAutocompleteProvider {
    fn set_hidden_commands(&mut self, hidden: std::collections::HashSet<String>) {
        self.hidden = hidden;
    }

    fn set_skill_commands(&mut self, skills: Vec<SlashCommandEntry>) {
        CombinedAutocompleteProvider::set_skill_commands(self, skills);
    }

    fn set_argument_completions(&mut self, command: &'static str, items: Vec<CompletionItem>) {
        CombinedAutocompleteProvider::set_argument_completions(self, command, items);
    }

    fn get_suggestions(
        &self,
        lines: &[String],
        cursor_line: usize,
        cursor_col: usize,
        force: bool,
    ) -> Option<SuggestionLookup> {
        let line: Vec<char> = lines.get(cursor_line)?.chars().collect();
        let before: Vec<char> = line[..cursor_col.min(line.len())].to_vec();
        if let Some(token) = path_token::at_token_before(&before, line.get(cursor_col)) {
            return fuzzy_file_search::lookup(&self.paths.base, &self.file_index, token);
        }
        if !force {
            if let Some(context) = get_slash_command_context(lines, cursor_line, cursor_col) {
                match context.kind {
                    SlashKind::Name => {
                        let items = self.slash_suggestions(&context.prefix);
                        if items.is_empty() {
                            return None;
                        }
                        return Some(SuggestionLookup::Ready(Suggestions {
                            prefix: context.prefix,
                            kind: Some(SuggestionKind::SlashCommand),
                            items,
                        }));
                    }
                    SlashKind::Argument => {
                        let command = context.command_name.as_deref()?;
                        let items = self.arguments.get(command)?;
                        let term = context.prefix.trim().to_lowercase();
                        let matches: Vec<CompletionItem> = items
                            .iter()
                            .filter(|item| term.is_empty() || item.value.starts_with(&term))
                            .cloned()
                            .collect();
                        if matches.is_empty() {
                            return None;
                        }
                        return Some(SuggestionLookup::Ready(Suggestions {
                            prefix: context.prefix.clone(),
                            kind: Some(SuggestionKind::SlashCommand),
                            items: matches,
                        }));
                    }
                }
            }
        }
        let token = extract_path_token(&before, force)?;
        let items = self.paths.file_suggestions(&token);
        if items.is_empty() {
            return None;
        }
        Some(SuggestionLookup::Ready(Suggestions {
            prefix: token.text,
            kind: Some(SuggestionKind::File),
            items,
        }))
    }

    /// Replace the token at the cursor as the current text reads, never as the lookup that
    /// built the menu read it (typing runs ahead of an open menu): the `@` token, else a
    /// `/name` token or a command's argument, else the path token — `get_suggestions`'
    /// extraction order.
    fn apply_completion(
        &self,
        lines: &[String],
        cursor_line: usize,
        cursor_col: usize,
        item: &CompletionItem,
    ) -> CompletionResult {
        let line: Vec<char> = lines[cursor_line].chars().collect();
        let before = &line[..cursor_col.min(line.len())];
        if let Some(token) = path_token::at_token_before(before, line.get(cursor_col)) {
            return apply_file_completion(lines, cursor_line, cursor_col, item, &token);
        }
        if let Some(context) = get_slash_command_context(lines, cursor_line, cursor_col) {
            if context.kind == SlashKind::Name
                && self
                    .commands
                    .iter()
                    .chain(self.skill_commands.iter())
                    .any(|command| command.name == item.value)
            {
                return self.apply_slash_completion(
                    lines,
                    cursor_line,
                    cursor_col,
                    item,
                    &context.prefix,
                );
            }
            // An argument item replaces the whole typed argument, as `get_suggestions` matched
            // it against the trimmed argument text.
            if context.kind == SlashKind::Argument
                && context
                    .command_name
                    .as_deref()
                    .and_then(|command| self.arguments.get(command))
                    .is_some_and(|items| items.iter().any(|argument| argument.value == item.value))
            {
                // The argument is plain text, so its replacement token is bare.
                let start = cursor_col
                    .min(line.len())
                    .saturating_sub(context.prefix.chars().count());
                let token = path_token::bare_token(&context.prefix, start);
                return apply_file_completion(lines, cursor_line, cursor_col, item, &token);
            }
        }
        let token = path_token::path_token_before(before);
        apply_file_completion(lines, cursor_line, cursor_col, item, &token)
    }

    fn should_trigger_file_completion(
        &self,
        lines: &[String],
        cursor_line: usize,
        cursor_col: usize,
    ) -> bool {
        get_slash_command_context(lines, cursor_line, cursor_col)
            .is_none_or(|context| context.kind != SlashKind::Name)
    }
}
#[cfg(test)]
mod tests;
