//! One machine's drill-in on the factory page: its block diagram (every
//! state a labelled box, every transition a labelled edge), with one node
//! selected, and the selected node's files (the prompt Markdown, the
//! shared context, the rubric, or the python module) one Enter away. The
//! block diagram is the machine's one rendering, so the reply's own
//! mermaid is not drawn again. A mermaid fence in a node's Markdown renders
//! as a diagram (the same block-diagram renderer), never as source text.

use std::cell::Cell;

use serde_json::Value;

use super::super::blocks::{block_diagram, LayerNav};
use super::super::node::NodeFiles;
use super::super::{parse_run, FactoryRunSnapshot, ScrollEdge};
use crate::keybindings::{format_key_text, KeybindingsManager};
use crate::theme::{Theme, ThemeColor};
use crate::width::truncate_line;
use crate::{Line, Span};

/// The detail frame's pinned rows: the blank and the hint (the error row
/// rides the same tail when one is set).
const PINNED_ROWS: usize = 2;

/// One drilled-in machine: the graph payload in the run page's snapshot
/// shape, the description, the declared params, and each state's files.
#[derive(Debug, Clone, PartialEq)]
pub struct LibraryDetail {
    pub name: String,
    pub description: String,
    pub snapshot: FactoryRunSnapshot,
    pub params: Vec<String>,
    pub files: NodeFiles,
}

impl LibraryDetail {
    /// Fold one `library` graph reply; a reply that cannot parse answers
    /// `None` (the page reports the lane error instead of a half diagram).
    pub(super) fn parse(data: &Value) -> Option<Self> {
        let snapshot = parse_run(data)?;
        let name = snapshot.spec_id.clone();
        if name.is_empty() {
            return None;
        }
        let scrub = |text: &str| crate::menu_panel::scrub_controls(text);
        let text = |key: &str| {
            data.get(key)
                .and_then(Value::as_str)
                .map(scrub)
                .unwrap_or_default()
        };
        let list = |key: &str| {
            data.get(key)
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
        };
        Some(Self {
            name,
            description: text("description"),
            snapshot,
            params: list("params").iter().filter_map(param_label).collect(),
            files: NodeFiles::parse(data),
        })
    }
}

/// `task: text (required)`, `max_loc: int = 400`.
fn param_label(param: &Value) -> Option<String> {
    let scrub = |text: &str| crate::menu_panel::scrub_controls(text);
    let name = scrub(param.get("name")?.as_str()?);
    let ty = scrub(param.get("type")?.as_str()?);
    Some(match param.get("default") {
        Some(default) => format!("{name}: {ty} = {}", scrub(&default.to_string())),
        None => format!("{name}: {ty} (required)"),
    })
}

/// What a key did to the drill-in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DetailKey {
    Handled,
    /// Esc on the diagram: leave the drill-in.
    Leave,
}

/// The drill-in's state: the machine, the selected node, whether its
/// files are open, and each mode's scroll.
#[derive(Debug)]
pub(super) struct DetailView {
    pub(super) detail: LibraryDetail,
    node: usize,
    files_open: bool,
    diagram_scroll: usize,
    files_scroll: usize,
    /// The width the last frame drew at: the key loop measures the files
    /// document at it, so the scroll clamps to the rows render shows.
    last_width: Cell<usize>,
}

impl DetailView {
    pub(super) fn new(detail: LibraryDetail) -> Self {
        Self {
            detail,
            node: 0,
            files_open: false,
            diagram_scroll: 0,
            files_scroll: 0,
            last_width: Cell::new(0),
        }
    }

    fn node_id(&self) -> Option<&str> {
        self.detail
            .snapshot
            .states
            .get(self.node)
            .map(|state| state.id.as_str())
    }

    /// The diagram document, each state's first row in it, and the
    /// diagram's walkable layout.
    fn diagram_document(&self, theme: &Theme, width: usize) -> (Vec<Line>, Vec<usize>, LayerNav) {
        let detail = &self.detail;
        let mut document: Vec<Line> = Vec::new();
        let mut header: Line = vec![Span::raw("  ")];
        header.push(theme.fg_span(ThemeColor::ToolTitle, "machine: "));
        header.push(theme.fg_span(ThemeColor::Text, detail.name.clone()));
        if !detail.description.is_empty() {
            header.push(theme.fg_span(ThemeColor::Muted, format!(" — {}", detail.description)));
        }
        document.push(truncate_line(&header, width, ""));
        if !detail.params.is_empty() {
            let mut params: Line = vec![Span::raw("  ")];
            params.push(theme.fg_span(ThemeColor::ToolTitle, "params: "));
            params.push(theme.fg_span(ThemeColor::Muted, detail.params.join(", ")));
            document.push(truncate_line(&params, width, ""));
        }
        document.push(vec![Span::raw("")]);
        let diagram = block_diagram(
            theme,
            &detail.snapshot.states,
            &detail.snapshot.transitions,
            Some(self.node),
            None,
        );
        let offset = document.len();
        let node_rows = diagram.node_rows.iter().map(|row| row + offset).collect();
        document.extend(
            diagram
                .lines
                .into_iter()
                .map(|line| truncate_line(&line, width, "")),
        );
        (document, node_rows, diagram.nav)
    }

    /// The selected node's files: Markdown rendered, everything else as
    /// code.
    fn files_document(&self, theme: &Theme, width: usize) -> Vec<Line> {
        let node = self.node_id().unwrap_or_default();
        self.detail
            .files
            .document(theme, width, node, &self.detail.name)
    }

    fn visible_rows(viewport_rows: usize, error: bool, total: usize) -> usize {
        viewport_rows
            .saturating_sub(PINNED_ROWS + usize::from(error))
            .max(1)
            .min(total.max(1))
    }

    fn scroll_active(
        &mut self,
        total: usize,
        delta: isize,
        edge: Option<ScrollEdge>,
        viewport_rows: usize,
        error: bool,
    ) {
        let visible = Self::visible_rows(viewport_rows, error, total);
        let max_scroll = total.saturating_sub(visible);
        let current = if self.files_open {
            &mut self.files_scroll
        } else {
            &mut self.diagram_scroll
        };
        let start = (*current).min(max_scroll);
        *current = match edge {
            Some(ScrollEdge::Top) => 0,
            Some(ScrollEdge::Bottom) => max_scroll,
            None => (start as isize + delta).clamp(0, max_scroll as isize) as usize,
        };
    }

    pub(super) fn scroll_by(&mut self, delta: isize, viewport_rows: usize, error: bool) {
        let theme = Theme::builtin("prime", crate::theme::ColorMode::TrueColor);
        let total = if self.files_open {
            self.files_document(&theme, self.last_width.get()).len()
        } else {
            self.diagram_document(&theme, self.last_width.get()).0.len()
        };
        self.scroll_active(total, delta, None, viewport_rows, error);
    }

    /// One key on the drill-in: ↑/↓ walk the nodes (or scroll the open
    /// files), PgUp/PgDn page, Enter/→ open the node's files (the leaf:
    /// nothing opens from them), ←/Esc close the files, then leave.
    pub(super) fn handle_key(
        &mut self,
        key: &str,
        kb: &KeybindingsManager,
        viewport_rows: usize,
        error: bool,
    ) -> DetailKey {
        let theme = Theme::builtin("prime", crate::theme::ColorMode::TrueColor);
        let up = kb.matches(key, "tui.select.up");
        let down = kb.matches(key, "tui.select.down");
        let page_up = kb.matches(key, "tui.select.pageUp");
        let page_down = kb.matches(key, "tui.select.pageDown");
        let to_top = kb.matches(key, "tui.select.top");
        let to_bottom = kb.matches(key, "tui.select.bottom");
        // The configured moves and confirm keep a rebound arrow before the
        // open and back steps.
        let moves = up || down || page_up || page_down || to_top || to_bottom;
        let confirm = kb.matches(key, "tui.select.confirm");
        let opens = !self.files_open && (confirm || (!moves && kb.matches(key, "app.modal.open")));
        if key == "ctrl+c"
            || kb.matches(key, "tui.select.cancel")
            || (!moves && !confirm && !opens && kb.matches(key, "app.modal.back"))
        {
            if self.files_open {
                self.files_open = false;
                return DetailKey::Handled;
            }
            return DetailKey::Leave;
        }
        if self.files_open {
            let total = self.files_document(&theme, self.last_width.get()).len();
            let visible = Self::visible_rows(viewport_rows, error, total);
            if to_top || to_bottom {
                let edge = if to_bottom {
                    ScrollEdge::Bottom
                } else {
                    ScrollEdge::Top
                };
                self.scroll_active(total, 0, Some(edge), viewport_rows, error);
                return DetailKey::Handled;
            }
            let step = if page_up || page_down { visible } else { 1 } as isize;
            let delta = if up || page_up {
                -step
            } else if down || page_down {
                step
            } else {
                0
            };
            self.scroll_active(total, delta, None, viewport_rows, error);
            return DetailKey::Handled;
        }
        if opens {
            self.files_open = true;
            self.files_scroll = 0;
            return DetailKey::Handled;
        }
        let (document, node_rows, nav) = self.diagram_document(&theme, usize::MAX);
        let total = document.len();
        let visible = Self::visible_rows(viewport_rows, error, total);
        let max_scroll = total.saturating_sub(visible);
        if to_top || to_bottom {
            let edge = if to_bottom {
                ScrollEdge::Bottom
            } else {
                ScrollEdge::Top
            };
            self.scroll_active(total, 0, Some(edge), viewport_rows, error);
            return DetailKey::Handled;
        }
        if page_up || page_down {
            let delta = if page_up {
                -(visible as isize)
            } else {
                visible as isize
            };
            self.scroll_active(total, delta, None, viewport_rows, error);
            return DetailKey::Handled;
        }
        // ↑/↓ step one layer; Tab/Shift+Tab cycle the layer's parallel
        // states.
        let next = if up || down {
            nav.step(self.node, down)
        } else if key == "tab" || key == "shift+tab" {
            nav.cycle(self.node, key == "tab")
        } else {
            None
        };
        if let Some(next) = next {
            self.node = next;
            // Keep the whole selected box in the window.
            let top = node_rows[self.node];
            let bottom = top + 4;
            if top < self.diagram_scroll {
                self.diagram_scroll = top.saturating_sub(2);
            } else if bottom > self.diagram_scroll + visible {
                self.diagram_scroll = (bottom + 2).saturating_sub(visible).min(max_scroll);
            }
        }
        DetailKey::Handled
    }

    pub(super) fn render(
        &self,
        theme: &Theme,
        width: usize,
        kb: &KeybindingsManager,
        viewport_rows: usize,
        error: Option<&str>,
    ) -> Vec<Line> {
        self.last_width.set(width);
        let (document, scroll, parallel) = if self.files_open {
            (self.files_document(theme, width), self.files_scroll, false)
        } else {
            let (document, _, nav) = self.diagram_document(theme, width);
            (document, self.diagram_scroll, nav.has_parallel())
        };
        let total = document.len();
        let visible = Self::visible_rows(viewport_rows, error.is_some(), total);
        let scroll = scroll.min(total.saturating_sub(visible));
        let mut rows: Vec<Line> = document.into_iter().skip(scroll).take(visible).collect();
        while rows.len() < viewport_rows.saturating_sub(PINNED_ROWS + usize::from(error.is_some()))
        {
            rows.push(vec![]);
        }
        if let Some(error) = error {
            rows.push(vec![
                Span::raw("  "),
                theme.fg_span(ThemeColor::Error, format!("Error: {error}")),
            ]);
        }
        rows.push(vec![Span::raw("")]);
        rows.push(vec![
            Span::raw("  "),
            theme.fg_span(ThemeColor::Dim, self.hint(kb, parallel)),
        ]);
        rows.into_iter()
            .map(|row| truncate_line(&row, width, ""))
            .collect()
    }

    fn hint(&self, kb: &KeybindingsManager, parallel: bool) -> String {
        let key = |binding: &str, fallback: &str| {
            kb.first_key(binding)
                .map_or_else(|| fallback.to_string(), |key| format_key_text(&key))
        };
        let arrows = format!(
            "{}/{}",
            key("tui.select.up", "\u{2191}"),
            key("tui.select.down", "\u{2193}")
        );
        let pages = format!(
            "{}/{}",
            key("tui.select.pageUp", "PgUp"),
            key("tui.select.pageDown", "PgDn")
        );
        let edges = format!(
            "{}/{}",
            key("tui.select.top", "Home"),
            key("tui.select.bottom", "End")
        );
        let (open, back) = super::super::drill_keys(kb);
        if self.files_open {
            format!("{arrows} scroll · {pages}/{edges} page/end · {back} back to the diagram")
        } else {
            let branch = if parallel {
                " · Tab/Shift+Tab branch"
            } else {
                ""
            };
            format!("{arrows} node{branch} · {pages}/{edges} scroll · {open} files · {back} back")
        }
    }
}
