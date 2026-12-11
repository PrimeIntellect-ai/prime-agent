//! The print runtime's turn-boundary compaction checks: the overflow
//! compact-and-retry plus the requested/threshold arms, at the settled-turn
//! boundary and before every admitted prompt (a pre-turn compaction never
//! re-issues). A success schedules the auto-refine review; json mode streams
//! the wire events, text mode stays quiet.

use pa_core::session_engine::compact_session::{CompactOutcome, CompactRun};
use pa_core::session_engine::engine::SessionEngine;
use pa_core::session_engine::messages::{CompactionOutcomeKind, CompactionOutcomeReason};
use pa_core::session_engine::provider_adapter::json_round_trip;
use pa_core::session_engine::provider_retry::is_context_overflow_failure;
use pa_core::session_engine::TrailingAssistantFilter;
use pa_types::ai::Model;
use pa_types::session::AgentMessage as SessionAgentMessage;
use serde_json::{json, Value};

mod events;

use events::{compaction_end_success_event, compaction_start_event};

mod compaction_arms;

use compaction_arms::{OverflowBoundary, OverflowOutcome, OverflowRecovery};

#[cfg(test)]
use compaction_arms::OVERFLOW_RECOVERY_FAILED_MESSAGE;

mod autorefine;

use autorefine::RefineSurface;

use crate::print_auto_retry::{PrintAutoRetry, PrintRetryCancel, TurnAdmission};

/// Where the boundary's json events go: stdout in the product, a captured
/// buffer in tests.
type EventSink = std::sync::Arc<dyn Fn(&serde_json::Value) + Send + Sync>;

/// The print loop's turn-boundary state: the one-attempt overflow machine, the
/// compact-trigger auto-refine bookkeeping, and the json/text output mode.
pub(crate) struct TurnBoundary {
    recovery: OverflowRecovery,
    refinement_reports: Vec<tokio::task::JoinHandle<()>>,
    /// Set by a failed `/refine` command's report: the print run exits 1.
    refine_command_failed: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// A successful compaction schedules the compact-trigger auto-refine
    /// review for the next serialized checkpoint (or the disposal drain).
    compact_auto_refine_pending: bool,
    /// (millis) Every review attempt — decline, success, or failure —
    /// stamps the cooldown window.
    last_auto_refine_review_at: Option<u64>,
    /// The settled non-error, non-aborted assistant turns since the run's
    /// start or the last review.
    assistant_turns_since_review: u32,
    /// The entry-count baseline the turn counter diffs against; set at
    /// the first pre-turn check, so resumed history never counts.
    entry_baseline: Option<usize>,
    /// json mode streams the session events on stdout; text mode reads
    /// the durable rows through the headless terminal result.
    json_mode: bool,
    sink: EventSink,
    /// The provider auto-retry the admitted turns run under. `new` keeps
    /// the no-retry default for boundaries without a settings context
    /// (verification beds); the print root and its inline children install
    /// the settings-resolved wiring.
    auto_retry: PrintAutoRetry,
    retry_cancel: std::sync::Arc<PrintRetryCancel>,
}

impl TurnBoundary {
    pub(crate) fn new(json_mode: bool) -> Self {
        Self {
            recovery: OverflowRecovery::Idle,
            refinement_reports: Vec::new(),
            refine_command_failed: std::sync::Arc::default(),
            compact_auto_refine_pending: false,
            last_auto_refine_review_at: None,
            assistant_turns_since_review: 0,
            entry_baseline: None,
            json_mode,
            sink: std::sync::Arc::new(|event| println!("{event}")),
            auto_retry: PrintAutoRetry::disabled(json_mode),
            retry_cancel: std::sync::Arc::new(PrintRetryCancel::new()),
        }
    }

    /// Install the settings-resolved provider auto-retry (the print root):
    /// every turn this boundary admits — a CLI prompt or a goal or
    /// autonomous continuation — runs under the shared retry loop.
    pub(crate) fn with_auto_retry(
        mut self,
        auto_retry: PrintAutoRetry,
        retry_cancel: std::sync::Arc<PrintRetryCancel>,
    ) -> Self {
        self.auto_retry = auto_retry;
        self.retry_cancel = retry_cancel;
        self
    }

    /// The installed provider auto-retry (the print root's wiring; the
    /// prompt loop re-issues its settled turns through it).
    pub(crate) fn auto_retry(&self) -> &PrintAutoRetry {
        &self.auto_retry
    }

    /// The installed retry-cancel state (a Ctrl-C during a retry backoff):
    /// the prompt loop and the quiescence drive stop on it.
    pub(crate) fn retry_cancel(&self) -> &std::sync::Arc<PrintRetryCancel> {
        &self.retry_cancel
    }

    /// A boundary with an explicit event sink (json-mode event-capture
    /// verifiers; the product path always uses [`TurnBoundary::new`]).
    #[cfg(test)]
    pub(crate) fn with_sink(json_mode: bool, sink: EventSink) -> Self {
        Self {
            recovery: OverflowRecovery::Idle,
            refinement_reports: Vec::new(),
            refine_command_failed: std::sync::Arc::default(),
            compact_auto_refine_pending: false,
            last_auto_refine_review_at: None,
            assistant_turns_since_review: 0,
            entry_baseline: None,
            json_mode,
            sink,
            auto_retry: PrintAutoRetry::disabled(json_mode),
            retry_cancel: std::sync::Arc::new(PrintRetryCancel::new()),
        }
    }

    /// The pre-turn check before an admitted prompt: an aborted trailing
    /// turn drops any pending model request, then the same arm order as
    /// the settled boundary (the requested/threshold arms only when the
    /// overflow arm stayed silent). A pre-turn compaction never re-issues:
    /// the admitted prompt continues on the compacted context.
    pub(crate) async fn run_pre_turn(
        &mut self,
        engine: &SessionEngine,
        model: &Model,
        api_key: Option<String>,
    ) -> Result<(), String> {
        // An aborted trailing assistant drops any pending model request
        // (the pre-prompt path never returns early).
        if matches!(
            engine.session.last_assistant_message().await,
            Some(SessionAgentMessage::Assistant(wire))
                if wire.stop_reason == pa_types::ai::StopReason::Aborted
        ) {
            engine.turn_boundary.clear_pending().await;
        }
        // When the overflow arm fires, the requested/threshold arms never run in
        // the same pass (the overflow run consumes the pending request).
        let outcome = self
            .overflow_recovery_attempt(engine, model, api_key.clone(), OverflowBoundary::PreTurn)
            .await?;
        if self.entry_baseline.is_none() {
            self.entry_baseline = Some(engine.session.entries().await.len());
        }
        if matches!(outcome, OverflowOutcome::NotApplicable) {
            self.requested_and_threshold_arms(engine, model, api_key)
                .await?;
        }
        self.reset();
        Ok(())
    }

    /// The settled-turn boundary: the checkpoint's auto-refine consumption, then the
    /// overflow arm with its retry loop, then the requested and threshold arms.
    pub(crate) async fn run_at_settled_turn(
        &mut self,
        engine: &SessionEngine,
        model: &Model,
        api_key: Option<String>,
    ) -> Result<(), String> {
        self.count_settled_turns(engine).await;
        self.consume_compact_auto_refine(engine, model, api_key.clone(), RefineSurface::Checkpoint);
        let arm_finished = loop {
            let outcome = self
                .overflow_recovery_attempt(
                    engine,
                    model,
                    api_key.clone(),
                    OverflowBoundary::SettledTurn,
                )
                .await?;
            if let OverflowOutcome::RetryTurn = outcome {
                self.consume_compact_auto_refine(
                    engine,
                    model,
                    api_key.clone(),
                    RefineSurface::Checkpoint,
                );
            } else {
                break matches!(outcome, OverflowOutcome::Finished);
            }
        };
        if !arm_finished {
            self.requested_and_threshold_arms(engine, model, api_key.clone())
                .await?;
        }
        // The requested refinement runs whenever the turn did not
        // re-issue (a retried turn consumes it at its own boundary).
        if let Some(pending) = engine.start_pending_refinement(model, api_key).await {
            self.report_background_refinement(pending, /*fails_run*/ false);
        }
        Ok(())
    }

    /// Admit one autonomous continuation turn through the same boundary pair the
    /// CLI prompts run: the arms belong to the session loop, not the prompt loop.
    /// Returns `Ok(false)` when the continuation was aborted or cancelled during
    /// retry backoff so callers stop without running `run_at_settled_turn` or
    /// subsequent queued turns.
    pub(crate) async fn admit_continuation(
        &mut self,
        engine: &SessionEngine,
        model: &Model,
        api_key: Option<String>,
        prompt: &str,
    ) -> Result<bool, String> {
        if self.retry_cancel.is_cancelled() {
            return Ok(false);
        }
        self.run_pre_turn(engine, model, api_key.clone()).await?;
        // The continuation turn runs under the same retry wrapper the CLI
        // prompts use: a transient provider failure backs off and
        // re-issues here too.
        let settled = self
            .auto_retry
            .run_turn(
                engine,
                TurnAdmission::Prompt {
                    text: prompt,
                    images: Vec::new(),
                    options: pa_core::session_engine::PromptOptions {
                        streaming_behavior: Some(
                            pa_core::session_engine::StreamingBehavior::FollowUp,
                        ),
                        queue_if_busy: true,
                        ..Default::default()
                    },
                },
                &self.retry_cancel,
            )
            .await
            .map_err(|error| format!("{error:#}"))?;
        if settled.stop_reason == pa_agent::types::StopReason::Aborted
            || self.retry_cancel.is_cancelled()
        {
            return Ok(false);
        }
        self.run_at_settled_turn(engine, model, api_key).await?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests;
