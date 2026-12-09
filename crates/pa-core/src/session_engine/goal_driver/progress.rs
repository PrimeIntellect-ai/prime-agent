//! The goal mint's progress gate: the just-settled turn's examination —
//! the terminal kill, the quota-park refusal window, the durable
//! no-progress streak with its doubling backoff, and the order-safety
//! rules.

use super::{now_millis, GoalDriver};
use crate::goals::{GoalState, GoalStatus};
use crate::session::manager::SessionManager;
use crate::session_engine::provider_retry::provider_stream_failure_kind;

/// How many consecutive no-output turns the mint tolerates before the
/// goal finishes.
pub(crate) const CONTINUATION_NO_PROGRESS_CAP: u32 = 3;

/// The backoff base for consecutive no-output turns (10s, 20s, 40s ...):
/// each retry of a no-progress continuation waits twice as long.
pub(crate) const CONTINUATION_NO_PROGRESS_BACKOFF_BASE_MS: u64 = 10_000;

/// The goal's terminal reason when the no-progress streak reaches the cap.
pub const CONTINUATION_NO_PROGRESS_CAP_REASON: &str =
    "Goal continuation cap reached: consecutive turns made no progress";

/// The durable one-shot wake's cron label: the daemon's boundary sites arm a
/// one-shot cron at [`GoalDriver::backoff_wake_at`], so the backoff retry actually runs.
pub const GOAL_BACKOFF_WAKE_CRON_LABEL: &str = "goal-backoff-wake";

/// The wake marker prompt: the scheduler fires it into the follow-up lane;
/// its turn re-probes the provider and re-consults the mint.
pub const GOAL_BACKOFF_WAKE_MARKER_TEXT: &str = "<goal_backoff_wake>\nThe goal continuation backoff window (the consecutive-no-progress cap) has elapsed; this wake is automatic. Continue the goal work from where it stopped.\n</goal_backoff_wake>";

/// The fallback wake's cron label: when the quiescence gate defers a goal
/// continuation behind live background work (a `bash()` handle or a
/// detached cell), the daemon arms a one-shot cron one
/// [`GOAL_BACKGROUND_SKIP_WINDOW_MS`] out, so work that never completes
/// cannot stall the goal without the model hearing of it.
pub const GOAL_BACKGROUND_SKIP_WAKE_CRON_LABEL: &str = "goal-background-skip-wake";

/// The fallback wake's window: the wake fires one marker turn this long
/// after a deferral starts, once per deferral (the marker turn's own
/// boundary does not re-arm it). Five minutes is generous to legitimate
/// long builds; the work's own completion notice (`[bash-done]` or the
/// cell's) is still the normal, immediate wake.
pub const GOAL_BACKGROUND_SKIP_WINDOW_MS: u64 = 5 * 60 * 1000;

/// The fallback wake's marker prompt: honest about why it fired, and that
/// the work's completion notice still arrives separately.
pub const GOAL_BACKGROUND_SKIP_WAKE_MARKER_TEXT: &str = "<goal_background_skip_wake>\nThe background-work skip window has elapsed; this wake is automatic. Live background work (a bash() shell or a backgrounded cell) still holds the goal continuation. Continue the goal work from where it stopped; its completion notification still arrives when it ends.\n</goal_background_skip_wake>";

/// Whether the turn produced any output: an EMPTY content block list OR one
/// whose every block is empty (the abort corpse's single empty text part).
#[must_use]
pub fn turn_produced_no_output(message: &pa_agent::types::AssistantMessage) -> bool {
    message.content.iter().all(|part| match part {
        pa_agent::types::AssistantContent::Text(text) => text.text.is_empty(),
        pa_agent::types::AssistantContent::Thinking(thinking) => thinking.thinking.is_empty(),
        pa_agent::types::AssistantContent::ToolCall(_) => false,
    })
}

#[must_use]
pub fn terminal_provider_failure(message: &pa_agent::types::AssistantMessage) -> Option<String> {
    if message.stop_reason != pa_agent::types::StopReason::Error {
        return None;
    }
    if provider_stream_failure_kind(message).as_deref() == Some("rate_limit") {
        return None;
    }
    Some(
        message
            .error_message
            .clone()
            .filter(|error| !error.is_empty())
            .unwrap_or_else(|| "Assistant response failed".to_string()),
    )
}

impl GoalDriver {
    pub(super) fn progress_gate(
        &mut self,
        session: &mut SessionManager,
        turn: &pa_agent::types::AssistantMessage,
    ) -> anyhow::Result<bool> {
        let turn_is_this_goals = self
            .state
            .created_at
            .is_none_or(|created_at| turn.timestamp > created_at as i64);
        let turn_is_new = self
            .counted_no_progress_turn_ms
            .is_none_or(|examined| turn.timestamp > examined);
        if turn_is_this_goals {
            if let Some(error) = terminal_provider_failure(turn) {
                self.finish_for_terminal_message(
                    session,
                    pa_types::ai::StopReason::Error,
                    Some(&error),
                )?;
                return Ok(false);
            }
        }
        if turn_is_this_goals && turn_is_new {
            if provider_stream_failure_kind(turn).as_deref() == Some("rate_limit") {
                self.counted_no_progress_turn_ms = Some(turn.timestamp);
                self.no_progress_backoff_until_ms = 0;
                self.parked_refusal_until_ms =
                    now_millis() + CONTINUATION_NO_PROGRESS_BACKOFF_BASE_MS;
                return Ok(false);
            }
            if turn_produced_no_output(turn) {
                self.counted_no_progress_turn_ms = Some(turn.timestamp);
                self.no_progress_streak += 1;
                self.no_progress_backoff_until_ms = now_millis()
                    + CONTINUATION_NO_PROGRESS_BACKOFF_BASE_MS
                        * 2u64.saturating_pow(self.no_progress_streak.saturating_sub(1));
                self.set_state(
                    session,
                    GoalState {
                        no_progress_streak: Some(self.no_progress_streak),
                        no_progress_turn_ms: Some(turn.timestamp),
                        ..self.state.clone()
                    },
                )?;
                if self.no_progress_streak >= CONTINUATION_NO_PROGRESS_CAP {
                    let reason = CONTINUATION_NO_PROGRESS_CAP_REASON.to_string();
                    self.set_state(
                        session,
                        GoalState {
                            active: false,
                            status: GoalStatus::Error,
                            no_progress_streak: Some(self.no_progress_streak),
                            last_reason: Some(reason.clone()),
                            last_error: Some(reason),
                            ..self.state.clone()
                        },
                    )?;
                    return Ok(false);
                }
                return Ok(false);
            }
            if self.no_progress_streak != 0 {
                self.no_progress_streak = 0;
                self.no_progress_backoff_until_ms = 0;
                self.parked_refusal_until_ms = 0;
                self.counted_no_progress_turn_ms = Some(turn.timestamp);
                self.set_state(
                    session,
                    GoalState {
                        no_progress_streak: Some(0),
                        no_progress_turn_ms: Some(turn.timestamp),
                        ..self.state.clone()
                    },
                )?;
            }
        }
        Ok(true)
    }
}
