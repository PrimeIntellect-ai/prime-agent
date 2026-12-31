use super::super::inbox_router::{
    delivered_notice_text_for_route, notice_text, shown_items_for_route,
};
use super::super::{json, Arc, Mutex, SessionCore, Value, WorkerRecoveryJournal};
use super::mechanics::{checkpoint_queue_recovery, clear_withdrawn_progress_note};
use super::row_classifiers::row_wakes_a_cell;
use super::row_classifiers::{
    arrival_delivers_agent_message, batch_covers_bash_done, batch_covers_cell_done,
    batch_delivers_agent_message, batch_wakes_a_cell, is_bash_completion_notice_for,
};
use super::types::{
    QueueCheckpoint, QueuedItem, INBOX_ARRIVAL_QUEUE_KEY, INBOX_REMINDER_QUEUE_KEY,
};

/// Retract or re-render the queued inbox wake rows over the live store:
/// the covered batch trims against the waiting set, an emptied batch
/// drops the arrival row, and the reminder follows the live count.
/// Shared by the kernel read's post-drain hook and the clear/pause sweep.
pub(crate) fn refresh_inbox_wake_rows(
    core: &Arc<Mutex<SessionCore>>,
    arrivals: &pa_core::session_engine::inbox::InboxArrivals,
    inbox: &std::sync::Arc<pa_core::session_engine::inbox::SessionInbox>,
) -> bool {
    let mut core_guard = core.lock().unwrap();
    refresh_inbox_wake_rows_locked(&mut core_guard, arrivals, inbox)
}

/// [`refresh_inbox_wake_rows`] over an already locked core: the clear
/// sweep holds the lock across its withdrawal so a concurrent delivery
/// either lands before the clear (and leaves) or waits for it (and
/// stays).
pub(crate) fn refresh_inbox_wake_rows_locked(
    core_guard: &mut SessionCore,
    arrivals: &pa_core::session_engine::inbox::InboxArrivals,
    inbox: &std::sync::Arc<pa_core::session_engine::inbox::SessionInbox>,
) -> bool {
    let mut batch = arrivals.lock().unwrap();
    // An arrived-empty batch is UNKNOWN (a recovered row after a restart
    // arrives without its batch); a batch emptied by the retain below was
    // live and its covered messages are gone — older unread mail keeps
    // its reminder only.
    let recovered = batch.is_empty();
    batch.retain(|message| inbox.is_waiting(&message.id));
    let count = inbox.len();
    if recovered && count > 0 {
        batch.extend(inbox.waiting_messages());
    }
    let mut changed = false;
    if batch.is_empty() {
        let before = core_guard.steering.len() + core_guard.follow_up.len();
        core_guard
            .steering
            .retain(|item| item.queue_key.as_deref() != Some(INBOX_ARRIVAL_QUEUE_KEY));
        core_guard
            .follow_up
            .retain(|item| item.queue_key.as_deref() != Some(INBOX_ARRIVAL_QUEUE_KEY));
        changed |= core_guard.steering.len() + core_guard.follow_up.len() != before;
    } else {
        let (preview, text) = notice_text(&batch, count);
        let text = inbox.with_persistence_error_clause(text);
        // The trimmed batch's wake eligibility and cell-delivery bit
        // re-render with the row (a consumed message can be the batch's
        // only wakeable input; the cell completions it leaves stay covered).
        let existing_disarmed = core_guard
            .steering
            .iter()
            .chain(core_guard.follow_up.iter())
            .filter(|item| item.queue_key.as_deref() == Some(INBOX_ARRIVAL_QUEUE_KEY))
            .any(|item| !row_wakes_a_cell(item));
        let wakes_cell = batch_wakes_a_cell(&batch) && !existing_disarmed;
        let covers_cell_done = batch_covers_cell_done(&batch);
        let covers_bash_done = batch_covers_bash_done(&batch);
        let shown = core_guard.inbox_shown_unaccepted.clone();
        let core_guard = &mut *core_guard;
        let (steering, follow_up) = (&mut core_guard.steering, &mut core_guard.follow_up);
        for item in steering
            .iter_mut()
            .chain(follow_up.iter_mut())
            .filter(|item| item.queue_key.as_deref() == Some(INBOX_ARRIVAL_QUEUE_KEY))
        {
            let carried = arrival_delivers_agent_message(item);
            let delivers_agent_message =
                batch_delivers_agent_message(&batch, carried, inbox, &shown);
            if item.message != text
                || item.preview.as_deref() != Some(preview.as_str())
                || delivers_agent_message != carried
            {
                rerender_inbox_notice(
                    item,
                    &text,
                    batch.len(),
                    wakes_cell,
                    covers_cell_done,
                    covers_bash_done,
                    delivers_agent_message,
                );
                item.preview = Some(preview.clone());
                changed = true;
            }
        }
    }
    if count == 0 {
        let before = core_guard.steering.len() + core_guard.follow_up.len();
        core_guard
            .steering
            .retain(|item| item.queue_key.as_deref() != Some(INBOX_REMINDER_QUEUE_KEY));
        core_guard
            .follow_up
            .retain(|item| item.queue_key.as_deref() != Some(INBOX_REMINDER_QUEUE_KEY));
        changed |= core_guard.steering.len() + core_guard.follow_up.len() != before;
    } else {
        let reminder = inbox
            .with_persistence_error_clause(pa_core::session_engine::inbox::reminder_notice(count));
        let core_guard = &mut *core_guard;
        let (steering, follow_up) = (&mut core_guard.steering, &mut core_guard.follow_up);
        for item in steering
            .iter_mut()
            .chain(follow_up.iter_mut())
            .filter(|item| item.queue_key.as_deref() == Some(INBOX_REMINDER_QUEUE_KEY))
        {
            // Preserve an already-disarmed reminder so partial inbox reads
            // do not re-arm it to interrupt subsequent cells.
            let reminder_wakes = row_wakes_a_cell(item);
            if rerender_inbox_notice(item, &reminder, count, reminder_wakes, false, false, false) {
                changed = true;
            }
        }
    }
    changed
}

/// Deliver the inbox arrival row the runner just picked: the row
/// re-renders over the live batch, counting the items it shows
/// (`inbox_router::shown_items`) as read, so the model is never told to
/// read what it was just shown. The shown items stay in the inbox until
/// the row's transcript row is accepted
/// ([`consume_shown_inbox_items_locked`]); an abort or crash before that
/// leaves them waiting. Items the row only counts wait for a read. A
/// recovered row (its batch unknown) delivers as queued.
#[cfg(test)]
pub(crate) fn deliver_inbox_arrival_row_locked(
    core_guard: &mut SessionCore,
    item: &mut QueuedItem,
    arrivals: &pa_core::session_engine::inbox::InboxArrivals,
    inbox: &std::sync::Arc<pa_core::session_engine::inbox::SessionInbox>,
) {
    deliver_inbox_arrival_row_for_route_locked(core_guard, item, arrivals, inbox, true);
}

pub(crate) fn deliver_inbox_arrival_row_for_route_locked(
    core_guard: &mut SessionCore,
    item: &mut QueuedItem,
    arrivals: &pa_core::session_engine::inbox::InboxArrivals,
    inbox: &std::sync::Arc<pa_core::session_engine::inbox::SessionInbox>,
    allow_inline: bool,
) {
    let effective_allow_inline = allow_inline && core_guard.inbox_batch_allow_inline;
    core_guard.inbox_wake_due = None;
    core_guard.inbox_batch_allow_inline = true;
    let mut batch = arrivals.lock().unwrap();
    let waiting = inbox.waiting_ids();
    batch.retain(|message| waiting.contains(&message.id));
    if batch.is_empty() {
        return;
    }
    let shown: std::collections::BTreeSet<String> =
        shown_items_for_route(&batch, effective_allow_inline)
            .into_iter()
            .map(|message| message.id.clone())
            .collect();
    let (preview, text) = delivered_notice_text_for_route(
        &batch,
        waiting.len() - shown.len(),
        effective_allow_inline,
    );
    rerender_inbox_notice(
        item,
        &inbox.with_persistence_error_clause(text),
        batch.len(),
        batch_wakes_a_cell(&batch),
        batch_covers_cell_done(&batch),
        batch_covers_bash_done(&batch),
        batch_delivers_agent_message(
            &batch,
            arrival_delivers_agent_message(item),
            inbox,
            &core_guard.inbox_shown_unaccepted,
        ),
    );
    item.preview = Some(preview);
    core_guard.inbox_shown_unaccepted = shown;
}

/// Clear `inbox_shown_unaccepted` when a turn settles without accepting an
/// inlined arrival row; if any cleared id is an agent message still waiting in
/// the durable inbox, re-enable `deliversAgentMessage` on queued arrival rows
/// so they are no longer stuck as background wakes.
pub(crate) fn clear_unaccepted_shown_inbox_items_locked(
    core_guard: &mut SessionCore,
    inbox: Option<&std::sync::Arc<pa_core::session_engine::inbox::SessionInbox>>,
) {
    let cleared = std::mem::take(&mut core_guard.inbox_shown_unaccepted);
    if cleared.is_empty() {
        return;
    }
    let Some(inbox) = inbox else {
        return;
    };
    let still_waiting_agent_message = inbox.waiting_messages().iter().any(|message| {
        message.class == pa_types::inbox_notice::INBOX_CLASS_AGENT_MESSAGE
            && cleared.contains(&message.id)
    });
    if !still_waiting_agent_message {
        return;
    }
    for item in core_guard
        .steering
        .iter_mut()
        .chain(core_guard.follow_up.iter_mut())
        .filter(|item| item.queue_key.as_deref() == Some(INBOX_ARRIVAL_QUEUE_KEY))
    {
        if let Some(details) = item
            .custom_message
            .as_mut()
            .and_then(|row| row.get_mut("details"))
            .and_then(Value::as_object_mut)
        {
            details.insert("deliversAgentMessage".to_string(), json!(true));
        }
    }
}

/// Withdraw the items the delivered arrival row showed, once its
/// transcript row is accepted; a queued reminder follows the drained count.
pub(crate) fn consume_shown_inbox_items_locked(
    core_guard: &mut SessionCore,
    arrivals: &pa_core::session_engine::inbox::InboxArrivals,
    inbox: &std::sync::Arc<pa_core::session_engine::inbox::SessionInbox>,
) {
    let shown = std::mem::take(&mut core_guard.inbox_shown_unaccepted);
    if shown.is_empty() {
        return;
    }
    inbox.remove_where(|message| shown.contains(&message.id));
    refresh_inbox_wake_rows_locked(core_guard, arrivals, inbox);
}

/// Re-render one queued inbox notice row's text: the queue's `message`
/// and the custom twin's `content` and `details.count` move together — a
/// stale twin would deliver an old count — while the twin's sender, class,
/// and admission timestamp keep the row's identity (the re-render only
/// re-syncs content). Returns whether the text changed.
// The four coverage bits re-render together with the row's text; they
// mirror `create_inbox_notice_row`'s render, one bit per covered batch
// fact.
#[allow(clippy::fn_params_excessive_bools)]
fn rerender_inbox_notice(
    item: &mut QueuedItem,
    text: &str,
    count: usize,
    wakes_cell: bool,
    covers_cell_done: bool,
    covers_bash_done: bool,
    delivers_agent_message: bool,
) -> bool {
    if item.message == text && arrival_delivers_agent_message(item) == delivers_agent_message {
        return false;
    }
    item.message = text.to_string();
    if let Some(row) = item.custom_message.as_mut() {
        if let Some(object) = row.as_object_mut() {
            object.insert("content".to_string(), json!(text));
            // The count, the wake eligibility, and the delivery bits
            // re-render with the row: a trimmed batch can lose (or keep)
            // its only wakeable input, and it keeps covering whatever cell
            // or bash completions remain.
            if let Some(details) = object.get_mut("details").and_then(Value::as_object_mut) {
                details.insert("count".to_string(), json!(count));
                details.insert("wakesCell".to_string(), json!(wakes_cell));
                details.insert(
                    "deliversAgentMessage".to_string(),
                    json!(delivers_agent_message),
                );
                details.insert("coversCellDone".to_string(), json!(covers_cell_done));
                details.insert("coversBashDone".to_string(), json!(covers_bash_done));
            }
        }
    }
    true
}

/// Withdraw one queued bash completion notice: the kernel read the finished
/// command's result through its handle (`bash.consumed`, fired by any read
/// of a finished handle inside a live cell — `poll()`, `output()`, `tail()`,
/// or an await; pids are reused, so the command disambiguates). The same
/// collection drains the notice's inbox message (the auto-read-on-collection
/// parity): the kernel already read the result, so the pushed bash-done must
/// not wait for an explicit `rlm.inbox.read()`, and the queued inbox rows
/// must not promise it.
pub(crate) fn withdraw_bash_completion_notice(
    recovery: &std::sync::Mutex<Option<WorkerRecoveryJournal>>,
    core: &Arc<Mutex<SessionCore>>,
    inbox: Option<(
        &std::sync::Arc<pa_core::session_engine::inbox::SessionInbox>,
        &pa_core::session_engine::inbox::InboxArrivals,
    )>,
    notice: &crate::engine::BashConsumedNotice,
    engine: Option<&dyn crate::engine::SessionEngine>,
) {
    // One critical section in the arrival admission's lock order (core
    // first, then the store, then the arrivals batch): the withdrawal and
    // any `admit_inbox_notice` run on separate host-request tasks, so
    // taking the batch before the core would deadlock the worker against
    // an admission holding both.
    let mut core_guard = core.lock().unwrap();
    // The captured store is re-checked under the slot's own mutex, inside
    // this critical section like the reminder's check: a replacement that
    // installed the next session's store must never lose its arrival and
    // reminder rows to the retired store's withdrawal (the retired ids
    // would trim the successor's batch and drop its wake rows, leaving its
    // pending messages without a wake). Engines without an inbox slot keep
    // the permissive default (they model no replacement).
    let inbox = match (engine, inbox) {
        (Some(engine), Some((store, arrivals))) => {
            engine.inbox_is_live(store).then_some((store, arrivals))
        }
        // The engine-less test path: no slot to validate against.
        (None, inbox @ Some(_)) => inbox,
        (_, None) => None,
    };
    // The direct-lane full-row withdrawal (the kill-switch lane): the
    // front-most match across the two lanes, never the whole set.
    let mut removed = false;
    let mut withdraw_one = |item: &QueuedItem| {
        if !removed && is_bash_completion_notice_for(item, notice) {
            removed = true;
            false
        } else {
            true
        }
    };
    core_guard.steering.retain(&mut withdraw_one);
    core_guard.follow_up.retain(withdraw_one);
    // The collected job's inbox message leaves the store like a read would
    // drain it; the reconciliation runs through the shared refresh, which
    // trims the covered batch against the LIVE waiting set and refills a
    // batch that arrived empty (a restored queue snapshot whose arrival row
    // comes back without its process-local batch), so a collected notice
    // never strands a surviving unread message's wake.
    let mut inbox_rows_changed = false;
    if let Some((inbox, arrivals)) = inbox {
        if !inbox
            .remove_where(|message| message.is_bash_completion(notice.pid, &notice.command))
            .is_empty()
        {
            inbox_rows_changed = refresh_inbox_wake_rows_locked(&mut core_guard, arrivals, inbox);
        }
    }

    // The idle-session progress note clears only once the lanes it
    // reported on are final (the sweep may have emptied them).
    if let Some(engine) = engine {
        clear_withdrawn_progress_note(&core_guard, engine);
    }
    drop(core_guard);
    if removed || inbox_rows_changed {
        // The withdrawal refreshes the verdict so a consumed notice cannot keep
        // busy=true promising a revive the withdrawn row would replay.
        checkpoint_queue_recovery(
            recovery,
            core,
            QueueCheckpoint::Settle {
                operation: "queue_purged",
            },
        );
    }
}

/// One drained inbox read swept the queue: `rlm.inbox.read` returned
/// every waiting message (the worker's installed read hook fires this
/// from the read's own host handler), so the queued wake rows that
/// promised them retract or re-render AT THE DRAIN — the covered batch
/// trims against the live store, an emptied batch drops the arrival row,
/// and a queued reminder follows the live count — and every rewritten
/// row re-syncs its custom twin. The progress-note clear and the
/// checkpoint follow the public read-hook seam's rules: the settled
/// verdict follows the lanes, so the swept rows cannot revive as
/// interrupted work. Returns whether any row changed.
pub(crate) fn withdraw_drained_inbox_notice(
    recovery: &std::sync::Mutex<Option<WorkerRecoveryJournal>>,
    core: &Arc<Mutex<SessionCore>>,
    arrivals: &pa_core::session_engine::inbox::InboxArrivals,
    inbox: &std::sync::Arc<pa_core::session_engine::inbox::SessionInbox>,
    engine: &dyn crate::engine::SessionEngine,
) -> bool {
    let changed = refresh_inbox_wake_rows(core, arrivals, inbox);
    // The idle-session progress note clears only once the lanes it
    // reported on are final (the sweep may have emptied them; the
    // clear re-checks the lanes under its own lock, so a racing
    // admission's fresh row keeps the note).
    {
        let core_guard = core.lock().unwrap();
        clear_withdrawn_progress_note(&core_guard, engine);
    }
    if changed {
        // The sweep refreshes the verdict so the swept rows cannot keep
        // busy=true promising a revive the withdrawal removed.
        checkpoint_queue_recovery(
            recovery,
            core,
            QueueCheckpoint::Settle {
                operation: "queue_mutated",
            },
        );
    }
    changed
}
