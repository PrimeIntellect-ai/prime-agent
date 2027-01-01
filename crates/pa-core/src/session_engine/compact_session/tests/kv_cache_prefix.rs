use super::*;
use crate::session_engine::compaction_exec::LiveCompactionContext;
use pa_types::ai::{
    AssistantContentBlock, Message, StopReason, TextContent, Tool, ToolCall, ToolResultMessage,
    UserContent, UserContentBlock, UserMessage,
};

fn session_with_tool_turns(cwd: &std::path::Path) -> SessionManager {
    let mut session = SessionManager::in_memory(cwd);
    for i in 0..3 {
        session
            .append_message(AgentMessage::User(UserMessage {
                content: UserContent::Text(format!("turn {i} user prompt with enough words")),
                timestamp: i as u64 * 10,
                rest: serde_json::Map::default(),
            }))
            .unwrap();
        let call_id = format!("call_{i}");
        session
            .append_message(AgentMessage::Assistant(AssistantMessage {
                content: vec![AssistantContentBlock::ToolCall(ToolCall {
                    id: call_id.clone(),
                    name: "python_repl".to_string(),
                    arguments: [("code".to_string(), serde_json::json!(format!("print({i})")))]
                        .into_iter()
                        .collect(),
                    thought_signature: None,
                    rest: serde_json::Map::default(),
                })],
                api: "openai-completions".to_string(),
                provider: "faux".to_string(),
                model: "compact-m".to_string(),
                response_model: None,
                response_id: None,
                diagnostics: None,
                usage: pa_types::ai::Usage::default(),
                stop_reason: StopReason::ToolUse,
                stop_reason_raw: None,
                error_message: None,
                timestamp: i as u64 * 10 + 1,
                rest: serde_json::Map::default(),
            }))
            .unwrap();
        session
            .append_message(AgentMessage::ToolResult(ToolResultMessage {
                tool_call_id: call_id,
                tool_name: "python_repl".to_string(),
                content: vec![UserContentBlock::Text(TextContent {
                    text: format!("tool_output_marker_{i}"),
                    text_signature: None,
                    rest: serde_json::Map::default(),
                })],
                details: None,
                is_error: false,
                timestamp: i as u64 * 10 + 2,
                rest: serde_json::Map::default(),
            }))
            .unwrap();
        session
            .append_message(AgentMessage::Assistant(AssistantMessage {
                content: vec![AssistantContentBlock::Text(TextContent {
                    text: format!("turn {i} final reply"),
                    text_signature: None,
                    rest: serde_json::Map::default(),
                })],
                api: "openai-completions".to_string(),
                provider: "faux".to_string(),
                model: "compact-m".to_string(),
                response_model: None,
                response_id: None,
                diagnostics: None,
                usage: pa_types::ai::Usage {
                    input: 100,
                    output: 20,
                    cache_read: 0,
                    cache_write: 0,
                    total_tokens: 120,
                    cost: pa_types::ai::UsageCost::default(),
                },
                stop_reason: StopReason::Stop,
                stop_reason_raw: None,
                error_message: None,
                timestamp: i as u64 * 10 + 3,
                rest: serde_json::Map::default(),
            }))
            .unwrap();
    }
    session
        .append_message(AgentMessage::User(UserMessage {
            content: UserContent::Text(
                "final user turn message with enough words to anchor cut".to_string(),
            ),
            timestamp: 90,
            rest: serde_json::Map::default(),
        }))
        .unwrap();
    session
        .append_message(AgentMessage::Assistant(AssistantMessage {
            content: vec![AssistantContentBlock::Text(TextContent {
                text: "ok".to_string(),
                text_signature: None,
                rest: serde_json::Map::default(),
            })],
            api: "openai-completions".to_string(),
            provider: "faux".to_string(),
            model: "compact-m".to_string(),
            response_model: None,
            response_id: None,
            diagnostics: None,
            usage: pa_types::ai::Usage::default(),
            stop_reason: StopReason::Stop,
            stop_reason_raw: None,
            error_message: None,
            timestamp: 91,
            rest: serde_json::Map::default(),
        }))
        .unwrap();
    session
}

fn live_ctx() -> LiveCompactionContext {
    LiveCompactionContext {
        system_prompt: "# live session prompt".to_string(),
        tools: vec![Tool {
            name: "python_repl".to_string(),
            description: "Run python".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": { "code": { "type": "string" } },
                "required": ["code"]
            }),
        }],
        block_images: false,
    }
}

#[tokio::test]
async fn same_model_compaction_replays_live_system_prompt_tools_and_tool_result_prefix() {
    let registration = faux_registration();
    let model = registration.get_model();
    let tmp = tempfile::tempdir().unwrap();
    let mut session = session_with_tool_turns(tmp.path());
    let live = live_ctx();
    let full_live_messages =
        crate::session::build_session_context(session.retained_entries(), session.get_leaf_id())
            .messages;
    let full_llm_prefix: Vec<Message> = super::super::messages::convert_to_llm(&full_live_messages)
        .into_iter()
        .filter_map(|m| match m {
            AgentMessage::User(u) => Some(Message::User(u)),
            AgentMessage::Assistant(a) => Some(Message::Assistant(a)),
            AgentMessage::ToolResult(t) => Some(Message::ToolResult(t)),
            _ => None,
        })
        .collect();

    let captured: std::sync::Arc<std::sync::Mutex<Vec<pa_types::ai::Context>>> =
        std::sync::Arc::default();
    let rec = captured.clone();
    registration.set_responses(vec![pa_ai::faux::FauxResponseStep::Factory(
        std::sync::Arc::new(
            move |context: &pa_types::ai::Context,
                  _options: Option<&pa_ai::types::StreamOptions>,
                  _call: u64,
                  _model: &pa_types::ai::Model| {
                rec.lock().unwrap().push(context.clone());
                Ok(pa_ai::faux::faux_assistant_text_message(
                    "## Goal\ncached summary",
                    pa_ai::faux::FauxAssistantMessageOptions::default(),
                ))
            },
        ),
    )]);

    let outcome = execute_compaction(
        &mut session,
        CompactOptions {
            model,
            api_key: None,
            custom_instructions: None,
            settings: super::super::compaction::CompactionSettings {
                keep_recent_tokens: 10,
                ..Default::default()
            },
            abort: None,
            harness_digest: None,
            auxiliary: None,
            summary_delta: None,
            summary_reset: None,
            semantic_edges: None,
            live_context: Some(live.clone()),
        },
    )
    .await
    .unwrap();
    assert!(matches!(outcome, CompactOutcome::Ran(_)));

    let calls = captured.lock().unwrap();
    assert_eq!(calls.len(), 1);
    let ctx = &calls[0];
    assert_eq!(
        ctx.system_prompt.as_deref(),
        Some(live.system_prompt.as_str())
    );
    assert_eq!(ctx.tools.as_ref(), Some(&live.tools));
    let prefix_len = ctx.messages.len() - 1;
    assert!(
        prefix_len >= 4,
        "expected tool-bearing prefix, got {prefix_len}"
    );
    assert_eq!(
        &ctx.messages[..prefix_len],
        &full_llm_prefix[..prefix_len],
        "summarizer prefix must be a byte-identical prefix of live session context"
    );
    assert!(
        ctx.messages[..prefix_len]
            .iter()
            .any(|m| matches!(m, Message::ToolResult(r) if r.content.iter().any(|b| matches!(b, UserContentBlock::Text(t) if t.text.contains("tool_output_marker_0"))))),
        "ToolResult payloads from the live prefix must remain visible in KV-exact compaction"
    );
    let Some(Message::User(last_user)) = ctx.messages.last() else {
        panic!("expected trailing summary user turn");
    };
    assert!(last_user.content.text().contains("Do NOT call any tools"));
    registration.unregister();
}

#[tokio::test]
async fn distinct_auxiliary_model_uses_serialized_summarization_path() {
    let registration =
        pa_ai::faux::register_faux_provider(pa_ai::faux::RegisterFauxProviderOptions {
            models: Some(vec![
                pa_ai::faux::FauxModelDefinition {
                    id: "main-m".to_string(),
                    name: Some("Main".to_string()),
                    reasoning: Some(false),
                    input: Some(vec![pa_types::ai::ModelInput::Text]),
                    cost: None,
                    context_window: Some(128_000),
                    max_tokens: Some(512),
                },
                pa_ai::faux::FauxModelDefinition {
                    id: "aux-m".to_string(),
                    name: Some("Aux".to_string()),
                    reasoning: Some(false),
                    input: Some(vec![pa_types::ai::ModelInput::Text]),
                    cost: None,
                    context_window: Some(128_000),
                    max_tokens: Some(512),
                },
            ]),
            ..Default::default()
        });
    let main_model = registration.get_model_by_id("main-m").expect("main-m");
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("settings.json"),
        serde_json::to_string_pretty(&serde_json::json!({
            "auxiliaryModel": format!("{}/aux-m", main_model.provider),
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(
        tmp.path().join("models.json"),
        serde_json::to_string_pretty(&serde_json::json!({
            "providers": {
                &main_model.provider: {
                    "baseUrl": "https://example.invalid/v1",
                    "apiKey": "test-key",
                    "api": &registration.api,
                    "models": [{
                        "id": "aux-m",
                        "name": "Aux",
                        "reasoning": false,
                        "input": ["text"],
                        "contextWindow": 128_000,
                        "maxTokens": 512,
                    }],
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();
    let aux = crate::session_engine::auxiliary_model::AuxiliaryModelContext {
        cwd: tmp.path().to_path_buf(),
        agent_dir: tmp.path().to_path_buf(),
    };
    let mut session = session_with_tool_turns(tmp.path());

    let captured: std::sync::Arc<std::sync::Mutex<Vec<(String, pa_types::ai::Context)>>> =
        std::sync::Arc::default();
    let rec = captured.clone();
    registration.set_responses(vec![pa_ai::faux::FauxResponseStep::Factory(
        std::sync::Arc::new(
            move |context: &pa_types::ai::Context,
                  _options: Option<&pa_ai::types::StreamOptions>,
                  _call: u64,
                  model: &pa_types::ai::Model| {
                rec.lock()
                    .unwrap()
                    .push((model.id.clone(), context.clone()));
                Ok(pa_ai::faux::faux_assistant_text_message(
                    "## Goal\naux summary",
                    pa_ai::faux::FauxAssistantMessageOptions::default(),
                ))
            },
        ),
    )]);

    let outcome = execute_compaction(
        &mut session,
        CompactOptions {
            model: main_model,
            api_key: None,
            custom_instructions: None,
            settings: super::super::compaction::CompactionSettings {
                keep_recent_tokens: 10,
                ..Default::default()
            },
            abort: None,
            harness_digest: None,
            auxiliary: Some(&aux),
            summary_delta: None,
            summary_reset: None,
            semantic_edges: None,
            live_context: Some(live_ctx()),
        },
    )
    .await
    .unwrap();
    assert!(matches!(outcome, CompactOutcome::Ran(_)));
    let calls = captured.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, "aux-m");
    assert_eq!(
        calls[0].1.system_prompt.as_deref(),
        Some(super::super::compaction_utils::SUMMARIZATION_SYSTEM_PROMPT)
    );
    assert!(calls[0].1.tools.is_none());
    assert_eq!(calls[0].1.messages.len(), 1);
    registration.unregister();
}

#[tokio::test]
async fn tool_use_and_overflow_on_kv_prefix_attempt_fall_back_to_serialized_path() {
    for (case_name, first_reply) in [
        (
            "tool_use",
            AssistantMessage {
                content: vec![AssistantContentBlock::ToolCall(ToolCall {
                    id: "bad_call".to_string(),
                    name: "python_repl".to_string(),
                    arguments: serde_json::Map::default(),
                    thought_signature: None,
                    rest: serde_json::Map::default(),
                })],
                api: "faux".to_string(),
                provider: "faux".to_string(),
                model: "compact-m".to_string(),
                response_model: None,
                response_id: None,
                diagnostics: None,
                usage: pa_types::ai::Usage::default(),
                stop_reason: StopReason::ToolUse,
                stop_reason_raw: None,
                error_message: None,
                timestamp: 0,
                rest: serde_json::Map::default(),
            },
        ),
        (
            "overflow",
            AssistantMessage {
                content: Vec::new(),
                api: "faux".to_string(),
                provider: "faux".to_string(),
                model: "compact-m".to_string(),
                response_model: None,
                response_id: None,
                diagnostics: None,
                usage: pa_types::ai::Usage::default(),
                stop_reason: StopReason::Error,
                stop_reason_raw: None,
                error_message: Some("context_length_exceeded: maximum context length".to_string()),
                timestamp: 0,
                rest: serde_json::Map::default(),
            },
        ),
    ] {
        let registration = faux_registration();
        let model = registration.get_model();
        let tmp = tempfile::tempdir().unwrap();
        let mut session = session_with_tool_turns(tmp.path());
        let captured: std::sync::Arc<std::sync::Mutex<Vec<pa_types::ai::Context>>> =
            std::sync::Arc::default();
        let rec1 = captured.clone();
        let rec2 = captured.clone();
        let reply1 = first_reply.clone();
        registration.set_responses(vec![
            pa_ai::faux::FauxResponseStep::Factory(std::sync::Arc::new(
                move |context: &pa_types::ai::Context,
                      _options: Option<&pa_ai::types::StreamOptions>,
                      _call: u64,
                      _model: &pa_types::ai::Model| {
                    rec1.lock().unwrap().push(context.clone());
                    Ok(reply1.clone())
                },
            )),
            pa_ai::faux::FauxResponseStep::Factory(std::sync::Arc::new(
                move |context: &pa_types::ai::Context,
                      _options: Option<&pa_ai::types::StreamOptions>,
                      _call: u64,
                      _model: &pa_types::ai::Model| {
                    rec2.lock().unwrap().push(context.clone());
                    Ok(pa_ai::faux::faux_assistant_text_message(
                        "## Goal\nfallback summary ok",
                        pa_ai::faux::FauxAssistantMessageOptions::default(),
                    ))
                },
            )),
        ]);

        let outcome = execute_compaction(
            &mut session,
            CompactOptions {
                model,
                api_key: None,
                custom_instructions: None,
                settings: super::super::compaction::CompactionSettings {
                    keep_recent_tokens: 10,
                    ..Default::default()
                },
                abort: None,
                harness_digest: None,
                auxiliary: None,
                summary_delta: None,
                summary_reset: None,
                semantic_edges: None,
                live_context: Some(live_ctx()),
            },
        )
        .await
        .unwrap();
        let CompactOutcome::Ran(run) = outcome else {
            panic!("{case_name}: expected Ran");
        };
        assert!(
            run.result.summary.contains("fallback summary ok"),
            "{case_name}"
        );

        let calls = captured.lock().unwrap();
        assert_eq!(
            calls.len(),
            2,
            "{case_name}: expected KV attempt + serialized fallback"
        );
        assert!(
            calls[0].tools.is_some(),
            "{case_name}: first call should be KV-exact"
        );
        assert!(
            calls[1].tools.is_none(),
            "{case_name}: fallback should use serialized tools=None"
        );
        assert_eq!(
            calls[1].system_prompt.as_deref(),
            Some(super::super::compaction_utils::SUMMARIZATION_SYSTEM_PROMPT),
            "{case_name}: fallback should use SUMMARIZATION_SYSTEM_PROMPT"
        );
        registration.unregister();
    }
}

#[tokio::test]
async fn glm_5_clear_thinking_models_skip_kv_prefix_and_use_serialized_path() {
    let registration =
        pa_ai::faux::register_faux_provider(pa_ai::faux::RegisterFauxProviderOptions {
            models: Some(vec![pa_ai::faux::FauxModelDefinition {
                id: "z-ai/glm-5.3".to_string(),
                name: Some("GLM 5.3".to_string()),
                reasoning: Some(true),
                input: Some(vec![pa_types::ai::ModelInput::Text]),
                cost: None,
                context_window: Some(128_000),
                max_tokens: Some(512),
            }]),
            ..Default::default()
        });
    let model = registration.get_model();
    assert!(crate::session_engine::compaction_exec::model_clears_thinking_on_user_turn(&model));
    let tmp = tempfile::tempdir().unwrap();
    let mut session = session_with_tool_turns(tmp.path());
    let captured: std::sync::Arc<std::sync::Mutex<Vec<pa_types::ai::Context>>> =
        std::sync::Arc::default();
    let rec = captured.clone();
    registration.set_responses(vec![pa_ai::faux::FauxResponseStep::Factory(
        std::sync::Arc::new(
            move |context: &pa_types::ai::Context,
                  _options: Option<&pa_ai::types::StreamOptions>,
                  _call: u64,
                  _model: &pa_types::ai::Model| {
                rec.lock().unwrap().push(context.clone());
                Ok(pa_ai::faux::faux_assistant_text_message(
                    "## Goal\nglm serialized summary",
                    pa_ai::faux::FauxAssistantMessageOptions::default(),
                ))
            },
        ),
    )]);

    let outcome = execute_compaction(
        &mut session,
        CompactOptions {
            model,
            api_key: None,
            custom_instructions: None,
            settings: super::super::compaction::CompactionSettings {
                keep_recent_tokens: 10,
                ..Default::default()
            },
            abort: None,
            harness_digest: None,
            auxiliary: None,
            summary_delta: None,
            summary_reset: None,
            semantic_edges: None,
            live_context: Some(live_ctx()),
        },
    )
    .await
    .unwrap();
    assert!(matches!(outcome, CompactOutcome::Ran(_)));
    let calls = captured.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0].system_prompt.as_deref(),
        Some(super::super::compaction_utils::SUMMARIZATION_SYSTEM_PROMPT)
    );
    assert!(calls[0].tools.is_none());
    assert_eq!(calls[0].messages.len(), 1);
    registration.unregister();
}

#[test]
fn cached_summary_reasoning_caps_reasoning_models_to_low() {
    use crate::session_engine::compaction_exec::{
        cached_summary_reasoning, model_clears_thinking_on_user_turn,
    };
    use pa_types::ai::{Model, ModelThinkingLevel};

    let mut deepseek_high_min: Model = serde_json::from_value(serde_json::json!({
        "id": "deepseek/deepseek-v4-pro",
        "name": "DeepSeek V4 Pro",
        "api": "openai-completions",
        "provider": "prime-inference",
        "baseUrl": "https://api.pinference.ai/api/v1",
        "reasoning": true,
        "thinkingLevelMap": {
            "off": null,
            "minimal": null,
            "low": null,
            "medium": null,
            "high": "high",
            "xhigh": "max"
        },
        "input": ["text"],
        "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0 },
        "contextWindow": 1_048_576,
        "maxTokens": 65_536
    }))
    .unwrap();
    assert_eq!(
        pa_types::ai::minimum_reasoning(&deepseek_high_min),
        Some(ModelThinkingLevel::High)
    );
    assert_eq!(
        cached_summary_reasoning(&deepseek_high_min),
        Some(ModelThinkingLevel::Low)
    );
    assert!(!model_clears_thinking_on_user_turn(&deepseek_high_min));

    deepseek_high_min.thinking_level_map = Some(pa_types::ai::thinking_level_map(&[
        (ModelThinkingLevel::Low, Some("low")),
        (ModelThinkingLevel::High, Some("high")),
    ]));
    assert_eq!(
        cached_summary_reasoning(&deepseek_high_min),
        Some(ModelThinkingLevel::Low)
    );

    deepseek_high_min.reasoning = false;
    deepseek_high_min.thinking_level_map = None;
    assert_eq!(cached_summary_reasoning(&deepseek_high_min), None);
}

#[tokio::test]
async fn failed_cached_attempt_with_partial_text_does_not_pollute_summary_delta_sink() {
    let registration = faux_registration();
    let model = registration.get_model();
    let tmp = tempfile::tempdir().unwrap();
    let mut session = session_with_tool_turns(tmp.path());

    // First response emits partial text AND a tool call (StopReason::ToolUse -> fallback).
    let partial_then_tool_use = AssistantMessage {
        content: vec![
            AssistantContentBlock::Text(TextContent {
                text: "STALE_FAILED_CACHED_TEXT".to_string(),
                text_signature: None,
                rest: serde_json::Map::default(),
            }),
            AssistantContentBlock::ToolCall(ToolCall {
                id: "bad_call".to_string(),
                name: "python_repl".to_string(),
                arguments: serde_json::Map::default(),
                thought_signature: None,
                rest: serde_json::Map::default(),
            }),
        ],
        api: "faux".to_string(),
        provider: "faux".to_string(),
        model: "compact-m".to_string(),
        response_model: None,
        response_id: None,
        diagnostics: None,
        usage: pa_types::ai::Usage::default(),
        stop_reason: StopReason::ToolUse,
        stop_reason_raw: None,
        error_message: None,
        timestamp: 0,
        rest: serde_json::Map::default(),
    };
    registration.set_responses(vec![
        pa_ai::faux::FauxResponseStep::Message(partial_then_tool_use),
        pa_ai::faux::FauxResponseStep::Message(pa_ai::faux::faux_assistant_text_message(
            "## Goal\nclean fallback summary",
            pa_ai::faux::FauxAssistantMessageOptions::default(),
        )),
    ]);

    let streamed = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let sink_buf = streamed.clone();
    let reset_buf = streamed.clone();
    let sink: crate::session_engine::compaction_exec::SummaryDeltaSink =
        std::sync::Arc::new(move |delta: &str| {
            sink_buf.lock().unwrap().push_str(delta);
        });
    let reset: crate::session_engine::compaction_exec::SummaryResetSink =
        std::sync::Arc::new(move || {
            reset_buf.lock().unwrap().clear();
        });

    let outcome = execute_compaction(
        &mut session,
        CompactOptions {
            model,
            api_key: None,
            custom_instructions: None,
            settings: super::super::compaction::CompactionSettings {
                keep_recent_tokens: 10,
                ..Default::default()
            },
            abort: None,
            harness_digest: None,
            auxiliary: None,
            summary_delta: Some(sink),
            summary_reset: Some(reset),
            semantic_edges: None,
            live_context: Some(live_ctx()),
        },
    )
    .await
    .unwrap();
    let CompactOutcome::Ran(run) = outcome else {
        panic!("expected Ran");
    };
    assert!(run.result.summary.contains("clean fallback summary"));
    assert!(!run.result.summary.contains("STALE_FAILED_CACHED_TEXT"));

    let streamed_text = streamed.lock().unwrap().clone();
    assert!(
        !streamed_text.contains("STALE_FAILED_CACHED_TEXT"),
        "stale cached deltas must be cleared before fallback: {streamed_text:?}"
    );
    assert!(
        streamed_text.contains("clean fallback summary"),
        "fallback summary must stream after reset: {streamed_text:?}"
    );
    registration.unregister();
}

#[tokio::test]
async fn blocked_images_are_replaced_with_placeholders_in_kv_prefix_compaction() {
    let registration = faux_registration();
    let model = registration.get_model();
    let tmp = tempfile::tempdir().unwrap();
    let mut session = SessionManager::in_memory(tmp.path());
    session
        .append_message(AgentMessage::User(UserMessage {
            content: UserContent::Blocks(vec![
                UserContentBlock::Text(TextContent {
                    text: "inspect screenshot".to_string(),
                    text_signature: None,
                    rest: serde_json::Map::default(),
                }),
                UserContentBlock::Image(pa_types::ai::ImageContent {
                    data: "c2VjcmV0LWltYWdl".to_string(),
                    mime_type: "image/png".to_string(),
                    rest: serde_json::Map::default(),
                }),
            ]),
            timestamp: 1,
            rest: serde_json::Map::default(),
        }))
        .unwrap();
    session
        .append_message(AgentMessage::Assistant(AssistantMessage {
            content: vec![AssistantContentBlock::ToolCall(ToolCall {
                id: "call_img".to_string(),
                name: "python_repl".to_string(),
                arguments: serde_json::Map::default(),
                thought_signature: None,
                rest: serde_json::Map::default(),
            })],
            api: "openai-completions".to_string(),
            provider: "faux".to_string(),
            model: "compact-m".to_string(),
            response_model: None,
            response_id: None,
            diagnostics: None,
            usage: pa_types::ai::Usage::default(),
            stop_reason: StopReason::ToolUse,
            stop_reason_raw: None,
            error_message: None,
            timestamp: 2,
            rest: serde_json::Map::default(),
        }))
        .unwrap();
    session
        .append_message(AgentMessage::ToolResult(ToolResultMessage {
            tool_call_id: "call_img".to_string(),
            tool_name: "python_repl".to_string(),
            content: vec![UserContentBlock::Image(pa_types::ai::ImageContent {
                data: "dG9vbC1zZWNyZXQ=".to_string(),
                mime_type: "image/png".to_string(),
                rest: serde_json::Map::default(),
            })],
            details: None,
            is_error: false,
            timestamp: 3,
            rest: serde_json::Map::default(),
        }))
        .unwrap();
    session
        .append_message(AgentMessage::Assistant(AssistantMessage {
            content: vec![AssistantContentBlock::Text(TextContent {
                text: "checked".to_string(),
                text_signature: None,
                rest: serde_json::Map::default(),
            })],
            api: "openai-completions".to_string(),
            provider: "faux".to_string(),
            model: "compact-m".to_string(),
            response_model: None,
            response_id: None,
            diagnostics: None,
            usage: pa_types::ai::Usage::default(),
            stop_reason: StopReason::Stop,
            stop_reason_raw: None,
            error_message: None,
            timestamp: 4,
            rest: serde_json::Map::default(),
        }))
        .unwrap();
    session
        .append_message(AgentMessage::User(UserMessage {
            content: UserContent::Text(
                "final user turn message with enough words to anchor cut".to_string(),
            ),
            timestamp: 5,
            rest: serde_json::Map::default(),
        }))
        .unwrap();
    session
        .append_message(AgentMessage::Assistant(AssistantMessage {
            content: vec![AssistantContentBlock::Text(TextContent {
                text: "ok".to_string(),
                text_signature: None,
                rest: serde_json::Map::default(),
            })],
            api: "openai-completions".to_string(),
            provider: "faux".to_string(),
            model: "compact-m".to_string(),
            response_model: None,
            response_id: None,
            diagnostics: None,
            usage: pa_types::ai::Usage::default(),
            stop_reason: StopReason::Stop,
            stop_reason_raw: None,
            error_message: None,
            timestamp: 6,
            rest: serde_json::Map::default(),
        }))
        .unwrap();

    let captured: std::sync::Arc<std::sync::Mutex<Vec<pa_types::ai::Context>>> =
        std::sync::Arc::default();
    let rec = captured.clone();
    registration.set_responses(vec![pa_ai::faux::FauxResponseStep::Factory(
        std::sync::Arc::new(
            move |context: &pa_types::ai::Context,
                  _options: Option<&pa_ai::types::StreamOptions>,
                  _call: u64,
                  _model: &pa_types::ai::Model| {
                rec.lock().unwrap().push(context.clone());
                Ok(pa_ai::faux::faux_assistant_text_message(
                    "## Goal
redacted summary",
                    pa_ai::faux::FauxAssistantMessageOptions::default(),
                ))
            },
        ),
    )]);

    let mut blocked_ctx = live_ctx();
    blocked_ctx.block_images = true;
    let outcome = execute_compaction(
        &mut session,
        CompactOptions {
            model,
            api_key: None,
            custom_instructions: None,
            settings: super::super::compaction::CompactionSettings {
                keep_recent_tokens: 10,
                ..Default::default()
            },
            abort: None,
            harness_digest: None,
            auxiliary: None,
            summary_delta: None,
            summary_reset: None,
            semantic_edges: None,
            live_context: Some(blocked_ctx),
        },
    )
    .await
    .unwrap();
    assert!(matches!(outcome, CompactOutcome::Ran(_)));

    let calls = captured.lock().unwrap();
    assert_eq!(calls.len(), 1);
    let wire_json = serde_json::to_string(&calls[0].messages).unwrap();
    assert!(!wire_json.contains("c2VjcmV0LWltYWdl"), "user image leaked");
    assert!(!wire_json.contains("dG9vbC1zZWNyZXQ="), "tool image leaked");
    assert!(wire_json.contains("Image reading is disabled."));
    registration.unregister();
}

#[tokio::test]
async fn cached_length_retry_failure_preserves_usage_in_fallback_compaction_result() {
    let registration = faux_registration();
    let model = registration.get_model();
    let tmp = tempfile::tempdir().unwrap();
    let mut session = session_with_tool_turns(tmp.path());

    let usage_of = |input: u64, output: u64| pa_types::ai::Usage {
        input,
        output,
        cache_read: 0,
        cache_write: 0,
        total_tokens: input + output,
        cost: pa_types::ai::UsageCost::default(),
    };
    let truncated_first = AssistantMessage {
        content: vec![AssistantContentBlock::Text(TextContent {
            text: "truncated first".to_string(),
            text_signature: None,
            rest: serde_json::Map::default(),
        })],
        api: "faux".to_string(),
        provider: "faux".to_string(),
        model: "compact-m".to_string(),
        response_model: None,
        response_id: None,
        diagnostics: None,
        usage: usage_of(500, 100),
        stop_reason: StopReason::Length,
        stop_reason_raw: None,
        error_message: None,
        timestamp: 0,
        rest: serde_json::Map::default(),
    };
    let failed_retry = AssistantMessage {
        content: Vec::new(),
        api: "faux".to_string(),
        provider: "faux".to_string(),
        model: "compact-m".to_string(),
        response_model: None,
        response_id: None,
        diagnostics: None,
        usage: usage_of(200, 20),
        stop_reason: StopReason::Error,
        stop_reason_raw: None,
        error_message: Some("retry failed".to_string()),
        timestamp: 0,
        rest: serde_json::Map::default(),
    };
    let fallback_ok = AssistantMessage {
        content: vec![AssistantContentBlock::Text(TextContent {
            text: "## Goal
fallback accounted"
                .to_string(),
            text_signature: None,
            rest: serde_json::Map::default(),
        })],
        api: "faux".to_string(),
        provider: "faux".to_string(),
        model: "compact-m".to_string(),
        response_model: None,
        response_id: None,
        diagnostics: None,
        usage: usage_of(300, 50),
        stop_reason: StopReason::Stop,
        stop_reason_raw: None,
        error_message: None,
        timestamp: 0,
        rest: serde_json::Map::default(),
    };
    registration.set_responses(vec![
        pa_ai::faux::FauxResponseStep::Message(truncated_first),
        pa_ai::faux::FauxResponseStep::Message(failed_retry),
        pa_ai::faux::FauxResponseStep::Message(fallback_ok),
    ]);

    let outcome = execute_compaction(
        &mut session,
        CompactOptions {
            model,
            api_key: None,
            custom_instructions: None,
            settings: super::super::compaction::CompactionSettings {
                keep_recent_tokens: 10,
                ..Default::default()
            },
            abort: None,
            harness_digest: None,
            auxiliary: None,
            summary_delta: None,
            summary_reset: None,
            semantic_edges: None,
            live_context: Some(live_ctx()),
        },
    )
    .await
    .unwrap();
    let CompactOutcome::Ran(run) = outcome else {
        panic!("expected Ran");
    };
    let total = run.result.usage.expect("committed usage");

    // Compare against a direct serialized fallback-only compaction on an identical session:
    // the fallback after cached Length + failed retry must include the prior calls' usage.
    let tmp_base = tempfile::tempdir().unwrap();
    let mut base_session = session_with_tool_turns(tmp_base.path());
    registration.set_responses(vec![pa_ai::faux::FauxResponseStep::Message(
        pa_ai::faux::faux_assistant_text_message(
            "## Goal\nfallback accounted",
            pa_ai::faux::FauxAssistantMessageOptions::default(),
        ),
    )]);
    let base_outcome = execute_compaction(
        &mut base_session,
        CompactOptions {
            model: registration.get_model(),
            api_key: None,
            custom_instructions: None,
            settings: super::super::compaction::CompactionSettings {
                keep_recent_tokens: 10,
                ..Default::default()
            },
            abort: None,
            harness_digest: None,
            auxiliary: None,
            summary_delta: None,
            summary_reset: None,
            semantic_edges: None,
            live_context: None,
        },
    )
    .await
    .unwrap();
    let CompactOutcome::Ran(base_run) = base_outcome else {
        panic!("expected baseline Ran");
    };
    let baseline = base_run.result.usage.expect("baseline usage");
    let prompt_tokens = |u: &pa_types::ai::Usage| u.input + u.cache_read + u.cache_write;
    assert!(
        prompt_tokens(&total) > prompt_tokens(&baseline) * 2,
        "expected cached first + retry + fallback prompt tokens > 2x baseline: total={total:?} baseline={baseline:?}"
    );
    assert!(
        total.output > baseline.output,
        "expected cached truncated first output included: total={total:?} baseline={baseline:?}"
    );
    assert_eq!(
        total.total_tokens,
        total.input + total.output + total.cache_read + total.cache_write
    );
    registration.unregister();
}
