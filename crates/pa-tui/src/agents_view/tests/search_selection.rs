use super::*;

fn search_roster() -> Vec<serde_json::Value> {
    let names = [
        "write docs",
        "gateway worker",
        "fix login bug",
        "deploy the gateway now",
        "refactor tests",
        "gateway",
    ];
    names
        .iter()
        .enumerate()
        .map(|(index, name)| {
            let n = index + 1;
            roster_entry(
                &format!("s{n}"),
                "idle",
                &serde_json::json!({
                    "sessionId": format!("s{n}"), "lifecycle": "live",
                    "activeSessionId": format!("s{n}-live"),
                    "sessionFile": format!("/x/s{n}.jsonl"),
                    "runtimeKind": "top-level",
                    "sessionName": name,
                    "messageCount": 2,
                    "rlmDepth": 0,
                    "lastActivityAt": format!("2025-01-{:02}T00:00:00.000Z", 7 - n),
                }),
            )
        })
        .collect()
}

fn type_query(mode: &mut AgentsViewMode, text: &str) {
    for ch in text.chars() {
        mode.handle_key(&ch.to_string());
    }
}

fn selected_title(mode: &AgentsViewMode) -> &str {
    &mode.rows[mode.selected].title
}

fn first_selectable(mode: &AgentsViewMode) -> usize {
    mode.rows
        .iter()
        .position(AgentsViewRow::selectable)
        .expect("a selectable row")
}

#[test]
fn typing_a_query_selects_the_top_hit() {
    let mut mode = fresh_mode(search_roster());
    mode.handle_key("end");
    assert_eq!(selected_title(&mode), "gateway");
    mode.handle_key("up");
    assert_eq!(selected_title(&mode), "refactor tests");
    for ch in "gateway".chars() {
        mode.handle_key(&ch.to_string());
        assert_eq!(
            mode.selected,
            first_selectable(&mode),
            "after {:?} the selection sits on the first hit",
            mode.query
        );
    }
    assert_eq!(mode.rows.len(), 3);
    assert_eq!(selected_title(&mode), "gateway");
    assert_eq!(
        mode.selected_identity.as_deref(),
        Some(mode.rows[mode.selected].identity.as_str()),
        "the carried identity follows the top hit"
    );
}

#[test]
fn a_matching_selection_still_moves_to_the_top_hit() {
    let mut mode = fresh_mode(search_roster());
    mode.handle_key("down");
    assert_eq!(selected_title(&mode), "gateway worker");
    type_query(&mut mode, "gateway");
    assert_eq!(selected_title(&mode), "gateway");
    mode.handle_key("down");
    assert_ne!(mode.selected, first_selectable(&mode));
    mode.handle_key("backspace");
    assert_eq!(mode.query, "gatewa");
    assert_eq!(mode.selected, first_selectable(&mode));
}

#[test]
fn ctrl_w_deletes_the_query_s_trailing_word() {
    let mut mode = fresh_mode(search_roster());
    type_query(&mut mode, "gateway worker");
    assert_eq!(mode.query, "gateway worker");
    mode.handle_key("ctrl+w");
    assert_eq!(mode.query, "gateway ");
    mode.handle_key("alt+backspace");
    assert_eq!(mode.query, "");
    mode.handle_key("ctrl+w");
    assert_eq!(mode.query, "");
    assert_eq!(
        mode.rows.len(),
        6,
        "every row returns with the cleared query"
    );
}

#[test]
fn ctrl_w_loses_only_the_trailing_word_run_in_a_dotted_query() {
    let mut mode = fresh_mode(search_roster());
    type_query(&mut mode, "error.rs");
    assert_eq!(mode.query, "error.rs");
    mode.handle_key("ctrl+w");
    assert_eq!(mode.query, "error.");
    mode.handle_key("ctrl+w");
    assert_eq!(mode.query, "error");
    mode.handle_key("ctrl+w");
    assert_eq!(mode.query, "");
}

#[test]
fn clearing_the_query_restores_the_pre_search_selection() {
    for clear in ["backspace", "ctrl+u", "escape"] {
        let mut mode = fresh_mode(search_roster());
        mode.handle_key("down");
        mode.handle_key("down");
        assert_eq!(selected_title(&mode), "fix login bug");
        type_query(&mut mode, "gate");
        assert_eq!(mode.selected, first_selectable(&mode));
        if clear == "backspace" {
            for _ in 0..4 {
                mode.handle_key("backspace");
            }
        } else {
            mode.handle_key(clear);
        }
        assert!(mode.query.is_empty(), "{clear} clears the query");
        assert_eq!(selected_title(&mode), "fix login bug", "{clear}");
        assert_eq!(
            mode.selected_identity.as_deref(),
            Some(mode.rows[mode.selected].identity.as_str()),
        );
    }
}

#[test]
fn a_pick_made_while_searching_survives_the_clear() {
    let mut mode = fresh_mode(search_roster());
    type_query(&mut mode, "gateway");
    mode.handle_key("down");
    let picked = selected_title(&mode).to_string();
    assert_ne!(picked, "gateway");
    mode.handle_key("ctrl+u");
    assert_eq!(selected_title(&mode), picked);
}

#[test]
fn clearing_after_the_pre_search_session_left_selects_the_top() {
    let mut mode = fresh_mode(search_roster());
    mode.handle_key("end");
    mode.handle_key("up");
    assert_eq!(selected_title(&mode), "refactor tests");
    type_query(&mut mode, "gate");
    mode.apply_roster_update(Vec::new(), vec!["s5".to_string()], false);
    mode.handle_key("escape");
    assert!(mode.query.is_empty());
    assert_eq!(mode.selected, first_selectable(&mode));
    assert_eq!(selected_title(&mode), "write docs");
}
