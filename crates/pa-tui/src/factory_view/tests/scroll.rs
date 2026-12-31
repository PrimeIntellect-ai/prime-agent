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
fn unchanged_viewport_does_not_rebuild_run_geometry_before_render() {
    let mut view = mounted_run();
    let theme = theme();
    let kb = kb();
    let _ = view.render(&theme, 90, &kb);
    RUN_SCROLL_GEOMETRY_BUILDS.with(|count| count.set(0));

    view.set_viewport_rows(8);
    let _ = view.render(&theme, 90, &kb);

    assert_eq!(
        RUN_SCROLL_GEOMETRY_BUILDS.with(Cell::get),
        1,
        "an unchanged frame budget builds geometry only for rendering"
    );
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
    view.scroll_to_edge(ScrollEdge::Bottom);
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
fn run_scroll_clamps_when_the_viewport_grows_from_the_bottom() {
    let mut view = mounted_run();
    let theme = theme();
    let kb = kb();
    let _ = view.render(&theme, 90, &kb);
    let (_, _, old_max, _) = view.run_scroll_geometry(&theme, 90);
    assert!(old_max > 0);

    view.scroll_to_edge(ScrollEdge::Bottom);
    assert_eq!(view.run_scroll.get(), RunScroll::Offset(old_max));
    view.set_viewport_rows(200);

    let (_, _, new_max, _) = view.run_scroll_geometry(&theme, 90);
    assert!(new_max < old_max);
    assert_eq!(view.run_scroll.get(), RunScroll::Offset(new_max));
}

#[test]
fn focused_run_change_resets_manual_run_scroll() {
    let mut view = mounted_run();
    let theme = theme();
    let kb = kb();
    let _ = view.render(&theme, 90, &kb);
    view.scroll_by(6);
    assert_eq!(view.run_scroll.get(), RunScroll::Offset(6));

    let mut next_run = view.runs[0].clone();
    next_run.run_id = "run-second".to_string();
    let _ = view.apply_runs(vec![next_run]);

    assert_eq!(
        view.focused_run().map(|run| run.run_id.as_str()),
        Some("run-second")
    );
    assert_eq!(view.run_scroll.get(), RunScroll::FollowSelection);
}

#[test]
fn run_wheel_starts_from_the_selected_row_follow_offset() {
    let mut view = mounted_run();
    let theme = theme();
    let kb = kb();
    let _ = view.render(&theme, 90, &kb);
    view.select(FactoryRow {
        run_id: "run-abc12345".to_string(),
        state_id: Some("stage-10".to_string()),
    });
    let (_, follow_start, max, _) = view.run_scroll_geometry(&theme, 90);
    assert!(follow_start > 0 && follow_start < max);

    view.scroll_by(3);

    assert_eq!(view.run_scroll.get(), RunScroll::Offset(follow_start + 3));
}

#[test]
fn clamped_run_arrows_restore_selection_following() {
    let mut view = mounted_run();
    let theme = theme();
    let kb = kb();
    let _ = view.render(&theme, 90, &kb);
    let header = view.selected_row().cloned();
    assert_eq!(view.handle_key("end", &kb), FactoryViewAction::None);
    assert!(matches!(view.run_scroll.get(), RunScroll::Offset(offset) if offset > 0));

    assert_eq!(view.handle_key("up", &kb), FactoryViewAction::None);
    assert_eq!(view.selected_row(), header.as_ref());
    assert_eq!(view.run_scroll.get(), RunScroll::FollowSelection);

    view.select(FactoryRow {
        run_id: "run-abc12345".to_string(),
        state_id: Some("stage-19".to_string()),
    });
    assert_eq!(view.handle_key("home", &kb), FactoryViewAction::None);
    assert_eq!(view.run_scroll.get(), RunScroll::Offset(0));

    assert_eq!(view.handle_key("down", &kb), FactoryViewAction::None);
    assert_eq!(
        view.selected_row().and_then(|row| row.state_id.as_deref()),
        Some("stage-19")
    );
    assert_eq!(view.run_scroll.get(), RunScroll::FollowSelection);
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
