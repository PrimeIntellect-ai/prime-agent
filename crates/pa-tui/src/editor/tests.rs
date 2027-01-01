use super::*;

fn ed() -> Editor {
    Editor::new()
}

#[test]
fn typing_and_backspace() {
    let mut e = ed();
    e.handle_input("h");
    e.handle_input("i");
    assert_eq!(e.get_text(), "hi");
    e.handle_input("backspace");
    assert_eq!(e.get_text(), "h");
    e.handle_input("left");
    e.handle_input("backspace");
    assert_eq!(e.get_text(), "h");
}

#[test]
fn newline_and_submit() {
    let mut e = ed();
    e.handle_input("a");
    e.handle_input("shift+enter");
    assert_eq!(e.get_lines(), vec!["a", ""]);
    e.handle_input("b");
    e.handle_input("enter");
    let events = e.take_events();
    let submitted = events
        .iter()
        .find_map(|ev| match ev {
            EditorEvent::Submitted(t) => Some(t.clone()),
            _ => None,
        })
        .expect("submit event");
    assert_eq!(submitted, "a\nb");
    assert_eq!(e.get_text(), "");
}

#[test]
fn paste_decodes_reencoded_ctrl_bytes() {
    // A tmux csi-u paste re-encodes newlines as CSI-u Ctrl+J; the
    // newline survives instead of leaking "[106;5u" into the editor.
    let mut e = ed();
    e.handle_paste("alpha\x1b[106;5ubeta");
    assert_eq!(e.get_text(), "alpha\nbeta");
    assert_eq!(e.get_lines(), vec!["alpha", "beta"]);
}

#[test]
fn undo_coalescing() {
    let mut e = ed();
    for c in ["h", "e", "l", "l", "o"] {
        e.handle_input(c);
    }
    e.handle_input("ctrl+-");
    assert_eq!(e.get_text(), "");
}

#[test]
fn picker_argument_context_reports_command_and_partial() {
    let mut e = ed();
    e.set_text("/model gp");
    assert_eq!(
        e.picker_argument_context(),
        Some(("model".to_string(), "gp".to_string()))
    );
    e.set_text("/mcp lin ");
    assert_eq!(
        e.picker_argument_context(),
        Some(("mcp".to_string(), "lin ".to_string()))
    );
    e.set_text("/model");
    assert_eq!(e.picker_argument_context(), None);
    e.set_text("hello there");
    assert_eq!(e.picker_argument_context(), None);
    e.set_text("/export ht");
    assert_eq!(
        e.picker_argument_context(),
        Some(("export".to_string(), "ht".to_string()))
    );
}

#[test]
fn deleting_to_an_empty_prompt_clears_the_parked_request() {
    let mut e = ed();
    e.handle_input(".");
    e.handle_input("/");
    e.handle_input("tab");
    assert!(e.pending_autocomplete.is_some(), "the request parks");
    e.handle_input("backspace");
    e.handle_input("backspace");
    assert_eq!(e.get_text(), "");
    assert!(
        e.pending_autocomplete.is_none(),
        "the parked request cancels"
    );
    e.materialize_autocomplete();
    assert!(
        e.autocomplete_state().is_none(),
        "no dropdown materializes on the emptied prompt"
    );
}

/// The session's Esc guard treats the parked-request window as an open
/// menu; a cancel there must stop the request from ever opening.
#[test]
fn cancel_clears_a_parked_request_before_it_opens() {
    let mut e = ed();
    e.handle_input(".");
    e.handle_input("/");
    e.handle_input("tab");
    assert!(
        !e.is_showing_autocomplete(),
        "the dropdown is not visible before the idle tick"
    );
    assert!(e.has_pending_autocomplete(), "the request is parked");
    e.cancel_autocomplete();
    assert!(!e.has_pending_autocomplete());
    e.materialize_autocomplete();
    assert!(
        e.autocomplete_state().is_none(),
        "the cancelled request never opens"
    );
}

#[test]
fn picker_argument_context_requires_the_cursor_at_the_argument_end() {
    // A cursor inside the argument would filter the picker on the head
    // and drop the tail on accept, so the Tab interception only fires
    // when the cursor sits at the argument's end.
    let mut e = ed();
    e.set_text("/model gp");
    assert_eq!(
        e.picker_argument_context(),
        Some(("model".to_string(), "gp".to_string()))
    );
    e.handle_input("left");
    assert_eq!(e.picker_argument_context(), None);
    e.set_text("/mcp lin ");
    assert_eq!(
        e.picker_argument_context(),
        Some(("mcp".to_string(), "lin ".to_string()))
    );
}

/// Applying from the picker clears the editor, so draft text on a later
/// line must stop the Tab interception: opening the picker there would
/// silently discard the draft on apply.
#[test]
fn picker_argument_context_rejects_later_draft_lines() {
    let mut e = ed();
    e.set_text("/model gp\ndraft reply");
    e.handle_input("up");
    assert_eq!(e.get_cursor(), (0, 9));
    assert_eq!(
        e.picker_argument_context(),
        None,
        "a later draft line must not be discarded by a picker apply"
    );
    e.set_text("/model gp\n   ");
    e.handle_input("up");
    e.handle_input("end");
    assert_eq!(e.get_cursor(), (0, 9));
    assert_eq!(
        e.picker_argument_context(),
        Some(("model".to_string(), "gp".to_string())),
        "whitespace-only later lines keep the interception"
    );
}

#[test]
fn tab_on_an_empty_prompt_is_a_noop() {
    // Tab on an empty prompt must not open a completion menu: the forced
    // pass would list the whole cwd, with no anchor token to complete.
    let mut e = ed();
    e.handle_input("tab");
    e.materialize_autocomplete();
    assert!(!e.is_showing_autocomplete(), "no dropdown on empty Tab");
    e.handle_input(" ");
    e.handle_input(" ");
    e.handle_input("tab");
    e.materialize_autocomplete();
    assert!(!e.is_showing_autocomplete(), "no dropdown on blank Tab");
    e.set_text("/mo");
    e.handle_input("tab");
    e.materialize_autocomplete();
    assert!(
        e.is_showing_autocomplete(),
        "typed slash context still opens on Tab"
    );
}

/// An editor completing `@` tokens over a base holding the
/// `prime-agent/` directory with two children beside an unrelated file.
fn at_editor() -> (tempfile::TempDir, Editor) {
    let base = tempfile::TempDir::new().expect("temp dir");
    std::fs::create_dir_all(base.path().join("prime-agent")).expect("mkdir");
    std::fs::write(base.path().join("prime-agent/a.rs"), "x").expect("write");
    std::fs::write(base.path().join("prime-agent/b.rs"), "x").expect("write");
    std::fs::write(base.path().join("other.md"), "x").expect("write");
    let mut e = Editor::new();
    e.set_autocomplete_provider(Box::new(
        crate::autocomplete::CombinedAutocompleteProvider::from_registry(base.path().to_path_buf()),
    ));
    (base, e)
}

/// The host loop's idle ticks until no request is parked and no
/// background search runs; the open menu's item values, if any.
fn settled_menu(e: &mut Editor) -> Option<Vec<String>> {
    e.settle_autocomplete_search();
    e.autocomplete_state()
        .map(|state| state.items.iter().map(|item| item.value.clone()).collect())
}

#[test]
fn applying_a_directory_completion_lists_its_children() {
    let children = Some(vec![
        "@prime-agent/a.rs".to_string(),
        "@prime-agent/b.rs".to_string(),
    ]);
    // Tab on the open menu applies the directory item.
    let (_base, mut e) = at_editor();
    for ch in "@prime-ag".chars() {
        e.handle_input(&ch.to_string());
    }
    assert_eq!(
        settled_menu(&mut e),
        Some(vec!["@prime-agent/".to_string()])
    );
    e.handle_input("tab");
    assert_eq!(e.get_text(), "@prime-agent/");
    assert_eq!(settled_menu(&mut e), children);
    // Tab before the menu opens applies the single match inline.
    let (_base, mut e) = at_editor();
    for ch in "@prime-ag".chars() {
        e.handle_input(&ch.to_string());
    }
    e.handle_input("tab");
    assert_eq!(settled_menu(&mut e), children);
    assert_eq!(e.get_text(), "@prime-agent/");
}

#[test]
fn confirming_a_stale_menu_replaces_the_whole_typed_token() {
    let (_base, mut e) = at_editor();
    for ch in "@pr".chars() {
        e.handle_input(&ch.to_string());
    }
    assert!(settled_menu(&mut e).is_some());
    // Typing on parks a refresh: the open menu still answers `@pr`.
    for ch in "ime-ag".chars() {
        e.handle_input(&ch.to_string());
    }
    e.handle_input("down");
    e.handle_input("up");
    e.handle_input("enter");
    assert_eq!(e.get_text(), "@prime-agent/");
}

#[test]
fn quoted_directory_completions_list_children_on_tab_and_enter() {
    for accept in ["tab", "enter"] {
        let (base, mut e) = at_editor();
        std::fs::create_dir_all(base.path().join("dir with spaces")).unwrap();
        std::fs::write(base.path().join("dir with spaces/child.rs"), "x").unwrap();
        for ch in "@dir".chars() {
            e.handle_input(&ch.to_string());
        }
        assert_eq!(
            settled_menu(&mut e),
            Some(vec!["@\"dir with spaces/\"".to_string()])
        );
        e.handle_input(accept);
        assert_eq!(
            settled_menu(&mut e),
            Some(vec!["@\"dir with spaces/child.rs\"".to_string()])
        );
    }
}

#[test]
fn deleting_in_a_quoted_directory_retriggers_the_closed_menu() {
    for forward in [false, true] {
        let (base, mut e) = at_editor();
        std::fs::create_dir_all(base.path().join("dir with spaces")).unwrap();
        std::fs::write(base.path().join("dir with spaces/child.rs"), "x").unwrap();
        for ch in "@\"dir with spaces/x".chars() {
            e.handle_input(&ch.to_string());
        }
        e.materialize_autocomplete();
        assert!(!e.is_showing_autocomplete());
        if forward {
            e.handle_input("left");
            e.handle_forward_delete();
        } else {
            e.handle_backspace();
        }
        assert_eq!(
            settled_menu(&mut e),
            Some(vec!["@\"dir with spaces/child.rs\"".to_string()])
        );
    }
}

#[test]
fn single_quoted_completions_keep_their_quote() {
    let (base, mut e) = at_editor();
    std::fs::create_dir_all(base.path().join("dir with spaces")).unwrap();
    std::fs::write(base.path().join("dir with spaces/child.rs"), "x").unwrap();
    for ch in "@'dir".chars() {
        e.handle_input(&ch.to_string());
    }
    assert_eq!(
        settled_menu(&mut e),
        Some(vec!["@'dir with spaces/'".to_string()])
    );
    e.handle_input("tab");
    assert_eq!(
        settled_menu(&mut e),
        Some(vec!["@'dir with spaces/child.rs'".to_string()])
    );
    e.handle_input("enter");
    assert_eq!(e.get_text(), "@'dir with spaces/child.rs' ");
}

#[test]
fn slash_in_a_quoted_directory_refreshes_the_running_search() {
    let (base, mut e) = at_editor();
    std::fs::create_dir_all(base.path().join("dir with spaces")).unwrap();
    std::fs::write(base.path().join("dir with spaces/child.rs"), "x").unwrap();
    for ch in "@\"dir with spaces".chars() {
        e.handle_input(&ch.to_string());
    }
    e.materialize_autocomplete();
    assert!(e.autocomplete_search.is_some());
    e.handle_input("/");
    assert_eq!(
        settled_menu(&mut e),
        Some(vec!["@\"dir with spaces/child.rs\"".to_string()])
    );
}

#[test]
fn a_slash_typed_while_the_search_runs_lists_the_children() {
    let (_base, mut e) = at_editor();
    for ch in "@prime-agent".chars() {
        e.handle_input(&ch.to_string());
    }
    e.materialize_autocomplete();
    assert!(
        !e.is_showing_autocomplete() && e.has_pending_autocomplete(),
        "the search runs in the background"
    );
    e.handle_input("/");
    assert_eq!(
        settled_menu(&mut e),
        Some(vec![
            "@prime-agent/a.rs".to_string(),
            "@prime-agent/b.rs".to_string(),
        ])
    );
}

#[test]
fn history_navigation() {
    let mut e = ed();
    e.add_to_history("first prompt");
    e.add_to_history("second prompt");
    e.handle_input("up");
    assert_eq!(e.get_text(), "second prompt");
    assert!(e.is_history_navigation_active());
    e.handle_input("up");
    assert_eq!(e.get_text(), "first prompt");
    e.handle_input("down");
    assert_eq!(e.get_text(), "second prompt");
    e.handle_input("down");
    assert_eq!(e.get_text(), "");
    assert!(!e.is_history_navigation_active());
}

#[test]
fn is_cursor_at_end_tracks_the_last_lines_end() {
    let mut e = ed();
    assert!(e.is_cursor_at_end());
    e.set_text("hello");
    e.handle_input("left");
    assert!(!e.is_cursor_at_end());
    e.handle_input("right");
    assert!(e.is_cursor_at_end());
    e.set_text("a\nb");
    assert_eq!(e.get_cursor(), (1, 1));
    e.handle_input("up");
    assert_eq!(e.get_cursor(), (0, 1));
    assert!(!e.is_cursor_at_end());
    e.handle_input("home");
    assert_eq!(e.get_cursor(), (0, 0));
    assert!(!e.is_cursor_at_end());
    e.handle_input("end");
    assert_eq!(e.get_cursor(), (0, 1));
    assert!(!e.is_cursor_at_end());
    e.handle_input("down");
    assert_eq!(e.get_cursor(), (1, 1));
    assert!(e.is_cursor_at_end());
}

#[test]
fn large_paste_marker() {
    let mut e = ed();
    let big = (0..15)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let d = e.handle_paste(&big);
    assert!(matches!(d, PasteDisposition::Marker { id: 1 }));
    assert_eq!(e.get_text(), "[paste #1 +15 lines]");
    assert_eq!(e.get_expanded_text(), big);
}

#[test]
fn small_paste_inline() {
    let mut e = ed();
    e.handle_paste("one\ntwo");
    assert_eq!(e.get_text(), "one\ntwo");
}

#[test]
fn undo_removes_a_whole_paste_in_one_step() {
    let mut e = ed();
    e.handle_input("x");
    let big = (0..15)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(matches!(
        e.handle_paste(&big),
        PasteDisposition::Marker { .. }
    ));
    assert_eq!(e.get_text(), "x[paste #1 +15 lines]");
    e.handle_input("ctrl+-");
    assert_eq!(e.get_text(), "x", "one undo removed the whole paste");
    e.handle_paste("one\ntwo");
    assert_eq!(e.get_text(), "xone\ntwo");
    e.handle_input("ctrl+-");
    assert_eq!(e.get_text(), "x");
}

#[test]
fn backslash_enter_newline() {
    let mut e = ed();
    e.handle_input("a");
    e.handle_input("\\");
    e.handle_input("enter");
    assert_eq!(e.get_lines(), vec!["a", ""]);
}

#[test]
fn the_bang_prefix_is_hidden_and_protected() {
    let mut e = ed();
    e.set_text("!echo hi");
    assert_eq!(e.bash_prompt_prefix(), Some("! "));
    assert_eq!(e.line_start_col(0), 1);
    assert_eq!(e.line_start_col(1), 0, "later lines have no prefix");
    e.handle_input("home");
    assert_eq!(e.get_cursor(), (0, 1), "Home lands after the prefix");
    e.handle_input("left");
    assert_eq!(e.get_cursor(), (0, 1), "left cannot cross into the prefix");
    e.handle_input("right");
    e.handle_input("alt+b");
    assert_eq!(e.get_cursor(), (0, 1), "word-back stops at the prefix");
    e.handle_input("ctrl+u");
    assert_eq!(
        e.get_text(),
        "!echo hi",
        "kill-to-start keeps the prefix and the text behind the cursor"
    );
}

#[test]
fn backspacing_the_bare_prefix_clears_the_prompt() {
    let mut e = ed();
    e.set_text("!x");
    e.handle_input("backspace");
    assert_eq!(e.get_text(), "!", "the body deleted, the prefix kept");
    assert_eq!(e.get_cursor(), (0, 1));
    e.handle_input("backspace");
    assert_eq!(e.get_text(), "", "backspacing the bare prefix clears it");
    assert_eq!(e.bash_prompt_prefix(), None);
}

#[test]
fn the_double_bang_prefix_hides_two_characters() {
    let mut e = ed();
    e.set_text("!!echo hi");
    assert_eq!(e.bash_prompt_prefix(), Some("!! "));
    assert_eq!(e.line_start_col(0), 2);
    let layout = e.layout_text(20);
    assert_eq!(layout[0].text, "echo hi", "the raw prefix stays hidden");
    assert_eq!(layout[0].source_start, 2);
}

#[test]
fn redo_restores_an_undone_edit() {
    let mut e = ed();
    for c in "hello".chars() {
        e.handle_input(&c.to_string());
    }
    e.handle_input("ctrl+-");
    assert_eq!(e.get_text(), "");
    e.handle_input("ctrl+shift+z");
    assert_eq!(e.get_text(), "hello");
}

#[test]
fn redo_restores_an_undone_paste() {
    let mut e = ed();
    e.set_text("draft ");
    e.handle_paste("pasted");
    assert_eq!(e.get_text(), "draft pasted");
    e.handle_input("ctrl+-");
    assert_eq!(e.get_text(), "draft ");
    e.handle_input("ctrl+shift+z");
    assert_eq!(e.get_text(), "draft pasted");
    e.handle_input("super+z");
    assert_eq!(e.get_text(), "draft ");
    e.handle_input("super+shift+z");
    assert_eq!(e.get_text(), "draft pasted");
}

#[test]
fn a_new_edit_clears_the_redo_stack() {
    let mut e = ed();
    for c in "ab".chars() {
        e.handle_input(&c.to_string());
    }
    e.handle_input("ctrl+-");
    assert_eq!(e.get_text(), "");
    e.handle_input("c");
    e.handle_input("ctrl+shift+z");
    assert_eq!(e.get_text(), "c");
}

#[test]
fn doc_motions_reach_the_buffer_edges() {
    let mut e = ed();
    e.set_text("alpha\nbeta\ngamma");
    e.handle_input("ctrl+end");
    assert_eq!(e.get_cursor(), (2, 5));
    e.handle_input("ctrl+home");
    assert_eq!(e.get_cursor(), (0, 0));
    e.handle_input("super+down");
    assert_eq!(e.get_cursor(), (2, 5));
    e.handle_input("super+up");
    assert_eq!(e.get_cursor(), (0, 0));
}

#[test]
fn paragraph_motions_skip_blank_lines() {
    let mut e = ed();
    e.set_text("p1 line one\np1 line two\n\np2 line one\np2 line two");
    e.set_cursor_for_tests(1, 11);
    e.handle_input("ctrl+up");
    assert_eq!(e.get_cursor(), (0, 0));
    e.handle_input("ctrl+down");
    assert_eq!(e.get_cursor(), (1, 11));
    e.handle_input("ctrl+down");
    assert_eq!(e.get_cursor(), (4, 11));
    e.handle_input("ctrl+up");
    assert_eq!(e.get_cursor(), (3, 0));
    e.handle_input("ctrl+up");
    assert_eq!(e.get_cursor(), (0, 0));
}

#[test]
fn transpose_swaps_around_the_cursor() {
    let mut e = ed();
    e.set_text("abdc");
    e.set_cursor_for_tests(0, 3);
    e.handle_input("ctrl+t");
    assert_eq!(e.get_text(), "abcd");
    assert_eq!(e.get_cursor(), (0, 4));
    e.set_cursor_for_tests(0, 4);
    e.handle_input("ctrl+t");
    assert_eq!(e.get_text(), "abdc");
    e.handle_input("ctrl+-");
    assert_eq!(e.get_text(), "abcd");
}
