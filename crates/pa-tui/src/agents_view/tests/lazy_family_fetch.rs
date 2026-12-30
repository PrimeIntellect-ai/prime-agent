//! Lazy family fetch and search's full-passive fetch guards for the
//! cold-start catalog path.
use super::*;

#[test]
fn expanding_a_collapsed_root_queues_a_targeted_fetch_and_dedupes() {
    let mut mode = mode_with_anchor(None, Vec::new());
    let row = saved_catalog_row("/x/root.jsonl", "root", "root chat");
    mode.apply_saved_loaded(vec![row]);
    // Pretend the daemon stamped a descendant; the TUI's expand arms the lazy fetch.
    mode.saved[0]
        .as_object_mut()
        .unwrap()
        .insert("descendantCount".to_string(), serde_json::json!(3));
    mode.rebuild_rows();
    let row = mode.rows[0].clone();
    mode.toggle_subagent_list(&row);
    assert_eq!(mode.lazy_root_fetches, vec!["/x/root.jsonl".to_string()]);
    // A second expand before the fetch returns must not queue a duplicate.
    mode.toggle_subagent_list(&row);
    mode.toggle_subagent_list(&row);
    assert_eq!(mode.lazy_root_fetches.len(), 1);
    let request = mode
        .next_saved_fetch()
        .expect("expanding fires a lazy family fetch");
    assert_eq!(request.root_session_file.as_deref(), Some("/x/root.jsonl"));
    assert!(request.cursor.is_none());
    assert!(request.limit.is_none());
    mode.finish_targeted_fetch("/x/root.jsonl");
    // Re-expanding a collapsed, already-loaded root must not re-queue.
    mode.toggle_subagent_list(&row);
    mode.toggle_subagent_list(&row);
    assert!(mode.lazy_root_fetches.is_empty());
}

#[test]
fn targeted_family_fetch_merges_children_without_wiping_roots_or_saved_more() {
    let mut mode = mode_with_anchor(None, Vec::new());
    mode.apply_saved_loaded(vec![
        saved_catalog_row("/x/a.jsonl", "a", "root A"),
        saved_catalog_row("/x/b.jsonl", "b", "root B"),
    ]);
    mode.finish_saved_page(Some(SavedMore {
        cursor: "page-two".to_string(),
        remaining: 1,
    }));
    assert_eq!(mode.saved.len(), 2);
    assert!(mode.saved_more.is_some());

    // Merge one root's passive descendants via upsert (what the loop does
    // on a targeted `SavedLoaded`): existing roots stay, pagination stays.
    let mut child = child_summary("c", "a", "A's subagent");
    child
        .as_object_mut()
        .unwrap()
        .insert("sessionFile".to_string(), serde_json::json!("/x/c.jsonl"));
    child.as_object_mut().unwrap().insert(
        "parentSessionPath".to_string(),
        serde_json::json!("/x/a.jsonl"),
    );
    mode.upsert_saved(vec![child]);
    // Mirror what the agents_view loop does after a successful
    // targeted response: record the root as loaded so a repeated expand
    // never re-fetches.
    mode.finish_targeted_fetch("/x/a.jsonl");
    assert_eq!(mode.saved.len(), 3, "the merge keeps the two roots");
    assert!(
        mode.saved_more.is_some(),
        "a targeted fetch must not clear the root pagination cursor"
    );
    // A second expand on the loaded root must not queue another fetch.
    mode.saved[0]
        .as_object_mut()
        .unwrap()
        .insert("descendantCount".to_string(), serde_json::json!(1));
    mode.rebuild_rows();
    let row = mode
        .rows
        .iter()
        .find(|row| {
            row.summary
                .get("sessionFile")
                .and_then(serde_json::Value::as_str)
                == Some("/x/a.jsonl")
        })
        .cloned()
        .expect("the root row is selectable");
    mode.toggle_subagent_list(&row);
    assert!(mode.lazy_root_fetches.is_empty());
}

#[test]
fn entering_search_fires_one_full_passive_fetch_whether_or_not_more_is_some() {
    for seed_more in [
        None,
        Some(SavedMore {
            cursor: "page-two".to_string(),
            remaining: 1,
        }),
    ] {
        let mut mode = mode_with_anchor(None, Vec::new());
        mode.apply_saved_loaded(vec![saved_catalog_row("/x/a.jsonl", "a", "root A")]);
        mode.finish_saved_page(seed_more.clone());
        mode.query = "subagent".to_string();
        let request = mode
            .next_saved_fetch()
            .expect("search entry fires the full-passive fetch");
        assert!(
            request.cursor.is_none(),
            "the full-passive fetch starts from the beginning (seed_more_is_some={})",
            seed_more.is_some()
        );
        assert!(request.limit.is_none());
        assert_eq!(request.include_passive_children, Some(true));
        assert!(request.root_session_file.is_none());
        // A second poll while the first fetch is still in flight must not re-fire.
        assert!(mode.next_saved_fetch().is_none());
        mode.finish_full_passive_fetch(None);
        // After the full-passive walk drains, the search never re-fetches
        // (and any queued lazy root fetch is absorbed into the global
        // "all passive loaded" marker).
        assert!(mode.next_saved_fetch().is_none());
        assert!(
            mode.saved_catalog_loaded,
            "successful FullPassive fetch must mark the saved catalog loaded"
        );
    }
}

#[test]
fn targeted_fetch_clears_stamped_descendant_count_so_deleted_children_recount() {
    let mut mode = mode_with_anchor(None, Vec::new());
    let mut row = saved_catalog_row("/x/a.jsonl", "a", "root A");
    row.as_object_mut()
        .unwrap()
        .insert("descendantCount".to_string(), serde_json::json!(3));
    mode.apply_saved_loaded(vec![row]);
    mode.rebuild_rows();
    assert_eq!(mode.rows[0].descendant_count, 3);

    // Targeted fetch returns empty (children deleted): clearing the daemon's
    // pre-load stamp lets compute_rollups settle to the true count (0).
    mode.finish_targeted_fetch("/x/a.jsonl");
    mode.rebuild_rows();
    assert_eq!(mode.rows[0].descendant_count, 0);
}

#[test]
fn pending_shell_open_retries_after_full_passive_fetch_failure() {
    let mut mode = mode_with_anchor(None, Vec::new());
    mode.apply_saved_loaded(vec![saved_catalog_row("/x/a.jsonl", "a", "root A")]);
    mode.full_passive_fetch_failed = true;
    mode.pending_shell_open = Some("sh-1".to_string());
    let req = mode
        .next_saved_fetch()
        .expect("explicit pending shell open must retry after a prior FullPassive failure");
    assert_eq!(req.include_passive_children, Some(true));
    assert!(req.cursor.is_none());
}

#[test]
fn targeted_fetch_clears_stamped_count_for_resident_root_with_alias_path() {
    let mut mode = mode_with_anchor(None, Vec::new());
    let mut saved = saved_catalog_row("/real/sessions/root.jsonl", "root-id", "root");
    saved
        .as_object_mut()
        .unwrap()
        .insert("descendantCount".to_string(), serde_json::json!(2));
    mode.apply_saved_loaded(vec![saved]);
    // Live resident row points at the same session via a differently spelled alias path.
    mode.roster = vec![serde_json::json!({
        "activeSessionId": "live-root",
        "sessionId": "root-id",
        "sessionFile": "/alias/sessions/root.jsonl",
        "sessionName": "root",
        "status": "idle",
        "cwd": "/x",
        "rlmDepth": 0,
    })];
    mode.rebuild_rows();
    assert_eq!(mode.rows[0].descendant_count, 2);

    mode.finish_targeted_fetch("/alias/sessions/root.jsonl");
    mode.rebuild_rows();
    assert_eq!(
        mode.rows[0].descendant_count, 0,
        "clearing by resident sessionId must drop the stale stamp even when paths differ"
    );
}
