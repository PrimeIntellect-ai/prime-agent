use serde_json::Value;

use crate::keybindings::{format_key_text, KeybindingsManager};
use crate::menu_panel::{
    fill_row, hug_row, menu_list_layout, plain_cell, scrub_controls, status_dot,
};
use crate::theme::{Theme, ThemeColor};
use crate::width::{str_width, truncate_line, wrap_text};
use crate::{Line, Span};

mod render;

pub(crate) use render::format_duration;
use render::{
    action_row, clean_line, error_line, hint_line, marker_line, metadata_row, pane_header_lines,
    Columns,
};

static NEXT_DETAIL_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

const PREFERRED_VISIBLE: usize = 8;

const LIST_FRAME_ROWS: usize = 7;

pub const FIRST_TAIL_LINES: u32 = 50;

pub const TAIL_LINES: u32 = 200;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BashActivity {
    pub id: String,
    pub command: String,
    pub pid: Option<u32>,
    pub started_at: Option<String>,
    pub status: String,
    pub exit_code: Option<i64>,
    pub duration_ms: Option<u64>,
    pub persistent: bool,
}

impl BashActivity {
    pub(crate) fn running(&self) -> bool {
        self.status == "running"
    }
}

#[must_use]
pub fn parse_bash_activities(data: &Value) -> Vec<BashActivity> {
    let rows = data.get("activities").unwrap_or(data);
    let mut activities: Vec<BashActivity> = rows
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| {
            let id = row.get("id")?.as_str()?.trim();
            if id.is_empty() {
                return None;
            }
            Some(BashActivity {
                id: id.to_string(),
                command: row
                    .get("command")
                    .and_then(Value::as_str)
                    .map(crate::menu_panel::scrub_controls)
                    .unwrap_or_default(),
                pid: row
                    .get("pid")
                    .and_then(Value::as_u64)
                    .and_then(|pid| pid.try_into().ok()),
                started_at: row
                    .get("startedAt")
                    .and_then(Value::as_str)
                    .map(crate::menu_panel::scrub_controls),
                status: row
                    .get("status")
                    .and_then(Value::as_str)
                    .map_or_else(|| "unknown".to_string(), crate::menu_panel::scrub_controls),
                exit_code: row.get("exitCode").and_then(Value::as_i64),
                duration_ms: row.get("durationMs").and_then(Value::as_u64),
                persistent: row.get("persistent").and_then(Value::as_bool) == Some(true),
            })
        })
        .collect();
    activities.sort_by_key(|activity| !activity.running());
    activities
}

const DOCK_COMMAND_CELLS: usize = 32;

pub(crate) fn dock_shell_items(activities: &[BashActivity]) -> Vec<String> {
    activities
        .iter()
        .filter(|activity| activity.running())
        .map(dock_shell_item)
        .collect()
}

fn dock_shell_item(activity: &BashActivity) -> String {
    let command = crate::heartbeats_picker::single_line(&activity.command);
    format!(
        "{} · {}",
        crate::width::truncate_to_width(&command, DOCK_COMMAND_CELLS, "\u{2026}"),
        format_duration(activity.duration_ms)
    )
}

pub(crate) fn registry_rows_moved(old: &Value, new: &Value) -> bool {
    let signature = |data: &Value| -> Vec<(String, String, Option<i64>)> {
        parse_bash_activities(data)
            .into_iter()
            .map(|row| (row.id, row.status, row.exit_code))
            .collect()
    };
    signature(old) != signature(new)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ShellCounts {
    pub running: usize,
    pub persistent: usize,
}

impl ShellCounts {
    #[must_use]
    pub fn of(activities: &[BashActivity]) -> Self {
        let running = activities.iter().filter(|activity| activity.running());
        Self {
            running: running.clone().count(),
            persistent: running.filter(|activity| activity.persistent).count(),
        }
    }
}

#[must_use]
pub fn running_shell_counts(data: &Value) -> ShellCounts {
    ShellCounts::of(&parse_bash_activities(data))
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Mode {
    List,
    Detail { id: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BashViewAction {
    Close,
    OpenDetail {
        id: String,
        generation: u64,
    },
    LoadMore {
        id: String,
        generation: u64,
        lines: u32,
    },
    Kill {
        id: String,
    },
    None,
}

#[derive(Debug)]
pub struct BashView {
    activities: Vec<BashActivity>,
    detail_generation: u64,
    selected_id: Option<String>,
    mode: Mode,
    output_tail: Option<(String, Vec<String>)>,
    tail_window: u32,
    tail_complete: bool,
    loading_more: bool,
    open_retry: bool,
    scroll_from_end: usize,
    detail_region_rows: std::cell::Cell<usize>,
    error: Option<String>,
    fetch_error: bool,
    viewport_rows: usize,
    subtitle: Option<String>,
}

impl BashView {
    #[must_use]
    pub fn new(activities: Vec<BashActivity>, viewport_rows: usize) -> Self {
        let mut view = BashView {
            activities,
            detail_generation: 0,
            selected_id: None,
            mode: Mode::List,
            output_tail: None,
            tail_window: FIRST_TAIL_LINES,
            tail_complete: false,
            loading_more: false,
            open_retry: false,
            scroll_from_end: 0,
            detail_region_rows: std::cell::Cell::new(0),
            error: None,
            fetch_error: false,
            viewport_rows,
            subtitle: None,
        };
        view.selected_id = view.activities.first().map(|row| row.id.clone());
        view
    }

    pub fn set_viewport_rows(&mut self, rows: usize) {
        self.viewport_rows = rows;
    }

    #[must_use]
    pub fn with_subtitle(mut self, subtitle: &str) -> Self {
        self.subtitle = Some(subtitle.to_string());
        self
    }

    pub fn select(&mut self, id: &str) {
        self.selected_id = Some(id.to_string());
    }

    fn reset_detail_output(&mut self) {
        self.output_tail = None;
        self.tail_window = FIRST_TAIL_LINES;
        self.tail_complete = false;
        self.loading_more = false;
        self.open_retry = false;
        self.scroll_from_end = 0;
    }

    pub fn apply_activities(&mut self, activities: Vec<BashActivity>) {
        self.activities = activities;
        let selected = self.selected_id.clone();
        let exists = selected
            .as_deref()
            .is_some_and(|id| self.activities.iter().any(|row| row.id == id));
        if let Some(first) = self.activities.first().filter(|_| !exists) {
            self.selected_id = Some(first.id.clone());
        }
        if let Mode::Detail { id } = self.mode.clone() {
            if !self.activities.iter().any(|row| row.id == id) {
                self.mode = Mode::List;
                self.reset_detail_output();
                if self.fetch_error {
                    self.error = None;
                    self.fetch_error = false;
                }
            }
        }
        self.output_tail = self
            .output_tail
            .take()
            .filter(|(id, _)| self.activities.iter().any(|row| row.id == *id));
    }

    pub fn set_output(&mut self, id: &str, tail: &str, generation: u64) {
        if self.detail_id().as_deref() != Some(id) || self.detail_generation != generation {
            return;
        }
        let lines: Vec<String> = tail.lines().map(clean_line).collect();
        self.open_retry = false;
        if self.fetch_error {
            self.error = None;
            self.fetch_error = false;
        }
        if self.loading_more {
            self.loading_more = false;
            let loaded = self.output_tail.as_ref().map(|(_, output)| output.len());
            if loaded.is_some_and(|loaded| lines.len() > loaded) {
                self.scroll_from_end = loaded.unwrap_or(0);
                self.output_tail = Some((id.to_string(), lines));
            }
        } else {
            self.scroll_from_end = 0;
            self.output_tail = Some((id.to_string(), lines));
        }
        let loaded = self
            .output_tail
            .as_ref()
            .map_or(0, |(_, output)| output.len());
        self.tail_complete = loaded < self.tail_window as usize || self.tail_window >= TAIL_LINES;
    }

    pub(crate) fn detail_id(&self) -> Option<String> {
        match &self.mode {
            Mode::Detail { id, .. } => Some(id.clone()),
            Mode::List => None,
        }
    }

    pub fn set_error(&mut self, error: String, fetch: bool, generation: Option<u64>) {
        if fetch && generation.is_some_and(|generation| generation != self.detail_generation) {
            return;
        }
        if fetch {
            if self.loading_more {
                self.tail_window = self
                    .output_tail
                    .as_ref()
                    .map_or(FIRST_TAIL_LINES, |(_, output)| output.len() as u32);
            }
            self.loading_more = false;
            self.open_retry = false;
        }
        self.error = Some(error);
        self.fetch_error = fetch;
    }

    pub fn clear_error(&mut self) {
        if !self.fetch_error || matches!(self.mode, Mode::List) {
            self.error = None;
            self.fetch_error = false;
        }
    }

    fn selected_index(&self) -> usize {
        self.activities
            .iter()
            .position(|row| Some(&row.id) == self.selected_id.as_ref())
            .unwrap_or(0)
    }

    fn find_activity(&self, id: &str) -> Option<&BashActivity> {
        self.activities.iter().find(|row| row.id == id)
    }

    fn available_actions(activity: &BashActivity) -> Vec<(String, String)> {
        if activity.running() {
            vec![(
                "Cancel command".to_string(),
                "Terminate the running process".to_string(),
            )]
        } else {
            Vec::new()
        }
    }

    pub fn handle_key(&mut self, key: &str, kb: &KeybindingsManager) -> BashViewAction {
        if key == "ctrl+c" || kb.matches(key, "tui.select.cancel") {
            return BashViewAction::Close;
        }
        if kb.matches(key, "app.modal.back") {
            if self.mode == Mode::List {
                return BashViewAction::Close;
            }
            self.mode = Mode::List;
            self.error = None;
            self.reset_detail_output();
            return BashViewAction::None;
        }
        if kb.matches(key, "tui.select.up") || kb.matches(key, "tui.select.down") {
            let delta = if kb.matches(key, "tui.select.up") {
                -1isize
            } else {
                1
            };
            return self.move_selection(delta);
        }
        if kb.matches(key, "tui.select.confirm")
            || (self.mode == Mode::List && kb.matches(key, "app.modal.open"))
        {
            return self.confirm_selection();
        }
        BashViewAction::None
    }

    fn move_selection(&mut self, delta: isize) -> BashViewAction {
        match self.mode.clone() {
            Mode::List => {
                if self.activities.is_empty() {
                    return BashViewAction::None;
                }
                let index = self.selected_index() as isize;
                let next = (index + delta).clamp(0, self.activities.len() as isize - 1) as usize;
                self.selected_id = Some(self.activities[next].id.clone());
                BashViewAction::None
            }
            Mode::Detail { .. } => self.scroll_output(delta),
        }
    }

    pub(crate) fn scroll_output(&mut self, delta: isize) -> BashViewAction {
        let Mode::Detail { id } = self.mode.clone() else {
            return BashViewAction::None;
        };
        let Some(output) = self
            .output_tail
            .as_ref()
            .filter(|(tail_id, _)| tail_id == &id)
            .map(|(_, output)| output.len())
        else {
            if self.fetch_error {
                if self.open_retry {
                    return BashViewAction::None;
                }
                self.open_retry = true;
                return BashViewAction::OpenDetail {
                    id,
                    generation: self.detail_generation,
                };
            }
            return BashViewAction::None;
        };
        let height = self.detail_region_rows.get();
        if height == 0 {
            return BashViewAction::None;
        }
        let from_end = self.scroll_from_end.min(output.saturating_sub(height));
        if delta < 0 {
            if from_end < output.saturating_sub(height) {
                self.scroll_from_end = from_end + 1;
                return BashViewAction::None;
            }
            if !self.tail_complete && !self.loading_more {
                let next = self.tail_window.saturating_mul(2).min(TAIL_LINES);
                if next > self.tail_window {
                    self.tail_window = next;
                    self.loading_more = true;
                    return BashViewAction::LoadMore {
                        id,
                        generation: self.detail_generation,
                        lines: next,
                    };
                }
                self.tail_complete = true;
            }
            BashViewAction::None
        } else {
            self.scroll_from_end = from_end.saturating_sub(1);
            BashViewAction::None
        }
    }

    fn confirm_selection(&mut self) -> BashViewAction {
        match self.mode.clone() {
            Mode::List => {
                let Some(id) = self.selected_id.clone() else {
                    return BashViewAction::None;
                };
                if self.find_activity(&id).is_some() {
                    self.mode = Mode::Detail { id: id.clone() };
                    self.detail_generation =
                        NEXT_DETAIL_GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    self.reset_detail_output();
                    return BashViewAction::OpenDetail {
                        id,
                        generation: self.detail_generation,
                    };
                }
                BashViewAction::None
            }
            Mode::Detail { id } => {
                let Some(activity) = self.find_activity(&id) else {
                    self.mode = Mode::List;
                    self.reset_detail_output();
                    return BashViewAction::None;
                };
                if Self::available_actions(activity).is_empty() {
                    BashViewAction::None
                } else {
                    BashViewAction::Kill { id }
                }
            }
        }
    }

    fn visible_items(&self) -> usize {
        let reserved = LIST_FRAME_ROWS
            + usize::from(self.subtitle.is_some())
            + if self.error.is_some() { 2 } else { 0 };
        if self.viewport_rows <= reserved {
            return 0;
        }
        menu_list_layout(
            Some(self.viewport_rows),
            PREFERRED_VISIBLE,
            self.activities.len(),
            reserved,
            1,
        )
    }

    pub fn render(&self, theme: &Theme, width: usize, kb: &KeybindingsManager) -> Vec<Line> {
        match &self.mode {
            Mode::List => self.render_list(theme, width, kb),
            Mode::Detail { id } => self.render_detail(theme, width, kb, id),
        }
    }

    fn render_list(&self, theme: &Theme, width: usize, kb: &KeybindingsManager) -> Vec<Line> {
        let running = self
            .activities
            .iter()
            .filter(|activity| activity.running())
            .count();
        let counts = vec![(ThemeColor::Success, format!("{running} running"))];
        let mut lines = pane_header_lines(theme, width, "Bash", &counts, self.subtitle.as_deref());
        if self.activities.is_empty() {
            lines.push(vec![
                Span::raw("  "),
                theme.fg_span(ThemeColor::Muted, "No background commands"),
            ]);
        } else {
            let columns = Columns::new(width, &self.activities);
            lines.push(columns.header_row(theme, width));
            let selected = self.selected_index();
            let visible = self.visible_items();
            let start = selected
                .saturating_sub(visible / 2)
                .min(self.activities.len().saturating_sub(visible));
            let end = (start + visible).min(self.activities.len());
            for (index, activity) in self.activities[start..end].iter().enumerate() {
                let is_selected = start + index == selected;
                lines.push(columns.activity_row(theme, width, activity, is_selected));
            }
            if visible > 0 && (start > 0 || end < self.activities.len()) {
                lines.push(vec![
                    Span::raw("  "),
                    theme.fg_span(
                        ThemeColor::Muted,
                        format!("({}/{})", selected + 1, self.activities.len()),
                    ),
                ]);
            }
        }
        lines.extend(self.pane_footer(theme, width, &Self::list_hint(kb)));
        lines.truncate(self.viewport_rows.max(1));
        lines
    }

    fn render_detail(
        &self,
        theme: &Theme,
        width: usize,
        kb: &KeybindingsManager,
        id: &str,
    ) -> Vec<Line> {
        let Some(activity) = self.find_activity(id) else {
            let mut lines = pane_header_lines(theme, width, "Bash", &[], None);
            lines.push(vec![
                Span::raw("  "),
                theme.fg_span(ThemeColor::Muted, "This command is no longer available."),
            ]);
            lines.extend(self.pane_footer(theme, width, &self.detail_hint(kb)));
            return lines;
        };
        let command_exact = scrub_controls(&activity.command);
        let actions = Self::available_actions(activity);
        let error_rows = if self.error.is_some() { 2 } else { 0 };
        let fixed = 6 + if actions.is_empty() { 0 } else { 2 } + error_rows;
        let budget = self.viewport_rows.saturating_sub(fixed);
        let command_width = width.saturating_sub(4).max(10);
        let command_wrapped = wrap_text(&command_exact, command_width);
        let command_rows = if budget >= 1 {
            command_wrapped.len().min(budget - 1)
        } else {
            0
        };
        let command_clipped = command_wrapped.len() > command_rows;
        let output_rows = budget.saturating_sub(command_rows);
        let mut lines = Vec::new();
        lines.push(vec![
            theme.fg_span(ThemeColor::BorderMuted, "\u{2500}".repeat(width.max(1)))
        ]);
        lines.push(metadata_row(theme, width, activity));
        if command_rows > 0 {
            let mut shown = command_rows;
            if command_clipped {
                shown = command_rows.saturating_sub(1);
            }
            for line in &command_wrapped[..shown] {
                let mut row = vec![Span::raw("  ")];
                row.extend(line.iter().cloned());
                lines.push(truncate_line(&row, width, ""));
            }
            if command_clipped {
                lines.push(vec![
                    Span::raw("  "),
                    theme.fg_span(ThemeColor::Dim, "\u{2026}".to_string()),
                ]);
            }
        }
        lines.push(Vec::new());
        if output_rows > 0 {
            let tail = self
                .output_tail
                .as_ref()
                .filter(|(tail_id, _)| tail_id == id);
            match tail {
                Some((_, output)) if !output.is_empty() => {
                    let len = output.len();
                    let from_end = self.scroll_from_end.min(len.saturating_sub(output_rows));
                    let window_start = len.saturating_sub(output_rows + from_end);
                    let more_bottom = from_end > 0 && output_rows > 1;
                    let more_top = (window_start > 0 || !self.tail_complete)
                        && output_rows - usize::from(more_bottom) > 1;
                    let content = output_rows - usize::from(more_top) - usize::from(more_bottom);
                    let start = window_start + usize::from(more_top);
                    let shown = content.min(len - start);
                    let mut rows: Vec<Line> = Vec::with_capacity(output_rows);
                    if more_top {
                        rows.push(marker_line(theme, width, "\u{2026}"));
                    }
                    for line in &output[start..start + shown] {
                        rows.push(truncate_line(
                            &vec![
                                Span::raw("  "),
                                theme.fg_span(ThemeColor::Muted, line.clone()),
                            ],
                            width,
                            "",
                        ));
                    }
                    while rows.len() < output_rows - usize::from(more_bottom) {
                        rows.push(Vec::new());
                    }
                    if more_bottom {
                        rows.push(marker_line(theme, width, "\u{2193}"));
                    }
                    lines.extend(rows);
                }
                Some((_, _)) => {
                    lines.push(vec![
                        Span::raw("  "),
                        theme.fg_span(ThemeColor::Dim, "No output yet".to_string()),
                    ]);
                    lines.extend(std::iter::repeat_n(Vec::new(), output_rows - 1));
                }
                None => {
                    lines.push(vec![
                        Span::raw("  "),
                        theme.fg_span(ThemeColor::Dim, "Fetching output\u{2026}".to_string()),
                    ]);
                    lines.extend(std::iter::repeat_n(Vec::new(), output_rows - 1));
                }
            }
        }
        if !actions.is_empty() {
            lines.push(Vec::new());
            let (label, description) = &actions[0];
            lines.push(action_row(theme, width, label, description, true));
        }
        lines.extend(self.pane_footer(theme, width, &self.detail_hint(kb)));
        lines.truncate(self.viewport_rows.max(1));
        let total = fixed + command_rows + output_rows;
        let rendered = output_rows.saturating_sub(total.saturating_sub(self.viewport_rows));
        self.detail_region_rows.set(rendered);
        lines
    }
    fn list_hint(kb: &KeybindingsManager) -> String {
        let key = |binding: &str, fallback: &str| {
            kb.first_key(binding)
                .map_or_else(|| fallback.to_string(), |key| format_key_text(&key))
        };
        let bound = |binding: &str| kb.first_key(binding).map(|key| format_key_text(&key));
        let open = match bound("app.modal.open") {
            Some(open) => format!("{}/{open}", key("tui.select.confirm", "Enter")),
            None => key("tui.select.confirm", "Enter"),
        };
        let close = match bound("app.modal.back") {
            Some(back) => format!("{back}/{}", key("tui.select.cancel", "Esc")),
            None => key("tui.select.cancel", "Esc"),
        };
        format!(
            "{}/{} move \u{b7} {open} open \u{b7} {close} close",
            key("tui.select.up", "\u{2191}"),
            key("tui.select.down", "\u{2193}"),
        )
    }

    fn detail_hint(&self, kb: &KeybindingsManager) -> String {
        let key = |binding: &str, fallback: &str| {
            kb.first_key(binding)
                .map_or_else(|| fallback.to_string(), |key| format_key_text(&key))
        };
        let up_down = format!(
            "{}/{}",
            key("tui.select.up", "\u{2191}"),
            key("tui.select.down", "\u{2193}")
        );
        let running = self
            .detail_id()
            .and_then(|id| self.find_activity(&id))
            .is_some_and(|activity| !Self::available_actions(activity).is_empty());
        if running {
            format!(
                "{up_down} scroll \u{b7} {} run \u{b7} {} back \u{b7} {} close",
                key("tui.select.confirm", "Enter"),
                key("app.modal.back", "\u{2190}"),
                key("tui.select.cancel", "Esc"),
            )
        } else {
            format!(
                "{up_down} scroll \u{b7} {} back \u{b7} {} close",
                key("app.modal.back", "\u{2190}"),
                key("tui.select.cancel", "Esc"),
            )
        }
    }

    fn pane_footer(&self, theme: &Theme, width: usize, hint: &str) -> Vec<Line> {
        let mut lines = Vec::new();
        if let Some(error) = &self.error {
            lines.push(Vec::new());
            lines.push(error_line(theme, width, error));
        }
        lines.push(Vec::new());
        lines.push(hint_line(theme, width, hint));
        lines.push(Vec::new());
        lines
    }
}

#[cfg(test)]
mod tests;
