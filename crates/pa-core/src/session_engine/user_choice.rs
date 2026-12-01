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

struct Settlement {
    outcome: Outcome,
    client_id: Option<String>,
    /// Fires once the waiter recorded the settlement, so a settling caller
    /// can wait for the session log entry; `Err` carries the write error.
    recorded: Option<oneshot::Sender<std::io::Result<()>>>,
}

/// How a settlement reached its waiter.
enum Delivered {
    /// The live waiter records the settlement; the receiver fires with the
    /// write outcome once it has.
    Recorded(oneshot::Receiver<std::io::Result<()>>),
    /// The asking cell died with its kernel before anyone settled it: the
    /// receiver is gone, so the settling caller owns the recording.
    WaiterGone(Settlement),
}

struct Pending {
    tx: oneshot::Sender<Settlement>,
    /// The `user_choice_requested` payload clients render.
    requested: Value,
    options: Vec<String>,
}

/// Announces `user_choice_requested`/`user_choice_settled` worker events.
pub type UserChoiceEmit = Arc<dyn Fn(Value) + Send + Sync>;

/// The worker's pending user choices: the waiters the kernel's
/// `rlm.ask_user_choice` requests park on, keyed by choice id.
#[derive(Default)]
pub struct UserChoiceBroker {
    pending: Mutex<HashMap<String, Pending>>,
    emit: Mutex<Option<UserChoiceEmit>>,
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
            .map(|pending| pending.requested.clone())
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
        session: &Arc<tokio::sync::Mutex<SessionManager>>,
    ) -> anyhow::Result<()> {
        let delivered = self.settle(choice_id, client_id, |options| match answer {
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
        match delivered {
            // The asking cell died with its kernel after the entry was
            // removed but before the guard could settle it: the answering
            // caller owns the recording, exactly like the ask's drop
            // guard, so the settle event still pops the client's panel.
            Delivered::WaiterGone(settlement) => self.record(session, settlement, choice_id).await,
            Delivered::Recorded(recorded) => match recorded.await {
                Ok(Err(error)) => Err(anyhow::anyhow!("recording the settlement failed: {error}")),
                // Delivered and recorded, or the waiter died after
                // delivery: the choice settled either way.
                Ok(Ok(())) | Err(_) => Ok(()),
            },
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
        let drained: Vec<Pending> = self
            .pending
            .lock()
            .expect("user choice pending lock")
            .drain()
            .map(|(_, pending)| pending)
            .collect();
        for pending in drained {
            let _ = pending.tx.send(Settlement {
                outcome: Outcome::Cancelled(CancelReason::SessionClosed),
                client_id: None,
                recorded: None,
            });
        }
    }

    /// The one settle point: remove the entry and hand its waiter the
    /// outcome `decide` derives from the choice's options. A waiter that
    /// died with its kernel returns the settlement to the caller, which
    /// then owns the recording.
    fn settle(
        &self,
        choice_id: &str,
        client_id: Option<String>,
        decide: impl FnOnce(&[String]) -> anyhow::Result<Outcome>,
    ) -> anyhow::Result<Delivered> {
        let pending = {
            let mut map = self.pending.lock().expect("user choice pending lock");
            let entry = map.get(choice_id).ok_or_else(|| not_pending(choice_id))?;
            let outcome = decide(&entry.options)?;
            (map.remove(choice_id).expect("checked above"), outcome)
        };
        let (entry, outcome) = pending;
        let (recorded_tx, recorded_rx) = oneshot::channel();
        let settlement = Settlement {
            outcome,
            client_id,
            recorded: Some(recorded_tx),
        };
        match entry.tx.send(settlement) {
            Ok(()) => Ok(Delivered::Recorded(recorded_rx)),
            Err(settlement) => Ok(Delivered::WaiterGone(settlement)),
        }
    }

    /// Append the settle entry, announce the settlement, and fire the
    /// acknowledgment. The announcement happens even when the durable
    /// write fails (clients clean up from the event), and the write error
    /// reaches both the asking cell (the returned error) and the answering
    /// caller (through `recorded`).
    async fn record(
        &self,
        session: &Arc<tokio::sync::Mutex<SessionManager>>,
        settlement: Settlement,
        choice_id: &str,
    ) -> anyhow::Result<()> {
        let mut settled = json!({
            "choiceId": choice_id,
            "outcome": match &settlement.outcome {
                Outcome::Chosen { .. } => "chosen",
                Outcome::Timeout => "timeout",
                Outcome::Cancelled(_) => "cancelled",
            },
        });
        if let Outcome::Chosen { index, .. } = &settlement.outcome {
            settled["index"] = json!(index);
        }
        if let Outcome::Cancelled(reason) = &settlement.outcome {
            settled["reason"] = json!(reason.as_str());
        }
        if let Some(client_id) = &settlement.client_id {
            settled["clientId"] = json!(client_id);
        }
        let mut entry = settled.clone();
        entry["settledAtMs"] = json!(now_ms());
        let write = session
            .lock()
            .await
            .append_custom_entry(USER_CHOICE_SETTLED_ENTRY_TYPE, Some(entry));
        settled["type"] = json!("user_choice_settled");
        self.announce(settled);
        let failure = write
            .as_ref()
            .err()
            .map(|error| anyhow::anyhow!("recording the settlement failed: {error}"));
        if let Some(recorded) = settlement.recorded {
            let _ = recorded.send(write.map(|_| ()));
        }
        match failure {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    fn announce(&self, event: Value) {
        let emit = self.emit.lock().expect("user choice emit lock").clone();
        if let Some(emit) = emit {
            emit(event);
        }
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
        // drops the host request without the cancel request), the receiver
        // is already gone and the guard sees the dead waiter.
        let mut guard = AskGuard {
            broker: Arc::clone(self),
            session: Arc::clone(session),
            choice_id: request.choice_id.clone(),
            armed: false,
        };
        let (tx, mut rx) = oneshot::channel();
        {
            let mut map = self.pending.lock().expect("user choice pending lock");
            if map.contains_key(&request.choice_id) {
                anyhow::bail!("user choice \"{}\" is already pending", request.choice_id);
            }
            map.insert(
                request.choice_id.clone(),
                Pending {
                    tx,
                    requested: requested.clone(),
                    options: request.options.clone(),
                },
            );
        }
        {
            let mut manager = session.lock().await;
            // A reused id would borrow the earlier ask's settlement in the
            // restart reconciliation, so the session log is the authority:
            // an id is askable exactly once per session.
            let reused = manager
                .retained_entries()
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
                drop(manager);
                self.pending
                    .lock()
                    .expect("user choice pending lock")
                    .remove(&request.choice_id);
                anyhow::bail!(
                    "user choice \"{}\" was already asked in this session",
                    request.choice_id
                );
            }
            if let Err(error) = manager.append_custom_entry(USER_CHOICE_ENTRY_TYPE, Some(record)) {
                drop(manager);
                self.pending
                    .lock()
                    .expect("user choice pending lock")
                    .remove(&request.choice_id);
                return Err(error.into());
            }
        }
        self.announce(requested);
        guard.armed = true;
        let waited = match request.timeout_s {
            Some(seconds) => tokio::time::timeout(Duration::from_secs_f64(seconds), &mut rx).await,
            None => Ok((&mut rx).await),
        };
        let settlement = match waited {
            Ok(Ok(settlement)) => settlement,
            // Only `cancel_all` and `settle` remove an entry, and both send.
            Ok(Err(_)) => anyhow::bail!("user choice \"{}\" lost its waiter", request.choice_id),
            // Either the timeout or an answer that won the race to the
            // settle point is now waiting in `rx`.
            Err(_elapsed) => {
                let _ = self.settle(&request.choice_id, None, |_| Ok(Outcome::Timeout));
                rx.await?
            }
        };
        let reply = match &settlement.outcome {
            Outcome::Chosen { index, label } => {
                json!({ "outcome": "chosen", "index": index, "label": label })
            }
            Outcome::Timeout => json!({ "outcome": "timeout" }),
            Outcome::Cancelled(reason) => {
                json!({ "outcome": "cancelled", "reason": reason.as_str() })
            }
        };
        // The recording must survive this future: a kernel that dies (or a
        // host task aborted at teardown) while it runs would otherwise
        // drop a settlement the settle point already removed from
        // `pending`, and no one would log or announce it. The spawned task
        // also owns the acknowledgment, so the answering caller still
        // hears the write outcome after the asker is gone.
        let broker = Arc::clone(self);
        let session = Arc::clone(session);
        let choice_id = request.choice_id.clone();
        let recorded =
            tokio::spawn(async move { broker.record(&session, settlement, &choice_id).await });
        let join_label = request.choice_id.clone();
        match recorded.await {
            Ok(Ok(())) => Ok(reply),
            Ok(Err(error)) => Err(error),
            Err(join_error) => Err(anyhow::anyhow!(
                "recording the settlement of \"{join_label}\" failed: {join_error}"
            )),
        }
    }
}

/// Settles a pending choice when its asking future dies with its kernel:
/// a replaced kernel drops the `rlm.ask_user_choice` host request without
/// the cancel request, so without the guard the entry would stay pending
/// and a later answer would record an outcome no cell can receive.
struct AskGuard {
    broker: Arc<UserChoiceBroker>,
    session: Arc<tokio::sync::Mutex<SessionManager>>,
    choice_id: String,
    armed: bool,
}

impl Drop for AskGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let Ok(Delivered::WaiterGone(settlement)) =
            self.broker.settle(&self.choice_id, None, |_| {
                Ok(Outcome::Cancelled(CancelReason::Interrupted))
            })
        else {
            // Already settled (answer, timeout, cancel, or shutdown), or
            // the waiter is somehow still live and records its own.
            return;
        };
        // The recording locks the session: run it on the runtime this
        // future died on. Outside one (a dropped future with no runtime),
        // the restart reconciliation settles the log entry instead.
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let broker = Arc::clone(&self.broker);
            let session = Arc::clone(&self.session);
            let choice_id = self.choice_id.clone();
            handle.spawn(async move {
                if let Err(error) = broker.record(&session, settlement, &choice_id).await {
                    eprintln!("pa-core: recording a dropped ask's settlement failed: {error:#}");
                }
            });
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
    let cancel_session = Arc::clone(session);
    handlers.register(
        CANCEL_USER_CHOICE_REQUEST_TYPE,
        host_handler(move |payload| {
            let broker = Arc::clone(&cancel_broker);
            let session = Arc::clone(&cancel_session);
            async move {
                let choice_id = payload
                    .data
                    .get("choiceId")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                // The interrupt raced an answer or a timeout: nothing is
                // left to withdraw.
                let Ok(delivered) = broker.settle(&choice_id, None, |_| {
                    Ok(Outcome::Cancelled(CancelReason::Interrupted))
                }) else {
                    return Ok(json!({ "cancelled": false }));
                };
                match delivered {
                    Delivered::Recorded(recorded) => {
                        let _ = recorded.await;
                    }
                    // The asking cell died with its kernel before the
                    // cancel arrived: the cancelling caller owns the
                    // recording, like the answering caller does.
                    Delivered::WaiterGone(settlement) => {
                        broker.record(&session, settlement, &choice_id).await?;
                    }
                }
                Ok(json!({ "cancelled": true }))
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
    for entry in session.retained_entries() {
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
            .retained_entries()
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
    fn insert_dead_waiter(broker: &UserChoiceBroker, choice_id: &str, options: &[&str]) {
        let (tx, rx) = oneshot::channel();
        drop(rx);
        broker
            .pending
            .lock()
            .expect("user choice pending lock")
            .insert(
                choice_id.to_string(),
                Pending {
                    tx,
                    requested: json!({
                        "type": "user_choice_requested", "choiceId": choice_id,
                        "question": "Pick one", "options": options, "requestedAtMs": 0,
                    }),
                    options: options.iter().copied().map(str::to_string).collect(),
                },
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
        insert_dead_waiter(&broker, "uc_dead", &["A", "B"]);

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
}
