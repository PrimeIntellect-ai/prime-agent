//! Provider retry policy: the single shared policy for provider-failure retries
//! (permanent kinds, Retry-After-aware capped delays), shared by the session
//! auto-retry loop and one-shot completion helpers; failures ride the assistant
//! message as a `provider_stream_failure` diagnostic (kind, status, `retryAfterMs`).

use pa_agent::abort::AbortSignal;
use pa_agent::types::{AssistantContent, AssistantMessage, AssistantMessageDiagnostic, StopReason};
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderRetryPolicy {
    pub enabled: bool,
    pub max_retries: u32,
    pub base_delay_ms: u64,
    /// Max server-requested retry delay before giving up; 0 disables the cap.
    pub max_retry_delay_ms: u64,
    /// Ceiling on the exponential backoff; the default is unbounded
    /// (the TS quick-retry loop grows without bound).
    pub max_delay_ms: u64,
}

/// No backoff ceiling (the TS quick-retry schedule).
pub const UNBOUNDED_BACKOFF_MS: u64 = u64::MAX;

/// Default policy (also the settings defaults).
pub const DEFAULT_PROVIDER_RETRY_POLICY: ProviderRetryPolicy = ProviderRetryPolicy {
    enabled: true,
    max_retries: 5,
    base_delay_ms: 2000,
    max_retry_delay_ms: 60000,
    max_delay_ms: UNBOUNDED_BACKOFF_MS,
};

/// Resolution of one retry-delay decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderRetryDelay {
    /// Wait `delay_ms`, then retry.
    Wait { delay_ms: u64 },
    /// The server-requested wait exceeds the policy cap; give up.
    ExceedsCap { retry_after_ms: u64 },
}

/// Node caps timers at 2^31-1 ms; longer delays overflow setTimeout and fire
/// after ~1ms. Cap the computed wait at the same bound.
const MAX_TIMER_DELAY_MS: u64 = 2_147_483_647;

/// Local listener/lifecycle crashes are not provider failures; never retry them.
#[must_use]
pub fn is_agent_lifecycle_failure(message: &AssistantMessage) -> bool {
    message.diagnostics.as_ref().is_some_and(|diagnostics| {
        diagnostics
            .iter()
            .any(|diagnostic| diagnostic.kind == "agent_lifecycle_failure")
    })
}

/// A context-overflow failure: re-issuing it unchanged can never
/// succeed; the compact-and-retry recovery owns it.
#[must_use]
pub fn is_context_overflow_failure(message: &AssistantMessage, context_window: u64) -> bool {
    // The shared overflow classifier works over the wire message shape;
    // a round-trip failure means no usage/error fields to inspect.
    let Some(wire) = serde_json::to_value(message)
        .ok()
        .and_then(|value| serde_json::from_value::<pa_types::ai::AssistantMessage>(value).ok())
    else {
        return false;
    };
    pa_ai::is_context_overflow(&wire, (context_window > 0).then_some(context_window))
}

/// The model router's tool-use rejection marker, matched case-insensitively but
/// only together with the classified 404 status: the text alone is
/// provider-controllable and must never steer the retry policy on its own.
const UNSUPPORTED_TOOL_FAILURE_MARKER: &str = "no endpoints found that support tool use";

/// A router rejection for a model that cannot serve tool use: a
/// permanent capability mismatch (every provider rejects identically),
/// never retried and never failed over.
#[must_use]
pub fn is_unsupported_tool_failure(message: &AssistantMessage) -> bool {
    provider_stream_failure_status(message) == Some(404)
        && message.error_message.as_deref().is_some_and(|error| {
            error
                .to_ascii_lowercase()
                .contains(UNSUPPORTED_TOOL_FAILURE_MARKER)
        })
}

/// The `details` payload of the `provider_stream_failure` diagnostic.
#[must_use]
pub fn provider_stream_failure_details(message: &AssistantMessage) -> Option<&Value> {
    message
        .diagnostics
        .as_ref()?
        .iter()
        .find(|diagnostic| diagnostic.kind == "provider_stream_failure")
        .and_then(|diagnostic| diagnostic.details.as_ref())
        .filter(|details| details.is_object())
}

pub fn provider_stream_failure_kind(message: &AssistantMessage) -> Option<String> {
    provider_stream_failure_details(message)?
        .get("kind")
        .and_then(Value::as_str)
        .map(str::to_string)
}

pub fn provider_stream_failure_retry_after_ms(message: &AssistantMessage) -> Option<u64> {
    provider_stream_failure_details(message)?
        .get("retryAfterMs")
        .and_then(Value::as_u64)
}

pub fn provider_stream_failure_status(message: &AssistantMessage) -> Option<u16> {
    provider_stream_failure_details(message)?
        .get("status")
        .and_then(Value::as_u64)
        .and_then(|status| u16::try_from(status).ok())
}

/// The failure-scoped disclosure's gate. Lifecycle failures and abort
/// conversions stay silent (the 402 diagnosis: only a real provider
/// failure must never settle silently).
#[must_use]
pub fn has_provider_stream_failure(message: &AssistantMessage) -> bool {
    provider_stream_failure_details(message).is_some()
}

/// Deterministic rejections never retry; auth gets one retry before it
/// can be marked stale. A 404 is transient (routing blips). Safety
/// filters never retry (TS #2472).
#[must_use]
pub fn is_permanent_provider_failure_kind(
    kind: Option<&str>,
    retries_performed: u32,
    status: Option<u16>,
) -> bool {
    match kind {
        Some("invalid_request") if status == Some(404) => false,
        // A payment failure never refills mid-ladder, so it settles on
        // the first attempt (the disclosure row still fires).
        Some("invalid_request" | "refusal" | "permission" | "safety" | "payment_required") => true,
        // Auth retries once before it can be marked stale; an empty
        // reply retries [`MAX_EMPTY_REPLY_RETRIES`] times before its
        // turn fails.
        Some("auth") => retries_performed > 0,
        Some(INCOMPLETE_REPLY_KIND) => retries_performed >= MAX_EMPTY_REPLY_RETRIES,
        _ => false,
    }
}

/// The `provider_stream_failure` kind of a final reply that cannot end its
/// turn (see [`incomplete_reply_reason`]). It gets
/// [`MAX_EMPTY_REPLY_RETRIES`] retries.
pub const INCOMPLETE_REPLY_KIND: &str = "incomplete_reply";

/// How many retries an empty final reply (`stop=stop`, no visible text
/// where an answer is owed) gets before the turn fails: 3 (operator
/// directive 2026-12-06, the 01a20f87 incident — a bloated context
/// silently dropped to idle after a single empty-reply retry).
pub const MAX_EMPTY_REPLY_RETRIES: u32 = 3;

/// The absolute context bar for the empty-reply auto-compaction arm: a
/// context at or past this many tokens is heavily loaded even when the
/// model's window is unknown.
pub const EMPTY_REPLY_COMPACTION_MIN_TOKENS: u64 = 200_000;

/// Whether an empty reply occurred on a heavily loaded context that owes
/// one compaction pass before the turn retries: at least half the active
/// model's context window, or [`EMPTY_REPLY_COMPACTION_MIN_TOKENS`]
/// tokens when the window is unknown.
#[must_use]
pub fn empty_reply_compaction_due(context_tokens: u64, context_window: u64) -> bool {
    (context_window > 0 && context_tokens >= context_window / 2)
        || context_tokens >= EMPTY_REPLY_COMPACTION_MIN_TOKENS
}

/// Why a final reply cannot end its turn, if it cannot. The agent loop ends
/// a turn on any reply without a tool call, so a clean stop with no visible
/// text would otherwise end the turn as if it were an answer. A reply that
/// hit the output-token cap (`StopReason::Length`) settles cleanly with its
/// own stop reason (so ACP maps it to `max_tokens` instead of retrying or
/// failing the turn). A turn that owes no answer (`owes_answer` false:
/// harness notices and agent messages) may end silently. A silent context
/// overflow stays with the overflow recovery.
#[must_use]
pub fn incomplete_reply_reason(
    message: &AssistantMessage,
    owes_answer: bool,
    context_window: u64,
) -> Option<&'static str> {
    if message
        .content
        .iter()
        .any(|block| matches!(block, AssistantContent::ToolCall(_)))
        || is_context_overflow_failure(message, context_window)
    {
        return None;
    }
    let has_visible_text = message
        .content
        .iter()
        .any(|block| matches!(block, AssistantContent::Text(text) if !text.text.trim().is_empty()));
    match message.stop_reason {
        StopReason::Stop if owes_answer && !has_visible_text => {
            Some("The model ended its reply with no visible answer")
        }
        _ => None,
    }
}

/// `message` as a retryable provider failure carrying `reason`.
#[must_use]
pub fn incomplete_reply_failure(mut message: AssistantMessage, reason: &str) -> AssistantMessage {
    message.stop_reason = StopReason::Error;
    message.error_message = Some(reason.to_string());
    message
        .diagnostics
        .get_or_insert_with(Vec::new)
        .push(AssistantMessageDiagnostic {
            kind: "provider_stream_failure".to_string(),
            timestamp: message.timestamp,
            error: None,
            details: Some(serde_json::json!({ "kind": INCOMPLETE_REPLY_KIND })),
        });
    message
}

/// Jitter band on the computed backoff (SANCTIONED DIVERGENCE from TS
/// `providerRetryDelay`, which has none): sessions hammering one rate-limited
/// provider do not re-converge on the same exponential-ladder ticks (the
/// 429-storm operator incident). The jittered value is what the caller waits AND reports.
const RETRY_JITTER_FRACTION: f64 = 0.2;

/// The retry wait for `delay_ms`, jittered by `rand01` (a uniform sample in
/// `[0, 1]`; `0.5` is the identity); pure so tests stay deterministic.
#[must_use]
pub fn jittered_delay_ms(delay_ms: u64, rand01: f64) -> u64 {
    let rand01 = rand01.clamp(0.0, 1.0);
    let factor = 1.0 + RETRY_JITTER_FRACTION * (2.0 * rand01 - 1.0);
    ((delay_ms as f64) * factor).round() as u64
}

/// One uniform sample in `[0, 1]` for [`jittered_delay_ms`]: a time-seeded
/// xorshift step (uniformity is not security here, only spread).
pub fn retry_jitter_rand01() -> f64 {
    static CALLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let count = CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| {
            u64::from(duration.subsec_nanos()) ^ (duration.as_secs() << 32)
        });
    let mut x = nanos ^ count.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    x ^= x >> 12;
    x ^= x << 25;
    x ^= x >> 27;
    (x % 10_000) as f64 / 10_000.0
}

/// Delay before retry `attempt` (1-based), honoring a server-requested wait.
#[must_use]
pub fn provider_retry_delay(
    attempt: u32,
    retry_after_ms: Option<u64>,
    policy: &ProviderRetryPolicy,
) -> ProviderRetryDelay {
    if let Some(retry_after_ms) = retry_after_ms {
        if policy.max_retry_delay_ms > 0 && retry_after_ms > policy.max_retry_delay_ms {
            return ProviderRetryDelay::ExceedsCap { retry_after_ms };
        }
    }
    let exponential = policy
        .base_delay_ms
        .saturating_mul(2u64.saturating_pow(attempt.saturating_sub(1)))
        .min(policy.max_delay_ms);
    let delay_ms = exponential
        .max(retry_after_ms.unwrap_or(0))
        .min(MAX_TIMER_DELAY_MS);
    ProviderRetryDelay::Wait { delay_ms }
}

/// One-shot completion with the shared retry policy, for consumers outside the session
/// auto-retry loop. A message whose stop reason is `error` is classified against the
/// policy and retried when transient; `wait` returning `false` aborts with `Aborted`.
///
/// # Errors
///
/// Returns the `attempt` future's error when the completion attempt fails.
pub async fn complete_with_provider_retry<A, AF, W, WF>(
    policy: &ProviderRetryPolicy,
    signal: Option<&AbortSignal>,
    mut wait: W,
    mut attempt: A,
) -> anyhow::Result<AssistantMessage>
where
    A: FnMut() -> AF,
    AF: std::future::Future<Output = anyhow::Result<AssistantMessage>>,
    W: FnMut(std::time::Duration) -> WF,
    WF: std::future::Future<Output = bool>,
{
    let max_retries = if policy.enabled {
        policy.max_retries
    } else {
        0
    };
    let mut retries_performed = 0u32;
    loop {
        let message = attempt().await?;
        if message.stop_reason != StopReason::Error {
            return Ok(message);
        }
        if signal.is_some_and(AbortSignal::is_aborted) {
            return Ok(with_stop_reason_aborted(message));
        }
        if retries_performed >= max_retries
            || is_agent_lifecycle_failure(&message)
            || is_unsupported_tool_failure(&message)
        {
            return Ok(message);
        }
        let kind = provider_stream_failure_kind(&message);
        let status = provider_stream_failure_status(&message);
        if is_permanent_provider_failure_kind(kind.as_deref(), retries_performed, status) {
            return Ok(message);
        }
        let delay = provider_retry_delay(
            retries_performed + 1,
            provider_stream_failure_retry_after_ms(&message),
            policy,
        );
        let ProviderRetryDelay::Wait { delay_ms } = delay else {
            return Ok(message);
        };
        let delay_ms = jittered_delay_ms(delay_ms, retry_jitter_rand01());
        if !wait(std::time::Duration::from_millis(delay_ms)).await {
            return Ok(with_stop_reason_aborted(message));
        }
        retries_performed += 1;
    }
}

fn with_stop_reason_aborted(mut message: AssistantMessage) -> AssistantMessage {
    message.stop_reason = StopReason::Aborted;
    message
}

#[cfg(test)]
mod tests;
