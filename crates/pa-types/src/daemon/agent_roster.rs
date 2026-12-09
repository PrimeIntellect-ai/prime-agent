use crate::JsonMap;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentRosterStatus {
    Running,
    Idle,
    Inactive,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AgentStatusInput {
    pub resident: bool,
    pub queued_child: bool,
    pub busy: bool,
}

#[must_use]
pub fn classify_agent_status(input: AgentStatusInput) -> AgentRosterStatus {
    if input.queued_child {
        return AgentRosterStatus::Running;
    }
    if !input.resident {
        return AgentRosterStatus::Inactive;
    }
    if input.busy {
        AgentRosterStatus::Running
    } else {
        AgentRosterStatus::Idle
    }
}

#[must_use]
pub fn classify_session_roster_status(
    resident: bool,
    activity: &str,
    session_active: bool,
    queued_child: bool,
) -> AgentRosterStatus {
    classify_agent_status(AgentStatusInput {
        resident,
        queued_child,
        busy: activity == "working" || session_active,
    })
}

pub fn classify_summary_value(summary: &Value, queued_child: bool) -> AgentRosterStatus {
    let resident = summary
        .get("activeSessionId")
        .is_some_and(|id| !id.is_null() && id.as_str() != Some(""));
    let activity = summary
        .get("activity")
        .and_then(Value::as_str)
        .unwrap_or("idle");
    let session_active = summary
        .get("isSessionActive")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    classify_session_roster_status(resident, activity, session_active, queued_child)
}

#[must_use]
pub fn roster_agent_id(
    session_id: &str,
    runtime_kind: &str,
    rlm_child_id: Option<&str>,
    parent_key: Option<&str>,
) -> String {
    if runtime_kind == "subagent" {
        if let Some(child_id) = rlm_child_id {
            return match parent_key {
                Some(key) if !key.is_empty() => format!("{key}#{child_id}"),
                _ => child_id.to_string(),
            };
        }
    }
    session_id.to_string()
}

pub fn roster_agent_id_for_summary(summary: &Value) -> String {
    let session_id = summary
        .get("sessionId")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let runtime_kind = summary
        .get("runtimeKind")
        .and_then(Value::as_str)
        .unwrap_or("top-level");
    let child_id = summary.get("rlmChildId").and_then(Value::as_str);
    let parent_key = summary
        .get("parentSessionPath")
        .and_then(Value::as_str)
        .filter(|path| !path.is_empty())
        .or_else(|| {
            summary
                .get("parentActiveSessionId")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
        });
    roster_agent_id(session_id, runtime_kind, child_id, parent_key)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionActivityOptions {
    pub heartbeat_label: String,
    pub idle_label: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChildOutcomeSummary {
    pub task_state: String,
    pub replied_since_task: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer_preview: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl ChildOutcomeSummary {
    pub fn stamp_onto_summary(&self, object: &mut JsonMap) {
        object.insert(
            "taskState".to_string(),
            Value::String(self.task_state.clone()),
        );
        object.insert(
            "repliedSinceTask".to_string(),
            Value::Bool(self.replied_since_task),
        );
        match &self.answer_preview {
            Some(preview) => {
                object.insert("answerPreview".to_string(), Value::String(preview.clone()));
            }
            None => {
                object.remove("answerPreview");
            }
        }
        match &self.error {
            Some(error) => {
                object.insert("error".to_string(), Value::String(error.clone()));
            }
            None => {
                object.remove("error");
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChildRosterOutcome {
    Running,
    Completed { answer_preview: Option<String> },
    Error { detail: Option<String> },
    Cancelled { detail: Option<String> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildRosterState {
    pub outcome: ChildRosterOutcome,
    pub replied_since_task: Option<bool>,
}

fn non_empty_summary_str<'a>(summary: &'a Value, name: &str) -> Option<&'a str> {
    summary
        .get(name)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn live_running_activity(summary: &Value) -> Option<&'static str> {
    let active = |name: &str| summary.get(name).and_then(Value::as_bool) == Some(true);
    if active("isCompacting") {
        return Some("compacting");
    }
    if active("isStreaming") {
        return Some(if active("isRunningTools") {
            "running tools"
        } else {
            "thinking"
        });
    }
    if active("isRunningTools") {
        return Some("running tools");
    }
    if active("isBashRunning") {
        return Some("running bash");
    }
    if active("hasRunningSubagents") {
        return Some("subagents running");
    }
    if summary.get("activity").and_then(Value::as_str) == Some("working") {
        return Some("working");
    }
    None
}

#[must_use]
pub fn session_activity_detail(summary: &Value, options: &SessionActivityOptions) -> String {
    let str_field = |name: &str| summary.get(name).and_then(Value::as_str);
    let active = |name: &str| summary.get(name).and_then(Value::as_bool) == Some(true);
    if let Some(worker_state) = str_field("workerState") {
        if str_field("statusLabel").is_none() && worker_state != "ready" {
            return worker_state.to_string();
        }
    }
    if let Some(running) = live_running_activity(summary) {
        if running != "working" {
            return running.to_string();
        }
    }
    if str_field("lifecycle") == Some("archived") {
        return "archived".to_string();
    }
    if active("hasActiveHeartbeat") {
        return options.heartbeat_label.clone();
    }
    if str_field("activity") == Some("working") {
        return "working".to_string();
    }
    if str_field("taskState") == Some("running") {
        return "running".to_string();
    }
    if str_field("taskState") == Some("error") {
        return "error".to_string();
    }
    if str_field("taskState") == Some("cancelled") {
        return "cancelled".to_string();
    }
    if str_field("runtimeKind") == Some("subagent") && active("repliedSinceTask") {
        return "replied".to_string();
    }
    if str_field("taskState") == Some("completed") {
        return "completed".to_string();
    }
    options.idle_label.clone()
}

#[must_use]
pub fn classify_child_roster_state(summary: &Value) -> Option<ChildRosterState> {
    let task_state = non_empty_summary_str(summary, "taskState");
    let replied_since_task = summary.get("repliedSinceTask").and_then(Value::as_bool);
    let answer_preview = non_empty_summary_str(summary, "answerPreview").map(str::to_string);
    let error = non_empty_summary_str(summary, "error").map(str::to_string);
    let worker_failed = non_empty_summary_str(summary, "workerState") == Some("failed");

    if task_state == Some("running") {
        return Some(ChildRosterState {
            outcome: ChildRosterOutcome::Running,
            replied_since_task,
        });
    }
    if live_running_activity(summary).is_some()
        && (task_state.is_some() || answer_preview.is_some() || error.is_some())
    {
        return Some(ChildRosterState {
            outcome: ChildRosterOutcome::Running,
            replied_since_task,
        });
    }
    let outcome = match task_state {
        Some("completed") => ChildRosterOutcome::Completed { answer_preview },
        Some("error") => ChildRosterOutcome::Error { detail: error },
        Some("cancelled") => ChildRosterOutcome::Cancelled { detail: error },
        _ if worker_failed => ChildRosterOutcome::Error { detail: error },
        _ => return None,
    };
    Some(ChildRosterState {
        outcome,
        replied_since_task,
    })
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentRosterEntry {
    pub agent_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queued_child: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seeded_cwd: Option<bool>,
    pub summary: Value,
    pub status: AgentRosterStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_heard_from_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_id: Option<String>,
    #[serde(flatten)]
    pub rest: JsonMap,
}

#[must_use]
pub fn slim_roster_summary(summary: Value) -> Value {
    let mut summary = summary;
    if let Value::Object(map) = &mut summary {
        map.remove("streamingMessage");
        map.remove("sessionActions");
        map.remove("diagnostics");
    }
    summary
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn status_formula_matches_ts() {
        use AgentRosterStatus::*;
        let input = |resident, queued_child, busy| AgentStatusInput {
            resident,
            queued_child,
            busy,
        };
        assert_eq!(classify_agent_status(input(false, false, false)), Inactive);
        assert_eq!(classify_agent_status(input(false, true, false)), Running);
        assert_eq!(classify_agent_status(input(true, false, false)), Idle);
        assert_eq!(classify_agent_status(input(true, false, true)), Running);
        assert_eq!(classify_agent_status(input(true, true, false)), Running);
    }

    #[test]
    fn session_classification_reads_activity_and_active_turn() {
        let summary = json!({ "activeSessionId": "a1", "activity": "working" });
        assert_eq!(
            classify_summary_value(&summary, false),
            AgentRosterStatus::Running
        );
        let summary = json!({ "activeSessionId": "a1", "activity": "idle" });
        assert_eq!(
            classify_summary_value(&summary, false),
            AgentRosterStatus::Idle
        );
        let summary =
            json!({ "activeSessionId": "a1", "activity": "idle", "isSessionActive": true });
        assert_eq!(
            classify_summary_value(&summary, false),
            AgentRosterStatus::Running
        );
        let summary = json!({
            "activeSessionId": "a1",
            "activity": "working",
            "isSessionActive": false,
            "hasRunningSubagents": true,
        });
        assert_eq!(
            classify_summary_value(&summary, false),
            AgentRosterStatus::Running
        );
        let summary = json!({ "activity": "working" });
        assert_eq!(
            classify_summary_value(&summary, false),
            AgentRosterStatus::Inactive
        );
    }

    #[test]
    fn agent_ids_qualify_children_by_parent_key() {
        assert_eq!(roster_agent_id("s1", "top-level", None, None), "s1");
        assert_eq!(
            roster_agent_id("s2", "subagent", Some("7"), Some("/x/sess.jsonl")),
            "/x/sess.jsonl#7"
        );
        assert_eq!(
            roster_agent_id("s2", "subagent", Some("7"), Some("a1")),
            "a1#7"
        );
        assert_eq!(roster_agent_id("s2", "subagent", Some("7"), None), "7");
    }

    #[test]
    fn agent_id_from_summary_wire_form() {
        let summary = json!({
            "sessionId": "s2",
            "runtimeKind": "subagent",
            "rlmChildId": "7",
            "parentActiveSessionId": "a1",
        });
        assert_eq!(roster_agent_id_for_summary(&summary), "a1#7");
        let summary = json!({
            "sessionId": "s2",
            "runtimeKind": "subagent",
            "rlmChildId": "7",
            "parentSessionPath": "/x/sess.jsonl",
            "parentActiveSessionId": "a1",
        });
        assert_eq!(roster_agent_id_for_summary(&summary), "/x/sess.jsonl#7");
    }

    fn activity_summary(overrides: Value) -> Value {
        let mut summary = json!({
            "id": "s",
            "lifecycle": "live",
            "activity": "idle",
            "isStreaming": false,
            "isCompacting": false,
        });
        match (&mut summary, overrides) {
            (Value::Object(base), Value::Object(over)) => {
                for (key, value) in over {
                    base.insert(key, value);
                }
            }
            _ => panic!("summary fixtures must be objects"),
        }
        summary
    }

    #[test]
    fn activity_detail_worker_state_waits_for_no_ledger_mark() {
        let options = SessionActivityOptions {
            heartbeat_label: "heartbeat".to_string(),
            idle_label: String::new(),
        };
        assert_eq!(
            session_activity_detail(
                &activity_summary(json!({ "workerState": "ready" })),
                &options
            ),
            ""
        );
        assert_eq!(
            session_activity_detail(
                &activity_summary(
                    json!({ "statusLabel": "queued", "workerState": "starting", "activity": "working" })
                ),
                &options,
            ),
            "working"
        );
        assert_eq!(
            session_activity_detail(
                &activity_summary(json!({ "workerState": "recovering" })),
                &options
            ),
            "recovering"
        );
    }

    #[test]
    fn slim_summary_drops_view_only_fields() {
        let summary = json!({
            "sessionId": "s1",
            "streamingMessage": { "role": "assistant" },
            "sessionActions": { "queuedCount": 0 },
            "diagnostics": [],
        });
        let slim = slim_roster_summary(summary);
        assert_eq!(slim["sessionId"], "s1");
        assert!(slim.get("streamingMessage").is_none());
        assert!(slim.get("sessionActions").is_none());
        assert!(slim.get("diagnostics").is_none());
    }

    #[test]
    fn child_outcome_stamp_and_activity_table_stay_in_sync() {
        let options = SessionActivityOptions {
            heartbeat_label: "heartbeat".to_string(),
            idle_label: String::new(),
        };
        let mut summary = activity_summary(json!({
            "runtimeKind": "subagent",
            "rlmChildId": "c1",
        }));

        let running = ChildOutcomeSummary {
            task_state: "running".to_string(),
            replied_since_task: false,
            answer_preview: None,
            error: None,
        };
        running.stamp_onto_summary(summary.as_object_mut().unwrap());
        assert_eq!(session_activity_detail(&summary, &options), "running");
        assert_eq!(
            classify_child_roster_state(&summary),
            Some(ChildRosterState {
                outcome: ChildRosterOutcome::Running,
                replied_since_task: Some(false),
            })
        );

        let done = ChildOutcomeSummary {
            task_state: "completed".to_string(),
            replied_since_task: true,
            answer_preview: Some("3 files checked".to_string()),
            error: None,
        };
        done.stamp_onto_summary(summary.as_object_mut().unwrap());
        assert_eq!(session_activity_detail(&summary, &options), "replied");
        assert_eq!(
            classify_child_roster_state(&summary),
            Some(ChildRosterState {
                outcome: ChildRosterOutcome::Completed {
                    answer_preview: Some("3 files checked".to_string()),
                },
                replied_since_task: Some(true),
            })
        );

        let failed = ChildOutcomeSummary {
            task_state: "error".to_string(),
            replied_since_task: true,
            answer_preview: None,
            error: Some("provider 500".to_string()),
        };
        failed.stamp_onto_summary(summary.as_object_mut().unwrap());
        assert!(summary.get("answerPreview").is_none());
        assert_eq!(session_activity_detail(&summary, &options), "error");
        assert_eq!(
            classify_child_roster_state(&summary),
            Some(ChildRosterState {
                outcome: ChildRosterOutcome::Error {
                    detail: Some("provider 500".to_string()),
                },
                replied_since_task: Some(true),
            })
        );

        let cancelled = ChildOutcomeSummary {
            task_state: "cancelled".to_string(),
            replied_since_task: false,
            answer_preview: None,
            error: Some("cancelled by parent".to_string()),
        };
        cancelled.stamp_onto_summary(summary.as_object_mut().unwrap());
        assert_eq!(session_activity_detail(&summary, &options), "cancelled");
        assert_eq!(
            classify_child_roster_state(&summary),
            Some(ChildRosterState {
                outcome: ChildRosterOutcome::Cancelled {
                    detail: Some("cancelled by parent".to_string()),
                },
                replied_since_task: Some(false),
            })
        );
    }
}
