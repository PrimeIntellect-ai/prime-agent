use crate::keybindings::{format_key_text, KeybindingsManager};
use crate::menu_panel::{menu_list_layout, search_field_lines};
use crate::search_input::SearchInput;
use crate::theme::{Theme, ThemeColor};
use crate::{Line, Span};

use serde_json::Value;

mod rows;

use rows::{flatten_to_single_line, McpCredentialRow, McpRow, McpServiceRow};

const SEARCH_PLACEHOLDER: &str = "Search MCP connections";

const PREFERRED_VISIBLE_SERVICES: usize = 8;

const SEARCH_FIELD_ROWS: usize = 3;

const HINT_ROWS: usize = 1;

const SCROLL_INDICATOR_ROWS: usize = 1;

const DETAIL_ROWS: usize = 1;

const DETAIL_SPACER_ROWS: usize = 1;

const MIN_ROWS_FOR_DETAIL: usize =
    SEARCH_FIELD_ROWS + HINT_ROWS + SCROLL_INDICATOR_ROWS + DETAIL_ROWS + DETAIL_SPACER_ROWS + 2;

const EMPTY_STATE_ROWS: usize = 2;

const SCORE_EXACT: f64 = 0.0;
const SCORE_PREFIX: f64 = 100.0;
const SCORE_WORD_START: f64 = 200.0;
const SCORE_SUBSTRING: f64 = 300.0;
const SCORE_SUBSEQUENCE: f64 = 400.0;
const SCORE_DESCRIPTION_WORD_START: f64 = 500.0;
const SCORE_DESCRIPTION_SUBSTRING: f64 = 600.0;

fn words(text: &str) -> Vec<String> {
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_string)
        .collect()
}

fn utf16_len(text: &str) -> usize {
    text.chars().map(char::len_utf16).sum()
}

fn utf16_index(haystack: &[u16], needle: &[u16]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn identity_match_score(text: &str, token: &str) -> Option<f64> {
    let haystack = text.to_lowercase();
    if haystack == *token {
        return Some(SCORE_EXACT);
    }
    if let Some(rest) = haystack.strip_prefix(token) {
        return Some(SCORE_PREFIX + utf16_len(rest) as f64 * 0.01);
    }
    if words(&haystack).iter().any(|word| word.starts_with(token)) {
        return Some(SCORE_WORD_START);
    }
    let units: Vec<u16> = haystack.encode_utf16().collect();
    let token_units: Vec<u16> = token.encode_utf16().collect();
    if let Some(at) = utf16_index(&units, &token_units) {
        return Some(SCORE_SUBSTRING + at as f64 * 0.01);
    }
    subsequence_match_score(&units, &token_units)
}

fn subsequence_match_score(haystack: &[u16], token: &[u16]) -> Option<f64> {
    if token.len() < 2 || token.len() > haystack.len() {
        return None;
    }
    let mut token_index = 0;
    let mut run_length: i64 = 0;
    let mut longest_run: i64 = 0;
    let mut first_match: i64 = -1;
    let mut last_match: i64 = -1;
    let mut index = 0;
    while index < haystack.len() && token_index < token.len() {
        let matched = haystack[index] == token[token_index];
        if !matched {
            index += 1;
            continue;
        }
        run_length = if last_match == index as i64 - 1 {
            run_length + 1
        } else {
            1
        };
        longest_run = longest_run.max(run_length);
        if first_match == -1 {
            first_match = index as i64;
        }
        last_match = index as i64;
        token_index += 1;
        index += 1;
    }
    if token_index < token.len() || longest_run < 2.max((token.len() as i64 + 1) / 2) {
        return None;
    }
    let span = (last_match - first_match + 1) - token.len() as i64;
    Some(SCORE_SUBSEQUENCE + span as f64 * 2.0)
}

fn description_match_score(text: &str, token: &str) -> Option<f64> {
    let haystack = text.to_lowercase();
    if words(&haystack).iter().any(|word| word.starts_with(token)) {
        return Some(SCORE_DESCRIPTION_WORD_START);
    }
    let units: Vec<u16> = haystack.encode_utf16().collect();
    let token_units: Vec<u16> = token.encode_utf16().collect();
    utf16_index(&units, &token_units).map(|at| SCORE_DESCRIPTION_SUBSTRING + at as f64 * 0.01)
}

fn row_search_score(row: &McpRow, query: &str) -> Option<f64> {
    let query = query.trim().to_lowercase();
    let tokens: Vec<&str> = query
        .split_whitespace()
        .filter(|token| !token.is_empty())
        .collect();
    if tokens.is_empty() {
        return Some(0.0);
    }
    let mut total = 0.0;
    for token in tokens {
        let mut best: Option<f64> = None;
        for field in row.identity_fields() {
            if let Some(score) = identity_match_score(field, token) {
                best = Some(best.map_or(score, |current| current.min(score)));
            }
        }
        if best.is_none() {
            for field in row.description_fields() {
                if let Some(score) = description_match_score(field, token) {
                    best = Some(best.map_or(score, |current| current.min(score)));
                }
            }
        }
        best?;
        total += best.expect("matched");
    }
    Some(total)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpViewAction {
    Select { server: String, label: String },
    Paste { server: String, label: String },
    Key { id: String, label: String },
    Cancel,
    None,
}

#[derive(Debug)]
pub struct McpView {
    rows: Vec<McpRow>,
    search: SearchInput,
    filtered: Vec<usize>,
    selected: usize,
    viewport_rows: usize,
    visible_items: usize,
    last_query: String,
}

impl McpView {
    pub fn from_response(data: &Value, viewport_rows: usize) -> Self {
        let services: Vec<McpServiceRow> = data
            .get("services")
            .and_then(Value::as_array)
            .map(|entries| {
                entries
                    .iter()
                    .filter_map(McpServiceRow::from_value)
                    .collect()
            })
            .unwrap_or_default();
        let credentials: Vec<McpCredentialRow> = data
            .get("credentials")
            .and_then(Value::as_array)
            .map(|entries| {
                entries
                    .iter()
                    .filter_map(McpCredentialRow::from_value)
                    .collect()
            })
            .unwrap_or_default();
        let mut rows: Vec<McpRow> = if services.is_empty() {
            data.get("connections")
                .and_then(Value::as_array)
                .map(|entries| {
                    entries
                        .iter()
                        .filter_map(McpServiceRow::from_roster_entry)
                        .map(McpRow::Service)
                        .collect()
                })
                .unwrap_or_default()
        } else {
            services.into_iter().map(McpRow::Service).collect()
        };
        rows.extend(credentials.into_iter().map(McpRow::Credential));
        let mut view = McpView {
            rows,
            search: SearchInput::new(),
            filtered: Vec::new(),
            selected: 0,
            viewport_rows,
            visible_items: PREFERRED_VISIBLE_SERVICES,
            last_query: String::new(),
        };
        view.refilter();
        view
    }

    pub fn selected_server(&self) -> Option<&str> {
        self.rows
            .get(*self.filtered.get(self.selected)?)
            .map(McpRow::target)
    }

    pub fn handle_key(&mut self, key: &str, kb: &KeybindingsManager) -> McpViewAction {
        if key == "ctrl+c" {
            return McpViewAction::Cancel;
        }
        if kb.matches(key, "tui.select.up") {
            if !self.filtered.is_empty() {
                self.selected = self.selected.saturating_sub(1);
            }
            return McpViewAction::None;
        }
        if kb.matches(key, "tui.select.down") {
            if !self.filtered.is_empty() {
                self.selected = (self.selected + 1).min(self.filtered.len() - 1);
            }
            return McpViewAction::None;
        }
        if kb.matches(key, "tui.select.pageUp") || kb.matches(key, "tui.select.pageDown") {
            let direction = if kb.matches(key, "tui.select.pageUp") {
                -(self.visible_items as isize)
            } else {
                self.visible_items as isize
            };
            let count = self.filtered.len();
            if count > 0 {
                self.selected =
                    (self.selected as isize + direction).clamp(0, count as isize - 1) as usize;
            }
            return McpViewAction::None;
        }
        if kb.matches(key, "tui.select.confirm") {
            let selected_row = self
                .filtered
                .get(self.selected)
                .and_then(|index| self.rows.get(*index));
            return match selected_row {
                Some(McpRow::Credential(credential)) => McpViewAction::Key {
                    id: credential.id.clone(),
                    label: credential.label.clone(),
                },
                Some(McpRow::Service(service)) if service.wants_paste() => McpViewAction::Paste {
                    server: service.target().to_string(),
                    label: service.label.clone(),
                },
                Some(McpRow::Service(service)) => McpViewAction::Select {
                    server: service.target().to_string(),
                    label: service.label.clone(),
                },
                None => McpViewAction::None,
            };
        }
        if kb.matches(key, "tui.select.cancel")
            || (kb.matches(key, "app.modal.back") && self.search.cursor() == 0)
        {
            return McpViewAction::Cancel;
        }
        let previous = self.search.value().to_string();
        self.search.handle_key(key, kb);
        if self.search.value() != previous {
            self.refilter();
        }
        McpViewAction::None
    }

    pub fn set_search(&mut self, query: &str) {
        self.search.prefill(query);
        self.refilter();
    }

    pub fn paste(&mut self, text: &str) {
        let previous = self.search.value().to_string();
        self.search.paste(text);
        if self.search.value() != previous {
            self.refilter();
        }
    }

    pub fn render(&mut self, theme: &Theme, width: usize, kb: &KeybindingsManager) -> Vec<Line> {
        self.visible_items = self.list_layout();

        let mut lines = search_field_lines(
            theme,
            width,
            self.search.value(),
            self.search.cursor(),
            true,
            SEARCH_PLACEHOLDER,
        );

        let (start, end) = self.window();
        for index in start..end {
            let Some(&filtered_index) = self.filtered.get(index) else {
                continue;
            };
            let Some(row) = self.rows.get(filtered_index) else {
                continue;
            };
            let selected = index == self.selected;
            let primary: Line = vec![Span::raw(row.primary_line())];
            let (color, status) = row.status_text();
            let status = status.as_str();
            let trailing = vec![(color, status)];
            lines.push(trailing_menu_row(
                theme, width, primary, &trailing, selected,
            ));
        }

        if self.visible_items > 0 && (start > 0 || end < self.filtered.len()) {
            let indicator = format!("  ({}/{})", self.selected + 1, self.filtered.len());
            let line = vec![theme.fg_span(ThemeColor::Muted, indicator)];
            lines.push(crate::width::truncate_line(&line, width, ""));
        }

        if self.visible_items > 0 {
            if self.filtered.is_empty() {
                if self.visible_items >= EMPTY_STATE_ROWS {
                    let message = if self.rows.is_empty() {
                        "No external services available"
                    } else {
                        "No matching services"
                    };
                    let line = vec![theme.fg_span(ThemeColor::Muted, format!("  {message}"))];
                    lines.push(crate::width::truncate_line(&line, width, ""));
                    lines.push(Vec::new());
                }
            } else if self.detail_rows() > 0 {
                lines.push(Vec::new());
                if let Some(row) = self
                    .filtered
                    .get(self.selected)
                    .and_then(|index| self.rows.get(*index))
                    .cloned()
                {
                    let text = flatten_to_single_line(
                        &row.detail_text().unwrap_or_else(|| row.status_text().1),
                    );
                    let line = vec![theme.fg_span(ThemeColor::Muted, format!(" {text}"))];
                    lines.push(crate::menu_panel::detail_row(theme, width, &line));
                }
            }
        }

        let action = self
            .filtered
            .get(self.selected)
            .and_then(|index| self.rows.get(*index))
            .map(McpRow::action_text);
        lines.push(hint_line(theme, width, kb, action));
        lines
    }

    fn list_layout(&self) -> usize {
        let reserved = SEARCH_FIELD_ROWS + HINT_ROWS + self.detail_rows();
        if self.viewport_rows <= reserved {
            return 0;
        }
        menu_list_layout(
            Some(self.viewport_rows),
            PREFERRED_VISIBLE_SERVICES,
            self.filtered.len(),
            reserved,
            SCROLL_INDICATOR_ROWS,
        )
    }

    fn detail_rows(&self) -> usize {
        if self.viewport_rows >= MIN_ROWS_FOR_DETAIL {
            DETAIL_ROWS + DETAIL_SPACER_ROWS
        } else {
            0
        }
    }

    fn window(&self) -> (usize, usize) {
        if self.visible_items == 0 {
            return (0, 0);
        }
        let max_visible = self.visible_items;
        let selected = self.selected.min(self.filtered.len().saturating_sub(1));
        let start = selected
            .saturating_sub(max_visible / 2)
            .min(self.filtered.len().saturating_sub(max_visible));
        let end = (start + max_visible).min(self.filtered.len());
        (start, end)
    }

    fn refilter(&mut self) {
        let query = self.search.value().to_string();
        let query_changed = query != self.last_query;
        self.last_query.clone_from(&query);
        let trimmed = query.trim().to_string();
        self.filtered = if trimmed.is_empty() {
            (0..self.rows.len()).collect()
        } else {
            let mut scored: Vec<(f64, usize)> = self
                .rows
                .iter()
                .enumerate()
                .filter_map(|(index, row)| Some((row_search_score(row, &trimmed)?, index)))
                .collect();
            scored.sort_by(|left, right| left.0.total_cmp(&right.0));
            scored.into_iter().map(|(_, index)| index).collect()
        };
        if query_changed {
            self.selected = 0;
        } else {
            self.selected = self.selected.min(self.filtered.len().saturating_sub(1));
        }
        self.visible_items = self.list_layout();
    }
}

fn trailing_menu_row(
    theme: &Theme,
    width: usize,
    primary: Line,
    trailing: &[(ThemeColor, &str)],
    selected: bool,
) -> Line {
    let inner_width = width.saturating_sub(2).max(1);
    let budget = inner_width.saturating_sub(5).max(1);
    let mut reduced: Vec<&(ThemeColor, &str)> = trailing
        .iter()
        .filter(|(_, text)| !text.is_empty())
        .collect();
    let cluster = |segments: &[&(ThemeColor, &str)]| -> String {
        segments
            .iter()
            .map(|(_, text)| *text)
            .collect::<Vec<_>>()
            .join(" \u{b7} ")
    };
    while reduced.len() > 1 && crate::width::str_width(&cluster(&reduced)) > budget {
        reduced.remove(0);
    }
    let mut trailing_spans: Line = if reduced.is_empty() {
        Vec::new()
    } else {
        let mut spans: Vec<Span> = Vec::with_capacity(reduced.len() * 2);
        for (index, (color, text)) in reduced.iter().enumerate() {
            if index > 0 {
                spans.push(Span::raw(" \u{b7} "));
            }
            spans.push(theme.fg_span(*color, *text));
        }
        spans
    };
    if !trailing_spans.is_empty() {
        trailing_spans = crate::width::truncate_line(&trailing_spans, budget, "\u{2026}");
    }
    let trailing_width = crate::width::spans_width(&trailing_spans);
    let gap = if trailing_width > 0 { 2 } else { 0 };
    let primary_width = inner_width.saturating_sub(trailing_width + gap).max(1);
    let mut primary = primary;
    if selected {
        primary = primary
            .into_iter()
            .map(|mut span| {
                span.style = span.style.add_modifier(ratatui::style::Modifier::BOLD);
                span
            })
            .collect();
    }
    let primary = crate::width::truncate_line(&primary, primary_width, "\u{2026}");
    let filler_width = inner_width
        .saturating_sub(crate::width::spans_width(&primary))
        .saturating_sub(trailing_width);
    let mut row: Line = Vec::with_capacity(primary.len() + trailing_spans.len() + 4);
    row.push(Span::raw(if selected { "\u{203a}" } else { " " }));
    row.push(Span::raw(" "));
    row.extend(primary);
    if filler_width > 0 {
        row.push(Span::raw(" ".repeat(filler_width)));
    }
    row.extend(trailing_spans);
    let mut row = crate::width::truncate_line(&row, width, "");
    let used = crate::width::spans_width(&row);
    if used < width {
        row.push(Span::raw(" ".repeat(width - used)));
    }
    if selected {
        let style = theme.soft_selection_style();
        row = row
            .into_iter()
            .map(|mut span| {
                span.style = span.style.patch(style);
                span
            })
            .collect();
    }
    row
}

fn hint_line(theme: &Theme, width: usize, kb: &KeybindingsManager, action: Option<&str>) -> Line {
    let select_key = kb
        .first_key("tui.select.confirm")
        .map_or_else(|| "Enter".to_string(), |key| format_key_text(&key));
    let close_key = kb
        .first_key("tui.select.cancel")
        .map_or_else(|| "Esc".to_string(), |key| format_key_text(&key));
    let action_segment = action
        .map(|action| format!("{select_key} {action} \u{b7} "))
        .unwrap_or_default();
    let hint = if width >= 70 {
        let navigation = format!(
            "{}/{} navigate \u{b7} ",
            kb.first_key("tui.select.up")
                .map_or_else(|| "\u{2191}".to_string(), |key| format_key_text(&key)),
            kb.first_key("tui.select.down")
                .map_or_else(|| "\u{2193}".to_string(), |key| format_key_text(&key))
        );
        format!("{navigation}{action_segment}{close_key} close")
    } else {
        format!("{action_segment}{close_key} close")
    };
    let line = vec![theme.fg_span(ThemeColor::Dim, format!(" {hint}"))];
    crate::width::truncate_line(&line, width, "")
}
#[cfg(test)]
mod tests;
