use std::fmt::Write as _;

use serde_json::Value;

use super::{format_duration, parse_run, run_state_color, FactoryRunSnapshot};
use crate::keybindings::{format_key_text, KeybindingsManager};
use crate::theme::{Theme, ThemeColor};
use crate::width::{str_width, truncate_line, truncate_to_width};
use crate::{Line, Span};

pub const MALFORMED_LIBRARY_REPLY_ERROR: &str = "malformed factory reply (no machines list)";

pub const MALFORMED_OVERVIEW_REPLY_ERROR: &str = "malformed factory reply (no runs list)";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryMachine {
    pub name: String,
    pub description: String,
    pub source: String,
    pub kind: String,
}

impl LibraryMachine {
    fn parse(value: &Value) -> Option<Self> {
        let scrub = |text: &str| crate::menu_panel::scrub_controls(text);
        Some(Self {
            name: scrub(value.get("name")?.as_str()?),
            description: scrub(value.get("description")?.as_str()?),
            source: scrub(value.get("source")?.as_str()?),
            kind: value
                .get("kind")
                .and_then(Value::as_str)
                .map_or_else(|| "file".to_string(), scrub),
        })
        .filter(|machine| !machine.name.trim().is_empty())
    }
}

#[must_use]
pub fn parse_library_machines(data: &Value) -> Vec<LibraryMachine> {
    data.get("machines")
        .and_then(Value::as_array)
        .map(|machines| machines.iter().filter_map(LibraryMachine::parse).collect())
        .unwrap_or_default()
}

#[must_use]
pub fn parse_library_warnings(data: &Value) -> Vec<String> {
    data.get("warnings")
        .and_then(Value::as_array)
        .map(|warnings| {
            warnings
                .iter()
                .filter_map(Value::as_str)
                .map(crate::menu_panel::scrub_controls)
                .collect()
        })
        .unwrap_or_default()
}

#[must_use]
pub fn library_reply_lists_machines(data: &Value) -> bool {
    data.get("machines").is_some_and(Value::is_array)
}

#[derive(Debug, Clone, PartialEq)]
pub struct LibraryRun {
    pub snapshot: FactoryRunSnapshot,
    pub owner_id: String,
    pub owner_name: String,
    pub saved: bool,
    pub live_backing: bool,
    pub rearm_pending: bool,
}

impl LibraryRun {
    #[must_use]
    pub fn owner_label(&self) -> String {
        if self.owner_name.is_empty() {
            crate::menu_panel::scrub_controls(&self.owner_id)
        } else {
            self.owner_name.clone()
        }
    }
}

#[must_use]
pub fn overview_reply_lists_runs(data: &Value) -> bool {
    data.get("runs").is_some_and(Value::is_array)
}

fn row_has_live_backing(row: &Value) -> bool {
    row.get("armed")
        .is_some_and(|armed| *armed != Value::Bool(false))
}

#[must_use]
pub fn parse_overview_runs(data: &Value) -> Vec<LibraryRun> {
    data.get("runs")
        .and_then(Value::as_array)
        .map(|runs| {
            runs.iter()
                .filter_map(|row| {
                    let snapshot = parse_run(row)?;
                    if snapshot.run_id.is_empty() {
                        return None;
                    }
                    Some(LibraryRun {
                        snapshot,
                        owner_id: row
                            .get("ownerId")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        owner_name: row
                            .get("ownerName")
                            .and_then(Value::as_str)
                            .map(crate::menu_panel::scrub_controls)
                            .filter(|name| !name.is_empty())
                            .unwrap_or_default(),
                        saved: row.get("saved").and_then(Value::as_bool).unwrap_or(false),
                        live_backing: row_has_live_backing(row),
                        rearm_pending: row.get("armed") == Some(&Value::Bool(false)),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

#[must_use]
pub fn parse_overview_warnings(data: &Value) -> Vec<String> {
    data.get("warnings")
        .and_then(Value::as_array)
        .map(|warnings| {
            warnings
                .iter()
                .filter_map(Value::as_str)
                .map(crate::menu_panel::scrub_controls)
                .collect()
        })
        .unwrap_or_default()
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RowKey {
    Machine(String),
    Run { owner: String, run_id: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LibraryViewAction {
    None,
    DrillIn { name: String },
    OpenRun { run_id: String },
    SavedRun { run_id: String, rearm_pending: bool },
    ForeignRun { owner: String },
    Close,
}

#[derive(Debug)]
pub struct LibraryView {
    machines: Vec<LibraryMachine>,
    runs: Vec<LibraryRun>,
    own_owner_ids: Vec<String>,
    warnings: Vec<String>,
    overview_warnings: Vec<String>,
    overview_error: Option<String>,
    loaded: bool,
    selected: Option<RowKey>,
    detail: Option<DetailView>,
    error: Option<String>,
    row_notice: Option<String>,
    viewport_rows: usize,
    cursor_anchored: bool,
}

type ListRow = (Option<RowKey>, Line);

impl LibraryView {
    #[must_use]
    pub fn new(runs: Vec<LibraryRun>, own_owner_ids: Vec<String>, viewport_rows: usize) -> Self {
        let mut view = Self {
            machines: Vec::new(),
            runs,
            own_owner_ids,
            warnings: Vec::new(),
            overview_warnings: Vec::new(),
            overview_error: None,
            loaded: false,
            selected: None,
            detail: None,
            error: None,
            row_notice: None,
            viewport_rows,
            cursor_anchored: true,
        };
        view.selected = view.rows().into_iter().next();
        view
    }

    pub fn set_viewport_rows(&mut self, rows: usize) {
        self.viewport_rows = rows;
    }

    fn rows(&self) -> Vec<RowKey> {
        let (live, quiet) = self.machine_partition();
        let mut rows = Vec::new();
        for machine in live.into_iter().chain(quiet) {
            rows.push(RowKey::Machine(machine.name.clone()));
            rows.extend(self.runs_of(Some(&machine.name)).map(|run| RowKey::Run {
                owner: run.owner_id.clone(),
                run_id: run.snapshot.run_id.clone(),
            }));
        }
        rows.extend(self.runs_of(None).map(|run| RowKey::Run {
            owner: run.owner_id.clone(),
            run_id: run.snapshot.run_id.clone(),
        }));
        rows
    }

    fn machine_partition(&self) -> (Vec<&LibraryMachine>, Vec<&LibraryMachine>) {
        self.machines
            .iter()
            .partition(|machine| self.backed_live_run_count(&machine.name) > 0)
    }

    fn backed_live_run_count(&self, machine: &str) -> usize {
        self.runs_of(Some(machine))
            .filter(|run| !run.saved && run.snapshot.is_live())
            .count()
    }

    fn runs_of<'a>(
        &'a self,
        machine: Option<&'a str>,
    ) -> impl Iterator<Item = &'a LibraryRun> + 'a {
        self.runs.iter().filter(move |run| match machine {
            Some(name) => run.snapshot.spec_id == name,
            None => !self
                .machines
                .iter()
                .any(|machine| machine.name == run.snapshot.spec_id),
        })
    }

    fn owns(&self, owner: &str) -> bool {
        self.own_owner_ids.iter().any(|id| id == owner)
    }

    #[must_use]
    pub fn selected_machine(&self) -> Option<&LibraryMachine> {
        match &self.selected {
            Some(RowKey::Machine(name)) => {
                self.machines.iter().find(|machine| &machine.name == name)
            }
            Some(RowKey::Run { .. }) | None => None,
        }
    }

    /// Record one fetch/lane failure from the session UI (the machine
    /// list's failure, a drill-in failure — daemon-provided text painted
    /// on the view's error row, so it scrubs). Only its own success or
    /// retry clears it, never a selection move.
    pub fn set_error(&mut self, error: Option<String>) {
        self.error = error.map(|text| crate::menu_panel::scrub_controls(&text));
    }

    /// Record the ROW REPORT (Enter on a foreign or saved row): the
    /// notice belongs to the row it names, so it retires with its row —
    /// an arrow key (a clamped one included), a refresh that moves the
    /// selection, a refresh that flips the selected OWNED row's backing,
    /// and a refresh that renames the selected row's displayed owner
    /// label each retire it. It never shares the page's fetch errors —
    /// those the report's retirements must preserve.
    /// Whether `session_id` opened the page (its own rows are that
    /// session's).
    #[must_use]
    pub fn opened_by(&self, session_id: &str) -> bool {
        self.own_owner_ids
            .first()
            .is_some_and(|id| id == session_id)
    }

    pub fn set_row_notice(&mut self, notice: Option<String>) {
        self.row_notice = notice.map(|text| crate::menu_panel::scrub_controls(&text));
    }

    /// Record the overview fetch's own failure (the cadence's slot, cleared
    /// only by a later successful overview refresh — the page's other
    /// errors are not the cadence's to wipe).
    pub fn set_overview_error(&mut self, error: Option<String>) {
        self.overview_error = error.map(|text| crate::menu_panel::scrub_controls(&text));
    }

    /// Apply one list reply: the machines and warnings replace the old
    /// ones, and the selection follows the anchor — the first row while
    /// the cursor is still anchored, the same row identity afterwards
    /// (a row that left falls back to the first row).
    pub fn apply_machines(&mut self, machines: Vec<LibraryMachine>, warnings: Vec<String>) {
        self.machines = machines;
        self.warnings = warnings;
        self.loaded = true;
        self.keep_selection();
    }

    pub fn apply_overview(&mut self, runs: Vec<LibraryRun>, warnings: Vec<String>) {
        let backing_before = self.selected_owned_run_backing();
        let label_before = self.selected_row_owner_label();
        self.runs = runs;
        self.overview_warnings = warnings;
        self.overview_error = None;
        self.keep_selection();
        if backing_before.is_some_and(|before| self.selected_owned_run_backing() != Some(before)) {
            self.row_notice = None;
        }
        if label_before.is_some_and(|before| {
            self.selected_row_owner_label().as_deref() != Some(before.as_str())
        }) {
            self.row_notice = None;
        }
    }

    fn selected_owned_run_backing(&self) -> Option<(bool, bool, bool)> {
        let RowKey::Run { owner, run_id } = self.selected.as_ref()? else {
            return None;
        };
        if !self.owns(owner) {
            return None;
        }
        self.runs
            .iter()
            .find(|run| &run.owner_id == owner && &run.snapshot.run_id == run_id)
            .map(|run| (run.saved, run.live_backing, run.rearm_pending))
    }

    fn selected_row_owner_label(&self) -> Option<String> {
        let RowKey::Run { owner, run_id } = self.selected.as_ref()? else {
            return None;
        };
        self.runs
            .iter()
            .find(|run| &run.owner_id == owner && &run.snapshot.run_id == run_id)
            .map(LibraryRun::owner_label)
    }

    fn keep_selection(&mut self) {
        let rows = self.rows();
        if self.cursor_anchored {
            self.selected = rows.into_iter().next();
            return;
        }
        if self.selected.as_ref().is_none_or(|key| !rows.contains(key)) {
            self.selected = rows.into_iter().next();
            self.row_notice = None;
        }
    }

    pub fn apply_detail(&mut self, name: &str, data: &Value) {
        match LibraryDetail::parse(data) {
            Some(detail) => {
                self.detail = Some(DetailView::new(detail));
                self.error = None;
            }
            None => {
                self.set_error(Some(format!("malformed factory reply for machine {name}")));
            }
        }
    }

    #[must_use]
    pub fn handle_key(&mut self, key: &str, kb: &KeybindingsManager) -> LibraryViewAction {
        if let Some(detail) = self.detail.as_mut() {
            if detail.handle_key(key, kb, self.viewport_rows, self.error.is_some())
                == DetailKey::Leave
            {
                self.detail = None;
            }
            return LibraryViewAction::None;
        }
        if key == "ctrl+c" || kb.matches(key, "tui.select.cancel") {
            return LibraryViewAction::Close;
        }
        if kb.matches(key, "tui.select.up") || kb.matches(key, "tui.select.down") {
            let delta: isize = if kb.matches(key, "tui.select.up") {
                -1
            } else {
                1
            };
            self.move_selection(delta);
            return LibraryViewAction::None;
        }
        if kb.matches(key, "tui.select.confirm") {
            if self.selected.is_some() {
                self.cursor_anchored = false;
            }
            match &self.selected {
                Some(RowKey::Machine(name)) => {
                    return LibraryViewAction::DrillIn { name: name.clone() };
                }
                Some(RowKey::Run { owner, run_id }) => {
                    let owned = self.owns(owner);
                    let run = self
                        .runs
                        .iter()
                        .find(|run| &run.owner_id == owner && &run.snapshot.run_id == run_id);
                    return if !owned {
                        LibraryViewAction::ForeignRun {
                            owner: run.map_or_else(|| owner.clone(), LibraryRun::owner_label),
                        }
                    } else if run.is_some_and(|run| !run.live_backing) {
                        LibraryViewAction::SavedRun {
                            run_id: run_id.clone(),
                            rearm_pending: run.is_some_and(|run| run.rearm_pending),
                        }
                    } else {
                        LibraryViewAction::OpenRun {
                            run_id: run_id.clone(),
                        }
                    };
                }
                None => {}
            }
        }
        LibraryViewAction::None
    }

    fn move_selection(&mut self, delta: isize) {
        let rows = self.rows();
        if rows.is_empty() {
            return;
        }
        let at = self
            .selected
            .as_ref()
            .and_then(|key| rows.iter().position(|row| row == key))
            .unwrap_or(0);
        let next = (at as isize + delta).clamp(0, rows.len() as isize - 1) as usize;
        let before = self.selected.clone();
        self.selected = rows.into_iter().nth(next);
        if self.selected != before {
            self.cursor_anchored = false;
        }
        self.row_notice = None;
    }

    #[must_use]
    pub fn render(&self, theme: &Theme, width: usize, kb: &KeybindingsManager) -> Vec<Line> {
        match &self.detail {
            Some(detail) => {
                detail.render(theme, width, kb, self.viewport_rows, self.error.as_deref())
            }
            None => self.render_list(theme, width, kb),
        }
    }

    fn run_rows(theme: &Theme, run: &LibraryRun, selected: bool, width: usize) -> Vec<Line> {
        let mut row: Line = vec![Span::raw(if selected { "    ▸ " } else { "      " })];
        row.push(theme.fg_span(ThemeColor::Dim, "↳ "));
        let state = run
            .snapshot
            .state
            .clone()
            .unwrap_or_else(|| "unknown".to_string());
        let qualifier = if run.saved {
            " · saved".to_string()
        } else {
            format!(" · {}", format_duration(run.snapshot.elapsed_ms))
        };
        let budget = width.saturating_sub(8 + 3 + str_width(&state) + str_width(&qualifier));
        let labels = budget.saturating_sub(3);
        let half = labels / 2;
        let name = run.snapshot.display_name();
        let owner = run.owner_label();
        let name_cap = if str_width(&owner) > half {
            half
        } else {
            labels.saturating_sub(str_width(&owner))
        };
        let owner_cap = if str_width(&name) > half {
            half
        } else {
            labels.saturating_sub(str_width(&name))
        };
        let name = truncate_to_width(&name, name_cap, "…");
        let owner = truncate_to_width(&owner, owner_cap, "…");
        let used = 8
            + str_width(&name)
            + 3
            + str_width(&owner)
            + 3
            + str_width(&state)
            + str_width(&qualifier);
        row.push(theme.fg_span(
            if selected {
                ThemeColor::Text
            } else {
                ThemeColor::Muted
            },
            name,
        ));
        row.push(theme.fg_span(ThemeColor::Muted, format!(" · {owner}")));
        row.push(theme.fg_span(
            run_state_color(run.snapshot.state.as_deref()),
            format!(" · {state}"),
        ));
        row.push(theme.fg_span(
            if run.saved {
                ThemeColor::Muted
            } else {
                ThemeColor::Dim
            },
            qualifier,
        ));
        let active = run.snapshot.active_state_ids();
        let mut units: Vec<String> = Vec::new();
        if !active.is_empty() {
            units.push(active.join("+"));
        }
        if let Some(usage) = &run.snapshot.usage {
            if usage.spawns > 0
                || usage.settled > 0
                || usage.running > 0
                || usage.transitions_fired > 0
            {
                units.push(format!("{} spawns", usage.spawns));
                units.push(format!("{} running", usage.running));
                units.push(format!("{} transitions", usage.transitions_fired));
            }
        }
        if units.is_empty() {
            return vec![row];
        }
        let joined = units.join(" · ");
        if 3 + str_width(&joined) <= width.saturating_sub(used) {
            row.push(theme.fg_span(ThemeColor::Dim, format!(" · {joined}")));
            return vec![row];
        }
        let room = width.saturating_sub(8);
        let mut lines = vec![row];
        let mut current = String::new();
        for unit in units {
            if !current.is_empty()
                && str_width(&current) + str_width(" · ") + str_width(&unit) > room
            {
                lines.push(vec![
                    Span::raw(" ".repeat(8)),
                    theme.fg_span(ThemeColor::Dim, current),
                ]);
                current = unit;
            } else {
                let _ = write!(
                    current,
                    "{}{unit}",
                    if current.is_empty() { "" } else { " · " }
                );
            }
        }
        if !current.is_empty() {
            lines.push(vec![
                Span::raw(" ".repeat(8)),
                theme.fg_span(ThemeColor::Dim, current),
            ]);
        }
        lines
    }

    fn machine_row(&self, theme: &Theme, machine: &LibraryMachine, selected: bool) -> Line {
        let mut row: Line = vec![Span::raw(if selected { "  ▸ " } else { "    " })];
        let live = self.backed_live_run_count(&machine.name);
        row.push(theme.fg_span(
            if live > 0 {
                ThemeColor::Success
            } else {
                ThemeColor::Dim
            },
            if live > 0 { "◈ " } else { "• " },
        ));
        row.push(theme.fg_span(
            if selected {
                ThemeColor::Text
            } else {
                ThemeColor::Muted
            },
            machine.name.clone(),
        ));
        let kind = if machine.kind == "directory" {
            " dir"
        } else {
            ""
        };
        row.push(theme.fg_span(ThemeColor::Dim, format!(" [{}{kind}]", machine.source)));
        if live > 0 {
            row.push(theme.fg_span(ThemeColor::Success, format!(" ● {live} live")));
        }
        row.push(theme.fg_span(ThemeColor::Muted, format!(" — {}", machine.description)));
        row
    }

    fn push_machine_block(
        &self,
        body: &mut Vec<ListRow>,
        theme: &Theme,
        machine: &LibraryMachine,
        width: usize,
    ) {
        let key = RowKey::Machine(machine.name.clone());
        let selected = self.selected.as_ref() == Some(&key);
        let row = self.machine_row(theme, machine, selected);
        body.push((Some(key), row));
        self.push_run_rows(body, theme, Some(&machine.name), width);
    }

    fn push_run_rows(
        &self,
        body: &mut Vec<ListRow>,
        theme: &Theme,
        machine: Option<&str>,
        width: usize,
    ) {
        for run in self.runs_of(machine) {
            let key = RowKey::Run {
                owner: run.owner_id.clone(),
                run_id: run.snapshot.run_id.clone(),
            };
            let selected = self.selected.as_ref() == Some(&key);
            let mut lines = Self::run_rows(theme, run, selected, width).into_iter();
            body.push((
                Some(key.clone()),
                lines.next().expect("the run's identity line"),
            ));
            for line in lines {
                body.push((Some(key.clone()), line));
            }
        }
    }

    fn list_rows(&self, theme: &Theme, width: usize) -> Vec<ListRow> {
        let mut body: Vec<ListRow> = Vec::new();
        let (live, quiet) = self.machine_partition();
        for machine in &live {
            self.push_machine_block(&mut body, theme, machine, width);
        }
        if !live.is_empty() && !quiet.is_empty() {
            body.push((None, vec![Span::raw("")]));
        }
        for machine in &quiet {
            self.push_machine_block(&mut body, theme, machine, width);
        }
        if self.runs_of(None).next().is_some() {
            body.push((None, vec![Span::raw("")]));
            body.push((
                None,
                vec![
                    Span::raw("  "),
                    theme.fg_span(ThemeColor::Dim, "runs of stored specs"),
                ],
            ));
            self.push_run_rows(&mut body, theme, None, width);
        }
        body
    }

    fn render_list(&self, theme: &Theme, width: usize, kb: &KeybindingsManager) -> Vec<Line> {
        let live = self
            .runs
            .iter()
            .filter(|run| !run.saved && run.snapshot.is_live())
            .count();
        let mut title = if self.loaded {
            format!("machines · {}", self.machines.len())
        } else {
            "machines".to_string()
        };
        if live > 0 {
            let _ = write!(
                title,
                " · {live} live run{}",
                if live == 1 { "" } else { "s" }
            );
        }
        let mut header = vec![vec![
            Span::raw("  "),
            theme.fg_span(ThemeColor::ToolTitle, title),
        ]];
        header.push(vec![Span::raw("")]);
        let body = self.list_rows(theme, width);
        let mut tail: Vec<Line> = Vec::new();
        if self.machines.is_empty() {
            let note = if self.loaded {
                "No machines in the library (add one with prime-agent factory import, or a machine directory under ~/.prime/agent/machines)."
            } else {
                "Loading the machine library…"
            };
            tail.push(vec![
                Span::raw("  "),
                theme.fg_span(ThemeColor::Muted, note),
            ]);
        }
        if let Some(first) = self.warnings.first() {
            tail.push(vec![Span::raw("")]);
            let count = self.warnings.len();
            tail.push(vec![
                Span::raw("  "),
                theme.fg_span(
                    ThemeColor::Warning,
                    format!(
                        "{count} machine{} failed to load: {first}",
                        if count == 1 { "" } else { "s" }
                    ),
                ),
            ]);
        }
        if let Some(first) = self.overview_warnings.first() {
            tail.push(vec![Span::raw("")]);
            let count = self.overview_warnings.len();
            tail.push(vec![
                Span::raw("  "),
                theme.fg_span(
                    ThemeColor::Warning,
                    format!(
                        "{count} overview warning{}: {first}",
                        if count == 1 { "" } else { "s" }
                    ),
                ),
            ]);
        }
        if let Some(error) = &self.overview_error {
            tail.push(vec![Span::raw("")]);
            tail.push(vec![
                Span::raw("  "),
                theme.fg_span(ThemeColor::Error, format!("Error: {error}")),
            ]);
        }
        if let Some(error) = &self.error {
            tail.push(vec![Span::raw("")]);
            tail.push(vec![
                Span::raw("  "),
                theme.fg_span(ThemeColor::Error, format!("Error: {error}")),
            ]);
        }
        if let Some(notice) = &self.row_notice {
            tail.push(vec![Span::raw("")]);
            tail.push(vec![
                Span::raw("  "),
                theme.fg_span(ThemeColor::Warning, notice.clone()),
            ]);
        }
        tail.push(vec![Span::raw("")]);
        tail.push(vec![
            Span::raw("  "),
            theme.fg_span(ThemeColor::Dim, list_hint(kb, "move", "close")),
        ]);
        let budget = self.viewport_rows.max(header.len() + tail.len() + 1);
        let body_budget = budget.saturating_sub(header.len() + tail.len()).max(1);
        let selected_at = body
            .iter()
            .position(|(key, _)| key.is_some() && key.as_ref() == self.selected.as_ref())
            .unwrap_or(0);
        let block_end = selected_at
            + body[selected_at..]
                .iter()
                .position(|(key, _)| key.as_ref() != self.selected.as_ref())
                .unwrap_or(body.len() - selected_at);
        let start = if body.len() > body_budget {
            block_end.saturating_sub(body_budget).min(selected_at)
        } else {
            0
        };
        header.extend(
            body.into_iter()
                .skip(start)
                .take(body_budget)
                .map(|(_, row)| row),
        );
        while header.len() < budget.saturating_sub(tail.len()) {
            header.push(vec![]);
        }
        header.extend(tail);
        header
            .into_iter()
            .map(|row| truncate_line(&row, width, ""))
            .collect()
    }
}

fn list_hint(kb: &KeybindingsManager, middle: &str, close: &str) -> String {
    let key = |binding: &str, fallback: &str| {
        kb.first_key(binding)
            .map_or_else(|| fallback.to_string(), |key| format_key_text(&key))
    };
    format!(
        "{}/{} {middle} · {} open · {} {close}",
        key("tui.select.up", "\u{2191}"),
        key("tui.select.down", "\u{2193}"),
        key("tui.select.confirm", "Enter"),
        key("tui.select.cancel", "Esc"),
    )
}

mod detail;
#[cfg(test)]
mod tests;

pub use detail::LibraryDetail;
use detail::{DetailKey, DetailView};
