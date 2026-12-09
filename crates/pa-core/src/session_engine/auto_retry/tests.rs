use super::super::provider_retry::UNBOUNDED_BACKOFF_MS;
use super::*;
use pa_agent::types::{AssistantContent, AssistantMessageDiagnostic, TextContent, Usage};
use std::sync::Arc;
use std::sync::Mutex;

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
        error_message: Some("provider down".to_string()),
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

fn fast_policy() -> ProviderRetryPolicy {
    ProviderRetryPolicy {
        enabled: true,
        max_retries: 3,
        base_delay_ms: 5,
        max_retry_delay_ms: 50,
        max_delay_ms: UNBOUNDED_BACKOFF_MS,
    }
}

#[tokio::test]
async fn quota_reset_beyond_cap_parks_through_the_seam() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let parked_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let events_for_emit = Arc::clone(&events);
    let parked_calls_for_seam = Arc::clone(&parked_calls);
    let mut seam = move |message: AssistantMessage, abort: &str| {
        let parked_calls = Arc::clone(&parked_calls_for_seam);
        let abort = abort.to_string();
        Box::pin(async move {
            parked_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            assert_eq!(message.stop_reason, StopReason::Error);
            assert!(abort.contains("Provider requested a 4363s wait"));
            Some(
                crate::session_engine::provider_park::ProviderParkOutcome {
                    status_message: format!(
                        "{abort}. Session parked until 2026-09-24T00:00:00.000Z and will resume automatically: {}",
                        message.error_message.as_deref().unwrap_or("unknown error"),
                    ),
                },
            )
        }) as crate::session_engine::provider_park::ParkFuture
    };
    let message = run_turn_with_auto_retry(
        &fast_policy(),
        0,
        None,
        || async { Ok(error_message(Some("rate_limit"), None, Some(4_363_000))) },
        move |event| {
            let events = Arc::clone(&events_for_emit);
            async move {
                events.lock().unwrap().push(event);
                Ok(())
            }
        },
        |_| async { true },
        Some(&mut seam),
        None,
    )
    .await
    .unwrap();
    assert_eq!(message.stop_reason, StopReason::Error);
    assert_eq!(
        parked_calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the park seam runs exactly once at the give-up"
    );
    let events = events.lock().unwrap().clone();
    assert_eq!(events.len(), 1, "one parked end: {events:?}");
    let final_error = match events.as_slice() {
        [AutoRetryEvent::End {
            aborted: false,
            success: false,
            final_error: Some(final_error),
            ..
        }] => final_error.clone(),
        other => panic!("expected one parked end, got {other:?}"),
    };
    assert!(final_error.contains("Session parked until 2026-09-24T00:00:00.000Z"));
}

#[tokio::test]
async fn quota_reset_beyond_cap_keeps_the_give_up_when_the_seam_declines() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let events_for_emit = Arc::clone(&events);
    let mut seam = move |_message: AssistantMessage, _abort: &str| {
        Box::pin(async move { None }) as crate::session_engine::provider_park::ParkFuture
    };
    let message = run_turn_with_auto_retry(
        &fast_policy(),
        0,
        None,
        || async { Ok(error_message(Some("rate_limit"), None, Some(4_363_000))) },
        move |event| {
            let events = Arc::clone(&events_for_emit);
            async move {
                events.lock().unwrap().push(event);
                Ok(())
            }
        },
        |_| async { true },
        Some(&mut seam),
        None,
    )
    .await
    .unwrap();
    assert_eq!(message.stop_reason, StopReason::Error);
    let events = events.lock().unwrap().clone();
    let final_error = match events.as_slice() {
        [AutoRetryEvent::End {
            aborted: false,
            success: false,
            final_error: Some(final_error),
            ..
        }] => final_error.clone(),
        other => panic!("expected one give-up end, got {other:?}"),
    };
    assert!(final_error.contains("Provider requested a 4363s wait before retrying"));
    assert!(!final_error.contains("Session parked"));
}

#[tokio::test]
async fn non_quota_exceeds_cap_never_consults_the_park_seam() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let events_for_emit = Arc::clone(&events);
    let seam_ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let seam_ran_for_seam = Arc::clone(&seam_ran);
    let mut seam = move |_message: AssistantMessage, _abort: &str| {
        let seam_ran = Arc::clone(&seam_ran_for_seam);
        Box::pin(async move {
            seam_ran.store(true, std::sync::atomic::Ordering::SeqCst);
            None
        }) as crate::session_engine::provider_park::ParkFuture
    };
    let _ = run_turn_with_auto_retry(
        &fast_policy(),
        0,
        None,
        || async { Ok(error_message(Some("server_error"), None, Some(4_363_000))) },
        move |event| {
            let events = Arc::clone(&events_for_emit);
            async move {
                events.lock().unwrap().push(event);
                Ok(())
            }
        },
        |_| async { true },
        Some(&mut seam),
        None,
    )
    .await
    .unwrap();
    assert!(
        !seam_ran.load(std::sync::atomic::Ordering::SeqCst),
        "the park seam must not run for a non-quota failure"
    );
}

#[tokio::test]
async fn transient_failure_is_retried_until_success_with_events() {
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let events = Arc::new(Mutex::new(Vec::new()));
    let events_for_emit = Arc::clone(&events);
    let message = run_turn_with_auto_retry(
        &fast_policy(),
        0,
        None,
        || {
            let attempts = Arc::clone(&attempts);
            async move {
                let attempt = attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                if attempt < 3 {
                    Ok(error_message(Some("server_error"), Some(500), None))
                } else {
                    Ok(ok_message())
                }
            }
        },
        move |event| {
            let events = Arc::clone(&events_for_emit);
            async move {
                events.lock().unwrap().push(event);
                Ok(())
            }
        },
        |_| async { true },
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 3);
    assert_eq!(message.stop_reason, StopReason::Stop);
    let events = events.lock().unwrap().clone();
    assert_eq!(events.len(), 3, "two starts + one end: {events:?}");
    let shape_matches = matches!(
        events.as_slice(),
        [
            AutoRetryEvent::Start {
                attempt: 1,
                max_attempts: 3,
                error_message: error_one,
                reason: RetryStartReason::Quick,
                ..
            },
            AutoRetryEvent::Start {
                attempt: 2,
                max_attempts: 3,
                error_message: error_two,
                reason: RetryStartReason::Quick,
                ..
            },
            AutoRetryEvent::End {
                aborted: false,
                success: true,
                attempt: 2,
                final_error: None,
                restored_model: None,
            },
        ] if error_one == "provider down" && error_two == "provider down"
    );
    assert!(shape_matches, "unexpected events: {events:?}");
    let delays: Vec<u64> = events
        .iter()
        .filter_map(|event| match event {
            AutoRetryEvent::Start { delay_ms, .. } => Some(*delay_ms),
            AutoRetryEvent::End { .. } => None,
        })
        .collect();
    assert_eq!(delays.len(), 2, "two retry starts: {events:?}");
    assert!(
        (4..=7).contains(&delays[0]) && (8..=14).contains(&delays[1]),
        "jittered delays {delays:?} outside the [4,7]/[8,14] bands"
    );
}

#[tokio::test]
async fn exhausted_retries_surface_the_final_error() {
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let events = Arc::new(Mutex::new(Vec::new()));
    let events_for_emit = Arc::clone(&events);
    let message = run_turn_with_auto_retry(
        &fast_policy(),
        0,
        None,
        || {
            let attempts = Arc::clone(&attempts);
            async move {
                attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(error_message(Some("server_error"), None, None))
            }
        },
        move |event| {
            let events = Arc::clone(&events_for_emit);
            async move {
                events.lock().unwrap().push(event);
                Ok(())
            }
        },
        |_| async { true },
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 4);
    assert_eq!(message.stop_reason, StopReason::Error);
    let events = events.lock().unwrap().clone();
    assert_eq!(
        events.last(),
        Some(&AutoRetryEvent::End {
            aborted: false,
            success: false,
            attempt: 3,
            final_error: Some("provider down".to_string()),
            restored_model: None,
        })
    );
    assert_eq!(events.len(), 4);
}

fn stream_drop_message() -> AssistantMessage {
    let details = serde_json::json!({
        "kind": "stream_drop",
        "providerErrorType": "stream_drop",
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
        error_message: Some(
            "Provider dropped the response stream (stream_drop): the stream ended inside a thinking block before the stop signal"
                .to_string(),
        ),
        timestamp: 0,
    }
}

#[tokio::test]
async fn stream_drop_retries_until_the_turn_completes() {
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let events = Arc::new(Mutex::new(Vec::new()));
    let events_for_emit = Arc::clone(&events);
    let message = run_turn_with_auto_retry(
        &fast_policy(),
        0,
        None,
        || {
            let attempts = Arc::clone(&attempts);
            async move {
                let attempt = attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                if attempt < 2 {
                    Ok(stream_drop_message())
                } else {
                    Ok(ok_message())
                }
            }
        },
        move |event| {
            let events = Arc::clone(&events_for_emit);
            async move {
                events.lock().unwrap().push(event);
                Ok(())
            }
        },
        |_| async { true },
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert_eq!(message.stop_reason, StopReason::Stop);
    let events = events.lock().unwrap().clone();
    assert!(
        matches!(
            events.as_slice(),
            [
                AutoRetryEvent::Start {
                    attempt: 1,
                    error_message,
                    ..
                },
                AutoRetryEvent::End {
                    aborted: false,
                    success: true,
                    attempt: 1,
                    final_error: None,
                    restored_model: None,
                }
            ] if error_message.contains("stream_drop")
                && error_message.contains("thinking block")
        ),
        "the retry fired for the drop: {events:?}"
    );
}

#[tokio::test]
async fn stream_drop_exhausts_retries_surfacing_the_class() {
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let events = Arc::new(Mutex::new(Vec::new()));
    let events_for_emit = Arc::clone(&events);
    let message = run_turn_with_auto_retry(
        &fast_policy(),
        0,
        None,
        || {
            let attempts = Arc::clone(&attempts);
            async move {
                attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(stream_drop_message())
            }
        },
        move |event| {
            let events = Arc::clone(&events_for_emit);
            async move {
                events.lock().unwrap().push(event);
                Ok(())
            }
        },
        |_| async { true },
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 4);
    assert_eq!(message.stop_reason, StopReason::Error);
    let events = events.lock().unwrap().clone();
    let final_error = match events.last() {
        Some(AutoRetryEvent::End {
            aborted: false,
            success: false,
            attempt: 3,
            final_error: Some(final_error),
            restored_model: None,
        }) => final_error.clone(),
        other => panic!("the exhaustion must disclose the class: {other:?}"),
    };
    assert!(
        final_error.contains("stream_drop") && final_error.contains("thinking block"),
        "the failure row names the stream_drop class: {final_error}"
    );
    assert_eq!(events.len(), 4);
}

#[tokio::test]
async fn permanent_failures_never_retry_but_disclose() {
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let events = Arc::new(Mutex::new(Vec::new()));
    let events_for_emit = Arc::clone(&events);
    let message = run_turn_with_auto_retry(
        &fast_policy(),
        0,
        None,
        || {
            let attempts = Arc::clone(&attempts);
            async move {
                attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(error_message(Some("invalid_request"), Some(400), None))
            }
        },
        move |event| {
            let events = Arc::clone(&events_for_emit);
            async move {
                events.lock().unwrap().push(event);
                Ok(())
            }
        },
        |_| async { true },
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(message.stop_reason, StopReason::Error);
    assert_eq!(
        events.lock().unwrap().as_slice(),
        &[AutoRetryEvent::End {
            aborted: false,
            success: false,
            attempt: 0,
            final_error: Some("provider down".to_string()),
            restored_model: None,
        }]
    );
}

#[tokio::test]
async fn payment_failures_settle_once_with_the_disclosure() {
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let events = Arc::new(Mutex::new(Vec::new()));
    let events_for_emit = Arc::clone(&events);
    let message = run_turn_with_auto_retry(
        &fast_policy(),
        0,
        None,
        || {
            let attempts = Arc::clone(&attempts);
            async move {
                attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(error_message(Some("payment_required"), Some(402), None))
            }
        },
        move |event| {
            let events = Arc::clone(&events_for_emit);
            async move {
                events.lock().unwrap().push(event);
                Ok(())
            }
        },
        |_| async { true },
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(message.stop_reason, StopReason::Error);
    assert_eq!(
        events.lock().unwrap().as_slice(),
        &[AutoRetryEvent::End {
            aborted: false,
            success: false,
            attempt: 0,
            final_error: Some("provider down".to_string()),
            restored_model: None,
        }]
    );
}

#[tokio::test]
async fn safety_failures_are_permanent_never_retry_but_disclose() {
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let events = Arc::new(Mutex::new(Vec::new()));
    let events_for_emit = Arc::clone(&events);
    let message = run_turn_with_auto_retry(
        &fast_policy(),
        0,
        None,
        || {
            let attempts = Arc::clone(&attempts);
            async move {
                attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(error_message(Some("safety"), Some(400), None))
            }
        },
        move |event| {
            let events = Arc::clone(&events_for_emit);
            async move {
                events.lock().unwrap().push(event);
                Ok(())
            }
        },
        |_| async { true },
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        attempts.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "a safety rejection must not retry"
    );
    assert_eq!(message.stop_reason, StopReason::Error);
    assert_eq!(
        events.lock().unwrap().as_slice(),
        &[AutoRetryEvent::End {
            aborted: false,
            success: false,
            attempt: 0,
            final_error: Some("provider down".to_string()),
            restored_model: None,
        }]
    );
}

#[tokio::test]
async fn context_overflow_never_enters_the_retry_loop() {
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let events = Arc::new(Mutex::new(Vec::new()));
    let events_for_emit = Arc::clone(&events);
    let message = run_turn_with_auto_retry(
        &fast_policy(),
        200_000,
        None,
        || {
            let attempts = Arc::clone(&attempts);
            async move {
                attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut overflow = error_message(None, None, None);
                overflow.diagnostics = None;
                overflow.error_message =
                    Some("prompt is too long: 213462 tokens > 200000 maximum".to_string());
                Ok(overflow)
            }
        },
        move |event| {
            let events = Arc::clone(&events_for_emit);
            async move {
                events.lock().unwrap().push(event);
                Ok(())
            }
        },
        |_| async { true },
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(message.stop_reason, StopReason::Error);
    assert!(events.lock().unwrap().is_empty());
}

#[tokio::test]
async fn cancelled_wait_aborts_with_retry_cancelled() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let events_for_emit = Arc::clone(&events);
    let mut attempts = 0;
    let message = run_turn_with_auto_retry(
        &fast_policy(),
        0,
        None,
        || {
            attempts += 1;
            async { Ok(error_message(Some("server_error"), None, None)) }
        },
        move |event| {
            let events = Arc::clone(&events_for_emit);
            async move {
                events.lock().unwrap().push(event);
                Ok(())
            }
        },
        |_| async { false },
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(attempts, 1);
    assert_eq!(message.stop_reason, StopReason::Aborted);
    assert_eq!(
        events.lock().unwrap().last(),
        Some(&AutoRetryEvent::End {
            aborted: true,
            success: false,
            attempt: 1,
            final_error: Some("Retry cancelled".to_string()),
            restored_model: None,
        })
    );
}

#[tokio::test]
async fn aborted_signal_racing_failure_stops_aborted() {
    let controller = pa_agent::abort::AbortController::new();
    let events = Arc::new(Mutex::new(Vec::new()));
    let message = run_turn_with_auto_retry(
        &fast_policy(),
        0,
        Some(&controller.signal()),
        || {
            controller.abort();
            async { Ok(error_message(Some("server_error"), None, None)) }
        },
        |event| {
            events.lock().unwrap().push(event);
            async { Ok(()) }
        },
        |_| async { true },
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(message.stop_reason, StopReason::Aborted);
    assert_eq!(
        *events.lock().unwrap(),
        vec![AutoRetryEvent::End {
            aborted: true,
            success: false,
            attempt: 0,
            final_error: Some("Retry cancelled".to_string()),
            restored_model: None,
        }]
    );
}

#[tokio::test]
async fn an_aborted_retry_attempt_carries_cancellation_provenance() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let mut calls = 0;
    let message = run_turn_with_auto_retry(
        &fast_policy(),
        0,
        None,
        || {
            calls += 1;
            let mut message = error_message(Some("server_error"), None, None);
            if calls == 2 {
                message.stop_reason = StopReason::Aborted;
            }
            async move { Ok(message) }
        },
        |event| {
            events.lock().unwrap().push(event);
            async { Ok(()) }
        },
        |_| async { true },
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(message.stop_reason, StopReason::Aborted);
    assert_eq!(
        events.lock().unwrap().last(),
        Some(&AutoRetryEvent::End {
            aborted: true,
            success: true,
            attempt: 1,
            final_error: None,
            restored_model: None,
        })
    );
}

#[tokio::test]
async fn server_retry_after_over_cap_ends_the_loop() {
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let events = Arc::new(Mutex::new(Vec::new()));
    let events_for_emit = Arc::clone(&events);
    let message = run_turn_with_auto_retry(
        &fast_policy(),
        0,
        None,
        || {
            let attempts = Arc::clone(&attempts);
            async move {
                attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(error_message(Some("rate_limit"), Some(429), Some(500)))
            }
        },
        move |event| {
            let events = Arc::clone(&events_for_emit);
            async move {
                events.lock().unwrap().push(event);
                Ok(())
            }
        },
        |_| async { true },
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(message.stop_reason, StopReason::Error);
    assert_eq!(
        events.lock().unwrap().as_slice(),
        &[AutoRetryEvent::End {
            aborted: false,
            success: false,
            attempt: 0,
            final_error: Some(
                "Provider requested a 1s wait before retrying (above retry.provider.maxRetryDelayMs=50ms): provider down"
                    .to_string(),
            ),
            restored_model: None,
        }]
    );
}

#[tokio::test]
async fn disabled_policy_never_retries_but_discloses() {
    let policy = ProviderRetryPolicy {
        enabled: false,
        ..fast_policy()
    };
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let events = Arc::new(Mutex::new(Vec::new()));
    let events_for_emit = Arc::clone(&events);
    let message = run_turn_with_auto_retry(
        &policy,
        0,
        None,
        || {
            let attempts = Arc::clone(&attempts);
            async move {
                attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(error_message(Some("server_error"), None, None))
            }
        },
        move |event| {
            let events = Arc::clone(&events_for_emit);
            async move {
                events.lock().unwrap().push(event);
                Ok(())
            }
        },
        |_| async { true },
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(message.stop_reason, StopReason::Error);
    assert_eq!(
        events.lock().unwrap().as_slice(),
        &[AutoRetryEvent::End {
            aborted: false,
            success: false,
            attempt: 0,
            final_error: Some("provider down".to_string()),
            restored_model: None,
        }]
    );
}

#[tokio::test]
async fn attempt_errors_propagate() {
    let error = run_turn_with_auto_retry(
        &fast_policy(),
        0,
        None,
        || async { Err(anyhow::anyhow!("turn crashed")) },
        |_| async { Ok(()) },
        |_| async { true },
        None,
        None,
    )
    .await
    .unwrap_err();
    assert_eq!(error.to_string(), "turn crashed");
}

#[tokio::test]
async fn unsupported_tool_failures_surface_with_the_disclosure() {
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let events = Arc::new(Mutex::new(Vec::new()));
    let events_for_emit = Arc::clone(&events);
    let message = run_turn_with_auto_retry(
        &fast_policy(),
        0,
        None,
        || {
            let attempts = Arc::clone(&attempts);
            async move {
                attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut unsupported = error_message(Some("invalid_request"), Some(404), None);
                unsupported.error_message =
                    Some("404 No endpoints found that support tool use.".to_string());
                Ok(unsupported)
            }
        },
        move |event| {
            let events = Arc::clone(&events_for_emit);
            async move {
                events.lock().unwrap().push(event);
                Ok(())
            }
        },
        |_| async { true },
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(message.stop_reason, StopReason::Error);
    assert_eq!(
        events.lock().unwrap().as_slice(),
        &[AutoRetryEvent::End {
            aborted: false,
            success: false,
            attempt: 0,
            final_error: Some("404 No endpoints found that support tool use.".to_string()),
            restored_model: None,
        }]
    );
}

/// A credential rejection whose recovery cannot refresh the credential ends
/// the turn with the recovery's error instead of retrying the rejected key.
#[tokio::test]
async fn an_auth_rejection_whose_recovery_ends_the_turn_never_retries() {
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let recoveries = Arc::new(Mutex::new(Vec::new()));
    let events = Arc::new(Mutex::new(Vec::new()));
    let events_for_emit = Arc::clone(&events);
    let recoveries_for_seam = Arc::clone(&recoveries);
    let mut recovery = move |message: &AssistantMessage| {
        recoveries_for_seam
            .lock()
            .unwrap()
            .push(message.provider.clone());
        Box::pin(async { AuthRecovery::EndTurn("sign in again".to_string()) }) as AuthRecoveryFuture
    };
    let message = run_turn_with_auto_retry(
        &fast_policy(),
        0,
        None,
        || {
            let attempts = Arc::clone(&attempts);
            async move {
                attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(error_message(Some("auth"), Some(401), None))
            }
        },
        move |event| {
            let events = Arc::clone(&events_for_emit);
            async move {
                events.lock().unwrap().push(event);
                Ok(())
            }
        },
        |_| async { true },
        None,
        Some(&mut recovery),
    )
    .await
    .unwrap();
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(*recoveries.lock().unwrap(), vec!["test".to_string()]);
    assert_eq!(message.error_message.as_deref(), Some("sign in again"));
    assert_eq!(
        *events.lock().unwrap(),
        vec![AutoRetryEvent::End {
            aborted: false,
            success: false,
            attempt: 0,
            final_error: Some("sign in again".to_string()),
            restored_model: None,
        }]
    );
}

/// A 401 on a subscription token re-reads the shared store the daemon
/// reads per call: the one retry serves the token a peer rotated in, and its
/// 401 surfaces without another recovery.
#[tokio::test]
async fn a_401_on_a_subscription_retries_once_with_the_rotated_stored_token() {
    use crate::auth::{AuthStorage, AuthStorageBackend, InMemoryAuthStorageBackend, NoOAuth};
    let backend = Arc::new(InMemoryAuthStorageBackend::default());
    let write = move |backend: &InMemoryAuthStorageBackend, access: &str| {
        let content = serde_json::json!({
            "test": { "type": "oauth", "access": access, "refresh": "refresh", "expires": 4_102_444_800_000_i64 }
        })
        .to_string();
        backend
            .with_lock(&mut |_| Ok(((), Some(content.clone()))))
            .unwrap();
    };
    write(&backend, "old-access");
    let auth = Arc::new(Mutex::new(AuthStorage::from_storage(
        Arc::clone(&backend) as Arc<dyn AuthStorageBackend>,
        Arc::new(NoOAuth),
    )));
    let served = Arc::new(Mutex::new(Vec::<String>::new()));
    let recoveries = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let recovery_auth = Arc::clone(&auth);
    let recovery_count = Arc::clone(&recoveries);
    let mut recovery = move |message: &AssistantMessage| {
        recovery_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let verdict = match recovery_auth
            .lock()
            .unwrap()
            .refresh_rejected_oauth(&message.provider)
        {
            Ok(_) => AuthRecovery::Retry,
            Err(failure) => AuthRecovery::EndTurn(failure.to_string()),
        };
        Box::pin(async move { verdict }) as AuthRecoveryFuture
    };
    let message = run_turn_with_auto_retry(
        &fast_policy(),
        0,
        None,
        || {
            let key = {
                let mut auth = auth.lock().unwrap();
                auth.reload();
                auth.get_api_key("test").unwrap_or_default()
            };
            let mut served = served.lock().unwrap();
            if served.is_empty() {
                write(&backend, "rotated-access");
            }
            served.push(key);
            async { Ok(error_message(Some("auth"), Some(401), None)) }
        },
        |_| async { Ok(()) },
        |_| async { true },
        None,
        Some(&mut recovery),
    )
    .await
    .unwrap();
    assert_eq!(message, error_message(Some("auth"), Some(401), None));
    assert_eq!(
        *served.lock().unwrap(),
        vec!["old-access".to_string(), "rotated-access".to_string()]
    );
    assert_eq!(recoveries.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[tokio::test]
async fn auth_401_after_transient_retry_still_refreshes_once_and_recovers() {
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let recoveries = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let events = Arc::new(Mutex::new(Vec::new()));
    let events_for_emit = Arc::clone(&events);
    let recoveries_for_seam = Arc::clone(&recoveries);
    let mut recovery = move |_: &AssistantMessage| {
        recoveries_for_seam.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Box::pin(async { AuthRecovery::Retry }) as AuthRecoveryFuture
    };
    let message = run_turn_with_auto_retry(
        &fast_policy(),
        0,
        None,
        || {
            let attempt = attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async move {
                match attempt {
                    0 => Ok(error_message(Some("server_error"), Some(503), None)),
                    1 => Ok(error_message(Some("auth"), Some(401), None)),
                    _ => Ok(ok_message()),
                }
            }
        },
        move |event| {
            let events = Arc::clone(&events_for_emit);
            async move {
                events.lock().unwrap().push(event);
                Ok(())
            }
        },
        |_| async { true },
        None,
        Some(&mut recovery),
    )
    .await
    .unwrap();
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 3);
    assert_eq!(recoveries.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(message.stop_reason, StopReason::Stop);
    let events = events.lock().unwrap();
    assert_eq!(events.len(), 3, "expected 2 starts + 1 end: {events:?}");
    assert!(matches!(
        &events[0],
        AutoRetryEvent::Start {
            attempt: 1,
            max_attempts: 3,
            reason: RetryStartReason::Quick,
            ..
        }
    ));
    assert!(matches!(
        &events[1],
        AutoRetryEvent::Start {
            attempt: 2,
            max_attempts: 3,
            reason: RetryStartReason::Quick,
            ..
        }
    ));
    assert_eq!(
        events[2],
        AutoRetryEvent::End {
            aborted: false,
            success: true,
            attempt: 2,
            final_error: None,
            restored_model: None,
        }
    );
}

#[tokio::test]
async fn auth_401_refreshes_and_retries_when_max_retries_is_zero() {
    let policy = ProviderRetryPolicy {
        max_retries: 0,
        ..fast_policy()
    };

    // First 401 refreshes and succeeds on the retried request.
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let recoveries = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let events = Arc::new(Mutex::new(Vec::new()));
    let events_for_emit = Arc::clone(&events);
    let recoveries_for_seam = Arc::clone(&recoveries);
    let mut recovery = move |_: &AssistantMessage| {
        recoveries_for_seam.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Box::pin(async { AuthRecovery::Retry }) as AuthRecoveryFuture
    };
    let message = run_turn_with_auto_retry(
        &policy,
        0,
        None,
        || {
            let attempt = attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async move {
                if attempt == 0 {
                    Ok(error_message(Some("auth"), Some(401), None))
                } else {
                    Ok(ok_message())
                }
            }
        },
        move |event| {
            let events = Arc::clone(&events_for_emit);
            async move {
                events.lock().unwrap().push(event);
                Ok(())
            }
        },
        |_| async { true },
        None,
        Some(&mut recovery),
    )
    .await
    .unwrap();
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert_eq!(recoveries.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(message.stop_reason, StopReason::Stop);
    {
        let events = events.lock().unwrap();
        assert_eq!(events.len(), 2, "expected 1 start + 1 end: {events:?}");
        assert!(matches!(
            &events[0],
            AutoRetryEvent::Start {
                attempt: 1,
                max_attempts: 1,
                reason: RetryStartReason::Quick,
                ..
            }
        ));
        assert_eq!(
            events[1],
            AutoRetryEvent::End {
                aborted: false,
                success: true,
                attempt: 1,
                final_error: None,
                restored_model: None,
            }
        );
    }

    // Second consecutive 401 fails permanently without looping and keeps End(1) aligned with Start(1).
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let recoveries = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let events = Arc::new(Mutex::new(Vec::new()));
    let events_for_emit = Arc::clone(&events);
    let recoveries_for_seam = Arc::clone(&recoveries);
    let mut recovery = move |_: &AssistantMessage| {
        recoveries_for_seam.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Box::pin(async { AuthRecovery::Retry }) as AuthRecoveryFuture
    };
    let message = run_turn_with_auto_retry(
        &policy,
        0,
        None,
        || {
            attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async { Ok(error_message(Some("auth"), Some(401), None)) }
        },
        move |event| {
            let events = Arc::clone(&events_for_emit);
            async move {
                events.lock().unwrap().push(event);
                Ok(())
            }
        },
        |_| async { true },
        None,
        Some(&mut recovery),
    )
    .await
    .unwrap();
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert_eq!(recoveries.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(message.stop_reason, StopReason::Error);
    let events = events.lock().unwrap();
    assert_eq!(events.len(), 2, "expected 1 start + 1 end: {events:?}");
    assert!(matches!(
        &events[0],
        AutoRetryEvent::Start {
            attempt: 1,
            max_attempts: 1,
            reason: RetryStartReason::Quick,
            ..
        }
    ));
    assert_eq!(
        events[1],
        AutoRetryEvent::End {
            aborted: false,
            success: false,
            attempt: 1,
            final_error: Some("provider down".to_string()),
            restored_model: None,
        }
    );
}

/// An empty-reply failure (`incomplete_reply` kind) keeps its retry
/// budget through [`MAX_EMPTY_REPLY_RETRIES`]: a reply that lands on the
/// second or third retry settles the turn instead of failing it (the
/// 01a20f87 incident: one retry gave up too early).
#[tokio::test]
async fn an_empty_reply_recovers_on_a_later_retry() {
    use crate::session_engine::provider_retry::{
        incomplete_reply_failure, MAX_EMPTY_REPLY_RETRIES,
    };
    let empty = || {
        incomplete_reply_failure(
            ok_message(),
            "The model ended its reply with no visible answer",
        )
    };
    for empties_before_success in 1..=MAX_EMPTY_REPLY_RETRIES {
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let events = Arc::new(Mutex::new(Vec::new()));
        let events_for_emit = Arc::clone(&events);
        let attempts_for_attempt = Arc::clone(&attempts);
        let message = run_turn_with_auto_retry(
            &fast_policy(),
            0,
            None,
            move || {
                let attempts = Arc::clone(&attempts_for_attempt);
                async move {
                    let at = attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Ok(if (at as u32) < empties_before_success {
                        empty()
                    } else {
                        ok_message()
                    })
                }
            },
            move |event| {
                let events = Arc::clone(&events_for_emit);
                async move {
                    events.lock().unwrap().push(event);
                    Ok(())
                }
            },
            |_| async { true },
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            attempts.load(std::sync::atomic::Ordering::SeqCst),
            empties_before_success as usize + 1
        );
        assert_eq!(message.stop_reason, StopReason::Stop);
        let events = events.lock().unwrap().clone();
        let starts = events
            .iter()
            .filter(|event| matches!(event, AutoRetryEvent::Start { .. }))
            .count();
        assert_eq!(starts, empties_before_success as usize);
        assert!(matches!(
            events.last(),
            Some(AutoRetryEvent::End { success: true, .. })
        ));
    }
}

#[tokio::test]
async fn persistent_empty_replies_fail_after_the_full_budget() {
    use crate::session_engine::provider_retry::{
        incomplete_reply_failure, INCOMPLETE_REPLY_KIND, MAX_EMPTY_REPLY_RETRIES,
    };
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let events = Arc::new(Mutex::new(Vec::new()));
    let events_for_emit = Arc::clone(&events);
    let attempts_for_attempt = Arc::clone(&attempts);
    let message = run_turn_with_auto_retry(
        &fast_policy(),
        0,
        None,
        move || {
            let attempts = Arc::clone(&attempts_for_attempt);
            async move {
                attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(incomplete_reply_failure(
                    ok_message(),
                    "The model ended its reply with no visible answer",
                ))
            }
        },
        move |event| {
            let events = Arc::clone(&events_for_emit);
            async move {
                events.lock().unwrap().push(event);
                Ok(())
            }
        },
        |_| async { true },
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        attempts.load(std::sync::atomic::Ordering::SeqCst),
        MAX_EMPTY_REPLY_RETRIES as usize + 1
    );
    assert_eq!(message.stop_reason, StopReason::Error);
    assert_eq!(
        crate::session_engine::provider_retry::provider_stream_failure_kind(&message).as_deref(),
        Some(INCOMPLETE_REPLY_KIND)
    );
    assert!(matches!(
        events.lock().unwrap().last(),
        Some(AutoRetryEvent::End { success: false, .. })
    ));
}
