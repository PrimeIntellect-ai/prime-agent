use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use serde_json::{json, Map, Value};

use pa_core::cron::store::{AgentCronJobStore, HeartbeatManagementAction};
use pa_core::cron::{is_heartbeat_cron_job, AgentCronJob, JobStatus};
use pa_types::daemon::DaemonCommand;

use crate::backpressure::RouteAdmission;
use crate::protocol::{
    command_type_name, response_failure, response_line, response_success, DaemonResponse,
};
use crate::registry::{canonical_session_file_string, ResidentWorker};
use crate::scheduled_jobs::session_artifact_dir;
use crate::session_store::read_session_info;
use crate::supervisor::{client_command_payload, Supervisor};

const CATALOG_FORWARD_TIMEOUT_MS: u64 = 5000;

#[derive(Clone)]
pub(crate) struct PassiveJob {
    pub(crate) job: AgentCronJob,
    pub(crate) info: crate::session_store::SessionInfo,
    canonical_session_file: String,
}

pub(crate) struct PassiveCatalogSnapshot {
    pub(crate) rows: Vec<PassiveJob>,
    pub(crate) scanned_at: std::time::Instant,
}

const PASSIVE_CATALOG_REFRESH_MS: u64 = 5_000;

fn sort_cron_jobs(jobs: &mut [AgentCronJob]) {
    jobs.sort_by(
        |left, right| match (&left.next_run_at, &right.next_run_at) {
            (Some(left), Some(right)) => left.cmp(right),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => std::cmp::Ordering::Equal,
        },
    );
}

fn heartbeat_manage_action(action: &Value) -> HeartbeatManagementAction {
    match action.as_str() {
        Some("pause") => HeartbeatManagementAction::Pause,
        Some("stop") => HeartbeatManagementAction::Stop,
        _ => HeartbeatManagementAction::Resume,
    }
}

impl Supervisor {
    async fn collect_passive_scheduled_jobs(&self, include_inactive: bool) -> Vec<PassiveJob> {
        let resident_files = self.registry.session_files().await;
        let agent_dir = self.options.agent_dir.clone();
        let scan = tokio::task::spawn_blocking(move || {
            let resident_files: HashSet<String> = resident_files
                .iter()
                .map(|file| canonical_session_file_string(file))
                .collect();
            let candidates = Self::scan_passive_candidates(&agent_dir, include_inactive);
            (resident_files, candidates)
        });
        let (resident_files, candidates) = scan.await.unwrap();
        self.classify_passive_candidates(candidates, &resident_files)
            .await
    }

    fn scan_passive_candidates(agent_dir: &Path, include_inactive: bool) -> Vec<PassiveJob> {
        let mut out = Vec::new();
        for job in crate::update_roster::scan_scheduled_jobs(agent_dir) {
            if !include_inactive && !matches!(job.status, JobStatus::Active | JobStatus::Paused) {
                continue;
            }
            let session_file = Path::new(&job.session_file);
            if !session_file.is_file() {
                continue;
            }
            let Some(info) = read_session_info(session_file) else {
                continue;
            };
            if info.state.as_deref() != Some("active") {
                continue;
            }
            let canonical_file = canonical_session_file_string(&job.session_file);
            out.push(PassiveJob {
                job,
                info,
                canonical_session_file: canonical_file,
            });
        }
        out
    }

    async fn classify_passive_candidates(
        &self,
        candidates: Vec<PassiveJob>,
        resident_files: &HashSet<String>,
    ) -> Vec<PassiveJob> {
        let mut out = Vec::new();
        for passive in candidates {
            if resident_files.contains(&passive.canonical_session_file)
                || self
                    .registry
                    .owns_session_file_path(
                        &passive.job.session_file,
                        &passive.canonical_session_file,
                    )
                    .await
            {
                continue;
            }
            out.push(passive);
        }
        out
    }

    pub(crate) async fn passive_catalog_rows(
        self: &Arc<Self>,
        include_inactive: bool,
    ) -> Vec<PassiveJob> {
        {
            let snapshot = self.passive_catalog.lock().unwrap();
            if let Some(snapshot) = snapshot.as_ref() {
                if snapshot.scanned_at.elapsed()
                    >= std::time::Duration::from_millis(PASSIVE_CATALOG_REFRESH_MS)
                    && !self.shutting_down.load(Ordering::SeqCst)
                {
                    self.spawn_shared_passive_scan();
                }
                return Self::filter_passive_rows_with(include_inactive, &snapshot.rows);
            }
        }
        let rows = self.shared_passive_scan().await;
        Self::filter_passive_rows_with(include_inactive, &rows)
    }

    fn filter_cron_rows(include_inactive: bool, jobs: Vec<AgentCronJob>) -> Vec<AgentCronJob> {
        if include_inactive {
            return jobs;
        }
        jobs.into_iter()
            .filter(|job| matches!(job.status, JobStatus::Active | JobStatus::Paused))
            .collect()
    }

    fn filter_passive_rows_with(include_inactive: bool, rows: &[PassiveJob]) -> Vec<PassiveJob> {
        if include_inactive {
            return rows.to_vec();
        }
        rows.iter()
            .filter(|passive| matches!(passive.job.status, JobStatus::Active | JobStatus::Paused))
            .cloned()
            .collect()
    }

    async fn shared_passive_scan(self: &Arc<Self>) -> Vec<PassiveJob> {
        let _gate = self.passive_scan_gate.lock().await;
        let still_fresh = self
            .passive_catalog
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|snapshot| {
                snapshot.scanned_at.elapsed()
                    < std::time::Duration::from_millis(PASSIVE_CATALOG_REFRESH_MS)
            });
        if still_fresh {
            if let Some(snapshot) = self.passive_catalog.lock().unwrap().as_ref() {
                return snapshot.rows.clone();
            }
        }
        let epoch = self.passive_catalog_epoch.fetch_add(1, Ordering::SeqCst) + 1;
        let rows = self.collect_passive_scheduled_jobs(true).await;
        {
            let mut snapshot = self.passive_catalog.lock().unwrap();
            if self.passive_catalog_epoch.load(Ordering::SeqCst) == epoch {
                *snapshot = Some(PassiveCatalogSnapshot {
                    rows: rows.clone(),
                    scanned_at: std::time::Instant::now(),
                });
            }
        }
        rows
    }

    fn spawn_shared_passive_scan(self: &Arc<Self>) {
        if self.passive_scan_pending.swap(true, Ordering::SeqCst) {
            return;
        }
        let supervisor = Arc::clone(self);
        tokio::spawn(async move {
            let _ = supervisor.shared_passive_scan().await;
            supervisor
                .passive_scan_pending
                .store(false, Ordering::SeqCst);
        });
    }

    pub(crate) fn spawn_passive_catalog_warmup(self: &Arc<Self>) {
        let supervisor = Arc::clone(self);
        tokio::spawn(async move {
            let _ = supervisor.shared_passive_scan().await;
        });
    }

    pub(crate) async fn wait_for_adoption_signal(signal: &mut tokio::sync::watch::Receiver<bool>) {
        loop {
            if *signal.borrow() {
                return;
            }
            if signal.changed().await.is_err() {
                return;
            }
        }
    }

    pub(crate) fn invalidate_passive_catalog(&self) {
        self.passive_catalog_epoch.fetch_add(1, Ordering::SeqCst);
        *self.passive_catalog.lock().unwrap() = None;
    }

    fn passive_job_store(info: &crate::session_store::SessionInfo) -> AgentCronJobStore {
        let store = AgentCronJobStore::for_session_artifacts();
        if let Some(dir) = session_artifact_dir(&info.path, &info.id) {
            store.register_session_artifact(&info.id, &dir);
        }
        store
    }

    /// Every daemon-owned scheduled-job mutation and a worker-residency change lands
    /// here: the passive snapshot drops (claiming its epoch), and every connected
    /// client re-reads the catalog (keeps a session-scoped view fresh too).
    pub(crate) fn broadcast_heartbeats_changed(&self) {
        self.invalidate_passive_catalog();
        let _ = self.events.send((
            crate::supervisor::ClientRouting::Broadcast,
            std::sync::Arc::new(json!({ "type": "heartbeats_changed" })),
        ));
    }

    /// Forward one command to a resident with the catalog timeout.
    pub(crate) async fn forward_with_catalog_timeout(
        &self,
        resident: &Arc<ResidentWorker>,
        command: &DaemonCommand,
        client_id: &str,
    ) -> DaemonResponse {
        match client_command_payload(command, client_id) {
            Ok((command_type, payload)) => {
                match self
                    .route_command_typed(
                        resident,
                        command_type,
                        payload,
                        CATALOG_FORWARD_TIMEOUT_MS,
                        RouteAdmission::ClientRequest,
                    )
                    .await
                {
                    Ok(response) => response,
                    Err(error) => response_failure(None, command_type, &error.to_string(), None),
                }
            }
            Err(error) => {
                response_failure(None, command_type_name(command), &error.to_string(), None)
            }
        }
    }

    pub(crate) async fn handle_cron_list_catalog(
        self: &Arc<Self>,
        command: &DaemonCommand,
        client_id: &str,
        command_id: &str,
        type_name: &str,
    ) -> (Vec<Value>, bool) {
        let include_inactive = match command {
            DaemonCommand::CronList {
                include_inactive, ..
            } => *include_inactive == Some(true),
            _ => false,
        };
        let mut jobs: Vec<AgentCronJob> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let listing_command = DaemonCommand::CronList {
            id: None,
            active_session_id: None,
            include_inactive: Some(true),
            rest: Map::default(),
        };
        for resident in self.live_workers_in_creation_order().await {
            let generation = resident
                .heartbeat_snapshot_generation
                .load(Ordering::Relaxed);
            let served_slice = {
                let snapshot = resident.cron_snapshot.lock().await;
                snapshot
                    .as_ref()
                    .filter(|snapshot| {
                        snapshot.generation
                            == resident
                                .heartbeat_snapshot_generation
                                .load(Ordering::Relaxed)
                    })
                    .map(|snapshot| snapshot.jobs.clone())
            };
            let worker_jobs: Option<Vec<AgentCronJob>> = if let Some(jobs) = served_slice {
                Some(jobs)
            } else {
                let response = self
                    .forward_with_catalog_timeout(&resident, &listing_command, client_id)
                    .await;
                if response.success {
                    let list = response
                        .data
                        .as_ref()
                        .and_then(|data| data.get("jobs"))
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    let mut parsed = Vec::new();
                    for job in list {
                        let Ok(job) = serde_json::from_value::<AgentCronJob>(job) else {
                            continue;
                        };
                        parsed.push(job);
                    }
                    resident
                        .store_cron_snapshot(parsed.clone(), generation)
                        .await;
                    Some(parsed)
                } else {
                    self.log_line(&format!(
                        "Could not list scheduled jobs from a worker: {}",
                        response.error.unwrap_or_default()
                    ));
                    None
                }
            };
            let worker_jobs =
                worker_jobs.map(|jobs| Self::filter_cron_rows(include_inactive, jobs));
            for job in worker_jobs.unwrap_or_default() {
                if seen.insert(job.id.clone()) {
                    jobs.push(job);
                }
            }
        }
        for passive in self.passive_catalog_rows(include_inactive).await {
            if seen.insert(passive.job.id.clone()) {
                jobs.push(passive.job);
            }
        }
        sort_cron_jobs(&mut jobs);
        let jobs: Vec<Value> = jobs
            .into_iter()
            .map(|job| serde_json::to_value(&job).unwrap_or(Value::Null))
            .collect();
        (
            vec![response_line(&response_success(
                Some(command_id),
                type_name,
                Some(json!({ "jobs": jobs })),
            ))],
            false,
        )
    }

    pub(crate) async fn handle_heartbeats_list_catalog(
        self: &Arc<Self>,
        command: &DaemonCommand,
        client_id: &str,
        command_id: &str,
        type_name: &str,
    ) -> (Vec<Value>, bool) {
        let mut heartbeats: Vec<Value> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let mut failed: Option<DaemonResponse> = None;
        for resident in self.live_workers_in_creation_order().await {
            let generation = resident
                .heartbeat_snapshot_generation
                .load(Ordering::Relaxed);
            let served_slice = {
                let snapshot = resident.heartbeat_snapshot.lock().await;
                snapshot
                    .as_ref()
                    .filter(|snapshot| {
                        snapshot.generation
                            == resident
                                .heartbeat_snapshot_generation
                                .load(Ordering::Relaxed)
                    })
                    .map(|snapshot| snapshot.rows.clone())
            };
            let list = if let Some(rows) = served_slice {
                rows
            } else {
                let response = self
                    .forward_with_catalog_timeout(&resident, command, client_id)
                    .await;
                let list = if response.success {
                    Some(
                        response
                            .data
                            .as_ref()
                            .and_then(|data| data.get("heartbeats"))
                            .and_then(Value::as_array)
                            .cloned()
                            .unwrap_or_default(),
                    )
                } else {
                    self.log_line(&format!(
                        "Could not list heartbeats from a worker: {}",
                        response.error.clone().unwrap_or_default()
                    ));
                    None
                };
                if let Some(list) = list {
                    list
                } else {
                    let snapshot = resident.heartbeat_snapshot.lock().await;
                    if let Some(snapshot) = snapshot.as_ref().filter(|snapshot| {
                        snapshot.generation
                            == resident
                                .heartbeat_snapshot_generation
                                .load(Ordering::Relaxed)
                    }) {
                        snapshot.rows.clone()
                    } else {
                        failed.get_or_insert(response);
                        continue;
                    }
                }
            };
            resident
                .store_heartbeat_snapshot(list.clone(), generation)
                .await;
            for heartbeat in list {
                let Some(id) = heartbeat
                    .get("job")
                    .and_then(|job| job.get("id"))
                    .and_then(Value::as_str)
                    .map(str::to_string)
                else {
                    continue;
                };
                if seen.insert(id) {
                    heartbeats.push(heartbeat);
                }
            }
        }
        if let Some(mut response) = failed {
            response.id = Some(command_id.to_string());
            return (vec![response_line(&response)], false);
        }
        for passive in self.passive_catalog_rows(false).await {
            if !is_heartbeat_cron_job(&passive.job) || !seen.insert(passive.job.id.clone()) {
                continue;
            }
            let mut heartbeat = json!({
                "job": serde_json::to_value(&passive.job).unwrap_or(Value::Null),
            });
            if let Some(name) = passive.info.name.as_deref() {
                heartbeat["sessionName"] = json!(name);
            }
            if !passive.info.first_message.is_empty() {
                heartbeat["firstMessage"] = json!(passive.info.first_message);
            }
            heartbeats.push(heartbeat);
        }
        (
            vec![response_line(&response_success(
                Some(command_id),
                type_name,
                Some(json!({ "heartbeats": heartbeats })),
            ))],
            false,
        )
    }

    pub(crate) async fn handle_heartbeat_manage_catalog(
        self: &Arc<Self>,
        command: &DaemonCommand,
        client_id: &str,
        attached: &Arc<crate::supervisor::subscribers::ClientSubscriptions>,
        command_id: &str,
        type_name: &str,
    ) -> (Vec<Value>, bool) {
        let DaemonCommand::HeartbeatManage {
            active_session_id,
            job_id,
            action,
            ..
        } = command
        else {
            return (
                vec![response_line(&response_failure(
                    Some(command_id),
                    type_name,
                    "invalid command",
                    None,
                ))],
                false,
            );
        };
        let passive = self
            .collect_passive_scheduled_jobs(false)
            .await
            .into_iter()
            .find(|passive| {
                passive.job.id == *job_id && passive.job.active_session_id == *active_session_id
            });
        if let Some(passive) = passive {
            let owned_elsewhere = self
                .registry
                .owns_session_file_path(&passive.job.session_file, &passive.canonical_session_file)
                .await;
            if !owned_elsewhere {
                let store = Self::passive_job_store(&passive.info);
                match store.manage_heartbeat(
                    active_session_id,
                    job_id,
                    heartbeat_manage_action(action),
                    crate::util::now_ms(),
                ) {
                    Ok(Some(heartbeat)) => {
                        self.broadcast_heartbeats_changed();
                        return (
                            vec![response_line(&response_success(
                                Some(command_id),
                                type_name,
                                Some(json!({
                                    "heartbeat": serde_json::to_value(&heartbeat)
                                        .unwrap_or(Value::Null),
                                })),
                            ))],
                            false,
                        );
                    }
                    Ok(None) => {}
                    Err(error) => {
                        return (
                            vec![response_line(&response_failure(
                                Some(command_id),
                                type_name,
                                &error.to_string(),
                                None,
                            ))],
                            false,
                        );
                    }
                }
            }
        }
        self.route_client_command(
            command,
            client_id,
            attached,
            command_id.to_string(),
            type_name.to_string(),
            None,
        )
        .await
    }

    pub(crate) async fn handle_cron_add_catalog(
        self: &Arc<Self>,
        command: &DaemonCommand,
        client_id: &str,
        attached: &Arc<crate::supervisor::subscribers::ClientSubscriptions>,
        command_id: &str,
        type_name: &str,
    ) -> (Vec<Value>, bool) {
        self.route_scheduled_add(command, client_id, attached, command_id, type_name)
            .await
    }

    pub(crate) async fn handle_heartbeat_set_catalog(
        self: &Arc<Self>,
        command: &DaemonCommand,
        client_id: &str,
        attached: &Arc<crate::supervisor::subscribers::ClientSubscriptions>,
        command_id: &str,
        type_name: &str,
    ) -> (Vec<Value>, bool) {
        self.route_scheduled_add(command, client_id, attached, command_id, type_name)
            .await
    }

    async fn route_scheduled_add(
        self: &Arc<Self>,
        command: &DaemonCommand,
        client_id: &str,
        attached: &Arc<crate::supervisor::subscribers::ClientSubscriptions>,
        command_id: &str,
        type_name: &str,
    ) -> (Vec<Value>, bool) {
        let promote = matches!(
            command,
            DaemonCommand::CronAdd {
                promote_owned_session: Some(true),
                ..
            } | DaemonCommand::HeartbeatSet {
                promote_owned_session: Some(true),
                ..
            }
        );
        let outcome = self
            .route_client_command(
                command,
                client_id,
                attached,
                command_id.to_string(),
                type_name.to_string(),
                None,
            )
            .await;
        if !promote {
            return outcome;
        }
        let succeeded = outcome
            .0
            .first()
            .is_some_and(|line| line.get("success").and_then(Value::as_bool) == Some(true));
        if !succeeded {
            return outcome;
        }
        let selector = crate::protocol::command_active_session_id(command)
            .map(str::to_string)
            .unwrap_or_default();
        let promoted = match self.registry.resolve(&selector).await {
            Ok(resident) => self.promote_owned_worker(&resident, client_id).await,
            Err(_) => Ok(()),
        };
        if let Err(error) = promoted {
            return (
                vec![response_line(&response_failure(
                    Some(command_id),
                    type_name,
                    &error,
                    None,
                ))],
                false,
            );
        }
        outcome
    }

    async fn promote_owned_worker(
        self: &Arc<Self>,
        resident: &Arc<ResidentWorker>,
        client_id: &str,
    ) -> Result<(), String> {
        let mut descriptor = resident.descriptor.lock().await;
        match descriptor.owner_client_id.clone() {
            Some(owner) if owner == client_id => {
                descriptor.owner_client_id = None;
                descriptor
                    .rest
                    .insert("promotedOwnerClientId".to_string(), json!(owner));
                crate::descriptor::persist_worker(&resident.descriptor_path, &descriptor)
                    .map_err(|error| error.to_string())?;
                resident.clear_launch_env();
                Ok(())
            }
            None if descriptor
                .rest
                .get("promotedOwnerClientId")
                .and_then(Value::as_str)
                == Some(client_id) =>
            {
                Ok(())
            }
            _ => Err("Session is not owned by this client".to_string()),
        }
    }

    pub(crate) async fn handle_cron_cancel_catalog(
        self: &Arc<Self>,
        command: &DaemonCommand,
        client_id: &str,
        command_id: &str,
        type_name: &str,
    ) -> (Vec<Value>, bool) {
        let DaemonCommand::CronCancel { job_id, .. } = command else {
            return (
                vec![response_line(&response_failure(
                    Some(command_id),
                    type_name,
                    "invalid command",
                    None,
                ))],
                false,
            );
        };
        let listing_command = DaemonCommand::CronList {
            id: None,
            active_session_id: None,
            include_inactive: Some(true),
            rest: Map::default(),
        };
        for resident in self.live_workers_in_creation_order().await {
            let listing = self
                .forward_with_catalog_timeout(&resident, &listing_command, client_id)
                .await;
            if !listing.success {
                continue;
            }
            let owns_job = listing
                .data
                .as_ref()
                .and_then(|data| data.get("jobs"))
                .and_then(Value::as_array)
                .is_some_and(|jobs| {
                    jobs.iter()
                        .any(|job| job.get("id").and_then(Value::as_str) == Some(job_id))
                });
            if !owns_job {
                continue;
            }
            let mut response = self
                .forward_with_catalog_timeout(&resident, command, client_id)
                .await;
            response.id = Some(command_id.to_string());
            return (vec![response_line(&response)], false);
        }
        let passive = self
            .collect_passive_scheduled_jobs(true)
            .await
            .into_iter()
            .find(|passive| passive.job.id == *job_id);
        if let Some(passive) = passive {
            let store = Self::passive_job_store(&passive.info);
            match store.cancel(job_id, crate::util::now_ms()) {
                Ok(Some(job)) => {
                    self.broadcast_heartbeats_changed();
                    return (
                        vec![response_line(&response_success(
                            Some(command_id),
                            type_name,
                            Some(
                                json!({ "job": serde_json::to_value(&job).unwrap_or(Value::Null) }),
                            ),
                        ))],
                        false,
                    );
                }
                Ok(None) => {}
                Err(error) => {
                    return (
                        vec![response_line(&response_failure(
                            Some(command_id),
                            type_name,
                            &error.to_string(),
                            None,
                        ))],
                        false,
                    );
                }
            }
        }
        (
            vec![response_line(&response_failure(
                Some(command_id),
                type_name,
                &format!("No cron job found: {job_id}"),
                None,
            ))],
            false,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_worker_registered_during_the_scan_gets_its_heartbeat_manage() {
        use crate::registry::{ResidentWorker, WorkerReply};
        use crate::supervisor::subscribers::ClientSubscriptions;
        use pa_types::daemon::DaemonWorkerDescriptor;

        let dir = tempfile::tempdir().expect("temp dir");
        let agent_dir = dir.path().join("agent");
        let sessions_dir = agent_dir.join("sessions");
        std::fs::create_dir_all(&sessions_dir).expect("sessions dir");
        let session_file = sessions_dir.join("mid-scan.jsonl");
        std::fs::write(
            &session_file,
            [
                json!({
                    "type": "session", "version": 3, "id": "mid-scan",
                    "timestamp": "2026-10-04T00:00:00.000Z", "cwd": "/c",
                }),
                json!({
                    "type": "session_state", "id": "mid-scan",
                    "timestamp": "2026-10-04T00:00:01.000Z",
                    "state": { "status": "active" },
                }),
            ]
            .iter()
            .map(std::string::ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n")
                + "\n",
        )
        .expect("session file");
        let artifacts = agent_dir.join("session-artifacts").join("mid-scan");
        std::fs::create_dir_all(&artifacts).expect("artifacts partition");
        let job_file = artifacts.join("scheduled-jobs.json");
        let artifact = json!({
            "jobs": [{
                "id": "hb-mid", "status": "active",
                "activeSessionId": "mid-scan", "sessionId": "mid-scan",
                "sessionFile": session_file.display().to_string(),
                "cwd": dir.path().display().to_string(), "prompt": "heartbeat",
                "schedule": { "kind": "interval", "expression": "", "intervalMs": 60000 },
                "createdAt": "2026-10-04T00:00:02.000Z",
                "updatedAt": "2026-10-04T00:00:02.000Z",
                "nextRunAt": "2026-10-04T00:01:02.000Z",
            }],
        })
        .to_string();
        std::fs::write(&job_file, &artifact).expect("scheduled jobs");
        let supervisor = Arc::new(
            Supervisor::new(crate::supervisor::SupervisorOptions {
                socket_path: dir.path().join("daemon.sock"),
                agent_dir: agent_dir.clone(),
            })
            .expect("supervisor"),
        );

        let old_files: HashSet<String> = supervisor
            .registry
            .session_files()
            .await
            .iter()
            .map(|file| canonical_session_file_string(file))
            .collect();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (continue_tx, continue_rx) = std::sync::mpsc::channel();
        let scan = tokio::task::spawn_blocking(move || {
            started_tx.send(()).expect("scan start");
            continue_rx.recv().expect("resume scan");
            Supervisor::scan_passive_candidates(&agent_dir, false)
        });
        started_rx.await.expect("scan started");

        let mut descriptor = json!({
            "version": 2, "workerId": "mid-scan", "pid": 0,
            "socketPath": "/tmp/none.sock",
            "recoveryJournalPath": "/tmp/none.jsonl",
            "supervisorSocketPath": "/tmp/none.sock",
            "authenticationToken": "test", "rootActiveSessionId": "mid-scan",
            "createdAt": "2026-10-04T00:00:00Z",
            "updatedAt": "2026-10-04T00:00:00Z",
            "lifecycle": "ready", "createCommand": {}, "consecutiveFailures": 0,
        });
        descriptor["sessionFile"] = json!(session_file.to_string_lossy());
        let descriptor: DaemonWorkerDescriptor =
            serde_json::from_value(descriptor).expect("descriptor");
        let worker = ResidentWorker::new(
            "mid-scan".to_string(),
            descriptor,
            dir.path().join("worker.json"),
        );
        let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::channel(1);
        worker
            .install_command_channel(worker.begin_connection(), cmd_tx)
            .await;
        worker.transition(crate::registry::WorkerTransition::SessionReady);
        supervisor.registry.insert(Arc::clone(&worker)).await;
        continue_tx.send(()).expect("resume scan");

        let candidates = scan.await.expect("blocking scan");
        assert_eq!(candidates.len(), 1);
        assert!(
            supervisor
                .classify_passive_candidates(candidates, &old_files)
                .await
                .is_empty(),
            "the pre-registration snapshot must not make a live job passive"
        );

        let (seen_tx, seen_rx) = tokio::sync::oneshot::channel();
        let responder = Arc::clone(&worker);
        tokio::spawn(async move {
            let request = cmd_rx.recv().await.expect("forwarded heartbeat_manage");
            seen_tx
                .send(request.command_type.clone())
                .expect("forward observed");
            let reply = responder.pending.lock().await.remove(&request.request_id);
            assert!(
                reply
                    .expect("pending forward")
                    .send(WorkerReply::Typed(response_success(
                        Some(&request.request_id),
                        &request.command_type,
                        None,
                    )))
                    .is_ok(),
                "send worker reply"
            );
        });
        let command: DaemonCommand = serde_json::from_value(json!({
            "type": "heartbeat_manage", "activeSessionId": "mid-scan",
            "jobId": "hb-mid", "action": "pause",
        }))
        .expect("heartbeat_manage command");
        let (queue, _receiver) = tokio::sync::mpsc::channel(1);
        let attached = ClientSubscriptions::new("client".to_string(), queue);
        let (response, _) = supervisor
            .handle_heartbeat_manage_catalog(
                &command,
                "client",
                &attached,
                "manage-1",
                "heartbeat_manage",
            )
            .await;
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(1), seen_rx)
                .await
                .expect("worker did not receive the forward")
                .expect("worker saw forward"),
            "heartbeat_manage"
        );
        assert_eq!(response[0]["success"], true);
        assert_eq!(
            std::fs::read_to_string(job_file).expect("read artifact"),
            artifact
        );
    }

    #[tokio::test]
    async fn the_passive_catalog_warms_at_boot_and_the_first_read_serves_the_snapshot() {
        let dir = tempfile::tempdir().expect("temp dir");
        let agent_dir = dir.path().join("agent");
        let sessions_dir = agent_dir.join("sessions");
        std::fs::create_dir_all(&sessions_dir).expect("sessions dir");
        let session_file = sessions_dir.join("warm-1.jsonl");
        let session_lines = [
            json!({
                "type": "session", "version": 3, "id": "warm-1",
                "timestamp": "2026-10-04T00:00:00.000Z", "cwd": "/c",
            }),
            json!({
                "type": "session_state", "id": "warm-1",
                "timestamp": "2026-10-04T00:00:01.000Z",
                "state": { "status": "active" },
            }),
        ];
        std::fs::write(
            &session_file,
            session_lines
                .iter()
                .map(std::string::ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n")
                + "\n",
        )
        .expect("session file");
        let artifacts = agent_dir.join("session-artifacts").join("warm-1");
        std::fs::create_dir_all(&artifacts).expect("artifacts partition");
        std::fs::write(
            artifacts.join("scheduled-jobs.json"),
            json!({
                "jobs": [{
                    "id": "hb-1",
                    "status": "active",
                    "activeSessionId": "warm-1",
                    "sessionId": "warm-1",
                    "sessionFile": session_file.display().to_string(),
                    "cwd": dir.path().display().to_string(),
                    "prompt": "the warm heartbeat",
                    "schedule": { "kind": "interval", "expression": "", "intervalMs": 60000 },
                    "createdAt": "2026-10-04T00:00:02.000Z",
                    "updatedAt": "2026-10-04T00:00:02.000Z",
                    "nextRunAt": "2026-10-04T00:01:02.000Z",
                }],
            })
            .to_string(),
        )
        .expect("scheduled jobs");

        let supervisor = Arc::new(
            Supervisor::new(crate::supervisor::SupervisorOptions {
                socket_path: dir.path().join("daemon.sock"),
                agent_dir: agent_dir.clone(),
            })
            .expect("supervisor"),
        );

        supervisor.spawn_passive_catalog_warmup();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let warm_rows = supervisor
                .passive_catalog
                .lock()
                .unwrap()
                .as_ref()
                .map(|snapshot| snapshot.rows.len());
            if warm_rows == Some(1) {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the boot warmup never stored the passive snapshot"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        std::fs::remove_file(artifacts.join("scheduled-jobs.json")).expect("delete fixture");
        let rows = supervisor.passive_catalog_rows(false).await;
        assert_eq!(
            rows.len(),
            1,
            "the first read must serve the warm snapshot instead of rescanning"
        );
        assert_eq!(rows[0].job.id, "hb-1");
        assert_eq!(rows[0].job.session_file, session_file.display().to_string());
    }

    #[tokio::test]
    async fn the_boot_warmup_waits_out_the_adopt_pass_before_scanning() {
        let dir = tempfile::tempdir().expect("temp dir");
        let agent_dir = dir.path().join("agent");
        std::fs::create_dir_all(agent_dir.join("sessions")).expect("sessions dir");
        let supervisor = Arc::new(
            Supervisor::new(crate::supervisor::SupervisorOptions {
                socket_path: dir.path().join("daemon.sock"),
                agent_dir: agent_dir.clone(),
            })
            .expect("supervisor"),
        );

        let (adoption_tx, adoption_rx) = tokio::sync::watch::channel(false);

        let mut waiter = {
            let supervisor = Arc::clone(&supervisor);
            let mut adoption_rx = adoption_rx;
            tokio::spawn(async move {
                Supervisor::wait_for_adoption_signal(&mut adoption_rx).await;
                supervisor.spawn_passive_catalog_warmup();
            })
        };
        let still_waiting =
            tokio::time::timeout(std::time::Duration::from_millis(150), &mut waiter).await;
        assert!(
            still_waiting.is_err(),
            "the warmup helper returned before the adopt pass signaled"
        );

        adoption_tx.send(true).expect("signal adoption");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while supervisor.passive_catalog.lock().unwrap().is_none() {
            assert!(
                std::time::Instant::now() < deadline,
                "the warmup never scanned after the adopt pass signaled"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        tokio::time::timeout(std::time::Duration::from_secs(5), waiter)
            .await
            .expect("the warmup waiter never completed")
            .expect("the warmup task");
    }
}
