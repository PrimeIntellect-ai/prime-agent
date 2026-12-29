//! The session-store unit battery: the store lifecycle, the bounded header readers, the
//! attribution folds, the wire shapes, and the resumable scan.

use super::*;
use serde_json::json;

fn temp_dir() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("pa-daemon-test-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// The captured-attribution fixture: real devbox session rows (content sanitized,
/// cwd/repoUrl neutralized; ids, timestamps, and usage verbatim).
fn captured_attribution_fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/attribution-fold-captured.jsonl")
}

#[test]
fn bounded_header_matches_the_line_read() {
    let dir = temp_dir();
    let mut session = SessionFile::create("/repo", None, 0);
    session.append_message(&json!({"role": "user", "content": "hi", "timestamp": 1u64}));
    let path = dir.join(session_file_name(session.session_id()));
    session.set_path(path.clone());
    session.rewrite().unwrap();
    assert_eq!(
        read_session_header_bounded(&path),
        read_session_header(&path)
    );
    assert!(is_valid_session_file(&path));
}

#[cfg(unix)]
#[test]
fn rewrite_keeps_the_transcript_owner_only() {
    let dir = temp_dir();
    let mut session = SessionFile::create("/repo", None, 0);
    let path = dir.join(session_file_name(session.session_id()));
    session.set_path(path.clone());
    session.rewrite().unwrap();
    let mode = pa_core::platform::perms::file_mode(&path).unwrap();
    assert_eq!(mode & 0o077, 0, "transcript mode {mode:o}");
}

#[test]
fn bounded_header_rejects_a_non_json_first_line() {
    let dir = temp_dir();
    let path = dir.join("bad.jsonl");
    fs::write(&path, "truncated junk without json\n").unwrap();
    assert_eq!(read_session_header_bounded(&path), None);
    assert!(!is_valid_session_file(&path));
}

#[test]
fn bounded_header_refuses_an_over_long_first_line() {
    let dir = temp_dir();
    // A cwd long enough to push the serialized header past the 512-byte
    // bound: the bounded read judges nothing; the line read still does.
    let mut session = SessionFile::create(&format!("/repo/{}", "x".repeat(600)), None, 0);
    let path = dir.join(session_file_name(session.session_id()));
    session.set_path(path.clone());
    session.rewrite().unwrap();
    assert_eq!(read_session_header_bounded(&path), None);
    assert!(read_session_header(&path).is_some());
}

#[test]
fn bounded_header_reads_an_unterminated_first_line() {
    let dir = temp_dir();
    let mut session = SessionFile::create("/repo", None, 0);
    let path = dir.join(session_file_name(session.session_id()));
    session.set_path(path.clone());
    session.rewrite().unwrap();
    let header_line = fs::read_to_string(&path).unwrap();
    fs::write(&path, header_line.trim_end()).unwrap();
    assert_eq!(
        read_session_header_bounded(&path),
        read_session_header(&path)
    );
}

#[test]
fn bounded_header_strips_a_crlf_line_return() {
    let dir = temp_dir();
    let mut session = SessionFile::create("/repo", None, 0);
    let path = dir.join(session_file_name(session.session_id()));
    session.set_path(path.clone());
    session.rewrite().unwrap();
    let header_line = fs::read_to_string(&path).unwrap();
    fs::write(&path, format!("{}\r\n", header_line.trim_end())).unwrap();
    assert_eq!(
        read_session_header_bounded(&path),
        read_session_header(&path)
    );
}

#[test]
fn bounded_header_treats_an_empty_file_as_headerless() {
    let dir = temp_dir();
    let path = dir.join("empty.jsonl");
    fs::write(&path, "").unwrap();
    assert_eq!(read_session_header_bounded(&path), None);
    assert!(!is_valid_session_file(&path));
}

#[test]
fn open_folds_captured_child_usage_attributions() {
    let store = SessionFile::open(&captured_attribution_fixture()).unwrap();
    // The raw file row: input 2690 / totalTokens 23032 / cost $0. The last
    // attribution's cumulative aggregate replaces it: input 52898 /
    // totalTokens 23032 (unchanged) / cost $0.0089957. Six entries fold once, never sum.
    let assistant = store.entry("4f61089a").expect("captured target row");
    let usage = &assistant.fields["message"]["usage"];
    assert_eq!(usage["input"], json!(52898));
    assert_eq!(usage["output"], json!(5863));
    assert_eq!(usage["cacheRead"], json!(18560));
    assert_eq!(usage["cacheWrite"], json!(0));
    assert_eq!(usage["totalTokens"], json!(23032));
    assert_eq!(usage["cost"]["total"].as_f64(), Some(0.008_995_7));
}

#[test]
fn append_entry_folds_a_live_child_usage_attribution() {
    let mut store = SessionFile::create("/tmp", None, 0);
    store.append_message(&json!({"role": "user", "content": "hi", "timestamp": 1u64}));
    let assistant = store.append_message(&json!({
        "role": "assistant", "content": "hello", "provider": "p", "model": "m",
        "timestamp": 2u64,
        "usage": {"input": 10, "output": 2, "cacheRead": 0, "cacheWrite": 0,
                  "totalTokens": 12,
                  "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0}},
    }));
    store.append_entry(
            "child_usage_attributed",
            json!({
                "targetId": assistant,
                "origin": "spawn_task",
                "childUsage": {"input": 5, "output": 1, "cacheRead": 0, "cacheWrite": 0,
                               "totalTokens": 6,
                               "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0.01}},
                "aggregateUsage": {"input": 15, "output": 3, "cacheRead": 0, "cacheWrite": 0,
                                   "totalTokens": 12,
                                   "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0.01}},
            }),
        );
    // The live seam folds without a reopen.
    let row = store.entry(&assistant).unwrap();
    assert_eq!(row.fields["message"]["usage"]["input"], json!(15));
    assert_eq!(row.fields["message"]["usage"]["output"], json!(3));
    assert_eq!(row.fields["message"]["usage"]["totalTokens"], json!(12));
    assert_eq!(
        row.fields["message"]["usage"]["cost"]["total"].as_f64(),
        Some(0.01)
    );
}

#[test]
fn a_malformed_aggregate_does_not_zero_the_target_row() {
    let mut store = SessionFile::create("/tmp", None, 0);
    store.append_message(&json!({"role": "user", "content": "hi", "timestamp": 1u64}));
    let assistant = store.append_message(&json!({
        "role": "assistant", "content": "hello", "provider": "p", "model": "m",
        "timestamp": 2u64,
        "usage": {"input": 10, "output": 2, "cacheRead": 0, "cacheWrite": 0,
                  "totalTokens": 12,
                  "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0}},
    }));
    // A malformed aggregate (null / a scalar) must not overwrite the row's valid usage — the fold
    // skips it.
    store.append_entry(
        "child_usage_attributed",
        json!({"targetId": assistant, "origin": "spawn_task", "aggregateUsage": null}),
    );
    store.append_entry(
        "child_usage_attributed",
        json!({"targetId": assistant, "origin": "direct_user", "aggregateUsage": 42}),
    );
    let row = store.entry(&assistant).unwrap();
    assert_eq!(row.fields["message"]["usage"]["input"], json!(10));
    assert_eq!(row.fields["message"]["usage"]["totalTokens"], json!(12));
}

/// The end-of-load fold installs the newest cumulative aggregate (TS in-process fold parity).
#[test]
fn the_depth_two_chain_reports_the_folded_aggregate() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("depth-two.jsonl");
    let row = |id: &str, parent: Option<&str>, message: Value| {
        json!({
            "type": "message", "id": id, "parentId": parent,
            "timestamp": "2026-09-24T00:00:00.000Z",
            "message": message,
        })
        .to_string()
    };
    let assistant_usage = json!({
        "input": 1_000, "output": 40, "cacheRead": 0, "cacheWrite": 0,
        "totalTokens": 1_040,
        "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0.10 },
    });
    let kickoff = |id: &str, parent: Option<&str>| {
        json!({
            "type": "custom_message", "id": id, "parentId": parent,
            "timestamp": "2026-09-24T00:00:00.000Z",
            "customType": "agent_message",
            "content": "[task from parent]\n\ntask",
            "display": true,
            "details": { "id": "spawn:sub-1", "message": "task" },
        })
        .to_string()
    };
    let lines = [
            json!({"type": "session", "version": 3, "id": "child-s1", "timestamp": "2026-09-24T00:00:00.000Z", "cwd": "/tmp"}).to_string(),
            kickoff("c0", None),
            row(
                "a1",
                Some("c0"),
                json!({
                    "role": "assistant",
                    "provider": "prime-inference", "model": "internal/glm-5.3-fast",
                    "content": [{ "type": "text", "text": "hi" }],
                    "stopReason": "stop",
                    "usage": assistant_usage,
                }),
            ),
            // The grandchild's attribution into the child's spawning row: the cumulative aggregate
            // the fold installs at load.
            json!({
                "type": "child_usage_attributed", "id": "attr1", "parentId": "a1",
                "timestamp": "2026-09-24T00:00:01.000Z",
                "targetId": "a1", "origin": "spawn_task",
                "childUsage": { "input": 500, "output": 10, "cacheRead": 0, "cacheWrite": 0,
                                "totalTokens": 510,
                                "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0.05 } },
                "aggregateUsage": { "input": 1_500, "output": 50, "cacheRead": 0, "cacheWrite": 0,
                                    "totalTokens": 1_040,
                                    "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0.15 } },
            })
            .to_string(),
        ];
    std::fs::write(&path, lines.join("\n")).unwrap();
    let store = SessionFile::open(&path).unwrap();
    let folded = store.entry("a1").expect("the target row");
    assert_eq!(
        folded.fields["message"]["usage"]["input"],
        json!(1_500),
        "the end-of-load fold installed the cumulative aggregate"
    );
}

/// The Anthropic subscription warning's once-per-session-lifecycle gate
/// (operator directive 2026-09-29): [`SessionFile::mark_anthropic_warning_shown`]
/// persists the marker row durably, the live flag flips, and BOTH reopen
/// paths (the full [`SessionFile::open`] and the windowed
/// [`SessionFile::open_windowed`]) hydrate the gate from the file — the
/// reattach/resume contract: a session that warned once never warns again
/// however it reopens. A fresh session serves the gate closed.
#[test]
fn marking_the_warning_persists_and_both_reopens_hydrate_it() {
    let dir = temp_dir();
    let mut session = SessionFile::create("/repo", None, 0);
    session.append_message(&json!({"role": "user", "content": "hi", "timestamp": 1u64}));
    let path = dir.join(session_file_name(session.session_id()));
    session.set_path(path.clone());
    session.rewrite().unwrap();
    assert!(
        !session.anthropic_warning_shown(),
        "an unmarked session serves the gate closed"
    );

    session.mark_anthropic_warning_shown().unwrap();
    assert!(
        session.anthropic_warning_shown(),
        "the live flag flipped with the mark"
    );

    // The durable row: the exact custom entry the lifecycle reads back.
    let text = fs::read_to_string(&path).unwrap();
    assert!(
        text.contains("\"customType\":\"anthropic_subscription_warning_shown\""),
        "the marker row reached the session file: {text}"
    );

    // The full reopen (a plain resume) and the windowed reopen (the
    // create-over-file replay of a long session) both hydrate the gate.
    let reopened = SessionFile::open(&path).unwrap();
    assert!(reopened.anthropic_warning_shown());
    let windowed = SessionFile::open_windowed(&path).unwrap();
    assert!(windowed.anthropic_warning_shown());

    // A session that never warned stays closed through both opens.
    let mut fresh = SessionFile::create("/repo", None, 0);
    let fresh_path = dir.join(session_file_name(fresh.session_id()));
    fresh.set_path(fresh_path.clone());
    fresh.rewrite().unwrap();
    assert!(!SessionFile::open(&fresh_path)
        .unwrap()
        .anthropic_warning_shown());
    assert!(!SessionFile::open_windowed(&fresh_path)
        .unwrap()
        .anthropic_warning_shown());
}

/// The bots' round on the full open (the PR's Medium): the gate rides
/// the ACTIVE branch — a marker on an abandoned or sibling branch must
/// never suppress the warning for the open leaf. The windowed walk
/// already followed the active chain; the full open's all-entries scan
/// disagreed, so the two reopen paths answered differently on the same
/// file (and `install_full_history` could overwrite the windowed
/// answer with the full scan's).
#[test]
fn an_off_branch_marker_never_hydrates_the_full_open_gate() {
    let dir = temp_dir();
    let row = |id: &str, parent: Option<&str>, message: Value| {
        json!({
            "type": "message", "id": id, "parentId": parent,
            "timestamp": "2026-09-30T00:00:00.000Z",
            "message": message,
        })
        .to_string()
    };
    let marker = |id: &str, parent: &str| {
        json!({
            "type": "custom", "id": id, "parentId": parent,
            "timestamp": "2026-09-30T00:00:01.000Z",
            "customType": "anthropic_subscription_warning_shown",
            "data": { "shown": true },
        })
        .to_string()
    };
    let header = |id: &str| {
        json!({"type": "session", "version": 3, "id": id, "timestamp": "2026-09-30T00:00:00.000Z", "cwd": "/tmp"}).to_string()
    };

    // The marker hangs off u1 as a SIBLING of the live branch: the open
    // leaf (the last row, b1) walks u1 -> header and never meets it.
    let path = dir.join("off-branch-marker.jsonl");
    std::fs::write(
        &path,
        [
            header("off-1"),
            row("u1", None, json!({"role": "user", "content": "hi"})),
            marker("m1", "u1"),
            row(
                "b1",
                Some("u1"),
                json!({"role": "user", "content": "the sibling turn"}),
            ),
        ]
        .join("\n"),
    )
    .unwrap();
    assert!(
        !SessionFile::open(&path).unwrap().anthropic_warning_shown(),
        "an off-branch marker never hydrates the full open's gate"
    );
    assert!(
        !SessionFile::open_windowed(&path)
            .unwrap()
            .anthropic_warning_shown(),
        "the windowed walk agrees: the active chain carries no marker"
    );

    // The same marker ON the active branch answers open — the sibling
    // branch's rows stay irrelevant.
    let path_on = dir.join("on-branch-marker.jsonl");
    std::fs::write(
        &path_on,
        [
            header("on-1"),
            row("u1", None, json!({"role": "user", "content": "hi"})),
            marker("m1", "u1"),
            row(
                "b1",
                Some("m1"),
                json!({"role": "user", "content": "after the marker"}),
            ),
        ]
        .join("\n"),
    )
    .unwrap();
    assert!(SessionFile::open(&path_on)
        .unwrap()
        .anthropic_warning_shown());
    assert!(SessionFile::open_windowed(&path_on)
        .unwrap()
        .anthropic_warning_shown());
}

#[test]
fn creates_and_loads_a_session() {
    let dir = temp_dir();
    let mut session = SessionFile::create("/tmp", None, 0);
    let path = dir.join(session_file_name(session.session_id()));
    session.set_path(path.clone());
    session.append_session_state("active");
    session.append_message(&json!({"role": "user", "content": "hi", "timestamp": 1u64}));
    session.append_message(&json!({"role": "assistant", "content": "hello", "provider": "p", "model": "m", "timestamp": 2u64}));
    session.rewrite().unwrap();

    let loaded = SessionFile::open(&path).unwrap();
    assert_eq!(loaded.session_id(), session.session_id());
    assert_eq!(loaded.message_count(), 2);
    assert_eq!(loaded.state().as_deref(), Some("active"));
    let messages = loaded.messages();
    assert_eq!(messages.len(), 2);
    assert_eq!(crate::types::message_text(&messages[0]), "hi");

    let info = read_session_info(&path).unwrap();
    assert_eq!(info.message_count, 2);
    assert_eq!(info.first_message, "hi");
    assert_eq!(
        info.model.as_ref().map(|(p, m)| (p.as_str(), m.as_str())),
        Some(("p", "m"))
    );
    let _ = fs::remove_dir_all(&dir);
}

/// A cyclic file would otherwise hang the create's blocking task.
#[test]
fn a_cyclic_parent_chain_terminates_the_branch_walk() {
    let mut session = SessionFile::create("/tmp", None, 0);
    session.append_message(&json!({"role": "user", "content": "a", "timestamp": 1u64}));
    session.append_message(&json!({"role": "user", "content": "b", "timestamp": 2u64}));
    let first = session.entries[0].id.clone();
    let second = session.entries[1].id.clone();
    session.entries[0].parent_id = Some(second);
    session.entries[1].parent_id = Some(first);
    let branch = session.branch();
    assert!(
        branch.len() <= 2,
        "the cyclic walk terminates: {:?}",
        branch
            .iter()
            .map(|entry| entry.id.as_str())
            .collect::<Vec<_>>()
    );
    // The root-to-leaf typed walk (the restore's reader) terminates too.
    let typed = session.branch_file_entries();
    assert!(typed.len() <= 2, "branch_file_entries terminates");
}

/// A malformed or empty level never replaces a prior good one.
#[test]
fn scan_keeps_the_latest_persisted_thinking_level() {
    let dir = temp_dir();
    let mut session = SessionFile::create("/tmp", None, 0);
    let path = dir.join(session_file_name(session.session_id()));
    session.set_path(path.clone());
    session.append_thinking_level_change("medium");
    session.append_thinking_level_change("high");
    session.rewrite().unwrap();
    let info = read_session_info(&path).unwrap();
    assert_eq!(info.thinking_level.as_deref(), Some("high"));
    let _ = fs::remove_dir_all(&dir);
}

/// The in-memory index only adopts entries the file accepted.
#[test]
fn failed_persist_keeps_the_store_walkable() {
    let dir = temp_dir();
    let mut session = SessionFile::create("/tmp", None, 0);
    let file = dir.join(session_file_name(session.session_id()));
    session.set_path(file.clone());
    let first = session
        .persist_entry(
            "message",
            json!({ "message": { "role": "user", "content": "hi" } }),
        )
        .unwrap();
    let blocker = dir.join("blocked");
    fs::create_dir_all(&blocker).unwrap();
    session.set_path(blocker);
    assert!(session
        .persist_entry(
            "message",
            json!({ "message": { "role": "user", "content": "x" } })
        )
        .is_err());
    assert_eq!(
        session.entries().len(),
        1,
        "only the persisted entry stays indexed"
    );
    assert_eq!(session.leaf_id(), Some(first.as_str()));
    session.set_path(file.clone());
    let third = session
        .persist_entry(
            "message",
            json!({ "message": { "role": "user", "content": "again" } }),
        )
        .unwrap();
    // The reloaded file chains first -> third: the failed append added nothing, so the next one
    // chains from the last persisted entry.
    let loaded = SessionFile::open(&file).unwrap();
    let chain: Vec<&str> = loaded
        .branch()
        .iter()
        .map(|entry| entry.id.as_str())
        .collect();
    assert_eq!(chain, [first.as_str(), third.as_str()]);
    let _ = fs::remove_dir_all(&dir);
}

/// The replay's dedup predicate is the disclosure row's fields: the exact
/// row is recognized wherever it came from; a different disclosure stays distinct.
#[test]
fn declaration_stamped_entry_survives_reload_as_the_same_identity() {
    let dir = temp_dir();
    let mut session = SessionFile::create("/tmp", None, 0);
    let file = dir.join(session_file_name(session.session_id()));
    session.set_path(file.clone());
    let disclosure = json!({
        "customType": "compaction_outcome",
        "content": "Compaction cancelled",
        "display": true,
        "details": { "reason": "threshold", "outcome": "cancelled" },
    });
    let declared_at = "2026-09-23T06:00:00Z";
    session
        .persist_entry_at("custom_message", disclosure.clone(), declared_at)
        .unwrap();

    // The rebuilt transcript (a fresh open) holds the exact row: the replay's fields-only dedup
    // matches it, so the row is not appended twice.
    let loaded = SessionFile::open(&file).unwrap();
    let already_disclosed =
        |entry: &SessionEntry| entry.type_ == "custom_message" && entry.fields == disclosure;
    assert!(loaded.entries().iter().any(already_disclosed));

    // The worker's own abort arm carries the same fields under its own persist-time stamp:
    // still not a duplicate.
    let mut with_own_row = SessionFile::open(&file).unwrap();
    with_own_row
        .persist_entry("custom_message", disclosure.clone())
        .unwrap();
    assert!(with_own_row.entries().iter().any(already_disclosed));

    let failed = json!({
        "customType": "compaction_outcome",
        "content": "Compaction failed: Summarization failed",
        "display": true,
        "details": { "reason": "threshold", "outcome": "failed" },
    });
    assert!(!loaded
        .entries()
        .iter()
        .any(|entry| entry.type_ == "custom_message" && entry.fields == failed));
    let _ = fs::remove_dir_all(&dir);
}

/// The missing id was minted but never persisted, so the walk continues from the gap entry's
/// file predecessor (the writer's leaf at the time).
#[test]
fn branch_bridged_bridges_ghost_parent_gaps() {
    let dir = temp_dir();
    let path = dir.join("ghosted.jsonl");
    let content = [
            json!({"type": "session", "version": 3, "id": "s1", "timestamp": "2026-09-22T00:00:00.000Z", "cwd": "/tmp"}),
            json!({"type": "message", "id": "e1", "parentId": null, "timestamp": "2026-09-22T00:00:01.000Z", "message": {"role": "user", "content": "hi"}}),
            json!({"type": "session_state", "id": "e2", "parentId": "e1", "timestamp": "2026-09-22T00:00:02.000Z", "state": {"status": "active"}}),
            json!({"type": "message", "id": "e3", "parentId": "8b5f0d21", "timestamp": "2026-09-22T00:00:03.000Z", "message": {"role": "user", "content": "after the gap"}}),
            json!({"type": "message", "id": "e4", "parentId": "e3", "timestamp": "2026-09-22T00:00:04.000Z", "message": {"role": "assistant", "content": "ok"}}),
        ]
        .iter()
        .map(std::string::ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(&path, content).unwrap();
    let store = SessionFile::open(&path).unwrap();
    let strict: Vec<&str> = store
        .branch()
        .iter()
        .map(|entry| entry.id.as_str())
        .collect();
    assert_eq!(
        strict,
        ["e3", "e4"],
        "the strict walk truncates at the ghost"
    );
    let bridged: Vec<&str> = store
        .branch_bridged()
        .iter()
        .map(|entry| entry.id.as_str())
        .collect();
    assert_eq!(bridged, ["e1", "e2", "e3", "e4"]);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn branch_bridged_skips_abandoned_chains_after_a_persisted_branch_move() {
    let dir = temp_dir();
    let path = dir.join("moved.jsonl");
    let content = [
            json!({"type": "session", "version": 3, "id": "s1", "timestamp": "2026-09-22T00:00:00.000Z", "cwd": "/tmp"}),
            json!({"type": "message", "id": "e1", "parentId": null, "timestamp": "2026-09-22T00:00:01.000Z", "message": {"role": "user", "content": "root"}}),
            json!({"type": "message", "id": "e2", "parentId": "e1", "timestamp": "2026-09-22T00:00:02.000Z", "message": {"role": "user", "content": "abandoned a"}}),
            json!({"type": "message", "id": "e3", "parentId": "e2", "timestamp": "2026-09-22T00:00:03.000Z", "message": {"role": "user", "content": "abandoned b"}}),
            json!({"type": "branch_summary", "id": "m1", "parentId": "e1", "timestamp": "2026-09-22T00:00:04.000Z", "fromId": "e1", "summary": "moved back"}),
            json!({"type": "message", "id": "e4", "parentId": "8b5f0d21", "timestamp": "2026-09-22T00:00:05.000Z", "message": {"role": "user", "content": "after the move"}}),
        ]
        .iter()
        .map(std::string::ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(&path, content).unwrap();
    let store = SessionFile::open(&path).unwrap();
    let bridged: Vec<&str> = store
        .branch_bridged()
        .iter()
        .map(|entry| entry.id.as_str())
        .collect();
    assert_eq!(bridged, ["e1", "m1", "e4"]);
    let _ = fs::remove_dir_all(&dir);
}

/// Forked-off entries stay excluded; only a MISSING parent bridges.
#[test]
fn branch_bridged_matches_the_strict_walk_on_clean_files() {
    let dir = temp_dir();
    let path = dir.join("clean.jsonl");
    let content = [
            json!({"type": "session", "version": 3, "id": "s1", "timestamp": "2026-09-22T00:00:00.000Z", "cwd": "/tmp"}),
            json!({"type": "message", "id": "e1", "parentId": null, "timestamp": "2026-09-22T00:00:01.000Z", "message": {"role": "user", "content": "root"}}),
            json!({"type": "message", "id": "fork", "parentId": "e1", "timestamp": "2026-09-22T00:00:02.000Z", "message": {"role": "user", "content": "forked away"}}),
            json!({"type": "message", "id": "e2", "parentId": "e1", "timestamp": "2026-09-22T00:00:03.000Z", "message": {"role": "assistant", "content": "leaf chain"}}),
        ]
        .iter()
        .map(std::string::ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(&path, content).unwrap();
    let store = SessionFile::open(&path).unwrap();
    let strict: Vec<&str> = store
        .branch()
        .iter()
        .map(|entry| entry.id.as_str())
        .collect();
    let bridged: Vec<&str> = store
        .branch_bridged()
        .iter()
        .map(|entry| entry.id.as_str())
        .collect();
    assert_eq!(strict, bridged);
    assert_eq!(strict, ["e1", "e2"], "the fork stays off the leaf chain");
    let _ = fs::remove_dir_all(&dir);
}

/// Raw usage keyed by id, aggregates replacing raw blocks, child spend
/// subtracted — `session_usage`'s tests pin the fold, this pins the scan's wiring.
#[test]
fn scan_folds_the_saved_row_usage_summary() {
    let dir = temp_dir();
    let mut session = SessionFile::create("/tmp", None, 0);
    let path = dir.join(session_file_name(session.session_id()));
    session.set_path(path.clone());
    let assistant_id = session.append_message(&json!({
            "role": "assistant",
            "content": [{ "type": "text", "text": "run it" }],
            "provider": "p", "model": "m", "timestamp": 1u64,
            "usage": {
                "input": 100, "output": 10, "cacheRead": 20, "cacheWrite": 0,
                "totalTokens": 130,
                "cost": { "input": 0.0, "output": 0.5, "cacheRead": 0.0, "cacheWrite": 0.0, "total": 0.5 }
            }
        }));
    session.append_entry(
            "child_usage_attributed",
            json!({
                "targetId": assistant_id, "origin": "spawn_task",
                "childUsage": {
                    "input": 30, "output": 3, "cacheRead": 0, "cacheWrite": 0,
                    "totalTokens": 33,
                    "cost": { "input": 0.0, "output": 0.125, "cacheRead": 0.0, "cacheWrite": 0.0, "total": 0.125 }
                },
                "aggregateUsage": {
                    "input": 130, "output": 13, "cacheRead": 20, "cacheWrite": 0,
                    "totalTokens": 163,
                    "cost": { "input": 0.0, "output": 0.5, "cacheRead": 0.0, "cacheWrite": 0.0, "total": 0.5 }
                }
            }),
        );
    session.append_entry(
            "compaction",
            json!({
                "summary": "kept", "firstKeptEntryId": assistant_id, "tokensBefore": 100,
                "usage": {
                    "input": 50, "output": 5, "cacheRead": 0, "cacheWrite": 0,
                    "totalTokens": 55,
                    "cost": { "input": 0.0, "output": 0.25, "cacheRead": 0.0, "cacheWrite": 0.0, "total": 0.25 }
                }
            }),
        );
    session.rewrite().unwrap();

    let info = read_session_info(&path).unwrap();
    // Own: aggregate (150 in + 20 cache, 13 out, $0.5) + compaction
    // (50, 5, $0.25) - child (30, 3, $0.125).
    assert_eq!(
        info.usage,
        Some(crate::session_usage::SessionUsageSummary {
            input_tokens: 170,
            output_tokens: 15,
            cache_read_tokens: 20,
            cost: 0.625
        })
    );
    let _ = fs::remove_dir_all(&dir);
}

/// TS `JSON.parse` keeps the row, so every present field survives the partial block.
#[test]
fn scan_keeps_messages_with_partial_usage_objects() {
    let dir = temp_dir();
    let mut session = SessionFile::create("/tmp", None, 0);
    let path = dir.join(session_file_name(session.session_id()));
    session.set_path(path.clone());
    session.append_message(&json!({"role": "user", "content": "run it", "timestamp": 1u64}));
    session.append_message(&json!({
        "role": "assistant",
        "content": [{ "type": "text", "text": "done" }],
        "provider": "p", "model": "m", "timestamp": 2u64,
        "usage": { "input": 5, "output": 1, "totalTokens": 6 }
    }));
    session.rewrite().unwrap();

    let info = read_session_info(&path).unwrap();
    assert_eq!(info.message_count, 2);
    assert_eq!(info.model, Some(("p".to_string(), "m".to_string())));
    assert_eq!(
        info.usage,
        Some(crate::session_usage::SessionUsageSummary {
            input_tokens: 5,
            output_tokens: 1,
            cache_read_tokens: 0,
            cost: 0.0
        })
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn scan_omits_usage_without_billable_work() {
    let dir = temp_dir();
    let mut session = SessionFile::create("/tmp", None, 0);
    let path = dir.join(session_file_name(session.session_id()));
    session.set_path(path.clone());
    session.append_message(&json!({"role": "user", "content": "hi", "timestamp": 1u64}));
    session.rewrite().unwrap();

    let info = read_session_info(&path).unwrap();
    assert_eq!(info.usage, None);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn durable_first_kept_entry_id_pins_the_boundary_the_read_retains() {
    // The parity scenario the frame diff caught: the engine reports an id that
    // never exists in the file; the re-cut must pin the boundary `messages()`
    // recognizes, or the retained tail is lost.
    let mut session = SessionFile::create("/tmp", None, 0);
    session.append_message(&json!({"role": "user", "content": "first", "timestamp": 1u64}));
    let usage = json!({
        "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 0,
        "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0 }
    });
    let assistant = |text: String, timestamp: u64| {
        json!({
            "role": "assistant",
            "content": [{ "type": "text", "text": text }],
            "api": "faux", "provider": "p", "model": "m",
            "usage": usage, "stopReason": "stop", "timestamp": timestamp
        })
    };
    session.append_message(&assistant(format!("history {}", "word ".repeat(40)), 2u64));
    session.append_message(&json!({"role": "user", "content": "second turn", "timestamp": 3u64}));
    session.append_message(&assistant("second turn done".to_string(), 4u64));

    let durable_id = session.durable_first_kept_entry_id(5);
    // The cut keeps the whole second turn: its user message is the boundary (estimate: 4 + 2 >= 5
    // stops at the user entry).
    let kept = session
        .branch()
        .iter()
        .find(|entry| {
            entry.fields.get("message").and_then(|m| m.get("content"))
                == Some(&json!("second turn"))
        })
        .map(|entry| entry.id.clone())
        .expect("the second-turn user entry");
    assert_eq!(durable_id, Some(kept));

    let _ = session.persist_entry(
        "compaction",
        json!({ "summary": "the story", "firstKeptEntryId": durable_id, "tokensBefore": 12 }),
    );
    let messages = session.messages();
    // Wire order is summary-first (TS `buildSessionContext`); the retained messages follow.
    assert_eq!(messages.len(), 3);
    assert_eq!(messages[0].get("role"), Some(&json!("compactionSummary")));
    assert_eq!(crate::types::message_text(&messages[1]), "second turn");
    assert_eq!(crate::types::message_text(&messages[2]), "second turn done");
}

#[test]
fn entry_chain_links_parents() {
    let mut session = SessionFile::create("/tmp", None, 0);
    let a = session.append_entry("custom", json!({"customType": "x"}));
    let b = session.append_entry("custom", json!({"customType": "y"}));
    assert_eq!(
        session.entry(&b).unwrap().parent_id.as_deref(),
        Some(a.as_str())
    );
    assert_eq!(session.leaf_id(), Some(b.as_str()));
}

/// The id mint checks collisions against the maintained `by_id` index, not a rebuilt map.
#[test]
fn append_cost_does_not_grow_with_the_store() {
    let mut small = SessionFile::create("/tmp", None, 0);
    let mut large = SessionFile::create("/tmp", None, 0);
    for index in 0..30_000 {
        large.push_index(SessionEntry {
            type_: "custom".to_string(),
            id: format!("{index:08x}"),
            parent_id: None,
            timestamp: "2026-09-28T00:00:00.000Z".to_string(),
            fields: json!({}),
        });
    }
    // The fastest iteration per store, so a scheduler stall on one leg cannot flip the comparison.
    let mut small_fastest = std::time::Duration::MAX;
    let mut large_fastest = std::time::Duration::MAX;
    for _ in 0..500 {
        for (store, fastest) in [
            (&mut small, &mut small_fastest),
            (&mut large, &mut large_fastest),
        ] {
            let start = std::time::Instant::now();
            store.append_entry("custom", json!({}));
            store.persist_entry("custom", json!({})).unwrap();
            *fastest = (*fastest).min(start.elapsed());
        }
    }
    assert!(
        large_fastest < small_fastest * 10,
        "the fastest append on a 30k-entry store took {large_fastest:?}, on an empty store {small_fastest:?}"
    );
}

#[test]
fn skips_malformed_lines() {
    let dir = temp_dir();
    let path = dir.join("s.jsonl");
    fs::write(
            &path,
            format!(
                "{}\nnot json\n{}\n",
                json!({"type":"session","version":3,"id":"abc","timestamp":"t","cwd":"/x"}),
                json!({"type":"message","id":"aaaa1111","parentId":null,"timestamp":"t","message":{"role":"user","content":"hi"}})
            ),
        )
        .unwrap();
    let loaded = SessionFile::open(&path).unwrap();
    assert_eq!(loaded.message_count(), 1);
    let _ = fs::remove_dir_all(&dir);
}

/// The durable compaction row must byte-serialize in the TS key order
/// (verified against the TS binary's session file, battery run
/// 20260921T140248Z): type, id, parentId, timestamp, summary, firstKeptEntryId,
/// tokensBefore, details, fromHook, customInstructions?, usage, harnessDigest.
#[test]
fn durable_compaction_row_serializes_in_the_ts_key_order() {
    let entry = pa_types::session::CompactionEntry {
        summary: "pre-compaction reply 6".to_string(),
        first_kept_entry_id: "ebd5e444".to_string(),
        tokens_before: 110,
        details: Some(
            serde_json::to_value(
                &pa_core::session_engine::compaction_exec::CompactionDetails {
                    read_files: vec!["a.rs".to_string()],
                    modified_files: vec!["b.rs".to_string()],
                },
            )
            .unwrap(),
        ),
        from_hook: Some(false),
        custom_instructions: None,
        usage: Some(pa_types::ai::Usage {
            input: 20,
            output: 10,
            cache_read: 80,
            cache_write: 0,
            total_tokens: 110,
            cost: pa_types::ai::UsageCost::default(),
        }),
        harness_digest: Some("# Continual Harness State".to_string()),
        harness_state_fingerprint: None,
    };
    let fields = serde_json::to_value(&entry).unwrap();
    let mut session = SessionFile::create("/tmp", None, 0);
    session.append_entry("compaction", fields);
    let row = serde_json::to_string(session.entries.last().unwrap()).unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&row).unwrap();
    let keys: Vec<&str> = parsed
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        keys,
        vec![
            "type",
            "id",
            "parentId",
            "timestamp",
            "summary",
            "firstKeptEntryId",
            "tokensBefore",
            "details",
            "fromHook",
            "usage",
            "harnessDigest",
        ]
    );
    // The details block is the TS `readFiles`-first literal order, and usage keeps the TS
    // field order (input, output, cacheRead, cacheWrite, totalTokens, cost).
    let details = serde_json::to_string(parsed["details"].as_object().unwrap()).unwrap();
    assert_eq!(
        details,
        "{\"readFiles\":[\"a.rs\"],\"modifiedFiles\":[\"b.rs\"]}"
    );
    let usage: Vec<&str> = parsed["usage"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        usage,
        vec![
            "input",
            "output",
            "cacheRead",
            "cacheWrite",
            "totalTokens",
            "cost"
        ]
    );
}

#[test]
fn resume_tail_window_matches_the_rolling_reference() {
    let mut state = SessionScanState::fresh(SessionInfoGeneration {
        len: 0,
        dev: 0,
        ino: 0,
        mtime: 0,
        mtime_ns: 0,
        ctime: 0,
        ctime_ns: 0,
    });
    let mut reference = [b'\n'; SESSION_SCAN_RESUME_TAIL_BYTES];
    let rolling_reference = |tail: &mut [u8; SESSION_SCAN_RESUME_TAIL_BYTES], line: &[u8]| {
        let keep = SESSION_SCAN_RESUME_TAIL_BYTES - 1;
        let mut combined = Vec::with_capacity(SESSION_SCAN_RESUME_TAIL_BYTES + line.len() + 1);
        if line.len() >= keep {
            combined.extend_from_slice(&line[line.len() - keep..]);
        } else {
            combined.extend_from_slice(tail);
            combined.extend_from_slice(line);
        }
        combined.push(b'\n');
        let start = combined
            .len()
            .saturating_sub(SESSION_SCAN_RESUME_TAIL_BYTES);
        tail.copy_from_slice(&combined[start..]);
    };
    let lines: Vec<Vec<u8>> = [
        &b""[..],
        b"x",
        b"fourteen xx",
        &b"exactly fifteen"[..],
        b"sixteen bytes..",
        &b"a much longer line than the window will ever keep"[..],
        b"",
        "multibyte 世界未詠 line".as_bytes(),
        &b"final"[..],
    ]
    .into_iter()
    .map(<[u8]>::to_vec)
    .collect();
    for line in &lines {
        state.advance_tail(line);
        rolling_reference(&mut reference, line);
        assert_eq!(state.tail, reference, "line {line:?}");
    }
    // The prefix-intact read keeps proving resumes from the same bytes.
    assert_eq!(state.tail, reference);
}

#[test]
fn session_header_line_leads_with_the_type_tag() {
    let header = SessionHeader {
        version: Some(3),
        id: "abc".to_string(),
        timestamp: "t".to_string(),
        cwd: "/x".to_string(),
        parent_session: None,
        rlm_depth: Some(0),
        git: None,
        rest: serde_json::Map::new(),
    };
    let line = serde_json::to_string(&session_header_line(&header)).unwrap();
    assert!(line.starts_with("{\"type\":\"session\",\"version\":3,\"id\":\"abc\""));
}

#[cfg(unix)] // Windows uses the full reader rather than windowed hydration.
#[test]
fn hydrating_full_history_preserves_the_trace_controller() {
    let dir = temp_dir();
    let path = dir.join("trace-hydration.jsonl");
    let mut original = SessionFile::create(dir.to_str().unwrap(), None, 0);
    original.append_message(&json!({"role":"user", "content":"synthetic", "timestamp":1u64}));
    original.set_path(path.clone());
    original.rewrite().unwrap();
    let mut windowed = SessionFile::open_windowed(&path).unwrap();
    assert!(windowed.window.is_some());
    let (_, consent) = pa_core::agent_traces::ContinuousTraceUpload::load_settings(&dir, &dir);
    let controller =
        pa_core::agent_traces::ContinuousTraceUpload::install(&dir, &dir, Some(&path), consent)
            .unwrap();
    windowed.trace_upload = Some(controller.clone());
    windowed.ensure_full_history().unwrap();
    assert!(windowed.window.is_none());
    assert!(std::sync::Arc::ptr_eq(
        windowed.trace_upload.as_ref().unwrap(),
        &controller
    ));
}

#[test]
fn listing_and_frozen_usage_agree_on_duplicate_attribution_ids() {
    let dir = temp_dir();
    let mut session = SessionFile::create("/tmp", None, 0);
    let path = dir.join(session_file_name(session.session_id()));
    session.set_path(path.clone());
    let usage = |input, output, cost| {
        json!({
            "input": input, "output": output, "cacheRead": 0, "cacheWrite": 0,
            "totalTokens": input + output,
            "cost": {"input": 0.0, "output": cost, "cacheRead": 0.0, "cacheWrite": 0.0, "total": cost}
        })
    };
    let target = session.append_message(&json!({
        "role": "assistant", "content": [], "timestamp": 1_790_110_000_000_u64,
        "usage": usage(100u64, 10u64, 8.0)
    }));
    session.rewrite().unwrap();
    let attributed = json!({
        "type": "child_usage_attributed", "id": "report-1", "targetId": target,
        "timestamp": "2026-10-11T00:00:00.000Z",
        "childUsage": usage(20, 2, 2.0), "aggregateUsage": usage(120, 12, 10.0)
    });
    serde_json::from_str::<super::info::SessionInfoEntry<'_>>(&attributed.to_string()).unwrap();
    let append = || {
        use std::io::Write;
        let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        writeln!(file, "{attributed}").unwrap();
    };
    append();
    let expected = Some(crate::session_usage::SessionUsageSummary {
        input_tokens: 100,
        output_tokens: 10,
        cache_read_tokens: 0,
        cost: 8.0,
    });
    assert_eq!(read_session_info(&path).unwrap().usage, expected);
    let prefix_len = fs::metadata(&path).unwrap().len();
    // The appended duplicate must not subtract again in either scanner.
    append();
    let grown_len = fs::metadata(&path).unwrap().len();
    assert!(grown_len > prefix_len);
    assert_eq!(read_session_info(&path).unwrap().usage, expected);
    assert_eq!(
        crate::session_usage::read_session_usage(&path),
        Some(crate::session_usage::SessionUsageTotals {
            own: serde_json::from_value(usage(100, 10, 8.0)).unwrap(),
            total: serde_json::from_value(usage(120, 12, 10.0)).unwrap(),
        })
    );
    fs::remove_dir_all(dir).unwrap();
}

/// Regression test for T-0310 (discussion #4461): `--fork` (`fork_from`) must
/// re-serialize every `FileEntry` variant without duplicate JSON keys so the
/// daemon's strict `SessionFile::open` skips zero rows, preserves the full
/// prior branch, and lets `/compact` summarize prior history cleanly.
#[test]
fn fork_from_reload_and_compact_preserves_full_prior_history_without_duplicate_keys() {
    struct NoDup;
    impl<'de> serde::de::DeserializeSeed<'de> for NoDup {
        type Value = ();
        fn deserialize<D: serde::Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
            struct V;
            impl<'de> serde::de::Visitor<'de> for V {
                type Value = ();
                fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    f.write_str("JSON without duplicate keys")
                }
                fn visit_bool<E>(self, _: bool) -> Result<(), E> {
                    Ok(())
                }
                fn visit_i64<E>(self, _: i64) -> Result<(), E> {
                    Ok(())
                }
                fn visit_u64<E>(self, _: u64) -> Result<(), E> {
                    Ok(())
                }
                fn visit_f64<E>(self, _: f64) -> Result<(), E> {
                    Ok(())
                }
                fn visit_str<E>(self, _: &str) -> Result<(), E> {
                    Ok(())
                }
                fn visit_unit<E>(self) -> Result<(), E> {
                    Ok(())
                }
                fn visit_none<E>(self) -> Result<(), E> {
                    Ok(())
                }
                fn visit_seq<A: serde::de::SeqAccess<'de>>(
                    self,
                    mut seq: A,
                ) -> Result<(), A::Error> {
                    while seq.next_element_seed(NoDup)?.is_some() {}
                    Ok(())
                }
                fn visit_map<A: serde::de::MapAccess<'de>>(
                    self,
                    mut map: A,
                ) -> Result<(), A::Error> {
                    let mut seen = std::collections::HashSet::<String>::new();
                    while let Some(k) = map.next_key::<String>()? {
                        if !seen.insert(k.clone()) {
                            return Err(serde::de::Error::custom(format!(
                                "duplicate JSON key: {k}"
                            )));
                        }
                        map.next_value_seed(NoDup)?;
                    }
                    Ok(())
                }
            }
            d.deserialize_any(V)
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let source_cwd = tmp.path().join("src-cwd");
    let source_dir = tmp.path().join("src-sessions");
    let target_cwd = tmp.path().join("fork-cwd");
    let target_dir = tmp.path().join("fork-sessions");
    fs::create_dir_all(&source_cwd).unwrap();
    fs::create_dir_all(&target_cwd).unwrap();

    let mut source = pa_core::session::manager::SessionManager::persisted(&source_cwd, &source_dir);
    source.append_model_change("openai", "gpt-5").unwrap();
    source.append_thinking_level_change("high").unwrap();
    source
        .append_message(pa_types::session::AgentMessage::User(
            pa_types::ai::UserMessage {
                content: pa_types::ai::UserContent::Text("first prior question".to_string()),
                timestamp: 1,
                rest: Map::default(),
            },
        ))
        .unwrap();
    source
        .append_message(pa_types::session::AgentMessage::Assistant(
            pa_types::ai::AssistantMessage {
                content: vec![pa_types::ai::AssistantContentBlock::Text(
                    pa_types::ai::TextContent {
                        text: "first prior answer".to_string(),
                        text_signature: None,
                        rest: Map::default(),
                    },
                )],
                api: "openai-completions".to_string(),
                provider: "openai".to_string(),
                model: "gpt-5".to_string(),
                response_model: None,
                response_id: None,
                diagnostics: None,
                usage: pa_types::ai::Usage::default(),
                stop_reason: pa_types::ai::StopReason::Stop,
                stop_reason_raw: None,
                error_message: None,
                timestamp: 2,
                rest: Map::default(),
            },
        ))
        .unwrap();
    source
        .append_custom_entry("harness_note", Some(json!({ "keep": true })))
        .unwrap();
    source
        .append_custom_message_entry(
            "system_note",
            pa_types::ai::UserContent::Text("mid-session note".to_string()),
            true,
            Some(json!({ "ok": 1 })),
        )
        .unwrap();
    source.append_session_info("prior-work").unwrap();
    source
        .append_message(pa_types::session::AgentMessage::User(
            pa_types::ai::UserMessage {
                content: pa_types::ai::UserContent::Text("second prior question".to_string()),
                timestamp: 3,
                rest: Map::default(),
            },
        ))
        .unwrap();
    source
        .append_message(pa_types::session::AgentMessage::Assistant(
            pa_types::ai::AssistantMessage {
                content: vec![pa_types::ai::AssistantContentBlock::Text(
                    pa_types::ai::TextContent {
                        text: "second prior answer".to_string(),
                        text_signature: None,
                        rest: Map::default(),
                    },
                )],
                api: "openai-completions".to_string(),
                provider: "openai".to_string(),
                model: "gpt-5".to_string(),
                response_model: None,
                response_id: None,
                diagnostics: None,
                usage: pa_types::ai::Usage::default(),
                stop_reason: pa_types::ai::StopReason::Stop,
                stop_reason_raw: None,
                error_message: None,
                timestamp: 4,
                rest: Map::default(),
            },
        ))
        .unwrap();
    let source_file = source.get_session_file().unwrap().to_path_buf();

    let forked = pa_core::session::manager::SessionManager::fork_from(
        &source_file,
        &target_cwd,
        &target_dir,
    )
    .expect("fork_from succeeds");
    let fork_file = forked.get_session_file().unwrap().to_path_buf();

    let raw = fs::read_to_string(&fork_file).unwrap();
    for (idx, line) in raw.lines().enumerate() {
        let mut de = serde_json::Deserializer::from_str(line);
        serde::de::DeserializeSeed::deserialize(NoDup, &mut de).unwrap_or_else(|err| {
            panic!(
                "forked line {} has duplicate JSON keys ({err}): {line}",
                idx + 1
            )
        });
    }

    let mut daemon_store = SessionFile::open(&fork_file).expect("daemon opens forked session");
    assert_eq!(
        daemon_store.skipped_lines, 0,
        "daemon must skip zero lines when loading a forked session"
    );
    let joined_before: String = daemon_store
        .messages()
        .iter()
        .map(std::string::ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        joined_before.contains("first prior question")
            && joined_before.contains("first prior answer")
            && joined_before.contains("second prior question")
            && joined_before.contains("second prior answer"),
        "full prior history must survive fork + daemon reload: {joined_before}"
    );

    let first_kept = daemon_store
        .branch()
        .iter()
        .rev()
        .find(|entry| entry.type_ == "message")
        .expect("branch has message entries")
        .id
        .clone();
    daemon_store
        .persist_entry(
            "compaction",
            json!({
                "summary": "summary of first and second prior turns",
                "firstKeptEntryId": first_kept,
                "tokensBefore": 4096,
            }),
        )
        .expect("compaction appends to forked session");

    let reloaded = SessionFile::open(&fork_file).expect("daemon reopens compacted fork");
    assert_eq!(reloaded.skipped_lines, 0);
    let after_compact: String = reloaded
        .messages()
        .iter()
        .map(std::string::ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        after_compact.contains("summary of first and second prior turns")
            && after_compact.contains("second prior answer"),
        "compacted fork keeps summary and kept tail: {after_compact}"
    );
}

/// Mid-chat effort switches: each assistant message projects the `thinkingLevel` the ancestor
/// chain resolved, and messages outside any `thinking_level_change` carry no `thinkingLevel`.
#[test]
fn messages_project_thinking_level_at_each_assistant() {
    let dir = temp_dir();
    let mut session = SessionFile::create("/tmp", None, 0);
    let path = dir.join(session_file_name(session.session_id()));
    session.set_path(path.clone());
    // low -> assistant A -> high -> assistant B -> off -> assistant C.
    session.append_thinking_level_change("low");
    session.append_message(&json!({"role": "user", "content": "q1"}));
    let a_id = session.append_message(&json!({"role": "assistant", "content": "a"}));
    session.append_thinking_level_change("high");
    session.append_message(&json!({"role": "user", "content": "q2"}));
    let b_id = session.append_message(&json!({"role": "assistant", "content": "b"}));
    session.append_thinking_level_change("off");
    session.append_message(&json!({"role": "user", "content": "q3"}));
    let c_id = session.append_message(&json!({"role": "assistant", "content": "c"}));
    session.rewrite().unwrap();

    let reloaded = SessionFile::open(&path).unwrap();
    let find = |messages: &[Value], id: &str| -> Value {
        // Each assistant message rides next to a user turn; we find them by content for the test.
        let content = match id {
            x if x == a_id => "a",
            x if x == b_id => "b",
            x if x == c_id => "c",
            _ => "",
        };
        messages
            .iter()
            .find(|message| {
                message.get("role").and_then(Value::as_str) == Some("assistant")
                    && message.get("content").and_then(Value::as_str) == Some(content)
            })
            .cloned()
            .unwrap_or_else(|| panic!("assistant message '{content}' not found"))
    };
    let messages = reloaded.messages();
    assert_eq!(
        find(&messages, &a_id).get("thinkingLevel"),
        Some(&json!("low"))
    );
    assert_eq!(
        find(&messages, &b_id).get("thinkingLevel"),
        Some(&json!("high"))
    );
    assert!(
        find(&messages, &c_id).get("thinkingLevel").is_none(),
        "`off` suppresses the projected `thinkingLevel`"
    );
    // transcript_page (end_page) agrees with messages()
    let page = reloaded
        .transcript_page(&pa_types::daemon::TranscriptPage::End {
            before: None,
            limit: 50,
        })
        .expect("end_page returns rows");
    assert_eq!(
        find(&page.messages, &a_id).get("thinkingLevel"),
        Some(&json!("low"))
    );
    assert_eq!(
        find(&page.messages, &b_id).get("thinkingLevel"),
        Some(&json!("high"))
    );
    assert!(find(&page.messages, &c_id).get("thinkingLevel").is_none());
    // transcript_page (start_page) agrees too
    let start_page = reloaded
        .transcript_page(&pa_types::daemon::TranscriptPage::Start {
            after: None,
            until: None,
            limit: 50,
        })
        .expect("start_page returns rows");
    assert_eq!(
        find(&start_page.messages, &a_id).get("thinkingLevel"),
        Some(&json!("low"))
    );
    assert_eq!(
        find(&start_page.messages, &b_id).get("thinkingLevel"),
        Some(&json!("high"))
    );
    assert!(find(&start_page.messages, &c_id)
        .get("thinkingLevel")
        .is_none());
    let _ = fs::remove_dir_all(&dir);
}

/// Branching: an assistant on a branch whose ancestors never met a
/// `thinking_level_change` must NOT inherit a sibling branch's level.
#[test]
fn branching_never_inherits_a_sibling_thinking_level_change() {
    let dir = temp_dir();
    let header = json!({
        "type": "session", "version": 3, "id": "s",
        "timestamp": "2026-12-28T00:00:00Z", "cwd": "/tmp",
    })
    .to_string();
    let row = |id: &str, parent: Option<&str>, kind: &str, fields: Value| {
        let mut object = fields.as_object().cloned().unwrap_or_default();
        object.insert("type".into(), json!(kind));
        object.insert("id".into(), json!(id));
        object.insert("parentId".into(), parent.map_or(Value::Null, |p| json!(p)));
        object.insert("timestamp".into(), json!("2026-12-28T00:00:00Z"));
        Value::Object(object).to_string()
    };
    let path = dir.join("branching.jsonl");
    // Shape:
    //   root
    //    └─ shared user u1
    //        ├─ branch A: thinking_level_change(high) -> assistant a
    //        └─ branch B: assistant b (leaf — never saw branch A's change)
    let lines = [
        header,
        row(
            "u1",
            None,
            "message",
            json!({"message": {"role": "user", "content": "shared"}}),
        ),
        row(
            "tlc-a",
            Some("u1"),
            "thinking_level_change",
            json!({"thinkingLevel": "high"}),
        ),
        row(
            "a",
            Some("tlc-a"),
            "message",
            json!({"message": {"role": "assistant", "content": "a"}}),
        ),
        // branch B hangs off u1 directly, NOT off tlc-a. It is the LEAF.
        row(
            "b",
            Some("u1"),
            "message",
            json!({"message": {"role": "assistant", "content": "b"}}),
        ),
    ];
    fs::write(&path, lines.join("\n") + "\n").unwrap();
    let reloaded = SessionFile::open(&path).unwrap();
    // Leaf is `b` (last-in-file), and its ancestors (u1, header) hold no thinking_level_change.
    assert_eq!(reloaded.leaf_id(), Some("b"));
    let messages = reloaded.messages();
    let b_message = messages
        .iter()
        .find(|message| message.get("content").and_then(Value::as_str) == Some("b"))
        .expect("branch B's assistant message is on the active branch");
    assert!(
        b_message.get("thinkingLevel").is_none(),
        "sibling branch's `thinking_level_change` never crosses chains: {b_message}"
    );
    let _ = fs::remove_dir_all(&dir);
}

/// Windowed store: `thinking_level_change` in the discarded prefix seeds the retained window
/// via `boundary_thinking_level`, so `window.messages() == full.messages()`.
#[test]
fn window_boundary_thinking_level_matches_full_history_projection() {
    let dir = temp_dir();
    let path = dir.join("window-thinking.jsonl");
    let mut rows = vec![
        json!({"type":"session","id":"s","version":3,"cwd":"/tmp","timestamp":"2026-12-28T00:00:00Z"}),
        json!({
            "type":"thinking_level_change","id":"tlc","parentId":null,
            "timestamp":"2026-12-28T00:00:00Z",
            "thinkingLevel":"high",
        }),
    ];
    let mut parent = "tlc".to_owned();
    for i in 0..220 {
        let id = format!("u{i}");
        rows.push(json!({
            "type":"message","id":id,"parentId":parent,
            "timestamp":"2026-12-28T00:00:00Z",
            "message":{"role":"user","content":format!("hello {i}")},
        }));
        parent = id;
    }
    // Compaction cuts the window at u210 (leaving a short retained tail).
    rows.push(json!({
        "type":"compaction","id":"compact","parentId":parent,
        "timestamp":"2026-12-28T00:00:00Z",
        "summary":"summary","firstKeptEntryId":"u210","tokensBefore":999,
    }));
    rows.push(json!({
        "type":"message","id":"leaf","parentId":"compact",
        "timestamp":"2026-12-28T00:00:00Z",
        "message":{
            "role":"assistant","content":"after-cut",
            "provider":"openai","model":"gpt",
            "usage":{"input":1,"output":1,"cacheRead":0,"cacheWrite":0,"totalTokens":2,"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"total":0}},
            "stopReason":"stop",
            "timestamp":0,
        },
    }));
    let body: String = rows.into_iter().map(|row| row.to_string() + "\n").collect();
    fs::write(&path, &body).unwrap();

    let full = SessionFile::open(&path).unwrap();
    let windowed = SessionFile::open_windowed(&path).unwrap();
    assert!(
        windowed.window.is_some(),
        "the fixture produces a windowed store"
    );
    let full_leaf = full
        .messages()
        .iter()
        .find(|message| message.get("content").and_then(Value::as_str) == Some("after-cut"))
        .expect("full history leaf assistant exists")
        .clone();
    let window_leaf = windowed
        .messages()
        .iter()
        .find(|message| message.get("content").and_then(Value::as_str) == Some("after-cut"))
        .expect("windowed leaf assistant exists")
        .clone();
    assert_eq!(
        full_leaf.get("thinkingLevel"),
        Some(&json!("high")),
        "full history projects `high`: {full_leaf}"
    );
    assert_eq!(
        window_leaf.get("thinkingLevel"),
        full_leaf.get("thinkingLevel"),
        "windowed store inherits the boundary thinking level: {window_leaf}"
    );
    let _ = fs::remove_dir_all(&dir);
}
