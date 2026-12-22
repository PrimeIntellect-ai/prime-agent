use std::sync::Arc;

use serde_json::{json, Map, Value};

use pa_types::tasks::{Task, TaskCreateInput, TaskStatus, TaskUpdateInput};

use crate::kernel::shared::{host_handler, HostRequestHandlers};
use crate::tasks::TaskStore;

pub(crate) fn register_tasks_host_handlers(
    store: &Arc<TaskStore>,
    session_id: &str,
    handlers: &mut HostRequestHandlers,
) {
    for request_type in ["tasks.list", "tasks.get", "tasks.create", "tasks.update"] {
        let store = Arc::clone(store);
        let session_id = session_id.to_string();
        handlers.register(
            request_type,
            host_handler(move |payload| {
                let store = Arc::clone(&store);
                let session_id = session_id.clone();
                let data = payload.data;
                Box::pin(async move {
                    tokio::task::spawn_blocking(move || {
                        handle_tasks_host_request(request_type, &data, &store, &session_id)
                    })
                    .await
                    .map_err(|error| anyhow::anyhow!("Task register request failed: {error}"))?
                })
            }),
        );
    }
}

fn handle_tasks_host_request(
    request_type: &str,
    payload: &Value,
    store: &TaskStore,
    session_id: &str,
) -> anyhow::Result<Value> {
    let Some(record) = payload.as_object() else {
        anyhow::bail!("{request_type} payload must be an object");
    };
    match request_type {
        "tasks.list" => {
            let include_completed = match record.get("include_completed") {
                None | Some(Value::Null) => false,
                Some(Value::Bool(value)) => *value,
                Some(_) => {
                    anyhow::bail!("tasks.list include_completed must be a boolean when provided");
                }
            };
            let tasks = store.list(include_completed)?;
            Ok(json!({
                "tasks": tasks.iter().map(task_host_response).collect::<Vec<_>>(),
            }))
        }
        "tasks.get" => {
            let id = required_string(record, "tasks.get", "id")?;
            let task = store.get(&id)?;
            Ok(json!({ "task": task_host_response(&task) }))
        }
        "tasks.create" => {
            let mut input = TaskCreateInput {
                title: required_string(record, "tasks.create", "title")?,
                description: default_string(record, "tasks.create", "description")?,
                area: default_string(record, "tasks.create", "area")?,
                owner_session_id: optional_string(record, "tasks.create", "owner_session_id")?,
                worker_session_id: optional_string(record, "tasks.create", "worker_session_id")?,
                next_action: default_string(record, "tasks.create", "next_action")?,
            };
            if input.owner_session_id.is_none() {
                input.owner_session_id = Some(session_id.to_string());
            }
            let task = store.create(input)?;
            Ok(json!({ "task": task_host_response(&task) }))
        }
        "tasks.update" => {
            let id = required_string(record, "tasks.update", "id")?;
            let input = TaskUpdateInput {
                title: optional_string(record, "tasks.update", "title")?,
                description: optional_string(record, "tasks.update", "description")?,
                area: optional_string(record, "tasks.update", "area")?,
                status: optional_status(record)?,
                owner_session_id: optional_string(record, "tasks.update", "owner_session_id")?,
                worker_session_id: optional_string(record, "tasks.update", "worker_session_id")?,
                next_action: optional_string(record, "tasks.update", "next_action")?,
                blocker: optional_string(record, "tasks.update", "blocker")?,
                completion_note: optional_string(record, "tasks.update", "completion_note")?,
                expected_revision: optional_revision(record)?,
            };
            let task = store.update(&id, input)?;
            Ok(json!({ "task": task_host_response(&task) }))
        }
        _ => anyhow::bail!("unknown tasks request type \"{request_type}\""),
    }
}

fn task_host_response(task: &Task) -> Value {
    json!({
        "id": task.id,
        "title": task.title,
        "description": task.description,
        "area": task.area,
        "status": task.status,
        "owner_session_id": task.owner_session_id,
        "worker_session_id": task.worker_session_id,
        "next_action": task.next_action,
        "blocker": task.blocker,
        "completion_note": task.completion_note,
        "created_at": task.created_at,
        "updated_at": task.updated_at,
        "revision": task.revision,
    })
}

fn required_string(
    record: &Map<String, Value>,
    request_type: &str,
    name: &str,
) -> anyhow::Result<String> {
    match record.get(name) {
        Some(Value::String(value)) => Ok(value.clone()),
        _ => anyhow::bail!("{request_type} {name} must be a string"),
    }
}

fn default_string(
    record: &Map<String, Value>,
    request_type: &str,
    name: &str,
) -> anyhow::Result<String> {
    match record.get(name) {
        None | Some(Value::Null) => Ok(String::new()),
        Some(Value::String(value)) => Ok(value.clone()),
        Some(_) => anyhow::bail!("{request_type} {name} must be a string when provided"),
    }
}

fn optional_string(
    record: &Map<String, Value>,
    request_type: &str,
    name: &str,
) -> anyhow::Result<Option<String>> {
    match record.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => anyhow::bail!("{request_type} {name} must be a string when provided"),
    }
}

fn optional_status(record: &Map<String, Value>) -> anyhow::Result<Option<TaskStatus>> {
    match record.get("status") {
        None | Some(Value::Null) => Ok(None),
        Some(value) => serde_json::from_value(value.clone())
            .map(Some)
            .map_err(|error| anyhow::anyhow!("tasks.update status is invalid: {error}")),
    }
}

fn optional_revision(record: &Map<String, Value>) -> anyhow::Result<Option<u64>> {
    match record.get("expected_revision") {
        None | Some(Value::Null) => Ok(None),
        Some(value) => serde_json::from_value(value.clone())
            .map(Some)
            .map_err(|error| anyhow::anyhow!("tasks.update expected_revision is invalid: {error}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_maps_fields_and_validates_the_owner_default() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = TaskStore::new(dir.path().join("agent"));

        let created = handle_tasks_host_request(
            "tasks.create",
            &json!({ "title": "Ship the notes", "area": "release", "next_action": "open the draft" }),
            &store,
            "session-a",
        )
        .unwrap();
        assert_eq!(created["task"]["id"], "T-0001");
        assert_eq!(created["task"]["area"], "release");
        assert_eq!(created["task"]["next_action"], "open the draft");
        assert_eq!(created["task"]["owner_session_id"], "session-a");

        let owned = handle_tasks_host_request(
            "tasks.create",
            &json!({ "title": "Owned elsewhere", "owner_session_id": "session-b" }),
            &store,
            "session-a",
        )
        .unwrap();
        assert_eq!(owned["task"]["owner_session_id"], "session-b");

        let unowned = handle_tasks_host_request(
            "tasks.create",
            &json!({ "title": "Unowned", "owner_session_id": "" }),
            &store,
            "session-a",
        )
        .unwrap();
        assert!(unowned["task"]["owner_session_id"].is_null());
    }

    #[test]
    fn update_and_list_translate_their_flags() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = TaskStore::new(dir.path().join("agent"));
        handle_tasks_host_request(
            "tasks.create",
            &json!({ "title": "Ship the notes" }),
            &store,
            "session-a",
        )
        .unwrap();

        let updated = handle_tasks_host_request(
            "tasks.update",
            &json!({
                "id": "T-0001",
                "status": "done",
                "completion_note": "PR #21 merged",
                "expected_revision": 1,
            }),
            &store,
            "session-a",
        )
        .unwrap();
        assert_eq!(updated["task"]["status"], "done");
        assert_eq!(updated["task"]["revision"], 2);

        let stale = handle_tasks_host_request(
            "tasks.update",
            &json!({ "id": "T-0001", "next_action": "retry", "expected_revision": 1 }),
            &store,
            "session-a",
        )
        .unwrap_err();
        assert!(stale.to_string().contains("changed"));

        let open =
            handle_tasks_host_request("tasks.list", &json!({}), &store, "session-a").unwrap();
        assert_eq!(open["tasks"].as_array().unwrap().len(), 0);
        let all = handle_tasks_host_request(
            "tasks.list",
            &json!({ "include_completed": true }),
            &store,
            "session-a",
        )
        .unwrap();
        assert_eq!(all["tasks"].as_array().unwrap().len(), 1);

        let fetched =
            handle_tasks_host_request("tasks.get", &json!({ "id": "T-0001" }), &store, "session-a")
                .unwrap();
        assert_eq!(fetched["task"]["completion_note"], "PR #21 merged");
        assert_eq!(fetched["task"]["created_at"], all["tasks"][0]["created_at"]);
    }

    #[test]
    fn invalid_payloads_answer_typed_errors() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = TaskStore::new(dir.path().join("agent"));

        let error =
            handle_tasks_host_request("tasks.create", &json!({ "title": 42 }), &store, "session-a")
                .unwrap_err();
        assert!(error
            .to_string()
            .contains("tasks.create title must be a string"));

        let error = handle_tasks_host_request(
            "tasks.update",
            &json!({ "id": "T-0001", "status": "finished" }),
            &store,
            "session-a",
        )
        .unwrap_err();
        assert!(error.to_string().contains("tasks.update status is invalid"));
    }
}
