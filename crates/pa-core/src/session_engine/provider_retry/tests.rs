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
    // An incomplete reply gets MAX_EMPTY_REPLY_RETRIES retries.
    for retries_performed in 0..MAX_EMPTY_REPLY_RETRIES {
        assert!(
            !is_permanent_provider_failure_kind(
                Some(INCOMPLETE_REPLY_KIND),
                retries_performed,
                None
            ),
            "an incomplete reply is retryable at rung {retries_performed}"
        );
    }
    assert!(is_permanent_provider_failure_kind(
        Some(INCOMPLETE_REPLY_KIND),
        MAX_EMPTY_REPLY_RETRIES,
        None
    ));
}

#[test]
fn empty_reply_compaction_fires_on_half_the_window_or_200k_tokens() {
    // Half the window: due.
    assert!(empty_reply_compaction_due(64_000, 128_000));
    assert!(!empty_reply_compaction_due(63_999, 128_000));
    // An unknown window falls back to the absolute bar.
    assert!(empty_reply_compaction_due(200_000, 0));
    assert!(!empty_reply_compaction_due(199_999, 0));
    // The absolute bar also covers a window whose half sits below it.
    assert!(empty_reply_compaction_due(250_000, 1_000_000));
    // A small context never compacts, whatever the window.
    assert!(!empty_reply_compaction_due(1_000, 128_000));
    assert!(!empty_reply_compaction_due(0, 0));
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
fn a_reply_cut_off_at_the_output_limit_settles_with_length_stop_reason() {
    for content in [
        vec![thinking("still thinking")],
        vec![text("Half of the")],
        Vec::new(),
    ] {
        let message = reply(StopReason::Length, content);
        assert_eq!(incomplete_reply_reason(&message, true, WINDOW), None);
        assert_eq!(incomplete_reply_reason(&message, false, WINDOW), None);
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
    let message = reply(StopReason::Stop, vec![thinking("t")]);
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
    let registration =
        pa_ai::faux::register_faux_provider(pa_ai::faux::RegisterFauxProviderOptions::default());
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

#[test]
fn default_provider_retry_policy_spans_one_minute_gateway_blip_window() {
    let policy = crate::settings::SettingsManager::in_memory(&crate::settings::Settings::default())
        .get_provider_retry_policy();
    assert!(policy.enabled);
    assert_eq!(policy.max_retries, 5);
    assert_eq!(policy.base_delay_ms, 2000);
    assert_eq!(policy.max_retry_delay_ms, 60000);
    let total_ms: u64 = (1..=policy.max_retries)
        .map(
            |attempt| match provider_retry_delay(attempt, None, &policy) {
                ProviderRetryDelay::Wait { delay_ms } => delay_ms,
                ProviderRetryDelay::ExceedsCap { .. } => panic!("unexpected cap"),
            },
        )
        .sum();
    assert_eq!(total_ms, 62_000);
}
