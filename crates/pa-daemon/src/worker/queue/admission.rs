use super::super::inbox_router::{notice_text_for_route, wake_delay};
use super::super::{
    Arc, EventPump, Mutex, Result, SessionCore, WorkerRecoveryJournal, AUTONOMOUS_QUEUE_KEY,
};
use super::mechanics::{checkpoint_queue_recovery, enqueue_priority};
use super::row_classifiers::{
    arrival_delivers_agent_message, batch_covers_bash_done, batch_covers_cell_done,
    batch_delivers_agent_message, batch_wakes_a_cell,
};
use super::types::{
    Lane, QueueCheckpoint, QueuePriority, QueuedItem, TurnPolicy, INBOX_ARRIVAL_QUEUE_KEY,
    INBOX_REMINDER_QUEUE_KEY, KERNEL_NOTICE_QUEUE_KEY,
};

/// Admit one held autonomous continuation through the follow-up lane:
/// the item runs as its own queue item after the current run settles.
pub(crate) fn admit_autonomous_follow_up(
    recovery: &std::sync::Mutex<Option<WorkerRecoveryJournal>>,
    core: &Arc<Mutex<SessionCore>>,
    work_notify: &Arc<super::super::WorkNotify>,
    text: String,
) {
    {
        let mut core = core.lock().unwrap();
        core.follow_up.push_back(QueuedItem {
            priority: QueuePriority::Background,
            preview: None,
            message: text,
            custom_message: None,
            agent_message: None,
            queue_key: Some(AUTONOMOUS_QUEUE_KEY.to_string()),
            admission_id: None,
            images: Vec::new(),
            done: None,
            queue_visible: false,
            policy: TurnPolicy::Injected,
            forced_batch: false,
        });
    }
    // The admission checkpoint: a continuation admitted while idle is undelivered
    // live work the journal must prove (a kill before the settle would park it).
    checkpoint_queue_recovery(
        recovery,
        core,
        QueueCheckpoint::Admitted {
            operation: "follow_up_queued",
        },
    );
    work_notify.notify_one();
}

pub(crate) fn admit_goal_follow_up(
    recovery: &std::sync::Mutex<Option<WorkerRecoveryJournal>>,
    core: &Arc<Mutex<SessionCore>>,
    events: &Arc<EventPump>,
    work_notify: &Arc<super::super::WorkNotify>,
    work: crate::engine::GoalTurnEndWork,
) {
    let (lane, follow_up) = match work {
        crate::engine::GoalTurnEndWork::BudgetLimitSteer(follow_up) => (Lane::Steering, follow_up),
        crate::engine::GoalTurnEndWork::Continuation(follow_up) => (Lane::FollowUp, follow_up),
    };
    if let Some(goal) = &follow_up.goal_update {
        super::super::persist_and_emit_goal_update(core, events, goal);
    }
    {
        let mut core = core.lock().unwrap();
        let item = QueuedItem {
            priority: QueuePriority::Background,
            preview: None,
            message: follow_up.request.message,
            custom_message: follow_up.request.custom_message,
            agent_message: None,
            queue_key: None,
            admission_id: None,
            images: follow_up.request.images,
            done: None,
            queue_visible: false,
            policy: TurnPolicy::Injected,
            forced_batch: false,
        };
        match lane {
            Lane::Steering => enqueue_priority(&mut core.steering, item),
            Lane::FollowUp => enqueue_priority(&mut core.follow_up, item),
        }
    }
    // The admission checkpoint: same idle-admission gap as the
    // autonomous continuation above.
    checkpoint_queue_recovery(
        recovery,
        core,
        QueueCheckpoint::Admitted {
            operation: match lane {
                Lane::Steering => "steer_queued",
                Lane::FollowUp => "follow_up_queued",
            },
        },
    );
    // The runner re-checks the queue at its loop head, so the minted
    // turn runs as the next admitted turn.
    work_notify.notify_one();
}

/// Admit one kernel notice (a detached bash completion or a factory run
/// milestone): the row queues on the steering lane (busy sessions keep a
/// visible steer row, idle sessions wake into it); a crash before the
/// delivery revives with the row replaying.
pub(crate) fn admit_kernel_notice(
    recovery: &std::sync::Mutex<Option<WorkerRecoveryJournal>>,
    core: &Arc<Mutex<SessionCore>>,
    work_notify: &Arc<super::super::WorkNotify>,
    notice: crate::engine::KernelNotice,
    session_is_closed: impl Fn() -> bool,
) {
    let crate::engine::KernelNotice { row, preview_label } = notice;
    // Block rows (a rich cell completion) keep a readable text preview for
    // the queue strip while the custom row carries the actual blocks.
    let content = row.content.text();
    // The busy sample and the push share ONE critical section: a turn starting
    // between them would queue an invisible row for a busy session.
    let mut core_guard = core.lock().unwrap();
    // A notice that raced past the sink's first check is refused here or wiped
    // by the close's clear — never a completion turn for a closed session.
    if session_is_closed() {
        return;
    }
    let (policy, queue_visible) = if core_guard.busy {
        (TurnPolicy::Queued, true)
    } else {
        (TurnPolicy::Injected, false)
    };
    {
        core_guard.steering.push_back(QueuedItem {
            priority: QueuePriority::Background,
            // The queue strip's labeled preview (TS `previewLabel`).
            preview: Some(format!("{preview_label}: {content}")),
            message: content,
            custom_message: Some(crate::session_commands::custom_message_value(&row)),
            agent_message: None,
            queue_key: Some(KERNEL_NOTICE_QUEUE_KEY.to_string()),
            admission_id: None,
            images: Vec::new(),
            done: None,
            queue_visible,
            policy,
            forced_batch: false,
        });
    }
    // The checkpoint re-locks the core (documented order: recovery lock
    // first), so the admission's guard must release first.
    drop(core_guard);
    // The busy-evidence checkpoint: the notice is undelivered live
    // work until its turn settles.
    checkpoint_queue_recovery(
        recovery,
        core,
        QueueCheckpoint::Admitted {
            operation: "steer_queued",
        },
    );
    work_notify.notify_one();
}

/// Admit one inbox arrival (the daemon's inbox routing of a
/// `bash.completed`, `factory.progress`, or agent-message notice): the
/// message lands in the session's durable inbox and ONE short steering
/// notice wakes the agent. Arrivals inside one busy window coalesce:
/// while a notice row is still queued, a later arrival extends and
/// replaces it (the batch the queued row covers); the delivered row
/// leaves the queue, so the next arrival starts a fresh batch. The
/// notice rides the lane the arrival requested (agent messages honor
/// their delivery mode; notices ride steering), never demoting a
/// queued steering notice to follow-up, and a replacement clears the
/// key from both lanes first, so a batch never splits.
#[allow(clippy::too_many_arguments)] // the admission's gates and seams ride as separate handles (lock-order reasons)
pub(crate) fn admit_inbox_notice(
    recovery: &std::sync::Mutex<Option<WorkerRecoveryJournal>>,
    core: &Arc<Mutex<SessionCore>>,
    work_notify: &Arc<super::super::WorkNotify>,
    inbox: &std::sync::Arc<pa_core::session_engine::inbox::SessionInbox>,
    arrivals: &pa_core::session_engine::inbox::InboxArrivals,
    notice: pa_core::session_engine::inbox::InboxNotice,
    lane: Lane,
    session_is_closed: impl Fn() -> bool,
    engine: Option<&crate::agent_engine::AgentSessionEngine>,
) -> Result<bool, String> {
    // Read before the lock: the settings lookup touches the disk.
    let wake_delay = wake_delay(&notice, engine);
    let allow_inline = engine.is_none_or(crate::agent_inbox::record_arrival_allow_inline);
    // The busy sample, the batch, and the push share ONE critical
    // section, like the notice admission below: a turn starting between
    // them would queue an invisible row for a busy session. The guard
    // drops with this statement: the checkpoint re-locks the core.
    let queued = admit_inbox_notice_locked_with_route(
        &mut core.lock().unwrap(),
        inbox,
        arrivals,
        notice,
        wake_delay,
        allow_inline,
        lane,
        session_is_closed,
        engine,
    )?;
    // The busy-evidence checkpoint: the notice is undelivered live
    // work until its turn settles.
    checkpoint_queue_recovery(
        recovery,
        core,
        QueueCheckpoint::Admitted {
            operation: "steer_queued",
        },
    );
    // The runner decides when the row starts a turn (the row's due time,
    // `SessionCore::inbox_wake_hold`); an arrival may have moved it closer.
    work_notify.notify_one();
    Ok(queued)
}

/// [`admit_inbox_notice`] over an already locked core, without the
/// checkpoint and wake (the checkpoint re-locks the core, so the caller
/// runs both after releasing its guard): the heartbeat route holds the
/// lock across its live-job check and withdrawal. `wake_delay` is the
/// arrival's [`wake_delay`], read before the caller took the lock.
#[allow(clippy::too_many_arguments)] // the wrapper's seams minus the lock-order handles
pub(crate) fn admit_inbox_notice_locked_with_route(
    core_guard: &mut SessionCore,
    inbox: &std::sync::Arc<pa_core::session_engine::inbox::SessionInbox>,
    arrivals: &pa_core::session_engine::inbox::InboxArrivals,
    notice: pa_core::session_engine::inbox::InboxNotice,
    wake_delay: std::time::Duration,
    allow_inline: bool,
    lane: Lane,
    session_is_closed: impl Fn() -> bool,
    engine: Option<&crate::agent_engine::AgentSessionEngine>,
) -> Result<bool, String> {
    // A notice that raced past the sink's first check is refused here
    // (the close's clear wipes the lanes); its message already made the
    // journal durable, which is honest — it did arrive.
    if session_is_closed() {
        return Err("Target session is closed".to_string());
    }
    // The append is atomic with the session swap: the route-fetched store
    // is identity-checked under the slot's own mutex (push_to_live_inbox),
    // so a `create` replacement that retired it — or a closed-session
    // retire that cleared it — refuses here; a delivery never succeeds
    // against a store the replacement cannot read.
    let now = pa_core::autonomous::now_millis();
    let message = match engine {
        Some(engine) => engine.push_to_live_inbox(inbox, notice, now)?,
        None => inbox.try_push(notice, now)?,
    };
    // The admission's own busy sample: the receipt's `deliveryStatus`
    // follows THIS read (one critical section), never an earlier sample
    // taken outside the lock.
    let queued = core_guard.busy;
    let (policy, queue_visible) = if queued {
        (TurnPolicy::Queued, true)
    } else {
        (TurnPolicy::Injected, false)
    };
    {
        let mut arrivals = arrivals.lock().unwrap();
        // A queued notice row covers its arrivals until it delivers; no
        // row means the last notice already delivered (or was cleared).
        let coalescing = core_guard
            .steering
            .iter()
            .chain(core_guard.follow_up.iter())
            .any(|item| item.queue_key.as_deref() == Some(INBOX_ARRIVAL_QUEUE_KEY));
        // The replaced row's own delivery bit: a coalescing arrival
        // keeps surfacing an agent message the earlier batch held while
        // it still waits (a restart restores the row without its batch,
        // so the carryover keeps the recovered classification alive).
        let replaced_delivers = coalescing
            && core_guard
                .steering
                .iter()
                .chain(core_guard.follow_up.iter())
                .find(|item| item.queue_key.as_deref() == Some(INBOX_ARRIVAL_QUEUE_KEY))
                .is_some_and(arrival_delivers_agent_message);
        if !coalescing {
            arrivals.clear();
            core_guard.inbox_batch_allow_inline = true;
        }
        if !allow_inline {
            core_guard.inbox_batch_allow_inline = false;
        }
        let batch_allow_inline = allow_inline && core_guard.inbox_batch_allow_inline;
        // Rules 2 and 4: the row's due time is the earliest of its
        // arrivals' own, so a waking arrival flushes held successes.
        let due = tokio::time::Instant::now() + wake_delay;
        core_guard.inbox_wake_due = Some(match core_guard.inbox_wake_due {
            Some(earlier) if coalescing => earlier.min(due),
            _ => due,
        });
        arrivals.push(message);
        // The wake eligibility and the cell-delivery bit, derived once at
        // the row render: only a batch that contains something besides
        // bare cell completions can end a running cell's wait (a
        // cell-done-only arrival waits for its own turn boundary), and a
        // batch that contains a cell completion is that cell's pending
        // delivery. Both bits ride the row; a later cell's wake predicate
        // reads one, the quiescence observation reads the other.
        let wakes_cell = batch_wakes_a_cell(&arrivals);
        let covers_cell_done = batch_covers_cell_done(&arrivals);
        let covers_bash_done = batch_covers_bash_done(&arrivals);
        let delivers_agent_message = batch_delivers_agent_message(
            &arrivals,
            replaced_delivers,
            inbox,
            &core_guard.inbox_shown_unaccepted,
        );
        let (preview, text) = notice_text_for_route(&arrivals, inbox.len(), batch_allow_inline);
        // A follow-up arrival never demotes a queued steering notice: the
        // batch keeps the most urgent lane it has already ridden.
        let queued_steering = core_guard
            .steering
            .iter()
            .any(|item| item.queue_key.as_deref() == Some(INBOX_ARRIVAL_QUEUE_KEY));
        let lane = if queued_steering {
            Lane::Steering
        } else {
            lane
        };
        // The journal-failure clause: a memory-only inbox says so in the
        // notice that wakes (the degradation is agent-visible, not just
        // a daemon-log line).
        let text = inbox.with_persistence_error_clause(text);
        // The custom twin rides the turn: the notice delivers as the
        // inbox system's attributed custom row (never typed as user
        // input), its content the model-visible notice text.
        let custom_message = pa_core::session_engine::inbox::create_inbox_notice_row(
            &text,
            pa_types::inbox_notice::INBOX_NOTICE_CLASS_ARRIVAL,
            arrivals.len(),
            wakes_cell,
            covers_cell_done,
            covers_bash_done,
            delivers_agent_message,
            now,
        );
        // The replacement pattern the scheduler's queue keys use: the
        // fresh row replaces the coalesced one instead of stacking.
        core_guard
            .steering
            .retain(|item| item.queue_key.as_deref() != Some(INBOX_ARRIVAL_QUEUE_KEY));
        core_guard
            .follow_up
            .retain(|item| item.queue_key.as_deref() != Some(INBOX_ARRIVAL_QUEUE_KEY));
        let lane_queue = match lane {
            Lane::Steering => &mut core_guard.steering,
            Lane::FollowUp => &mut core_guard.follow_up,
        };
        lane_queue.push_back(QueuedItem {
            priority: QueuePriority::Background,
            preview: Some(preview),
            message: text,
            custom_message: Some(custom_message),
            agent_message: None,
            queue_key: Some(INBOX_ARRIVAL_QUEUE_KEY.to_string()),
            admission_id: None,
            images: Vec::new(),
            done: None,
            queue_visible,
            policy,
            forced_batch: false,
        });
    }
    Ok(queued)
}

/// Admit one periodic unread reminder: while the inbox stays non-empty,
/// a steering row repeats the waiting count (the reminderIntervalMs
/// cycle in `agent_inbox.rs`); an empty inbox admits nothing. The count,
/// the render, and the push share ONE `SessionCore` critical section — the
/// drain sweep's lock order (core first, then the store), like the
/// arrival admission — so a reminder racing a draining `rlm.inbox.read`
/// either enqueues ahead of the read's sweep (its row drops with the
/// rest) or counts the emptied store and admits nothing: a dead count
/// never queues. The queue key keeps one row — a later reminder replaces
/// the queued one on either lane (the daemon refuses a replace of any row
/// that carries the custom twin, so a live mutation never moves one
/// across lanes: only a journal written before the upgrade can hold a
/// reminder on the follow-up lane). Returns whether a reminder row was
/// queued.
pub(crate) fn admit_inbox_reminder(
    recovery: &std::sync::Mutex<Option<WorkerRecoveryJournal>>,
    core: &Arc<Mutex<SessionCore>>,
    work_notify: &Arc<super::super::WorkNotify>,
    inbox: &std::sync::Arc<pa_core::session_engine::inbox::SessionInbox>,
    session_is_closed: impl Fn() -> bool,
    engine: Option<&crate::agent_engine::AgentSessionEngine>,
) -> bool {
    let mut core_guard = core.lock().unwrap();
    if session_is_closed() {
        return false;
    }
    // The captured store is re-checked under the slot's own mutex: a
    // replacement that installed the next session's store must never wake
    // with the retired session's count.
    if let Some(engine) = engine {
        if !engine.is_live_inbox(inbox) {
            return false;
        }
    }
    // The count re-samples under the core lock: a concurrent drain and
    // its wake-row refresh may have emptied the store since the cycle
    // sampled it, and a reminder for nothing must not queue.
    let count = inbox.len();
    // The test-only scheduler gate INSIDE the critical section, after
    // the count: a probe pauses the reminder thread here — its count
    // snapshotted, the core lock held — across a concurrent drain, to
    // pin the count-and-push serialization (the gate changes no
    // payload, count, lock, or state).
    #[cfg(test)]
    super::super::inbox_queue_tests::pause_inbox_reminder_after_count(core);
    if count == 0 {
        return false;
    }
    let now = pa_core::autonomous::now_millis();
    let message =
        inbox.with_persistence_error_clause(pa_core::session_engine::inbox::reminder_notice(count));
    // The custom twin rides the turn: the reminder delivers as the inbox
    // system's attributed custom row, its content the model-visible text.
    // An admitted reminder stays wakeable input for a running cell; it
    // repeats a count, so it is nobody's pending cell delivery.
    let custom_message = pa_core::session_engine::inbox::create_inbox_notice_row(
        &message,
        pa_types::inbox_notice::INBOX_NOTICE_CLASS_REMINDER,
        count,
        true,
        false,
        false,
        // The reminder's wake classification reads the live inbox (its
        // coverage is the whole waiting set), never this bit.
        false,
        now,
    );
    let (policy, queue_visible) = if core_guard.busy {
        (TurnPolicy::Queued, true)
    } else {
        (TurnPolicy::Injected, false)
    };
    {
        core_guard
            .steering
            .retain(|item| item.queue_key.as_deref() != Some(INBOX_REMINDER_QUEUE_KEY));
        core_guard
            .follow_up
            .retain(|item| item.queue_key.as_deref() != Some(INBOX_REMINDER_QUEUE_KEY));
        core_guard.steering.push_back(QueuedItem {
            priority: QueuePriority::Background,
            preview: Some("Inbox reminder".to_string()),
            message,
            custom_message: Some(custom_message),
            agent_message: None,
            queue_key: Some(INBOX_REMINDER_QUEUE_KEY.to_string()),
            admission_id: None,
            images: Vec::new(),
            done: None,
            queue_visible,
            policy,
            forced_batch: false,
        });
    }
    drop(core_guard);
    checkpoint_queue_recovery(
        recovery,
        core,
        QueueCheckpoint::Admitted {
            operation: "steer_queued",
        },
    );
    work_notify.notify_one();
    true
}

#[cfg(test)]
mod autonomous_wakeup_tests {
    use super::admit_autonomous_follow_up;
    use crate::worker::session_core::SessionCore;
    use crate::worker::WorkNotify;
    use pa_core::kernel::cell_wake::CellWake;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::{Arc, Mutex};
    use std::task::{Context, Poll, Waker};

    #[test]
    fn admit_autonomous_follow_up_stores_a_wakeup_permit_for_an_unparked_runner() {
        let recovery = Mutex::new(None);
        let core = Arc::new(Mutex::new(SessionCore::test_core(None, "/tmp".to_string())));
        let work_notify = Arc::new(WorkNotify::new(Arc::new(CellWake::new())));

        admit_autonomous_follow_up(&recovery, &core, &work_notify, "keep going".to_string());

        let mut notified = Box::pin(work_notify.notified());
        let mut cx = Context::from_waker(Waker::noop());
        assert_eq!(
            Pin::new(&mut notified).poll(&mut cx),
            Poll::Ready(()),
            "notify_one() must store a permit when the runner is not yet parked on notified()"
        );
    }
}
