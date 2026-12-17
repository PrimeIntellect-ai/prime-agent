//! The agent-roster vocabulary shared by the supervisor's roster store and every viewing surface
//! (TS
//! `agent-roster.ts`): the one status formula, the agent-id formula, and the wire entry shape.

use crate::JsonMap;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One status formula output. Surfaces adapt their inputs and never reimplement the
/// classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentRosterStatus {
    Running,
    Idle,
    Inactive,
}

/// The inputs to the status formula (TS `AgentStatusInput`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AgentStatusInput {
    /// A live runtime exists for the agent.
    pub resident: bool,
    /// An admitted child run whose session has not materialized yet.
    pub queued_child: bool,
    /// Actively working: streaming or running tools/bash.
    pub busy: bool,
}

/// The one status formula (TS `classifyAgentStatus`).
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

/// Classify one session summary (TS `classifySessionRosterStatus`): a resident session is busy when
/// its activity is `working` or the session reports an active turn.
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

/// Classify a summary in its wire (JSON) form: `Value` in, status out.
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
    // Background work that will wake the session (a non-persistent
    // background bash job or a detached cell) keeps it running even when
    // the activity field lags the transition.
    let background_wake_work = summary
        .get("hasBackgroundWakeWork")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    classify_session_roster_status(
        resident,
        activity,
        session_active || background_wake_work,
        queued_child,
    )
}

/// The roster agent id (TS `rosterAgentIdForSummary`): child ids are unique only per parent, so the
/// parent key qualifies them daemon-wide; top-level sessions key by session id. The caller passes
/// the parent path already canonicalized.
#[must_use]
pub fn roster_agent_id(
    session_id: &str,
    runtime_kind: &str,
    rlm_child_id: Option<&str>,
    parent_key: Option<&str>,
) -> String {
    if runtime_kind == "subagent" {
        if let Some(child_id) = rlm_child_id {
            // No-session parents have no path; their live parent id disambiguates.
            return match parent_key {
                Some(key) if !key.is_empty() => format!("{key}#{child_id}"),
                _ => child_id.to_string(),
            };
        }
    }
    session_id.to_string()
}

/// The roster agent id for a summary in its wire (JSON) form.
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

/// View-specific labels for the shared activity branch table below (TS `SessionActivityOptions`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionActivityOptions {
    /// Label for a row with an armed heartbeat (no next-run timer here).
    pub heartbeat_label: String,
    /// Fallback when no branch fires (agents view: "needs input"; sessions
    /// table: empty, its status column already says idle).
    pub idle_label: String,
}

/// Parent-tracked child outcome projected onto a subagent's roster summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChildOutcomeSummary {
    /// `"running"` | `"completed"` | `"error"` | `"cancelled"`.
    pub task_state: String,
    pub replied_since_task: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer_preview: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl ChildOutcomeSummary {
    /// Stamp the canonical camelCase child-outcome fields onto a roster summary object.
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

/// Child-specific outcome derived from the shared activity table and the
/// projected camelCase wire fields (`taskState`, `repliedSinceTask`,
/// `answerPreview`, `error`, plus `workerState == "failed"`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChildRosterOutcome {
    Running,
    Completed { answer_preview: Option<String> },
    Error { detail: Option<String> },
    Cancelled { detail: Option<String> },
}

/// Structured child state derived from the one activity table.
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

/// The single live-running branch check shared by [`session_activity_detail`]
/// and [`classify_child_roster_state`] so the two can never disagree on running.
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
    if active("hasBackgroundWakeWork") {
        return Some("background work");
    }
    if active("hasRunningSubagents") {
        return Some("subagents running");
    }
    if summary.get("activity").and_then(Value::as_str) == Some("working") {
        return Some("working");
    }
    None
}

/// The one activity branch table: what a session is doing right now, read from the wire summary's
/// runtime flags and projected child-outcome fields. The agents view and the CLI sessions table
/// both derive from it. The TS action branch rides with the agents-view port (roster rows carry an
/// empty action snapshot); `statusLabel` and `lastHeardFromAt` stay with the caller.
#[must_use]
pub fn session_activity_detail(summary: &Value, options: &SessionActivityOptions) -> String {
    let str_field = |name: &str| summary.get(name).and_then(Value::as_str);
    let active = |name: &str| summary.get(name).and_then(Value::as_bool) == Some(true);
    // A non-ready worker cannot report fresh runtime flags; its state is the row's story. A
    // ledger-marked row keeps the mark out of the activity (its surface shows it as the status).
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

/// Classify a spawned child's projected roster summary using the same activity
/// table as [`session_activity_detail`]. Reads only the daemon's projected
/// camelCase wire fields (`taskState`, `repliedSinceTask`, `answerPreview`,
/// `error`) plus `workerState == "failed"`.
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

/// One roster entry: the slim session summary with the supervisor's classification;
/// `statusLabel`/`lastHeardFromAt` only for exceptional states (viewers key on their
/// presence).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentRosterEntry {
    pub agent_id: String,
    /// `true` marks an admitted child run whose session has not materialized yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queued_child: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seeded_cwd: Option<bool>,
    /// The slim session summary (without `streamingMessage`/ `sessionActions`/`diagnostics`).
    pub summary: Value,
    pub status: AgentRosterStatus,
    /// `queued` / `recovering` / `failed` (TS `statusLabel`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_heard_from_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_id: Option<String>,
    #[serde(flatten)]
    pub rest: JsonMap,
}

/// The slim summary a worker reports for the roster (TS `workerRosterEntryFromSummary`).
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
        // A queued child stays running even without a resident runtime.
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
        // An active turn marks running even when the activity label is idle.
        let summary =
            json!({ "activeSessionId": "a1", "activity": "idle", "isSessionActive": true });
        assert_eq!(
            classify_summary_value(&summary, false),
            AgentRosterStatus::Running
        );
        // Own turn done, subagents still running: the worker reports the
        // session as working, so it classifies running.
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
        // No active session id: not resident.
        let summary = json!({ "activity": "working" });
        assert_eq!(
            classify_summary_value(&summary, false),
            AgentRosterStatus::Inactive
        );
    }

    #[test]
    fn agent_ids_qualify_children_by_parent_key() {
        // Top-level: session id.
        assert_eq!(roster_agent_id("s1", "top-level", None, None), "s1");
        // Subagent: parent path + child id.
        assert_eq!(
            roster_agent_id("s2", "subagent", Some("7"), Some("/x/sess.jsonl")),
            "/x/sess.jsonl#7"
        );
        // No-session parent: live parent id qualifies.
        assert_eq!(
            roster_agent_id("s2", "subagent", Some("7"), Some("a1")),
            "a1#7"
        );
        // No parent key at all: bare child id.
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
        // parentSessionPath wins over the live parent id.
        let summary = json!({
            "sessionId": "s2",
            "runtimeKind": "subagent",
            "rlmChildId": "7",
            "parentSessionPath": "/x/sess.jsonl",
            "parentActiveSessionId": "a1",
        });
        assert_eq!(roster_agent_id_for_summary(&summary), "/x/sess.jsonl#7");
    }

    /// The minimal wire summary the branch table reads; tests merge overrides into it.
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
        // A ready worker is not the row's story: the runtime flags are.
        assert_eq!(
            session_activity_detail(
                &activity_summary(json!({ "workerState": "ready" })),
                &options
            ),
            ""
        );
        // A ledger-marked row keeps the worker state out of the activity.
        assert_eq!(
            session_activity_detail(
                &activity_summary(
                    json!({ "statusLabel": "queued", "workerState": "starting", "activity": "working" })
                ),
                &options,
            ),
            "working"
        );
        // Without the mark, a non-ready worker is the story.
        assert_eq!(
            session_activity_detail(
                &activity_summary(json!({ "workerState": "recovering" })),
                &options
            ),
            "recovering"
        );
    }

    #[test]
    fn background_wake_work_keeps_a_child_running_until_it_settles() {
        let options = SessionActivityOptions {
            heartbeat_label: "heartbeat".to_string(),
            idle_label: String::new(),
        };
        let mut summary = activity_summary(json!({
            "runtimeKind": "subagent",
            "rlmChildId": "c1",
            "hasBackgroundWakeWork": true,
        }));

        // The child's LLM turn ended while a non-persistent background
        // bash job or a detached cell still runs: the ledger task is
        // still open, so the child stays Running (never Idle/Completed)
        // and the activity detail names the in-flight background work.
        let running = ChildOutcomeSummary {
            task_state: "running".to_string(),
            replied_since_task: false,
            answer_preview: None,
            error: None,
        };
        running.stamp_onto_summary(summary.as_object_mut().unwrap());
        assert_eq!(
            session_activity_detail(&summary, &options),
            "background work"
        );
        assert_eq!(
            classify_child_roster_state(&summary),
            Some(ChildRosterState {
                outcome: ChildRosterOutcome::Running,
                replied_since_task: Some(false),
            })
        );

        // The background work finished and its wake turn settled: the
        // same ledger row now completes cleanly.
        let done = ChildOutcomeSummary {
            task_state: "completed".to_string(),
            replied_since_task: true,
            answer_preview: Some("polled the handle".to_string()),
            error: None,
        };
        done.stamp_onto_summary(summary.as_object_mut().unwrap());
        summary
            .as_object_mut()
            .unwrap()
            .remove("hasBackgroundWakeWork");
        assert_eq!(
            classify_child_roster_state(&summary),
            Some(ChildRosterState {
                outcome: ChildRosterOutcome::Completed {
                    answer_preview: Some("polled the handle".to_string()),
                },
                replied_since_task: Some(true),
            })
        );
    }

    #[test]
    fn background_wake_work_alone_marks_a_summary_running() {
        let summary = activity_summary(json!({
            "activeSessionId": "a1",
            "hasBackgroundWakeWork": true,
        }));
        assert_eq!(
            classify_summary_value(&summary, false),
            AgentRosterStatus::Running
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

        // Running child with prior stale fields clears them and classifies Running in both tables.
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

        // Completed with answer and explicit reply.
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

        // Error takes precedence over replied in session_activity_detail too.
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

        // Cancelled maps consistently in both tables.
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
