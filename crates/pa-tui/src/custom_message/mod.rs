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
//! the daemon agent-inbox arrival and reminder notices) are hidden in
//! Collapsed mode and shown in Details and Expanded modes; they always reach
//! the model, the session log, and the session wake. The cell's own
//! `rlm.inbox.read` output renders the agent messages it returned at every
//! level.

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

/// The shared summary-line label.
pub(crate) const AGENT_MESSAGE_LABEL: &str = "Agent message";

/// One received agent-message summary row: `✉ Agent message · ↓ <counterpart>` plus
/// the guttered body when expanded. The `✉` mail envelope is a sanctioned
/// divergence (Kevin directive 2026-09-24) from the TS `◆` diamond; the
/// collapsed row carries no preview.
#[derive(Debug, Clone, PartialEq)]
pub struct AgentMessageRow {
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
        // Received mail and inbox notices are hidden in Collapsed mode and shown in Details
        // and Expanded modes; they always reach the model, the session log, and the wake.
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
/// hides mail rows in Collapsed mode, but an explicit read shows its row at
/// every level: the operator sees what the model saw.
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
    Some(ChatEntry::AgentMessage(Box::new(AgentMessageRow {
        counterpart: agent_message_counterpart(details, ""),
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

/// One RLM child status notice (`rlm_child_terminal_notice` /
/// `rlm_child_failure`) as the subagent-mail row: the child that exited is
/// the mail's counterpart, the notice text is the body (the full content,
/// header included, so the outcome wording rides intact).
fn rlm_child_status_row(message: &Value, details: &Value) -> AgentMessageRow {
    let content = custom_content_text(message);
    AgentMessageRow {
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
mod tests;
