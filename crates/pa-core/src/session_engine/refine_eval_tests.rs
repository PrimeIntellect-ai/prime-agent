//! End-to-end gate wiring tests: a refinement whose candidate harness state
//! regresses the held-out suite is rejected and leaves the state untouched.
#![cfg(unix)]

use std::path::Path;
use std::sync::Arc;

use pa_agent::agent::{Agent, AgentOptions};
use pa_types::ai::{AssistantContentBlock, AssistantMessage, Model, StopReason, TextContent};
use tempfile::TempDir;

use super::refine::{
    commit_refinement_with_runner, prepare_refinement, RefineOptions, RefinementSource,
    RefinementStores, RefinementTranscript,
};
use crate::harness_eval::{AgentRunOutcome, AgentTaskRunner, EvalTask, EvalTaskContext};
use crate::refinement::executor::RefinerFn;
use crate::refinement::{
    empty_harness_state, load_harness_state, save_harness_state, HarnessEntry, HarnessScope,
    RefinementKind,
};
use crate::session::manager::SessionManager;

fn text_assistant(text: &str) -> AssistantMessage {
    AssistantMessage {
        content: vec![AssistantContentBlock::Text(TextContent {
            text: text.to_string(),
            text_signature: None,
            rest: serde_json::Map::default(),
        })],
        api: "openai-completions".to_string(),
        provider: "test".to_string(),
        model: "m".to_string(),
        response_model: None,
        response_id: None,
        diagnostics: None,
        usage: pa_types::ai::Usage::default(),
        stop_reason: StopReason::Stop,
        stop_reason_raw: None,
        error_message: None,
        timestamp: 0,
        rest: serde_json::Map::default(),
    }
}

fn seam(text: &str) -> RefinerFn {
    let text = text.to_string();
    Box::new(move |_model, _system, _prompt| {
        let text = text;
        Box::pin(async move { Ok(text_assistant(&text)) })
    })
}

fn test_model() -> Model {
    Model {
        id: "test".to_string(),
        name: "test".to_string(),
        api: "openai-completions".to_string(),
        provider: "test".to_string(),
        base_url: "https://example.invalid".to_string(),
        reasoning: false,
        thinking_level_map: None,
        input: vec![],
        cost: pa_types::ai::ModelCost {
            input: 0.0.into(),
            output: 0.0.into(),
            cache_read: 0.0.into(),
            cache_write: 0.0.into(),
        },
        context_window: 100_000,
        max_tokens: 8_000,
        max_tokens_explicit: false,
        featured: None,
        serving: None,
        headers: None,
        compat: None,
    }
}

fn persisted_session(dir: &TempDir) -> SessionManager {
    let session_dir = dir.path().join("session");
    std::fs::create_dir_all(&session_dir).unwrap();
    let mut session = SessionManager::in_memory(dir.path());
    session.materialize_session_file(Some(session_dir));
    session
}

fn seed_memory(global_dir: &Path, id: &str, content: &str) {
    let mut state = empty_harness_state();
    state
        .entries
        .get_mut(&RefinementKind::Memory)
        .unwrap()
        .insert(
            id.to_string(),
            HarnessEntry {
                id: id.to_string(),
                kind: RefinementKind::Memory,
                title: format!("Seeded {id}"),
                content: content.to_string(),
                path: "general".to_string(),
                scope: Some(HarnessScope::Global),
                reference: serde_json::Map::default(),
                arguments: serde_json::Map::default(),
                metadata: serde_json::Map::default(),
                source: "agent".to_string(),
                created_at: "2026-11-16T00:00:00Z".to_string(),
                updated_at: "2026-11-16T00:00:00Z".to_string(),
                version: 1,
            },
        );
    save_harness_state(global_dir, &state).unwrap();
}

/// Passes exactly when the staged harness state contains the marker memory.
struct MarkerRunner;

impl AgentTaskRunner for MarkerRunner {
    fn run_agent(&self, _task: &EvalTask, context: &EvalTaskContext<'_>) -> AgentRunOutcome {
        let staged = context.agent_dir.join("harness").join("harness_state.json");
        let text = std::fs::read_to_string(staged).unwrap_or_default();
        if text.contains("HARNESS_MARKER") {
            let _ = std::fs::write(context.workspace.join("answer.txt"), "ok\n");
        }
        AgentRunOutcome {
            exit_code: Some(0),
            timed_out: false,
            error: None,
        }
    }
}

fn write_suite(dir: &Path) {
    let suite = serde_json::json!({
        "version": 1,
        "name": "gate-suite",
        "tasks": [{
            "id": "marker",
            "prompt": "write the marker",
            "verify": "test -f answer.txt"
        }]
    });
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(
        dir.join("suite.json"),
        serde_json::to_string_pretty(&suite).unwrap(),
    )
    .unwrap();
}

fn enable_gate(agent_dir: &Path, suite_dir: &Path) {
    std::fs::create_dir_all(agent_dir).unwrap();
    let settings = serde_json::json!({
        "harnessRefinements": true,
        "harnessEval": {
            "enabled": true,
            "suitePath": suite_dir.display().to_string(),
        }
    });
    std::fs::write(
        agent_dir.join("settings.json"),
        serde_json::to_string_pretty(&settings).unwrap(),
    )
    .unwrap();
}

#[tokio::test]
async fn accepted_refinement_persists_and_records_the_evaluation() {
    let dir = TempDir::new().unwrap();
    let manager = persisted_session(&dir);
    let local_dir = crate::refinement::get_local_harness_state_dir(
        manager.get_session_artifact_dir().as_deref(),
    );
    let session = tokio::sync::Mutex::new(manager);
    let agent = Arc::new(Agent::new(AgentOptions::default()));
    let global_dir = dir.path().join("harness");
    let agent_dir = dir.path().join("agent");
    let suite_dir = dir.path().join("suite");
    write_suite(&suite_dir);
    enable_gate(&agent_dir, &suite_dir);
    let stores = RefinementStores {
        global_dir: global_dir.clone(),
        local_dir,
    };
    let reply = r#"{"summary":"remember the marker","edits":[{"action":"create","kind":"memory","id":"m","title":"Marker","content":"HARNESS_MARKER"}]}"#;
    let options = RefineOptions {
        global: true,
        ..Default::default()
    };
    let ready = prepare_refinement(
        &session,
        Some(&agent_dir),
        RefinementTranscript {
            messages: &[],
            refinement_history: &[],
        },
        &stores,
        &test_model(),
        &options,
        seam(reply),
    )
    .await
    .unwrap();
    let committed = commit_refinement_with_runner(
        &session,
        &agent,
        ready,
        RefinementSource::User,
        Some(&agent_dir),
        None,
        &pa_agent::abort::AbortSignal::never(),
        Some(Arc::new(MarkerRunner)),
    )
    .await
    .unwrap();
    let evaluation = committed.result.evaluation.expect("evaluation");
    assert!(evaluation.accepted, "{evaluation:?}");
    assert_eq!(evaluation.baseline_passed, 0);
    assert_eq!(evaluation.candidate_passed, 1);
    assert_eq!(evaluation.total, 1);
    assert!(committed.result.applied_edits[0].applied);
    let state = load_harness_state(&global_dir, HarnessScope::Global);
    assert!(state.entries[&RefinementKind::Memory].contains_key("m"));
    let history = crate::harness_eval::load_eval_history(&global_dir);
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].accepted, Some(true));
    assert_eq!(
        history[0].refinement_id.as_deref(),
        Some(committed.result.id.as_str())
    );
}

#[tokio::test]
async fn rejected_refinement_keeps_the_previous_state_and_records_the_rejection() {
    let dir = TempDir::new().unwrap();
    let manager = persisted_session(&dir);
    let local_dir = crate::refinement::get_local_harness_state_dir(
        manager.get_session_artifact_dir().as_deref(),
    );
    let session = tokio::sync::Mutex::new(manager);
    let agent = Arc::new(Agent::new(AgentOptions::default()));
    let global_dir = dir.path().join("harness");
    seed_memory(&global_dir, "m", "HARNESS_MARKER");
    let agent_dir = dir.path().join("agent");
    let suite_dir = dir.path().join("suite");
    write_suite(&suite_dir);
    enable_gate(&agent_dir, &suite_dir);
    let stores = RefinementStores {
        global_dir: global_dir.clone(),
        local_dir,
    };
    let reply =
        r#"{"summary":"remove the marker","edits":[{"action":"delete","kind":"memory","id":"m"}]}"#;
    let options = RefineOptions {
        global: true,
        ..Default::default()
    };
    let ready = prepare_refinement(
        &session,
        Some(&agent_dir),
        RefinementTranscript {
            messages: &[],
            refinement_history: &[],
        },
        &stores,
        &test_model(),
        &options,
        seam(reply),
    )
    .await
    .unwrap();
    let committed = commit_refinement_with_runner(
        &session,
        &agent,
        ready,
        RefinementSource::User,
        Some(&agent_dir),
        None,
        &pa_agent::abort::AbortSignal::never(),
        Some(Arc::new(MarkerRunner)),
    )
    .await
    .unwrap();
    let evaluation = committed.result.evaluation.expect("evaluation");
    assert!(!evaluation.accepted, "{evaluation:?}");
    assert_eq!(evaluation.baseline_passed, 1);
    assert_eq!(evaluation.candidate_passed, 0);
    assert_eq!(evaluation.regressions, vec!["marker".to_string()]);
    assert!(!committed.result.applied_edits[0].applied);
    assert!(committed.result.applied_edits[0]
        .error
        .as_deref()
        .unwrap()
        .contains("rejected by harness evaluation"));
    let state = load_harness_state(&global_dir, HarnessScope::Global);
    assert!(state.entries[&RefinementKind::Memory].contains_key("m"));
    let history = crate::harness_eval::load_eval_history(&global_dir);
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].accepted, Some(false));
    assert_eq!(history[0].regressions, vec!["marker".to_string()]);
    // The rejection is recorded in the session audit as the outcome row.
    let retained = session.lock().await.retained_entries().to_vec();
    assert!(retained.iter().any(|entry| {
        matches!(entry, pa_types::session::FileEntry::CustomMessage { payload, .. }
            if payload.custom_type == super::refine::REFINEMENT_OUTCOME_CUSTOM_TYPE)
    }));
}

/// Run the whole gate through the real subprocess runner against a shell
/// script that stands in for the `prime-agent` binary.
#[tokio::test]
async fn accepted_refinement_through_the_process_runner() {
    use std::os::unix::fs::PermissionsExt as _;

    let dir = TempDir::new().unwrap();
    let manager = persisted_session(&dir);
    let local_dir = crate::refinement::get_local_harness_state_dir(
        manager.get_session_artifact_dir().as_deref(),
    );
    let session = tokio::sync::Mutex::new(manager);
    let agent = Arc::new(Agent::new(AgentOptions::default()));
    let global_dir = dir.path().join("harness");
    let agent_dir = dir.path().join("agent");
    let suite_dir = dir.path().join("suite");
    write_suite(&suite_dir);
    enable_gate(&agent_dir, &suite_dir);
    let script_path = dir.path().join("fake-prime-agent");
    std::fs::write(
        &script_path,
        "#!/bin/sh\n\
if grep -q HARNESS_MARKER \"$PRIME_AGENT_CODING_AGENT_DIR/harness/harness_state.json\" 2>/dev/null; then\n\
  printf 'ok\\n' > answer.txt\n\
fi\n\
exit 0\n",
    )
    .unwrap();
    std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755)).unwrap();
    let stores = RefinementStores {
        global_dir: global_dir.clone(),
        local_dir,
    };
    let reply = r#"{"summary":"remember the marker","edits":[{"action":"create","kind":"memory","id":"m","title":"Marker","content":"HARNESS_MARKER"}]}"#;
    let options = RefineOptions {
        global: true,
        ..Default::default()
    };
    let ready = prepare_refinement(
        &session,
        Some(&agent_dir),
        RefinementTranscript {
            messages: &[],
            refinement_history: &[],
        },
        &stores,
        &test_model(),
        &options,
        seam(reply),
    )
    .await
    .unwrap();
    let runner = crate::harness_eval::ProcessTaskRunner {
        binary: script_path,
        provider: None,
        model: None,
    };
    let committed = commit_refinement_with_runner(
        &session,
        &agent,
        ready,
        RefinementSource::User,
        Some(&agent_dir),
        None,
        &pa_agent::abort::AbortSignal::never(),
        Some(Arc::new(runner)),
    )
    .await
    .unwrap();
    let evaluation = committed.result.evaluation.expect("evaluation");
    assert!(evaluation.accepted, "{evaluation:?}");
    assert_eq!(evaluation.baseline_passed, 0);
    assert_eq!(evaluation.candidate_passed, 1);
}
