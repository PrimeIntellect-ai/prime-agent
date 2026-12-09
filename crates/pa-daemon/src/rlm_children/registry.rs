use std::path::{Path, PathBuf};

use super::retirement::{FinishStep, Retirement, RetirementEvent, RetirementIntent};
use super::run_state::{RunEvent, RunState, RunVerdict};
use super::{
    bail, json, rlm_child_label, Arc, ChildCloseReason, ChildRecord, Context, DaemonCommand,
    DeletedChild, Map, Mutex, Result, SupervisorChildSessionsInner, KILL_TIMEOUT_MS,
};

use pa_core::session_engine::semantic_edges::ChildCancelledReason;

fn unknown_session(error: &anyhow::Error) -> Option<()> {
    error.chain().find_map(|cause| {
        cause
            .to_string()
            .starts_with("Unknown active session:")
            .then_some(())
    })
}

impl SupervisorChildSessionsInner {
    pub(super) fn remember_deleted_child(&self, record: &ChildRecord) {
        let deleted = DeletedChild {
            rlm_child_id: record.rlm_child_id.clone(),
            active_session_id: record.active_session_id.clone(),
            session_id: record.session_id.clone(),
            session_name: record.session_name.clone(),
            session_dir: record.session_dir.clone(),
            started_at_ms: record.started_at_ms,
            status: record.roster_status(),
            factory: record.factory,
            answer_preview: record.answer_preview.clone(),
            error: record
                .run
                .error()
                .unwrap_or("Deleted by parent orchestrator")
                .to_string(),
        };
        self.deleted_children
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(deleted.rlm_child_id.clone(), deleted);
    }

    pub(super) async fn cancel_child_run(&self, child_id: &str) -> bool {
        let children = self.children.lock().await.clone();
        for record in &children {
            let claim = {
                let mut record = record.lock().await;
                // A fruitless match keeps walking: child ids are only
                // mkdir-unique among siblings, so a colliding live run
                // elsewhere must stay reachable.
                let claimed = record.rlm_child_id == child_id
                    && record.run.apply(RunEvent::Cancel {
                        reason: Some("Cancelled by user".to_string()),
                    });
                claimed.then(|| {
                    // The no-reply terminal notice is suppressed for a
                    // cancelled run; a settle watcher that already claimed
                    // it keeps its claim.
                    let notice_was_delivered = record.notice_delivered;
                    record.notice_delivered = true;
                    (notice_was_delivered, record.active_session_id.clone())
                })
            };
            let Some((notice_was_delivered, active_session_id)) = claim else {
                continue;
            };
            self.emit_child_update(record).await;
            let abort = DaemonCommand::Abort {
                id: None,
                active_session_id: active_session_id.clone(),
                scope: None,
                rest: Map::default(),
            };
            let abort_result = self
                .command(&abort, KILL_TIMEOUT_MS)
                .await
                .with_context(|| format!("abort RLM child session {active_session_id}"));
            let cancelled_confirmed = abort_result.is_ok()
                || abort_result
                    .as_ref()
                    .err()
                    .is_some_and(|error| unknown_session(error).is_some());
            if cancelled_confirmed {
                self.record_child_cancelled(record, ChildCancelledReason::UserCancel)
                    .await;
            } else {
                let mut row = record.lock().await;
                row.run.apply(RunEvent::CancelRefused);
                row.notice_delivered = notice_was_delivered;
                drop(row);
                self.emit_child_update(record).await;
                return false;
            }
            self.deliver_refine_outcome(record).await;
            self.fire_settle_hook(record).await;
            self.retire_refine_child_record(record).await;
            return true;
        }
        false
    }

    pub(super) async fn retire_refine_child_record(&self, record: &Arc<Mutex<ChildRecord>>) {
        let rlm_child_id = {
            let record = record.lock().await;
            if !record.refine_child {
                return;
            }
            record.rlm_child_id.clone()
        };
        if let Err(error) = self.delete_inactive_subagent(&rlm_child_id).await {
            eprintln!("pa-daemon: the refinement child {rlm_child_id} never retired: {error:#}");
        }
    }

    pub(super) async fn delete_inactive_subagent(&self, child_id: &str) -> Result<&'static str> {
        let children = self.children.lock().await.clone();
        for record in &children {
            let matched = record.lock().await.rlm_child_id == child_id;
            if !matched {
                continue;
            }
            let rename_lock = record.lock().await.rename_lock.clone();
            let _guard = rename_lock.lock().await;
            let already_terminated = record.lock().await.retirement.intent().is_some();
            if !self
                .children
                .lock()
                .await
                .iter()
                .any(|held| Arc::ptr_eq(held, record))
            {
                continue;
            }
            if !already_terminated {
                self.refresh_record(record).await;
            }
            let (running, active_session_id) = {
                let record = record.lock().await;
                (record.run.is_running(), record.active_session_id.clone())
            };
            if running && !already_terminated {
                return Ok("running");
            }
            if !already_terminated {
                let command = DaemonCommand::Kill {
                    id: None,
                    active_session_id: active_session_id.clone(),
                    rest: serde_json::Map::from_iter([
                        ("rlmLedgerDelete".to_string(), json!("user")),
                        ("rlmChildId".to_string(), json!(child_id)),
                    ]),
                };
                self.command(&command, KILL_TIMEOUT_MS)
                    .await
                    .with_context(|| format!("kill RLM child \"{child_id}\""))?;
                record
                    .lock()
                    .await
                    .retirement
                    .apply(RetirementEvent::KillConfirmed(RetirementIntent::Delete {
                        was_running: false,
                    }));
            }
            self.finish_retirement(record).await;
            return Ok("deleted");
        }
        if self
            .deleted_children
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(child_id)
        {
            Ok("deleted")
        } else {
            Ok("not_found")
        }
    }

    pub(super) async fn close_children_inner(&self, reason: ChildCloseReason) -> Result<()> {
        let children = self.children.lock().await.clone();
        let mut close_error = None;
        for record in &children {
            let rename_lock = record.lock().await.rename_lock.clone();
            let _guard = rename_lock.lock().await;
            if !self
                .children
                .lock()
                .await
                .iter()
                .any(|held| Arc::ptr_eq(held, record))
            {
                continue;
            }
            if record.lock().await.retirement.intent().is_none() {
                {
                    let mut record = record.lock().await;
                    record.retirement.apply(RetirementEvent::BeginClose);
                    record.notice_delivered = true;
                }
                let (active_session_id, was_running) = {
                    let mut record = record.lock().await;
                    let was_running = record.run.apply(RunEvent::Cancel { reason: None });
                    (record.active_session_id.clone(), was_running)
                };
                if let Err(error) = self.kill_child(&active_session_id, reason).await {
                    if unknown_session(&error).is_none() {
                        if was_running {
                            record.lock().await.run.apply(RunEvent::CancelRefused);
                        }
                        close_error.get_or_insert(error);
                        continue;
                    }
                }
                if was_running && matches!(reason, ChildCloseReason::Killed) {
                    self.record_child_cancelled(record, ChildCancelledReason::CloseKilled)
                        .await;
                }
                record
                    .lock()
                    .await
                    .retirement
                    .apply(RetirementEvent::KillConfirmed(RetirementIntent::Close));
            }
            self.finish_retirement(record).await;
        }
        self.refresh_running().await;
        self.settle_notify.notify_waiters();
        match close_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    pub(super) async fn finish_retirement(&self, record: &Arc<Mutex<ChildRecord>>) {
        let intent = {
            let row = record.lock().await;
            if row.retirement.finished() {
                return;
            }
            row.retirement
                .intent()
                .expect("confirmed retirement receipt")
        };
        let deleted = matches!(intent, RetirementIntent::Delete { .. });
        let cancelled_by_delete = matches!(intent, RetirementIntent::Delete { was_running: true });
        let child_id = {
            let mut row = record.lock().await;
            match intent {
                RetirementIntent::Delete { was_running } => {
                    if was_running {
                        row.run.apply(RunEvent::DeleteCancel);
                    }
                    self.remember_deleted_child(&row);
                }
                RetirementIntent::Close => {
                    row.notice_delivered = true;
                }
            }
            row.rlm_child_id.clone()
        };
        if cancelled_by_delete {
            self.record_child_cancelled(record, ChildCancelledReason::ParentDelete)
                .await;
        }
        if deleted {
            let sink = self
                .child_update_sink
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            let row = {
                let mut row = record.lock().await;
                if row
                    .retirement
                    .apply(RetirementEvent::Claim(FinishStep::RosterEmitted))
                {
                    Some(if cancelled_by_delete {
                        row.snapshot_value()
                    } else {
                        json!({
                            "id": row.rlm_child_id, "activeSessionId": row.active_session_id,
                            "sessionName": row.session_name, "label": row.session_name,
                            "status": "cancelled", "sessionDir": row.session_dir,
                            "error": "Deleted by parent orchestrator"
                        })
                    })
                } else {
                    None
                }
            };
            if let (Some(sink), Some(row)) = (sink, row) {
                sink(row);
            }
        }
        self.children
            .lock()
            .await
            .retain(|held| !Arc::ptr_eq(held, record));
        if deleted {
            let notify = self
                .delete_notifier
                .lock()
                .expect("delete notifier lock")
                .clone();
            let claimed = record
                .lock()
                .await
                .retirement
                .apply(RetirementEvent::Claim(FinishStep::Notified));
            if let Some(notify) = notify.filter(|_| claimed) {
                notify(&child_id);
            }
            let notice = {
                let mut row = record.lock().await;
                let claimed = cancelled_by_delete && !row.notice_delivered;
                row.notice_delivered = true;
                claimed.then(|| super::RlmChildTerminalNotice::Cancelled {
                    child_id: row.rlm_child_id.clone(),
                    session_name: row.session_name.clone(),
                    reason: Some("Deleted by parent orchestrator".into()),
                })
            };
            if let Some(notice) = notice {
                self.deliver_terminal_notice(
                    record,
                    super::create_rlm_child_terminal_notice(&notice, super::now_ms()),
                )
                .await;
            }
        }
        self.refresh_running().await;
        let notify_hook = {
            let mut row = record.lock().await;
            row.run.apply(RunEvent::Funnel);
            row.retirement
                .apply(RetirementEvent::Claim(FinishStep::Finished));
            deleted
        };
        self.settle_notify.notify_waiters();
        if notify_hook {
            let hook = self
                .settle_hook
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if let Some(hook) = hook {
                std::thread::spawn(move || hook());
            }
        }
    }

    pub(super) async fn resolve_record(
        &self,
        target: &str,
        miss_kind: &str,
    ) -> Result<Arc<Mutex<ChildRecord>>> {
        let children = self.children.lock().await;
        let mut matches: Vec<Arc<Mutex<ChildRecord>>> = Vec::new();
        for record in children.iter() {
            if record.lock().await.matches(target) {
                matches.push(Arc::clone(record));
            }
        }
        match matches.len() {
            0 => bail!(
                "No direct RLM {miss_kind} matches \"{target}\" in the current parent session"
            ),
            1 => Ok(Arc::clone(matches.first().expect("one match"))),
            _ => bail!(
                "RLM {miss_kind} selector \"{target}\" is ambiguous in the current parent session"
            ),
        }
    }

    /// Rebuild the children registry from the spawn ledger (TS
    /// `listPassiveRlmSubagents`): a restarted parent worker lists its
    /// non-deleted ledger children again, addressed by their durable
    /// session ids. Every reseeded row is settled (nothing is owed).
    pub(super) async fn reseed_from_ledger(&self) {
        let Some(parent_file) = self
            .identity
            .lock()
            .expect("identity lock")
            .session_file
            .clone()
        else {
            return;
        };
        let agent_dir = self.agent_dir.clone();
        let supervisor_socket = self.link.socket_path().clone();
        let parent_file_read = parent_file.clone();
        let records = tokio::task::spawn_blocking(move || {
            ledger_child_records(&agent_dir, &supervisor_socket, Path::new(&parent_file_read))
        })
        .await
        .unwrap_or_default();
        let mut children = self.children.lock().await;
        if self
            .identity
            .lock()
            .expect("identity lock")
            .session_file
            .as_deref()
            != Some(parent_file.as_str())
        {
            return;
        }
        children.extend(
            records
                .into_iter()
                .map(|record| Arc::new(Mutex::new(record))),
        );
    }
}

fn ledger_child_records(
    agent_dir: &Path,
    supervisor_socket: &Path,
    parent_file: &Path,
) -> Vec<ChildRecord> {
    let Some(sessions_dir) = crate::descriptor::load_supervisor_config(
        &crate::descriptor::descriptor_dir(agent_dir, supervisor_socket)
            .join(crate::descriptor::SUPERVISOR_CONFIG_FILE_NAME),
        supervisor_socket,
    )
    .and_then(|config| config.default_session_dir) else {
        return Vec::new();
    };
    let ledger =
        crate::rlm_ledger::RlmSpawnLedger::new(agent_dir, Path::new(&sessions_dir), |_| {});
    let edges = ledger
        .live_edges_of_parent(parent_file)
        .unwrap_or_else(|error| {
            eprintln!("pa-daemon: RLM ledger reseed skipped: {error:#}");
            Vec::new()
        });
    let mut records = Vec::new();
    for edge in edges {
        let child = PathBuf::from(&edge.child);
        let session_id = child
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned());
        let display = child
            .parent()
            .and_then(crate::rlm_ledger::read_rlm_subagent_display)
            .filter(|display| display.child_id == edge.child_id);
        records.push(ChildRecord {
            rlm_child_id: edge.child_id,
            session_name: edge.name,
            active_session_id: session_id.clone().unwrap_or_default(),
            session_id,
            session_dir: child
                .parent()
                .map(|dir| dir.to_string_lossy().into_owned())
                .unwrap_or_default(),
            model: display
                .as_ref()
                .and_then(|display| display.model.as_ref())
                .and_then(|model| {
                    Some(format!(
                        "{}/{}",
                        model.get("provider")?.as_str()?,
                        model.get("modelId")?.as_str()?
                    ))
                })
                .unwrap_or_default(),
            label: rlm_child_label(
                display
                    .as_ref()
                    .and_then(|display| display.prompt.as_deref())
                    .unwrap_or_default(),
            ),
            started_at_ms: display.as_ref().map_or_else(
                || {
                    std::fs::metadata(&child)
                        .ok()
                        .and_then(|metadata| metadata.created().ok())
                        .and_then(|created| created.duration_since(std::time::UNIX_EPOCH).ok())
                        .map_or(0, |duration| duration.as_millis() as u64)
                },
                |display| display.created_at,
            ),
            decision_child: edge.decision_child,
            run: RunState::reseeded(
                if display
                    .as_ref()
                    .is_some_and(|display| display.status == "running" && !edge.decision_child)
                {
                    RunVerdict::Error(None)
                } else {
                    RunVerdict::Done
                },
            ),
            answer_preview: None,
            answer_text: None,
            answer_captured: false,
            replied_since_task: false,
            progress_note: None,
            tool_use_count: None,
            input_tokens: None,
            output_tokens: None,
            cost_usd: None,
            live_observation: None,
            direct_observation: Arc::new(Mutex::new(())),
            notice_delivered: true,
            factory: edge.factory.is_some(),
            factory_task_busy: None,
            refine_child: false,
            retirement: Retirement::live(),
            session_file: Some(edge.child),
            last_emitted_status: None,
            last_published_outcome: None,
            outcome_publish_lock: std::sync::Arc::new(tokio::sync::Mutex::new(())),
            rename_lock: std::sync::Arc::new(tokio::sync::Mutex::new(())),
        });
    }
    records
}
