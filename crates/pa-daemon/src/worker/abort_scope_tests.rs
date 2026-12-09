use super::*;

#[tokio::test]
async fn the_scoped_abort_targets_only_the_detached_cell() {
    let worker = agent_message_tests::created_worker().await;
    let queued = worker
        .dispatch("steer", &json!({ "message": "parked row" }))
        .await;
    assert!(queued.success, "steer failed: {queued:?}");

    let scoped = worker
        .dispatch("abort", &json!({ "scope": "background_cell" }))
        .await;
    assert!(scoped.success, "the scoped abort failed: {scoped:?}");
    {
        let core = worker.core.lock().unwrap();
        assert!(
            !core.abort_requested,
            "the scoped arm never requests the full abort"
        );
        assert!(!core.turn_cancelled, "the scoped arm never cancels a turn");
        assert!(
            !core.queued_input_suspended,
            "the scoped arm never suspends the queue"
        );
        assert!(
            !core.steering.is_empty(),
            "the parked row survives the scoped abort"
        );
    }

    let unknown = worker
        .dispatch("abort", &json!({ "scope": "nonsense" }))
        .await;
    assert!(
        !unknown.success,
        "an unknown scope must be rejected: {unknown:?}"
    );
    {
        let core = worker.core.lock().unwrap();
        assert!(!core.abort_requested, "a rejected scope never aborts");
        assert!(
            !core.queued_input_suspended,
            "a rejected scope never suspends the queue"
        );
        assert!(!core.steering.is_empty(), "the parked row stays");
    }

    let full = worker.dispatch("abort", &json!({})).await;
    assert!(full.success, "the full abort failed: {full:?}");
    {
        let core = worker.core.lock().unwrap();
        assert!(core.abort_requested, "the full abort requests the abort");
        assert!(
            core.queued_input_suspended,
            "the full abort suspends the queue"
        );
    }
}
