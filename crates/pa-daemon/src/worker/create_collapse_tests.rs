//! Tests for the fresh-path create write collapse: the single durable write
//! (header + prefix + state + name) is byte-equivalent to the sequential writes
//! it replaces, the failure window leaves no session file, and an old build's
//! header-only crash artifact is neither consumed nor bled into.

use std::path::PathBuf;

use super::*;
use crate::engine::{
    BranchSummaryOutcome, BranchSummaryRequest, CompactionOutcome, CompactionRequest, EngineEvent,
    PromptRequest, ScriptedEngine,
};
use crate::worker::WorkerConfig;

/// The scripted harness engine: the create-path seams keep their trait
/// defaults (no `model_change`, `"off"` thinking).
struct OffEngine;
impl SessionEngine for OffEngine {
    fn run_prompt(
        &self,
        _: usize,
        _: PromptRequest,
        _: &dyn Fn() -> bool,
        _: &mut dyn FnMut(EngineEvent) -> bool,
    ) {
    }
    fn run_side_question(
        &self,
        request: crate::engine::SideQuestionRequest,
        signal: &pa_agent::abort::AbortSignal,
        sink: &pa_core::session_engine::side_question::SideQuestionSink,
    ) -> crate::engine::SideQuestionOutcome {
        ScriptedEngine::default().run_side_question(request, signal, sink)
    }
    fn run_compaction(
        &self,
        request: CompactionRequest,
        signal: &pa_agent::abort::AbortSignal,
    ) -> CompactionOutcome {
        ScriptedEngine::default().run_compaction(request, signal)
    }
    fn run_branch_summary(
        &self,
        request: BranchSummaryRequest,
        signal: &pa_agent::abort::AbortSignal,
    ) -> BranchSummaryOutcome {
        ScriptedEngine::default().run_branch_summary(request, signal)
    }
    fn rebuild_session_context(
        &self,
        _: Vec<pa_types::session::FileEntry>,
        _: pa_core::session_engine::goal_driver::GoalBranchReload,
    ) -> anyhow::Result<()> {
        Ok(())
    }
}

fn worker_in(dir: &std::path::Path, session_id: &str) -> Worker {
    let mut worker = Worker::new(
        WorkerConfig {
            socket_path: dir.join("worker.sock"),
            supervisor_socket_path: PathBuf::new(),
            token: "collapse-test".into(),
            worker_instance_id: String::new(),
            active_session_id: session_id.into(),
            agent_dir: dir.join("agent"),
            recovery_journal_path: dir.join("recovery.jsonl"),
            telemetry_disabled: Some(true),
            script: Some(json!({"responses":[]})),
        },
        None,
    );
    worker.engine = std::sync::Arc::new(OffEngine);
    worker
}

/// The pre-collapse fresh-path write sequence, replayed with the same
/// primitives the old arm used: header-only rewrite, creation prefix,
/// `active` state, second rewrite, name append.
fn legacy_sequence_file(
    dir: &std::path::Path,
    session_dir: &std::path::Path,
    name: &str,
) -> std::path::PathBuf {
    let mut legacy = SessionFile::create("/tmp", None, 0);
    let path = session_dir.join(session_file_name(legacy.session_id()));
    legacy.set_path(path.clone());
    legacy.rewrite().unwrap();
    append_creation_prefix(&mut legacy, &OffEngine, &dir.join("agent"), "/tmp", true);
    let _ = legacy.append_session_state("active");
    legacy.rewrite().unwrap();
    legacy
        .persist_entry("session_info", json!({ "name": name }))
        .unwrap();
    path
}

/// Parsed lines with the per-run identity masked (minted `id`s, the
/// `parentId` chain, the `timestamp`s); everything else must be byte-equal.
fn masked_lines(path: &std::path::Path) -> Vec<Value> {
    let mut rows = Vec::new();
    for line in std::fs::read_to_string(path).unwrap().lines() {
        let mut value: Value = serde_json::from_str(line).unwrap();
        let is_header = value.get("type").and_then(Value::as_str) == Some("session");
        if let Value::Object(map) = &mut value {
            map.remove("id");
            map.remove("parentId");
            map.remove("timestamp");
            if is_header {
                map.remove("parentSession");
            }
        }
        rows.push(value);
    }
    rows
}

fn entry_types(path: &std::path::Path) -> Vec<String> {
    masked_lines(path)
        .iter()
        .map(|row| {
            row.get("type")
                .and_then(Value::as_str)
                .unwrap_or("?")
                .to_string()
        })
        .collect()
}

#[tokio::test]
async fn fresh_create_single_write_matches_legacy_sequence_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let legacy_dir = dir.path().join("legacy");
    let fresh_dir = dir.path().join("fresh");
    std::fs::create_dir_all(&legacy_dir).unwrap();
    std::fs::create_dir_all(&fresh_dir).unwrap();
    let legacy = legacy_sequence_file(dir.path(), &legacy_dir, "lane-child");
    let worker = worker_in(dir.path(), "collapse-diff");
    let response = worker
        .dispatch(
            "create",
            &json!({"cwd": "/tmp", "sessionDir": fresh_dir, "name": "lane-child"}),
        )
        .await;
    assert!(response.success, "{response:?}");
    let fresh = {
        let core = worker.core.lock().unwrap();
        core.store.as_ref().unwrap().path.clone()
    };
    assert!(
        fresh.exists(),
        "the fresh arm's own file must exist after its single write"
    );
    assert_eq!(
        masked_lines(&legacy),
        masked_lines(&fresh),
        "the single-write fresh file must carry the legacy sequence's exact masked bytes"
    );
    let killed = worker.dispatch("kill", &json!({})).await;
    assert!(killed.success, "{killed:?}");
}

#[tokio::test]
async fn fresh_create_folds_name_into_the_single_write() {
    let dir = tempfile::tempdir().unwrap();
    let session_dir = dir.path().join("sessions");
    std::fs::create_dir_all(&session_dir).unwrap();
    let worker = worker_in(dir.path(), "collapse-name");
    let response = worker
        .dispatch(
            "create",
            &json!({"cwd": "/tmp", "sessionDir": session_dir, "name": "named-child"}),
        )
        .await;
    assert!(response.success, "{response:?}");
    let file = {
        let core = worker.core.lock().unwrap();
        core.store.as_ref().unwrap().path.clone()
    };
    assert_eq!(
        entry_types(&file),
        vec![
            "session".to_string(),
            "thinking_level_change".to_string(),
            "service_tier_change".to_string(),
            "session_state".to_string(),
            "session_info".to_string(),
        ],
        "the folded file must carry exactly one session_info, written by the single rewrite"
    );
    let lines = masked_lines(&file);
    let infos: Vec<&Value> = lines
        .iter()
        .filter(|row| row.get("type").and_then(Value::as_str) == Some("session_info"))
        .collect();
    assert_eq!(infos.len(), 1, "exactly one session_info line");
    assert_eq!(
        infos[0].get("name").and_then(Value::as_str),
        Some("named-child")
    );
    let killed = worker.dispatch("kill", &json!({})).await;
    assert!(killed.success, "{killed:?}");
}

#[tokio::test]
async fn fresh_create_failed_write_leaves_no_session_file() {
    let dir = tempfile::tempdir().unwrap();
    // A FILE at the session-dir path makes the single write's create_dir_all
    // fail: the create must surface the failure with no session file left
    // behind (no header-only intermediate to leak).
    let blocked_dir = dir.path().join("blocked");
    std::fs::write(&blocked_dir, b"not a directory").unwrap();
    let worker = worker_in(dir.path(), "collapse-fail");
    let response = worker
        .dispatch(
            "create",
            &json!({"cwd": "/tmp", "sessionDir": blocked_dir, "name": "failing"}),
        )
        .await;
    assert!(!response.success, "{response:?}");
    {
        let core = worker.core.lock().unwrap();
        assert!(core.store.is_none(), "a failed create installs no store");
        assert!(
            !core.created,
            "a failed create never marks the core created"
        );
    }
}

#[tokio::test]
async fn fresh_create_ignores_a_legacy_crash_orphan() {
    let dir = tempfile::tempdir().unwrap();
    let session_dir = dir.path().join("sessions");
    std::fs::create_dir_all(&session_dir).unwrap();
    // The old build's crash-window artifact: a header-only file an interrupted
    // fresh create left behind; the orphan must neither block the create nor
    // bleed into the new file.
    let mut orphan = SessionFile::create("/tmp", None, 0);
    let orphan_path = session_dir.join(session_file_name(orphan.session_id()));
    orphan.set_path(orphan_path.clone());
    orphan.rewrite().unwrap();
    let worker = worker_in(dir.path(), "collapse-orphan");
    let response = worker
        .dispatch(
            "create",
            &json!({"cwd": "/tmp", "sessionDir": session_dir, "name": "orphan-sibling"}),
        )
        .await;
    assert!(response.success, "{response:?}");
    let file = {
        let core = worker.core.lock().unwrap();
        core.store.as_ref().unwrap().path.clone()
    };
    assert_ne!(file, orphan_path, "the fresh arm mints its own file");
    assert_eq!(
        entry_types(&file).last().map(String::as_str),
        Some("session_info"),
        "the created file completes with the folded name row"
    );
    assert_eq!(
        std::fs::read_to_string(&orphan_path)
            .unwrap()
            .lines()
            .count(),
        1,
        "the legacy orphan stays untouched"
    );
    let killed = worker.dispatch("kill", &json!({})).await;
    assert!(killed.success, "{killed:?}");
}

#[tokio::test]
async fn a_resume_is_append_only_and_never_deletes_rows() {
    // The reopen contract (the operator's 2026-10-08 report: reopening an
    // old session showed none of the old messages): a resumed session is
    // APPEND-ONLY. The TS-style loader skips a malformed row in memory,
    // but the file keeps it — a reopen that rewrites the file (the
    // pre-windowing behavior the full-reader arm still carried) deletes
    // the row permanently, and a gap early in the parent chain takes the
    // whole transcript with it: the branch walk stops at the gap.
    let dir = tempfile::tempdir().unwrap();
    let session_dir = dir.path().join("sessions");
    std::fs::create_dir_all(&session_dir).unwrap();
    let mut store = SessionFile::create("/tmp", None, 0);
    let path = session_dir.join(session_file_name(store.session_id()));
    store.set_path(path.clone());
    store.rewrite().unwrap();
    let mut last_id = String::new();
    for text in ["the first turn", "the second turn"] {
        last_id = store.append_entry(
            "message",
            json!({ "message": { "role": "user", "content": text } }),
        );
    }
    store.rewrite().unwrap();
    // A mid-file unparsable row between two valid rows: the tail stays
    // healthy, so the torn-tail repair leaves the file alone; only the
    // loader's row-skip sees it.
    let mut original = std::fs::read_to_string(&path).unwrap();
    // The torn row is newline-terminated: a MID-file unparsable row the
    // loader skips (the tail stays healthy, so the torn-tail repair leaves
    // the file alone — that repair owns only the trailing row).
    let torn = "{\"type\":\"message\",\"id\":\"torn-row\",\"parentId\":nu\n";
    let after_torn = format!(
        "{{\"type\":\"message\",\"id\":\"after-the-gap\",\"parentId\":\"{last_id}\",\"timestamp\":\"2026-10-08T00:00:00.000Z\",\"message\":{{\"role\":\"user\",\"content\":\"the row after the gap\"}}}}\n"
    );
    original.push_str(torn);
    original.push_str(&after_torn);
    std::fs::write(&path, &original).unwrap();
    let bytes_before = std::fs::read(&path).unwrap();

    let worker = worker_in(dir.path(), "resume-append-only");
    let response = worker
        .dispatch(
            "create",
            &json!({"cwd": "/tmp", "sessionPath": path.display().to_string()}),
        )
        .await;
    assert!(response.success, "{response:?}");
    let bytes_after = std::fs::read(&path).unwrap();
    assert!(
        bytes_after.starts_with(&bytes_before),
        "the reopen appends without touching a single original byte\nbefore:\n{bytes_before:?}\nafter:\n{bytes_after:?}"
    );
    let text_after = String::from_utf8_lossy(&bytes_after);
    assert!(
        text_after.contains(torn),
        "the unparsable row stays on disk for the repair to see"
    );
    assert!(
        text_after.contains("the row after the gap"),
        "the row after the gap stays byte-for-byte"
    );
    assert!(
        text_after.contains("the first turn"),
        "the pre-gap rows stay byte-for-byte"
    );
    let killed = worker.dispatch("kill", &json!({})).await;
    assert!(killed.success, "{killed:?}");
}

#[tokio::test]
async fn persisted_create_after_no_session_create_clears_ephemeral_board_path() {
    let dir = tempfile::TempDir::new().unwrap();
    let sessions = dir.path().join("sessions");
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(&sessions).unwrap();
    std::fs::create_dir_all(&agent_dir).unwrap();
    let worker = std::sync::Arc::new(Worker::new(
        WorkerConfig {
            socket_path: dir.path().join("worker.sock"),
            supervisor_socket_path: PathBuf::new(),
            token: "token".to_string(),
            worker_instance_id: String::new(),
            active_session_id: "board-reset-test".to_string(),
            agent_dir,
            recovery_journal_path: dir.path().join("recovery.jsonl"),
            telemetry_disabled: None,
            script: Some(json!({ "engine": "faux", "responses": [] })),
        },
        None,
    ));

    let ephemeral = worker
        .dispatch("create", &json!({ "noSession": true, "cwd": "/tmp" }))
        .await;
    assert!(ephemeral.success, "{ephemeral:?}");
    let engine = worker.agent_engine.as_ref().expect("concrete agent engine");
    let board = engine
        .board_path
        .lock()
        .unwrap()
        .clone()
        .expect("noSession create must set an ephemeral board_path");
    // The first board use creates the directory; the minting root's close
    // removes it.
    let board_dir = board.parent().unwrap().to_path_buf();
    std::fs::create_dir_all(&board_dir).unwrap();

    let closed = worker.dispatch("kill", &json!({})).await;
    assert!(closed.success, "{closed:?}");
    assert!(
        !board_dir.exists(),
        "the minting root's close removes its board directory"
    );

    let persisted = worker
        .dispatch(
            "create",
            &json!({
                "noSession": false,
                "cwd": "/tmp",
                "sessionDir": sessions.display().to_string(),
            }),
        )
        .await;
    assert!(persisted.success, "{persisted:?}");
    assert!(
        engine.board_path.lock().unwrap().is_none(),
        "persisted create without explicit boardPath must clear any prior ephemeral board_path"
    );

    let killed = worker.dispatch("kill", &json!({})).await;
    assert!(killed.success, "{killed:?}");
}
