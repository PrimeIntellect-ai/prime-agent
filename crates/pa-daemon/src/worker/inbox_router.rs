//! The daemon's inbox wake row: how much one row carries (rule 3), when an
//! idle session takes it, and what its delivery consumes.
//! The queue admission in `queue.rs` owns the state: the durable inbox
//! holds every message, the coalescing batch holds the messages one queued
//! row covers, and the row itself is the wake. A read before delivery
//! withdraws the message (rule 1, driven by the kernel's lifecycle in
//! `prime-agent-runtime/src/rlm/inbox_lifecycle.py`). Every unread arrival
//! reaches the agent: a busy session folds it into the live turn, and an
//! idle session takes the row at once, unless the row holds only
//! successes while handles from the same cells still run (see
//! [`only_successes`] and [`creating_cells`]); that hold ends at the
//! latest after [`success_hold`], so an agent that ended its turn to wait
//! for a command is always woken by it.

#[cfg(test)]
mod tests;

use pa_core::session_engine::inbox::{arrival_notice, arrival_summary, InboxMessage, InboxNotice};
use pa_core::session_engine::messages::escape_harness_notice_body;
use pa_types::inbox_notice::INBOX_CLASS_BASH_DONE;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::time::Duration;

/// Rule 3: a row covering at most this many items carries their content
/// under the summary line; a larger one is the summary line only.
const INLINE_ITEM_LIMIT: usize = 2;
/// Rule 3: the output tail an inline item carries, in lines and bytes.
const INLINE_TAIL_MAX_LINES: usize = 5;
const INLINE_TAIL_MAX_BYTES: usize = 400;

/// Stamp the cell that created a bash completion's handle onto its inbox
/// message (`cellId`), read while the kernel still lists the handle.
pub(crate) fn stamp_creating_cell(
    notice: &mut InboxNotice,
    engine: &crate::agent_engine::AgentSessionEngine,
) {
    if notice.class != INBOX_CLASS_BASH_DONE {
        return;
    }
    if let Some(cell) = notice
        .meta
        .get("pid")
        .and_then(Value::as_i64)
        .and_then(|pid| engine.background_bash_handle_cell(pid))
    {
        notice.meta["cellId"] = json!(cell);
    }
}

/// The cells that created a batch's bash handles: a success-only row
/// waits while another handle from these cells runs, so jobs started
/// together report together and older work never holds it.
pub(crate) fn creating_cells(batch: &[InboxMessage]) -> BTreeSet<String> {
    batch
        .iter()
        .filter(|message| message.class == INBOX_CLASS_BASH_DONE)
        .filter_map(|message| message.meta.get("cellId").and_then(Value::as_str))
        .map(str::to_string)
        .collect()
}

/// The longest an idle session holds a success-only row
/// (`agentInbox.successHoldMs`): a job that never exits, such as a server
/// started in the same cell, cannot hold the success forever.
pub(crate) fn success_hold(engine: &crate::agent_engine::AgentSessionEngine) -> Duration {
    let settings =
        pa_core::settings::SettingsManager::create(engine.cwd(), &engine.config.agent_dir);
    Duration::from_millis(settings.get_agent_inbox_success_hold_ms())
}

/// Whether a wake row covers only successful bash completions: such a row
/// waits on an idle session while handles from the same cells run, and
/// their settle wakes it. Anything else, including a recovered row whose
/// batch is unknown (empty), wakes at once.
pub(crate) fn only_successes(batch: &[InboxMessage]) -> bool {
    !batch.is_empty()
        && batch
            .iter()
            .all(|message| is_success(&message.class, &message.meta))
}

/// A bash completion that exited 0.
fn is_success(class: &str, meta: &Value) -> bool {
    class == INBOX_CLASS_BASH_DONE && meta.get("exitCode").and_then(Value::as_i64) == Some(0)
}

/// The items a delivered row shows, so its delivery consumes them (rule
/// 3): when `allow_inline` is true, every item of a row at or under the
/// inline limit in full, and above it each successful bash completion as
/// one line (its result stays on the handle). When `allow_inline` is false
/// (swarm, burst, or explicit `mode: "pull"`), nothing is inlined and every
/// item waits for `rlm.inbox.read()`.
pub(crate) fn shown_items_for_route(
    batch: &[InboxMessage],
    allow_inline: bool,
) -> Vec<&InboxMessage> {
    if !allow_inline {
        return Vec::new();
    }
    batch
        .iter()
        .filter(|message| {
            batch.len() <= INLINE_ITEM_LIMIT || is_success(&message.class, &message.meta)
        })
        .collect()
}

/// Rule 3: the queued wake row for one batch, as `(preview, text)`: the
/// summary line (counts by class and the `rlm.inbox.read()`
/// instruction), and when `allow_inline` is true for one or two items their
/// content (the message text plus a capped output tail). The model receives
/// [`delivered_notice_text_for_route`] instead.
pub(crate) fn notice_text_for_route(
    batch: &[InboxMessage],
    total_waiting: usize,
    allow_inline: bool,
) -> (String, String) {
    let (preview, summary) = arrival_notice(batch, total_waiting);
    if !allow_inline || batch.len() > INLINE_ITEM_LIMIT {
        return (preview, summary);
    }
    let items = batch.iter().map(full_item).collect::<Vec<_>>().join("\n\n");
    if let Some(prefix) = summary.strip_suffix("</harness_notice>") {
        (preview, format!("{prefix}\n\n{items}\n</harness_notice>"))
    } else {
        (preview, format!("{summary}\n\n{items}"))
    }
}

/// Convenience wrapper with `allow_inline = true`.
pub(crate) fn notice_text(batch: &[InboxMessage], total_waiting: usize) -> (String, String) {
    notice_text_for_route(batch, total_waiting, true)
}

/// The row text the model receives at delivery, after the delivery
/// consumed the [`shown_items_for_route`]: the summary says how many are
/// shown and counts only what still waits (naming `rlm.inbox.read()` only
/// then), then the shown items, in full for a small row or one line each.
/// When `allow_inline` is false (swarm/burst/pull mode), returns the
/// compact summary-only pull row.
pub(crate) fn delivered_notice_text_for_route(
    batch: &[InboxMessage],
    total_waiting: usize,
    allow_inline: bool,
) -> (String, String) {
    let shown = shown_items_for_route(batch, allow_inline);
    if shown.is_empty() {
        return notice_text_for_route(batch, total_waiting, allow_inline);
    }
    let Some((window, summary)) = arrival_summary(batch) else {
        return (String::new(), String::new());
    };
    let (marker, items) = if batch.len() <= INLINE_ITEM_LIMIT {
        (
            "shown below".to_string(),
            shown
                .into_iter()
                .map(full_item)
                .collect::<Vec<_>>()
                .join("\n\n"),
        )
    } else {
        (
            format!("{} shown below", shown.len()),
            shown
                .into_iter()
                .map(one_line_item)
                .collect::<Vec<_>>()
                .join("\n"),
        )
    };
    let read = if total_waiting > 0 {
        " Call `await rlm.inbox.read()` to drain waiting messages."
    } else {
        ""
    };
    (
        format!("Inbox: {summary}"),
        format!(
            "<harness_notice kind=\"inbox\" time=\"{window} UTC\">{summary}; {marker} and marked read; total waiting: {total_waiting}.{read}\n\n{items}\n</harness_notice>"
        ),
    )
}

/// Convenience wrapper with `allow_inline = true`.
#[cfg(test)]
pub(crate) fn delivered_notice_text(
    batch: &[InboxMessage],
    total_waiting: usize,
) -> (String, String) {
    delivered_notice_text_for_route(batch, total_waiting, true)
}

/// If `text` is itself a closed `<harness_notice ...>...</harness_notice>`
/// block (e.g. a bash or cell completion), split out its opening attributes and
/// inner body so embedding it inside the outer `<harness_notice kind="inbox">`
/// envelope never nests or prematurely closes `</harness_notice>`.
fn unwrap_harness_notice(text: &str) -> Option<(&str, &str)> {
    let trimmed = text.trim();
    let rest = trimmed.strip_prefix("<harness_notice ")?;
    let close_open = rest.find('>')?;
    let attrs = rest[..close_open].trim();
    let inner = rest[close_open + 1..].strip_suffix("</harness_notice>")?;
    Some((attrs, inner.trim_matches('\n')))
}

fn escape_inbox_item_body(input: &str) -> String {
    const TAG_NAME: &[u8] = b"inbox_item";
    let notice_safe = escape_harness_notice_body(input);
    let bytes = notice_safe.as_bytes();
    let mut out = String::with_capacity(notice_safe.len());
    let mut last = 0;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            let after_lt = i + 1;
            let name_start = if bytes.get(after_lt) == Some(&b'/') {
                after_lt + 1
            } else {
                after_lt
            };
            let name_end = name_start + TAG_NAME.len();
            if name_end <= bytes.len() && bytes[name_start..name_end].eq_ignore_ascii_case(TAG_NAME)
            {
                out.push_str(&notice_safe[last..i]);
                out.push_str("&lt;");
                last = after_lt;
                i = name_end;
                continue;
            }
        }
        i += 1;
    }
    if last == 0 {
        return notice_safe;
    }
    out.push_str(&notice_safe[last..]);
    out
}

/// Compact one-line summary for a shown item when a batch exceeds
/// [`INLINE_ITEM_LIMIT`]. Unwraps nested `<harness_notice>` headers into a
/// self-closing `<inbox_item ... />` and neutralizes any closing tag text.
fn one_line_item(message: &InboxMessage) -> String {
    let header = if let Some((attrs, _)) = unwrap_harness_notice(&message.text) {
        format!("<inbox_item {attrs} />")
    } else {
        escape_harness_notice_body(message.text.lines().next().unwrap_or_default())
    };
    match message.meta.get("command").and_then(Value::as_str) {
        Some(command) => format!("{header} {}", escape_harness_notice_body(command)),
        None => header,
    }
}

/// One item in full: the message text plus its capped output tail (omitted if
/// the text already embeds that tail). Inner `<harness_notice>` items are
/// unwrapped into `<inbox_item>` blocks so the outer `<harness_notice kind="inbox">`
/// tag is never closed early.
fn full_item(message: &InboxMessage) -> String {
    let tail = message
        .meta
        .get("outputTail")
        .and_then(Value::as_str)
        .filter(|tail| !tail.is_empty())
        .map(capped_tail);
    if let Some((attrs, inner)) = unwrap_harness_notice(&message.text) {
        let escaped_inner = escape_inbox_item_body(inner);
        let body = match tail {
            Some(tail) => {
                let escaped_tail = escape_inbox_item_body(tail);
                if escaped_inner.contains(&escaped_tail) {
                    escaped_inner
                } else if escaped_inner.is_empty() {
                    escaped_tail
                } else {
                    format!("{escaped_inner}\n{escaped_tail}")
                }
            }
            None => escaped_inner,
        };
        if body.is_empty() {
            format!("<inbox_item {attrs}></inbox_item>")
        } else {
            format!("<inbox_item {attrs}>\n{body}\n</inbox_item>")
        }
    } else {
        let escaped_text = escape_harness_notice_body(&message.text);
        match tail {
            Some(tail) => {
                let escaped_tail = escape_harness_notice_body(tail);
                if escaped_text.contains(&escaped_tail) {
                    escaped_text
                } else {
                    format!("{escaped_text}\n{escaped_tail}")
                }
            }
            None => escaped_text,
        }
    }
}

/// The last [`INLINE_TAIL_MAX_LINES`] lines of a tail, then at most its
/// last [`INLINE_TAIL_MAX_BYTES`] bytes on a character boundary.
fn capped_tail(tail: &str) -> &str {
    let tail = tail.trim_end_matches('\n');
    let line_start = tail
        .rmatch_indices('\n')
        .nth(INLINE_TAIL_MAX_LINES - 1)
        .map_or(0, |(index, _)| index + 1);
    let tail = &tail[line_start..];
    let mut byte_start = tail.len().saturating_sub(INLINE_TAIL_MAX_BYTES);
    while !tail.is_char_boundary(byte_start) {
        byte_start += 1;
    }
    &tail[byte_start..]
}
