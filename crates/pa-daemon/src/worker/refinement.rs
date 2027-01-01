//! Refinement completion, fenced to the session that scheduled it.

use super::{broadcast_custom_row_locked, EventPump, OutboundFrame, SessionCore};
use crate::session_store::SessionFile;
use pa_core::session_engine::refine::RefinementSource;
use serde_json::{json, Map, Value};
use std::sync::{Arc, Mutex};

pub(crate) fn refine_complete_event(
    result: &pa_core::refinement::RefinementResult,
) -> serde_json::Value {
    json!({
        "type": "refine_complete",
        "result": serde_json::to_value(result).unwrap_or(Value::Null),
    })
}

/// Send a background refinement result only if the session that started
/// the review is still current. Hold the core lock through the broadcast so
/// navigation cannot move the event onto a different session.
pub(super) fn emit_refinement_event_for_session(
    core: &Arc<Mutex<SessionCore>>,
    events: &Arc<EventPump>,
    review_session_id: &str,
    event: Value,
) -> bool {
    emit_refinement_event_for_generation(
        core,
        events,
        review_session_id,
        /*expected_generation*/ None,
        event,
    )
}

pub(crate) fn emit_refinement_event_for_generation(
    core: &Arc<Mutex<SessionCore>>,
    events: &Arc<EventPump>,
    review_session_id: &str,
    expected_generation: Option<&str>,
    event: Value,
) -> bool {
    let mut core = core.lock().unwrap();
    if expected_generation.is_some_and(|generation| core.generation != generation) {
        return false;
    }
    if core.store.as_ref().map(SessionFile::session_id) != Some(review_session_id) {
        return false;
    }
    let sequence = core.last_event_sequence + 1;
    core.last_event_sequence = sequence;
    let meta = crate::protocol::create_daemon_event_meta(
        &core.active_session_id,
        sequence,
        None,
        Some(&core.generation),
    );
    let outbound = crate::protocol::DaemonOutbound::SessionEvent {
        active_session_id: core.active_session_id.clone(),
        event,
        meta: Some(meta),
        rest: Map::default(),
    };
    let payload = serde_json::to_vec(&outbound).unwrap_or_default();
    events.send(OutboundFrame::session_event(payload));
    true
}

pub(crate) fn emit_refinement_row_for_generation(
    core: &Arc<Mutex<SessionCore>>,
    events: &Arc<EventPump>,
    review_session_id: &str,
    expected_generation: Option<&str>,
    message: &Value,
) -> bool {
    let mut core = core.lock().unwrap();
    if expected_generation.is_some_and(|generation| core.generation != generation) {
        return false;
    }
    {
        let Some(store) = core.store.as_mut() else {
            return false;
        };
        if store.session_id() != review_session_id {
            pa_core::session_engine::compaction_trace::trace(
                "autorefine.rows_dropped_session_moved",
                &serde_json::Value::Null,
            );
            return false;
        }
        let _ = store.persist_entry(
            "custom_message",
            json!({
                "customType": message.get("customType").cloned().unwrap_or(Value::Null),
                "content": message.get("content").cloned().unwrap_or(Value::Null),
                "display": message.get("display").cloned().unwrap_or(Value::Bool(true)),
                "details": message.get("details").cloned().unwrap_or(Value::Null),
            }),
        );
    }
    #[cfg(test)]
    crate::worker::tests::BEFORE_REFINEMENT_ROW_BROADCAST.with(|hook| {
        if let Some(hook) = hook.borrow_mut().take() {
            hook();
        }
    });
    // Persistence and both frames belong to the same session generation. A
    // navigation cannot replace the store between the check and either send.
    broadcast_custom_row_locked(&mut core, events, message);
    true
}

/// Emit one finished refinement: its durable rows and `refine_complete`, or
/// `refine_failed` naming who triggered it (print mode fails its run on a
/// `/refine` command's failure only).
pub(super) fn emit_refinement_outcome(
    core: &Arc<Mutex<SessionCore>>,
    events: &Arc<EventPump>,
    session_id: &str,
    generation: &str,
    source: RefinementSource,
    result: anyhow::Result<pa_core::session_engine::refine::CommittedRefinement>,
) {
    match result {
        Ok(committed) => {
            for row in committed.rows {
                if let Ok(value) =
                    serde_json::to_value(pa_types::session::AgentMessage::Custom(row))
                {
                    emit_refinement_row_for_generation(
                        core,
                        events,
                        session_id,
                        Some(generation),
                        &value,
                    );
                }
            }
            {
                let mut guard = core.lock().unwrap();
                if matches_refinement_target(&guard, session_id, generation) {
                    guard.last_user_refine_error = None;
                }
            }
            emit_refinement_event_for_generation(
                core,
                events,
                session_id,
                Some(generation),
                refine_complete_event(&committed.result),
            );
        }
        Err(error) => {
            let message = format!("{error:#}");
            if source == RefinementSource::User {
                let mut guard = core.lock().unwrap();
                if matches_refinement_target(&guard, session_id, generation) {
                    guard.last_user_refine_error = Some(message.clone());
                }
            }
            emit_refinement_event_for_generation(
                core,
                events,
                session_id,
                Some(generation),
                json!({
                    "type": "refine_failed",
                    "error": message,
                    "source": source.as_str(),
                }),
            );
        }
    }
}

fn matches_refinement_target(core: &SessionCore, session_id: &str, generation: &str) -> bool {
    core.generation == generation
        && core
            .store
            .as_ref()
            .map(crate::session_store::SessionFile::session_id)
            == Some(session_id)
}

#[cfg(test)]
mod tests;
