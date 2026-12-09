use super::{Editor, Segment};
use crate::width::str_width;

fn char_span(line: &str, from: usize, to: usize) -> String {
    line.chars()
        .skip(from)
        .take(to.saturating_sub(from))
        .collect()
}

impl Editor {
    pub fn place_cursor_from_click(
        &mut self,
        content_width: usize,
        click_row: usize,
        click_col: usize,
    ) {
        let layout = self.layout_text(content_width.max(1));
        let Some(line) = layout.get(self.scroll_offset + click_row) else {
            return;
        };
        let Some(source_line) = self.lines.get(line.source_line) else {
            return;
        };
        let segments = self.segment(source_line);
        let from = line.source_start;
        let to = from + line.text.chars().count();
        let mut chunk_col = 0usize;
        let mut placed = to;
        for segment in &segments {
            let seg_end = segment.index + segment.segment.chars().count();
            if seg_end <= from {
                continue;
            }
            if segment.index >= to {
                break;
            }
            let slice_start = segment.index.max(from);
            let in_chunk = str_width(&char_span(source_line, slice_start, seg_end.min(to)));
            if chunk_col + in_chunk > click_col {
                let within = str_width(&char_span(source_line, segment.index, slice_start))
                    + (click_col - chunk_col);
                placed = if 2 * within >= str_width(&segment.segment) {
                    seg_end
                } else {
                    segment.index
                };
                break;
            }
            chunk_col += in_chunk;
        }
        placed = snap_cursor_offset(&segments, placed);
        self.selection_anchor = None;
        self.last_action = None;
        self.cursor_line = line.source_line;
        self.set_cursor_col(placed);
    }
}

fn snap_cursor_offset(segments: &[Segment], offset: usize) -> usize {
    for segment in segments {
        let seg_end = segment.index + segment.segment.chars().count();
        if segment.index >= offset {
            break;
        }
        if offset < seg_end {
            return if 2 * (offset - segment.index) >= segment.segment.chars().count() {
                seg_end
            } else {
                segment.index
            };
        }
    }
    offset
}

#[cfg(test)]
mod tests {
    use super::*;

    fn editor(text: &str) -> Editor {
        let mut editor = Editor::new();
        editor.set_text(text);
        editor
    }

    #[test]
    fn a_click_places_the_caret_at_the_clicked_column() {
        let mut editor = editor("hello world");
        editor.place_cursor_from_click(40, 0, 5);
        assert_eq!(editor.get_cursor(), (0, 5));
    }

    #[test]
    fn a_click_past_the_rows_text_lands_at_its_end() {
        let mut editor = editor("hello");
        editor.place_cursor_from_click(40, 0, 50);
        assert_eq!(editor.get_cursor(), (0, 5));
    }

    #[test]
    fn a_click_before_a_wide_cell_snaps_in_front_of_it() {
        let mut editor = editor("日本語 x");
        editor.place_cursor_from_click(40, 0, 0);
        assert_eq!(editor.get_cursor(), (0, 0));
    }

    #[test]
    fn a_click_past_a_wide_cells_midpoint_snaps_after_it() {
        let mut editor = editor("日本語 x");
        editor.place_cursor_from_click(40, 0, 1);
        assert_eq!(editor.get_cursor(), (0, 1));
        editor.place_cursor_from_click(40, 0, 2);
        assert_eq!(editor.get_cursor(), (0, 1));
    }

    #[test]
    fn a_click_on_a_wrapped_row_places_the_caret_at_the_wrap_point() {
        let mut editor = editor("aaaaaaaaaabbbbbbbbbb");
        editor.place_cursor_from_click(10, 1, 0);
        assert_eq!(editor.get_cursor(), (0, 10));
        editor.place_cursor_from_click(10, 1, 5);
        assert_eq!(editor.get_cursor(), (0, 15));
    }

    #[test]
    fn a_click_cancels_a_shift_arrow_selection() {
        let mut editor = editor("hello world");
        editor.set_cursor_for_tests(0, 0);
        editor.handle_input("shift+right");
        assert!(editor.selection_range().is_some(), "the selection opened");
        editor.place_cursor_from_click(40, 0, 5);
        assert_eq!(editor.selection_range(), None, "the click cancelled it");
        assert_eq!(editor.get_cursor(), (0, 5));
    }

    #[test]
    fn a_click_on_a_later_source_line_moves_the_caret_to_it() {
        let mut editor = Editor::new();
        editor.set_text("first\nsecond");
        editor.place_cursor_from_click(40, 1, 3);
        assert_eq!(editor.get_cursor(), (1, 3));
    }
}
