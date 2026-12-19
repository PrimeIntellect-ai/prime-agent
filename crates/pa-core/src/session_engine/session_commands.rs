//! Session slash-command execution: the daemon-side behavior behind
//! `/compact`, `/refine`, `/goal`, and `/autonomous`. The host runtime owns
//! persistence of what this returns; errors carry the exact TS message and
//! the host renders the `Command failed: ...` result row.

use std::sync::Arc;

use pa_types::session::CustomMessage;

use crate::autonomous::{
    autonomous_status, set_autonomous_enabled, set_autonomous_limits, AutonomousRuntimeState,
};
use crate::goals::{create_goal_context_message, GoalContextKind, GoalStatus};
use crate::slash_command_args::{
    format_autonomous_status, parse_autonomous_command, parse_goal_command, AutonomousCommand,
    GoalCommand,
};

use super::compact_session::CompactOutcome;
use super::engine::SessionEngine;
use super::goal_driver::GoalDriver;
use super::messages::{
    SESSION_SLASH_COMMAND_CUSTOM_TYPE, SESSION_SLASH_COMMAND_RESULT_CUSTOM_TYPE,
};
use super::refine::{RefineOptions, RefinementSource};
use super::slash_commands::{parse_refine_command_options, SessionSlashCommand};

pub use crate::autonomous::AUTONOMOUS_STATUS_CUSTOM_TYPE;

/// Inputs the host runtime supplies to one execution.
pub struct SessionCommandParams<'a> {
    pub model: &'a pa_types::ai::Model,
    /// Cancels a `/compact` run up to its commit (the host's `abort_compaction`).
    pub compaction_abort: Option<&'a pa_agent::abort::AbortSignal>,
    /// Resolved API key (None falls back to provider resolution).
    pub api_key: Option<String>,
    pub autonomous: &'a mut AutonomousRuntimeState,
}

/// A completed compaction to persist: the session record plus the
/// client-facing result.
#[derive(Debug, Clone)]
pub struct CompactionExecution {
    pub entry: pa_types::session::CompactionEntry,
    pub result: super::compaction_exec::CompactionResult,
    /// The post-compaction `ipython_state` notice row when a kernel was
    /// running (already durable; hosts broadcast its `message_start` /
    /// `message_end` pair).
    pub ipython_state: Option<CustomMessage>,
}

/// What one execution produced.
#[derive(Debug, Default)]
pub struct SessionCommandExecution {
    /// The command echo, then any result or status rows.
    pub messages: Vec<CustomMessage>,
    /// A compaction that ran (no result row: the TS `/compact` outcome is
    /// the compaction record itself).
    pub compaction: Option<CompactionExecution>,
    /// A compaction skipped: the message the wire `compaction_end`
    /// event carries (the durable transcript records nothing).
    pub compaction_skipped: Option<&'static str>,
    /// A compaction cancelled before its commit: the wire `compaction_end`
    /// reports `aborted` (the failure row records "Compaction cancelled").
    pub compaction_aborted: bool,
    /// An injected custom row the follow-up turn runs on (goal start/resume):
    /// the transcript holds ONE representation of the turn, NOT part of
    /// `messages` — the loop's `message_end` persists it once admitted.
    pub continuation_message: Option<CustomMessage>,
    /// The command failed: the TS error message (the failure result row
    /// is already appended to `messages`).
    pub error: Option<String>,
    /// Background planning and the eventual idle-boundary commit. Hosts await this
    /// off their command runner and surface the durable result when it settles.
    pub pending_refinement:
        Option<tokio::task::JoinHandle<anyhow::Result<super::refine::CommittedRefinement>>>,
}

impl SessionCommandExecution {
    fn push_message(&mut self, message: CustomMessage) {
        self.messages.push(message);
    }
}

fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or_default()
}

/// The durable command echo row. Public for the host transports that
/// emit the echo before execution.
#[must_use]
pub fn session_command_echo_row(command: &SessionSlashCommand) -> CustomMessage {
    CustomMessage {
        custom_type: SESSION_SLASH_COMMAND_CUSTOM_TYPE.to_string(),
        content: pa_types::ai::UserContent::Text(command.text.clone()),
        display: true,
        details: Some(command_details(command)),
        timestamp: now_millis(),
        rest: serde_json::Map::default(),
    }
}

/// The command description carried by echo and result rows.
fn command_details(command: &SessionSlashCommand) -> serde_json::Value {
    serde_json::json!({
        "command": {
            "name": command.name,
            "args": command.args,
            "text": command.text,
        }
    })
}

/// Hosts append it so the transcript still records the failed
/// attempt.
#[must_use]
pub fn session_command_failure_row(command: &SessionSlashCommand, error: &str) -> CustomMessage {
    slash_command_result(
        command,
        format!("Command failed: {error}"),
        false,
        "error",
        Some(error),
        true,
    )
}

/// The durable result row (`session_slash_command_result`).
#[must_use]
pub fn slash_command_result(
    command: &SessionSlashCommand,
    content: String,
    success: bool,
    severity: &'static str,
    error: Option<&str>,
    display: bool,
) -> CustomMessage {
    let mut details = command_details(command);
    details["success"] = serde_json::json!(success);
    details["severity"] = serde_json::json!(severity);
    if let Some(error) = error {
        details["error"] = serde_json::json!(error);
    }
    CustomMessage {
        custom_type: SESSION_SLASH_COMMAND_RESULT_CUSTOM_TYPE.to_string(),
        content: pa_types::ai::UserContent::Text(content),
        display,
        details: Some(details),
        timestamp: now_millis(),
        rest: serde_json::Map::default(),
    }
}

/// The goal status line.
fn goal_status_text(state: &crate::goals::GoalState) -> String {
    match &state.objective {
        Some(objective) if state.status != GoalStatus::Idle => {
            format!("Goal {}: {objective}", state.status.slug())
        }
        _ => "No active goal.".to_string(),
    }
}

/// Execute one session command. The echo row is durable whether the command
/// succeeds or fails; a failure appends the failure row and reports `error`.
pub async fn execute_session_command(
    engine: &SessionEngine,
    params: &mut SessionCommandParams<'_>,
    command: &SessionSlashCommand,
    images: &[pa_agent::types::ImageContent],
) -> SessionCommandExecution {
    let mut execution = SessionCommandExecution::default();
    // The echo row is recorded BEFORE the command runs, so the command's
    // own work sees it in the session branch.
    let echo = session_command_echo_row(command);
    execution.push_message(echo.clone());
    if let Err(error) = persist_rows(engine, std::iter::once(&echo)).await {
        execution.error = Some(error);
        return execution;
    }
    if command.name == "refine" {
        // Append only the new bookkeeping row. Rebuilding from disk here could
        // resurrect retry-dropped messages and change the cached model prefix.
        if let Some(message) =
            super::session_message_to_loop(&pa_types::session::AgentMessage::Custom(echo))
        {
            engine.session.agent().append_messages(vec![message]).await;
        }
    }
    let result = match command.name {
        "compact" => execute_compact(engine, params, command, &mut execution).await,
        "refine" => execute_refine(engine, params, command, &mut execution),
        "goal" => execute_goal(engine, command, images, &mut execution).await,
        "autonomous" => execute_autonomous(params, command, &mut execution),
        "chisle" => execute_chisle(engine, command, &mut execution).await,
        other => Err(format!("Unknown session command: {other}")),
    };
    if let Err(message) = result {
        execution.push_message(slash_command_result(
            command,
            format!("Command failed: {message}"),
            false,
            "error",
            Some(&message),
            true,
        ));
        execution.error = Some(message);
    }
    // The echo row is already durable; the rest follow in order.
    if let Err(error) = persist_rows(engine, execution.messages.iter().skip(1)).await {
        execution.error = Some(error);
    }
    if command.name == "refine" {
        let messages = execution
            .messages
            .iter()
            .skip(1)
            .filter_map(|row| {
                super::session_message_to_loop(&pa_types::session::AgentMessage::Custom(
                    row.clone(),
                ))
            })
            .collect();
        engine.session.agent().append_messages(messages).await;
    } else {
        sync_live_context(engine).await;
    }
    execution
}

/// The live agent context mirrors the durable rows (so the next admitted
/// turn's request carries them); the rebuild is idempotent — the compaction
/// path rebuilds mid-execution, the refinement path pushes rows mid-execution.
async fn sync_live_context(engine: &SessionEngine) {
    let session = engine.session.session_handle().clone();
    let rebuilt = {
        let session = session.lock().await;
        session.active_context().messages
    };
    // The raw session messages (not the LLM view): custom rows keep their
    // wire identity in the live context, like TS's state push.
    let loop_messages: Vec<pa_agent::types::AgentMessage> = rebuilt
        .iter()
        .filter_map(super::session_message_to_loop)
        .collect();
    engine.session.agent().set_messages(loop_messages).await;
}

/// `/compact`: summarize and cut, or skip silently (TS `CompactionSkippedError`).
async fn execute_compact(
    engine: &SessionEngine,
    params: &SessionCommandParams<'_>,
    command: &SessionSlashCommand,
    execution: &mut SessionCommandExecution,
) -> Result<(), String> {
    let instructions = (!command.args.is_empty()).then_some(command.args.as_str());
    let outcome = match engine
        .session
        .compact(
            instructions,
            params.model,
            params.api_key.clone(),
            params.compaction_abort,
        )
        .await
    {
        Ok(outcome) => outcome,
        // TS `_performCompaction` throws "Compaction cancelled" on abort.
        Err(error) if pa_agent::abort::is_abort_error(&error) => {
            execution.compaction_aborted = true;
            return Err("Compaction cancelled".to_string());
        }
        Err(error) => return Err(format!("{error:#}")),
    };
    match outcome {
        CompactOutcome::Skipped(skip) => {
            execution.compaction_skipped = Some(skip.user_message());
        }
        CompactOutcome::Ran(run) => {
            if let Some(telemetry) = &engine.telemetry {
                telemetry.note_compaction(Some(run.duration_ms));
            }
            execution.compaction = Some(CompactionExecution {
                entry: run.entry,
                result: run.result,
                ipython_state: run.ipython_state,
            });
        }
    }
    Ok(())
}

/// `/refine`: schedule planning without holding the host command runner.
fn execute_refine(
    engine: &SessionEngine,
    params: &mut SessionCommandParams<'_>,
    command: &SessionSlashCommand,
    execution: &mut SessionCommandExecution,
) -> Result<(), String> {
    let options = parse_refine_command_options(&command.args)?;
    let refine_options = RefineOptions {
        global: options.global,
        instructions: options.instructions,
        rollback_id: options.rollback_id,
    };
    execution.pending_refinement = Some(engine.session.start_refinement(
        refine_options,
        RefinementSource::User,
        params.model.clone(),
        params.api_key.take(),
    ));
    Ok(())
}

/// `/goal`: status, clear, pause, resume, and start (which schedules
/// the first continuation turn).
async fn execute_goal(
    engine: &SessionEngine,
    command: &SessionSlashCommand,
    images: &[pa_agent::types::ImageContent],
    execution: &mut SessionCommandExecution,
) -> Result<(), String> {
    let goal = parse_goal_command(&command.args)?;
    // The goal command's fixed choice for the feature-outcome seam
    // (captured before the driver arm moves the command's fields).
    let goal_choice = match goal {
        GoalCommand::Status => "status",
        GoalCommand::Clear => "clear",
        GoalCommand::Pause => "pause",
        GoalCommand::Resume => "resume",
        GoalCommand::Start { .. } => "create",
    };
    let driver: Arc<tokio::sync::Mutex<GoalDriver>> = engine.goal_driver.clone();
    let session = engine.session.session_handle().clone();
    let mut context_message: Option<CustomMessage> = None;
    {
        let mut driver = driver.lock().await;
        let mut session = session.lock().await;
        // The clear's reply reflects the action, not the post-clear state
        // (the operator's 2026-09-25 bug report): a clear that removed a goal
        // record answers "Goal cleared."; nothing-to-clear keeps the plain status.
        let mut cleared_goal = false;
        match goal {
            GoalCommand::Status => {}
            // TS `_clearGoal`/`_pauseGoal`/`_startGoal` route through
            // `_clearQueuedGoalContexts` first: a minted continuation
            // waiting in the queue never runs behind the state change.
            GoalCommand::Clear => {
                engine.purge_queued_goal_contexts();
                cleared_goal =
                    driver.state().objective.is_some() && driver.state().status != GoalStatus::Idle;
                driver
                    .clear(&mut session)
                    .map_err(|error| format!("{error:#}"))?;
            }
            GoalCommand::Pause => {
                engine.purge_queued_goal_contexts();
                driver
                    .pause(&mut session, "Paused by user")
                    .map_err(|error| format!("{error:#}"))?;
            }
            GoalCommand::Resume => {
                context_message = driver
                    .resume(&mut session)
                    .map_err(|error| format!("{error:#}"))?;
            }
            GoalCommand::Start {
                objective,
                token_budget,
            } => {
                engine.purge_queued_goal_contexts();
                let state = driver
                    .start(&mut session, &objective, token_budget)
                    .map_err(|error| format!("{error:#}"))?;
                // TS `_startGoal`: only the objective-start context takes the
                // prompt's attached images; the other goal arms ignore them.
                context_message = Some(
                    create_goal_context_message(&state, GoalContextKind::Continuation, images)
                        .map_err(|error| format!("{error:#}"))?,
                );
            }
        }
        let status_text = if cleared_goal {
            "Goal cleared.".to_string()
        } else {
            goal_status_text(driver.state())
        };
        execution.push_message(slash_command_result(
            command,
            status_text,
            true,
            "info",
            None,
            true,
        ));
    }
    // The goal-context row becomes the turn's primary record (an
    // injected custom row), never an early durable row — the loop
    // admission appends it once.
    execution.continuation_message = context_message;
    // The goal command's observed result at this seam (the driver applied
    // the action), counted as `feature_goal_completed_count`.
    if let Some(telemetry) = engine.telemetry.as_ref() {
        telemetry.note_feature_outcome("goal", "completed", Some(goal_choice));
    }
    Ok(())
}

/// `/autonomous`: status, on (with budget flags), off; emits the
/// durable `autonomous_status` row.
fn execute_autonomous(
    params: &mut SessionCommandParams<'_>,
    command: &SessionSlashCommand,
    execution: &mut SessionCommandExecution,
) -> Result<(), String> {
    let parsed = parse_autonomous_command(&command.args)?;
    match parsed {
        AutonomousCommand::Status => {}
        AutonomousCommand::On { config } => {
            set_autonomous_enabled(params.autonomous, true);
            set_autonomous_limits(params.autonomous, &config);
        }
        AutonomousCommand::Off => set_autonomous_enabled(params.autonomous, false),
    }
    let status = autonomous_status(params.autonomous);
    execution.push_message(CustomMessage {
        custom_type: AUTONOMOUS_STATUS_CUSTOM_TYPE.to_string(),
        content: pa_types::ai::UserContent::Text(format_autonomous_status(&status)),
        display: true,
        details: serde_json::to_value(&status).ok(),
        timestamp: now_millis(),
        rest: serde_json::Map::default(),
    });
    Ok(())
}

/// `/chisle`: toggle, report, or schedule a one-shot audit/review turn
/// (its instruction is the hidden continuation row the turn runs on).
async fn execute_chisle(
    engine: &SessionEngine,
    command: &SessionSlashCommand,
    execution: &mut SessionCommandExecution,
) -> Result<(), String> {
    let chisle = engine
        .session
        .chisle()
        .ok_or_else(|| "Chisle is unavailable in this session".to_string())?;
    let reply = crate::chisle::command::run(chisle, &command.args)?;
    if let Some((custom_type, data)) = reply.mode_entry {
        let session = engine.session.session_handle().clone();
        let mut session = session.lock().await;
        session
            .append_custom_entry(custom_type, Some(data))
            .and_then(|_| session.flush_now())
            .map_err(|error| error.to_string())?;
    }
    execution.push_message(slash_command_result(
        command,
        reply.status,
        true,
        "info",
        None,
        true,
    ));
    execution.continuation_message = reply.task.map(|task| CustomMessage {
        custom_type: crate::chisle::TASK_CUSTOM_TYPE.to_string(),
        content: pa_types::ai::UserContent::Text(task),
        display: false,
        details: None,
        timestamp: now_millis(),
        rest: serde_json::Map::default(),
    });
    Ok(())
}

/// The rows are durable in the session's own entry chain: the live context
/// rebuild and a later `/compact` see the same rows the host runtime persists.
async fn persist_rows<'a>(
    engine: &SessionEngine,
    messages: impl Iterator<Item = &'a CustomMessage>,
) -> Result<(), String> {
    let session = engine.session.session_handle().clone();
    let mut session = session.lock().await;
    for message in messages {
        session
            .append_custom_message(
                &message.custom_type,
                message.content.clone(),
                message.display,
                message.details.clone(),
            )
            .map_err(|error| error.to_string())?;
    }
    session.flush_now().map_err(|error| error.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::goals::{empty_goal_state, GoalState, GoalStatus};
    use pa_types::ai::UserContent;

    fn command(name: &'static str, args: &str) -> SessionSlashCommand {
        let text = if args.is_empty() {
            format!("/{name}")
        } else {
            format!("/{name} {args}")
        };
        SessionSlashCommand {
            name,
            args: args.to_string(),
            text,
        }
    }

    fn message_text(message: &CustomMessage) -> String {
        message.content.text()
    }

    #[test]
    fn echo_row_shape_matches_ts() {
        let echo = session_command_echo_row(&command("compact", "focus on tests"));
        assert_eq!(echo.custom_type, "session_slash_command");
        assert_eq!(message_text(&echo), "/compact focus on tests");
        assert!(echo.display);
        let details = echo.details.unwrap();
        assert_eq!(
            details["command"],
            serde_json::json!({
                "name": "compact",
                "args": "focus on tests",
                "text": "/compact focus on tests",
            })
        );
    }

    #[test]
    fn result_row_shape_matches_ts() {
        let result = slash_command_result(
            &command("goal", "ship it"),
            "Goal active: ship it".to_string(),
            true,
            "info",
            None,
            true,
        );
        assert_eq!(result.custom_type, "session_slash_command_result");
        assert_eq!(message_text(&result), "Goal active: ship it");
        let details = result.details.unwrap();
        assert_eq!(details["success"], serde_json::json!(true));
        assert_eq!(details["severity"], serde_json::json!("info"));

        let failed = slash_command_result(
            &command("refine", ""),
            "Command failed: boom".to_string(),
            false,
            "error",
            Some("boom"),
            true,
        );
        assert_eq!(failed.details.unwrap()["error"], serde_json::json!("boom"));
    }

    #[test]
    fn goal_status_text_matches_ts() {
        let mut state = empty_goal_state();
        assert_eq!(goal_status_text(&state), "No active goal.");
        state.objective = Some("ship it".to_string());
        state.status = GoalStatus::Active;
        assert_eq!(goal_status_text(&state), "Goal active: ship it");
        state.status = GoalStatus::Paused;
        assert_eq!(goal_status_text(&state), "Goal paused: ship it");
        state.status = GoalStatus::BudgetLimited;
        assert_eq!(goal_status_text(&state), "Goal budget_limited: ship it");
    }

    #[tokio::test]
    async fn autonomous_status_row_emitted() {
        // The autonomous branch touches only the runtime state.
        let mut autonomous = crate::autonomous::create_autonomous_runtime_state(None, None);
        let mut execution = SessionCommandExecution::default();
        execute_autonomous(
            &mut SessionCommandParams {
                model: &scripted_model(),
                compaction_abort: None,
                api_key: None,
                autonomous: &mut autonomous,
            },
            &command("autonomous", "on --max-turns 5"),
            &mut execution,
        )
        .unwrap();
        assert!(autonomous.enabled);
        assert_eq!(autonomous.limits.max_turns, 5);
        assert_eq!(execution.messages.len(), 1);
        let status = &execution.messages[0];
        assert_eq!(status.custom_type, "autonomous_status");
        assert!(message_text(status).starts_with("[autonomous-status: on]"));
        assert!(matches!(status.content, UserContent::Text(_)));
    }

    fn scripted_model() -> pa_types::ai::Model {
        serde_json::from_value(serde_json::json!({
            "id": "m", "name": "m", "api": "openai-completions", "provider": "test",
            "baseUrl": "http://localhost", "reasoning": false, "input": ["text"],
            "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0 },
            "contextWindow": 1000, "maxTokens": 100
        }))
        .unwrap()
    }

    #[test]
    fn goal_state_slugs() {
        let state = GoalState {
            status: GoalStatus::Complete,
            ..empty_goal_state()
        };
        assert_eq!(state.status.slug(), "complete");
    }
}
