//! Delivery across a Mac daemon restart: each settled turn and outbox line
//! reaches the owner once; a delivery a crash interrupted is never repeated.

use std::sync::{Arc, Mutex};

use anyhow::Result;
use pa_types::daemon::DaemonCommand;
use serde_json::{json, Value};

use super::{
    boot_follows, follows, pause_verdict, sync_deliveries, GuestCommands, PauseVerdict,
    MAX_ANSWER_PARTS, MAX_OUTBOX_BYTES, MAX_OUTBOX_PAGES, PAUSE_GRACE,
};
use crate::bots::ledger::{BotLedger, DeliveryMarks, DeliveryState};
use crate::bots::remote_parent::READ_PAGE_LINES;
use crate::bots::BotStatus;
use crate::supervisor::{Supervisor, SupervisorOptions};
use pa_core::session_engine::agent_messaging::DEFAULT_AGENT_MESSAGE_MAX_CHARS;

/// The guest's bot session: its transcript rows and its owner outbox.
#[derive(Default)]
struct FakeGuest {
    rows: Vec<Value>,
    /// Each outbox line with the time it was written.
    outbox: Vec<(String, u64)>,
    clock: u64,
    state: Value,
    /// Answer every outbox read from the first line, ignoring
    /// `after_seq`: a guest that repeats its page.
    replay_outbox: bool,
    outbox_reads: usize,
    /// State reads that answer a running turn before `state` answers.
    busy_reads: usize,
}

impl FakeGuest {
    /// One turn; `note` is a message the bot sends its owner during it.
    /// Such a turn starts with a custom row (an inbox notice), whose
    /// timestamp is the entry's ISO time.
    fn turn_with(&mut self, id: &str, answer: &str, note: Option<&str>) {
        self.clock += 10;
        let started = self.clock;
        let start_row = if note.is_some() {
            json!({ "role": "custom", "content": "go", "timestamp": crate::util::iso_from_unix_ms(started) })
        } else {
            json!({ "role": "user", "content": "go", "timestamp": started })
        };
        self.rows
            .push(json!({ "id": format!("u-{id}"), "message": start_row }));
        // The note is written after the final generation began, as a reply
        // sent from the last tool call is.
        if let Some(note) = note {
            self.outbox.push((note.to_string(), started + 3));
        }
        self.rows.push(json!({
            "id": id,
            "message": {
                "role": "assistant",
                "content": [{ "type": "text", "text": answer }],
                "timestamp": started + 2,
            },
        }));
    }

    fn turn(&mut self, id: &str, answer: &str) {
        self.turn_with(id, answer, None);
    }
}

impl GuestCommands for FakeGuest {
    fn command(
        &mut self,
        command: &DaemonCommand,
    ) -> impl std::future::Future<Output = Result<Value>> + Send {
        std::future::ready(Ok(match command {
            DaemonCommand::GetSessionMessages { start, limit, .. } => {
                let total = self.rows.len();
                let start = if *start < 0 {
                    total.saturating_sub(usize::try_from(start.unsigned_abs()).unwrap())
                } else {
                    usize::try_from(*start).unwrap().min(total)
                };
                let messages: Vec<Value> = self.rows[start..]
                    .iter()
                    .take(usize::try_from(*limit).unwrap())
                    .enumerate()
                    .map(|(offset, row)| {
                        let mut row = row.clone();
                        row["index"] = json!(start + offset);
                        row
                    })
                    .collect();
                json!({ "messages": messages, "total": total })
            }
            DaemonCommand::ReadRemoteParent { after_seq, .. } => {
                self.outbox_reads += 1;
                assert!(self.outbox_reads < 50, "the owner keeps reading the outbox");
                let after_seq = if self.replay_outbox { 0 } else { *after_seq };
                let entries: Vec<Value> = (1u64..)
                    .zip(&self.outbox)
                    .filter(|(seq, _)| *seq > after_seq)
                    .take(READ_PAGE_LINES)
                    .map(|(seq, (message, at_ms))| json!({ "seq": seq, "id": format!("m{seq}"), "message": message, "atMs": at_ms }))
                    .collect();
                json!({ "entries": entries })
            }
            DaemonCommand::GetState { .. } if self.busy_reads > 0 => {
                self.busy_reads -= 1;
                json!({ "isStreaming": true })
            }
            DaemonCommand::GetState { .. } => self.state.clone(),
            _ => json!({}),
        }))
    }
}

/// One sync against a ledger reopened from disk, as after a restart.
async fn sync(agent_dir: &std::path::Path, guest: &mut FakeGuest) -> Vec<String> {
    sync_with_backlog(agent_dir, guest).await.0
}

/// The same sync, answering whether outbox lines remain past the read
/// caps, as the follower reads it before any pause.
async fn sync_with_backlog(
    agent_dir: &std::path::Path,
    guest: &mut FakeGuest,
) -> (Vec<String>, bool) {
    let ledger = BotLedger::new(agent_dir, "bot-1");
    let delivered = Arc::new(Mutex::new(Vec::new()));
    let (_settled, backlog) = sync_deliveries(
        guest,
        &ledger,
        "guest-session",
        || None,
        || async { Ok(()) },
        |(), text| {
            let delivered = Arc::clone(&delivered);
            async move {
                delivered.lock().unwrap().push(text);
                Ok(())
            }
        },
    )
    .await
    .unwrap();
    let delivered = delivered.lock().unwrap().clone();
    (delivered, backlog)
}

/// The boot follower catches up running bots this daemon manages. A
/// mirrored child row is its parent bot's daemon's to follow: following
/// it here would pause a bot its parent still runs and prune the
/// checkpoint its parent still points at.
#[tokio::test(start_paused = true)]
async fn the_boot_follower_skips_mirrored_children() {
    let (_dir, _platform, manager) = crate::bots::tests::setup();
    let owned = manager
        .spawn(&crate::bots::tests::spec("bot-owned"))
        .await
        .unwrap();
    manager
        .spawn(&crate::bots::tests::spec("bot-mirrored"))
        .await
        .unwrap();
    manager
        .update("bot-mirrored", |record| {
            record.parent_bot_id = Some("bot-a".to_string());
        })
        .unwrap();
    let mirrored = manager.get("bot-mirrored").unwrap();

    assert_eq!(owned.status, BotStatus::Running);
    assert_eq!(mirrored.status, BotStatus::Running);
    assert!(
        boot_follows(&manager, &owned),
        "an owned running bot is followed"
    );
    assert!(
        !boot_follows(&manager, &mirrored),
        "a mirrored child row is left to its parent bot"
    );
}

#[tokio::test]
async fn a_restart_never_delivers_a_reply_twice() {
    let dir = tempfile::tempdir().unwrap();
    let mut guest = FakeGuest::default();
    guest.turn("a1", "first answer");
    assert_eq!(sync(dir.path(), &mut guest).await, ["first answer"]);
    assert!(sync(dir.path(), &mut guest).await.is_empty());

    // One settled run delivers one answer, however many messages it took.
    guest.turn("a2", "second answer");
    guest.turn("a2a", "folded answer");
    assert_eq!(sync(dir.path(), &mut guest).await, ["folded answer"]);

    // A run in which the bot messaged its owner answered with that message.
    guest.turn_with("a2b", "noted answer", Some("a note"));
    assert_eq!(sync(dir.path(), &mut guest).await, ["a note"]);

    // The message arrives before its turn shows in the transcript: the
    // turn still counts as replied once it does.
    let rows_before = guest.rows.len();
    guest.turn_with("a2c", "late answer", Some("early note"));
    let late_turn = guest.rows.split_off(rows_before);
    assert_eq!(sync(dir.path(), &mut guest).await, ["early note"]);
    guest.rows.extend(late_turn);
    assert!(sync(dir.path(), &mut guest).await.is_empty());

    // A crash after the `sending` write: that turn is never resent.
    guest.turn("a3", "third answer");
    let ledger = BotLedger::new(dir.path(), "bot-1");
    ledger.mark_turn("a3", DeliveryState::Sending).unwrap();
    guest.turn("a4", "fourth answer");
    assert_eq!(sync(dir.path(), &mut guest).await, ["fourth answer"]);

    // The last delivered turn left the transcript window: nothing is guessed.
    guest.rows.clear();
    guest.turn("a5", "fifth answer");
    assert!(sync(dir.path(), &mut guest).await.is_empty());
    guest.turn("a6", "sixth answer");
    assert_eq!(sync(dir.path(), &mut guest).await, ["sixth answer"]);
}

#[tokio::test]
async fn a_run_longer_than_one_page_delivers_its_answer() {
    let dir = tempfile::tempdir().unwrap();
    let mut guest = FakeGuest::default();
    guest.turn("a1", "first answer");
    assert_eq!(sync(dir.path(), &mut guest).await, ["first answer"]);
    for step in 0..600 {
        guest.turn(&format!("s{step}"), "a step");
    }
    guest.turn("a2", "long run answer");
    assert_eq!(sync(dir.path(), &mut guest).await, ["long run answer"]);
}

/// A run whose final model call failed answers with that error, never
/// with an older mid-run step.
#[tokio::test]
async fn a_failed_final_call_answers_with_its_error() {
    let dir = tempfile::tempdir().unwrap();
    let mut guest = FakeGuest::default();
    guest.turn("a1", "Now I'll run the tests.");
    guest.rows.push(json!({ "id": "a1-failed", "message": {
        "role": "assistant",
        "content": [],
        "stopReason": "error",
        "errorMessage": "429 rate limited",
        "timestamp": guest.clock + 5,
    } }));
    assert_eq!(
        sync(dir.path(), &mut guest).await,
        ["Error: 429 rate limited"]
    );
}

/// A run that ends on a textless tool call (`rlm.end_turn()`) answers
/// with its newest assistant text.
#[tokio::test]
async fn a_textless_final_call_answers_with_the_last_text() {
    let dir = tempfile::tempdir().unwrap();
    let mut guest = FakeGuest::default();
    guest.turn("a1", "the answer");
    guest.rows.push(json!({ "id": "a1-end", "message": {
        "role": "assistant",
        "content": [{ "type": "toolCall", "id": "call-1", "name": "python_repl" }],
        "stopReason": "toolUse",
        "timestamp": guest.clock + 5,
    } }));
    assert_eq!(sync(dir.path(), &mut guest).await, ["the answer"]);
}

/// An owner session that cannot be reached moves no delivery mark: the
/// next sync delivers the answer and the outbox line.
#[tokio::test]
async fn an_unreachable_owner_keeps_the_answer_for_the_next_sync() {
    let dir = tempfile::tempdir().unwrap();
    let mut guest = FakeGuest::default();
    guest.turn("a1", "first answer");
    guest.outbox.push(("a late note".to_string(), 1));
    let ledger = BotLedger::new(dir.path(), "bot-1");
    let failed = sync_deliveries(
        &mut guest,
        &ledger,
        "guest-session",
        || None,
        || async { anyhow::Result::<()>::Err(anyhow::anyhow!("the owner did not wake")) },
        |(), _text| async { Ok(()) },
    )
    .await;
    assert!(failed.is_err());
    assert_eq!(ledger.delivery_marks().unwrap(), DeliveryMarks::default());
    assert_eq!(
        sync(dir.path(), &mut guest).await,
        ["first answer", "a late note"]
    );
}

/// Each delivery resolves the owner afresh: a long run's later message
/// reaches the owner's current worker, never one passivated meanwhile.
#[tokio::test]
async fn each_delivery_resolves_the_owner_afresh() {
    let dir = tempfile::tempdir().unwrap();
    let mut guest = FakeGuest::default();
    guest.turn("a1", "first answer");
    guest.outbox.push(("a late note".to_string(), 1));
    let ledger = BotLedger::new(dir.path(), "bot-1");
    let resolves = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let delivered = Arc::new(Mutex::new(Vec::new()));
    sync_deliveries(
        &mut guest,
        &ledger,
        "guest-session",
        || None,
        || {
            let resolves = Arc::clone(&resolves);
            async move { Ok(resolves.fetch_add(1, std::sync::atomic::Ordering::SeqCst)) }
        },
        |worker, text| {
            let delivered = Arc::clone(&delivered);
            async move {
                delivered.lock().unwrap().push((worker, text));
                Ok(())
            }
        },
    )
    .await
    .unwrap();
    assert_eq!(
        *delivered.lock().unwrap(),
        [
            (0, "first answer".to_string()),
            (1, "a late note".to_string())
        ]
    );
}

/// A message the bot sends its owner mid-run is delivered while the run
/// is still busy, and the busy polls back off.
#[tokio::test(start_paused = true)]
async fn a_mid_run_message_arrives_before_the_run_settles() {
    let dir = tempfile::tempdir().unwrap();
    let mut guest = FakeGuest {
        busy_reads: 3,
        ..FakeGuest::default()
    };
    guest.turn_with("a1", "final answer", Some("a progress note"));
    let ledger = BotLedger::new(dir.path(), "bot-1");
    let start = tokio::time::Instant::now();
    let delivered = Arc::new(Mutex::new(Vec::new()));
    sync_deliveries(
        &mut guest,
        &ledger,
        "guest-session",
        || None,
        || async { Ok(()) },
        |(), text| {
            let delivered = Arc::clone(&delivered);
            async move {
                delivered.lock().unwrap().push((text, start.elapsed()));
                Ok(())
            }
        },
    )
    .await
    .unwrap();
    let delivered = delivered.lock().unwrap().clone();
    // The run replied through its note, so its final answer is recorded,
    // not delivered.
    assert_eq!(
        delivered,
        [("a progress note".to_string(), std::time::Duration::ZERO)]
    );
    // Three busy polls: 2 s, 4 s, 8 s.
    assert_eq!(start.elapsed(), std::time::Duration::from_secs(14));
}

#[tokio::test]
async fn a_send_only_run_does_not_swallow_the_next_answer() {
    let dir = tempfile::tempdir().unwrap();
    let mut guest = FakeGuest::default();
    guest.turn("a1", "first answer");
    assert_eq!(sync(dir.path(), &mut guest).await, ["first answer"]);
    // The bot answers only with a message; its run ends with a tool-only
    // row and a trailing notice.
    guest.turn_with("a2", "", Some("a note"));
    guest
        .rows
        .push(json!({ "id": "n2", "message": { "role": "custom", "content": "notice", "timestamp": crate::util::iso_from_unix_ms(guest.clock + 5) } }));
    assert_eq!(sync(dir.path(), &mut guest).await, ["a note"]);
    guest.turn("a3", "third answer");
    assert_eq!(sync(dir.path(), &mut guest).await, ["third answer"]);
}

#[tokio::test]
async fn long_answers_and_outbox_backlogs_arrive_whole() {
    let dir = tempfile::tempdir().unwrap();
    let mut guest = FakeGuest::default();
    let answer: String = (0..40_000u32)
        .map(|index| char::from(b'a' + u8::try_from(index % 26).unwrap()))
        .collect();
    guest.turn("a1", &answer);
    let parts = sync(dir.path(), &mut guest).await;
    assert_eq!(parts.len(), 3);
    let mut joined = String::new();
    for (index, part) in parts.iter().enumerate() {
        assert!(part.chars().count() <= DEFAULT_AGENT_MESSAGE_MAX_CHARS);
        let (header, body) = part.split_once('\n').unwrap();
        assert_eq!(header, format!("[bot answer part {}/3]", index + 1));
        joined.push_str(body);
    }
    assert_eq!(joined, answer);

    // A longer answer is cut after the last part, with a note that says
    // where the rest lives: one answer cannot flood the owner with
    // follow-up deliveries.
    let answer = answer.repeat(3);
    guest.turn("a2", &answer);
    let parts = sync(dir.path(), &mut guest).await;
    assert_eq!(parts.len(), MAX_ANSWER_PARTS + 1);
    assert!(parts[MAX_ANSWER_PARTS - 1].starts_with(&format!(
        "[bot answer part {MAX_ANSWER_PARTS}/{MAX_ANSWER_PARTS}]"
    )));
    assert!(parts[MAX_ANSWER_PARTS].contains("rlm.pull_bot_files"));

    // A backlog longer than one read page is read page by page, up to
    // the page cap; the rest arrives on the next sync.
    guest.clock += 10;
    let clock = guest.clock;
    let lines: Vec<String> = (0..READ_PAGE_LINES * MAX_OUTBOX_PAGES + 3)
        .map(|index| format!("line {index}"))
        .collect();
    guest
        .outbox
        .extend(lines.iter().map(|line| (line.clone(), clock)));
    let mut delivered = sync(dir.path(), &mut guest).await;
    assert_eq!(delivered.len(), READ_PAGE_LINES * MAX_OUTBOX_PAGES);
    delivered.extend(sync(dir.path(), &mut guest).await);
    assert_eq!(delivered, lines);
}

/// A guest whose outbox reads never move past old lines delivers each
/// line once and ends the sync: a repeating page cannot loop the
/// owner's daemon or grow its memory.
#[tokio::test]
async fn a_guest_that_repeats_its_outbox_page_ends_the_sync() {
    let dir = tempfile::tempdir().unwrap();
    let mut guest = FakeGuest {
        replay_outbox: true,
        ..FakeGuest::default()
    };
    let lines: Vec<String> = (0..READ_PAGE_LINES)
        .map(|index| format!("line {index}"))
        .collect();
    guest
        .outbox
        .extend(lines.iter().map(|line| (line.clone(), 1)));
    assert_eq!(sync(dir.path(), &mut guest).await, lines);
    assert_eq!(sync(dir.path(), &mut guest).await, Vec::<String>::new());
}

/// One sync delivers at most [`MAX_OUTBOX_BYTES`] of outbox lines; the
/// rest arrives on later syncs, resumed from the last delivered line,
/// each line exactly once and in order.
#[tokio::test]
async fn one_sync_caps_the_outbox_bytes_it_delivers() {
    let dir = tempfile::tempdir().unwrap();
    let mut guest = FakeGuest::default();
    // Lines big enough that the byte cap binds before the page cap.
    let line: String = "x".repeat(64 * 1024);
    let lines: Vec<String> = (0..300).map(|index| format!("{index:04} {line}")).collect();
    guest
        .outbox
        .extend(lines.iter().map(|line| (line.clone(), 1)));

    let first = sync(dir.path(), &mut guest).await;
    let bytes: usize = first.iter().map(String::len).sum();
    assert!(bytes <= MAX_OUTBOX_BYTES, "{bytes} > {MAX_OUTBOX_BYTES}");
    assert!(!first.is_empty(), "the cap leaves room for whole lines");
    let mut all = first;
    for _ in 0..10 {
        let more = sync(dir.path(), &mut guest).await;
        if more.is_empty() {
            break;
        }
        all.extend(more);
    }
    assert_eq!(all, lines);
}

#[tokio::test]
async fn a_settled_idle_bot_pauses_after_its_turn() {
    let dir = tempfile::tempdir().unwrap();
    let mut guest = FakeGuest::default();
    guest.turn("a1", "done");
    guest.state = json!({ "isStreaming": false, "sessionActions": { "queuedCount": 0 } });
    assert_eq!(sync(dir.path(), &mut guest).await, ["done"]);
    let pause = pause_verdict(&mut guest, "guest-session", || true)
        .await
        .unwrap();
    assert_eq!(pause, PauseVerdict::Pause);
    // A send or an attach during the grace period keeps the bot running.
    let keep = pause_verdict(&mut guest, "guest-session", || false)
        .await
        .unwrap();
    assert_eq!(keep, PauseVerdict::Keep);
    // Queued input starts another turn: follow it instead of pausing.
    guest.state["sessionActions"]["queuedCount"] = json!(1);
    let busy = pause_verdict(&mut guest, "guest-session", || true)
        .await
        .unwrap();
    assert_eq!(busy, PauseVerdict::FollowAgain);
}

/// An outbox line past the byte cap never stalls the cursor: taken alone
/// when nothing else was, the sync moves past it, and the rest of the
/// backlog delivers on the next sync instead of forever.
#[tokio::test(start_paused = true)]
async fn an_oversized_outbox_line_is_taken_alone() {
    let dir = tempfile::tempdir().unwrap();
    let mut guest = FakeGuest::default();
    guest.turn("a1", "done");
    let huge = "x".repeat(MAX_OUTBOX_BYTES + 1024);
    guest.outbox.push((huge.clone(), 1));
    guest.outbox.push(("after".to_string(), 2));
    // The huge line is taken alone, never left to stall the cursor; the
    // capped read still delivers the settled turn's answer.
    assert_eq!(sync(dir.path(), &mut guest).await, ["done", huge.as_str()]);
    // The next sync takes the line after it.
    assert_eq!(sync(dir.path(), &mut guest).await, ["after"]);
    assert!(sync(dir.path(), &mut guest).await.is_empty());
}

/// A backlog past the read caps signals the caller: the follower syncs
/// again before any pause instead of leaving the rest for an unrelated
/// wake.
#[tokio::test(start_paused = true)]
async fn a_backlog_past_the_caps_signals_another_sync() {
    let dir = tempfile::tempdir().unwrap();
    let mut guest = FakeGuest::default();
    guest.turn("a1", "done");
    // More lines than one sync reads: the pages cap stops mid-history.
    let lines: Vec<String> = (0..MAX_OUTBOX_PAGES * READ_PAGE_LINES + 3)
        .map(|index| format!("line-{index}"))
        .collect();
    for line in &lines {
        guest.outbox.push((line.clone(), 1));
    }
    let (first, backlog) = sync_with_backlog(dir.path(), &mut guest).await;
    // The capped read still delivers the settled turn's answer.
    assert_eq!(first.len(), MAX_OUTBOX_PAGES * READ_PAGE_LINES + 1);
    assert!(backlog, "the caps stopped mid-history");
    let (second, backlog) = sync_with_backlog(dir.path(), &mut guest).await;
    assert_eq!(
        second,
        lines[MAX_OUTBOX_PAGES * READ_PAGE_LINES..],
        "the rest arrives on the next sync"
    );
    assert!(!backlog);
}

/// The one busy predicate reads the queue in both shapes: a `get_state`
/// carries it as `sessionActions.queuedCount`, while the guest's own roster
/// summary (the slim shape, which strips `sessionActions`) carries it as
/// `isSessionActive`. A bot with a queued message must never pause itself
/// while the owner's verdict would keep it running.
#[test]
fn a_queued_message_holds_off_the_pause_in_both_shapes() {
    let state = json!({
        "isStreaming": false,
        "isCompacting": false,
        "sessionActions": { "queuedCount": 2 },
    });
    assert!(super::guest_pause_busy_flags(&state), "get_state shape");
    let summary = json!({
        "isStreaming": false,
        "isCompacting": false,
        "isSessionActive": true,
    });
    assert!(super::guest_pause_busy_flags(&summary), "roster shape");
    let idle = json!({
        "isStreaming": false,
        "isCompacting": false,
        "isSessionActive": false,
        "sessionActions": { "queuedCount": 0 },
    });
    assert!(!super::guest_pause_busy_flags(&idle));
}

#[tokio::test]
async fn a_settled_answer_delivers_while_background_work_holds_the_pause() {
    let dir = tempfile::tempdir().unwrap();
    let mut guest = FakeGuest::default();
    guest.turn("a1", "done");
    // Background kernel work outlives the turn: the delivery lane reads
    // turn work only, so the settled answer still delivers (a stuck
    // settle loop would time out here).
    guest.state = json!({
        "isStreaming": false,
        "hasBackgroundKernelWork": true,
        "sessionActions": { "queuedCount": 0 },
    });
    let delivered = tokio::time::timeout(
        std::time::Duration::from_secs(6),
        sync(dir.path(), &mut guest),
    )
    .await;
    assert_eq!(
        delivered.expect("the answer delivers while background work runs"),
        ["done"]
    );
    // The idle pause still holds on the same state, and says so.
    let verdict = pause_verdict(&mut guest, "guest-session", || true)
        .await
        .unwrap();
    assert_eq!(verdict, PauseVerdict::Held);
    // Turn work on top of it follows the turn again, not a held pause.
    guest.state["isStreaming"] = json!(true);
    let verdict = pause_verdict(&mut guest, "guest-session", || true)
        .await
        .unwrap();
    assert_eq!(verdict, PauseVerdict::FollowAgain);
    // Once the background work ends, the pause proceeds.
    guest.state = json!({ "isStreaming": false, "sessionActions": { "queuedCount": 0 } });
    let pause = pause_verdict(&mut guest, "guest-session", || true)
        .await
        .unwrap();
    assert_eq!(pause, PauseVerdict::Pause);
}

/// Boot reconcile ends by following every running bot it caught up, and
/// that follow starts at the full [`PAUSE_GRACE`], never a zero-second
/// pause: a daemon restart or upgrade must not pause a running standing
/// bot at once, before its connectors and due heartbeats settle. A send
/// during the catch-up tells the follower to sync again, not to pause
/// sooner.
#[tokio::test(start_paused = true)]
async fn the_boot_follower_waits_the_full_pause_grace() {
    let (dir, _platform, manager) = crate::bots::tests::setup();
    // A runtime id, like every spawned bot's, so the global follow map
    // never carries this test's row into another test.
    let bot_id = format!("bot-{}", uuid::Uuid::new_v4().simple());
    manager
        .spawn(&crate::bots::tests::spec(&bot_id))
        .await
        .unwrap();
    let supervisor = Arc::new(
        Supervisor::new(SupervisorOptions {
            socket_path: dir.path().join("daemon.sock"),
            agent_dir: dir.path().to_path_buf(),
        })
        .expect("supervisor"),
    );
    supervisor.follow_running_bots(&manager);
    {
        let follows = follows().lock().unwrap();
        let follow = &follows[bot_id.as_str()];
        assert!(follow.running);
        assert_eq!(follow.grace, PAUSE_GRACE, "boot must not zero the grace");
        assert_eq!(follow.pause_at, None);
    }
    Supervisor::touch_bot(&bot_id);
    {
        let follows = follows().lock().unwrap();
        let follow = &follows[bot_id.as_str()];
        assert_eq!((follow.again, follow.grace), (true, PAUSE_GRACE));
    }
    // The follow task never polls (the test never awaits after arming
    // it), so the map row is the only state left: take it back out.
    assert!(follows().lock().unwrap().remove(bot_id.as_str()).is_some());
}

#[tokio::test]
async fn read_back_to_stops_at_the_aggregate_byte_cap() {
    let mut guest = FakeGuest::default();
    let big = "x".repeat(4_096);
    for step in 0..10 {
        guest.turn(&format!("b{step}"), &big);
    }
    let mut rows = vec![json!({
        "id": "b9",
        "index": 9,
        "message": { "role": "assistant", "content": [{ "type": "text", "text": big }] }
    })];
    let outcome = super::read_back_to_bounded(
        &mut guest,
        "guest-session",
        &mut rows,
        Some("never-found"),
        6_000,
        std::time::Duration::from_secs(5),
    )
    .await
    .unwrap();
    assert_eq!(outcome, super::BackreadOutcome::CapExceeded);
    assert_eq!(
        rows.len(),
        1,
        "oversized back-read page must not be retained"
    );

    let mut exact = vec![json!({
        "id": "b9",
        "index": 9,
        "message": { "role": "assistant", "content": [{ "type": "text", "text": big }] }
    })];
    let outcome = super::read_back_to_bounded(
        &mut guest,
        "guest-session",
        &mut exact,
        Some("never-found"),
        4_000,
        std::time::Duration::from_secs(5),
    )
    .await
    .unwrap();
    assert_eq!(outcome, super::BackreadOutcome::CapExceeded);
}

#[tokio::test(start_paused = true)]
async fn read_back_to_stops_when_the_wall_clock_budget_expires() {
    struct SlowGuest;
    impl GuestCommands for SlowGuest {
        async fn command(&mut self, _command: &DaemonCommand) -> Result<Value> {
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
            Ok(json!({ "messages": [] }))
        }
    }
    let mut guest = SlowGuest;
    let mut rows = vec![json!({
        "id": "r500",
        "index": 500,
        "message": { "role": "assistant", "content": [{ "type": "text", "text": "ok" }] }
    })];
    let outcome = super::read_back_to_bounded(
        &mut guest,
        "guest-session",
        &mut rows,
        Some("never-found"),
        1024 * 1024,
        std::time::Duration::from_secs(5),
    )
    .await
    .unwrap();
    assert_eq!(outcome, super::BackreadOutcome::TimedOut);
    assert_eq!(rows.len(), 1);
}

#[tokio::test]
async fn read_back_to_skips_older_pages_without_a_last_delivered_anchor() {
    let mut guest = FakeGuest::default();
    for step in 0..10 {
        guest.turn(&format!("a{step}"), "a step");
    }
    let mut rows = vec![json!({
        "id": "u-a9",
        "index": 19,
        "message": { "role": "assistant", "content": [{ "type": "text", "text": "ok" }] }
    })];
    let outcome = super::read_back_to_bounded(
        &mut guest,
        "guest-session",
        &mut rows,
        None,
        1024 * 1024,
        std::time::Duration::from_secs(5),
    )
    .await
    .unwrap();
    assert_eq!(outcome, super::BackreadOutcome::Complete);
    assert_eq!(
        rows.len(),
        1,
        "no anchor means no older page is read: the tail page is the window"
    );
}

#[tokio::test(start_paused = true)]
async fn outbox_messages_deliver_even_when_backread_times_out() {
    struct SlowHistoryGuest {
        outbox_served: bool,
    }
    impl GuestCommands for SlowHistoryGuest {
        async fn command(&mut self, command: &DaemonCommand) -> Result<Value> {
            match command {
                DaemonCommand::GetSessionMessages { start, .. } if *start < 0 => Ok(json!({
                    "messages": [{
                        "id": "r500",
                        "index": 500,
                        "message": { "role": "assistant", "content": [{ "type": "text", "text": "late" }] }
                    }]
                })),
                DaemonCommand::GetSessionMessages { .. } => {
                    tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                    Ok(json!({ "messages": [] }))
                }
                DaemonCommand::ReadRemoteParent { after_seq, .. } => {
                    if *after_seq == 0 && !self.outbox_served {
                        self.outbox_served = true;
                        Ok(json!({
                            "entries": [{
                                "seq": 1,
                                "id": "m1",
                                "message": "urgent outbox update",
                                "atMs": 1_000
                            }]
                        }))
                    } else {
                        Ok(json!({ "entries": [] }))
                    }
                }
                _ => Ok(json!({})),
            }
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let ledger = BotLedger::new(dir.path(), "bot-timeout-outbox");
    ledger.mark_turn("r0", DeliveryState::Sent).unwrap();
    let mut guest = SlowHistoryGuest {
        outbox_served: false,
    };
    let delivered = Arc::new(Mutex::new(Vec::new()));
    let err = sync_deliveries(
        &mut guest,
        &ledger,
        "guest-session",
        || None,
        || async { Ok(()) },
        |(), text| {
            let delivered = Arc::clone(&delivered);
            async move {
                delivered.lock().unwrap().push(text);
                Ok(())
            }
        },
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("timed out"), "{err}");
    assert_eq!(
        *delivered.lock().unwrap(),
        vec!["urgent outbox update".to_string()]
    );
    assert_eq!(
        ledger.delivery_marks().unwrap().delivered_turn.unwrap().key,
        "r0",
        "turn anchor stays intact for retry after timeout"
    );
}
