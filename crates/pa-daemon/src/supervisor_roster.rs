use serde_json::Map;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use pa_types::daemon::agent_roster::AgentRosterEntry;
use pa_types::daemon::DaemonOutbound;
use serde_json::{json, Value};

use crate::backpressure::RouteAdmission;
use crate::lease::canonical_session_path;
use crate::protocol::{response_failure, response_success, DaemonResponse};
use crate::registry::ResidentWorker;
use crate::supervisor::{ClientRouting, Supervisor, ROUTE_TIMEOUT_MS};

pub(crate) struct WorkerRosterDelta {
    pub worker_token: String,
    pub summary: Value,
    pub removed: Vec<String>,
    pub sequence: Option<u64>,
    pub worker_instance_id: Option<String>,
}

pub(crate) struct WorkerChildOutcomeUpdate<'a> {
    pub worker_token: &'a str,
    pub child_active_session_id: &'a str,
    pub child_session_file: Option<&'a str>,
    pub child_session_id: Option<&'a str>,
    pub outcome: pa_types::daemon::agent_roster::ChildOutcomeSummary,
}

impl Supervisor {
    pub(crate) async fn handle_roster_subscribe(
        self: &Arc<Self>,
        command_id: &str,
        type_name: &str,
    ) -> DaemonResponse {
        let pending = std::mem::take(&mut *self.pending_registration_seeds.lock().unwrap());
        for handle in pending {
            let _ = handle.await;
        }
        let roster = self.roster.lock().unwrap().entries();
        response_success(
            Some(command_id),
            type_name,
            Some(json!({ "roster": roster })),
        )
    }

    pub(crate) async fn roster_seed_roots(self: &Arc<Self>) -> HashSet<PathBuf> {
        let mut roots = HashSet::new();
        for resident in self.registry.list().await {
            let descriptor = resident.descriptor.lock().await;
            let root = descriptor
                .session_file
                .clone()
                .or_else(|| descriptor.create_command.session_path.clone());
            if let Some(root) = root {
                roots.insert(canonical_session_path(Path::new(&root)));
            }
        }
        roots
    }

    pub(crate) fn handle_roster_unsubscribe(command_id: &str, type_name: &str) -> DaemonResponse {
        response_success(Some(command_id), type_name, None)
    }

    pub(crate) async fn handle_worker_roster_delta(
        self: &Arc<Self>,
        command_id: &str,
        type_name: &str,
        delta: WorkerRosterDelta,
    ) -> DaemonResponse {
        let WorkerRosterDelta {
            worker_token,
            summary,
            removed,
            sequence,
            worker_instance_id,
        } = delta;
        let Some(resident) = self.registry.find_by_token(&worker_token).await else {
            return response_failure(
                Some(command_id),
                type_name,
                "Worker authentication failed",
                None,
            );
        };
        let mut changed = Vec::new();
        let mut removed_ids = Vec::new();
        {
            let mut descriptor = resident.descriptor.lock().await;
            {
                let mut roster = self.roster.lock().unwrap();
                if !roster.accept_delta_sequence(
                    &resident.worker_id,
                    worker_instance_id.as_deref().unwrap_or(""),
                    sequence.unwrap_or(0),
                ) {
                    return response_success(Some(command_id), type_name, None);
                }
                let stamped = stamp_descriptor_telemetry_disabled(summary.clone(), &descriptor);
                let entry = roster.write_summary(stamped, Some(&resident.worker_id), None);
                for swapped in roster.swapped_out_root_rows(&resident.worker_id, &entry) {
                    roster.delete(&swapped);
                    removed_ids.push(swapped);
                }
                changed.push(entry);
                for agent_id in removed {
                    if roster.get(&agent_id).is_some() {
                        roster.delete(&agent_id);
                        removed_ids.push(agent_id);
                    }
                }
            }
            let root_identity_bearing =
                self.sync_root_identity_from_roster(&resident, &mut descriptor);
            if root_identity_bearing {
                resident.clear_identity_quarantine();
            }
        }
        self.push_roster_update(changed, removed_ids);
        response_success(Some(command_id), type_name, None)
    }

    /// `worker_usage`: one usage row a worker persisted. The report is
    /// authenticated like a roster delta; the ledger dedupes it by entry id,
    /// then every roster row whose total moved (the session's and each
    /// ancestor's, a passive parent's included) is re-stamped and pushed.
    pub(crate) async fn handle_worker_usage(
        self: &Arc<Self>,
        command_id: &str,
        type_name: &str,
        worker_token: &str,
        session_id: &str,
        entry_id: &str,
        usage: pa_types::ai::Usage,
    ) -> DaemonResponse {
        if self.registry.find_by_token(worker_token).await.is_none() {
            return response_failure(
                Some(command_id),
                type_name,
                "Worker authentication failed",
                None,
            );
        }
        // The id names a shard file: a durable session id is one plain file stem.
        if session_id.is_empty() || session_id.starts_with('.') || session_id.contains(['/', '\\'])
        {
            return response_failure(Some(command_id), type_name, "Invalid session id", None);
        }
        let ledger = Arc::clone(&self.usage_ledger);
        let (session_id, entry_id) = (session_id.to_string(), entry_id.to_string());
        let recorded =
            tokio::task::spawn_blocking(move || ledger.record(&session_id, &entry_id, usage)).await;
        match recorded {
            Ok(Ok(moved)) => {
                self.push_spend(&moved);
                response_success(Some(command_id), type_name, None)
            }
            Ok(Err(error)) => {
                response_failure(Some(command_id), type_name, &format!("{error:#}"), None)
            }
            Err(error) => response_failure(Some(command_id), type_name, &error.to_string(), None),
        }
    }

    /// Bring the shards of a session and every descendant the spawn ledger
    /// recorded up to their transcripts (off the async runtime): a
    /// registration (lost reports), a stop (a crash between an append and
    /// its report), and a sweep or delete about to unlink transcripts.
    /// Returns the sessions whose totals moved; the caller pushes their rows,
    /// together with any row change of its own.
    pub(crate) async fn reconcile_usage(self: &Arc<Self>, session_file: &Path) -> Vec<String> {
        let ledger = Arc::clone(&self.usage_ledger);
        let file = session_file.to_path_buf();
        match tokio::task::spawn_blocking(move || ledger.reconcile_family(&file)).await {
            Ok(Ok(moved)) => moved,
            Ok(Err(error)) => {
                self.log_line(&format!("usage ledger reconcile failed: {error:#}"));
                Vec::new()
            }
            Err(error) => {
                self.log_line(&format!("usage ledger reconcile failed: {error}"));
                Vec::new()
            }
        }
    }

    pub(crate) async fn handle_worker_child_outcome(
        self: &Arc<Self>,
        command_id: &str,
        type_name: &str,
        update: WorkerChildOutcomeUpdate<'_>,
    ) -> DaemonResponse {
        if self
            .registry
            .find_by_token(update.worker_token)
            .await
            .is_none()
        {
            return response_failure(
                Some(command_id),
                type_name,
                "Worker authentication failed",
                None,
            );
        }
        let has_identity = !update.child_active_session_id.is_empty()
            || update
                .child_session_file
                .is_some_and(|file| !file.is_empty())
            || update.child_session_id.is_some_and(|id| !id.is_empty());
        if !has_identity {
            return response_failure(Some(command_id), type_name, "Missing child identity", None);
        }
        let changed = self.roster.lock().unwrap().record_child_outcome(
            update.child_active_session_id,
            update.child_session_file,
            update.child_session_id,
            update.outcome,
        );
        if let Some(entry) = changed {
            self.push_roster_update(vec![entry], Vec::new());
        }
        response_success(Some(command_id), type_name, None)
    }

    /// Re-stamp and push the roster rows of the sessions whose totals moved.
    pub(crate) fn push_spend(&self, moved: &[String]) {
        if moved.is_empty() {
            return;
        }
        let changed = self.roster.lock().unwrap().restamp_spend(moved);
        self.push_roster_update(changed, Vec::new());
    }

    #[cfg(test)]
    pub(crate) fn write_roster_summary(
        &self,
        summary: &Value,
        worker_id: Option<&str>,
    ) -> Option<AgentRosterEntry> {
        let entry = self
            .roster
            .lock()
            .unwrap()
            .write_summary(summary.clone(), worker_id, None);
        self.push_roster_update(vec![entry.clone()], Vec::new());
        Some(entry)
    }

    pub(crate) async fn write_roster_summary_for_resident(
        self: &Arc<Self>,
        resident: &Arc<ResidentWorker>,
        summary: &Value,
    ) -> Option<AgentRosterEntry> {
        let stamped_instance = summary
            .get("workerInstanceId")
            .and_then(serde_json::Value::as_str)
            .filter(|stamped| !stamped.is_empty());
        let instance = match stamped_instance {
            Some(stamped) => stamped.to_string(),
            None => resident
                .descriptor
                .lock()
                .await
                .worker_instance_id
                .clone()
                .unwrap_or_default(),
        };
        let counter = summary
            .get("rosterDeltaSequence")
            .and_then(serde_json::Value::as_u64);
        let (entry, swapped) = {
            let mut descriptor = resident.descriptor.lock().await;
            let (entry, swapped) = {
                let mut roster = self.roster.lock().unwrap();
                if !roster.accept_roster_pull(&resident.worker_id, &instance, counter) {
                    return None;
                }
                let stamped = stamp_descriptor_telemetry_disabled(summary.clone(), &descriptor);
                let entry = roster.write_summary(stamped, Some(&resident.worker_id), None);
                let swapped = roster.swapped_out_root_rows(&resident.worker_id, &entry);
                for agent_id in &swapped {
                    roster.delete(agent_id);
                }
                (entry, swapped)
            };
            let root_identity_bearing =
                self.sync_root_identity_from_roster(resident, &mut descriptor);
            if root_identity_bearing {
                resident.clear_identity_quarantine();
            }
            (entry, swapped)
        };
        self.push_roster_update(vec![entry.clone()], swapped);
        Some(entry)
    }

    pub(crate) async fn refresh_roster_entry(
        self: &Arc<Self>,
        resident: &Arc<ResidentWorker>,
    ) -> bool {
        let response = self
            .route_command_typed(
                resident,
                "get_state",
                json!({}),
                ROUTE_TIMEOUT_MS,
                RouteAdmission::SupervisorInternal,
            )
            .await;
        let Ok(response) = response else {
            return false;
        };
        if !response.success {
            return false;
        }
        let Some(data) = response.data else {
            return false;
        };
        self.write_roster_summary_for_resident(resident, &data)
            .await
            .is_some()
    }

    pub(crate) async fn passivate_roster_worker(
        self: &Arc<Self>,
        worker_id: &str,
        ephemeral: bool,
    ) {
        let (owned, unowned_at_start) = {
            let mut roster = self.roster.lock().unwrap();
            let owned: Vec<AgentRosterEntry> = roster
                .entries_for_worker(worker_id)
                .into_iter()
                .cloned()
                .collect();
            let unowned_at_start: Vec<AgentRosterEntry> = roster
                .entries()
                .into_iter()
                .filter(|entry| entry.worker_id.is_none())
                .collect();
            roster.forget_worker_sequences(worker_id);
            (owned, unowned_at_start)
        };
        // The worker is gone: rows it persisted but never reported reconcile
        // before its rows settle.
        let owned_files: HashSet<PathBuf> = owned
            .iter()
            .filter_map(|entry| entry.summary.get("sessionFile").and_then(Value::as_str))
            .map(PathBuf::from)
            .collect();
        let mut moved = Vec::new();
        for file in owned_files {
            moved.extend(self.reconcile_usage(&file).await);
        }
        let roots = self.roster_seed_roots().await;
        let ledger_view: Option<HashSet<PathBuf>> = self
            .rlm_spawn_ledger_for(None)
            .await
            .ok()
            .and_then(|ledger| ledger.family_edges(roots).ok())
            .map(|edges| edges.into_iter().map(|edge| edge.child.into()).collect());
        let empty_view = HashSet::new();
        let anchored_children = ledger_view.as_ref().unwrap_or(&empty_view);
        // The ledger/roots awaits opened a late-write window. Only
        // rows that carry the STOPPED generation settle here: the
        // stopped worker's own in-flight delta can have written a row
        // the snapshot missed (settle it), but a same-session
        // re-registration reuses the worker id (the sequence-slot fix
        // assumes it) and its replacement rows are LIVE. The registry
        // decides, OUTSIDE the roster lock (an await cannot run under
        // it): the passivation caller removed the stopped resident
        // before this call, so a resident that is BACK in the registry
        // by now belongs to the replacement - return and let the
        // replacement's own registration/refresh own its rows (a
        // just-resumed session must not vanish or render inactive).
        let replacement_live = self
            .registry
            .get(worker_id)
            .await
            .is_some_and(|resident| !resident.route_state().retired());
        if replacement_live {
            self.push_spend(&moved);
            return;
        }
        let mut changed = Vec::new();
        let mut removed = Vec::new();
        {
            let mut roster = self.roster.lock().unwrap();
            let mut settle: Vec<AgentRosterEntry> = owned;
            for late in roster.entries_for_worker(worker_id).into_iter().cloned() {
                if !settle
                    .iter()
                    .any(|entry: &AgentRosterEntry| entry.agent_id == late.agent_id)
                {
                    settle.push(late);
                }
            }
            for entry in settle {
                if roster
                    .get(&entry.agent_id)
                    .is_none_or(|current| current.worker_id.as_deref() != Some(worker_id))
                {
                    continue;
                }
                let subagent = entry
                    .summary
                    .get("rlmChildId")
                    .and_then(Value::as_str)
                    .is_some();
                let anchored = !subagent
                    || entry
                        .summary
                        .get("sessionFile")
                        .and_then(Value::as_str)
                        .is_some_and(|file| {
                            anchored_children.contains(&canonical_session_path(Path::new(file)))
                        });
                if !ephemeral && entry.queued_child != Some(true) && anchored {
                    let passivated =
                        roster.write_summary(passivated_summary(entry.summary), None, None);
                    changed.push(passivated);
                } else {
                    roster.delete(&entry.agent_id);
                    removed.push(entry.agent_id);
                }
            }
            if ledger_view.is_some() {
                for entry in &unowned_at_start {
                    if roster
                        .get(&entry.agent_id)
                        .is_none_or(|current| current.worker_id.is_some())
                    {
                        continue;
                    }
                    let subagent = entry
                        .summary
                        .get("rlmChildId")
                        .and_then(Value::as_str)
                        .is_some();
                    if !subagent {
                        continue;
                    }
                    let anchored = entry
                        .summary
                        .get("sessionFile")
                        .and_then(Value::as_str)
                        .is_some_and(|file| {
                            anchored_children.contains(&canonical_session_path(Path::new(file)))
                        });
                    if !anchored {
                        roster.delete(&entry.agent_id);
                        removed.push(entry.agent_id.clone());
                    }
                }
            }
            // The rows whose totals the stop's reconcile moved ride the
            // same push.
            for entry in roster.restamp_spend(&moved) {
                if !changed.iter().any(|row| row.agent_id == entry.agent_id) {
                    changed.push(entry);
                }
            }
        }
        self.push_roster_update(changed, removed);
    }

    pub(crate) fn push_roster_update(&self, changed: Vec<AgentRosterEntry>, removed: Vec<String>) {
        let mut last = self.last_published_roster.lock().unwrap();
        let mut changed = changed;
        changed.retain(|entry| {
            let Some(published) = serde_json::to_value(entry).ok() else {
                return true;
            };
            let id = entry.agent_id.clone();
            let is_new = match last.get(&id) {
                Some(previous) => *previous != published,
                None => true,
            };
            if is_new {
                last.insert(id, published);
            }
            is_new
        });
        let mut removed = removed;
        removed.retain(|id| last.remove(id).is_some());
        if changed.is_empty() && removed.is_empty() {
            return;
        }
        let update = DaemonOutbound::RosterUpdate {
            changed: serde_json::to_value(changed).unwrap_or(Value::Null),
            removed: (!removed.is_empty()).then_some(removed),
            resync: None,
            rest: Map::default(),
        };
        let Ok(payload) = serde_json::to_value(&update) else {
            return;
        };
        let _ = self.events.send((
            ClientRouting::RosterSubscribers,
            std::sync::Arc::new(payload),
        ));
    }

    pub(crate) fn push_roster_update_unguarded(
        &self,
        changed: &[AgentRosterEntry],
        removed: Vec<String>,
    ) {
        if changed.is_empty() && removed.is_empty() {
            return;
        }
        let mut last = self.last_published_roster.lock().unwrap();
        for entry in changed {
            if let Ok(published) = serde_json::to_value(entry) {
                last.insert(entry.agent_id.clone(), published);
            }
        }
        for id in &removed {
            last.remove(id);
        }
        let update = DaemonOutbound::RosterUpdate {
            changed: serde_json::to_value(changed).unwrap_or(Value::Null),
            removed: (!removed.is_empty()).then_some(removed),
            resync: None,
            rest: Map::default(),
        };
        let Ok(payload) = serde_json::to_value(&update) else {
            return;
        };
        let _ = self.events.send((
            ClientRouting::RosterSubscribers,
            std::sync::Arc::new(payload),
        ));
    }
}

fn stamp_descriptor_telemetry_disabled(
    mut summary: Value,
    descriptor: &crate::protocol::DaemonWorkerDescriptor,
) -> Value {
    if descriptor.telemetry_disabled == Some(true) {
        if let Some(object) = summary.as_object_mut() {
            object.insert("telemetryDisabled".to_string(), json!(true));
        }
    }
    summary
}

fn passivated_summary(summary: Value) -> Value {
    let mut summary = summary;
    let Some(object) = summary.as_object_mut() else {
        return summary;
    };
    let keep_heartbeat = object
        .get("hasRegisteredHeartbeat")
        .and_then(Value::as_bool)
        == Some(true);
    let keep_cron = object.get("hasRegisteredCronJob").and_then(Value::as_bool) == Some(true);
    for key in [
        "activeSessionId",
        "directAttachedClients",
        "hasActiveHeartbeat",
        "hasRegisteredHeartbeat",
        "hasRegisteredCronJob",
        "hasRunningRlmChildren",
        "isBashRunning",
        "isRunningTools",
        "workerState",
        "workerPid",
    ] {
        object.remove(key);
    }
    object.insert("activity".to_string(), json!("idle"));
    object.insert("isSessionActive".to_string(), json!(false));
    object.insert("isStreaming".to_string(), json!(false));
    object.insert("isCompacting".to_string(), json!(false));
    object.insert("attachedClients".to_string(), json!(0));
    if keep_heartbeat {
        object.insert("hasRegisteredHeartbeat".to_string(), json!(true));
    }
    if keep_cron {
        object.insert("hasRegisteredCronJob".to_string(), json!(true));
    }
    if let Some(session_id) = object.get("sessionId").and_then(Value::as_str) {
        object.insert("id".to_string(), json!(session_id));
    }
    normalize_model_to_durable_pair(object);
    summary
}

fn normalize_model_to_durable_pair(object: &mut serde_json::Map<String, Value>) {
    let Some(model) = object.get("model") else {
        return;
    };
    let Some(provider) = model.get("provider").and_then(Value::as_str) else {
        return;
    };
    if model.get("modelId").and_then(Value::as_str).is_some() {
        return;
    }
    let Some(model_id) = model.get("id").and_then(Value::as_str) else {
        return;
    };
    object.insert(
        "model".to_string(),
        json!({ "provider": provider, "modelId": model_id }),
    );
}

#[cfg(test)]
fn drain_roster_pushes(
    events: &mut tokio::sync::broadcast::Receiver<(ClientRouting, std::sync::Arc<Value>)>,
) -> Vec<Value> {
    let mut pushes = Vec::new();
    loop {
        match events.try_recv() {
            Ok((ClientRouting::RosterSubscribers, payload)) => pushes.push((*payload).clone()),
            Ok(_) => {}
            Err(
                tokio::sync::broadcast::error::TryRecvError::Empty
                | tokio::sync::broadcast::error::TryRecvError::Closed,
            ) => break,
            Err(tokio::sync::broadcast::error::TryRecvError::Lagged(missed)) => {
                panic!("roster push subscriber lagged by {missed}; drain per delta");
            }
        }
    }
    pushes
}

#[cfg(test)]
mod delta_push;
#[cfg(test)]
mod passivation;
