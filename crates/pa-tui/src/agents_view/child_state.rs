//! Spawned-child execution and reply state for the agents view (Discussion #4268).
//!
//! Reads the daemon's projected camelCase child-outcome wire fields
//! (`taskState`, `repliedSinceTask`, `answerPreview`, `error`, plus
//! `workerState == "failed"`) through the shared activity table in
//! [`pa_types::daemon::agent_roster::classify_child_roster_state`] so the
//! agents view and CLI sessions table agree on running, replied, and terminal
//! outcomes.

use pa_types::daemon::agent_roster::{classify_child_roster_state, ChildRosterOutcome};
use serde_json::Value;

use crate::agents_view_forest::{AgentsViewRow, RowKind};
use crate::theme::ThemeColor;

/// Maximum characters kept for an answer preview or error detail line before
/// appending an ellipsis so huge child outputs stay bounded in the detail block.
const DETAIL_MAX_CHARS: usize = 240;

/// Running-row glyph frames shared across the agents view pulse cadence.
pub(super) const RUNNING_ICONS: [&str; 4] = ["\u{25c7}", "\u{25c8}", "\u{25c6}", "\u{25c8}"];

/// Execution/settlement outcome for a spawned child row.
///
/// Explicit reply delivery is stored separately on [`ChildState`] so no pushed
/// reply never hides a pullable final answer, and an error without detail stays
/// visibly an error rather than collapsing into an empty answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ChildOutcome {
    /// Admitted or still executing (`taskState == "running"` or live running
    /// activity in the shared activity table).
    Running,
    /// Settled successfully with a non-empty final answer preview.
    SettledAnswer { preview: String },
    /// Settled successfully with no final answer preview.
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
    /// started (`repliedSinceTask`), orthogonal to `outcome`.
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

/// Derive a distinct [`ChildState`] for a spawned child row when its roster
/// summary carries daemon-projected child outcome fields. Non-subagent rows and
/// bare legacy summaries without projected child outcomes return `None`.
#[must_use]
pub(super) fn classify_child_state(row: &AgentsViewRow) -> Option<ChildState> {
    if !is_spawned_child_row(row) {
        return None;
    }
    classify_summary(&row.summary)
}

fn is_spawned_child_row(row: &AgentsViewRow) -> bool {
    matches!(row.kind, RowKind::Agent | RowKind::Subagent)
        && (row.kind == RowKind::Subagent || crate::subagents::is_subagent_summary(&row.summary))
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

/// Classify a spawned child roster summary JSON value into a [`ChildState`]
/// through [`classify_child_roster_state`].
#[must_use]
pub(super) fn classify_summary(summary: &Value) -> Option<ChildState> {
    let state = classify_child_roster_state(summary)?;
    let outcome = match state.outcome {
        ChildRosterOutcome::Running => ChildOutcome::Running,
        ChildRosterOutcome::Completed { answer_preview } => {
            match answer_preview.as_deref().and_then(sanitize_detail) {
                Some(preview) => ChildOutcome::SettledAnswer { preview },
                None => ChildOutcome::SettledEmpty,
            }
        }
        ChildRosterOutcome::Error { detail } => ChildOutcome::Failed {
            detail: detail.as_deref().and_then(sanitize_detail),
        },
        ChildRosterOutcome::Cancelled { detail } => ChildOutcome::Cancelled {
            detail: detail.as_deref().and_then(sanitize_detail),
        },
    };
    Some(ChildState {
        outcome,
        explicit_reply: state.replied_since_task,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn bare_summary_without_projected_outcome_returns_none() {
        let bare = json!({
            "sessionId": "c",
            "runtimeKind": "subagent",
            "rlmChildId": "child-c",
            "sessionName": "worker",
        });
        assert_eq!(classify_summary(&bare), None);
    }

    #[test]
    fn reply_flag_or_unknown_task_state_without_outcome_returns_none() {
        for summary in [
            json!({ "runtimeKind": "subagent", "repliedSinceTask": false }),
            json!({ "runtimeKind": "subagent", "repliedSinceTask": true }),
            json!({ "runtimeKind": "subagent", "taskState": "paused" }),
        ] {
            assert_eq!(
                classify_summary(&summary),
                None,
                "summary {summary} must stay unclassified"
            );
        }
    }

    #[test]
    fn whitespace_only_answer_and_error_stay_empty_and_bare_error() {
        let empty = json!({
            "taskState": "completed",
            "answerPreview": "   \n\t  ",
            "repliedSinceTask": false,
        });
        assert_eq!(
            classify_summary(&empty),
            Some(ChildState {
                outcome: ChildOutcome::SettledEmpty,
                explicit_reply: Some(false),
            })
        );

        let bare_err = json!({
            "taskState": "error",
            "error": "   ",
        });
        assert_eq!(
            classify_summary(&bare_err),
            Some(ChildState {
                outcome: ChildOutcome::Failed { detail: None },
                explicit_reply: None,
            })
        );
    }

    #[test]
    fn running_task_state_and_live_activity_stay_running() {
        let running = json!({
            "taskState": "running",
            "repliedSinceTask": true,
            "error": "wait deadline exceeded",
        });
        assert_eq!(
            classify_summary(&running),
            Some(ChildState {
                outcome: ChildOutcome::Running,
                explicit_reply: Some(true),
            })
        );

        let live_streaming = json!({
            "taskState": "error",
            "isStreaming": true,
            "error": "stale error",
        });
        assert_eq!(
            classify_summary(&live_streaming),
            Some(ChildState {
                outcome: ChildOutcome::Running,
                explicit_reply: None,
            })
        );
    }

    #[test]
    fn cancelled_state_and_long_answer_preview_cap() {
        let cancelled = json!({ "taskState": "cancelled" });
        assert_eq!(
            classify_summary(&cancelled),
            Some(ChildState {
                outcome: ChildOutcome::Cancelled { detail: None },
                explicit_reply: None,
            })
        );

        let long_answer = "x".repeat(DETAIL_MAX_CHARS + 20);
        let answered = json!({
            "taskState": "completed",
            "answerPreview": long_answer,
        });
        let state = classify_summary(&answered).expect("classified");
        match state.outcome {
            ChildOutcome::SettledAnswer { preview } => {
                assert_eq!(preview.chars().count(), DETAIL_MAX_CHARS + 1);
                assert!(preview.ends_with('\u{2026}'));
            }
            other => panic!("expected SettledAnswer, got {other:?}"),
        }
    }
}
