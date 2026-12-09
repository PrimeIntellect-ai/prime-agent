use std::sync::Arc;

use pa_agent::abort::AbortController;
use pa_core::session_engine::session_commands::{
    session_command_echo_row, session_command_failure_row, SessionCommandExecution,
};
use pa_core::session_engine::slash_commands::{
    parse_session_command, SessionSlashCommand, SlashCommandRegistry,
};
use pa_types::session::AgentMessage;

use crate::agent_engine::AgentSessionEngine;
use crate::engine::EngineEvent;

pub(crate) fn run_session_command(
    engine: &AgentSessionEngine,
    command: &SessionSlashCommand,
    images: &[pa_agent::types::ImageContent],
    emit: &mut dyn FnMut(EngineEvent) -> bool,
) -> Option<SessionCommandExecution> {
    let is_compact = command.name == "compact";
    if !emit(EngineEvent::CustomMessage(custom_message_value(
        &session_command_echo_row(command),
    ))) {
        return None;
    }
    let controller = is_compact.then(|| {
        let controller = Arc::new(AbortController::new());
        *engine
            .auto_compaction_abort
            .lock()
            .expect("auto compaction abort lock") = Some(Arc::clone(&controller));
        controller
    });
    if is_compact {
        let custom_instructions = compact_custom_instructions(command);
        let start =
            crate::compaction::compaction_start_event("manual", custom_instructions.as_deref());
        if !emit(EngineEvent::CompactionStart { event: start }) {
            if let Some(controller) = &controller {
                engine.clear_auto_compaction_abort(controller);
            }
            return None;
        }
    }
    let signal = controller.as_ref().map(|controller| controller.signal());
    let result = engine.execute_session_command(command, images, signal.as_ref());
    if let Some(controller) = &controller {
        engine.clear_auto_compaction_abort(controller);
    }
    let mut execution = match result {
        Ok(execution) => execution,
        Err(error) => {
            let error = format!("{error:#}");
            let execution = SessionCommandExecution {
                messages: vec![session_command_failure_row(command, &error)],
                compaction: None,
                compaction_skipped: None,
                compaction_aborted: false,
                continuation_message: None,
                error: Some(error),
                pending_refinement: None,
            };
            if !emit_compact_end(command, &execution, emit) {
                return None;
            }
            for message in &execution.messages {
                if !emit(EngineEvent::CustomMessage(custom_message_value(message))) {
                    return None;
                }
            }
            return Some(execution);
        }
    };
    // The pending refinement is a `/refine rollback` (a plain `/refine`
    // spawns the refinement child instead): a mechanical replay with no model
    // call. Its outcome lands inside the command's turn, so whoever waits on
    // the turn sees the outcome rows and event.
    if let Some(pending) = execution.pending_refinement.take() {
        let outcome = engine
            .runtime
            .block_on(pending)
            .unwrap_or_else(|error| Err(anyhow::anyhow!("refinement task failed: {error}")));
        match outcome {
            Ok(committed) => {
                for row in &committed.rows {
                    if !emit(EngineEvent::CustomMessage(custom_message_value(row))) {
                        return None;
                    }
                }
                let result = serde_json::to_value(&committed.result).unwrap_or_default();
                if !emit(EngineEvent::RefineComplete { result }) {
                    return None;
                }
            }
            Err(error) => {
                let failed = EngineEvent::RefineFailed {
                    error: format!("{error:#}"),
                    source: pa_core::session_engine::refine::RefinementSource::User,
                };
                if !emit(failed) {
                    return None;
                }
            }
        }
    }
    if let Some(message) = execution
        .compaction
        .as_ref()
        .and_then(|compaction| compaction.ipython_state.as_ref())
    {
        if !emit(EngineEvent::CustomMessage(custom_message_value(message))) {
            return None;
        }
    }
    if is_compact && !emit_compact_end(command, &execution, emit) {
        return None;
    }
    if command.name == "autonomous" {
        engine.clear_autonomous_continuations();
    }
    for message in execution.messages.iter().skip(1) {
        if !emit(EngineEvent::CustomMessage(custom_message_value(message))) {
            return None;
        }
    }
    Some(execution)
}

fn compact_custom_instructions(command: &SessionSlashCommand) -> Option<String> {
    let args = command.args.trim();
    (!args.is_empty()).then(|| args.to_string())
}

fn emit_compact_end(
    command: &SessionSlashCommand,
    execution: &SessionCommandExecution,
    emit: &mut dyn FnMut(EngineEvent) -> bool,
) -> bool {
    let custom_instructions = compact_custom_instructions(command);
    let (entry, event) = if let Some(compaction) = &execution.compaction {
        let entry = serde_json::to_value(&compaction.entry).unwrap_or(serde_json::Value::Null);
        let result =
            crate::compaction::compaction_result_value(&compaction.result, &compaction.entry);
        (
            entry,
            crate::compaction::compaction_end_success(
                "manual",
                &result,
                false,
                custom_instructions.as_deref(),
            ),
        )
    } else if execution.compaction_aborted {
        (
            serde_json::Value::Null,
            crate::compaction::compaction_end_unsuccessful(
                "manual",
                true,
                None,
                Some("error"),
                custom_instructions.as_deref(),
            ),
        )
    } else if let Some(skipped) = execution.compaction_skipped {
        (
            serde_json::Value::Null,
            crate::compaction::compaction_end_unsuccessful(
                "manual",
                false,
                Some(skipped),
                Some("warning"),
                custom_instructions.as_deref(),
            ),
        )
    } else {
        let error = execution
            .error
            .as_deref()
            .unwrap_or("compaction did not run");
        (
            serde_json::Value::Null,
            crate::compaction::compaction_end_unsuccessful(
                "manual",
                false,
                Some(&format!("Compaction failed: {error}")),
                Some("error"),
                custom_instructions.as_deref(),
            ),
        )
    };
    emit(EngineEvent::Compaction { entry, event })
}

pub(crate) fn parse_prompt_session_command(text: &str) -> Option<SessionSlashCommand> {
    let registry = SlashCommandRegistry::builtin();
    parse_session_command(&registry, text)
}

pub(crate) fn custom_message_value(
    message: &pa_types::session::CustomMessage,
) -> serde_json::Value {
    serde_json::to_value(AgentMessage::Custom(message.clone())).unwrap_or(serde_json::Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_command_prompt_parsing() {
        let command = parse_prompt_session_command("/goal status").unwrap();
        assert_eq!(command.name, "goal");
        assert_eq!(command.args, "status");
        assert!(parse_prompt_session_command("plain prompt").is_none());
        assert!(parse_prompt_session_command("/model").is_none());
    }

    #[test]
    fn custom_rows_serialize_with_custom_role() {
        let command = parse_prompt_session_command("/compact focus").unwrap();
        let row = session_command_failure_row(&command, "boom");
        let value = custom_message_value(&row);
        assert_eq!(value["role"], "custom");
        assert_eq!(value["customType"], "session_slash_command_result");
        assert_eq!(value["content"], "Command failed: boom");
        assert_eq!(value["details"]["success"], false);
    }
}
