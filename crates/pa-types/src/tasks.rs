use serde::{Deserialize, Serialize};

use crate::JsonMap;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    #[default]
    Inbox,
    Queued,
    Active,
    Waiting,
    Paused,
    Done,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Task {
    pub id: String,
    pub title: String,
    pub description: String,
    pub area: String,
    pub status: TaskStatus,
    pub owner_session_id: Option<String>,
    pub worker_session_id: Option<String>,
    pub next_action: String,
    pub blocker: String,
    pub completion_note: String,
    pub created_at: String,
    pub updated_at: String,
    pub revision: u64,
    #[serde(flatten)]
    pub rest: JsonMap,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TaskCreateInput {
    pub title: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub area: String,
    pub owner_session_id: Option<String>,
    pub worker_session_id: Option<String>,
    #[serde(default)]
    pub next_action: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TaskUpdateInput {
    pub title: Option<String>,
    pub description: Option<String>,
    pub area: Option<String>,
    pub status: Option<TaskStatus>,
    pub owner_session_id: Option<String>,
    pub worker_session_id: Option<String>,
    pub next_action: Option<String>,
    pub blocker: Option<String>,
    pub completion_note: Option<String>,
    pub expected_revision: Option<u64>,
}
