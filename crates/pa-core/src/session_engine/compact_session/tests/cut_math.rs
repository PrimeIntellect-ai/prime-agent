//! Compact-session tests, the cut-math family: the cut-and-tokens
//! computation, the entry-message extraction, the tokens-before
//! anchoring, and the summary-request window estimate.
use super::*;
use pa_types::session::EntryBase;

#[test]
fn cut_and_tokens_computed_from_entries() {
    let tmp = tempfile::tempdir().unwrap();
    let session = session_with_turns(tmp.path(), 3);
    let (cut, tokens) = compute_cut(&session, 10_000);
    assert_eq!(cut.first_kept_entry_index, 1); // after the header
    assert_eq!(tokens, 120);
}

#[test]
fn message_extraction_skips_compaction_and_keeps_tool_results() {
    let mut compaction = FileEntry::Compaction {
        payload: pa_types::session::CompactionEntry {
            summary: "s".to_string(),
            first_kept_entry_id: "x".to_string(),
            tokens_before: 1,
            details: None,
            from_hook: None,
            custom_instructions: None,
            usage: None,
            harness_digest: None,
            harness_state_fingerprint: None,
        },
        base: EntryBase {
            id: Some("c".to_string()),
            parent_id: None,
            timestamp: Some("2024-01-01T00:00:00.000Z".to_string()),
            rest: serde_json::Map::default(),
        },
    };
    let _ = &mut compaction;
    assert!(message_from_entry(&compaction).is_none());
    let tool_result = FileEntry::Message {
        message: AgentMessage::ToolResult(pa_types::ai::ToolResultMessage {
            tool_call_id: "c".to_string(),
            tool_name: "python_repl".to_string(),
            content: vec![UserContentBlock::Text(TextContent {
                text: "RESULT-KEEP".to_string(),
                text_signature: None,
                rest: serde_json::Map::default(),
            })],
            details: None,
            is_error: false,
            timestamp: 0,
            rest: serde_json::Map::default(),
        }),
        base: EntryBase {
            id: Some("t".to_string()),
            parent_id: None,
            timestamp: Some("2024-01-01T00:00:00.000Z".to_string()),
            rest: serde_json::Map::default(),
        },
    };
    assert!(matches!(
        message_from_entry(&tool_result),
        Some(AgentMessage::ToolResult(_))
    ));
}

#[test]
fn compaction_attempt_includes_tool_results_truncation_errors_and_file_ops() {
    let tmp = tempfile::tempdir().unwrap();
    let mut session = SessionManager::in_memory(tmp.path());
    session
        .append_message(user_message("run early check"))
        .unwrap();
    session
        .append_message(AgentMessage::Assistant(AssistantMessage {
            content: vec![
                pa_types::ai::AssistantContentBlock::ToolCall(pa_types::ai::ToolCall {
                    id: "call_1".to_string(),
                    name: "python_repl".to_string(),
                    arguments: serde_json::Map::from_iter([(
                        "code".to_string(),
                        serde_json::json!("print('early')"),
                    )]),
                    thought_signature: None,
                    rest: serde_json::Map::default(),
                }),
                pa_types::ai::AssistantContentBlock::ToolCall(pa_types::ai::ToolCall {
                    id: "call_2".to_string(),
                    name: "python_repl".to_string(),
                    arguments: serde_json::Map::from_iter([(
                        "code".to_string(),
                        serde_json::json!("raise ValueError('boom')"),
                    )]),
                    thought_signature: None,
                    rest: serde_json::Map::default(),
                }),
            ],
            api: "openai-completions".to_string(),
            provider: "test".to_string(),
            model: "m".to_string(),
            response_model: None,
            response_id: None,
            diagnostics: None,
            usage: pa_types::ai::Usage::default(),
            stop_reason: pa_types::ai::StopReason::ToolUse,
            stop_reason_raw: None,
            error_message: None,
            timestamp: 0,
            rest: serde_json::Map::default(),
        }))
        .unwrap();
    let oversized_output = format!("HEAD-MARKER-{}TAIL-MARKER", "x".repeat(3_000));
    session
        .append_message(AgentMessage::ToolResult(pa_types::ai::ToolResultMessage {
            tool_call_id: "call_1".to_string(),
            tool_name: "python_repl".to_string(),
            content: vec![UserContentBlock::Text(TextContent {
                text: oversized_output,
                text_signature: None,
                rest: serde_json::Map::default(),
            })],
            details: Some(serde_json::json!({
                "diffs": [{ "path": "crates/pa-core/src/edited_by_repl.rs" }]
            })),
            is_error: false,
            timestamp: 0,
            rest: serde_json::Map::default(),
        }))
        .unwrap();
    session
        .append_message(AgentMessage::ToolResult(pa_types::ai::ToolResultMessage {
            tool_call_id: "call_2".to_string(),
            tool_name: "python_repl".to_string(),
            content: vec![UserContentBlock::Text(TextContent {
                text: "ValueError: boom-marker".to_string(),
                text_signature: None,
                rest: serde_json::Map::default(),
            })],
            details: None,
            is_error: true,
            timestamp: 0,
            rest: serde_json::Map::default(),
        }))
        .unwrap();
    for i in 0..4 {
        session
            .append_message(user_message(&format!("tail turn {i} {}", "z".repeat(400))))
            .unwrap();
    }

    let registration = faux_registration();
    let options = CompactOptions {
        model: registration.get_model(),
        api_key: None,
        custom_instructions: None,
        settings: super::super::compaction::CompactionSettings {
            keep_recent_tokens: 200,
            ..Default::default()
        },
        abort: None,
        harness_digest: None,
        auxiliary: None,
        summary_delta: None,
        semantic_edges: None,
    };
    let attempt = prepare_attempt(&session, &options).expect("compaction attempt");
    assert_eq!(
        attempt
            .history
            .iter()
            .filter(|m| matches!(m, AgentMessage::ToolResult(_)))
            .count(),
        2,
        "both early tool results must reach compaction history"
    );
    assert!(
        attempt
            .details
            .modified_files
            .contains(&"crates/pa-core/src/edited_by_repl.rs".to_string()),
        "file ops from ToolResult diffs must populate compaction modified_files: {:?}",
        attempt.details.modified_files
    );

    let req = build_summarization_request(&attempt.history, None, None, None, 16_384);
    let AgentMessage::User(prompt) = &req[0] else {
        panic!("expected summarization user prompt");
    };
    let text = prompt.content.text();
    assert!(text.contains("[Tool result (python_repl) #1]: HEAD-MARKER-"));
    assert!(text.contains("TAIL-MARKER"));
    assert!(
        text.contains("truncated"),
        "oversized tool result must be truncated at TOOL_RESULT_MAX_CHARS"
    );
    assert!(text.contains("[Tool result (python_repl, error) #2]: ValueError: boom-marker"));
    assert_eq!(text.matches("ValueError: boom-marker").count(), 1);
}

#[test]
fn tokens_before_anchors_on_last_valid_usage_plus_trailing() {
    let reply = |usage: pa_types::ai::Usage, error: bool| {
        // A failed request carries no content: the failure lives in
        // `errorMessage`.
        let content = if error {
            Vec::new()
        } else {
            vec![pa_types::ai::AssistantContentBlock::Text(
                pa_types::ai::TextContent {
                    text: "seed reply".to_string(),
                    text_signature: None,
                    rest: serde_json::Map::default(),
                },
            )]
        };
        AgentMessage::Assistant(AssistantMessage {
            content,
            api: "openai-completions".to_string(),
            provider: "test".to_string(),
            model: "m".to_string(),
            response_model: None,
            response_id: None,
            diagnostics: None,
            usage,
            stop_reason: if error {
                pa_types::ai::StopReason::Error
            } else {
                pa_types::ai::StopReason::Stop
            },
            stop_reason_raw: None,
            error_message: None,
            timestamp: 0,
            rest: serde_json::Map::default(),
        })
    };
    let tmp = tempfile::tempdir().unwrap();
    let mut session = SessionManager::in_memory(tmp.path());
    let settled = pa_types::ai::Usage {
        input: 20,
        output: 10,
        cache_read: 80,
        cache_write: 0,
        total_tokens: 110,
        cost: pa_types::ai::UsageCost::default(),
    };
    let probe = |text: &str| {
        AgentMessage::User(pa_types::ai::UserMessage {
            content: UserContent::Text(text.to_string()),
            timestamp: 0,
            rest: serde_json::Map::default(),
        })
    };
    session.append_message(probe("seed turn")).unwrap();
    session.append_message(reply(settled, false)).unwrap();
    session
        .append_message(probe(&("overflow probe ".to_string() + &"x".repeat(400))))
        .unwrap();
    // The overflow error turn: zeroed usage, what the provider
    // returns for a failed request.
    session
        .append_message(reply(pa_types::ai::Usage::default(), true))
        .unwrap();
    // TS: 110 (last valid usage) + ceil(415/4) (the probe turn) = 214.
    assert_eq!(
        context_tokens(session.get_all_entries(), session.get_leaf_id()),
        214
    );
}

/// A split turn estimates BOTH the history request and the turn-prefix
/// request; the no-history split arm estimates only the prefix call.
#[test]
fn summary_window_estimate_covers_both_split_requests() {
    let history = vec![user_message("some history to summarize")];
    let turn_prefix = vec![user_message(&"a very long turn prefix ".repeat(2_000))];
    let full =
        estimate_summary_request_tokens(&history, &turn_prefix, true, None, None, None, 10_000);
    let history_only =
        estimate_summary_request_tokens(&history, &[], false, None, None, None, 10_000);
    let prefix_only =
        estimate_summary_request_tokens(&[], &turn_prefix, true, None, None, None, 10_000);
    // The estimate is the larger of the two arms' estimates.
    assert_eq!(full, history_only.max(prefix_only));
    assert!(full > history_only);
    // The previous summary, the recency anchor, and the custom instructions
    // grow the history request, so they grow the estimate.
    let with_anchors = estimate_summary_request_tokens(
        &history,
        &[],
        false,
        Some("the previous summary text"),
        Some("the newest kept-tail assistant text"),
        Some("focus on the goal"),
        10_000,
    );
    assert!(with_anchors > history_only);
    // The recency anchor alone grows the estimate.
    let with_anchor = estimate_summary_request_tokens(
        &history,
        &[],
        false,
        None,
        Some("the newest kept-tail assistant text"),
        None,
        10_000,
    );
    assert!(with_anchor > history_only);
    let bigger_reserve =
        estimate_summary_request_tokens(&history, &[], false, None, None, None, 100_000);
    assert!(bigger_reserve > history_only);
}

fn user_message(text: &str) -> AgentMessage {
    AgentMessage::User(pa_types::ai::UserMessage {
        content: UserContent::Text(text.to_string()),
        timestamp: 0,
        rest: serde_json::Map::default(),
    })
}
