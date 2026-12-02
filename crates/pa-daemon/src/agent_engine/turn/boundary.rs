//! The turn boundary: the boundary run (compaction + overflow arms +
//! goal continuation), the stale boundary-request drop, and the
//! auto-compaction abort clear.
use super::{AbortController, AgentSessionEngine, BoundaryRun, EngineEvent, Value};
use crate::engine::SessionEngine as _;

impl AgentSessionEngine {
    /// Clear the automatic-compaction abort slot when `controller`'s run
    /// settles: only the run that assigned the controller clears it.
    pub(crate) fn clear_auto_compaction_abort(&self, controller: &std::sync::Arc<AbortController>) {
        let mut slot = self
            .auto_compaction_abort
            .lock()
            .expect("auto compaction abort lock");
        if slot
            .as_ref()
            .is_some_and(|live| std::sync::Arc::ptr_eq(live, controller))
        {
            *slot = None;
        }
    }

    /// Drop pending turn-boundary requests (aborted turns clear both).
    pub(super) fn drop_turn_boundary_requests(&self) {
        let guard = self.session.blocking_lock();
        if let Some(engine) = guard.as_deref() {
            self.runtime.block_on(engine.turn_boundary.clear_pending());
        }
    }

    /// Consume pending `compact.run`/`refine.run` requests at the settled
    /// turn boundary, compaction first, then refinement. A consumed
    /// compaction stops the run on purpose; the model resumes on the next
    /// prompt.
    pub(super) fn run_turn_boundary(
        &self,
        emit: &mut dyn FnMut(EngineEvent) -> bool,
    ) -> BoundaryRun {
        // Fast path: nothing scheduled (the common turn).
        let has_pending = {
            let guard = self.session.blocking_lock();
            match guard.as_deref() {
                Some(engine) => self.runtime.block_on(async {
                    engine.turn_boundary.compaction_scheduled().await
                        || engine.turn_boundary.refine_pending().await
                }),
                None => false,
            }
        };
        if !has_pending {
            return BoundaryRun::Proceed;
        }
        // The session's live model, never a fresh startup-chain resolution
        // (a re-resolution landed the summarizer on an unconfigured
        // provider).
        let model = match self.session_model() {
            Ok(model) => model,
            Err(error) => {
                eprintln!("pa-daemon: boundary request could not resolve a model: {error:#}");
                return BoundaryRun::Proceed;
            }
        };
        let (model, api_key) = self.resolve_request_target(model);
        // The start event goes out before the summarizer runs, carrying the
        // pending instructions.
        let scheduled = {
            let guard = self.session.blocking_lock();
            match guard.as_deref() {
                Some(engine) => self
                    .runtime
                    .block_on(async { engine.turn_boundary.scheduled_compaction().await }),
                None => None,
            }
        };
        // The requested run owns the abort slot for its duration: an
        // `abort_compaction` lands in the slot and cancels the in-flight
        // summarizer. The slot is set before the start event, so an abort
        // sent on that event lands.
        let controller = std::sync::Arc::new(AbortController::new());
        let signal = controller.signal();
        {
            *self
                .auto_compaction_abort
                .lock()
                .expect("auto compaction abort lock") = Some(std::sync::Arc::clone(&controller));
        }
        if let Some(pending) = scheduled {
            if !emit(EngineEvent::CompactionStart {
                event: crate::compaction::compaction_start_event(
                    "requested",
                    pending.instructions.as_deref(),
                ),
            }) {
                self.clear_auto_compaction_abort(&controller);
                return BoundaryRun::Cancelled;
            }
        }
        let compaction = {
            // The lock covers the clone only; the summarizer call below must not ride it.
            let engine = self.session.blocking_lock().clone();
            let Some(engine) = engine else {
                self.clear_auto_compaction_abort(&controller);
                return BoundaryRun::Proceed;
            };
            let consumed = self.runtime.block_on(async {
                engine
                    .consume_pending_compaction(&model, api_key, Some(&signal))
                    .await
            });
            self.clear_auto_compaction_abort(&controller);
            consumed
        };
        // The kernel's scheduled `refine.run` consumes here: the pending
        // refinement is the refinement child's, so the boundary spawns it
        // (fire-and-wake) — the session lock and the compaction flight are
        // never held; the child's proposal applies when it settles.
        {
            let guard = self.session.blocking_lock();
            let pending = match guard.as_deref() {
                Some(engine) => self
                    .runtime
                    .block_on(async { engine.turn_boundary.take_refine().await }),
                None => None,
            };
            drop(guard);
            if let Some(pending) = pending {
                let options = pa_core::session_engine::refine::RefineOptions {
                    global: pending.global,
                    instructions: pending.instructions,
                    rollback_id: None,
                };
                if let Err(error) = self.spawn_refinement_child(
                    options,
                    pa_core::session_engine::refine::RefinementSource::SelfRefine,
                ) {
                    eprintln!("pa-daemon: the requested refinement failed: {error:#}");
                    if !emit(EngineEvent::RefineFailed {
                        error: format!("{error:#}"),
                        source: pa_core::session_engine::refine::RefinementSource::SelfRefine,
                    }) {
                        return BoundaryRun::Cancelled;
                    }
                }
            }
        }
        let mut stopped_for_compaction = false;
        let mut compacted = false;
        match compaction {
            Some(Ok(pa_core::session_engine::compact_session::CompactOutcome::Ran(run))) => {
                // The post-compaction kernel notice goes out before the settled end;
                // its pair precedes `compaction_end`.
                if let Some(message) = &run.ipython_state {
                    if !emit(EngineEvent::CustomMessage(
                        crate::session_commands::custom_message_value(message),
                    )) {
                        return BoundaryRun::Cancelled;
                    }
                }
                {
                    let guard = self.session.blocking_lock();
                    if let Some(telemetry) = guard
                        .as_deref()
                        .and_then(|engine| engine.telemetry.as_ref())
                    {
                        telemetry.note_compaction(Some(run.duration_ms));
                    }
                }
                // The run stops on purpose; the worker services the armed review off
                // the settle (never before the `Done`).
                self.mark_compact_auto_refine_pending();
                let entry = serde_json::to_value(&run.entry).unwrap_or(Value::Null);
                // The wire result is the `CompactionResult` shape; the event reason
                // is `requested`.
                let result = crate::compaction::compaction_result_value(&run.result, &run.entry);
                let event =
                    crate::compaction::compaction_end_success("requested", &result, false, None);
                if !emit(EngineEvent::Compaction { entry, event }) {
                    return BoundaryRun::Cancelled;
                }
                stopped_for_compaction = true;
                compacted = true;
            }
            // A skip consumed the request: the disclosure row goes out
            // with its pair, then the end event carries the TS warning.
            Some(Ok(pa_core::session_engine::compact_session::CompactOutcome::Skipped(
                message,
            ))) => {
                eprintln!("pa-daemon: requested compaction skipped: {message}");
                if !self.emit_unsuccessful_compaction(
                    pa_core::session_engine::messages::CompactionOutcomeReason::Requested,
                    pa_core::session_engine::messages::CompactionOutcomeKind::Skipped,
                    &format!("Requested compaction skipped: {message}"),
                    None,
                    emit,
                ) {
                    return BoundaryRun::Cancelled;
                }
                stopped_for_compaction = true;
            }
            Some(Err(error)) => {
                // An aborted run is user-initiated, not a failure: the request is
                // consumed either way, so the run stops.
                let cancelled = pa_agent::abort::is_abort_error(&error);
                let message = if cancelled {
                    "Requested compaction cancelled".to_string()
                } else {
                    eprintln!("pa-daemon: requested compaction failed: {error:#}");
                    format!("Requested compaction failed: {error:#}")
                };
                let outcome = if cancelled {
                    pa_core::session_engine::messages::CompactionOutcomeKind::Cancelled
                } else {
                    pa_core::session_engine::messages::CompactionOutcomeKind::Failed
                };
                if !self.emit_unsuccessful_compaction(
                    pa_core::session_engine::messages::CompactionOutcomeReason::Requested,
                    outcome,
                    &message,
                    None,
                    emit,
                ) {
                    return BoundaryRun::Cancelled;
                }
                stopped_for_compaction = true;
            }
            None => {}
        }

        if stopped_for_compaction {
            BoundaryRun::StoppedForCompaction { compacted }
        } else {
            BoundaryRun::Proceed
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_engine::tests::{admit, faux_engine_with_settings};
    use crate::agent_engine::FAUX_TEST_LOCK;
    use pa_core::session_engine::turn_boundary::PendingRefine;
    use serde_json::json;

    #[test]
    fn a_requested_refinement_without_children_refuses_visibly() {
        // The fire-and-wake contract: the boundary's pending refinement is
        // the refinement child's spawn — a standalone engine (no child
        // runtime) refuses visibly; the apply never runs inline here.
        let _faux = FAUX_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (engine, _dir) =
            faux_engine_with_settings(&json!({"responses": [{"text": "seed reply"}]}), 1);
        admit(&engine, "seed turn".to_string(), &mut Vec::new());
        {
            let guard = engine.session.blocking_lock();
            let session = guard.as_ref().expect("built session");
            engine
                .runtime
                .block_on(session.turn_boundary.schedule_refine(PendingRefine {
                    instructions: Some("Verify the completed outcome".to_string()),
                    global: false,
                }));
        }
        let mut events = Vec::new();
        let boundary = engine.run_turn_boundary(&mut |event| {
            events.push(event);
            true
        });
        assert!(matches!(boundary, BoundaryRun::Proceed));
        let failure = events
            .iter()
            .find(|event| matches!(event, EngineEvent::RefineFailed { .. }))
            .expect("the refusal surfaced");
        let EngineEvent::RefineFailed { error, .. } = failure else {
            unreachable!("matched above")
        };
        assert!(
            error.contains("daemon-backed"),
            "the refusal names the gate: {error}"
        );
        assert!(
            events.iter().all(|event| {
                !matches!(
                    event,
                    EngineEvent::CustomMessage(row) if row["customType"] == "refinement_outcome"
                )
            }),
            "no inline apply ran at the boundary: {events:?}"
        );
        let pending = {
            let guard = engine.session.blocking_lock();
            let session = guard.as_ref().expect("built session");
            engine
                .runtime
                .block_on(session.turn_boundary.refine_pending())
        };
        assert!(!pending, "the pending request was consumed");
    }
}
