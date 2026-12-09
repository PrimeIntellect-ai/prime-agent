use crate::chat::{AssistantMessage, ChatEntry, MessageBlock, ToolCallCard, ToolResultView};
use pa_types::daemon::{DaemonEventCursor, DaemonReplayInfo};
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachData {
    pub active_session_id: String,
    pub snapshot: Value,
    #[serde(default)]
    pub replay: Option<DaemonReplayInfo>,
    #[serde(default)]
    pub last_event_sequence: Option<u64>,
    #[serde(default)]
    pub last_event_cursor: Option<DaemonEventCursor>,
    #[serde(default)]
    pub client: Option<AttachClient>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachClient {
    pub id: String,
    #[serde(default)]
    pub capabilities: Vec<String>,
}

/// A reconstructed attach: view-ready chat entries plus identity labels.
#[derive(Debug, Clone, Default)]
pub struct Reconstructed {
    pub chat: Vec<ChatEntry>,
    /// Current model id (`state.model.id`), when the session reports one.
    pub model_id: Option<String>,
    /// The current model's provider (`state.model.provider`): the
    /// picker matches by provider plus id.
    pub model_provider: Option<String>,
    /// The tray effort suffix for that model, when the state's model
    /// carries its reasoning level.
    pub thinking_suffix: Option<String>,
    /// The tray's context usage (`state.contextUsage`): the snapshot
    /// feeds the first frame's tray row without a stats round-trip.
    /// `None` clears the tray display.
    pub context_usage: Option<crate::chrome::ContextUsage>,
    pub session_name: Option<String>,
    /// Session id of the persisted session file.
    pub session_id: String,
    /// The attach cursor's worker generation (`view::handoff` key): a
    /// restarted worker's sequence restarts, so the generation must match.
    pub event_generation: String,
    /// The session's goal state (`state.goal`), when the snapshot
    /// reports one.
    pub goal: Option<pa_types::goal::GoalState>,
    pub last_event_sequence: u64,
    /// Whether the attach supplied the resume cursor (sequence AND
    /// generation): the handoff refuses to key on the collapsed
    /// defaults of an absent cursor (`view::handoff`).
    pub cursor_present: bool,
    /// The queued input parked behind the run (`state.sessionActions`);
    /// TS re-reads after subscribe because a `session_action_update`
    /// in the gap is lost.
    pub queued: crate::queued::QueuedMessages,
    /// The LAST HUMAN PROMPT's wall-clock time (unix ms): the newest
    /// user message's `timestamp`; the rebuilt loader anchors its
    /// elapsed clock here (the operator's 2026-09-28 rule: the timer
    /// never resets on a view transition). `None` keeps the
    /// re-attach-instant anchor.
    pub last_user_prompt_ms: Option<u64>,
    /// The session's effective service tier (`state.serviceTier`), the
    /// `/fast` toggle's baseline.
    pub service_tier: Option<String>,
    pub model_fallback_message: Option<String>,
    /// The tail's oldest row when older history exists (the page cursor).
    pub history_before_entry_id: Option<String>,
    pub(crate) backfill_seam: BackfillSeam,
}

impl Reconstructed {
    /// Fold one raw message into the chat entries: a `toolResult` that
    /// completes a pending card adds no row; an unmatched one keeps its
    /// standalone orphan card.
    pub fn push_message(&mut self, message: &Value) {
        if let Some(result) = tool_result_message_view(message) {
            if let Some(view) = apply_tool_result(&mut self.chat, result) {
                self.chat
                    .push(ChatEntry::Tool(Box::new(crate::chat::ToolCallCard {
                        id: view.id,
                        name: view.name,
                        args: serde_json::Value::Null,
                        started: true,
                        result: Some(view.view),
                        ..Default::default()
                    })));
            }
            return;
        }
        self.chat.extend(message_value_to_entries(message));
    }
}

/// A decoded `toolResult` transcript message: the id of the tool call it
/// completes plus the result view rendered on the matching card.
struct ToolResultReplay {
    tool_call_id: String,
    /// The wire `toolName` (the orphan card's own name when no pending
    /// card matches).
    tool_name: String,
    view: crate::chat::ToolResultView,
}

/// Decode a `role: "toolResult"` message into its replay view; `None` for
/// any other message.
fn tool_result_message_view(message: &Value) -> Option<ToolResultReplay> {
    if message.get("role").and_then(Value::as_str) != Some("toolResult") {
        return None;
    }
    Some(ToolResultReplay {
        tool_call_id: message
            .get("toolCallId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        tool_name: message
            .get("toolName")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        view: crate::chat::ToolResultView {
            content: message
                .get("content")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
            details: message.get("details").cloned().unwrap_or(Value::Null),
            is_error: message
                .get("isError")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        },
    })
}

fn apply_tool_result(chat: &mut [ChatEntry], result: ToolResultReplay) -> Option<OrphanResult> {
    let ToolResultReplay {
        tool_call_id,
        tool_name,
        view,
    } = result;
    for entry in chat.iter_mut() {
        if let ChatEntry::Tool(card) = entry {
            if card.id == tool_call_id && card.result.is_none() {
                card.started = true;
                let now = std::time::Instant::now();
                card.started_at = Some(now);
                card.ended_at = Some(now);
                card.result = Some(view);
                card.result_partial = false;
                return None;
            }
        }
    }
    Some(OrphanResult {
        id: tool_call_id,
        name: tool_name,
        view,
    })
}

struct OrphanResult {
    id: String,
    name: String,
    view: crate::chat::ToolResultView,
}

#[must_use]
pub fn transcript_to_entries(messages: &[Value]) -> Vec<ChatEntry> {
    transcript_with_backfill_seam(messages).0
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) enum BackfillSeam {
    #[default]
    Preserve,
    RetryOutcome,
}

pub(crate) fn transcript_with_backfill_seam(messages: &[Value]) -> (Vec<ChatEntry>, BackfillSeam) {
    let mut seam = BackfillSeam::Preserve;
    let mut chat: Vec<ChatEntry> = Vec::new();
    let mut card_index: HashMap<String, Vec<usize>> = HashMap::new();
    for message in messages {
        if let Some(result) = tool_result_message_view(message) {
            let tool_call_id = result.tool_call_id.clone();
            if let Some(result) = settle_last_pending(
                &mut chat,
                card_index.get(&tool_call_id).map(Vec::as_slice),
                result,
            ) {
                chat.push(orphan_card(result));
            }
            continue;
        }
        if message.get("role").and_then(Value::as_str) == Some("custom")
            && message.get("customType").and_then(Value::as_str)
                == Some(crate::custom_message::PROVIDER_RETRY_OUTCOME_CUSTOM_TYPE)
        {
            pop_superseded_attempts(&mut chat);
            if chat.is_empty() {
                seam = BackfillSeam::RetryOutcome;
            }
        }
        let first_new = chat.len();
        chat.extend(message_value_to_entries(message));
        for (offset, entry) in chat[first_new..].iter().enumerate() {
            if let ChatEntry::Tool(card) = entry {
                card_index
                    .entry(card.id.clone())
                    .or_default()
                    .push(first_new + offset);
            }
        }
    }
    (chat, seam)
}

fn settle_last_pending(
    chat: &mut [ChatEntry],
    indices: Option<&[usize]>,
    result: ToolResultReplay,
) -> Option<ToolResultReplay> {
    let Some(indices) = indices else {
        return Some(result);
    };
    let pending = indices.iter().rev().copied().find(
        |&index| matches!(chat.get(index), Some(ChatEntry::Tool(card)) if card.result.is_none()),
    );
    let Some(index) = pending else {
        return Some(result);
    };
    let ToolResultReplay {
        tool_call_id: _,
        tool_name: _,
        view,
    } = result;
    if let Some(ChatEntry::Tool(card)) = chat.get_mut(index) {
        card.started = true;
        let now = std::time::Instant::now();
        card.started_at = Some(now);
        card.ended_at = Some(now);
        card.result = Some(view);
        card.result_partial = false;
    }
    None
}

fn orphan_card(result: ToolResultReplay) -> ChatEntry {
    let ToolResultReplay {
        tool_call_id,
        tool_name,
        view,
    } = result;
    ChatEntry::Tool(Box::new(crate::chat::ToolCallCard {
        id: tool_call_id,
        name: tool_name,
        args: serde_json::Value::Null,
        started: true,
        result: Some(view),
        ..Default::default()
    }))
}

fn pop_superseded_attempts(chat: &mut Vec<ChatEntry>) {
    while chat.last().is_some_and(is_superseded_attempt_row) {
        chat.pop();
    }
}

pub(crate) fn superseded_by_seam(head: &[ChatEntry], seam: BackfillSeam) -> usize {
    match seam {
        BackfillSeam::Preserve => 0,
        BackfillSeam::RetryOutcome => head
            .iter()
            .rev()
            .take_while(|entry| is_superseded_attempt_row(entry))
            .count(),
    }
}

pub(crate) fn join_backfilled_entries(head: &mut Vec<ChatEntry>, seam: BackfillSeam) {
    head.truncate(head.len() - superseded_by_seam(head, seam));
}

pub fn reconstruct(attach: &AttachData) -> Reconstructed {
    let snapshot = &attach.snapshot;
    let (messages, backfill_seam) = snapshot
        .get("messages")
        .and_then(Value::as_array)
        .map(|messages| transcript_with_backfill_seam(messages))
        .unwrap_or_default();
    let state = snapshot.get("state");
    let (model_id, model_provider) = state
        .and_then(|state| state.get("model"))
        .and_then(model_identity_value)
        .map_or((None, None), |(id, provider)| (Some(id), provider));
    let thinking_suffix = state.and_then(crate::chrome::tray_thinking_suffix);
    let context_usage = state
        .and_then(|state| state.get("contextUsage"))
        .and_then(crate::chrome::ContextUsage::from_wire);
    let session_name = state
        .and_then(|state| state.get("sessionName"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let session_id = state
        .and_then(|state| state.get("sessionId"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let snapshot_sequence = snapshot.get("lastEventSequence").and_then(Value::as_u64);
    let last_event_sequence = snapshot_sequence
        .or(attach.last_event_sequence)
        .unwrap_or_default();
    let event_generation = attach
        .last_event_cursor
        .as_ref()
        .map(|cursor| cursor.generation.clone())
        .or_else(|| {
            snapshot
                .get("lastEventCursor")
                .and_then(|cursor| cursor.get("generation"))
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_default();
    let cursor_present = (snapshot_sequence.is_some() || attach.last_event_sequence.is_some())
        && !event_generation.is_empty()
        && !session_id.is_empty();
    let goal = state
        .and_then(|state| state.get("goal"))
        .and_then(|goal| serde_json::from_value::<pa_types::goal::GoalState>(goal.clone()).ok());
    let actions = state.and_then(|state| state.get("sessionActions")).cloned();
    let queued = crate::queued::QueuedMessages {
        steering: actions
            .as_ref()
            .map(|a| queue_lane(a, "steering"))
            .unwrap_or_default(),
        follow_ups: actions
            .as_ref()
            .map(|a| queue_lane(a, "followUps"))
            .unwrap_or_default(),
        starting: actions.as_ref().and_then(starting_from_actions),
        rlm_child_status: actions
            .as_ref()
            .map(|actions| queue_lane_indices(actions, "rlmChildStatus"))
            .unwrap_or_default(),
        inbox_notice: actions
            .as_ref()
            .map(|actions| queue_lane_indices(actions, "inboxNotice"))
            .unwrap_or_default(),
        injected_prompts: actions
            .as_ref()
            .map(|actions| queue_lane_indices(actions, "injectedPrompts"))
            .unwrap_or_default(),
        suspended: actions
            .as_ref()
            .and_then(|actions| actions.get("queuedInputSuspended"))
            .and_then(Value::as_bool)
            .or_else(|| {
                state
                    .and_then(|state| state.get("queuedInputSuspended"))
                    .and_then(Value::as_bool)
            })
            .unwrap_or(false),
    };

    let service_tier = state
        .and_then(|state| state.get("serviceTier"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let model_fallback_message = snapshot
        .get("summary")
        .and_then(|summary| summary.get("modelFallbackMessage"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let history_before_entry_id = snapshot
        .get("historyBeforeEntryId")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let last_user_prompt_ms = snapshot
        .get("messages")
        .and_then(Value::as_array)
        .and_then(|messages| {
            messages.iter().rev().find_map(|message| {
                (message.get("role").and_then(Value::as_str) == Some("user"))
                    .then(|| message_timestamp_ms(message))
                    .flatten()
            })
        })
        .or_else(|| {
            history_before_entry_id
                .as_ref()
                .and_then(|_| snapshot.get("lastUserPromptMs").and_then(Value::as_u64))
        });
    Reconstructed {
        chat: messages,
        model_id,
        model_provider,
        thinking_suffix,
        context_usage,
        session_name,
        session_id,
        event_generation,
        goal,
        last_event_sequence,
        cursor_present,
        queued,
        service_tier,
        model_fallback_message,
        last_user_prompt_ms,
        history_before_entry_id,
        backfill_seam,
    }
}

fn message_timestamp_ms(message: &Value) -> Option<u64> {
    match message.get("timestamp") {
        Some(Value::Number(number)) => number.as_u64().or_else(|| {
            number
                .as_f64()
                .filter(|value| value.is_finite())
                .map(|value| value.max(0.0) as u64)
        }),
        Some(Value::String(iso)) => pa_types::incident::timestamp_to_ms(iso)
            .filter(|ms| *ms > 0)
            .map(|ms| ms as u64),
        _ => None,
    }
}

fn starting_from_actions(actions: &Value) -> Option<String> {
    let active = actions.get("active")?;
    let is_preparing_turn = active.get("kind").and_then(Value::as_str) == Some("turn")
        && active.get("phase").and_then(Value::as_str) == Some("preparing");
    is_preparing_turn.then(|| {
        active
            .get("label")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    })
}

fn queue_lane_indices(actions: &Value, rider: &str) -> crate::queued::QueueLaneIndices {
    let indices = |lane: &str| {
        actions
            .get(rider)
            .and_then(|rider| rider.get(lane))
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_u64)
                    .map(|index| index as usize)
                    .collect::<Vec<usize>>()
            })
            .unwrap_or_default()
    };
    crate::queued::QueueLaneIndices {
        steering: indices("steering"),
        follow_up: indices("followUp"),
    }
}

fn queue_lane(actions: &Value, key: &str) -> Vec<String> {
    actions
        .get(key)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn model_identity_value(model: &Value) -> Option<(String, Option<String>)> {
    match model {
        Value::String(label) => Some((label.clone(), None)),
        Value::Object(map) => {
            let id = map.get("id").and_then(Value::as_str)?;
            let provider = map
                .get("provider")
                .and_then(Value::as_str)
                .map(str::to_string);
            Some((id.to_string(), provider))
        }
        _ => None,
    }
}

/// # Errors
///
/// Returns `Err` when the payload does not decode into `AttachData`.
pub fn attach_data_from_response(data: Value) -> anyhow::Result<AttachData> {
    serde_json::from_value(data).map_err(|error| {
        anyhow::anyhow!("the daemon returned an unrecognizable attach result: {error}")
    })
}

pub use decoder::{
    custom_message_entries, event_to_update, message_text, message_value_to_entries,
    user_display_text, working_message_from_update, RetryStartReason, TurnUpdate,
};
mod decoder;

pub use tool_fold::{
    apply_streamed_tool_card, apply_tool_execution_start, assistant_error_row,
    assistant_message_parts, assistant_value_to_entries, is_superseded_attempt_row,
    settle_pending_tool_cards, AssistantErrorRow,
};
mod tool_fold;

#[cfg(test)]
mod tests;
