//! `rlm.ask_user_choice`: the kernel asks the human one multiple-choice
//! question and waits for the answer. The worker-scoped
//! [`UserChoiceBroker`] holds each pending choice's waiter; removing the
//! entry from its map is the one settle point, so an answer, a timeout, a
//! cancel, and a shutdown settle a choice exactly once. The session log
//! records each request and its settlement as custom entries (audit and
//! restart reconciliation); the broker alone answers choices.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::oneshot;

use crate::kernel::shared::{host_handler, HostRequestHandlers};
use crate::session::manager::SessionManager;
use pa_types::session::FileEntry;

pub const ASK_USER_CHOICE_REQUEST_TYPE: &str = "rlm.ask_user_choice";
pub const CANCEL_USER_CHOICE_REQUEST_TYPE: &str = "rlm.ask_user_choice.cancel";
pub const USER_CHOICE_ENTRY_TYPE: &str = "user_choice";
pub const USER_CHOICE_SETTLED_ENTRY_TYPE: &str = "user_choice_settled";
const ROOT_ONLY_ERROR: &str =
    "ask_user_choice: only the root session can ask the user; send the question to your parent";
const MAX_TIMEOUT_S: f64 = 604_800.0;

/// Why a choice settled without an answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelReason {
    /// A client cancelled the question.
    User,
    /// The asking cell was interrupted.
    Interrupted,
    /// The session or its worker closed.
    SessionClosed,
    /// The worker restarted while the choice waited.
    Restart,
}

impl CancelReason {
    fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Interrupted => "interrupted",
            Self::SessionClosed => "session_closed",
            Self::Restart => "restart",
        }
    }
}

/// A client's reply to a pending choice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserChoiceAnswer {
    Index(usize),
    Cancel,
}

#[derive(Debug, Clone, PartialEq)]
enum Outcome {
    Chosen { index: usize, label: String },
    Timeout,
    Cancelled(CancelReason),
}

struct Settled {
    outcome: Outcome,
    /// Fires with the durable write outcome once `record_settlement` has
    /// appended the log entry and announced `user_choice_settled`.
    recorded: oneshot::Receiver<Result<(), String>>,
}

struct Pending {
    tx: oneshot::Sender<Settled>,
    /// The `user_choice_requested` payload clients render.
    requested: Value,
    options: Vec<String>,
    session: Arc<tokio::sync::Mutex<SessionManager>>,
}

enum ChoiceSlot {
    /// `ask()` reserved `choice_id` while acquiring `session.lock().await` and
    /// persisting the `user_choice` row before publishing
    /// `user_choice_requested`.
    Registering { cancelled: Option<CancelReason> },
    /// The request row is persisted and `user_choice_requested` is published
    /// (or being published under `emit`). Ready for client answers and normal
    /// settlement.
    Active(Pending),
}

enum CancelOutcome {
    /// No active or in-progress choice with this id (or already marked
    /// cancelled during registration).
    NotFound,
    /// Marked an in-progress registration as cancelled; `ask()` observes it
    /// and terminates without publishing `user_choice_requested` or parking.
    MarkedRegistering,
    /// Settled an active choice; await the receiver for the durable write.
    Settled(oneshot::Receiver<Result<(), String>>),
}

enum RegisterOutcome {
    Registered,
    Cancelled(CancelReason),
}

/// Announces `user_choice_requested`/`user_choice_settled` worker events.
pub type UserChoiceEmit = Arc<dyn Fn(Value) + Send + Sync>;

/// The worker's pending user choices: the waiters the kernel's
/// `rlm.ask_user_choice` requests park on, keyed by choice id.
#[derive(Default)]
pub struct UserChoiceBroker {
    pending: Mutex<HashMap<String, ChoiceSlot>>,
    emit: Arc<Mutex<Option<UserChoiceEmit>>>,
    /// The session's RLM depth: only the root session (0) may ask.
    depth: AtomicU32,
}

impl UserChoiceBroker {
    /// Installs the worker's event announcer.
    ///
    /// # Panics
    ///
    /// Panics when the announcer lock is poisoned.
    pub fn set_emit(&self, emit: UserChoiceEmit) {
        *self.emit.lock().expect("user choice emit lock") = Some(emit);
    }

    pub fn set_depth(&self, depth: u32) {
        self.depth.store(depth, Ordering::Relaxed);
    }

    /// The `user_choice_requested` payloads still pending, oldest first.
    ///
    /// # Panics
    ///
    /// Panics when the pending lock is poisoned.
    #[must_use]
    pub fn pending_requests(&self) -> Vec<Value> {
        let mut requests: Vec<Value> = self
            .pending
            .lock()
            .expect("user choice pending lock")
            .values()
            .filter_map(|slot| match slot {
                ChoiceSlot::Active(pending) => Some(pending.requested.clone()),
                ChoiceSlot::Registering { .. } => None,
            })
            .collect();
        requests.sort_by_key(|request| request["requestedAtMs"].as_u64());
        requests
    }

    /// Settle a pending choice with a client's answer and wait until the
    /// settlement is recorded. The first answer wins.
    ///
    /// # Errors
    ///
    /// Returns an error when the choice is not pending, the index is out
    /// of range, or the settle entry could not be written.
    pub async fn answer(
        &self,
        choice_id: &str,
        answer: UserChoiceAnswer,
        client_id: Option<String>,
        _session: &Arc<tokio::sync::Mutex<SessionManager>>,
    ) -> anyhow::Result<()> {
        let recorded = self.settle(choice_id, client_id, |options| match answer {
            UserChoiceAnswer::Index(index) => options
                .get(index)
                .map(|label| Outcome::Chosen {
                    index,
                    label: label.clone(),
                })
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "index {index} is out of range for {} options",
                        options.len()
                    )
                }),
            UserChoiceAnswer::Cancel => Ok(Outcome::Cancelled(CancelReason::User)),
        })?;
        match recorded.await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => Err(anyhow::anyhow!("{error}")),
            Err(_) => Err(anyhow::anyhow!(
                "recording the settlement of \"{choice_id}\" did not complete"
            )),
        }
    }

    /// Settle every pending choice `cancelled/session_closed`. The worker
    /// calls this before the kernel teardown waits for its host requests,
    /// so the waiting handlers finish inside that bounded wait.
    ///
    /// # Panics
    ///
    /// Panics when the pending lock is poisoned.
    pub fn cancel_all(&self) {
        self.cancel_all_with_reason(CancelReason::SessionClosed);
    }

    /// Settle every pending choice `cancelled/interrupted` on an in-flight
    /// turn abort while keeping the session open (never `session_closed`).
    ///
    /// # Panics
    ///
    /// Panics when the pending lock is poisoned.
    pub fn cancel_all_interrupted(&self) {
        self.cancel_all_with_reason(CancelReason::Interrupted);
    }

    fn cancel_all_with_reason(&self, reason: CancelReason) {
        let mut active = Vec::new();
        {
            let mut map = self.pending.lock().expect("user choice pending lock");
            let mut registering = HashMap::new();
            for (choice_id, slot) in map.drain() {
                match slot {
                    ChoiceSlot::Active(pending) => active.push((choice_id, pending)),
                    ChoiceSlot::Registering { cancelled } => {
                        registering.insert(
                            choice_id,
                            ChoiceSlot::Registering {
                                cancelled: Some(cancelled.unwrap_or(reason)),
                            },
                        );
                    }
                }
            }
            *map = registering;
        }
        for (choice_id, pending) in active {
            drop(self.finish_settlement(&choice_id, pending, Outcome::Cancelled(reason), None));
        }
    }

    /// Cancel an active choice or mark an in-progress registration so `ask()`
    /// terminates immediately without publishing `user_choice_requested` or
    /// parking. Never emits `user_choice_settled` for an unpublished choice.
    fn cancel_choice(&self, choice_id: &str, reason: CancelReason) -> CancelOutcome {
        let active = {
            let mut map = self.pending.lock().expect("user choice pending lock");
            match map.get_mut(choice_id) {
                Some(ChoiceSlot::Registering { cancelled }) => {
                    if cancelled.is_some() {
                        return CancelOutcome::NotFound;
                    }
                    *cancelled = Some(reason);
                    return CancelOutcome::MarkedRegistering;
                }
                Some(ChoiceSlot::Active(_)) => {
                    let Some(ChoiceSlot::Active(entry)) = map.remove(choice_id) else {
                        unreachable!("checked Active above");
                    };
                    entry
                }
                None => return CancelOutcome::NotFound,
            }
        };
        CancelOutcome::Settled(self.finish_settlement(
            choice_id,
            active,
            Outcome::Cancelled(reason),
            None,
        ))
    }

    /// If `choice_id` was cancelled while `ask()` was still registering, remove
    /// its slot and return the cancellation reason.
    fn take_cancelled_registration(&self, choice_id: &str) -> Option<CancelReason> {
        let mut map = self.pending.lock().expect("user choice pending lock");
        if let Some(ChoiceSlot::Registering {
            cancelled: Some(reason),
        }) = map.get(choice_id)
        {
            let reason = *reason;
            map.remove(choice_id);
            Some(reason)
        } else {
            None
        }
    }

    /// The one settle point for active choices: remove the entry, spawn its
    /// durable recording and event announcement independently of the asking
    /// task, and wake the waiter with the outcome and recording handle.
    fn settle(
        &self,
        choice_id: &str,
        client_id: Option<String>,
        decide: impl FnOnce(&[String]) -> anyhow::Result<Outcome>,
    ) -> anyhow::Result<oneshot::Receiver<Result<(), String>>> {
        let (entry, outcome) = {
            let mut map = self.pending.lock().expect("user choice pending lock");
            let pending = match map.get(choice_id) {
                Some(ChoiceSlot::Active(pending)) => pending,
                Some(ChoiceSlot::Registering { .. }) | None => return Err(not_pending(choice_id)),
            };
            let outcome = decide(&pending.options)?;
            let Some(ChoiceSlot::Active(entry)) = map.remove(choice_id) else {
                unreachable!("checked Active above");
            };
            (entry, outcome)
        };
        Ok(self.finish_settlement(choice_id, entry, outcome, client_id))
    }

    /// Spawn the detached recording task and deliver the settled outcome to
    /// the waiter. Because recording starts here rather than inside the
    /// abortable ask task, aborting the ask right after delivery cannot drop
    /// the log row or `user_choice_settled` event.
    fn finish_settlement(
        &self,
        choice_id: &str,
        entry: Pending,
        outcome: Outcome,
        client_id: Option<String>,
    ) -> oneshot::Receiver<Result<(), String>> {
        let (caller_tx, caller_rx) = oneshot::channel();
        let (waiter_tx, waiter_rx) = oneshot::channel();
        let _ = entry.tx.send(Settled {
            outcome: outcome.clone(),
            recorded: waiter_rx,
        });
        // The recording locks the session: run it on the active runtime so it
        // survives an aborted ask task. Outside a runtime (a dropped future in
        // a sync context), restart reconciliation settles the log entry.
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let emit = Arc::clone(&self.emit);
            let session = entry.session;
            let choice_id = choice_id.to_string();
            handle.spawn(async move {
                record_settlement(
                    Some(emit),
                    session,
                    &choice_id,
                    outcome,
                    client_id,
                    [caller_tx, waiter_tx],
                )
                .await;
            });
        }
        caller_rx
    }

    /// Transition an in-progress registration to `Active` and announce
    /// `user_choice_requested` under the same `emit` lock that serializes
    /// `user_choice_settled`. If the registration was cancelled before
    /// publication, remove it and return `RegisterOutcome::Cancelled` without
    /// emitting `user_choice_requested`.
    ///
    /// Lock order is strictly `emit` -> `pending` (with `pending` dropped
    /// before invoking the callback). Settlement always removes from `pending`
    /// before spawning the recording task that later acquires `emit`, so no
    /// deadlock is possible and `user_choice_settled` can never overtake
    /// `user_choice_requested`.
    fn register_and_announce(
        &self,
        choice_id: String,
        entry: Pending,
        event: Value,
    ) -> anyhow::Result<RegisterOutcome> {
        let emit = self.emit.lock().expect("user choice emit lock");
        {
            let mut map = self.pending.lock().expect("user choice pending lock");
            match map.get(&choice_id) {
                Some(ChoiceSlot::Registering {
                    cancelled: Some(reason),
                }) => {
                    let reason = *reason;
                    map.remove(&choice_id);
                    return Ok(RegisterOutcome::Cancelled(reason));
                }
                Some(ChoiceSlot::Registering { cancelled: None }) => {
                    map.insert(choice_id, ChoiceSlot::Active(entry));
                }
                Some(ChoiceSlot::Active(_)) => {
                    anyhow::bail!("user choice \"{choice_id}\" is already pending");
                }
                None => {
                    anyhow::bail!("user choice \"{choice_id}\" registration disappeared");
                }
            }
        }
        if let Some(emit) = emit.as_ref() {
            emit(event);
        }
        Ok(RegisterOutcome::Registered)
    }

    async fn ask(
        self: &Arc<Self>,
        data: &Value,
        session: &Arc<tokio::sync::Mutex<SessionManager>>,
    ) -> anyhow::Result<Value> {
        if self.depth.load(Ordering::Relaxed) > 0 {
            anyhow::bail!(ROOT_ONLY_ERROR);
        }
        let request = ChoiceRequest::parse(data)?;
        let requested_at_ms = now_ms();
        let deadline_ms = request
            .timeout_s
            .map(|seconds| requested_at_ms + (seconds * 1000.0) as u64);
        let record = json!({
            "choiceId": request.choice_id,
            "question": request.question,
            "options": request.options,
            "deadlineMs": deadline_ms,
            "requestedAtMs": requested_at_ms,
        });
        let mut requested = json!({ "type": "user_choice_requested" });
        requested
            .as_object_mut()
            .expect("an object literal")
            .extend(record.as_object().expect("an object literal").clone());
        // Declared before `rx` so it drops LAST (locals drop in reverse
        // order): when this future dies with its kernel (a replaced kernel
        // drops the host request without the cancel request) or returns early,
        // the guard removes an in-progress registration or settles any
        // still-pending active entry as interrupted.
        let mut guard = AskGuard {
            broker: Arc::clone(self),
            session: Arc::clone(session),
            choice_id: request.choice_id.clone(),
            armed: false,
            row_written: false,
        };
        // Reserve `choice_id` before awaiting `session.lock().await` so a
        // cancel or `cancel_all` arriving while we wait is never lost.
        {
            let mut map = self.pending.lock().expect("user choice pending lock");
            if map.contains_key(&request.choice_id) {
                anyhow::bail!("user choice \"{}\" is already pending", request.choice_id);
            }
            map.insert(
                request.choice_id.clone(),
                ChoiceSlot::Registering { cancelled: None },
            );
        }
        guard.armed = true;
        let (tx, mut rx) = oneshot::channel();
        {
            let mut manager = session.lock().await;
            if let Some(reason) = self.take_cancelled_registration(&request.choice_id) {
                guard.armed = false;
                return Ok(cancelled_reply(reason));
            }
            // A reused id would borrow the earlier ask's settlement in the
            // restart reconciliation, so the full session choice history is
            // the authority: an id is askable exactly once per session.
            let reused = manager
                .user_choice_entries()
                .iter()
                .filter_map(|entry| match entry {
                    FileEntry::Custom { payload, .. }
                        if payload.custom_type == USER_CHOICE_ENTRY_TYPE =>
                    {
                        payload.data.as_ref()
                    }
                    _ => None,
                })
                .any(|data| {
                    data.get("choiceId").and_then(Value::as_str) == Some(request.choice_id.as_str())
                });
            // The refusal must not write the request row: an unsettled
            // entry would make the restart reconciliation record a
            // spurious cancellation for an ask that never waited.
            if reused {
                anyhow::bail!(
                    "user choice \"{}\" was already asked in this session",
                    request.choice_id
                );
            }
            manager.append_custom_entry(USER_CHOICE_ENTRY_TYPE, Some(record))?;
            guard.row_written = true;
        }
        match self.register_and_announce(
            request.choice_id.clone(),
            Pending {
                tx,
                requested: requested.clone(),
                options: request.options,
                session: Arc::clone(session),
            },
            requested,
        )? {
            RegisterOutcome::Registered => {}
            RegisterOutcome::Cancelled(reason) => {
                guard.armed = false;
                let recorded = spawn_unannounced_settlement(
                    Arc::clone(session),
                    &request.choice_id,
                    Outcome::Cancelled(reason),
                );
                return match recorded.await {
                    Ok(Ok(())) => Ok(cancelled_reply(reason)),
                    Ok(Err(error)) => Err(anyhow::anyhow!("{error}")),
                    Err(_) => Err(anyhow::anyhow!(
                        "recording the settlement of \"{}\" did not complete",
                        request.choice_id
                    )),
                };
            }
        }
        let waited = match deadline_ms {
            Some(deadline) => {
                let remaining = Duration::from_millis(deadline.saturating_sub(now_ms()));
                tokio::time::timeout(remaining, &mut rx).await
            }
            None => Ok((&mut rx).await),
        };
        let settled = match waited {
            Ok(Ok(settled)) => settled,
            // Only `cancel_all`, `cancel_choice`, and `settle` remove an active
            // entry, and all three send.
            Ok(Err(_)) => anyhow::bail!("user choice \"{}\" lost its waiter", request.choice_id),
            // Either the timeout or an answer that won the race to the
            // settle point is now waiting in `rx`.
            Err(_elapsed) => {
                let _ = self.settle(&request.choice_id, None, |_| Ok(Outcome::Timeout));
                rx.await?
            }
        };
        let reply = match &settled.outcome {
            Outcome::Chosen { index, label } => {
                json!({ "outcome": "chosen", "index": index, "label": label })
            }
            Outcome::Timeout => json!({ "outcome": "timeout" }),
            Outcome::Cancelled(reason) => cancelled_reply(*reason),
        };
        match settled.recorded.await {
            Ok(Ok(())) => Ok(reply),
            Ok(Err(error)) => Err(anyhow::anyhow!("{error}")),
            Err(_) => Err(anyhow::anyhow!(
                "recording the settlement of \"{}\" did not complete",
                request.choice_id
            )),
        }
    }
}

fn cancelled_reply(reason: CancelReason) -> Value {
    json!({ "outcome": "cancelled", "reason": reason.as_str() })
}

/// Record a `user_choice_settled` log entry without announcing
/// `user_choice_settled` to clients (used when a choice was cancelled after
/// persisting `user_choice` but before `user_choice_requested` was emitted).
fn spawn_unannounced_settlement(
    session: Arc<tokio::sync::Mutex<SessionManager>>,
    choice_id: &str,
    outcome: Outcome,
) -> oneshot::Receiver<Result<(), String>> {
    let (caller_tx, caller_rx) = oneshot::channel();
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        let choice_id = choice_id.to_string();
        handle.spawn(async move {
            record_settlement(None, session, &choice_id, outcome, None, [caller_tx]).await;
        });
    }
    caller_rx
}

/// Append the settle entry, optionally announce `user_choice_settled`, and
/// deliver the write outcome to every waiting caller. When `emit` is `Some`,
/// the announcement runs even when the durable write fails so clients always
/// clear their panel.
async fn record_settlement(
    emit: Option<Arc<Mutex<Option<UserChoiceEmit>>>>,
    session: Arc<tokio::sync::Mutex<SessionManager>>,
    choice_id: &str,
    outcome: Outcome,
    client_id: Option<String>,
    notify: impl IntoIterator<Item = oneshot::Sender<Result<(), String>>>,
) {
    let mut settled = json!({
        "choiceId": choice_id,
        "outcome": match &outcome {
            Outcome::Chosen { .. } => "chosen",
            Outcome::Timeout => "timeout",
            Outcome::Cancelled(_) => "cancelled",
        },
    });
    if let Outcome::Chosen { index, .. } = &outcome {
        settled["index"] = json!(index);
    }
    if let Outcome::Cancelled(reason) = &outcome {
        settled["reason"] = json!(reason.as_str());
    }
    if let Some(client_id) = &client_id {
        settled["clientId"] = json!(client_id);
    }
    let mut entry = settled.clone();
    entry["settledAtMs"] = json!(now_ms());
    let write = session
        .lock()
        .await
        .append_custom_entry(USER_CHOICE_SETTLED_ENTRY_TYPE, Some(entry));
    if let Some(emit) = emit {
        settled["type"] = json!("user_choice_settled");
        announce_event(&emit, settled);
    }
    let result = write
        .map(|_| ())
        .map_err(|error| format!("recording the settlement failed: {error}"));
    let mut delivered = 0usize;
    for tx in notify {
        if tx.send(result.clone()).is_ok() {
            delivered += 1;
        }
    }
    if let Err(error) = &result {
        if delivered == 0 {
            eprintln!("pa-core: recording settlement for \"{choice_id}\" failed: {error}");
        }
    }
}

/// Publish one worker event while holding the `emit` lock so request and
/// settlement announcements are strictly serialized.
fn announce_event(emit: &Mutex<Option<UserChoiceEmit>>, event: Value) {
    let emit = emit.lock().expect("user choice emit lock");
    if let Some(emit) = emit.as_ref() {
        emit(event);
    }
}

/// Cleans up an in-progress registration or settles an active pending choice
/// when its asking future dies with its kernel or exits early: a replaced
/// kernel drops the `rlm.ask_user_choice` host request without the cancel
/// request, so without the guard the entry would stay pending and a later
/// answer would record an outcome no cell can receive.
struct AskGuard {
    broker: Arc<UserChoiceBroker>,
    session: Arc<tokio::sync::Mutex<SessionManager>>,
    choice_id: String,
    armed: bool,
    row_written: bool,
}

impl Drop for AskGuard {
    fn drop(&mut self) {
        enum Cleanup {
            None,
            Unpublished(CancelReason),
            Active(Pending),
        }
        if !self.armed {
            return;
        }
        let cleanup = {
            let mut map = self
                .broker
                .pending
                .lock()
                .expect("user choice pending lock");
            match map.remove(&self.choice_id) {
                Some(ChoiceSlot::Registering { cancelled }) => {
                    if self.row_written {
                        Cleanup::Unpublished(cancelled.unwrap_or(CancelReason::Interrupted))
                    } else {
                        Cleanup::None
                    }
                }
                Some(ChoiceSlot::Active(pending)) => Cleanup::Active(pending),
                None => Cleanup::None,
            }
        };
        match cleanup {
            Cleanup::None => {}
            Cleanup::Unpublished(reason) => {
                drop(spawn_unannounced_settlement(
                    Arc::clone(&self.session),
                    &self.choice_id,
                    Outcome::Cancelled(reason),
                ));
            }
            Cleanup::Active(pending) => {
                drop(self.broker.finish_settlement(
                    &self.choice_id,
                    pending,
                    Outcome::Cancelled(CancelReason::Interrupted),
                    None,
                ));
            }
        }
    }
}

fn not_pending(choice_id: &str) -> anyhow::Error {
    anyhow::anyhow!("user choice \"{choice_id}\" is not pending")
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_millis() as u64)
        .unwrap_or_default()
}

/// One validated `rlm.ask_user_choice` request: the same rules the Python
/// wrapper checks first, for raw `host_request` callers.
struct ChoiceRequest {
    choice_id: String,
    question: String,
    options: Vec<String>,
    timeout_s: Option<f64>,
}

impl ChoiceRequest {
    fn parse(data: &Value) -> anyhow::Result<Self> {
        let choice_id = data
            .get("choiceId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| anyhow::anyhow!("ask_user_choice: choiceId must be a non-empty str"))?
            .to_string();
        let question = match data.get("question") {
            Some(Value::String(question)) => question.trim().to_string(),
            other => anyhow::bail!(
                "ask_user_choice: question must be a str, got {}",
                json_type_name(other)
            ),
        };
        let length = question.chars().count();
        if !(1..=500).contains(&length) {
            anyhow::bail!("ask_user_choice: question must be 1-500 characters, got {length}");
        }
        let Some(Value::Array(raw_options)) = data.get("options") else {
            anyhow::bail!(
                "ask_user_choice: options must be a list of 2-9 strings, got {}",
                json_type_name(data.get("options"))
            );
        };
        if !(2..=9).contains(&raw_options.len()) {
            anyhow::bail!(
                "ask_user_choice: options must be a list of 2-9 strings, got {}",
                raw_options.len()
            );
        }
        let mut options: Vec<String> = Vec::with_capacity(raw_options.len());
        for (i, option) in raw_options.iter().enumerate() {
            let label = option.as_str().map(str::trim).unwrap_or_default();
            if label.is_empty() || label.chars().count() > 80 || label.contains(['\n', '\r']) {
                anyhow::bail!(
                    "ask_user_choice: option {i} must be a non-empty single line of at most 80 characters"
                );
            }
            if let Some(j) = options.iter().position(|earlier| earlier == label) {
                anyhow::bail!("ask_user_choice: option {i} duplicates option {j}");
            }
            options.push(label.to_string());
        }
        let timeout_s = match data.get("timeoutS") {
            None | Some(Value::Null) => None,
            Some(value) => Some(
                value
                    .as_f64()
                    .filter(|seconds| *seconds > 0.0 && *seconds <= MAX_TIMEOUT_S)
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "ask_user_choice: timeout_s must be a positive number of seconds up to 604800, got {value}"
                        )
                    })?,
            ),
        };
        Ok(Self {
            choice_id,
            question,
            options,
            timeout_s,
        })
    }
}

fn json_type_name(value: Option<&Value>) -> &'static str {
    match value {
        None | Some(Value::Null) => "NoneType",
        Some(Value::Bool(_)) => "bool",
        Some(Value::Number(number)) if number.is_f64() => "float",
        Some(Value::Number(_)) => "int",
        Some(Value::String(_)) => "str",
        Some(Value::Array(_)) => "list",
        Some(Value::Object(_)) => "dict",
    }
}

/// Register `rlm.ask_user_choice` and `rlm.ask_user_choice.cancel` over
/// the worker's broker and the session log.
pub fn register_user_choice_host_handlers(
    broker: &Arc<UserChoiceBroker>,
    session: &Arc<tokio::sync::Mutex<SessionManager>>,
    handlers: &mut HostRequestHandlers,
) {
    let ask_broker = Arc::clone(broker);
    let ask_session = Arc::clone(session);
    handlers.register(
        ASK_USER_CHOICE_REQUEST_TYPE,
        host_handler(move |payload| {
            let broker = Arc::clone(&ask_broker);
            let session = Arc::clone(&ask_session);
            async move { broker.ask(&payload.data, &session).await }
        }),
    );
    let cancel_broker = Arc::clone(broker);
    handlers.register(
        CANCEL_USER_CHOICE_REQUEST_TYPE,
        host_handler(move |payload| {
            let broker = Arc::clone(&cancel_broker);
            async move {
                let choice_id = payload
                    .data
                    .get("choiceId")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                // The interrupt raced an answer or a timeout: nothing is
                // left to withdraw.
                match broker.cancel_choice(&choice_id, CancelReason::Interrupted) {
                    CancelOutcome::NotFound => Ok(json!({ "cancelled": false })),
                    CancelOutcome::MarkedRegistering => Ok(json!({ "cancelled": true })),
                    CancelOutcome::Settled(recorded) => {
                        if let Ok(Err(error)) = recorded.await {
                            anyhow::bail!("{error}");
                        }
                        Ok(json!({ "cancelled": true }))
                    }
                }
            }
        }),
    );
}
/// Settle every `user_choice` entry that has no settle entry and no live
/// waiter as `cancelled/restart`: its asking kernel died with the previous
/// worker, so no one can receive an answer. Returns the settled count.
///
/// # Errors
///
/// Returns the session log's write error.
///
/// # Panics
///
/// Panics when the broker's pending lock is poisoned.
pub fn reconcile_unsettled_choices(
    session: &mut SessionManager,
    broker: &UserChoiceBroker,
) -> std::io::Result<usize> {
    // Asked-but-unsettled ids in log order. A settlement closes the FIRST
    // still-open ask with the same id, so a reused id cannot borrow an
    // earlier ask's settlement and leave its own request unsettled.
    let mut open: VecDeque<String> = VecDeque::new();
    for entry in session.user_choice_entries() {
        let FileEntry::Custom { payload, .. } = entry else {
            continue;
        };
        let Some(choice_id) = payload
            .data
            .as_ref()
            .and_then(|data| data.get("choiceId"))
            .and_then(Value::as_str)
        else {
            continue;
        };
        if payload.custom_type == USER_CHOICE_ENTRY_TYPE {
            open.push_back(choice_id.to_string());
        } else if payload.custom_type == USER_CHOICE_SETTLED_ENTRY_TYPE {
            if let Some(position) = open.iter().position(|id| id == choice_id) {
                open.remove(position);
            }
        }
    }
    let live = broker.pending.lock().expect("user choice pending lock");
    let orphaned: Vec<String> = open
        .into_iter()
        .filter(|id| !live.contains_key(id))
        .collect();
    drop(live);
    for choice_id in &orphaned {
        session.append_custom_entry(
            USER_CHOICE_SETTLED_ENTRY_TYPE,
            Some(json!({
                "choiceId": choice_id,
                "outcome": "cancelled",
                "reason": CancelReason::Restart.as_str(),
                "settledAtMs": now_ms(),
            })),
        )?;
    }
    Ok(orphaned.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session_engine::runtime_wiring::{wire_session_runtime, RlmWiring};

    fn settle_rows(session: &SessionManager) -> Vec<Value> {
        session
            .user_choice_entries()
            .iter()
            .filter_map(|entry| match entry {
                FileEntry::Custom { payload, .. }
                    if payload.custom_type == USER_CHOICE_SETTLED_ENTRY_TYPE =>
                {
                    let mut data = payload.data.clone()?;
                    data.as_object_mut()?.remove("settledAtMs");
                    Some(data)
                }
                _ => None,
            })
            .collect()
    }

    /// A worker restart killed the asking kernel: the next engine build
    /// settles the unsettled choice as `restart` and leaves nothing pending.
    #[tokio::test]
    async fn worker_restart_reconciles_unsettled_choice_as_restart() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let file = sessions.join("restart.jsonl");
        let row = |id: &str, parent: Value, custom_type: &str, data: Value| {
            json!({
                "type": "custom", "id": id, "parentId": parent,
                "timestamp": "2026-11-29T00:00:01.000Z",
                "customType": custom_type, "data": data,
            })
        };
        let rows = [
            json!({
                "type": "session", "version": 3, "id": "restart-session",
                "timestamp": "2026-11-29T00:00:00.000Z", "cwd": dir.path().display().to_string(),
            }),
            row(
                "c1",
                Value::Null,
                USER_CHOICE_ENTRY_TYPE,
                json!({ "choiceId": "uc_answered" }),
            ),
            row(
                "c2",
                json!("c1"),
                USER_CHOICE_ENTRY_TYPE,
                json!({ "choiceId": "uc_orphaned" }),
            ),
            row(
                "c3",
                json!("c2"),
                USER_CHOICE_SETTLED_ENTRY_TYPE,
                json!({ "choiceId": "uc_answered", "outcome": "chosen", "index": 0 }),
            ),
        ];
        let lines: Vec<String> = rows.iter().map(Value::to_string).collect();
        std::fs::write(&file, lines.join("\n") + "\n").unwrap();

        let broker = Arc::new(UserChoiceBroker::default());
        let wiring = wire_session_runtime(
            SessionManager::open(dir.path(), &sessions, &file),
            dir.path(),
            RlmWiring {
                user_choices: Some(Arc::clone(&broker)),
                ..RlmWiring::default()
            },
            None,
            None,
        );

        assert_eq!(
            settle_rows(&*wiring.session.lock().await),
            [
                json!({ "choiceId": "uc_answered", "outcome": "chosen", "index": 0 }),
                json!({ "choiceId": "uc_orphaned", "outcome": "cancelled", "reason": "restart" }),
            ]
        );
        assert!(broker.pending_requests().is_empty());
    }

    /// A settlement closes the FIRST open ask with the same id: a reused
    /// id cannot borrow an earlier settlement, so the second ask is the
    /// one the restart reconciliation settles.
    #[tokio::test]
    async fn reconciliation_matches_settlements_in_log_order() {
        let mut manager = SessionManager::in_memory(std::path::Path::new("/tmp"));
        for (choice_id, custom_type) in [
            ("uc_x", USER_CHOICE_ENTRY_TYPE),
            ("uc_x", USER_CHOICE_ENTRY_TYPE),
            ("uc_x", USER_CHOICE_SETTLED_ENTRY_TYPE),
        ] {
            manager
                .append_custom_entry(
                    custom_type,
                    Some(json!({ "choiceId": choice_id, "outcome": "chosen", "index": 0 })),
                )
                .unwrap();
        }
        let broker = UserChoiceBroker::default();
        let settled = reconcile_unsettled_choices(&mut manager, &broker).unwrap();
        assert_eq!(settled, 1);
        assert_eq!(
            settle_rows(&manager),
            [
                json!({ "choiceId": "uc_x", "outcome": "chosen", "index": 0 }),
                json!({ "choiceId": "uc_x", "outcome": "cancelled", "reason": "restart" }),
            ]
        );
    }

    /// A dropped ask is a kernel that died mid-question: the guard settles
    /// it `cancelled/interrupted` (with the settle entry recorded and the
    /// event announced), so a later answer finds nothing pending.
    #[tokio::test]
    async fn a_dropped_ask_settles_as_interrupted_for_its_dead_kernel() {
        let broker = Arc::new(UserChoiceBroker::default());
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&events);
        broker.set_emit(Arc::new(move |event| sink.lock().unwrap().push(event)));
        let session = Arc::new(tokio::sync::Mutex::new(SessionManager::in_memory(
            std::path::Path::new("/tmp"),
        )));
        let mut handlers = HostRequestHandlers::default();
        register_user_choice_host_handlers(&broker, &session, &mut handlers);

        let ask = handlers.get(ASK_USER_CHOICE_REQUEST_TYPE).unwrap();
        let payload = crate::kernel::shared::HostRequestPayload {
            data: json!({
                "choiceId": "uc_dead", "question": "Pick one", "options": ["A", "B"],
            }),
        };
        let mut future = ask(payload);
        // The future yields past registration, then dies with its kernel.
        let _ = tokio::time::timeout(Duration::from_millis(50), &mut future).await;
        drop(future);
        assert!(
            broker.pending_requests().is_empty(),
            "the guard settled the dead ask"
        );
        // The guard's spawned recording lands asynchronously.
        for _ in 0..100 {
            if !settle_rows(&*session.lock().await).is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(
            events.lock().unwrap().last().unwrap()["type"],
            "user_choice_settled"
        );
        let rows = settle_rows(&*session.lock().await);
        assert_eq!(
            rows,
            [json!({ "choiceId": "uc_dead", "outcome": "cancelled", "reason": "interrupted" })]
        );
        // A late answer cannot record an outcome for the dead cell.
        let late = broker
            .answer("uc_dead", UserChoiceAnswer::Index(0), None, &session)
            .await
            .unwrap_err();
        assert_eq!(late.to_string(), "user choice \"uc_dead\" is not pending");
    }

    /// Insert a pending choice whose waiter is already gone, as when the
    /// asking kernel died between registration and the answer.
    fn insert_dead_waiter(
        broker: &UserChoiceBroker,
        session: &Arc<tokio::sync::Mutex<SessionManager>>,
        choice_id: &str,
        options: &[&str],
    ) {
        let (tx, rx) = oneshot::channel();
        drop(rx);
        broker
            .pending
            .lock()
            .expect("user choice pending lock")
            .insert(
                choice_id.to_string(),
                ChoiceSlot::Active(Pending {
                    tx,
                    requested: json!({
                        "type": "user_choice_requested", "choiceId": choice_id,
                        "question": "Pick one", "options": options, "requestedAtMs": 0,
                    }),
                    options: options.iter().copied().map(str::to_string).collect(),
                    session: Arc::clone(session),
                }),
            );
    }
    /// A keypress that lands after its asking cell died still settles and
    /// records: the answering caller owns the recording, so the settle
    /// event pops the client's panel instead of leaving its answer
    /// latched.
    #[tokio::test]
    async fn an_answer_for_a_dead_waiter_records_the_settlement() {
        let broker = Arc::new(UserChoiceBroker::default());
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&events);
        broker.set_emit(Arc::new(move |event| sink.lock().unwrap().push(event)));
        let session = Arc::new(tokio::sync::Mutex::new(SessionManager::in_memory(
            std::path::Path::new("/tmp"),
        )));
        insert_dead_waiter(&broker, &session, "uc_dead", &["A", "B"]);

        broker
            .answer(
                "uc_dead",
                UserChoiceAnswer::Index(1),
                Some("tui-1".to_string()),
                &session,
            )
            .await
            .unwrap();

        assert_eq!(
            settle_rows(&*session.lock().await),
            [json!({
                "choiceId": "uc_dead", "outcome": "chosen", "index": 1, "clientId": "tui-1",
            })]
        );
        assert_eq!(
            events.lock().unwrap().last().unwrap()["type"],
            "user_choice_settled"
        );
        assert!(broker.pending_requests().is_empty());
    }

    /// A cancelled asking future cannot lose a settlement the settle point
    /// already removed from `pending`: the recording runs in a task that
    /// survives the asker, and the answering caller's acknowledgment still
    /// carries the write outcome.
    #[tokio::test]
    async fn an_ask_dropped_mid_recording_still_records_the_settlement() {
        let broker = Arc::new(UserChoiceBroker::default());
        let session = Arc::new(tokio::sync::Mutex::new(SessionManager::in_memory(
            std::path::Path::new("/tmp"),
        )));
        let mut handlers = HostRequestHandlers::default();
        register_user_choice_host_handlers(&broker, &session, &mut handlers);
        let ask = handlers.get(ASK_USER_CHOICE_REQUEST_TYPE).unwrap().clone();
        let payload = crate::kernel::shared::HostRequestPayload {
            data: json!({
                "choiceId": "uc_mid", "question": "Pick one", "options": ["A", "B"],
            }),
        };
        let asker = tokio::spawn(async move { ask(payload).await });

        // Park the asker on its waiter.
        for _ in 0..600 {
            if !broker.pending_requests().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // Hold the session lock so the asker parks inside `record`.
        let held = session.lock().await;
        let answering = {
            let broker = Arc::clone(&broker);
            let session = Arc::clone(&session);
            tokio::spawn(async move {
                broker
                    .answer("uc_mid", UserChoiceAnswer::Index(0), None, &session)
                    .await
            })
        };
        // The settle point removed the entry; let the asker take the
        // settlement and park on the lock, then die with its kernel.
        for _ in 0..600 {
            if broker.pending_requests().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        asker.abort();
        drop(held);

        answering.await.unwrap().unwrap();
        assert_eq!(
            settle_rows(&*session.lock().await),
            [json!({ "choiceId": "uc_mid", "outcome": "chosen", "index": 0 })]
        );
        assert!(broker.pending_requests().is_empty());
    }

    /// A choiceId the session already asked is refused, so a settlement
    /// can never be borrowed across asks.
    #[tokio::test]
    async fn a_reused_choice_id_is_refused() {
        let broker = Arc::new(UserChoiceBroker::default());
        let session = Arc::new(tokio::sync::Mutex::new(SessionManager::in_memory(
            std::path::Path::new("/tmp"),
        )));
        let mut handlers = HostRequestHandlers::default();
        register_user_choice_host_handlers(&broker, &session, &mut handlers);
        let ask = handlers.get(ASK_USER_CHOICE_REQUEST_TYPE).unwrap();
        let request = |choice_id: &str| crate::kernel::shared::HostRequestPayload {
            data: json!({
                "choiceId": choice_id, "question": "Pick one", "options": ["A", "B"],
            }),
        };

        // Ask, answer, settle - then the same id again.
        let first = ask(request("uc_again"));
        let answering = {
            let broker = Arc::clone(&broker);
            let session = Arc::clone(&session);
            tokio::spawn(async move {
                for _ in 0..600 {
                    if let Some(pending) = broker.pending_requests().first() {
                        let id = pending["choiceId"].as_str().unwrap().to_string();
                        broker
                            .answer(&id, UserChoiceAnswer::Index(0), None, &session)
                            .await
                            .unwrap();
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
        };
        first.await.unwrap();
        answering.await.unwrap();
        let refused = ask(request("uc_again")).await.unwrap_err();
        assert_eq!(
            refused.to_string(),
            "user choice \"uc_again\" was already asked in this session"
        );
        assert!(broker.pending_requests().is_empty());
        // The refusal wrote no request row: an unsettled entry would make
        // the restart reconciliation record a spurious cancellation.
        let request_rows = session
            .lock()
            .await
            .retained_entries()
            .iter()
            .filter(|entry| {
                matches!(entry, FileEntry::Custom { payload, .. }
                    if payload.custom_type == USER_CHOICE_ENTRY_TYPE)
            })
            .count();
        assert_eq!(request_rows, 1, "one ask, one request row");
    }

    /// Aborting the asking task right after `settle` delivers to its live
    /// waiter — before the task is polled again to receive — must not drop
    /// the settlement: recording and `user_choice_settled` announcement start
    /// at the settle point, never inside the abortable ask task.
    #[tokio::test]
    async fn an_aborted_ask_right_after_settle_delivers_still_records_and_announces() {
        use std::future::Future;
        use std::task::{Context, Poll, Waker};

        let broker = Arc::new(UserChoiceBroker::default());
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&events);
        broker.set_emit(Arc::new(move |event| sink.lock().unwrap().push(event)));
        let session = Arc::new(tokio::sync::Mutex::new(SessionManager::in_memory(
            std::path::Path::new("/tmp"),
        )));
        let mut handlers = HostRequestHandlers::default();
        register_user_choice_host_handlers(&broker, &session, &mut handlers);
        let ask = handlers.get(ASK_USER_CHOICE_REQUEST_TYPE).unwrap().clone();
        let payload = crate::kernel::shared::HostRequestPayload {
            data: json!({
                "choiceId": "uc_abort_after_send", "question": "Pick one", "options": ["A", "B"],
            }),
        };
        let asker = tokio::spawn(async move { ask(payload).await });
        for _ in 0..600 {
            if !broker.pending_requests().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(broker.pending_requests().len(), 1);

        // Poll `answer` once so `settle` synchronously removes the pending
        // entry and delivers to the live waiter without yielding to `asker`.
        let mut answer_fut = std::pin::pin!(broker.answer(
            "uc_abort_after_send",
            UserChoiceAnswer::Index(1),
            Some("tui-1".to_string()),
            &session,
        ));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(
            matches!(answer_fut.as_mut().poll(&mut cx), Poll::Pending),
            "answer settled synchronously and waits for recording"
        );
        assert!(broker.pending_requests().is_empty());

        // Teardown aborts the ask task BEFORE it is polled to receive the
        // delivered settlement.
        asker.abort();
        let _ = asker.await;

        answer_fut.await.unwrap();
        assert_eq!(
            settle_rows(&*session.lock().await),
            [json!({
                "choiceId": "uc_abort_after_send",
                "outcome": "chosen",
                "index": 1,
                "clientId": "tui-1",
            })]
        );
        let settled_events: Vec<Value> = events
            .lock()
            .unwrap()
            .iter()
            .filter(|event| event["type"] == "user_choice_settled")
            .cloned()
            .collect();
        assert_eq!(
            settled_events,
            [json!({
                "type": "user_choice_settled",
                "choiceId": "uc_abort_after_send",
                "outcome": "chosen",
                "index": 1,
                "clientId": "tui-1",
            })]
        );
    }

    /// Teardown calls `cancel_all` and then aborts in-flight host tasks: even
    /// if the ask task is aborted before polling its channel, `session_closed`
    /// is still recorded and announced.
    #[tokio::test]
    async fn cancel_all_followed_by_immediate_ask_abort_still_records_and_announces() {
        let broker = Arc::new(UserChoiceBroker::default());
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&events);
        broker.set_emit(Arc::new(move |event| sink.lock().unwrap().push(event)));
        let session = Arc::new(tokio::sync::Mutex::new(SessionManager::in_memory(
            std::path::Path::new("/tmp"),
        )));
        let mut handlers = HostRequestHandlers::default();
        register_user_choice_host_handlers(&broker, &session, &mut handlers);
        let ask = handlers.get(ASK_USER_CHOICE_REQUEST_TYPE).unwrap().clone();
        let payload = crate::kernel::shared::HostRequestPayload {
            data: json!({
                "choiceId": "uc_close_abort", "question": "Pick one", "options": ["A", "B"],
            }),
        };
        let asker = tokio::spawn(async move { ask(payload).await });
        for _ in 0..600 {
            if !broker.pending_requests().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        broker.cancel_all();
        asker.abort();
        let _ = asker.await;
        for _ in 0..200 {
            if !settle_rows(&*session.lock().await).is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(
            settle_rows(&*session.lock().await),
            [json!({
                "choiceId": "uc_close_abort",
                "outcome": "cancelled",
                "reason": "session_closed",
            })]
        );
        let settled_events: Vec<Value> = events
            .lock()
            .unwrap()
            .iter()
            .filter(|event| event["type"] == "user_choice_settled")
            .cloned()
            .collect();
        assert_eq!(settled_events.len(), 1);
        assert_eq!(settled_events[0]["reason"], "session_closed");
    }

    /// On windowed resume after compaction, choices asked before the
    /// compaction boundary are still seen by both restart reconciliation and
    /// the once-per-session `choiceId` check without hydrating full history.
    #[tokio::test]
    async fn windowed_resume_reconciles_and_blocks_reuse_before_compaction() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let file = sessions.join("windowed.jsonl");
        let custom = |id: &str, parent: Value, custom_type: &str, data: Value| {
            json!({
                "type": "custom", "id": id, "parentId": parent,
                "timestamp": "2026-11-29T00:00:01.000Z",
                "customType": custom_type, "data": data,
            })
        };
        let msg = |id: &str, parent: &str, role: &str, text: &str| {
            json!({
                "type": "message", "id": id, "parentId": parent,
                "timestamp": "2026-11-29T00:00:02.000Z",
                "message": { "role": role, "content": text, "timestamp": 1 },
            })
        };
        let rows = [
            json!({
                "type": "session", "version": 3, "id": "windowed-session",
                "timestamp": "2026-11-29T00:00:00.000Z", "cwd": dir.path().display().to_string(),
            }),
            // Pre-compaction choices: one answered before compaction, one
            // left unsettled, and one settled after the compaction boundary.
            custom(
                "c1",
                Value::Null,
                USER_CHOICE_ENTRY_TYPE,
                json!({ "choiceId": "uc_pre_answered" }),
            ),
            custom(
                "c2",
                json!("c1"),
                USER_CHOICE_SETTLED_ENTRY_TYPE,
                json!({ "choiceId": "uc_pre_answered", "outcome": "chosen", "index": 0 }),
            ),
            custom(
                "c3",
                json!("c2"),
                USER_CHOICE_ENTRY_TYPE,
                json!({ "choiceId": "uc_pre_orphaned" }),
            ),
            custom(
                "c4",
                json!("c3"),
                USER_CHOICE_ENTRY_TYPE,
                json!({ "choiceId": "uc_split_boundary" }),
            ),
            msg("m1", "c4", "user", "kept message"),
            json!({
                "type": "compaction", "id": "comp1", "parentId": "m1",
                "timestamp": "2026-11-29T00:00:03.000Z",
                "summary": "earlier turns compacted",
                "firstKeptEntryId": "m1",
                "tokensBefore": 1000,
            }),
            custom(
                "c5",
                json!("comp1"),
                USER_CHOICE_SETTLED_ENTRY_TYPE,
                json!({ "choiceId": "uc_split_boundary", "outcome": "chosen", "index": 1 }),
            ),
        ];
        let body = rows.iter().map(Value::to_string).collect::<Vec<_>>().join(
            "
",
        ) + "
";
        std::fs::write(&file, body).unwrap();

        let manager = SessionManager::open_windowed(dir.path(), &sessions, &file)
            .await
            .unwrap();
        assert!(!manager.is_full_history(), "opened in windowed mode");
        assert!(
            !manager.retained_entries().iter().any(|entry| {
                matches!(entry, FileEntry::Custom { payload, .. }
                    if payload.custom_type == USER_CHOICE_ENTRY_TYPE)
            }),
            "pre-compaction choice requests are outside retained_entries"
        );

        let broker = Arc::new(UserChoiceBroker::default());
        let wiring = wire_session_runtime(
            manager,
            dir.path(),
            RlmWiring {
                user_choices: Some(Arc::clone(&broker)),
                ..RlmWiring::default()
            },
            None,
            None,
        );

        {
            let guard = wiring.session.lock().await;
            assert!(!guard.is_full_history(), "still windowed after reconcile");
            assert_eq!(
                settle_rows(&guard),
                [
                    json!({ "choiceId": "uc_pre_answered", "outcome": "chosen", "index": 0 }),
                    json!({ "choiceId": "uc_split_boundary", "outcome": "chosen", "index": 1 }),
                    json!({ "choiceId": "uc_pre_orphaned", "outcome": "cancelled", "reason": "restart" }),
                ]
            );
        }

        // Every pre-compaction choiceId is refused as already asked.
        let ask = wiring.handlers.get(ASK_USER_CHOICE_REQUEST_TYPE).unwrap();
        for reused_id in ["uc_pre_answered", "uc_pre_orphaned", "uc_split_boundary"] {
            let err = ask(crate::kernel::shared::HostRequestPayload {
                data: json!({
                    "choiceId": reused_id, "question": "Again?", "options": ["A", "B"],
                }),
            })
            .await
            .unwrap_err();
            assert_eq!(
                err.to_string(),
                format!("user choice \"{reused_id}\" was already asked in this session")
            );
        }

        // A second windowed open (serving from the window sidecar cache)
        // retains the exact same choice history and settles nothing more.
        let reopened = SessionManager::open_windowed(dir.path(), &sessions, &file)
            .await
            .unwrap();
        assert!(!reopened.is_full_history());
        let mut reopened = reopened;
        assert_eq!(
            reconcile_unsettled_choices(&mut reopened, &UserChoiceBroker::default()).unwrap(),
            0
        );
    }

    /// Settling a choice via `cancel_all` while `user_choice_requested`
    /// publication is still in flight must never deliver
    /// `user_choice_settled` ahead of `user_choice_requested`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cancel_all_during_request_publication_never_emits_settled_before_requested() {
        let broker = Arc::new(UserChoiceBroker::default());
        let session = Arc::new(tokio::sync::Mutex::new(SessionManager::in_memory(
            std::path::Path::new("/tmp"),
        )));
        let events = Arc::new(Mutex::new(Vec::<Value>::new()));
        let (trigger_tx, trigger_rx) = oneshot::channel::<()>();
        let trigger_tx = Arc::new(Mutex::new(Some(trigger_tx)));
        let (settled_written_tx, settled_written_rx) = std::sync::mpsc::channel::<()>();
        let settled_written_rx = Arc::new(Mutex::new(settled_written_rx));

        let sink = Arc::clone(&events);
        let trigger_slot = Arc::clone(&trigger_tx);
        let written_rx = Arc::clone(&settled_written_rx);
        broker.set_emit(Arc::new(move |event| {
            if event["type"] == "user_choice_requested" {
                if let Some(tx) = trigger_slot.lock().unwrap().take() {
                    let _ = tx.send(());
                    tokio::task::block_in_place(|| {
                        written_rx
                            .lock()
                            .unwrap()
                            .recv_timeout(Duration::from_secs(5))
                            .expect("settlement row written while request publication waited");
                        std::thread::sleep(Duration::from_millis(20));
                    });
                }
            }
            sink.lock().unwrap().push(event);
        }));

        let mut handlers = HostRequestHandlers::default();
        register_user_choice_host_handlers(&broker, &session, &mut handlers);
        let ask = handlers.get(ASK_USER_CHOICE_REQUEST_TYPE).unwrap().clone();

        let settler = {
            let broker = Arc::clone(&broker);
            let session = Arc::clone(&session);
            tokio::spawn(async move {
                trigger_rx.await.unwrap();
                broker.cancel_all();
                for _ in 0..1000 {
                    if !settle_rows(&*session.lock().await).is_empty() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
                let _ = settled_written_tx.send(());
            })
        };

        let reply = ask(crate::kernel::shared::HostRequestPayload {
            data: json!({
                "choiceId": "uc_cancel_race", "question": "Pick one", "options": ["A", "B"],
            }),
        })
        .await
        .unwrap();
        assert_eq!(
            reply,
            json!({ "outcome": "cancelled", "reason": "session_closed" })
        );
        settler.await.unwrap();

        for _ in 0..200 {
            if events.lock().unwrap().len() >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let event_types: Vec<String> = events
            .lock()
            .unwrap()
            .iter()
            .map(|event| event["type"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(
            event_types,
            ["user_choice_requested", "user_choice_settled"]
        );
        assert!(broker.pending_requests().is_empty());
    }

    /// A choice cannot be answered before its request row is persisted and
    /// ready to publish, and an answer racing with `user_choice_requested`
    /// publication still delivers `user_choice_requested` before
    /// `user_choice_settled`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn answer_racing_with_ask_never_emits_settled_before_requested() {
        let broker = Arc::new(UserChoiceBroker::default());
        let session = Arc::new(tokio::sync::Mutex::new(SessionManager::in_memory(
            std::path::Path::new("/tmp"),
        )));
        let events = Arc::new(Mutex::new(Vec::<Value>::new()));
        let (trigger_tx, trigger_rx) = oneshot::channel::<()>();
        let trigger_tx = Arc::new(Mutex::new(Some(trigger_tx)));
        let (settled_written_tx, settled_written_rx) = std::sync::mpsc::channel::<()>();
        let settled_written_rx = Arc::new(Mutex::new(settled_written_rx));

        let sink = Arc::clone(&events);
        let trigger_slot = Arc::clone(&trigger_tx);
        let written_rx = Arc::clone(&settled_written_rx);
        broker.set_emit(Arc::new(move |event| {
            if event["type"] == "user_choice_requested" {
                if let Some(tx) = trigger_slot.lock().unwrap().take() {
                    let _ = tx.send(());
                    tokio::task::block_in_place(|| {
                        written_rx
                            .lock()
                            .unwrap()
                            .recv_timeout(Duration::from_secs(5))
                            .expect("settlement row written while request publication waited");
                        std::thread::sleep(Duration::from_millis(20));
                    });
                }
            }
            sink.lock().unwrap().push(event);
        }));

        let mut handlers = HostRequestHandlers::default();
        register_user_choice_host_handlers(&broker, &session, &mut handlers);
        let ask = handlers.get(ASK_USER_CHOICE_REQUEST_TYPE).unwrap().clone();

        // Hold the session lock while `ask` starts: before the request row is
        // written, the choice must not be exposed in `pending` for settlement.
        let held = session.lock().await;
        let asker = tokio::spawn(async move {
            ask(crate::kernel::shared::HostRequestPayload {
                data: json!({
                    "choiceId": "uc_answer_race", "question": "Pick one", "options": ["A", "B"],
                }),
            })
            .await
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            broker.pending_requests().is_empty(),
            "choice must not enter pending before the session write completes"
        );
        let early = broker
            .answer("uc_answer_race", UserChoiceAnswer::Index(0), None, &session)
            .await
            .unwrap_err();
        assert_eq!(
            early.to_string(),
            "user choice \"uc_answer_race\" is not pending"
        );

        let answerer = {
            let broker = Arc::clone(&broker);
            let session = Arc::clone(&session);
            tokio::spawn(async move {
                trigger_rx.await.unwrap();
                let answer_task = {
                    let broker = Arc::clone(&broker);
                    let session = Arc::clone(&session);
                    tokio::spawn(async move {
                        broker
                            .answer(
                                "uc_answer_race",
                                UserChoiceAnswer::Index(1),
                                Some("tui-1".to_string()),
                                &session,
                            )
                            .await
                    })
                };
                for _ in 0..1000 {
                    if !settle_rows(&*session.lock().await).is_empty() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
                let _ = settled_written_tx.send(());
                answer_task.await.unwrap()
            })
        };

        drop(held);
        let reply = asker.await.unwrap().unwrap();
        assert_eq!(
            reply,
            json!({ "outcome": "chosen", "index": 1, "label": "B" })
        );
        answerer.await.unwrap().unwrap();

        let event_types: Vec<String> = events
            .lock()
            .unwrap()
            .iter()
            .map(|event| event["type"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(
            event_types,
            ["user_choice_requested", "user_choice_settled"]
        );
        let entry_types: Vec<String> = session
            .lock()
            .await
            .user_choice_entries()
            .iter()
            .filter_map(|entry| match entry {
                FileEntry::Custom { payload, .. } => Some(payload.custom_type.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            entry_types,
            [USER_CHOICE_ENTRY_TYPE, USER_CHOICE_SETTLED_ENTRY_TYPE]
        );
        assert!(broker.pending_requests().is_empty());
    }

    /// Calling `rlm.ask_user_choice.cancel` while `ask()` is blocked on
    /// `session.lock().await` returns `cancelled: true`, terminates `ask()`
    /// immediately without parking indefinitely, leaves no orphan session row,
    /// and never emits `user_choice_settled` ahead of `user_choice_requested`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cancel_during_session_lock_cancels_in_progress_ask_without_parking() {
        let broker = Arc::new(UserChoiceBroker::default());
        let events = Arc::new(Mutex::new(Vec::<Value>::new()));
        let sink = Arc::clone(&events);
        broker.set_emit(Arc::new(move |event| sink.lock().unwrap().push(event)));
        let session = Arc::new(tokio::sync::Mutex::new(SessionManager::in_memory(
            std::path::Path::new("/tmp"),
        )));
        let mut handlers = HostRequestHandlers::default();
        register_user_choice_host_handlers(&broker, &session, &mut handlers);
        let ask = handlers.get(ASK_USER_CHOICE_REQUEST_TYPE).unwrap().clone();
        let cancel = handlers
            .get(CANCEL_USER_CHOICE_REQUEST_TYPE)
            .unwrap()
            .clone();

        let held = session.lock().await;
        let asker = tokio::spawn(async move {
            ask(crate::kernel::shared::HostRequestPayload {
                data: json!({
                    "choiceId": "uc_cancel_during_lock",
                    "question": "Pick one",
                    "options": ["A", "B"],
                }),
            })
            .await
        });

        // Wait deterministically until `ask()` has reserved its registration
        // slot and is waiting on `session.lock().await`.
        let mut registered = false;
        for _ in 0..1000 {
            if broker
                .pending
                .lock()
                .unwrap()
                .contains_key("uc_cancel_during_lock")
            {
                registered = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        assert!(
            registered,
            "ask should reserve its slot before locking session"
        );
        assert!(
            broker.pending_requests().is_empty(),
            "in-progress registration must not be exposed as pending"
        );

        let cancel_reply = tokio::time::timeout(
            Duration::from_secs(2),
            cancel(crate::kernel::shared::HostRequestPayload {
                data: json!({ "choiceId": "uc_cancel_during_lock" }),
            }),
        )
        .await
        .expect("cancel must not block on session.lock()")
        .unwrap();
        assert_eq!(cancel_reply, json!({ "cancelled": true }));

        let second_cancel = cancel(crate::kernel::shared::HostRequestPayload {
            data: json!({ "choiceId": "uc_cancel_during_lock" }),
        })
        .await
        .unwrap();
        assert_eq!(second_cancel, json!({ "cancelled": false }));
        assert!(
            events.lock().unwrap().is_empty(),
            "cancel during registration must not emit user_choice_settled"
        );

        drop(held);
        let reply = tokio::time::timeout(Duration::from_secs(2), asker)
            .await
            .expect("cancelled ask must terminate immediately without parking")
            .unwrap()
            .unwrap();
        assert_eq!(
            reply,
            json!({ "outcome": "cancelled", "reason": "interrupted" })
        );
        assert!(
            events.lock().unwrap().is_empty(),
            "neither requested nor settled should be emitted"
        );
        assert!(session.lock().await.user_choice_entries().is_empty());
        assert!(broker.pending.lock().unwrap().is_empty());
        assert!(broker.pending_requests().is_empty());
    }

    /// Calling `cancel_all()` while `ask()` is blocked on `session.lock().await`
    /// cancels the in-progress registration so `ask()` returns immediately as
    /// `session_closed` without parking or emitting `user_choice_settled`
    /// without `user_choice_requested`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cancel_all_during_session_lock_cancels_in_progress_ask_without_parking() {
        let broker = Arc::new(UserChoiceBroker::default());
        let events = Arc::new(Mutex::new(Vec::<Value>::new()));
        let sink = Arc::clone(&events);
        broker.set_emit(Arc::new(move |event| sink.lock().unwrap().push(event)));
        let session = Arc::new(tokio::sync::Mutex::new(SessionManager::in_memory(
            std::path::Path::new("/tmp"),
        )));
        let mut handlers = HostRequestHandlers::default();
        register_user_choice_host_handlers(&broker, &session, &mut handlers);
        let ask = handlers.get(ASK_USER_CHOICE_REQUEST_TYPE).unwrap().clone();

        let held = session.lock().await;
        let asker = tokio::spawn(async move {
            ask(crate::kernel::shared::HostRequestPayload {
                data: json!({
                    "choiceId": "uc_cancel_all_lock",
                    "question": "Pick one",
                    "options": ["A", "B"],
                }),
            })
            .await
        });

        let mut registered = false;
        for _ in 0..1000 {
            if broker
                .pending
                .lock()
                .unwrap()
                .contains_key("uc_cancel_all_lock")
            {
                registered = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        assert!(
            registered,
            "ask should reserve its slot before locking session"
        );

        broker.cancel_all();
        assert!(
            events.lock().unwrap().is_empty(),
            "cancel_all during registration must not emit user_choice_settled"
        );

        drop(held);
        let reply = tokio::time::timeout(Duration::from_secs(2), asker)
            .await
            .expect("cancelled ask must terminate immediately without parking")
            .unwrap()
            .unwrap();
        assert_eq!(
            reply,
            json!({ "outcome": "cancelled", "reason": "session_closed" })
        );
        assert!(events.lock().unwrap().is_empty());
        assert!(session.lock().await.user_choice_entries().is_empty());
        assert!(broker.pending.lock().unwrap().is_empty());
    }

    /// If `cancel` lands after `ask()` persists the `user_choice` row but
    /// before `register_and_announce` publishes `user_choice_requested`,
    /// `ask()` records a matching `user_choice_settled` row for disk balance,
    /// returns cancelled without parking, and emits neither event.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cancel_after_session_write_before_announce_records_balanced_settlement() {
        let broker = Arc::new(UserChoiceBroker::default());
        let events = Arc::new(Mutex::new(Vec::<Value>::new()));
        let sink = Arc::clone(&events);
        broker.set_emit(Arc::new(move |event| sink.lock().unwrap().push(event)));
        let session = Arc::new(tokio::sync::Mutex::new(SessionManager::in_memory(
            std::path::Path::new("/tmp"),
        )));
        let mut handlers = HostRequestHandlers::default();
        register_user_choice_host_handlers(&broker, &session, &mut handlers);
        let ask = handlers.get(ASK_USER_CHOICE_REQUEST_TYPE).unwrap().clone();
        let cancel = handlers
            .get(CANCEL_USER_CHOICE_REQUEST_TYPE)
            .unwrap()
            .clone();

        // Hold `broker.emit` on a helper thread so `ask()` persists the
        // `user_choice` row and then pauses at the entry to
        // `register_and_announce`.
        let (locked_tx, locked_rx) = oneshot::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let emit_holder = {
            let emit = Arc::clone(&broker.emit);
            std::thread::spawn(move || {
                let _guard = emit.lock().unwrap();
                let _ = locked_tx.send(());
                release_rx
                    .recv_timeout(Duration::from_secs(5))
                    .expect("release emit lock");
            })
        };
        locked_rx.await.unwrap();

        let asker = tokio::spawn(async move {
            ask(crate::kernel::shared::HostRequestPayload {
                data: json!({
                    "choiceId": "uc_cancel_before_announce",
                    "question": "Pick one",
                    "options": ["A", "B"],
                }),
            })
            .await
        });

        let mut row_written = false;
        for _ in 0..1000 {
            if !session.lock().await.user_choice_entries().is_empty() {
                row_written = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        assert!(row_written, "ask should persist the user_choice row");

        let cancel_reply = cancel(crate::kernel::shared::HostRequestPayload {
            data: json!({ "choiceId": "uc_cancel_before_announce" }),
        })
        .await
        .unwrap();
        assert_eq!(cancel_reply, json!({ "cancelled": true }));

        let _ = release_tx.send(());
        emit_holder.join().unwrap();

        let reply = tokio::time::timeout(Duration::from_secs(2), asker)
            .await
            .expect("cancelled ask must terminate immediately without parking")
            .unwrap()
            .unwrap();
        assert_eq!(
            reply,
            json!({ "outcome": "cancelled", "reason": "interrupted" })
        );
        assert!(
            events.lock().unwrap().is_empty(),
            "must not emit user_choice_requested or user_choice_settled"
        );
        {
            let mut guard = session.lock().await;
            assert_eq!(
                settle_rows(&guard),
                [json!({
                    "choiceId": "uc_cancel_before_announce",
                    "outcome": "cancelled",
                    "reason": "interrupted",
                })]
            );
            assert_eq!(reconcile_unsettled_choices(&mut guard, &broker).unwrap(), 0);
        }
        assert!(broker.pending.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn cancel_all_interrupted_settles_choices_as_interrupted_not_session_closed() {
        let broker = Arc::new(UserChoiceBroker::default());
        let events: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let emit_events = Arc::clone(&events);
        broker.set_emit(Arc::new(move |event| {
            emit_events.lock().unwrap().push(event);
        }));
        let session = Arc::new(tokio::sync::Mutex::new(SessionManager::in_memory(
            std::path::Path::new("/tmp"),
        )));
        let mut handlers = HostRequestHandlers::default();
        register_user_choice_host_handlers(&broker, &session, &mut handlers);
        let ask = handlers.get(ASK_USER_CHOICE_REQUEST_TYPE).unwrap().clone();

        let asker = tokio::spawn(async move {
            ask(crate::kernel::shared::HostRequestPayload {
                data: json!({
                    "choiceId": "uc_abort_interrupted",
                    "question": "Pick one?",
                    "options": ["A", "B"],
                }),
            })
            .await
        });

        let mut published = false;
        for _ in 0..200 {
            if broker
                .pending_requests()
                .iter()
                .any(|req| req["choiceId"] == "uc_abort_interrupted")
            {
                published = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(published, "choice should register before abort");

        broker.cancel_all_interrupted();

        let reply = tokio::time::timeout(Duration::from_secs(2), asker)
            .await
            .expect("aborted choice must settle immediately")
            .unwrap()
            .unwrap();
        assert_eq!(
            reply,
            json!({ "outcome": "cancelled", "reason": "interrupted" })
        );
        assert_ne!(reply["reason"], json!("session_closed"));

        let settled: Vec<Value> = events
            .lock()
            .unwrap()
            .iter()
            .filter(|event| event["type"] == "user_choice_settled")
            .cloned()
            .collect();
        assert_eq!(
            settled,
            [json!({
                "type": "user_choice_settled",
                "choiceId": "uc_abort_interrupted",
                "outcome": "cancelled",
                "reason": "interrupted",
            })]
        );
        let guard = session.lock().await;
        assert_eq!(
            settle_rows(&guard),
            [json!({
                "choiceId": "uc_abort_interrupted",
                "outcome": "cancelled",
                "reason": "interrupted",
            })]
        );
    }
}
