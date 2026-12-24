//! RPC drives the agent directly, without the worker's outer turn loop.
//! Check at each provider boundary, including tool and queued continuations.
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use pa_agent::abort::AbortSignal;
use pa_agent::types::AgentMessage;
use pa_core::session_engine::compact_session::{CompactOutcome, CompactSkip};
use pa_core::session_engine::engine::SessionEngine;

use pa_core::session_engine::messages::{CompactionOutcomeKind, CompactionOutcomeReason};

use super::commands::RpcState;
use super::prompt_commands::write_command_row;
use crate::compaction::{compaction_end_success, compaction_result_value, compaction_start_event};

impl RpcState {
    /// Each run gets a fresh failure guard. A failed summary must not
    /// trigger a second summarizer request on every subsequent tool call.
    pub(super) fn arm_auto_compaction(self: &Arc<Self>, engine: &SessionEngine) {
        let state = Arc::downgrade(self);
        let suppressed = Arc::new(AtomicBool::new(false));
        engine
            .session
            .agent()
            .set_context_refresh_hook(Some(Arc::new(move |signal| {
                let state = state.upgrade();
                let suppressed = Arc::clone(&suppressed);
                Box::pin(async move {
                    let state = state?;
                    if suppressed.load(Ordering::Relaxed) || signal.is_aborted() {
                        return None;
                    }
                    state.refresh_context(&signal, &suppressed).await
                })
            })));
    }

    async fn refresh_context(
        &self,
        signal: &AbortSignal,
        suppressed: &AtomicBool,
    ) -> Option<Vec<AgentMessage>> {
        // Replacement may hold the write guard while aborting this run.
        let handle = tokio::select! {
            () = signal.aborted() => return None,
            handle = self.session.handle() => handle,
        };
        let engine = Arc::clone(&handle.engine);
        let session = &engine.session;
        if !session.auto_compaction_enabled() || !session.auto_compaction_due(&handle.model).await {
            return None;
        }
        // An in-memory fork can hold this lane while waiting for idle.
        // Never wait for it from inside the very run it is settling.
        let _ops = self.session_ops.try_lock().ok()?;
        if signal.is_aborted() {
            return None;
        }
        // The turn owns its engine until idle. Release the handle so a
        // concurrent model switch cannot queue an abort behind this request.
        let model = handle.model.clone();
        let api_key = handle.api_key.clone();
        drop(handle);
        self.compacting.fetch_add(1, Ordering::SeqCst);
        self.session
            .write_connection_output(compaction_start_event("threshold", None))
            .await;
        self.writer
            .drain_within(super::COMPACT_FRAME_FLUSH_BUDGET)
            .await;
        let outcome = session.compact(None, &model, api_key, Some(signal)).await;
        let terminal = match outcome {
            Ok(CompactOutcome::Ran(run)) => {
                if let Some(telemetry) = &engine.telemetry {
                    telemetry.note_compaction(Some(run.duration_ms));
                }
                if let Some(notice) = &run.ipython_state {
                    write_command_row(self, notice).await;
                }
                let result = compaction_result_value(&run.result, &run.entry);
                Ok(compaction_end_success(
                    "threshold",
                    &result,
                    /*will_retry*/ false,
                    None,
                ))
            }
            Ok(CompactOutcome::Skipped(skip)) => {
                suppressed.store(skip != CompactSkip::TooShort, Ordering::Relaxed);
                Err((
                    CompactionOutcomeKind::Skipped,
                    format!("Auto-compaction skipped: {}", skip.user_message()),
                ))
            }
            Err(error) if pa_agent::abort::is_abort_error(&error) => Err((
                CompactionOutcomeKind::Cancelled,
                "Compaction cancelled".to_owned(),
            )),
            Err(error) => {
                suppressed.store(true, Ordering::Relaxed);
                Err((
                    CompactionOutcomeKind::Failed,
                    format!("Auto-compaction failed: {error:#}"),
                ))
            }
        };
        let end = match terminal {
            Ok(event) => event,
            Err((kind, message)) => {
                let reason = CompactionOutcomeReason::Threshold;
                match session
                    .record_compaction_outcome(reason, kind, &message)
                    .await
                {
                    Ok(row) => write_command_row(self, &row).await,
                    Err(error) => {
                        eprintln!("pa-daemon: compaction outcome persistence failed: {error:#}");
                    }
                }
                crate::compaction_outcome::unsuccessful_event(reason, kind, &message, None)
            }
        };
        self.compacting.fetch_sub(1, Ordering::SeqCst);
        self.session.write_connection_output(end).await;
        // The owner has replaced its stored history or appended an
        // outcome row. Carry it into the in-flight loop snapshot too.
        Some(session.agent().state().await.messages)
    }
}
