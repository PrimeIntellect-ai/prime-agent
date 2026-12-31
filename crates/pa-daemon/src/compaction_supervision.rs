//! The supervisor's compaction-abort supervision: the abort token for workers that cannot
//! answer their own abort command (a wedged worker leaves every attached loader hung).
//! Aborts acknowledge immediately (TS `abortCompaction` is instant); a run with no end inside
//! the grace gets a durable terminal declaration plus a synthetic `compaction_end`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Map;

use crate::backpressure::RouteAdmission;

/// How long the supervisor waits for the worker's own `compaction_end` after an abort
/// before declaring the run terminal (a healthy worker lands in well under a second).
pub(crate) const ABORT_GRACE_MS: u64 = 10_000;

/// How long the best-effort abort forward waits (the reply never gates the acknowledgment).
pub(crate) const ABORT_FORWARD_TIMEOUT_MS: u64 = 5_000;

/// The supervisor's view of one resident session's in-flight compaction:
/// the worker's abort slot, mirrored where it stays answerable.
#[derive(Debug, Default)]
pub(crate) struct CompactionSupervision {
    state: Mutex<Option<InFlightCompaction>>,
    /// The monotonic abort-epoch source: every armed run takes a fresh
    /// epoch, so a watch task never matches a run it did not observe.
    next_epoch: std::sync::atomic::AtomicU64,
}

/// One armed run: the wire identity of the session (as the `compaction_start` frame
/// carried it, so a synthetic end routes the same), the reason, and abort bookkeeping.
#[derive(Debug, Clone, PartialEq, Eq)]
struct InFlightCompaction {
    active_session_id: String,
    reason: String,
    /// The abort counter at the moment the arm was taken: a watch task
    /// declares terminal only for the abort it observed.
    abort_epoch: u64,
    abort_requested_at_epoch: Option<u64>,
    /// The supervisor already declared this run terminal (the synthetic
    /// end went out); a late real end must not redeclare.
    terminal: bool,
    /// The empty-slot fallback's stand-in, armed before its real `compaction_start` was
    /// observed: a start frame arriving while it holds a pending abort reveals the run.
    synthetic: bool,
}

/// The terminal declaration returned to the watch task: everything the
/// synthetic `compaction_end` and the journal record need.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TerminalCompaction {
    pub(crate) active_session_id: String,
    pub(crate) reason: String,
}

impl CompactionSupervision {
    /// A `compaction_start` frame flowed through: arm the slot, replacing any stale one.
    /// One pending abort survives the replacement (a start frame delayed past the abort
    /// reveals the run it targeted); the returned epoch is what a watcher declares against.
    pub(crate) fn arm(&self, active_session_id: &str, reason: &str) -> Option<u64> {
        let epoch = self
            .next_epoch
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let mut state = self.state.lock().expect("compaction supervision lock");
        let carried_abort = match state.as_ref() {
            Some(run) if run.synthetic && !run.terminal => Some(epoch),
            _ => None,
        };
        *state = Some(InFlightCompaction {
            active_session_id: active_session_id.to_string(),
            reason: reason.to_string(),
            abort_epoch: epoch,
            abort_requested_at_epoch: carried_abort,
            terminal: false,
            synthetic: false,
        });
        carried_abort
    }

    /// Arm the fallback run of an abort that found no observed run and no answering worker
    /// (the empty-slot wedge: a supervisor restart while the client holds a loader). A
    /// live run that armed during the probe wait is never stomped; a terminal leftover none.
    pub(crate) fn arm_aborted_fallback(&self, active_session_id: &str) -> Option<u64> {
        let mut state = self.state.lock().expect("compaction supervision lock");
        match state.as_mut() {
            Some(run) if run.terminal => None,
            Some(run) => {
                let epoch = run.abort_epoch;
                run.abort_requested_at_epoch = Some(epoch);
                Some(epoch)
            }
            None => {
                let epoch = self
                    .next_epoch
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                *state = Some(InFlightCompaction {
                    active_session_id: active_session_id.to_string(),
                    reason: "manual".to_string(),
                    abort_epoch: epoch,
                    abort_requested_at_epoch: Some(epoch),
                    terminal: false,
                    synthetic: true,
                });
                Some(epoch)
            }
        }
    }

    /// A `compaction_end` frame flowed through: the run settled; nothing terminal to declare.
    pub(crate) fn observe_end(&self) {
        *self.state.lock().expect("compaction supervision lock") = None;
    }

    /// The worker connection ended: a run without an abort request dies with the worker;
    /// a pending-abort run is declared terminal, durable before the relaunch replays.
    pub(crate) fn observe_worker_gone(&self) -> Option<TerminalCompaction> {
        let mut state = self.state.lock().expect("compaction supervision lock");
        let declared = match state.as_mut() {
            Some(run) if run.abort_requested_at_epoch.is_some() && !run.terminal => {
                run.terminal = true;
                Some(TerminalCompaction {
                    active_session_id: run.active_session_id.clone(),
                    reason: run.reason.clone(),
                })
            }
            _ => None,
        };
        *state = None;
        declared
    }

    /// An `abort_compaction` landed: mark the armed run and return the epoch the watch
    /// task declares against. No armed run means the TS silent no-op.
    pub(crate) fn request_abort(&self) -> Option<u64> {
        let mut state = self.state.lock().expect("compaction supervision lock");
        let run = state.as_mut()?;
        if run.terminal {
            return None;
        }
        let epoch = run.abort_epoch;
        run.abort_requested_at_epoch = Some(epoch);
        Some(epoch)
    }

    /// Declare the run terminal when the abort this watch task observed never resolved:
    /// `None` when the run settled.
    pub(crate) fn declare_terminal_if_unresolved(&self, epoch: u64) -> Option<TerminalCompaction> {
        let mut state = self.state.lock().expect("compaction supervision lock");
        let run = state.as_mut()?;
        if run.terminal || run.abort_requested_at_epoch != Some(epoch) {
            return None;
        }
        run.terminal = true;
        Some(TerminalCompaction {
            active_session_id: run.active_session_id.clone(),
            reason: run.reason.clone(),
        })
    }
}

/// One persisted terminal compaction: the supervisor's durable record of a run it
/// declared aborted (its own journal, never the worker's session file — the worker owns
/// that surface and a wedged worker cannot append).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TerminalCompactionRecord {
    pub(crate) version: u32,
    pub(crate) r#type: String,
    pub(crate) active_session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) session_file: Option<String>,
    pub(crate) reason: String,
    pub(crate) declared_at: String,
}

/// The terminal-compaction journal: one append-only JSONL next to the
/// worker descriptors, latest record per session. Declared records feed
/// the replacement-worker create replay until they are consumed.
pub(crate) struct TerminalCompactionJournal {
    _write_owner: crate::journal::JournalWriteOwner,
    path: PathBuf,
    latest: HashMap<String, TerminalCompactionRecord>,
    /// Failed durable writes stay retryable in memory (the replay retries them).
    retryable: HashMap<String, TerminalCompactionRecord>,
}

const TERMINAL_COMPACTION_RECORD_TYPE: &str = "terminal_compaction";

impl TerminalCompactionJournal {
    pub(crate) fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let write_owner = crate::journal::journal_write_owner(path)?;
        let latest = Self::load(path)?;
        if crate::journal::tail_is_torn(path)? {
            let records = latest
                .values()
                .map(serde_json::to_value)
                .collect::<std::result::Result<Vec<_>, _>>()?;
            crate::journal::rewrite_records(path, &records, crate::journal::Finalize::Synced)?;
        }
        Ok(TerminalCompactionJournal {
            _write_owner: write_owner,
            latest,
            retryable: HashMap::new(),
            path: path.to_path_buf(),
        })
    }

    fn load(path: &Path) -> Result<HashMap<String, TerminalCompactionRecord>> {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(HashMap::new());
            }
            Err(error) => {
                return Err(error).with_context(|| format!("read journal {}", path.display()));
            }
        };
        let mut latest = HashMap::new();
        for line in crate::journal::decode_journal_lines(&bytes, path)? {
            if line.trim().is_empty() {
                continue;
            }
            let Ok(record) = serde_json::from_str::<TerminalCompactionRecord>(line) else {
                continue;
            };
            latest.insert(record.active_session_id.clone(), record);
        }
        Ok(latest)
    }

    /// Record the terminal declaration (durable before the synthetic end goes out, so a
    /// crash between the two leaves the state on disk). A manual declaration never
    /// displaces a pending record.
    pub(crate) fn declare(&mut self, record: TerminalCompactionRecord) -> Result<()> {
        if record.reason == "manual"
            && (self.latest.contains_key(&record.active_session_id)
                || self.retryable.contains_key(&record.active_session_id))
        {
            return Ok(());
        }
        let session = record.active_session_id.clone();
        let durable = crate::journal::append_record(&self.path, &serde_json::to_value(&record)?);
        if let Err(error) = durable {
            self.retryable.insert(session, record);
            return Err(error);
        }
        self.latest.insert(session.clone(), record);
        self.retryable.remove(&session);
        Ok(())
    }

    /// Drop a session's record and rewrite; the row goes only after the rewrite landed.
    fn remove(&mut self, active_session_id: &str) -> Result<()> {
        self.retryable.remove(active_session_id);
        if !self.latest.contains_key(active_session_id) {
            return Ok(());
        }
        let records = self
            .latest
            .values()
            .filter(|record| record.active_session_id != active_session_id)
            .map(serde_json::to_value)
            .collect::<std::result::Result<Vec<_>, _>>()?;
        crate::journal::rewrite_records(&self.path, &records, crate::journal::Finalize::Synced)?;
        self.latest.remove(active_session_id);
        Ok(())
    }

    /// The run settled (`compaction_end` landed): drop the record (never replay a stale abort).
    pub(crate) fn clear(&mut self, active_session_id: &str) -> Result<()> {
        self.remove(active_session_id)
    }

    /// The unconsumed declaration for a session, if one is pending: the replacement
    /// worker's create replay carries it. A failed durable write is retried here first.
    pub(crate) fn pending(
        &mut self,
        active_session_id: &str,
    ) -> Result<Option<&TerminalCompactionRecord>> {
        if let Some(record) = self.retryable.remove(active_session_id) {
            if let Err(error) =
                crate::journal::append_record(&self.path, &serde_json::to_value(&record)?)
            {
                self.retryable.insert(active_session_id.to_string(), record);
                return Err(error);
            }
            self.latest.insert(active_session_id.to_string(), record);
        }
        Ok(self.latest.get(active_session_id))
    }

    /// The create replay carried the record: consumed, never replays again.
    pub(crate) fn consume(&mut self, active_session_id: &str) -> Result<()> {
        self.remove(active_session_id)
    }
}

/// The grace window as a `Duration` (the watch task's sleep).
pub(crate) fn abort_grace() -> Duration {
    Duration::from_millis(ABORT_GRACE_MS)
}

impl crate::supervisor::Supervisor {
    pub(crate) fn with_compaction_journal<T>(
        &self,
        action: impl FnOnce(&mut TerminalCompactionJournal) -> Result<T>,
    ) -> Result<T> {
        let mut journal = self
            .compaction_journal
            .lock()
            .expect("compaction journal lock");
        let journal = journal
            .as_mut()
            .context("terminal compaction journal is not initialized")?;
        action(journal)
    }

    /// The `abort_compaction` supervisor arm: acknowledge immediately (TS `abortCompaction`
    /// is always instant), forward best-effort, declare terminal a run past the grace.
    pub(crate) async fn handle_abort_compaction(
        self: &Arc<Self>,
        command: &pa_types::daemon::DaemonCommand,
        client_id: &str,
        attached: &Arc<crate::supervisor::subscribers::ClientSubscriptions>,
        command_id: &str,
        type_name: &str,
        enqueue_done: Option<tokio::sync::oneshot::Sender<()>>,
    ) -> (Vec<serde_json::Value>, bool) {
        let selector = match crate::protocol::command_active_session_id(command) {
            Some(selector) => selector.to_string(),
            None => {
                return (
                    vec![crate::protocol::response_line(
                        &crate::protocol::response_failure(
                            Some(command_id),
                            type_name,
                            &format!("Supervisor cannot route daemon command: {type_name}"),
                            None,
                        ),
                    )],
                    false,
                )
            }
        };
        // No restore wait: a superseded id still rebinds, so the abort reaches the CURRENT worker.
        let resident = match self.registry.resolve(&selector).await {
            Ok(resident) => resident,
            Err(_) => {
                if let Some(resident) = self.binding_target(&selector).await {
                    self.rebind_connection(&selector, &resident, attached).await;
                    resident
                } else {
                    let message = self
                        .restore_failure_for(&selector)
                        .unwrap_or_else(|| format!("Unknown active session: {selector}"));
                    return (
                        vec![crate::protocol::response_line(
                            &crate::protocol::response_failure(
                                Some(command_id),
                                type_name,
                                &message,
                                None,
                            ),
                        )],
                        false,
                    );
                }
            }
        };
        // The supervisor-visible token takes the abort even when the worker cannot answer.
        let watch_epoch = resident.compaction.request_abort();
        drop(enqueue_done);
        let forward = self.forward_abort_compaction(&resident, command, client_id);
        let supervisor = Arc::clone(self);
        let resident = Arc::clone(&resident);
        tokio::spawn(async move {
            let epoch = if let Some(epoch) = watch_epoch {
                // The armed path never gates on the forward: its `compaction_end` clears the token.
                tokio::spawn(forward);
                epoch
            } else {
                // No observed run: a worker that answers the forward is the TS silent
                // no-op; one that does not gets the fallback run so the abort still
                // resolves the loader. A run armed during the probe wait takes the abort.
                if matches!(forward.await, Some(Ok(_))) {
                    return;
                }
                let active_session_id = resident
                    .descriptor
                    .lock()
                    .await
                    .root_active_session_id
                    .clone();
                match resident.compaction.arm_aborted_fallback(&active_session_id) {
                    Some(epoch) => epoch,
                    None => return,
                }
            };
            supervisor
                .watch_unresolved_compaction_abort(resident, epoch)
                .await;
        });
        (
            vec![crate::protocol::response_line(
                &crate::protocol::response_success(Some(command_id), type_name, None),
            )],
            false,
        )
    }

    /// Forward the abort without gating the acknowledgment; the bounded timeout retires
    /// the pending request. `None` when the command never serialized.
    fn forward_abort_compaction(
        self: &Arc<Self>,
        resident: &Arc<crate::registry::ResidentWorker>,
        command: &pa_types::daemon::DaemonCommand,
        client_id: &str,
    ) -> impl std::future::Future<Output = Option<Result<pa_types::daemon::DaemonResponse>>> + Send
    {
        let payload = crate::supervisor::client_command_payload(command, client_id)
            .ok()
            .map(|(_type_name, payload)| payload);
        let supervisor = Arc::clone(self);
        let resident = Arc::clone(resident);
        async move {
            let payload = payload?;
            Some(
                supervisor
                    .route_command_typed(
                        &resident,
                        "abort_compaction",
                        payload,
                        ABORT_FORWARD_TIMEOUT_MS,
                        RouteAdmission::SupervisorInternal,
                    )
                    .await
                    .and_then(|response| {
                        if response.success {
                            Ok(response)
                        } else {
                            Err(anyhow::anyhow!(
                                "abort_compaction forward failed: {}",
                                response.error.unwrap_or_default()
                            ))
                        }
                    }),
            )
        }
    }

    /// The grace-window watch over an abort the token still holds armed: declare the run
    /// terminal when the worker never lands its own `compaction_end`.
    pub(crate) async fn watch_unresolved_compaction_abort(
        self: &Arc<Self>,
        resident: Arc<crate::registry::ResidentWorker>,
        epoch: u64,
    ) {
        tokio::time::sleep(abort_grace()).await;
        self.declare_compaction_terminal(&resident, || {
            resident.compaction.declare_terminal_if_unresolved(epoch)
        })
        .await;
    }

    /// Land one terminal declaration: the durable journal record (before the broadcast),
    /// then the synthetic aborted `compaction_end` broadcast (a failed write does not gate
    /// it). `take` runs UNDER the journal lock, so a concurrent real end either empties
    /// the token first or clears the just-written record.
    pub(crate) async fn declare_compaction_terminal(
        self: &Arc<Self>,
        resident: &Arc<crate::registry::ResidentWorker>,
        take: impl FnOnce() -> Option<TerminalCompaction>,
    ) {
        let session_file = resident.descriptor.lock().await.session_file.clone();
        let declared = crate::util::now_iso();
        let terminal = self.with_compaction_journal(|journal| {
            let Some(terminal) = take() else {
                return Ok(None);
            };
            let record = TerminalCompactionRecord {
                version: 1,
                r#type: TERMINAL_COMPACTION_RECORD_TYPE.to_string(),
                active_session_id: terminal.active_session_id.clone(),
                session_file,
                reason: terminal.reason.clone(),
                declared_at: declared.clone(),
            };
            if let Err(error) = journal.declare(record) {
                self.log_line(&format!(
                    "terminal compaction journal declare failed for {} (kept retryable for the replacement replay): {error:#}",
                    terminal.active_session_id
                ));
            }
            Ok(Some(terminal))
        });
        let terminal = match terminal {
            Ok(Some(terminal)) => terminal,
            Ok(None) => return,
            Err(error) => {
                self.log_line(&format!(
                    "terminal compaction journal unavailable: {error:#}"
                ));
                return;
            }
        };
        self.note_compaction_abort_declared();
        // The synthetic `compaction_end`: an abort carries `aborted: true` with no error
        // message; `errorSeverity` mirrors the end the worker would have landed.
        let error_severity = (terminal.reason == "manual").then_some("error");
        let event = crate::compaction::compaction_end_unsuccessful(
            &terminal.reason,
            true,
            None,
            error_severity,
            None,
        );
        let frame = serde_json::to_value(pa_types::daemon::DaemonOutbound::SessionEvent {
            active_session_id: terminal.active_session_id.clone(),
            event,
            meta: None,
            rest: Map::default(),
        })
        .unwrap_or_default();
        self.publish_session_event(&terminal.active_session_id, &std::sync::Arc::new(frame));
        self.log_line(&format!(
            "declared terminal aborted compaction for {} (reason {}, declared {declared})",
            terminal.active_session_id, terminal.reason
        ));
    }
}

#[cfg(test)]
mod tests;
