//! Provider failover: keeps a turn alive across configured providers serving the same model — a
//! spent per-provider retry budget re-routes to the next provider in catalog order; the decision
//! logic is pure, the caller owns the sleep/switch. Divergence (operator ruling 2026-09-23): retry
//! waits carry ±20% jitter (TS has none).

use std::future::Future;

use pa_agent::abort::AbortSignal;
use pa_agent::types::{AssistantMessage, StopReason};
use pa_types::ai::Model;

use super::auto_retry::{
    end_turn_on_auth_rejection, run_turn_with_auto_retry, AuthRecoveryCallback, AutoRetryEvent,
    RetryStartReason,
};
use super::provider_park::{is_quota_block_failure, ParkDecisionCallback};
use super::provider_retry::{
    has_provider_stream_failure, is_agent_lifecycle_failure, is_context_overflow_failure,
    is_permanent_provider_failure_kind, is_unsupported_tool_failure, jittered_delay_ms,
    provider_retry_delay, provider_stream_failure_kind, provider_stream_failure_retry_after_ms,
    provider_stream_failure_status, retry_jitter_rand01, ProviderRetryDelay, ProviderRetryPolicy,
};

/// Per-provider retry budget and backoff schedule (settings
/// `retry.failover`). With no failover candidate the TS quick-retry
/// policy alone governs the turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderFailoverPolicy {
    pub enabled: bool,
    pub max_retries: u32,
    /// First backoff delay (doubles each retry).
    pub base_delay_ms: u64,
    pub max_delay_ms: u64,
}

/// 3 retries per provider, 1s doubling backoff capped at 30s.
/// (SANCTIONED DIVERGENCE, operator ruling 2026-09-23 "30 retries is a
/// lot for provider failures": this was 5.)
pub const DEFAULT_PROVIDER_FAILOVER_POLICY: ProviderFailoverPolicy = ProviderFailoverPolicy {
    enabled: true,
    max_retries: 3,
    base_delay_ms: 1000,
    max_delay_ms: 30000,
};

/// The whole-episode retry ceiling (SANCTIONED DIVERGENCE, operator
/// ruling 2026-09-23): the band tops at 8, the same anchor as TS's own
/// provider-wait `maxParks: 8` — the chain gives up after 8 retries no
/// matter how many candidates remain.
pub const MAX_TOTAL_PROVIDER_RETRIES: u32 = 8;

fn per_provider_policy(
    failover: &ProviderFailoverPolicy,
    server_wait_cap_ms: u64,
) -> ProviderRetryPolicy {
    ProviderRetryPolicy {
        enabled: true,
        max_retries: failover.max_retries,
        base_delay_ms: failover.base_delay_ms,
        max_retry_delay_ms: server_wait_cap_ms,
        max_delay_ms: failover.max_delay_ms,
    }
}

/// Backoff delay before retry `attempt` (1-based) on one provider; a server-requested wait
/// (`Retry-After`) is honored like the TS quick-retry delay.
#[must_use]
pub fn failover_retry_delay(
    attempt: u32,
    retry_after_ms: Option<u64>,
    failover: &ProviderFailoverPolicy,
    server_wait_cap_ms: u64,
) -> ProviderRetryDelay {
    provider_retry_delay(
        attempt,
        retry_after_ms,
        &per_provider_policy(failover, server_wait_cap_ms),
    )
}

/// Drive one turn through the provider-failover chain. With failover disabled or no candidates this
/// is exactly [`run_turn_with_auto_retry`] under `quick_policy`; otherwise each provider gets
/// `failover.max_retries` quick retries, and a spent budget switches to the next candidate
/// immediately. `switch` re-binds the session to a provider; `restore` hands the primary back and
/// returns its `"provider/model-id"`; `auth_recovery` is the auth-retry seam.
///
/// # Errors
///
/// Returns the final attempt's error when every candidate exhausts its
/// budget, or a callback's error as it surfaces. An `attempt` that
/// errors outright propagates immediately, without spending budget.
#[allow(clippy::too_many_arguments)]
pub async fn run_turn_with_provider_failover<A, AF, E, EF, W, WF, S, SF, R, RF>(
    quick_policy: &ProviderRetryPolicy,
    failover: &ProviderFailoverPolicy,
    candidates: &[Model],
    context_window: u64,
    signal: Option<&AbortSignal>,
    mut attempt: A,
    mut emit: E,
    mut wait: W,
    mut switch: S,
    mut restore: R,
    mut park: Option<ParkDecisionCallback<'_>>,
    mut auth_recovery: Option<AuthRecoveryCallback<'_>>,
) -> anyhow::Result<AssistantMessage>
where
    A: FnMut() -> AF,
    AF: Future<Output = anyhow::Result<AssistantMessage>>,
    E: FnMut(AutoRetryEvent) -> EF,
    EF: Future<Output = anyhow::Result<()>>,
    W: FnMut(std::time::Duration) -> WF,
    WF: Future<Output = bool>,
    S: FnMut(&Model) -> SF,
    SF: Future<Output = anyhow::Result<()>>,
    R: FnMut() -> RF,
    RF: Future<Output = anyhow::Result<Option<String>>>,
{
    if !failover.enabled || candidates.is_empty() {
        // The pass-through moves the park seam: the loop below cannot
        // reach (and must not reborrow) it.
        return run_turn_with_auto_retry(
            quick_policy,
            context_window,
            signal,
            attempt,
            emit,
            wait,
            park,
            auth_recovery,
        )
        .await;
    }
    let mut total_retries = 0u32;
    let mut total_auth_retries = 0u32;
    let mut retries_on_provider = 0u32;
    let mut auth_retries_on_provider = 0u32;
    let mut candidate_index = 0usize;
    let mut switched = false;
    // Track every (provider, model_id) that already served a failed attempt in
    // this episode so a mid-turn `set_model` can never turn the failing route
    // into its own zero-delay backup.
    let mut failed_routes: std::collections::HashSet<(String, String)> =
        std::collections::HashSet::new();
    loop {
        let total_attempts = total_retries + total_auth_retries;
        let mut message = attempt().await?;
        if message.stop_reason != StopReason::Error {
            if switched {
                let restored_model = restore().await?;
                emit(AutoRetryEvent::End {
                    aborted: message.stop_reason == StopReason::Aborted,
                    success: true,
                    attempt: total_attempts,
                    final_error: None,
                    restored_model,
                })
                .await?;
            } else if total_attempts > 0 {
                emit(AutoRetryEvent::End {
                    aborted: message.stop_reason == StopReason::Aborted,
                    success: true,
                    attempt: total_attempts,
                    final_error: None,
                    restored_model: None,
                })
                .await?;
            }
            return Ok(message);
        }
        if signal.is_some_and(AbortSignal::is_aborted) {
            if switched {
                let _ = restore().await?;
            }
            emit(AutoRetryEvent::End {
                aborted: true,
                success: false,
                attempt: total_attempts,
                final_error: Some("Retry cancelled".to_string()),
                restored_model: None,
            })
            .await?;
            return Ok(with_stop_reason_aborted(message));
        }
        let failure_kind = provider_stream_failure_kind(&message);
        let is_auth_failure = failure_kind.as_deref() == Some("auth");
        let backup_auth_exhausted = switched && is_auth_failure && auth_retries_on_provider > 0;
        // Permanent and deterministic failures never walk the chain: a
        // rejected request fails the same way on every provider. A backup
        // provider exhausting its auth retry advances to the next candidate
        // instead of ending the turn while healthy backups remain.
        let non_retryable = is_agent_lifecycle_failure(&message)
            // A context overflow fails identically on every provider (TS
            // `_isRetryableError`): the recovery owns it.
            || is_context_overflow_failure(&message, context_window)
            || is_unsupported_tool_failure(&message)
            || (!backup_auth_exhausted
                && is_permanent_provider_failure_kind(
                    failure_kind.as_deref(),
                    if is_auth_failure {
                        auth_retries_on_provider
                    } else {
                        total_retries
                    },
                    provider_stream_failure_status(&message),
                ));
        if non_retryable {
            if switched {
                let _ = restore().await?;
            }
            // SANCTIONED DIVERGENCE (the 402 diagnosis, operator ruling):
            // a first-attempt provider failure still discloses at
            // attempt 0; the self-managed arms (overflow recovery,
            // lifecycle) stay silent.
            if total_attempts > 0
                || (has_provider_stream_failure(&message)
                    && !is_context_overflow_failure(&message, context_window))
            {
                emit(AutoRetryEvent::End {
                    aborted: false,
                    success: false,
                    attempt: total_attempts,
                    final_error: Some(final_error_of(&message)),
                    restored_model: None,
                })
                .await?;
            }
            return Ok(message);
        }
        let mut advance_after_backup_auth = backup_auth_exhausted;
        if !advance_after_backup_auth {
            if let Some(rejected) =
                end_turn_on_auth_rejection(&message, auth_recovery.as_mut()).await
            {
                if switched {
                    message = rejected;
                    advance_after_backup_auth = true;
                } else {
                    emit(AutoRetryEvent::End {
                        aborted: false,
                        success: false,
                        attempt: total_attempts,
                        final_error: Some(final_error_of(&rejected)),
                        restored_model: None,
                    })
                    .await?;
                    return Ok(rejected);
                }
            }
        }
        // Auth recovery retries the current provider once under its own
        // counter so a `failover.max_retries = 0` budget does not skip the
        // refreshed credential and jump straight to a backup candidate.
        let delay_attempt = if is_auth_failure && !advance_after_backup_auth {
            total_auth_retries += 1;
            auth_retries_on_provider += 1;
            auth_retries_on_provider
        } else {
            failed_routes.insert((message.provider.clone(), message.model.clone()));
            total_retries += 1;
            retries_on_provider += 1;
            // The whole-episode ceiling binds first: a long candidate chain
            // gives up here instead of stacking per-provider budgets.
            if total_retries > MAX_TOTAL_PROVIDER_RETRIES {
                if switched {
                    let _ = restore().await?;
                }
                emit(AutoRetryEvent::End {
                    aborted: false,
                    success: false,
                    attempt: total_attempts,
                    final_error: Some(final_error_of(&message)),
                    restored_model: None,
                })
                .await?;
                return Ok(message);
            }
            if advance_after_backup_auth || retries_on_provider > failover.max_retries {
                let next_total_attempts = total_retries + total_auth_retries;
                let mut next = None;
                while let Some(candidate) = candidates.get(candidate_index) {
                    candidate_index += 1;
                    let same_model = message.model.is_empty() || candidate.id == message.model;
                    let already_failed = failed_routes.iter().any(|(provider, id)| {
                        provider == &candidate.provider && id == &candidate.id
                    });
                    if same_model && !already_failed {
                        next = Some(candidate);
                        break;
                    }
                }
                let Some(next) = next else {
                    if switched {
                        let _ = restore().await?;
                    }
                    emit(AutoRetryEvent::End {
                        aborted: false,
                        success: false,
                        attempt: if advance_after_backup_auth {
                            total_attempts
                        } else {
                            next_total_attempts
                        },
                        final_error: Some(final_error_of(&message)),
                        restored_model: None,
                    })
                    .await?;
                    return Ok(message);
                };
                retries_on_provider = 0;
                auth_retries_on_provider = 0;
                let backup_model = format!("{}/{}", next.provider, next.id);
                switch(next).await?;
                switched = true;
                // The TS backup-model retry re-issues immediately (`delayMs: 0`).
                emit(AutoRetryEvent::Start {
                    attempt: next_total_attempts,
                    max_attempts: failover.max_retries,
                    delay_ms: 0,
                    error_message: final_error_of(&message),
                    reason: RetryStartReason::Backup { backup_model },
                })
                .await?;
                continue;
            }
            retries_on_provider
        };
        let next_total_attempts = total_retries + total_auth_retries;
        let attempts_on_provider = retries_on_provider + auth_retries_on_provider;
        let delay = failover_retry_delay(
            delay_attempt,
            provider_stream_failure_retry_after_ms(&message),
            failover,
            quick_policy.max_retry_delay_ms,
        );
        let delay_ms = match delay {
            // Jittered (SANCTIONED DIVERGENCE, operator ruling
            // 2026-09-23): the jittered value is both waited and
            // reported.
            ProviderRetryDelay::Wait { delay_ms } => {
                jittered_delay_ms(delay_ms, retry_jitter_rand01())
            }
            ProviderRetryDelay::ExceedsCap { retry_after_ms } => {
                if switched {
                    let _ = restore().await?;
                }
                // The give-up sentence here is the park's abort message
                // (TS `reset-too-far`).
                let abort = format!(
                    "Provider requested a {}s wait before retrying (above retry.provider.maxRetryDelayMs={}ms)",
                    retry_after_ms.div_ceil(1000),
                    quick_policy.max_retry_delay_ms,
                );
                // The park seam is a quota-failure seam: other
                // server-requested waits keep the give-up.
                let parked = if is_quota_block_failure(&message) {
                    match park.as_deref_mut() {
                        Some(park) => park(message.clone(), &abort).await,
                        None => None,
                    }
                } else {
                    None
                };
                let final_error = match parked {
                    // The parked status replaces the give-up (TS
                    // `_finishQuotaParkedTurn`'s `finalError`).
                    Some(outcome) => outcome.status_message,
                    None => format!(
                        "{abort}: {}",
                        message.error_message.as_deref().unwrap_or("unknown error"),
                    ),
                };
                emit(AutoRetryEvent::End {
                    aborted: false,
                    success: false,
                    attempt: total_attempts,
                    final_error: Some(final_error),
                    restored_model: None,
                })
                .await?;
                return Ok(message);
            }
        };
        emit(AutoRetryEvent::Start {
            attempt: attempts_on_provider,
            max_attempts: failover.max_retries.max(attempts_on_provider),
            delay_ms,
            error_message: final_error_of(&message),
            reason: RetryStartReason::Quick,
        })
        .await?;
        if !wait(std::time::Duration::from_millis(delay_ms)).await {
            if switched {
                let _ = restore().await?;
            }
            emit(AutoRetryEvent::End {
                aborted: true,
                success: false,
                attempt: next_total_attempts,
                final_error: Some("Retry cancelled".to_string()),
                restored_model: None,
            })
            .await?;
            return Ok(with_stop_reason_aborted(message));
        }
    }
}

/// The user-visible error text of a failed turn.
fn final_error_of(message: &AssistantMessage) -> String {
    message
        .error_message
        .as_deref()
        .filter(|error| !error.is_empty())
        .unwrap_or("Unknown error")
        .to_string()
}

fn with_stop_reason_aborted(mut message: AssistantMessage) -> AssistantMessage {
    message.stop_reason = StopReason::Aborted;
    message
}

#[cfg(test)]
mod tests;
