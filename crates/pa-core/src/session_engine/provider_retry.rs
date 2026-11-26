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
    max_retries: 3,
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
        // Auth retries once before it can be marked stale; an incomplete
        // reply retries once before its turn fails.
        Some("auth" | INCOMPLETE_REPLY_KIND) => retries_performed > 0,
        _ => false,
    }
}

/// The `provider_stream_failure` kind of a final reply that cannot end its
/// turn (see [`incomplete_reply_reason`]). It gets one retry.
pub const INCOMPLETE_REPLY_KIND: &str = "incomplete_reply";

/// Why a final reply cannot end its turn, if it cannot. The agent loop ends
/// a turn on any reply without a tool call, so a reply cut off at the output
/// limit, or a clean stop with no visible text, would otherwise end the turn
/// as if it were the answer. A turn that owes no answer (`owes_answer` false:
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
        StopReason::Length => {
            Some("The model's reply was cut off at its output limit before it finished")
        }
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

/// The one-shot completion policy (the compaction/branch-summary/refine
/// arms' 429 path): three same-provider retries on the 1s/2s/4s
/// exponential ladder, the server's `Retry-After` honored up to the
/// 60-second cap, before the caller fails upward.
pub const ONE_SHOT_PROVIDER_RETRY_POLICY: ProviderRetryPolicy = ProviderRetryPolicy {
    enabled: true,
    max_retries: 3,
    base_delay_ms: 1000,
    max_retry_delay_ms: 60_000,
    max_delay_ms: UNBOUNDED_BACKOFF_MS,
};

/// The pa-ai wire message's `provider_stream_failure` classification, in
/// this module's vocabulary: the one-shot completion arms (compaction,
/// branch summary, refinement) exchange pa-ai wire messages, so their
/// failures cross the crate boundary by wire round-trip (the same seam
/// [`is_context_overflow_failure`] uses). `None` when the message
/// carries no provider stream failure.
fn wire_stream_failure(message: &pa_types::ai::AssistantMessage) -> Option<AssistantMessage> {
    serde_json::to_value(message)
        .ok()
        .and_then(|value| serde_json::from_value::<AssistantMessage>(value).ok())
        .filter(|message| provider_stream_failure_details(message).is_some())
}

/// One-shot completion with the shared 429 path, over the pa-ai wire
/// message shape (the compaction/branch-summary/refine arms): a
/// rate-limit failure is retried on the same provider, bounded by the
/// policy — the exponential ladder with the server's `Retry-After`
/// honored up to the cap — before the final message is returned for the
/// caller to fail upward. Every other failure kind returns immediately;
/// the one-shot arms own their non-429 error surfacing. A `wait`
/// returning `false` aborts.
///
/// # Errors
///
/// Returns the `attempt` future's error when the completion attempt
/// fails outright, and an abort error when a `wait` reports
/// cancellation.
pub async fn complete_with_rate_limit_retry<A, AF, W, WF>(
    policy: &ProviderRetryPolicy,
    mut wait: W,
    mut attempt: A,
) -> anyhow::Result<pa_types::ai::AssistantMessage>
where
    A: FnMut() -> AF,
    AF: std::future::Future<Output = anyhow::Result<pa_types::ai::AssistantMessage>>,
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
        if message.stop_reason != pa_types::ai::StopReason::Error {
            return Ok(message);
        }
        let Some(classified) = wire_stream_failure(&message) else {
            return Ok(message);
        };
        if provider_stream_failure_kind(&classified).as_deref() != Some("rate_limit") {
            return Ok(message);
        }
        if retries_performed >= max_retries {
            return Ok(message);
        }
        let delay = provider_retry_delay(
            retries_performed + 1,
            provider_stream_failure_retry_after_ms(&classified),
            policy,
        );
        let ProviderRetryDelay::Wait { delay_ms } = delay else {
            // A server-requested wait beyond the cap fails upward: a
            // one-shot arm never parks (the session turn owns that seam).
            return Ok(message);
        };
        // SANCTIONED DIVERGENCE, operator ruling 2026-09-23: the
        // jittered value is what the caller waits.
        let delay_ms = jittered_delay_ms(delay_ms, retry_jitter_rand01());
        if !wait(std::time::Duration::from_millis(delay_ms)).await {
            return Err(pa_agent::abort::aborted_error());
        }
        retries_performed += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pa_agent::types::{AssistantContent, AssistantMessageDiagnostic, TextContent, Usage};

    fn error_message(
        kind: Option<&str>,
        status: Option<u16>,
        retry_after_ms: Option<u64>,
    ) -> AssistantMessage {
        let details = serde_json::json!({
            "kind": kind,
            "status": status,
            "retryAfterMs": retry_after_ms,
        });
        AssistantMessage {
            content: vec![AssistantContent::Text(TextContent {
                text: String::new(),
                text_signature: None,
            })],
            api: String::new(),
            provider: "test".to_string(),
            model: "m".to_string(),
            response_model: None,
            response_id: None,
            diagnostics: Some(vec![AssistantMessageDiagnostic {
                kind: "provider_stream_failure".to_string(),
                timestamp: 0,
                error: None,
                details: Some(details),
            }]),
            usage: Usage::zero(),
            stop_reason: StopReason::Error,
            stop_reason_raw: None,
            error_message: Some("provider failed".to_string()),
            timestamp: 0,
        }
    }

    fn ok_message() -> AssistantMessage {
        AssistantMessage {
            content: vec![AssistantContent::Text(TextContent {
                text: "done".to_string(),
                text_signature: None,
            })],
            api: String::new(),
            provider: "test".to_string(),
            model: "m".to_string(),
            response_model: None,
            response_id: None,
            diagnostics: None,
            usage: Usage::zero(),
            stop_reason: StopReason::Stop,
            stop_reason_raw: None,
            error_message: None,
            timestamp: 0,
        }
    }

    /// SANCTIONED DIVERGENCE, operator ruling 2026-09-23: ±20% around
    /// the computed backoff.
    #[test]
    fn jitter_stays_inside_the_band_and_mid_is_identity() {
        assert_eq!(jittered_delay_ms(1000, 0.5), 1000);
        assert_eq!(jittered_delay_ms(1000, 0.0), 800);
        assert_eq!(jittered_delay_ms(1000, 1.0), 1200);
        assert_eq!(jittered_delay_ms(1000, 7.5), 1200); // clamped high
        assert_eq!(jittered_delay_ms(1000, -0.5), 800); // clamped low
        assert_eq!(jittered_delay_ms(0, 0.1), 0);
        assert_eq!(jittered_delay_ms(1, 0.5), 1);
        assert_eq!(jittered_delay_ms(1, 0.1), 1); // 0.8 rounds to 1
        assert_eq!(jittered_delay_ms(2, 0.0), 2); // 1.6 rounds to 2
        for _ in 0..64 {
            let sample = retry_jitter_rand01();
            assert!((0.0..=1.0).contains(&sample), "sample {sample}");
        }
    }

    #[test]
    fn retry_delay_exponentially_backs_off() {
        let policy = ProviderRetryPolicy {
            enabled: true,
            max_retries: 3,
            base_delay_ms: 2000,
            max_retry_delay_ms: 60000,
            max_delay_ms: UNBOUNDED_BACKOFF_MS,
        };
        assert_eq!(
            provider_retry_delay(1, None, &policy),
            ProviderRetryDelay::Wait { delay_ms: 2000 }
        );
        assert_eq!(
            provider_retry_delay(2, None, &policy),
            ProviderRetryDelay::Wait { delay_ms: 4000 }
        );
        assert_eq!(
            provider_retry_delay(3, None, &policy),
            ProviderRetryDelay::Wait { delay_ms: 8000 }
        );
        assert_eq!(
            provider_retry_delay(1, Some(9000), &policy),
            ProviderRetryDelay::Wait { delay_ms: 9000 }
        );
    }

    #[test]
    fn retry_delay_caps_server_requests() {
        let policy = ProviderRetryPolicy {
            enabled: true,
            max_retries: 3,
            base_delay_ms: 2000,
            max_retry_delay_ms: 60000,
            max_delay_ms: UNBOUNDED_BACKOFF_MS,
        };
        assert_eq!(
            provider_retry_delay(1, Some(60001), &policy),
            ProviderRetryDelay::ExceedsCap {
                retry_after_ms: 60001
            }
        );
        // Cap disabled (0): the server wait is honored.
        let uncapped = ProviderRetryPolicy {
            max_retry_delay_ms: 0,
            max_delay_ms: UNBOUNDED_BACKOFF_MS,
            ..policy
        };
        assert_eq!(
            provider_retry_delay(1, Some(120_000), &uncapped),
            ProviderRetryDelay::Wait { delay_ms: 120_000 }
        );
    }

    #[test]
    fn permanent_kinds_never_retry() {
        assert!(is_permanent_provider_failure_kind(
            Some("invalid_request"),
            0,
            Some(400)
        ));
        assert!(is_permanent_provider_failure_kind(Some("refusal"), 0, None));
        assert!(is_permanent_provider_failure_kind(
            Some("permission"),
            0,
            None
        ));
        // TS #2472: safety filters deterministically reject identical
        // requests.
        assert!(is_permanent_provider_failure_kind(Some("safety"), 0, None));
        assert!(is_permanent_provider_failure_kind(
            Some("safety"),
            0,
            Some(400)
        ));
        // Auth retries once before it can be marked stale.
        assert!(!is_permanent_provider_failure_kind(
            Some("auth"),
            0,
            Some(401)
        ));
        assert!(is_permanent_provider_failure_kind(
            Some("auth"),
            1,
            Some(401)
        ));
        assert!(!is_permanent_provider_failure_kind(
            Some("invalid_request"),
            0,
            Some(404)
        ));
        // A 402's deterministic kind is permanent on the first attempt.
        assert!(is_permanent_provider_failure_kind(
            Some("payment_required"),
            0,
            Some(402)
        ));
        assert!(!is_permanent_provider_failure_kind(
            Some("server_error"),
            0,
            None
        ));
        // A dropped stream is transient at every rung of the ladder: the
        // provider ended the response mid-block without a stop signal, so
        // re-issuing the same request can succeed.
        for retries_performed in 0..3 {
            assert!(
                !is_permanent_provider_failure_kind(Some("stream_drop"), retries_performed, None),
                "a stream_drop is retryable at rung {retries_performed}"
            );
        }
        assert!(!is_permanent_provider_failure_kind(None, 0, None));
        // An incomplete reply gets exactly one retry.
        assert!(!is_permanent_provider_failure_kind(
            Some(INCOMPLETE_REPLY_KIND),
            0,
            None
        ));
        assert!(is_permanent_provider_failure_kind(
            Some(INCOMPLETE_REPLY_KIND),
            1,
            None
        ));
    }

    const WINDOW: u64 = 128_000;

    fn reply(stop_reason: StopReason, content: Vec<AssistantContent>) -> AssistantMessage {
        AssistantMessage {
            content,
            stop_reason,
            ..ok_message()
        }
    }

    fn text(text: &str) -> AssistantContent {
        AssistantContent::Text(TextContent {
            text: text.to_string(),
            text_signature: None,
        })
    }

    fn thinking(thinking: &str) -> AssistantContent {
        AssistantContent::Thinking(pa_agent::types::ThinkingContent {
            thinking: thinking.to_string(),
            thinking_signature: None,
            redacted: None,
        })
    }

    fn tool_call() -> AssistantContent {
        AssistantContent::ToolCall(pa_agent::types::ToolCall {
            id: "c".to_string(),
            name: "python_repl".to_string(),
            arguments: serde_json::json!({}),
            thought_signature: None,
        })
    }

    #[test]
    fn a_reply_without_visible_text_cannot_end_a_turn_that_owes_an_answer() {
        for content in [
            vec![thinking("the answer is 42")],
            vec![],
            vec![thinking("planned"), text(" \n\t")],
            vec![text("  ")],
        ] {
            let message = reply(StopReason::Stop, content.clone());
            assert!(
                incomplete_reply_reason(&message, true, WINDOW).is_some(),
                "{content:?} owes an answer"
            );
            assert_eq!(
                incomplete_reply_reason(&message, false, WINDOW),
                None,
                "{content:?} may end a turn that owes no answer"
            );
        }
        for answer in [".", "4", "(no action)"] {
            let message = reply(StopReason::Stop, vec![thinking("t"), text(answer)]);
            assert_eq!(
                incomplete_reply_reason(&message, true, WINDOW),
                None,
                "{answer:?}"
            );
        }
    }

    #[test]
    fn a_reply_cut_off_at_the_output_limit_never_ends_a_turn() {
        for content in [vec![thinking("still thinking")], vec![text("Half of the")]] {
            let message = reply(StopReason::Length, content);
            assert!(incomplete_reply_reason(&message, true, WINDOW).is_some());
            assert!(incomplete_reply_reason(&message, false, WINDOW).is_some());
        }
    }

    #[test]
    fn tool_calls_and_failures_are_not_incomplete_replies() {
        for stop_reason in [StopReason::ToolUse, StopReason::Length, StopReason::Stop] {
            let message = reply(stop_reason, vec![thinking("t"), tool_call()]);
            assert_eq!(incomplete_reply_reason(&message, true, WINDOW), None);
        }
        for stop_reason in [StopReason::Error, StopReason::Aborted] {
            assert_eq!(
                incomplete_reply_reason(&reply(stop_reason, Vec::new()), true, WINDOW),
                None
            );
        }
    }

    #[test]
    fn a_silent_overflow_stays_with_the_overflow_recovery() {
        // The input alone overflowed the window: a clean stop past it, and
        // a length stop with no output, are overflows, not incomplete replies.
        let mut silent = reply(StopReason::Stop, Vec::new());
        silent.usage.input = WINDOW + 1;
        assert_eq!(incomplete_reply_reason(&silent, true, WINDOW), None);
        let mut truncated = reply(StopReason::Length, Vec::new());
        truncated.usage.input = WINDOW;
        assert_eq!(incomplete_reply_reason(&truncated, true, WINDOW), None);
    }

    #[test]
    fn an_incomplete_reply_failure_is_a_retryable_non_overflow_failure() {
        let message = reply(StopReason::Length, vec![thinking("t")]);
        let reason = incomplete_reply_reason(&message, true, WINDOW).expect("incomplete");
        let failure = incomplete_reply_failure(message, reason);
        assert_eq!(failure.stop_reason, StopReason::Error);
        assert_eq!(failure.error_message.as_deref(), Some(reason));
        assert_eq!(
            provider_stream_failure_kind(&failure).as_deref(),
            Some(INCOMPLETE_REPLY_KIND)
        );
        assert!(has_provider_stream_failure(&failure));
        assert!(!is_context_overflow_failure(&failure, 128_000));
        let silent = reply(StopReason::Stop, Vec::new());
        let reason = incomplete_reply_reason(&silent, true, WINDOW).expect("incomplete");
        assert!(!is_context_overflow_failure(
            &incomplete_reply_failure(silent, reason),
            128_000
        ));
    }

    /// The stream-drop arc, end to end: the REAL provider against the
    /// dropped-mid-thinking SSE fixture (no stop signal, no `[DONE]`),
    /// through the real stream adapter and the retry driver — the retry
    /// fires and the completion settles on the retry's healthy stream
    /// (the fleet's death shape, replayed).
    #[tokio::test]
    async fn a_dropped_sse_stream_retries_and_completes_on_the_retry() {
        use crate::session_engine::provider_adapter::{json_round_trip, real_stream_fn};
        use pa_agent::stream::{LlmContext, StreamRequestOptions};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // The dropped body: a thinking delta, then the connection ends
        // mid-block (no `finish_reason`, no `[DONE]`).
        let dropped = "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"model\":\"glm-test\",\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"Let me work through\"},\"finish_reason\":null}]}\n\n";
        // The healthy body the retry receives.
        let healthy = "data: {\"id\":\"c2\",\"object\":\"chat.completion.chunk\",\"model\":\"glm-test\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Recovered on the retry.\"}}]}\n\ndata: {\"id\":\"c2\",\"object\":\"chat.completion.chunk\",\"model\":\"glm-test\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            for body in [dropped, healthy] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = vec![0u8; 8192];
                let _ = socket.read(&mut request).await.unwrap();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });

        let model: pa_types::ai::Model = serde_json::from_value(serde_json::json!({
            "id": "glm-test", "name": "GLM test", "api": "openai-completions",
            "provider": "prime-inference", "baseUrl": format!("http://{addr}"),
            "reasoning": true, "input": ["text"],
            "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
            "contextWindow": 131_072, "maxTokens": 8192,
        }))
        .unwrap();
        let agent_model: pa_agent::types::Model = json_round_trip(&model).unwrap();
        let stream_fn = real_stream_fn(Some("test".to_string()), model);

        let policy = ProviderRetryPolicy {
            enabled: true,
            max_retries: 3,
            base_delay_ms: 5,
            max_retry_delay_ms: 50,
            max_delay_ms: UNBOUNDED_BACKOFF_MS,
        };
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let attempts_for_attempt = std::sync::Arc::clone(&attempts);
        let message = complete_with_provider_retry(
            &policy,
            None,
            |_| async { true },
            move || {
                let stream_fn = std::sync::Arc::clone(&stream_fn);
                let agent_model = agent_model.clone();
                let attempts = std::sync::Arc::clone(&attempts_for_attempt);
                async move {
                    attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let mut stream = stream_fn(
                        agent_model,
                        LlmContext::default(),
                        StreamRequestOptions::default(),
                    )
                    .await?;
                    stream.result().await
                }
            },
        )
        .await
        .unwrap();
        // The drop consumed one attempt; the retry completed the turn.
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(message.stop_reason, StopReason::Stop);
        let AssistantContent::Text(text) = &message.content[0] else {
            panic!("text content on the retried turn: {:?}", message.content);
        };
        assert_eq!(text.text, "Recovered on the retry.");
    }

    /// The one-shot completion arms (side questions, compaction,
    /// refinement) take the `stream_drop` class through the same retry
    /// ladder: a dropped stream retries and the completion settles on the
    /// retry.
    #[tokio::test]
    async fn stream_drop_failures_retry_in_the_one_shot_arms() {
        let policy = ProviderRetryPolicy {
            enabled: true,
            max_retries: 3,
            base_delay_ms: 5,
            max_retry_delay_ms: 50,
            max_delay_ms: UNBOUNDED_BACKOFF_MS,
        };
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let attempts_for_attempt = std::sync::Arc::clone(&attempts);
        let message = complete_with_provider_retry(
            &policy,
            None,
            |_| async { true },
            move || {
                let attempts = std::sync::Arc::clone(&attempts_for_attempt);
                async move {
                    let attempt = attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                    if attempt < 2 {
                        Ok(error_message(Some("stream_drop"), None, None))
                    } else {
                        Ok(ok_message())
                    }
                }
            },
        )
        .await
        .unwrap();
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(message.stop_reason, StopReason::Stop);
        let AssistantContent::Text(text) = &message.content[0] else {
            panic!("text content");
        };
        assert_eq!(text.text, "done");
    }

    #[tokio::test]
    async fn transient_failure_is_retried_until_success() {
        let policy = ProviderRetryPolicy {
            enabled: true,
            max_retries: 3,
            base_delay_ms: 5,
            max_retry_delay_ms: 50,
            max_delay_ms: UNBOUNDED_BACKOFF_MS,
        };
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let attempts_for_attempt = std::sync::Arc::clone(&attempts);
        let waited = std::sync::Arc::new(std::sync::Mutex::new(Vec::<u64>::new()));
        let waited_for_wait = std::sync::Arc::clone(&waited);
        let message = complete_with_provider_retry(
            &policy,
            None,
            move |delay| {
                let waited = std::sync::Arc::clone(&waited_for_wait);
                async move {
                    waited.lock().unwrap().push(delay.as_millis() as u64);
                    true
                }
            },
            move || {
                let attempts = std::sync::Arc::clone(&attempts_for_attempt);
                async move {
                    let attempt = attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                    if attempt < 3 {
                        Ok(error_message(Some("server_error"), Some(500), None))
                    } else {
                        Ok(ok_message())
                    }
                }
            },
        )
        .await
        .unwrap();
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 3);
        // The waits sit in the ±20% jitter band around the 5ms/10ms
        // ladder steps (SANCTIONED DIVERGENCE, operator ruling
        // 2026-09-23).
        let waits = waited.lock().unwrap().clone();
        assert_eq!(waits.len(), 2, "two waits: {waits:?}");
        assert!(
            (4..=7).contains(&waits[0]) && (8..=14).contains(&waits[1]),
            "jittered waits {waits:?} outside the [4,7]/[8,14] bands"
        );
        assert_eq!(message.stop_reason, StopReason::Stop);
        let AssistantContent::Text(text) = &message.content[0] else {
            panic!("text content");
        };
        assert_eq!(text.text, "done");
    }

    #[tokio::test]
    async fn retries_exhaust_after_max_retries() {
        let policy = ProviderRetryPolicy {
            enabled: true,
            max_retries: 2,
            base_delay_ms: 5,
            max_retry_delay_ms: 50,
            max_delay_ms: UNBOUNDED_BACKOFF_MS,
        };
        let mut attempts = 0;
        let message = complete_with_provider_retry(
            &policy,
            None,
            |_| async { true },
            || {
                attempts += 1;
                async { Ok(error_message(Some("server_error"), None, None)) }
            },
        )
        .await
        .unwrap();
        assert_eq!(attempts, 3);
        assert_eq!(message.stop_reason, StopReason::Error);
    }

    #[tokio::test]
    async fn disabled_policy_never_retries() {
        let policy = ProviderRetryPolicy {
            enabled: false,
            max_retries: 5,
            base_delay_ms: 5,
            max_retry_delay_ms: 50,
            max_delay_ms: UNBOUNDED_BACKOFF_MS,
        };
        let mut attempts = 0;
        let message = complete_with_provider_retry(
            &policy,
            None,
            |_| async { true },
            || {
                attempts += 1;
                async { Ok(error_message(Some("server_error"), None, None)) }
            },
        )
        .await
        .unwrap();
        assert_eq!(attempts, 1);
        assert_eq!(message.stop_reason, StopReason::Error);
    }

    #[tokio::test]
    async fn permanent_failure_returns_without_waiting() {
        let policy = ProviderRetryPolicy {
            enabled: true,
            max_retries: 3,
            base_delay_ms: 5,
            max_retry_delay_ms: 50,
            max_delay_ms: UNBOUNDED_BACKOFF_MS,
        };
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let attempts_for_attempt = std::sync::Arc::clone(&attempts);
        let waited = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let waited_for_wait = std::sync::Arc::clone(&waited);
        let message = complete_with_provider_retry(
            &policy,
            None,
            move |_| {
                let waited = std::sync::Arc::clone(&waited_for_wait);
                async move {
                    waited.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    true
                }
            },
            move || {
                let attempts = std::sync::Arc::clone(&attempts_for_attempt);
                async move {
                    attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Ok(error_message(Some("invalid_request"), None, Some(400)))
                }
            },
        )
        .await
        .unwrap();
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(waited.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(message.stop_reason, StopReason::Error);
    }

    #[tokio::test]
    async fn aborted_signal_racing_failure_stops_aborted() {
        let policy = ProviderRetryPolicy {
            enabled: true,
            max_retries: 3,
            base_delay_ms: 5,
            max_retry_delay_ms: 50,
            max_delay_ms: UNBOUNDED_BACKOFF_MS,
        };
        let controller = pa_agent::abort::AbortController::new();
        controller.abort();
        let message = complete_with_provider_retry(
            &policy,
            Some(&controller.signal()),
            |_| async { true },
            || async { Ok(error_message(Some("server_error"), None, None)) },
        )
        .await
        .unwrap();
        assert_eq!(message.stop_reason, StopReason::Aborted);
    }

    #[tokio::test]
    async fn aborted_wait_stops_aborted() {
        let policy = ProviderRetryPolicy {
            enabled: true,
            max_retries: 3,
            base_delay_ms: 5,
            max_retry_delay_ms: 50,
            max_delay_ms: UNBOUNDED_BACKOFF_MS,
        };
        let mut attempts = 0;
        let message = complete_with_provider_retry(
            &policy,
            None,
            |_| async { false },
            || {
                attempts += 1;
                async { Ok(error_message(Some("server_error"), None, None)) }
            },
        )
        .await
        .unwrap();
        assert_eq!(attempts, 1);
        assert_eq!(message.stop_reason, StopReason::Aborted);
    }

    #[tokio::test]
    async fn lifecycle_failures_are_never_retried() {
        let policy = ProviderRetryPolicy {
            enabled: true,
            max_retries: 3,
            base_delay_ms: 5,
            max_retry_delay_ms: 50,
            max_delay_ms: UNBOUNDED_BACKOFF_MS,
        };
        let mut lifecycle = error_message(None, None, None);
        lifecycle.diagnostics = Some(vec![AssistantMessageDiagnostic {
            kind: "agent_lifecycle_failure".to_string(),
            timestamp: 0,
            error: None,
            details: None,
        }]);
        let mut attempts = 0;
        let message = complete_with_provider_retry(
            &policy,
            None,
            |_| async { true },
            || {
                attempts += 1;
                async { Ok(lifecycle.clone()) }
            },
        )
        .await
        .unwrap();
        assert_eq!(attempts, 1);
        assert_eq!(message.stop_reason, StopReason::Error);
    }

    #[tokio::test]
    async fn an_exhausted_faux_queue_is_never_retried() {
        use crate::session_engine::provider_adapter::json_round_trip;
        let policy = ProviderRetryPolicy {
            enabled: true,
            max_retries: 3,
            base_delay_ms: 5,
            max_retry_delay_ms: 50,
            max_delay_ms: UNBOUNDED_BACKOFF_MS,
        };
        let registration = pa_ai::faux::register_faux_provider(
            pa_ai::faux::RegisterFauxProviderOptions::default(),
        );
        let model = registration.get_model();
        let context = pa_types::ai::Context {
            system_prompt: None,
            messages: Vec::new(),
            tools: None,
        };
        let mut attempts = 0;
        let message = complete_with_provider_retry(
            &policy,
            None,
            |_| async { true },
            || {
                attempts += 1;
                let exhausted = pa_ai::complete(&model, &context, None);
                async move {
                    let exhausted = exhausted.await?;
                    Ok(json_round_trip(&exhausted).expect("the faux reply crosses the boundary"))
                }
            },
        )
        .await
        .unwrap();
        assert_eq!(attempts, 1);
        assert_eq!(message.stop_reason, StopReason::Error);
        registration.unregister();
    }

    #[tokio::test]
    async fn attempt_errors_propagate() {
        let policy = ProviderRetryPolicy {
            enabled: true,
            max_retries: 3,
            base_delay_ms: 5,
            max_retry_delay_ms: 50,
            max_delay_ms: UNBOUNDED_BACKOFF_MS,
        };
        let error = complete_with_provider_retry(
            &policy,
            None,
            |_| async { true },
            || async { Err(anyhow::anyhow!("attempt failed")) },
        )
        .await
        .unwrap_err();
        assert_eq!(error.to_string(), "attempt failed");
    }

    #[test]
    fn stream_failure_fields_read_from_diagnostics() {
        let message = error_message(Some("server_error"), Some(500), Some(120));
        assert_eq!(
            provider_stream_failure_kind(&message).as_deref(),
            Some("server_error")
        );
        assert_eq!(provider_stream_failure_status(&message), Some(500));
        assert_eq!(provider_stream_failure_retry_after_ms(&message), Some(120));
        let retry_after = provider_retry_delay(1, Some(120), &DEFAULT_PROVIDER_RETRY_POLICY);
        assert_eq!(retry_after, ProviderRetryDelay::Wait { delay_ms: 2000 });
    }

    /// Provider-controllable text alone never steers the retry policy;
    /// the rejection is permanent only together with the 404 status.
    #[test]
    fn unsupported_tool_rejections_are_terminal() {
        let mut unsupported = error_message(Some("invalid_request"), Some(404), None);
        unsupported.error_message = Some(
            "404 No endpoints found that support tool use. Try disabling \"ipython\".".to_string(),
        );
        assert!(is_unsupported_tool_failure(&unsupported));
        let mut upper = unsupported;
        upper.error_message = Some("404 NO ENDPOINTS FOUND THAT SUPPORT TOOL USE".to_string());
        assert!(is_unsupported_tool_failure(&upper));
        let mut blip = error_message(Some("invalid_request"), Some(404), None);
        blip.error_message = Some("404 model route not found".to_string());
        assert!(!is_unsupported_tool_failure(&blip));
        let mut transient = error_message(Some("server_error"), Some(503), None);
        transient.error_message = Some("503 No endpoints found that support tool use".to_string());
        assert!(!is_unsupported_tool_failure(&transient));
        let mut unclassified = error_message(Some("server_error"), None, None);
        unclassified.error_message = Some("No endpoints found that support tool use".to_string());
        assert!(!is_unsupported_tool_failure(&unclassified));
        let empty = error_message(Some("server_error"), Some(500), None);
        assert!(!is_unsupported_tool_failure(&empty));
    }

    #[tokio::test]
    async fn unsupported_tool_failures_never_retry() {
        let policy = ProviderRetryPolicy {
            enabled: true,
            max_retries: 3,
            base_delay_ms: 5,
            max_retry_delay_ms: 50,
            max_delay_ms: UNBOUNDED_BACKOFF_MS,
        };
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let attempts_for_attempt = std::sync::Arc::clone(&attempts);
        let message = complete_with_provider_retry(
            &policy,
            None,
            |_| async { true },
            move || {
                let attempts = std::sync::Arc::clone(&attempts_for_attempt);
                async move {
                    attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let mut unsupported = error_message(Some("invalid_request"), Some(404), None);
                    unsupported.error_message =
                        Some("404 No endpoints found that support tool use.".to_string());
                    Ok(unsupported)
                }
            },
        )
        .await
        .unwrap();
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(message.stop_reason, StopReason::Error);
    }

    fn wire_error_message(
        kind: Option<&str>,
        status: Option<u16>,
        retry_after_ms: Option<u64>,
    ) -> pa_types::ai::AssistantMessage {
        let details = serde_json::json!({
            "kind": kind,
            "status": status,
            "retryAfterMs": retry_after_ms,
        });
        pa_types::ai::AssistantMessage {
            content: vec![pa_types::ai::AssistantContentBlock::Text(
                pa_types::ai::TextContent {
                    text: String::new(),
                    text_signature: None,
                    rest: serde_json::Map::default(),
                },
            )],
            api: "openai-completions".to_string(),
            provider: "test".to_string(),
            model: "m".to_string(),
            response_model: None,
            response_id: None,
            diagnostics: Some(vec![pa_types::ai::AssistantMessageDiagnostic {
                type_: "provider_stream_failure".to_string(),
                timestamp: 0,
                error: None,
                details: serde_json::from_value(details).unwrap(),
            }]),
            usage: pa_types::ai::Usage::default(),
            stop_reason: pa_types::ai::StopReason::Error,
            stop_reason_raw: None,
            error_message: Some("provider failed".to_string()),
            timestamp: 0,
            rest: serde_json::Map::default(),
        }
    }

    fn wire_ok_message() -> pa_types::ai::AssistantMessage {
        pa_types::ai::AssistantMessage {
            content: vec![pa_types::ai::AssistantContentBlock::Text(
                pa_types::ai::TextContent {
                    text: "done".to_string(),
                    text_signature: None,
                    rest: serde_json::Map::default(),
                },
            )],
            api: "openai-completions".to_string(),
            provider: "test".to_string(),
            model: "m".to_string(),
            response_model: None,
            response_id: None,
            diagnostics: None,
            usage: pa_types::ai::Usage::default(),
            stop_reason: pa_types::ai::StopReason::Stop,
            stop_reason_raw: None,
            error_message: None,
            timestamp: 0,
            rest: serde_json::Map::default(),
        }
    }

    fn fast_one_shot_policy() -> ProviderRetryPolicy {
        ProviderRetryPolicy {
            enabled: true,
            max_retries: 3,
            base_delay_ms: 5,
            max_retry_delay_ms: 50,
            max_delay_ms: UNBOUNDED_BACKOFF_MS,
        }
    }

    #[tokio::test]
    async fn wire_rate_limits_retry_until_success() {
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let attempts_for_attempt = std::sync::Arc::clone(&attempts);
        let waited = std::sync::Arc::new(std::sync::Mutex::new(Vec::<u64>::new()));
        let waited_for_wait = std::sync::Arc::clone(&waited);
        let message = complete_with_rate_limit_retry(
            &fast_one_shot_policy(),
            move |delay| {
                let waited = std::sync::Arc::clone(&waited_for_wait);
                async move {
                    waited.lock().unwrap().push(delay.as_millis() as u64);
                    true
                }
            },
            move || {
                let attempts = std::sync::Arc::clone(&attempts_for_attempt);
                async move {
                    let attempt = attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                    if attempt < 3 {
                        // A 429 with a server-requested wait.
                        Ok(wire_error_message(Some("rate_limit"), Some(429), Some(10)))
                    } else {
                        Ok(wire_ok_message())
                    }
                }
            },
        )
        .await
        .unwrap();
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 3);
        // The server wait (10ms) wins over the 5ms/10ms ladder rungs;
        // the jittered waits sit in the [8, 12] band.
        let waits = waited.lock().unwrap().clone();
        assert_eq!(waits.len(), 2, "two waits: {waits:?}");
        assert!(
            waits.iter().all(|wait| (8..=12).contains(wait)),
            "jittered waits {waits:?} outside the [8, 12] band"
        );
        assert_eq!(message.stop_reason, pa_types::ai::StopReason::Stop);
    }

    #[tokio::test]
    async fn other_wire_failures_return_immediately() {
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let attempts_for_attempt = std::sync::Arc::clone(&attempts);
        let message = complete_with_rate_limit_retry(
            &fast_one_shot_policy(),
            |_| async { true },
            move || {
                let attempts = std::sync::Arc::clone(&attempts_for_attempt);
                async move {
                    attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Ok(wire_error_message(
                        Some("server_error"),
                        Some(500),
                        Some(10),
                    ))
                }
            },
        )
        .await
        .unwrap();
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(message.stop_reason, pa_types::ai::StopReason::Error);
    }

    #[tokio::test]
    async fn wire_rate_limits_exhaust_the_ladder_and_fail_upward() {
        let policy = ProviderRetryPolicy {
            max_retries: 2,
            ..fast_one_shot_policy()
        };
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let attempts_for_attempt = std::sync::Arc::clone(&attempts);
        let message = complete_with_rate_limit_retry(
            &policy,
            |_| async { true },
            move || {
                let attempts = std::sync::Arc::clone(&attempts_for_attempt);
                async move {
                    attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Ok(wire_error_message(Some("rate_limit"), Some(429), None))
                }
            },
        )
        .await
        .unwrap();
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 3);
        assert_eq!(message.stop_reason, pa_types::ai::StopReason::Error);
    }

    #[tokio::test]
    async fn a_distant_wire_retry_after_fails_upward() {
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let attempts_for_attempt = std::sync::Arc::clone(&attempts);
        let message = complete_with_rate_limit_retry(
            &fast_one_shot_policy(),
            |_| async { true },
            move || {
                let attempts = std::sync::Arc::clone(&attempts_for_attempt);
                async move {
                    attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Ok(wire_error_message(Some("rate_limit"), Some(429), Some(51)))
                }
            },
        )
        .await
        .unwrap();
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(message.stop_reason, pa_types::ai::StopReason::Error);
    }

    #[tokio::test]
    async fn a_cancelled_wire_retry_wait_aborts() {
        let error = complete_with_rate_limit_retry(
            &fast_one_shot_policy(),
            |_| async { false },
            || async { Ok(wire_error_message(Some("rate_limit"), Some(429), None)) },
        )
        .await
        .unwrap_err();
        assert!(pa_agent::abort::is_abort_error(&error));
    }
}
