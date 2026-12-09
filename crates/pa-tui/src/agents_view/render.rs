use super::{
    build_layout, mpsc, pad_line, section_title, str_width, truncate_text, AgentsStep,
    AgentsViewMode, AgentsViewRow, AgentsViewUiMode, Composer, Duration, Line, Result, RowKind,
    RowLayout, Section, Theme, ThemeColor, UiInput, Value,
};

impl AgentsViewMode {
    pub(super) fn render_frame(
        &mut self,
        width: usize,
        height: usize,
    ) -> (Vec<Line>, Option<(usize, usize)>) {
        self.last_height = height;
        if let Some(view) = self.shell_view.as_mut() {
            view.set_viewport_rows(height);
            self.click_rows.clear();
            self.hover_row = None;
            let mut lines = view.render(&self.theme, width, &self.keybindings);
            lines.resize_with(height, Vec::new);
            return (lines, None);
        }
        let mut lines: Vec<Line> = Vec::new();
        let count_agents = |section: Section| {
            self.rows
                .iter()
                .filter(|row| row.kind == RowKind::Agent && row.section == section)
                .count()
        };
        let (running, idle, inactive) = (
            count_agents(Section::Running),
            count_agents(Section::Idle),
            count_agents(Section::Inactive),
        );
        let mut extra_metadata = vec![(
            "agents".to_string(),
            format!("{running} running, {idle} idle, {inactive} inactive"),
        )];
        if let Some(root) = &self.scope_root {
            extra_metadata.push(("depth".to_string(), root.child_depth.to_string()));
        }
        let theme = &self.theme;
        let chrome = crate::chrome::ChromeState {
            version: self.options.version.clone(),
            cwd: self.options.cwd.to_string_lossy().to_string(),
            extra_metadata,
            splash_hide_cwd: self.scope_active,
            ..Default::default()
        };
        lines.extend(crate::chrome::render_splash(&chrome, theme, width));
        lines.extend(self.render_incident_notice(width));
        if self.scope_active {
            if let Some(scope) = &self.options.scope {
                let title = scope
                    .session_name
                    .clone()
                    .filter(|name| !name.trim().is_empty())
                    .unwrap_or_else(|| "Untitled agent".to_string());
                let label = truncate_text(
                    &format!("\u{2190} back \u{b7} {title} \u{203a} subagents"),
                    width,
                );
                let mut row = vec![crate::Span::styled(label, theme.fg_style(ThemeColor::Dim))];
                row = crate::width::pad_line(row, width);
                lines.push(row);
                lines.push(vec![]);
            }
        }

        let (header, prompt_rows, box_cursor) = self.render_prompt(width);
        lines.extend(header);
        let prompt_start = lines.len();
        lines.extend(prompt_rows);
        let cursor = box_cursor.map(|(row, col)| (prompt_start + row, col));
        lines.push(vec![]);

        let budget = height.saturating_sub(lines.len() + 1);
        let notice_panel = self
            .notice
            .as_deref()
            .filter(|_| budget >= 4)
            .map(|notice| self.render_notice(notice, width, budget));
        let status_fallback: Option<String> = notice_panel
            .is_none()
            .then(|| {
                self.notice
                    .as_deref()
                    .and_then(|notice| notice.lines().next())
            })
            .flatten()
            .map(str::to_string);
        let notice_height = notice_panel.as_ref().map_or(0, Vec::len);
        let unloaded = self.saved_more.as_ref().map(|more| {
            let text = if self.query.trim().is_empty() {
                format!(
                    "{} older sessions not loaded \u{b7} scroll to load",
                    more.remaining
                )
            } else {
                format!("Searching {} older sessions\u{2026}", more.remaining)
            };
            pad_line(
                vec![self.theme.fg(ThemeColor::Dim, truncate_text(&text, width))],
                width,
            )
        });
        let list_rows = height
            .saturating_sub(lines.len() + 1 + notice_height + usize::from(unloaded.is_some()));
        let list_frame_row = lines.len();
        lines.extend(self.render_list(width, list_rows, list_frame_row));
        lines.extend(unloaded);
        if let Some(panel) = notice_panel {
            lines.extend(panel);
        }
        while lines.len() < height.saturating_sub(1) {
            lines.push(vec![]);
        }
        lines.push(self.render_hints(width, status_fallback.as_deref()));
        while lines.len() > height {
            lines.pop();
        }
        (lines, cursor)
    }

    fn render_prompt(&mut self, width: usize) -> (Vec<Line>, Vec<Line>, Option<(usize, usize)>) {
        let theme = &self.theme;
        match &mut self.composer {
            Composer::Search => {
                let mut prompt: Line = vec![crate::Span::styled(
                    " >  ".to_string(),
                    theme.fg_style(ThemeColor::Muted),
                )];
                let head = truncate_text(&self.query, width.saturating_sub(5).max(1));
                prompt.push(crate::Span::styled(head, theme.fg_style(ThemeColor::Muted)));
                if self.query.is_empty() {
                    prompt.push(crate::Span::styled(
                        " ".to_string(),
                        theme.fg_style(ThemeColor::Muted),
                    ));
                    let placeholder = if self.content_search.enabled {
                        "Search session messages"
                    } else {
                        "Search sessions"
                    };
                    prompt.push(crate::Span::styled(
                        placeholder.to_string(),
                        theme.fg_style(ThemeColor::Dim),
                    ));
                }
                (
                    Vec::new(),
                    vec![prompt],
                    Some((0, 4 + str_width(&self.query).min(width.saturating_sub(5)))),
                )
            }
            Composer::Reply(reply) => {
                let overlay = crate::view::editor_surface::overlay(&reply.editor, theme, width);
                let header = reply.header_line(theme);
                let placeholder = reply.placeholder();
                let surface = crate::view::editor_surface::render(
                    &mut reply.editor,
                    theme,
                    width,
                    u16::try_from(self.last_height).unwrap_or(u16::MAX),
                    Some(header),
                    Some(placeholder),
                );
                (overlay, surface.rows, surface.cursor)
            }
            Composer::Rename(rename) => {
                let header =
                    vec![theme.fg(ThemeColor::Warning, "Rename agent session".to_string())];
                let surface = crate::view::editor_surface::render(
                    &mut rename.editor,
                    theme,
                    width,
                    u16::try_from(self.last_height).unwrap_or(u16::MAX),
                    Some(header),
                    Some("Name this agent session"),
                );
                (Vec::new(), surface.rows, surface.cursor)
            }
        }
    }

    pub(super) fn render_notice(&self, notice: &str, width: usize, budget: usize) -> Vec<Line> {
        let theme = &self.theme;
        let inner = width.saturating_sub(4).max(1);
        let mut content: Vec<Line> = Vec::new();
        for line in notice.split('\n') {
            if line.trim().is_empty() {
                content.push(vec![]);
                continue;
            }
            content.extend(crate::width::wrap_text(line, inner));
        }
        let cap = budget.saturating_sub(3).max(1);
        if content.len() > cap {
            if cap == 1 {
                content.clear();
            } else {
                content.truncate(cap - 1);
            }
            content.extend(crate::width::wrap_text(
                "… the notice continues — a taller pane shows it whole",
                inner,
            ));
            content.truncate(cap);
        }
        content.push(vec![crate::Span::styled(
            "any key dismisses".to_string(),
            theme.fg_style(ThemeColor::Dim),
        )]);
        let border = |left: &str, right: &str| {
            let row = vec![
                crate::Span::styled(left.to_string(), theme.fg_style(ThemeColor::Dim)),
                crate::Span::styled(
                    "─".repeat(width.saturating_sub(2)),
                    theme.fg_style(ThemeColor::Dim),
                ),
                crate::Span::styled(right.to_string(), theme.fg_style(ThemeColor::Dim)),
            ];
            crate::width::pad_line(row, width)
        };
        let mut panel = Vec::with_capacity(content.len() + 2);
        panel.push(border("┌", "┐"));
        for line in content {
            let mut row = vec![crate::Span::styled(
                "│ ".to_string(),
                theme.fg_style(ThemeColor::Dim),
            )];
            row.extend(line);
            let used: usize = row.iter().map(|s| str_width(&s.content)).sum();
            row.push(crate::Span::raw(" ".repeat(width.saturating_sub(used + 2))));
            row.push(crate::Span::styled(
                " │".to_string(),
                theme.fg_style(ThemeColor::Dim),
            ));
            panel.push(crate::width::pad_line(row, width));
        }
        panel.push(border("└", "┘"));
        panel
    }

    pub(super) fn render_list(
        &mut self,
        width: usize,
        max_rows: usize,
        frame_row: usize,
    ) -> Vec<Line> {
        enum DisplayItem<'a> {
            Spacer,
            Heading(Section),
            ShellsHeading(usize),
            Row(usize, &'a AgentsViewRow),
            Detail(Line),
        }
        self.click_rows.clear();
        if max_rows == 0 {
            return Vec::new();
        }
        if self.rows.is_empty() {
            let text = match (self.query.trim().is_empty(), self.scope_active) {
                (false, _) if self.content_search.enabled => {
                    if self.content_search.pending(self.query.trim()) {
                        "Searching session messages\u{2026}"
                    } else {
                        "No session messages match your search."
                    }
                }
                (false, _) => "No sessions match your search.",
                (true, true) => "No subagents yet.",
                (true, false) => "No sessions yet.",
            };
            return vec![vec![self.theme.fg(ThemeColor::Dim, text.to_string())]];
        }
        let layout = build_layout(&self.rows, width);
        let mut note_details = self
            .rows
            .get(self.selected)
            .map(|row| self.render_note_details(row, width))
            .filter(|details| !details.is_empty());
        let counts: Vec<(Section, usize)> = [Section::Running, Section::Idle, Section::Inactive]
            .into_iter()
            .map(|section| {
                (
                    section,
                    self.rows
                        .iter()
                        .filter(|row| {
                            row.depth == 0 && row.kind == RowKind::Agent && row.section == section
                        })
                        .count(),
                )
            })
            .collect();
        let mut display: Vec<DisplayItem> = Vec::new();
        if self.query.trim().is_empty() {
            let shells: Vec<(usize, &AgentsViewRow)> = self
                .rows
                .iter()
                .enumerate()
                .filter(|(_, row)| row.kind == RowKind::PersistentShell)
                .collect();
            if !shells.is_empty() {
                display.push(DisplayItem::ShellsHeading(shells.len()));
                display.extend(
                    shells
                        .into_iter()
                        .map(|(index, row)| DisplayItem::Row(index, row)),
                );
            }
            for (section, count) in &counts {
                if *count == 0 {
                    continue;
                }
                if !display.is_empty() {
                    display.push(DisplayItem::Spacer);
                }
                display.push(DisplayItem::Heading(*section));
                let mut include = false;
                for (index, row) in self.rows.iter().enumerate() {
                    if row.depth == 0 {
                        include = row.kind == RowKind::Agent && row.section == *section;
                    }
                    if include {
                        display.push(DisplayItem::Row(index, row));
                        if index == self.selected {
                            if let Some(details) = note_details.take() {
                                display.extend(details.into_iter().map(DisplayItem::Detail));
                            }
                        }
                    }
                }
            }
        } else {
            for (index, row) in self.rows.iter().enumerate() {
                display.push(DisplayItem::Row(index, row));
                if index == self.selected {
                    if let Some(details) = note_details.take() {
                        display.extend(details.into_iter().map(DisplayItem::Detail));
                    }
                }
            }
        }
        let header_rows = max_rows.saturating_sub(1).min(2);
        let visible_rows = max_rows - header_rows;
        let selected_identity = self
            .rows
            .get(self.selected)
            .map(|row| row.identity.as_str());
        let selected_display_index = display
            .iter()
            .position(
                |item| matches!(item, DisplayItem::Row(_, row) if Some(row.identity.as_str()) == selected_identity),
            )
            .map_or(-1, |index| index as isize);
        let detail_count = display
            .iter()
            .filter(|item| matches!(item, DisplayItem::Detail(_)))
            .count() as isize;
        let block_end = selected_display_index + detail_count;
        let anchor = selected_display_index - (visible_rows / 2) as isize;
        let upper = display.len() as isize - visible_rows as isize;
        let start = anchor.min(upper).max(0) as usize;
        let mut show_leading = start > 0 && visible_rows > 1;
        let mut show_trailing = start + visible_rows < display.len() && visible_rows > 2;
        let mut content_rows =
            visible_rows - usize::from(show_leading) - usize::from(show_trailing);
        let mut slice_start;
        let mut slice_end;
        loop {
            slice_start = if block_end >= start as isize + content_rows as isize {
                (block_end + 1 - content_rows as isize).min(selected_display_index) as usize
            } else {
                start
            };
            slice_end = (slice_start + content_rows).min(display.len());
            let leading = slice_start > 0 && visible_rows > 1;
            let trailing = slice_end < display.len() && visible_rows > 2;
            if (leading, trailing) == (show_leading, show_trailing) {
                break;
            }
            show_leading = leading;
            show_trailing = trailing;
            content_rows = visible_rows - usize::from(leading) - usize::from(trailing);
        }
        let shift = header_rows + usize::from(show_leading);
        let mut lines: Vec<Line> = Vec::with_capacity(content_rows);
        let mut click_rows: Vec<(usize, usize)> = Vec::new();
        for item in &display[slice_start..slice_end] {
            let local = lines.len();
            match item {
                DisplayItem::Spacer => lines.push(Vec::new()),
                DisplayItem::Heading(section) => {
                    let count = counts
                        .iter()
                        .find(|(count_section, _)| count_section == section)
                        .map_or(0, |(_, count)| *count);
                    lines.push(vec![self.theme.fg(
                        ThemeColor::Muted,
                        truncate_text(&format!("{} ({count})", section_title(*section)), width),
                    )]);
                }
                DisplayItem::ShellsHeading(count) => {
                    lines.push(vec![self.theme.fg(
                        ThemeColor::Muted,
                        truncate_text(&format!("Persistent shells ({count})"), width),
                    )]);
                }
                DisplayItem::Row(index, row) => {
                    let frame_position = frame_row + local + shift;
                    let hovered = self.hover_row == Some(frame_position);
                    lines.push(self.render_row(row, &layout, width, hovered));
                    if row.selectable() {
                        click_rows.push((local, *index));
                    }
                }
                DisplayItem::Detail(detail) => {
                    lines.push(detail.clone());
                }
            }
        }
        if show_leading {
            lines.insert(0, vec![self.theme.fg(ThemeColor::Dim, "  ...".to_string())]);
        }
        if show_trailing {
            lines.push(vec![self.theme.fg(ThemeColor::Dim, "  ...".to_string())]);
        }
        if header_rows > 1 {
            lines.insert(0, Vec::new());
        }
        if header_rows > 0 {
            lines.insert(
                0,
                vec![crate::Span::styled(
                    layout.legend,
                    self.theme
                        .fg_style(ThemeColor::Text)
                        .add_modifier(ratatui::style::Modifier::BOLD),
                )],
            );
        }
        self.click_rows = click_rows
            .into_iter()
            .map(|(local, index)| (frame_row + local + shift, index))
            .collect();
        if self.hover_row.is_some_and(|row| {
            !self
                .click_rows
                .iter()
                .any(|(click_row, _)| *click_row == row)
        }) {
            self.hover_row = None;
        }
        lines
    }

    pub(super) fn render_row(
        &self,
        row: &AgentsViewRow,
        layout: &RowLayout,
        width: usize,
        hovered: bool,
    ) -> Line {
        let theme = &self.theme;
        if row.kind == RowKind::Code {
            let text = format!("{}  {}", depth_indent(row.depth), row.title);
            let line = pad_line(
                vec![theme.fg(ThemeColor::Muted, truncate_text(&text, width))],
                width,
            );
            return theme.bg_paint(crate::theme::ThemeBg::ToolPanelBg, line);
        }
        let selected = Some(row.identity.as_str())
            == self.rows.get(self.selected).map(|r| r.identity.as_str());
        if matches!(row.kind, RowKind::Shells | RowKind::FactoryRuns) {
            let text = format!("{}{}", depth_indent(row.depth), row.title);
            let line = pad_line(vec![crate::Span::raw(truncate_text(&text, width))], width);
            return finish_session_row(theme, line, selected, hovered, width);
        }
        if row.kind == RowKind::SubagentSummary {
            let indent = depth_indent(row.depth);
            let marker = if row.expanded { "\u{25be}" } else { "\u{25b8}" };
            let text = format!("{indent}{marker} {}", row.title);
            if row
                .identity
                .starts_with(crate::agents_view_forest::SUMMARY_ROW_PREFIX)
            {
                let zone = layout.name_width + 2 + layout.model_width;
                let title = crate::agents_view_state::truncate_text(&text, zone);
                let pad = zone.saturating_sub(str_width(&title));
                let line: Line = vec![
                    crate::Span::raw(title),
                    crate::Span::raw(" ".repeat(pad)),
                    crate::Span::styled("  ".to_string(), ratatui::style::Style::default()),
                    theme.fg(
                        ThemeColor::Dim,
                        layout
                            .details
                            .get(&row.identity)
                            .cloned()
                            .unwrap_or_default(),
                    ),
                ];
                let line = pad_line(line, width);
                return finish_session_row(theme, line, selected, hovered, width);
            }
            let line: Line = vec![crate::Span::raw(crate::agents_view_state::truncate_text(
                &text, width,
            ))];
            let line = pad_line(line, width);
            return finish_session_row(theme, line, selected, hovered, width);
        }
        let child_state = super::child_state::classify_child_state(row);
        let (icon, icon_color) = if let Some(state) = child_state.as_ref() {
            state.row_icon(self.pulse)
        } else {
            let icon = match row.section {
                _ if row.kind == RowKind::PersistentShell => "$",
                Section::Running => {
                    super::child_state::RUNNING_ICONS
                        [self.pulse % super::child_state::RUNNING_ICONS.len()]
                }
                _ => "\u{2022}",
            };
            let color = match row.section {
                Section::Running => ThemeColor::Text,
                Section::Idle => ThemeColor::Warning,
                Section::Inactive => ThemeColor::Dim,
            };
            (icon, color)
        };
        let icon_style = theme
            .fg_style(icon_color)
            .add_modifier(ratatui::style::Modifier::BOLD);
        let indent = truncate_text(
            &depth_indent(row.depth),
            layout.name_width.saturating_sub(2),
        );
        let indent_width = str_width(&indent);
        let mut line: Line = Vec::new();
        if indent_width > 0 {
            line.push(crate::Span::raw(indent));
        }
        line.push(crate::Span::styled(icon, icon_style));
        line.push(crate::Span::styled(
            " ".to_string(),
            ratatui::style::Style::default(),
        ));
        let session_id = row
            .summary
            .get("sessionId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let active_session_id = row.summary.get("activeSessionId").and_then(Value::as_str);
        let jobs: Vec<&crate::heartbeats_picker::HeartbeatJob> = self
            .heartbeats
            .iter()
            .map(|entry| &entry.job)
            .filter(|job| job.in_session(active_session_id, session_id))
            .collect();
        let badge = (!jobs.is_empty())
            .then(|| format!("\u{25f7} {}", jobs.len()))
            .filter(|badge| layout.name_width > 2 + indent_width + str_width(badge));
        let badge_width = badge.as_deref().map_or(0, |badge| str_width(badge) + 1);
        if let Some(badge) = badge {
            let color = if jobs.iter().any(|job| job.is_active()) {
                ThemeColor::Success
            } else {
                ThemeColor::Warning
            };
            line.push(crate::Span::styled(badge, theme.fg_style(color)));
            line.push(crate::Span::styled(
                " ".to_string(),
                ratatui::style::Style::default(),
            ));
        }
        let machine_child = row
            .summary
            .get("rlmChildId")
            .and_then(Value::as_str)
            .and_then(|child| self.machine_children_label(child));
        let machine_chip = machine_child.is_some().then_some("\u{2699}");
        let machine_width = machine_chip.map_or(0, |chip| str_width(chip) + 1);
        if let Some(chip) = machine_chip {
            line.push(crate::Span::styled(
                chip,
                theme.fg_style(ThemeColor::Warning),
            ));
            line.push(crate::Span::styled(
                " ".to_string(),
                ratatui::style::Style::default(),
            ));
        }
        let name_budget = layout
            .name_width
            .saturating_sub(2 + indent_width + badge_width + machine_width);
        let min_title = str_width(&row.title).min(4);
        let (outcome_chip, reply_chip, tag_width) = if let Some(state) = child_state.as_ref() {
            let (outcome_label, outcome_color) = state.outcome_label();
            let sep_width = str_width(" \u{b7} ");
            let outcome_total = sep_width + str_width(outcome_label);
            let reply_label = state.explicit_reply_label();
            let full_total =
                outcome_total + reply_label.map_or(0, |label| sep_width + str_width(label));
            if let Some(reply) = reply_label.filter(|_| name_budget >= min_title + full_total) {
                (
                    Some((outcome_label, outcome_color)),
                    Some(reply),
                    full_total,
                )
            } else if name_budget >= min_title + outcome_total {
                (Some((outcome_label, outcome_color)), None, outcome_total)
            } else {
                (None, None, 0)
            }
        } else {
            (None, None, 0)
        };
        let title = truncate_text(&row.title, name_budget.saturating_sub(tag_width));
        let pad = name_budget.saturating_sub(str_width(&title) + tag_width);
        line.push(crate::Span::styled(title, theme.fg_style(ThemeColor::Text)));
        if let Some((label, color)) = outcome_chip {
            line.push(crate::Span::styled(
                " \u{b7} ".to_string(),
                theme.fg_style(ThemeColor::Dim),
            ));
            line.push(crate::Span::styled(
                label.to_string(),
                theme.fg_style(color),
            ));
            if let Some(reply) = reply_chip {
                line.push(crate::Span::styled(
                    " \u{b7} ".to_string(),
                    theme.fg_style(ThemeColor::Dim),
                ));
                line.push(crate::Span::styled(
                    reply.to_string(),
                    theme.fg_style(ThemeColor::Accent),
                ));
            }
        }
        line.push(crate::Span::raw(" ".repeat(pad)));
        line.push(crate::Span::styled(
            "  ".to_string(),
            ratatui::style::Style::default(),
        ));
        line.push(theme.fg(ThemeColor::Muted, cell(&row.model, layout.model_width)));
        line.push(crate::Span::styled(
            "  ".to_string(),
            ratatui::style::Style::default(),
        ));
        let details = layout
            .details
            .get(&row.identity)
            .cloned()
            .unwrap_or_default();
        line.push(theme.fg(ThemeColor::Dim, details));
        finish_session_row(theme, line, selected, hovered, width)
    }

    /// The machine-child label for one spawned child id (the M1 note's
    /// `in factory: <run>/<state>` vocabulary).
    fn machine_children_label(&self, child: &str) -> Option<String> {
        self.machine_children
            .get(child)
            .map(|marker| marker.label.clone())
    }

    /// The selected agent/subagent row's progress note: wrapped,
    /// indented to the title column, dim; other row kinds render nothing.
    pub(super) fn render_note_details(&self, row: &AgentsViewRow, width: usize) -> Vec<Line> {
        if width == 0 {
            return Vec::new();
        }
        if !matches!(row.kind, RowKind::Agent | RowKind::Subagent) {
            return Vec::new();
        }
        let machine_label = row
            .summary
            .get("rlmChildId")
            .and_then(Value::as_str)
            .and_then(|child| self.machine_children_label(child));
        let child_state = super::child_state::classify_child_state(row);
        if child_state.is_none() {
            if let Some(label) = machine_label.as_deref() {
                let dim = self.theme.fg_style(ThemeColor::Dim);
                return vec![vec![crate::Span::styled(
                    format!("  in factory: {label}"),
                    dim,
                )]];
            }
        }
        // Keep room for a wide character when nesting exceeds the pane.
        let indent_width = (str_width(&depth_indent(row.depth)) + 2).min(width.saturating_sub(2));
        let indent = " ".repeat(indent_width);
        let wrap_width = width.saturating_sub(str_width(&indent)).max(1);
        let wrap_detail = |text: &str, color: ThemeColor| -> Vec<Line> {
            let style = self.theme.fg_style(color);
            crate::width::wrap_text(text, wrap_width)
                .into_iter()
                .map(|mut wrapped| {
                    let mut out: Line = vec![crate::Span::styled(indent.clone(), style)];
                    for span in wrapped.drain(..) {
                        out.push(crate::Span::styled(span.content, style));
                    }
                    // A one-column pane cannot contain a wide character.
                    crate::width::slice_line_by_column_strict(&out, 0, width, true)
                })
                .collect()
        };
        let mut lines = Vec::new();
        if let Some(state) = child_state {
            for (text, color) in state.detail_lines() {
                lines.extend(wrap_detail(&text, color));
            }
            if let Some(label) = machine_label.as_deref() {
                lines.extend(wrap_detail(
                    &format!("in factory: {label}"),
                    ThemeColor::Dim,
                ));
            }
        }
        if let Some(note) = row
            .summary
            .get("progressNote")
            .and_then(Value::as_str)
            .map(|text| text.split_whitespace().collect::<Vec<_>>().join(" "))
            .filter(|text| !text.is_empty())
        {
            lines.extend(wrap_detail(&note, ThemeColor::Dim));
        }
        lines
    }

    pub(super) fn render_hints(&self, width: usize, status_override: Option<&str>) -> Line {
        let theme = &self.theme;
        let first = |id: &str| {
            self.keybindings
                .first_key(id)
                .map(|key| crate::keybindings::format_key_text(&key))
        };
        if self.exit_armed {
            let hint = first("app.clear").map_or_else(
                || "Press again to exit".to_string(),
                |key| format!("Press {key} again to exit"),
            );
            return truncate_line(&vec![theme.fg(ThemeColor::Muted, hint)], width);
        }
        if let Some(pending) = &self.pending_delete {
            let stop = self
                .rows
                .iter()
                .find(|row| row.identity == pending.identity)
                .map_or(pending.stop, Self::delete_arm_word);
            let word = if stop { "stop" } else { "delete" };
            let hint = first("app.agents.delete").map_or_else(
                || format!("Press again to {word}"),
                |key| format!("Press {key} again to {word}"),
            );
            return truncate_line(&vec![theme.fg(ThemeColor::Muted, hint)], width);
        }
        if let Some(status) = self.status.as_ref() {
            return vec![theme.fg(status.tone().color(), truncate_text(status.text(), width))];
        }
        if let Some(status) = status_override {
            return vec![theme.fg(ThemeColor::Error, truncate_text(status, width))];
        }
        if let Composer::Reply(reply) = &self.composer {
            let current = self.current_reply_summary(&reply.target);
            let live = current
                .get("activeSessionId")
                .and_then(serde_json::Value::as_str)
                .is_some();
            let streaming = live
                && current
                    .get("isStreaming")
                    .and_then(serde_json::Value::as_bool)
                    == Some(true);
            let word = if streaming {
                "steer"
            } else if live {
                "send"
            } else {
                "resume & send"
            };
            let mut hints = vec![format!(
                "{} {word}",
                self.keybindings.key_text("tui.select.confirm")
            )];
            if !reply.editor.get_text().trim().is_empty() {
                hints.push(format!(
                    "{} queue",
                    self.keybindings.key_text("app.message.followUp")
                ));
            }
            hints.push(format!(
                "{} cancel",
                self.keybindings.key_text("tui.select.cancel")
            ));
            let hint = hints.join("   ");
            return truncate_line(&vec![theme.fg(ThemeColor::Muted, hint)], width);
        }
        if let Composer::Rename(_) = &self.composer {
            let hint = format!(
                "{} save   {} cancel",
                self.keybindings.key_text("tui.select.confirm"),
                self.keybindings.key_text("tui.select.cancel")
            );
            return truncate_line(&vec![theme.fg(ThemeColor::Muted, hint)], width);
        }
        let right_action = match self.rows.get(self.selected) {
            Some(row) if row.kind == RowKind::SubagentSummary => {
                if row.expanded {
                    "collapse"
                } else {
                    "expand"
                }
            }
            _ => "open",
        };
        let pair = |a: &str, b: &str| match (first(a), first(b)) {
            (Some(a), Some(b)) => Some(format!("{a}/{b}")),
            (Some(only), None) | (None, Some(only)) => Some(only),
            (None, None) => None,
        };
        let mut segments = Vec::new();
        if let Some(keys) = pair("tui.select.up", "tui.select.down") {
            segments.push(format!("{keys} navigate"));
        }
        if let (Some(top), Some(bottom)) = (first("tui.select.top"), first("tui.select.bottom")) {
            segments.push(format!("{top}/{bottom} first/last"));
        }
        if let Some(keys) = pair("tui.select.confirm", "app.agents.open") {
            segments.push(format!("{keys} {right_action}"));
        }
        if self.query.is_empty() {
            let all =
                |id: &str| Some(self.keybindings.key_text(id)).filter(|keys| !keys.is_empty());
            if let Some(keys) = all("app.agents.rename").filter(|_| self.rename_target().is_some())
            {
                segments.push(format!("{keys} rename"));
            }
            if let Some(keys) = all("app.agents.reply").filter(|_| self.reply_target().is_some()) {
                segments.push(format!("{keys} reply"));
            }
            if let Some(pending) = self.delete_arm_target() {
                if let Some(keys) = all("app.agents.delete") {
                    let word = if pending.stop { "stop" } else { "delete" };
                    segments.push(format!("{keys} {word}"));
                }
            }
            if self
                .program_target()
                .is_some_and(|summary| summary.has_spawn_code)
            {
                if let Some(keys) = all("app.agents.program") {
                    segments.push(format!("{keys} program"));
                }
            }
            if self.factory_supported {
                if let Some(keys) = all("app.agents.factory") {
                    segments.push(format!("{keys} machines"));
                }
            }
            if self.scope_active {
                if let Some(back) = first("app.agents.back") {
                    segments.push(format!("{back} parent"));
                }
            }
        }
        if let Some(new) = first("app.agents.new") {
            segments.push(format!("{new} new"));
        }
        if self.content_search.supported {
            if let Some(keys) = first("app.agents.searchContent") {
                let target = if self.content_search.enabled {
                    "titles"
                } else {
                    "messages"
                };
                segments.push(format!("{keys} search {target}"));
            }
        }
        let hints = segments.join("   ");
        truncate_line(&vec![theme.fg(ThemeColor::Muted, hints)], width)
    }
}

pub(super) fn finish_session_row(
    theme: &Theme,
    mut line: Line,
    selected: bool,
    hovered: bool,
    width: usize,
) -> Line {
    if selected {
        return theme.selection_paint(pad_line(line, width));
    }
    if hovered {
        line = pad_line(line, width);
        theme.paint_hover_band(&mut line, 0..width);
    }
    line
}

fn depth_indent(depth: usize) -> String {
    " ".repeat(4 * depth)
}

pub(super) fn cell(value: &str, width: usize) -> String {
    let truncated = truncate_text(value, width);
    format!(
        "{truncated}{}",
        " ".repeat(width.saturating_sub(str_width(&truncated)))
    )
}

pub(super) fn truncate_line(line: &Line, width: usize) -> Line {
    let text = line.iter().map(|s| s.content.as_str()).collect::<String>();
    crate::width::wrap_text(&text, width.max(1))
        .into_iter()
        .next()
        .unwrap_or_default()
}

pub(super) enum Renderer {
    Terminal {
        term: ratatui::Terminal<crate::hyperlinks::LinkBackend>,
        show_hardware_cursor: bool,
    },
    Headless {
        width: u16,
        height: u16,
        frames: Vec<String>,
    },
}

impl Renderer {
    pub(super) fn setup(
        ui: AgentsViewUiMode,
        ui_tx: mpsc::UnboundedSender<UiInput>,
        exit_guard: crate::exit_guard::ExitGuard,
        surface_mounted: &std::sync::Arc<std::sync::atomic::AtomicBool>,
        show_hardware_cursor: bool,
    ) -> Result<Renderer> {
        match ui {
            AgentsViewUiMode::Terminal => {
                // Enable Windows VT processing before raw ANSI mode writes.
                pa_types::platform::console_init();
                // The raw-mode bracket's `cfmakeraw` write clears IXON, the kernel's one
                // trigger for lifting a pending Ctrl+S stop (see the flow e2e's launch route).
                crossterm::terminal::enable_raw_mode()?;
                surface_mounted.store(true, std::sync::atomic::Ordering::SeqCst);
                crate::altscreen::enter()?;
                crate::enhanced_keys::enable(&mut std::io::stdout())?;
                crate::mouse_tracking::enable(&mut std::io::stdout())?;
                crate::input::spawn_paste_aware_reader(move |input| match input {
                    crate::input::ReaderInput::BurstPaste(text) => {
                        ui_tx.send(UiInput::Paste(text)).is_ok()
                    }
                    crate::input::ReaderInput::ChunkEnd => true,
                    crate::input::ReaderInput::Mouse(report) => {
                        if crate::mouse_tracking::active() {
                            ui_tx.send(UiInput::Mouse(report)).is_ok()
                        } else {
                            true
                        }
                    }
                    crate::input::ReaderInput::Event(event) => match event {
                        crossterm::event::Event::Key(key) => {
                            exit_guard.observe_key(&key);
                            let Some(id) = crate::keys::key_event_to_id(&key) else {
                                return true;
                            };
                            ui_tx.send(UiInput::Key(id)).is_ok()
                        }
                        crossterm::event::Event::Paste(text) => {
                            ui_tx.send(UiInput::Paste(text)).is_ok()
                        }
                        crossterm::event::Event::Mouse(mouse) => {
                            let report = crate::mouse_tracking::active()
                                .then(|| crate::mouse::from_crossterm(mouse))
                                .flatten();
                            match report {
                                Some(event) => ui_tx.send(UiInput::Mouse(event)).is_ok(),
                                None => true,
                            }
                        }
                        crossterm::event::Event::Resize(..) => ui_tx.send(UiInput::Resize).is_ok(),
                        _ => true,
                    },
                });
                let terminal = ratatui::Terminal::new(crate::hyperlinks::stdout_backend())?;
                crossterm::queue!(
                    std::io::stdout(),
                    crossterm::terminal::Clear(crossterm::terminal::ClearType::All),
                    crossterm::cursor::Hide
                )?;
                Ok(Renderer::Terminal {
                    term: terminal,
                    show_hardware_cursor,
                })
            }
            AgentsViewUiMode::Headless(plan) => {
                let _ = crate::mouse_tracking::enable(&mut std::io::stdout());
                let steps = plan.steps;
                tokio::spawn(async move {
                    for step in steps {
                        match step {
                            AgentsStep::Type(text) => {
                                for ch in text.chars() {
                                    if ui_tx.send(UiInput::Key(ch.to_string())).is_err() {
                                        return;
                                    }
                                }
                            }
                            AgentsStep::Key(key) => {
                                if ui_tx.send(UiInput::Key(key)).is_err() {
                                    return;
                                }
                            }
                            AgentsStep::WaitSettle { timeout_ms } => {
                                let _ = ui_tx.send(UiInput::Settled);
                                tokio::time::sleep(Duration::from_millis(timeout_ms)).await;
                            }
                            AgentsStep::WaitRender { needle, timeout_ms } => {
                                if ui_tx
                                    .send(UiInput::WaitRender { needle, timeout_ms })
                                    .is_err()
                                {
                                    return;
                                }
                            }
                            AgentsStep::Click { row, col } => {
                                for sequence in [
                                    format!("\x1b[<0;{};{}M", col + 1, row + 1),
                                    format!("\x1b[<0;{};{}m", col + 1, row + 1),
                                ] {
                                    if let Some(event) =
                                        crate::mouse::parse_sgr_mouse_event(&sequence)
                                    {
                                        if ui_tx.send(UiInput::Mouse(event)).is_err() {
                                            return;
                                        }
                                    }
                                }
                            }
                            AgentsStep::Mouse(sequence) => {
                                if let Some(event) = crate::mouse::parse_sgr_mouse_event(&sequence)
                                {
                                    if ui_tx.send(UiInput::Mouse(event)).is_err() {
                                        return;
                                    }
                                }
                            }
                            AgentsStep::Notify(notify) => {
                                if ui_tx.send(UiInput::Notify(notify)).is_err() {
                                    return;
                                }
                            }
                        }
                    }
                    let _ = ui_tx.send(UiInput::Done);
                });
                Ok(Renderer::Headless {
                    width: plan.width,
                    height: plan.height,
                    frames: Vec::new(),
                })
            }
        }
    }

    pub(super) fn draw(&mut self, mode: &mut AgentsViewMode) -> Option<(usize, usize)> {
        match self {
            Renderer::Terminal {
                term,
                show_hardware_cursor,
            } => {
                let area = term.size().expect("terminal size");
                let (lines, cursor) = mode.render_frame(area.width as usize, area.height as usize);
                crate::hyperlinks::install_frame(&lines);
                let show = *show_hardware_cursor;
                term.draw(|f| {
                    let area = ratatui::layout::Rect::new(0, 0, area.width, area.height);
                    let rendered: Vec<ratatui::text::Line<'static>> =
                        lines.iter().map(crate::markdown::to_ratatui_line).collect();
                    f.render_widget(ratatui::text::Text::from(rendered), area);
                    if show {
                        if let Some((row, col)) = cursor {
                            if row < area.height as usize && col < area.width as usize {
                                f.set_cursor_position(ratatui::layout::Position::new(
                                    col as u16, row as u16,
                                ));
                            }
                        }
                    }
                })
                .expect("draw frame");
                if !show {
                    if let Some((row, col)) = cursor {
                        if row < area.height as usize && col < area.width as usize {
                            let _ = crossterm::execute!(
                                std::io::stdout(),
                                crossterm::cursor::MoveTo(col as u16, row as u16)
                            );
                        }
                    }
                }
                None
            }
            Renderer::Headless {
                width,
                height,
                frames,
            } => {
                let (lines, _) = mode.render_frame(*width as usize, *height as usize);
                let text = lines
                    .iter()
                    .map(|line| line.iter().map(|s| s.content.as_str()).collect::<String>())
                    .collect::<Vec<_>>()
                    .join("\n");
                if frames.last().map(String::as_str) != Some(text.as_str()) {
                    frames.push(text);
                }
                None
            }
        }
    }

    pub(super) fn headless_frames(&self) -> Option<&[String]> {
        match self {
            Renderer::Headless { frames, .. } => Some(frames),
            Renderer::Terminal { .. } => None,
        }
    }

    pub(super) fn finish(self, preserve_alt_screen: bool) -> Vec<String> {
        match self {
            Renderer::Terminal { term, .. } => {
                drop(term);
                // The input reader stands down before the pane is handed on: a parked reader would
                // hold crossterm's global event-reader lock indefinitely — the wake exits it now.
                crate::input::request_reader_stop();
                if preserve_alt_screen {
                    let mut out = std::io::stdout();
                    let _ = crate::enhanced_keys::disable(&mut out);
                    let _ = crate::mouse_tracking::disable(&mut out);
                    let _ = crossterm::execute!(std::io::stdout(), crossterm::cursor::Hide);
                } else {
                    crate::exit_restore::restore_terminal();
                }
                Vec::new()
            }
            Renderer::Headless { frames, .. } => frames,
        }
    }
}
