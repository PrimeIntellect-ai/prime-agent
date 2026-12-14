//! Custom-message chat rows: the decorated transcript surfaces for
//! `role: "custom"` wire messages (TS `agent-message.ts`,
//! `injected-prompt-message.ts`, `compaction-outcome-message.ts`,
//! `refinement-outcome-message.ts`, `shell-completion.ts`, and the generic
//! `custom-message.ts` panel) plus the user-message skill-invocation card
//! (TS `skill-invocation-message.ts`, parsed out of a user message's
//! `<skill>` block). Decode maps every custom type to the component
//! the TS dispatch (`createDisplayedCustomMessageComponent` /
//! `buildConversationComponents`) picks; rendering ports each component's
//! row geometry and theme colors.
//!
//! Rendering lives in the sibling modules (`render` for most components,
//! `injected_prompt` for the injected-prompt rows, `refinement` for the
//! refinement-outcome component).
//!
//! The dispatch follows the TS live path
//! (`createDisplayedCustomMessageComponent`): non-display rows render
//! nothing, every displayed type without a dedicated component (engine
//! bookkeeping like `harness_digest`, unknown types) renders the generic
//! `[<customType>]` panel. (The TS replay path `buildConversationComponents`
//! drops unknown types instead; the live interactive path is the TUI ground
//! truth, and the Rust engine persists those types with `display: false`.)
//!
//! Divergence (the operator's 2026-10-01 directive: "the factory child
//! status notices should be like subagent messages not user messages"): the
//! RLM child status notices (`rlm_child_terminal_notice` /
//! `rlm_child_failure`) render in the `agent_message` component's class —
//! child-originated mail, attributed to the exited subagent — where the TS
//! dispatch classes them as injected-prompt rows (turn prompts). The
//! notices still drive their turn (the daemon's `followUp` notice action is
//! unchanged); only the transcript row's class moves.
//!
//! Received mail and the inbox notices (`agent_message`, `inbox_notice`:
//! the daemon agent-inbox arrival and reminder notices) render no chat
//! rows: they still reach the model, the session log, and the session
//! wake, but a row per message is too much noise (operator ruling
//! 2026-11-29). The notice renderers stay for the cell's own
//! `rlm.inbox.read` output.

pub(crate) mod geometry;
pub(crate) mod injected_prompt;
pub(crate) mod refinement;
pub(crate) mod render;
pub mod skill_invocation;

pub use skill_invocation::{skill_invocation_entries, SkillInvocationRow};

use injected_prompt::injected_prompt_row;
pub use injected_prompt::{InjectedPromptKind, InjectedPromptRow};

use crate::chat::{ChatEntry, StatusKind};
use crate::theme::ThemeColor;
pub use pa_types::inbox_notice::{
    AGENT_MESSAGE_CUSTOM_TYPE, ASYNC_BACKGROUND_CELL_COMPLETION_CUSTOM_TYPE,
    ASYNC_BASH_COMPLETION_CUSTOM_TYPE, FACTORY_PROGRESS_NOTICE_CUSTOM_TYPE,
    HEARTBEAT_PROMPT_CUSTOM_TYPE, RLM_CHILD_FAILURE_CUSTOM_TYPE,
    RLM_CHILD_TERMINAL_NOTICE_CUSTOM_TYPE,
};
use pa_types::inbox_notice::{INBOX_NOTICE_CUSTOM_TYPE, INBOX_NOTICE_SENDER};
use serde_json::Value;

/// Custom types with a dedicated component (pa-core owns the engine-side
/// vocabulary, the render dispatch owns these).
pub const GOAL_CONTEXT_CUSTOM_TYPE: &str = "goal_context";
pub const IPYTHON_STATE_RESTORED_CUSTOM_TYPE: &str = "ipython_state_restored";
pub const PYTHON_SKILLS_UNAVAILABLE_CUSTOM_TYPE: &str = "python_skills_unavailable";
pub const COMPACTION_OUTCOME_CUSTOM_TYPE: &str = "compaction_outcome";
pub const REFINEMENT_OUTCOME_CUSTOM_TYPE: &str = "refinement_outcome";
/// The durable single-line outcome of one provider-retry episode (SANCTIONED DIVERGENCE,
/// operator ruling 2026-09-23: one terminal row per episode instead of TS's per-attempt error
/// rows). Wire twin of `pa_core::session_engine::messages::PROVIDER_RETRY_OUTCOME_CUSTOM_TYPE`.
pub const PROVIDER_RETRY_OUTCOME_CUSTOM_TYPE: &str = "provider_retry_outcome";
/// Wire twin of `pa_core::prompts::model_prompts::MODEL_PROMPT_ERROR_CUSTOM_TYPE`.
pub const MODEL_PROMPT_ERROR_CUSTOM_TYPE: &str = "model_prompt_error";
/// Wire twin of `pa_core::session_engine::skill_problems_notice::SKILL_PROBLEMS_CUSTOM_TYPE`.
pub const SKILL_PROBLEMS_CUSTOM_TYPE: &str = "skill_problems";
/// Wire twin of `pa_core::session_engine::model_resolution_notice::MODEL_RESOLUTION_WARNING_CUSTOM_TYPE`.
pub const MODEL_RESOLUTION_WARNING_CUSTOM_TYPE: &str = "model_resolution_warning";

/// Which agent-message side a row renders: the received transcript rows, or the
/// sent/queued ipython cell receipts. The direction word folds into the
/// viewer-relative arrow (`↓` received, `↑` sent/queued), so the variants carry no label.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentMessageDirection {
    /// The transcript custom-message rows (this chat received the mail).
    Received,
    /// A delivered receipt in ipython cell output.
    Sent,
    /// An undelivered receipt in ipython cell output.
    Queued,
}

/// The shared summary-line label: the direction word folds into the
/// viewer-relative arrow, so every direction carries the same label.
pub(crate) const AGENT_MESSAGE_LABEL: &str = "Agent message";

/// One agent-message summary row: `✉ Agent message · <arrow> <counterpart>` plus
/// the guttered body when expanded. The `✉` mail envelope is a sanctioned
/// divergence (Kevin directive 2026-09-24) from the TS `◆` diamond; the
/// collapsed row carries no preview.
#[derive(Debug, Clone, PartialEq)]
pub struct AgentMessageRow {
    /// Which side renders: it drives the viewer-relative arrow (`↑`
    /// sent/queued, `↓` received).
    pub direction: AgentMessageDirection,
    /// The counterpart agent's display name (session name, then the id
    /// fallbacks, then `unknown`); the relationship words never render.
    pub counterpart: String,
    /// `details.message` (the body shown expanded; never a collapsed
    /// preview).
    pub message: String,
    pub expanded_only: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct InboxNoticeRow {
    pub sender: String,
    pub class: String,
    pub text: String,
}

/// Visual outcome tier of a standalone background completion row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellCompletionOutcome {
    /// Completed normally (`✓`, muted).
    Finished,
    /// Explicitly stopped (`○`, muted — distinct from both normal success and failure).
    Stopped,
    /// Failed with an error or unexpected nonzero exit (`✗`, error).
    Failed,
}

/// One background completion row, standalone form (the TS live path attaches
/// the completion to a tool card, which the Rust engine never emits): a
/// background shell command's or an auto-backgrounded cell's. Collapsed it
/// paints the one summary line; expanded, the notice text below it.
#[derive(Debug, Clone, PartialEq)]
pub struct ShellCompletionRow {
    /// The summary after the mark (`Background shell command finished`).
    pub label: String,
    pub outcome: ShellCompletionOutcome,
    /// Raw content (`[bash-done pid:N exit:M] ...`, `[cell-done id:… status:…] ...`).
    pub content: String,
}

/// One refinement outcome row (TS `RefinementOutcomeMessageComponent`).
#[derive(Debug, Clone, PartialEq)]
pub struct RefinementOutcomeRow {
    /// `◆ <header>` (`Harness refined` or the full outcome line).
    pub header: String,
    /// Summary text (collapsed: two-line clamp).
    pub summary: String,
    /// `<outcome> · Refinement <id> · <scope>[ · rollback of <id>]` (dim).
    pub meta: String,
    pub edits: Vec<RefinementEditRow>,
}

/// One applied-edit section of a refinement outcome.
#[derive(Debug, Clone, PartialEq)]
pub struct RefinementEditRow {
    /// Label spans: the verb (or the whole failed line) carries its color.
    pub label: Vec<LabelPart>,
    pub reason: Option<String>,
    /// Expanded detail fields (label + plain value or removed/added change).
    pub fields: Vec<EditField>,
}

/// One label span: text plus an optional theme color.
#[derive(Debug, Clone, PartialEq)]
pub struct LabelPart {
    pub text: String,
    pub color: Option<ThemeColor>,
}

/// One edit field (TS `EditFieldRows`): plain value rows or a -/+ change.
#[derive(Debug, Clone, PartialEq)]
pub struct EditField {
    pub label: String,
    pub value: Vec<String>,
    pub change: Option<(Vec<String>, Vec<String>)>,
}

/// One generic custom row: the bold `[<customType>]` label header with
/// the guttered markdown body in `customMessageText` — every display-true
/// custom type without a dedicated component renders this way.
#[derive(Debug, Clone, PartialEq)]
pub struct CustomPanelRow {
    pub custom_type: String,
    pub content: String,
}

/// The transcript entries for one `custom`-role message, mirroring the TS
/// dispatch order: slash rows, compaction and refinement outcomes, the RLM
/// child status notices (agent-message class), shell completions, injected
/// prompts, then the generic panel. Non-display rows, received agent
/// messages, and inbox notices render nothing.
pub fn custom_message_entries(message: &Value) -> Vec<ChatEntry> {
    use pa_types::slash_commands::{
        SESSION_SLASH_COMMAND_CUSTOM_TYPE, SESSION_SLASH_COMMAND_RESULT_CUSTOM_TYPE,
    };
    let custom_type = message
        .get("customType")
        .and_then(Value::as_str)
        .unwrap_or("");
    let display = message
        .get("display")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    if !display {
        return Vec::new();
    }
    let content = crate::snapshot::message_text(message);
    let details = message.get("details").unwrap_or(&Value::Null);
    match custom_type {
        SESSION_SLASH_COMMAND_CUSTOM_TYPE | SESSION_SLASH_COMMAND_RESULT_CUSTOM_TYPE => {
            slash_row_entries(message, custom_type, &content, details)
        }
        COMPACTION_OUTCOME_CUSTOM_TYPE => vec![compaction_outcome_entry(message, details)],
        PROVIDER_RETRY_OUTCOME_CUSTOM_TYPE => {
            // The ONE line a retry episode leaves in the chat: the row
            // text the daemon carried, the tone from the verdict.
            vec![ChatEntry::Status {
                text: content,
                kind: if details.get("success").and_then(Value::as_bool) == Some(true) {
                    crate::chat::StatusKind::Info
                } else {
                    crate::chat::StatusKind::Error
                },
            }]
        }
        MODEL_PROMPT_ERROR_CUSTOM_TYPE
        | SKILL_PROBLEMS_CUSTOM_TYPE
        | MODEL_RESOLUTION_WARNING_CUSTOM_TYPE => vec![ChatEntry::Status {
            text: content,
            kind: crate::chat::StatusKind::Warning,
        }],
        REFINEMENT_OUTCOME_CUSTOM_TYPE => refinement::refinement_outcome_entries(message, details),
        // Received mail and inbox notices stay out of the terminal transcript: they still
        // reach the model, the session log, and the session wake, but a row per message is
        // too much noise (operator ruling 2026-11-29).
        AGENT_MESSAGE_CUSTOM_TYPE => vec![ChatEntry::AgentMessage(Box::new(agent_message_row(
            message, details,
        )))],
        INBOX_NOTICE_CUSTOM_TYPE => vec![ChatEntry::InboxNotice(Box::new(inbox_notice_row(
            message, details,
        )))],
        ASYNC_BASH_COMPLETION_CUSTOM_TYPE => vec![ChatEntry::ShellCompletion(Box::new(
            shell_completion_row(message, details),
        ))],
        ASYNC_BACKGROUND_CELL_COMPLETION_CUSTOM_TYPE => vec![ChatEntry::ShellCompletion(Box::new(
            cell_completion_row(message, details),
        ))],
        FACTORY_PROGRESS_NOTICE_CUSTOM_TYPE => vec![ChatEntry::ShellCompletion(Box::new(
            factory_progress_row(message, details),
        ))],
        HEARTBEAT_PROMPT_CUSTOM_TYPE
        | GOAL_CONTEXT_CUSTOM_TYPE
        | IPYTHON_STATE_RESTORED_CUSTOM_TYPE
        | PYTHON_SKILLS_UNAVAILABLE_CUSTOM_TYPE => {
            vec![ChatEntry::InjectedPrompt(Box::new(injected_prompt_row(
                custom_type,
                message,
                details,
            )))]
        }
        // The RLM child status notices are child-originated mail — the
        // spawned subagent's exit status (a factory's children included) —
        // so they render in the same quiet, counterpart-attributed
        // `Agent message` class the children's own `agent_message` rows
        // use (the operator's 2026-10-01 directive: "the factory child
        // status notices should be like subagent messages not user
        // messages"), not as turn-prompt rows. The notice text rides as
        // the row body, so nothing is lost.
        RLM_CHILD_FAILURE_CUSTOM_TYPE | RLM_CHILD_TERMINAL_NOTICE_CUSTOM_TYPE => {
            vec![ChatEntry::AgentMessage(Box::new(rlm_child_status_row(
                message, details,
            )))]
        }
        // Everything else - engine bookkeeping (`harness_digest`,
        // `refinement_notice`, worker recovery) and unknown types - renders
        // the generic panel, exactly like the TS live dispatch fallthrough
        // (those types persist with `display: false` and render nothing).
        _ => vec![generic_panel_entry(custom_type, message)],
    }
}

/// TS `CustomMessageComponent` fallthrough: the `[<customType>]` guttered
/// panel row.
fn generic_panel_entry(custom_type: &str, message: &Value) -> ChatEntry {
    ChatEntry::CustomPanel(Box::new(CustomPanelRow {
        custom_type: custom_type.to_string(),
        content: custom_content_text(message),
    }))
}

/// The session-command echo/result rows: the echo decodes to the user-block slash
/// row (the typed command IS user input); the result row to the status-row class.
fn slash_row_entries(
    message: &Value,
    custom_type: &str,
    content: &str,
    details: &Value,
) -> Vec<ChatEntry> {
    use pa_types::slash_commands::SESSION_SLASH_COMMAND_CUSTOM_TYPE;
    let is_command_row = custom_type == SESSION_SLASH_COMMAND_CUSTOM_TYPE;
    let content_is_text = match message.get("content") {
        Some(Value::String(_)) => true,
        Some(Value::Array(blocks)) => {
            blocks.len() == 1
                && matches!(
                    blocks[0].get("type").and_then(Value::as_str),
                    Some("text") | None
                )
        }
        _ => false,
    };
    let command_details_valid = details.get("command").is_some_and(|command| {
        command.get("name").is_some()
            && command.get("args").is_some()
            && command.get("text").is_some()
    });
    if !content_is_text || (is_command_row && !command_details_valid) {
        return vec![ChatEntry::User {
            text: "[Malformed session command message]".to_string(),
        }];
    }
    if is_command_row {
        vec![ChatEntry::SlashCommand {
            text: content.to_string(),
        }]
    } else {
        // The outcome row is system output, never user text (operator ruling
        // 2026-09-25): it renders in the status-row class, the severity driving the tone.
        let kind = match details.get("severity").and_then(Value::as_str) {
            Some("error") => StatusKind::Error,
            Some("warning") => StatusKind::Warning,
            _ => StatusKind::Info,
        };
        vec![ChatEntry::Status {
            text: content.to_string(),
            kind,
        }]
    }
}

/// TS `isCompactionOutcomeMessage` envelope: content string + a known
/// reason/outcome pair; anything else is the malformed notice.
fn compaction_outcome_entry(message: &Value, details: &Value) -> ChatEntry {
    let valid = message.get("content").is_some_and(Value::is_string)
        && matches!(
            details.get("reason").and_then(Value::as_str),
            Some("threshold" | "overflow" | "requested" | "empty_reply")
        )
        && matches!(
            details.get("outcome").and_then(Value::as_str),
            Some("skipped" | "cancelled" | "failed")
        );
    if !valid {
        return ChatEntry::Status {
            text: "[Malformed compaction outcome message]".to_string(),
            kind: StatusKind::Error,
        };
    }
    let outcome = details
        .get("outcome")
        .and_then(Value::as_str)
        .unwrap_or("failed");
    ChatEntry::Status {
        text: crate::snapshot::message_text(message),
        kind: if outcome == "skipped" {
            StatusKind::Warning
        } else {
            StatusKind::Error
        },
    }
}

/// Decode one message the cell's `rlm.inbox.read` returned. The transcript
/// renders no mail rows (operator ruling 2026-11-29), but an explicit read
/// still shows the row it replaced: the operator sees what the model saw.
pub(crate) fn inbox_read_entries(message: &Value) -> Vec<ChatEntry> {
    if message.get("customType").and_then(Value::as_str) != Some(AGENT_MESSAGE_CUSTOM_TYPE) {
        return custom_message_entries(message);
    }
    let details = message.get("details").unwrap_or(&Value::Null);
    agent_message_entry(details).map_or_else(
        || vec![generic_panel_entry(AGENT_MESSAGE_CUSTOM_TYPE, message)],
        |entry| vec![entry],
    )
}

/// String `details.id` + string `details.message` (no emptiness check);
/// anything else is not an agent-message row (the read path falls through
/// to the generic box).
fn agent_message_entry(details: &Value) -> Option<ChatEntry> {
    details.get("id").and_then(Value::as_str)?;
    let message = details.get("message").and_then(Value::as_str)?;
    let from = details.get("from").unwrap_or(&Value::Null);
    let counterpart = ["sessionName", "activeSessionId", "clientId", "sessionId"]
        .iter()
        .find_map(|key| {
            from.get(*key)
                .and_then(Value::as_str)
                .map(str::to_string)
                .filter(|name| !name.trim().is_empty())
        })
        .unwrap_or_else(|| "unknown".to_string());
    Some(ChatEntry::AgentMessage(Box::new(AgentMessageRow {
        direction: AgentMessageDirection::Received,
        counterpart,
        message: message.to_string(),
        expanded_only: false,
    })))
}

fn agent_message_row(message: &Value, details: &Value) -> AgentMessageRow {
    let content = custom_content_text(message);
    let body = details
        .get("message")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map_or_else(|| content.clone(), str::to_string);
    AgentMessageRow {
        direction: AgentMessageDirection::Received,
        counterpart: agent_message_counterpart(details, &content),
        message: body,
        expanded_only: true,
    }
}

fn agent_message_counterpart(details: &Value, content: &str) -> String {
    let from = details.get("from").unwrap_or(&Value::Null);
    ["sessionName", "activeSessionId", "clientId", "sessionId"]
        .iter()
        .find_map(|key| {
            from.get(*key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_string)
        })
        .or_else(|| {
            content
                .lines()
                .next()
                .and_then(|line| line.strip_prefix("[from "))
                .and_then(|rest| rest.split(']').next())
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_string)
        })
        .unwrap_or_else(|| "unknown".to_string())
}

fn inbox_notice_row(message: &Value, details: &Value) -> InboxNoticeRow {
    let sender = details
        .get("sender")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .unwrap_or(INBOX_NOTICE_SENDER)
        .to_string();
    let class = details
        .get("class")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or("notice")
        .to_string();
    InboxNoticeRow {
        sender,
        class,
        text: custom_content_text(message),
    }
}

fn rlm_child_status_row(message: &Value, details: &Value) -> AgentMessageRow {
    let content = custom_content_text(message);
    AgentMessageRow {
        direction: AgentMessageDirection::Received,
        counterpart: rlm_child_session_name(details, &content),
        message: content,
        expanded_only: false,
    }
}

/// The child's session name: the `sessionName` details key, falling back to
/// the `child:<name>]` token of the content header (the pre-details wire
/// rows), then the agent-message row's `unknown`.
fn rlm_child_session_name(details: &Value, content: &str) -> String {
    details
        .get("sessionName")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .or_else(|| {
            content
                .split_once("child:")
                .and_then(|(_, rest)| rest.split(']').next())
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_string)
        })
        .unwrap_or_else(|| "unknown".to_string())
}

/// TS `readShellCompletion` + `ShellCompletionComponent.render`: a valid
/// completion needs an object details block with a positive-integer `pid`,
/// a string `command`, and an integer `exitCode`; anything else renders the
/// default finished row (the expanded raw text follows the same validity).
fn shell_completion_row(message: &Value, details: &Value) -> ShellCompletionRow {
    let pid = details.get("pid").and_then(Value::as_i64);
    let command = details.get("command").and_then(Value::as_str);
    let exit_code = details.get("exitCode").and_then(Value::as_i64);
    let stopped = details.get("stopped").and_then(Value::as_bool) == Some(true);
    let valid = details.is_object()
        && pid.is_some_and(|pid| pid > 0)
        && command.is_some()
        && exit_code.is_some();
    if !valid {
        return ShellCompletionRow {
            label: "Background shell command finished".to_string(),
            outcome: ShellCompletionOutcome::Finished,
            content: match message.get("content") {
                Some(Value::String(_)) => custom_content_text(message),
                Some(value) => serde_json::to_string(value).unwrap_or_default(),
                None => String::new(),
            },
        };
    }
    let (label, outcome) = match exit_code {
        Some(0) | None => (
            "Background shell command finished".to_string(),
            ShellCompletionOutcome::Finished,
        ),
        Some(code) if stopped => (
            format!("Background shell command stopped \u{b7} exit {code}"),
            ShellCompletionOutcome::Stopped,
        ),
        Some(code) => (
            format!("Background shell command failed \u{b7} exit {code}"),
            ShellCompletionOutcome::Failed,
        ),
    };
    ShellCompletionRow {
        label,
        outcome,
        content: custom_content_text(message),
    }
}

/// One auto-backgrounded cell's completion: the summary names the outcome
/// and duration from the details; expanded, the notice text (header plus
/// output tail) and one metadata row per image block.
fn cell_completion_row(message: &Value, details: &Value) -> ShellCompletionRow {
    let status = details
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("ok");
    let mut label = match status {
        "ok" => "Background cell finished",
        "aborted" => "Background cell aborted",
        _ => "Background cell failed",
    }
    .to_string();
    if let Some(duration_ms) = details.get("durationMs").and_then(Value::as_f64) {
        label.push_str(" \u{b7} ");
        label.push_str(&crate::tool_card::ipython_details::format_duration(
            duration_ms,
        ));
    }
    let content = match message.get("content") {
        Some(Value::Array(blocks)) => blocks
            .iter()
            .map(|block| {
                if block.get("type").and_then(Value::as_str) == Some("image") {
                    crate::tool_card::image_block_row_text(block)
                } else {
                    block
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string()
                }
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => custom_content_text(message),
    };
    ShellCompletionRow {
        label,
        outcome: if status == "ok" {
            ShellCompletionOutcome::Finished
        } else {
            ShellCompletionOutcome::Failed
        },
        content,
    }
}

/// One factory run milestone: the summary names the milestone kind and the
/// run (`Factory run finished · run-1`); only `finished` reads as success.
fn factory_progress_row(message: &Value, details: &Value) -> ShellCompletionRow {
    let kind = details
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("progress");
    let mut label = format!("Factory run {}", kind.replace('_', " "));
    if let Some(run_id) = details.get("runId").and_then(Value::as_str) {
        label.push_str(" \u{b7} ");
        label.push_str(run_id);
    }
    ShellCompletionRow {
        label,
        outcome: if kind == "finished" {
            ShellCompletionOutcome::Finished
        } else {
            ShellCompletionOutcome::Failed
        },
        content: custom_content_text(message),
    }
}

/// TS `readCustomText`: content string or blocks joined with newlines
/// (text blocks keep their text, every non-text block renders `[image]`).
pub(crate) fn custom_content_text(message: &Value) -> String {
    match message.get("content") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .map(|block| {
                if block.get("type").and_then(Value::as_str) == Some("text") {
                    block
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string()
                } else {
                    "[image]".to_string()
                }
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Line, Span};
    use serde_json::json;

    fn decoded(message: &serde_json::Value) -> Vec<ChatEntry> {
        custom_message_entries(message)
    }

    #[test]
    fn non_display_rows_render_nothing() {
        // TS skips display=false rows everywhere (harness digests,
        // refinement notices, worker recovery are bookkeeping).
        for custom_type in [
            "harness_digest",
            "refinement_notice",
            "prime-agent.worker_recovery",
            AGENT_MESSAGE_CUSTOM_TYPE,
        ] {
            let entries = decoded(&json!({
                "role": "custom",
                "customType": custom_type,
                "content": "kept out of the transcript",
                "display": false,
                "details": { "id": "agentmsg_1", "message": "body" },
            }));
            assert!(entries.is_empty(), "{custom_type} rendered {entries:?}");
        }
    }

    #[test]
    fn bookkeeping_types_render_the_generic_box_when_displayed() {
        // A stray display=true bookkeeping row falls through to the
        // generic box (in practice these persist with display=false).
        for custom_type in [
            "harness_digest",
            "refinement_notice",
            "prime-agent.worker_recovery",
            "ipython_state",
            "thread_goal_state",
        ] {
            let entries = decoded(&json!({
                "role": "custom",
                "customType": custom_type,
                "content": "digest",
                "display": true,
            }));
            assert!(
                matches!(
                    entries.as_slice(),
                    [ChatEntry::CustomPanel(row)]
                        if row.custom_type == custom_type
                            && row.content == "digest"
                ),
                "{custom_type} rendered {entries:?}"
            );
        }
    }

    #[test]
    fn injected_prompt_kinds_decode() {
        let heartbeat = decoded(&json!({
            "role": "custom",
            "customType": HEARTBEAT_PROMPT_CUSTOM_TYPE,
            "content": "[heartbeat: every 10m run#0]\n\nnudge",
            "display": true,
            "details": { "jobId": "j1", "schedule": "every 10m", "runCount": 0 },
        }));
        assert!(matches!(
            heartbeat.as_slice(),
            [ChatEntry::InjectedPrompt(boxed)]
                if matches!(boxed.kind, InjectedPromptKind::Heartbeat { ref schedule }
                    if schedule.as_deref() == Some("every 10m"))
        ));
        let goal = decoded(&json!({
            "role": "custom",
            "customType": GOAL_CONTEXT_CUSTOM_TYPE,
            "content": "[goal: continuation]",
            "display": true,
            "details": { "kind": "continuation", "objective": "ship it" },
        }));
        assert!(matches!(
            goal.as_slice(),
            [ChatEntry::InjectedPrompt(boxed)]
                if matches!(&boxed.kind,
                    InjectedPromptKind::Goal { kind, objective }
                        if kind.as_deref() == Some("continuation")
                            && objective.as_deref() == Some("ship it"))
        ));
        let restored = decoded(&json!({
            "role": "custom",
            "customType": IPYTHON_STATE_RESTORED_CUSTOM_TYPE,
            "content": "[python-state-restored]",
            "display": true,
            "details": { "restored": false },
        }));
        assert!(matches!(
            restored.as_slice(),
            [ChatEntry::InjectedPrompt(boxed)]
                if matches!(boxed.kind, InjectedPromptKind::KernelRestored { restored: false })
        ));
        // The kernel-state row carries no expandable body.
        let restored = decoded(&json!({
            "role": "custom",
            "customType": IPYTHON_STATE_RESTORED_CUSTOM_TYPE,
            "content": "[python-state-restored]",
            "display": true,
            "details": { "restored": true },
        }));
        assert!(matches!(
            restored.as_slice(),
            [ChatEntry::InjectedPrompt(boxed)] if boxed.body.is_none()
        ));
    }

    /// The RLM child status notices decode to the subagent-mail class
    /// (the operator's 2026-10-01 directive: "the factory child status
    /// notices should be like subagent messages not user messages"): the
    /// row carries the child as its counterpart and the notice text as
    /// the body, and it never renders as a turn-prompt (injected) or
    /// user row — the class assertion is the mutation pin (routing the
    /// types back through the injected-prompt arm fails it).
    #[test]
    fn rlm_child_notice_rows_decode_to_the_agent_message_class() {
        let notices = [
            (
                RLM_CHILD_FAILURE_CUSTOM_TYPE,
                "[child-failed child:lane]\n\nboom",
                json!({ "childId": "sub-1", "sessionName": "lane", "error": "boom" }),
            ),
            (
                RLM_CHILD_TERMINAL_NOTICE_CUSTOM_TYPE,
                "[child-exited: no-reply child:lane]\n\nLast assistant text: done",
                json!({ "childId": "sub-2", "sessionName": "lane", "kind": "completed_without_reply" }),
            ),
            (
                RLM_CHILD_TERMINAL_NOTICE_CUSTOM_TYPE,
                "[child-exited: cancelled child:cancel-worker]\n\nDeleted by parent",
                json!({ "childId": "sub-3", "sessionName": "cancel-worker", "kind": "cancelled", "reason": "Deleted by parent" }),
            ),
        ];
        for (custom_type, content, details) in notices {
            let entries = decoded(&json!({
                "role": "custom",
                "customType": custom_type,
                "content": content,
                "display": true,
                "details": details,
            }));
            let row = match entries.as_slice() {
                [ChatEntry::AgentMessage(row)] => row,
                other => panic!("{custom_type} must decode to the agent-message class: {other:?}"),
            };
            assert_eq!(row.direction, AgentMessageDirection::Received);
            assert_eq!(row.counterpart, details["sessionName"]);
            // The content rides intact as the body (outcome wording and
            // the child's last text included).
            assert_eq!(row.message, content);
            assert!(
                !matches!(
                    entries.as_slice(),
                    [ChatEntry::InjectedPrompt(_) | ChatEntry::User { .. }]
                ),
                "{custom_type} must not render as a turn-prompt/user row"
            );
        }
        // The pre-details wire rows keep their identity: the name comes
        // from the `child:<name>]` content token.
        let entries = decoded(&json!({
            "role": "custom",
            "customType": RLM_CHILD_FAILURE_CUSTOM_TYPE,
            "content": "[child-failed child:legacy-worker]\n\nspawn failed",
            "display": true,
            "details": serde_json::Value::Null,
        }));
        assert!(matches!(
            entries.as_slice(),
            [ChatEntry::AgentMessage(row)]
                if row.counterpart == "legacy-worker"
                    && row.message == "[child-failed child:legacy-worker]\n\nspawn failed"
        ));
    }

    /// The unavailable-skills row decodes the failed names and keeps the
    /// full report as its expandable body.
    #[test]
    fn python_skills_unavailable_row_decodes() {
        let unavailable = decoded(&json!({
            "role": "custom",
            "customType": PYTHON_SKILLS_UNAVAILABLE_CUSTOM_TYPE,
            "content": "[python-skills-unavailable]\n\n- websearch: No module named 'websearch'",
            "display": true,
            "details": { "skills": ["websearch", "edit"] },
        }));
        assert!(matches!(
            unavailable.as_slice(),
            [ChatEntry::InjectedPrompt(boxed)]
                if matches!(&boxed.kind,
                    InjectedPromptKind::PythonSkillsUnavailable { skills }
                        if skills == &vec!["websearch".to_string(), "edit".to_string()])
                    && boxed.body.as_deref() == Some("[python-skills-unavailable]\n\n- websearch: No module named 'websearch'")
        ));
    }

    #[test]
    fn shell_completion_decodes_details() {
        let completion = |details: serde_json::Value| {
            decoded(&json!({
                "role": "custom",
                "customType": ASYNC_BASH_COMPLETION_CUSTOM_TYPE,
                "content": "[bash-done pid:4371 exit:0]\n\nCommand: \"ls\"",
                "display": true,
                "details": details,
            }))
        };
        assert!(matches!(
            completion(json!({ "pid": 4371, "command": "ls", "exitCode": 0 })).as_slice(),
            [ChatEntry::ShellCompletion(row)]
                if row.label == "Background shell command finished"
                    && row.outcome == ShellCompletionOutcome::Finished
        ));
        assert!(matches!(
            completion(json!({ "pid": 4371, "command": "ls", "exitCode": 2 })).as_slice(),
            [ChatEntry::ShellCompletion(row)]
                if row.label == "Background shell command failed \u{b7} exit 2"
                    && row.outcome == ShellCompletionOutcome::Failed
        ));
        // Explicit .kill() provenance distinguishes a stopped shell from a
        // natural nonzero exit (including Windows raw exit code 1 and POSIX
        // signal codes) while keeping the raw exit code visible.
        assert!(matches!(
            completion(json!({ "pid": 4371, "command": "sleep 30", "exitCode": 1, "stopped": true })).as_slice(),
            [ChatEntry::ShellCompletion(row)]
                if row.label == "Background shell command stopped \u{b7} exit 1"
                    && row.outcome == ShellCompletionOutcome::Stopped
        ));
        assert!(matches!(
            completion(json!({ "pid": 4371, "command": "sleep 30", "exitCode": -15, "stopped": true })).as_slice(),
            [ChatEntry::ShellCompletion(row)]
                if row.label == "Background shell command stopped \u{b7} exit -15"
                    && row.outcome == ShellCompletionOutcome::Stopped
        ));
        // External kill or natural exit 1 without explicit stop provenance still renders as failure.
        assert!(matches!(
            completion(json!({ "pid": 4371, "command": "sleep 30", "exitCode": 1 })).as_slice(),
            [ChatEntry::ShellCompletion(row)]
                if row.label == "Background shell command failed \u{b7} exit 1"
                    && row.outcome == ShellCompletionOutcome::Failed
        ));
        assert!(matches!(
            completion(json!({ "pid": 4371, "command": "sleep 30", "exitCode": -15, "stopped": false })).as_slice(),
            [ChatEntry::ShellCompletion(row)]
                if row.label == "Background shell command failed \u{b7} exit -15"
                    && row.outcome == ShellCompletionOutcome::Failed
        ));
        // Exit 0 remains unchanged even if stopped is present in details.
        assert!(matches!(
            completion(json!({ "pid": 4371, "command": "sleep 30", "exitCode": 0, "stopped": true })).as_slice(),
            [ChatEntry::ShellCompletion(row)]
                if row.label == "Background shell command finished"
                    && row.outcome == ShellCompletionOutcome::Finished
        ));
        // An invalid details block keeps the default finished row and the JSON
        // content fallback.
        let entries = decoded(&json!({
            "role": "custom",
            "customType": ASYNC_BASH_COMPLETION_CUSTOM_TYPE,
            "content": [{ "type": "text", "text": "[bash-done]" }],
            "display": true,
            "details": { "pid": -1, "exitCode": 3 },
        }));
        assert!(matches!(
            entries.as_slice(),
            [ChatEntry::ShellCompletion(row)]
                if row.label == "Background shell command finished"
                    && row.outcome == ShellCompletionOutcome::Finished
                    && row.content.starts_with("[{")
        ));
    }

    #[test]
    fn cell_completion_decodes_into_the_shell_completion_row() {
        // The full-row lane's rich completion: the summary carries the
        // outcome and duration, the body the notice text and one metadata
        // row per image.
        let entries = decoded(&json!({
            "role": "custom",
            "customType": ASYNC_BACKGROUND_CELL_COMPLETION_CUSTOM_TYPE,
            "content": [
                { "type": "text", "text": "[cell-done id:c1 status:ok duration:339.9s]\n\nplotted" },
                { "type": "image", "data": "iVBORwAAAAAAAAAAAAAAAAAAAEAAAAAg", "mimeType": "image/png" },
            ],
            "display": true,
            "details": { "cellId": "c1", "status": "ok", "durationMs": 339_900, "reason": "wait-budget:60000" },
        }));
        let [ChatEntry::ShellCompletion(row)] = entries.as_slice() else {
            panic!("{entries:?}");
        };
        assert_eq!(row.label, "Background cell finished \u{b7} 339.9s");
        assert_eq!(row.outcome, ShellCompletionOutcome::Finished);
        assert_eq!(
            row.content,
            "[cell-done id:c1 status:ok duration:339.9s]\n\nplotted\n[image/png \u{b7} 64\u{d7}32]"
        );
        let entries = decoded(&json!({
            "role": "custom",
            "customType": ASYNC_BACKGROUND_CELL_COMPLETION_CUSTOM_TYPE,
            "content": "[cell-done id:c2 status:error duration:1.2s]\n\nValueError: boom",
            "display": true,
            "details": { "cellId": "c2", "status": "error", "durationMs": 1_200, "reason": "interrupted" },
        }));
        assert!(matches!(
            entries.as_slice(),
            [ChatEntry::ShellCompletion(row)]
                if row.label == "Background cell failed \u{b7} 1.2s"
                    && row.outcome == ShellCompletionOutcome::Failed
                    && row.content.ends_with("ValueError: boom")
        ));
    }

    #[test]
    fn factory_progress_decodes_into_the_shell_completion_row() {
        let progress = |kind: &str| {
            decoded(&json!({
                "role": "custom",
                "customType": FACTORY_PROGRESS_NOTICE_CUSTOM_TYPE,
                "content": format!("[factory-progress run:run-1] {kind}: all nodes settled"),
                "display": true,
                "details": { "runId": "run-1", "kind": kind, "detail": "all nodes settled" },
            }))
        };
        assert!(matches!(
            progress("finished").as_slice(),
            [ChatEntry::ShellCompletion(row)]
                if row.label == "Factory run finished \u{b7} run-1"
                    && row.outcome == ShellCompletionOutcome::Finished
        ));
        assert!(matches!(
            progress("budget_exceeded").as_slice(),
            [ChatEntry::ShellCompletion(row)]
                if row.label == "Factory run budget exceeded \u{b7} run-1"
                    && row.outcome == ShellCompletionOutcome::Failed
                    && row.content == "[factory-progress run:run-1] budget_exceeded: all nodes settled"
        ));
    }

    #[test]
    fn agent_messages_and_inbox_notices_decode_for_expanded_mode() {
        use crate::chat::Detail;

        let theme = crate::theme::Theme::builtin("prime", crate::theme::ColorMode::TrueColor);
        let received = decoded(&json!({
            "role": "custom",
            "customType": AGENT_MESSAGE_CUSTOM_TYPE,
            "content": "[from probe] full prompt",
            "display": true,
            "details": { "id": "agentmsg_1", "message": "ready", "from": { "sessionName": "probe" } },
        }));
        let [ChatEntry::AgentMessage(agent_row)] = received.as_slice() else {
            panic!("expected agent message row: {received:?}");
        };
        assert_eq!(agent_row.direction, AgentMessageDirection::Received);
        assert_eq!(agent_row.counterpart, "probe");
        assert_eq!(agent_row.message, "ready");
        assert!(agent_row.expanded_only);
        assert!(
            render::render_agent_message(agent_row, Detail::Overview, &theme, 60, true).is_empty()
        );
        assert_eq!(
            geometry::agent_message_row_count(agent_row, Detail::Overview, &theme, 60, true),
            0
        );
        let expanded_agent = render::render_agent_message(agent_row, Detail::All, &theme, 60, true);
        assert_eq!(
            expanded_agent.len(),
            geometry::agent_message_row_count(agent_row, Detail::All, &theme, 60, true)
        );
        let expanded_agent_text = plain_rows(&expanded_agent).join("\n");
        assert!(expanded_agent_text.contains("Agent message"));
        assert!(expanded_agent_text.contains("probe"));
        assert!(expanded_agent_text.contains("ready"));

        let fallback = decoded(&json!({
            "role": "custom",
            "customType": AGENT_MESSAGE_CUSTOM_TYPE,
            "content": "[from fallback-bot] raw prompt",
            "display": true,
            "details": { "id": 1, "message": null },
        }));
        let [ChatEntry::AgentMessage(fallback_row)] = fallback.as_slice() else {
            panic!("expected fallback agent row: {fallback:?}");
        };
        assert_eq!(fallback_row.counterpart, "fallback-bot");
        assert_eq!(fallback_row.message, "[from fallback-bot] raw prompt");
        assert!(fallback_row.expanded_only);

        let relation_only = decoded(&json!({
            "role": "custom",
            "customType": AGENT_MESSAGE_CUSTOM_TYPE,
            "content": "plain body without header",
            "display": true,
            "details": { "id": "agentmsg_2", "message": "hello", "fromRelationship": "parent" },
        }));
        let [ChatEntry::AgentMessage(relation_row)] = relation_only.as_slice() else {
            panic!("expected agent row: {relation_only:?}");
        };
        assert_eq!(relation_row.counterpart, "unknown");

        for (details, expected_sender, expected_class) in [
            (
                json!({ "sender": "Agent inbox", "class": "arrival", "count": 1 }),
                "Agent inbox",
                "arrival",
            ),
            (json!({ "class": "reminder" }), "Agent inbox", "reminder"),
            (
                json!({ "sender": "Agent inbox", "class": 2 }),
                "Agent inbox",
                "notice",
            ),
        ] {
            let entries = decoded(&json!({
                "role": "custom",
                "customType": INBOX_NOTICE_CUSTOM_TYPE,
                "content": "[inbox 19:14 UTC] 1 new message (bash-done)",
                "display": true,
                "details": details,
            }));
            let [ChatEntry::InboxNotice(notice)] = entries.as_slice() else {
                panic!("expected inbox notice row: {entries:?}");
            };
            assert_eq!(notice.sender, expected_sender);
            assert_eq!(notice.class, expected_class);
            assert_eq!(notice.text, "[inbox 19:14 UTC] 1 new message (bash-done)");
            assert!(
                render::render_inbox_notice(notice, Detail::Overview, &theme, 60, true).is_empty()
            );
            assert_eq!(
                geometry::inbox_notice_row_count(notice, Detail::Overview, &theme, 60, true),
                0
            );
            let expanded = render::render_inbox_notice(notice, Detail::All, &theme, 60, true);
            assert_eq!(
                expanded.len(),
                geometry::inbox_notice_row_count(notice, Detail::All, &theme, 60, true)
            );
            let expanded_text = plain_rows(&expanded).join("\n");
            assert!(expanded_text.contains(expected_sender));
            assert!(expanded_text.contains(expected_class));
            assert!(expanded_text.contains("[inbox 19:14 UTC] 1 new message (bash-done)"));
        }
    }

    #[test]
    fn compaction_outcome_maps_to_status_rows() {
        let skipped = decoded(&json!({
            "role": "custom",
            "customType": COMPACTION_OUTCOME_CUSTOM_TYPE,
            "content": "Compaction skipped: below threshold",
            "display": true,
            "details": { "reason": "threshold", "outcome": "skipped" },
        }));
        assert_eq!(
            skipped,
            vec![ChatEntry::Status {
                text: "Compaction skipped: below threshold".to_string(),
                kind: StatusKind::Warning,
            }]
        );
        let failed = decoded(&json!({
            "role": "custom",
            "customType": COMPACTION_OUTCOME_CUSTOM_TYPE,
            "content": "Compaction failed",
            "display": true,
            "details": { "reason": "requested", "outcome": "failed" },
        }));
        assert_eq!(
            failed,
            vec![ChatEntry::Status {
                text: "Compaction failed".to_string(),
                kind: StatusKind::Error,
            }]
        );
        // The empty-reply recovery arm's outcome rows render like any
        // other unsuccessful compaction instead of the malformed notice.
        let empty_reply = decoded(&json!({
            "role": "custom",
            "customType": COMPACTION_OUTCOME_CUSTOM_TYPE,
            "content": "Auto-compaction skipped: Session is too short to compact",
            "display": true,
            "details": { "reason": "empty_reply", "outcome": "skipped" },
        }));
        assert_eq!(
            empty_reply,
            vec![ChatEntry::Status {
                text: "Auto-compaction skipped: Session is too short to compact".to_string(),
                kind: StatusKind::Warning,
            }]
        );
        let malformed = decoded(&json!({
            "role": "custom",
            "customType": COMPACTION_OUTCOME_CUSTOM_TYPE,
            "content": "Compaction?",
            "display": true,
            "details": { "reason": "wat" },
        }));
        assert_eq!(
            malformed,
            vec![ChatEntry::Status {
                text: "[Malformed compaction outcome message]".to_string(),
                kind: StatusKind::Error,
            }]
        );
    }

    #[test]
    fn unknown_displayed_types_render_the_generic_box() {
        let entries = decoded(&json!({
            "role": "custom",
            "customType": "autonomous_status",
            "content": "[autonomous-status: on]",
            "display": true,
            "details": { "enabled": true },
        }));
        assert!(matches!(
            entries.as_slice(),
            [ChatEntry::CustomPanel(row)]
                if row.custom_type == "autonomous_status"
                    && row.content == "[autonomous-status: on]"
        ));
    }

    /// Flattened rows with the trailing padding trimmed (whole-vector
    /// equality against the painted transcript text).
    fn plain_rows(rows: &[Line]) -> Vec<String> {
        rows.iter()
            .map(|row| {
                row.iter()
                    .map(|span| span.content.as_str())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect()
    }

    /// One gutter for every expandable chat body: the dim gutter row sits right
    /// below the header, the rest on the four-column indent, and the collapsed rows stay bare.
    #[test]
    fn expandable_bodies_hang_on_one_gutter() {
        use crate::chat::Detail;
        use crate::compaction_row::render_compaction_summary;
        let theme = crate::theme::Theme::builtin("prime", crate::theme::ColorMode::TrueColor);
        let gutter = Span::styled(
            crate::branch::BRANCH_GUTTER.to_string(),
            theme.fg_style(ThemeColor::Dim),
        );
        // 57 columns wrap at the branch content width 56: one full row
        // plus one.
        let body = "w".repeat(57);
        let head = format!(" {}{}", crate::branch::BRANCH_GUTTER, "w".repeat(56));
        let tail = format!("{}w", crate::branch::BRANCH_INDENT);
        let skill = SkillInvocationRow {
            name: "review".to_string(),
            content: body.clone(),
        };
        let goal = InjectedPromptRow {
            kind: InjectedPromptKind::Goal {
                kind: Some("continuation".to_string()),
                objective: Some("Ship.".to_string()),
            },
            body: Some(body.clone()),
        };
        let shell = ShellCompletionRow {
            label: "Background shell command finished".to_string(),
            outcome: ShellCompletionOutcome::Finished,
            content: body.clone(),
        };
        let panel = CustomPanelRow {
            custom_type: "notice".to_string(),
            content: body.clone(),
        };
        let compacted = format!(" {body}");
        // (collapsed rows + their expected text, expanded rows, expanded
        // header text)
        let cases = vec![
            (
                Some((
                    skill_invocation::render_skill_invocation(
                        &skill,
                        Detail::Overview,
                        &theme,
                        60,
                        false,
                    ),
                    vec![" [skill] review"],
                )),
                skill_invocation::render_skill_invocation(&skill, Detail::All, &theme, 60, false),
                vec![" [skill] review"],
            ),
            (
                Some((
                    injected_prompt::render_injected_prompt(
                        &goal,
                        Detail::Overview,
                        &theme,
                        60,
                        true,
                    ),
                    vec!["", " Goal continuation \u{b7} Ship."],
                )),
                injected_prompt::render_injected_prompt(&goal, Detail::All, &theme, 60, true),
                vec!["", " Goal continuation \u{b7} Ship."],
            ),
            (
                Some((
                    render::render_shell_completion(&shell, Detail::Overview, &theme, 60, false),
                    vec![" \u{2713} Background shell command finished"],
                )),
                render::render_shell_completion(&shell, Detail::All, &theme, 60, false),
                vec![" \u{2713} Background shell command finished"],
            ),
            (
                None,
                render::render_custom_panel(&panel, &theme, 60),
                vec!["", " [notice]"],
            ),
            (
                Some((
                    render_compaction_summary(&body, 480, None, false, &theme, 60),
                    vec![" \u{25c6} Context compacted", compacted.as_str()],
                )),
                render_compaction_summary(&body, 480, None, true, &theme, 60),
                vec![" \u{25c6} Context compacted \u{b7} Compacted from 480 tokens"],
            ),
        ];
        for (collapsed, expanded, header) in cases {
            if let Some((rows, text)) = collapsed {
                assert_eq!(plain_rows(&rows), text, "{rows:?}");
            }
            let mut text = header.clone();
            text.extend([head.as_str(), tail.as_str()]);
            assert_eq!(plain_rows(&expanded), text, "{expanded:?}");
            assert_eq!(expanded[header.len()][1], gutter, "{expanded:?}");
        }
    }
}
