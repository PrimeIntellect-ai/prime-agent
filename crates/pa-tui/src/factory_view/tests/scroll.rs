use super::*;

fn tall_run() -> serde_json::Value {
    let mut snapshot = scripted_snapshot();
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
    snapshot["machine"]["states"] = json!(states);
    snapshot["machine"]["order"] = json!(order);
    snapshot["machine"]["transitions"] = json!(transitions);
    snapshot["nodes"] = json!([]);
    json!({"runs": [snapshot]})
}

fn mounted_run() -> FactoryView {
    FactoryView::from_reply(&tall_run(), 8)
}

#[test]
fn run_scroll_accumulates_and_returns_to_selection_following() {
    let mut view = mounted_run();
    let theme = theme();
    let kb = kb();
    let _ = view.render(&theme, 90, &kb);
    let selected = view.selected_row().cloned();

    view.scroll_by(3);
    view.scroll_by(3);
    assert_eq!(view.run_scroll.get(), RunScroll::Offset(6));
    assert_eq!(view.selected_row(), selected.as_ref());
    assert_eq!(view.handle_key("pageDown", &kb), FactoryViewAction::None);
    assert_eq!(view.run_scroll.get(), RunScroll::Offset(12));
    assert_eq!(view.handle_key("pageUp", &kb), FactoryViewAction::None);
    assert_eq!(view.run_scroll.get(), RunScroll::Offset(6));

    let (_, _, max, _) = view.run_scroll_geometry(&theme, 90);
    view.scroll_to_edge(true);
    assert_eq!(view.run_scroll.get(), RunScroll::Offset(max));
    assert!(view
        .render(&theme, 90, &kb)
        .iter()
        .flatten()
        .any(|span| span.content.contains("stage-19")));
    view.scroll_by(-3);
    assert_eq!(
        view.run_scroll.get(),
        RunScroll::Offset(max.saturating_sub(3))
    );
    assert_eq!(view.handle_key("home", &kb), FactoryViewAction::None);
    assert_eq!(view.run_scroll.get(), RunScroll::Offset(0));
    assert!(view
        .render(&theme, 90, &kb)
        .iter()
        .flatten()
        .any(|span| span.content.contains("stage-0")));
    assert_eq!(view.handle_key("end", &kb), FactoryViewAction::None);
    assert_eq!(view.run_scroll.get(), RunScroll::Offset(max));

    assert_eq!(view.handle_key("down", &kb), FactoryViewAction::None);
    assert_eq!(view.run_scroll.get(), RunScroll::FollowSelection);
    assert_ne!(view.selected_row(), selected.as_ref());
}

#[test]
fn run_refresh_resize_and_stop_guard_keep_bounded_scroll() {
    let mut view = mounted_run();
    let theme = theme();
    let kb = kb();
    let _ = view.render(&theme, 90, &kb);
    view.scroll_by(6);
    let retained = view.run_scroll.get();
    assert!(!view.apply_runs(parse_factory_runs(&tall_run())));
    assert_eq!(view.run_scroll.get(), retained);

    view.set_viewport_rows(6);
    let (_, _, max, _) = view.run_scroll_geometry(&theme, 90);
    assert!(matches!(view.run_scroll.get(), RunScroll::Offset(offset) if offset <= max));

    assert_eq!(view.handle_key("ctrl+x", &kb), FactoryViewAction::None);
    let armed_offset = view.run_scroll.get();
    view.scroll_by(3);
    assert!(view.armed.is_none());
    assert_eq!(view.run_scroll.get(), armed_offset);
    view.scroll_by(3);
    assert_ne!(view.run_scroll.get(), armed_offset);
}

#[test]
fn node_wheel_delegation_does_not_change_the_suspended_run_offset() {
    let mut view = mounted_run();
    let theme = theme();
    let kb = kb();
    let _ = view.render(&theme, 90, &kb);
    view.scroll_by(6);
    let suspended = view.run_scroll.get();
    let reply = json!({
        "state": {"instances": [{"entry": 0, "index": 0, "status": "running"}]},
        "entry": {"index": 0, "status": "running"},
        "instance": {"index": 0, "status": "running", "prompt": "start\n"},
    });
    let mut node = node::NodeView::parse_reply("run-abc12345", "stage-0", &reply).unwrap();
    node.merge_reply(&json!({"instance": {
        "index": 0,
        "status": "running",
        "prompt": format!("{}node-tail", "node line\n".repeat(80)),
    }}));
    view.node = Some(node);
    let _ = view.render(&theme, 90, &kb);

    view.scroll_by(3);
    let node = view.node.as_ref().unwrap();
    assert!(node.scroll > 0);
    assert_eq!(view.run_scroll.get(), suspended);
}
