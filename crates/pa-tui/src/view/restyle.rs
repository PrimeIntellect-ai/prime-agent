use super::AgentView;
use crate::Line;

#[cfg(test)]
thread_local! {
    pub(super) static RESTYLE_ROWS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static RESTYLE_REBUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[derive(Default)]
pub(crate) struct SelectionRestyle {
    start: usize,
    base: Vec<Line>,
    styled: Vec<Line>,
    spans: Vec<Option<(usize, usize)>>,
}

impl SelectionRestyle {
    fn valid(&self, base: &[Line], start: usize) -> bool {
        self.start == start && self.base.len() == base.len() && self.base == base
    }
}

impl AgentView {
    pub(crate) fn selection_styled_window(&mut self, base: Vec<Line>, start: usize) -> Vec<Line> {
        #[cfg(test)]
        {
            RESTYLE_ROWS.with(|count| count.set(0));
            RESTYLE_REBUILDS.with(|count| count.set(0));
        }
        if !self.has_selection() && !self.selection.is_dragging() {
            return base;
        }
        let spans: Vec<Option<(usize, usize)>> = (0..base.len())
            .map(|index| self.transcript_highlight_span(start + index))
            .collect();
        let reused = self.selection_restyle.valid(&base, start);
        #[cfg(test)]
        RESTYLE_REBUILDS.with(|count| count.set(usize::from(!reused)));
        let cached = std::mem::take(&mut self.selection_restyle);
        let mut styled = if reused {
            cached.styled
        } else {
            base.iter()
                .enumerate()
                .map(|(index, row)| match spans[index] {
                    Some((from, to)) => crate::selection::highlight_line(row, from, to),
                    None => row.clone(),
                })
                .collect::<Vec<_>>()
        };
        if reused {
            #[cfg(test)]
            RESTYLE_ROWS.with(|count| {
                count.set(
                    spans
                        .iter()
                        .zip(cached.spans.iter())
                        .filter(|(span, cached)| span != cached)
                        .count(),
                );
            });
            for (index, span) in spans.iter().enumerate() {
                if *span != cached.spans.get(index).copied().flatten() {
                    styled[index] = match *span {
                        Some((from, to)) => {
                            crate::selection::highlight_line(&base[index], from, to)
                        }
                        None => base[index].clone(),
                    };
                }
            }
        } else {
            #[cfg(test)]
            RESTYLE_ROWS.with(|count| count.set(base.len()));
        }
        self.selection_restyle = SelectionRestyle {
            start,
            base,
            styled,
            spans,
        };
        self.selection_restyle.styled.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::ChatEntry;
    use crate::Span;
    use ratatui::style::Modifier;

    fn view() -> AgentView {
        let mut view = AgentView::new(crate::theme::Theme::builtin(
            "prime",
            crate::theme::ColorMode::TrueColor,
        ));
        view.push_entry(ChatEntry::User {
            text: "row zero text".into(),
        });
        view.push_entry(ChatEntry::User {
            text: "row one text".into(),
        });
        view
    }

    fn base_rows(view: &mut AgentView) -> (Vec<Line>, usize) {
        view.visible_transcript_window(100, 30)
    }

    fn row_of(view: &mut AgentView, needle: &str) -> usize {
        let (base, _) = base_rows(view);
        (0..base.len())
            .find(|index| {
                base[*index]
                    .iter()
                    .any(|span| span.content.contains(needle))
            })
            .map(|index| index + 1)
            .expect("the needle renders in the window")
    }

    #[test]
    fn frames_without_a_selection_restyle_nothing() {
        let mut view = view();
        for index in 0..40 {
            view.push_entry(ChatEntry::User {
                text: format!("scroll body {index}"),
            });
        }
        view.render_frame(100, 30);
        view.scroll_by(-5);
        view.render_frame(100, 30);
        RESTYLE_ROWS.with(|rows| assert_eq!(rows.get(), 0));
        RESTYLE_REBUILDS.with(|rebuilds| assert_eq!(rebuilds.get(), 0));
        let (base, start) = base_rows(&mut view);
        let row = row_of(&mut view, "scroll body");
        view.begin_selection(row, 2);
        view.extend_active_selection(row + 2, 6);
        view.selection_styled_window(base, start);
        RESTYLE_REBUILDS.with(|rebuilds| assert_eq!(rebuilds.get(), 1));
    }

    #[test]
    fn a_drag_extension_restyles_only_the_changed_rows() {
        let mut view = view();
        view.render_frame(100, 30);
        let (base, start) = base_rows(&mut view);
        let row = row_of(&mut view, "row zero");
        view.begin_selection(row, 2);
        view.extend_active_selection(row + 3, 6);
        let styled = view.selection_styled_window(base.clone(), start);
        RESTYLE_ROWS.with(|rows| assert_eq!(rows.get(), base.len()));
        RESTYLE_REBUILDS.with(|rebuilds| assert_eq!(rebuilds.get(), 1));
        view.extend_active_selection(row + 4, 6);
        let base_len = base.len();
        let styled_rows = view.selection_styled_window(base, start);
        RESTYLE_ROWS.with(|rows| {
            assert_eq!(
                rows.get(),
                2,
                "the extension styles the two rows whose span changed"
            );
        });
        RESTYLE_REBUILDS.with(|rebuilds| assert_eq!(rebuilds.get(), 0));
        assert_eq!(styled_rows.len(), base_len);
        assert!(
            styled.iter().any(|row| row
                .iter()
                .any(|span: &Span| span.style.add_modifier.contains(Modifier::REVERSED))),
            "the dragged rows render reversed"
        );
    }

    #[test]
    fn content_changes_rebuild_the_styled_window() {
        let mut view = view();
        view.render_frame(100, 30);
        let (base, start) = base_rows(&mut view);
        let row = row_of(&mut view, "row zero");
        view.begin_selection(row, 2);
        view.selection_styled_window(base, start);
        view.push_entry(ChatEntry::User {
            text: "row two".into(),
        });
        let (base, start) = base_rows(&mut view);
        view.selection_styled_window(base, start);
        RESTYLE_REBUILDS.with(|rebuilds| assert_eq!(rebuilds.get(), 1));
    }
}
