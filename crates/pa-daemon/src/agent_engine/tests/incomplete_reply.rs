//! A final clean-stop reply with no visible text where an answer is owed
//! gets one retry through the provider retry driver, then surfaces as the
//! turn's error. A reply cut off at the output limit (`StopReason::Length`)
//! settles cleanly without retrying.

use super::*;

/// The assistant rows one run settled.
fn assistant_rows(events: &[EngineEvent]) -> Vec<serde_json::Value> {
    events
        .iter()
        .filter_map(|event| match event {
            EngineEvent::AssistantMessage(message) => Some(message.clone()),
            _ => None,
        })
        .collect()
}

/// One reply's joined text.
fn text_of(message: &serde_json::Value) -> String {
    message["content"]
        .as_array()
        .map(|blocks| {
            blocks
                .iter()
                .filter_map(|block| block.get("text").and_then(Value::as_str))
                .collect::<String>()
        })
        .unwrap_or_default()
}

/// The `(retry starts, retry end successes)` one run emitted.
fn retry_events(events: &[EngineEvent]) -> (usize, Vec<bool>) {
    let starts = events
        .iter()
        .filter(|event| matches!(event, EngineEvent::AutoRetryStart { .. }))
        .count();
    let ends = events
        .iter()
        .filter_map(|event| match event {
            EngineEvent::AutoRetryEnd { success, .. } => Some(*success),
            _ => None,
        })
        .collect();
    (starts, ends)
}

fn thinking_only_stop() -> serde_json::Value {
    json!({
        "content": [{"type": "thinking", "thinking": "The answer is a short analogy."}],
        "stopReason": "stop",
    })
}

fn cut_off_while_thinking() -> serde_json::Value {
    json!({
        "content": [{"type": "thinking", "thinking": "Re-deriving the same numbers once more"}],
        "stopReason": "length",
    })
}

/// Run one request through a fresh faux engine.
fn run_request(
    script: &serde_json::Value,
    message: &str,
    custom_message: Option<serde_json::Value>,
) -> Vec<EngineEvent> {
    let _faux = FAUX_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = tempfile::TempDir::new().unwrap();
    // A near-zero retry backoff keeps the multi-retry battery fast.
    std::fs::create_dir_all(dir.path().join("agent")).unwrap();
    std::fs::write(
        dir.path().join("agent").join("settings.json"),
        json!({ "retry": { "baseDelayMs": 1 } }).to_string(),
    )
    .unwrap();
    let engine = AgentSessionEngine::new(AgentEngineConfig {
        cwd: dir.path().to_path_buf(),
        agent_dir: dir.path().join("agent"),
        provider: None,
        model: None,
        api_key: None,
        thinking: None,
        session_dir: None,
        session_file: None,
        faux_script: Some(script.to_string()),
        supervisor_link: None,
        telemetry_disabled: None,
        cron_store: None,
        queued_steering_probe: None,
    })
    .unwrap();
    let engine = std::sync::Arc::new(engine);
    engine.register_arc();
    let mut events = Vec::new();
    engine.run_prompt(
        0,
        PromptRequest {
            batch: Vec::new(),
            images: Vec::new(),
            message: message.to_string(),
            source: "user".to_string(),
            agent_message_id: None,
            custom_message,
        },
        &|| false,
        &mut |event| {
            events.push(event);
            true
        },
    );
    events
}

fn agent_message_row(text: &str) -> serde_json::Value {
    json!({
        "role": "custom",
        "customType": "agent_message",
        "content": text,
        "display": true,
        "timestamp": 0
    })
}

#[test]
fn a_silent_reply_to_a_user_prompt_retries_once_and_lands() {
    let events = run_request(
        &json!({"engine": "faux", "responses": [thinking_only_stop(), {"text": "The answer, as text."}]}),
        "explain the slow query",
        None,
    );
    let assistants = assistant_rows(&events);
    assert_eq!(assistants.len(), 2, "the silent reply plus its retry");
    assert_eq!(text_of(&assistants[1]), "The answer, as text.");
    assert_eq!(retry_events(&events), (1, vec![true]));
    assert_eq!(events.last(), Some(&EngineEvent::Done(Ok(()))));
}

#[test]
fn persistent_silent_replies_surface_the_turn_error() {
    // A fifth queued reply would answer a fourth retry: the turn must end
    // after exactly MAX_EMPTY_REPLY_RETRIES (3) retries.
    let events = run_request(
        &json!({
            "engine": "faux",
            "responses": [
                thinking_only_stop(),
                thinking_only_stop(),
                thinking_only_stop(),
                thinking_only_stop(),
                {"text": "never reached"}
            ]
        }),
        "explain the slow query",
        None,
    );
    assert_eq!(assistant_rows(&events).len(), 4);
    assert_eq!(retry_events(&events), (3, vec![false]));
    assert_eq!(
        events.last(),
        Some(&EngineEvent::Done(Err(
            "The model ended its reply with no visible answer".to_string()
        )))
    );
}

#[test]
fn a_silent_reply_recovers_on_the_third_retry() {
    // The 01a20f87 incident: an empty reply that only lands on a later
    // retry must still settle the turn (the old budget failed it after
    // one).
    let events = run_request(
        &json!({
            "engine": "faux",
            "responses": [
                thinking_only_stop(),
                thinking_only_stop(),
                thinking_only_stop(),
                {"text": "The answer, on the third retry."}
            ]
        }),
        "explain the slow query",
        None,
    );
    let assistants = assistant_rows(&events);
    assert_eq!(assistants.len(), 4);
    assert_eq!(
        text_of(assistants.last().unwrap()),
        "The answer, on the third retry."
    );
    assert_eq!(retry_events(&events), (3, vec![true]));
    assert_eq!(events.last(), Some(&EngineEvent::Done(Ok(()))));
}

#[test]
fn a_silent_acknowledgement_of_an_agent_message_ends_the_turn() {
    let events = run_request(
        &json!({"engine": "faux", "responses": [thinking_only_stop(), {"text": "never reached"}]}),
        "sibling update: the queue drained",
        Some(agent_message_row("sibling update: the queue drained")),
    );
    assert_eq!(assistant_rows(&events).len(), 1);
    assert_eq!(retry_events(&events), (0, vec![]));
    assert_eq!(events.last(), Some(&EngineEvent::Done(Ok(()))));
}

#[test]
fn a_reply_cut_off_at_the_output_limit_settles_without_retrying() {
    let events = run_request(
        &json!({"engine": "faux", "responses": [
            {"text": "Half of the answer", "stopReason": "length"},
            {"text": "never reached"}
        ]}),
        "write a long answer",
        None,
    );
    let assistants = assistant_rows(&events);
    assert_eq!(assistants.len(), 1, "no retry on StopReason::Length");
    assert_eq!(text_of(&assistants[0]), "Half of the answer");
    assert_eq!(assistants[0]["stopReason"], "length");
    assert_eq!(retry_events(&events), (0, vec![]));
    assert_eq!(events.last(), Some(&EngineEvent::Done(Ok(()))));

    let thinking_only = run_request(
        &json!({"engine": "faux", "responses": [cut_off_while_thinking(), {"text": "never reached"}]}),
        "continue the design task",
        Some(agent_message_row("continue the design task")),
    );
    let assistants = assistant_rows(&thinking_only);
    assert_eq!(assistants.len(), 1);
    assert_eq!(assistants[0]["stopReason"], "length");
    assert_eq!(retry_events(&thinking_only), (0, vec![]));
    assert_eq!(thinking_only.last(), Some(&EngineEvent::Done(Ok(()))));
}

#[test]
fn a_retry_after_tool_work_resumes_without_rerunning_the_tool() {
    let events = run_request(
        &json!({"engine": "faux", "responses": [
            {"content": [{"type": "toolCall", "id": "call-1", "name": "synthetic_missing_tool", "arguments": {}}]},
            thinking_only_stop(),
            {"text": "The task is complete."}
        ]}),
        "run the task",
        None,
    );
    let tool_runs = events
        .iter()
        .filter(|event| matches!(event, EngineEvent::ToolExecutionStart { .. }))
        .count();
    assert_eq!(tool_runs, 1, "the retry re-issues only the failed reply");
    assert_eq!(
        text_of(assistant_rows(&events).last().unwrap()),
        "The task is complete."
    );
    assert_eq!(retry_events(&events), (1, vec![true]));
    assert_eq!(events.last(), Some(&EngineEvent::Done(Ok(()))));
}

#[test]
fn a_visible_answer_ends_the_turn_without_a_retry() {
    let events = run_request(
        &json!({"engine": "faux", "responses": [
            {"content": [{"type": "thinking", "thinking": "short"}, {"type": "text", "text": "4"}], "stopReason": "stop"}
        ]}),
        "2+2?",
        None,
    );
    assert_eq!(assistant_rows(&events).len(), 1);
    assert_eq!(retry_events(&events), (0, vec![]));
    assert_eq!(events.last(), Some(&EngineEvent::Done(Ok(()))));
}

/// One faux-driven engine over its own tempdir with full settings,
/// returned with its events so tests can read the engine's recorded
/// turn state.
fn run_request_with_settings(
    script: &serde_json::Value,
    message: &str,
    settings: &serde_json::Value,
) -> (std::sync::Arc<AgentSessionEngine>, Vec<EngineEvent>) {
    run_prompts_with_settings(script, std::slice::from_ref(&message), settings)
}

/// The multi-prompt form of [`run_request_with_settings`]: one admitted
/// prompt per entry, the events of the LAST prompt returned (a seed turn
/// first gives a later compaction pre-cut history to summarize).
#[allow(clippy::type_complexity)]
fn run_prompts_with_settings(
    script: &serde_json::Value,
    messages: &[&str],
    settings: &serde_json::Value,
) -> (std::sync::Arc<AgentSessionEngine>, Vec<EngineEvent>) {
    let _faux = FAUX_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = tempfile::TempDir::new().unwrap();
    std::fs::create_dir_all(dir.path().join("agent")).unwrap();
    std::fs::write(
        dir.path().join("agent").join("settings.json"),
        settings.to_string(),
    )
    .unwrap();
    let engine = AgentSessionEngine::new(AgentEngineConfig {
        cwd: dir.path().to_path_buf(),
        agent_dir: dir.path().join("agent"),
        provider: None,
        model: None,
        api_key: None,
        thinking: None,
        session_dir: None,
        session_file: None,
        faux_script: Some(script.to_string()),
        supervisor_link: None,
        telemetry_disabled: None,
        cron_store: None,
        queued_steering_probe: None,
    })
    .unwrap();
    let engine = std::sync::Arc::new(engine);
    engine.register_arc();
    let mut events = Vec::new();
    for (index, message) in messages.iter().enumerate() {
        if index > 0 {
            events.clear();
        }
        engine.run_prompt(
            index,
            PromptRequest {
                batch: Vec::new(),
                images: Vec::new(),
                message: (*message).to_string(),
                source: "user".to_string(),
                agent_message_id: None,
                custom_message: None,
            },
            &|| false,
            &mut |event| {
                events.push(event);
                true
            },
        );
    }
    (engine, events)
}

/// The compaction events one run emitted.
fn compaction_events(events: &[EngineEvent]) -> Vec<&serde_json::Value> {
    events
        .iter()
        .filter_map(|event| match event {
            EngineEvent::CompactionStart { event } | EngineEvent::Compaction { event, .. } => {
                Some(event)
            }
            _ => None,
        })
        .collect()
}

/// The compaction events of one reason (the turn-boundary threshold arm
/// may fire its own pair after the recovery).
fn compaction_events_of<'a>(events: &'a [EngineEvent], reason: &str) -> Vec<&'a serde_json::Value> {
    compaction_events(events)
        .into_iter()
        .filter(|event| event["reason"] == json!(reason))
        .collect()
}

/// Compaction settings whose threshold arm stays silent below the
/// window's half (the empty-reply arm owns the compaction), plus a
/// near-zero retry backoff.
fn empty_reply_settings() -> serde_json::Value {
    json!({
        "compaction": { "enabled": true, "reserveTokens": 1000, "keepRecentTokens": 10 },
        "retry": { "baseDelayMs": 1 }
    })
}

/// A prompt big enough that the faux usage estimate crosses half the
/// default 128k faux window (300k chars ≈ 75k tokens).
fn bloated_prompt() -> String {
    format!("explain {}", "x".repeat(300_000))
}

/// The 01a20f87 recovery (operator directive 2026-12-06): an empty reply
/// on a heavily loaded context triggers exactly one auto-compaction pass
/// before the retry re-issues the turn, and the turn recovers.
#[test]
fn a_bloated_empty_reply_compacts_once_and_recovers() {
    // A large seed turn first, so the recovery compaction has pre-cut
    // history to summarize (the `keepRecentTokens` cut keeps ~10 tokens).
    let (engine, events) = run_prompts_with_settings(
        &json!({
            "engine": "faux",
            "responses": [
                {"text": "seed reply"},
                thinking_only_stop(),
                {"text": "the summary"},
                {"text": "recovered on the compacted context"}
            ]
        }),
        &[
            &format!("seed turn {}", "x".repeat(48_000)),
            &bloated_prompt(),
        ],
        &empty_reply_settings(),
    );
    let compactions = compaction_events_of(&events, "empty_reply");
    assert_eq!(compactions.len(), 2, "one start/end pair: {events:?}");
    assert_eq!(
        compactions[0],
        &json!({ "type": "compaction_start", "reason": "empty_reply" })
    );
    assert_eq!(compactions[1]["reason"], "empty_reply");
    assert_eq!(compactions[1]["willRetry"], true);
    let assistants = assistant_rows(&events);
    assert_eq!(assistants.len(), 2, "the empty reply plus its recovery");
    assert_eq!(
        text_of(assistants.last().unwrap()),
        "recovered on the compacted context"
    );
    assert_eq!(
        retry_events(&events).0,
        1,
        "the retry that carried the recovery"
    );
    assert_eq!(events.last(), Some(&EngineEvent::Done(Ok(()))));
    // The recovered turn cleared the error slot and folded its usage.
    assert_eq!(engine.last_turn_error(), None);
    assert!(engine.context_tokens().is_some());
}

/// A normal-context empty reply never spuriously compacts: the ordinary
/// retry alone recovers it.
#[test]
fn a_normal_context_empty_reply_never_compacts() {
    let (_engine, events) = run_request_with_settings(
        &json!({
            "engine": "faux",
            "responses": [thinking_only_stop(), {"text": "The answer, as text."}]
        }),
        "explain the slow query",
        &empty_reply_settings(),
    );
    assert!(compaction_events(&events).is_empty());
    assert_eq!(retry_events(&events), (1, vec![true]));
    assert_eq!(events.last(), Some(&EngineEvent::Done(Ok(()))));
}

/// Persistent empty replies on a bloated context still fail cleanly
/// after the one compaction pass and the full retry budget — and the
/// failure populates the summary's `lastError`, cleared by the next
/// clean turn.
#[test]
fn persistent_bloated_empty_replies_fail_with_the_recorded_error() {
    let (engine, events) = run_prompts_with_settings(
        &json!({
            "engine": "faux",
            "responses": [
                {"text": "seed reply"},
                thinking_only_stop(),
                {"text": "the summary"},
                thinking_only_stop(),
                thinking_only_stop(),
                thinking_only_stop(),
                // The clearing turn: one response for its pre-turn
                // threshold compaction, one for the turn itself.
                {"text": "the second summary"},
                {"text": "the clean reply"}
            ]
        }),
        &[
            &format!("seed turn {}", "x".repeat(48_000)),
            &bloated_prompt(),
        ],
        &empty_reply_settings(),
    );
    // One compaction pass only, never a second.
    let compactions = compaction_events_of(&events, "empty_reply");
    assert_eq!(
        compactions
            .iter()
            .filter(|event| event["type"] == "compaction_start")
            .count(),
        1
    );
    assert_eq!(retry_events(&events), (3, vec![false]));
    assert_eq!(
        events.last(),
        Some(&EngineEvent::Done(Err(
            "The model ended its reply with no visible answer".to_string()
        )))
    );
    let (error, at) = engine.last_turn_error().expect("the error is recorded");
    assert_eq!(error, "The model ended its reply with no visible answer");
    assert!(at > 0);

    // A subsequent clean turn clears it (its responses queued in the
    // script above).
    let mut follow_up = Vec::new();
    engine.run_prompt(
        1,
        PromptRequest {
            batch: Vec::new(),
            images: Vec::new(),
            message: "try again".to_string(),
            source: "user".to_string(),
            agent_message_id: None,
            custom_message: None,
        },
        &|| false,
        &mut |event| {
            follow_up.push(event);
            true
        },
    );
    assert_eq!(follow_up.last(), Some(&EngineEvent::Done(Ok(()))));
    assert_eq!(engine.last_turn_error(), None);
}
