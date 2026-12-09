use pa_types::session::CustomMessage;

use crate::goals::{
    create_goal_context_message, empty_goal_state, goal_token_delta_for_usage,
    normalize_goal_state, validate_goal_budget, validate_goal_objective, GoalContextKind,
    GoalState, GoalStatus, GOAL_STATE_CUSTOM_TYPE,
};
use crate::session::manager::SessionManager;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GoalBranchReload {
    SameTimeline,
    FaithfulBranch,
}

#[must_use]
pub fn creation_elapsed_seconds(created_at: Option<u64>, now: u64) -> u64 {
    created_at.map_or(0, |created| now.saturating_sub(created) / 1000)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsageOutcome {
    Accounted,
    BudgetReached,
    Ignored,
}

pub struct GoalDriver {
    state: GoalState,
    accounted_messages: std::collections::HashSet<String>,
    owed_continuation_for_rlm_work: bool,
    pending_continuation: std::sync::Arc<std::sync::atomic::AtomicBool>,
    no_progress_streak: u32,
    no_progress_backoff_until_ms: u64,
    parked_refusal_until_ms: u64,
    counted_no_progress_turn_ms: Option<i64>,
    billed_tokens: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or_default()
}

mod progress;

use progress::CONTINUATION_NO_PROGRESS_CAP;
pub use progress::{terminal_provider_failure, turn_produced_no_output};
pub use progress::{
    CONTINUATION_NO_PROGRESS_CAP_REASON, GOAL_BACKGROUND_SKIP_WAKE_CRON_LABEL,
    GOAL_BACKGROUND_SKIP_WAKE_MARKER_TEXT, GOAL_BACKGROUND_SKIP_WINDOW_MS,
    GOAL_BACKOFF_WAKE_CRON_LABEL, GOAL_BACKOFF_WAKE_MARKER_TEXT,
};

impl GoalDriver {
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: empty_goal_state(),
            accounted_messages: std::collections::HashSet::default(),
            owed_continuation_for_rlm_work: false,
            pending_continuation: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            no_progress_streak: 0,
            no_progress_backoff_until_ms: 0,
            parked_refusal_until_ms: 0,
            counted_no_progress_turn_ms: None,
            billed_tokens: std::sync::Arc::default(),
        }
    }

    #[must_use]
    pub fn load_persisted(session: &SessionManager) -> Self {
        let mut state = Self::latest_persisted_state(session);
        if state.status == GoalStatus::Active {
            if let Some(error) = session.stale_active_goal_failure() {
                state = GoalState {
                    active: false,
                    status: GoalStatus::Error,
                    last_reason: Some(error.clone()),
                    last_error: Some(error),
                    ..state
                };
            }
        }
        Self::restore_persisted(state)
    }

    pub fn latest_persisted_state(session: &SessionManager) -> GoalState {
        session.active_goal_state().unwrap_or_else(empty_goal_state)
    }

    pub fn reload_from_branch(&mut self, session: &SessionManager, rule: GoalBranchReload) {
        let previous = self.state.clone();
        let reloaded = Self::latest_persisted_state(session);
        self.state = match rule {
            GoalBranchReload::SameTimeline
                if reloaded.goal_id.is_some() && reloaded.goal_id == previous.goal_id =>
            {
                GoalState {
                    tokens_used: previous.tokens_used.max(reloaded.tokens_used),
                    continuations_used: previous
                        .continuations_used
                        .max(reloaded.continuations_used),
                    time_used_seconds: previous.time_used_seconds.max(reloaded.time_used_seconds),
                    ..previous
                }
            }
            _ => {
                self.continuation_consumed();
                self.billed_tokens
                    .store(0, std::sync::atomic::Ordering::SeqCst);
                self.owed_continuation_for_rlm_work = false;
                self.no_progress_streak = reloaded.no_progress_streak.unwrap_or(0);
                self.no_progress_backoff_until_ms = 0;
                self.parked_refusal_until_ms = 0;
                self.counted_no_progress_turn_ms = reloaded.no_progress_turn_ms;
                if reloaded.status == GoalStatus::Active {
                    match session.stale_active_goal_failure() {
                        Some(error) => GoalState {
                            active: false,
                            status: GoalStatus::Error,
                            last_reason: Some(error.clone()),
                            last_error: Some(error),
                            ..reloaded
                        },
                        None => reloaded,
                    }
                } else {
                    reloaded
                }
            }
        };
    }

    #[must_use]
    pub fn restore_persisted(state: GoalState) -> Self {
        let mut driver = Self::new();
        driver.restore_from_persisted(state);
        driver
    }

    pub fn restore_from_persisted(&mut self, state: GoalState) {
        self.state = normalize_goal_state(state);
        self.no_progress_streak = self.state.no_progress_streak.unwrap_or(0);
        self.no_progress_backoff_until_ms = 0;
        self.parked_refusal_until_ms = 0;
        self.counted_no_progress_turn_ms = self.state.no_progress_turn_ms;
        self.continuation_consumed();
    }

    #[must_use]
    pub fn state(&self) -> &GoalState {
        &self.state
    }

    #[must_use]
    pub fn state_with_creation_elapsed(&self) -> GoalState {
        match self.state.created_at {
            Some(created_at) => GoalState {
                time_used_seconds: creation_elapsed_seconds(Some(created_at), now_millis()),
                ..self.state.clone()
            },
            None => self.state.clone(),
        }
    }

    #[must_use]
    pub fn is_branch_seedable(session: &SessionManager) -> bool {
        !session.has_non_bootstrap_entries()
    }

    /// # Errors
    ///
    /// Returns an error when validation fails or the state cannot be persisted.
    pub fn start(
        &mut self,
        session: &mut SessionManager,
        objective_text: &str,
        token_budget: Option<u64>,
    ) -> anyhow::Result<GoalState> {
        let objective = validate_goal_objective(objective_text)?;
        let budget = validate_goal_budget(token_budget)?;
        let now = now_millis();
        let goal = GoalState {
            active: true,
            status: GoalStatus::Active,
            goal_id: Some(uuid::Uuid::new_v4().to_string()),
            objective: Some(objective),
            token_budget: budget,
            tokens_used: 0,
            time_used_seconds: 0,
            continuations_used: 0,
            created_at: Some(now),
            no_progress_streak: Some(0),
            no_progress_turn_ms: None,
            updated_at: Some(now),
            last_reason: None,
            last_error: None,
        };
        let previous_accounted = std::mem::take(&mut self.accounted_messages);
        let previous_owed = self.owed_continuation_for_rlm_work;
        let previous_pending = self.pending_continuation();
        self.owed_continuation_for_rlm_work = false;
        let previous_streak = self.no_progress_streak;
        let previous_backoff = self.no_progress_backoff_until_ms;
        let previous_parked = self.parked_refusal_until_ms;
        let previous_counted = self.counted_no_progress_turn_ms;
        self.no_progress_streak = 0;
        self.no_progress_backoff_until_ms = 0;
        self.parked_refusal_until_ms = 0;
        self.counted_no_progress_turn_ms = None;
        self.continuation_consumed();
        if let Err(error) = self.set_state(session, goal) {
            self.accounted_messages = previous_accounted;
            self.owed_continuation_for_rlm_work = previous_owed;
            self.no_progress_streak = previous_streak;
            self.no_progress_backoff_until_ms = previous_backoff;
            self.parked_refusal_until_ms = previous_parked;
            self.counted_no_progress_turn_ms = previous_counted;
            if previous_pending {
                self.mark_continuation_pending();
            }
            return Err(error);
        }
        self.billed_tokens
            .store(0, std::sync::atomic::Ordering::SeqCst);
        Ok(self.state_with_creation_elapsed())
    }

    /// # Errors
    ///
    /// Returns an error when the cleared goal state cannot be persisted.
    pub fn clear(&mut self, session: &mut SessionManager) -> anyhow::Result<()> {
        self.set_state(session, empty_goal_state())?;
        self.owed_continuation_for_rlm_work = false;
        self.continuation_consumed();
        Ok(())
    }

    fn set_state(&mut self, session: &mut SessionManager, next: GoalState) -> anyhow::Result<()> {
        let now = now_millis();
        let normalized = normalize_goal_state(GoalState {
            updated_at: Some(now),
            ..next
        });
        let normalized = match normalized.created_at {
            Some(created_at) => GoalState {
                time_used_seconds: creation_elapsed_seconds(Some(created_at), now),
                ..normalized
            },
            None => normalized,
        };
        let value = serde_json::to_value(&normalized)?;
        session.append_custom_entry(GOAL_STATE_CUSTOM_TYPE, Some(value))?;
        session.flush_now()?;
        if normalized.status != GoalStatus::Active {
            self.continuation_consumed();
        }
        self.state = normalized;
        Ok(())
    }

    pub fn billed_row_recorder(&self) -> impl Fn(&pa_types::ai::Usage) + Send + Sync + 'static {
        let billed_tokens = std::sync::Arc::clone(&self.billed_tokens);
        move |usage| {
            billed_tokens.fetch_add(
                goal_token_delta_for_usage(usage.input as i64, usage.output as i64),
                std::sync::atomic::Ordering::SeqCst,
            );
        }
    }

    /// # Errors
    ///
    /// Returns an error when the accounted goal state cannot be persisted.
    pub fn record_assistant_usage(
        &mut self,
        session: &mut SessionManager,
        message_id: &str,
        usage: &pa_types::ai::Usage,
    ) -> anyhow::Result<UsageOutcome> {
        if self.state.status != GoalStatus::Active {
            self.billed_tokens
                .store(0, std::sync::atomic::Ordering::SeqCst);
            return Ok(UsageOutcome::Ignored);
        }
        if self.accounted_messages.contains(message_id) {
            return Ok(UsageOutcome::Ignored);
        }
        let billed_tokens = self
            .billed_tokens
            .swap(0, std::sync::atomic::Ordering::SeqCst);
        let token_delta =
            goal_token_delta_for_usage(usage.input as i64, usage.output as i64) + billed_tokens;
        let next_goal = GoalState {
            tokens_used: self.state.tokens_used + token_delta,
            ..self.state.clone()
        };
        let budget_reached = next_goal
            .token_budget
            .is_some_and(|budget| next_goal.tokens_used >= budget);
        let persisted = if budget_reached {
            let token_budget = next_goal.token_budget;
            let budget_reason = token_budget
                .map(|budget| format!("Reached {budget} token goal budget"))
                .unwrap_or_default();
            self.set_state(
                session,
                GoalState {
                    active: false,
                    status: GoalStatus::BudgetLimited,
                    last_reason: Some(budget_reason),
                    last_error: None,
                    ..next_goal
                },
            )
        } else {
            self.set_state(session, next_goal)
        };
        if let Err(error) = persisted {
            self.billed_tokens
                .fetch_add(billed_tokens, std::sync::atomic::Ordering::SeqCst);
            return Err(error);
        }
        self.accounted_messages.insert(message_id.to_string());
        Ok(if budget_reached {
            UsageOutcome::BudgetReached
        } else {
            UsageOutcome::Accounted
        })
    }

    /// # Errors
    ///
    /// Returns an error when the paused goal state cannot be persisted.
    pub fn pause(&mut self, session: &mut SessionManager, reason: &str) -> anyhow::Result<()> {
        if self.state.status != GoalStatus::Active {
            return Ok(());
        }
        let billed_tokens = self
            .billed_tokens
            .swap(0, std::sync::atomic::Ordering::SeqCst);
        let paused = self.set_state(
            session,
            GoalState {
                active: false,
                status: GoalStatus::Paused,
                tokens_used: self.state.tokens_used + billed_tokens,
                last_reason: Some(reason.to_string()),
                last_error: None,
                ..self.state.clone()
            },
        );
        if let Err(error) = paused {
            self.billed_tokens
                .fetch_add(billed_tokens, std::sync::atomic::Ordering::SeqCst);
            return Err(error);
        }
        self.owed_continuation_for_rlm_work = false;
        self.continuation_consumed();
        Ok(())
    }

    /// # Errors
    ///
    /// Returns an error when the resumed state or its continuation message cannot be persisted.
    pub fn resume(
        &mut self,
        session: &mut SessionManager,
    ) -> anyhow::Result<Option<CustomMessage>> {
        if self.state.objective.is_none() {
            return Ok(None);
        }
        if !matches!(
            self.state.status,
            GoalStatus::Paused | GoalStatus::BudgetLimited
        ) {
            return Ok(None);
        }
        let exhausted = self
            .state
            .token_budget
            .is_some_and(|budget| self.state.tokens_used >= budget);
        let next_status = if exhausted {
            GoalStatus::BudgetLimited
        } else {
            GoalStatus::Active
        };
        self.set_state(
            session,
            GoalState {
                active: next_status == GoalStatus::Active,
                status: next_status,
                last_reason: exhausted.then(|| "Goal token budget already reached".to_string()),
                last_error: None,
                ..self.state.clone()
            },
        )?;
        if next_status == GoalStatus::Active {
            self.billed_tokens
                .store(0, std::sync::atomic::Ordering::SeqCst);
            return Ok(create_goal_context_message(
                &self.state,
                GoalContextKind::Continuation,
                &[],
            )
            .ok());
        }
        Ok(None)
    }

    /// # Errors
    ///
    /// Returns an error when the completed goal state cannot be persisted.
    pub fn complete(&mut self, session: &mut SessionManager) -> anyhow::Result<()> {
        if self.state.objective.is_none() || self.state.status == GoalStatus::Idle {
            return Ok(());
        }
        self.set_state(
            session,
            GoalState {
                active: false,
                status: GoalStatus::Complete,
                last_reason: Some("Goal achieved".to_string()),
                last_error: None,
                ..self.state.clone()
            },
        )
    }

    /// # Errors
    ///
    /// Returns an error when the terminal goal state cannot be persisted.
    pub fn finish_for_terminal_message(
        &mut self,
        session: &mut SessionManager,
        stop_reason: pa_types::ai::StopReason,
        error_message: Option<&str>,
    ) -> anyhow::Result<()> {
        use pa_types::ai::StopReason;
        if self.state.status != GoalStatus::Active {
            return Ok(());
        }
        if let StopReason::Error = stop_reason {
            let reason = error_message
                .filter(|message| !message.is_empty())
                .unwrap_or("Assistant response failed");
            self.set_state(
                session,
                GoalState {
                    active: false,
                    status: GoalStatus::Error,
                    last_reason: Some(reason.to_string()),
                    last_error: Some(reason.to_string()),
                    ..self.state.clone()
                },
            )?;
        }
        Ok(())
    }

    /// # Errors
    ///
    /// Returns an error when the state or its context message cannot be persisted or built.
    pub fn next_continuation_message(
        &mut self,
        session: &mut SessionManager,
        last_turn: Option<&pa_agent::types::AssistantMessage>,
    ) -> anyhow::Result<Option<CustomMessage>> {
        if self.state.status != GoalStatus::Active || self.state.objective.is_none() {
            return Ok(None);
        }
        if let Some(turn) = last_turn {
            if !self.progress_gate(session, turn)? {
                return Ok(None);
            }
        }

        if self.state.status == GoalStatus::Active
            && self.no_progress_streak >= CONTINUATION_NO_PROGRESS_CAP
        {
            let reason = progress::CONTINUATION_NO_PROGRESS_CAP_REASON.to_string();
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
            return Ok(None);
        }
        let now = now_millis();
        if now < self.no_progress_backoff_until_ms || now < self.parked_refusal_until_ms {
            return Ok(None);
        }
        if self.pending_continuation() {
            return Ok(None);
        }
        self.set_state(
            session,
            GoalState {
                continuations_used: self.state.continuations_used + 1,
                last_reason: None,
                last_error: None,
                ..self.state.clone()
            },
        )?;
        let message =
            create_goal_context_message(&self.state, GoalContextKind::Continuation, &[]).ok();
        if message.is_some() {
            self.mark_continuation_pending();
        }
        Ok(message)
    }

    pub fn mark_continuation_owed(&mut self) {
        if self.pending_continuation() {
            return;
        }
        self.owed_continuation_for_rlm_work = true;
    }

    #[must_use]
    pub fn owes_continuation(&self) -> bool {
        self.owed_continuation_for_rlm_work
    }

    /// # Errors
    ///
    /// Returns the mint error of the owed continuation.
    pub fn take_owed_continuation(
        &mut self,
        session: &mut SessionManager,
        last_turn: Option<&pa_agent::types::AssistantMessage>,
    ) -> anyhow::Result<Option<CustomMessage>> {
        let owed = self.owed_continuation_for_rlm_work;
        if !owed {
            return Ok(None);
        }
        if self.pending_continuation() {
            return Ok(None);
        }
        self.owed_continuation_for_rlm_work = false;
        match self.next_continuation_message(session, last_turn) {
            Ok(None) => {
                if self.state.status == GoalStatus::Active {
                    self.owed_continuation_for_rlm_work = true;
                }
                Ok(None)
            }
            Ok(message) => Ok(message),
            Err(error) => {
                self.owed_continuation_for_rlm_work = true;
                Err(error)
            }
        }
    }

    pub fn continuation_consumed(&mut self) {
        self.pending_continuation
            .store(false, std::sync::atomic::Ordering::SeqCst);
    }

    #[must_use]
    pub fn pending_continuation(&self) -> bool {
        self.pending_continuation
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    #[must_use]
    pub fn pending_continuation_handle(&self) -> std::sync::Arc<std::sync::atomic::AtomicBool> {
        std::sync::Arc::clone(&self.pending_continuation)
    }

    fn mark_continuation_pending(&mut self) {
        self.pending_continuation
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// # Errors
    ///
    /// Returns an error when the rolled-back goal state cannot be persisted.
    pub fn rollback_continuation_mint(
        &mut self,
        session: &mut SessionManager,
    ) -> anyhow::Result<()> {
        if self.state.continuations_used == 0 {
            self.continuation_consumed();
            return Ok(());
        }
        let rolled_back = self.set_state(
            session,
            GoalState {
                continuations_used: self.state.continuations_used - 1,
                ..self.state.clone()
            },
        );
        self.continuation_consumed();
        rolled_back
    }

    #[cfg(test)]
    #[must_use]
    pub fn no_progress_streak(&self) -> u32 {
        self.no_progress_streak
    }

    #[must_use]
    pub fn backoff_wake_at(&self) -> Option<u64> {
        let until = self.no_progress_backoff_until_ms;
        (self.state.status == GoalStatus::Active && until > now_millis()).then_some(until)
    }

    #[must_use]
    pub fn take_backoff_wake_at(&mut self) -> Option<u64> {
        let until = self.no_progress_backoff_until_ms;
        if self.state.status != GoalStatus::Active || until == 0 {
            return None;
        }
        self.no_progress_backoff_until_ms = 0;
        Some(until)
    }

    #[must_use]
    pub fn owns_continuation_wakeup(&self) -> bool {
        self.state.status == GoalStatus::Active && self.state.objective.is_some()
    }

    #[must_use]
    pub fn active_objective(&self) -> Option<String> {
        (self.state.status == GoalStatus::Active)
            .then(|| self.state.objective.clone())
            .flatten()
    }
}

impl Default for GoalDriver {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests;
