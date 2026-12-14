//! Bot → owner delivery and the pause policy, in the Mac supervisor.
//!
//! After an owner → bot send, the supervisor follows the bot: it reads the
//! bot session's state over the link until the session settles, then
//! delivers the settled run's final answer and each new guest outbox line
//! to the owner, once. The owner receives them through the `send_message`
//! route, like a local child's message. The bot ledger records every delivery before it starts, so a
//! restart never delivers twice: an interrupted delivery is never retried.
//! A bot with no new work for [`PAUSE_GRACE`] and no attached TUI is paused.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use pa_types::daemon::{DaemonCommand, DaemonWorkerCommand};
use serde_json::{json, Map, Value};

use super::guest::{GuestClient, MAX_NESTED_REPLY_BYTES};
use super::ledger::{BotLedger, DeliveryState};
use super::platform::PlatformError;
use super::registry::BotRegistry;
use super::remote_parent::{RemoteParentEntry, READ_PAGE_LINES};
use super::{manager_for, BotManager, BotRecord, BotStatus};
use pa_core::session_engine::agent_messaging::DEFAULT_AGENT_MESSAGE_MAX_CHARS;

use crate::backpressure::RouteAdmission;
use crate::messaging::{WakeOutcome, WORKER_REQUEST_TIMEOUT_MS};
use crate::registry::ResidentWorker;
use crate::supervisor::Supervisor;

/// How long a settled, idle bot stays running before it is paused.
pub const PAUSE_GRACE: Duration = Duration::from_secs(120);
/// How often the grace wait looks for a new send.
const GRACE_CHECK: Duration = Duration::from_secs(1);
/// Pause steps that may fail (an unreachable guest) before the bot is
/// paused without the idle check.
const PAUSE_STEP_ATTEMPTS: u32 = 3;
/// Sync attempts per follow, and the wait between them.
const SYNC_ATTEMPTS: u32 = 3;
const SYNC_RETRY: Duration = Duration::from_secs(10);
/// How often a sync re-reads a busy bot session: first after
/// `SETTLE_POLL`, then twice as long each time, up to `SETTLE_POLL_MAX`.
const SETTLE_POLL: Duration = Duration::from_secs(2);
const SETTLE_POLL_MAX: Duration = Duration::from_secs(10);
/// The transcript rows one read takes: a sync reads the newest page, then
/// older pages until it holds the last delivered row.
const TAIL_ROWS: u64 = 400;
/// The most transcript rows one sync holds while it reads back to the last
/// delivered row; a run longer than this has its answer skipped.
const MAX_RUN_ROWS: usize = 10_000;
const MAX_BACKREAD_PAGES: usize = 25;
const MAX_BACKREAD_BYTES: usize = 8 * 1024 * 1024;
const MAX_BACKREAD_WALL: Duration = Duration::from_secs(30);

/// One settled run after the last delivered row: the id of its last row
/// (the next run starts after it), the answer of its last assistant row
/// (its text, or the failure text when that model call failed; empty when
/// the run has no assistant row), and the timestamp (guest clock, ms) of
/// its first row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SettledAnswer {
    pub row_id: String,
    pub answer: String,
    pub started_at: Option<u64>,
}

impl SettledAnswer {
    /// Whether the bot messaged its owner during this run.
    fn replied(&self, outbox_times: &[u64]) -> bool {
        self.started_at
            .is_some_and(|started_at| outbox_times.iter().any(|at| *at >= started_at))
    }
}

/// A row's timestamp: epoch ms on message rows, the entry's ISO time on
/// custom rows.
fn row_timestamp(row: &Value) -> Option<u64> {
    let timestamp = &row["message"]["timestamp"];
    timestamp
        .as_u64()
        .or_else(|| timestamp.as_str().and_then(crate::util::iso_to_unix_ms))
}

/// The settled run after the last delivered row: one per settled run,
/// however many owner messages the run answered. `Err` names the newest
/// row when the last delivered row is not in `rows`: what came after it
/// may or may not have been delivered, so nothing is.
pub(crate) fn settled_answer(
    rows: &[Value],
    last_delivered: Option<&str>,
) -> std::result::Result<Option<SettledAnswer>, String> {
    let start = match last_delivered {
        None => 0,
        Some(id) => {
            let Some(position) = rows.iter().position(|row| row["id"].as_str() == Some(id)) else {
                let newest = rows.iter().rev().find_map(|row| row["id"].as_str());
                return newest.map_or(Ok(None), |id| Err(id.to_string()));
            };
            position + 1
        }
    };
    let run = &rows[start.min(rows.len())..];
    let Some(row_id) = run.iter().rev().find_map(|row| row["id"].as_str()) else {
        return Ok(None);
    };
    // Like a local child's answer: a failed final call answers with its
    // error, else the newest assistant text does (a run can end on a
    // textless tool call such as `rlm.end_turn()`).
    let mut assistant = run
        .iter()
        .rev()
        .map(|row| &row["message"])
        .filter(|message| message["role"] == "assistant")
        .peekable();
    let answer = match assistant.peek() {
        Some(last) if last["stopReason"] == "error" => {
            crate::types::failed_call_answer(last["errorMessage"].as_str())
        }
        _ => assistant
            .map(crate::types::message_text)
            .find(|text| !text.trim().is_empty())
            .unwrap_or_default(),
    };
    Ok(Some(SettledAnswer {
        row_id: row_id.to_string(),
        answer,
        started_at: run.first().and_then(row_timestamp),
    }))
}

/// Whether the guest session runs turn work: a turn, compaction, a shell,
/// tools, children, or queued input. The delivery lane reads it: a
/// settled turn's answer is deliverable once this is false, even while
/// background kernel work outlives the turn.
fn guest_turn_busy_flags(state: &Value) -> bool {
    let flag = |name: &str| state[name].as_bool().unwrap_or(false);
    [
        "isStreaming",
        "isCompacting",
        "isBashRunning",
        "isRunningTools",
        "hasRunningSubagents",
        "hasRunningRlmChildren",
    ]
    .into_iter()
    .any(flag)
        || state["sessionActions"]["queuedCount"]
            .as_u64()
            .is_some_and(|count| count > 0)
}

/// Whether the guest session holds off the idle pause: turn work, or
/// background kernel work that outlives the settled turn. Only the pause
/// verdict and the refresh's busy probe read it — never the delivery
/// lane, whose answers must not wait on work the turn already ended with.
///
/// This is the ONE busy predicate both pause sides read: the owner's
/// verdict over the link's `get_state`, and the guest's own self-pause
/// over its roster summary. The two shapes carry the same queue
/// differently — `sessionActions.queuedCount` in a `get_state`,
/// `isSessionActive` in a roster summary — so both are read here and
/// later pause inputs are added in one place.
pub(super) fn guest_pause_busy_flags(state: &Value) -> bool {
    let flag = |name: &str| state[name].as_bool().unwrap_or(false);
    guest_turn_busy_flags(state) || flag("isSessionActive") || flag("hasBackgroundKernelWork")
}

/// One slice of the bot session's transcript, `rows[start:][:limit]` over
/// the rows a delivery reads.
async fn transcript_rows<G: GuestCommands>(
    guest: &mut G,
    session: &str,
    start: i64,
    limit: u64,
) -> Result<Vec<Value>> {
    let page = guest
        .command(&DaemonCommand::GetSessionMessages {
            id: None,
            active_session_id: session.to_string(),
            start,
            limit,
            roles: ["user", "assistant", "custom"].map(str::to_string).to_vec(),
            session_file: None,
            rest: Map::default(),
        })
        .await?;
    Ok(page["messages"].as_array().cloned().unwrap_or_default())
}

fn approx_value_bytes(value: &Value) -> usize {
    match value {
        Value::Null | Value::Bool(_) => 8,
        Value::Number(_) => 16,
        Value::String(text) => text.len().saturating_add(24),
        Value::Array(items) => items
            .iter()
            .map(approx_value_bytes)
            .fold(24_usize, usize::saturating_add),
        Value::Object(map) => map
            .iter()
            .map(|(k, v)| k.len().saturating_add(approx_value_bytes(v)))
            .fold(24_usize, usize::saturating_add),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BackreadOutcome {
    Complete,
    CapExceeded,
    TimedOut,
}

async fn read_back_to<G: GuestCommands>(
    guest: &mut G,
    session: &str,
    rows: &mut Vec<Value>,
    last_delivered: Option<&str>,
) -> Result<BackreadOutcome> {
    read_back_to_bounded(
        guest,
        session,
        rows,
        last_delivered,
        MAX_BACKREAD_BYTES,
        MAX_BACKREAD_WALL,
    )
    .await
}

pub(super) async fn read_back_to_bounded<G: GuestCommands>(
    guest: &mut G,
    session: &str,
    rows: &mut Vec<Value>,
    last_delivered: Option<&str>,
    max_bytes: usize,
    wall_budget: Duration,
) -> Result<BackreadOutcome> {
    if last_delivered.is_none() {
        return Ok(BackreadOutcome::Complete);
    }
    let holds_last = |rows: &[Value]| {
        last_delivered.is_some_and(|id| rows.iter().any(|row| row["id"].as_str() == Some(id)))
    };
    let deadline = tokio::time::Instant::now() + wall_budget;
    let mut total_bytes: usize = rows.iter().map(approx_value_bytes).sum();
    let mut pages = 0_usize;
    while rows.len() < MAX_RUN_ROWS
        && pages < MAX_BACKREAD_PAGES
        && total_bytes < max_bytes
        && !holds_last(rows)
    {
        let first = rows
            .first()
            .and_then(|row| row["index"].as_u64())
            .unwrap_or(0);
        if first == 0 {
            break;
        }
        let start = first.saturating_sub(TAIL_ROWS);
        let expected = first - start;
        let Ok(page_res) = tokio::time::timeout_at(
            deadline,
            transcript_rows(guest, session, i64::try_from(start)?, expected),
        )
        .await
        else {
            return Ok(BackreadOutcome::TimedOut);
        };
        let mut older = page_res?;
        if older.is_empty() {
            break;
        }
        let room = MAX_RUN_ROWS.saturating_sub(rows.len());
        let cap = usize::try_from(expected).unwrap_or(room).min(room);
        if older.len() > cap {
            older.drain(..older.len() - cap);
        }
        let older_first = older
            .first()
            .and_then(|row| row["index"].as_u64())
            .unwrap_or(first);
        if older_first >= first {
            break;
        }
        let page_bytes: usize = older.iter().map(approx_value_bytes).sum();
        if total_bytes.saturating_add(page_bytes) > max_bytes {
            return Ok(BackreadOutcome::CapExceeded);
        }
        total_bytes = total_bytes.saturating_add(page_bytes);
        older.append(rows);
        *rows = older;
        pages += 1;
    }
    if !holds_last(rows)
        && (total_bytes >= max_bytes || pages >= MAX_BACKREAD_PAGES || rows.len() >= MAX_RUN_ROWS)
    {
        return Ok(BackreadOutcome::CapExceeded);
    }
    Ok(BackreadOutcome::Complete)
}

/// The guest session's live state over the link.
async fn guest_state<G: GuestCommands>(guest: &mut G, session: &str) -> Result<Value> {
    guest
        .command(&DaemonCommand::GetState {
            id: None,
            active_session_id: session.to_string(),
            rest: Map::default(),
        })
        .await
}

/// Whether the guest session runs turn work (the delivery lane's
/// settle gate).
async fn guest_turn_busy<G: GuestCommands>(guest: &mut G, session: &str) -> Result<bool> {
    Ok(guest_turn_busy_flags(&guest_state(guest, session).await?))
}

/// The guest daemon commands a sync needs; [`GuestClient`] over the link.
pub(crate) trait GuestCommands: Send {
    fn command(
        &mut self,
        command: &DaemonCommand,
    ) -> impl std::future::Future<Output = Result<Value>> + Send;

    /// The raw bytes of one `ReadNestedRequests` reply, so the host can
    /// bound the payload while it parses straight from the frame. The
    /// real guest link enforces its own tighter raw-frame cap; a test
    /// double falls back to the JSON command and re-encodes the reply.
    fn read_nested_requests_raw(
        &mut self,
    ) -> impl std::future::Future<Output = Result<Vec<u8>>> + Send {
        async move {
            let value = self
                .command(&DaemonCommand::ReadNestedRequests {
                    id: None,
                    rest: Map::default(),
                })
                .await?;
            Ok(serde_json::to_vec(
                &json!({ "success": true, "data": value }),
            )?)
        }
    }
}

impl GuestCommands for GuestClient {
    async fn command(&mut self, command: &DaemonCommand) -> Result<Value> {
        Ok(GuestClient::command(self, command).await?)
    }

    async fn read_nested_requests_raw(&mut self) -> Result<Vec<u8>> {
        GuestClient::raw_command(
            self,
            &DaemonCommand::ReadNestedRequests {
                id: None,
                rest: Map::default(),
            },
            MAX_NESTED_REPLY_BYTES,
        )
        .await
        .map_err(anyhow::Error::from)
    }
}

/// Room kept in each part for its `[bot answer part i/n]` line.
const PART_HEADER_CHARS: usize = 40;
/// The most parts one answer delivers; a longer answer is cut and ends
/// with a note pointing at the bot session, so one answer cannot flood
/// the owner with follow-up deliveries.
pub(crate) const MAX_ANSWER_PARTS: usize = 4;

/// A turn answer as agent messages: whole when it fits one, else split into
/// numbered parts that each fit, up to [`MAX_ANSWER_PARTS`]. The parts'
/// bodies join to the delivered answer; a longer one is cut and ends with
/// a note that says where the rest lives.
fn answer_parts(answer: &str) -> Vec<String> {
    let answer = answer.trim();
    if answer.chars().count() <= DEFAULT_AGENT_MESSAGE_MAX_CHARS {
        return vec![answer.to_string()];
    }
    let chars: Vec<char> = answer.chars().collect();
    let chunks: Vec<&[char]> = chars
        .chunks(DEFAULT_AGENT_MESSAGE_MAX_CHARS - PART_HEADER_CHARS)
        .collect();
    let count = chunks.len().min(MAX_ANSWER_PARTS);
    let mut parts: Vec<String> = chunks[..count]
        .iter()
        .enumerate()
        .map(|(index, chunk)| {
            let chunk: String = chunk.iter().collect();
            format!("[bot answer part {}/{count}]\n{chunk}", index + 1)
        })
        .collect();
    if chunks.len() > count {
        parts.push(format!(
            "[bot answer cut after {count} parts: ask the bot to write the full answer to a \
             file and copy it with rlm.pull_bot_files]"
        ));
    }
    parts
}

enum Delivery {
    Turn(String),
    /// An outbox line's sequence number and write time.
    OutboxLine(u64, u64),
}

/// The most outbox pages one sync reads.
pub(crate) const MAX_OUTBOX_PAGES: usize = 4;
/// The most outbox bytes one sync delivers; the rest arrives on the next
/// sync, resumed from the ledger's last delivered line.
pub(crate) const MAX_OUTBOX_BYTES: usize = 4 * 1024 * 1024;

/// The owner end of one sync. The owner session is resolved (woken when
/// passivated) before each delivery's mark moves: a lookup that fails
/// leaves that mark where it was, so the next sync delivers, and a long
/// run's later message never reaches a worker passivated meanwhile.
struct OwnerRoute<O, D> {
    resolve: O,
    deliver: D,
}

impl<O, OF, D, F, T> OwnerRoute<O, D>
where
    O: FnMut() -> OF + Send,
    OF: std::future::Future<Output = Result<T>> + Send,
    D: FnMut(T, String) -> F + Send,
    F: std::future::Future<Output = Result<()>> + Send,
    T: Clone + Send,
{
    /// Deliver `parts` under `delivery`'s mark: `sending` (fsynced), the
    /// parts, then `sent`. A part that fails leaves the delivery
    /// `uncertain`: no part is resent. `None` records a run that already
    /// answered through its outbox.
    async fn send(
        &mut self,
        ledger: &BotLedger,
        delivery: &Delivery,
        parts: Option<Vec<String>>,
    ) -> Result<()> {
        let mark = |state| match delivery {
            Delivery::Turn(turn_id) => ledger.mark_turn(turn_id, state),
            Delivery::OutboxLine(seq, _) => ledger.mark_remote_parent(*seq, state),
        };
        let Some(parts) = parts else {
            return mark(DeliveryState::Replied);
        };
        let target = (self.resolve)().await?;
        match delivery {
            Delivery::OutboxLine(seq, at_ms) => ledger.begin_remote_parent(*seq, *at_ms)?,
            Delivery::Turn(_) => mark(DeliveryState::Sending)?,
        }
        let mut outcome = Ok(());
        for part in parts {
            outcome = (self.deliver)(target.clone(), part).await;
            if outcome.is_err() {
                break;
            }
        }
        mark(if outcome.is_ok() {
            DeliveryState::Sent
        } else {
            DeliveryState::Uncertain
        })?;
        outcome
    }
}

/// The guest outbox lines after `after_seq`, and whether lines remain past
/// the read caps. The guest answers one page of lines per read, so a
/// backlog never outgrows one link frame. One read takes at most
/// [`MAX_OUTBOX_PAGES`] pages and [`MAX_OUTBOX_BYTES`] bytes, and stops at
/// a line that does not move past the last one: a guest that answers old
/// lines again cannot loop the owner's daemon or grow its memory. A line
/// past the byte cap never stalls the cursor: taken alone when nothing
/// else was, it is the page's own bound. The ledger resumes from the last
/// delivered line, and the backlog flag says the caps stopped
/// mid-history, so the follower runs another bounded sync before any
/// pause instead of leaving the rest for an unrelated wake.
async fn read_outbox<G: GuestCommands>(
    guest: &mut G,
    mut after_seq: u64,
) -> Result<(Vec<RemoteParentEntry>, bool)> {
    let mut messages: Vec<RemoteParentEntry> = Vec::new();
    let mut bytes = 0_usize;
    let mut backlog = false;
    for page_index in 0..MAX_OUTBOX_PAGES {
        let outbox = guest
            .command(&DaemonCommand::ReadRemoteParent {
                id: None,
                after_seq,
                rest: Map::default(),
            })
            .await?;
        let page: Vec<RemoteParentEntry> = serde_json::from_value(outbox["entries"].clone())?;
        let before = messages.len();
        for entry in page {
            if entry.seq <= after_seq {
                break;
            }
            if bytes + entry.message.len() > MAX_OUTBOX_BYTES {
                // An oversized line left untaken would stall the cursor
                // forever: every later sync stops at it again. Taken
                // alone (nothing else was), one line is the page's own
                // bound; left for the next sync, it leads it and is
                // taken alone there.
                backlog = true;
                if messages.is_empty() {
                    after_seq = entry.seq;
                    messages.push(entry);
                }
                break;
            }
            after_seq = entry.seq;
            bytes += entry.message.len();
            messages.push(entry);
        }
        if bytes >= MAX_OUTBOX_BYTES {
            backlog = true;
            break;
        }
        if messages.len() - before < READ_PAGE_LINES {
            break;
        }
        if page_index + 1 == MAX_OUTBOX_PAGES {
            backlog = true;
        }
    }
    Ok((messages, backlog))
}

/// Wait until the guest session's turn work settles (background work
/// never delays delivery), then deliver the settled run's
/// answer once: `sending` (fsynced), deliver, then `sent`. Each new outbox
/// line is delivered the same way, while the run is still busy too, so a
/// mid-run message arrives like a local child's. A run in which the bot
/// messaged its owner has those messages as its answer; its own final
/// answer is not delivered. Write times of delivered lines stay in the
/// ledger, so a run that settles after its message was delivered is still
/// attributed. A delivery that fails is `uncertain`; neither it nor one a
/// crash interrupted is retried. A run with no answer text delivers
/// what `no_answer` gives, read once the run settled (the error of an
/// expired owner login). `resolve_owner` finds the owner session before
/// each delivery's mark moves, and `deliver` routes one part to it. Returns the
/// number of settled runs with an answer (0 or 1) and whether outbox lines
/// remain past the read caps, so the caller syncs again before pausing.
pub(crate) async fn sync_deliveries<G, O, OF, D, F, T>(
    guest: &mut G,
    ledger: &BotLedger,
    session: &str,
    no_answer: impl FnOnce() -> Option<String> + Send,
    resolve_owner: O,
    deliver: D,
) -> Result<(usize, bool)>
where
    G: GuestCommands,
    O: FnMut() -> OF + Send,
    OF: std::future::Future<Output = Result<T>> + Send,
    D: FnMut(T, String) -> F + Send,
    F: std::future::Future<Output = Result<()>> + Send,
    T: Clone + Send,
{
    let marks = ledger.delivery_marks()?;
    let mut outbox_times = marks.outbox_times;
    let last_turn = marks.delivered_turn.map(|mark| mark.key);
    let mut last_seq = marks.remote_parent.map_or(0, |mark| mark.key);
    let mut owner = OwnerRoute {
        resolve: resolve_owner,
        deliver,
    };
    let mut poll = SETTLE_POLL;
    // Follow the bot session until it settles, like a local child's watcher.
    // A page read while a new run started is read again once that run
    // settles, so a mid-run step is never taken for an answer.
    let mut rows = loop {
        if guest_turn_busy(guest, session).await? {
            // A message the bot sends its owner mid-run is delivered now,
            // not when the run settles.
            let (lines, _) = read_outbox(guest, last_seq).await?;
            for line in lines {
                last_seq = line.seq;
                outbox_times.push(line.at_ms);
                let delivery = Delivery::OutboxLine(line.seq, line.at_ms);
                let parts = Some(vec![line.message]);
                owner.send(ledger, &delivery, parts).await?;
            }
            tokio::time::sleep(poll).await;
            poll = (poll * 2).min(SETTLE_POLL_MAX);
            continue;
        }
        let rows = transcript_rows(guest, session, -i64::try_from(TAIL_ROWS)?, TAIL_ROWS).await?;
        if !guest_turn_busy(guest, session).await? {
            break rows;
        }
    };
    let backread = read_back_to(guest, session, &mut rows, last_turn.as_deref()).await?;
    let (messages, backlog) = read_outbox(guest, last_seq).await?;
    outbox_times.extend(messages.iter().map(|message| message.at_ms));
    let mut settled = 0;
    match backread {
        BackreadOutcome::TimedOut => {}
        BackreadOutcome::CapExceeded => {
            if let Some(newest) = rows.iter().rev().find_map(|row| row["id"].as_str()) {
                eprintln!(
                    "pa-daemon: bots: the transcript back-read passed its {MAX_BACKREAD_BYTES}-byte                      cap before the last delivered row; skipping this run's answer"
                );
                ledger.mark_turn(newest, DeliveryState::Uncertain)?;
            }
        }
        BackreadOutcome::Complete => match settled_answer(&rows, last_turn.as_deref()) {
            Ok(Some(run)) => {
                settled = 1;
                let answer = if run.replied(&outbox_times) {
                    None
                } else if run.answer.trim().is_empty() {
                    no_answer().map(|text| vec![text])
                } else {
                    Some(answer_parts(&run.answer))
                };
                owner
                    .send(ledger, &Delivery::Turn(run.row_id), answer)
                    .await?;
            }
            Ok(None) => {}
            Err(newest) => {
                eprintln!(
                    "pa-daemon: bots: the last delivered answer is not in the last {MAX_RUN_ROWS} \
                     transcript rows; skipping this run's answer"
                );
                ledger.mark_turn(&newest, DeliveryState::Uncertain)?;
            }
        },
    }
    for line in messages {
        let delivery = Delivery::OutboxLine(line.seq, line.at_ms);
        let parts = Some(vec![line.message]);
        owner.send(ledger, &delivery, parts).await?;
    }
    if backread == BackreadOutcome::TimedOut {
        bail!("the transcript back-read timed out before finding the last delivered row");
    }
    Ok((settled, backlog))
}

/// One bot's follower. A single task per bot syncs, waits out the grace,
/// and runs the pause step, so two syncs of one bot never overlap.
#[derive(Default)]
struct Follow {
    running: bool,
    /// A send arrived while the follower ran: sync again before any pause.
    again: bool,
    /// The idle time before the pause step; the longest a caller asked for.
    grace: Duration,
    /// Unix milliseconds when the running grace wait ends.
    pause_at: Option<i64>,
    /// The last pause verdict held the pause on background work: the
    /// `/bots` row says so instead of a countdown that keeps resetting.
    held: bool,
}

fn follows() -> &'static Mutex<HashMap<String, Follow>> {
    static FOLLOWS: OnceLock<Mutex<HashMap<String, Follow>>> = OnceLock::new();
    FOLLOWS.get_or_init(Mutex::default)
}

/// Whether a send arrived since the last check; clears the flag.
fn take_again(bot_id: &str) -> bool {
    follows()
        .lock()
        .unwrap()
        .get_mut(bot_id)
        .is_some_and(|follow| std::mem::take(&mut follow.again))
}

/// When the bot's running grace wait ends (Unix ms); `None` outside the wait.
#[must_use]
pub(crate) fn pause_at(bot_id: &str) -> Option<i64> {
    follows()
        .lock()
        .unwrap()
        .get(bot_id)
        .and_then(|follow| follow.pause_at)
}

fn set_pause_at(bot_id: &str, pause_at: Option<i64>) {
    if let Some(follow) = follows().lock().unwrap().get_mut(bot_id) {
        follow.pause_at = pause_at;
    }
}

/// Whether the bot's last pause verdict was held by background work.
#[must_use]
pub(crate) fn pause_held(bot_id: &str) -> bool {
    follows()
        .lock()
        .unwrap()
        .get(bot_id)
        .is_some_and(|follow| follow.held)
}

/// Wait out the grace; returns early with `true` when a send arrives.
async fn wait_grace(bot_id: &str, grace: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + grace;
    let grace_ms = i64::try_from(grace.as_millis()).unwrap_or(i64::MAX);
    set_pause_at(
        bot_id,
        Some(super::manager::now_ms().saturating_add(grace_ms)),
    );
    let sent = loop {
        if take_again(bot_id) {
            break true;
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            break false;
        }
        tokio::time::sleep(GRACE_CHECK.min(deadline - now)).await;
    };
    set_pause_at(bot_id, None);
    sent
}

/// The records the boot follower catches up: running, and managed by
/// this daemon. A mirrored child row belongs to its parent bot's daemon,
/// which follows and pauses it; following it here would pause a bot its
/// parent still runs and prune the checkpoint its parent still points at.
fn boot_follows(manager: &BotManager, record: &BotRecord) -> bool {
    record.status == BotStatus::Running && manager.manages(record)
}

impl Supervisor {
    /// Note a send to the bot before it starts: a running follower then
    /// syncs again and waits the full grace instead of pausing.
    pub(crate) fn touch_bot(bot_id: &str) {
        if let Some(follow) = follows().lock().unwrap().get_mut(bot_id) {
            if follow.running {
                follow.again = true;
                follow.grace = follow.grace.max(PAUSE_GRACE);
                // New work arrived: whatever held the last pause no
                // longer describes the bot.
                follow.held = false;
            }
        }
    }

    /// Boot reconcile: catch up every running bot, then pause the idle ones.
    pub async fn reconcile_bots_on_boot(self: &Arc<Self>) {
        // No registry: no bot was ever spawned here, so skip the credential read.
        if !BotRegistry::path_in(&self.options.agent_dir).exists() {
            return;
        }
        let manager = match manager_for(&self.options.agent_dir) {
            Ok(manager) => manager,
            Err(error) => {
                eprintln!("pa-daemon: bots: boot reconcile skipped: {error:#}");
                return;
            }
        };
        if let Err(error) = manager.reconcile_on_boot().await {
            eprintln!("pa-daemon: bots: boot reconcile failed: {error:#}");
            return;
        }
        self.follow_running_bots(&manager);
    }

    /// Follow every running bot this daemon manages, as boot reconcile
    /// ends. Each follow starts at the full [`PAUSE_GRACE`]: a daemon
    /// restart or upgrade must not pause a running standing bot at once,
    /// before its connectors and due heartbeats settle.
    fn follow_running_bots(self: &Arc<Self>, manager: &BotManager) {
        for record in manager.list() {
            if boot_follows(manager, &record) {
                self.follow_bot(&record.bot_id);
            }
        }
    }

    /// Follow one bot: deliver its settled answer and outbox lines, then
    /// pause it after [`PAUSE_GRACE`] with no new work. An owner → bot
    /// send enters here, and so does boot reconcile for the running bots
    /// it caught up.
    ///
    /// # Panics
    ///
    /// Panics when the follow-state mutex is poisoned.
    pub fn follow_bot(self: &Arc<Self>, bot_id: &str) {
        {
            let mut follows = follows().lock().unwrap();
            let follow = follows.entry(bot_id.to_string()).or_default();
            if follow.running {
                follow.again = true;
                return;
            }
            *follow = Follow {
                running: true,
                again: false,
                grace: PAUSE_GRACE,
                pause_at: None,
                held: false,
            };
        }
        if super::manager_for(&self.options.agent_dir)
            .ok()
            .and_then(|manager| manager.get(bot_id))
            .is_some_and(|record| record.bots)
        {
            super::nested_broker::ensure_broker(&self.options.agent_dir, bot_id);
        }
        let this = Arc::clone(self);
        let bot_id = bot_id.to_string();
        tokio::spawn(async move {
            loop {
                // A backlog past the read caps syncs again at once: the
                // pause never leaves queued owner messages for an
                // unrelated wake.
                if this.sync_with_retries(&bot_id).await || take_again(&bot_id) {
                    continue;
                }
                let grace = follows()
                    .lock()
                    .unwrap()
                    .get(&bot_id)
                    .map_or(PAUSE_GRACE, |follow| follow.grace);
                // A send during the grace syncs at once, not after the grace.
                if wait_grace(&bot_id, grace).await {
                    continue;
                }
                let mut failed_pause_steps = 0;
                let round_again = loop {
                    let error = match this.pause_step(&bot_id).await {
                        Ok(again) => break again,
                        Err(error) => error,
                    };
                    // The next settled turn tries the pause again.
                    if this.storage_full(&bot_id, &error).await {
                        break false;
                    }
                    // An unreachable guest is tried again soon; after that
                    // the bot is paused anyway, so it does not run unwatched.
                    if failed_pause_steps + 1 < PAUSE_STEP_ATTEMPTS {
                        failed_pause_steps += 1;
                        eprintln!(
                            "pa-daemon: bots: {bot_id}: pause after settle failed: {error:#}"
                        );
                        tokio::time::sleep(SYNC_RETRY).await;
                        continue;
                    }
                    eprintln!(
                        "pa-daemon: bots: {bot_id}: pause after settle failed; pausing anyway: {error:#}"
                    );
                    // An attached TUI or a failed pause keeps watching.
                    match this.pause_now(&bot_id).await {
                        Ok(again) => break again,
                        Err(error) => {
                            if this.storage_full(&bot_id, &error).await {
                                break false;
                            }
                            eprintln!("pa-daemon: bots: {bot_id}: pause failed: {error:#}");
                            break true;
                        }
                    }
                };
                if round_again {
                    // The pause step kept the bot running (new work, a
                    // backlog, or an attach): watch another round.
                    continue;
                }
                let mut follows = follows().lock().unwrap();
                let follow = follows.entry(bot_id.clone()).or_default();
                if std::mem::take(&mut follow.again) {
                    continue;
                }
                follow.running = false;
                return;
            }
        });
    }

    /// Whether `error` is a pause refused because the team's checkpoint
    /// storage is full. The bot then stays running, and its owner is told.
    async fn storage_full(self: &Arc<Self>, bot_id: &str, error: &anyhow::Error) -> bool {
        if !matches!(
            error.downcast_ref::<PlatformError>(),
            Some(PlatformError::CheckpointQuota(_))
        ) {
            return false;
        }
        let record = manager_for(&self.options.agent_dir)
            .ok()
            .and_then(|manager| manager.get(bot_id));
        let name = record
            .as_ref()
            .map_or(bot_id, |record| record.name.as_str());
        eprintln!(
            "pa-daemon: bots: bot {name} stays running: the team's checkpoint storage is full; delete old checkpoints to allow pause"
        );
        if let Some(record) = &record {
            let note = "This bot cannot pause and keeps running: the team's checkpoint storage is full. Delete old checkpoints or delete the bot.";
            let delivered = async {
                let target = self.owner_target(record).await?;
                self.route_to_owner(&target, record, note).await
            };
            if let Err(error) = delivered.await {
                eprintln!("pa-daemon: bots: bot {name}: the storage note did not reach the owner: {error:#}");
            }
        }
        true
    }

    /// A failed sync (a dropped link) is tried again before the pause step,
    /// so a settled answer is not left behind. Answers whether outbox
    /// lines remain past the read caps; a fully failed sync answers
    /// `false`: the pause attempts carry it from there.
    async fn sync_with_retries(self: &Arc<Self>, bot_id: &str) -> bool {
        for attempt in 1..=SYNC_ATTEMPTS {
            match self.sync_bot(bot_id).await {
                Ok(backlog) => return backlog,
                Err(error) => {
                    eprintln!(
                        "pa-daemon: bots: {bot_id}: reply sync failed (attempt {attempt}): {error:#}"
                    );
                    tokio::time::sleep(SYNC_RETRY).await;
                }
            }
        }
        false
    }

    /// Wait for the bot session to settle, then deliver what is new.
    /// Answers whether outbox lines remain past the read caps.
    async fn sync_bot(self: &Arc<Self>, bot_id: &str) -> Result<bool> {
        let manager = manager_for(&self.options.agent_dir)?;
        let record = manager
            .get(bot_id)
            .ok_or_else(|| anyhow!("unknown bot {bot_id}"))?;
        let ledger = BotLedger::new(&self.options.agent_dir, bot_id);
        let mut client = GuestClient::connect(&manager, &record).await?;
        let record = &record;
        // A turn that failed on an expired login ends with that error. The
        // refresher keeps the login state current while the bot runs.
        manager.refresh_logins(record).await;
        let (settled, backlog) = sync_deliveries(
            &mut client,
            &ledger,
            &record.guest_session_id,
            || manager.login_expired(record),
            || self.owner_target(record),
            |target, text| async move { self.route_to_owner(&target, record, &text).await },
        )
        .await?;
        if settled > 0 {
            manager.record_turn(bot_id)?;
        }
        // The guest session's live model and thinking, as the record's:
        // the /bots row shows them, and the next create provisions the
        // model's provider key (a `set_model` in the guest otherwise
        // leaves the record at the spawn model).
        match client
            .command(&DaemonCommand::GetState {
                id: None,
                active_session_id: record.guest_session_id.clone(),
                rest: Map::default(),
            })
            .await
        {
            Ok(state) => {
                if let Err(error) = manager.adopt_guest_model(bot_id, &state) {
                    eprintln!("pa-daemon: bots: {bot_id}: the model sync failed: {error:#}");
                }
            }
            Err(error) => {
                eprintln!("pa-daemon: bots: {bot_id}: the model read failed: {error}");
            }
        }
        // The bot's children land in this registry, so the /bots tree and
        // the delete cascade know them; a child the bot deleted itself goes
        // again. Only a bot allowed to spawn bots is asked: a guest
        // without the grant has no children, so its rows could only be
        // forged, and `merge_children` refuses them a second time.
        if record.bots {
            if let Err(error) = self.sync_child_bots(&manager, record, &mut client).await {
                eprintln!("pa-daemon: bots: {bot_id}: child bot sync failed: {error:#}");
            }
        }
        // The bot's global-harness refinements merge into the owner's. The
        // probe is one cheap guest call; a failure never blocks delivery,
        // and the next settle or wake retries it.
        if let Err(error) = manager.pull_global_harness(record).await {
            eprintln!("pa-daemon: bots: {bot_id}: the harness pull failed: {error:#}");
        }
        Ok(backlog)
    }

    /// Pull the bot's children (its own daemon's `list_bots` rows) into
    /// this registry.
    async fn sync_child_bots(
        self: &Arc<Self>,
        manager: &BotManager,
        record: &BotRecord,
        client: &mut GuestClient,
    ) -> Result<()> {
        let reply = client
            .command(&DaemonCommand::ListBots {
                id: None,
                owner_session_id: None,
                rest: Map::default(),
            })
            .await
            .map_err(|error| anyhow!("the bot did not list its children: {error}"))?;
        // A guest without a registry answers an empty, marked list: that is
        // not "the children are gone", so the merged records stay.
        if reply.get("registry").and_then(Value::as_bool) == Some(false) {
            return Ok(());
        }
        let rows = reply
            .get("bots")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        manager.merge_children(&record.bot_id, &rows).await
    }

    /// The worker that holds the bot's owner session, waking the session by
    /// its durable id when no worker holds it.
    async fn owner_target(self: &Arc<Self>, record: &BotRecord) -> Result<Arc<ResidentWorker>> {
        let owner = record.owner_session_id.as_str();
        Ok(match self.registry.resolve(owner).await {
            Ok(resident) => resident,
            Err(error) => match self.wake_saved_target(&error, owner, None, None).await {
                WakeOutcome::Woken(resident) => resident,
                WakeOutcome::Unknown => bail!("the owner session {owner} no longer exists"),
                WakeOutcome::Failed(error) => bail!(error),
            },
        })
    }

    /// Route one bot message into the owner session's worker `target`.
    async fn route_to_owner(
        self: &Arc<Self>,
        target: &Arc<ResidentWorker>,
        record: &BotRecord,
        text: &str,
    ) -> Result<()> {
        let owner = record.owner_session_id.as_str();
        let delivery = DaemonWorkerCommand::WorkerDeliverMessage {
            id: None,
            target_active_session_id: target.worker_id.clone(),
            message: text.to_string(),
            sender: json!({
                "activeSessionId": record.bot_id,
                "sessionId": record.bot_id,
                "sessionName": record.name,
                "runtimeKind": "bot",
                "parentSessionId": owner,
                "clientId": "agent",
            }),
            delivery_mode: Some(json!("follow_up")),
            rest: Map::default(),
        };
        let response = self
            .route_command_typed(
                target,
                "worker_deliver_message",
                serde_json::to_value(&delivery)?,
                WORKER_REQUEST_TIMEOUT_MS,
                RouteAdmission::SupervisorInternal,
            )
            .await?;
        if !response.success {
            bail!(response
                .error
                .unwrap_or_else(|| "delivery failed".to_string()));
        }
        Ok(())
    }

    /// Pause a running bot: after an idle verdict, or when its guest did
    /// not answer. Returns whether the follower must keep watching: a TUI
    /// is attached, a child bot runs, or a send arrived during the pause
    /// (the bot is then resumed).
    async fn pause_now(self: &Arc<Self>, bot_id: &str) -> Result<bool> {
        let manager = manager_for(&self.options.agent_dir)?;
        let running = manager
            .get(bot_id)
            .is_some_and(|record| record.status == BotStatus::Running);
        let sent = follows()
            .lock()
            .unwrap()
            .get(bot_id)
            .is_some_and(|follow| follow.again);
        if !running || sent {
            return Ok(false);
        }
        // A bot whose child bot still runs is held here too, also when its
        // guest did not answer: its daemon follows and pauses that child.
        if manager.attached(bot_id) || manager.runs_child(bot_id) {
            return Ok(true);
        }
        manager.pause(bot_id).await?;
        // A send that started during the pause finds the bot paused.
        if take_again(bot_id) {
            manager.ensure_running(bot_id).await?;
            return Ok(true);
        }
        Ok(false)
    }

    /// The pause step after the grace. Turns the guest ran on its own
    /// (heartbeats, cron) are delivered first. The bot is paused when no
    /// send arrived, no TUI is attached, and the guest session is idle with
    /// an empty queue. Returns whether the follower must go round again: a
    /// busy guest, an attached TUI, or a send during the pause.
    async fn pause_step(self: &Arc<Self>, bot_id: &str) -> Result<bool> {
        let manager = manager_for(&self.options.agent_dir)?;
        let Some(record) = manager.get(bot_id) else {
            return Ok(false);
        };
        if record.status != BotStatus::Running {
            return Ok(false);
        }
        if manager.attached(bot_id) {
            return Ok(true);
        }
        // A failed catch-up does not keep an idle bot running: what it did
        // not deliver stays after the last mark for the next follow. A
        // catch-up that hits the read caps runs another round instead of
        // pausing on a backlog.
        match self.sync_bot(bot_id).await {
            Ok(backlog) => {
                if backlog {
                    return Ok(true);
                }
            }
            Err(error) => {
                eprintln!("pa-daemon: bots: {bot_id}: catch-up before the pause failed: {error:#}");
            }
        }
        let mut client = GuestClient::connect(&manager, &record).await?;
        let quiet = || {
            !follows()
                .lock()
                .unwrap()
                .get(bot_id)
                .is_some_and(|follow| follow.again)
                && !manager.attached(bot_id)
        };
        // A bot whose child bot still runs is held: its own daemon follows
        // that child, delivers its answer and pauses it, and a paused
        // parent does neither while the child keeps billing.
        let verdict = if manager.runs_child(bot_id) {
            PauseVerdict::Held
        } else {
            pause_verdict(&mut client, &record.guest_session_id, quiet).await?
        };
        if let Some(follow) = follows().lock().unwrap().get_mut(bot_id) {
            follow.held = verdict == PauseVerdict::Held;
        }
        match verdict {
            PauseVerdict::Pause => {
                drop(client);
                self.pause_now(bot_id).await
            }
            PauseVerdict::FollowAgain | PauseVerdict::Keep | PauseVerdict::Held => Ok(true),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PauseVerdict {
    Pause,
    /// The guest runs a turn or holds queued input: follow it again.
    FollowAgain,
    /// A send arrived or a TUI attached during the grace period.
    Keep,
    /// The guest runs no turn work, but background kernel work outlives
    /// the settled turn: follow it again, and say
    /// the pause is held instead of showing a countdown that keeps
    /// resetting while the bot stays up and billing.
    Held,
}

/// The decision at the end of the grace period after a settled turn.
/// `quiet` answers whether no send arrived and no TUI is attached.
/// Background kernel work holds the pause here even though the turn's
/// answer was already delivered.
pub(crate) async fn pause_verdict<G: GuestCommands>(
    guest: &mut G,
    session: &str,
    quiet: impl Fn() -> bool,
) -> Result<PauseVerdict> {
    if !quiet() {
        return Ok(PauseVerdict::Keep);
    }
    let state = guest_state(guest, session).await?;
    Ok(if guest_turn_busy_flags(&state) {
        PauseVerdict::FollowAgain
    } else if guest_pause_busy_flags(&state) {
        PauseVerdict::Held
    } else if quiet() {
        PauseVerdict::Pause
    } else {
        PauseVerdict::Keep
    })
}

#[cfg(test)]
#[path = "replies_tests.rs"]
mod tests;
