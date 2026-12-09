use pa_core::session_engine::auto_refine_trigger::CompactAutoRefineSurface;
use pa_core::session_engine::refine::RefinementSource;

use crate::agent_engine::AgentSessionEngine;

impl AgentSessionEngine {
    pub(crate) fn compact_auto_refine_pending(&self) -> bool {
        let guard = self.session.blocking_lock();
        match guard.as_deref() {
            Some(engine) => self
                .runtime
                .block_on(async { engine.session.compact_auto_refine_pending() }),
            None => false,
        }
    }

    pub(crate) fn mark_compact_auto_refine_pending(&self) {
        let guard = self.session.blocking_lock();
        if let Some(engine) = guard.as_deref() {
            self.runtime
                .block_on(async { engine.session.mark_compact_auto_refine_pending() });
        }
    }

    /// The shared round body (the `compact` command path and the turn
    /// settle both run it): the pending pre-check, the TS busy gates, the
    /// pa-core round take, then the refinement child's spawn. The gates
    /// (enabled, compact, cooldown, the in-flight guard) live on the
    /// session's trigger state; the review gate is gone — the child's own
    /// empty-edits judgment is the gate. `Ok(())` is every silent outcome;
    /// the spawn's errors surface.
    pub(crate) fn consume_compact_auto_refine_round(&self) -> anyhow::Result<()> {
        if !self.compact_auto_refine_pending() {
            return Ok(());
        }
        // TS `_maybeAutoRefine` defers while the agent is active and behind
        // queued work; only the queued-work check remains live here.
        let busy = {
            let guard = self.session.blocking_lock();
            match guard.as_deref() {
                Some(engine) => self
                    .runtime
                    .block_on(async { engine.session.agent().has_queued_messages() }),
                None => false,
            }
        };
        if busy {
            return Ok(());
        }
        let children = self.children.clone();
        let core = {
            let guard = self.session.blocking_lock();
            guard.clone()
        };
        let Some(core) = core else {
            return Ok(());
        };
        let outcome = self.runtime.block_on(async {
            // The round take: the gates decide and stamp the cadence; the
            // in-flight guard holds the trigger while the child runs.
            let Some(options) = core
                .session
                .take_compact_auto_refine_round(CompactAutoRefineSurface::Checkpoint)
            else {
                return Ok(());
            };
            // Fire: the spawn returns once the child is admitted; the
            // child's proposal applies when it settles (the apply finishes the round
            // either way). A standalone engine refuses visibly; the taken
            // round is released below.
            let Some(children) = children.as_ref() else {
                anyhow::bail!(
                    "The refine command requires a daemon-backed session: the refinement child is a spawned session, and this session has no RLM child runtime."
                );
            };
            self.admit_refine_child(children, &options, RefinementSource::Auto)
                .await
                .map(|_| ())
        });
        if let Err(error) = outcome {
            core.session.finish_compact_auto_refine_round();
            return Err(error);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::agent_engine::tests::{admit, faux_engine_with_settings};
    use crate::agent_engine::{AgentSessionEngine, FAUX_TEST_LOCK};
    use crate::engine::SessionEngine;
    use crate::engine::{CompactionOutcome, CompactionRequest, EngineEvent};
    use serde_json::json;

    const FAUX_REQUEST_BUDGET: u64 = 16_384;

    fn trigger_engine(
        script: &serde_json::Value,
        reserve_tokens: u64,
        with_session_file: bool,
    ) -> (std::sync::Arc<AgentSessionEngine>, tempfile::TempDir) {
        let (engine, dir) = faux_engine_with_settings(script, reserve_tokens);
        if with_session_file {
            let sessions = dir.path().join("sessions");
            std::fs::create_dir_all(&sessions).unwrap();
            engine.set_session_file(sessions.join("trigger-session.jsonl"));
        }
        (engine, dir)
    }

    fn assistant_texts(events: &[EngineEvent]) -> Vec<String> {
        events
            .iter()
            .filter_map(|event| match event {
                EngineEvent::AssistantMessage(value) => Some(
                    value["content"][0]["text"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string(),
                ),
                _ => None,
            })
            .collect()
    }

    fn refinement_rows(events: &[EngineEvent]) -> Vec<&serde_json::Value> {
        events
            .iter()
            .filter_map(|event| match event {
                EngineEvent::CustomMessage(row) => Some(row),
                _ => None,
            })
            .filter(|row| {
                row["customType"] == "refinement_outcome"
                    || row["customType"] == "refinement_notice"
            })
            .collect()
    }

    fn crossing_headroom() -> u64 {
        let (probe, _probe_dir) =
            faux_engine_with_settings(&json!({ "responses": [{"text": "seed reply"}] }), 1);
        let mut probe_events: Vec<EngineEvent> = Vec::new();
        admit(&probe, "seed turn".to_string(), &mut probe_events);
        let baseline = probe_events
            .iter()
            .find_map(|event| match event {
                EngineEvent::AssistantMessage(message) => message["usage"]["totalTokens"].as_u64(),
                _ => None,
            })
            .expect("probe turn produced usage");
        drop(probe);
        let big_tokens = (48_000 + "seed turn  crossing".len() as u64).div_ceil(4);
        baseline + big_tokens / 2
    }

    #[test]
    fn threshold_compaction_arms_the_round_off_the_turn_path() {
        let _faux = FAUX_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let headroom = crossing_headroom();
        let (engine, _dir) = trigger_engine(
            &json!({
                "responses": [
                    {"text": "seed reply"},
                    {"text": "crossing reply"},
                    {"text": "the summary"},
                    {"text": "third reply"},
                ]
            }),
            128_000u64
                .saturating_sub(FAUX_REQUEST_BUDGET + headroom)
                .max(1),
            true,
        );
        let big_prompt = format!("seed turn {} crossing", "x".repeat(48_000));
        let mut events: Vec<EngineEvent> = Vec::new();
        admit(&engine, "seed turn".to_string(), &mut events);
        admit(&engine, big_prompt, &mut events);
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, EngineEvent::CompactionStart { .. }))
                .count(),
            1,
            "the threshold compaction ran"
        );
        assert!(
            refinement_rows(&events).is_empty(),
            "the turn path surfaced no round rows"
        );
        assert!(
            engine.compact_auto_refine_pending(),
            "the trigger stayed armed off the turn path"
        );
        let error = engine
            .consume_compact_auto_refine()
            .expect_err("the spawn refused");
        assert!(
            error.to_string().contains("daemon-backed"),
            "the refusal names the gate: {error}"
        );
        assert!(
            !engine.compact_auto_refine_pending(),
            "the servicing consumed the trigger"
        );
        admit(&engine, "third turn".to_string(), &mut events);
        assert_eq!(
            assistant_texts(&events).last().map(String::as_str),
            Some("third reply"),
            "the third turn answered"
        );
    }

    #[test]
    fn a_taken_round_stamps_the_cooldown_and_the_failed_spawn_releases_the_round() {
        let _faux = FAUX_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (engine, _dir) = trigger_engine(
            &json!({
                "responses": [
                    {"text": "first reply"},
                    {"text": "second reply"},
                    {"text": "the summary"},
                    {"text": "third reply"},
                ]
            }),
            1,
            true,
        );
        let mut events: Vec<EngineEvent> = Vec::new();
        admit(
            &engine,
            format!("first turn {}", "x".repeat(48_000)),
            &mut events,
        );
        admit(
            &engine,
            format!("second turn {}", "x".repeat(48_000)),
            &mut events,
        );
        let controller = std::sync::Arc::new(pa_agent::abort::AbortController::new());
        let outcome = engine.run_compaction(
            CompactionRequest {
                custom_instructions: None,
            },
            &controller.signal(),
        );
        assert!(
            matches!(outcome, CompactionOutcome::Compacted { .. }),
            "the manual compaction ran"
        );
        assert!(engine.compact_auto_refine_pending(), "the trigger armed");
        engine
            .consume_compact_auto_refine()
            .expect_err("the spawn refused");
        assert!(
            !engine.compact_auto_refine_pending(),
            "the trigger consumed"
        );
        engine.mark_compact_auto_refine_pending();
        engine
            .consume_compact_auto_refine()
            .expect("the held round answered");
        assert!(
            engine.compact_auto_refine_pending(),
            "the cooldown preserved the trigger"
        );
        admit(&engine, "third turn".to_string(), &mut events);
        assert_eq!(
            assistant_texts(&events).last().map(String::as_str),
            Some("third reply"),
            "the cooldown held the trigger without a round"
        );
    }

    #[test]
    fn sessions_without_the_refine_surface_never_run_a_round() {
        let _faux = FAUX_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let headroom = crossing_headroom();
        let (engine, _dir) = trigger_engine(
            &json!({
                "responses": [
                    {"text": "seed reply"},
                    {"text": "crossing reply"},
                    {"text": "the summary"},
                    {"text": "third reply"},
                    {"text": "fourth reply"},
                ]
            }),
            128_000u64
                .saturating_sub(FAUX_REQUEST_BUDGET + headroom)
                .max(1),
            false,
        );
        let big_prompt = format!("seed turn {} crossing", "x".repeat(48_000));
        let mut events: Vec<EngineEvent> = Vec::new();
        admit(&engine, "seed turn".to_string(), &mut events);
        admit(&engine, big_prompt, &mut events);
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, EngineEvent::CompactionStart { .. }))
                .count(),
            1,
            "the threshold compaction ran"
        );
        admit(&engine, "third turn".to_string(), &mut events);
        assert_eq!(
            assistant_texts(&events).last().map(String::as_str),
            Some("third reply"),
            "no round ran without the refine surface"
        );
        assert!(
            !engine.compact_auto_refine_pending(),
            "the trigger never armed without the refine surface"
        );
    }

    #[test]
    fn manual_compaction_arms_and_consumes_the_round() {
        let (engine, _dir) = trigger_engine(
            &json!({
                "responses": [
                    {"text": "first reply"},
                    {"text": "second reply"},
                    {"text": "the summary"},
                    {"text": "third reply"},
                ]
            }),
            1,
            true,
        );
        let mut events: Vec<EngineEvent> = Vec::new();
        admit(
            &engine,
            format!("first turn {}", "x".repeat(48_000)),
            &mut events,
        );
        admit(
            &engine,
            format!("second turn {}", "x".repeat(48_000)),
            &mut events,
        );
        let controller = std::sync::Arc::new(pa_agent::abort::AbortController::new());
        let outcome = engine.run_compaction(
            CompactionRequest {
                custom_instructions: None,
            },
            &controller.signal(),
        );
        assert!(
            matches!(outcome, CompactionOutcome::Compacted { .. }),
            "the manual compaction ran"
        );
        assert!(
            engine.compact_auto_refine_pending(),
            "the manual compaction armed the trigger"
        );
        engine
            .consume_compact_auto_refine()
            .expect_err("the spawn refused");
        assert!(
            !engine.compact_auto_refine_pending(),
            "the trigger was consumed"
        );
        assert!(
            refinement_rows(&events).is_empty(),
            "the refused round surfaced no rows"
        );
        admit(&engine, "third turn".to_string(), &mut events);
        assert_eq!(
            assistant_texts(&events).last().map(String::as_str),
            Some("third reply"),
            "the third turn answered"
        );
    }

    #[test]
    fn refine_session_command_refuses_without_the_daemon() {
        let _faux = FAUX_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (engine, _dir) = trigger_engine(&json!({ "responses": [] }), 1, true);
        let mut events: Vec<EngineEvent> = Vec::new();
        let execution = crate::session_commands::run_session_command(
            &engine,
            &refine_command(),
            &[],
            &mut |event| {
                events.push(event);
                true
            },
        );
        assert!(execution.is_some(), "the /refine command answered");
        let result_row = events
            .iter()
            .rev()
            .find_map(|event| match event {
                EngineEvent::CustomMessage(row)
                    if row["customType"] == "session_slash_command_result" =>
                {
                    Some(row.clone())
                }
                _ => None,
            })
            .expect("the failure row");
        assert_eq!(result_row["details"]["success"], json!(false));
        assert!(
            result_row["content"]
                .as_str()
                .unwrap_or_default()
                .contains("daemon-backed"),
            "the refusal names the gate: {result_row}"
        );
        assert!(
            events
                .iter()
                .all(|event| !matches!(event, EngineEvent::RefineComplete { .. })),
            "no completion without the daemon: {events:?}"
        );
    }

    fn refine_command() -> pa_core::session_engine::slash_commands::SessionSlashCommand {
        use pa_core::session_engine::slash_commands::{
            parse_session_command, SlashCommandRegistry,
        };
        parse_session_command(&SlashCommandRegistry::builtin(), "/refine")
            .expect("the test text is a session command")
    }
}
