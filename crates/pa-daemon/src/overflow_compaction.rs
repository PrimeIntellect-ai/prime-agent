use crate::agent_engine::AgentSessionEngine;
use crate::auto_compaction::{ForcedCompactionRun, ForcedCompactionSpec};
use crate::engine::EngineEvent;
use pa_core::session_engine::messages::{CompactionOutcomeKind, CompactionOutcomeReason};
use pa_core::session_engine::provider_adapter::json_round_trip;
use pa_core::session_engine::TrailingAssistantFilter;

pub(crate) const OVERFLOW_RECOVERY_FAILED_MESSAGE: &str = "Context overflow recovery failed after one compact-and-retry attempt. Try reducing context or switching to a larger-context model.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum OverflowRecovery {
    #[default]
    Idle,
    Attempted,
    Reported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OverflowArmRun {
    NotApplicable,
    RetryTurn,
    Finished,
    Cancelled,
}

enum OverflowAttempt {
    None,
    Retry,
    Finished,
    Cancelled,
}

impl AgentSessionEngine {
    pub(crate) fn reset_overflow_recovery(&self) {
        *self
            .overflow_recovery
            .lock()
            .expect("overflow recovery lock") = OverflowRecovery::Idle;
    }

    pub(crate) fn run_overflow_compaction(
        &self,
        assistant: &pa_agent::types::AssistantMessage,
        emit: &mut dyn FnMut(EngineEvent) -> bool,
    ) -> OverflowArmRun {
        match self.overflow_recovery_attempt(assistant, emit) {
            OverflowAttempt::None => OverflowArmRun::NotApplicable,
            OverflowAttempt::Retry => OverflowArmRun::RetryTurn,
            OverflowAttempt::Finished => OverflowArmRun::Finished,
            OverflowAttempt::Cancelled => OverflowArmRun::Cancelled,
        }
    }

    pub(crate) fn run_pre_turn_overflow_compaction(
        &self,
        emit: &mut dyn FnMut(EngineEvent) -> bool,
    ) -> bool {
        let Some(assistant) = self.last_loop_assistant_message() else {
            return true;
        };
        !matches!(
            self.overflow_recovery_attempt(&assistant, emit),
            OverflowAttempt::Cancelled
        )
    }

    pub(crate) fn last_loop_assistant_message(&self) -> Option<pa_agent::types::AssistantMessage> {
        let guard = self.session.blocking_lock();
        let engine = guard.as_deref()?;
        let wire = self
            .runtime
            .block_on(async { engine.session.last_assistant_message().await })?;
        match wire {
            pa_types::session::AgentMessage::Assistant(assistant) => json_round_trip(&assistant),
            _ => None,
        }
    }

    pub(crate) async fn last_loop_assistant_message_async(
        &self,
    ) -> Option<pa_agent::types::AssistantMessage> {
        let guard = self.session.lock().await;
        let engine = guard.as_deref()?;
        let wire = engine.session.last_assistant_message().await?;
        match wire {
            pa_types::session::AgentMessage::Assistant(assistant) => json_round_trip(&assistant),
            _ => None,
        }
    }

    pub(crate) async fn drop_failed_goal_continuation_pair(&self) {
        let guard = self.session.lock().await;
        let Some(engine) = guard.as_deref() else {
            return;
        };
        engine.session.drop_failed_goal_continuation().await;
    }

    fn overflow_recovery_attempt(
        &self,
        assistant: &pa_agent::types::AssistantMessage,
        emit: &mut dyn FnMut(EngineEvent) -> bool,
    ) -> OverflowAttempt {
        let Ok(model) = self.session_model() else {
            return OverflowAttempt::None;
        };
        let run_model = self
            .armed_image_route()
            .map_or_else(|| model.clone(), |route| route.target.model);
        if assistant.provider != run_model.provider || assistant.model != run_model.id {
            return OverflowAttempt::None;
        }
        let Some(wire) = json_round_trip::<_, pa_types::ai::AssistantMessage>(assistant) else {
            return OverflowAttempt::None;
        };
        if self
            .session
            .blocking_lock()
            .as_deref()
            .is_some_and(|engine| {
                self.runtime
                    .block_on(engine.session.latest_compaction_timestamp())
                    .is_some_and(|timestamp| wire.timestamp <= timestamp)
            })
        {
            return OverflowAttempt::None;
        }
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
            return OverflowAttempt::None;
        }
        if !pa_ai::is_context_overflow(&wire, Some(run_model.context_window)) {
            return OverflowAttempt::None;
        }
        {
            let mut recovery = self
                .overflow_recovery
                .lock()
                .expect("overflow recovery lock");
            match *recovery {
                OverflowRecovery::Idle => *recovery = OverflowRecovery::Attempted,
                OverflowRecovery::Attempted => {
                    *recovery = OverflowRecovery::Reported;
                    drop(recovery);
                    if !self.emit_unsuccessful_compaction(
                        CompactionOutcomeReason::Overflow,
                        CompactionOutcomeKind::Failed,
                        OVERFLOW_RECOVERY_FAILED_MESSAGE,
                        None,
                        emit,
                    ) {
                        return OverflowAttempt::Cancelled;
                    }
                    return OverflowAttempt::Finished;
                }
                OverflowRecovery::Reported => return OverflowAttempt::None,
            }
        }
        {
            let guard = self.session.blocking_lock();
            if let Some(engine) = guard.as_deref() {
                self.runtime.block_on(async {
                    engine
                        .session
                        .drop_trailing_assistant(TrailingAssistantFilter::Any)
                        .await;
                });
            }
        }
        // The shared forced-compaction body (the error row is the rebuilt
        // context's last row — the kernel notice precedes error rows — so
        // the post-rebuild drop keeps the strict `ErrorOnly` filter).
        match self.run_forced_compaction(
            model,
            ForcedCompactionSpec {
                reason: CompactionOutcomeReason::Overflow,
                will_retry: true,
                drop: TrailingAssistantFilter::ErrorOnly,
                failure_prefix: "Context overflow recovery failed",
                trace: Some("auto.overflow"),
            },
            emit,
        ) {
            ForcedCompactionRun::Committed => OverflowAttempt::Retry,
            // A skipped or failed overflow recovery does not re-issue (TS
            // excludes overflow from `resumeAfterFailure`); the cancelled
            // recovery does not re-issue either.
            ForcedCompactionRun::Unsuccessful => OverflowAttempt::Finished,
            ForcedCompactionRun::NoSession => OverflowAttempt::None,
            ForcedCompactionRun::Cancelled => OverflowAttempt::Cancelled,
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::agent_engine::tests::{admit, faux_engine_with_settings};
    use crate::agent_engine::{AgentEngineConfig, AgentSessionEngine};
    use crate::engine::EngineEvent;
    use serde_json::{json, Value};

    fn overflow_error(delay_ms: u64) -> Value {
        let mut entry = json!({
            "text": "",
            "stopReason": "error",
            "errorMessage": "prompt is too long: 213462 tokens > 200000 maximum",
        });
        if delay_ms > 0 {
            entry["delayMs"] = json!(delay_ms);
        }
        entry
    }

    fn combined_limit_error(delay_ms: u64) -> Value {
        let mut entry = json!({
            "text": "",
            "stopReason": "error",
            "errorMessage": "Error: 400 This model configuration accepts at most 1048576 combined input and output tokens. However, your request has 1017457 input tokens and asks for 32000 output tokens (1049457 tokens total). Please reduce the input length or requested output length and try again.",
        });
        if delay_ms > 0 {
            entry["delayMs"] = json!(delay_ms);
        }
        entry
    }

    fn faux_engine_with_compaction_settings(
        script: &Value,
        settings: &Value,
    ) -> (std::sync::Arc<AgentSessionEngine>, tempfile::TempDir) {
        let dir = tempfile::TempDir::new().unwrap();
        let agent_dir = dir.path().join("agent");
        std::fs::create_dir_all(&agent_dir).unwrap();
        std::fs::write(agent_dir.join("settings.json"), settings.to_string()).unwrap();
        let engine = AgentSessionEngine::new(AgentEngineConfig {
            cwd: dir.path().to_path_buf(),
            agent_dir,
            provider: None,
            model: None,
            api_key: None,
            thinking: None,
            session_dir: None,
            session_file: None,
            faux_script: Some(script.to_string()),
            supervisor_link: None,
            telemetry_disabled: None,
            cron_store: None,
            queued_steering_probe: None,
        })
        .unwrap();
        let engine = std::sync::Arc::new(engine);
        // The worker registers the engine's own arc: the live-auth
        // resolver upgrades it per provider call.
        engine.register_arc();
        (engine, dir)
    }

    fn compaction_starts(events: &[EngineEvent]) -> Vec<&Value> {
        events
            .iter()
            .filter_map(|event| match event {
                EngineEvent::CompactionStart { event } => Some(event),
                _ => None,
            })
            .collect()
    }

    fn compaction_ends(events: &[EngineEvent]) -> Vec<&Value> {
        events
            .iter()
            .filter_map(|event| match event {
                EngineEvent::Compaction { event, .. } => Some(event),
                _ => None,
            })
            .collect()
    }

    fn outcome_rows(events: &[EngineEvent]) -> Vec<&Value> {
        events
            .iter()
            .filter_map(|event| match event {
                EngineEvent::CustomMessage(message) => Some(message),
                _ => None,
            })
            .filter(|message| message["customType"] == "compaction_outcome")
            .collect()
    }

    fn assistant_messages(events: &[EngineEvent]) -> Vec<&Value> {
        events
            .iter()
            .filter_map(|event| match event {
                EngineEvent::AssistantMessage(message) => Some(message),
                _ => None,
            })
            .collect()
    }

    fn user_messages(events: &[EngineEvent]) -> Vec<&Value> {
        events
            .iter()
            .filter_map(|event| match event {
                EngineEvent::UserMessage(message) => Some(message),
                _ => None,
            })
            .collect()
    }

    fn done_result(events: &[EngineEvent]) -> Option<&Result<(), String>> {
        events.iter().find_map(|event| match event {
            EngineEvent::Done(result) => Some(result),
            _ => None,
        })
    }

    #[test]
    fn overflow_compacts_retries_once_then_reports_the_failure() {
        let (engine, _dir) = faux_engine_with_settings(
            &json!({
                "responses": [
                    {"text": "seed reply"},
                    overflow_error(0),
                    {"text": "the summary"},
                    overflow_error(25),
                ]
            }),
            1,
        );
        let mut events: Vec<EngineEvent> = Vec::new();
        admit(
            &engine,
            format!("seed turn {}", "x".repeat(48_000)),
            &mut events,
        );
        let overflow_events: Vec<EngineEvent> = Vec::new();
        let mut overflow_events = overflow_events;
        admit(
            &engine,
            format!("overflow probe {}", "x".repeat(48_000)),
            &mut overflow_events,
        );

        let starts = compaction_starts(&overflow_events);
        assert_eq!(starts.len(), 1);
        assert_eq!(
            starts[0],
            &json!({ "type": "compaction_start", "reason": "overflow" })
        );
        let assistant = assistant_messages(&overflow_events);
        assert_eq!(assistant.len(), 2);
        assert_eq!(assistant[0]["stopReason"], "error");
        assert_eq!(assistant[1]["stopReason"], "error");
        let starts_at = overflow_events
            .iter()
            .position(|event| matches!(event, EngineEvent::CompactionStart { .. }))
            .unwrap();
        let second_error_at = overflow_events
            .iter()
            .rposition(|event| {
                matches!(event, EngineEvent::AssistantMessage(message)
                    if message["stopReason"] == "error")
            })
            .unwrap();
        assert!(starts_at < second_error_at);

        let ends = compaction_ends(&overflow_events);
        assert_eq!(ends.len(), 2);
        assert_eq!(ends[0]["reason"], "overflow");
        assert_eq!(ends[0]["willRetry"], true);
        assert_eq!(ends[0]["result"]["summary"], "the summary");
        assert_eq!(
            ends[0]["result"]["details"],
            json!({ "readFiles": [], "modifiedFiles": [] })
        );
        let reported = "Context overflow recovery failed after one compact-and-retry attempt. Try reducing context or switching to a larger-context model.";
        assert_eq!(
            ends[1],
            &json!({
                "type": "compaction_end",
                "reason": "overflow",
                "aborted": false,
                "willRetry": false,
                "errorMessage": reported,
            })
        );
        let rows = outcome_rows(&overflow_events);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["content"], reported);
        assert_eq!(rows[0]["details"]["reason"], "overflow");
        assert_eq!(rows[0]["details"]["outcome"], "failed");
        assert_eq!(rows[0]["display"], true);
        assert_eq!(user_messages(&overflow_events).len(), 1);
        assert_eq!(
            done_result(&overflow_events),
            Some(&Err(
                "prompt is too long: 213462 tokens > 200000 maximum".to_string()
            ))
        );
    }

    #[test]
    fn overflow_retry_succeeds_on_the_compacted_context() {
        let (engine, _dir) = faux_engine_with_settings(
            &json!({
                "responses": [
                    {"text": "seed reply"},
                    overflow_error(0),
                    {"text": "the summary"},
                    {"text": "recovered reply"},
                ]
            }),
            1,
        );
        let mut events: Vec<EngineEvent> = Vec::new();
        admit(
            &engine,
            format!("seed turn {}", "x".repeat(48_000)),
            &mut events,
        );
        let mut probe_events: Vec<EngineEvent> = Vec::new();
        admit(
            &engine,
            format!("overflow probe {}", "x".repeat(48_000)),
            &mut probe_events,
        );

        let starts = compaction_starts(&probe_events);
        assert_eq!(starts.len(), 1);
        assert_eq!(starts[0]["reason"], "overflow");
        let ends = compaction_ends(&probe_events);
        assert_eq!(ends.len(), 1);
        assert_eq!(ends[0]["willRetry"], true);
        assert_eq!(ends[0]["result"]["summary"], "the summary");
        let assistant = assistant_messages(&probe_events);
        assert_eq!(assistant.len(), 2);
        assert_eq!(assistant[1]["content"][0]["text"], "recovered reply");
        assert_eq!(done_result(&probe_events), Some(&Ok(())));
        assert!(outcome_rows(&probe_events).is_empty());
        assert_eq!(user_messages(&probe_events).len(), 1);
    }

    #[test]
    fn combined_limit_overflow_compacts_and_retries() {
        let (engine, _dir) = faux_engine_with_settings(
            &json!({
                "responses": [
                    {"text": "seed reply"},
                    combined_limit_error(0),
                    {"text": "the summary"},
                    {"text": "recovered reply"},
                ]
            }),
            1,
        );
        let mut events: Vec<EngineEvent> = Vec::new();
        admit(
            &engine,
            format!("seed turn {}", "x".repeat(48_000)),
            &mut events,
        );
        let mut probe_events: Vec<EngineEvent> = Vec::new();
        admit(
            &engine,
            format!("overflow probe {}", "x".repeat(48_000)),
            &mut probe_events,
        );
        let starts = compaction_starts(&probe_events);
        assert_eq!(starts.len(), 1);
        assert_eq!(starts[0]["reason"], "overflow");
        let ends = compaction_ends(&probe_events);
        assert_eq!(ends.len(), 1);
        assert_eq!(ends[0]["willRetry"], true);
        assert_eq!(ends[0]["result"]["summary"], "the summary");
        let assistant = assistant_messages(&probe_events);
        assert_eq!(assistant.len(), 2);
        assert_eq!(assistant[1]["content"][0]["text"], "recovered reply");
        assert_eq!(done_result(&probe_events), Some(&Ok(())));
        assert!(outcome_rows(&probe_events).is_empty());
    }

    #[test]
    fn overflow_recovery_skip_surfaces_the_warning_row() {
        let (engine, _dir) = faux_engine_with_compaction_settings(
            &json!({ "responses": [overflow_error(0)] }),
            &json!({ "compaction": { "enabled": true, "reserveTokens": 1, "keepRecentTokens": 100_000 } }),
        );
        let mut events: Vec<EngineEvent> = Vec::new();
        admit(&engine, "overflow probe".to_string(), &mut events);
        let starts = compaction_starts(&events);
        assert_eq!(starts.len(), 1);
        assert_eq!(starts[0]["reason"], "overflow");
        let skipped =
            "Auto-compaction skipped: Session is too short to compact — try again once it grows";
        let ends = compaction_ends(&events);
        assert_eq!(ends.len(), 1);
        assert_eq!(
            ends[0],
            &json!({
                "type": "compaction_end",
                "reason": "overflow",
                "aborted": false,
                "willRetry": false,
                "errorMessage": skipped,
                "errorSeverity": "warning",
            })
        );
        let rows = outcome_rows(&events);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["content"], skipped);
        assert_eq!(rows[0]["details"]["reason"], "overflow");
        assert_eq!(rows[0]["details"]["outcome"], "skipped");
        assert_eq!(
            done_result(&events),
            Some(&Err(
                "prompt is too long: 213462 tokens > 200000 maximum".to_string()
            ))
        );
    }

    #[test]
    fn stale_overflow_error_recovers_before_the_next_prompt() {
        let (engine, _dir) = faux_engine_with_settings(
            &json!({
                "responses": [
                    {"text": "seed reply"},
                    overflow_error(0),
                    {"text": "the summary"},
                    overflow_error(25),
                    {"text": "the second summary"},
                    {"text": "recovered after the stale overflow"},
                ]
            }),
            1,
        );
        let mut events: Vec<EngineEvent> = Vec::new();
        admit(
            &engine,
            format!("seed turn {}", "x".repeat(48_000)),
            &mut events,
        );
        let mut probe_events: Vec<EngineEvent> = Vec::new();
        admit(
            &engine,
            format!("overflow probe {}", "x".repeat(48_000)),
            &mut probe_events,
        );
        assert_eq!(
            done_result(&probe_events),
            Some(&Err(
                "prompt is too long: 213462 tokens > 200000 maximum".to_string()
            ))
        );
        let mut next_events: Vec<EngineEvent> = Vec::new();
        admit(&engine, "next prompt".to_string(), &mut next_events);
        let starts = compaction_starts(&next_events);
        assert_eq!(starts.len(), 1);
        assert_eq!(starts[0]["reason"], "overflow");
        let ends = compaction_ends(&next_events);
        assert_eq!(ends.len(), 1);
        assert_eq!(ends[0]["willRetry"], true);
        assert_eq!(ends[0]["result"]["summary"], "the second summary");
        let compaction_at = next_events
            .iter()
            .position(|event| matches!(event, EngineEvent::CompactionStart { .. }))
            .unwrap();
        let turn_at = next_events
            .iter()
            .position(|event| {
                matches!(event, EngineEvent::AssistantMessage(message)
                    if message["content"][0]["text"] == "recovered after the stale overflow")
            })
            .unwrap();
        assert!(
            compaction_at < turn_at,
            "the pre-turn recovery compacts before the admitted turn runs"
        );
        assert_eq!(done_result(&next_events), Some(&Ok(())));
        assert_eq!(user_messages(&next_events).len(), 1);
    }

    #[test]
    fn non_overflow_error_never_triggers_the_arm() {
        let (engine, _dir) = faux_engine_with_settings(
            &json!({
                "responses": [
                    {"text": "seed reply"},
                    {"text": "", "stopReason": "error", "errorMessage": "529 overloaded"},
                ]
            }),
            1,
        );
        let mut events: Vec<EngineEvent> = Vec::new();
        admit(&engine, "seed turn".to_string(), &mut events);
        let mut error_events: Vec<EngineEvent> = Vec::new();
        admit(&engine, "flaky turn".to_string(), &mut error_events);
        assert!(compaction_starts(&error_events).is_empty());
        assert!(compaction_ends(&error_events).is_empty());
        assert!(outcome_rows(&error_events).is_empty());
        assert!(matches!(done_result(&error_events), Some(Err(_))));
    }

    #[test]
    fn overflow_recovery_aborted_mid_run_records_the_cancelled_outcome() {
        let (engine, _dir) = faux_engine_with_settings(
            &json!({
                "responses": [
                    {"text": "seed reply"},
                    overflow_error(0),
                    {"text": "the summary", "delayMs": 30_000},
                ]
            }),
            1,
        );
        let engine = std::sync::Arc::new(engine);
        let mut seed_events: Vec<EngineEvent> = Vec::new();
        crate::agent_engine::tests::admit(
            &engine,
            format!("seed turn {}", "x".repeat(48_000)),
            &mut seed_events,
        );

        let events = crate::agent_engine::tests::admit_aborting_at_compaction_start(
            &engine,
            format!("overflow probe {}", "x".repeat(48_000)),
        );
        let starts = compaction_starts(&events);
        assert_eq!(starts.len(), 1);
        assert_eq!(starts[0]["reason"], "overflow");
        crate::agent_engine::tests::assert_cancelled_end_event(
            &events,
            "overflow",
            "Compaction cancelled",
        );
        assert!(crate::agent_engine::tests::outcome_row_in_entries(&engine));
        assert!(crate::agent_engine::tests::outcome_row_in_live_context(
            &engine
        ));
        assert!(
            !crate::agent_engine::tests::compaction_entry_in_entries(&engine),
            "the aborted overflow recovery never commits"
        );
        let assistant = assistant_messages(&events);
        assert_eq!(assistant.len(), 1, "no retried turn after the cancel");
        assert_eq!(assistant[0]["stopReason"], "error");
        assert_eq!(
            done_result(&events),
            Some(&Err(
                "prompt is too long: 213462 tokens > 200000 maximum".to_string()
            ))
        );
    }

    #[test]
    fn overflow_error_with_compaction_disabled_ends_without_recovery() {
        let (engine, _dir) = faux_engine_with_compaction_settings(
            &json!({
                "responses": [
                    {"text": "seed reply"},
                    overflow_error(0),
                    {"text": "the summary"},
                ]
            }),
            &json!({ "compaction": { "enabled": false, "reserveTokens": 1, "keepRecentTokens": 10 } }),
        );
        let mut events: Vec<EngineEvent> = Vec::new();
        admit(&engine, "seed turn".to_string(), &mut events);
        let mut probe_events: Vec<EngineEvent> = Vec::new();
        admit(
            &engine,
            format!("overflow probe {}", "x".repeat(48_000)),
            &mut probe_events,
        );
        assert!(compaction_starts(&probe_events).is_empty());
        assert!(compaction_ends(&probe_events).is_empty());
        assert!(outcome_rows(&probe_events).is_empty());
        assert_eq!(
            done_result(&probe_events),
            Some(&Err(
                "prompt is too long: 213462 tokens > 200000 maximum".to_string()
            ))
        );
    }
}
