use super::*;

fn text(rows: &[Line]) -> String {
    rows.iter()
        .flatten()
        .map(|span| span.content.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

fn is_markdown(path: &str) -> bool {
    std::path::Path::new(path)
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("md"))
}

#[test]
fn node_and_template_files_scroll_without_changing_the_instance() {
    let mut reply = reply_with_instances(3);
    reply["instance"]["prompt"] = json!(format!("PROMPT_START\n{}", "prompt row\n".repeat(50)));
    reply["instance"]["answer"] = json!(format!("{}ANSWER_TAIL", "answer row\n".repeat(50)));
    reply["entry"]["outputs"] = json!(format!("{}OUTPUT_TAIL", "output row\n".repeat(50)));
    let mut node = NodeView::parse_reply("run", "worker", &reply).unwrap();
    let theme = Theme::builtin("prime", crate::theme::ColorMode::TrueColor);
    let kb = KeybindingsManager::new();
    let _ = node.render(&theme, 36, &kb, 12);
    let selected = node.selected_selector();

    for _ in 0..60 {
        node.scroll_by(3, 12);
    }
    assert_eq!(node.selected_selector(), selected);
    assert!(text(&node.render(&theme, 36, &kb, 12)).contains("OUTPUT_TAIL"));
    assert!(node.scroll > 0);
    assert!(node.handle_key("pageUp", &kb, 12));
    for _ in 0..200 {
        if text(&node.render(&theme, 36, &kb, 12)).contains("ANSWER_TAIL") {
            break;
        }
        node.scroll_by(-3, 12);
    }
    assert!(text(&node.render(&theme, 36, &kb, 12)).contains("ANSWER_TAIL"));
    assert!(node.handle_key("home", &kb, 12));
    assert_eq!(node.scroll, 0);
    assert!(node.handle_key("end", &kb, 12));
    assert!(text(&node.render(&theme, 36, &kb, 12)).contains("OUTPUT_TAIL"));
    assert_eq!(node.selected_selector(), selected);

    for path in [
        "prompts/worker.md",
        "scripts/worker.py",
        "rubrics/worker.toml",
    ] {
        let body = if is_markdown(path) {
            format!(
                "# FILE_START\n{}\nFILE_TAIL",
                "markdown row wraps in a narrow pane.\n\n".repeat(30)
            )
        } else {
            format!(
                "FILE_START\n{}\nFILE_TAIL",
                "value = 'a rendered source row'\n".repeat(50)
            )
        };
        let mut files = NodeView::parse_reply("run", "worker", &reply_with_instances(3)).unwrap();
        files.set_files(NodeFiles {
            files: vec![(path.to_string(), body)],
            state_files: vec![("worker".to_string(), vec![path.to_string()])],
        });
        assert!(files.handle_key("f", &kb, 12));
        let selected = files.selected_selector();
        let _ = files.render(&theme, 36, &kb, 12);
        assert!(files.handle_key("pageDown", &kb, 12));
        assert!(files.files_scroll > 0);
        assert!(files.handle_key("pageUp", &kb, 12));
        assert_eq!(files.files_scroll, 0);
        for _ in 0..200 {
            files.scroll_by(3, 12);
            if text(&files.render(&theme, 36, &kb, 12)).contains("FILE_TAIL") {
                break;
            }
        }
        assert!(
            text(&files.render(&theme, 36, &kb, 12)).contains("FILE_TAIL"),
            "{path}"
        );
        assert_eq!(files.selected_selector(), selected);
        assert!(files.handle_key("home", &kb, 12));
        assert!(
            text(&files.render(&theme, 36, &kb, 12)).contains("FILE_START"),
            "{path}"
        );
        assert!(files.handle_key("end", &kb, 12));
        assert!(
            text(&files.render(&theme, 36, &kb, 12)).contains("FILE_TAIL"),
            "{path}"
        );
        assert_eq!(files.selected_selector(), selected);
    }
}

#[test]
fn empty_documents_and_shrunk_offsets_clamp_before_scrolling() {
    let mut reply = reply_with_instances(1);
    reply["instance"]["prompt"] = json!(format!("{}END_MARKER", "long row\n".repeat(40)));
    let mut node = NodeView::parse_reply("run", "worker", &reply).unwrap();
    let kb = KeybindingsManager::new();
    let theme = Theme::builtin("prime", crate::theme::ColorMode::TrueColor);
    let _ = node.render(&theme, 40, &kb, 12);
    node.scroll = usize::MAX;
    node.set_error("node error");
    assert!(node.handle_key("pageup", &kb, 12));
    let max = node.document_lines(Some(&theme), 36).len() - visible_rows(12, true);
    assert_eq!(node.scroll, max.saturating_sub(visible_rows(12, true)));
    node.scroll_by(-10_000, 12);
    assert_eq!(node.scroll, 0);

    let mut empty = NodeView::parse_reply("run", "worker", &reply_with_instances(1)).unwrap();
    empty.set_files(NodeFiles {
        files: vec![("empty.py".to_string(), String::new())],
        state_files: vec![("worker".to_string(), vec!["empty.py".to_string()])],
    });
    assert!(empty.handle_key("f", &kb, 12));
    let before = text(&empty.render(&theme, 40, &kb, 12));
    empty.scroll_by(100, 12);
    empty.scroll_by(-100, 12);
    assert_eq!(text(&empty.render(&theme, 40, &kb, 12)), before);
    assert_eq!(empty.files_scroll, 0);
}
