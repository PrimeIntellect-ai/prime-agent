use super::{
    compaction_end_success_event, compaction_start_event, is_context_overflow_failure,
    json_round_trip, CompactOutcome, CompactionOutcomeKind, CompactionOutcomeReason, Model,
    SessionAgentMessage, SessionEngine, TrailingAssistantFilter, TurnBoundary,
};

pub(super) const OVERFLOW_RECOVERY_FAILED_MESSAGE: &str = "Context overflow recovery failed after one compact-and-retry attempt. Try reducing context or switching to a larger-context model.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum OverflowRecovery {
    #[default]
    Idle,
    Attempted,
    Reported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum OverflowBoundary {
    SettledTurn,
    PreTurn,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum OverflowOutcome {
    NotApplicable,
    RetryTurn,
    Finished,
}

impl TurnBoundary {
    pub(crate) fn reset(&mut self) {
        self.recovery = OverflowRecovery::Idle;
    }

    pub(super) async fn requested_and_threshold_arms(
        &mut self,
        engine: &SessionEngine,
        model: &Model,
        api_key: Option<String>,
    ) -> Result<(), String> {
        let scheduled = engine.turn_boundary.scheduled_compaction().await;
        if let Some(pending) = &scheduled {
            self.emit_json(&compaction_start_event(
                CompactionOutcomeReason::Requested.wire(),
                pending.instructions.as_deref(),
            ));
        }
        match engine
            .consume_pending_compaction(model, api_key.clone(), None)
            .await
        {
            Some(Ok(CompactOutcome::Ran(run))) => {
                if let Some(telemetry) = engine.telemetry.as_ref() {
                    telemetry.note_compaction(Some(run.duration_ms));
                }
                self.compact_auto_refine_pending = true;
                self.emit_ipython_state_row(&run);
                self.emit_json(&compaction_end_success_event(
                    CompactionOutcomeReason::Requested.wire(),
                    &run,
                    false,
                    scheduled
                        .as_ref()
                        .and_then(|pending| pending.instructions.as_deref()),
                ));
            }
            Some(Ok(CompactOutcome::Skipped(message))) => {
                self.end_unsuccessfully(
                    engine,
                    CompactionOutcomeReason::Requested,
                    CompactionOutcomeKind::Skipped,
                    &format!("Requested compaction skipped: {message}"),
                    scheduled
                        .as_ref()
                        .and_then(|pending| pending.instructions.as_deref()),
                )
                .await;
            }
            Some(Err(error)) => {
                self.end_unsuccessfully(
                    engine,
                    CompactionOutcomeReason::Requested,
                    CompactionOutcomeKind::Failed,
                    &format!("Requested compaction failed: {error:#}"),
                    scheduled
                        .as_ref()
                        .and_then(|pending| pending.instructions.as_deref()),
                )
                .await;
            }
            None => {
                if engine.session.auto_compaction_due(model).await {
                    self.emit_json(&compaction_start_event(
                        CompactionOutcomeReason::Threshold.wire(),
                        None,
                    ));
                    match engine.session.compact(None, model, api_key, None).await {
                        Ok(CompactOutcome::Ran(run)) => {
                            if let Some(telemetry) = engine.telemetry.as_ref() {
                                telemetry.note_compaction(Some(run.duration_ms));
                            }
                            self.compact_auto_refine_pending = true;
                            self.emit_ipython_state_row(&run);
                            self.emit_json(&compaction_end_success_event(
                                CompactionOutcomeReason::Threshold.wire(),
                                &run,
                                false,
                                None,
                            ));
                        }
                        Ok(CompactOutcome::Skipped(message)) => {
                            self.end_unsuccessfully(
                                engine,
                                CompactionOutcomeReason::Threshold,
                                CompactionOutcomeKind::Skipped,
                                &format!("Auto-compaction skipped: {message}"),
                                None,
                            )
                            .await;
                        }
                        Err(error) => {
                            self.end_unsuccessfully(
                                engine,
                                CompactionOutcomeReason::Threshold,
                                CompactionOutcomeKind::Failed,
                                &format!("Auto-compaction failed: {error:#}"),
                                None,
                            )
                            .await;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) async fn overflow_recovery_attempt(
        &mut self,
        engine: &SessionEngine,
        model: &Model,
        api_key: Option<String>,
        boundary: OverflowBoundary,
    ) -> Result<OverflowOutcome, String> {
        let Some(SessionAgentMessage::Assistant(wire)) =
            engine.session.last_assistant_message().await
        else {
            return Ok(OverflowOutcome::NotApplicable);
        };
        if wire.stop_reason != pa_types::ai::StopReason::Error {
            self.reset();
            return Ok(OverflowOutcome::NotApplicable);
        }
        if wire.provider != model.provider || wire.model != model.id {
            return Ok(OverflowOutcome::NotApplicable);
        }
        if engine
            .session
            .latest_compaction_timestamp()
            .await
            .is_some_and(|timestamp| wire.timestamp <= timestamp)
        {
            return Ok(OverflowOutcome::NotApplicable);
        }
        let pending_scheduled = engine.turn_boundary.compaction_scheduled().await;
        if !engine.session.auto_compaction_enabled() && !pending_scheduled {
            return Ok(OverflowOutcome::NotApplicable);
        }
        let Some(assistant) = json_round_trip::<_, pa_agent::types::AssistantMessage>(&wire) else {
            return Ok(OverflowOutcome::NotApplicable);
        };
        if !is_context_overflow_failure(&assistant, model.context_window) {
            return Ok(OverflowOutcome::NotApplicable);
        }
        match self.recovery {
            OverflowRecovery::Attempted => {
                self.recovery = OverflowRecovery::Reported;
                self.end_unsuccessfully(
                    engine,
                    CompactionOutcomeReason::Overflow,
                    CompactionOutcomeKind::Failed,
                    OVERFLOW_RECOVERY_FAILED_MESSAGE,
                    None,
                )
                .await;
                return Ok(OverflowOutcome::Finished);
            }
            OverflowRecovery::Reported => return Ok(OverflowOutcome::NotApplicable),
            OverflowRecovery::Idle => self.recovery = OverflowRecovery::Attempted,
        }
        engine
            .session
            .drop_trailing_assistant(TrailingAssistantFilter::Any)
            .await;
        let custom_instructions = engine
            .turn_boundary
            .take_compaction()
            .await
            .and_then(|pending| pending.instructions);
        self.emit_json(&compaction_start_event(
            CompactionOutcomeReason::Overflow.wire(),
            custom_instructions.as_deref(),
        ));
        let outcome = engine
            .session
            .compact(custom_instructions.as_deref(), model, api_key, None)
            .await;
        match outcome {
            Ok(CompactOutcome::Ran(run)) => {
                self.compact_auto_refine_pending = true;
                self.emit_ipython_state_row(&run);
                if let Some(telemetry) = engine.telemetry.as_ref() {
                    telemetry.note_compaction(Some(run.duration_ms));
                }
                self.emit_json(&compaction_end_success_event(
                    CompactionOutcomeReason::Overflow.wire(),
                    &run,
                    true,
                    custom_instructions.as_deref(),
                ));
                engine
                    .session
                    .drop_trailing_assistant(TrailingAssistantFilter::ErrorOnly)
                    .await;
                if boundary == OverflowBoundary::PreTurn {
                    return Ok(OverflowOutcome::Finished);
                }
                engine
                    .session
                    .agent()
                    .continue_run()
                    .await
                    .map_err(|error| format!("{error:#}"))?;
                engine.session.agent().wait_for_idle().await;
                Ok(OverflowOutcome::RetryTurn)
            }
            Ok(CompactOutcome::Skipped(message)) => {
                self.end_unsuccessfully(
                    engine,
                    CompactionOutcomeReason::Overflow,
                    CompactionOutcomeKind::Skipped,
                    &format!("Auto-compaction skipped: {message}"),
                    custom_instructions.as_deref(),
                )
                .await;
                Ok(OverflowOutcome::Finished)
            }
            Err(error) => {
                self.end_unsuccessfully(
                    engine,
                    CompactionOutcomeReason::Overflow,
                    CompactionOutcomeKind::Failed,
                    &format!("Context overflow recovery failed: {error:#}"),
                    custom_instructions.as_deref(),
                )
                .await;
                Ok(OverflowOutcome::Finished)
            }
        }
    }
}
