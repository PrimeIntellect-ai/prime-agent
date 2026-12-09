use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use serde_json::{json, Value};

use crate::backpressure::RouteAdmission;
use crate::protocol::{response_failure, response_line, response_success};
use crate::supervisor::{Supervisor, ROUTE_TIMEOUT_MS};

pub(crate) struct ClientConnectionState {
    connection_id: String,
    pause_epoch: AtomicU64,
    detaching_sessions: std::sync::Mutex<HashSet<String>>,
    pub(crate) prompt_admissions: crate::prompt_admission::PromptAdmissionTable,
}

impl ClientConnectionState {
    pub(crate) fn new() -> Self {
        ClientConnectionState {
            connection_id: uuid::Uuid::new_v4().to_string(),
            pause_epoch: AtomicU64::new(0),
            detaching_sessions: std::sync::Mutex::new(HashSet::new()),
            prompt_admissions: crate::prompt_admission::PromptAdmissionTable::default(),
        }
    }

    pub(crate) fn connection_id(&self) -> &str {
        &self.connection_id
    }

    fn pause_epoch(&self) -> u64 {
        self.pause_epoch.load(Ordering::SeqCst)
    }

    fn bump_pause_epoch(&self) {
        self.pause_epoch.fetch_add(1, Ordering::SeqCst);
    }

    fn is_detaching(&self, active_session_id: &str) -> bool {
        self.detaching_sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(active_session_id)
    }

    fn mark_detaching(&self, sessions: impl IntoIterator<Item = String>) {
        let mut detaching = self
            .detaching_sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for session in sessions {
            detaching.insert(session);
        }
    }

    fn clear_detaching(&self, sessions: impl IntoIterator<Item = String>) {
        let mut detaching = self
            .detaching_sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for session in sessions {
            detaching.remove(&session);
        }
    }
}

impl Default for ClientConnectionState {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone)]
pub(crate) struct SupervisorPauseEntry {
    owner_connection_id: String,
    worker_id: String,
    active_session_id: String,
    requested_active_session_id: String,
    lease_key: String,
}

impl Supervisor {
    pub(crate) async fn handle_acquire_session_input_pause(
        self: &Arc<Self>,
        connection: &Arc<ClientConnectionState>,
        command: &pa_types::daemon::DaemonCommand,
        effective_client_id: &str,
        command_id: &str,
        type_name: &str,
    ) -> (Vec<Value>, bool) {
        let pa_types::daemon::DaemonCommand::AcquireSessionInputPause {
            active_session_id,
            lease_key,
            ..
        } = command
        else {
            return Self::pause_failure(command_id, type_name, "invalid command");
        };
        if connection.is_detaching(active_session_id) {
            return Self::pause_failure(
                command_id,
                type_name,
                &format!("Session is detaching: {active_session_id}"),
            );
        }
        let resident = if let Ok(resident) = self.registry.resolve(active_session_id).await {
            resident
        } else {
            self.await_restore_target(active_session_id).await;
            if let Ok(resident) = self.registry.resolve(active_session_id).await {
                resident
            } else {
                let message = self
                    .restore_failure_for(active_session_id)
                    .unwrap_or_else(|| format!("Unknown active session: {active_session_id}"));
                return Self::pause_failure(command_id, type_name, &message);
            }
        };
        let resolved = resident.worker_id.clone();
        if connection.is_detaching(active_session_id) || connection.is_detaching(&resolved) {
            return Self::pause_failure(
                command_id,
                type_name,
                &format!("Session is detaching: {active_session_id}"),
            );
        }
        let owner_connection = connection.connection_id().to_string();
        let owner_client = effective_client_id.to_string();
        {
            let pauses = self.input_pauses.leases.lock().await;
            for (pause_id, entry) in pauses.iter() {
                if entry.owner_connection_id == owner_connection
                    && entry.worker_id == resident.worker_id
                    && entry.active_session_id == resolved
                    && entry.lease_key == *lease_key
                {
                    return Self::pause_success(command_id, type_name, pause_id);
                }
            }
        }
        let epoch = connection.pause_epoch();
        let rewritten_lease =
            serde_json::to_string(&json!([owner_connection, owner_client, lease_key]))
                .expect("lease key serializes");
        let payload = json!({
            "activeSessionId": resolved,
            "leaseKey": rewritten_lease,
            "clientId": owner_connection,
        });
        let mut response = match self
            .route_command_typed(
                &resident,
                "acquire_session_input_pause",
                payload,
                ROUTE_TIMEOUT_MS,
                RouteAdmission::ClientRequest,
            )
            .await
        {
            Ok(response) => response,
            Err(error) => {
                return Self::pause_failure(command_id, type_name, &error.to_string());
            }
        };
        response.id = Some(command_id.to_string());
        if !response.success {
            return (vec![response_line(&response)], false);
        }
        let Some(pause_id) = response
            .data
            .as_ref()
            .and_then(|data| data.get("pauseId"))
            .and_then(Value::as_str)
            .map(str::to_string)
        else {
            return Self::pause_failure(
                command_id,
                type_name,
                "Worker returned an invalid session input pause id",
            );
        };
        let invalidated = connection.pause_epoch() != epoch;
        self.input_pauses.leases.lock().await.insert(
            pause_id.clone(),
            SupervisorPauseEntry {
                owner_connection_id: owner_connection,
                worker_id: resident.worker_id.clone(),
                active_session_id: resolved,
                requested_active_session_id: active_session_id.clone(),
                lease_key: lease_key.clone(),
            },
        );
        if invalidated {
            return Self::pause_failure(
                command_id,
                type_name,
                "Session input pause acquisition was invalidated before completion",
            );
        }
        (vec![response_line(&response)], false)
    }

    pub(crate) async fn handle_release_session_input_pause(
        self: &Arc<Self>,
        connection: &Arc<ClientConnectionState>,
        command: &pa_types::daemon::DaemonCommand,
        command_id: &str,
        type_name: &str,
    ) -> (Vec<Value>, bool) {
        let pa_types::daemon::DaemonCommand::ReleaseSessionInputPause {
            active_session_id,
            pause_id,
            ..
        } = command
        else {
            return Self::pause_failure(command_id, type_name, "invalid command");
        };
        let mut pauses = self.input_pauses.leases.lock().await;
        let Some(entry) = pauses.get(pause_id).cloned() else {
            drop(pauses);
            return Self::pause_plain_success(command_id, type_name);
        };
        if entry.owner_connection_id != connection.connection_id() {
            drop(pauses);
            return Self::pause_failure(
                command_id,
                type_name,
                &format!("Session input pause is owned by another client: {pause_id}"),
            );
        }
        if *active_session_id != entry.active_session_id
            && *active_session_id != entry.requested_active_session_id
        {
            drop(pauses);
            return Self::pause_failure(
                command_id,
                type_name,
                &format!("Session input pause belongs to another session: {pause_id}"),
            );
        }
        let Some(resident) = self.registry.get(&entry.worker_id).await else {
            pauses.remove(pause_id);
            drop(pauses);
            return Self::pause_plain_success(command_id, type_name);
        };
        let payload = json!({
            "activeSessionId": entry.active_session_id,
            "pauseId": pause_id,
            "clientId": entry.owner_connection_id,
        });
        let response = self
            .route_command_typed(
                &resident,
                "release_session_input_pause",
                payload,
                ROUTE_TIMEOUT_MS,
                RouteAdmission::ClientRequest,
            )
            .await;
        let mut response = match response {
            Ok(response) => response,
            Err(error) => {
                drop(pauses);
                return Self::pause_failure(command_id, type_name, &error.to_string());
            }
        };
        response.id = Some(command_id.to_string());
        if response.success {
            pauses.remove(pause_id);
        }
        drop(pauses);
        (vec![response_line(&response)], false)
    }

    pub(crate) fn begin_detach_pause_bookkeeping(
        connection: &Arc<ClientConnectionState>,
        active_session_id: Option<&str>,
        attached: &[String],
    ) -> Vec<String> {
        let sessions: Vec<String> = match active_session_id {
            Some(selector) => vec![selector.to_string()],
            None => attached.to_vec(),
        };
        connection.mark_detaching(sessions.clone());
        connection.bump_pause_epoch();
        sessions
    }

    pub(crate) async fn release_client_pauses_for_sessions(
        &self,
        connection: &Arc<ClientConnectionState>,
        sessions: &[String],
    ) {
        let entries: Vec<(String, SupervisorPauseEntry)> = self
            .input_pauses
            .leases
            .lock()
            .await
            .iter()
            .filter(|(_, entry)| {
                entry.owner_connection_id == connection.connection_id()
                    && (sessions.is_empty()
                        || sessions.contains(&entry.active_session_id)
                        || sessions.contains(&entry.requested_active_session_id))
            })
            .map(|(pause_id, entry)| (pause_id.clone(), entry.clone()))
            .collect();
        for (pause_id, entry) in entries {
            if let Some(resident) = self.registry.get(&entry.worker_id).await {
                let payload = json!({
                    "activeSessionId": entry.active_session_id,
                    "pauseId": pause_id,
                    "clientId": entry.owner_connection_id,
                });
                let released = self
                    .route_command_typed(
                        &resident,
                        "release_session_input_pause",
                        payload,
                        ROUTE_TIMEOUT_MS,
                        RouteAdmission::SupervisorInternal,
                    )
                    .await
                    .is_ok_and(|response| response.success);
                if released {
                    self.input_pauses.leases.lock().await.remove(&pause_id);
                    continue;
                }
            }
            self.input_pauses.leases.lock().await.remove(&pause_id);
        }
    }

    pub(crate) fn clear_detaching_after_reattach(
        connection: &Arc<ClientConnectionState>,
        sessions: &[String],
    ) {
        connection.clear_detaching(sessions.iter().cloned());
    }

    pub(crate) async fn release_all_client_pauses(&self, connection: &Arc<ClientConnectionState>) {
        connection.bump_pause_epoch();
        self.release_client_pauses_for_sessions(connection, &[])
            .await;
    }

    fn pause_failure(command_id: &str, type_name: &str, error: &str) -> (Vec<Value>, bool) {
        (
            vec![response_line(&response_failure(
                Some(command_id),
                type_name,
                error,
                None,
            ))],
            false,
        )
    }

    fn pause_success(command_id: &str, type_name: &str, pause_id: &str) -> (Vec<Value>, bool) {
        (
            vec![response_line(&response_success(
                Some(command_id),
                type_name,
                Some(json!({ "pauseId": pause_id })),
            ))],
            false,
        )
    }

    fn pause_plain_success(command_id: &str, type_name: &str) -> (Vec<Value>, bool) {
        (
            vec![response_line(&response_success(
                Some(command_id),
                type_name,
                None,
            ))],
            false,
        )
    }
}

#[derive(Debug, Default)]
pub(crate) struct SupervisorPauseTable {
    pub(crate) leases: tokio::sync::Mutex<HashMap<String, SupervisorPauseEntry>>,
}
