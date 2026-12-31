use super::emit_refinement_outcome;
use crate::session_store::SessionFile;
use crate::worker::{EventPump, SessionCore};
use pa_core::refinement::RefinementResult;
use pa_core::session_engine::refine::{CommittedRefinement, RefinementSource};
use std::sync::{Arc, Mutex};

fn empty_committed() -> CommittedRefinement {
    CommittedRefinement {
        result: RefinementResult {
            id: "ref_1".to_string(),
            summary: "ok".to_string(),
            rationale: String::new(),
            expected_outcome: String::new(),
            applied_edits: Vec::new(),
            harness_state_path: "/tmp/harness.json".to_string(),
            rollback_of: None,
            scope: None,
        },
        rows: Vec::new(),
    }
}

#[test]
fn emit_refinement_outcome_records_and_clears_user_refine_error_by_file_session_id_and_generation()
{
    let store = SessionFile::create("/tmp", None, 0);
    let file_session_id = store.session_id().to_string();
    let mut core = SessionCore::test_core(Some(store), "/tmp".to_string());
    core.active_session_id = "active-worker-distinct-from-file-id".to_string();
    core.generation = "gen-2".to_string();
    assert_ne!(core.active_session_id, file_session_id);

    let core = Arc::new(Mutex::new(core));
    let events = Arc::new(EventPump::new());

    // Passing active_session_id or a stale generation must not store an error.
    emit_refinement_outcome(
        &core,
        &events,
        "active-worker-distinct-from-file-id",
        "gen-2",
        RefinementSource::User,
        Err(anyhow::anyhow!("wrong id")),
    );
    emit_refinement_outcome(
        &core,
        &events,
        &file_session_id,
        "gen-1",
        RefinementSource::User,
        Err(anyhow::anyhow!("stale generation")),
    );
    emit_refinement_outcome(
        &core,
        &events,
        &file_session_id,
        "gen-2",
        RefinementSource::Auto,
        Err(anyhow::anyhow!("auto failure")),
    );
    assert_eq!(core.lock().unwrap().last_user_refine_error, None);

    // Matching file session id + generation records the user refine error.
    emit_refinement_outcome(
        &core,
        &events,
        &file_session_id,
        "gen-2",
        RefinementSource::User,
        Err(anyhow::anyhow!("Refiner did not return a JSON object")),
    );
    assert_eq!(
        core.lock().unwrap().last_user_refine_error.as_deref(),
        Some("Refiner did not return a JSON object")
    );

    // A stale generation's success must not clear the current error.
    emit_refinement_outcome(
        &core,
        &events,
        &file_session_id,
        "gen-1",
        RefinementSource::User,
        Ok(empty_committed()),
    );
    assert_eq!(
        core.lock().unwrap().last_user_refine_error.as_deref(),
        Some("Refiner did not return a JSON object")
    );

    // Matching file session id + generation success clears the stored error.
    emit_refinement_outcome(
        &core,
        &events,
        &file_session_id,
        "gen-2",
        RefinementSource::User,
        Ok(empty_committed()),
    );
    assert_eq!(core.lock().unwrap().last_user_refine_error, None);
}
