use super::*;

#[test]
fn list_wheel_and_page_keys_clamp_the_identity_selection() {
    let mut view = LibraryView::new(Vec::new(), Vec::new(), 12);
    view.apply_machines(
        (0..12)
            .map(|index| machine(&format!("machine-{index}"), "user", "directory"))
            .collect(),
        Vec::new(),
    );
    let _ = view.render(&theme(), 48, &kb());
    assert_eq!(
        view.selected_machine().map(|row| row.name.as_str()),
        Some("machine-0")
    );

    view.scroll_by(3);
    assert_eq!(
        view.selected_machine().map(|row| row.name.as_str()),
        Some("machine-3")
    );
    view.scroll_by(-3);
    assert_eq!(
        view.selected_machine().map(|row| row.name.as_str()),
        Some("machine-0")
    );

    let page_rows = view.last_list_page_rows.get();
    assert!(page_rows > 1, "page size must cover multiple rows");
    assert_eq!(view.handle_key("pageDown", &kb()), LibraryViewAction::None);
    let page_target = format!("machine-{}", page_rows.min(11));
    assert_eq!(
        view.selected_machine().map(|row| row.name.as_str()),
        Some(page_target.as_str())
    );
    assert_eq!(view.handle_key("pageUp", &kb()), LibraryViewAction::None);
    assert_eq!(
        view.selected_machine().map(|row| row.name.as_str()),
        Some("machine-0")
    );
    assert_eq!(view.handle_key("end", &kb()), LibraryViewAction::None);
    assert_eq!(
        view.selected_machine().map(|row| row.name.as_str()),
        Some("machine-11")
    );
    assert!(plain(&view.render(&theme(), 48, &kb())).contains("machine-11"));
    view.scroll_by(3);
    assert_eq!(
        view.selected_machine().map(|row| row.name.as_str()),
        Some("machine-11")
    );
    assert_eq!(view.handle_key("home", &kb()), LibraryViewAction::None);
    assert_eq!(
        view.selected_machine().map(|row| row.name.as_str()),
        Some("machine-0")
    );
    view.scroll_by(-3);
    assert_eq!(
        view.selected_machine().map(|row| row.name.as_str()),
        Some("machine-0")
    );

    let mut empty = LibraryView::new(Vec::new(), Vec::new(), 4);
    empty.scroll_by(3);
    empty.scroll_by(-3);
    assert!(empty.selected_machine().is_none());
}

fn file_view(path: &str, content: &str) -> LibraryView {
    let mut data = detail_with_markdown(content);
    data["files"] = json!([{"path": path, "text": content}]);
    data["stateFiles"][0]["paths"] = json!([path]);
    let mut view = LibraryView::new(Vec::new(), Vec::new(), 10);
    view.apply_machines(vec![machine("rsi", "user", "directory")], Vec::new());
    view.apply_detail("rsi", &data);
    let _ = view.handle_key("enter", &kb());
    let _ = view.render(&theme(), 32, &kb());
    view
}

fn is_markdown(path: &str) -> bool {
    std::path::Path::new(path)
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("md"))
}

#[test]
fn prompt_python_and_rubric_documents_scroll_to_both_ends() {
    for path in [
        "prompts/design.md",
        "scripts/design.py",
        "rubrics/design.toml",
    ] {
        let body = if is_markdown(path) {
            format!(
                "# START_MARKER\n\n{}\nTAIL_MARKER",
                "paragraph words wrap across the narrow view.\n\n".repeat(30)
            )
        } else {
            format!(
                "START_MARKER\n{}\nTAIL_MARKER",
                "value = 'a rendered source line'\n".repeat(40)
            )
        };
        let mut view = file_view(path, &body);
        view.scroll_by(-3);
        assert!(plain(&view.render(&theme(), 32, &kb())).contains("START_MARKER"));
        assert_eq!(view.handle_key("pageDown", &kb()), LibraryViewAction::None);
        assert!(
            !plain(&view.render(&theme(), 32, &kb())).contains("START_MARKER"),
            "{path}: PageDown must leave the document's first marker"
        );
        assert_eq!(view.handle_key("pageUp", &kb()), LibraryViewAction::None);
        assert!(
            plain(&view.render(&theme(), 32, &kb())).contains("START_MARKER"),
            "{path}: PageUp must return to the document's first marker"
        );
        for _ in 0..200 {
            view.scroll_by(3);
            if plain(&view.render(&theme(), 32, &kb())).contains("TAIL_MARKER") {
                break;
            }
        }
        let tail = plain(&view.render(&theme(), 32, &kb()));
        assert!(tail.contains("TAIL_MARKER"), "{path}: {tail}");
        assert_eq!(view.handle_key("home", &kb()), LibraryViewAction::None);
        assert!(
            plain(&view.render(&theme(), 32, &kb())).contains("START_MARKER"),
            "{path}"
        );
        assert_eq!(view.handle_key("end", &kb()), LibraryViewAction::None);
        assert!(
            plain(&view.render(&theme(), 32, &kb())).contains("TAIL_MARKER"),
            "{path}"
        );
    }
}

#[test]
fn wheel_up_after_a_larger_viewport_clamps_the_detail_offset_first() {
    let body = format!(
        "START_MARKER\n{}\nTAIL_MARKER",
        (0..40)
            .map(|index| format!("LINE_{index:02}"))
            .collect::<Vec<_>>()
            .join("\n")
    );
    let mut view = file_view("scripts/design.py", &body);
    assert_eq!(view.handle_key("end", &kb()), LibraryViewAction::None);
    assert!(plain(&view.render(&theme(), 32, &kb())).contains("TAIL_MARKER"));

    view.set_viewport_rows(20);
    view.scroll_by(-3);
    assert!(
        !plain(&view.render(&theme(), 32, &kb())).contains("TAIL_MARKER"),
        "the wheel-up delta starts at the new bottom bound"
    );
}

#[test]
fn diagram_and_empty_file_scroll_stay_bounded() {
    let mut data = detail_with_markdown("");
    let states = (0..20)
        .map(|index| json!({"id": format!("stage-{index}")}))
        .collect::<Vec<_>>();
    let order = (0..20)
        .map(|index| format!("stage-{index}"))
        .collect::<Vec<_>>();
    let transitions = (0..19)
        .map(
            |index| json!({"from": format!("stage-{index}"), "to": format!("stage-{}", index + 1)}),
        )
        .collect::<Vec<_>>();
    data["machine"]["states"] = json!(states);
    data["machine"]["order"] = json!(order);
    data["machine"]["transitions"] = json!(transitions);
    data["files"] = json!([]);
    data["stateFiles"] = json!([]);
    let mut diagram = LibraryView::new(Vec::new(), Vec::new(), 10);
    diagram.apply_machines(vec![machine("rsi", "user", "directory")], Vec::new());
    diagram.apply_detail("rsi", &data);
    let _ = diagram.render(&theme(), 36, &kb());
    for _ in 0..500 {
        diagram.scroll_by(3);
    }
    assert!(plain(&diagram.render(&theme(), 36, &kb())).contains("stage-19"));
    assert_eq!(diagram.handle_key("home", &kb()), LibraryViewAction::None);
    assert!(plain(&diagram.render(&theme(), 36, &kb())).contains("stage-0"));
    assert_eq!(diagram.handle_key("end", &kb()), LibraryViewAction::None);
    assert!(plain(&diagram.render(&theme(), 36, &kb())).contains("stage-19"));

    let mut empty = file_view("prompts/empty.md", "");
    let before = plain(&empty.render(&theme(), 32, &kb()));
    empty.scroll_by(30);
    empty.scroll_by(-30);
    assert_eq!(plain(&empty.render(&theme(), 32, &kb())), before);
}

#[test]
fn diagram_page_keys_move_and_reverse_without_changing_node_selection() {
    let mut data = detail_with_markdown("");
    data["machine"]["states"] = json!((0..20)
        .map(|index| json!({"id": format!("stage-{index}")}))
        .collect::<Vec<_>>());
    data["machine"]["order"] = json!((0..20)
        .map(|index| format!("stage-{index}"))
        .collect::<Vec<_>>());
    data["machine"]["transitions"] = json!((0..19)
        .map(|index| {
            json!({
                "from": format!("stage-{index}"),
                "to": format!("stage-{}", index + 1)
            })
        })
        .collect::<Vec<_>>());
    data["files"] = json!([]);
    data["stateFiles"] = json!([]);

    let mut view = LibraryView::new(Vec::new(), Vec::new(), 10);
    view.apply_machines(vec![machine("rsi", "user", "directory")], Vec::new());
    view.apply_detail("rsi", &data);
    let before = plain(&view.render(&theme(), 36, &kb()));

    assert_eq!(view.handle_key("pageDown", &kb()), LibraryViewAction::None);
    let page_down = plain(&view.render(&theme(), 36, &kb()));
    assert_ne!(
        page_down, before,
        "PageDown moves the rendered diagram window"
    );

    assert_eq!(view.handle_key("pageUp", &kb()), LibraryViewAction::None);
    assert_eq!(
        plain(&view.render(&theme(), 36, &kb())),
        before,
        "PageUp restores the window and selected-node rendering"
    );
}

#[test]
fn list_page_down_counts_visible_identities_not_wrapped_lines() {
    let mut view = LibraryView::new(Vec::new(), Vec::new(), 12);
    // Long run names + narrow width force every run row to wrap onto multiple
    // body lines, alongside section/spacer lines, so rendered body lines exceed
    // the number of selectable identities shown in one viewport.
    let overview = json!({
        "runs": (0..10)
            .map(|i| {
                overview_row(
                    &format!("run-{i:02}"),
                    &format!("very-long-wrapped-spec-name-for-paging-{i:02}"),
                    "running",
                    "sess-1",
                    "session-owner-alpha",
                )
            })
            .collect::<Vec<_>>()
    });
    view.apply_overview(parse_overview_runs(&overview), Vec::new());
    let rendered = view.render(&theme(), 34, &kb());
    let body_budget = rendered.len().saturating_sub(4);
    let page_rows = view.last_list_page_rows.get();
    assert!(
        page_rows < body_budget,
        "wrapped run rows + headers must yield fewer visible identities ({page_rows}) than body lines ({body_budget})"
    );
    assert_eq!(
        view.selected,
        Some(RowKey::Run {
            owner: "sess-1".to_string(),
            run_id: "run-00".to_string(),
        })
    );

    assert_eq!(view.handle_key("pageDown", &kb()), LibraryViewAction::None);
    let expected = format!("run-{page_rows:02}");
    assert_eq!(
        view.selected,
        Some(RowKey::Run {
            owner: "sess-1".to_string(),
            run_id: expected,
        }),
        "PageDown must advance by visible selectable rows, never skipping unseen wrapped rows"
    );
}
