use serde_json::Value;

use crate::agent_engine::AgentSessionEngine;
use crate::compaction::compaction_end_unsuccessful;
use crate::engine::EngineEvent;
use crate::session_commands::custom_message_value;
use pa_core::session_engine::messages::{CompactionOutcomeKind, CompactionOutcomeReason};

impl AgentSessionEngine {
    pub(crate) fn emit_unsuccessful_compaction(
        &self,
        reason: CompactionOutcomeReason,
        outcome: CompactionOutcomeKind,
        message: &str,
        custom_instructions: Option<&str>,
        emit: &mut dyn FnMut(EngineEvent) -> bool,
    ) -> bool {
        let row = {
            let guard = self.session.blocking_lock();
            guard.as_deref().map(|engine| {
                self.runtime.block_on(async {
                    engine
                        .session
                        .record_compaction_outcome(reason, outcome, message)
                        .await
                })
            })
        };
        if let Some(row) = row {
            match row {
                Ok(row) => {
                    if !emit(EngineEvent::CustomMessage(custom_message_value(&row))) {
                        return false;
                    }
                }
                Err(error) => {
                    eprintln!("pa-daemon: compaction outcome persistence failed: {error:#}");
                }
            }
        }
        let (aborted, error_message, error_severity) = match outcome {
            CompactionOutcomeKind::Skipped => (false, Some(message), Some("warning")),
            CompactionOutcomeKind::Failed => (false, Some(message), None),
            CompactionOutcomeKind::Cancelled => (true, None, None),
        };
        let event = compaction_end_unsuccessful(
            reason.wire(),
            aborted,
            error_message,
            error_severity,
            custom_instructions,
        );
        emit(EngineEvent::Compaction {
            entry: Value::Null,
            event,
        })
    }
}
