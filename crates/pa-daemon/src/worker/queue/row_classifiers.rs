use super::super::{json, SessionCore, Value, AUTONOMOUS_QUEUE_KEY};
use super::types::{
    QueuedItem, TurnPolicy, INBOX_ARRIVAL_QUEUE_KEY, INBOX_REMINDER_QUEUE_KEY,
    KERNEL_NOTICE_QUEUE_KEY,
};

/// Whether a run's anchor row continues the session's own work (a goal or
/// autonomous continuation, or a notice about the session's own children,
/// cells, and jobs) rather than bringing a new delivery (a prompt, an agent
/// message, a scheduled fire).
pub(crate) fn continues_session_work(item: &QueuedItem) -> bool {
    item.admission_id.is_none()
        && item.agent_message.is_none()
        && match item.queue_key.as_deref() {
            Some(key) => matches!(
                key,
                AUTONOMOUS_QUEUE_KEY
                    | INBOX_ARRIVAL_QUEUE_KEY
                    | INBOX_REMINDER_QUEUE_KEY
                    | KERNEL_NOTICE_QUEUE_KEY
            ),
            None => item.custom_message.is_some(),
        }
}

/// Whether a queued inbox wake row (an arrival or a reminder) brings a
/// new delivery: an agent message waits behind it. An arrival row's
/// delivery bit (see [`arrival_delivers_agent_message`]) is stamped on
/// the row itself, so a later admission replacing the live batch can
/// never re-classify a queued or picked row, and a restart restores the
/// classification with the row. A reminder covers the whole waiting
/// set, so it reads the live inbox. The `agent_start` frame's
/// continuation rule reads the same distinction.
pub(crate) fn inbox_wake_delivers_agent_message(
    item: &QueuedItem,
    inbox: Option<&std::sync::Arc<pa_core::session_engine::inbox::SessionInbox>>,
) -> bool {
    match item.queue_key.as_deref() {
        Some(INBOX_ARRIVAL_QUEUE_KEY) => arrival_delivers_agent_message(item),
        Some(INBOX_REMINDER_QUEUE_KEY) => inbox.is_some_and(|inbox| {
            inbox
                .count()
                .2
                .contains_key(pa_types::inbox_notice::INBOX_CLASS_AGENT_MESSAGE)
        }),
        _ => false,
    }
}

/// The arrival row's agent-message delivery bit, riding the custom
/// twin's details (journaled with the row): whether the row's batch
/// holds an agent message — a new delivery the wake must surface. Read
/// off the row, never the live batch. A legacy row journaled before the
/// bit existed is conservatively a delivery (never lose one).
pub(super) fn arrival_delivers_agent_message(item: &QueuedItem) -> bool {
    item.custom_message
        .as_ref()
        .and_then(|row| row.get("details"))
        .and_then(|details| details.get("deliversAgentMessage"))
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

/// The arrival row's delivery bit over a batch: the batch itself holds
/// an agent message, or the row already carried the bit and an agent
/// message that was not already shown still waits in the durable
/// inbox. The carryover keeps a recovered row's classification alive
/// across the restart that lost its batch (a coalescing pickup or
/// refresh recomputes over the post-restart batch, which cannot see
/// the pre-restart message), while an already-shown message — one a
/// delivered row surfaced and is only waiting on transcript
/// acceptance — never re-justifies the cut.
pub(super) fn batch_delivers_agent_message(
    batch: &[pa_core::session_engine::inbox::InboxMessage],
    carried: bool,
    inbox: &std::sync::Arc<pa_core::session_engine::inbox::SessionInbox>,
    shown: &std::collections::BTreeSet<String>,
) -> bool {
    batch
        .iter()
        .any(|message| message.class == pa_types::inbox_notice::INBOX_CLASS_AGENT_MESSAGE)
        || (carried
            && inbox.waiting_messages().iter().any(|message| {
                message.class == pa_types::inbox_notice::INBOX_CLASS_AGENT_MESSAGE
                    && !shown.contains(&message.id)
            }))
}

/// A queued background wake row: a kernel notice (a detached bash or
/// cell completion), or an inbox wake with no agent message waiting —
/// a row that only continues the session's own work. It never brings a
/// new delivery, so it must not stop a running turn at its
/// post-tool-call boundary; it delivers at the turn's natural end
/// instead.
pub(crate) fn is_background_wake(
    item: &QueuedItem,
    inbox: Option<&std::sync::Arc<pa_core::session_engine::inbox::SessionInbox>>,
) -> bool {
    if item.admission_id.is_some() || item.agent_message.is_some() {
        return false;
    }
    match item.queue_key.as_deref() {
        Some(KERNEL_NOTICE_QUEUE_KEY) => true,
        Some(INBOX_ARRIVAL_QUEUE_KEY | INBOX_REMINDER_QUEUE_KEY) => {
            !inbox_wake_delivers_agent_message(item, inbox)
        }
        _ => false,
    }
}

/// Whether the queued steering lane holds a row that stops the running
/// turn at its next boundary: every row except a background wake brings
/// a new delivery. The engine's turn-stop probe and the turn runner's
/// `run_cut_at_tool_boundary` flag both read this one predicate, so the
/// two checks can never disagree.
pub(crate) fn steering_cuts_run(
    core: &SessionCore,
    inbox: Option<&std::sync::Arc<pa_core::session_engine::inbox::SessionInbox>>,
) -> bool {
    core.steering
        .iter()
        .any(|item| !is_background_wake(item, inbox))
}

/// Whether an arrivals batch contains anything besides bare cell
/// completions: the wake eligibility of the inbox arrival row that covers
/// it (a cell-done-only batch never ends a running cell's wait).
pub(super) fn batch_wakes_a_cell(batch: &[pa_core::session_engine::inbox::InboxMessage]) -> bool {
    batch
        .iter()
        .any(|message| message.class != pa_types::inbox_notice::INBOX_CLASS_CELL_DONE)
}

/// Whether an arrivals batch contains a bare cell completion: the
/// covered cell's pending delivery rides the inbox arrival row, so the
/// quiescence observation counts it until the row delivers.
pub(super) fn batch_covers_cell_done(
    batch: &[pa_core::session_engine::inbox::InboxMessage],
) -> bool {
    batch
        .iter()
        .any(|message| message.class == pa_types::inbox_notice::INBOX_CLASS_CELL_DONE)
}

/// Whether an arrivals batch contains a bash completion: the covered
/// command's pending delivery rides the inbox arrival row, so the
/// headless hold counts it until the row delivers.
pub(super) fn batch_covers_bash_done(
    batch: &[pa_core::session_engine::inbox::InboxMessage],
) -> bool {
    batch
        .iter()
        .any(|message| message.class == pa_types::inbox_notice::INBOX_CLASS_BASH_DONE)
}

/// Whether one queued item is the completion notice for this pid+command
/// (the details carry both — pids alone are reused).
pub(super) fn is_bash_completion_notice_for(
    item: &QueuedItem,
    notice: &crate::engine::BashConsumedNotice,
) -> bool {
    let Some(row) = item.custom_message.as_ref() else {
        return false;
    };
    if !is_bash_completion_row(row) {
        return false;
    }
    let details = row.get("details").unwrap_or(&Value::Null);
    details.get("pid").and_then(Value::as_u64) == Some(u64::from(notice.pid))
        && details.get("command").and_then(Value::as_str) == Some(notice.command.as_str())
}

/// Whether one queued row is an admitted `[bash-done]` notice: completed
/// bash work whose wake is still pending delivery.
fn is_bash_completion_row(row: &Value) -> bool {
    row.get("customType").and_then(Value::as_str)
        == Some(pa_core::session_engine::messages::ASYNC_BASH_COMPLETION_CUSTOM_TYPE)
}

/// Whether one queued steering row is wakeable input for a running cell:
/// every user and agent row is; a backgrounded cell's own completion row
/// never is (a cell still waiting when the notice lands is a different cell,
/// one that started after the backgrounded one or beside it, so the notice
/// does not concern it and is read after it); an inbox arrival row carries
/// its stored eligibility bit (a restored row without the bit is
/// conservatively wakeable — one extra detach, never a lost steer).
fn is_disarmable_background_wake(item: &QueuedItem, row: &Value) -> bool {
    if item.admission_id.is_some() || item.agent_message.is_some() {
        return false;
    }
    if item.queue_key.as_deref().is_some_and(|key| {
        matches!(
            key,
            INBOX_ARRIVAL_QUEUE_KEY
                | INBOX_REMINDER_QUEUE_KEY
                | KERNEL_NOTICE_QUEUE_KEY
                | AUTONOMOUS_QUEUE_KEY
        ) || key.starts_with("heartbeat:")
    }) {
        return true;
    }
    is_inbox_notice_custom_type(row)
        || is_bash_completion_row(row)
        || crate::child_status_notices::is_reserved_child_status_custom_type(row)
        || matches!(
            row.get("customType").and_then(Value::as_str),
            Some(
                pa_core::goals::GOAL_CONTEXT_CUSTOM_TYPE
                    | pa_core::session_engine::messages::ASYNC_BACKGROUND_CELL_COMPLETION_CUSTOM_TYPE
                    | "heartbeat_prompt"
            )
        )
}

pub(crate) fn disarm_background_wake_rows(core: &mut SessionCore) {
    for item in &mut core.steering {
        let Some(row_ref) = item.custom_message.as_ref() else {
            continue;
        };
        if !is_disarmable_background_wake(item, row_ref) {
            continue;
        }
        let Some(row) = item.custom_message.as_mut() else {
            continue;
        };
        if let Some(object) = row.as_object_mut() {
            let details = object
                .entry("details".to_string())
                .or_insert_with(|| json!({}));
            if let Some(details_map) = details.as_object_mut() {
                details_map.insert("wakesCell".to_string(), json!(false));
            }
        }
    }
}

pub(crate) fn row_wakes_a_cell(item: &QueuedItem) -> bool {
    let Some(row) = item.custom_message.as_ref() else {
        return true;
    };
    if row.pointer("/details/wakesCell").and_then(Value::as_bool) == Some(false) {
        return false;
    }
    let custom_type = row
        .get("customType")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if custom_type
        == pa_core::session_engine::messages::ASYNC_BACKGROUND_CELL_COMPLETION_CUSTOM_TYPE
    {
        return false;
    }
    true
}

/// Whether one queued row is a cell completion still pending delivery:
/// a full `[cell-done]` row, or the coalesced inbox arrival row whose
/// covered batch contains a cell completion (the stored
/// `details.coversCellDone` bit — a restored row without the bit counts
/// conservatively, so pending work is never hidden).
fn is_cell_delivery_row(row: &Value) -> bool {
    let custom_type = row
        .get("customType")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if custom_type
        == pa_core::session_engine::messages::ASYNC_BACKGROUND_CELL_COMPLETION_CUSTOM_TYPE
    {
        return true;
    }
    custom_type == pa_types::inbox_notice::INBOX_NOTICE_CUSTOM_TYPE
        && row.pointer("/details/class").and_then(Value::as_str)
            == Some(pa_types::inbox_notice::INBOX_NOTICE_CLASS_ARRIVAL)
        && row
            .pointer("/details/coversCellDone")
            .and_then(Value::as_bool)
            .unwrap_or(true)
}

/// The coalesced inbox arrival row whose covered batch contains a bash
/// completion (the stored `details.coversBashDone` bit — a restored row
/// without the bit counts conservatively, so pending work is never
/// hidden).
fn is_inbox_bash_delivery_row(row: &Value) -> bool {
    row.get("customType").and_then(Value::as_str)
        == Some(pa_types::inbox_notice::INBOX_NOTICE_CUSTOM_TYPE)
        && row.pointer("/details/class").and_then(Value::as_str)
            == Some(pa_types::inbox_notice::INBOX_NOTICE_CLASS_ARRIVAL)
        && row
            .pointer("/details/coversBashDone")
            .and_then(Value::as_bool)
            .unwrap_or(true)
}

/// The completion delivery rows still queued across the steering and
/// follow-up lanes: full `[bash-done]` notices, full `[cell-done]` rows,
/// and the coalesced inbox arrival rows covering either — one count per
/// pending row, never per historical unread inbox entry. A coalesced row
/// covering both a cell and a bash completion is a single pending
/// delivery, so it counts once. The headless hold and the
/// outstanding-background counts read it, so awaited work reports until
/// its row actually delivers.
pub(crate) fn queued_completion_delivery_rows(core: &SessionCore) -> usize {
    core.steering
        .iter()
        .chain(core.follow_up.iter())
        .filter(|item| {
            item.custom_message.as_ref().is_some_and(|row| {
                is_bash_completion_row(row)
                    || is_cell_delivery_row(row)
                    || is_inbox_bash_delivery_row(row)
            })
        })
        .count()
}
/// Whether one queued item is a minted goal-context turn (TS's
/// `_clearQueuedGoalContexts` predicate on the injected custom row).
pub(in crate::worker) fn is_goal_context_item(item: &QueuedItem) -> bool {
    item.custom_message.as_ref().is_some_and(|row| {
        row.get("customType").and_then(Value::as_str)
            == Some(pa_core::goals::GOAL_CONTEXT_CUSTOM_TYPE)
    })
}
/// Whether one parked queue item is an RLM child status notice: the
/// injected custom row's kind proves it (clients reject claimed kinds).
pub(in crate::worker) fn is_rlm_child_status_item(item: &QueuedItem) -> bool {
    let Some(row) = item.custom_message.as_ref() else {
        return false;
    };
    // One reserved-kind predicate, owned by the intake module: every
    // reader shares the same exact match.
    crate::child_status_notices::is_reserved_child_status_custom_type(row)
}

/// One parked item's inbox-notice provenance: the daemon-authored arrival
/// and reminder twins carry the inbox customType (a user-typed row never
/// does), so the queue strip folds them — typed provenance, never a
/// preview-prefix match.
pub(in crate::worker) fn is_inbox_notice_item(item: &QueuedItem) -> bool {
    item.custom_message
        .as_ref()
        .is_some_and(is_inbox_notice_custom_type)
}

/// One custom row's inbox-notice provenance: the customType exact match
/// (the same wire vocabulary the daemon's own admission writes). A
/// caller-supplied row claiming it is a spoof of the inbox system's
/// identity — the intakes refuse it loudly (the queue-fold anti-spoof
/// rule, like the reserved child-status kinds: unrefused, the spoof
/// parks, folds itself out of the strip's browsable rows, and delivers
/// under the inbox system's identity as an "Agent inbox" row the inbox
/// never sent).
pub(crate) fn is_inbox_notice_custom_type(custom_message: &Value) -> bool {
    custom_message.get("customType").and_then(Value::as_str)
        == Some(pa_types::inbox_notice::INBOX_NOTICE_CUSTOM_TYPE)
}

/// The loud intake rejection for a caller-supplied row claiming the
/// inbox notice kind.
pub(crate) fn inbox_notice_intake_error() -> String {
    format!(
        "Invalid customMessage: the {} custom type is reserved for daemon-authored agent-inbox notices",
        pa_types::inbox_notice::INBOX_NOTICE_CUSTOM_TYPE
    )
}

/// One parked item's engine-minted internal-prompt provenance: the turn
/// policy marks the admission class and `queue_visible` the invisible shape.
/// The typed notice rows (child status, inbox notices) carry their OWN
/// riders instead — one row, one internal class, never both.
pub(in crate::worker) fn is_injected_prompt_item(item: &QueuedItem) -> bool {
    item.policy == TurnPolicy::Injected
        && !item.queue_visible
        && !is_rlm_child_status_item(item)
        && !is_inbox_notice_item(item)
}
