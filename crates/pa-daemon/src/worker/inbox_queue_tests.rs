//! The inbox routing's queue tests: an arrival lands one short steering
//! notice (the message in the durable store), busy-window arrivals
//! coalesce into one queued row, a delivered row frees the next batch,
//! and the periodic reminder repeats while the inbox stays unread.
use super::queue::{refresh_inbox_wake_rows, INBOX_ARRIVAL_QUEUE_KEY, INBOX_REMINDER_QUEUE_KEY};
use super::*;
use pa_core::session_engine::inbox::SessionInbox;

fn worker_with_journal() -> Arc<Worker> {
    let dir = std::env::temp_dir().join(format!("pa-worker-inbox-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let config = WorkerConfig {
        socket_path: dir.join("worker.sock"),
        supervisor_socket_path: PathBuf::new(),
        token: "token".to_string(),
        worker_instance_id: String::new(),
        active_session_id: "target-session".to_string(),
        agent_dir: dir.join("agent"),
        recovery_journal_path: dir.join("recovery.jsonl"),
        telemetry_disabled: None,
        script: Some(json!({ "responses": ["ack"] })),
    };
    let worker = Arc::new(Worker::new(config, None));
    *worker.recovery.lock().unwrap() =
        Some(WorkerRecoveryJournal::open(&worker.config.recovery_journal_path).unwrap());
    worker
}

fn inbox_notice(class: &'static str, text: &str) -> pa_core::session_engine::inbox::InboxNotice {
    pa_core::session_engine::inbox::InboxNotice {
        class,
        sender: Some(format!("sender-{class}")),
        text: text.to_string(),
        meta: serde_json::from_value(serde_json::json!({ "text": text })).unwrap(),
    }
}

/// One bash-done arrival with the meta the withdrawal matches (the
/// command's pid and command disambiguate the completion).
fn bash_done_notice(pid: u32, command: &str) -> pa_core::session_engine::inbox::InboxNotice {
    pa_core::session_engine::inbox::InboxNotice {
        class: pa_types::inbox_notice::INBOX_CLASS_BASH_DONE,
        sender: None,
        text: format!("[bash-done pid:{pid} exit:0]"),
        meta: serde_json::from_value(
            serde_json::json!({ "pid": pid, "command": command, "exitCode": 0 }),
        )
        .unwrap(),
    }
}

/// One test's routing state: a journal-backed worker core plus a fresh
/// inbox store (the session dir the worker's journal lives under).
pub(super) type InboxRoutingState = (
    Arc<Worker>,
    Arc<SessionInbox>,
    Arc<Mutex<Vec<pa_core::session_engine::inbox::InboxMessage>>>,
    Arc<crate::worker::WorkNotify>,
);

pub(super) fn routing_state() -> InboxRoutingState {
    let worker = worker_with_journal();
    let session_dir = worker
        .config
        .recovery_journal_path
        .parent()
        .unwrap()
        .to_path_buf();
    let notify = Arc::new(crate::worker::WorkNotify::new(Arc::default()));
    (
        worker,
        Arc::new(pa_core::session_engine::inbox::SessionInbox::open(Some(
            &session_dir,
        ))),
        Arc::new(Mutex::new(Vec::new())),
        notify,
    )
}

pub(super) fn steering_rows(worker: &Worker) -> Vec<(String, Option<String>, bool)> {
    worker
        .core
        .lock()
        .unwrap()
        .steering
        .iter()
        .map(|item| {
            (
                item.message.clone(),
                item.preview.clone(),
                item.queue_visible,
            )
        })
        .collect()
}

/// An idle session's arrival: the message lands in the store, one
/// invisible injected notice row queues on the steering lane.
#[tokio::test]
async fn an_idle_arrival_queues_one_short_notice_and_keeps_the_message() {
    let (worker, inbox, arrivals, notify) = routing_state();
    worker.dispatch("clear_queue", &json!({})).await;
    let _ = admit_inbox_notice(
        &worker.recovery,
        &worker.core,
        &notify,
        &inbox,
        &arrivals,
        inbox_notice(
            pa_types::inbox_notice::INBOX_CLASS_BASH_DONE,
            "[bash-done pid:4321 exit:0]",
        ),
        Lane::Steering,
        || false,
        None,
    );
    let rows = steering_rows(&worker);
    assert_eq!(rows.len(), 1, "exactly one notice row: {rows:?}");
    let (message, preview, visible) = &rows[0];
    assert!(
        message.starts_with("<harness_notice kind=\"inbox\" ")
            && message.contains("1 new message (bash-done)"),
        "the short notice steers: {message}"
    );
    assert!(message.contains("rlm.inbox.read()"));
    assert!(message.contains("total waiting: 1"));
    assert_eq!(preview.as_deref(), Some("Inbox: 1 new message (bash-done)"));
    assert!(!visible, "an idle wake is an invisible injected turn");
    let (queue_key, custom_message) = {
        let core = worker.core.lock().unwrap();
        let item = core.steering.front().expect("the notice row queued");
        (item.queue_key.clone(), item.custom_message.clone())
    };
    assert_eq!(
        queue_key.as_deref(),
        Some(INBOX_ARRIVAL_QUEUE_KEY),
        "the notice row carries the coalescing key: {queue_key:?}"
    );
    // THE CUSTOM TWIN: the notice rides as the inbox system's attributed
    // custom row — never a plain user message — its content the
    // model-visible notice text, byte-identical (the class the TUI renders
    // as its own row). Whole-object equality against the builder: every
    // field at once, no extra keys, the admission timestamp read back.
    let (_, expected_text) = super::inbox_router::notice_text(&arrivals.lock().unwrap(), 1);
    let row = custom_message
        .as_ref()
        .expect("the notice row carries its custom twin");
    let admitted_at = row["timestamp"]
        .as_u64()
        .expect("the twin carries the admission timestamp");
    assert_eq!(
        row,
        &pa_core::session_engine::inbox::create_inbox_notice_row(
            &expected_text,
            pa_types::inbox_notice::INBOX_NOTICE_CLASS_ARRIVAL,
            1,
            true,
            false,
            true,
            false,
            admitted_at,
        ),
        "the arrival twin is exactly the builder's row"
    );
    assert_eq!(
        message, &expected_text,
        "the turn's model-visible text is the notice text"
    );
    let (count, _, classes) = inbox.count();
    assert_eq!(count, 1);
    assert_eq!(classes[pa_types::inbox_notice::INBOX_CLASS_BASH_DONE], 1);
    // The arrival is journal busy evidence.
    assert!(
        WorkerRecoveryJournal::read_interrupted(&worker.config.recovery_journal_path),
        "the notice admission is live work"
    );
    let _ = std::fs::remove_dir_all(worker.config.socket_path.parent().unwrap());
}

/// Busy-window arrivals coalesce: while a notice row stays queued, a
/// later arrival replaces it with one row covering the whole batch.
#[tokio::test]
async fn busy_window_arrivals_coalesce_into_one_queued_row() {
    let (worker, inbox, arrivals, notify) = routing_state();
    worker.dispatch("clear_queue", &json!({})).await;
    worker.core.lock().unwrap().busy = true;
    let _ = admit_inbox_notice(
        &worker.recovery,
        &worker.core,
        &notify,
        &inbox,
        &arrivals,
        inbox_notice(pa_types::inbox_notice::INBOX_CLASS_BASH_DONE, "first"),
        Lane::Steering,
        || false,
        None,
    );
    let _ = admit_inbox_notice(
        &worker.recovery,
        &worker.core,
        &notify,
        &inbox,
        &arrivals,
        inbox_notice(
            pa_types::inbox_notice::INBOX_CLASS_FACTORY_PROGRESS,
            "second",
        ),
        Lane::Steering,
        || false,
        None,
    );
    let _ = admit_inbox_notice(
        &worker.recovery,
        &worker.core,
        &notify,
        &inbox,
        &arrivals,
        inbox_notice(pa_types::inbox_notice::INBOX_CLASS_BASH_DONE, "third"),
        Lane::Steering,
        || false,
        None,
    );
    let rows = steering_rows(&worker);
    assert_eq!(rows.len(), 1, "one coalesced row, not three: {rows:?}");
    let (message, _preview, visible) = &rows[0];
    assert!(visible, "a busy session keeps a visible queued row");
    assert!(
        message.contains("3 new messages")
            && message.contains("2 bash-done, 1 factory-progress")
            && message.contains("total waiting: 3"),
        "the row covers the whole busy window: {message}"
    );
    assert_eq!(inbox.count().0, 3);
    let _ = std::fs::remove_dir_all(worker.config.socket_path.parent().unwrap());
}

/// A delivered notice row frees the batch: the next arrival starts a
/// fresh one instead of growing the old window.
#[tokio::test]
async fn a_delivered_row_starts_a_fresh_batch() {
    let (worker, inbox, arrivals, notify) = routing_state();
    worker.dispatch("clear_queue", &json!({})).await;
    let _ = admit_inbox_notice(
        &worker.recovery,
        &worker.core,
        &notify,
        &inbox,
        &arrivals,
        inbox_notice(pa_types::inbox_notice::INBOX_CLASS_BASH_DONE, "first"),
        Lane::Steering,
        || false,
        None,
    );
    // The delivery: the turn runner pops the row off the lane.
    let delivered = worker.core.lock().unwrap().steering.pop_front();
    assert!(delivered.is_some());
    let _ = admit_inbox_notice(
        &worker.recovery,
        &worker.core,
        &notify,
        &inbox,
        &arrivals,
        inbox_notice(
            pa_types::inbox_notice::INBOX_CLASS_FACTORY_PROGRESS,
            "second",
        ),
        Lane::Steering,
        || false,
        None,
    );
    let rows = steering_rows(&worker);
    assert_eq!(rows.len(), 1, "a fresh row queued: {rows:?}");
    let (message, _, _) = &rows[0];
    assert!(
        message.contains("1 new message (factory-progress)"),
        "the fresh batch names only the new arrival: {message}"
    );
    assert!(
        message.contains("total waiting: 2"),
        "the total still counts every unread message: {message}"
    );
    let _ = std::fs::remove_dir_all(worker.config.socket_path.parent().unwrap());
}

/// The reminder: an empty inbox admits nothing, an unread inbox steers
/// one reminder row, and a later reminder replaces the queued one.
#[tokio::test]
async fn the_reminder_repeats_while_the_inbox_stays_unread() {
    let (worker, inbox, _arrivals, notify) = routing_state();
    worker.dispatch("clear_queue", &json!({})).await;
    // The admission verdict gates the reminder's cell wake: a cycle that
    // queues nothing must not end a running cell's wait.
    assert!(
        !admit_inbox_reminder(
            &worker.recovery,
            &worker.core,
            &notify,
            &inbox,
            || false,
            None,
        ),
        "an empty inbox admits no reminder"
    );
    assert!(
        steering_rows(&worker).is_empty(),
        "an empty inbox never reminds"
    );
    inbox.push(
        inbox_notice(pa_types::inbox_notice::INBOX_CLASS_BASH_DONE, "waiting"),
        1_000,
    );
    assert!(admit_inbox_reminder(
        &worker.recovery,
        &worker.core,
        &notify,
        &inbox,
        || false,
        None,
    ));
    admit_inbox_reminder(
        &worker.recovery,
        &worker.core,
        &notify,
        &inbox,
        || false,
        None,
    );
    let rows = steering_rows(&worker);
    assert_eq!(rows.len(), 1, "one reminder row, replaced: {rows:?}");
    let (message, _, _) = &rows[0];
    assert!(
        message.starts_with("<harness_notice kind=\"inbox_reminder\">1 message still waiting"),
        "the reminder repeats the waiting count: {message}"
    );
    assert!(message.contains("rlm.inbox.read()"));
    let (queue_key, custom_message) = {
        let core = worker.core.lock().unwrap();
        let item = core.steering.front().expect("the reminder row queued");
        (item.queue_key.clone(), item.custom_message.clone())
    };
    assert_eq!(
        queue_key.as_deref(),
        Some("inbox:reminder"),
        "the reminder carries its coalescing key: {queue_key:?}"
    );
    // The reminder's custom twin: the same inbox-notice row, class
    // `reminder`, its content the model-visible reminder text —
    // whole-object equality against the builder, the admission
    // timestamp read back.
    let row = custom_message
        .as_ref()
        .expect("the reminder row carries its custom twin");
    let admitted_at = row["timestamp"]
        .as_u64()
        .expect("the twin carries the admission timestamp");
    assert_eq!(
        row,
        &pa_core::session_engine::inbox::create_inbox_notice_row(
            message,
            pa_types::inbox_notice::INBOX_NOTICE_CLASS_REMINDER,
            1,
            true,
            false,
            false,
            false,
            admitted_at,
        ),
        "the reminder twin is exactly the builder's row"
    );
    let _ = std::fs::remove_dir_all(worker.config.socket_path.parent().unwrap());
}

/// A read that drains the store withdraws the queued wake rows AT THE
/// DRAIN (`rlm.inbox.read` fires the queue sweep inside the cell): the
/// arrival's turn read everything, so a reminder left behind the same
/// busy window carries a dead count and never wakes. An unread store
/// keeps the queued rows — the sweep is the emptied-store rule, never an
/// unconditional one — and the withdrawal checkpoints the lanes so the
/// swept rows cannot revive as interrupted work.
#[tokio::test]
async fn a_drained_read_withdraws_its_queued_wake_rows() {
    let (worker, inbox, arrivals, notify) = routing_state();
    worker.dispatch("clear_queue", &json!({})).await;
    worker.core.lock().unwrap().busy = true;
    let _ = admit_inbox_notice(
        &worker.recovery,
        &worker.core,
        &notify,
        &inbox,
        &arrivals,
        bash_done_notice(4321, "sleep 1"),
        Lane::Steering,
        || false,
        None,
    );
    admit_inbox_reminder(
        &worker.recovery,
        &worker.core,
        &notify,
        &inbox,
        || false,
        None,
    );
    assert_eq!(
        steering_rows(&worker).len(),
        2,
        "the arrival row and the reminder row queue behind the busy turn"
    );
    // The turn's cell called rlm.inbox.read(): the store drains and the
    // drain seam (the kernel host handler) fires the sweep.
    let drained = inbox.read(&pa_core::session_engine::inbox::InboxReadFilter::default());
    assert_eq!(drained.len(), 1, "the read drained the waiting message");
    withdraw_drained_inbox_notice(
        &worker.recovery,
        &worker.core,
        &arrivals,
        &inbox,
        worker.engine.as_ref(),
    );
    assert!(
        steering_rows(&worker).is_empty(),
        "the arrival row and the stale reminder both withdrew at the drain"
    );
    // The durable side: the recovery snapshot lost the swept rows while
    // the turn still runs (mid-turn the busy verdict stays true — the
    // turn IS live work — but a crash must revive no stale wake row).
    let (steering, follow_up, _) = WorkerRecoveryJournal::read_queue_snapshot(
        &worker.config.recovery_journal_path,
        "target-session",
    )
    .unwrap()
    .expect("the sweep checkpointed its snapshot");
    assert!(
        steering.is_empty() && follow_up.is_empty(),
        "the swept rows left the durable snapshot: {steering:?} {follow_up:?}"
    );
    // Control: an unread store keeps the queued rows — the sweep is the
    // emptied-store rule, never an unconditional one.
    inbox.push(
        inbox_notice(
            pa_types::inbox_notice::INBOX_CLASS_BASH_DONE,
            "freshly waiting",
        ),
        pa_core::autonomous::now_millis(),
    );
    admit_inbox_reminder(
        &worker.recovery,
        &worker.core,
        &notify,
        &inbox,
        || false,
        None,
    );
    assert_eq!(
        steering_rows(&worker).len(),
        1,
        "the unread reminder row stays queued"
    );
    withdraw_drained_inbox_notice(
        &worker.recovery,
        &worker.core,
        &arrivals,
        &inbox,
        worker.engine.as_ref(),
    );
    assert_eq!(
        steering_rows(&worker).len(),
        1,
        "the sweep never withdraws an unread store's rows"
    );
    let _ = std::fs::remove_dir_all(worker.config.socket_path.parent().unwrap());
}

/// THE DRAIN-WINDOW PIN: an arrival landing between the read's drain and
/// its sweep (the store drain runs outside the core lock, the sweep
/// takes it) refills the store — the sweep must never leave the queued
/// reminder at its pre-read count. The live count re-renders the queued
/// reminder row, its custom twin, and the durable snapshot (the
/// consumed-bash withdrawal's `count > 0` rule); the racing arrival's
/// own row stays queued.
#[tokio::test]
async fn a_refill_inside_the_drain_window_rerenders_the_queued_reminder() {
    const SENTINEL_TIMESTAMP: u64 = 1;
    let (worker, inbox, arrivals, notify) = routing_state();
    worker.dispatch("clear_queue", &json!({})).await;
    worker.core.lock().unwrap().busy = true;
    let _ = admit_inbox_notice(
        &worker.recovery,
        &worker.core,
        &notify,
        &inbox,
        &arrivals,
        bash_done_notice(4321, "job one"),
        Lane::Steering,
        || false,
        None,
    );
    let _ = admit_inbox_notice(
        &worker.recovery,
        &worker.core,
        &notify,
        &inbox,
        &arrivals,
        bash_done_notice(4322, "job two"),
        Lane::Steering,
        || false,
        None,
    );
    admit_inbox_reminder(
        &worker.recovery,
        &worker.core,
        &notify,
        &inbox,
        || false,
        None,
    );
    // The busy cell's read drained the store; the queued reminder still
    // promises its pre-read count of two.
    let drained = inbox.read(&pa_core::session_engine::inbox::InboxReadFilter::default());
    assert_eq!(drained.len(), 2, "the read drained both waiting messages");
    // A third completion lands inside the drain window — after the
    // drain, before the sweep — refilling the store.
    let _ = admit_inbox_notice(
        &worker.recovery,
        &worker.core,
        &notify,
        &inbox,
        &arrivals,
        bash_done_notice(4323, "job three"),
        Lane::Steering,
        || false,
        None,
    );
    // The queued reminder's twin keeps its identity across the re-render
    // (sender, class, timestamp — the re-render moves only its content).
    // Pin the timestamp half without racing the millisecond clock:
    // stamp a sentinel into the queued twin's timestamp BEFORE the
    // sweep, then expect the sentinel back — a rebuild with
    // `now_millis()` goes red deterministically (the class half pins
    // identically).
    {
        let mut guard = worker.core.lock().unwrap();
        let core = &mut *guard;
        let twin = core
            .steering
            .iter_mut()
            .chain(core.follow_up.iter_mut())
            .find(|item| item.queue_key.as_deref() == Some(INBOX_REMINDER_QUEUE_KEY))
            .and_then(|item| item.custom_message.as_mut())
            .expect("the queued reminder carries its custom twin");
        twin["timestamp"] = json!(SENTINEL_TIMESTAMP);
    }
    // The sweep: the live count re-renders the queued reminder.
    withdraw_drained_inbox_notice(
        &worker.recovery,
        &worker.core,
        &arrivals,
        &inbox,
        worker.engine.as_ref(),
    );
    {
        let core = worker.core.lock().unwrap();
        let reminder = core
            .steering
            .iter()
            .chain(core.follow_up.iter())
            .find(|item| item.queue_key.as_deref() == Some(INBOX_REMINDER_QUEUE_KEY))
            .expect("the re-rendered reminder row stays queued");
        assert!(
            reminder
                .message
                .starts_with("<harness_notice kind=\"inbox_reminder\">1 message still waiting"),
            "the reminder re-rendered over the live count: {reminder:?}"
        );
        // THE TWIN-SYNC (the stale-twin trap): the re-render rewrote the
        // row's text, and the twin keeps its identity (sender, class,
        // timestamp — the sentinel stamped in BEFORE the sweep) while
        // its content moves with the row — whole-object equality against
        // the builder.
        let row = reminder
            .custom_message
            .as_ref()
            .expect("the re-rendered reminder keeps its custom twin");
        assert_eq!(
            row,
            &pa_core::session_engine::inbox::create_inbox_notice_row(
                &reminder.message,
                pa_types::inbox_notice::INBOX_NOTICE_CLASS_REMINDER,
                1,
                true,
                false,
                false,
                false,
                SENTINEL_TIMESTAMP,
            ),
            "the re-rendered twin keeps its identity and only its content moved: {row}"
        );
        assert_eq!(
            core.steering
                .iter()
                .chain(core.follow_up.iter())
                .filter(|item| item.queue_key.as_deref() == Some(INBOX_ARRIVAL_QUEUE_KEY))
                .count(),
            1,
            "the racing arrival's own row stays queued"
        );
    }
    // The re-render reached the recovery journal: a crash now revives
    // the live-count reminder, not the pre-read count.
    let (steering, follow_up, _) = WorkerRecoveryJournal::read_queue_snapshot(
        &worker.config.recovery_journal_path,
        "target-session",
    )
    .unwrap()
    .expect("the sweep checkpointed its snapshot");
    assert!(
        steering.iter().chain(follow_up.iter()).any(|record| record
            .message
            .starts_with("<harness_notice kind=\"inbox_reminder\">1 message still waiting")),
        "the durable snapshot carries the re-rendered reminder: {steering:?} {follow_up:?}"
    );
    let _ = std::fs::remove_dir_all(worker.config.socket_path.parent().unwrap());
}

// The test-only scheduler gate inside the reminder admission's critical
// section, AFTER the count (`queue.rs` calls
// [`pause_inbox_reminder_after_count`] there): the reminder thread arms
// the gate and pauses — its count snapshotted, the core lock held —
// until the probe releases it. The gate changes no payload, count,
// lock, or state — it pins the admission's critical-section order
// against a concurrent drain.
thread_local! {
    static INBOX_REMINDER_CORE_LOCK_GATE:
        std::cell::RefCell<Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>> =
        const { std::cell::RefCell::new(None) };
}

/// The armed thread asserts the core lock is held (the count ran inside
/// the critical section — any order that counts outside the lock fails
/// deterministically at the pause), signals the probe, then blocks at
/// the gate until the release (no gate armed: a plain no-op, the
/// ordinary admission).
pub(super) fn pause_inbox_reminder_after_count(core: &Arc<Mutex<SessionCore>>) {
    INBOX_REMINDER_CORE_LOCK_GATE.with(|gate| {
        if let Some((observed, release)) = gate.borrow_mut().take() {
            assert!(
                core.try_lock().is_err(),
                "the reminder counts inside its core-lock critical section"
            );
            observed.send(()).expect("the probe observes the gate");
            release
                .recv_timeout(std::time::Duration::from_secs(10))
                .expect("the probe releases the gate");
        }
    });
}

/// THE SERIALIZATION PIN (the drain sweep's lock-order family): a
/// reminder paused INSIDE its admission critical section — the count
/// snapshotted, the core lock held — while a busy turn's cell drains
/// the inbox through the PRODUCTION `rlm.inbox.read` host handler must
/// never leave its row behind the drain's sweep. The count, the render,
/// and the push share the admission's one critical section: the resumed
/// reminder enqueued ahead of the parked sweep (its row drops with the
/// rest), and the gate's held-lock assert fails any order that counts
/// outside the lock. The live lanes AND the durable snapshot keep no
/// dead-count wake.
#[tokio::test]
async fn a_reminder_racing_a_drained_read_never_queues_a_dead_count() {
    let (worker, inbox, arrivals, notify) = routing_state();
    worker.dispatch("clear_queue", &json!({})).await;
    worker.core.lock().unwrap().busy = true;
    let _ = admit_inbox_notice(
        &worker.recovery,
        &worker.core,
        &notify,
        &inbox,
        &arrivals,
        bash_done_notice(4321, "detached command"),
        Lane::Steering,
        || false,
        None,
    );
    // The reminder thread arms the gate on its own thread, then admits:
    // it pauses inside the critical section, AFTER the count, holding
    // the core lock (the gate asserts it).
    let (observed_tx, observed_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let reminder = {
        let worker = Arc::clone(&worker);
        let inbox = Arc::clone(&inbox);
        let notify = Arc::clone(&notify);
        std::thread::spawn(move || {
            INBOX_REMINDER_CORE_LOCK_GATE.with(|gate| {
                *gate.borrow_mut() = Some((observed_tx, release_rx));
            });
            admit_inbox_reminder(
                &worker.recovery,
                &worker.core,
                &notify,
                &inbox,
                || false,
                None,
            );
        })
    };
    observed_rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("the reminder paused after its count, the core lock held");
    // The busy cell's rlm.inbox.read on its own thread (its own
    // single-thread runtime): the production host handler drains the
    // store, then runs the installed read hook — the drain sweep — which
    // parks on the core lock the paused admission still holds.
    let mut handlers = pa_core::kernel::shared::HostRequestHandlers::default();
    let drained_worker = Arc::clone(&worker);
    let drained_arrivals = Arc::clone(&arrivals);
    inbox.set_read_hook(Arc::new(move |inbox| {
        withdraw_drained_inbox_notice(
            &drained_worker.recovery,
            &drained_worker.core,
            &drained_arrivals,
            inbox,
            drained_worker.engine.as_ref(),
        );
    }));
    pa_core::session_engine::inbox::register_inbox_host_handlers(&inbox, &mut handlers);
    let read = handlers
        .get(pa_core::session_engine::inbox::INBOX_READ_REQUEST_TYPE)
        .expect("the read host handler registered")
        .clone();
    let (read_reply_tx, read_reply_rx) = std::sync::mpsc::channel::<serde_json::Value>();
    let read_thread = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("the read thread's runtime");
        let reply = runtime
            .block_on(async {
                read(pa_core::kernel::shared::HostRequestPayload { data: json!({}) }).await
            })
            .expect("the read answered");
        read_reply_tx.send(reply).expect("the read reply returns");
    });
    // The store drains under the paused admission; the parked sweep
    // cannot drop any queued row yet — it waits on the held lock.
    let mut store_drained = false;
    for _ in 0..2_000 {
        if inbox.count().0 == 0 {
            store_drained = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(
        store_drained,
        "the read drained the store under the paused admission"
    );
    // The paused reminder resumes: its count predates the drain, but its
    // push enqueued ahead of the parked sweep, which drops the row with
    // the rest — no dead count survives onto the emptied lanes.
    release_tx.send(()).expect("the probe releases the gate");
    let reply = read_reply_rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("the read finished once the admission released the lock");
    assert_eq!(
        reply["messages"].as_array().map(Vec::len),
        Some(1),
        "the read drained the waiting message"
    );
    read_thread.join().expect("the read thread finished");
    reminder.join().expect("the reminder admission finished");
    assert!(
        steering_rows(&worker).is_empty(),
        "the resumed reminder never queues a dead count onto the emptied lanes"
    );
    let (steering, follow_up, _) = WorkerRecoveryJournal::read_queue_snapshot(
        &worker.config.recovery_journal_path,
        "target-session",
    )
    .unwrap()
    .expect("the sweep checkpointed its snapshot");
    assert!(
        steering.is_empty() && follow_up.is_empty(),
        "the durable snapshot keeps no dead-count wake: {steering:?} {follow_up:?}"
    );
    let _ = std::fs::remove_dir_all(worker.config.socket_path.parent().unwrap());
}

/// The collected-handle pin: the kernel read the finished command through
/// its handle (`bash.consumed`), so its withdrawal drains the pushed inbox
/// message without an explicit read — the count drops to zero — and an
/// emptied inbox drops every queued wake row (the arrival row and a stale
/// reminder both promised it).
#[tokio::test]
async fn a_collected_handle_drains_its_message_and_drops_the_queued_wake_rows() {
    let (worker, inbox, arrivals, notify) = routing_state();
    worker.dispatch("clear_queue", &json!({})).await;
    let _ = admit_inbox_notice(
        &worker.recovery,
        &worker.core,
        &notify,
        &inbox,
        &arrivals,
        bash_done_notice(4321, "sleep 1"),
        Lane::Steering,
        || false,
        None,
    );
    admit_inbox_reminder(
        &worker.recovery,
        &worker.core,
        &notify,
        &inbox,
        || false,
        None,
    );
    let rows = steering_rows(&worker);
    assert_eq!(
        rows.len(),
        2,
        "the arrival row and the reminder row both queue: {rows:?}"
    );
    withdraw_bash_completion_notice(
        &worker.recovery,
        &worker.core,
        Some((&inbox, &arrivals)),
        &crate::engine::BashConsumedNotice {
            pid: 4321,
            command: "sleep 1".to_string(),
        },
        None,
    );
    assert_eq!(
        inbox.count(),
        (0, None, std::collections::BTreeMap::new()),
        "the collection drained the message without a read"
    );
    assert!(
        steering_rows(&worker).is_empty(),
        "the arrival row and the stale reminder both dropped"
    );
    // The sweep settled the busy evidence with the rows.
    assert!(
        !WorkerRecoveryJournal::read_interrupted(&worker.config.recovery_journal_path),
        "no queued row still promises a wake"
    );
    let _ = std::fs::remove_dir_all(worker.config.socket_path.parent().unwrap());
}

/// A withdrawal inside a covered batch re-renders the queued row over the
/// trimmed batch, re-renders a queued reminder with the live count, and
/// refreshes the recovery snapshot the revival replays.
#[tokio::test]
async fn a_withdrawal_inside_a_covered_batch_rerenders_the_queued_rows() {
    const SENTINEL_TIMESTAMP: u64 = 1;
    let (worker, inbox, arrivals, notify) = routing_state();
    worker.dispatch("clear_queue", &json!({})).await;
    worker.core.lock().unwrap().busy = true;
    let _ = admit_inbox_notice(
        &worker.recovery,
        &worker.core,
        &notify,
        &inbox,
        &arrivals,
        bash_done_notice(4321, "sleep 1"),
        Lane::Steering,
        || false,
        None,
    );
    let _ = admit_inbox_notice(
        &worker.recovery,
        &worker.core,
        &notify,
        &inbox,
        &arrivals,
        inbox_notice(
            pa_types::inbox_notice::INBOX_CLASS_FACTORY_PROGRESS,
            "second",
        ),
        Lane::Steering,
        || false,
        None,
    );
    admit_inbox_reminder(
        &worker.recovery,
        &worker.core,
        &notify,
        &inbox,
        || false,
        None,
    );
    // Each queued twin keeps its identity across the re-render (sender,
    // class, timestamp — the re-render moves only its content). Pin the
    // timestamp half without racing the millisecond clock: stamp one
    // sentinel into every queued inbox twin's timestamp BEFORE the
    // withdrawal, then expect the sentinel back — a rebuild with
    // `now_millis()` goes red deterministically (the class half pins
    // identically).
    {
        let mut guard = worker.core.lock().unwrap();
        let core = &mut *guard;
        for item in core.steering.iter_mut().chain(core.follow_up.iter_mut()) {
            if matches!(
                item.queue_key.as_deref(),
                Some(INBOX_ARRIVAL_QUEUE_KEY | INBOX_REMINDER_QUEUE_KEY)
            ) {
                let twin = item
                    .custom_message
                    .as_mut()
                    .expect("the queued inbox row carries its custom twin");
                twin["timestamp"] = json!(SENTINEL_TIMESTAMP);
            }
        }
    }
    withdraw_bash_completion_notice(
        &worker.recovery,
        &worker.core,
        Some((&inbox, &arrivals)),
        &crate::engine::BashConsumedNotice {
            pid: 4321,
            command: "sleep 1".to_string(),
        },
        None,
    );
    assert_eq!(inbox.count().0, 1, "the factory milestone still waits");
    let milestone = inbox
        .read(&pa_core::session_engine::inbox::InboxReadFilter::default())
        .pop()
        .expect("the milestone survived the withdrawal");
    let rows = steering_rows(&worker);
    assert_eq!(
        rows.len(),
        2,
        "the arrival row and the reminder row: {rows:?}"
    );
    let (expected_preview, expected_text) =
        super::inbox_router::notice_text(std::slice::from_ref(&milestone), 1);
    assert_eq!(
        rows[0],
        (expected_text.clone(), Some(expected_preview), true),
        "the arrival row re-rendered over the trimmed batch"
    );
    assert!(
        rows[1]
            .0
            .starts_with("<harness_notice kind=\"inbox_reminder\">1 message still waiting"),
        "the reminder re-rendered with the live count: {rows:?}"
    );
    // THE TWIN-SYNC PIN (the stale-twin trap): the re-render rewrote the
    // queued rows' texts, and every twin keeps its identity (sender,
    // class, timestamp — the sentinel stamped in BEFORE the withdrawal)
    // while its content moves with the row — whole-object equality
    // against the builder. A twin left at its pre-render content, or
    // one rebuilt with the other class or a fresh timestamp, fails
    // here.
    {
        let core = worker.core.lock().unwrap();
        for item in core.steering.iter().chain(core.follow_up.iter()) {
            let row = item
                .custom_message
                .as_ref()
                .expect("the re-rendered row keeps its custom twin");
            let key = item
                .queue_key
                .as_deref()
                .expect("the re-rendered rows keep their coalescing keys");
            let class = if key == INBOX_ARRIVAL_QUEUE_KEY {
                pa_types::inbox_notice::INBOX_NOTICE_CLASS_ARRIVAL
            } else if key == INBOX_REMINDER_QUEUE_KEY {
                pa_types::inbox_notice::INBOX_NOTICE_CLASS_REMINDER
            } else {
                panic!("the re-rendered rows keep their inbox keys: {key}")
            };
            assert_eq!(
                row,
                &pa_core::session_engine::inbox::create_inbox_notice_row(
                    &item.message,
                    class,
                    1,
                    true,
                    false,
                    false,
                    false,
                    SENTINEL_TIMESTAMP,
                ),
                "the re-rendered twin keeps its identity and only its content moved: {row}"
            );
        }
    }
    // The re-render reached the recovery journal: a crash now revives
    // the re-rendered text and its twin, not the admission's.
    let (steering, _, _) = WorkerRecoveryJournal::read_queue_snapshot(
        &worker.config.recovery_journal_path,
        "target-session",
    )
    .unwrap()
    .expect("the withdrawal checkpointed its snapshot");
    assert!(
        steering.iter().any(|record| {
            record.message == expected_text
                && record
                    .custom_message
                    .as_ref()
                    .is_some_and(|row| row["content"] == serde_json::json!(record.message))
        }),
        "the revived row carries the re-rendered text and its twin: {steering:?}"
    );
    let _ = std::fs::remove_dir_all(worker.config.socket_path.parent().unwrap());
}

/// A withdrawal reconciles the covered batch against the live waiting set:
/// ids a concurrent drain left behind must not stay advertised by the
/// re-rendered row (the single-id trim kept them). Mutation: retaining only
/// the withdrawn id keeps the ghost in the batch and both assertions go
/// red.
#[tokio::test]
async fn a_withdrawal_reconciles_the_batch_against_the_live_waiting_set() {
    let (worker, inbox, arrivals, notify) = routing_state();
    worker.dispatch("clear_queue", &json!({})).await;
    worker.core.lock().unwrap().busy = true;
    let _ = admit_inbox_notice(
        &worker.recovery,
        &worker.core,
        &notify,
        &inbox,
        &arrivals,
        bash_done_notice(4321, "sleep 1"),
        Lane::Steering,
        || false,
        None,
    );
    let milestone = admit_inbox_notice(
        &worker.recovery,
        &worker.core,
        &notify,
        &inbox,
        &arrivals,
        inbox_notice(
            pa_types::inbox_notice::INBOX_CLASS_FACTORY_PROGRESS,
            "still waiting",
        ),
        Lane::Steering,
        || false,
        None,
    );
    assert!(milestone.is_ok(), "the milestone admitted");
    // A concurrent read drained another covered message: the batch holds
    // an id the store no longer waits on.
    arrivals
        .lock()
        .unwrap()
        .push(pa_core::session_engine::inbox::InboxMessage {
            id: "inbox-ghost".to_string(),
            class: pa_types::inbox_notice::INBOX_CLASS_FACTORY_PROGRESS.to_string(),
            arrived_at_ms: 5,
            sender: None,
            text: "drained elsewhere".to_string(),
            meta: serde_json::Map::new(),
        });
    withdraw_bash_completion_notice(
        &worker.recovery,
        &worker.core,
        Some((&inbox, &arrivals)),
        &crate::engine::BashConsumedNotice {
            pid: 4321,
            command: "sleep 1".to_string(),
        },
        None,
    );
    let batch_ids: Vec<String> = arrivals
        .lock()
        .unwrap()
        .iter()
        .map(|message| message.id.clone())
        .collect();
    assert_eq!(
        batch_ids.len(),
        1,
        "the batch reconciled against the live waiting set: {batch_ids:?}"
    );
    assert!(
        !batch_ids.iter().any(|id| id == "inbox-ghost"),
        "the drained-elsewhere id left the batch: {batch_ids:?}"
    );
    let rows = steering_rows(&worker);
    assert!(
        rows.iter()
            .any(|(text, _, _)| text.contains("1 new message (factory-progress)")),
        "the re-rendered arrival row counts the live batch only: {rows:?}"
    );
    let _ = std::fs::remove_dir_all(worker.config.socket_path.parent().unwrap());
}

/// A queued arrival row that covered only the withdrawn message drops its
/// now-empty wake while older waiting messages keep the reminder.
#[tokio::test]
async fn a_withdrawal_of_the_last_message_of_its_batch_drops_the_batches_row() {
    let (worker, inbox, arrivals, notify) = routing_state();
    worker.dispatch("clear_queue", &json!({})).await;
    let _ = admit_inbox_notice(
        &worker.recovery,
        &worker.core,
        &notify,
        &inbox,
        &arrivals,
        inbox_notice(
            pa_types::inbox_notice::INBOX_CLASS_FACTORY_PROGRESS,
            "still waiting",
        ),
        Lane::Steering,
        || false,
        None,
    );
    // The older message's row delivered; its message stays waiting.
    let delivered = worker.core.lock().unwrap().steering.pop_front();
    assert!(delivered.is_some());
    let _ = admit_inbox_notice(
        &worker.recovery,
        &worker.core,
        &notify,
        &inbox,
        &arrivals,
        bash_done_notice(4321, "sleep 1"),
        Lane::Steering,
        || false,
        None,
    );
    assert_eq!(
        steering_rows(&worker).len(),
        1,
        "a fresh arrival row covers only the bash-done"
    );
    withdraw_bash_completion_notice(
        &worker.recovery,
        &worker.core,
        Some((&inbox, &arrivals)),
        &crate::engine::BashConsumedNotice {
            pid: 4321,
            command: "sleep 1".to_string(),
        },
        None,
    );
    assert_eq!(
        inbox.count().0,
        1,
        "the older factory milestone is still waiting"
    );
    assert!(
        steering_rows(&worker).is_empty(),
        "the batch's row dropped with the collected message"
    );
    assert!(
        !WorkerRecoveryJournal::read_interrupted(&worker.config.recovery_journal_path),
        "the dropped row settled the busy evidence"
    );
    let _ = std::fs::remove_dir_all(worker.config.socket_path.parent().unwrap());
}

/// A collection whose captured store a replacement retired must not touch
/// the successor's rows: the withdrawal re-checks the store's identity
/// under the slot lock inside the core's critical section (the reminder's
/// pattern), so the retired store's ids never trim the successor's batch
/// or drop its wake rows. Mutation: reverting to the unvalidated capture
/// drops the successor's arrival row and trims its batch with the retired
/// store's waiting set (both pins go red).
#[tokio::test]
async fn a_withdrawal_from_a_replaced_store_leaves_the_successors_rows_alone() {
    let (worker, retired, arrivals, notify) = routing_state();
    worker.dispatch("clear_queue", &json!({})).await;
    // The retired store still holds the collected bash-done: the sink
    // captured it before the replacement retired the store.
    retired.push(bash_done_notice(4321, "sleep 1"), 1_000);
    // The successor session: its own store installed in the engine's
    // slot, its own arrival row and batch entries.
    let dir = tempfile::tempdir().unwrap();
    let engine = std::sync::Arc::new(
        AgentSessionEngine::new(AgentEngineConfig {
            cwd: dir.path().to_path_buf(),
            agent_dir: dir.path().join("agent"),
            provider: None,
            model: None,
            api_key: None,
            thinking: None,
            session_dir: None,
            session_file: None,
            faux_script: None,
            supervisor_link: None,
            telemetry_disabled: None,
            cron_store: None,
            queued_steering_probe: None,
        })
        .unwrap(),
    );
    let successor = Arc::new(SessionInbox::open(Some(&dir.path().join("successor"))));
    engine.set_inbox(std::sync::Arc::clone(&successor));
    let _ = admit_inbox_notice(
        &worker.recovery,
        &worker.core,
        &notify,
        &successor,
        &arrivals,
        inbox_notice(
            pa_types::inbox_notice::INBOX_CLASS_FACTORY_PROGRESS,
            "successor milestone",
        ),
        Lane::Steering,
        || false,
        Some(engine.as_ref()),
    );
    assert_eq!(
        steering_rows(&worker).len(),
        1,
        "the successor's arrival row queues"
    );
    // The consumed withdrawal fires with the RETIRED capture: the store a
    // replacement left behind, still holding its bash-done.
    withdraw_bash_completion_notice(
        &worker.recovery,
        &worker.core,
        Some((&retired, &arrivals)),
        &crate::engine::BashConsumedNotice {
            pid: 4321,
            command: "sleep 1".to_string(),
        },
        Some(engine.as_ref() as &dyn crate::engine::SessionEngine),
    );
    assert_eq!(
        steering_rows(&worker).len(),
        1,
        "the successor's arrival row survives the retired store's withdrawal"
    );
    let batch_ids = arrivals
        .lock()
        .unwrap()
        .iter()
        .map(|message| message.id.clone())
        .collect::<Vec<_>>();
    assert!(
        !batch_ids.is_empty(),
        "the successor's batch kept its entries: {batch_ids:?}"
    );
    assert!(
        batch_ids.iter().all(|id| successor.is_waiting(id)),
        "the successor's batch still covers its waiting ids: {batch_ids:?}"
    );
    assert_eq!(
        retired.count().0,
        1,
        "the retired store keeps its own message (the withdrawal never touched it)"
    );
    let _ = std::fs::remove_dir_all(worker.config.socket_path.parent().unwrap());
}

/// A collection racing an arrival must not deadlock: the consumed
/// withdrawal and the arrival admission run on separate host-request
/// tasks, and the withdrawal takes the locks in the admission's order.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_withdrawal_racing_an_arrival_settles_both() {
    let (worker, inbox, arrivals, notify) = routing_state();
    worker.dispatch("clear_queue", &json!({})).await;
    // The admission stamps `inbox_wake_due` from the runtime clock
    // (`tokio::time::Instant::now`), like every production caller; the
    // racing threads enter the runtime so they read that clock.
    let runtime = tokio::runtime::Handle::current();
    for i in 0..200u32 {
        let _ = admit_inbox_notice(
            &worker.recovery,
            &worker.core,
            &notify,
            &inbox,
            &arrivals,
            bash_done_notice(10_000 + i, "job a"),
            Lane::Steering,
            || false,
            None,
        );
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let admit = {
            let (worker, inbox, arrivals, notify, barrier, done_tx, runtime) = (
                Arc::clone(&worker),
                Arc::clone(&inbox),
                Arc::clone(&arrivals),
                Arc::clone(&notify),
                Arc::clone(&barrier),
                done_tx.clone(),
                runtime.clone(),
            );
            std::thread::spawn(move || {
                let _runtime = runtime.enter();
                barrier.wait();
                let _ = admit_inbox_notice(
                    &worker.recovery,
                    &worker.core,
                    &notify,
                    &inbox,
                    &arrivals,
                    bash_done_notice(20_000 + i, "job b"),
                    Lane::Steering,
                    || false,
                    None,
                );
                let _ = done_tx.send(());
            })
        };
        let withdraw = {
            let (worker, inbox, arrivals, barrier, done_tx) = (
                Arc::clone(&worker),
                Arc::clone(&inbox),
                Arc::clone(&arrivals),
                Arc::clone(&barrier),
                done_tx,
            );
            std::thread::spawn(move || {
                barrier.wait();
                withdraw_bash_completion_notice(
                    &worker.recovery,
                    &worker.core,
                    Some((&inbox, &arrivals)),
                    &crate::engine::BashConsumedNotice {
                        pid: 10_000 + i,
                        command: "job a".to_string(),
                    },
                    None,
                );
                let _ = done_tx.send(());
            })
        };
        for _ in 0..2 {
            assert!(
                done_rx
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .is_ok(),
                "iteration {i}: the admission and the withdrawal deadlocked"
            );
        }
        admit.join().unwrap();
        withdraw.join().unwrap();
    }
    let _ = std::fs::remove_dir_all(worker.config.socket_path.parent().unwrap());
}

/// A journal write failure names the memory-only degradation in the
/// notice text: the arrival row and the reminder both carry the clause,
/// and later successful appends never drop it while the failed records
/// still wait (the append-only journal re-persists only on a rewrite).
#[tokio::test]
async fn a_journal_failure_marks_the_notice_memory_only() {
    let (worker, inbox, arrivals, notify) = routing_state();
    worker.dispatch("clear_queue", &json!({})).await;
    let journal = worker
        .config
        .recovery_journal_path
        .parent()
        .unwrap()
        .join(pa_core::session_engine::inbox::INBOX_JOURNAL_FILE);
    // A directory in the journal's place fails the append even when the
    // tests run as root (chmod alone does not).
    std::fs::remove_file(&journal).unwrap();
    std::fs::create_dir(&journal).unwrap();
    let _ = admit_inbox_notice(
        &worker.recovery,
        &worker.core,
        &notify,
        &inbox,
        &arrivals,
        bash_done_notice(4321, "sleep 1"),
        Lane::Steering,
        || false,
        None,
    );
    let rows = steering_rows(&worker);
    assert_eq!(rows.len(), 1);
    assert!(
        rows[0]
            .0
            .contains(pa_core::session_engine::inbox::INBOX_PERSISTENCE_ERROR_CLAUSE),
        "the arrival notice carries the clause: {rows:?}"
    );
    // The reminder wakes with the clause too.
    admit_inbox_reminder(
        &worker.recovery,
        &worker.core,
        &notify,
        &inbox,
        || false,
        None,
    );
    let rows = steering_rows(&worker);
    assert_eq!(
        rows.len(),
        2,
        "the reminder row queues beside the arrival: {rows:?}"
    );
    assert!(
        rows[1]
            .0
            .contains(pa_core::session_engine::inbox::INBOX_PERSISTENCE_ERROR_CLAUSE),
        "the reminder carries the clause: {rows:?}"
    );
    // A healed journal keeps the clause: the failed records were never
    // re-persisted (the append-only journal only rewrites at open), so
    // the next notices must not silence the degradation their unread
    // rows were queued under.
    std::fs::remove_dir(&journal).unwrap();
    let _ = admit_inbox_notice(
        &worker.recovery,
        &worker.core,
        &notify,
        &inbox,
        &arrivals,
        bash_done_notice(4322, "sleep 2"),
        Lane::Steering,
        || false,
        None,
    );
    assert!(
        inbox.persistence_error().is_some(),
        "a healed journal keeps the degradation while its failed records wait"
    );
    admit_inbox_reminder(
        &worker.recovery,
        &worker.core,
        &notify,
        &inbox,
        || false,
        None,
    );
    let rows = steering_rows(&worker);
    assert_eq!(
        rows.len(),
        2,
        "one replaced arrival row and one replaced reminder row: {rows:?}"
    );
    for (message, _, _) in &rows {
        assert!(
            message.contains(pa_core::session_engine::inbox::INBOX_PERSISTENCE_ERROR_CLAUSE),
            "the healed journal's notices keep the clause: {rows:?}"
        );
    }
    let _ = std::fs::remove_dir_all(worker.config.socket_path.parent().unwrap());
}

/// The withdrawal's re-renders keep the memory-only clause: a trimmed
/// batch's arrival row and a live-count reminder never lose the
/// degradation their rows were queued with (a re-render that rebuilt the
/// bare text would silence a failed journal's visibility).
#[tokio::test]
async fn a_withdrawals_rerender_keeps_the_persistence_error_clause() {
    let (worker, inbox, arrivals, notify) = routing_state();
    worker.dispatch("clear_queue", &json!({})).await;
    worker.core.lock().unwrap().busy = true;
    let journal = worker
        .config
        .recovery_journal_path
        .parent()
        .unwrap()
        .join(pa_core::session_engine::inbox::INBOX_JOURNAL_FILE);
    // A directory in the journal's place fails the append even when the
    // tests run as root (chmod alone does not).
    std::fs::remove_file(&journal).unwrap();
    std::fs::create_dir(&journal).unwrap();
    let _ = admit_inbox_notice(
        &worker.recovery,
        &worker.core,
        &notify,
        &inbox,
        &arrivals,
        bash_done_notice(4321, "sleep 1"),
        Lane::Steering,
        || false,
        None,
    );
    let _ = admit_inbox_notice(
        &worker.recovery,
        &worker.core,
        &notify,
        &inbox,
        &arrivals,
        inbox_notice(
            pa_types::inbox_notice::INBOX_CLASS_FACTORY_PROGRESS,
            "second",
        ),
        Lane::Steering,
        || false,
        None,
    );
    admit_inbox_reminder(
        &worker.recovery,
        &worker.core,
        &notify,
        &inbox,
        || false,
        None,
    );
    withdraw_bash_completion_notice(
        &worker.recovery,
        &worker.core,
        Some((&inbox, &arrivals)),
        &crate::engine::BashConsumedNotice {
            pid: 4321,
            command: "sleep 1".to_string(),
        },
        None,
    );
    let milestone = inbox
        .read(&pa_core::session_engine::inbox::InboxReadFilter::default())
        .pop()
        .expect("the milestone survived the withdrawal");
    let rows = steering_rows(&worker);
    assert_eq!(
        rows.len(),
        2,
        "the re-rendered arrival row and reminder row: {rows:?}"
    );
    let (expected_preview, expected_text) =
        super::inbox_router::notice_text(std::slice::from_ref(&milestone), 1);
    let expected_text = inbox.with_persistence_error_clause(expected_text);
    assert_eq!(
        rows[0],
        (expected_text, Some(expected_preview), true),
        "the arrival row re-rendered over the trimmed batch with the clause"
    );
    assert!(
        rows[1]
            .0
            .starts_with("<harness_notice kind=\"inbox_reminder\">1 message still waiting"),
        "the reminder re-rendered with the live count: {rows:?}"
    );
    for (message, _, _) in &rows {
        assert!(
            message.contains(pa_core::session_engine::inbox::INBOX_PERSISTENCE_ERROR_CLAUSE),
            "the re-rendered rows keep the memory-only clause: {rows:?}"
        );
    }
    let _ = std::fs::remove_dir_all(worker.config.socket_path.parent().unwrap());
}

/// A closed session drops the arrival's wake: no row, no crash, and the
/// store stays honest.
#[tokio::test]
async fn a_closed_session_refuses_the_arrival() {
    let (worker, inbox, arrivals, notify) = routing_state();
    worker.dispatch("clear_queue", &json!({})).await;
    let _ = admit_inbox_notice(
        &worker.recovery,
        &worker.core,
        &notify,
        &inbox,
        &arrivals,
        inbox_notice(pa_types::inbox_notice::INBOX_CLASS_BASH_DONE, "late"),
        Lane::Steering,
        || true,
        None,
    );
    assert!(
        steering_rows(&worker).is_empty(),
        "no row on a closed session"
    );
    assert_eq!(inbox.count().0, 0, "the message never entered the store");
    let _ = std::fs::remove_dir_all(worker.config.socket_path.parent().unwrap());
}

/// One cell-completion arrival (a `[cell-done]` message the
/// backgrounded cell's terminal notice pushed).
fn cell_done_notice(cell_id: &str) -> pa_core::session_engine::inbox::InboxNotice {
    pa_core::session_engine::inbox::InboxNotice {
        class: pa_types::inbox_notice::INBOX_CLASS_CELL_DONE,
        sender: None,
        text: format!("[cell-done id:{cell_id} status:ok duration:1.0s]"),
        meta: serde_json::from_value(serde_json::json!({ "cellId": cell_id, "status": "ok" }))
            .unwrap(),
    }
}

/// The arrival row's stored bits: the wake eligibility and the pending
/// cell-delivery flag.
fn arrival_row_bits(worker: &Worker) -> Option<(bool, bool)> {
    worker
        .core
        .lock()
        .unwrap()
        .steering
        .iter()
        .find_map(|item| {
            let row = item.custom_message.as_ref()?;
            if row.get("customType").and_then(|v| v.as_str())
                != Some(pa_types::inbox_notice::INBOX_NOTICE_CUSTOM_TYPE)
            {
                return None;
            }
            let details = row.get("details")?;
            Some((
                details.get("wakesCell").and_then(Value::as_bool)?,
                details.get("coversCellDone").and_then(Value::as_bool)?,
            ))
        })
}

/// A cell-done-only batch never marks its row wakeable (its delivery waits
/// for its own turn boundary), but it IS the covered cell's pending
/// delivery: the quiescence observation must count it.
#[tokio::test]
async fn a_cell_done_only_batch_is_unwakeable_but_counts_as_a_pending_delivery() {
    let (worker, inbox, arrivals, notify) = routing_state();
    worker.dispatch("clear_queue", &json!({})).await;
    worker.core.lock().unwrap().busy = true;
    let _ = admit_inbox_notice(
        &worker.recovery,
        &worker.core,
        &notify,
        &inbox,
        &arrivals,
        cell_done_notice("cell-1"),
        Lane::Steering,
        || false,
        None,
    );
    let _ = admit_inbox_notice(
        &worker.recovery,
        &worker.core,
        &notify,
        &inbox,
        &arrivals,
        cell_done_notice("cell-2"),
        Lane::Steering,
        || false,
        None,
    );
    let rows = steering_rows(&worker);
    assert_eq!(rows.len(), 1, "the cell-done arrivals coalesce: {rows:?}");
    let (wakes_cell, covers_cell_done) =
        arrival_row_bits(&worker).expect("the coalesced arrival row");
    assert!(
        !wakes_cell,
        "a cell-done-only batch never ends a running cell's wait"
    );
    assert!(
        covers_cell_done,
        "the arrival row covers the pending cell deliveries"
    );
    assert_eq!(
        worker.outstanding_background_jobs(),
        1,
        "the coalesced cell-done delivery reports as outstanding work until it delivers"
    );
    let _ = std::fs::remove_dir_all(worker.config.socket_path.parent().unwrap());
}

/// Withdrawing the only wakeable message from a mixed batch flips the
/// stored eligibility bit with the row: the batch's cell completion stays
/// covered, the row stops being wakeable input.
#[tokio::test]
async fn a_withdrawal_of_the_only_wakeable_message_flips_the_rows_eligibility() {
    let (worker, inbox, arrivals, notify) = routing_state();
    worker.dispatch("clear_queue", &json!({})).await;
    worker.core.lock().unwrap().busy = true;
    let _ = admit_inbox_notice(
        &worker.recovery,
        &worker.core,
        &notify,
        &inbox,
        &arrivals,
        bash_done_notice(4242, "sleep 2; echo done"),
        Lane::Steering,
        || false,
        None,
    );
    let _ = admit_inbox_notice(
        &worker.recovery,
        &worker.core,
        &notify,
        &inbox,
        &arrivals,
        cell_done_notice("cell-1"),
        Lane::Steering,
        || false,
        None,
    );
    let (wakes_cell, covers_cell_done) =
        arrival_row_bits(&worker).expect("the coalesced arrival row");
    assert!(wakes_cell, "the bash-done made the batch wakeable");
    assert!(covers_cell_done, "the cell completion is covered");
    withdraw_bash_completion_notice(
        &worker.recovery,
        &worker.core,
        Some((&inbox, &arrivals)),
        &crate::engine::BashConsumedNotice {
            pid: 4242,
            command: "sleep 2; echo done".to_string(),
        },
        None,
    );
    let (wakes_cell, covers_cell_done) =
        arrival_row_bits(&worker).expect("the row survives the trimmed batch");
    assert!(
        !wakes_cell,
        "the withdrawn bash-done left a cell-done-only batch"
    );
    assert!(
        covers_cell_done,
        "the cell completion is still the row's pending delivery"
    );
    assert_eq!(
        worker.outstanding_background_jobs(),
        1,
        "the cell-done delivery still counts as outstanding work"
    );
    let _ = std::fs::remove_dir_all(worker.config.socket_path.parent().unwrap());
}

/// A full `[cell-done]` row queued on the steering lane counts as a
/// pending delivery too (the inbox-disabled lane), and a delivered or
/// swept row stops counting: the observation follows the rows, never
/// every historical unread inbox entry.
#[tokio::test]
async fn the_full_row_and_bash_only_counts_pin_the_quiescence_observation() {
    let (worker, inbox, arrivals, notify) = routing_state();
    worker.dispatch("clear_queue", &json!({})).await;
    worker.core.lock().unwrap().busy = true;
    // A bash-only batch is wakeable but nobody's cell delivery.
    let _ = admit_inbox_notice(
        &worker.recovery,
        &worker.core,
        &notify,
        &inbox,
        &arrivals,
        bash_done_notice(7777, "echo only"),
        Lane::Steering,
        || false,
        None,
    );
    let (wakes_cell, covers_cell_done) =
        arrival_row_bits(&worker).expect("the coalesced arrival row");
    assert!(wakes_cell, "a bash-done is wakeable input");
    assert!(!covers_cell_done, "no cell completion is covered");
    assert_eq!(
        worker.outstanding_background_jobs(),
        1,
        "a bash-only inbox arrival counts as one pending bash completion delivery"
    );
    // The full-row lane: one queued `[cell-done]` row counts.
    let mut core = worker.core.lock().unwrap();
    core.steering.push_back(QueuedItem {
        priority: QueuePriority::Background,
        preview: Some("[cell-done]".to_string()),
        message: "[cell-done id:cell-9 status:ok duration:1.0s]".to_string(),
        custom_message: Some(
            serde_json::to_value(
                pa_core::session_engine::messages::create_background_cell_completion_message(
                    "cell-9",
                    "ok",
                    1_000,
                    "wait-budget:1000",
                    "done",
                    &[],
                    0,
                ),
            )
            .expect("the full cell-done row"),
        ),
        agent_message: None,
        queue_key: None,
        admission_id: None,
        images: Vec::new(),
        done: None,
        queue_visible: true,
        policy: TurnPolicy::Queued,
        forced_batch: false,
    });
    drop(core);
    assert_eq!(
        worker.outstanding_background_jobs(),
        2,
        "the full cell-done row adds one pending delivery alongside the bash-only inbox arrival"
    );
    let _ = std::fs::remove_dir_all(worker.config.socket_path.parent().unwrap());
}

fn reminder_rows(worker: &Worker) -> usize {
    let core = worker.core.lock().unwrap();
    core.steering
        .iter()
        .chain(core.follow_up.iter())
        .filter(|item| item.queue_key.as_deref() == Some(INBOX_REMINDER_QUEUE_KEY))
        .count()
}

fn arrival_rows(worker: &Worker) -> usize {
    let core = worker.core.lock().unwrap();
    core.steering
        .iter()
        .chain(core.follow_up.iter())
        .filter(|item| item.queue_key.as_deref() == Some(INBOX_ARRIVAL_QUEUE_KEY))
        .count()
}

/// One agent-message delivery to the faux worker's session.
async fn deliver_agent_message(worker: &Worker, message: &str) -> DaemonResponse {
    worker
        .dispatch(
            "worker_deliver_message",
            &json!({
                "targetActiveSessionId": "target-session",
                "message": message,
                "sender": { "activeSessionId": "peer-1" },
            }),
        )
        .await
}

/// Write the `agentInbox` settings under one agent dir (the reminder
/// loop reads this file every cycle).
fn write_inbox_settings(agent_dir: &std::path::Path, inbox: &Value) {
    std::fs::create_dir_all(agent_dir).unwrap();
    std::fs::write(
        agent_dir.join("settings.json"),
        serde_json::json!({ "agentInbox": inbox }).to_string(),
    )
    .unwrap();
}

/// One paused-clock reminder poll: advance the clock and yield, so the
/// spawned reminder task completes a cycle.
async fn run_reminder_cycles(cycle: std::time::Duration) {
    tokio::time::advance(cycle).await;
    tokio::task::yield_now().await;
    tokio::task::yield_now().await;
}

/// A reminder row on the follow-up lane still coalesces: the next
/// reminder replaces it there instead of stacking a second row that
/// could deliver as its own turn. The daemon refuses a replace of any
/// row that carries the custom twin, so a live mutation never moves one
/// across lanes — the hand-move stands in for a journal-revived
/// follow-up row (a journal written before the upgrade).
#[tokio::test]
async fn a_reminder_row_moved_to_follow_up_still_coalesces() {
    let (worker, inbox, _arrivals, notify) = routing_state();
    worker.dispatch("clear_queue", &json!({})).await;
    inbox.push(
        inbox_notice(pa_types::inbox_notice::INBOX_CLASS_BASH_DONE, "waiting"),
        1_000,
    );
    admit_inbox_reminder(
        &worker.recovery,
        &worker.core,
        &notify,
        &inbox,
        || false,
        None,
    );
    // A journal-revived row: the reminder sits on the follow-up lane,
    // its coalescing key preserved.
    let moved_key = {
        let mut core = worker.core.lock().unwrap();
        let moved = core.steering.pop_front().expect("the reminder row queued");
        let key = moved.queue_key.clone();
        core.follow_up.push_back(moved);
        key
    };
    assert_eq!(moved_key.as_deref(), Some(INBOX_REMINDER_QUEUE_KEY));
    admit_inbox_reminder(
        &worker.recovery,
        &worker.core,
        &notify,
        &inbox,
        || false,
        None,
    );
    assert_eq!(
        reminder_rows(&worker),
        1,
        "the moved row is replaced, never doubled"
    );
    let steering = steering_rows(&worker);
    assert!(
        steering.len() == 1
            && steering[0]
                .0
                .starts_with("<harness_notice kind=\"inbox_reminder\">"),
        "the fresh reminder row steers: {steering:?}"
    );
    let _ = std::fs::remove_dir_all(worker.config.socket_path.parent().unwrap());
}

/// The reminder loop with the interval disabled
/// (`reminderIntervalMs: 0`): a non-empty inbox never steers a row, and
/// the loop keeps polling settings — a later flip re-arms it.
#[tokio::test(start_paused = true)]
async fn the_disabled_interval_reminder_never_admits_but_keeps_polling() {
    let (worker, inbox, _arrivals, notify) = routing_state();
    let dir = tempfile::tempdir().unwrap();
    let agent_dir = dir.path().join("agent");
    write_inbox_settings(&agent_dir, &json!({ "reminderIntervalMs": 0 }));
    let engine = std::sync::Arc::new(
        AgentSessionEngine::new(AgentEngineConfig {
            cwd: dir.path().to_path_buf(),
            agent_dir: agent_dir.clone(),
            provider: None,
            model: None,
            api_key: None,
            thinking: None,
            session_dir: None,
            session_file: None,
            faux_script: None,
            supervisor_link: None,
            telemetry_disabled: None,
            cron_store: None,
            queued_steering_probe: None,
        })
        .unwrap(),
    );
    engine.set_inbox(std::sync::Arc::clone(&inbox));
    inbox.push(
        inbox_notice(pa_types::inbox_notice::INBOX_CLASS_BASH_DONE, "waiting"),
        1_000,
    );
    crate::agent_inbox::spawn_inbox_reminder(
        std::sync::Arc::downgrade(&engine),
        &worker.core,
        &notify,
        &worker.recovery,
        &agent_dir,
    );
    // Several poll cycles with the reminder disabled: nothing admits.
    for _ in 0..3 {
        run_reminder_cycles(std::time::Duration::from_millis(60_000)).await;
    }
    assert!(
        reminder_rows(&worker) == 0,
        "the disabled reminder never admits a row"
    );
    // The flip re-arms the poll: the next cycle steers the reminder.
    write_inbox_settings(&agent_dir, &json!({ "reminderIntervalMs": 30_000 }));
    for _ in 0..3 {
        run_reminder_cycles(std::time::Duration::from_millis(60_000)).await;
    }
    assert_eq!(reminder_rows(&worker), 1, "the re-armed reminder admits");
    let _ = std::fs::remove_dir_all(worker.config.socket_path.parent().unwrap());
}

/// The reminder loop under the kill switch
/// (`agentInbox.enabled: false`): the unread inbox never steers a row,
/// and re-enabling arms the next cycle.
#[tokio::test(start_paused = true)]
async fn the_disabled_inbox_never_admits_a_reminder() {
    let (worker, inbox, _arrivals, notify) = routing_state();
    let dir = tempfile::tempdir().unwrap();
    let agent_dir = dir.path().join("agent");
    write_inbox_settings(
        &agent_dir,
        &json!({ "enabled": false, "reminderIntervalMs": 30_000 }),
    );
    let engine = std::sync::Arc::new(
        AgentSessionEngine::new(AgentEngineConfig {
            cwd: dir.path().to_path_buf(),
            agent_dir: agent_dir.clone(),
            provider: None,
            model: None,
            api_key: None,
            thinking: None,
            session_dir: None,
            session_file: None,
            faux_script: None,
            supervisor_link: None,
            telemetry_disabled: None,
            cron_store: None,
            queued_steering_probe: None,
        })
        .unwrap(),
    );
    engine.set_inbox(std::sync::Arc::clone(&inbox));
    inbox.push(
        inbox_notice(pa_types::inbox_notice::INBOX_CLASS_BASH_DONE, "waiting"),
        1_000,
    );
    crate::agent_inbox::spawn_inbox_reminder(
        std::sync::Arc::downgrade(&engine),
        &worker.core,
        &notify,
        &worker.recovery,
        &agent_dir,
    );
    for _ in 0..3 {
        run_reminder_cycles(std::time::Duration::from_millis(60_000)).await;
    }
    assert!(
        reminder_rows(&worker) == 0,
        "the kill switch never admits a reminder"
    );
    // Re-enabling arms the next cycle: the reminder steers again.
    write_inbox_settings(&agent_dir, &json!({ "reminderIntervalMs": 30_000 }));
    for _ in 0..3 {
        run_reminder_cycles(std::time::Duration::from_millis(60_000)).await;
    }
    assert_eq!(reminder_rows(&worker), 1, "the re-enabled reminder admits");
    let _ = std::fs::remove_dir_all(worker.config.socket_path.parent().unwrap());
}

/// A closed session skips reminder cycles without ending the loop: the
/// reminder task is spawned once per worker, so a later session on the
/// same worker must re-arm it.
#[tokio::test(start_paused = true)]
async fn a_closed_session_keeps_the_reminder_polling_for_the_next_session() {
    let (worker, inbox, _arrivals, notify) = routing_state();
    let dir = tempfile::tempdir().unwrap();
    let agent_dir = dir.path().join("agent");
    write_inbox_settings(&agent_dir, &json!({ "reminderIntervalMs": 30_000 }));
    let engine = std::sync::Arc::new(
        AgentSessionEngine::new(AgentEngineConfig {
            cwd: dir.path().to_path_buf(),
            agent_dir: agent_dir.clone(),
            provider: None,
            model: None,
            api_key: None,
            thinking: None,
            session_dir: None,
            session_file: None,
            faux_script: None,
            supervisor_link: None,
            telemetry_disabled: None,
            cron_store: None,
            queued_steering_probe: None,
        })
        .unwrap(),
    );
    engine.set_inbox(std::sync::Arc::clone(&inbox));
    inbox.push(
        inbox_notice(pa_types::inbox_notice::INBOX_CLASS_BASH_DONE, "waiting"),
        1_000,
    );
    crate::agent_inbox::spawn_inbox_reminder(
        std::sync::Arc::downgrade(&engine),
        &worker.core,
        &notify,
        &worker.recovery,
        &agent_dir,
    );
    // The session closes: every cycle skips, nothing admits, and the
    // loop stays alive.
    engine.mark_session_closed();
    for _ in 0..3 {
        run_reminder_cycles(std::time::Duration::from_millis(60_000)).await;
    }
    assert!(
        reminder_rows(&worker) == 0,
        "a closed session never admits a reminder"
    );
    // The next session on the worker clears the marker: the same loop
    // re-arms and the reminder admits.
    engine.clear_session_closed();
    for _ in 0..3 {
        run_reminder_cycles(std::time::Duration::from_millis(60_000)).await;
    }
    assert_eq!(
        reminder_rows(&worker),
        1,
        "the reminder re-arms for the next session"
    );
    let _ = std::fs::remove_dir_all(worker.config.socket_path.parent().unwrap());
}

/// A mid-cycle flip to `reminderIntervalMs: 0` never admits: the loop
/// re-reads the interval after its wait, not only at the sample.
#[tokio::test(start_paused = true)]
async fn an_interval_flip_to_zero_during_the_wait_never_admits() {
    let (worker, inbox, _arrivals, notify) = routing_state();
    let dir = tempfile::tempdir().unwrap();
    let agent_dir = dir.path().join("agent");
    write_inbox_settings(&agent_dir, &json!({ "reminderIntervalMs": 30_000 }));
    let engine = std::sync::Arc::new(
        AgentSessionEngine::new(AgentEngineConfig {
            cwd: dir.path().to_path_buf(),
            agent_dir: agent_dir.clone(),
            provider: None,
            model: None,
            api_key: None,
            thinking: None,
            session_dir: None,
            session_file: None,
            faux_script: None,
            supervisor_link: None,
            telemetry_disabled: None,
            cron_store: None,
            queued_steering_probe: None,
        })
        .unwrap(),
    );
    engine.set_inbox(std::sync::Arc::clone(&inbox));
    inbox.push(
        inbox_notice(pa_types::inbox_notice::INBOX_CLASS_BASH_DONE, "waiting"),
        1_000,
    );
    crate::agent_inbox::spawn_inbox_reminder(
        std::sync::Arc::downgrade(&engine),
        &worker.core,
        &notify,
        &worker.recovery,
        &agent_dir,
    );
    // The cycle samples the 30s interval and starts its wait.
    run_reminder_cycles(std::time::Duration::from_secs(10)).await;
    // The flip lands mid-wait: the waking cycle must not admit.
    write_inbox_settings(&agent_dir, &json!({ "reminderIntervalMs": 0 }));
    run_reminder_cycles(std::time::Duration::from_secs(30)).await;
    assert!(
        reminder_rows(&worker) == 0,
        "the stale interval sample never admits after a flip to zero"
    );
    // The disabled poll keeps reading settings: a flip back re-arms.
    write_inbox_settings(&agent_dir, &json!({ "reminderIntervalMs": 30_000 }));
    for _ in 0..3 {
        run_reminder_cycles(std::time::Duration::from_millis(60_000)).await;
    }
    assert_eq!(reminder_rows(&worker), 1, "the re-armed reminder admits");
    let _ = std::fs::remove_dir_all(worker.config.socket_path.parent().unwrap());
}

/// A retired session leaves no inbox behind: the replacement's build
/// installs the next session's store, so no retired store can serve
/// reads or take appends across the swap.
#[tokio::test]
async fn a_retired_session_leaves_no_inbox_for_the_rebuild() {
    let (worker, inbox, _arrivals, _notify) = routing_state();
    let dir = tempfile::tempdir().unwrap();
    let engine = std::sync::Arc::new(
        AgentSessionEngine::new(AgentEngineConfig {
            cwd: dir.path().to_path_buf(),
            agent_dir: dir.path().join("agent"),
            provider: None,
            model: None,
            api_key: None,
            thinking: None,
            session_dir: None,
            session_file: None,
            faux_script: None,
            supervisor_link: None,
            telemetry_disabled: None,
            cron_store: None,
            queued_steering_probe: None,
        })
        .unwrap(),
    );
    engine.set_inbox(std::sync::Arc::clone(&inbox));
    assert!(engine.inbox().is_some(), "the live session's store serves");
    engine.mark_session_closed();
    engine.retire_session_runtime().await;
    assert!(
        engine.inbox().is_none(),
        "the retired store never outlives its session"
    );
    // The replacement's build installs the next session's store.
    engine.set_inbox(std::sync::Arc::new(SessionInbox::in_memory()));
    assert!(
        engine.inbox().is_some(),
        "the rebuilt session's store serves"
    );
    let _ = std::fs::remove_dir_all(worker.config.socket_path.parent().unwrap());
}

/// A worker over the faux engine (so the agent-message route has an
/// engine and a store) with its inbox attached; `created` is set
/// directly so no demand-seam build races the store install.
fn faux_worker_with_inbox_settings(
    settings_json: Option<serde_json::Value>,
) -> (Arc<Worker>, Arc<SessionInbox>, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("pa-worker-inbox-faux-{}", uuid::Uuid::new_v4()));
    let agent_dir = dir.join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    if let Some(settings) = settings_json {
        std::fs::write(agent_dir.join("settings.json"), settings.to_string()).unwrap();
    }
    let config = WorkerConfig {
        socket_path: dir.join("worker.sock"),
        supervisor_socket_path: PathBuf::new(),
        token: "token".to_string(),
        worker_instance_id: String::new(),
        active_session_id: "target-session".to_string(),
        agent_dir,
        recovery_journal_path: dir.join("recovery.jsonl"),
        telemetry_disabled: None,
        script: Some(json!({ "engine": "faux", "responses": ["ack"] })),
    };
    let worker = Arc::new(Worker::new(config, None));
    *worker.recovery.lock().unwrap() =
        Some(WorkerRecoveryJournal::open(&worker.config.recovery_journal_path).unwrap());
    worker.core.lock().unwrap().created = true;
    let inbox = Arc::new(SessionInbox::open(Some(&dir)));
    worker
        .agent_engine
        .as_ref()
        .expect("the faux engine")
        .set_inbox(std::sync::Arc::clone(&inbox));
    (worker, inbox, dir)
}

fn faux_worker_with_inbox() -> (Arc<Worker>, Arc<SessionInbox>, std::path::PathBuf) {
    faux_worker_with_inbox_settings(None)
}

/// The wrapped wire row of one child-status notice (the daemon's
/// reserved-kind delivery form).
fn child_notice_wire(message: pa_types::session::CustomMessage) -> (String, serde_json::Value) {
    let text = message.content.text();
    let wire = serde_json::to_value(pa_types::session::AgentMessage::Custom(message)).unwrap();
    (text, wire)
}

/// A minted child-status row routes into the durable inbox (the
/// agent-lifecycle class): the message waits with its sender, ONE
/// coalesced wake row replaces the loud full row, and the arrival is
/// journal busy evidence.
#[tokio::test]
async fn a_minted_child_notice_routes_into_the_inbox() {
    let (worker, inbox, dir) = faux_worker_with_inbox();
    worker.dispatch("clear_queue", &json!({})).await;
    let (text, wire) = child_notice_wire(
        pa_core::session_engine::rlm_notices::create_rlm_child_failure_message(
            "sub-9", "lane", "boom", 1_000,
        ),
    );
    let nonce = crate::child_status_notices::mint();
    let delivered = worker
        .dispatch(
            "follow_up",
            &json!({
                "message": text,
                "customMessage": wire,
                "rlmNoticeNonce": nonce,
            }),
        )
        .await;
    assert!(delivered.success, "the notice routes: {delivered:?}");
    assert_eq!(delivered.command, "follow_up");
    let (count, _, classes) = inbox.count();
    assert_eq!(count, 1, "the message waits in the durable store");
    assert_eq!(classes["child-failed"], 1);
    let messages = inbox.read(&pa_core::session_engine::inbox::InboxReadFilter::default());
    assert_eq!(messages[0].key(), Some("lane"));
    assert!(messages[0].text.contains("[child-failed child:lane]"));
    assert_eq!(messages[0].meta["error"], "boom");
    // The loud full row never parked: one short coalesced wake rides the
    // requested lane, and the strip projection refreshed.
    let rows = steering_rows(&worker);
    assert!(
        rows.is_empty(),
        "the wake rides the follow-up lane: {rows:?}"
    );
    let follow_up: Vec<(String, Option<String>, Option<String>)> = worker
        .core
        .lock()
        .unwrap()
        .follow_up
        .iter()
        .map(|item| {
            (
                item.message.clone(),
                item.queue_key.clone(),
                item.custom_message
                    .as_ref()
                    .and_then(|row| row.get("customType"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string),
            )
        })
        .collect();
    assert_eq!(follow_up.len(), 1, "one coalesced wake row: {follow_up:?}");
    let (wake, queue_key, custom_type) = &follow_up[0];
    assert!(
        wake.contains("1 new message (child-failed)"),
        "the wake counts the class: {wake}"
    );
    assert_eq!(queue_key.as_deref(), Some(INBOX_ARRIVAL_QUEUE_KEY));
    assert_eq!(
        custom_type.as_deref(),
        Some(pa_types::inbox_notice::INBOX_NOTICE_CUSTOM_TYPE),
        "the wake carries its inbox-notice twin, never the full notice row: {follow_up:?}"
    );
    // The arrival is journal busy evidence like every inbox admission.
    assert!(
        WorkerRecoveryJournal::read_interrupted(&worker.config.recovery_journal_path),
        "the routed notice is live work"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `agentInbox.enabled: false` keeps the minted child-status row direct:
/// the full row parks on the follow-up lane and nothing lands in a store.
#[tokio::test]
async fn the_inbox_kill_switch_keeps_the_child_notice_row_direct() {
    let (worker, inbox, dir) = faux_worker_with_inbox();
    worker.dispatch("clear_queue", &json!({})).await;
    std::fs::create_dir_all(&worker.config.agent_dir).unwrap();
    std::fs::write(
        worker.config.agent_dir.join("settings.json"),
        json!({ "agentInbox": { "enabled": false } }).to_string(),
    )
    .unwrap();
    let (text, wire) = child_notice_wire(
        pa_core::session_engine::rlm_notices::create_rlm_child_terminal_notice(
            &pa_core::session_engine::rlm_notices::RlmChildTerminalNotice::CompletedWithoutReply {
                child_id: "sub-1".to_string(),
                session_name: "lane".to_string(),
                last_assistant_text_preview: None,
            },
            2_000,
        ),
    );
    let nonce = crate::child_status_notices::mint();
    let delivered = worker
        .dispatch(
            "follow_up",
            &json!({
                "message": text,
                "customMessage": wire,
                "rlmNoticeNonce": nonce,
            }),
        )
        .await;
    assert!(delivered.success, "the direct row parks: {delivered:?}");
    assert_eq!(inbox.count().0, 0, "the disabled inbox takes nothing");
    let core = worker.core.lock().unwrap();
    let parked = core.follow_up.front().expect("the full row parked");
    assert!(
        parked.custom_message.is_some(),
        "the direct route keeps the full row"
    );
    assert_eq!(parked.message, text);
    assert!(core.steering.is_empty());
    drop(core);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A clear drops unread inbox-routed agent messages and the wake rows
/// that referred to them: an emptied inbox leaves no stale notice or
/// reminder, and the withdrawal replays across a reopen.
#[tokio::test]
async fn a_clear_drops_unread_agent_messages_and_their_wake_rows() {
    let (worker, inbox, dir) = faux_worker_with_inbox();
    worker.dispatch("clear_queue", &json!({})).await;
    // A busy-window delivery routes into the durable store and queues
    // ONE short notice; a reminder tick then queues the count row.
    worker.core.lock().unwrap().busy = true;
    let mut subscription = worker.events.subscribe();
    let delivered = worker
        .dispatch(
            "worker_deliver_message",
            &json!({
                "targetActiveSessionId": "target-session",
                "message": "peer note",
                "sender": { "activeSessionId": "peer-1", "sessionName": "peer" },
            }),
        )
        .await;
    assert!(delivered.success, "delivery failed: {delivered:?}");
    assert_eq!(inbox.count().0, 1, "the message waits in the store");
    // The delivery refreshes the queue-strip projection like the direct
    // route does: the queued notice lands as a session_action_update.
    let mut frames = Vec::new();
    while let Ok(frame) = subscription.try_recv() {
        if frame.outbound_type == "session_event" {
            if let Ok(outbound) = serde_json::from_slice::<serde_json::Value>(&frame.payload) {
                frames.push(outbound["event"].clone());
            }
        }
    }
    assert!(
        frames.iter().any(|event| {
            event.get("type").and_then(Value::as_str) == Some("session_action_update")
                && event.to_string().contains("Inbox:")
        }),
        "the queued notice reached the action projection: {frames:?}"
    );
    admit_inbox_reminder(
        &worker.recovery,
        &worker.core,
        &worker.work_notify,
        &inbox,
        || false,
        None,
    );
    assert_eq!(reminder_rows(&worker), 1, "the reminder row queued");
    let cleared = worker.dispatch("agent_messages_clear", &json!({})).await;
    assert!(cleared.success, "clear failed: {cleared:?}");
    // The reply reports the withdrawn inbox prompt like the direct
    // route's marker rows (never an empty set over records it removed):
    // the wake row rode steering, so the prompt reports under steering.
    // Mutation: dropping the withdrawn-texts wiring returns the empty
    // shape while the removal assertions below still pass - exactly the
    // report-only regression the finding named.
    assert_eq!(
        cleared.data,
        Some(json!({ "steering": ["[agent-message from peer]\n\npeer note"], "followUp": [] })),
        "the clear reports the withdrawn inbox prompt"
    );
    assert_eq!(
        inbox.count().0,
        0,
        "the durable record leaves with the clear"
    );
    let rows = steering_rows(&worker);
    assert!(
        rows.is_empty(),
        "no stale wake row survives the emptied inbox: {rows:?}"
    );
    // The withdrawal replays: a reopened store stays empty.
    let reopened = SessionInbox::open(Some(&dir));
    assert_eq!(
        reopened.count(),
        (0, None, std::collections::BTreeMap::new())
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The inbox is never capped: deliveries past the direct route's pending
/// bound are all admitted, and every one waits in the inbox.
#[tokio::test]
async fn inbox_agent_messages_past_the_pending_bound_are_all_admitted() {
    let (worker, inbox, dir) = faux_worker_with_inbox();
    worker.dispatch("clear_queue", &json!({})).await;
    worker.core.lock().unwrap().busy = true;
    let total = DEFAULT_AGENT_MESSAGE_MAX_PENDING_PER_SESSION + 5;
    for index in 0..total {
        let delivered = worker
            .dispatch(
                "worker_deliver_message",
                &json!({
                    "targetActiveSessionId": "target-session",
                    "message": format!("message {index}"),
                    "sender": { "activeSessionId": "peer-1" },
                }),
            )
            .await;
        assert!(delivered.success, "delivery {index} admits: {delivered:?}");
    }
    assert_eq!(inbox.count().0, total, "every delivery waits in the inbox");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A closing session refuses inbox-routed deliveries, with or without a
/// store: no row or wake would announce the message, so the sender sees
/// the failure instead of a receipt.
#[tokio::test]
async fn a_closed_session_refuses_the_delivery_with_or_without_a_store() {
    let (worker, inbox, dir) = faux_worker_with_inbox();
    worker.dispatch("clear_queue", &json!({})).await;
    let engine = worker.agent_engine.as_ref().expect("the faux engine");
    engine.mark_session_closed();
    let refused = deliver_agent_message(&worker, "for the journal").await;
    assert_eq!(
        refused.error.as_deref(),
        Some("Target session is closed"),
        "{refused:?}"
    );
    assert_eq!(inbox.count().0, 0, "nothing lands in the store");
    // The retired session (no store) refuses the same way.
    engine.clear_inbox();
    let refused = deliver_agent_message(&worker, "into the void").await;
    assert_eq!(
        refused.error.as_deref(),
        Some("Target session is closed"),
        "{refused:?}"
    );
    assert!(
        steering_rows(&worker).is_empty(),
        "no row lands on a closing session"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A clear takes every waiting agent message, announced or not; a pause
/// takes no inbox record at all.
#[tokio::test]
async fn a_clear_takes_every_waiting_agent_message_and_a_pause_takes_none() {
    let (worker, inbox, dir) = faux_worker_with_inbox();
    worker.dispatch("clear_queue", &json!({})).await;
    worker.core.lock().unwrap().busy = true;
    assert!(deliver_agent_message(&worker, "announced").await.success);
    // The delivery: the turn runner pops the notice row off the lane.
    assert!(worker.core.lock().unwrap().steering.pop_front().is_some());
    assert!(deliver_agent_message(&worker, "unannounced").await.success);
    let paused = worker.dispatch("agent_messages_pause", &json!({})).await;
    assert!(paused.success, "{paused:?}");
    assert_eq!(inbox.count().0, 2, "a pause leaves every inbox record");
    assert_eq!(arrival_rows(&worker), 1, "the batch's notice stays queued");
    worker.dispatch("agent_messages_resume", &json!({})).await;
    let cleared = worker.dispatch("agent_messages_clear", &json!({})).await;
    assert_eq!(
        cleared.data,
        Some(json!({
            "steering": [
                "[agent-message from peer-1]\n\nannounced",
                "[agent-message from peer-1]\n\nunannounced"
            ],
            "followUp": []
        })),
        "the clear takes every waiting agent message"
    );
    assert_eq!(inbox.count().0, 0);
    assert_eq!(arrival_rows(&worker), 0, "the emptied inbox drops its row");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The kill switch strands no queued notice: an arrival row admitted
/// while the inbox was on stays queued after `agentInbox.enabled` flips
/// to false, next to the direct row the disabled route delivers, and its
/// message stays readable.
#[tokio::test]
async fn a_kill_switch_flip_keeps_the_queued_arrival_row_and_its_message() {
    let (worker, inbox, dir) = faux_worker_with_inbox();
    worker.dispatch("clear_queue", &json!({})).await;
    worker.core.lock().unwrap().busy = true;
    assert!(
        deliver_agent_message(&worker, "before the flip")
            .await
            .success
    );
    write_inbox_settings(&worker.config.agent_dir, &json!({ "enabled": false }));
    let direct = deliver_agent_message(&worker, "after the flip").await;
    assert!(direct.success, "{direct:?}");
    assert_eq!(arrival_rows(&worker), 1, "the queued notice still delivers");
    assert_eq!(inbox.count().0, 1, "the message stays readable");
    let _ = std::fs::remove_dir_all(&dir);
}

/// `clear_queue` keeps the arrival row while its batch waits unannounced
/// (nothing else would wake the agent for it) and clears every other row.
#[tokio::test]
async fn clear_queue_keeps_the_arrival_row_of_an_unannounced_batch() {
    let (worker, inbox, dir) = faux_worker_with_inbox();
    worker.dispatch("clear_queue", &json!({})).await;
    worker.core.lock().unwrap().busy = true;
    assert!(deliver_agent_message(&worker, "waiting").await.success);
    worker
        .dispatch(
            "steer",
            &json!({ "activeSessionId": "target-session", "message": "client text" }),
        )
        .await;
    let cleared = worker.dispatch("clear_queue", &json!({})).await;
    assert_eq!(
        cleared.data,
        Some(json!({ "steering": ["client text"], "followUp": [] }))
    );
    assert_eq!(steering_rows(&worker).len(), 1, "only one row stays");
    assert_eq!(arrival_rows(&worker), 1, "the arrival row stays");
    assert_eq!(inbox.count().0, 1);
    let _ = std::fs::remove_dir_all(&dir);
}

/// An open-session delivery is atomic with the session swap too: a store
/// the `create` replacement already retired refuses the append instead of
/// accepting a notice the replacement session cannot read, and the wake
/// row never queues for the replacement. Mutation: dropping the identity
/// check lands the notice in the retired store (both pins red).
#[tokio::test]
async fn a_replaced_inbox_refuses_the_open_sessions_append() {
    let (worker, inbox, dir) = faux_worker_with_inbox();
    worker.dispatch("clear_queue", &json!({})).await;
    let engine = worker.agent_engine.as_ref().expect("the faux engine");
    // The replacement installs the next session's store.
    let replacement = Arc::new(SessionInbox::open(Some(&dir.join("replacement"))));
    engine.set_inbox(std::sync::Arc::clone(&replacement));
    let refused = admit_inbox_notice(
        &worker.recovery,
        &worker.core,
        &worker.work_notify,
        &inbox,
        &worker.inbox_arrivals,
        inbox_notice(
            pa_types::inbox_notice::INBOX_CLASS_AGENT_MESSAGE,
            "for the retired store",
        ),
        Lane::Steering,
        || false,
        Some(engine.as_ref()),
    );
    assert_eq!(
        refused.as_ref().err().map(String::as_str),
        Some("Target session is closed"),
        "the retired store refuses the accepted delivery: {refused:?}"
    );
    assert_eq!(inbox.count().0, 0, "nothing landed in the retired store");
    assert_eq!(
        replacement.count().0,
        0,
        "nothing leaked into the replacement"
    );
    assert!(
        steering_rows(&worker).is_empty(),
        "no wake row queues for the replacement: {:?}",
        steering_rows(&worker)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A follow-up arrival never demotes a queued steering notice: the batch
/// keeps the most urgent lane it has already ridden.
#[tokio::test]
async fn a_follow_up_arrival_keeps_a_queued_steering_notice() {
    let (worker, inbox, arrivals, notify) = routing_state();
    worker.dispatch("clear_queue", &json!({})).await;
    worker.core.lock().unwrap().busy = true;
    let _ = admit_inbox_notice(
        &worker.recovery,
        &worker.core,
        &notify,
        &inbox,
        &arrivals,
        inbox_notice(pa_types::inbox_notice::INBOX_CLASS_BASH_DONE, "first"),
        Lane::Steering,
        || false,
        None,
    );
    let _ = admit_inbox_notice(
        &worker.recovery,
        &worker.core,
        &notify,
        &inbox,
        &arrivals,
        inbox_notice(pa_types::inbox_notice::INBOX_CLASS_AGENT_MESSAGE, "second"),
        Lane::FollowUp,
        || false,
        None,
    );
    let core = worker.core.lock().unwrap();
    assert!(
        core.steering
            .iter()
            .any(|item| item.queue_key.as_deref() == Some(INBOX_ARRIVAL_QUEUE_KEY)),
        "the notice stays on the steering lane"
    );
    assert!(
        !core
            .follow_up
            .iter()
            .any(|item| item.queue_key.as_deref() == Some(INBOX_ARRIVAL_QUEUE_KEY)),
        "the follow-up arrival never demotes it"
    );
    drop(core);
    let _ = std::fs::remove_dir_all(worker.config.socket_path.parent().unwrap());
}

/// The queued arrival row is daemon-owned: a raw `mutate_queued_message`
/// replace against it is refused (the row carries the custom twin, and
/// the strip — which walks only the user-typed rows — never offers it
/// for editing), so the row keeps its identity and the next arrival
/// coalesces into the one daemon-authored notice.
#[tokio::test]
async fn a_replace_of_an_arrival_row_is_refused_and_the_next_arrival_coalesces() {
    let (worker, inbox, arrivals, notify) = routing_state();
    worker.core.lock().unwrap().created = true;
    worker.dispatch("clear_queue", &json!({})).await;
    worker.core.lock().unwrap().busy = true;
    let _ = admit_inbox_notice(
        &worker.recovery,
        &worker.core,
        &notify,
        &inbox,
        &arrivals,
        inbox_notice(pa_types::inbox_notice::INBOX_CLASS_BASH_DONE, "first"),
        Lane::Steering,
        || false,
        None,
    );
    // The queue strip addresses the row by its visible preview.
    let queued_preview = steering_rows(&worker)[0]
        .1
        .clone()
        .expect("the notice preview");
    let refused = worker
        .dispatch(
            "mutate_queued_message",
            &json!({
                "activeSessionId": "target-session",
                "lane": "steering",
                "index": 0,
                "expectedText": queued_preview,
                "mutation": { "type": "replace", "text": "user instruction" },
            }),
        )
        .await;
    assert!(refused.success, "the command itself answers: {refused:?}");
    assert_eq!(
        refused.data,
        Some(json!({ "status": "rejected" })),
        "the daemon refuses a replace of the twin-carrying arrival row: {refused:?}"
    );
    let _ = admit_inbox_notice(
        &worker.recovery,
        &worker.core,
        &notify,
        &inbox,
        &arrivals,
        inbox_notice(
            pa_types::inbox_notice::INBOX_CLASS_FACTORY_PROGRESS,
            "second",
        ),
        Lane::Steering,
        || false,
        None,
    );
    let rows = steering_rows(&worker);
    assert_eq!(
        rows.len(),
        1,
        "the next arrival coalesces into the one daemon-authored row: {rows:?}"
    );
    assert!(
        rows.iter().all(
            |(text, _, _)| text.starts_with("<harness_notice kind=\"inbox\" ")
                && text.contains("2 new messages (1 bash-done, 1 factory-progress)")
        ),
        "the row stays the coalesced notice, never a user instruction: {rows:?}"
    );
    let _ = std::fs::remove_dir_all(worker.config.socket_path.parent().unwrap());
}

/// The wake-row refresh retracts the queued notice and reminder once the
/// store empties, and re-renders them over a surviving batch.
#[tokio::test]
async fn the_wake_row_refresh_follows_the_live_store() {
    let (worker, inbox, arrivals, notify) = routing_state();
    worker.dispatch("clear_queue", &json!({})).await;
    worker.core.lock().unwrap().busy = true;
    let _ = admit_inbox_notice(
        &worker.recovery,
        &worker.core,
        &notify,
        &inbox,
        &arrivals,
        inbox_notice(pa_types::inbox_notice::INBOX_CLASS_BASH_DONE, "first"),
        Lane::Steering,
        || false,
        None,
    );
    let _ = admit_inbox_notice(
        &worker.recovery,
        &worker.core,
        &notify,
        &inbox,
        &arrivals,
        inbox_notice(
            pa_types::inbox_notice::INBOX_CLASS_FACTORY_PROGRESS,
            "second",
        ),
        Lane::Steering,
        || false,
        None,
    );
    admit_inbox_reminder(
        &worker.recovery,
        &worker.core,
        &worker.work_notify,
        &inbox,
        || false,
        None,
    );
    // The coalesced arrival twin's admission identity: the re-render
    // below must move only its content, never re-mint the row.
    let admitted_at = {
        let core = worker.core.lock().unwrap();
        let item = core
            .steering
            .iter()
            .find(|item| item.queue_key.as_deref() == Some(INBOX_ARRIVAL_QUEUE_KEY))
            .expect("the coalesced arrival row");
        item.custom_message.as_ref().expect("the arrival twin")["timestamp"]
            .as_u64()
            .expect("the twin's admission timestamp")
    };
    // A targeted read takes the bash-done message: the batch trims and
    // both rows re-render over what is left.
    let taken = inbox.read(&pa_core::session_engine::inbox::InboxReadFilter {
        class: Some(pa_types::inbox_notice::INBOX_CLASS_BASH_DONE.to_string()),
        ..Default::default()
    });
    assert_eq!(taken.len(), 1);
    assert!(
        refresh_inbox_wake_rows(&worker.core, &arrivals, &inbox),
        "the partial drain re-render reports the change"
    );
    let rows = steering_rows(&worker);
    assert!(
        rows.iter().any(
            |(text, preview, _)| text.contains("1 new message (factory-progress)")
                && preview.as_deref() == Some("Inbox: 1 new message (factory-progress)")
        ),
        "the notice re-rendered over the surviving batch: {rows:?}"
    );
    // The COMPLETE twin re-rendered with the row (the re-render's whole
    // point: delivery reads the twin, so a stale custom row would hand
    // the model an old batch), while every identity field keeps the
    // admission — exactly the builder's row, content included.
    let (twin, row_message) = {
        let core = worker.core.lock().unwrap();
        let item = core
            .steering
            .iter()
            .find(|item| item.queue_key.as_deref() == Some(INBOX_ARRIVAL_QUEUE_KEY))
            .expect("the re-rendered arrival row");
        (
            item.custom_message.clone().expect("the arrival twin"),
            item.message.clone(),
        )
    };
    assert_eq!(
        twin["content"], row_message,
        "the twin's content is the row's model-visible text: {twin:?}"
    );
    let (count, _, _) = inbox.count();
    let (_, expected_text) = super::inbox_router::notice_text(&arrivals.lock().unwrap(), count);
    let expected_text = inbox.with_persistence_error_clause(expected_text);
    assert_eq!(
        twin,
        pa_core::session_engine::inbox::create_inbox_notice_row(
            &expected_text,
            pa_types::inbox_notice::INBOX_NOTICE_CLASS_ARRIVAL,
            arrivals.lock().unwrap().len(),
            true,
            false,
            false,
            false,
            admitted_at,
        ),
        "the twin re-rendered its content and kept its admission identity"
    );
    assert!(
        rows.iter().any(|(text, _, _)| text
            .starts_with("<harness_notice kind=\"inbox_reminder\">1 message still waiting")),
        "the reminder re-rendered with the live count: {rows:?}"
    );
    // A restart restores the row without its batch: the refresh rebuilds
    // coverage over the waiting set instead of dropping a wake unread
    // messages still need.
    {
        arrivals.lock().unwrap().clear();
        refresh_inbox_wake_rows(&worker.core, &arrivals, &inbox);
        let rows = steering_rows(&worker);
        assert!(
            rows.iter()
                .any(|(text, _, _)| text.contains("1 new message (factory-progress)")),
            "the recovered row survives with the waiting message: {rows:?}"
        );
    }
    // The final drain empties the store: both rows retract.
    let rest = inbox.read(&pa_core::session_engine::inbox::InboxReadFilter::default());
    assert_eq!(rest.len(), 1);
    refresh_inbox_wake_rows(&worker.core, &arrivals, &inbox);
    let rows = steering_rows(&worker);
    assert!(
        rows.is_empty(),
        "an emptied store leaves no stale wake row: {rows:?}"
    );
    let _ = std::fs::remove_dir_all(worker.config.socket_path.parent().unwrap());
}

/// The read hook retracts the wake rows and refreshes the queue-strip
/// projection for subscribed clients (the kernel's read handler runs the
/// engine's installed seam after every drain).
#[tokio::test]
async fn the_read_hook_refreshes_the_wake_rows_and_their_action_events() {
    let (worker, inbox, _dir) = faux_worker_with_inbox();
    worker.dispatch("clear_queue", &json!({})).await;
    worker.core.lock().unwrap().busy = true;
    let mut subscription = worker.events.subscribe();
    // The delivery routes into the store, queues the notice, and emits
    // the strip refresh (the direct route's parity).
    let delivered = worker
        .dispatch(
            "worker_deliver_message",
            &json!({
                "targetActiveSessionId": "target-session",
                "message": "waiting",
                "sender": { "activeSessionId": "peer-1" },
            }),
        )
        .await;
    assert!(delivered.success, "delivery failed: {delivered:?}");
    assert_eq!(inbox.count().0, 1);
    admit_inbox_reminder(
        &worker.recovery,
        &worker.core,
        &worker.work_notify,
        &inbox,
        || false,
        None,
    );
    let delivery_frames = {
        let mut frames = Vec::new();
        while let Ok(frame) = subscription.try_recv() {
            if frame.outbound_type == "session_event" {
                if let Ok(outbound) = serde_json::from_slice::<serde_json::Value>(&frame.payload) {
                    frames.push(outbound["event"].clone());
                }
            }
        }
        frames
    };
    assert!(
        delivery_frames.iter().any(|event| {
            event.get("type").and_then(Value::as_str) == Some("session_action_update")
        }),
        "the delivery refreshed the strip: {delivery_frames:?}"
    );
    // The agent reads: the store drains, then the installed seam runs.
    let drained = inbox.read(&pa_core::session_engine::inbox::InboxReadFilter::default());
    assert_eq!(drained.len(), 1);
    let hook = worker
        .agent_engine
        .as_ref()
        .expect("the faux engine")
        .inbox_read_hook()
        .expect("the worker installed the seam");
    hook(&inbox);
    let rows = steering_rows(&worker);
    assert!(
        rows.is_empty(),
        "the drain hook retracts the stale rows: {rows:?}"
    );
    let hook_frames = {
        let mut frames = Vec::new();
        while let Ok(frame) = subscription.try_recv() {
            if frame.outbound_type == "session_event" {
                if let Ok(outbound) = serde_json::from_slice::<serde_json::Value>(&frame.payload) {
                    frames.push(outbound["event"].clone());
                }
            }
        }
        frames
    };
    assert!(
        hook_frames.iter().any(|event| {
            event.get("type").and_then(Value::as_str) == Some("session_action_update")
        }),
        "the retraction refreshed the strip: {hook_frames:?}"
    );
    // A late strip refresh over the drained state recomputes under the
    // emission lock and stays silent: the drained notice is never
    // republished from a stale copy.
    crate::worker::emit_action_update_fresh(&worker.core, &worker.events).unwrap();
    assert!(
        subscription.try_recv().is_err(),
        "a refresh over the already-published strip stays silent"
    );
    let _ = std::fs::remove_dir_all(worker.config.socket_path.parent().unwrap());
}

/// A live batch drained to nothing drops its arrival row (older unread
/// mail keeps its reminder); only an unknown recovered batch rebuilds.
#[tokio::test]
async fn a_drained_live_batch_drops_its_row_without_rebuilding() {
    let (worker, inbox, arrivals, notify) = routing_state();
    worker.dispatch("clear_queue", &json!({})).await;
    worker.core.lock().unwrap().busy = true;
    // An older message waits without ever being covered by the row.
    inbox.push(
        inbox_notice(pa_types::inbox_notice::INBOX_CLASS_BASH_DONE, "older"),
        500,
    );
    let _ = admit_inbox_notice(
        &worker.recovery,
        &worker.core,
        &notify,
        &inbox,
        &arrivals,
        inbox_notice(pa_types::inbox_notice::INBOX_CLASS_BASH_DONE, "covered"),
        Lane::Steering,
        || false,
        None,
    );
    // The read takes the covered arrival only; the live batch trims to
    // nothing while the older message stays.
    let taken = inbox.read(&pa_core::session_engine::inbox::InboxReadFilter {
        since_ms: Some(1_000),
        ..Default::default()
    });
    assert_eq!(taken.len(), 1);
    assert_eq!(inbox.count().0, 1, "the older message waits");
    refresh_inbox_wake_rows(&worker.core, &arrivals, &inbox);
    let rows = steering_rows(&worker);
    assert!(
        rows.is_empty(),
        "the drained live batch drops its row instead of re-announcing: {rows:?}"
    );
    let _ = std::fs::remove_dir_all(worker.config.socket_path.parent().unwrap());
}

/// A restored queue snapshot's arrival row comes back with an EMPTY
/// process-local batch (the batch is runtime routing state, never
/// persisted). Collecting its bash notice must reconcile against the
/// durable waiters: the shared refresh refills the batch from the live
/// messages, so the surviving unread message keeps its re-rendered wake
/// instead of the row vanishing as if the inbox were empty.
#[tokio::test]
async fn a_recovered_empty_arrivals_batch_keeps_the_remaining_wake_after_bash_collection() {
    let (worker, inbox, arrivals, notify) = routing_state();
    worker.dispatch("clear_queue", &json!({})).await;
    worker.core.lock().unwrap().busy = true;
    let _ = admit_inbox_notice(
        &worker.recovery,
        &worker.core,
        &notify,
        &inbox,
        &arrivals,
        bash_done_notice(4321, "sleep 1"),
        Lane::Steering,
        || false,
        None,
    );
    let _ = admit_inbox_notice(
        &worker.recovery,
        &worker.core,
        &notify,
        &inbox,
        &arrivals,
        inbox_notice(
            pa_types::inbox_notice::INBOX_CLASS_FACTORY_PROGRESS,
            "recovery survivor full body",
        ),
        Lane::Steering,
        || false,
        None,
    );
    let initial_waiting = inbox.waiting_messages();
    assert_eq!(initial_waiting.len(), 2);
    let (persisted_steering, persisted_follow_up, _) = super::queue::restore_queue_snapshot(
        worker
            .recovery
            .lock()
            .unwrap()
            .as_ref()
            .expect("the recovery journal is open"),
        "target-session",
    );
    assert!(persisted_follow_up.is_empty());
    assert_eq!(persisted_steering.len(), 1);
    assert_eq!(
        persisted_steering[0].queue_key.as_deref(),
        Some(INBOX_ARRIVAL_QUEUE_KEY)
    );
    assert_eq!(
        persisted_steering[0].message,
        super::inbox_router::notice_text(&initial_waiting, 2).1
    );

    // Restore the durable queue and a freshly opened inbox, while the
    // process-local arrival batch starts empty as it does on worker
    // construction.
    let (steering, follow_up, suspended) = super::queue::restore_queue_snapshot(
        worker
            .recovery
            .lock()
            .unwrap()
            .as_ref()
            .expect("the recovery journal is open"),
        "target-session",
    );
    {
        let mut core = worker.core.lock().unwrap();
        core.steering = steering;
        core.follow_up = follow_up;
        core.queued_input_suspended = suspended;
    }
    let session_dir = worker
        .config
        .recovery_journal_path
        .parent()
        .expect("the session directory")
        .to_path_buf();
    drop(inbox);
    drop(arrivals);
    let inbox = Arc::new(SessionInbox::open(Some(&session_dir)));
    let arrivals = pa_core::session_engine::inbox::InboxArrivals::default();
    assert!(arrivals.lock().unwrap().is_empty());
    assert_eq!(inbox.waiting_messages(), initial_waiting);

    withdraw_bash_completion_notice(
        &worker.recovery,
        &worker.core,
        Some((&inbox, &arrivals)),
        &crate::engine::BashConsumedNotice {
            pid: 4321,
            command: "sleep 1".to_string(),
        },
        None,
    );

    let remaining = inbox.waiting_messages();
    assert_eq!(remaining, vec![initial_waiting[1].clone()]);
    assert_eq!(remaining[0].meta["text"], "recovery survivor full body");
    assert_eq!(arrivals.lock().unwrap().as_slice(), remaining.as_slice());
    let (expected_preview, expected_text) = super::inbox_router::notice_text(&remaining, 1);
    assert_eq!(
        steering_rows(&worker),
        vec![(expected_text, Some(expected_preview), true)],
        "the persisted wake is re-rendered for the surviving unread message"
    );
    let _ = std::fs::remove_dir_all(worker.config.socket_path.parent().unwrap());
}

/// The wake predicate classifies the queued rows: a bash-done arrival row
/// is wakeable input, a cell-done-only arrival row is not (its own turn
/// boundary delivers it), a backgrounded cell's full completion row is
/// not, and a restored arrival row without the stored bit stays
/// conservatively wakeable.
#[test]
fn the_wake_predicate_classifies_the_queued_rows() {
    fn item(custom_message: Option<serde_json::Value>) -> QueuedItem {
        QueuedItem {
            priority: crate::worker::QueuePriority::Background,
            preview: None,
            message: "row".to_string(),
            custom_message,
            agent_message: None,
            queue_key: None,
            admission_id: None,
            images: Vec::new(),
            done: None,
            queue_visible: true,
            policy: crate::worker::TurnPolicy::Injected,
            forced_batch: false,
        }
    }
    // A plain user row (no custom twin) is wakeable.
    assert!(row_wakes_a_cell(&item(None)));
    // A bash-done arrival row (the stored bit from a wakeable batch) is wakeable.
    let bash_arrival = pa_core::session_engine::inbox::create_inbox_notice_row(
        "[inbox 12:00 UTC] 1 new message (bash-done)",
        pa_types::inbox_notice::INBOX_NOTICE_CLASS_ARRIVAL,
        1,
        true,
        false,
        true,
        false,
        1_730_000_000_000,
    );
    assert!(row_wakes_a_cell(&item(Some(bash_arrival))));
    // A cell-done-only arrival batch never ends a running cell's wait.
    let cell_only_arrival = pa_core::session_engine::inbox::create_inbox_notice_row(
        "[inbox 12:00 UTC] 1 new message (cell-done)",
        pa_types::inbox_notice::INBOX_NOTICE_CLASS_ARRIVAL,
        1,
        false,
        false,
        false,
        false,
        1_730_000_000_000,
    );
    assert!(!row_wakes_a_cell(&item(Some(cell_only_arrival))));
    // A backgrounded cell's own completion row never wakes a later cell.
    let cell_done_row = serde_json::to_value(
        pa_core::session_engine::messages::create_background_cell_completion_message(
            "cell-1",
            "ok",
            1_200,
            "wait-budget:200",
            "done",
            &[],
            1_730_000_000_000,
        ),
    )
    .unwrap();
    assert!(!row_wakes_a_cell(&item(Some(cell_done_row))));
    // A restored arrival row without the eligibility bit is conservatively
    // wakeable: one extra detach, never a lost steer.
    let mut restored = pa_core::session_engine::inbox::create_inbox_notice_row(
        "[inbox 12:00 UTC] 1 new message (cell-done)",
        pa_types::inbox_notice::INBOX_NOTICE_CLASS_ARRIVAL,
        1,
        true,
        false,
        false,
        false,
        1_730_000_000_000,
    );
    restored
        .get_mut("details")
        .and_then(serde_json::Value::as_object_mut)
        .unwrap()
        .remove("wakesCell");
    assert!(row_wakes_a_cell(&item(Some(restored))));
}

/// Default `auto` routing uses the held, coalescing inbox path: quiet 1-2 item
/// arrivals keep full verbatim agent messages inline in the wake row, honor
/// `idleDebounceMs`, and switch to pull-only summary rows once rapid arrivals
/// cross `burstThreshold`.
#[tokio::test]
async fn auto_routing_coalesces_with_hold_keeps_agent_messages_verbatim_and_switches_to_pull_on_burst(
) {
    let (worker, inbox, dir) = faux_worker_with_inbox_settings(Some(json!({
        "agentInbox": { "burstThreshold": 4 }
    })));
    worker.dispatch("clear_queue", &json!({})).await;
    worker.core.lock().unwrap().busy = true;

    // 1st delivery (long agent message): enters durable inbox, coalesces into
    // one wake row, and stays verbatim without truncation.
    let long_body = format!("START_LINE\n{}\nEND_LINE", "z".repeat(4_500));
    assert!(deliver_agent_message(&worker, &long_body).await.success);
    assert_eq!(inbox.count().0, 1);
    assert_eq!(arrival_rows(&worker), 1);
    let rows = steering_rows(&worker);
    assert!(rows[0].0.contains("START_LINE"));
    assert!(rows[0].0.contains(&long_body));
    assert!(!rows[0].0.contains("chars omitted"));

    // 2nd delivery coalesces into the same wake row (still <= 2 items, quiet).
    assert!(deliver_agent_message(&worker, "second ping").await.success);
    assert_eq!(inbox.count().0, 2);
    assert_eq!(arrival_rows(&worker), 1, "arrivals coalesce into one wake");

    // Crossing `burstThreshold` (4 in burst window) forces pull-only summary
    // even if only 1-2 items remain after a drain.
    assert!(deliver_agent_message(&worker, "third ping").await.success);
    assert!(deliver_agent_message(&worker, "burst four").await.success);
    assert_eq!(inbox.count().0, 4);
    assert_eq!(arrival_rows(&worker), 1);
    let rows = steering_rows(&worker);
    let arrival_msg = rows.last().expect("arrival row").0.as_str();
    assert!(
        arrival_msg.starts_with("<harness_notice kind=\"inbox\" "),
        "pull-mode notice uses closed harness_notice tag: {arrival_msg}"
    );
    assert!(
        !arrival_msg.contains("[inbox"),
        "pull-mode notice must not emit bracket header: {arrival_msg}"
    );
    assert!(
        !arrival_msg.contains("burst four"),
        "burst arrival row must stay summary-only: {arrival_msg}"
    );
    assert!(arrival_msg.contains("rlm.inbox.read()"));

    let _ = std::fs::remove_dir_all(&dir);
}

/// Explicit `mode: "pull"` keeps even a single quiet arrival summary-only in
/// the inbox store so every notice waits for `rlm.inbox.read()`.
#[tokio::test]
async fn pull_mode_keeps_single_quiet_arrival_summary_only() {
    let (worker, inbox, dir) = faux_worker_with_inbox_settings(Some(json!({
        "agentInbox": { "mode": "pull" }
    })));
    worker.dispatch("clear_queue", &json!({})).await;
    worker.core.lock().unwrap().busy = true;

    assert!(
        deliver_agent_message(&worker, "quiet body marker")
            .await
            .success
    );
    assert_eq!(inbox.count().0, 1);
    assert_eq!(arrival_rows(&worker), 1);
    let rows = steering_rows(&worker);
    assert!(
        rows[0].0.starts_with("<harness_notice kind=\"inbox\" "),
        "pull mode emits closed harness_notice: {}",
        rows[0].0
    );
    assert!(
        !rows[0].0.contains("quiet body marker"),
        "pull mode must not inline item body: {}",
        rows[0].0
    );
    assert!(rows[0].0.contains("rlm.inbox.read()"));

    let _ = std::fs::remove_dir_all(&dir);
}

/// The `agentInbox.enabled: false` kill switch restores direct verbatim
/// delivery without routing through the inbox store.
#[tokio::test]
async fn agent_inbox_disabled_kill_switch_delivers_long_message_verbatim() {
    let (worker, inbox, dir) = faux_worker_with_inbox_settings(Some(json!({
        "agentInbox": { "enabled": false }
    })));
    worker.dispatch("clear_queue", &json!({})).await;
    worker.core.lock().unwrap().busy = true;

    let long_body = format!("BEGIN_{}_END", "x".repeat(2_000));
    assert!(deliver_agent_message(&worker, &long_body).await.success);
    assert_eq!(inbox.count().0, 0);
    let rows = steering_rows(&worker);
    assert_eq!(rows.len(), 1);
    assert!(
        rows[0].0.contains(&long_body),
        "kill switch keeps full body"
    );
    assert!(
        !rows[0].0.contains("chars omitted"),
        "kill switch must not truncate: {}",
        rows[0].0
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// Burst pull-mode routing decided during arrival must survive a longer
/// `successHoldMs` wait even if the shorter `burstWindowMs` ages out before
/// wake delivery (`allow_inline` flips back to `true`).
#[tokio::test]
async fn burst_pull_routing_survives_success_hold_after_burst_window_expires() {
    let (worker, inbox, arrivals, _notify) = routing_state();
    worker.dispatch("clear_queue", &json!({})).await;

    let n1 = pa_core::session_engine::inbox::InboxNotice {
        class: pa_types::inbox_notice::INBOX_CLASS_BASH_DONE,
        sender: None,
        text: "first ok output".to_string(),
        meta: serde_json::from_value(json!({ "command": "echo one", "exitCode": 0 })).unwrap(),
    };
    let n2 = pa_core::session_engine::inbox::InboxNotice {
        class: pa_types::inbox_notice::INBOX_CLASS_BASH_DONE,
        sender: None,
        text: "second ok output".to_string(),
        meta: serde_json::from_value(json!({ "command": "echo two", "exitCode": 0 })).unwrap(),
    };
    let mut core = worker.core.lock().unwrap();
    admit_inbox_notice_locked_with_route(
        &mut core,
        &inbox,
        &arrivals,
        n1,
        std::time::Duration::from_secs(30),
        true,
        Lane::Steering,
        || false,
        None,
    )
    .expect("admit first notice");
    admit_inbox_notice_locked_with_route(
        &mut core,
        &inbox,
        &arrivals,
        n2,
        std::time::Duration::from_secs(30),
        false,
        Lane::Steering,
        || false,
        None,
    )
    .expect("admit burst notice");
    let mut row = core.steering.pop_front().expect("queued arrival row");
    deliver_inbox_arrival_row_for_route_locked(&mut core, &mut row, &arrivals, &inbox, true);
    assert!(
        core.inbox_shown_unaccepted.is_empty(),
        "burst batch must not auto-mark bash completions read on delivery"
    );
    assert!(
        row.message.contains("rlm.inbox.read()"),
        "expected pull-mode summary notice, got: {}",
        row.message
    );
    assert!(
        core.inbox_batch_allow_inline,
        "batch latch resets after delivery"
    );
    drop(core);
    assert_eq!(
        inbox.count().0,
        2,
        "both burst bash completions remain unread in inbox"
    );
}

/// A 100-worker fan-in spills into the pull-mode inbox once the inline
/// pending limit fills, and filling the pull inbox up to `MAX_INBOX_ITEMS`
/// rejects further overflow deliveries cleanly.
#[tokio::test]
async fn a_hundred_worker_replies_spill_into_the_pull_inbox() {
    let (worker, inbox, dir) =
        faux_worker_with_inbox_settings(Some(json!({ "agentInbox": { "enabled": false } })));
    worker.dispatch("clear_queue", &json!({})).await;
    for index in 0..DEFAULT_AGENT_MESSAGE_MAX_PENDING_PER_SESSION {
        worker.core.lock().unwrap().steering.push_back(QueuedItem {
            priority: QueuePriority::Background,
            preview: None,
            message: format!("queued row {index}"),
            custom_message: None,
            agent_message: None,
            queue_key: None,
            admission_id: None,
            images: Vec::new(),
            done: None,
            queue_visible: true,
            policy: TurnPolicy::Queued,
            forced_batch: false,
        });
    }
    let before = inbox.count().0;
    for index in 0..100 {
        let response = worker
            .dispatch(
                "worker_deliver_message",
                &json!({
                    "targetActiveSessionId": "target-session",
                    "message": format!("reply {index} from worker-{index}"),
                    "sender": {
                        "activeSessionId": format!("worker-{index}"),
                        "sessionName": format!("worker-{index}"),
                        "runtimeKind": "subagent",
                        "parentActiveSessionId": "target-session",
                    },
                }),
            )
            .await;
        assert!(response.success, "reply {index} was rejected: {response:?}");
    }
    let after = inbox.count().0;
    assert_eq!(
        after - before,
        100,
        "every reply landed in the pull inbox: {before} -> {after}"
    );
    let inline = worker
        .core
        .lock()
        .unwrap()
        .steering
        .iter()
        .filter(|item| item.queue_key.is_none())
        .count();
    assert_eq!(
        inline, DEFAULT_AGENT_MESSAGE_MAX_PENDING_PER_SESSION,
        "the spill added no inline rows"
    );
    let drained = inbox.read(&pa_core::session_engine::inbox::InboxReadFilter {
        class: Some(pa_types::inbox_notice::INBOX_CLASS_AGENT_MESSAGE.to_string()),
        ..Default::default()
    });
    assert_eq!(drained.len(), 100);

    for index in 0..pa_core::session_engine::inbox::MAX_INBOX_ITEMS {
        let reply = worker.handle_worker_deliver_message(&json!({
            "message": format!("quota-fill-{index}"),
            "sender": { "sessionName": "flood-bot" },
        }));
        assert!(reply.success, "within inbox quota at {index}: {reply:?}");
    }
    let rejected = worker.handle_worker_deliver_message(&json!({
        "message": "quota-overflow",
        "sender": { "sessionName": "flood-bot" },
    }));
    assert!(
        !rejected.success,
        "delivery past MAX_INBOX_ITEMS must reject cleanly: {rejected:?}"
    );
    assert!(
        rejected
            .error
            .as_deref()
            .is_some_and(|error| error.contains("inbox is full")),
        "unexpected rejection error: {rejected:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn retired_inbox_delivery_fails_without_falling_back_to_direct_lane() {
    let (worker, inbox, dir) = faux_worker_with_inbox();
    worker.dispatch("clear_queue", &json!({})).await;
    let engine = std::sync::Arc::clone(worker.agent_engine.as_ref().expect("faux engine"));
    // Simulate session replacement retiring the captured inbox before admission.
    engine.clear_inbox();
    let sender = json!({ "activeSessionId": "peer-1", "sessionName": "peer-1" });
    let response = worker.deliver_agent_message_via_inbox(
        &engine,
        &inbox,
        super::input::InboxAgentDelivery {
            message: "lost-race",
            sender_name: "peer-1".to_string(),
            sender: &sender,
            prompt: "lost-race",
            from_relationship: None,
            lane: Lane::Steering,
        },
    );
    assert!(
        !response.success,
        "retired inbox must refuse delivery instead of falling back: {response:?}"
    );
    assert_eq!(response.error.as_deref(), Some("Target session is closed"));
    let core = worker.core.lock().unwrap();
    assert!(
        core.steering.is_empty(),
        "must not enqueue direct steering row"
    );
    assert!(
        core.follow_up.is_empty(),
        "must not enqueue direct follow-up row"
    );
    drop(core);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn orphaned_worker_with_full_inbox_does_not_queue_runnable_turn() {
    let (worker, inbox, dir) = faux_worker_with_inbox();
    worker.dispatch("clear_queue", &json!({})).await;
    for index in 0..pa_core::session_engine::inbox::MAX_INBOX_ITEMS {
        inbox
            .try_push(
                pa_core::session_engine::inbox::InboxNotice {
                    class: pa_types::inbox_notice::INBOX_CLASS_AGENT_MESSAGE,
                    sender: Some("peer".to_string()),
                    text: format!("fill-{index}"),
                    meta: serde_json::Map::new(),
                },
                index as u64,
            )
            .expect("fill within quota");
    }
    worker.core.lock().unwrap().supervisor_lost = true;
    let sink = worker
        .agent_engine
        .as_ref()
        .expect("faux engine")
        .kernel_notice_sink
        .lock()
        .unwrap()
        .clone()
        .expect("kernel notice sink");
    sink(pa_core::session_engine::bash_notices::KernelNotice::bash_completion(4242, "echo hi", 0));
    let core = worker.core.lock().unwrap();
    assert!(
        core.steering.is_empty(),
        "orphaned worker must not queue a runnable steering turn when inbox quota rejects"
    );
    assert!(
        core.follow_up.is_empty(),
        "orphaned worker must not queue a follow-up turn when inbox quota rejects"
    );
    drop(core);
    assert_eq!(
        inbox.count().0,
        pa_core::session_engine::inbox::MAX_INBOX_ITEMS + 1,
        "orphaned worker must durably preserve its local kernel notice even past external quota"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
