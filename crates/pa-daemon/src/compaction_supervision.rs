use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Map;

use crate::backpressure::RouteAdmission;

pub(crate) const ABORT_GRACE_MS: u64 = 10_000;

pub(crate) const ABORT_FORWARD_TIMEOUT_MS: u64 = 5_000;

#[derive(Debug, Default)]
pub(crate) struct CompactionSupervision {
    state: Mutex<Option<InFlightCompaction>>,
    next_epoch: std::sync::atomic::AtomicU64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct InFlightCompaction {
    active_session_id: String,
    reason: String,
    abort_epoch: u64,
    abort_requested_at_epoch: Option<u64>,
    terminal: bool,
    synthetic: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TerminalCompaction {
    pub(crate) active_session_id: String,
    pub(crate) reason: String,
}

impl CompactionSupervision {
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

    pub(crate) fn observe_end(&self) {
        *self.state.lock().expect("compaction supervision lock") = None;
    }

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

pub(crate) struct TerminalCompactionJournal {
    _write_owner: crate::journal::JournalWriteOwner,
    path: PathBuf,
    latest: HashMap<String, TerminalCompactionRecord>,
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

    pub(crate) fn clear(&mut self, active_session_id: &str) -> Result<()> {
        self.remove(active_session_id)
    }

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

    pub(crate) fn consume(&mut self, active_session_id: &str) -> Result<()> {
        self.remove(active_session_id)
    }
}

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

    pub(crate) async fn handle_abort_compaction(
        self: &Arc<Self>,
        command: &pa_types::daemon::DaemonCommand,
        client_id: &str,
        attached: &Arc<crate::supervisor::subscribers::ClientSubscriptions>,
        command_id: &str,
        type_name: &str,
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
        let watch_epoch = resident.compaction.request_abort();
        let forward = self.forward_abort_compaction(&resident, command, client_id);
        let supervisor = Arc::clone(self);
        let resident = Arc::clone(&resident);
        tokio::spawn(async move {
            let epoch = if let Some(epoch) = watch_epoch {
                tokio::spawn(forward);
                epoch
            } else {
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
mod tests {
    use super::*;

    fn supervision_with_run(reason: &str) -> CompactionSupervision {
        let supervision = CompactionSupervision::default();
        supervision.arm("session-a", reason);
        supervision
    }

    #[test]
    fn armed_run_settles_on_its_own_end() {
        let supervision = supervision_with_run("manual");
        let epoch = supervision.request_abort().expect("armed run");
        supervision.observe_end();
        assert_eq!(supervision.declare_terminal_if_unresolved(epoch), None);
    }

    #[test]
    fn unresolved_abort_declares_terminal() {
        let supervision = supervision_with_run("threshold");
        let epoch = supervision.request_abort().expect("armed run");
        assert_eq!(
            supervision.declare_terminal_if_unresolved(epoch),
            Some(TerminalCompaction {
                active_session_id: "session-a".to_string(),
                reason: "threshold".to_string(),
            })
        );
        assert_eq!(supervision.declare_terminal_if_unresolved(epoch), None);
    }

    #[test]
    fn a_newer_run_escapes_an_older_watch() {
        let supervision = supervision_with_run("manual");
        let first = supervision.request_abort().expect("armed run");
        supervision.arm("session-a", "threshold");
        let second = supervision.request_abort().expect("re-armed run");
        assert_ne!(first, second);
        assert_eq!(supervision.declare_terminal_if_unresolved(first), None);
        assert_eq!(
            supervision
                .declare_terminal_if_unresolved(second)
                .map(|declared| declared.reason),
            Some("threshold".to_string())
        );
    }

    #[test]
    fn abort_without_a_run_supervises_nothing() {
        let supervision = CompactionSupervision::default();
        assert_eq!(supervision.request_abort(), None);
    }

    #[test]
    fn worker_gone_declares_only_aborted_runs() {
        let plain = supervision_with_run("manual");
        assert_eq!(plain.observe_worker_gone(), None);
        assert_eq!(plain.request_abort(), None, "the slot cleared");

        let aborted = supervision_with_run("manual");
        let epoch = aborted.request_abort().expect("armed run");
        assert_eq!(
            aborted
                .observe_worker_gone()
                .map(|declared| declared.active_session_id),
            Some("session-a".to_string())
        );
        assert_eq!(
            aborted.declare_terminal_if_unresolved(epoch),
            None,
            "the watch never redeclares a worker-gone declaration"
        );
    }

    #[test]
    fn fallback_arm_is_abort_requested_manual() {
        let supervision = CompactionSupervision::default();
        let epoch = supervision
            .arm_aborted_fallback("session-a")
            .expect("empty slot arms");
        assert_eq!(
            supervision.declare_terminal_if_unresolved(epoch),
            Some(TerminalCompaction {
                active_session_id: "session-a".to_string(),
                reason: "manual".to_string(),
            })
        );
    }

    #[test]
    fn fallback_arm_respects_a_live_run() {
        let supervision = supervision_with_run("threshold");
        let epoch = supervision
            .arm_aborted_fallback("session-a")
            .expect("live run takes the abort");
        assert_eq!(
            supervision
                .declare_terminal_if_unresolved(epoch)
                .map(|declared| declared.reason),
            Some("threshold".to_string())
        );
        assert_eq!(
            supervision.arm_aborted_fallback("session-a"),
            None,
            "a terminal leftover arms nothing"
        );
    }

    #[test]
    fn a_delayed_start_frame_carries_the_fallback_abort() {
        let supervision = CompactionSupervision::default();
        let fallback_epoch = supervision
            .arm_aborted_fallback("session-a")
            .expect("empty slot arms");
        let carried = supervision
            .arm("session-a", "threshold")
            .expect("the pending fallback abort carries");
        assert_ne!(fallback_epoch, carried);
        assert_eq!(
            supervision.declare_terminal_if_unresolved(fallback_epoch),
            None,
            "the old watcher never matches again"
        );
        assert_eq!(
            supervision.declare_terminal_if_unresolved(carried),
            Some(TerminalCompaction {
                active_session_id: "session-a".to_string(),
                reason: "threshold".to_string(),
            })
        );
    }

    #[test]
    fn a_normal_replacement_arms_unaborted() {
        let supervision = supervision_with_run("manual");
        let aborted = supervision.request_abort().expect("armed run");
        assert_eq!(supervision.arm("session-a", "threshold"), None);
        assert_eq!(
            supervision.declare_terminal_if_unresolved(aborted),
            None,
            "the old watcher never matches the fresh run"
        );
        let fresh = supervision.request_abort().expect("re-armed run");
        assert_ne!(aborted, fresh);
        assert_eq!(
            supervision
                .declare_terminal_if_unresolved(fresh)
                .map(|declared| declared.reason),
            Some("threshold".to_string())
        );
    }

    #[test]
    fn epochs_stay_monotonic_across_clears() {
        let supervision = supervision_with_run("manual");
        let first = supervision.request_abort().expect("armed run");
        supervision.observe_end();
        supervision.arm("session-a", "manual");
        let second = supervision.request_abort().expect("re-armed run");
        assert_ne!(first, second);
        assert_eq!(supervision.declare_terminal_if_unresolved(first), None);
    }

    #[test]
    fn journal_survives_restart_until_consumed_or_cleared() {
        let dir = std::env::temp_dir().join(format!("pa-comp-sup-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("compaction-supervision.jsonl");
        {
            let mut journal = TerminalCompactionJournal::open(&path).unwrap();
            journal
                .declare(TerminalCompactionRecord {
                    version: 1,
                    r#type: TERMINAL_COMPACTION_RECORD_TYPE.to_string(),
                    active_session_id: "session-a".to_string(),
                    session_file: Some("/sessions/a.jsonl".to_string()),
                    reason: "threshold".to_string(),
                    declared_at: "2026-09-23T00:00:00Z".to_string(),
                })
                .unwrap();
            let pending = journal
                .pending("session-a")
                .unwrap()
                .expect("declared record");
            assert_eq!(pending.reason, "threshold");
        }
        {
            let mut journal = TerminalCompactionJournal::open(&path).unwrap();
            assert!(journal.pending("session-a").unwrap().is_some());
            journal.consume("session-a").unwrap();
            assert_eq!(journal.pending("session-a").unwrap(), None, "consumed");
        }
        {
            let mut journal = TerminalCompactionJournal::open(&path).unwrap();
            assert_eq!(journal.pending("session-a").unwrap(), None);
        }
        {
            let mut journal = TerminalCompactionJournal::open(&path).unwrap();
            journal
                .declare(TerminalCompactionRecord {
                    version: 1,
                    r#type: TERMINAL_COMPACTION_RECORD_TYPE.to_string(),
                    active_session_id: "session-b".to_string(),
                    session_file: None,
                    reason: "manual".to_string(),
                    declared_at: "2026-09-23T00:00:01Z".to_string(),
                })
                .unwrap();
            journal.clear("session-b").unwrap();
            drop(journal);
            let mut reopened = TerminalCompactionJournal::open(&path).unwrap();
            assert_eq!(reopened.pending("session-b").unwrap(), None);
        }
    }

    #[test]
    fn a_manual_declaration_never_displaces_a_pending_record() {
        let dir = std::env::temp_dir().join(format!("pa-comp-sup-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("compaction-supervision.jsonl");
        let record = |reason: &str| TerminalCompactionRecord {
            version: 1,
            r#type: TERMINAL_COMPACTION_RECORD_TYPE.to_string(),
            active_session_id: "session-a".to_string(),
            session_file: Some("/sessions/a.jsonl".to_string()),
            reason: reason.to_string(),
            declared_at: "2026-09-23T00:00:00Z".to_string(),
        };

        let mut journal = TerminalCompactionJournal::open(&path).unwrap();
        journal.declare(record("threshold")).unwrap();
        journal.declare(record("manual")).unwrap();
        assert_eq!(
            journal.pending("session-a").unwrap().expect("kept").reason,
            "threshold"
        );
        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert!(on_disk.contains("\"threshold\""));
        assert!(!on_disk.contains("\"manual\""));

        let path2 = dir.join("compaction-supervision-2.jsonl");
        let mut failing = TerminalCompactionJournal::open(&path2).unwrap();
        std::fs::create_dir_all(&path2).unwrap();
        assert!(failing.declare(record("threshold")).is_err());
        failing.declare(record("manual")).unwrap();
        assert!(
            failing.pending("session-a").is_err(),
            "the threshold retry still fails"
        );
        std::fs::remove_dir(&path2).unwrap();
        let pending = failing.pending("session-a").unwrap().expect("retried");
        assert_eq!(
            pending.reason, "threshold",
            "the manual record never landed"
        );
        failing.declare(record("overflow")).unwrap();
        assert_eq!(
            failing
                .pending("session-a")
                .unwrap()
                .expect("overflow record")
                .reason,
            "overflow",
            "a fresh auto declaration supersedes the retryable predecessor"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_durable_write_stays_retryable_until_the_replay() {
        let dir = std::env::temp_dir().join(format!("pa-comp-sup-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("compaction-supervision.jsonl");
        let record = || TerminalCompactionRecord {
            version: 1,
            r#type: TERMINAL_COMPACTION_RECORD_TYPE.to_string(),
            active_session_id: "session-a".to_string(),
            session_file: Some("/sessions/a.jsonl".to_string()),
            reason: "threshold".to_string(),
            declared_at: "2026-09-23T00:00:00Z".to_string(),
        };
        let mut failing = TerminalCompactionJournal::open(&path).unwrap();
        std::fs::create_dir_all(&path).unwrap();
        assert!(failing.declare(record()).is_err());
        assert!(
            failing.pending("session-a").is_err(),
            "the retry failed too"
        );
        std::fs::remove_dir(&path).unwrap();
        let pending = failing.pending("session-a").unwrap().expect("retried");
        assert_eq!(pending.reason, "threshold");
        drop(failing);
        let reloaded = TerminalCompactionJournal::open(&path).unwrap();
        assert!(reloaded.latest.contains_key("session-a"));

        let path2 = dir.join("compaction-supervision-2.jsonl");
        let mut journal = TerminalCompactionJournal::open(&path2).unwrap();
        std::fs::create_dir_all(&path2).unwrap();
        assert!(journal.declare(record()).is_err());
        journal.clear("session-a").unwrap();
        std::fs::remove_dir(&path2).unwrap();
        assert!(
            journal.pending("session-a").unwrap().is_none(),
            "the cleared record never reappears"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn terminal_journal_read_failure_stops_recovery() {
        let dir = std::env::temp_dir().join(format!("pa-comp-sup-{}", uuid::Uuid::new_v4()));
        let path = dir.join("unreadable.jsonl");
        std::fs::create_dir_all(&path).unwrap();
        let sentinel = path.join("preserve");
        std::fs::write(&sentinel, b"original data").unwrap();

        assert!(TerminalCompactionJournal::open(&path).is_err());
        assert_eq!(std::fs::read(&sentinel).unwrap(), b"original data");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn terminal_journal_open_heals_torn_utf8_tail() {
        let dir = std::env::temp_dir().join(format!("pa-comp-sup-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("compaction-supervision.jsonl");
        let mut torn: Vec<u8> = br#"{"version":1,"type":"terminal_compaction","activeSessionId":"session-a","sessionFile":"/sessions/a.jsonl","reason":"threshold","declaredAt":"2026-09-23T00:00:00Z"}"#.to_vec();
        torn.push(b'\n');
        let whole = r#"{"activeSessionId":"session-b","reason":"shütdown"}"#;
        torn.extend_from_slice(&whole.as_bytes()[..=whole.find('ü').unwrap()]);
        assert!(std::str::from_utf8(&torn).is_err());
        std::fs::write(&path, torn).unwrap();

        {
            let mut journal = TerminalCompactionJournal::open(&path).unwrap();
            assert!(journal.pending("session-a").unwrap().is_some());
            journal
                .declare(TerminalCompactionRecord {
                    version: 1,
                    r#type: TERMINAL_COMPACTION_RECORD_TYPE.to_string(),
                    active_session_id: "session-b".to_string(),
                    session_file: None,
                    reason: "threshold".to_string(),
                    declared_at: "2026-09-23T00:00:01Z".to_string(),
                })
                .unwrap();
        }
        let mut reopened = TerminalCompactionJournal::open(&path).unwrap();
        assert!(
            reopened.pending("session-b").unwrap().is_some(),
            "the record appended after the reopened journal must survive a reload"
        );
        assert!(reopened.pending("session-a").unwrap().is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_complete_terminal_identifiers_are_preserved_before_recovery_fails() {
        for newline_terminated in [true, false] {
            let dir = std::env::temp_dir().join(format!("pa-comp-sup-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("compaction-supervision.jsonl");
            let mut journal = TerminalCompactionJournal::open(&path).unwrap();
            journal
                .declare(TerminalCompactionRecord {
                    version: 1,
                    r#type: TERMINAL_COMPACTION_RECORD_TYPE.to_string(),
                    active_session_id: "badXsession".to_string(),
                    session_file: None,
                    reason: "threshold".to_string(),
                    declared_at: "2026-10-11T00:00:00Z".to_string(),
                })
                .unwrap();
            drop(journal);
            let mut bytes = std::fs::read(&path).unwrap();
            let marker = b"badXsession";
            let offset = bytes
                .windows(marker.len())
                .position(|part| part == marker)
                .unwrap();
            bytes[offset + 3] = 0xff;
            if newline_terminated {
                bytes.extend_from_slice(br#"{"activeSessionId":"torn"#);
            } else {
                assert_eq!(bytes.pop(), Some(b'\n'));
            }
            std::fs::write(&path, &bytes).unwrap();
            assert!(TerminalCompactionJournal::open(&path).is_err());
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn a_competing_terminal_writer_cannot_replace_an_active_append() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!("pa-comp-sup-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("compaction-supervision.jsonl");
        let first = TerminalCompactionRecord {
            version: 1,
            r#type: TERMINAL_COMPACTION_RECORD_TYPE.to_string(),
            active_session_id: "session-a".to_string(),
            session_file: None,
            reason: "threshold".to_string(),
            declared_at: "2026-10-11T00:00:00Z".to_string(),
        };
        let second = TerminalCompactionRecord {
            active_session_id: "session-b".to_string(),
            declared_at: "2026-10-11T00:00:01Z".to_string(),
            ..first.clone()
        };
        let mut owner = TerminalCompactionJournal::open(&path).unwrap();
        owner.declare(first.clone()).unwrap();
        let mut bytes = serde_json::to_vec(&second).unwrap();
        bytes.push(b'\n');
        let split = bytes.len() / 2;
        let mut active_append = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        active_append.write_all(&bytes[..split]).unwrap();
        let expected = std::fs::read(&path).unwrap();
        let competing = TerminalCompactionJournal::open(&path);
        assert_eq!(std::fs::read(&path).unwrap(), expected);
        assert!(
            competing.is_err(),
            "a rival writer must not acquire the active journal"
        );
        active_append.write_all(&bytes[split..]).unwrap();
        active_append.sync_all().unwrap();
        drop(active_append);
        drop(owner);
        let mut reopened = TerminalCompactionJournal::open(&path).unwrap();
        assert_eq!(reopened.pending("session-a").unwrap(), Some(&first));
        assert_eq!(reopened.pending("session-b").unwrap(), Some(&second));
        drop(reopened);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_competing_supervisor_does_not_heal_before_socket_admission() {
        use std::io::Write;
        let dir = std::path::PathBuf::from("/tmp").join(format!("pa-c-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let options = crate::supervisor::SupervisorOptions {
            socket_path: dir.join("supervisor.sock"),
            agent_dir: dir.join("agent"),
        };
        let descriptor_dir =
            crate::descriptor::descriptor_dir(&options.agent_dir, &options.socket_path);
        std::fs::create_dir_all(&descriptor_dir).unwrap();
        let path = descriptor_dir.join("compaction-supervision.jsonl");
        let first = TerminalCompactionRecord {
            version: 1,
            r#type: TERMINAL_COMPACTION_RECORD_TYPE.to_string(),
            active_session_id: "session-a".to_string(),
            session_file: None,
            reason: "threshold".to_string(),
            declared_at: "2026-10-11T00:00:00Z".to_string(),
        };
        let second = TerminalCompactionRecord {
            active_session_id: "session-b".to_string(),
            declared_at: "2026-10-11T00:00:01Z".to_string(),
            ..first.clone()
        };
        let mut original = serde_json::to_vec(&first).unwrap();
        original.push(b'\n');
        std::fs::write(&path, original).unwrap();
        let listener = pa_types::platform::transport::bind_transport(&options.socket_path)
            .await
            .unwrap();
        let mut active_append = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        let mut bytes = serde_json::to_vec(&second).unwrap();
        bytes.push(b'\n');
        let split = bytes.len() / 2;
        active_append.write_all(&bytes[..split]).unwrap();
        let expected = std::fs::read(&path).unwrap();
        let contender = crate::supervisor::Supervisor::new(options).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), expected);
        assert!(std::sync::Arc::new(contender).run().await.is_err());
        assert_eq!(std::fs::read(&path).unwrap(), expected);
        active_append.write_all(&bytes[split..]).unwrap();
        active_append.sync_all().unwrap();
        drop(active_append);
        let mut reopened = TerminalCompactionJournal::open(&path).unwrap();
        assert_eq!(reopened.pending("session-a").unwrap(), Some(&first));
        assert_eq!(reopened.pending("session-b").unwrap(), Some(&second));
        drop(reopened);
        drop(listener);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
