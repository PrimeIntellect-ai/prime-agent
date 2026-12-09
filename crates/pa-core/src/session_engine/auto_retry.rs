use std::future::Future;

use pa_agent::abort::AbortSignal;
use pa_agent::types::{AssistantMessage, StopReason};

use super::provider_park::{is_quota_block_failure, ParkDecisionCallback};
use super::provider_retry::{
    has_provider_stream_failure, is_agent_lifecycle_failure, is_context_overflow_failure,
    is_permanent_provider_failure_kind, is_unsupported_tool_failure, jittered_delay_ms,
    provider_retry_delay, provider_stream_failure_kind, provider_stream_failure_retry_after_ms,
    provider_stream_failure_status, retry_jitter_rand01, ProviderRetryDelay, ProviderRetryPolicy,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RetryStartReason {
    Quick,
    Backup { backup_model: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutoRetryEvent {
    Start {
        attempt: u32,
        max_attempts: u32,
        delay_ms: u64,
        error_message: String,
        reason: RetryStartReason,
    },
    End {
        /// Immutable cancellation outcome, independent of the error text.
        aborted: bool,
        success: bool,
        attempt: u32,
        final_error: Option<String>,
        restored_model: Option<String>,
    },
}

/// The host's verdict on a credential rejection (kind `auth`) about to be retried.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthRecovery {
    Retry,
    /// End the turn with this user-facing error.
    EndTurn(String),
}

pub type AuthRecoveryFuture =
    std::pin::Pin<Box<dyn std::future::Future<Output = AuthRecovery> + Send>>;

/// Consulted before a credential rejection's one retry.
pub type AuthRecoveryCallback<'a> = &'a mut dyn FnMut(&AssistantMessage) -> AuthRecoveryFuture;

/// The failed turn carrying the recovery's error, when the recovery ends it.
pub(super) async fn end_turn_on_auth_rejection(
    message: &AssistantMessage,
    auth_recovery: Option<&mut AuthRecoveryCallback<'_>>,
) -> Option<AssistantMessage> {
    if provider_stream_failure_kind(message).as_deref() != Some("auth") {
        return None;
    }
    match auth_recovery?(message).await {
        AuthRecovery::Retry => None,
        AuthRecovery::EndTurn(error) => {
            let mut message = message.clone();
            message.error_message = Some(error);
            Some(message)
        }
    }
}

/// `park` is the quota-park seam, consulted when a server-requested wait
/// exceeds the policy cap: `Some` parks the session, `None` gives up.
/// `auth_recovery` is consulted before a credential rejection's retry.
///
/// # Errors
///
/// Returns the `attempt` future's error when a turn attempt fails, or the
/// `emit` callback's error while observing retry events.
#[allow(clippy::too_many_arguments)]
pub async fn run_turn_with_auto_retry<A, AF, E, EF, W, WF>(
    policy: &ProviderRetryPolicy,
    context_window: u64,
    signal: Option<&AbortSignal>,
    mut attempt: A,
    mut emit: E,
    mut wait: W,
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
{
    let mut retries_performed = 0u32;
    let mut auth_retries = 0u32;
    loop {
        let total_retries = retries_performed + auth_retries;
        let message = attempt().await?;
        if message.stop_reason != StopReason::Error {
            if total_retries > 0 {
                emit(AutoRetryEvent::End {
                    aborted: message.stop_reason == StopReason::Aborted,
                    success: true,
                    attempt: total_retries,
                    final_error: None,
                    restored_model: None,
                })
                .await?;
            }
            return Ok(message);
        }
        if signal.is_some_and(AbortSignal::is_aborted) {
            emit(AutoRetryEvent::End {
                aborted: true,
                success: false,
                attempt: total_retries,
                final_error: Some("Retry cancelled".to_string()),
                restored_model: None,
            })
            .await?;
            return Ok(with_stop_reason_aborted(message));
        }
        let failure_kind = provider_stream_failure_kind(&message);
        let is_auth_failure = failure_kind.as_deref() == Some("auth");
        let non_retryable = is_agent_lifecycle_failure(&message)
            || is_context_overflow_failure(&message, context_window)
            || is_unsupported_tool_failure(&message)
            || is_permanent_provider_failure_kind(
                failure_kind.as_deref(),
                if is_auth_failure {
                    auth_retries
                } else {
                    retries_performed
                },
                provider_stream_failure_status(&message),
            );
        if !policy.enabled || non_retryable {
            if total_retries > 0
                || (has_provider_stream_failure(&message)
                    && !is_context_overflow_failure(&message, context_window))
            {
                emit(AutoRetryEvent::End {
                    aborted: false,
                    success: false,
                    attempt: total_retries,
                    final_error: Some(final_error_of(&message)),
                    restored_model: None,
                })
                .await?;
            }
            return Ok(message);
        }
        if let Some(message) = end_turn_on_auth_rejection(&message, auth_recovery.as_mut()).await {
            emit(AutoRetryEvent::End {
                aborted: false,
                success: false,
                attempt: total_retries,
                final_error: Some(final_error_of(&message)),
                restored_model: None,
            })
            .await?;
            return Ok(message);
        }
        // Auth recovery uses its own single-attempt counter so an ordinary
        // `max_retries = 0` budget does not discard a refreshed credential.
        let delay_attempt = if is_auth_failure {
            auth_retries += 1;
            auth_retries
        } else {
            // The attempt counter bumps before deciding, so the exhaustion
            // check compares past `max_retries`.
            retries_performed += 1;
            retries_performed
        };
        let next_total_retries = retries_performed + auth_retries;
        let delay = provider_retry_delay(
            delay_attempt,
            provider_stream_failure_retry_after_ms(&message),
            policy,
        );
        let delay_ms = match delay {
            ProviderRetryDelay::Wait { delay_ms } => {
                if !is_auth_failure && retries_performed > policy.max_retries {
                    emit(AutoRetryEvent::End {
                        aborted: false,
                        success: false,
                        attempt: total_retries,
                        final_error: Some(final_error_of(&message)),
                        restored_model: None,
                    })
                    .await?;
                    return Ok(message);
                }
                jittered_delay_ms(delay_ms, retry_jitter_rand01())
            }
            ProviderRetryDelay::ExceedsCap { retry_after_ms } => {
                let abort = format!(
                    "Provider requested a {}s wait before retrying (above retry.provider.maxRetryDelayMs={}ms)",
                    retry_after_ms.div_ceil(1000),
                    policy.max_retry_delay_ms,
                );
                let parked = if is_quota_block_failure(&message) {
                    match park.as_deref_mut() {
                        Some(park) => park(message.clone(), &abort).await,
                        None => None,
                    }
                } else {
                    None
                };
                let final_error = match parked {
                    Some(outcome) => outcome.status_message,
                    None => format!(
                        "{abort}: {}",
                        message.error_message.as_deref().unwrap_or("unknown error"),
                    ),
                };
                emit(AutoRetryEvent::End {
                    aborted: false,
                    success: false,
                    attempt: total_retries,
                    restored_model: None,
                    final_error: Some(final_error),
                })
                .await?;
                return Ok(message);
            }
        };
        emit(AutoRetryEvent::Start {
            attempt: next_total_retries,
            max_attempts: policy.max_retries.max(next_total_retries),
            delay_ms,
            error_message: final_error_of(&message),
            reason: RetryStartReason::Quick,
        })
        .await?;
        if !wait(std::time::Duration::from_millis(delay_ms)).await {
            emit(AutoRetryEvent::End {
                aborted: true,
                success: false,
                attempt: next_total_retries,
                final_error: Some("Retry cancelled".to_string()),
                restored_model: None,
            })
            .await?;
            return Ok(with_stop_reason_aborted(message));
        }
    }
}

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
