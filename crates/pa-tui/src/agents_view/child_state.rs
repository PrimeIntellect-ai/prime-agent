//! Spawned-child execution and reply state for the agents view (Discussion #4268).
//!
//! Reads the existing `RlmChildResult` / `RlmSubagentEntry` / daemon summary fields
//! (`status`, `settled`, `answer_text`/`answerText`, `answer_preview`/`answerPreview`,
//! `error`, `replied_since_task`/`repliedSinceTask`, `taskState`, `statusLabel`,
//! `workerState`) and projects them into distinct row and detail states without
//! conflating running, settled answers, settled empty outcomes, explicit replies,
//! and failures/cancellations.

use serde_json::Value;

use crate::agents_view_forest::{AgentsViewRow, RowKind};
use crate::agents_view_state::Section;
use crate::theme::ThemeColor;

/// Maximum characters kept for an answer preview or error detail line before
/// appending an ellipsis so huge child outputs stay bounded in the detail block.
const DETAIL_MAX_CHARS: usize = 240;

/// Running-row glyph frames shared with the agents-view pulse cadence.
const RUNNING_ICONS: [&str; 4] = ["\u{25c7}", "\u{25c8}", "\u{25c6}", "\u{25c8}"];

/// Execution/settlement outcome for a spawned child snapshot.
///
/// Explicit reply delivery is stored separately on [`ChildState`] so no pushed
/// reply never hides a pullable final answer, and an error without detail stays
/// visibly an error rather than collapsing into an empty answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ChildOutcome {
    /// Admitted or still executing (`settled == false` or `status` is `queued` /
    /// `running`). A client-side timeout returning an unsettled snapshot stays here.
    Running,
    /// Settled successfully with a non-empty final answer.
    SettledAnswer { preview: String },
    /// Settled successfully with no final answer text.
    SettledEmpty,
    /// Settled with an error; `detail` is `None` when no error text was reported.
    Failed { detail: Option<String> },
    /// Settled as cancelled; `detail` carries any optional reason text.
    Cancelled { detail: Option<String> },
}

/// Distinct rendered state for one spawned child row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ChildState {
    pub(super) outcome: ChildOutcome,
    /// Whether the child sent an explicit parent-directed reply since the task
    /// started (`replied_since_task` / `repliedSinceTask`), orthogonal to `outcome`.
    pub(super) explicit_reply: Option<bool>,
}

impl ChildState {
    /// Row icon and color for this child state.
    #[must_use]
    pub(super) fn row_icon(&self, pulse: usize) -> (&'static str, ThemeColor) {
        match self.outcome {
            ChildOutcome::Running => (RUNNING_ICONS[pulse % RUNNING_ICONS.len()], ThemeColor::Text),
            ChildOutcome::SettledAnswer { .. } => ("\u{2713}", ThemeColor::Success),
            ChildOutcome::SettledEmpty => ("\u{25cb}", ThemeColor::Muted),
            ChildOutcome::Failed { .. } => ("\u{2715}", ThemeColor::Error),
            ChildOutcome::Cancelled { .. } => ("\u{2298}", ThemeColor::Warning),
        }
    }

    /// Compact inline label and color for the row's primary outcome.
    #[must_use]
    pub(super) fn outcome_label(&self) -> (&'static str, ThemeColor) {
        match self.outcome {
            ChildOutcome::Running => ("running", ThemeColor::Muted),
            ChildOutcome::SettledAnswer { .. } => ("answered", ThemeColor::Success),
            ChildOutcome::SettledEmpty => ("no answer", ThemeColor::Muted),
            ChildOutcome::Failed { .. } => ("error", ThemeColor::Error),
            ChildOutcome::Cancelled { .. } => ("cancelled", ThemeColor::Warning),
        }
    }

    /// Optional explicit-reply chip appended alongside the outcome label.
    #[must_use]
    pub(super) fn explicit_reply_label(&self) -> Option<&'static str> {
        (self.explicit_reply == Some(true)).then_some("replied")
    }

    /// Selected-row detail lines `(text, tone)` describing settlement state,
    /// explicit reply delivery, and any answer preview or error detail.
    #[must_use]
    pub(super) fn detail_lines(&self) -> Vec<(String, ThemeColor)> {
        let reply_suffix = match self.explicit_reply {
            Some(true) => " \u{b7} explicit reply",
            Some(false) => " \u{b7} no explicit reply",
            None => "",
        };
        match &self.outcome {
            ChildOutcome::Running => {
                let extra = if self.explicit_reply == Some(true) {
                    " \u{b7} explicit reply"
                } else {
                    ""
                };
                vec![(
                    format!("running \u{b7} not settled{extra}"),
                    ThemeColor::Dim,
                )]
            }
            ChildOutcome::SettledAnswer { preview } => vec![
                (
                    format!("settled \u{b7} answer ready{reply_suffix}"),
                    ThemeColor::Dim,
                ),
                (format!("answer: {preview}"), ThemeColor::Dim),
            ],
            ChildOutcome::SettledEmpty => vec![(
                format!("settled \u{b7} no answer{reply_suffix}"),
                ThemeColor::Dim,
            )],
            ChildOutcome::Failed { detail } => {
                let extra = if self.explicit_reply == Some(true) {
                    " \u{b7} explicit reply"
                } else {
                    ""
                };
                let text = match detail {
                    Some(detail) => format!("error: {detail}{extra}"),
                    None => format!("error \u{b7} no error detail{extra}"),
                };
                vec![(text, ThemeColor::Error)]
            }
            ChildOutcome::Cancelled { detail } => {
                let extra = if self.explicit_reply == Some(true) {
                    " \u{b7} explicit reply"
                } else {
                    ""
                };
                let text = match detail {
                    Some(detail) => format!("cancelled: {detail}{extra}"),
                    None => format!("cancelled{extra}"),
                };
                vec![(text, ThemeColor::Warning)]
            }
        }
    }
}

/// Derive a distinct [`ChildState`] for a spawned child row when its summary
/// carries child-result or subagent status fields. Non-subagent rows and bare
/// legacy summaries without child-result fields return `None`.
#[must_use]
pub(super) fn classify_child_state(row: &AgentsViewRow) -> Option<ChildState> {
    if !is_spawned_child_row(row) {
        return None;
    }
    classify_summary(&row.summary, row.section)
}

fn is_spawned_child_row(row: &AgentsViewRow) -> bool {
    matches!(row.kind, RowKind::Agent | RowKind::Subagent)
        && (row.kind == RowKind::Subagent
            || crate::subagents::is_subagent_summary(&row.summary)
            || non_empty_str(&row.summary, "rlm_child_id").is_some())
}

fn non_empty_str<'a>(summary: &'a Value, field: &str) -> Option<&'a str> {
    summary
        .get(field)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

fn sanitize_detail(raw: &str) -> Option<String> {
    let scrubbed = crate::menu_panel::scrub_controls(raw);
    let collapsed = scrubbed.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }
    let mut chars = collapsed.chars();
    let head: String = chars.by_ref().take(DETAIL_MAX_CHARS).collect();
    if chars.next().is_some() {
        Some(format!("{head}\u{2026}"))
    } else {
        Some(head)
    }
}

fn extract_answer_preview(summary: &Value) -> Option<String> {
    [
        "answer_preview",
        "answerPreview",
        "answer_text",
        "answerText",
    ]
    .into_iter()
    .find_map(|field| {
        summary
            .get(field)
            .and_then(Value::as_str)
            .and_then(sanitize_detail)
    })
}

fn extract_error_detail(summary: &Value) -> Option<String> {
    summary
        .get("error")
        .and_then(Value::as_str)
        .and_then(sanitize_detail)
}

fn extract_explicit_reply(summary: &Value) -> Option<bool> {
    summary
        .get("replied_since_task")
        .or_else(|| summary.get("repliedSinceTask"))
        .and_then(Value::as_bool)
}

/// Classify a spawned child summary JSON value and section into a [`ChildState`].
#[must_use]
pub(super) fn classify_summary(summary: &Value, section: Section) -> Option<ChildState> {
    let explicit_reply = extract_explicit_reply(summary);
    let settled = summary.get("settled").and_then(Value::as_bool);
    let status = non_empty_str(summary, "status")
        .or_else(|| non_empty_str(summary, "taskState"))
        .or_else(|| non_empty_str(summary, "statusLabel"));
    let worker_failed = non_empty_str(summary, "workerState") == Some("failed");
    let answer_preview = extract_answer_preview(summary);
    let error_detail = extract_error_detail(summary);

    // An explicitly unsettled snapshot (`settled == false`) or running/queued
    // status is never classified as a child failure (e.g. a client-side wait
    // timeout returning a running snapshot).
    if settled == Some(false) || matches!(status, Some("running" | "queued" | "recovering")) {
        return Some(ChildState {
            outcome: ChildOutcome::Running,
            explicit_reply,
        });
    }

    let outcome = match status {
        Some("cancelled" | "canceled") => ChildOutcome::Cancelled {
            detail: error_detail,
        },
        Some("error" | "failed") => ChildOutcome::Failed {
            detail: error_detail,
        },
        Some("done" | "completed") => match answer_preview {
            Some(preview) => ChildOutcome::SettledAnswer { preview },
            None => ChildOutcome::SettledEmpty,
        },
        _ if worker_failed => ChildOutcome::Failed {
            detail: error_detail,
        },
        _ if settled == Some(true) => {
            if error_detail.is_some() {
                ChildOutcome::Failed {
                    detail: error_detail,
                }
            } else if let Some(preview) = answer_preview {
                ChildOutcome::SettledAnswer { preview }
            } else {
                ChildOutcome::SettledEmpty
            }
        }
        _ => {
            let live_running = section == Section::Running
                || summary.get("isStreaming").and_then(Value::as_bool) == Some(true)
                || non_empty_str(summary, "activity") == Some("working");
            match (error_detail, answer_preview) {
                // Reply flags (`repliedSinceTask`) and non-terminal/unknown
                // status strings carry no settlement outcome on their own.
                (None, None) => return None,
                _ if live_running => ChildOutcome::Running,
                (detail @ Some(_), _) => ChildOutcome::Failed { detail },
                (None, Some(preview)) => ChildOutcome::SettledAnswer { preview },
            }
        }
    };

    Some(ChildState {
        outcome,
        explicit_reply,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn bare_summary_without_child_result_fields_returns_none() {
        let bare = json!({
            "sessionId": "c",
            "runtimeKind": "subagent",
            "rlmChildId": "child-c",
            "sessionName": "worker",
        });
        assert_eq!(classify_summary(&bare, Section::Idle), None);
    }

    #[test]
    fn reply_flag_or_unknown_status_without_outcome_returns_none() {
        for summary in [
            json!({ "runtimeKind": "subagent", "repliedSinceTask": false }),
            json!({ "runtimeKind": "subagent", "repliedSinceTask": true }),
            json!({ "runtimeKind": "subagent", "replied_since_task": false }),
            json!({ "runtimeKind": "subagent", "replied_since_task": true }),
            json!({ "runtimeKind": "subagent", "status": "paused" }),
            json!({ "runtimeKind": "subagent", "statusLabel": "starting" }),
        ] {
            for section in [Section::Idle, Section::Inactive, Section::Running] {
                assert_eq!(
                    classify_summary(&summary, section),
                    None,
                    "summary {summary} in {section:?} must stay unclassified"
                );
            }
        }
    }

    #[test]
    fn whitespace_only_answer_and_error_stay_empty_and_bare_error() {
        let empty = json!({
            "status": "done",
            "settled": true,
            "answer_text": "   \n\t  ",
            "replied_since_task": false,
        });
        assert_eq!(
            classify_summary(&empty, Section::Idle),
            Some(ChildState {
                outcome: ChildOutcome::SettledEmpty,
                explicit_reply: Some(false),
            })
        );

        let bare_err = json!({
            "status": "error",
            "settled": true,
            "error": "   ",
        });
        assert_eq!(
            classify_summary(&bare_err, Section::Idle),
            Some(ChildState {
                outcome: ChildOutcome::Failed { detail: None },
                explicit_reply: None,
            })
        );
    }

    #[test]
    fn queued_and_unsettled_snapshots_classify_as_running() {
        let queued = json!({ "status": "queued", "settled": false });
        assert_eq!(
            classify_summary(&queued, Section::Idle),
            Some(ChildState {
                outcome: ChildOutcome::Running,
                explicit_reply: None,
            })
        );

        let running_with_reply = json!({
            "status": "running",
            "settled": false,
            "replied_since_task": true,
        });
        assert_eq!(
            classify_summary(&running_with_reply, Section::Running),
            Some(ChildState {
                outcome: ChildOutcome::Running,
                explicit_reply: Some(true),
            })
        );
    }

    #[test]
    fn cancelled_status_and_long_answer_preview_cap() {
        let cancelled = json!({ "status": "cancelled", "settled": true });
        assert_eq!(
            classify_summary(&cancelled, Section::Idle),
            Some(ChildState {
                outcome: ChildOutcome::Cancelled { detail: None },
                explicit_reply: None,
            })
        );

        let long_answer = "x".repeat(DETAIL_MAX_CHARS + 20);
        let answered = json!({
            "status": "done",
            "settled": true,
            "answer_text": long_answer,
        });
        let state = classify_summary(&answered, Section::Idle).expect("classified");
        match state.outcome {
            ChildOutcome::SettledAnswer { preview } => {
                assert_eq!(preview.chars().count(), DETAIL_MAX_CHARS + 1);
                assert!(preview.ends_with('\u{2026}'));
            }
            other => panic!("expected SettledAnswer, got {other:?}"),
        }
    }
}
