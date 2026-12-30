//! The frame compose: the fullscreen frame (top bar, padded transcript
//! window, dock at the bottom), the inline exit layout, the hardware-
//! cursor query, and the compose free helpers.

use super::click::{
    self, PickerClickSurface, PickerKind, CHOICE_PICKER_CHROME_ROWS, MODEL_PICKER_CHROME_ROWS,
};
use super::FULLSCREEN_MIN_TRANSCRIPT_ROWS;
use super::{AgentView, Overlay};
use crate::chrome::{render_prompt_context, render_top_bar};
use crate::width::str_width;
use crate::{Line, Span};
use ratatui::style::{Modifier, Style};

impl AgentView {
    /// Compose the fullscreen frame: top bar, transcript window, dock —
    /// exactly `height` rows.
    pub fn render_frame(&mut self, width: usize, height: usize) -> Vec<Line> {
        if self.terminal_rows != height as u16 {
            self.set_terminal_rows(height as u16);
        }
        // Full-screen page overlays (onboarding, library, factory run) return early from
        // `render_frame_inner` without composing a chat window; clear the placement list so
        // their frames never carry stale pixels from a previous chat frame.
        self.frame_image_placements = Vec::new();
        // Real pixel Markdown images paint through the renderer's post-draw pass when a
        // Kitty/iTerm2 protocol is active; the fullscreen fallback guard stays in place for
        // the no-protocol path so the frame rows match the text-only paint 1:1. Headless and
        // scrollback-flush callers set `image_protocol = None` and never enter pixel mode.
        //
        // `render_frame_inner` records `self.frame_image_placements` itself: it collects the
        // placements BEFORE the toast overlay rewrites covered rows (see the comment there).
        let frame = if matches!(
            self.image_protocol,
            crate::terminal_image::ImageProtocol::None
        ) {
            crate::image_component::with_fullscreen_image_fallback(|| {
                self.render_frame_inner(width, height)
            })
        } else {
            self.render_frame_inner(width, height)
        };
        // The composed frame is the click surface (TS `hyperlinkAt` reads the last painted
        // frame's OSC 8 sequences): one scan serves every pane.
        self.frame_links = crate::hyperlinks::frame_link_ranges(&frame);
        frame
    }

    /// The viewport rows the chat window occupies within the frame
    /// (top bar above, dock below). Rows outside this range cannot
    /// host a pixel image placement without clipping.
    fn window_range(&self) -> std::ops::Range<usize> {
        let start = crate::selection::HEADER_ROWS;
        start..start + self.window_rows
    }

    fn render_frame_inner(&mut self, width: usize, height: usize) -> Vec<Line> {
        // The click surface records this frame's geometry as the compose
        // computes it.
        self.click.clear();
        // An open overlay replaces the editor part of the dock (TS `showConfigurationMenu` /
        // `showSelector`); the prompt context stays above it. The onboarding splash covers the
        // whole pane instead (TS `showOverlay` 100%).
        let mut dock = render_prompt_context(&self.detail_label(), &self.theme, width);
        // The info panel's CURRENT row budget (a resize re-budgets every frame).
        let info_viewport_rows = crate::session_ui::picker_viewport_rows(self.terminal_rows());
        let pane_row = dock.len();
        let kb = self.editor.keybindings();
        let overlay_dock: Option<Vec<Line>> = match self.overlay.as_mut() {
            None => None,
            Some(Overlay::Onboarding(screen)) => {
                // Its rows select, so the frame-selection regions span the whole frame.
                let mut frame = screen.render(&self.theme, width, height, kb);
                self.frame_rows = frame.len();
                self.apply_frame_selection(&mut frame, 0, width);
                return frame;
            }
            // The machines and run pages claim the main area under the top bar (the agents-view
            // precedent: full-height layout, no empty transcript band above the page).
            Some(Overlay::Library(page)) => {
                page.set_viewport_rows(height.saturating_sub(1));
                let rows = page.render(&self.theme, width, kb);
                return self.full_height_page(rows, width, height);
            }
            Some(Overlay::Factory { run, .. }) => {
                run.set_viewport_rows(height.saturating_sub(1));
                let rows = run.render(&self.theme, width, kb);
                return self.full_height_page(rows, width, height);
            }
            Some(Overlay::ModelPicker(picker)) => {
                dock.extend(picker.render(&self.theme, width, kb));
                // The pane's item rows are clickable: the recorded span
                // covers the filtered window the render drew.
                self.click.record_picker(PickerClickSurface {
                    dock_row: pane_row,
                    chrome_rows: MODEL_PICKER_CHROME_ROWS,
                    items: picker.filtered_window(),
                    kind: PickerKind::Model,
                });
                Some(dock)
            }
            Some(Overlay::ChoicePicker(picker)) => {
                dock.extend(picker.render(&self.theme, width, kb));
                self.click.record_picker(PickerClickSurface {
                    dock_row: pane_row,
                    chrome_rows: CHOICE_PICKER_CHROME_ROWS,
                    items: picker.visible_window(),
                    kind: PickerKind::Choice,
                });
                Some(dock)
            }
            Some(Overlay::Mcp(mcp_view)) => {
                dock.extend(mcp_view.render(&self.theme, width, kb));
                Some(dock)
            }
            Some(Overlay::Heartbeats(picker)) => {
                dock.extend(picker.render(&self.theme, width, kb));
                Some(dock)
            }
            Some(Overlay::Goal(panel)) => {
                dock.extend(crate::goal_surface::render_goal_panel(
                    panel,
                    &self.theme,
                    width,
                    kb,
                ));
                Some(dock)
            }
            Some(Overlay::Bash(view)) => {
                dock.extend(view.render(&self.theme, width, kb));
                Some(dock)
            }
            Some(Overlay::Info(panel)) => {
                dock.extend(panel.render(
                    &self.theme,
                    width,
                    kb,
                    &self.code_block_indent,
                    info_viewport_rows,
                ));
                Some(dock)
            }
            Some(Overlay::Tree(selector)) => {
                dock.extend(selector.render(&self.theme, width, kb));
                Some(dock)
            }
            Some(Overlay::Fork(selector)) => {
                dock.extend(selector.render(&self.theme, width, kb));
                Some(dock)
            }
            Some(Overlay::ShareLoader(loader)) => {
                let loader = loader.clone();
                dock.extend(self.render_share_loader(&loader, width));
                Some(dock)
            }
            Some(Overlay::Confirm { panel, .. }) => {
                dock.extend(panel.render(&self.theme, width, kb));
                Some(dock)
            }
            Some(Overlay::ProviderAuth(selector)) => {
                dock.extend(selector.render(&self.theme, width, kb));
                Some(dock)
            }
            Some(Overlay::AuthPanel(panel)) => {
                dock.extend(panel.render(&self.theme, width, kb));
                Some(dock)
            }
            Some(Overlay::Reload(message)) => {
                let message = message.clone();
                dock.extend(self.render_reload_box(&message, width));
                Some(dock)
            }
            Some(Overlay::Settings(menu)) => {
                dock.extend(menu.render(&self.theme, width, kb));
                Some(dock)
            }
        };
        // The top bar always renders: the surface is fullscreen-only
        // (operator ruling 2026-09-28 — the bar has no gate left).
        let top = render_top_bar(&self.chrome, &self.theme, width);
        let top_rows = 1;
        let dock = match overlay_dock {
            // The replacement surfaces swap only the editor part; the `/speed` footer stays
            // the dock's last row (TS `footerSlot`).
            Some(mut dock) => {
                if let Some(speed) = &self.chrome.speed_text {
                    dock.push(crate::chrome::render_speed_footer(
                        speed,
                        &self.theme,
                        width,
                    ));
                }
                dock
            }
            None => self.render_dock(width),
        };
        let dock_height = dock
            .len()
            .min(height.saturating_sub(FULLSCREEN_MIN_TRANSCRIPT_ROWS));
        let cropped = dock.len().saturating_sub(dock_height);
        // The hardware cursor rides the dock's rows: a front crop removes
        // the first `cropped` rows, so subtract — or the reported cursor
        // lands below the editor.
        self.dock_cursor = self
            .dock_cursor
            .map(|(row, col)| (row.saturating_sub(cropped), col));
        let dock: Vec<Line> = if dock.len() > dock_height {
            dock[dock.len() - dock_height..].to_vec()
        } else {
            dock
        };
        let window_height = height
            .saturating_sub(top_rows + dock.len())
            .max(FULLSCREEN_MIN_TRANSCRIPT_ROWS.min(height.saturating_sub(top_rows + dock.len())));
        let (window_rows, start) = self.visible_transcript_window(width, window_height);
        self.window_rows = window_height;
        // The selection restyle diff: only the rows the selection change
        // touched re-style.
        let window_rows = self.selection_styled_window(window_rows, start);
        let mut frame: Vec<Line> = Vec::with_capacity(height);
        frame.push(pad_row(top, width));
        for line in window_rows {
            frame.push(pad_row(line, width));
        }
        while frame.len() < height.saturating_sub(dock.len()) {
            frame.push(vec![Span::raw(" ".repeat(width))]);
        }
        // The click surface's frame scalars: a click's dock row indexes
        // the un-cropped dock.
        self.click.note_frame(top_rows, frame.len(), cropped);
        for line in dock {
            frame.push(pad_row(line, width));
        }
        // The hover affordance (operator directive 2026-09-26): the hovered card row brightens,
        // revalidated against THIS frame's click surface.
        if let Some((row, col)) = self.hover_pos {
            match self.click_target_at(row, col) {
                Some(
                    click::ClickAction::ToggleCardExpansion(_)
                    | click::ClickAction::ToggleEditDiffs(_),
                ) => {
                    if let Some(line) = frame.get_mut(row) {
                        apply_hover_affordance(line, &self.theme);
                    }
                }
                // The dock's hover affordance (operator directive 2026-09-29): the hovered
                // segment or tray hint carries the ONE light band; the focused group's
                // selection band stays.
                Some(click::ClickAction::OpenDockGroup(_) | click::ClickAction::OpenAgentsView) => {
                    if let Some(region) = self.dock_region_at(row, col) {
                        if let Some(line) = frame.get_mut(row) {
                            self.theme.paint_hover_band(line, region.cols.clone());
                        }
                    }
                }
                _ => self.hover_pos = None,
            }
        }
        // A paused viewport carries the follow hint over the last window row — only when
        // following would actually scroll (operator directive 2026-09-26).
        if !self.following && !self.window_shows_tail {
            if let Some(row) = frame.get_mut(window_height) {
                let key = self
                    .editor
                    .keybindings()
                    .first_key("tui.viewport.follow")
                    .unwrap_or_else(|| "ctrl+shift+down".to_string());
                let label = format!(" {key} to follow ");
                *row = composite_follow_hint(row, &label, width);
                // The hint's row never reads as the content beneath it.
                self.click.mask_rows(window_height, window_height + 1);
            }
        }
        self.frame_rows = frame.len();
        self.apply_frame_selection(
            &mut frame,
            crate::selection::HEADER_ROWS + self.window_rows,
            width,
        );
        // The action toasts overlay the transcript window's top rows. The overlay sits out an
        // in-progress selection drag: releasing over covered text could copy content that was
        // not visible.
        let now = std::time::Instant::now();
        let toasts: Vec<String> = if self.selection.is_dragging() {
            Vec::new()
        } else {
            self.toasts.active(now)
        };
        // Pixel image placements land here — BEFORE the toast overlay rewrites spans in the
        // covered rows. Toast compositing merges the margin and image marker into one span
        // (`slice_columns_keeping_escapes` preserves the APC marker but merges it into the
        // leading-margin span), after which `line_placement_at` can no longer recognize the
        // marker's prefix. Any open overlay suppresses placements so images never float on
        // top of /settings, /agents, or pickers.
        self.frame_image_placements = if self.overlay.is_some() {
            Vec::new()
        } else {
            let mut range = self.window_range();
            // The paused-viewport follow hint composites onto the last chat row: exclude
            // that row from the placement range so the image never paints over the hint.
            if !self.following && !self.window_shows_tail {
                range.end = range.end.saturating_sub(1);
            }
            let mut placements = collect_frame_image_placements(&frame, &range);
            if !toasts.is_empty() {
                let toast_end = top_rows + toasts.len().min(window_height);
                drop_placements_overlapping_toasts(&mut placements, top_rows..toast_end);
            }
            placements
        };
        if !toasts.is_empty() {
            // The action ack renders as the brand-purple pill (the
            // operator directive): the theme's Accent token flipped onto
            // the pill's background by REVERSED.
            let style = self
                .theme
                .fg_style(crate::theme::ThemeColor::Accent)
                .add_modifier(Modifier::REVERSED);
            crate::toast::overlay_toasts(
                &mut frame,
                top_rows,
                top_rows + window_height,
                &toasts,
                width,
                style,
            );
            // A click on the transient pill must not fire the hidden
            // row's target.
            let covered = toasts.len().min(window_height);
            self.click.mask_rows(top_rows, top_rows + covered);
        }
        frame
    }

    /// A full-height page's frame: the top bar, then the page's rows, padded to `height`.
    fn full_height_page(&mut self, rows: Vec<Line>, width: usize, height: usize) -> Vec<Line> {
        let mut frame = Vec::with_capacity(height);
        frame.push(pad_row(
            render_top_bar(&self.chrome, &self.theme, width),
            width,
        ));
        frame.extend(
            rows.into_iter()
                .take(height.saturating_sub(1))
                .map(|line| pad_row(line, width)),
        );
        while frame.len() < height {
            frame.push(vec![Span::raw(" ".repeat(width))]);
        }
        self.frame_rows = frame.len();
        self.apply_frame_selection(&mut frame, 1, width);
        frame
    }

    /// Hardware cursor position within the last composed frame, when the
    /// editor surface drew the cursor.
    pub fn frame_cursor(&self) -> Option<(usize, usize)> {
        // Every overlay but the `/mcp` view hides the editor's cursor.
        if self
            .overlay
            .as_ref()
            .is_some_and(|overlay| !matches!(overlay, Overlay::Mcp(_)))
        {
            return None;
        }
        self.dock_cursor
            .map(|(row, col)| (row + 1 + self.window_rows, col))
    }

    /// The inline layout the exit flush paints onto the main screen: the full transcript plus
    /// the dock, without the fullscreen window. These rows persist in the terminal's native
    /// scrollback.
    pub fn render_inline_frame(&mut self, width: usize) -> Vec<Line> {
        let mut rows = self.render_transcript(width);
        rows.extend(self.render_dock(width));
        // The inline layout has no fullscreen window on screen: a click
        // must never resolve against a dock the terminal does not show.
        self.click.clear();
        rows
    }
}

/// The hover affordance's row restyle (operator directive 2026-09-26): Muted spans brighten to
/// the theme's foreground, Dim to Muted.
fn apply_hover_affordance(row: &mut Line, theme: &crate::theme::Theme) {
    let muted = theme.fg_style(crate::theme::ThemeColor::Muted).fg;
    let dim = theme.fg_style(crate::theme::ThemeColor::Dim).fg;
    let text = theme.fg_style(crate::theme::ThemeColor::Text);
    let bright = theme.fg_style(crate::theme::ThemeColor::Muted);
    for span in row.iter_mut() {
        if span.style.fg == muted {
            span.style = span.style.patch(text);
        } else if span.style.fg == dim {
            span.style = span.style.patch(bright);
        }
    }
}

pub(super) fn indicator_row(indicator: &str, bg: Style, border: Style, width: usize) -> Line {
    // The indicator text paints on the editor surface's background too (operator directive
    // 2026-09-26): the `↑/↓ N more` rows read as part of the prompt bar.
    let mut row: Line = vec![Span::styled(indicator.to_string(), border.patch(bg))];
    let used = str_width(indicator);
    row.push(Span::styled(" ".repeat(width.saturating_sub(used)), bg));
    row
}

/// Pad a rendered row to the full width (default background).
pub(super) fn pad_row(line: Line, width: usize) -> Line {
    let used: usize = line.iter().map(|s| str_width(&s.content)).sum();
    let mut out = line;
    if used < width {
        out.push(Span::raw(" ".repeat(width - used)));
    }
    out
}

/// Composite the follow hint over one frame row (TS `renderFullscreen`: reversed, centered).
/// Leading OSC-133 zone markers stay at the row head so the marker plan keeps flagging.
pub(super) fn composite_follow_hint(row: &Line, label: &str, width: usize) -> Line {
    let label_width = str_width(label);
    let (markers, rest) = crate::osc133::split_leading_markers(row);
    let col = width.saturating_sub(label_width) / 2;
    let mut out: Line = markers;
    out.extend(crate::width::slice_line_by_column_strict(
        &rest, 0, col, true,
    ));
    out.push(Span::styled(
        label.to_string(),
        Style::default().add_modifier(Modifier::REVERSED),
    ));
    out.extend(crate::width::slice_line_by_column_strict(
        &rest,
        col.saturating_add(label_width),
        width,
        true,
    ));
    out
}

/// Drop placements whose rows overlap `toast_rows`: the toast pill
/// sits on top of the transcript, and any image pixels painted onto
/// the same rows would hide the toast content the user just saw.
fn drop_placements_overlapping_toasts(
    placements: &mut Vec<crate::terminal_image::ScreenImagePlacement>,
    toast_rows: std::ops::Range<usize>,
) {
    if toast_rows.is_empty() {
        return;
    }
    placements.retain(|placement| {
        let start = placement.screen_y as usize;
        let end = start + placement.rows as usize;
        end <= toast_rows.start || start >= toast_rows.end
    });
}

/// Scan `frame` for pixel image placement markers and resolve each
/// one to its screen coordinates, keeping only placements whose
/// ENTIRE vertical span (minus the dim caption) sits inside the chat
/// viewport. The caption's row can fall outside the window (the
/// caller clips frame rows to the window in the paint pass).
fn collect_frame_image_placements(
    frame: &[crate::Line],
    chat_window: &std::ops::Range<usize>,
) -> Vec<crate::terminal_image::ScreenImagePlacement> {
    let mut out = Vec::new();
    for (row_idx, line) in frame.iter().enumerate() {
        let Some((span_idx, placement)) = crate::terminal_image::line_placement_at(line) else {
            continue;
        };
        let rows = placement.rows as usize;
        // The marker sits on the first image row; `row_idx + rows` is
        // one past the last pixel row (the caption lives one row below).
        if row_idx < chat_window.start || row_idx + rows > chat_window.end {
            continue;
        }
        // Assistant Markdown rows carry a one-column left margin before
        // the image's blank cells (see `render_markdown_block`). The paint
        // uses the visible width of spans before the marker as the
        // image's column, so the image aligns with its reserved cells
        // instead of overwriting the margin at column 0.
        let screen_x: usize = line[..span_idx]
            .iter()
            .map(|span| str_width(&span.content))
            .sum();
        out.push(crate::terminal_image::ScreenImagePlacement {
            path: placement.path,
            identity: placement.identity,
            mime_type: placement.mime_type,
            cols: placement.cols,
            rows: placement.rows,
            screen_y: u16::try_from(row_idx).unwrap_or(u16::MAX),
            screen_x: u16::try_from(screen_x).unwrap_or(u16::MAX),
        });
    }
    out
}

#[cfg(test)]
mod image_placement_tests {
    use super::*;
    use crate::terminal_image::{encode_placement_marker, ImageIdentity, PendingImagePlacement};

    fn make_image_frame(total_rows: u16, start_row: usize, frame_len: usize) -> Vec<Line> {
        let mut frame: Vec<Line> = (0..frame_len).map(|_| vec![Span::raw("text")]).collect();
        if start_row < frame_len {
            let p = PendingImagePlacement {
                path: std::path::PathBuf::from("/tmp/plot.png"),
                identity: ImageIdentity {
                    len: 100,
                    mtime_secs: 1,
                    mtime_nanos: 0,
                },
                mime_type: "image/png",
                cols: 40,
                rows: total_rows,
            };
            frame[start_row] = vec![Span::raw(encode_placement_marker(&p)), Span::raw(" ")];
        }
        frame
    }

    #[test]
    fn collect_keeps_only_placements_fully_inside_the_chat_window() {
        let frame = make_image_frame(10, 2, 20);
        // Top scrolled out (window starts at 5) -> skipped.
        assert!(collect_frame_image_placements(&frame, &(5..15)).is_empty());
        // Bottom clipped (window ends at 8) -> skipped.
        assert!(collect_frame_image_placements(&frame, &(1..8)).is_empty());
        // Fully inside 1..15 -> emitted at screen_y 2.
        let full = collect_frame_image_placements(&frame, &(1..15));
        assert_eq!(full.len(), 1);
        assert_eq!(full[0].screen_y, 2);
        assert_eq!(full[0].rows, 10);
    }

    #[test]
    fn toast_overlap_filter_drops_covered_placements_only() {
        let frame = make_image_frame(5, 3, 20);
        let base = collect_frame_image_placements(&frame, &(1..15));
        assert_eq!(base.len(), 1, "sanity: one placement at row 3, 5 rows");

        // Toast rows 1..3 end before the image at row 3: image stays.
        let mut keep = base.clone();
        drop_placements_overlapping_toasts(&mut keep, 1..3);
        assert_eq!(keep.len(), 1);

        // Toast covers the image's first row -> image is dropped.
        let mut drop_top = base.clone();
        drop_placements_overlapping_toasts(&mut drop_top, 1..4);
        assert!(drop_top.is_empty());

        // Toast covers the image's last row -> image is dropped.
        let mut drop_mid = base.clone();
        drop_placements_overlapping_toasts(&mut drop_mid, 7..9);
        assert!(drop_mid.is_empty());

        // Toast starts at image end (exclusive) -> image stays.
        let mut just_after = base.clone();
        drop_placements_overlapping_toasts(&mut just_after, 8..10);
        assert_eq!(just_after.len(), 1);

        // An empty toast range leaves placements untouched.
        let mut noop = base;
        drop_placements_overlapping_toasts(&mut noop, 5..5);
        assert_eq!(noop.len(), 1);
    }
}
