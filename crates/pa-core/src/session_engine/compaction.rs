//! Context compaction: pure decision logic — token estimation, cut
//! points, summarization prompts. The LLM summarizer call and file-op
//! details land with the provider integration slice.

use pa_types::session::{AgentMessage, FileEntry};
use std::fmt::Write as _;

#[cfg(test)]
#[path = "compaction_threshold_tests.rs"]
mod threshold_tests;

pub const DEFAULT_RESERVE_TOKENS: u64 = 16_384;
pub const DEFAULT_KEEP_RECENT_TOKENS: u64 = 20_000;

/// The percentage of the context window past which a threshold compaction
/// always fires (guards estimate drift on large windows).
pub const COMPACT_THRESHOLD_RATIO: f64 = 0.95;
pub const DEFAULT_THRESHOLD_PERCENT: f64 = COMPACT_THRESHOLD_RATIO * 100.0;

/// The smallest headroom kept under the combined input+output ceiling (the
/// chars/4 estimate error); `reserve_tokens` raises it when larger.
pub const COMBINED_LIMIT_HEADROOM_FLOOR: u64 = 4_096;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CompactionSettings {
    pub enabled: bool,
    /// Requested percentage ceiling; output and reserve headroom can trigger earlier.
    pub threshold_percent: f64,
    /// Headroom under the combined input+output ceiling (a floor of
    /// [`COMBINED_LIMIT_HEADROOM_FLOOR`]): combined-limit providers reject
    /// `input + requested output > contextWindow`.
    pub reserve_tokens: u64,
    pub keep_recent_tokens: u64,
    /// Soft context cap (`compaction.maxContextTokens`): the threshold
    /// compaction fires once the context crosses the cap minus
    /// [`soft_limit_buffer`], regardless of the model's window.
    pub max_context_tokens: Option<u64>,
}

impl Default for CompactionSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            threshold_percent: DEFAULT_THRESHOLD_PERCENT,
            reserve_tokens: DEFAULT_RESERVE_TOKENS,
            keep_recent_tokens: DEFAULT_KEEP_RECENT_TOKENS,
            max_context_tokens: None,
        }
    }
}

/// Context tokens from usage: `totalTokens` when present, else the sum.
/// Output counts: the response becomes part of the next prompt.
#[must_use]
pub fn calculate_context_tokens(usage: &pa_types::ai::Usage) -> u64 {
    if usage.total_tokens > 0 {
        usage.total_tokens
    } else {
        usage.input + usage.output + usage.cache_read + usage.cache_write
    }
}

fn assistant_usage(message: &AgentMessage) -> Option<pa_types::ai::Usage> {
    let AgentMessage::Assistant(assistant) = message else {
        return None;
    };
    match assistant.stop_reason {
        pa_types::ai::StopReason::Aborted | pa_types::ai::StopReason::Error => None,
        _ => Some(assistant.usage),
    }
}

/// Last non-aborted assistant usage from session entries.
#[must_use]
pub fn get_last_assistant_usage(entries: &[FileEntry]) -> Option<pa_types::ai::Usage> {
    for entry in entries.iter().rev() {
        if let FileEntry::Message { message, .. } = entry {
            if let Some(usage) = assistant_usage(message) {
                return Some(usage);
            }
        }
    }
    None
}

/// Chars/4 heuristic token estimate (conservative; overestimates).
#[must_use]
pub fn estimate_tokens(message: &AgentMessage) -> u64 {
    let chars = |text: &str| text.chars().count() as u64;
    match message {
        AgentMessage::User(user) => match &user.content {
            pa_types::ai::UserContent::Text(text) => div4(chars(text)),
            pa_types::ai::UserContent::Blocks(blocks) => div4(
                blocks
                    .iter()
                    .filter_map(|block| match block {
                        pa_types::ai::UserContentBlock::Text(text) => Some(chars(&text.text)),
                        pa_types::ai::UserContentBlock::Video(_) => {
                            Some(pa_types::ai::VIDEO_ESTIMATED_TOKENS * 4)
                        }
                        _ => None,
                    })
                    .sum(),
            ),
        },
        AgentMessage::Assistant(assistant) => {
            let mut total = 0u64;
            for block in &assistant.content {
                match block {
                    pa_types::ai::AssistantContentBlock::Text(text) => total += chars(&text.text),
                    pa_types::ai::AssistantContentBlock::Thinking(thinking) => {
                        total += chars(&thinking.thinking);
                    }
                    pa_types::ai::AssistantContentBlock::ToolCall(call) => {
                        total += chars(&call.name)
                            + serde_json::to_string(&call.arguments)
                                .map_or(0, |json| json.chars().count() as u64);
                    }
                }
            }
            div4(total)
        }
        AgentMessage::Custom(custom) => match &custom.content {
            pa_types::ai::UserContent::Text(text) => div4(chars(text)),
            pa_types::ai::UserContent::Blocks(blocks) => div4(
                blocks
                    .iter()
                    .map(|block| match block {
                        pa_types::ai::UserContentBlock::Text(text) => chars(&text.text),
                        pa_types::ai::UserContentBlock::Image(_) => 4_800, // ~1200 tokens
                        pa_types::ai::UserContentBlock::Video(_) => {
                            pa_types::ai::VIDEO_ESTIMATED_TOKENS * 4
                        }
                        // Un-modeled blocks have no modeled size; TS sizes
                        // only typed blocks, so estimate zero.
                        pa_types::ai::UserContentBlock::Raw(_) => 0,
                    })
                    .sum(),
            ),
        },
        AgentMessage::ToolResult(result) => div4(
            result
                .content
                .iter()
                .map(|block| match block {
                    pa_types::ai::UserContentBlock::Text(text) => chars(&text.text),
                    pa_types::ai::UserContentBlock::Image(_) => 4_800,
                    pa_types::ai::UserContentBlock::Video(_) => {
                        pa_types::ai::VIDEO_ESTIMATED_TOKENS * 4
                    }
                    pa_types::ai::UserContentBlock::Raw(_) => 0,
                })
                .sum(),
        ),
        AgentMessage::BashExecution(bash) => div4(chars(&bash.command) + chars(&bash.output)),
        AgentMessage::BranchSummary(summary) => div4(chars(&summary.summary)),
        AgentMessage::CompactionSummary(summary) => div4(chars(&summary.summary)),
    }
    .saturating_add(0) // keep type u64
}

fn div4(chars: u64) -> u64 {
    chars.div_ceil(4)
}

/// The effective compaction threshold: a retention-floored percentage capped by model safety.
/// PERCENTAGE: `context_window * threshold_percent / 100` (estimate drift on
/// large windows). COMBINED-LIMIT: `context_window - max_output_tokens -
/// max(reserve_tokens, COMBINED_LIMIT_HEADROOM_FLOOR)`: the output budget
/// must still fit. TS checks only `contextWindow - reserveTokens`; reserving
/// the output budget is a deliberate Rust-side fix. A non-positive threshold
/// disables the trigger.
///
/// A configured soft cap (`max_context_tokens`) adds a third ceiling,
/// `cap - soft_limit_buffer(cap)`, so the context stays near the cap on
/// windows far larger than it.
#[must_use]
pub fn compaction_threshold(
    context_window: u64,
    max_output_tokens: u64,
    settings: &CompactionSettings,
) -> u64 {
    let percent = if pa_types::compaction::is_valid_threshold_percent(settings.threshold_percent) {
        settings.threshold_percent
    } else {
        DEFAULT_THRESHOLD_PERCENT
    };
    let requested = (context_window as f64 * (percent / 100.0)) as u64;
    // Retained history and both summary passes must fit below the trigger,
    // otherwise a low percentage re-summarizes the same retained context on
    // every tool turn. Two reserves cover both summary completion budgets.
    let retention_floor = settings
        .keep_recent_tokens
        .saturating_add(settings.reserve_tokens.saturating_mul(2))
        .saturating_add(1);
    let percentage = requested.max(retention_floor);
    let headroom = settings.reserve_tokens.max(COMBINED_LIMIT_HEADROOM_FLOOR);
    let combined = context_window
        .saturating_sub(max_output_tokens)
        .saturating_sub(headroom);
    let soft = settings
        .max_context_tokens
        .map_or(u64::MAX, |cap| cap - soft_limit_buffer(cap));
    percentage.min(combined).min(soft)
}

/// The headroom kept under a soft context cap: 10% of the cap, clamped to
/// 512 to 16,384 tokens and never more than half the cap.
#[must_use]
pub fn soft_limit_buffer(cap: u64) -> u64 {
    (cap / 10).clamp(512, 16_384).min(cap / 2)
}

#[must_use]
pub fn should_compact(
    context_tokens: u64,
    context_window: u64,
    max_output_tokens: u64,
    settings: &CompactionSettings,
) -> bool {
    if !settings.enabled {
        return false;
    }
    if context_window == 0 {
        return false;
    }
    let threshold = compaction_threshold(context_window, max_output_tokens, settings);
    threshold > 0 && context_tokens > threshold
}

/// The effective requested output budget of the session's next model call:
/// the per-request default output budget (an explicitly configured
/// `maxTokens` unchanged; a catalog value `min(model.maxTokens, 32000)`),
/// plus the thinking budget budget-folding providers (Anthropic/Bedrock
/// models without adaptive thinking) add on top of it for the session's
/// reasoning level, capped at the model's declared max output; 0 when the
/// model declares no max output. The combined input+output ceiling reserves
/// what the request will actually claim, or a budget-folded request can
/// overflow while the trigger still says "not due".
#[must_use]
pub fn request_output_budget(
    model: &pa_types::ai::Model,
    thinking: pa_types::ai::ModelThinkingLevel,
) -> u64 {
    pa_ai::effective_request_max_tokens(model, thinking)
}

/// The message-anchored context estimate: the last valid assistant usage
/// anchors it, and messages after it add chars/4 estimates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextTokensEstimate {
    pub tokens: u64,
    /// The live-message index the estimate anchored on; `None` when the
    /// context carries no valid assistant usage.
    pub last_usage_index: Option<usize>,
}

/// Estimate the context tokens: the last valid assistant usage plus
/// chars/4 estimates for the messages that trail it.
///
/// # Panics
///
/// The `expect` cannot fire: the index comes from an `rposition` over
/// messages with usage present.
pub fn estimate_context_tokens(messages: &[AgentMessage]) -> ContextTokensEstimate {
    match messages
        .iter()
        .rposition(|message| assistant_usage(message).is_some())
    {
        Some(index) => {
            let usage = assistant_usage(&messages[index]).expect("index from rposition");
            let trailing: u64 = messages[index + 1..].iter().map(estimate_tokens).sum();
            ContextTokensEstimate {
                tokens: calculate_context_tokens(&usage) + trailing,
                last_usage_index: Some(index),
            }
        }
        None => ContextTokensEstimate {
            tokens: messages.iter().map(estimate_tokens).sum(),
            last_usage_index: None,
        },
    }
}

/// A message's timestamp (millis since the epoch; every role carries one).
fn message_timestamp(message: &AgentMessage) -> u64 {
    match message {
        AgentMessage::User(user) => user.timestamp,
        AgentMessage::Assistant(assistant) => assistant.timestamp,
        AgentMessage::Custom(custom) => custom.timestamp,
        AgentMessage::ToolResult(result) => result.timestamp,
        AgentMessage::BashExecution(bash) => bash.timestamp,
        AgentMessage::BranchSummary(summary) => summary.timestamp,
        AgentMessage::CompactionSummary(summary) => summary.timestamp,
    }
}

/// Whether the live context crossed the effective threshold
/// ([`compaction_threshold`]) and an automatic compaction should run. Usage
/// from before the newest `CompactionSummary` never re-triggers.
#[must_use]
pub fn threshold_compaction_due(
    messages: &[AgentMessage],
    context_window: u64,
    max_output_tokens: u64,
    settings: &CompactionSettings,
) -> bool {
    if !settings.enabled || context_window == 0 {
        return false;
    }
    let compaction_timestamp = messages.iter().rev().find_map(|message| match message {
        AgentMessage::CompactionSummary(summary) => Some(summary.timestamp),
        _ => None,
    });
    let estimate = estimate_context_tokens(messages);
    let context_tokens = if let Some(index) = estimate.last_usage_index {
        // The usage anchor must postdate the latest compaction.
        if compaction_timestamp
            .is_some_and(|timestamp| message_timestamp(&messages[index]) <= timestamp)
        {
            return false;
        }
        estimate.tokens
    }
    // No valid usage: the last assistant's raw usage decides; error
    // turns never trigger.
    else {
        let Some(AgentMessage::Assistant(assistant)) = messages
            .iter()
            .rev()
            .find(|message| matches!(message, AgentMessage::Assistant(_)))
        else {
            return false;
        };
        if assistant.stop_reason == pa_types::ai::StopReason::Error {
            return false;
        }
        if compaction_timestamp.is_some_and(|timestamp| assistant.timestamp <= timestamp) {
            return false;
        }
        calculate_context_tokens(&assistant.usage)
    };
    should_compact(context_tokens, context_window, max_output_tokens, settings)
}

/// Valid cut point indices: user/assistant/custom/branch/compaction-summary
/// messages plus `branch_summary` and `custom_message` entries. Never tool results.
#[must_use]
pub fn find_valid_cut_points(
    entries: &[FileEntry],
    start_index: usize,
    end_index: usize,
) -> Vec<usize> {
    let mut cut_points = Vec::new();
    for (i, entry) in entries
        .iter()
        .enumerate()
        .take(end_index.min(entries.len()))
        .skip(start_index)
    {
        match entry {
            FileEntry::Message { message, .. } => match message {
                AgentMessage::User(_)
                | AgentMessage::Assistant(_)
                | AgentMessage::Custom(_)
                | AgentMessage::BashExecution(_)
                | AgentMessage::BranchSummary(_)
                | AgentMessage::CompactionSummary(_) => cut_points.push(i),
                AgentMessage::ToolResult(_) => {}
            },
            FileEntry::BranchSummary { .. } | FileEntry::CustomMessage { .. } => {
                cut_points.push(i);
            }
            _ => {}
        }
    }
    cut_points
}

/// The user/bashExecution message (or branch boundary) starting the turn
/// containing `entry_index`; None when no turn start exists before it.
fn find_turn_start_index(
    entries: &[FileEntry],
    entry_index: usize,
    start_index: usize,
) -> Option<usize> {
    for i in (start_index..=entry_index).rev() {
        let entry = &entries[i];
        match entry {
            FileEntry::BranchSummary { .. }
            | FileEntry::CustomMessage { .. }
            | FileEntry::Message {
                message: AgentMessage::User(_) | AgentMessage::BashExecution(_),
                ..
            } => return Some(i),
            _ => {}
        }
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CutPointResult {
    pub first_kept_entry_index: usize,
    /// Turn start when splitting mid-turn (None otherwise).
    pub turn_start_index: Option<usize>,
    pub is_split_turn: bool,
}

/// Find the cut point keeping approximately `keep_recent_tokens`.
///
/// # Panics
///
/// The `unwrap` on the last cut point cannot fire: the cut-point list was
/// checked non-empty above.
#[must_use]
pub fn find_cut_point(
    entries: &[FileEntry],
    start_index: usize,
    end_index: usize,
    keep_recent_tokens: u64,
) -> CutPointResult {
    let cut_points = find_valid_cut_points(entries, start_index, end_index);
    if cut_points.is_empty() {
        return CutPointResult {
            first_kept_entry_index: start_index,
            turn_start_index: None,
            is_split_turn: false,
        };
    }
    let mut accumulated = 0u64;
    let mut cut_index = cut_points[0];
    for (i, entry) in entries
        .iter()
        .enumerate()
        .take(end_index.min(entries.len()))
        .skip(start_index)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
    {
        let FileEntry::Message { message, .. } = entry else {
            continue;
        };
        accumulated = accumulated.saturating_add(estimate_tokens(message));
        if accumulated >= keep_recent_tokens {
            cut_index = *cut_points.last().unwrap();
            for &point in &cut_points {
                if point >= i {
                    cut_index = point;
                    break;
                }
            }
            break;
        }
    }
    // Walk back to a message or compaction boundary.
    while cut_index > start_index {
        match &entries[cut_index - 1] {
            FileEntry::Compaction { .. } | FileEntry::Message { .. } => break,
            _ => cut_index -= 1,
        }
    }
    let is_user_message = matches!(
        &entries[cut_index],
        FileEntry::Message {
            message: AgentMessage::User(_),
            ..
        }
    );
    let turn_start_index = if is_user_message {
        None
    } else {
        find_turn_start_index(entries, cut_index, start_index)
    };
    CutPointResult {
        first_kept_entry_index: cut_index,
        is_split_turn: !is_user_message && turn_start_index.is_some(),
        turn_start_index,
    }
}

const SUMMARIZATION_PROMPT: &str = "The messages above are a conversation to summarize. Create a structured context checkpoint summary that another LLM will use to continue the work.\n\nUse this EXACT format:\n\n## Goal\n[What is the user trying to accomplish? Can be multiple items if the session covers different tasks.]\n\n## Constraints & Preferences\n- [Any constraints, preferences, or requirements mentioned by user]\n- [Or \"(none)\" if none were mentioned]\n\n## Progress\n### Done\n- [x] [Completed tasks/changes]\n\n### In Progress\n- [ ] [Current work]\n\n### Blocked\n- [Issues preventing progress, if any]\n\n## Outstanding Work\n- [Running subagents: name / task / status (recovery pointer: rlm.list_subagents())]\n- [Background bash handles: command / status (recovery: the background shell completion notice; a lost handle cannot be re-awaited)]\n- [Active heartbeats and the goal: schedule / objective (recovery pointers: rlm_heartbeat.list() and goal.get())]\n- [Or \"(none)\" if nothing is in flight]\n\n## Key Decisions\n- **[Decision]**: [Brief rationale]\n\n## Next Steps\n1. [Ordered list of what should happen next]\n\n## Critical Context\n- [Any data, examples, or references needed to continue]\n- [Or \"(none)\" if not applicable]\n\nKeep each section concise. Preserve exact file paths, function names, and error messages.";

const KERNEL_PERSIST_SUMMARY_NOTE: &str = "Note: the Python kernel keeps running after this summary — every Python variable, import, and helper you defined stays available. The cells that defined them won't appear above, so record in the summary any names worth remembering so you reuse them instead of redefining them.";

/// A split turn keeps its suffix; this prompt summarizes the cut turn's
/// prefix for the retained recent work.
pub const TURN_PREFIX_SUMMARIZATION_PROMPT: &str = "This is the PREFIX of a turn that was too large to keep. The SUFFIX (recent work) is retained.\n\nSummarize the prefix to provide context for the retained suffix:\n\n## Original Request\n[What did the user ask for in this turn?]\n\n## Early Progress\n- [Key decisions and work done in the prefix]\n\n## Outstanding Work\n- [Running subagents, background bash handles, active heartbeats/goal started in the prefix and still in flight; or \"(none)\"]\n\n## Context for Suffix\n- [Information needed to understand the retained recent work]\n\nBe concise. Focus on what's needed to understand the kept suffix.";

const UPDATE_SUMMARIZATION_PROMPT: &str = "The messages above are NEW conversation messages to incorporate into the existing summary provided in <previous-summary> tags.\n\nUpdate the existing structured summary with new information. RULES:\n- PRESERVE all existing information from the previous summary\n- ADD new progress, decisions, and context from the new messages\n- UPDATE the Progress section: move items from \"In Progress\" to \"Done\" when completed\n- UPDATE \"Next Steps\" based on what was accomplished\n- PRESERVE exact file paths, function names, and error messages\n- PRESERVE the Outstanding Work section: update in-flight subagents, background bash handles, heartbeats, and the goal from the new messages\n- If something is no longer relevant, you may remove it\n\nUse this EXACT format:\n\n## Goal\n[Preserve existing goals, add new ones if the task expanded]\n\n## Constraints & Preferences\n- [Preserve existing, add new ones discovered]\n\n## Progress\n### Done\n- [x] [Include previously done items AND newly completed items]\n\n### In Progress\n- [ ] [Current work - update based on progress]\n\n### Blocked\n- [Current blockers - remove if resolved]\n\n## Outstanding Work\n- [Preserve in-flight subagents, background bash handles, heartbeats, and the goal; update statuses from the new messages]\n\n## Key Decisions\n- **[Decision]**: [Brief rationale] (preserve all previous, add new)\n\n## Next Steps\n1. [Update based on current state]\n\n## Critical Context\n- [Preserve important context, add new if needed]\n\nKeep each section concise. Preserve exact file paths, function names, and error messages.";

/// The retry instruction for a summary the output cap cut off: the retry
/// wire call appends it as one more text block on the summarization request.
pub(crate) const SHORTER_SUMMARY_INSTRUCTION: &str = "Your previous summary was cut off at the output limit. Write a shorter summary that fits: keep every required section and compress the detail.";

/// The line a twice-capped summary commits behind: the retry's text still
/// replaces the transcript, so it rides in front of this disclosure.
pub(crate) const SUMMARY_TRUNCATED_MARKER: &str =
    "[summary truncated: earlier detail may be missing]";

/// The instruction part of the summarization prompt (initial or update
/// template, user instructions, kernel persistence note).
#[must_use]
pub fn build_summarization_prompt(
    custom_instructions: Option<&str>,
    previous_summary: Option<&str>,
) -> String {
    let mut base = if previous_summary.is_some() {
        UPDATE_SUMMARIZATION_PROMPT
    } else {
        SUMMARIZATION_PROMPT
    }
    .to_string();
    if let Some(custom_instructions) = custom_instructions {
        let _ = write!(base,
            "\n\n<user-instructions>\nThe user provided these instructions for this summary. Follow them with high priority while keeping the section format above: emphasize what they ask to focus on, and preserve verbatim anything they ask to remember.\n{custom_instructions}\n</user-instructions>"
        );
    }
    format!("{base}\n\n{KERNEL_PERSIST_SUMMARY_NOTE}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use pa_types::session::EntryBase;

    fn message_entry(id: &str, parent: &str, message: AgentMessage) -> FileEntry {
        FileEntry::Message {
            message,
            base: EntryBase {
                id: Some(id.to_string()),
                parent_id: Some(parent.to_string()),
                timestamp: Some("2024-01-01T00:00:00.000Z".to_string()),
                rest: serde_json::Map::default(),
            },
        }
    }

    fn user_entry(id: &str, parent: &str, text: &str) -> FileEntry {
        message_entry(
            id,
            parent,
            AgentMessage::User(pa_types::ai::UserMessage {
                content: pa_types::ai::UserContent::Text(text.to_string()),
                timestamp: 0,
                rest: serde_json::Map::default(),
            }),
        )
    }

    fn assistant_entry(id: &str, parent: &str) -> FileEntry {
        message_entry(
            id,
            parent,
            AgentMessage::Assistant(pa_types::ai::AssistantMessage {
                content: vec![pa_types::ai::AssistantContentBlock::Text(
                    pa_types::ai::TextContent {
                        text: "ok".to_string(),
                        text_signature: None,
                        rest: serde_json::Map::default(),
                    },
                )],
                api: "openai-completions".to_string(),
                provider: "p".to_string(),
                model: "m".to_string(),
                response_model: None,
                response_id: None,
                diagnostics: None,
                usage: pa_types::ai::Usage {
                    input: 100,
                    output: 50,
                    cache_read: 0,
                    cache_write: 0,
                    total_tokens: 150,
                    cost: pa_types::ai::UsageCost::default(),
                },
                stop_reason: pa_types::ai::StopReason::Stop,
                stop_reason_raw: None,
                error_message: None,
                timestamp: 0,
                rest: serde_json::Map::default(),
            }),
        )
    }

    fn user_message(text: &str, timestamp: u64) -> AgentMessage {
        AgentMessage::User(pa_types::ai::UserMessage {
            content: pa_types::ai::UserContent::Text(text.to_string()),
            timestamp,
            rest: serde_json::Map::default(),
        })
    }

    fn assistant_message(usage_total: u64, timestamp: u64) -> AgentMessage {
        AgentMessage::Assistant(pa_types::ai::AssistantMessage {
            content: vec![pa_types::ai::AssistantContentBlock::Text(
                pa_types::ai::TextContent {
                    text: "ok".to_string(),
                    text_signature: None,
                    rest: serde_json::Map::default(),
                },
            )],
            api: "openai-completions".to_string(),
            provider: "p".to_string(),
            model: "m".to_string(),
            response_model: None,
            response_id: None,
            diagnostics: None,
            usage: pa_types::ai::Usage {
                input: usage_total,
                output: 0,
                cache_read: 0,
                cache_write: 0,
                total_tokens: usage_total,
                cost: pa_types::ai::UsageCost::default(),
            },
            stop_reason: pa_types::ai::StopReason::Stop,
            stop_reason_raw: None,
            error_message: None,
            timestamp,
            rest: serde_json::Map::default(),
        })
    }

    fn compaction_summary(timestamp: u64) -> AgentMessage {
        AgentMessage::CompactionSummary(pa_types::session::CompactionSummaryMessage {
            summary: "the story so far".to_string(),
            tokens_before: 100,
            retained_message_count: None,
            custom_instructions: None,
            harness_digest: None,
            harness_state_fingerprint: None,
            timestamp,
        })
    }

    #[test]
    fn a_video_triggers_compaction_before_the_measured_clip_can_overflow() {
        for role in ["user", "custom", "toolResult"] {
            let video: AgentMessage = serde_json::from_value(serde_json::json!({
                "role": role, "customType": "video", "display": false,
                "toolCallId": "c", "toolName": "python_repl", "isError": false,
                "content": [{"type": "video", "data": "AAAA", "mimeType": "video/mp4"}],
                "timestamp": 1,
            }))
            .expect("video message");
            let messages = vec![assistant_message(90_000, 0), video];
            // 4,800 tokens delayed compaction past this point; the conservative fixed budget
            // triggers before replaying the measured 12.3K clip plus the output/reserve budgets.
            assert!(
                threshold_compaction_due(&messages, 128_000, 8_192, &CompactionSettings::default()),
                "{role}"
            );
        }
    }

    #[test]
    fn estimate_context_tokens_anchors_on_the_last_valid_usage() {
        let messages = vec![
            user_message("turn one", 1),
            assistant_message(1_000, 2),
            user_message("12345678", 3), // 8 chars -> 2 trailing tokens
        ];
        let estimate = estimate_context_tokens(&messages);
        assert_eq!(estimate.last_usage_index, Some(1));
        assert_eq!(estimate.tokens, 1_002);
        let messages = vec![user_message("12345678", 1)];
        let estimate = estimate_context_tokens(&messages);
        assert_eq!(estimate.last_usage_index, None);
        assert_eq!(estimate.tokens, 2);
    }

    #[test]
    fn soft_context_cap_lowers_the_threshold() {
        let settings = CompactionSettings {
            max_context_tokens: Some(200_000),
            ..CompactionSettings::default()
        };
        // 200k cap minus the 16_384 buffer, far under the 1M window's ceilings.
        assert_eq!(compaction_threshold(1_000_000, 32_000, &settings), 183_616);
        // A cap above the window's own ceilings never raises them.
        assert_eq!(
            compaction_threshold(128_000, 0, &settings),
            compaction_threshold(128_000, 0, &CompactionSettings::default())
        );
        // Small caps keep at least 512 tokens of buffer, at most half the cap.
        assert_eq!(soft_limit_buffer(2_000), 512);
        assert_eq!(soft_limit_buffer(600), 300);
    }

    #[test]
    fn threshold_crosses_the_reserve_headroom() {
        // 126_010 tokens on a 128k window with a 127_500 reserve leaves
        // a 500-token combined ceiling — the crossing fires.
        let settings = CompactionSettings {
            threshold_percent: 95.0,
            enabled: true,
            reserve_tokens: 127_500,
            keep_recent_tokens: 10,
            max_context_tokens: None,
        };
        let messages = vec![
            user_message("f14 auto seed turn", 1),
            assistant_message(110, 2),
            user_message("f14 threshold crossing turn", 3),
            assistant_message(126_010, 4),
        ];
        assert!(threshold_compaction_due(&messages, 128_000, 0, &settings));
        let messages = vec![
            user_message("f14 auto seed turn", 1),
            assistant_message(110, 2),
        ];
        assert!(!threshold_compaction_due(&messages, 128_000, 0, &settings));
        let disabled = CompactionSettings {
            threshold_percent: 95.0,
            enabled: false,
            reserve_tokens: 127_500,
            keep_recent_tokens: 10,
            max_context_tokens: None,
        };
        assert!(!threshold_compaction_due(&messages, 128_000, 0, &disabled));
        assert!(!threshold_compaction_due(&messages, 0, 0, &settings));
    }

    #[test]
    fn threshold_fires_before_a_combined_limit_overflow() {
        // The live 400 shape: 1_017_457 input tokens under the old trigger
        // (window - reserve = 1_032_192) but over the combined ceiling once the
        // 32_000 requested output no longer fits — the new trigger fires first.
        let settings = CompactionSettings::default();
        let messages = vec![
            user_message("live session turn", 1),
            assistant_message(1_017_457, 2),
        ];
        assert!(threshold_compaction_due(
            &messages, 1_048_576, 32_000, &settings
        ));
        let messages = vec![
            user_message("live session turn", 1),
            assistant_message(990_000, 2),
        ];
        assert!(!threshold_compaction_due(
            &messages, 1_048_576, 32_000, &settings
        ));
        // A 64k output budget pushes the combined ceiling below the percentage
        // one (1_048_576 - 65_536 - 16_384 = 966_656): 970_000 fires on the
        // combined ceiling alone — under the old reserve line AND 95% of the window.
        let messages = vec![
            user_message("live session turn", 1),
            assistant_message(970_000, 2),
        ];
        assert!(threshold_compaction_due(
            &messages, 1_048_576, 65_536, &settings
        ));
        assert!(!threshold_compaction_due(
            &messages, 1_048_576, 0, &settings
        ));
    }

    #[test]
    fn threshold_percentage_ceiling_guards_large_windows() {
        // Past 95% of a large window the percentage ceiling fires before
        // the combined ceiling (1_048_576 * 0.95 = 996_147).
        let settings = CompactionSettings::default();
        assert!(should_compact(996_148, 1_048_576, 32_000, &settings));
        assert!(!should_compact(996_000, 1_048_576, 32_000, &settings));
    }

    #[test]
    fn threshold_combined_ceiling_guards_small_windows() {
        // A 128k window with a 32k output budget: pure 95% (124_518) would under-reserve
        // — the combined ceiling (131_072 - 32_768 - 16_384 = 81_920) comes first.
        let settings = CompactionSettings::default();
        assert_eq!(compaction_threshold(131_072, 32_768, &settings), 81_920);
        assert!(should_compact(82_000, 131_072, 32_768, &settings));
        assert!(!should_compact(81_000, 131_072, 32_768, &settings));
    }

    #[test]
    fn threshold_headroom_floor_covers_estimate_error() {
        // A tiny reserve still keeps the 4_096 estimate-error floor:
        // 131_072 - 32_768 - 4_096 = 94_208 < the 95% ceiling.
        let settings = CompactionSettings {
            threshold_percent: 95.0,
            enabled: true,
            reserve_tokens: 1,
            keep_recent_tokens: 10,
            max_context_tokens: None,
        };
        assert_eq!(compaction_threshold(131_072, 32_768, &settings), 94_208);
        // An output budget that cannot fit any context disables the
        // trigger.
        assert_eq!(
            compaction_threshold(128_000, 124_000, &CompactionSettings::default()),
            0
        );
        assert!(!should_compact(
            126_000,
            128_000,
            124_000,
            &CompactionSettings::default()
        ));
    }

    #[test]
    fn stale_pre_compaction_usage_never_retriggers() {
        let settings = CompactionSettings {
            threshold_percent: 95.0,
            enabled: true,
            reserve_tokens: 127_500,
            keep_recent_tokens: 10,
            max_context_tokens: None,
        };
        let messages = vec![
            compaction_summary(10),
            user_message("kept turn", 5),
            assistant_message(126_010, 6),
        ];
        assert!(!threshold_compaction_due(&messages, 128_000, 0, &settings));
        let messages = vec![
            compaction_summary(10),
            user_message("new turn", 11),
            assistant_message(126_010, 12),
        ];
        assert!(threshold_compaction_due(&messages, 128_000, 0, &settings));
    }

    #[test]
    fn token_estimation() {
        let user = AgentMessage::User(pa_types::ai::UserMessage {
            content: pa_types::ai::UserContent::Text("12345678".to_string()), // 8 chars -> 2 tokens
            timestamp: 0,
            rest: serde_json::Map::default(),
        });
        assert_eq!(estimate_tokens(&user), 2);
        let usage = pa_types::ai::Usage {
            input: 10,
            output: 5,
            cache_read: 1,
            cache_write: 1,
            total_tokens: 100,
            cost: pa_types::ai::UsageCost::default(),
        };
        assert_eq!(calculate_context_tokens(&usage), 100);
    }

    #[test]
    fn should_compact_threshold() {
        let settings = CompactionSettings::default();
        assert!(should_compact(120_000, 128_000, 0, &settings)); // > 128k - 16k
        assert!(!should_compact(100_000, 128_000, 0, &settings));
        let disabled = CompactionSettings {
            enabled: false,
            ..settings
        };
        assert!(!should_compact(200_000, 128_000, 0, &disabled));
        assert!(!should_compact(1, 0, 0, &settings));
    }

    #[test]
    fn cut_points_never_tool_results() {
        let entries = vec![
            user_entry("u1", "root", "hello there"),
            assistant_entry("a1", "u1"),
            message_entry(
                "t1",
                "a1",
                AgentMessage::ToolResult(pa_types::ai::ToolResultMessage {
                    tool_call_id: "c".to_string(),
                    tool_name: "bash".to_string(),
                    content: vec![pa_types::ai::UserContentBlock::Text(
                        pa_types::ai::TextContent {
                            text: "result".to_string(),
                            text_signature: None,
                            rest: serde_json::Map::default(),
                        },
                    )],
                    details: None,
                    is_error: false,
                    timestamp: 0,
                    rest: serde_json::Map::default(),
                }),
            ),
        ];
        let points = find_valid_cut_points(&entries, 0, 3);
        assert_eq!(points, vec![0, 1]);
    }

    #[test]
    fn cut_point_keeps_recent_tokens() {
        let entries = vec![
            user_entry("u1", "root", "turn one"),
            assistant_entry("a1", "u1"),
            user_entry("u2", "a1", "turn two"),
            assistant_entry("a2", "u2"),
            user_entry("u3", "a2", "turn three"),
        ];
        let keep_all = find_cut_point(&entries, 0, 5, 10_000);
        assert_eq!(keep_all.first_kept_entry_index, 0);
        assert!(!keep_all.is_split_turn);
        let keep_little = find_cut_point(&entries, 0, 5, 1);
        assert!(keep_little.first_kept_entry_index > 0);
        assert!(!keep_little.is_split_turn);

        // An assistant-final session cuts mid-turn.
        let assistant_final = vec![
            user_entry("u1", "root", "turn one"),
            assistant_entry("a1", "u1"),
            user_entry("u2", "a1", "turn two"),
            assistant_entry("a2", "u2"),
        ];
        let keep_small = find_cut_point(&assistant_final, 0, 4, 1);
        assert!(keep_small.is_split_turn);
        assert_eq!(keep_small.turn_start_index, Some(2));
    }

    #[test]
    fn summarization_prompt_shapes() {
        let initial = build_summarization_prompt(None, None);
        assert!(initial.contains("Create a structured context checkpoint summary"));
        assert!(initial.contains("the Python kernel keeps running"));
        let update = build_summarization_prompt(None, Some("old summary"));
        assert!(update.contains("NEW conversation messages to incorporate"));
        let custom = build_summarization_prompt(Some("focus on tests"), None);
        assert!(custom.contains("<user-instructions>\nThe user provided these instructions"));
        assert!(custom.contains("focus on tests"));
    }

    #[test]
    fn summarization_request_carries_outstanding_work() {
        let messages = vec![user_message("explore the widget", 0)];
        let request = crate::session_engine::compaction_exec::build_summarization_request(
            &messages, None, None, None, 0,
        );
        let text = match &request[0] {
            AgentMessage::User(user) => user.content.text(),
            _ => panic!("expected a user message"),
        };
        assert!(text.contains("## Outstanding Work"));
        assert!(text.contains("rlm.list_subagents()"));
        assert!(text.contains("the background shell completion notice"));
        assert!(text.contains("rlm_heartbeat.list()"));

        let update = crate::session_engine::compaction_exec::build_summarization_request(
            &messages,
            None,
            Some("previous summary"),
            None,
            0,
        );
        let update_text = match &update[0] {
            AgentMessage::User(user) => user.content.text(),
            _ => panic!("expected a user message"),
        };
        assert!(update_text.contains("## Outstanding Work"));
        assert!(update_text.contains("PRESERVE the Outstanding Work section"));
    }

    #[test]
    fn last_assistant_usage_skips_aborted() {
        let entries = vec![
            assistant_entry("a1", "root"),
            message_entry(
                "a2",
                "a1",
                AgentMessage::Assistant(pa_types::ai::AssistantMessage {
                    content: vec![],
                    api: "openai-completions".to_string(),
                    provider: "p".to_string(),
                    model: "m".to_string(),
                    response_model: None,
                    response_id: None,
                    diagnostics: None,
                    usage: pa_types::ai::Usage {
                        input: 1,
                        output: 1,
                        cache_read: 0,
                        cache_write: 0,
                        total_tokens: 2,
                        cost: pa_types::ai::UsageCost::default(),
                    },
                    stop_reason: pa_types::ai::StopReason::Aborted,
                    stop_reason_raw: None,
                    error_message: None,
                    timestamp: 0,
                    rest: serde_json::Map::default(),
                }),
            ),
        ];
        let usage = get_last_assistant_usage(&entries).unwrap();
        assert_eq!(usage.total_tokens, 150);
    }
}
