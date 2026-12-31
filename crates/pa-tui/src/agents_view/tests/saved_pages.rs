use super::*;

fn more() -> Option<SavedMore> {
    Some(SavedMore {
        cursor: "page-two".to_string(),
        remaining: 1,
    })
}

#[test]
fn an_empty_saved_page_waits_for_navigation_or_search() {
    let mut mode = mode_with_anchor(None, Vec::new());
    mode.apply_saved_loaded(Vec::new());
    mode.rebuild_rows();
    mode.finish_saved_page(more());
    assert!(
        mode.next_saved_fetch().is_none(),
        "an empty frame must not drain the store automatically"
    );
    mode.handle_key("down");
    let request = mode
        .next_saved_fetch()
        .expect("the scroll fetches the next page");
    assert_eq!(request.cursor.as_deref(), Some("page-two"));
    assert_eq!(request.limit, Some(SAVED_CATALOG_PAGE_FILES));
    assert_eq!(request.include_passive_children, Some(false));
    assert!(request.root_session_file.is_none());
    mode.saved_page_requested = false;
    mode.query = "older".to_string();
    let request = mode
        .next_saved_fetch()
        .expect("the search drains the store");
    // Entering a query fires one full-passive fetch across every root so
    // the search's filter matches passive descendants too.
    assert!(request.cursor.is_none());
    assert!(request.limit.is_none());
    assert_eq!(request.include_passive_children, Some(true));
    // A second poll must not re-fire the walk while it is still in flight.
    assert!(mode.next_saved_fetch().is_none());
    mode.finish_full_passive_fetch(None);
    // Once the walk has drained the store, searches never re-fetch it.
    assert!(mode.next_saved_fetch().is_none());
}

#[test]
fn a_saved_anchor_beyond_the_first_page_remains_pending_until_it_arrives() {
    let mut mode = mode_with_anchor(Some("older"), Vec::new());
    mode.apply_saved_loaded(vec![saved_catalog_row("/x/new.jsonl", "new", "newer")]);
    mode.rebuild_rows();
    mode.finish_saved_page(more());
    assert!(mode.anchor_selection_pending);
    mode.handle_key("enter");
    assert!(
        mode.opened.is_none(),
        "Enter cannot confirm the wrong row while the anchor is pending"
    );
    let request = mode
        .next_saved_fetch()
        .expect("the anchor drains the store");
    assert_eq!(request.cursor.as_deref(), Some("page-two"));
    assert_eq!(request.limit, Some(SAVED_CATALOG_PAGE_FILES));
    mode.upsert_saved(vec![saved_catalog_row("/x/older.jsonl", "older", "older")]);
    mode.rebuild_rows();
    mode.finish_saved_page(None);
    mode.handle_key("enter");
    assert_eq!(
        mode.opened.map(|row| row.selection),
        Some(SessionSelection::Resume(PathBuf::from("/x/older.jsonl")))
    );
}

#[test]
fn a_panel_anchored_outside_its_listed_subtree_does_not_page_the_catalog() {
    for anchor in ["p", "x"] {
        let mut mode = scoped_mode(
            Some(anchor),
            vec![
                roster_entry("p", "idle", &parent_summary("p")),
                roster_entry("c", "running", &child_summary("c", "p", "worker one")),
                roster_entry("x", "idle", &parent_summary("x")),
            ],
        );
        mode.finish_saved_page(more());
        assert!(!mode.anchor_selection_pending, "anchor {anchor}");
        assert!(mode.next_saved_fetch().is_none(), "anchor {anchor}");
    }
}

#[test]
fn a_panel_keeps_waiting_for_a_nested_anchor_whose_parent_has_not_loaded() {
    let mut mode = scoped_mode(
        Some("g"),
        vec![
            roster_entry("p", "idle", &parent_summary("p")),
            roster_entry("g", "running", &child_summary("g", "c", "grandchild")),
        ],
    );
    mode.finish_saved_page(more());
    assert!(mode.anchor_selection_pending);
    assert!(mode.next_saved_fetch().is_some());
    mode.roster.push(roster_entry(
        "c",
        "running",
        &child_summary("c", "p", "worker one"),
    ));
    mode.rebuild_rows();
    assert_eq!(mode.rows[mode.selected].summary["sessionId"], "g");
    assert!(!mode.anchor_selection_pending);
}

#[test]
fn a_carried_partial_catalog_keeps_waiting_for_a_missing_anchor() {
    let mut mode = mode_with_anchor(Some("older"), Vec::new());
    mode.apply_saved_loaded(vec![saved_catalog_row("/x/new.jsonl", "new", "newer")]);
    mode.rebuild_rows();
    mode.finish_saved_page(more());
    assert!(mode.saved_catalog_loaded);
    mode.settle_carried_anchor();
    assert!(
        mode.anchor_selection_pending,
        "a carried page is not the complete catalog"
    );
    assert!(mode.next_saved_fetch().is_some());
    mode.handle_key("enter");
    assert!(mode.opened.is_none());
    mode.finish_saved_page(None);
    mode.settle_carried_anchor();
    assert!(
        !mode.anchor_selection_pending,
        "an exhausted catalog settles a missing anchor"
    );
}

#[test]
fn a_failed_continuation_retries_from_its_cursor() {
    let mut mode = mode_with_anchor(None, Vec::new());
    mode.apply_saved_loaded(vec![saved_catalog_row("/x/new.jsonl", "new", "newer")]);
    mode.rebuild_rows();
    mode.finish_saved_page(more());
    // The continuation page fails (the loop's `SavedFailed` arm).
    mode.saved_fetch_failed = true;
    assert!(mode.next_saved_fetch().is_none());
    mode.handle_key("o");
    assert!(
        !mode.take_saved_fetch_rearm(),
        "the retry never refetches the first page over the loaded rows"
    );
    // Entering search pivots to the one-shot full-passive fetch so the
    // search filter matches passive descendants across every root; the
    // merge keeps the partially-loaded page-one rows (upsert).
    let request = mode
        .next_saved_fetch()
        .expect("the search fires a full-passive fetch");
    assert!(request.cursor.is_none());
    assert_eq!(request.include_passive_children, Some(true));
    assert!(request.root_session_file.is_none());
}
