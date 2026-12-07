//! The automatic threshold compaction at the daemon engine's turn boundaries: the TS
//! `_checkCompaction` threshold arm, fired after every settled turn (`agent_end`) and
//! before the next admitted prompt (`_runPreTurnCompaction`). The decision is pa-core's
//! [`AgentSession::auto_compaction_due`]; this module owns the threshold event pair and
//! the persist-and-broadcast contract.

use pa_agent::abort::AbortController;
use serde_json::Value;

use crate::agent_engine::AgentSessionEngine;
use crate::engine::EngineEvent;
use pa_core::session_engine::compact_session::{CompactOutcome, CompactSkip};
use pa_core::session_engine::messages::{CompactionOutcomeKind, CompactionOutcomeReason};

/// The outcome of one turn-boundary threshold check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AutoCompactionRun {
    /// No threshold crossing (or unchanged history after a prior `TooShort`
    /// skip): nothing ran, nothing fired.
    NotDue,
    /// The check fired and failed (or skipped as already compacted); later
    /// in-run threshold checks stay suppressed until the next prompt run.
    Ran,
    /// The check skipped because the transcript is still too short to compact:
    /// threshold checks stay armed so later transcript growth in the same run
    /// can retry, while unchanged history is suppressed.
    TooShort,
    /// A summary committed and the retained context replaced the old context.
    Compacted,
    /// The emit callback cancelled the run (an aborted turn): the caller
    /// stops the turn loop like any other cancelled emit.
    Cancelled,
}

impl AutoCompactionRun {
    /// Whether in-run threshold checks stay armed after this boundary
    /// outcome: a failed summary suppresses the rest of the run's checks;
    /// a committed summary, a plain not-due recheck, and a recoverable
    /// `TooShort` skip keep them armed.
    pub(crate) fn continues_threshold_checks(self) -> bool {
        !matches!(self, Self::Ran)
    }
}

/// What the empty-reply compaction arm (operator directive 2026-12-06)
/// decided for the retried turn: a heavily loaded context that produced
/// an empty final reply gets one forced compaction pass before the
/// ordinary retry re-issues the turn, so a bloated session recovers
/// instead of silently dropping to idle (the 01a20f87 incident).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EmptyReplyCompactionRun {
    /// The pass ran, or cleanly reported its skip/failure (or a guard
    /// declined it): the ordinary retry proceeds on the context that
    /// stands.
    Ran,
    /// The emitter asked to stop: the retry aborts.
    Cancelled,
}

impl AgentSessionEngine {
    /// One forced compaction pass for an empty reply on a heavily loaded
    /// context (see [`EmptyReplyCompactionRun`]): the caller drops the
    /// failed assistant row first and re-issues the turn on whatever
    /// context stands after this pass. At most one pass per turn — the
    /// caller owns the guard — and a skip or failure falls through to the
    /// ordinary retry cleanly.
    pub(crate) fn run_empty_reply_compaction(
        &self,
        emit: &mut dyn FnMut(EngineEvent) -> bool,
    ) -> EmptyReplyCompactionRun {
        let Ok(model) = self.session_model() else {
            return EmptyReplyCompactionRun::Ran;
        };
        // Enablement matches the overflow arm: the compaction settings
        // gate, or a pending model request (consumed below) covers it.
        let pending_scheduled = self
            .session
            .blocking_lock()
            .as_deref()
            .is_some_and(|engine| {
                self.runtime
                    .block_on(async { engine.turn_boundary.compaction_scheduled().await })
            });
        let enabled = self
            .session
            .blocking_lock()
            .as_deref()
            .is_some_and(|engine| engine.session.auto_compaction_enabled());
        if !enabled && !pending_scheduled {
            return EmptyReplyCompactionRun::Ran;
        }
        // Any compaction consumes a pending model request (the overflow
        // arm's rule: it must not double-run at the boundary).
        let custom_instructions = self
            .session
            .blocking_lock()
            .as_deref()
            .and_then(|engine| {
                self.runtime
                    .block_on(async { engine.turn_boundary.take_compaction().await })
            })
            .and_then(|pending| pending.instructions);
        // The run shares the auto-compaction abort slot: an
        // `abort_compaction` command cancels the in-flight summarizer.
        let controller = std::sync::Arc::new(AbortController::new());
        let signal = controller.signal();
        {
            *self
                .auto_compaction_abort
                .lock()
                .expect("auto compaction abort lock") = Some(std::sync::Arc::clone(&controller));
        }
        if !emit(EngineEvent::CompactionStart {
            event: crate::compaction::compaction_start_event(
                CompactionOutcomeReason::EmptyReply.wire(),
                custom_instructions.as_deref(),
            ),
        }) {
            self.clear_auto_compaction_abort(&controller);
            return EmptyReplyCompactionRun::Cancelled;
        }
        let (model, api_key) = self.resolve_request_target(model);
        // The lock covers the clone only; the summarizer call below must not ride it.
        let engine = self.session.blocking_lock().clone();
        let Some(engine) = engine else {
            self.clear_auto_compaction_abort(&controller);
            return EmptyReplyCompactionRun::Ran;
        };
        let outcome = {
            let outcome = self.runtime.block_on(engine.session.compact(
                custom_instructions.as_deref(),
                &model,
                api_key,
                Some(&signal),
            ));
            self.clear_auto_compaction_abort(&controller);
            outcome
        };
        match outcome {
            Ok(CompactOutcome::Ran(run)) => {
                {
                    let guard = self.session.blocking_lock();
                    if let Some(telemetry) = guard
                        .as_deref()
                        .and_then(|engine| engine.telemetry.as_ref())
                    {
                        telemetry.note_compaction(Some(run.duration_ms));
                    }
                }
                if let Some(message) = &run.ipython_state {
                    if !emit(EngineEvent::CustomMessage(
                        crate::session_commands::custom_message_value(message),
                    )) {
                        return EmptyReplyCompactionRun::Cancelled;
                    }
                }
                self.mark_compact_auto_refine_pending();
                let result = crate::compaction::compaction_result_value(&run.result, &run.entry);
                let entry = serde_json::to_value(&run.entry).unwrap_or(Value::Null);
                let event = crate::compaction::compaction_end_success(
                    CompactionOutcomeReason::EmptyReply.wire(),
                    &result,
                    true,
                    custom_instructions.as_deref(),
                );
                if !emit(EngineEvent::Compaction { entry, event }) {
                    return EmptyReplyCompactionRun::Cancelled;
                }
                // The compaction rebuild re-adds the failed reply from the
                // kept tail: drop it again so the retried request is free
                // of it. Unlike the overflow arm's error row, the empty
                // reply persists with its clean `stop` reason, so the drop
                // matches any trailing assistant.
                {
                    let guard = self.session.blocking_lock();
                    if let Some(engine) = guard.as_deref() {
                        self.runtime.block_on(async {
                            engine
                                .session
                                .drop_trailing_assistant(
                                    pa_core::session_engine::TrailingAssistantFilter::Any,
                                )
                                .await;
                        });
                    }
                }
            }
            // A `TooShort` skip or a failed run falls through to the
            // ordinary retry cleanly: the disclosure row records why.
            Ok(CompactOutcome::Skipped(message)) => {
                if !self.emit_unsuccessful_compaction(
                    CompactionOutcomeReason::EmptyReply,
                    CompactionOutcomeKind::Skipped,
                    &format!("Auto-compaction skipped: {message}"),
                    custom_instructions.as_deref(),
                    emit,
                ) {
                    return EmptyReplyCompactionRun::Cancelled;
                }
            }
            Err(error) if pa_agent::abort::is_abort_error(&error) => {
                if !self.emit_unsuccessful_compaction(
                    CompactionOutcomeReason::EmptyReply,
                    CompactionOutcomeKind::Cancelled,
                    "Compaction cancelled",
                    custom_instructions.as_deref(),
                    emit,
                ) {
                    return EmptyReplyCompactionRun::Cancelled;
                }
            }
            Err(error) => {
                if !self.emit_unsuccessful_compaction(
                    CompactionOutcomeReason::EmptyReply,
                    CompactionOutcomeKind::Failed,
                    &format!("Auto-compaction failed: {error:#}"),
                    custom_instructions.as_deref(),
                    emit,
                ) {
                    return EmptyReplyCompactionRun::Cancelled;
                }
            }
        }
        EmptyReplyCompactionRun::Ran
    }

    /// Current `(leaf_id, live_message_count)` snapshot used to detect whether
    /// the transcript grew after a recoverable `TooShort` skip without forcing
    /// full history hydration on windowed file-backed sessions.
    fn compaction_transcript_snapshot(&self) -> Option<(Option<String>, usize)> {
        let engine = self.session.blocking_lock().clone()?;
        Some(self.runtime.block_on(async {
            let leaf_id = {
                let persistence = engine.session.shared_persistence();
                let guard = persistence.lock().await;
                guard.get_leaf_id().map(str::to_string)
            };
            let live_messages = engine.session.agent().state().await.messages.len();
            (leaf_id, live_messages)
        }))
    }

    /// The TS `_checkCompaction` threshold arm at a turn boundary: check the context against
    /// the reserve headroom; when crossed, run one compaction with the `threshold` event
    /// pair, persisting and broadcasting exactly like the `/compact` flow.
    pub(crate) fn run_auto_compaction(
        &self,
        emit: &mut dyn FnMut(EngineEvent) -> bool,
    ) -> AutoCompactionRun {
        // TS runs the summarizer on the session's live model; a fresh
        // startup-chain resolution can land it on a provider the session
        // never used (R8: "No AWS credentials available for Bedrock" in a
        // prime-inference session), so the arm follows the target.
        let Ok(model) = self.session_model() else {
            return AutoCompactionRun::NotDue;
        };
        // TS `_thresholdCompactionNeeded` reads `_runModel()` — the routed image model
        // while a routed turn is armed — so the threshold decision compares against the
        // model that actually serves; the summarizer below stays on the session model.
        let run_model = self
            .armed_image_route()
            .map_or_else(|| model.clone(), |route| route.target.model);
        let due = {
            let guard = self.session.blocking_lock();
            match guard.as_deref() {
                Some(engine) => self
                    .runtime
                    .block_on(async { engine.session.auto_compaction_due(&run_model).await }),
                // No built session: the live context is empty, matching the
                // TS pre-turn check on a fresh session.
                None => false,
            }
        };
        if !due {
            return AutoCompactionRun::NotDue;
        }
        // If a prior check skipped as `TooShort` at this exact transcript
        // state, suppress redundant retries until history grows. Read only
        // `get_leaf_id()` (safe on windowed/unhydrated sessions) plus the live
        // loop message count — never `get_all_entries()`, which requires full
        // history hydration.
        let current_snapshot = self.compaction_transcript_snapshot();
        if let Some(snapshot) = &current_snapshot {
            let mut recorded = self
                .too_short_skip_snapshot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if recorded.as_ref() == Some(snapshot) {
                return AutoCompactionRun::NotDue;
            }
            *recorded = None;
        }
        // TS assigns `_autoCompactionAbortController` for the run's duration: an
        // `abort_compaction` command lands in the slot and cancels the in-flight summarizer.
        // The slot is set before the start event, so an abort sent on that event lands.
        let controller = std::sync::Arc::new(AbortController::new());
        let signal = controller.signal();
        {
            *self
                .auto_compaction_abort
                .lock()
                .expect("auto compaction abort lock") = Some(std::sync::Arc::clone(&controller));
        }
        // TS `_runAutoCompaction` emits the start event before the
        // summarizer runs, so attached surfaces see the loader.
        if !emit(EngineEvent::CompactionStart {
            event: crate::compaction::compaction_start_event("threshold", None),
        }) {
            self.clear_auto_compaction_abort(&controller);
            return AutoCompactionRun::Cancelled;
        }
        pa_core::session_engine::compaction_trace::trace(
            "auto.threshold_start_emitted",
            &serde_json::Value::Null,
        );
        let (model, api_key) = self.resolve_request_target(model);
        // The lock covers the clone only; the summarizer call below must not ride it.
        let engine = self.session.blocking_lock().clone();
        let Some(engine) = engine else {
            self.clear_auto_compaction_abort(&controller);
            return AutoCompactionRun::NotDue;
        };
        let outcome = {
            // The signal drops the summarizer request in flight and lands the
            // pre-commit check; a committed compaction finishes.
            let outcome =
                self.runtime
                    .block_on(engine.session.compact(None, &model, api_key, Some(&signal)));
            self.clear_auto_compaction_abort(&controller);
            outcome
        };
        pa_core::session_engine::compaction_trace::trace(
            "auto.compact_returned",
            &(match &outcome {
                Ok(CompactOutcome::Ran(_)) => {
                    serde_json::json!({ "outcome": "ran" })
                }
                Ok(CompactOutcome::Skipped(_)) => {
                    serde_json::json!({ "outcome": "skipped" })
                }
                // The abort marker is checked before the generic failure, so a
                // cancelled run traces "cancelled".
                Err(error) if pa_agent::abort::is_abort_error(error) => {
                    serde_json::json!({ "outcome": "cancelled" })
                }
                Err(_) => {
                    serde_json::json!({ "outcome": "failed" })
                }
            }),
        );
        match &outcome {
            Ok(CompactOutcome::Ran(run)) => {
                // The post-compaction kernel notice goes out before the settled end (TS
                // `_syncKernelStateAfterCompaction`): its `message_start`/`message_end` pair
                // precedes `compaction_end`.
                if let Some(message) = &run.ipython_state {
                    if !emit(EngineEvent::CustomMessage(
                        crate::session_commands::custom_message_value(message),
                    )) {
                        return AutoCompactionRun::Cancelled;
                    }
                    pa_core::session_engine::compaction_trace::trace(
                        "auto.notice_emitted",
                        &serde_json::Value::Null,
                    );
                }
                // Adoption telemetry (TS `compaction_end` handling counts
                // every completed compaction into the active run).
                {
                    let guard = self.session.blocking_lock();
                    if let Some(telemetry) = guard
                        .as_deref()
                        .and_then(|engine| engine.telemetry.as_ref())
                    {
                        telemetry.note_compaction(Some(run.duration_ms));
                    }
                }
                // TS `_scheduleAutoRefineAfterCompaction`: the compaction
                // arms the compact-trigger review.
                self.mark_compact_auto_refine_pending();
                // The wire result is the TS `CompactionResult` shape (details included).
                let result = crate::compaction::compaction_result_value(&run.result, &run.entry);
                let entry = serde_json::to_value(&run.entry).unwrap_or(Value::Null);
                let event =
                    crate::compaction::compaction_end_success("threshold", &result, false, None);
                if !emit(EngineEvent::Compaction { entry, event }) {
                    return AutoCompactionRun::Cancelled;
                }
                pa_core::session_engine::compaction_trace::trace(
                    "auto.end_emitted",
                    &serde_json::Value::Null,
                );
            }
            // A skip consumed the check (TS `CompactionSkippedError`): the disclosure row
            // goes out with its message pair, then the end event carries the warning.
            Ok(CompactOutcome::Skipped(message)) => {
                if !self.emit_unsuccessful_compaction(
                    CompactionOutcomeReason::Threshold,
                    CompactionOutcomeKind::Skipped,
                    &format!("Auto-compaction skipped: {message}"),
                    None,
                    emit,
                ) {
                    return AutoCompactionRun::Cancelled;
                }
            }
            // An abort before the commit — the dropped summarizer request or the pre-commit
            // signal check (TS `_runAutoCompaction`'s aborted arm, checked before the skip
            // and failure arms).
            Err(error) if pa_agent::abort::is_abort_error(error) => {
                if !self.emit_unsuccessful_compaction(
                    CompactionOutcomeReason::Threshold,
                    CompactionOutcomeKind::Cancelled,
                    "Compaction cancelled",
                    None,
                    emit,
                ) {
                    return AutoCompactionRun::Cancelled;
                }
            }
            // A failed run persists the disclosure row and emits the `compaction_end` failure
            // (TS `_endCompactionUnsuccessfully`: automatic failures carry no `errorSeverity`).
            Err(error) => {
                if !self.emit_unsuccessful_compaction(
                    CompactionOutcomeReason::Threshold,
                    CompactionOutcomeKind::Failed,
                    &format!("Auto-compaction failed: {error:#}"),
                    None,
                    emit,
                ) {
                    return AutoCompactionRun::Cancelled;
                }
            }
        }
        match outcome {
            Ok(CompactOutcome::Ran(_)) => {
                *self
                    .too_short_skip_snapshot
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                AutoCompactionRun::Compacted
            }
            Ok(CompactOutcome::Skipped(message))
                if message == CompactSkip::TooShort.user_message() =>
            {
                let post_skip_snapshot = self.compaction_transcript_snapshot();
                *self
                    .too_short_skip_snapshot
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = post_skip_snapshot;
                AutoCompactionRun::TooShort
            }
            _ => AutoCompactionRun::Ran,
        }
    }
}
