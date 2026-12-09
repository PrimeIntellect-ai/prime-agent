use std::collections::HashMap;
use std::sync::Mutex;

use serde_json::{json, Value};

use crate::protocol::{response_failure, response_success, DaemonResponse};
use crate::worker::Worker;

#[derive(Debug, Clone, PartialEq, Eq)]
struct InputPauseEntry {
    active_session_id: String,
    owner_client_id: String,
    lease_key: String,
}

#[derive(Default, Clone)]
pub(crate) struct InputPauseTable {
    pauses: std::sync::Arc<Mutex<HashMap<String, InputPauseEntry>>>,
}

enum ReleaseOutcome {
    Released,
    Unknown,
    OwnedByAnotherClient,
}

impl InputPauseTable {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn paused(&self) -> bool {
        !self
            .pauses
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty()
    }

    fn acquire(&self, active_session_id: &str, owner_client_id: &str, lease_key: &str) -> String {
        let mut pauses = self
            .pauses
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (pause_id, entry) in pauses.iter() {
            if entry.active_session_id == active_session_id
                && entry.owner_client_id == owner_client_id
                && entry.lease_key == lease_key
            {
                return pause_id.clone();
            }
        }
        let pause_id = uuid::Uuid::new_v4().to_string();
        pauses.insert(
            pause_id.clone(),
            InputPauseEntry {
                active_session_id: active_session_id.to_string(),
                owner_client_id: owner_client_id.to_string(),
                lease_key: lease_key.to_string(),
            },
        );
        pause_id
    }

    fn release(
        &self,
        pause_id: &str,
        owner_client_id: &str,
        active_session_id: &str,
    ) -> ReleaseOutcome {
        let mut pauses = self
            .pauses
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(entry) = pauses.get(pause_id) else {
            return ReleaseOutcome::Unknown;
        };
        if entry.owner_client_id != owner_client_id || entry.active_session_id != active_session_id
        {
            return ReleaseOutcome::OwnedByAnotherClient;
        }
        pauses.remove(pause_id);
        ReleaseOutcome::Released
    }

    fn release_all_for_owner(&self, owner_client_id: &str) -> bool {
        let mut pauses = self
            .pauses
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let before = pauses.len();
        pauses.retain(|_, entry| entry.owner_client_id != owner_client_id);
        before != pauses.len()
    }
}

const INTERNAL_PAUSE_OWNER: &str = "worker-internal";

pub(crate) struct QueuedWorkPause<'a> {
    worker: &'a Worker,
    pause_id: String,
}

impl Worker {
    pub(crate) fn hold_queued_work_pause(&self, purpose: &str) -> QueuedWorkPause<'_> {
        let lease_key = format!("internal-{purpose}-{}", uuid::Uuid::new_v4());
        let pause_id = self.input_pauses.acquire(
            &self.config.active_session_id,
            INTERNAL_PAUSE_OWNER,
            &lease_key,
        );
        self.idle_notify.notify_waiters();
        QueuedWorkPause {
            worker: self,
            pause_id,
        }
    }

    fn release_session_pause(
        &self,
        pause_id: &str,
        owner_client_id: &str,
        active_session_id: &str,
    ) -> ReleaseOutcome {
        match self
            .input_pauses
            .release(pause_id, owner_client_id, active_session_id)
        {
            ReleaseOutcome::Released => {
                self.work_notify.notify_one();
                if let Some(engine) = self.agent_engine.as_ref() {
                    engine.retry_owed_goal_continuation();
                }
                ReleaseOutcome::Released
            }
            other => other,
        }
    }

    pub(crate) fn handle_acquire_session_input_pause(&self, payload: &Value) -> DaemonResponse {
        if let Err(response) = self.require_created("acquire_session_input_pause") {
            return response;
        }
        let active_session_id = payload
            .get("activeSessionId")
            .and_then(Value::as_str)
            .unwrap_or(&self.config.active_session_id)
            .to_string();
        let Some(lease_key) = payload.get("leaseKey").and_then(Value::as_str) else {
            return response_failure(
                None,
                "acquire_session_input_pause",
                "acquire_session_input_pause requires a leaseKey",
                None,
            );
        };
        let owner_client_id = payload
            .get("clientId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let pause_id = self
            .input_pauses
            .acquire(&active_session_id, &owner_client_id, lease_key);
        self.idle_notify.notify_waiters();
        response_success(
            None,
            "acquire_session_input_pause",
            Some(json!({ "pauseId": pause_id })),
        )
    }

    pub(crate) fn handle_release_session_input_pause(&self, payload: &Value) -> DaemonResponse {
        if let Err(response) = self.require_created("release_session_input_pause") {
            return response;
        }
        let pause_id = payload
            .get("pauseId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let active_session_id = payload
            .get("activeSessionId")
            .and_then(Value::as_str)
            .unwrap_or(&self.config.active_session_id)
            .to_string();
        let owner_client_id = payload
            .get("clientId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        match self.release_session_pause(pause_id, &owner_client_id, &active_session_id) {
            ReleaseOutcome::Released | ReleaseOutcome::Unknown => {
                response_success(None, "release_session_input_pause", None)
            }
            ReleaseOutcome::OwnedByAnotherClient => response_failure(
                None,
                "release_session_input_pause",
                &format!("Session input pause is owned by another client: {pause_id}"),
                None,
            ),
        }
    }

    pub(crate) fn release_input_pauses_for_detach(&self, owner_client_id: &str) {
        if self.input_pauses.release_all_for_owner(owner_client_id) {
            self.work_notify.notify_one();
        }
    }
}

impl Drop for QueuedWorkPause<'_> {
    fn drop(&mut self) {
        let _ = self.worker.release_session_pause(
            &self.pause_id,
            INTERNAL_PAUSE_OWNER,
            &self.worker.config.active_session_id,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Arc;

    async fn created_worker() -> Arc<Worker> {
        let dir = std::env::temp_dir().join(format!("pa-worker-pause-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let config = crate::worker::WorkerConfig {
            socket_path: dir.join("worker.sock"),
            supervisor_socket_path: std::path::PathBuf::new(),
            token: "token".to_string(),
            worker_instance_id: String::new(),
            active_session_id: "pause-session".to_string(),
            agent_dir: dir.join("agent"),
            recovery_journal_path: dir.join("recovery.jsonl"),
            telemetry_disabled: None,
            script: Some(json!({ "responses": ["ack"] })),
        };
        let worker = Arc::new(Worker::new(config, None));
        let created = worker
            .dispatch(
                "create",
                &json!({ "noSession": true, "cwd": "/tmp", "name": "pauses" }),
            )
            .await;
        assert!(created.success, "create failed: {created:?}");
        worker
    }

    #[tokio::test]
    async fn a_pause_wakes_idle_wait_holding_queued_input() {
        let worker = created_worker().await;
        {
            let mut core = worker.core.lock().unwrap();
            core.queued_input_suspended = true;
            core.follow_up.push_back(crate::worker::QueuedItem {
                priority: crate::worker::QueuePriority::Human,
                preview: None,
                message: "held follow-up".to_string(),
                custom_message: None,
                agent_message: None,
                queue_key: None,
                admission_id: None,
                images: Vec::new(),
                done: None,
                queue_visible: true,
                policy: crate::worker::TurnPolicy::Queued,
                forced_batch: false,
            });
        }
        worker.idle_notify.notify_one();
        worker.idle_notify.notified().await;
        let waiting = tokio::spawn({
            let worker = Arc::clone(&worker);
            async move { worker.wait_until_idle().await }
        });
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished(), "queued input holds the idle wait");
        let pause = worker
            .dispatch(
                "acquire_session_input_pause",
                &json!({
                    "activeSessionId": "pause-session", "leaseKey": "idle-wake", "clientId": "test"
                }),
            )
            .await;
        assert!(pause.success, "pause failed: {pause:?}");
        tokio::time::timeout(std::time::Duration::from_secs(2), waiting)
            .await
            .expect("pause acquisition did not wake the idle waiter")
            .expect("idle waiter panicked");
    }

    #[tokio::test]
    async fn acquire_dedupes_on_the_lease_key() {
        let worker = created_worker().await;
        let first = worker
            .dispatch(
                "acquire_session_input_pause",
                &json!({
                    "activeSessionId": "pause-session",
                    "leaseKey": "[\"conn-1\",\"owner\",\"lease-1\"]",
                    "clientId": "conn-1",
                }),
            )
            .await;
        assert!(first.success, "{first:?}");
        let pause_id = first.data.unwrap()["pauseId"].clone();
        assert!(pause_id.as_str().is_some_and(|id| !id.is_empty()));

        let again = worker
            .dispatch(
                "acquire_session_input_pause",
                &json!({
                    "activeSessionId": "pause-session",
                    "leaseKey": "[\"conn-1\",\"owner\",\"lease-1\"]",
                    "clientId": "conn-1",
                }),
            )
            .await;
        assert_eq!(again.data.unwrap()["pauseId"], pause_id);

        let other = worker
            .dispatch(
                "acquire_session_input_pause",
                &json!({
                    "activeSessionId": "pause-session",
                    "leaseKey": "[\"conn-1\",\"owner\",\"lease-2\"]",
                    "clientId": "conn-1",
                }),
            )
            .await;
        assert_ne!(other.data.unwrap()["pauseId"], pause_id);
    }

    #[tokio::test]
    async fn release_answers_the_ts_outcome_ladder() {
        let worker = created_worker().await;
        let acquire = worker
            .dispatch(
                "acquire_session_input_pause",
                &json!({ "activeSessionId": "pause-session", "leaseKey": "k", "clientId": "conn-1" }),
            )
            .await;
        let pause_id = acquire.data.unwrap()["pauseId"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(worker.input_pauses.paused());

        let unknown = worker
            .dispatch(
                "release_session_input_pause",
                &json!({ "activeSessionId": "pause-session", "pauseId": "ghost", "clientId": "conn-1" }),
            )
            .await;
        assert!(unknown.success);
        assert_eq!(unknown.data, None);

        let foreign = worker
            .dispatch(
                "release_session_input_pause",
                &json!({ "activeSessionId": "pause-session", "pauseId": pause_id, "clientId": "conn-2" }),
            )
            .await;
        assert!(!foreign.success);
        assert_eq!(
            foreign.error.as_deref(),
            Some(format!("Session input pause is owned by another client: {pause_id}").as_str())
        );

        let released = worker
            .dispatch(
                "release_session_input_pause",
                &json!({ "activeSessionId": "pause-session", "pauseId": pause_id, "clientId": "conn-1" }),
            )
            .await;
        assert!(released.success);
        assert!(!worker.input_pauses.paused());
    }

    #[tokio::test]
    async fn the_gate_holds_queued_input_until_released() {
        let worker = created_worker().await;
        worker
            .dispatch(
                "acquire_session_input_pause",
                &json!({ "activeSessionId": "pause-session", "leaseKey": "k", "clientId": "conn-1" }),
            )
            .await;
        assert!(worker.input_pauses.paused());
        worker.release_input_pauses_for_detach("conn-1");
        assert!(!worker.input_pauses.paused());
        worker
            .dispatch(
                "acquire_session_input_pause",
                &json!({ "activeSessionId": "pause-session", "leaseKey": "k", "clientId": "conn-1" }),
            )
            .await;
        worker.release_input_pauses_for_detach("conn-2");
        assert!(worker.input_pauses.paused());
    }
}
