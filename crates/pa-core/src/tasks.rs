use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use pa_types::tasks::{Task, TaskCreateInput, TaskStatus, TaskUpdateInput};
use pa_types::JsonMap;
use serde::{Deserialize, Serialize};

use crate::platform::lock_dir::LockDir;
use crate::settings::storage::{atomic_write_with, AtomicWriteOptions};

#[derive(Debug, Clone)]
pub struct TaskStore {
    path: PathBuf,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TaskState {
    version: u32,
    next_id: u64,
    tasks: Vec<Task>,
    #[serde(flatten)]
    rest: JsonMap,
}

impl Default for TaskState {
    fn default() -> Self {
        Self {
            version: 1,
            next_id: 1,
            tasks: Vec::new(),
            rest: JsonMap::new(),
        }
    }
}

impl TaskStore {
    #[must_use]
    pub fn new(agent_dir: impl Into<PathBuf>) -> Self {
        Self {
            path: agent_dir.into().join("tasks.json"),
        }
    }

    /// # Errors
    ///
    /// Returns filesystem errors or an invalid task document; never replaces corrupt data.
    pub fn list(&self, include_completed: bool) -> Result<Vec<Task>> {
        Ok(self
            .read()?
            .tasks
            .into_iter()
            .filter(|task| {
                include_completed
                    || !matches!(task.status, TaskStatus::Done | TaskStatus::Cancelled)
            })
            .collect())
    }

    /// # Errors
    ///
    /// Returns an error for an unknown ID or an unreadable task document.
    pub fn get(&self, id: &str) -> Result<Task> {
        self.read()?
            .tasks
            .into_iter()
            .find(|task| task.id == id)
            .with_context(|| format!("Task {id} not found"))
    }

    /// # Errors
    ///
    /// Returns an error for a blank title, lock contention, invalid existing data, or I/O failure.
    pub fn create(&self, input: TaskCreateInput) -> Result<Task> {
        let title = input.title.trim().to_string();
        if title.is_empty() {
            bail!("Task title must not be empty");
        }
        self.mutate(|state| {
            let id = format!("T-{:04}", state.next_id);
            state.next_id = state.next_id.checked_add(1).context("Task IDs exhausted")?;
            let now = crate::session::manager::format_iso_now();
            let task = Task {
                id,
                title,
                description: input.description,
                area: input.area,
                status: TaskStatus::Inbox,
                owner_session_id: normalize_session_id(input.owner_session_id),
                worker_session_id: normalize_session_id(input.worker_session_id),
                next_action: input.next_action,
                blocker: String::new(),
                completion_note: String::new(),
                created_at: now.clone(),
                updated_at: now,
                revision: 1,
                rest: JsonMap::new(),
            };
            state.tasks.push(task.clone());
            Ok(task)
        })
    }

    /// # Errors
    ///
    /// Returns an error for an unknown task, stale revision, invalid update, lock contention,
    /// invalid existing data, or I/O failure. Rejected patches leave the register unchanged.
    pub fn update(&self, id: &str, input: TaskUpdateInput) -> Result<Task> {
        self.mutate(|state| {
            let task = state
                .tasks
                .iter_mut()
                .find(|task| task.id == id)
                .with_context(|| format!("Task {id} not found"))?;
            if input
                .expected_revision
                .is_some_and(|revision| revision != task.revision)
            {
                bail!("Task {id} changed; reload it before editing");
            }
            if let Some(title) = input.title {
                let title = title.trim();
                if title.is_empty() {
                    bail!("Task title must not be empty");
                }
                task.title = title.to_string();
            }
            if let Some(description) = input.description {
                task.description = description;
            }
            if let Some(area) = input.area {
                task.area = area;
            }
            if let Some(owner) = input.owner_session_id {
                task.owner_session_id = normalize_session_id(Some(owner));
            }
            if let Some(worker) = input.worker_session_id {
                task.worker_session_id = normalize_session_id(Some(worker));
            }
            if let Some(next_action) = input.next_action {
                task.next_action = next_action;
            }
            if let Some(blocker) = input.blocker {
                task.blocker = blocker;
            }
            if input.status == Some(TaskStatus::Done)
                && task.status != TaskStatus::Done
                && input
                    .completion_note
                    .as_ref()
                    .is_none_or(|note| note.trim().is_empty())
            {
                bail!(
                    "Completing a task requires a completion note describing the achieved outcome"
                );
            }
            let status = input.status.unwrap_or(task.status);
            if matches!(task.status, TaskStatus::Done | TaskStatus::Cancelled)
                && !matches!(status, TaskStatus::Done | TaskStatus::Cancelled)
            {
                if input
                    .completion_note
                    .as_ref()
                    .is_some_and(|note| !note.trim().is_empty())
                {
                    bail!("Reopening a task clears its completion note; omit completion_note");
                }
                task.completion_note.clear();
            } else if let Some(note) = input.completion_note {
                task.completion_note = note;
            }
            if status == TaskStatus::Done && task.completion_note.trim().is_empty() {
                bail!("A completed task must retain its completion note");
            }
            task.status = status;
            task.updated_at = crate::session::manager::format_iso_now();
            task.revision = task
                .revision
                .checked_add(1)
                .context("Task revision exhausted")?;
            Ok(task.clone())
        })
    }

    fn read(&self) -> Result<TaskState> {
        let raw = match fs::read_to_string(&self.path) {
            Ok(raw) => raw,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(TaskState::default());
            }
            Err(error) => return Err(error).context("Cannot read task register"),
        };
        let state: TaskState = serde_json::from_str(&raw).context("Invalid task register")?;
        if state.version != 1 {
            bail!("Unsupported task register version {}", state.version);
        }
        Ok(state)
    }

    fn mutate(&self, mutation: impl FnOnce(&mut TaskState) -> Result<Task>) -> Result<Task> {
        let parent = self
            .path
            .parent()
            .context("Task register has no directory")?;
        crate::platform::perms::create_dir_all_private(parent)?;
        let guard = LockDir::acquire_owned_retrying(
            &self.path,
            Duration::from_secs(30),
            100,
            Duration::from_millis(10),
        )?;
        let mut state = self.read()?;
        let result = mutation(&mut state)?;
        let serialized = format!("{}\n", serde_json::to_string_pretty(&state)?);
        guard.ensure_owned()?;
        atomic_write_with(&self.path, &serialized, AtomicWriteOptions { fsync: true })
            .context("Cannot persist task register")?;
        Ok(result)
    }
}

fn normalize_session_id(value: Option<String>) -> Option<String> {
    value.and_then(|value| {
        let value = value.trim();
        (!value.is_empty()).then(|| value.to_string())
    })
}

#[cfg(test)]
mod tests;
