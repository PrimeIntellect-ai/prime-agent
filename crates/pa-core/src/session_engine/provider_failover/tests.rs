use super::*;
use pa_agent::types::{AssistantContent, AssistantMessageDiagnostic, TextContent, Usage};
use std::sync::Arc;
use std::sync::Mutex;

fn model(provider: &str) -> Model {
    serde_json::from_value(serde_json::json!({
        "id": "glm-5.3", "name": "GLM", "api": "openai-completions",
        "provider": provider, "baseUrl": "", "reasoning": false, "input": [],
        "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0 },
        "contextWindow": 128_000, "maxTokens": 8192
    }))
    .unwrap()
}

fn error_message(kind: Option<&str>, status: Option<u16>, error: &str) -> AssistantMessage {
    let details = serde_json::json!({ "kind": kind, "status": status });
    AssistantMessage {
        content: vec![AssistantContent::Text(TextContent {
            text: String::new(),
            text_signature: None,
        })],
        api: String::new(),
        provider: "primary".to_string(),
        model: "glm-5.3".to_string(),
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
        error_message: Some(error.to_string()),
        timestamp: 0,
    }
}

fn ok_message(text: &str) -> AssistantMessage {
    AssistantMessage {
        content: vec![AssistantContent::Text(TextContent {
            text: text.to_string(),
            text_signature: None,
        })],
        api: String::new(),
        provider: "primary".to_string(),
        model: "glm-5.3".to_string(),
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

fn quick_policy() -> ProviderRetryPolicy {
    ProviderRetryPolicy {
        enabled: true,
        max_retries: 3,
        base_delay_ms: 2000,
        max_retry_delay_ms: 60000,
        max_delay_ms: super::super::provider_retry::UNBOUNDED_BACKOFF_MS,
    }
}

fn fast_failover() -> ProviderFailoverPolicy {
    ProviderFailoverPolicy {
        enabled: true,
        max_retries: 2,
        base_delay_ms: 5,
        max_delay_ms: 50,
    }
}

/// One scripted turn sequence and the observed switches/restores.
#[derive(Default)]
struct Harness {
    attempts: usize,
    switches: Vec<String>,
    restores: Vec<Option<String>>,
    waits: Vec<u64>,
    events: Vec<AutoRetryEvent>,
}

/// Run the driver over a scripted attempt sequence (one assistant
/// message per attempt).
async fn drive(
    failover: &ProviderFailoverPolicy,
    candidates: &[Model],
    script: Vec<AssistantMessage>,
) -> Harness {
    let script = Arc::new(Mutex::new(script));
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let switches: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let restores: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let waits: Arc<Mutex<Vec<u64>>> = Arc::new(Mutex::new(Vec::new()));
    let events: Arc<Mutex<Vec<AutoRetryEvent>>> = Arc::new(Mutex::new(Vec::new()));
    run_turn_with_provider_failover(
        &quick_policy(),
        failover,
        candidates,
        0,
        None,
        {
            let script = Arc::clone(&script);
            let attempts = Arc::clone(&attempts);
            move || {
                let script = Arc::clone(&script);
                let attempts = Arc::clone(&attempts);
                async move {
                    attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let mut script = script.lock().unwrap();
                    Ok(script.remove(0))
                }
            }
        },
        {
            let events = Arc::clone(&events);
            move |event| {
                let events = Arc::clone(&events);
                async move {
                    events.lock().unwrap().push(event);
                    Ok(())
                }
            }
        },
        {
            let waits = Arc::clone(&waits);
            move |delay| {
                let waits = Arc::clone(&waits);
                async move {
                    waits.lock().unwrap().push(delay.as_millis() as u64);
                    true
                }
            }
        },
        {
            let switches = Arc::clone(&switches);
            move |next: &Model| {
                let switches = Arc::clone(&switches);
                let next = next.clone();
                async move {
                    switches
                        .lock()
                        .unwrap()
                        .push(format!("{}/{}", next.provider, next.id));
                    Ok(())
                }
            }
        },
        {
            let restores = Arc::clone(&restores);
            move || {
                let restores = Arc::clone(&restores);
                async move {
                    restores
                        .lock()
                        .unwrap()
                        .push(Some("primary/glm-5.3".to_string()));
                    Ok(Some("primary/glm-5.3".to_string()))
                }
            }
        },
        None,
        None,
    )
    .await
    .unwrap();
    // Bind first: the MutexGuard temporaries must drop before the
    // block's locals (a trailing struct literal keeps them alive to
    // the end of the block).
    let harness = Harness {
        attempts: attempts.load(std::sync::atomic::Ordering::SeqCst),
        switches: switches.lock().unwrap().clone(),
        restores: restores.lock().unwrap().clone(),
        waits: waits.lock().unwrap().clone(),
        events: events.lock().unwrap().clone(),
    };
    harness
}

#[test]
fn backoff_schedule_starts_at_base_doubles_and_caps() {
    let failover = ProviderFailoverPolicy {
        enabled: true,
        max_retries: 5,
        base_delay_ms: 1000,
        max_delay_ms: 30000,
    };
    let schedule: Vec<u64> = (1..=7)
        .map(
            |attempt| match failover_retry_delay(attempt, None, &failover, 60000) {
                ProviderRetryDelay::Wait { delay_ms } => delay_ms,
                ProviderRetryDelay::ExceedsCap { .. } => panic!("no cap rejection"),
            },
        )
        .collect();
    assert_eq!(schedule, vec![1000, 2000, 4000, 8000, 16000, 30000, 30000]);
    assert_eq!(
        failover_retry_delay(1, Some(5000), &failover, 60000),
        ProviderRetryDelay::Wait { delay_ms: 5000 }
    );
    assert_eq!(
        failover_retry_delay(1, Some(60001), &failover, 60000),
        ProviderRetryDelay::ExceedsCap {
            retry_after_ms: 60001
        }
    );
}

#[tokio::test]
async fn cancellation_after_a_failed_attempt_is_reported_without_reading_error_text() {
    for switched in [false, true] {
        let controller = pa_agent::abort::AbortController::new();
        let events = Arc::new(Mutex::new(Vec::new()));
        let mut calls = 0;
        let cancel_call = if switched { 4 } else { 1 };
        let message = run_turn_with_provider_failover(
            &quick_policy(),
            &fast_failover(),
            &[model("backup")],
            0,
            Some(&controller.signal()),
            || {
                calls += 1;
                if calls == cancel_call {
                    controller.abort();
                }
                async {
                    Ok(error_message(
                        Some("server_error"),
                        Some(500),
                        "ordinary failure",
                    ))
                }
            },
            |event| {
                events.lock().unwrap().push(event);
                async { Ok(()) }
            },
            |_| async { true },
            |_| async { Ok(()) },
            || async { Ok(None) },
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(calls, cancel_call);
        assert_eq!(message.stop_reason, StopReason::Aborted);
        assert_eq!(
            events.lock().unwrap().last(),
            Some(&AutoRetryEvent::End {
                aborted: true,
                success: false,
                attempt: if switched { 3 } else { 0 },
                final_error: Some("Retry cancelled".to_string()),
                restored_model: None,
            })
        );
    }
}

#[tokio::test]
async fn an_aborted_retry_keeps_its_cancellation_outcome_after_provider_failover() {
    for switched in [false, true] {
        let attempts = if switched { 3 } else { 1 };
        let candidates = vec![model("backup")];
        let mut script = vec![error_message(Some("server_error"), Some(500), "retry"); attempts];
        let mut aborted = ok_message("cancelled");
        aborted.stop_reason = StopReason::Aborted;
        script.push(aborted);
        let harness = drive(&fast_failover(), &candidates, script).await;
        assert_eq!(
            harness.events.last(),
            Some(&AutoRetryEvent::End {
                aborted: true,
                success: true,
                attempt: if switched { 3 } else { 1 },
                final_error: None,
                restored_model: switched.then(|| "primary/glm-5.3".to_string()),
            })
        );
    }
}

#[tokio::test]
async fn provider_failure_switches_to_the_next_provider_then_succeeds() {
    let candidates = vec![model("backup-a"), model("backup-b")];
    // Two failures exhaust the primary's budget (max_retries 2).
    let script = vec![
        error_message(Some("server_error"), Some(500), "primary down 1"),
        error_message(Some("server_error"), Some(500), "primary down 2"),
        error_message(Some("server_error"), Some(500), "primary down 3"),
        ok_message("recovered on backup"),
    ];
    let harness = drive(&fast_failover(), &candidates, script).await;
    assert_eq!(harness.attempts, 4);
    assert_eq!(harness.switches, vec!["backup-a/glm-5.3"]);
    assert_eq!(harness.restores, vec![Some("primary/glm-5.3".to_string())]);
    // Two jittered quick waits on the primary, then the immediate backup re-issue.
    assert_eq!(harness.waits.len(), 2, "waits: {:?}", harness.waits);
    assert!(
        (4..=7).contains(&harness.waits[0]) && (8..=14).contains(&harness.waits[1]),
        "jittered waits {:?} outside the [4,7]/[8,14] bands",
        harness.waits
    );
    let delays: Vec<u64> = harness
        .events
        .iter()
        .filter_map(|event| match event {
            AutoRetryEvent::Start {
                delay_ms,
                reason: RetryStartReason::Quick,
                ..
            } => Some(*delay_ms),
            _ => None,
        })
        .collect();
    assert_eq!(
        delays, harness.waits,
        "reported == waited: {:?}",
        harness.events
    );
    let shape_matches = matches!(
        harness.events.as_slice(),
        [
            AutoRetryEvent::Start {
                attempt: 1,
                max_attempts: 2,
                error_message: error_one,
                reason: RetryStartReason::Quick,
                ..
            },
            AutoRetryEvent::Start {
                attempt: 2,
                max_attempts: 2,
                error_message: error_two,
                reason: RetryStartReason::Quick,
                ..
            },
            AutoRetryEvent::Start {
                attempt: 3,
                max_attempts: 2,
                delay_ms: 0,
                error_message: error_three,
                reason: RetryStartReason::Backup {
                    backup_model: switched_model,
                },
            },
            AutoRetryEvent::End {
                aborted: false,
                success: true,
                attempt: 3,
                final_error: None,
                restored_model,
            },
        ] if error_one == "primary down 1"
            && error_two == "primary down 2"
            && error_three == "primary down 3"
            && switched_model == "backup-a/glm-5.3"
            && restored_model.as_deref() == Some("primary/glm-5.3")
    );
    assert!(shape_matches, "events: {:?}", harness.events);
}

/// Operator ruling 2026-09-23: the chain gives up at
/// [`MAX_TOTAL_PROVIDER_RETRIES`] retries.
#[tokio::test]
async fn a_long_candidate_chain_gives_up_at_the_episode_cap() {
    // Six backup candidates: without the cap the walk would consume
    // (1 + candidates) * (1 + budget) attempts (the ~30 the operator ruled out).
    let candidates: Vec<Model> = (1..=6)
        .map(|index| model(&format!("backup-{index}")))
        .collect();
    let script: Vec<AssistantMessage> = (0..32)
        .map(|index| error_message(Some("server_error"), Some(500), &format!("down {index}")))
        .collect();
    let harness = drive(&fast_failover(), &candidates, script).await;
    assert_eq!(harness.attempts, 1 + MAX_TOTAL_PROVIDER_RETRIES as usize);
    // With the 2-retry budget, providers spend at retries 3 and 6.
    assert_eq!(
        harness.switches.len(),
        2,
        "switches inside the cap: {:?}",
        harness.switches
    );
    let end = harness.events.last().expect("end event");
    assert_eq!(
        end,
        &AutoRetryEvent::End {
            aborted: false,
            success: false,
            attempt: MAX_TOTAL_PROVIDER_RETRIES,
            final_error: Some("down 8".to_string()),
            restored_model: None,
        }
    );
    assert!(
        harness.events.iter().all(|event| !matches!(
            event,
            AutoRetryEvent::Start { attempt, .. } if *attempt > MAX_TOTAL_PROVIDER_RETRIES
        )),
        "no attempt exceeds the episode cap: {:?}",
        harness.events
    );
}

#[tokio::test]
async fn all_providers_failing_surfaces_the_final_error() {
    let candidates = vec![model("backup-a"), model("backup-b")];
    let script: Vec<AssistantMessage> = (0..9)
        .map(|index| error_message(Some("server_error"), Some(500), &format!("down {index}")))
        .collect();
    let harness = drive(&fast_failover(), &candidates, script).await;
    assert_eq!(harness.attempts, 9);
    assert_eq!(
        harness.switches,
        vec!["backup-a/glm-5.3", "backup-b/glm-5.3"]
    );
    assert_eq!(
        harness.restores,
        vec![Some("primary/glm-5.3".to_string()); 1]
    );
    let end = harness.events.last().expect("end event");
    // The episode cap ends the chain after the 9th attempt.
    assert_eq!(
        end,
        &AutoRetryEvent::End {
            aborted: false,
            success: false,
            attempt: MAX_TOTAL_PROVIDER_RETRIES,
            final_error: Some("down 8".to_string()),
            restored_model: None,
        }
    );
    let quick_starts = harness
        .events
        .iter()
        .filter(|event| {
            matches!(
                event,
                AutoRetryEvent::Start {
                    reason: RetryStartReason::Quick,
                    ..
                }
            )
        })
        .count();
    assert_eq!(quick_starts, 6);
}

/// The 402 diagnosis: no provider failure settles silently.
#[tokio::test]
async fn permanent_failures_never_walk_the_chain_but_disclose() {
    let candidates = vec![model("backup-a")];
    let script = vec![error_message(
        Some("invalid_request"),
        Some(400),
        "bad request",
    )];
    let harness = drive(&fast_failover(), &candidates, script).await;
    assert_eq!(harness.attempts, 1);
    assert!(harness.switches.is_empty());
    assert_eq!(
        harness.events.as_slice(),
        &[AutoRetryEvent::End {
            aborted: false,
            success: false,
            attempt: 0,
            final_error: Some("bad request".to_string()),
            restored_model: None,
        }]
    );
}

/// The router's tool-use 404 is permanent even though a plain 404 is
/// transient (the dogfood incident): every provider rejects tools identically.
#[tokio::test]
async fn unsupported_tool_failures_never_walk_the_chain_but_disclose() {
    let candidates = vec![model("backup-a")];
    let script = vec![error_message(
        Some("invalid_request"),
        Some(404),
        "404 No endpoints found that support tool use. Try disabling \"ipython\".",
    )];
    let harness = drive(&fast_failover(), &candidates, script).await;
    assert_eq!(harness.attempts, 1);
    assert!(harness.switches.is_empty());
    assert_eq!(
        harness.events.as_slice(),
        &[AutoRetryEvent::End {
            aborted: false,
            success: false,
            attempt: 0,
            final_error: Some(
                "404 No endpoints found that support tool use. Try disabling \"ipython\"."
                    .to_string(),
            ),
            restored_model: None,
        }]
    );
}

/// A credential rejection whose recovery ends the turn never retries
/// and never walks the candidate chain.
#[tokio::test]
async fn an_auth_rejection_whose_recovery_ends_the_turn_never_walks_the_chain() {
    let attempts = std::sync::atomic::AtomicUsize::new(0);
    let switches = std::sync::atomic::AtomicUsize::new(0);
    let events: Mutex<Vec<AutoRetryEvent>> = Mutex::new(Vec::new());
    let mut recovery = |_: &AssistantMessage| {
        Box::pin(async {
            super::super::auto_retry::AuthRecovery::EndTurn("sign in again".to_string())
        }) as super::super::auto_retry::AuthRecoveryFuture
    };
    let message = run_turn_with_provider_failover(
        &quick_policy(),
        &fast_failover(),
        &[model("backup-a")],
        0,
        None,
        || {
            attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async { Ok(error_message(Some("auth"), Some(401), "invalid token")) }
        },
        |event| {
            events.lock().unwrap().push(event);
            async { Ok(()) }
        },
        |_| async { true },
        |_: &Model| {
            switches.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async { Ok(()) }
        },
        || async { Ok(None) },
        None,
        Some(&mut recovery),
    )
    .await
    .unwrap();
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(switches.load(std::sync::atomic::Ordering::SeqCst), 0);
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

#[tokio::test]
async fn disabled_failover_or_no_candidates_is_the_plain_quick_loop() {
    let candidates = vec![model("backup-a")];
    // Disabled: the quick policy drives (3 retries at 2000ms base).
    let mut disabled = fast_failover();
    disabled.enabled = false;
    let script: Vec<AssistantMessage> = (0..4)
        .map(|index| error_message(Some("server_error"), None, &format!("down {index}")))
        .collect();
    let harness = drive(&disabled, &candidates, script).await;
    assert_eq!(harness.attempts, 4);
    assert!(harness.switches.is_empty());
    // Jittered around the 2s/4s/8s ladder (±20% with rounding
    // headroom: [1600, 2800], [3200, 5600], [6400, 11200]).
    let band = |base: u64| (base * 4 / 5, base * 7 / 5);
    for (wait, base) in harness.waits.iter().zip([2000u64, 4000, 8000]) {
        let (low, high) = band(base);
        assert!(
            (low..=high).contains(wait),
            "jittered wait {wait} outside [{low}, {high}]: {:?}",
            harness.waits
        );
    }
    let end = harness.events.last().expect("end event");
    assert_eq!(
        end,
        &AutoRetryEvent::End {
            aborted: false,
            success: false,
            attempt: 3,
            final_error: Some("down 3".to_string()),
            restored_model: None,
        }
    );

    // No candidates: identical quick-loop behavior.
    let script: Vec<AssistantMessage> = (0..4)
        .map(|index| error_message(Some("server_error"), None, &format!("down {index}")))
        .collect();
    let harness = drive(&fast_failover(), &[], script).await;
    assert_eq!(harness.attempts, 4);
    assert!(harness.switches.is_empty());
    let band = |base: u64| (base * 4 / 5, base * 7 / 5);
    for (wait, base) in harness.waits.iter().zip([2000u64, 4000, 8000]) {
        let (low, high) = band(base);
        assert!(
            (low..=high).contains(wait),
            "jittered wait {wait} outside [{low}, {high}]: {:?}",
            harness.waits
        );
    }
    assert_eq!(harness.events.len(), 4);
}

#[tokio::test]
async fn success_without_retries_emits_no_events() {
    let candidates = vec![model("backup-a")];
    let harness = drive(&fast_failover(), &candidates, vec![ok_message("done")]).await;
    assert_eq!(harness.attempts, 1);
    assert!(harness.events.is_empty());
    assert!(harness.switches.is_empty());
    assert!(harness.restores.is_empty());
}

/// The compact-and-retry recovery owns it (TS `_isRetryableError`).
#[tokio::test]
async fn context_overflow_never_walks_the_provider_chain() {
    let candidates = vec![model("backup-a"), model("backup-b")];
    let mut overflow = error_message(None, None, "prompt is too long");
    overflow.diagnostics = None;
    overflow.error_message = Some("prompt is too long: 213462 tokens > 200000 maximum".to_string());
    let harness = drive(&fast_failover(), &candidates, vec![overflow]).await;
    assert_eq!(harness.attempts, 1);
    assert!(harness.events.is_empty());
    assert!(harness.switches.is_empty());
    assert!(harness.restores.is_empty());
}

fn error_message_from(provider: &str, model_id: &str, error: &str) -> AssistantMessage {
    let mut msg = error_message(Some("server_error"), Some(500), error);
    msg.provider = provider.to_string();
    msg.model = model_id.to_string();
    msg
}

#[tokio::test]
async fn candidate_matching_failed_served_route_is_skipped() {
    let failover = ProviderFailoverPolicy {
        enabled: true,
        max_retries: 1,
        base_delay_ms: 5,
        max_delay_ms: 50,
    };
    let candidates = vec![model("backup-a"), model("backup-b")];
    // Attempt 1 fails on primary; mid-turn switch moves attempt 2 onto backup-a
    // which also fails. Failover must skip backup-a and switch to backup-b.
    let script = vec![
        error_message_from("primary", "glm-5.3", "primary down"),
        error_message_from("backup-a", "glm-5.3", "backup-a down"),
        ok_message("recovered on backup-b"),
    ];
    let harness = drive(&failover, &candidates, script).await;
    assert_eq!(harness.attempts, 3);
    assert_eq!(harness.switches, vec!["backup-b/glm-5.3"]);
    assert!(
        !harness.switches.iter().any(|s| s == "backup-a/glm-5.3"),
        "failed served route must not be re-selected as backup: {:?}",
        harness.switches
    );
}

#[tokio::test]
async fn single_candidate_matching_failed_served_route_gives_up_without_zero_delay_resend() {
    let failover = ProviderFailoverPolicy {
        enabled: true,
        max_retries: 1,
        base_delay_ms: 5,
        max_delay_ms: 50,
    };
    let candidates = vec![model("backup-a")];
    let script = vec![
        error_message_from("primary", "glm-5.3", "primary down"),
        error_message_from("backup-a", "glm-5.3", "backup-a down"),
        error_message_from("backup-a", "glm-5.3", "must not resend"),
    ];
    let harness = drive(&failover, &candidates, script).await;
    assert_eq!(harness.attempts, 2);
    assert!(
        harness.switches.is_empty(),
        "sole candidate already failed as served route: {:?}",
        harness.switches
    );
    assert!(matches!(
        harness.events.last(),
        Some(AutoRetryEvent::End { success: false, .. })
    ));
}

#[tokio::test]
async fn mid_turn_switch_to_different_model_id_does_not_fail_over_to_stale_candidates() {
    let failover = ProviderFailoverPolicy {
        enabled: true,
        max_retries: 1,
        base_delay_ms: 5,
        max_delay_ms: 50,
    };
    let candidates = vec![model("backup-a")];
    let script = vec![
        error_message_from("primary", "glm-5.3", "primary down"),
        error_message_from("other", "claude-sonnet", "other down"),
        error_message_from("backup-a", "glm-5.3", "must not hijack model"),
    ];
    let harness = drive(&failover, &candidates, script).await;
    assert_eq!(harness.attempts, 2);
    assert!(
        harness.switches.is_empty(),
        "stale candidates for old model id must not run: {:?}",
        harness.switches
    );
}

#[tokio::test]
async fn auth_401_after_transient_retry_refreshes_and_recovers_on_same_provider() {
    let attempts = std::sync::atomic::AtomicUsize::new(0);
    let recoveries = std::sync::atomic::AtomicUsize::new(0);
    let switches = std::sync::atomic::AtomicUsize::new(0);
    let events: Mutex<Vec<AutoRetryEvent>> = Mutex::new(Vec::new());
    let mut recovery = |_: &AssistantMessage| {
        recoveries.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Box::pin(async { super::super::auto_retry::AuthRecovery::Retry })
            as super::super::auto_retry::AuthRecoveryFuture
    };
    let message = run_turn_with_provider_failover(
        &quick_policy(),
        &fast_failover(),
        &[model("backup-a")],
        0,
        None,
        || {
            let attempt = attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async move {
                match attempt {
                    0 => Ok(error_message(Some("server_error"), Some(503), "down")),
                    1 => Ok(error_message(Some("auth"), Some(401), "expired token")),
                    _ => Ok(ok_message("recovered")),
                }
            }
        },
        |event| {
            events.lock().unwrap().push(event);
            async { Ok(()) }
        },
        |_| async { true },
        |_: &Model| {
            switches.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async { Ok(()) }
        },
        || async { Ok(None) },
        None,
        Some(&mut recovery),
    )
    .await
    .unwrap();
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 3);
    assert_eq!(recoveries.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(switches.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert_eq!(message.stop_reason, StopReason::Stop);
    let events = events.lock().unwrap();
    assert_eq!(events.len(), 3, "expected 2 starts + 1 end: {events:?}");
    assert!(matches!(
        &events[0],
        AutoRetryEvent::Start {
            attempt: 1,
            max_attempts: 2,
            reason: RetryStartReason::Quick,
            ..
        }
    ));
    assert!(matches!(
        &events[1],
        AutoRetryEvent::Start {
            attempt: 2,
            max_attempts: 2,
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
async fn auth_401_with_zero_failover_retries_refreshes_same_provider_before_failing_over() {
    let zero_failover = ProviderFailoverPolicy {
        max_retries: 0,
        ..fast_failover()
    };

    // First 401 refreshes and retries primary instead of jumping to backup-a.
    let attempts = std::sync::atomic::AtomicUsize::new(0);
    let recoveries = std::sync::atomic::AtomicUsize::new(0);
    let switches = std::sync::atomic::AtomicUsize::new(0);
    let events: Mutex<Vec<AutoRetryEvent>> = Mutex::new(Vec::new());
    let mut recovery = |_: &AssistantMessage| {
        recoveries.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Box::pin(async { super::super::auto_retry::AuthRecovery::Retry })
            as super::super::auto_retry::AuthRecoveryFuture
    };
    let message = run_turn_with_provider_failover(
        &quick_policy(),
        &zero_failover,
        &[model("backup-a")],
        0,
        None,
        || {
            let attempt = attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async move {
                if attempt == 0 {
                    Ok(error_message(Some("auth"), Some(401), "expired token"))
                } else {
                    Ok(ok_message("recovered"))
                }
            }
        },
        |event| {
            events.lock().unwrap().push(event);
            async { Ok(()) }
        },
        |_| async { true },
        |_: &Model| {
            switches.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async { Ok(()) }
        },
        || async { Ok(None) },
        None,
        Some(&mut recovery),
    )
    .await
    .unwrap();
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert_eq!(recoveries.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(switches.load(std::sync::atomic::Ordering::SeqCst), 0);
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

    // Second consecutive 401 fails permanently without looping or switching,
    // and reports End(1) matching Start(1).
    let attempts = std::sync::atomic::AtomicUsize::new(0);
    let recoveries = std::sync::atomic::AtomicUsize::new(0);
    let switches = std::sync::atomic::AtomicUsize::new(0);
    let events: Mutex<Vec<AutoRetryEvent>> = Mutex::new(Vec::new());
    let mut recovery = |_: &AssistantMessage| {
        recoveries.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Box::pin(async { super::super::auto_retry::AuthRecovery::Retry })
            as super::super::auto_retry::AuthRecoveryFuture
    };
    let message = run_turn_with_provider_failover(
        &quick_policy(),
        &zero_failover,
        &[model("backup-a")],
        0,
        None,
        || {
            attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async { Ok(error_message(Some("auth"), Some(401), "invalid token")) }
        },
        |event| {
            events.lock().unwrap().push(event);
            async { Ok(()) }
        },
        |_| async { true },
        |_: &Model| {
            switches.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async { Ok(()) }
        },
        || async { Ok(None) },
        None,
        Some(&mut recovery),
    )
    .await
    .unwrap();
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert_eq!(recoveries.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(switches.load(std::sync::atomic::Ordering::SeqCst), 0);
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
            final_error: Some("invalid token".to_string()),
            restored_model: None,
        }
    );
}

#[tokio::test]
async fn auth_401_on_backup_provider_refreshes_once_and_restores_primary_on_end_turn() {
    let zero_failover = ProviderFailoverPolicy {
        max_retries: 0,
        ..fast_failover()
    };

    // Primary 503 -> failover to backup-a -> backup-a 401 -> refresh -> succeeds and restores primary.
    let attempts = std::sync::atomic::AtomicUsize::new(0);
    let recoveries = std::sync::atomic::AtomicUsize::new(0);
    let switches = std::sync::atomic::AtomicUsize::new(0);
    let restores = std::sync::atomic::AtomicUsize::new(0);
    let events: Mutex<Vec<AutoRetryEvent>> = Mutex::new(Vec::new());
    let mut recovery = |_: &AssistantMessage| {
        recoveries.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Box::pin(async { super::super::auto_retry::AuthRecovery::Retry })
            as super::super::auto_retry::AuthRecoveryFuture
    };
    let message = run_turn_with_provider_failover(
        &quick_policy(),
        &zero_failover,
        &[model("backup-a")],
        0,
        None,
        || {
            let attempt = attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async move {
                match attempt {
                    0 => Ok(error_message(Some("server_error"), Some(503), "down")),
                    1 => Ok(error_message(
                        Some("auth"),
                        Some(401),
                        "expired backup token",
                    )),
                    _ => Ok(ok_message("recovered on backup")),
                }
            }
        },
        |event| {
            events.lock().unwrap().push(event);
            async { Ok(()) }
        },
        |_| async { true },
        |_: &Model| {
            switches.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async { Ok(()) }
        },
        || {
            restores.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async { Ok(Some("primary/glm-5.3".to_string())) }
        },
        None,
        Some(&mut recovery),
    )
    .await
    .unwrap();
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 3);
    assert_eq!(recoveries.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(switches.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(restores.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(message.stop_reason, StopReason::Stop);
    assert_eq!(
        events.lock().unwrap().last(),
        Some(&AutoRetryEvent::End {
            aborted: false,
            success: true,
            attempt: 2,
            final_error: None,
            restored_model: Some("primary/glm-5.3".to_string()),
        })
    );

    // Primary 503 -> failover to backup-a -> backup-a 401 -> EndTurn restores primary.
    let attempts = std::sync::atomic::AtomicUsize::new(0);
    let recoveries = std::sync::atomic::AtomicUsize::new(0);
    let switches = std::sync::atomic::AtomicUsize::new(0);
    let restores = std::sync::atomic::AtomicUsize::new(0);
    let mut recovery = |_: &AssistantMessage| {
        recoveries.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Box::pin(async {
            super::super::auto_retry::AuthRecovery::EndTurn("sign in again".to_string())
        }) as super::super::auto_retry::AuthRecoveryFuture
    };
    let message = run_turn_with_provider_failover(
        &quick_policy(),
        &zero_failover,
        &[model("backup-a")],
        0,
        None,
        || {
            let attempt = attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async move {
                if attempt == 0 {
                    Ok(error_message(Some("server_error"), Some(503), "down"))
                } else {
                    Ok(error_message(
                        Some("auth"),
                        Some(401),
                        "invalid backup token",
                    ))
                }
            }
        },
        |_| async { Ok(()) },
        |_| async { true },
        |_: &Model| {
            switches.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async { Ok(()) }
        },
        || {
            restores.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async { Ok(Some("primary/glm-5.3".to_string())) }
        },
        None,
        Some(&mut recovery),
    )
    .await
    .unwrap();
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert_eq!(recoveries.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(switches.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(restores.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(message.error_message.as_deref(), Some("sign in again"));
}

fn auth_error_from(provider: &str, error: &str) -> AssistantMessage {
    let mut msg = error_message(Some("auth"), Some(401), error);
    msg.provider = provider.to_string();
    msg
}

#[tokio::test]
async fn backup_auth_exhaustion_advances_to_next_backup_and_succeeds() {
    let candidates = vec![model("backup-a"), model("backup-b")];
    let script = vec![
        error_message(Some("overloaded"), Some(529), "primary overloaded 1"),
        error_message(Some("overloaded"), Some(529), "primary overloaded 2"),
        error_message(Some("overloaded"), Some(529), "primary overloaded 3"),
        auth_error_from("backup-a", "backup-a 401 first"),
        auth_error_from("backup-a", "backup-a 401 after refresh"),
        ok_message("recovered on backup-b"),
    ];
    let harness = drive(&fast_failover(), &candidates, script).await;
    assert_eq!(harness.attempts, 6);
    assert_eq!(
        harness.switches,
        vec!["backup-a/glm-5.3", "backup-b/glm-5.3"]
    );
    assert_eq!(harness.restores, vec![Some("primary/glm-5.3".to_string())]);
    assert!(matches!(
        harness.events.last(),
        Some(AutoRetryEvent::End {
            success: true,
            restored_model: Some(model),
            ..
        }) if model == "primary/glm-5.3"
    ));
}

#[tokio::test]
async fn primary_auth_exhaustion_retries_once_then_surfaces_without_failing_over() {
    let candidates = vec![model("backup-a")];
    let script = vec![
        auth_error_from("primary", "primary 401 first"),
        auth_error_from("primary", "primary 401 after refresh"),
    ];
    let harness = drive(&fast_failover(), &candidates, script).await;
    assert_eq!(harness.attempts, 2);
    assert!(harness.switches.is_empty());
    assert!(matches!(
        harness.events.last(),
        Some(AutoRetryEvent::End {
            success: false,
            final_error: Some(err),
            ..
        }) if err == "primary 401 after refresh"
    ));
}

#[tokio::test]
async fn auth_exhaustion_with_no_remaining_candidates_ends_turn_and_restores_primary() {
    let candidates = vec![model("backup-a")];
    let script = vec![
        error_message(Some("overloaded"), Some(529), "primary overloaded 1"),
        error_message(Some("overloaded"), Some(529), "primary overloaded 2"),
        error_message(Some("overloaded"), Some(529), "primary overloaded 3"),
        auth_error_from("backup-a", "backup-a 401 first"),
        auth_error_from("backup-a", "backup-a 401 second"),
    ];
    let harness = drive(&fast_failover(), &candidates, script).await;
    assert_eq!(harness.attempts, 5);
    assert_eq!(harness.switches, vec!["backup-a/glm-5.3"]);
    assert_eq!(harness.restores, vec![Some("primary/glm-5.3".to_string())]);
    assert!(matches!(
        harness.events.last(),
        Some(AutoRetryEvent::End {
            success: false,
            final_error: Some(err),
            ..
        }) if err == "backup-a 401 second"
    ));
}
