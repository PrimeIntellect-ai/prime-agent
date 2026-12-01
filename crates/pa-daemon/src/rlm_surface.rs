//! The RLM child-management surface: the worker arms for
//! `cancel_rlm_child`, `delete_rlm_subagent`, and `set_rlm_max_depth`.
//! Each handler answers the exact TS wire shape; the behavior lives in
//! the engine seams and the supervisor-backed children registry.

use serde_json::{json, Value};

use crate::protocol::{response_failure, response_success, DaemonResponse};
use crate::worker::Worker;

impl Worker {
    /// `cancel_rlm_child`: cancel one live child run by id. The TS wire contract is `{ cancelled:
    /// boolean }` - an unknown or already-settled child id answers `false`, never an error.
    pub(crate) async fn handle_cancel_rlm_child(&self, payload: &Value) -> DaemonResponse {
        if let Err(response) = self.require_created("cancel_rlm_child") {
            return response;
        }
        let Some(child_id) = payload.get("childId").and_then(Value::as_str) else {
            return response_failure(
                None,
                "cancel_rlm_child",
                "cancel_rlm_child requires a childId",
                None,
            );
        };
        let cancelled = self.engine.cancel_rlm_child(child_id).await;
        response_success(
            None,
            "cancel_rlm_child",
            Some(json!({ "cancelled": cancelled })),
        )
    }

    /// `delete_rlm_subagent`: delete one inactive child by id. The TS
    /// wire contract is `{ deleted: boolean }`, plus `reason: "running"`
    /// when a live child refused the delete; a teardown failure surfaces as the command failure.
    pub(crate) async fn handle_delete_rlm_subagent(&self, payload: &Value) -> DaemonResponse {
        if let Err(response) = self.require_created("delete_rlm_subagent") {
            return response;
        }
        let Some(child_id) = payload.get("childId").and_then(Value::as_str) else {
            return response_failure(
                None,
                "delete_rlm_subagent",
                "delete_rlm_subagent requires a childId",
                None,
            );
        };
        match self.engine.delete_rlm_subagent(child_id).await {
            Ok("deleted") => response_success(
                None,
                "delete_rlm_subagent",
                Some(json!({ "deleted": true })),
            ),
            Ok("running") => response_success(
                None,
                "delete_rlm_subagent",
                Some(json!({ "deleted": false, "reason": "running" })),
            ),
            Ok(_) => response_success(
                None,
                "delete_rlm_subagent",
                Some(json!({ "deleted": false })),
            ),
            Err(error) => response_failure(None, "delete_rlm_subagent", &error.to_string(), None),
        }
    }

    /// `answer_user_choice { choiceId, index | cancel }`: settle one pending
    /// `rlm.ask_user_choice` question. Answers once the settlement is in the
    /// session log; a choice already settled answers "not pending".
    pub(crate) async fn handle_answer_user_choice(&self, payload: &Value) -> DaemonResponse {
        if let Err(response) = self.require_created("answer_user_choice") {
            return response;
        }
        let choice_id = payload
            .get("choiceId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let answer = if payload.get("cancel").and_then(Value::as_bool) == Some(true) {
            pa_core::session_engine::user_choice::UserChoiceAnswer::Cancel
        } else {
            match payload.get("index").and_then(Value::as_u64) {
                Some(index) => pa_core::session_engine::user_choice::UserChoiceAnswer::Index(
                    usize::try_from(index).unwrap_or(usize::MAX),
                ),
                None => {
                    return response_failure(
                        None,
                        "answer_user_choice",
                        "answer_user_choice needs an index or cancel: true",
                        None,
                    );
                }
            }
        };
        let client_id = payload
            .get("clientId")
            .and_then(Value::as_str)
            .map(str::to_string);
        let result = match &self.agent_engine {
            Some(agent_engine) => {
                // The answering caller records a settlement whose waiter
                // died with its kernel, so it needs the session the ask
                // recorded its request row into.
                let session = agent_engine
                    .session
                    .lock()
                    .await
                    .clone()
                    .map(|engine| engine.session.shared_persistence());
                match session {
                    Some(session) => {
                        agent_engine
                            .user_choices
                            .answer(choice_id, answer, client_id, &session)
                            .await
                    }
                    None => Err(anyhow::anyhow!(
                        "user choice \"{choice_id}\" is not pending"
                    )),
                }
            }
            None => Err(anyhow::anyhow!(
                "user choice \"{choice_id}\" is not pending"
            )),
        };
        match result {
            Ok(()) => response_success(None, "answer_user_choice", None),
            Err(error) => response_failure(None, "answer_user_choice", &error.to_string(), None),
        }
    }

    /// `set_rlm_max_depth`: set the session's recursion bound, optionally persisting it as the
    /// global settings default. The response is the TS `SetRlmMaxDepthResult` wire object.
    pub(crate) async fn handle_set_rlm_max_depth(&self, payload: &Value) -> DaemonResponse {
        if let Err(response) = self.require_created("set_rlm_max_depth") {
            return response;
        }
        let Some(max_depth) = payload.get("maxDepth").and_then(Value::as_u64) else {
            return response_failure(
                None,
                "set_rlm_max_depth",
                "RLM max depth must be a non-negative integer.",
                None,
            );
        };
        let global = payload.get("global").and_then(Value::as_bool) == Some(true);
        // The engine call blocks on the engine runtime (the durable
        // `rlm_max_depth_state` write takes the engine session lock), so it
        // runs on a blocking thread — a direct call would `block_on` from
        // inside the worker's runtime and die.
        let engine = std::sync::Arc::clone(&self.engine);
        let result =
            tokio::task::spawn_blocking(move || engine.set_rlm_max_depth(max_depth, global))
                .await
                .unwrap_or_else(|error| Err(anyhow::anyhow!("RLM max depth task failed: {error}")));
        match result {
            Ok(result) => response_success(None, "set_rlm_max_depth", Some(result)),
            Err(error) => response_failure(None, "set_rlm_max_depth", &error.to_string(), None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Arc;

    async fn created_worker() -> Arc<Worker> {
        let dir = std::env::temp_dir().join(format!("pa-worker-rlm-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let config = crate::worker::WorkerConfig {
            socket_path: dir.join("worker.sock"),
            supervisor_socket_path: std::path::PathBuf::new(),
            token: "token".to_string(),
            worker_instance_id: String::new(),
            active_session_id: "rlm-session".to_string(),
            agent_dir: dir.join("agent"),
            recovery_journal_path: dir.join("recovery.jsonl"),
            telemetry_disabled: None,
            script: Some(json!({ "responses": ["ack"] })),
        };
        let worker = Arc::new(Worker::new(config, None));
        let created = worker
            .dispatch(
                "create",
                &json!({ "noSession": true, "cwd": "/tmp", "name": "rlm-surface" }),
            )
            .await;
        assert!(created.success, "create failed: {created:?}");
        worker
    }

    #[tokio::test]
    async fn cancel_rlm_child_answers_the_ts_cancelled_shape() {
        let worker = created_worker().await;
        let response = worker
            .dispatch(
                "cancel_rlm_child",
                &json!({ "activeSessionId": "rlm-session", "childId": "ghost-child" }),
            )
            .await;
        assert!(response.success);
        assert_eq!(response.data, Some(json!({ "cancelled": false })));
    }

    #[tokio::test]
    async fn delete_rlm_subagent_answers_the_ts_not_found_shape() {
        let worker = created_worker().await;
        let response = worker
            .dispatch(
                "delete_rlm_subagent",
                &json!({ "activeSessionId": "rlm-session", "childId": "ghost-child" }),
            )
            .await;
        assert!(response.success);
        assert_eq!(response.data, Some(json!({ "deleted": false })));
    }

    #[tokio::test]
    async fn set_rlm_max_depth_answers_the_ts_result_shape() {
        let worker = created_worker().await;
        let response = worker
            .dispatch(
                "set_rlm_max_depth",
                &json!({ "activeSessionId": "rlm-session", "maxDepth": 3 }),
            )
            .await;
        assert!(response.success);
        assert_eq!(
            response.data,
            Some(json!({ "maxDepth": 3, "source": "chat", "globalSaved": false }))
        );

        let status = worker
            .dispatch(
                "get_rlm_max_depth_status",
                &json!({ "activeSessionId": "rlm-session" }),
            )
            .await;
        assert!(status.success);

        // The scripted harness engine owns no settings surface, so a
        // `global: true` request answers `globalSaved: false` (the real
        // agent engine writes the settings default and answers `true`).
        let response = worker
            .dispatch(
                "set_rlm_max_depth",
                &json!({ "activeSessionId": "rlm-session", "maxDepth": 4, "global": true }),
            )
            .await;
        assert!(response.success);
        assert_eq!(
            response.data,
            Some(json!({ "maxDepth": 4, "source": "chat", "globalSaved": false }))
        );
    }

    #[tokio::test]
    async fn missing_required_fields_fail() {
        let worker = created_worker().await;
        for command_type in ["cancel_rlm_child", "delete_rlm_subagent"] {
            let response = worker
                .dispatch(command_type, &json!({ "activeSessionId": "s" }))
                .await;
            assert!(
                !response.success,
                "{command_type} must fail without childId"
            );
        }
        let response = worker
            .dispatch("set_rlm_max_depth", &json!({ "activeSessionId": "s" }))
            .await;
        assert!(!response.success);
        assert_eq!(
            response.error.as_deref(),
            Some("RLM max depth must be a non-negative integer.")
        );
    }
}
