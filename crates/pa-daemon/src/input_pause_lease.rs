//! The supervisor's session input-pause lease bookkeeping: the acquire /
//! release arms and the detach/reattach/disconnect bookkeeping. The
//! supervisor owns the lease table, the worker the pause; lease keys are
//! connection-unique, so two connections of a client never share a pause.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use serde_json::{json, Value};

use crate::backpressure::RouteAdmission;
use crate::protocol::{response_failure, response_line, response_success};
use crate::supervisor::{Supervisor, ROUTE_TIMEOUT_MS};

const ACQUISITION_INVALIDATED: &str =
    "Session input pause acquisition was invalidated before completion";

/// Per-client-connection state the pause leases read: the connection
/// identity the lease keys embed, the epoch a detach bumps (in-flight
/// acquires invalidate instead of recording), and the detaching sessions.
pub(crate) struct ClientConnectionState {
    /// Connection-unique id (the TS `connectionIds` entry): one per socket,
    /// distinct from the protocol client id the client may override.
    connection_id: String,
    pause_epoch: AtomicU64,
    detaching_sessions: std::sync::Mutex<HashSet<String>>,
    /// The connection's prompt-admission registry (TS `promptAdmissions`
    /// per client): the `prompt`/`prompt_and_wait` admissions.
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

    /// The detach mark (TS `detachingInputPauseSessions.add`): a session in
    /// the set answers every later acquire with the TS detaching error
    /// until a reattach clears it.
    fn mark_detaching(&self, sessions: impl IntoIterator<Item = String>) {
        let mut detaching = self
            .detaching_sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for session in sessions {
            detaching.insert(session);
        }
    }

    /// The reattach clear (TS `detachingSessions?.delete`): a reattached
    /// session may acquire pauses again.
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

/// One recorded lease (TS `SupervisorSessionInputPause`).
#[derive(Debug, Clone)]
pub(crate) struct SupervisorPauseEntry {
    /// The connection that holds the lease (the TS `owner` client object).
    owner_connection_id: String,
    worker_id: String,
    /// The resolved session the worker pauses (the lease's release
    /// targets).
    active_session_id: String,
    /// The selector the client originally sent (a release may address
    /// either form).
    requested_active_session_id: String,
    /// The client's raw lease key (the dedupe key).
    lease_key: String,
    /// Releases admitted for this lease that have not finished: while any
    /// is in flight, an acquire never dedupes onto the lease.
    releases_in_flight: u32,
}

impl Supervisor {
    /// `acquire_session_input_pause`: resolve the session, rewrite the
    /// lease key, forward to the worker, and record the lease. The TS
    /// outcome ladder: a detaching session answers the TS error, an
    /// identical lease answers its existing pause id, an epoch change
    /// invalidates the acquisition.
    pub(crate) async fn handle_acquire_session_input_pause(
        self: &Arc<Self>,
        connection: &Arc<ClientConnectionState>,
        command: &pa_types::daemon::DaemonCommand,
        effective_client_id: &str,
        command_id: &str,
        type_name: &str,
        mut enqueue_done: Option<tokio::sync::oneshot::Sender<()>>,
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
            // The wake-aware resolution of the generic route: a restore
            // pass may still be bringing the session up.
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
        let epoch = connection.pause_epoch();
        let gate = self.input_pauses.worker_gate(&resident.worker_id);
        let _serial = gate.lock().await;
        // A detach or disconnect while this acquire waited on the gate already
        // ran its cleanup: pausing the worker now would leave nobody to release it.
        if connection.pause_epoch() != epoch {
            return Self::pause_failure(command_id, type_name, ACQUISITION_INVALIDATED);
        }
        // The identical-lease dedupe (TS `existing`): the same connection,
        // worker, session, and lease key answers the recorded pause id; a
        // lease with a release in flight is on its way out.
        {
            let pauses = self.input_pauses.leases.lock().await;
            for (pause_id, entry) in pauses.iter() {
                if entry.owner_connection_id == owner_connection
                    && entry.worker_id == resident.worker_id
                    && entry.active_session_id == resolved
                    && entry.lease_key == *lease_key
                    && entry.releases_in_flight == 0
                {
                    return Self::pause_success(command_id, type_name, pause_id);
                }
            }
        }
        let rewritten_lease =
            serde_json::to_string(&json!([owner_connection, owner_client, lease_key]))
                .expect("lease key serializes");
        let payload = json!({
            "activeSessionId": resolved,
            "leaseKey": rewritten_lease,
            "clientId": owner_connection,
        });
        let mut response = match self
            .route_command_typed_ordered(
                &resident,
                "acquire_session_input_pause",
                payload,
                ROUTE_TIMEOUT_MS,
                RouteAdmission::ClientRequest,
                &mut enqueue_done,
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
                releases_in_flight: 0,
            },
        );
        if invalidated {
            // The lease is recorded so the disconnect cleanup releases it,
            // but the client sees the TS invalidation error.
            return Self::pause_failure(command_id, type_name, ACQUISITION_INVALIDATED);
        }
        (vec![response_line(&response)], false)
    }

    /// `release_session_input_pause`: the TS outcome ladder - an unknown
    /// pause id answers the plain success, a lease another connection
    /// holds answers the ownership error, and the owner's release forwards
    /// to the worker and drops the lease.
    pub(crate) async fn handle_release_session_input_pause(
        self: &Arc<Self>,
        connection: &Arc<ClientConnectionState>,
        command: &pa_types::daemon::DaemonCommand,
        command_id: &str,
        type_name: &str,
        mut enqueue_done: Option<tokio::sync::oneshot::Sender<()>>,
    ) -> (Vec<Value>, bool) {
        let pa_types::daemon::DaemonCommand::ReleaseSessionInputPause {
            active_session_id,
            pause_id,
            ..
        } = command
        else {
            return Self::pause_failure(command_id, type_name, "invalid command");
        };
        // The table lock is never held across the worker round-trip: the
        // worker's gate orders this release with that worker's acquires, and
        // the in-flight count, taken with the lookup, keeps an acquire that
        // wins the gate from deduping onto the lease.
        let worker_id = {
            let mut pauses = self.input_pauses.leases.lock().await;
            let Some(entry) = pauses.get_mut(pause_id) else {
                return Self::pause_plain_success(command_id, type_name);
            };
            if entry.owner_connection_id != connection.connection_id() {
                return Self::pause_failure(
                    command_id,
                    type_name,
                    &format!("Session input pause is owned by another client: {pause_id}"),
                );
            }
            if *active_session_id != entry.active_session_id
                && *active_session_id != entry.requested_active_session_id
            {
                return Self::pause_failure(
                    command_id,
                    type_name,
                    &format!("Session input pause belongs to another session: {pause_id}"),
                );
            }
            entry.releases_in_flight += 1;
            entry.worker_id.clone()
        };
        let gate = self.input_pauses.worker_gate(&worker_id);
        let _serial = gate.lock().await;
        let (lines, close) = self
            .release_session_input_pause_gated(pause_id, command_id, type_name, &mut enqueue_done)
            .await;
        if let Some(entry) = self.input_pauses.leases.lock().await.get_mut(pause_id) {
            entry.releases_in_flight -= 1;
        }
        (lines, close)
    }

    /// The release's worker round-trip, under the worker's gate: a release
    /// that held the gate first may have dropped the lease already.
    async fn release_session_input_pause_gated(
        self: &Arc<Self>,
        pause_id: &str,
        command_id: &str,
        type_name: &str,
        enqueue_done: &mut Option<tokio::sync::oneshot::Sender<()>>,
    ) -> (Vec<Value>, bool) {
        let Some(entry) = self.input_pauses.leases.lock().await.get(pause_id).cloned() else {
            return Self::pause_plain_success(command_id, type_name);
        };
        // A worker that left the registry takes its lease with it (the TS
        // gone-worker cleanup deletes the entry).
        let Some(resident) = self.registry.get(&entry.worker_id).await else {
            self.input_pauses.leases.lock().await.remove(pause_id);
            return Self::pause_plain_success(command_id, type_name);
        };
        let payload = json!({
            "activeSessionId": entry.active_session_id,
            "pauseId": pause_id,
            "clientId": entry.owner_connection_id,
        });
        let response = self
            .route_command_typed_ordered(
                &resident,
                "release_session_input_pause",
                payload,
                ROUTE_TIMEOUT_MS,
                RouteAdmission::ClientRequest,
                enqueue_done,
            )
            .await;
        if matches!(&response, Ok(response) if response.success) {
            self.input_pauses.leases.lock().await.remove(pause_id);
        }
        let mut response = match response {
            Ok(response) => response,
            Err(error) => return Self::pause_failure(command_id, type_name, &error.to_string()),
        };
        response.id = Some(command_id.to_string());
        (vec![response_line(&response)], false)
    }

    /// The detach bookkeeping around a client `detach` (TS supervisor
    /// detach arm): mark the detaching sessions, bump the connection epoch,
    /// then release the client's leases for those sessions.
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

    /// Release the leases the detaching client holds for the marked
    /// sessions (TS `releaseClientSessionInputPauses`); best-effort.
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
            // The worker is gone or refused: the lease cannot be released
            // remotely, so drop the record.
            self.input_pauses.leases.lock().await.remove(&pause_id);
        }
    }

    /// The reattach clear (TS reattach arm): reattached sessions may
    /// acquire pauses again.
    pub(crate) fn clear_detaching_after_reattach(
        connection: &Arc<ClientConnectionState>,
        sessions: &[String],
    ) {
        connection.clear_detaching(sessions.iter().cloned());
    }

    /// The disconnect cleanup (TS socket `cleanup`): bump the epoch so
    /// in-flight acquisitions invalidate, then release every lease the
    /// connection held (all sessions - the connection is going away).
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

/// The pause-lease table the supervisor owns (pause id -> lease).
#[derive(Debug, Default)]
pub(crate) struct SupervisorPauseTable {
    pub(crate) leases: tokio::sync::Mutex<HashMap<String, SupervisorPauseEntry>>,
    /// One gate per worker, held across an acquire's or a release's worker
    /// round-trip: one worker's pause operations run in order, and a slow
    /// worker never blocks another worker's.
    worker_gates: std::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl SupervisorPauseTable {
    fn worker_gate(&self, worker_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        Arc::clone(
            self.worker_gates
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .entry(worker_id.to_string())
                .or_default(),
        )
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::sync::{mpsc, oneshot};

    use super::*;
    use crate::registry::{ResidentWorker, WorkerReply, WorkerRequest};
    use crate::supervisor::SupervisorOptions;

    fn lease(owner: &ClientConnectionState, worker_id: &str) -> SupervisorPauseEntry {
        SupervisorPauseEntry {
            owner_connection_id: owner.connection_id().to_string(),
            worker_id: worker_id.to_string(),
            active_session_id: worker_id.to_string(),
            requested_active_session_id: worker_id.to_string(),
            lease_key: "key".to_string(),
            releases_in_flight: 0,
        }
    }

    fn release(active_session_id: &str, pause_id: &str) -> pa_types::daemon::DaemonCommand {
        pa_types::daemon::DaemonCommand::ReleaseSessionInputPause {
            id: None,
            active_session_id: active_session_id.to_string(),
            pause_id: pause_id.to_string(),
            rest: serde_json::Map::default(),
        }
    }

    /// A release waiting on a slow worker leaves the lease table free for
    /// other clients, and a refused release keeps its lease.
    #[tokio::test]
    async fn slow_release_does_not_block_other_clients() {
        let dir = crate::test_support::restricted_temp_dir();
        let supervisor = Arc::new(
            Supervisor::new(SupervisorOptions {
                socket_path: dir.path().join("daemon.sock"),
                agent_dir: dir.path().join("agent"),
            })
            .expect("supervisor"),
        );
        let descriptor = serde_json::from_value(json!({
            "version": 2,
            "workerId": "w-slow",
            "pid": 0,
            "socketPath": "/tmp/none.sock",
            "recoveryJournalPath": "/tmp/none.jsonl",
            "supervisorSocketPath": "/tmp/none.sock",
            "authenticationToken": "test",
            "rootActiveSessionId": "w-slow",
            "createdAt": "t",
            "updatedAt": "t",
            "lifecycle": "ready",
            "createCommand": {},
            "consecutiveFailures": 0,
        }))
        .expect("descriptor");
        let resident = ResidentWorker::new(
            "w-slow".to_string(),
            descriptor,
            dir.path().join("w-slow.descriptor.json"),
        );
        let (cmd_tx, mut cmd_rx) = mpsc::channel::<WorkerRequest>(1);
        resident
            .install_command_channel(resident.begin_connection(), cmd_tx)
            .await;
        supervisor.registry.insert(Arc::clone(&resident)).await;
        let slow_owner = Arc::new(ClientConnectionState::new());
        let other_owner = Arc::new(ClientConnectionState::new());
        {
            let mut leases = supervisor.input_pauses.leases.lock().await;
            leases.insert("p-slow".to_string(), lease(&slow_owner, "w-slow"));
            leases.insert("p-gone".to_string(), lease(&other_owner, "w-gone"));
        }
        let (routed_tx, routed_rx) = oneshot::channel::<()>();
        let (reply_tx, reply_rx) = oneshot::channel::<()>();
        let pump_resident = Arc::clone(&resident);
        let pump = tokio::spawn(async move {
            let request = cmd_rx.recv().await.expect("the release routes");
            assert_eq!(request.command_type, "release_session_input_pause");
            let _ = routed_tx.send(());
            reply_rx.await.expect("the test releases the reply");
            let reply = pump_resident
                .pending
                .lock()
                .await
                .remove(&request.request_id)
                .expect("the routed release holds a reply slot");
            let _ = reply.send(WorkerReply::Typed(response_failure(
                None,
                "release_session_input_pause",
                "refused",
                None,
            )));
        });
        let slow_supervisor = Arc::clone(&supervisor);
        let slow_release = tokio::spawn(async move {
            slow_supervisor
                .handle_release_session_input_pause(
                    &slow_owner,
                    &release("w-slow", "p-slow"),
                    "c1",
                    "release_session_input_pause",
                    None,
                )
                .await
        });
        routed_rx
            .await
            .expect("the slow release reaches the worker");
        assert_eq!(
            supervisor.input_pauses.leases.lock().await["p-slow"].releases_in_flight,
            1,
            "an in-flight release stays visible to disconnect cleanup, out of the acquire dedupe"
        );
        let (lines, _) = tokio::time::timeout(
            Duration::from_secs(2),
            supervisor.handle_release_session_input_pause(
                &other_owner,
                &release("w-gone", "p-gone"),
                "c2",
                "release_session_input_pause",
                None,
            ),
        )
        .await
        .expect("another client's release must not wait for the slow worker");
        assert_eq!(lines[0]["success"], json!(true));
        let _ = reply_tx.send(());
        let (lines, _) = slow_release.await.expect("slow release task");
        pump.await.expect("pump");
        assert_eq!(lines[0]["success"], json!(false));
        let leases = supervisor.input_pauses.leases.lock().await;
        assert!(
            leases
                .get("p-slow")
                .is_some_and(|lease| lease.releases_in_flight == 0),
            "a refused release keeps its lease"
        );
        assert!(!leases.contains_key("p-gone"));
    }
}
