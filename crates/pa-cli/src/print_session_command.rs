use std::sync::Arc;

use pa_core::autonomous::AutonomousRuntimeState;
use pa_core::session_engine::engine::SessionEngine;
use pa_core::session_engine::session_commands::{
    execute_session_command, session_command_echo_row, SessionCommandExecution,
    SessionCommandParams,
};
use pa_core::session_engine::slash_commands::SessionSlashCommand;
use pa_types::ai::Model;
use serde_json::{json, Value};

use crate::print_goal::PrintGoalSurface;

fn compact_custom_instructions(command: &SessionSlashCommand) -> Option<String> {
    let args = command.args.trim();
    (!args.is_empty()).then(|| args.to_string())
}

fn manual_compaction_end_success(
    execution: &SessionCommandExecution,
    custom_instructions: Option<&str>,
) -> Value {
    let compaction = execution
        .compaction
        .as_ref()
        .expect("manual compaction_end success requires the compaction run");
    let result = json!({
        "summary": compaction.result.summary,
        "firstKeptEntryId": compaction.result.first_kept_entry_id,
        "tokensBefore": compaction.result.tokens_before,
        "details": compaction
            .entry
            .details
            .clone()
            .unwrap_or(json!({ "readFiles": [], "modifiedFiles": [] })),
    });
    let mut event = json!({
        "type": "compaction_end",
        "reason": "manual",
        "result": result,
        "aborted": false,
        "willRetry": false,
    });
    if let Some(instructions) = custom_instructions {
        event["customInstructions"] = json!(instructions);
    }
    event
}

fn manual_compaction_end_unsuccessful(
    message: &str,
    severity: &str,
    custom_instructions: Option<&str>,
) -> Value {
    let mut event = json!({
        "type": "compaction_end",
        "reason": "manual",
        "aborted": false,
        "willRetry": false,
        "errorMessage": message,
        "errorSeverity": severity,
    });
    if let Some(instructions) = custom_instructions {
        event["customInstructions"] = json!(instructions);
    }
    event
}

/// A `/refine` hands its background planning to `boundary` — the same disposal
/// drain that finishes every other in-flight refinement.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn execute_prompt_session_command(
    engine: &Arc<SessionEngine>,
    goal: &Arc<PrintGoalSurface>,
    model: &Model,
    api_key: Option<String>,
    autonomous: &Arc<tokio::sync::Mutex<AutonomousRuntimeState>>,
    boundary: &mut crate::print_boundary::TurnBoundary,
    command: &SessionSlashCommand,
    images: &[pa_agent::types::ImageContent],
) -> SessionCommandExecution {
    goal.emit_command_phase("preparing", &command.text).await;
    goal.emit_command_phase("running", &command.text).await;
    goal.emit_row_pair(&session_command_echo_row(command));
    let is_compact = command.name == "compact";
    let custom_instructions = compact_custom_instructions(command);
    if is_compact {
        let mut event = json!({ "type": "compaction_start", "reason": "manual" });
        if let Some(instructions) = &custom_instructions {
            event["customInstructions"] = json!(instructions);
        }
        goal.emit_stream_event(&event);
    }
    let mut execution = {
        let mut autonomous = autonomous.lock().await;
        let mut params = SessionCommandParams {
            model,
            compaction_abort: None,
            api_key,
            autonomous: &mut autonomous,
        };
        execute_session_command(engine, &mut params, command, images).await
    };
    if is_compact {
        if let Some(message) = execution
            .compaction
            .as_ref()
            .and_then(|compaction| compaction.ipython_state.as_ref())
        {
            goal.emit_row_pair(message);
        }
        let end = if execution.compaction.is_some() {
            manual_compaction_end_success(&execution, custom_instructions.as_deref())
        } else if let Some(skipped) = execution.compaction_skipped {
            manual_compaction_end_unsuccessful(skipped, "warning", custom_instructions.as_deref())
        } else {
            let error = execution
                .error
                .as_deref()
                .unwrap_or("compaction did not run");
            manual_compaction_end_unsuccessful(
                &format!("Compaction failed: {error}"),
                "error",
                custom_instructions.as_deref(),
            )
        };
        goal.emit_stream_event(&end);
    }
    if let Some(pending) = execution.pending_refinement.take() {
        boundary.report_background_refinement(pending, /*fails_run*/ true);
    }
    if command.name == "goal" {
        goal.publish_goal_update_forced(engine).await;
    }
    if let Some(continuation) = &execution.continuation_message {
        goal.emit_command_queue_hold(&command.text, continuation)
            .await;
    }
    for row in execution.messages.iter().skip(1) {
        goal.emit_row_pair(row);
    }
    if let Some(continuation) = &execution.continuation_message {
        goal.emit_command_queue_drain(continuation).await;
    } else {
        goal.emit_queue_idle().await;
    }
    execution
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::print_boundary::TurnBoundary;
    use crate::print_goal::PrintGoalSurface;
    use pa_core::session_engine::slash_commands::{parse_session_command, SlashCommandRegistry};
    use serde_json::json;

    type Frames = std::sync::Arc<std::sync::Mutex<Vec<Value>>>;

    fn capture_sink() -> (Frames, crate::print_goal::EventSink) {
        let frames: Frames = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink: crate::print_goal::EventSink = {
            let frames = Arc::clone(&frames);
            Arc::new(move |event: &Value| {
                frames.lock().unwrap().push(event.clone());
            })
        };
        (frames, sink)
    }

    fn trace(frames: &Frames) -> Vec<String> {
        frames
            .lock()
            .unwrap()
            .iter()
            .map(|event| match event["type"].as_str().unwrap_or_default() {
                "session_action_update" => {
                    let actions = &event["actions"];
                    let active = &actions["active"];
                    if active.is_null() {
                        format!(
                            "sau:idle:{}",
                            actions["queuedCount"].as_u64().unwrap_or_default()
                        )
                    } else {
                        format!(
                            "sau:{}:{}",
                            active["kind"].as_str().unwrap_or_default(),
                            active["phase"].as_str().unwrap_or_default()
                        )
                    }
                }
                "message_start" | "message_end" => format!(
                    "{}:{}",
                    event["type"].as_str().unwrap(),
                    event["message"]["customType"].as_str().unwrap_or("message")
                ),
                "goal_update" => format!(
                    "goal_update:{}",
                    event["goal"]["status"].as_str().unwrap_or_default()
                ),
                "compaction_start" => "compaction_start:manual".to_string(),
                "compaction_end" => {
                    if event.get("result").is_some() {
                        "compaction_end:manual:success".to_string()
                    } else {
                        format!(
                            "compaction_end:manual:{}",
                            event["errorSeverity"].as_str().unwrap_or_default()
                        )
                    }
                }
                "refine_complete" => "refine_complete".to_string(),
                "refine_failed" => "refine_failed".to_string(),
                other => other.to_string(),
            })
            .collect()
    }

    async fn custom_rows(engine: &Arc<SessionEngine>) -> Vec<(String, String)> {
        engine
            .session
            .entries()
            .await
            .into_iter()
            .filter_map(|entry| match entry {
                pa_types::session::FileEntry::CustomMessage { payload, .. } => Some((
                    payload.custom_type.clone(),
                    match &payload.content {
                        pa_types::ai::UserContent::Text(text) => text.clone(),
                        pa_types::ai::UserContent::Blocks(_) => String::new(),
                    },
                )),
                _ => None,
            })
            .collect()
    }

    struct Bed {
        engine: Arc<SessionEngine>,
        model: Model,
        goal: Arc<PrintGoalSurface>,
        autonomous: Arc<tokio::sync::Mutex<AutonomousRuntimeState>>,
        frames: Frames,
        _run: Arc<crate::headless_autonomous::HeadlessAutonomous>,
        _dir: tempfile::TempDir,
    }

    async fn bed(script: Value) -> Bed {
        bed_with_settings(script, json!({})).await
    }

    async fn bed_with_settings(script: Value, settings: Value) -> Bed {
        let dir = tempfile::TempDir::new().unwrap();
        let agent_dir = dir.path().join("agent");
        std::fs::create_dir_all(&agent_dir).unwrap();
        std::fs::write(agent_dir.join("settings.json"), settings.to_string()).unwrap();
        let parsed = pa_ai::faux::script::parse_faux_script(&script).unwrap();
        let registration =
            pa_ai::faux::register_faux_provider(pa_ai::faux::RegisterFauxProviderOptions {
                models: Some(vec![parsed.model.clone()]),
                ..Default::default()
            });
        registration.set_responses(parsed.responses);
        registration.set_repeat_last_response(parsed.repeat_last_response);
        let model = registration.get_model();
        let stream_fn =
            pa_core::session_engine::provider_adapter::real_stream_fn(None, model.clone());
        let agent_model: pa_agent::types::Model =
            serde_json::from_value(serde_json::to_value(&model).unwrap()).unwrap();
        let session_manager = pa_core::session::manager::SessionManager::persisted(
            dir.path(),
            &dir.path().join("sessions"),
        );
        let engine = Arc::new(
            pa_core::session_engine::engine::create_session(
                pa_core::session_engine::engine::SessionEngineConfig {
                    cell_wake: None,
                    on_background_cell: None,
                    on_late_sent_agent_message: None,
                    semantic_edges: None,
                    cron_store: None,
                    telemetry: None,
                    cwd: dir.path().to_path_buf(),
                    agent_dir,
                    mcp_manager: None,
                    model: Some(agent_model),
                    thinking_level: None,
                    stream_fn: Some(stream_fn),
                    tools: Vec::new(),
                    custom_system_prompt: None,
                    prompt_guidelines: Vec::new(),
                    session_manager: Some(session_manager),
                    extra_host_handlers: None,
                    conversation_log_path: None,
                    additional_skill_paths: Vec::new(),
                    additional_prompt_paths: Vec::new(),
                    extra_builtin_skill_overrides: Vec::new(),
                    rlm_subagent_host: None,
                    usage_store: None,

                    inbox: None,
                    progress_note_emit: None,
                    factory_child: false,
                    refine_child: false,
                    factory_contract: None,
                    daemonless: true,
                    rlm_depth: None,
                    model_info: Some(model.clone()),
                    kernel_ready_gate: None,
                    prewarm_ipython_kernel: None,
                    on_background_work_settled: None,
                    bash_notice_wake: None,
                    queued_goal_context_purge: None,
                    queued_steering_probe: None,
                    should_stop_after_turn: None,
                    image_model_router: None,
                    steering_mode: None,
                    follow_up_mode: None,
                },
            )
            .await
            .unwrap(),
        );
        let (frames, sink) = capture_sink();
        let goal = Arc::new(PrintGoalSurface::with_sink(true, sink));
        goal.seed_publish_baseline(&engine).await;
        let _accounting = goal.wire_accounting(&engine, engine.session.agent()).await;
        let run = Arc::new(crate::headless_autonomous::HeadlessAutonomous::disabled(
            dir.path(),
        ));
        crate::print_autonomous::wire_continuation_hook(
            &engine,
            engine.session.agent(),
            &model,
            &goal,
            &run,
            None,
        );
        let autonomous = run.state_handle();
        Bed {
            engine,
            model,
            goal,
            autonomous,
            frames,
            _run: run,
            _dir: dir,
        }
    }

    fn command(text: &str) -> SessionSlashCommand {
        let registry = SlashCommandRegistry::builtin();
        parse_session_command(&registry, text).expect("the test text is a session command")
    }

    async fn run_command(bed: &Bed, text: &str) -> Option<String> {
        let mut boundary = TurnBoundary::new(false);
        let execution = execute_prompt_session_command(
            &bed.engine,
            &bed.goal,
            &bed.model,
            None,
            &bed.autonomous,
            &mut boundary,
            &command(text),
            &[],
        )
        .await;
        if execution.error.is_some() {
            return execution.error;
        }
        if let Some(continuation) = execution.continuation_message {
            bed.goal
                .run_session_command_continuation(
                    &bed.engine,
                    &mut boundary,
                    &bed.model,
                    None,
                    &continuation,
                )
                .await
                .unwrap();
        }
        bed.goal
            .drive_boundary(&bed.engine, &mut boundary, &bed.model, None)
            .await
            .unwrap();
        None
    }

    fn script(responses: &Value) -> Value {
        json!({
            "engine": "faux",
            "modelId": "faux-1",
            "modelName": "Faux Model",
            "reasoning": false,
            "contextWindow": 128_000,
            "responses": responses,
        })
    }

    #[tokio::test]
    async fn goal_status_stream_matches_ts() {
        let test = bed(script(&json!([]))).await;
        assert_eq!(run_command(&test, "/goal status").await, None);
        assert_eq!(
            trace(&test.frames),
            vec![
                "sau:session_command:preparing",
                "sau:session_command:running",
                "message_start:session_slash_command",
                "message_end:session_slash_command",
                "goal_update:idle",
                "message_start:session_slash_command_result",
                "message_end:session_slash_command_result",
                "sau:idle:0",
            ]
        );
        assert_eq!(
            custom_rows(&test.engine).await,
            vec![
                (
                    "session_slash_command".to_string(),
                    "/goal status".to_string()
                ),
                (
                    "session_slash_command_result".to_string(),
                    "No active goal.".to_string()
                ),
            ]
        );
        let state = test.engine.session.agent().state().await;
        let messages: Vec<pa_types::session::AgentMessage> = state
            .messages
            .iter()
            .filter_map(pa_core::session_engine::provider_adapter::json_round_trip)
            .collect();
        let result = pa_core::session_engine::headless::select_headless_terminal_result(&messages);
        let primary = result.primary.expect("the result row is the primary");
        assert_eq!(primary.stdout_text().as_deref(), Some("No active goal."));
    }

    #[tokio::test]
    async fn goal_start_admits_the_continuation() {
        let test = bed(script(&json!([{"text": "goal turn reply"}]))).await;
        assert_eq!(run_command(&test, "/goal ship it").await, None);
        assert_eq!(
            trace(&test.frames),
            vec![
                "sau:session_command:preparing",
                "sau:session_command:running",
                "message_start:session_slash_command",
                "message_end:session_slash_command",
                "goal_update:active",
                "sau:session_command:running",
                "message_start:session_slash_command_result",
                "message_end:session_slash_command_result",
                "sau:idle:1",
                "sau:turn:preparing",
                "sau:turn:committing",
                "sau:turn:running",
                "goal_update:active",
                "goal_update:active",
                "goal_update:error",
                "sau:idle:0",
            ]
        );
        let rows = custom_rows(&test.engine).await;
        assert_eq!(rows[0].0, "session_slash_command");
        assert_eq!(rows[1].1, "Goal active: ship it");
        assert!(rows.iter().any(|row| row.0 == "goal_context"));
    }

    #[tokio::test]
    async fn goal_clear_answers_the_action_it_took() {
        let test = bed(script(&json!([{"text": "goal turn reply"}]))).await;
        assert_eq!(run_command(&test, "/goal ship it").await, None);
        let rows = custom_rows(&test.engine).await;
        assert_eq!(rows[1].1, "Goal active: ship it");

        let last_result = |rows: &[(String, String)]| -> String {
            rows.iter()
                .rev()
                .find(|(custom_type, _)| custom_type == "session_slash_command_result")
                .map(|(_, text)| text.clone())
                .expect("a result row")
        };

        let trace_before_clear = trace(&test.frames).len();
        assert_eq!(run_command(&test, "/goal clear").await, None);
        assert_eq!(
            last_result(&custom_rows(&test.engine).await),
            "Goal cleared."
        );
        assert!(
            trace(&test.frames)[trace_before_clear..].contains(&"goal_update:idle".to_string()),
            "the clear never published the empty state: {:?}",
            trace(&test.frames)
        );

        assert_eq!(run_command(&test, "/goal clear").await, None);
        assert_eq!(
            last_result(&custom_rows(&test.engine).await),
            "No active goal."
        );
        assert_eq!(run_command(&test, "/goal status").await, None);
        assert_eq!(
            last_result(&custom_rows(&test.engine).await),
            "No active goal."
        );
    }

    #[tokio::test]
    async fn compact_skip_warns_without_a_row() {
        let test = bed(script(&json!([]))).await;
        assert_eq!(run_command(&test, "/compact").await, None);
        assert_eq!(
            trace(&test.frames),
            vec![
                "sau:session_command:preparing",
                "sau:session_command:running",
                "message_start:session_slash_command",
                "message_end:session_slash_command",
                "compaction_start:manual",
                "compaction_end:manual:warning",
                "sau:idle:0",
            ]
        );
        assert_eq!(
            custom_rows(&test.engine).await,
            vec![("session_slash_command".to_string(), "/compact".to_string())]
        );
    }

    #[tokio::test]
    async fn failed_command_carries_the_raw_error() {
        let settings = json!({
            "compaction": {"enabled": true, "reserveTokens": 1, "keepRecentTokens": 10}
        });
        let test =
            bed_with_settings(script(&json!([{"text": "r1"}, {"text": "r2"}])), settings).await;
        let long_seed = "seed turn one ".to_string() + &"x".repeat(15000);
        test.engine
            .session
            .prompt(
                &long_seed,
                pa_core::session_engine::PromptOptions::default(),
            )
            .await
            .unwrap();
        test.engine.session.agent().wait_for_idle().await;
        let long_seed_two = "seed turn two ".to_string() + &"x".repeat(15000);
        test.engine
            .session
            .prompt(
                &long_seed_two,
                pa_core::session_engine::PromptOptions::default(),
            )
            .await
            .unwrap();
        test.engine.session.agent().wait_for_idle().await;
        let error = run_command(&test, "/compact focus").await;
        assert_eq!(
            error.as_deref(),
            Some("Summarization failed: No more faux responses queued")
        );
        let rows = custom_rows(&test.engine).await;
        assert_eq!(rows.last().unwrap().0, "session_slash_command_result");
        assert!(rows.last().unwrap().1.starts_with("Command failed:"));
    }
}
