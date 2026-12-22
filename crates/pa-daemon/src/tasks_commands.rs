use serde_json::json;

use pa_core::tasks::TaskStore;
use pa_types::daemon::DaemonResponse;
use pa_types::tasks::{TaskCreateInput, TaskUpdateInput};

use crate::protocol::{response_failure, response_success};
use crate::supervisor::Supervisor;

impl Supervisor {
    fn task_store(&self) -> TaskStore {
        TaskStore::new(self.options.agent_dir.clone())
    }

    pub(crate) async fn handle_tasks_list(
        &self,
        command_id: &str,
        type_name: &str,
        include_completed: bool,
    ) -> DaemonResponse {
        let store = self.task_store();
        let read = tokio::task::spawn_blocking(move || store.list(include_completed)).await;
        match read {
            Ok(Ok(tasks)) => {
                response_success(Some(command_id), type_name, Some(json!({ "tasks": tasks })))
            }
            Ok(Err(error)) => {
                response_failure(Some(command_id), type_name, &format!("{error:#}"), None)
            }
            Err(error) => response_failure(
                Some(command_id),
                type_name,
                &format!("Task register read failed: {error}"),
                None,
            ),
        }
    }

    pub(crate) async fn handle_tasks_get(
        &self,
        command_id: &str,
        type_name: &str,
        task_id: &str,
    ) -> DaemonResponse {
        let store = self.task_store();
        let task_id = task_id.to_string();
        let read = tokio::task::spawn_blocking(move || store.get(&task_id)).await;
        match read {
            Ok(Ok(task)) => {
                response_success(Some(command_id), type_name, Some(json!({ "task": task })))
            }
            Ok(Err(error)) => {
                response_failure(Some(command_id), type_name, &format!("{error:#}"), None)
            }
            Err(error) => response_failure(
                Some(command_id),
                type_name,
                &format!("Task register read failed: {error}"),
                None,
            ),
        }
    }

    pub(crate) async fn handle_tasks_create(
        &self,
        command_id: &str,
        type_name: &str,
        input: &TaskCreateInput,
    ) -> DaemonResponse {
        let store = self.task_store();
        let input = input.clone();
        let write = tokio::task::spawn_blocking(move || store.create(input)).await;
        match write {
            Ok(Ok(task)) => {
                response_success(Some(command_id), type_name, Some(json!({ "task": task })))
            }
            Ok(Err(error)) => {
                response_failure(Some(command_id), type_name, &format!("{error:#}"), None)
            }
            Err(error) => response_failure(
                Some(command_id),
                type_name,
                &format!("Task register write failed: {error}"),
                None,
            ),
        }
    }

    pub(crate) async fn handle_tasks_update(
        &self,
        command_id: &str,
        type_name: &str,
        task_id: &str,
        input: &TaskUpdateInput,
    ) -> DaemonResponse {
        let store = self.task_store();
        let task_id = task_id.to_string();
        let input = input.clone();
        let write = tokio::task::spawn_blocking(move || store.update(&task_id, input)).await;
        match write {
            Ok(Ok(task)) => {
                response_success(Some(command_id), type_name, Some(json!({ "task": task })))
            }
            Ok(Err(error)) => {
                response_failure(Some(command_id), type_name, &format!("{error:#}"), None)
            }
            Err(error) => response_failure(
                Some(command_id),
                type_name,
                &format!("Task register write failed: {error}"),
                None,
            ),
        }
    }
}
