use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::session::CustomMessage;
use crate::JsonMap;

use super::artifact::UpdateId;
use super::marker::UpdateSupervisorIdentity;

pub const UPDATE_ROSTER_FORMAT_VERSION: u64 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateRosterBinary {
    pub from_version: String,
    pub to_version: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum UpdateRosterSessionKind {
    TopLevel,
    Subagent,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UpdateRosterQueue {
    #[serde(default)]
    pub next_turn: Vec<CustomMessage>,
    pub actions: Value,
}

#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct UpdateRosterInFlight {
    pub streaming: bool,
    pub compacting: bool,
    pub bash_running: bool,
    pub rlm_children: bool,
    pub retrying: bool,
    pub prompt_in_flight: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UpdateRosterSession {
    pub session_id: String,
    pub active_session_id: String,
    pub session_file: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub kind: UpdateRosterSessionKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<String>,
    pub rlm_depth: u32,
    pub cwd: String,
    pub runtime_config: Value,
    pub queue: UpdateRosterQueue,
    pub in_flight: UpdateRosterInFlight,
    pub should_resume: bool,
    #[serde(flatten)]
    pub rest: JsonMap,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateRosterWorker {
    pub worker_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_instance_id: Option<String>,
    pub sessions: Vec<String>,
    pub launch_env: BTreeMap<String, String>,
    #[serde(flatten)]
    pub rest: JsonMap,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UpdateRosterSubagentStatus {
    Running,
    Completed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateRosterSubagent {
    pub child_id: String,
    pub session_id: String,
    pub parent_session_id: String,
    pub name: String,
    pub status: UpdateRosterSubagentStatus,
    pub depth: u32,
    pub session_file: String,
    pub display_file: String,
    #[serde(flatten)]
    pub rest: JsonMap,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UpdateHeartbeatDeliveryMode {
    Steer,
    #[serde(rename = "follow_up")]
    FollowUp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UpdateHeartbeatStatus {
    Active,
    Paused,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateRosterHeartbeat {
    pub job_id: String,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub schedule: String,
    pub delivery_mode: UpdateHeartbeatDeliveryMode,
    pub status: UpdateHeartbeatStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_run_at: Option<String>,
    #[serde(flatten)]
    pub rest: JsonMap,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UpdateRoster {
    pub format_version: u64,
    pub update_id: UpdateId,
    pub socket_path: String,
    pub created_at: String,
    pub supervisor: UpdateSupervisorIdentity,
    pub binary: UpdateRosterBinary,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sessions: Vec<UpdateRosterSession>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub workers: Vec<UpdateRosterWorker>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subagents: Vec<UpdateRosterSubagent>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub heartbeats: Vec<UpdateRosterHeartbeat>,
    #[serde(flatten)]
    pub rest: JsonMap,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rt<T: serde::Serialize + for<'de> serde::Deserialize<'de>>(json: &str) {
        let original: serde_json::Value = serde_json::from_str(json).unwrap();
        let parsed: T = serde_json::from_str(json).expect("deserialize");
        let out = serde_json::to_string(&parsed).expect("serialize");
        let reparsed: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(original, reparsed, "round trip changed the value: {out}");
    }

    const ROSTER_JSON: &str = r#"{
        "format_version": 1,
        "update_id": "018f1234-abcd-7abc-8def-0123456789ab",
        "socket_path": "/tmp/prime-agent-1000/daemon.sock",
        "created_at": "2026-10-01T12:00:00Z",
        "supervisor": {"pid": 4242, "process_start_id": "4242/170000", "generation": "gen-7"},
        "binary": {"from_version": "0.9.5", "to_version": "0.9.6"},
        "sessions": [
            {
                "session_id": "01a0b4f6-0000-7000-8000-000000000001",
                "active_session_id": "a-1",
                "session_file": "~/.prime/agent/sessions/01a0b4f6-0000-7000-8000-000000000001.jsonl",
                "name": "worker-1",
                "kind": "top-level",
                "rlm_depth": 0,
                "cwd": "/home/ubuntu/prime-agent-rs",
                "runtime_config": {"model": "glm-5.3"},
                "queue": {"next_turn": [], "actions": {"pending": []}},
                "in_flight": {
                    "streaming": false, "compacting": false, "bash_running": true,
                    "rlm_children": false, "retrying": false, "prompt_in_flight": false
                },
                "should_resume": true
            },
            {
                "session_id": "01a0b4f6-0000-7000-8000-000000000002",
                "active_session_id": "a-2",
                "session_file": "~/.prime/agent/sessions/01a0b4f6-0000-7000-8000-000000000002.jsonl",
                "kind": "subagent",
                "parent_session_id": "01a0b4f6-0000-7000-8000-000000000001",
                "rlm_depth": 1,
                "cwd": "/home/ubuntu/prime-agent-rs",
                "runtime_config": {},
                "queue": {"next_turn": [], "actions": {}},
                "in_flight": {
                    "streaming": false, "compacting": false, "bash_running": false,
                    "rlm_children": false, "retrying": false, "prompt_in_flight": false
                },
                "should_resume": false
            }
        ],
        "workers": [
            {
                "worker_id": "w-1",
                "worker_instance_id": "w-1-abc",
                "sessions": ["01a0b4f6-0000-7000-8000-000000000001"],
                "launch_env": {"PRIME_AGENT_SESSION_DIR": "/tmp/sess"}
            }
        ],
        "subagents": [
            {
                "child_id": "c-1",
                "session_id": "01a0b4f6-0000-7000-8000-000000000002",
                "parent_session_id": "01a0b4f6-0000-7000-8000-000000000001",
                "name": "api-reviewer",
                "status": "completed",
                "depth": 2,
                "session_file": "~/.prime/agent/sessions/01a0b4f6-0000-7000-8000-000000000002.jsonl",
                "display_file": "~/.prime/agent/session-artifacts/01a0b4f6-0000-7000-8000-000000000002/rlm-subagent.json"
            }
        ],
        "heartbeats": [
            {
                "job_id": "j-1",
                "session_id": "01a0b4f6-0000-7000-8000-000000000001",
                "label": "watch builds",
                "schedule": "every 5m",
                "delivery_mode": "steer",
                "status": "active",
                "next_run_at": "2026-10-01T12:05:00Z"
            },
            {
                "job_id": "j-2",
                "session_id": "01a0b4f6-0000-7000-8000-000000000002",
                "schedule": "every 1h",
                "delivery_mode": "follow_up",
                "status": "paused",
                "next_run_at": "2026-10-01T13:00:00Z"
            }
        ]
    }"#;

    #[test]
    fn roster_roundtrip_spec_shape() {
        rt::<UpdateRoster>(ROSTER_JSON);
    }

    #[test]
    fn queue_next_turn_carries_custom_messages() {
        rt::<UpdateRosterQueue>(
            r#"{"next_turn":[{"customType":"queued.note","content":"finish the build","display":true,"timestamp":1790856000000}],"actions":{"a":1}}"#,
        );
    }
}
