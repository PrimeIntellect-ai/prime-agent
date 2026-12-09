use super::{
    json, CompactRun, CompactionOutcomeKind, CompactionOutcomeReason, SessionEngine, TurnBoundary,
    Value,
};

pub(super) fn compaction_start_event(reason: &str, custom_instructions: Option<&str>) -> Value {
    let mut event = json!({ "type": "compaction_start", "reason": reason });
    if let Some(instructions) = custom_instructions {
        event["customInstructions"] = json!(instructions);
    }
    event
}

pub(super) fn compaction_end_success_event(
    reason: &str,
    run: &CompactRun,
    will_retry: bool,
    custom_instructions: Option<&str>,
) -> Value {
    let result = json!({
        "summary": run.result.summary,
        "firstKeptEntryId": run.result.first_kept_entry_id,
        "tokensBefore": run.result.tokens_before,
        "details": run
            .entry
            .details
            .clone()
            .unwrap_or(json!({ "readFiles": [], "modifiedFiles": [] })),
    });
    let mut event = json!({
        "type": "compaction_end",
        "reason": reason,
        "result": result,
        "aborted": false,
        "willRetry": will_retry,
    });
    if let Some(instructions) = custom_instructions {
        event["customInstructions"] = json!(instructions);
    }
    event
}

impl TurnBoundary {
    pub(super) fn emit_ipython_state_row(&self, run: &CompactRun) {
        if !self.json_mode {
            return;
        }
        let Some(row) = &run.ipython_state else {
            return;
        };
        let value = crate::headless_autonomous::custom_row_wire_value(row);
        for event_type in ["message_start", "message_end"] {
            (self.sink)(&json!({ "type": event_type, "message": value }));
        }
    }

    pub(super) async fn end_unsuccessfully(
        &self,
        engine: &SessionEngine,
        reason: CompactionOutcomeReason,
        outcome: CompactionOutcomeKind,
        message: &str,
        custom_instructions: Option<&str>,
    ) {
        let row = engine
            .session
            .record_compaction_outcome(reason, outcome, message)
            .await;
        match row {
            Ok(row) => {
                if self.json_mode {
                    let value = crate::headless_autonomous::custom_row_wire_value(&row);
                    for event_type in ["message_start", "message_end"] {
                        (self.sink)(&json!({ "type": event_type, "message": value }));
                    }
                }
            }
            Err(error) => {
                self.emit_json(&json!({ "type": "error", "message": error.to_string() }));
            }
        }
        let mut event = json!({
            "type": "compaction_end",
            "reason": reason.wire(),
            "aborted": false,
            "willRetry": false,
            "errorMessage": message,
        });
        if outcome == CompactionOutcomeKind::Skipped {
            event["errorSeverity"] = json!("warning");
        }
        if let Some(instructions) = custom_instructions {
            event["customInstructions"] = json!(instructions);
        }
        self.emit_json(&event);
    }

    pub(super) fn emit_json(&self, event: &Value) {
        if self.json_mode {
            (self.sink)(event);
        }
    }
}
