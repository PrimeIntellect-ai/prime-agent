use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use serde_json::{json, Map, Value};

use crate::kernel::shared::{host_handler, HostRequestHandlers};
use pa_types::ai::UserContent;
// The notice rows' wire vocabulary — the customType, the notice-class
// words, and the sender identity — lives in `pa_types::inbox_notice`: ONE
// definition the daemon's queue lanes and the TUI's decode import too
// (the TUI cannot import the session engine, so a twin constant would
// drift silently); this module keeps only its own private use.
use pa_types::inbox_notice::{
    inbox_class_for_custom_type, INBOX_CLASS_BASH_DONE, INBOX_CLASS_CHILD_EXITED,
    INBOX_CLASS_CHILD_FAILED, INBOX_CLASS_HEARTBEAT, INBOX_NOTICE_CUSTOM_TYPE, INBOX_NOTICE_SENDER,
};
use pa_types::session::CustomMessage;

use super::super::bash_notices::KernelNotice;
use super::store::SessionInbox;
use super::types::{
    InboxMessage, InboxNotice, InboxReadFilter, InboxRoutingConfig, INBOX_COUNT_REQUEST_TYPE,
    INBOX_READ_REQUEST_TYPE,
};

/// A notice row's details as message metadata (rows without object
/// details carry none).
fn details_meta(details: Option<&Value>) -> Map<String, Value> {
    match details {
        Some(Value::Object(details)) => details.clone(),
        _ => Map::new(),
    }
}

/// The inbox fields of one `bash.completed` or `factory.progress` notice.
#[must_use]
pub fn inbox_notice_fields(notice: &KernelNotice) -> Option<InboxNotice> {
    let class = inbox_class_for_custom_type(&notice.row.custom_type)?;
    let text = match &notice.row.content {
        UserContent::Text(text) => text.clone(),
        UserContent::Blocks(_) => return None,
    };
    let mut meta = details_meta(notice.row.details.as_ref());
    // The bash event's exit class rides beside the raw code: the handle
    // identity (pid + command) plus one word a targeted read can act on
    // without decoding the code. An explicit stop is not a failure.
    if class == INBOX_CLASS_BASH_DONE {
        let stopped = meta.get("stopped").and_then(Value::as_bool) == Some(true);
        if let Some(code) = meta.get("exitCode").and_then(Value::as_i64) {
            let exit_class = if stopped {
                "stopped"
            } else if code == 0 {
                "success"
            } else {
                "failure"
            };
            meta.insert("exitClass".to_string(), json!(exit_class));
        }
    }
    Some(InboxNotice {
        class,
        sender: None,
        text,
        meta,
    })
}

/// The inbox projection of one reserved child-status custom row (the
/// daemon's `rlm_child_terminal_notice`/`rlm_child_failure` wire forms):
/// the lifecycle class, the row's text as the message, and the row's
/// details as the metadata. `None` for any row that is not a reserved
/// child-status kind or that carries no text content.
#[must_use]
pub fn child_status_notice_fields(custom: &Value) -> Option<InboxNotice> {
    let class = custom
        .get("customType")
        .and_then(Value::as_str)
        .and_then(inbox_class_for_custom_type)
        .filter(|class| matches!(*class, INBOX_CLASS_CHILD_EXITED | INBOX_CLASS_CHILD_FAILED))?;
    let text = match custom.get("content") {
        Some(Value::String(text)) => text.clone(),
        _ => return None,
    };
    Some(InboxNotice {
        class,
        sender: None,
        text,
        meta: details_meta(custom.get("details")),
    })
}

/// The inbox projection of one fired heartbeat's delivery row (the
/// scheduled turn the fire would have injected): the `heartbeat` class
/// and the delivery row's text and details.
#[must_use]
pub fn heartbeat_notice_fields(row: &CustomMessage) -> Option<InboxNotice> {
    let text = match &row.content {
        UserContent::Text(text) => text.clone(),
        UserContent::Blocks(_) => return None,
    };
    Some(InboxNotice {
        class: INBOX_CLASS_HEARTBEAT,
        sender: None,
        text,
        meta: details_meta(row.details.as_ref()),
    })
}

/// UTC `HH:MM` of one epoch-ms timestamp (the notice time signature).
#[must_use]
pub fn utc_hh_mm(ms: u64) -> String {
    let seconds_of_day = (ms / 1000) % 86_400;
    format!(
        "{:02}:{:02}",
        seconds_of_day / 3600,
        (seconds_of_day % 3600) / 60
    )
}

/// Per-session sliding-window router choosing whether an inbox wake row may
/// inline 1-2 items under quiet / small-family conditions
/// (`< swarm_agent_threshold` active agents and low arrival rate) or stay
/// summary-only pull-mode under large swarms or rapid bursts.
#[derive(Debug, Default)]
pub struct InboxRouter {
    recent_arrivals_ms: Mutex<VecDeque<u64>>,
}

impl InboxRouter {
    /// Record one arrival timestamp in the sliding burst window and return the
    /// number of arrivals observed within `burst_window_ms`.
    pub fn record_arrival(&self, now_ms: u64, burst_window_ms: u64) -> usize {
        let mut window = self
            .recent_arrivals_ms
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let cutoff = now_ms.saturating_sub(burst_window_ms);
        while window.front().is_some_and(|&ts| ts < cutoff) {
            window.pop_front();
        }
        window.push_back(now_ms);
        window.len()
    }

    /// Whether an inbox wake row may show 1-2 items inline at `now_ms` without
    /// modifying the sliding window: returns `false` under explicit `pull`
    /// mode, large swarms (`>= swarm_agent_threshold`), or arrival bursts
    /// (`>= burst_threshold` in `burst_window_ms`).
    #[must_use]
    pub fn allow_inline(
        &self,
        now_ms: u64,
        active_agents: usize,
        config: &InboxRoutingConfig,
    ) -> bool {
        if !config.enabled {
            return true;
        }
        if config.mode == crate::settings::types::AgentInboxMode::Pull {
            return false;
        }
        if active_agents >= config.swarm_agent_threshold {
            return false;
        }
        let recent_count = {
            let mut window = self
                .recent_arrivals_ms
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let cutoff = now_ms.saturating_sub(config.burst_window_ms);
            while window.front().is_some_and(|&ts| ts < cutoff) {
                window.pop_front();
            }
            window.len()
        };
        recent_count < config.burst_threshold.max(1)
    }
}

/// The arrival notice for one batch of messages: the short steering row
/// that replaces the notices' full rows in pull mode (see [`arrival_summary`]
/// for the count wording), wrapped in closed `<harness_notice ...>...</harness_notice>`
/// tags (never bare `[inbox ...]` bracket headers) so models do not
/// self-continue fake user/inbox turns.
#[must_use]
pub fn arrival_notice(batch: &[InboxMessage], total_waiting: usize) -> (String, String) {
    let Some((window, summary)) = arrival_summary(batch) else {
        return (String::new(), String::new());
    };
    (
        format!("Inbox: {summary}"),
        format!(
            "<harness_notice kind=\"inbox\" time=\"{window} UTC\">{summary}; total waiting: {total_waiting}. Call `await rlm.inbox.read()` to drain waiting messages.</harness_notice>"
        ),
    )
}

/// One batch's `(window, summary)`. One count row per batch: a single
/// arrival names its class ("1 new message (bash-done)"), a same class
/// burst its count ("3 new bash-done messages"), a mixed burst the
/// per-class breakdown ("3 new messages (2 bash-done, 1 child-exited)").
/// The window is the latest arrival's UTC time; a wider batch carries
/// the arrival window. `None` for an empty batch.
#[must_use]
pub fn arrival_summary(batch: &[InboxMessage]) -> Option<(String, String)> {
    let last = batch.last()?;
    let signature = utc_hh_mm(last.arrived_at_ms);
    let mut classes: Vec<(&str, u64)> = Vec::new();
    for message in batch {
        match classes
            .iter_mut()
            .find(|(class, _)| class == &message.class.as_str())
        {
            Some((_, count)) => *count += 1,
            None => classes.push((&message.class, 1)),
        }
    }
    let count = batch.len();
    let summary = if count == 1 {
        format!("1 new message ({})", last.class)
    } else if classes.len() == 1 {
        format!("{count} new {} messages", classes[0].0)
    } else {
        let breakdown = classes
            .iter()
            .map(|(class, class_count)| format!("{class_count} {class}"))
            .collect::<Vec<_>>()
            .join(", ");
        format!("{count} new messages ({breakdown})")
    };
    let window = if count == 1 {
        signature
    } else {
        format!("{}-{}", utc_hh_mm(batch[0].arrived_at_ms), signature)
    };
    Some((window, summary))
}

/// The periodic reminder text while the pull-mode inbox stays unread: a
/// minimal count-only nudge wrapped in closed `<harness_notice>` tags (the
/// oldest-wait detail stays on `count()`).
#[must_use]
pub fn reminder_notice(count: usize) -> String {
    let noun = if count == 1 { "message" } else { "messages" };
    format!(
        "<harness_notice kind=\"inbox_reminder\">{count} {noun} still waiting. Call `await rlm.inbox.read()` to drain them.</harness_notice>"
    )
}

/// The `role: "custom"` inbox-notice row one queued notice delivers as,
/// mirroring `create_agent_session_message_row`: `content` IS the notice
/// text, so the turn's model context stays byte-identical to the
/// plain-prompt delivery, while the details carry the inbox-system sender
/// and the notice class for the transcript's own row class. `count` is
/// the number the text announces (the arrival batch size, or the
/// reminder's waiting count) for the transcript header.
///
/// `wakes_cell` is the arrival's wake eligibility — whether the covered
/// batch contained anything besides bare cell completions — `covers_cell_done`
/// is whether the batch contained a bare cell completion, and
/// `covers_bash_done` is whether it contained a bash completion: all three
/// stored once at the row render. A later cell's wake predicate reads
/// `wakes_cell` (a restored row without the bit is conservatively
/// wakeable), and the quiescence observation reads `covers_cell_done` and
/// `covers_bash_done` so a pending cell-done or bash-done delivery is never
/// reported as zero outstanding work (a restored row without the bit counts
/// conservatively). `delivers_agent_message` is whether the batch held
/// an agent message — a new delivery the wake must surface; the
/// turn-stop probe reads it off the row, so it never races a later
/// admission replacing the live batch and survives a restart.
// The four coverage bits ride the row's details as one render; grouping
// them into a struct would move the queue-lane call sites away from the
// bit-per-batch derivation they read today.
#[allow(
    clippy::too_many_arguments,
    clippy::fn_params_excessive_bools,
    reason = "The wire row carries the four coverage bits separately, matching existing queue-lane inputs."
)]
#[must_use]
pub fn create_inbox_notice_row(
    text: &str,
    class: &str,
    count: usize,
    wakes_cell: bool,
    covers_cell_done: bool,
    covers_bash_done: bool,
    delivers_agent_message: bool,
    timestamp: u64,
) -> Value {
    json!({
        "role": "custom",
        "customType": INBOX_NOTICE_CUSTOM_TYPE,
        "content": text,
        "display": true,
        "details": {
            "sender": INBOX_NOTICE_SENDER,
            "class": class,
            "count": count,
            "wakesCell": wakes_cell,
            "coversCellDone": covers_cell_done,
            "coversBashDone": covers_bash_done,
            "deliversAgentMessage": delivers_agent_message,
        },
        "timestamp": timestamp,
    })
}

/// Register the `rlm.inbox.read`/`rlm.inbox.count` host handlers over
/// one session's store. `read` drains and returns the waiting messages
/// (an optional `{sender, class, key, sinceMs, beforeMs}` filter narrows
/// the drain) and then runs the daemon's `read_hook`, so the queued wake
/// rows can retract or re-render over what is left; `count` returns the
/// count, the oldest arrival, and the per-class breakdown.
pub fn register_inbox_host_handlers(inbox: &Arc<SessionInbox>, handlers: &mut HostRequestHandlers) {
    let read_inbox = Arc::clone(inbox);
    handlers.register(
        INBOX_READ_REQUEST_TYPE,
        host_handler(move |payload| {
            let inbox = Arc::clone(&read_inbox);
            Box::pin(async move {
                // The host-request envelope routes on its `type` key and the
                // kernel manager hands the handler the whole request object,
                // so the transport's routing key rides beside the filter
                // fields; it is never filter data (the runtime puts the
                // request type last, so a caller-supplied `type` was already
                // overwritten before the wire).
                let mut data = payload.data;
                if let Some(fields) = data.as_object_mut() {
                    fields.remove("type");
                }
                let filter: InboxReadFilter = if data.is_null() {
                    InboxReadFilter::default()
                } else {
                    serde_json::from_value(data)?
                };
                if filter.key.is_some() && filter.class.is_none() {
                    anyhow::bail!("rlm.inbox.read: key needs inbox_class");
                }
                let messages = inbox.read(&filter);
                if let Some(hook) = inbox.read_hook() {
                    hook(&inbox);
                }
                // The wire entry adds the class key the `key` filter
                // matches, so the agent sees what it can filter on.
                let messages = messages
                    .iter()
                    .map(|message| {
                        let mut entry = json!(message);
                        if let Some(key) = message.key() {
                            entry["key"] = json!(key);
                        }
                        entry
                    })
                    .collect::<Vec<_>>();
                Ok(json!({ "messages": messages }))
            })
        }),
    );
    let count_inbox = Arc::clone(inbox);
    handlers.register(
        INBOX_COUNT_REQUEST_TYPE,
        host_handler(move |_payload| {
            let inbox = Arc::clone(&count_inbox);
            Box::pin(async move {
                let (count, oldest_arrived_at_ms, classes) = inbox.count();
                Ok(json!({
                    "count": count,
                    "oldestArrivedAtMs": oldest_arrived_at_ms,
                    "classes": classes,
                }))
            })
        }),
    );
}
