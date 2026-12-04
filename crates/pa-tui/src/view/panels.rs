//! The panel assembly: the dock — prompt-context rows, the queued-input
//! strip, the autocomplete overlay, the editor surface, the tray, the
//! subagent summary box (TS `SubagentSummaryLine`) — plus the share
//! loader and reload-box panels.

use super::click::{ClickAction, DockClickRegion, EditorClickSurface};
use super::editor_surface;
use super::{AgentView, ShareLoader};
use crate::chrome::{render_prompt_context, render_tray_with_hint};
use crate::theme::ThemeColor;
use crate::{Line, Span};
use ratatui::style::Style;

impl AgentView {
    pub fn render_dock(&mut self, width: usize) -> Vec<Line> {
        // The queued-input strip sits directly above the prompt dock rows
        // (TS `queuedMessagesContainer` above the editor).
        let (browse_key, follow_up_key) = {
            let kb = self.editor.keybindings();
            let browse = crate::keybindings::format_key_text(
                &kb.get_keys("app.message.navigateOlder").join("/"),
            );
            let follow_up = kb.first_key("app.message.followUp").map_or_else(
                || crate::keybindings::format_key_text("alt+enter"),
                |key| crate::keybindings::format_key_text(&key),
            );
            (browse, follow_up)
        };
        let queue_rows = crate::queued::render_queue_with_follow_up(
            &self.theme,
            &self.queued,
            &browse_key,
            &follow_up_key,
            width,
        );
        let mut lines = queue_rows;
        lines.extend(render_prompt_context(
            &self.detail_label(),
            &self.theme,
            width,
        ));
        let context_rows = lines.len();
        let overlay_rows = self.render_autocomplete_overlay(width);
        lines.extend(overlay_rows);
        let overlay_count = lines.len() - context_rows;
        let (editor_rows, cursor) = self.render_editor_surface(width, context_rows + overlay_count);
        self.dock_cursor = cursor.map(|(row, col)| (context_rows + overlay_count + row, col));
        lines.extend(editor_rows);
        // The tray's `← manage` hint is a click region (operator directive 2026-09-29): its own
        // cells, never the depth label, perform the handoff.
        let tray_row = lines.len();
        let (tray, tray_hint) = render_tray_with_hint(&self.chrome, &self.theme, width);
        lines.push(tray);
        if let Some(hint) = tray_hint.filter(|hint| hint.start < width) {
            self.click.record_dock_region(DockClickRegion {
                dock_row: tray_row,
                cols: hint.start..hint.end.min(width),
                action: ClickAction::OpenAgentsView,
            });
        }
        // The activity dock's group segments are click regions too: the
        // dock frame starts right under the tray.
        if let Some(dock) = &self.chrome.activity {
            let (frame, segments) =
                crate::chrome::render_activity_dock_segments(dock, &self.theme, width);
            for segment in segments {
                self.click.record_dock_region(DockClickRegion {
                    dock_row: tray_row + 1 + segment.row,
                    cols: segment.cols,
                    action: ClickAction::OpenDockGroup(segment.group),
                });
            }
            lines.extend(frame);
        }
        // The `/speed` footer (TS `footerSlot`): a dim row only while
        // the display is on with a sample.
        if let Some(speed) = &self.chrome.speed_text {
            lines.push(crate::chrome::render_speed_footer(
                speed,
                &self.theme,
                width,
            ));
        }
        lines
    }

    /// The autocomplete dropdown, mounted just above the editor surface (TS anchors the overlay
    /// above the cursor row). The panel opens with the full-width muted rule (the operator's
    /// 2026-09-26 top-border directive).
    pub(super) fn render_autocomplete_overlay(&mut self, width: usize) -> Vec<Line> {
        editor_surface::overlay(&self.editor, &self.theme, width)
    }

    /// The editor surface (TS `Editor.render` with a background): a
    /// blank bg row, content rows with the `> ` prompt and a reverse-video
    /// cursor, and a trailing bg row.
    pub(super) fn render_editor_surface(
        &mut self,
        width: usize,
        dock_row: usize,
    ) -> (Vec<Line>, Option<(usize, usize)>) {
        // The queue-browse header (while a parked message is selected): the dim
        // browse text on the editor background, from the shared box's header block.
        let header = self.queue_selected.as_ref().map(|selected| {
            let keys = {
                let kb = self.editor.keybindings();
                let display =
                    |id: &str| crate::keybindings::format_key_text(&kb.get_keys(id).join("/"));
                crate::queued::QueueBrowseKeys {
                    navigate_older: display("app.message.navigateOlder"),
                    navigate_newer: display("app.message.navigateNewer"),
                    move_earlier: display("app.message.moveEarlier"),
                    move_later: display("app.message.moveLater"),
                    follow_up: display("app.message.followUp"),
                }
            };
            let dim = crate::chrome::editor_background(&self.theme)
                .patch(self.theme.fg_style(ThemeColor::Dim));
            vec![Span::styled(
                crate::queued::browse_header_text(selected, &keys),
                dim,
            )]
        });
        let surface = editor_surface::render(
            &mut self.editor,
            &self.theme,
            width,
            self.terminal_rows,
            header,
            None,
        );
        // The content rows' click surface: one region over the visible content rows,
        // shifted by the header block's rows.
        self.click.record_editor(EditorClickSurface {
            dock_row,
            rows: surface.visible_rows,
            content_offset: surface.content_offset,
            prompt_width: surface.prompt_width,
            content_width: surface.content_width,
        });
        (surface.rows, surface.cursor)
    }

    /// The `/share` loader rows (TS `BorderedLoader`): border,
    /// spinner + message, cancel hint, border — replacing the editor while
    /// `gh gist create` runs.
    pub(super) fn render_share_loader(&self, loader: &ShareLoader, width: usize) -> Vec<Line> {
        let border = self.theme.fg_style(ThemeColor::Border);
        let muted = self.theme.fg_style(ThemeColor::Muted);
        let dim = self.theme.fg_style(ThemeColor::Dim);
        let spinner =
            crate::chat::LOADER_FRAMES[self.pulse_frame % crate::chat::LOADER_FRAMES.len()];
        let mut rows: Vec<Line> = Vec::with_capacity(7);
        rows.push(vec![Span::styled("─".repeat(width.max(1)), border)]);
        let mut row: Line = vec![Span::styled(" ".to_string(), Style::default())];
        // TS `BorderedLoader` wraps a `Loader` with the muted spinner and message color fns;
        // the gap between them is unstyled plain space (see `chat::render_loader`).
        row.push(Span::styled(spinner.to_string(), muted));
        row.push(Span::raw(" ".to_string()));
        row.push(Span::styled(loader.message.clone(), muted));
        rows.push(row);
        rows.push(vec![Span::raw(String::new())]);
        // TS `keyHint("tui.select.cancel", "cancel")`: every key of the
        // binding, first letter capitalized, then the description.
        let key_text = self.editor.keybindings().key_text("tui.select.cancel");
        let mut hint: Line = vec![Span::styled(" ".to_string(), Style::default())];
        hint.push(Span::styled(key_text, dim));
        hint.push(Span::styled(" cancel".to_string(), muted));
        rows.push(hint);
        rows.push(vec![Span::raw(String::new())]);
        rows.push(vec![Span::styled("─".repeat(width.max(1)), border)]);
        rows
    }

    /// The `/reload` box (TS `handleReloadCommand`): `DynamicBorder`, blank, the muted message,
    /// blank, `DynamicBorder` — the editor replacement while the reload runs.
    pub(super) fn render_reload_box(&self, message: &str, width: usize) -> Vec<Line> {
        let border = self.theme.fg_style(ThemeColor::Border);
        let muted = self.theme.fg_style(ThemeColor::Muted);
        let rule = "─".repeat(width.max(1));
        let rows: Vec<Line> = vec![
            vec![Span::styled(rule.clone(), border)],
            vec![Span::raw(String::new())],
            vec![
                Span::raw(" ".to_string()),
                Span::styled(message.to_string(), muted),
            ],
            vec![Span::raw(String::new())],
            vec![Span::styled(rule, border)],
        ];
        rows
    }
}
