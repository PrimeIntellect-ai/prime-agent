use super::text_utils::{char_at, char_prefix, char_suffix};
#[cfg(test)]
use super::PasteDisposition;
use super::{Editor, EditorEvent, LastAction};

impl Editor {
    #[must_use]
    pub fn has_selection(&self) -> bool {
        self.selection_anchor.is_some_and(|anchor| {
            anchor != (self.cursor_line, self.cursor_col) && self.selection_range().is_some()
        })
    }

    pub fn clear_selection(&mut self) {
        self.selection_anchor = None;
    }

    #[must_use]
    pub fn selection_range(&self) -> Option<((usize, usize), (usize, usize))> {
        let anchor = self.selection_anchor?;
        let cursor = (self.cursor_line, self.cursor_col);
        if anchor == cursor {
            return None;
        }
        let (start, end) = if anchor < cursor {
            (anchor, cursor)
        } else {
            (cursor, anchor)
        };
        let start = (start.0, start.1.max(self.line_start_col(start.0)));
        if start == end {
            return None;
        }
        Some((start, end))
    }

    #[must_use]
    pub fn selection_text(&self) -> Option<String> {
        let ((start_line, start_col), (end_line, end_col)) = self.selection_range()?;
        if start_line == end_line {
            let line = &self.lines[start_line];
            return Some(char_suffix(&char_prefix(line, end_col), start_col));
        }
        let mut out = String::new();
        let first = char_suffix(&self.lines[start_line], start_col);
        out.push_str(&first);
        for line in &self.lines[start_line + 1..end_line] {
            out.push('\n');
            out.push_str(line);
        }
        out.push('\n');
        out.push_str(&char_prefix(&self.lines[end_line], end_col));
        Some(out)
    }

    fn extend_selection(&mut self, motion: fn(&mut Editor)) {
        if self.selection_anchor.is_none() {
            let col = self.cursor_col.max(self.line_start_col(self.cursor_line));
            self.selection_anchor = Some((self.cursor_line, col));
        }
        motion(self);
        if !self.has_selection() {
            self.selection_anchor = None;
        }
    }

    pub(crate) fn select_left(&mut self) {
        self.extend_selection(|e| e.move_cursor(0, -1));
    }

    pub(crate) fn select_right(&mut self) {
        self.extend_selection(|e| e.move_cursor(0, 1));
    }

    pub(crate) fn select_up(&mut self) {
        self.extend_selection(|e| e.move_cursor(-1, 0));
    }

    pub(crate) fn select_down(&mut self) {
        self.extend_selection(|e| e.move_cursor(1, 0));
    }

    pub(crate) fn select_word_left(&mut self) {
        self.extend_selection(Editor::move_word_backwards);
    }

    pub(crate) fn select_word_right(&mut self) {
        self.extend_selection(Editor::move_word_forwards);
    }

    pub(crate) fn select_line_start(&mut self) {
        self.extend_selection(Editor::move_to_line_start);
    }

    pub(crate) fn select_line_end(&mut self) {
        self.extend_selection(Editor::move_to_line_end);
    }

    pub(crate) fn select_doc_start(&mut self) {
        self.extend_selection(Editor::move_to_doc_start);
    }

    pub(crate) fn select_doc_end(&mut self) {
        self.extend_selection(Editor::move_to_doc_end);
    }

    pub(crate) fn select_paragraph_up(&mut self) {
        self.extend_selection(Editor::move_paragraph_backward);
    }

    pub(crate) fn select_paragraph_down(&mut self) {
        self.extend_selection(Editor::move_paragraph_forward);
    }

    pub(crate) fn select_all(&mut self) {
        self.last_action = None;
        let anchor = (0, self.line_start_col(0));
        let last = self.lines.len() - 1;
        let col = self.lines[last].chars().count();
        self.selection_anchor = Some(anchor);
        self.cursor_line = last;
        self.set_cursor_col(col);
        if !self.has_selection() {
            self.selection_anchor = None;
        }
    }

    pub(super) fn remove_selection(&mut self) {
        let Some(((start_line, start_col), (end_line, end_col))) = self.selection_range() else {
            return;
        };
        if start_line == end_line {
            let line = &self.lines[start_line];
            let head = char_prefix(line, start_col);
            let tail = char_suffix(line, end_col);
            self.lines[start_line] = format!("{head}{tail}");
        } else {
            let head = char_prefix(&self.lines[start_line], start_col);
            let tail = char_suffix(&self.lines[end_line], end_col);
            let joined = format!("{head}{tail}");
            self.lines[start_line] = joined;
            self.lines.drain(start_line + 1..=end_line);
        }
        self.cursor_line = start_line;
        self.set_cursor_col(start_col);
        self.selection_anchor = None;
    }

    pub(crate) fn delete_selection(&mut self) -> Result<(), ()> {
        if !self.has_selection() {
            return Err(());
        }
        self.push_undo_snapshot();
        self.history_index = -1;
        self.last_action = None;
        self.remove_selection();
        self.emit(EditorEvent::Changed(self.get_text()));
        self.refresh_autocomplete_after_edit(true);
        Ok(())
    }

    pub(crate) fn cut_selection(&mut self) -> Option<String> {
        let text = self.selection_text()?;
        self.delete_selection().ok()?;
        self.kill_ring.push(&text, false, false);
        self.last_action = Some(LastAction::Kill);
        Some(text)
    }

    pub(crate) fn copy_selection(&mut self) -> Option<String> {
        let text = self.selection_text()?;
        self.kill_ring.push(&text, false, false);
        self.last_action = None;
        Some(text)
    }

    pub(crate) fn transpose_chars(&mut self) {
        self.history_index = -1;
        self.last_action = None;
        let line = self.lines[self.cursor_line].clone();
        let len = line.chars().count();
        let line_start = self.line_start_col(self.cursor_line);
        if len - line_start < 2 {
            return;
        }
        let col = if self.cursor_col >= len {
            len - 1
        } else {
            self.cursor_col.max(line_start + 1)
        };
        self.push_undo_snapshot();
        self.selection_anchor = None;
        let head = char_prefix(&line, col - 1);
        let first = char_at(&line, col - 1).unwrap_or_default().to_string();
        let second = char_at(&line, col).unwrap_or_default().to_string();
        let tail = char_suffix(&line, col + 1);
        self.lines[self.cursor_line] = format!("{head}{second}{first}{tail}");
        self.set_cursor_col(col + 1);
        self.emit(EditorEvent::Changed(self.get_text()));
        self.refresh_autocomplete_after_edit(true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ed() -> Editor {
        Editor::new()
    }

    #[test]
    fn shift_right_selects_and_typing_replaces() {
        let mut e = ed();
        for c in "abcdef".chars() {
            e.handle_input(&c.to_string());
        }
        e.handle_input("shift+left");
        e.handle_input("shift+left");
        assert!(e.has_selection());
        assert_eq!(e.selection_text().as_deref(), Some("ef"));
        e.handle_input("Z");
        assert_eq!(e.get_text(), "abcdZ");
        assert!(!e.has_selection());
        e.handle_input("ctrl+-");
        assert_eq!(e.get_text(), "abcdef");
    }

    #[test]
    fn backspace_deletes_the_selection() {
        let mut e = ed();
        e.set_text("hello world");
        e.move_to_doc_end();
        e.handle_input("shift+alt+left");
        assert_eq!(e.selection_text().as_deref(), Some("world"));
        e.handle_input("backspace");
        assert_eq!(e.get_text(), "hello ");
        e.handle_input("ctrl+-");
        assert_eq!(e.get_text(), "hello world");
    }

    #[test]
    fn plain_motion_collapses_the_selection() {
        let mut e = ed();
        e.set_text("abc");
        e.move_to_doc_end();
        e.handle_input("shift+left");
        assert!(e.has_selection());
        e.handle_input("left");
        assert!(!e.has_selection());
    }

    #[test]
    fn shift_home_and_end_select_the_line() {
        let mut e = ed();
        e.set_text("one two");
        e.move_to_line_end();
        e.handle_input("shift+home");
        assert_eq!(e.selection_text().as_deref(), Some("one two"));
        e.handle_input("shift+end");
        assert!(!e.has_selection(), "end of the line: empty selection");
        e.handle_input("shift+home");
        assert_eq!(e.selection_text().as_deref(), Some("one two"));
    }

    #[test]
    fn shift_word_selections() {
        let mut e = ed();
        e.set_text("fix, the bug");
        e.move_to_doc_end();
        e.handle_input("shift+ctrl+left");
        assert_eq!(e.selection_text().as_deref(), Some("bug"));
        e.handle_input("shift+alt+left");
        assert_eq!(e.selection_text().as_deref(), Some("the bug"));
        e.handle_input("shift+ctrl+left");
        assert_eq!(e.selection_text().as_deref(), Some(", the bug"));
    }

    #[test]
    fn multiline_selection_delete_joins_lines() {
        let mut e = ed();
        e.set_text("first line\nsecond line");
        e.move_to_doc_end();
        e.handle_input("shift+up");
        assert_eq!(
            e.selection_text().as_deref(),
            Some("\nsecond line"),
            "the selection spans through the newline (the sticky column clamps to line 0's end)"
        );
        e.handle_input("delete");
        assert_eq!(e.get_text(), "first line");
        e.handle_input("ctrl+-");
        assert_eq!(e.get_text(), "first line\nsecond line");
    }

    #[test]
    fn select_all_spans_the_whole_text() {
        let mut e = ed();
        e.set_text("alpha\nbeta");
        e.handle_input("ctrl+shift+a");
        assert_eq!(e.selection_text().as_deref(), Some("alpha\nbeta"));
        e.handle_input("x");
        assert_eq!(e.get_text(), "x");
    }

    #[test]
    fn cut_selection_feeds_the_kill_ring_and_clipboard() {
        let mut e = ed();
        e.set_text("keep drop this");
        e.move_to_doc_end();
        e.handle_input("shift+alt+left");
        assert_eq!(e.selection_text().as_deref(), Some("this"));
        e.handle_input("ctrl+x");
        assert_eq!(e.get_text(), "keep drop ");
        let events = e.take_events();
        let copied = events
            .iter()
            .filter_map(|event| match event {
                EditorEvent::ClipboardWrite(text) => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(copied, vec!["this"]);
        e.handle_input("ctrl+y");
        assert_eq!(e.get_text(), "keep drop this");
    }

    #[test]
    fn copy_selection_keeps_the_text() {
        let mut e = ed();
        e.set_text("unchanged");
        e.move_to_doc_end();
        e.handle_input("shift+alt+left");
        let _ = e.take_events();
        e.handle_input("ctrl+shift+c");
        assert_eq!(e.get_text(), "unchanged");
        assert!(e.has_selection(), "the selection stays active");
        let events = e.take_events();
        assert!(matches!(
            events.as_slice(),
            [EditorEvent::ClipboardWrite(text)] if text == "unchanged"
        ));
    }

    #[test]
    fn cut_without_selection_is_a_noop() {
        let mut e = ed();
        e.set_text("abc");
        let _ = e.take_events();
        e.handle_input("ctrl+x");
        assert_eq!(e.get_text(), "abc");
        assert!(e.take_events().is_empty());
    }

    #[test]
    fn undo_redo_round_trips_a_selection_replace() {
        let mut e = ed();
        e.set_text("alpha beta");
        e.move_to_line_end();
        e.handle_input("shift+alt+left");
        e.handle_input("b");
        assert_eq!(e.get_text(), "alpha b");
        e.handle_input("ctrl+-");
        assert_eq!(e.get_text(), "alpha beta");
        e.handle_input("ctrl+shift+z");
        assert_eq!(e.get_text(), "alpha b");
    }

    #[test]
    fn yank_collapses_a_stale_selection() {
        let mut e = ed();
        e.set_text("keep drop");
        e.move_to_doc_end();
        e.handle_input("ctrl+w");
        assert_eq!(e.get_text(), "keep ");
        e.handle_input("shift+alt+left");
        assert!(e.has_selection());
        e.handle_input("ctrl+y");
        assert!(!e.has_selection(), "yank collapses the stale selection");
        assert_eq!(e.get_text(), "dropkeep ");
        e.handle_input("!");
        assert_eq!(e.get_text(), "drop!keep ");
    }

    #[test]
    fn an_empty_paste_with_a_selection_is_a_noop() {
        let mut e = ed();
        e.set_text("abc def");
        e.move_to_doc_end();
        e.handle_input("shift+alt+left");
        assert!(e.has_selection());
        let _ = e.take_events();
        let disposition = e.handle_paste("\u{7}\u{1}\u{2}");
        assert_eq!(disposition, PasteDisposition::Inline);
        assert_eq!(e.get_text(), "abc def", "nothing was inserted");
        assert!(e.has_selection(), "the selection survives");
        assert!(e.take_events().is_empty(), "no change event fired");
    }

    #[test]
    fn transpose_collapses_the_selection() {
        let mut e = ed();
        e.set_text("abdc");
        e.set_cursor_for_tests(0, 3);
        e.handle_input("shift+left");
        e.handle_input("shift+left");
        assert!(e.has_selection());
        e.handle_input("ctrl+t");
        assert!(!e.has_selection(), "transpose collapses the selection");
        assert_eq!(e.get_text(), "badc");
    }

    #[test]
    fn selection_anchor_never_covers_the_hidden_prefix() {
        let mut e = ed();
        e.set_text("!cmd");
        e.set_cursor_for_tests(0, e.line_start_col(0));
        e.handle_input("shift+right");
        e.handle_input("shift+right");
        assert!(e.has_selection());
        let Some(((line, col), _)) = e.selection_range() else {
            panic!("selection expected");
        };
        assert_eq!((line, col), (0, 1), "the anchor sits past the prefix");
        e.handle_input("X");
        assert_eq!(e.get_text(), "!Xd", "the bang prefix survived the replace");
        assert_eq!(e.bash_prompt_prefix(), Some("! "));
    }

    #[test]
    fn undo_round_trips_a_transposed_selection_state() {
        let mut e = ed();
        e.set_text("abdc");
        e.set_cursor_for_tests(0, 3);
        e.handle_input("shift+left");
        e.handle_input("shift+left");
        assert!(e.has_selection());
        e.handle_input("ctrl+t");
        assert!(!e.has_selection());
        assert_eq!(e.get_text(), "badc");
        e.handle_input("ctrl+-");
        assert_eq!(e.get_text(), "abdc");
        assert!(e.has_selection(), "undo restores the selection span");
        e.handle_input("ctrl+shift+z");
        assert_eq!(e.get_text(), "badc");
        assert!(!e.has_selection(), "redo collapses it again");
    }

    #[test]
    fn a_phantom_selection_inside_the_prefix_is_treated_as_none() {
        let mut e = ed();
        e.set_text("!cmd");
        e.selection_anchor = Some((0, 0));
        e.set_cursor_for_tests(0, 1);
        assert!(
            !e.has_selection(),
            "the clamped-away span is not a selection"
        );
        e.handle_input("backspace");
        assert_eq!(e.get_text(), "!cmd");
        e.handle_input("X");
        assert_eq!(e.get_text(), "!Xcmd");
    }

    #[test]
    fn a_cursor_parked_on_the_bang_prefix_cannot_select_it() {
        let mut e = ed();
        e.set_text("!cmd");
        e.set_cursor_for_tests(0, 4);
        e.handle_input("ctrl+alt+]");
        e.handle_input("!");
        assert_eq!(e.get_cursor(), (0, 0));
        e.handle_input("shift+right");
        assert!(!e.has_selection(), "no zero-span anchor is parked");
        e.handle_input("shift+right");
        let Some(((line, col), _)) = e.selection_range() else {
            panic!("selection expected");
        };
        assert_eq!((line, col), (0, 1), "the selection starts past the prefix");
        e.handle_input("backspace");
        assert_eq!(e.get_text(), "!md", "the prefix itself is never deleted");
    }

    #[test]
    fn select_all_on_an_empty_prompt_leaves_no_stale_anchor() {
        let mut e = ed();
        e.set_text("");
        e.handle_input("ctrl+shift+a");
        assert_eq!(e.selection_anchor, None);
        e.handle_input("a");
        assert!(!e.has_selection());
        e.handle_input("b");
        assert_eq!(e.get_text(), "ab", "the second keystroke inserts");
    }

    #[test]
    fn a_path_paste_over_a_forward_selection_gets_its_space_from_the_start() {
        let mut e = ed();
        e.set_text("abc def");
        e.set_cursor_for_tests(0, 0);
        e.handle_input("shift+right");
        e.handle_input("shift+right");
        e.handle_input("shift+right");
        assert!(e.has_selection());
        let _ = e.take_events();
        e.handle_paste("/tmp/x");
        assert_eq!(e.get_text(), "/tmp/x def");
    }

    #[test]
    fn paragraph_motion_into_the_bang_line_lands_on_the_protected_start() {
        let mut e = ed();
        e.set_text("!cmd\ncontinuation");
        e.set_cursor_for_tests(1, 13);
        e.handle_input("ctrl+up");
        assert_eq!(
            e.get_cursor(),
            (0, e.line_start_col(0)),
            "the cursor lands exactly on the protected start (the Home position)"
        );
        e.set_cursor_for_tests(1, 13);
        e.handle_input("shift+ctrl+up");
        let Some(((line, col), _)) = e.selection_range() else {
            panic!("selection expected");
        };
        assert_eq!(
            (line, col),
            (0, 1),
            "the selection starts past the hidden prefix"
        );
    }

    #[test]
    fn doc_selection_families() {
        let mut e = ed();
        e.set_text("one\n\ntwo");
        e.move_to_doc_start();
        e.move_to_line_end();
        e.handle_input("shift+ctrl+home");
        assert_eq!(e.selection_text().as_deref(), Some("one"));
        e.handle_input("shift+ctrl+end");
        assert_eq!(e.selection_text().as_deref(), Some("\n\ntwo"));
        e.clear_selection();
        e.move_to_doc_start();
        e.handle_input("shift+ctrl+end");
        assert_eq!(e.selection_text().as_deref(), Some("one\n\ntwo"));
    }
}
