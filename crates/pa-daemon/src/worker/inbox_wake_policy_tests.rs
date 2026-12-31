//! The inbox wake rules wired through the queue admission and the
//! runner's pickup: a success-only idle wake is held (never dropped) and
//! delivers at its hold expiry, a waking arrival flushes the held
//! successes into its own row, a run cut at a tool boundary continues at
//! once while a run that ended on its own holds the successes that landed
//! during it, and a delivery consumes the items it shows.
use super::inbox_queue_tests::{routing_state, steering_rows};
use super::*;
use pa_core::session_engine::inbox::{InboxArrivals, InboxNotice, SessionInbox};

/// The default `agentInbox.successHoldMs` (30 s) and `idleDebounceMs` (5 s).
const HOLD: Duration = Duration::from_secs(30);
const DEBOUNCE: Duration = Duration::from_secs(5);
const JUST_BEFORE_THE_HOLD: Duration = Duration::from_millis(29_999);

fn notice(class: &'static str, text: &str, exit_code: i64) -> InboxNotice {
    InboxNotice {
        class,
        sender: None,
        text: text.to_string(),
        meta: serde_json::from_value(json!({ "exitCode": exit_code })).unwrap(),
    }
}

fn bash_done(pid: u32, exit_code: i64) -> InboxNotice {
    notice(
        pa_types::inbox_notice::INBOX_CLASS_BASH_DONE,
        &format!("[bash-done pid:{pid} exit:{exit_code}]"),
        exit_code,
    )
}

fn admit(
    worker: &Worker,
    notify: &Arc<crate::worker::WorkNotify>,
    inbox: &Arc<SessionInbox>,
    arrivals: &InboxArrivals,
    notice: InboxNotice,
) {
    admit_on(worker, notify, inbox, arrivals, notice, Lane::Steering);
}

fn admit_on(
    worker: &Worker,
    notify: &Arc<crate::worker::WorkNotify>,
    inbox: &Arc<SessionInbox>,
    arrivals: &InboxArrivals,
    notice: InboxNotice,
    lane: Lane,
) {
    admit_inbox_notice(
        &worker.recovery,
        &worker.core,
        notify,
        inbox,
        arrivals,
        notice,
        lane,
        || false,
        None,
    )
    .expect("the admission succeeds");
}

fn hold(worker: &Worker) -> Option<tokio::time::Instant> {
    worker
        .core
        .lock()
        .unwrap()
        .inbox_wake_hold(tokio::time::Instant::now())
}

/// Take the queued arrival row the way the runner's pickup does.
fn pick_up(
    worker: &Worker,
    arrivals: &InboxArrivals,
    inbox: &Arc<SessionInbox>,
) -> (String, Option<String>) {
    let mut core = worker.core.lock().unwrap();
    let mut item = core.steering.pop_front().expect("the queued arrival row");
    deliver_inbox_arrival_row_locked(&mut core, &mut item, arrivals, inbox);
    (item.message, item.preview)
}

/// Pick the row up and accept its transcript row, as a turn does.
fn deliver(
    worker: &Worker,
    arrivals: &InboxArrivals,
    inbox: &Arc<SessionInbox>,
) -> (String, Option<String>) {
    let delivered = pick_up(worker, arrivals, inbox);
    consume_shown_inbox_items_locked(&mut worker.core.lock().unwrap(), arrivals, inbox);
    delivered
}

/// The turn-stop rule the probe and `run_cut_at_tool_boundary` share:
/// a background wake row (a kernel notice, or an inbox arrival whose
/// row carries no agent-message delivery bit) never stops a running
/// turn, while a prompt, an agent-message arrival, and a reminder over
/// a waiting agent message still do.
#[tokio::test(start_paused = true)]
async fn a_background_wake_never_cuts_the_running_turn() {
    let (worker, inbox, arrivals, notify) = routing_state();
    worker.core.lock().unwrap().busy = true;
    // A bash-done-only arrival row: the session's own work, no cut.
    admit(&worker, &notify, &inbox, &arrivals, bash_done(1, 0));
    {
        let core = worker.core.lock().unwrap();
        assert!(
            !steering_cuts_run(&core, Some(&inbox)),
            "a bash-done-only arrival row must not stop the running turn"
        );
    }
    // An agent message joins the same coalesced row's batch: the wake
    // brings a new delivery, so it cuts the run again.
    admit(
        &worker,
        &notify,
        &inbox,
        &arrivals,
        notice(
            pa_types::inbox_notice::INBOX_CLASS_AGENT_MESSAGE,
            "hello",
            0,
        ),
    );
    assert_eq!(steering_rows(&worker).len(), 1, "still one coalesced row");
    {
        let core = worker.core.lock().unwrap();
        assert!(
            steering_cuts_run(&core, Some(&inbox)),
            "an arrival row whose batch holds an agent message must stop the running turn"
        );
    }
    // The row delivers in pull mode (nothing shown, nothing consumed):
    // the agent message stays unread in the inbox, and the NEXT
    // bash-only arrival starts a fresh batch — a background wake again.
    // The older unread agent message must not resurrect the cut through
    // the live-inbox back door.
    worker.core.lock().unwrap().busy = false;
    {
        let mut core = worker.core.lock().unwrap();
        let mut item = core.steering.pop_front().expect("the queued arrival row");
        deliver_inbox_arrival_row_for_route_locked(&mut core, &mut item, &arrivals, &inbox, false);
    }
    worker.core.lock().unwrap().busy = true;
    admit(&worker, &notify, &inbox, &arrivals, bash_done(2, 0));
    {
        let mut core = worker.core.lock().unwrap();
        assert!(
            !steering_cuts_run(&core, Some(&inbox)),
            "a bash-only arrival row must not stop the turn over an older unread agent message"
        );
        // A reminder row covers the whole waiting set, so the unread
        // agent message behind IT still cuts.
        core.steering.push_back(QueuedItem {
            priority: QueuePriority::Background,
            preview: None,
            message: "Inbox: 1 unread".to_string(),
            custom_message: None,
            agent_message: None,
            queue_key: Some(INBOX_REMINDER_QUEUE_KEY.to_string()),
            admission_id: None,
            images: Vec::new(),
            done: None,
            queue_visible: true,
            policy: TurnPolicy::Queued,
            forced_batch: false,
        });
        assert!(
            steering_cuts_run(&core, Some(&inbox)),
            "a reminder row over a waiting agent message must stop the running turn"
        );
        core.steering.pop_back();
    }
    // The carryover: a coalescing arrival keeps the bit while the agent
    // message still waits (the restored-row path after a restart relies
    // on the same rule — the batch is gone, the bit rides the row), and
    // a read that drains the message re-renders it away.
    admit(
        &worker,
        &notify,
        &inbox,
        &arrivals,
        notice(
            pa_types::inbox_notice::INBOX_CLASS_AGENT_MESSAGE,
            "hello again",
            0,
        ),
    );
    admit(&worker, &notify, &inbox, &arrivals, bash_done(4, 0));
    {
        let core = worker.core.lock().unwrap();
        assert!(
            steering_cuts_run(&core, Some(&inbox)),
            "a coalesced row keeps surfacing the waiting agent message"
        );
    }
    {
        let mut core = worker.core.lock().unwrap();
        inbox.remove_where(|_| true);
        refresh_inbox_wake_rows_locked(&mut core, &arrivals, &inbox);
        assert!(
            !steering_cuts_run(&core, Some(&inbox)),
            "the drained agent message no longer stops the running turn"
        );
    }
    // The carryover never leans on an agent message another row already
    // delivered: one that waits only on transcript acceptance does not
    // re-justify the cut after the row's own agent message is consumed.
    admit(
        &worker,
        &notify,
        &inbox,
        &arrivals,
        notice(
            pa_types::inbox_notice::INBOX_CLASS_AGENT_MESSAGE,
            "already shown",
            0,
        ),
    );
    worker.core.lock().unwrap().busy = false;
    {
        let mut core = worker.core.lock().unwrap();
        let mut item = core.steering.pop_front().expect("the shown row");
        // The inline route shows the agent message; it stays waiting
        // until the transcript row is accepted.
        deliver_inbox_arrival_row_for_route_locked(&mut core, &mut item, &arrivals, &inbox, true);
        assert!(
            !core.inbox_shown_unaccepted.is_empty(),
            "the delivery marked the agent message shown"
        );
    }
    worker.core.lock().unwrap().busy = true;
    admit(
        &worker,
        &notify,
        &inbox,
        &arrivals,
        notice(
            pa_types::inbox_notice::INBOX_CLASS_AGENT_MESSAGE,
            "the row's own",
            0,
        ),
    );
    admit(&worker, &notify, &inbox, &arrivals, bash_done(5, 0));
    {
        let core = worker.core.lock().unwrap();
        assert!(
            steering_cuts_run(&core, Some(&inbox)),
            "the row's own waiting agent message must stop the running turn"
        );
    }
    {
        let mut core = worker.core.lock().unwrap();
        let own = inbox
            .waiting_messages()
            .iter()
            .find(|message| {
                message.class == pa_types::inbox_notice::INBOX_CLASS_AGENT_MESSAGE
                    && message.text.contains("the row's own")
            })
            .expect("the row's own agent message")
            .id
            .clone();
        inbox.remove_where(|message| message.id == own);
        refresh_inbox_wake_rows_locked(&mut core, &arrivals, &inbox);
        assert!(
            !steering_cuts_run(&core, Some(&inbox)),
            "an already-shown agent message behind the consumed one must not keep the cut alive"
        );
    }
    // A kernel-notice row (the inbox-off route) is a background wake
    // whatever the inbox holds, and an admitted prompt still cuts.
    let mut core = worker.core.lock().unwrap();
    core.steering.clear();
    core.steering.push_back(QueuedItem {
        priority: QueuePriority::Background,
        preview: None,
        message: "[bash-done pid:3 exit:0]".to_string(),
        custom_message: None,
        agent_message: None,
        queue_key: Some(KERNEL_NOTICE_QUEUE_KEY.to_string()),
        admission_id: None,
        images: Vec::new(),
        done: None,
        queue_visible: true,
        policy: TurnPolicy::Queued,
        forced_batch: false,
    });
    assert!(
        !steering_cuts_run(&core, Some(&inbox)),
        "a kernel-notice row must not stop the running turn"
    );
    core.steering.push_back(QueuedItem {
        priority: QueuePriority::Human,
        preview: None,
        message: "user prompt".to_string(),
        custom_message: None,
        agent_message: None,
        queue_key: None,
        admission_id: Some("admission".to_string()),
        images: Vec::new(),
        done: None,
        queue_visible: true,
        policy: TurnPolicy::Queued,
        forced_batch: false,
    });
    assert!(
        steering_cuts_run(&core, Some(&inbox)),
        "an admitted prompt must stop the running turn"
    );
}

#[tokio::test(start_paused = true)]
async fn an_idle_success_is_held_and_delivers_at_the_hold_expiry() {
    let (worker, inbox, arrivals, _) = routing_state();
    let start = tokio::time::Instant::now();
    // The worker's own runner takes the row: it parks until the due time.
    admit(
        &worker,
        &worker.work_notify,
        &inbox,
        &arrivals,
        bash_done(1, 0),
    );
    assert_eq!(hold(&worker), Some(start + HOLD));
    tokio::time::advance(JUST_BEFORE_THE_HOLD).await;
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        steering_rows(&worker).len(),
        1,
        "held, neither dropped nor delivered early"
    );
    tokio::time::advance(Duration::from_millis(1)).await;
    // The runner parks again after it takes the row; register before the
    // check, so a park between the two still wakes this waiter.
    loop {
        let parked = worker.idle_notify.notified();
        if steering_rows(&worker).is_empty() {
            break;
        }
        parked.await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_waking_arrival_flushes_the_held_successes_into_its_row() {
    for waking in [
        bash_done(3, 7),
        notice(
            pa_types::inbox_notice::INBOX_CLASS_AGENT_MESSAGE,
            "hello",
            0,
        ),
        notice(
            pa_types::inbox_notice::INBOX_CLASS_CHILD_EXITED,
            "child done",
            0,
        ),
    ] {
        let (worker, inbox, arrivals, notify) = routing_state();
        admit(&worker, &notify, &inbox, &arrivals, bash_done(1, 0));
        tokio::time::advance(Duration::from_secs(10)).await;
        admit(&worker, &notify, &inbox, &arrivals, bash_done(2, 0));
        let flushed_at = tokio::time::Instant::now();
        admit(&worker, &notify, &inbox, &arrivals, waking);
        assert_eq!(hold(&worker), Some(flushed_at + DEBOUNCE));
        let rows = steering_rows(&worker);
        assert_eq!(rows.len(), 1, "one row carries all three: {rows:?}");
        assert!(rows[0].0.contains("3 new"), "{rows:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_success_landing_in_a_turn_joins_it_or_is_held_after_it() {
    let (worker, inbox, arrivals, notify) = routing_state();
    worker.core.lock().unwrap().busy = true;
    let start = tokio::time::Instant::now();
    admit(&worker, &notify, &inbox, &arrivals, bash_done(1, 0));
    // The run was cut at a tool boundary: the row continues the turn now.
    {
        let mut core = worker.core.lock().unwrap();
        core.busy = false;
        core.run_cut_at_tool_boundary = true;
    }
    assert_eq!(hold(&worker), None);
    // The run ended on its own: no fresh turn for the success alone.
    worker.core.lock().unwrap().run_cut_at_tool_boundary = false;
    assert_eq!(hold(&worker), Some(start + HOLD));
    // Any other queued work starts a turn the held row joins.
    worker.core.lock().unwrap().follow_up.push_back(QueuedItem {
        priority: QueuePriority::Human,
        preview: None,
        message: "user prompt".to_string(),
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
    assert_eq!(hold(&worker), None);
}

#[tokio::test]
async fn a_delivery_consumes_what_it_shows_and_leaves_counted_items_waiting() {
    let (worker, inbox, arrivals, notify) = routing_state();
    admit(&worker, &notify, &inbox, &arrivals, bash_done(1, 0));
    let (text, preview) = deliver(&worker, &arrivals, &inbox);
    assert_eq!(inbox.count().0, 0, "the shown item is consumed");
    assert!(
        text.contains("1 new message (bash-done); shown below and marked read; total waiting: 0.\n\n[bash-done pid:1 exit:0]"),
        "{text}"
    );
    assert!(!text.contains("rlm.inbox.read()"), "{text}");
    assert_eq!(preview.as_deref(), Some("Inbox: 1 new message (bash-done)"));
    let journal = std::fs::read_to_string(inbox.journal_path().unwrap()).unwrap();
    assert!(
        journal
            .lines()
            .last()
            .unwrap()
            .contains("\"kind\":\"removed\""),
        "{journal}"
    );

    // Above the inline limit a success is one shown line; a failure is
    // only counted and waits for a read.
    admit(&worker, &notify, &inbox, &arrivals, bash_done(2, 0));
    admit(&worker, &notify, &inbox, &arrivals, bash_done(3, 0));
    admit(&worker, &notify, &inbox, &arrivals, bash_done(4, 7));
    let (text, _) = deliver(&worker, &arrivals, &inbox);
    assert_eq!(
        inbox
            .waiting_messages()
            .iter()
            .map(|message| message.text.as_str())
            .collect::<Vec<_>>(),
        vec!["[bash-done pid:4 exit:7]"]
    );
    assert!(
        text.contains(
            "3 new bash-done messages; 2 shown below and marked read; total waiting: 1. \
             Call `await rlm.inbox.read()` to drain waiting messages.\n\n\
             [bash-done pid:2 exit:0]\n[bash-done pid:3 exit:0]"
        ),
        "{text}"
    );
}

#[tokio::test]
async fn a_picked_row_that_is_never_accepted_leaves_its_items_waiting() {
    let (worker, inbox, arrivals, notify) = routing_state();
    admit(&worker, &notify, &inbox, &arrivals, bash_done(1, 0));
    let (text, _) = pick_up(&worker, &arrivals, &inbox);
    assert!(text.contains("shown below and marked read"), "{text}");
    // The turn settles (an abort, a compaction) before the row is accepted.
    worker.core.lock().unwrap().inbox_shown_unaccepted.clear();
    assert_eq!(
        inbox
            .waiting_messages()
            .iter()
            .map(|message| message.text.as_str())
            .collect::<Vec<_>>(),
        vec!["[bash-done pid:1 exit:0]"]
    );
}

#[tokio::test(start_paused = true)]
async fn a_sole_follow_up_arrival_waits_out_the_debounce() {
    let (worker, inbox, arrivals, notify) = routing_state();
    let start = tokio::time::Instant::now();
    admit_on(
        &worker,
        &notify,
        &inbox,
        &arrivals,
        notice(
            pa_types::inbox_notice::INBOX_CLASS_AGENT_MESSAGE,
            "hello",
            0,
        ),
        Lane::FollowUp,
    );
    assert_eq!(hold(&worker), Some(start + DEBOUNCE));
}

#[tokio::test]
async fn unaccepted_inlined_agent_message_restores_steering_cut_on_queued_arrival() {
    let (worker, inbox, arrivals, notify) = routing_state();
    // 1. Admit an agent message and pick it up inline (marks it shown-unaccepted).
    admit(
        &worker,
        &notify,
        &inbox,
        &arrivals,
        pa_core::session_engine::inbox::InboxNotice {
            class: pa_types::inbox_notice::INBOX_CLASS_AGENT_MESSAGE,
            sender: Some("peer".to_string()),
            text: "urgent".to_string(),
            meta: serde_json::Map::new(),
        },
    );
    {
        let mut core = worker.core.lock().unwrap();
        let mut item = core.steering.pop_front().expect("agent message arrival");
        deliver_inbox_arrival_row_for_route_locked(&mut core, &mut item, &arrivals, &inbox, true);
        assert!(!core.inbox_shown_unaccepted.is_empty());
    }
    // 2. While the turn is still running (unaccepted), a bash-done arrives and
    //    queues an arrival row stamped `deliversAgentMessage: false` because
    //    the waiting agent message is excluded via `inbox_shown_unaccepted`.
    worker.core.lock().unwrap().busy = true;
    admit(&worker, &notify, &inbox, &arrivals, bash_done(7, 0));
    {
        let core = worker.core.lock().unwrap();
        assert!(
            !steering_cuts_run(&core, Some(&inbox)),
            "while agent message is shown-unaccepted, bash-done row is background wake"
        );
    }
    // 3. The turn aborts before accepting the inlined row -> clearing
    //    `inbox_shown_unaccepted` must restore `deliversAgentMessage: true` on
    //    the queued arrival row so it cuts the next busy turn!
    {
        let mut core = worker.core.lock().unwrap();
        crate::worker::queue::clear_unaccepted_shown_inbox_items_locked(&mut core, Some(&inbox));
        assert!(
            steering_cuts_run(&core, Some(&inbox)),
            "queued arrival row must cut a busy turn once unaccepted agent message remains waiting"
        );
    }
}

#[test]
fn disarm_background_wake_rows_clears_repeat_cell_wakes_for_background_notices_only() {
    let mut core = SessionCore::test_core(None, "/tmp".to_string());
    let arrival = pa_core::session_engine::inbox::create_inbox_notice_row(
        "heartbeat fired",
        pa_types::inbox_notice::INBOX_NOTICE_CLASS_ARRIVAL,
        1,
        true,
        false,
        false,
        false,
        1_000,
    );
    let direct_heartbeat = json!({
        "customType": "heartbeat_prompt",
        "content": "ping",
        "display": true,
    });
    for (msg, row, key) in [
        ("heartbeat", arrival, Some("heartbeat:hb-1".to_string())),
        (
            "direct",
            direct_heartbeat,
            Some("heartbeat:hb-2".to_string()),
        ),
    ] {
        core.steering.push_back(QueuedItem {
            message: msg.to_string(),
            priority: QueuePriority::Background,
            preview: None,
            images: Vec::new(),
            policy: TurnPolicy::Queued,
            agent_message: None,
            custom_message: Some(row),
            admission_id: None,
            queue_key: key,
            done: None,
            queue_visible: true,
            forced_batch: false,
        });
    }
    assert!(core.steering.iter().any(row_wakes_a_cell));

    queue::disarm_background_wake_rows(&mut core);
    assert!(
        !core.steering.iter().any(row_wakes_a_cell),
        "disarmed background wakes must not re-interrupt subsequent cells"
    );

    core.steering.push_back(QueuedItem {
        message: "stop now".to_string(),
        priority: QueuePriority::Human,
        preview: None,
        images: Vec::new(),
        policy: TurnPolicy::Queued,
        agent_message: None,
        custom_message: None,
        admission_id: Some("user-1".to_string()),
        queue_key: None,
        done: None,
        queue_visible: true,
        forced_batch: false,
    });
    queue::disarm_background_wake_rows(&mut core);
    assert!(
        core.steering.iter().any(row_wakes_a_cell),
        "real user steering must stay armed for cell wakes"
    );

    // Caller-supplied custom user steer (no admission_id, no background queue_key)
    // must never be disarmed as a background wake.
    core.steering.clear();
    core.steering.push_back(QueuedItem {
        message: "custom user steer".to_string(),
        priority: QueuePriority::Background,
        preview: None,
        images: Vec::new(),
        policy: TurnPolicy::Queued,
        agent_message: None,
        custom_message: Some(json!({
            "customType": "user_extension_steer",
            "content": "switch approach",
            "display": true,
        })),
        admission_id: None,
        queue_key: None,
        done: None,
        queue_visible: true,
        forced_batch: false,
    });
    queue::disarm_background_wake_rows(&mut core);
    assert!(
        core.steering.iter().any(row_wakes_a_cell),
        "custom user steer rows must stay armed for cell wakes"
    );

    // A disarmed inbox reminder must stay disarmed across partial-read refreshes.
    let dir = tempfile::tempdir().unwrap();
    let (worker, inbox, arrivals, notify) = routing_state(&dir);
    inbox.push(
        InboxNotice {
            class: pa_types::inbox_notice::INBOX_CLASS_BASH_DONE,
            sender: None,
            text: "first done".to_string(),
            meta: Map::new(),
        },
        1_000,
    );
    inbox.push(
        InboxNotice {
            class: pa_types::inbox_notice::INBOX_CLASS_BASH_DONE,
            sender: None,
            text: "second done".to_string(),
            meta: Map::new(),
        },
        2_000,
    );
    worker.core.lock().unwrap().busy = true;
    assert!(queue::admit_inbox_reminder(
        &worker.recovery,
        &worker.core,
        &notify,
        &inbox,
        || false,
        None,
    ));
    assert!(worker
        .core
        .lock()
        .unwrap()
        .steering
        .iter()
        .any(row_wakes_a_cell));
    queue::disarm_background_wake_rows(&mut worker.core.lock().unwrap());
    assert!(!worker
        .core
        .lock()
        .unwrap()
        .steering
        .iter()
        .any(row_wakes_a_cell));
    let drained = inbox.read(&pa_core::session_engine::inbox::InboxReadFilter {
        before_ms: Some(1_500),
        ..Default::default()
    });
    assert_eq!(drained.len(), 1);
    queue::refresh_inbox_wake_rows_locked(&mut worker.core.lock().unwrap(), &arrivals, &inbox);
    assert!(
        !worker
            .core
            .lock()
            .unwrap()
            .steering
            .iter()
            .any(row_wakes_a_cell),
        "refreshing a disarmed reminder after a partial read must not re-arm it"
    );
}
