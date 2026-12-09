use std::fmt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::JsonMap;

use super::state::UpdateState;

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct UpdateId(pub String);

impl fmt::Display for UpdateId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<String> for UpdateId {
    fn from(id: String) -> Self {
        UpdateId(id)
    }
}

impl AsRef<str> for UpdateId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateProcessIdentity {
    pub pid: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process_start_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supervisor_generation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supervisor_owner_token: Option<String>,
    #[serde(flatten)]
    pub rest: JsonMap,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateIntent {
    pub update_id: UpdateId,
    pub pid: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process_start_id: Option<String>,
    pub heartbeat_at: String,
    #[serde(flatten)]
    pub rest: JsonMap,
}

pub const UPDATE_ROSTER_ENV: &str = "PRIME_AGENT_UPDATE_ROSTER";

pub const UPDATE_STATUS_FORMAT_VERSION: u64 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateStatusCounts {
    pub total: u64,
    pub restored: u64,
    pub resumed: u64,
    pub failed: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateStatusFailure {
    pub session_file: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonUpdateResume {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update_id: Option<UpdateId>,
    pub complete: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateStatus {
    pub version: u64,
    pub update_id: UpdateId,
    pub socket_path: String,
    pub state: UpdateState,
    #[serde(default)]
    pub epoch: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coordinator: Option<UpdateProcessIdentity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub predecessor: Option<UpdateProcessIdentity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub successor: Option<UpdateProcessIdentity>,
    pub counts: UpdateStatusCounts,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failures: Vec<UpdateStatusFailure>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    pub started_at: String,
    pub updated_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heartbeat_at: Option<String>,
    #[serde(flatten)]
    pub rest: JsonMap,
}

#[must_use]
pub fn update_restarts_dir(agent_dir: &Path) -> PathBuf {
    agent_dir.join("update-restarts")
}

#[must_use]
pub fn socket_update_dir(agent_dir: &Path, socket_hash: &str) -> PathBuf {
    update_restarts_dir(agent_dir).join(socket_hash)
}

#[must_use]
pub fn update_intent_path(socket_dir: &Path) -> PathBuf {
    socket_dir.join("intent.json")
}

#[must_use]
pub fn update_status_path(socket_dir: &Path) -> PathBuf {
    socket_dir.join("status.json")
}

#[must_use]
pub fn update_prepared_dir(socket_dir: &Path, update_id: &UpdateId) -> PathBuf {
    socket_dir.join("prepared").join(update_id.as_ref())
}

#[must_use]
pub fn update_roster_path(prepared_dir: &Path) -> PathBuf {
    prepared_dir.join("roster.json")
}

#[must_use]
pub fn update_marker_path(prepared_dir: &Path) -> PathBuf {
    prepared_dir.join("marker.json")
}

#[must_use]
pub fn legacy_update_restarts_dir(agent_dir: &Path) -> PathBuf {
    agent_dir.join("daemon-update-restarts")
}

#[must_use]
pub fn legacy_update_restart_status(agent_dir: &Path) -> PathBuf {
    agent_dir.join("daemon-update-restart.json")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_defaults_accept_ts_minimal_file() {
        // A TS-era status file (no epoch, no failures) parses and keeps unknown fields.
        let parsed: UpdateStatus = serde_json::from_str(
            r#"{"version":1,"updateId":"r1","socketPath":"/s","state":"complete","counts":{"total":0,"restored":0,"resumed":0,"failed":0},"startedAt":"a","updatedAt":"b","requestId":"r1"}"#,
        )
        .unwrap();
        assert_eq!(parsed.epoch, 0);
        assert!(parsed.failures.is_empty());
        assert_eq!(
            parsed.rest.get("requestId").and_then(|v| v.as_str()),
            Some("r1")
        );
    }

    #[test]
    fn artifact_path_layout_matches_spec() {
        let agent_dir = Path::new("/ad");
        let socket_dir = socket_update_dir(agent_dir, "deadbeef");
        assert_eq!(socket_dir, Path::new("/ad/update-restarts/deadbeef"));
        assert_eq!(
            update_intent_path(&socket_dir),
            Path::new("/ad/update-restarts/deadbeef/intent.json")
        );
        assert_eq!(
            update_status_path(&socket_dir),
            Path::new("/ad/update-restarts/deadbeef/status.json")
        );
        let update_id = UpdateId::from(String::from("018f1"));
        let prepared = update_prepared_dir(&socket_dir, &update_id);
        assert_eq!(
            prepared,
            Path::new("/ad/update-restarts/deadbeef/prepared/018f1")
        );
        assert_eq!(update_roster_path(&prepared), prepared.join("roster.json"));
        assert_eq!(update_marker_path(&prepared), prepared.join("marker.json"));
        assert_eq!(
            legacy_update_restarts_dir(agent_dir),
            Path::new("/ad/daemon-update-restarts")
        );
        assert_eq!(
            legacy_update_restart_status(agent_dir),
            Path::new("/ad/daemon-update-restart.json")
        );
    }
}
