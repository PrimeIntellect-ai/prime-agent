use super::*;

fn origin_roster() -> Vec<serde_json::Value> {
    vec![
        roster_entry("p", "idle", &parent_summary("p")),
        roster_entry("c", "running", &child_summary("c", "p", "worker one")),
    ]
}

#[test]
fn escape_from_a_chat_opened_picker_reopens_the_originating_session() {
    let mut mode = mode_with_origin(Some("p-live"), origin_roster());
    mode.handle_key("escape");
    assert!(!mode.running, "the picker closed");
    assert_eq!(
        mode.opened,
        Some(OpenedRow {
            selection: SessionSelection::Attach("p-live".to_string()),
            expanded_ancestors: Vec::new(),
            selected_row_identity: "file:/x/p.jsonl".to_string(),
            selected_key: SelectionKey {
                session_id: Some("p".to_string()),
                active_session_id: Some("p-live".to_string()),
            },
            rlm_depth: Some(0),
            has_children: true,
            status_message: None,
            cwd: None,
            panel: None,
        }),
        "Escape reopens the chat that opened the picker, not the highlighted row"
    );
    assert!(
        !mode.scope_back && !mode.scope_popped && !mode.scope_dropped,
        "the origin return is not a scope navigation"
    );
}

#[test]
fn escape_from_a_startup_picker_without_an_origin_exits() {
    let mut mode = mode_with_origin(None, origin_roster());
    mode.handle_key("escape");
    assert!(!mode.running, "the startup picker exits cleanly");
    assert!(mode.opened.is_none(), "no session is opened");
}

#[test]
fn escape_with_a_query_clears_the_query_and_keeps_the_picker_open() {
    let mut mode = mode_with_origin(Some("p-live"), origin_roster());
    for ch in "work".chars() {
        mode.handle_key(&ch.to_string());
    }
    assert_eq!(mode.query, "work");
    mode.handle_key("escape");
    assert!(mode.running, "the first Escape only clears the query");
    assert!(mode.opened.is_none());
    assert_eq!(mode.query, "");
    mode.handle_key("escape");
    assert!(!mode.running);
    assert_eq!(
        mode.opened.as_ref().map(|opened| &opened.selection),
        Some(&SessionSelection::Attach("p-live".to_string())),
        "the second Escape returns to the originating session"
    );
}

#[test]
fn explicit_exit_still_exits_from_a_chat_opened_picker() {
    let mut mode = mode_with_origin(Some("p-live"), origin_roster());
    mode.handle_key("ctrl+d");
    assert!(!mode.running, "the explicit exit command exits");
    assert!(mode.opened.is_none(), "the exit does not reopen a session");
}

#[test]
fn scoped_escape_returns_to_the_scope_root_even_with_an_origin() {
    let mut mode = scoped_mode(None, origin_roster());
    mode.options.origin_active_session_id = Some("c-live".to_string());
    mode.handle_key("escape");
    assert_eq!(
        mode.opened.as_ref().map(|opened| &opened.selection),
        Some(&SessionSelection::Attach("p-live".to_string())),
        "the scoped Escape still returns to the scope root's chat"
    );
    assert!(mode.scope_back && !mode.scope_popped);
}
