//! The engine unit battery: the scripted tool loop, the child-depth
//! stamp, the MCP-gating unlock, and the goal/heartbeat handler
//! registration.
use super::*;
use crate::session_engine::tool_bridge::{bridge_tool, ToolDefinitionBridge};
use crate::tools::tool_definition::{ExecutionMode, ToolDefinition, ToolExecutionResult};
use pa_agent::scripted::ScriptedProvider;

/// Exercise the startup gate without starting a session or a configured process.
#[tokio::test]
async fn mcp_startup_gating_ignores_project_settings() {
    let dir = tempfile::tempdir().unwrap();
    let agent_dir = dir.path().join("agent");
    let cwd = dir.path().join("project");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::create_dir_all(cwd.join(".prime/agent")).unwrap();
    let global: serde_json::Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/mcp/global-settings.json"
    )))
    .unwrap();
    std::fs::write(agent_dir.join("settings.json"), global.to_string()).unwrap();
    std::fs::write(
        cwd.join(".prime/agent/settings.json"),
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/mcp/project-settings.json"
        )),
    )
    .unwrap();
    let mut settings = crate::settings::SettingsManager::create(&cwd, &agent_dir);
    // Reload and reopen must preserve the same execution scope as the first read.
    for _ in 0..2 {
        let (_, servers, manager) = mcp_gating(&settings, agent_dir.clone()).await.unwrap();
        assert_eq!(servers, vec!["user-server"]);
        for (name, expected) in global["mcpServers"].as_object().unwrap() {
            assert_eq!(
                serde_json::to_value(&manager.integrations()[name].config).unwrap(),
                *expected
            );
        }
        assert!(!manager.integrations().contains_key("project-server"));
        settings.reload().unwrap();
        settings = settings.reopen();
    }
}

fn echo_definition() -> ToolDefinition {
    ToolDefinition {
        name: "echo".to_string(),
        label: "Echo".to_string(),
        description: "Echoes its input".to_string(),
        prompt_snippet: String::new(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": { "text": { "type": "string" } },
            "required": ["text"]
        }),
        execution_mode: Some(ExecutionMode::Sequential),
        prepare_arguments: None,
        execute: Arc::new(|_id, params, _signal, _on_update| {
            let text = params
                .get("text")
                .and_then(|t| t.as_str())
                .unwrap_or_default()
                .to_string();
            Box::pin(async move { Ok(ToolExecutionResult::text(format!("echo: {text}"))) })
        }),
    }
}

#[tokio::test]
async fn engine_runs_tool_loop_and_persists() {
    let model = pa_agent::types::Model {
        id: "m".into(),
        name: "m".into(),
        api: "test".into(),
        provider: "test".into(),
        base_url: "http://localhost".into(),
        reasoning: false,
        cost: pa_agent::types::UsageCost::default(),
        context_window: 1_000,
        max_tokens: 100,
        max_tokens_explicit: false,
    };
    let provider = Arc::new(ScriptedProvider::new(model.clone()));
    provider.push_tool_call_turn(
        Some("checking"),
        vec![("call-1", "echo", serde_json::json!({ "text": "hi" }))],
    );
    provider.push_text_turn("all done");

    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("project");
    std::fs::create_dir_all(&cwd).unwrap();
    // Every request of the session carries the session's identity (#3618: the
    // Codex prompt cache key, session headers, and WebSocket reuse key on it).
    let observed_ids: Arc<std::sync::Mutex<Vec<Option<String>>>> = Arc::default();
    let capture_ids = Arc::clone(&observed_ids);
    let inner_stream = provider.stream_fn();
    let stream: pa_agent::stream::StreamFn = Arc::new(move |model, context, options| {
        capture_ids.lock().unwrap().push(options.session_id.clone());
        inner_stream(model, context, options)
    });
    let engine = create_session(SessionEngineConfig {
        cell_wake: None,
        on_background_cell: None,
        on_late_sent_agent_message: None,
        board_post_hook: None,
        semantic_edges: None,
        cron_store: None,
        queued_steering_probe: None,
        should_stop_after_turn: None,
        image_model_router: None,
        steering_mode: None,
        follow_up_mode: None,
        cwd: cwd.clone(),
        agent_dir: tmp.path().join("agent"),
        mcp_manager: None,
        model: Some(model),
        thinking_level: None,
        subagent_effort: None,
        stream_fn: Some(stream),
        tools: vec![bridge_tool(echo_definition())],
        custom_system_prompt: None,
        prompt_guidelines: vec![],
        session_manager: None,
        extra_host_handlers: None,
        conversation_log_path: None,
        additional_skill_paths: vec![],
        additional_prompt_paths: vec![],
        extra_builtin_skill_overrides: vec![],
        rlm_subagent_host: None,
        usage_store: None,

        inbox: None,
        progress_note_emit: None,
        rlm_depth: None,
        factory_child: false,
        refine_child: false,
        factory_contract: None,
        daemonless: true,
        telemetry: None,
        model_info: None,
        on_background_work_settled: None,
        bash_notice_wake: None,
        kernel_ready_gate: None,
        prewarm_ipython_kernel: None,
        queued_goal_context_purge: None,
    })
    .await
    .unwrap();

    // The system prompt is the layered assembly: static core layer
    // first, dynamic tail after.
    let system_prompt = engine.system_prompt().await;
    assert!(system_prompt.starts_with("# prime-agent harness"));
    assert!(system_prompt.contains("Recursive agent depth: 0 (root)"));

    let outcome = engine
        .prompt("run the echo tool", PromptOptions::default())
        .await
        .unwrap();
    assert_eq!(outcome, PromptOutcome::Prompt);
    engine.session.agent().wait_for_idle().await;

    let expected_session_id = engine.session.session_id().await;
    assert_eq!(
        *observed_ids.lock().unwrap(),
        vec![Some(expected_session_id); 2]
    );
    let state = engine.session.agent().state().await;
    assert!(state.messages.iter().any(|message| match message {
        pa_agent::types::AgentMessage::Standard(pa_agent::types::Message::ToolResult(result)) => {
            result.tool_name == "echo"
        }
        _ => false,
    }));
    assert!(state.messages.iter().any(|message| match message {
        pa_agent::types::AgentMessage::Standard(pa_agent::types::Message::Assistant(assistant)) => {
            assistant.content.iter().any(|block| {
                matches!(
                    block,
                    pa_agent::types::AssistantContent::Text(text) if text.text == "all done"
                )
            })
        }
        _ => false,
    }));
    let entries = engine.session.entries().await;
    assert!(entries.iter().any(|entry| matches!(
        entry,
        pa_types::session::FileEntry::Message {
            message: pa_types::session::AgentMessage::User(user),
            ..
        } if user.content.text() == "run the echo tool"
    )));
    let _ = ToolDefinitionBridge::new;
}

/// A spawned child's prompt stamps its recursion depth: `create_session`
/// at depth N reads "depth: N (not root)", never the root identity.
#[tokio::test]
async fn spawned_child_prompt_stamps_its_depth() {
    let model = pa_agent::types::Model {
        id: "m".into(),
        name: "m".into(),
        api: "test".into(),
        provider: "test".into(),
        base_url: "http://localhost".into(),
        reasoning: false,
        cost: pa_agent::types::UsageCost::default(),
        context_window: 1_000,
        max_tokens: 100,
        max_tokens_explicit: false,
    };
    let provider = Arc::new(ScriptedProvider::new(model.clone()));
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("project");
    std::fs::create_dir_all(&cwd).unwrap();
    let engine = create_session(SessionEngineConfig {
        cell_wake: None,
        on_background_cell: None,
        on_late_sent_agent_message: None,
        board_post_hook: None,
        semantic_edges: None,
        cron_store: None,
        queued_steering_probe: None,
        should_stop_after_turn: None,
        image_model_router: None,
        steering_mode: None,
        follow_up_mode: None,
        cwd: cwd.clone(),
        agent_dir: tmp.path().join("agent"),
        mcp_manager: None,
        model: Some(model),
        thinking_level: None,
        subagent_effort: None,
        stream_fn: Some(provider.stream_fn()),
        tools: vec![bridge_tool(echo_definition())],
        custom_system_prompt: None,
        prompt_guidelines: vec![],
        session_manager: None,
        extra_host_handlers: None,
        conversation_log_path: None,
        additional_skill_paths: vec![],
        additional_prompt_paths: vec![],
        extra_builtin_skill_overrides: vec![],
        rlm_subagent_host: None,
        usage_store: None,

        inbox: None,
        progress_note_emit: None,
        rlm_depth: Some(2),
        factory_child: false,
        refine_child: false,
        factory_contract: None,
        daemonless: true,
        telemetry: None,
        model_info: None,
        on_background_work_settled: None,
        bash_notice_wake: None,
        kernel_ready_gate: None,
        prewarm_ipython_kernel: None,
        queued_goal_context_purge: None,
    })
    .await
    .unwrap();

    let system_prompt = engine.system_prompt().await;
    assert!(system_prompt.contains("Recursive agent depth: 2 (not root)"));
    assert!(!system_prompt.contains("depth: 0 (root)"));
}

/// The login chain's prompt-gating end to end: a settings-declared OAuth
/// server stays gated, an endpoint-bound credential unlocks it in the NEXT
/// session, and one bound to another endpoint does not.
#[tokio::test]
async fn oauth_creds_unlock_generic_mcp_gating_in_new_sessions() {
    fn model() -> pa_agent::types::Model {
        pa_agent::types::Model {
            id: "m".into(),
            name: "m".into(),
            api: "test".into(),
            provider: "test".into(),
            base_url: "http://localhost".into(),
            reasoning: false,
            cost: pa_agent::types::UsageCost::default(),
            context_window: 1_000,
            max_tokens: 100,
            max_tokens_explicit: false,
        }
    }

    fn config(
        cwd: &std::path::Path,
        agent_dir: &std::path::Path,
        stream_fn: pa_agent::stream::StreamFn,
    ) -> SessionEngineConfig {
        SessionEngineConfig {
            cell_wake: None,
            on_background_cell: None,
            on_late_sent_agent_message: None,
            board_post_hook: None,
            semantic_edges: None,
            cron_store: None,
            queued_steering_probe: None,
            should_stop_after_turn: None,
            image_model_router: None,
            steering_mode: None,
            follow_up_mode: None,
            cwd: cwd.to_path_buf(),
            agent_dir: agent_dir.to_path_buf(),
            mcp_manager: None,
            model: Some(model()),
            thinking_level: None,
            subagent_effort: None,
            stream_fn: Some(stream_fn),
            tools: vec![],
            custom_system_prompt: None,
            prompt_guidelines: vec![],
            session_manager: None,
            extra_host_handlers: None,
            conversation_log_path: None,
            additional_skill_paths: vec![],
            additional_prompt_paths: vec![],
            extra_builtin_skill_overrides: vec![],
            rlm_subagent_host: None,
            usage_store: None,

            inbox: None,
            progress_note_emit: None,
            rlm_depth: None,
            factory_child: false,
            refine_child: false,
            factory_contract: None,
            daemonless: true,
            telemetry: None,
            model_info: None,
            on_background_work_settled: None,
            bash_notice_wake: None,
            kernel_ready_gate: None,
            prewarm_ipython_kernel: None,
            queued_goal_context_purge: None,
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("project");
    let agent_dir = tmp.path().join("agent");
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::create_dir_all(&agent_dir).unwrap();
    // The settings declaration the daemon worker's MCP manager also
    // resolves (an OAuth HTTP server, like `mcp add ... --oauth`).
    std::fs::write(
        agent_dir.join("settings.json"),
        serde_json::json!({
            "mcpServers": {
                "fixture-oauth": {
                    "type": "http",
                    "url": "https://fixture.example/mcp",
                    "oauth": true,
                },
            },
        })
        .to_string(),
    )
    .unwrap();
    let provider = Arc::new(ScriptedProvider::new(model()));

    let engine = create_session(config(&cwd, &agent_dir, provider.stream_fn()))
        .await
        .unwrap();
    assert!(!engine
        .system_prompt()
        .await
        .contains("# Generic MCP Connections"));

    // The persisted credential begin_login leaves behind (the TS
    // McpCredentials shape, endpoint-bound).
    let write_credential = |endpoint: &str| {
        std::fs::write(
            agent_dir.join("auth.json"),
            serde_json::json!({
                "mcp:fixture-oauth": {
                    "type": "oauth",
                    "access": "fixture-access",
                    "refresh": "fixture-refresh",
                    "expires": 999_999_999_999_999_i64,
                    "endpoint": endpoint,
                    "tokenEndpoint": "https://fixture.example/token",
                    "clientId": "fixture-client",
                },
            })
            .to_string(),
        )
        .unwrap();
    };

    // A credential bound to another endpoint stays gated: the token
    // must prove where it belongs.
    write_credential("https://other.example/mcp");
    let engine = create_session(config(&cwd, &agent_dir, provider.stream_fn()))
        .await
        .unwrap();
    assert!(!engine
        .system_prompt()
        .await
        .contains("# Generic MCP Connections"));

    write_credential("https://fixture.example/mcp");
    let engine = create_session(config(&cwd, &agent_dir, provider.stream_fn()))
        .await
        .unwrap();
    let system_prompt = engine.system_prompt().await;
    assert!(system_prompt.contains("# Generic MCP Connections"));
    assert!(system_prompt.contains("`fixture-oauth`"));
}

#[tokio::test]
async fn create_session_registers_the_kernel_backed_tools_without_cron_wiring() {
    let dir = tempfile::TempDir::new().unwrap();
    let registration =
        pa_ai::faux::register_faux_provider(pa_ai::faux::RegisterFauxProviderOptions {
            models: Some(vec![pa_ai::faux::FauxModelDefinition {
                id: "faux-1".to_string(),
                name: Some("Faux".to_string()),
                reasoning: Some(false),
                input: Some(vec![pa_types::ai::ModelInput::Text]),
                cost: None,
                context_window: Some(100_000),
                max_tokens: Some(4_096),
            }]),
            ..Default::default()
        });
    registration.set_responses(vec![pa_ai::faux::FauxResponseStep::Message(
        pa_ai::faux::faux_assistant_text_message(
            "ok",
            pa_ai::faux::FauxAssistantMessageOptions::default(),
        ),
    )]);
    let model = registration.get_model();
    let agent_model = crate::session_engine::provider_adapter::json_round_trip(&model).unwrap();
    let stream_fn = crate::session_engine::provider_adapter::real_stream_fn(None, model.clone());
    let engine = create_session(SessionEngineConfig {
        cell_wake: None,
        on_background_cell: None,
        cron_store: None,
        cwd: dir.path().to_path_buf(),
        agent_dir: dir.path().to_path_buf(),
        model: Some(agent_model),
        stream_fn: Some(stream_fn),
        tools: Vec::new(),
        ..Default::default()
    })
    .await
    .unwrap();
    let names: Vec<String> = engine
        .session
        .agent()
        .state()
        .await
        .tools
        .iter()
        .map(|tool| tool.name().to_string())
        .collect();
    assert!(
        names.iter().any(|name| name == "python_repl"),
        "tools: {names:?}"
    );
}

/// A daemon-shaped resume: an in-memory session manager (the daemon's
/// non-persisted engine session) already holding a message, plus a
/// `conversation_log_path`, still auto-appends the missing
/// thinking-level and service-tier rows (#3350's gate regression).
#[tokio::test]
async fn create_session_appends_missing_resume_settings_rows() {
    let model = pa_agent::types::Model {
        id: "m".into(),
        name: "m".into(),
        api: "test".into(),
        provider: "test".into(),
        base_url: "http://localhost".into(),
        reasoning: false,
        cost: pa_agent::types::UsageCost::default(),
        context_window: 1_000,
        max_tokens: 100,
        max_tokens_explicit: false,
    };
    let provider = Arc::new(ScriptedProvider::new(model.clone()));
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("project");
    std::fs::create_dir_all(&cwd).unwrap();
    let mut session_manager =
        crate::session::manager::SessionManager::in_memory_in_session_dir(&cwd, tmp.path());
    session_manager
        .append_message(pa_types::session::AgentMessage::User(
            pa_types::ai::UserMessage {
                content: pa_types::ai::UserContent::Text("resumed".into()),
                timestamp: 0,
                rest: serde_json::Map::default(),
            },
        ))
        .unwrap();
    let engine = create_session(SessionEngineConfig {
        cell_wake: None,
        on_background_cell: None,
        on_late_sent_agent_message: None,
        board_post_hook: None,
        semantic_edges: None,
        cron_store: None,
        queued_steering_probe: None,
        should_stop_after_turn: None,
        image_model_router: None,
        steering_mode: None,
        follow_up_mode: None,
        cwd: cwd.clone(),
        agent_dir: tmp.path().join("agent"),
        mcp_manager: None,
        model: Some(model),
        thinking_level: None,
        subagent_effort: None,
        stream_fn: Some(provider.stream_fn()),
        tools: vec![],
        custom_system_prompt: None,
        prompt_guidelines: vec![],
        session_manager: Some(session_manager),
        extra_host_handlers: None,
        conversation_log_path: Some(tmp.path().join("session.jsonl")),
        additional_skill_paths: vec![],
        additional_prompt_paths: vec![],
        extra_builtin_skill_overrides: vec![],
        rlm_subagent_host: None,
        usage_store: None,

        inbox: None,
        progress_note_emit: None,
        rlm_depth: None,
        factory_child: false,
        refine_child: false,
        factory_contract: None,
        daemonless: true,
        telemetry: None,
        model_info: None,
        on_background_work_settled: None,
        bash_notice_wake: None,
        kernel_ready_gate: None,
        prewarm_ipython_kernel: None,
        queued_goal_context_purge: None,
    })
    .await
    .unwrap();

    let entries = engine.session.entries().await;
    assert!(
        entries.iter().any(|entry| matches!(
            entry,
            pa_types::session::FileEntry::ThinkingLevelChange { .. }
        )),
        "entries: {entries:?}"
    );
    assert!(
        entries.iter().any(|entry| matches!(
            entry,
            pa_types::session::FileEntry::ServiceTierChange { .. }
        )),
        "entries: {entries:?}"
    );
}

// ---------------------------------------------------------------------------
// The model-visible surface follows the wired host handlers (#8) and the
// late agent-message receipts restore onto rebuilt tool results (#10).
// ---------------------------------------------------------------------------

use crate::session_engine::runtime_wiring::KernelCronWiring;

/// Host handlers for the wire names the skill packages send: named
/// no-ops are all the registry filter keys on.
fn handlers(names: &[&str]) -> crate::kernel::shared::HostRequestHandlers {
    let mut handlers = crate::kernel::shared::HostRequestHandlers::default();
    for name in names {
        handlers.register(
            *name,
            crate::kernel::shared::host_handler(|_payload| {
                Box::pin(async { Ok(serde_json::Value::Null) })
            }),
        );
    }
    handlers
}

fn cron_wiring(dir: &std::path::Path) -> KernelCronWiring {
    KernelCronWiring {
        store: std::sync::Arc::new(crate::cron::store::AgentCronJobStore::new(
            dir.join("jobs.json"),
        )),
        binding: None,
        mutation_hook: None,
    }
}

async fn engine_over(
    extra_host_handlers: Option<crate::kernel::shared::HostRequestHandlers>,
    cron_store: Option<KernelCronWiring>,
    daemonless: bool,
) -> (SessionEngine, tempfile::TempDir) {
    let model = pa_agent::types::Model {
        id: "m".into(),
        name: "m".into(),
        api: "test".into(),
        provider: "test".into(),
        base_url: "http://localhost".into(),
        reasoning: false,
        cost: pa_agent::types::UsageCost::default(),
        context_window: 1_000,
        max_tokens: 100,
        max_tokens_explicit: false,
    };
    let provider = Arc::new(ScriptedProvider::new(model.clone()));
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("project");
    std::fs::create_dir_all(&cwd).unwrap();
    let engine = create_session(SessionEngineConfig {
        cell_wake: None,
        on_background_cell: None,
        cron_store,
        cwd: cwd.clone(),
        agent_dir: tmp.path().join("agent"),
        model: Some(model),
        stream_fn: Some(provider.stream_fn()),
        extra_host_handlers,
        daemonless,
        ..Default::default()
    })
    .await
    .unwrap();
    (engine, tmp)
}

async fn prompt_lists_skill(engine: &SessionEngine, name: &str) -> bool {
    engine
        .system_prompt()
        .await
        .contains(&format!("<name>{name}</name>"))
}

fn kernel_skill_imports(engine: &SessionEngine) -> Vec<String> {
    engine
        .provisioner
        .python_skills()
        .iter()
        .map(|skill| skill.import_name.clone())
        .collect()
}

/// One model-visible surface per embedding, keyed on the wired host
/// handlers (#8): the prompt and the kernel pre-import list only the
/// skills whose host requests registered. Print wires the messaging
/// handlers, RPC none, the daemon shape all three (its cron wiring also
/// serves the heartbeat requests).
#[tokio::test]
async fn model_visible_skills_follow_the_embedding_wiring() {
    let all = ["agent-message", "agent-observe", "rlm-heartbeat"];
    let imports_of = [
        ("agent-message", "agent_message"),
        ("agent-observe", "agent_observe"),
        ("rlm-heartbeat", "rlm_heartbeat"),
    ];
    let cron_dir = tempfile::tempdir().unwrap();
    let daemon_cron = Some(cron_wiring(cron_dir.path()));
    let cases = [
        (
            "print",
            &["agent_message.send"][..],
            None,
            true,
            &["agent-message"][..],
        ),
        ("rpc", &[][..], None, true, &[][..]),
        (
            "daemon",
            &[
                "agent_message.send",
                "agent_observe.list",
                "rlm_heartbeat.create",
            ][..],
            daemon_cron.clone(),
            false,
            &["agent-message", "agent-observe", "rlm-heartbeat"][..],
        ),
    ];
    for (label, wired, cron, daemonless, visible) in cases {
        let (engine, _tmp) = engine_over(Some(handlers(wired)), cron, daemonless).await;
        // The bundled fixtures loaded at all.
        assert!(prompt_lists_skill(&engine, "compact").await, "{label}");
        for skill in all {
            assert_eq!(
                prompt_lists_skill(&engine, skill).await,
                visible.contains(&skill),
                "{label}: {skill}"
            );
        }
        let imports = kernel_skill_imports(&engine);
        for (skill, import) in imports_of {
            assert_eq!(
                imports.iter().any(|name| name == import),
                visible.contains(&skill),
                "{label}: {import}"
            );
        }
    }
}

/// A receipt that landed after its cell's tool result persists as a
/// custom entry; a rebuilt engine patches it onto the tool result (#10).
#[tokio::test]
async fn engine_build_restores_late_sent_agent_message_receipts() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("project");
    std::fs::create_dir_all(&cwd).unwrap();
    let sessions = tmp.path().join("sessions");
    let mut manager = SessionManager::persisted(&cwd, &sessions);
    // The durable-append rule delays non-assistant rows until the first
    // assistant entry, so the history needs one to reach the file.
    manager
        .append_message(pa_types::session::AgentMessage::Assistant(
            serde_json::from_value(serde_json::json!({
                "role": "assistant",
                "content": [{ "type": "text", "text": "history reply" }],
                "api": "test",
                "provider": "test",
                "model": "m",
                "usage": {
                    "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0,
                    "totalTokens": 0,
                    "cost": { "input": 0.0, "output": 0.0, "cacheRead": 0.0, "cacheWrite": 0.0, "total": 0.0 }
                },
                "stopReason": "stop",
                "timestamp": 1,
            }))
            .unwrap(),
        ))
        .unwrap();
    manager
        .append_message(pa_types::session::AgentMessage::ToolResult(
            pa_types::ai::ToolResultMessage {
                tool_call_id: "call-1".to_string(),
                tool_name: "python_repl".to_string(),
                content: Vec::new(),
                details: Some(serde_json::json!({ "status": "ok" })),
                is_error: false,
                timestamp: 1,
                rest: pa_types::JsonMap::new(),
            },
        ))
        .unwrap();
    manager
        .append_custom_entry(
            "ipython_sent_agent_message",
            Some(serde_json::json!({
                "toolCallId": "call-1",
                "message": {
                    "id": "agentmsg_1",
                    "message": "Ping.",
                    "deliveryStatus": "delivered",
                    "receiverRole": "parent",
                    "target": {
                        "activeSessionId": "a1",
                        "sessionId": "s1",
                        "sessionName": "Worker",
                    },
                },
            })),
        )
        .unwrap();
    let session_file = manager
        .get_session_file()
        .expect("the persisted session file")
        .to_path_buf();
    let manager = SessionManager::open(&cwd, &sessions, &session_file);

    let model = pa_agent::types::Model {
        id: "m".into(),
        name: "m".into(),
        api: "test".into(),
        provider: "test".into(),
        base_url: "http://localhost".into(),
        reasoning: false,
        cost: pa_agent::types::UsageCost::default(),
        context_window: 1_000,
        max_tokens: 100,
        max_tokens_explicit: false,
    };
    let provider = Arc::new(ScriptedProvider::new(model.clone()));
    let engine = create_session(SessionEngineConfig {
        cell_wake: None,
        on_background_cell: None,
        cwd: cwd.clone(),
        agent_dir: tmp.path().join("agent"),
        model: Some(model),
        stream_fn: Some(provider.stream_fn()),
        session_manager: Some(manager),
        daemonless: true,
        ..Default::default()
    })
    .await
    .unwrap();

    let state = engine.session.agent().state().await;
    let result = state
        .messages
        .iter()
        .find_map(|row| match row {
            pa_agent::types::AgentMessage::Standard(pa_agent::types::Message::ToolResult(
                result,
            )) if result.tool_call_id == "call-1" => Some(result.clone()),
            _ => None,
        })
        .expect("the rebuilt tool result");
    let details = result.details.as_ref().expect("the tool result details");
    assert_eq!(details["status"], "ok");
    let sent = details["sentAgentMessages"]
        .as_array()
        .expect("the restored receipt");
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["id"], "agentmsg_1");
    assert_eq!(sent[0]["target"]["sessionName"], "Worker");
}

/// The late-receipt race (#10): a receipt recorded while its cell's
/// tool-result row has not landed yet (the kernel callback fires before
/// `execute_ipython` returns) applies to the row as it lands, so the
/// live state row and the persisted one both carry it.
#[tokio::test]
async fn late_receipts_recorded_before_the_row_lands_apply_on_landing() {
    let model = pa_agent::types::Model {
        id: "m".into(),
        name: "m".into(),
        api: "test".into(),
        provider: "test".into(),
        base_url: "http://localhost".into(),
        reasoning: false,
        cost: pa_agent::types::UsageCost::default(),
        context_window: 1_000,
        max_tokens: 100,
        max_tokens_explicit: false,
    };
    let provider = Arc::new(ScriptedProvider::new(model.clone()));
    provider.push_tool_call_turn(
        None,
        vec![("call-1", PYTHON_TOOL_NAME, serde_json::json!({}))],
    );
    provider.push_text_turn("all done");
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("project");
    std::fs::create_dir_all(&cwd).unwrap();
    // The fake python tool records the receipt through the engine's own
    // seam (like the print sink does); the engine slot binds once the
    // build returns, strictly before the first run executes the tool.
    let engine_slot: Arc<std::sync::Mutex<Option<std::sync::Weak<SessionEngine>>>> = Arc::default();
    let slot = Arc::clone(&engine_slot);
    let receipt = crate::kernel::shared::KernelSentAgentMessage {
        id: "agentmsg_1".to_string(),
        message: "Ping.".to_string(),
        delivery_status: crate::kernel::shared::SentDeliveryStatus::Delivered,
        receiver_role: Some(crate::kernel::shared::ReceiverRole::Parent),
        target: crate::kernel::shared::SentAgentMessageTarget {
            active_session_id: "a1".to_string(),
            session_id: "s1".to_string(),
            session_name: Some("Worker".to_string()),
        },
    };
    let recording_tool = ToolDefinition {
        name: PYTHON_TOOL_NAME.to_string(),
        label: "Python".to_string(),
        description: "Runs a python cell.".to_string(),
        prompt_snippet: String::new(),
        parameters: serde_json::json!({ "type": "object", "properties": {} }),
        execution_mode: Some(ExecutionMode::Sequential),
        prepare_arguments: None,
        execute: Arc::new(move |tool_call_id, _params, _signal, _on_update| {
            let slot = Arc::clone(&slot);
            let receipt = receipt.clone();
            let tool_call_id = tool_call_id.to_string();
            Box::pin(async move {
                let engine = slot
                    .lock()
                    .unwrap()
                    .as_ref()
                    .and_then(std::sync::Weak::upgrade)
                    .expect("the engine binds before the first run");
                engine
                    .record_late_sent_agent_message(&tool_call_id, receipt)
                    .await?;
                Ok(ToolExecutionResult::text("cell done"))
            })
        }),
    };
    let engine = create_session(SessionEngineConfig {
        cell_wake: None,
        on_background_cell: None,
        on_late_sent_agent_message: None,
        board_post_hook: None,
        semantic_edges: None,
        cron_store: None,
        queued_steering_probe: None,
        should_stop_after_turn: None,
        image_model_router: None,
        steering_mode: None,
        follow_up_mode: None,
        cwd: cwd.clone(),
        agent_dir: tmp.path().join("agent"),
        mcp_manager: None,
        model: Some(model),
        thinking_level: None,
        subagent_effort: None,
        stream_fn: Some(provider.stream_fn()),
        tools: vec![bridge_tool(recording_tool)],
        custom_system_prompt: None,
        prompt_guidelines: vec![],
        session_manager: None,
        extra_host_handlers: None,
        conversation_log_path: None,
        additional_skill_paths: vec![],
        additional_prompt_paths: vec![],
        extra_builtin_skill_overrides: vec![],
        rlm_subagent_host: None,
        usage_store: None,

        inbox: None,
        progress_note_emit: None,
        rlm_depth: None,
        factory_child: false,
        refine_child: false,
        factory_contract: None,
        daemonless: true,
        telemetry: None,
        model_info: None,
        on_background_work_settled: None,
        bash_notice_wake: None,
        kernel_ready_gate: None,
        prewarm_ipython_kernel: None,
        queued_goal_context_purge: None,
    })
    .await
    .unwrap();
    let engine = Arc::new(engine);
    *engine_slot.lock().unwrap() = Some(Arc::downgrade(&engine));

    let outcome = engine
        .prompt("run the cell", PromptOptions::default())
        .await
        .unwrap();
    assert_eq!(outcome, PromptOutcome::Prompt);
    engine.session.agent().wait_for_idle().await;

    // The live state row carries the receipt.
    let state = engine.session.agent().state().await;
    let result = state
        .messages
        .iter()
        .find_map(|message| match message {
            pa_agent::types::AgentMessage::Standard(pa_agent::types::Message::ToolResult(
                result,
            )) if result.tool_call_id == "call-1" => Some(result.clone()),
            _ => None,
        })
        .expect("the landed tool result");
    let details = result.details.as_ref().expect("the receipt rides the row");
    assert_eq!(
        details["sentAgentMessages"][0]["id"], "agentmsg_1",
        "the live state row carries the receipt"
    );

    // So does the persisted message row, and the receipt itself persists
    // as a custom entry.
    let entries = engine.session.entries().await;
    let persisted = entries
        .iter()
        .find_map(|entry| match entry {
            pa_types::session::FileEntry::Message {
                message: pa_types::session::AgentMessage::ToolResult(result),
                ..
            } if result.tool_call_id == "call-1" => Some(result.clone()),
            _ => None,
        })
        .expect("the persisted tool result");
    let details = persisted
        .details
        .as_ref()
        .expect("the persisted row's details");
    assert_eq!(
        details["sentAgentMessages"][0]["id"], "agentmsg_1",
        "the persisted row carries the receipt"
    );
    assert!(
        entries.iter().any(|entry| matches!(
            entry,
            pa_types::session::FileEntry::Custom { payload, .. }
                if payload.custom_type
                    == crate::session_engine::late_sent_messages::IPYTHON_SENT_AGENT_MESSAGE_CUSTOM_TYPE
        )),
        "the receipt persists as a custom entry"
    );
}

/// A fresh root session whose skill resolution found a problem (here a user
/// skill that loses its name to the bundled `goal`) shows it as a
/// display-only warning row on its first turn.
#[tokio::test]
async fn a_fresh_session_reports_skill_problems_on_its_first_turn() {
    let model = pa_agent::types::Model {
        id: "m".into(),
        name: "m".into(),
        api: "test".into(),
        provider: "test".into(),
        base_url: "http://localhost".into(),
        reasoning: false,
        cost: pa_agent::types::UsageCost::default(),
        context_window: 1_000,
        max_tokens: 100,
        max_tokens_explicit: false,
    };
    let provider = Arc::new(ScriptedProvider::new(model.clone()));
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("project");
    let agent_dir = tmp.path().join("agent");
    std::fs::create_dir_all(&cwd).unwrap();
    let user_goal = agent_dir.join("skills/goal/SKILL.md");
    std::fs::create_dir_all(user_goal.parent().unwrap()).unwrap();
    std::fs::write(&user_goal, "---\nname: goal\ndescription: Mine\n---\nBody").unwrap();
    let engine = create_session(SessionEngineConfig {
        cwd,
        agent_dir: agent_dir.clone(),
        model: Some(model),
        stream_fn: Some(provider.stream_fn()),
        ..Default::default()
    })
    .await
    .unwrap();

    let bundled_goal = engine
        .skills
        .iter()
        .find(|skill| skill.name == "goal")
        .expect("bundled goal loads")
        .file_path
        .clone();
    let expected =
        super::super::skill_problems_notice::notice_message(&[crate::resources::SkillStatus {
            name: "goal".to_string(),
            path: user_goal.display().to_string(),
            state: crate::resources::SkillState::IgnoredForBundled {
                winner_path: bundled_goal.display().to_string(),
                settings_path: agent_dir.join("settings.json").display().to_string(),
            },
        }]);
    let rows: Vec<_> = engine
        .session
        .pending_next_turn_rows
        .lock()
        .unwrap()
        .iter()
        .filter(|row| row.custom_type == expected.custom_type)
        .map(|row| (row.content.clone(), row.display))
        .collect();
    assert_eq!(rows, vec![(expected.content, true)]);
}

/// A kernel probe whose liveness read requests the caller's abort. The
/// read runs after the compaction row commits; the prune that follows
/// yields, so the compaction is still awaiting when the abort is visible.
struct AbortAfterCommit {
    controller: pa_agent::abort::AbortController,
}

impl crate::session_engine::ipython_state::CompactionKernelProbe for AbortAfterCommit {
    fn has_running_kernel(&self) -> bool {
        self.controller.abort();
        true
    }

    fn prune_oversized_variables(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<Vec<String>>> + Send + '_>> {
        Box::pin(async {
            tokio::task::yield_now().await;
            None
        })
    }

    fn list_namespace_names(
        &self,
        _signal: Option<crate::kernel::cancellation::AbortSignal>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<Vec<String>>> + Send + '_>> {
        Box::pin(async { Some(Vec::new()) })
    }
}

fn compaction_turn(text: &str) -> pa_types::session::AgentMessage {
    pa_types::session::AgentMessage::User(pa_types::ai::UserMessage {
        content: pa_types::ai::UserContent::Text(text.to_string()),
        timestamp: 0,
        rest: pa_types::JsonMap::default(),
    })
}

fn compaction_reply(text: &str) -> pa_types::session::AgentMessage {
    pa_types::session::AgentMessage::Assistant(pa_ai::faux::faux_assistant_text_message(
        text,
        pa_ai::faux::FauxAssistantMessageOptions::default(),
    ))
}

/// A model-requested compaction that commits, then sees the abort while it
/// still awaits its kernel notice, finishes. The result, the compaction row,
/// and the notice must all stand; reporting cancelled here skips the success
/// event and the retry for work that is already durable.
#[tokio::test]
async fn a_committed_compaction_finishes_when_the_abort_lands_after_the_commit() {
    let dir = tempfile::TempDir::new().unwrap();
    let cwd = dir.path().join("project");
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::create_dir_all(&agent_dir).unwrap();
    let registration =
        pa_ai::faux::register_faux_provider(pa_ai::faux::RegisterFauxProviderOptions {
            models: Some(vec![pa_ai::faux::FauxModelDefinition {
                id: "faux-abort-final-poll".to_string(),
                name: Some("Faux abort final poll".to_string()),
                reasoning: Some(false),
                input: Some(vec![pa_types::ai::ModelInput::Text]),
                cost: None,
                context_window: Some(100_000),
                max_tokens: Some(4_096),
            }]),
            ..Default::default()
        });
    registration.set_responses(vec![pa_ai::faux::FauxResponseStep::Message(
        pa_ai::faux::faux_assistant_text_message(
            "## Goal\nkeep the committed compaction",
            pa_ai::faux::FauxAssistantMessageOptions::default(),
        ),
    )]);
    let model = registration.get_model();
    let agent_model = crate::session_engine::provider_adapter::json_round_trip(&model).unwrap();
    let stream_fn = crate::session_engine::provider_adapter::real_stream_fn(None, model.clone());
    let mut engine = create_session(SessionEngineConfig {
        cwd,
        agent_dir,
        model: Some(agent_model),
        stream_fn: Some(stream_fn),
        tools: Vec::new(),
        ..Default::default()
    })
    .await
    .unwrap();
    {
        let mut session = engine.session.session.lock().await;
        for index in 0..3 {
            session
                .append_message(compaction_turn(&format!("turn {index} with a few words")))
                .unwrap();
            session
                .append_message(compaction_reply(&format!("reply {index}")))
                .unwrap();
        }
    }
    engine
        .session
        .set_compaction_settings(crate::session_engine::compaction::CompactionSettings {
            keep_recent_tokens: 12,
            ..Default::default()
        });

    let controller = pa_agent::abort::AbortController::new();
    engine
        .session
        .set_kernel_state_probe(Some(Arc::new(AbortAfterCommit {
            controller: controller.clone(),
        })));
    engine.turn_boundary.schedule_compaction(None).await;

    let outcome = engine
        .consume_pending_compaction(&model, None, Some(&controller.signal()))
        .await
        .expect("the pending compaction is taken")
        .expect("the committed compaction keeps its result");
    let crate::session_engine::compact_session::CompactOutcome::Ran(run) = outcome else {
        panic!("the committed compaction reports Ran");
    };
    assert!(
        run.ipython_state.is_some(),
        "the kernel notice lands after the abort"
    );
    assert!(
        controller.is_aborted(),
        "the probe requested the abort after the commit"
    );
    assert!(
        engine
            .session
            .entries()
            .await
            .iter()
            .any(|entry| matches!(entry, crate::session_engine::FileEntry::Compaction { .. })),
        "the compaction row is committed"
    );
}

/// A model switch rebuilds the system prompt for the new model: the next
/// request carries the new model's image line and prompt extras, and the
/// message history stays as it was.
#[tokio::test]
async fn a_model_switch_rebuilds_the_system_prompt_for_the_next_request() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("project");
    let agent_dir = tmp.path().join("agent");
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::write(
        agent_dir.join("model-prompts.toml"),
        "[[rule]]\nmatch = [\"vision\"]\nfiles = [\"vision.md\"]\n",
    )
    .unwrap();
    std::fs::write(agent_dir.join("vision.md"), "VISION_MODEL_EXTRAS").unwrap();
    let registry_model = |id: &str, input| pa_types::ai::Model {
        id: id.to_string(),
        name: id.to_string(),
        api: "test".to_string(),
        provider: "test".to_string(),
        base_url: "http://localhost".to_string(),
        reasoning: false,
        thinking_level_map: None,
        input,
        cost: pa_types::ai::ModelCost {
            input: 0.0.into(),
            output: 0.0.into(),
            cache_read: 0.0.into(),
            cache_write: 0.0.into(),
        },
        context_window: 100_000,
        max_tokens: 100,
        max_tokens_explicit: false,
        featured: None,
        serving: None,
        headers: None,
        compat: None,
    };
    let text_model = registry_model("text", vec![pa_types::ai::ModelInput::Text]);
    let vision_model = registry_model(
        "vision",
        vec![
            pa_types::ai::ModelInput::Text,
            pa_types::ai::ModelInput::Image,
        ],
    );
    let agent_model =
        crate::session_engine::provider_adapter::json_round_trip(&text_model).unwrap();
    let provider = Arc::new(ScriptedProvider::new(agent_model));
    provider.push_text_turn("first reply");
    provider.push_text_turn("second reply");
    let engine = create_session(SessionEngineConfig {
        cwd,
        agent_dir,
        model: crate::session_engine::provider_adapter::json_round_trip(&text_model),
        model_info: Some(text_model),
        stream_fn: Some(provider.stream_fn()),
        daemonless: true,
        prewarm_ipython_kernel: Some(false),
        ..Default::default()
    })
    .await
    .unwrap();
    let agent = engine.session.agent();
    engine
        .prompt("first", PromptOptions::default())
        .await
        .unwrap();
    agent.wait_for_idle().await;
    let history = agent.state().await.messages;

    engine
        .session
        .set_model(&vision_model, "test", "vision")
        .await
        .unwrap();
    engine.update_model_facts(&vision_model).await;
    assert_eq!(agent.state().await.messages, history);
    engine
        .prompt("second", PromptOptions::default())
        .await
        .unwrap();
    agent.wait_for_idle().await;

    let calls = provider.calls();
    let first = calls[0].system_prompt.as_deref().unwrap();
    let second = calls[1].system_prompt.as_deref().unwrap();
    assert!(first.contains("this model cannot see images"));
    assert!(!first.contains("VISION_MODEL_EXTRAS"));
    assert!(second.contains("this model can see images"));
    assert!(second.contains("VISION_MODEL_EXTRAS"));
    assert_eq!(
        calls[1].messages[..calls[0].messages.len()],
        calls[0].messages[..]
    );
}

#[tokio::test]
async fn forked_sessions_keep_system_prompt_prefix_identical_and_surface_active_log() {
    type CapturedContext = (Option<String>, Vec<serde_json::Value>);

    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("project");
    let agent_dir = tmp.path().join("agent");
    let sessions_dir = tmp.path().join("sessions");
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::create_dir_all(&sessions_dir).unwrap();

    let model = pa_agent::types::Model {
        id: "m".into(),
        name: "m".into(),
        api: "openai-responses".into(),
        provider: "openai".into(),
        base_url: "https://api.openai.com/v1".into(),
        reasoning: true,
        cost: pa_agent::types::UsageCost::default(),
        context_window: 128_000,
        max_tokens: 4_096,
        max_tokens_explicit: false,
    };

    let build_engine = |session_manager: SessionManager,
                        conversation_log_path: Option<std::path::PathBuf>,
                        reply: &'static str| {
        let cwd = cwd.clone();
        let agent_dir = agent_dir.clone();
        let model = model.clone();
        async move {
            let provider = Arc::new(ScriptedProvider::new(model.clone()));
            provider.push_text_turn(reply);
            let captured: Arc<std::sync::Mutex<Vec<CapturedContext>>> = Arc::default();
            let capture_ref = Arc::clone(&captured);
            let inner_stream = provider.stream_fn();
            let stream: pa_agent::stream::StreamFn = Arc::new(move |model, context, options| {
                let messages = context
                    .messages
                    .iter()
                    .filter_map(|m| serde_json::to_value(m).ok())
                    .collect();
                capture_ref
                    .lock()
                    .unwrap()
                    .push((context.system_prompt.clone(), messages));
                inner_stream(model, context, options)
            });
            let engine = Box::pin(create_session(SessionEngineConfig {
                cell_wake: None,
                on_background_cell: None,
                on_late_sent_agent_message: None,
                board_post_hook: None,
                semantic_edges: None,
                cron_store: None,
                queued_steering_probe: None,
                should_stop_after_turn: None,
                image_model_router: None,
                steering_mode: None,
                follow_up_mode: None,
                cwd,
                agent_dir,
                mcp_manager: None,
                model: Some(model),
                thinking_level: None,
                subagent_effort: None,
                stream_fn: Some(stream),
                tools: vec![bridge_tool(echo_definition())],
                custom_system_prompt: None,
                prompt_guidelines: vec![],
                session_manager: Some(session_manager),
                extra_host_handlers: None,
                conversation_log_path,
                additional_skill_paths: vec![],
                additional_prompt_paths: vec![],
                extra_builtin_skill_overrides: vec![],
                rlm_subagent_host: None,
                usage_store: None,
                inbox: None,
                progress_note_emit: None,
                rlm_depth: None,
                factory_child: false,
                refine_child: false,
                factory_contract: None,
                daemonless: true,
                telemetry: None,
                model_info: None,
                on_background_work_settled: None,
                bash_notice_wake: None,
                kernel_ready_gate: None,
                prewarm_ipython_kernel: None,
                queued_goal_context_purge: None,
            }))
            .await
            .unwrap();
            (engine, captured)
        }
    };

    // 1. Non-forked root session: Conversation log is root_file, no session_forked notice.
    let mut root_sm = SessionManager::persisted(&cwd, &sessions_dir);
    root_sm.new_session(&crate::session::manager::NewSessionOptions::default());
    let root_file = root_sm.get_session_file().unwrap().to_path_buf();
    let (root_engine, root_captured) = build_engine(root_sm, None, "root reply").await;
    let root_prompt = root_engine
        .session
        .agent
        .state()
        .await
        .system_prompt
        .clone();
    assert!(
        root_prompt.contains(&format!(
            "Conversation log: {}",
            root_file.display().to_string().replace('\\', "/")
        )),
        "root system prompt must carry its own conversation log"
    );
    assert!(
        root_engine
            .session
            .pending_next_turn_rows
            .lock()
            .unwrap()
            .iter()
            .all(|row| row.custom_type != super::super::fork_notice::SESSION_FORKED_CUSTOM_TYPE),
        "non-forked session must not queue a session_forked notice"
    );
    root_engine
        .session
        .prompt("hello root", PromptOptions::default())
        .await
        .unwrap();
    let root_sent_prompt = root_captured
        .lock()
        .unwrap()
        .first()
        .and_then(|(sys, _)| sys.clone())
        .expect("root provider captured system_prompt");
    assert_eq!(root_sent_prompt, root_prompt);
    drop(root_engine);

    // 2. Single-level --fork: system prompt is byte-for-byte identical to root,
    //    and active child log path is surfaced post-prefix and persisted once.
    let fork1_sm = SessionManager::fork_from(&root_file, &cwd, &sessions_dir).unwrap();
    let fork1_file = fork1_sm.get_session_file().unwrap().to_path_buf();
    assert_ne!(fork1_file, root_file);
    let (fork1_engine, fork1_captured) = build_engine(fork1_sm, None, "fork1 reply").await;
    let fork1_prompt = fork1_engine
        .session
        .agent
        .state()
        .await
        .system_prompt
        .clone();
    assert_eq!(
        fork1_prompt, root_prompt,
        "single-level fork system prompt must be byte-for-byte identical to parent"
    );
    fork1_engine
        .session
        .prompt("hello fork1", PromptOptions::default())
        .await
        .unwrap();
    let (fork1_sent_prompt, fork1_messages) = fork1_captured
        .lock()
        .unwrap()
        .first()
        .cloned()
        .expect("fork1 provider captured context");
    assert_eq!(
        fork1_sent_prompt.as_deref(),
        Some(root_prompt.as_str()),
        "provider input[0] must stay byte-for-byte identical across fork"
    );
    let fork1_norm = fork1_file.display().to_string().replace('\\', "/");
    let fork1_notice_idx = fork1_messages
        .iter()
        .position(|msg| {
            serde_json::to_string(msg)
                .unwrap_or_default()
                .contains(&fork1_norm)
        })
        .expect("fork1 active conversation log surfaced to model outside system prompt");
    assert!(
        fork1_notice_idx >= 2,
        "fork notice must land after the inherited parent transcript prefix (idx={fork1_notice_idx})"
    );
    let fork1_entries = fork1_engine.session.entries().await;
    assert!(
        fork1_entries.iter().any(|entry| matches!(
            entry,
            pa_types::session::FileEntry::CustomMessage { payload, .. }
                if payload.custom_type == super::super::fork_notice::SESSION_FORKED_CUSTOM_TYPE
                    && payload
                        .details
                        .as_ref()
                        .and_then(|d| d.get("activeConversationLog"))
                        .and_then(serde_json::Value::as_str)
                        == Some(fork1_norm.as_str())
        )),
        "fork1 active log notice must persist to the fork log"
    );
    drop(fork1_engine);

    // 3. Resuming fork1 keeps the identical system prompt and does NOT duplicate the notice.
    let fork1_resume_sm = SessionManager::open(&cwd, &sessions_dir, &fork1_file);
    let (fork1_resumed, _) = build_engine(fork1_resume_sm, None, "resume reply").await;
    assert_eq!(
        fork1_resumed.session.agent.state().await.system_prompt,
        root_prompt,
        "resumed fork must keep root system prompt"
    );
    assert!(
        fork1_resumed
            .session
            .pending_next_turn_rows
            .lock()
            .unwrap()
            .iter()
            .all(|row| row.custom_type != super::super::fork_notice::SESSION_FORKED_CUSTOM_TYPE),
        "resuming a fork must not duplicate an already-persisted session_forked notice"
    );
    drop(fork1_resumed);

    // 4. Chained 2-level fork (fork2 from fork1 from root): system prompt stays
    //    byte-for-byte identical to root, and a fresh notice surfaces fork2's active path.
    let fork2_sm = SessionManager::fork_from(&fork1_file, &cwd, &sessions_dir).unwrap();
    let fork2_file = fork2_sm.get_session_file().unwrap().to_path_buf();
    assert_ne!(fork2_file, fork1_file);
    assert_ne!(fork2_file, root_file);
    let (fork2_engine, _) = build_engine(fork2_sm, None, "fork2 reply").await;
    assert_eq!(
        fork2_engine.session.agent.state().await.system_prompt,
        root_prompt,
        "chained fork system prompt must stay byte-for-byte identical to root ancestor"
    );
    let fork2_norm = fork2_file.display().to_string().replace('\\', "/");
    assert!(
        fork2_engine
            .session
            .pending_next_turn_rows
            .lock()
            .unwrap()
            .iter()
            .any(|row| {
                row.custom_type == super::super::fork_notice::SESSION_FORKED_CUSTOM_TYPE
                    && row
                        .details
                        .as_ref()
                        .and_then(|d| d.get("activeConversationLog"))
                        .and_then(serde_json::Value::as_str)
                        == Some(fork2_norm.as_str())
            }),
        "chained fork must queue a fresh session_forked notice for fork2's active log path"
    );
    drop(fork2_engine);

    // 5. Daemon-style in-memory SessionManager with conversation_log_path pointing to fork1:
    //    still resolves the root ancestor from disk and suppresses duplicate notice.
    let daemon_sm = SessionManager::in_memory_in_session_dir(&cwd, &sessions_dir);
    let (daemon_engine, _) =
        build_engine(daemon_sm, Some(fork1_file.clone()), "daemon reply").await;
    assert_eq!(
        daemon_engine.session.agent.state().await.system_prompt,
        root_prompt,
        "daemon-hosted fork must also keep root system prompt identical"
    );
    assert!(
        daemon_engine
            .session
            .pending_next_turn_rows
            .lock()
            .unwrap()
            .iter()
            .all(|row| row.custom_type != super::super::fork_notice::SESSION_FORKED_CUSTOM_TYPE),
        "daemon-hosted resume of fork1 must detect persisted session_forked notice on disk"
    );
    drop(daemon_engine);

    // 6. Fresh parented session with no copied history (e.g. RPC new_session with
    //    parent_session and depth 0) keeps its own log and emits no session_forked notice.
    let mut fresh_parented_sm = SessionManager::persisted(&cwd, &sessions_dir);
    fresh_parented_sm.new_session(&crate::session::manager::NewSessionOptions {
        id: None,
        parent_session: Some(root_file.display().to_string()),
        rlm_depth: Some(0),
    });
    let fresh_parented_file = fresh_parented_sm.get_session_file().unwrap().to_path_buf();
    let (fresh_parented_engine, _) = build_engine(fresh_parented_sm, None, "fresh reply").await;
    let fresh_prompt = fresh_parented_engine
        .session
        .agent
        .state()
        .await
        .system_prompt
        .clone();
    assert!(
        fresh_prompt.contains(&format!(
            "Conversation log: {}",
            fresh_parented_file.display().to_string().replace('\\', "/")
        )),
        "fresh parented session without history must keep its own conversation log"
    );
    assert!(
        fresh_parented_engine
            .session
            .pending_next_turn_rows
            .lock()
            .unwrap()
            .iter()
            .all(|row| row.custom_type != super::super::fork_notice::SESSION_FORKED_CUSTOM_TYPE),
        "fresh parented session without history must not queue session_forked"
    );
    // Even after a turn is persisted and the parented session is reopened, it must
    // keep its own conversation log (never switching to parent_session on resume).
    fresh_parented_engine
        .session
        .prompt("hello fresh parented", PromptOptions::default())
        .await
        .unwrap();
    drop(fresh_parented_engine);
    let reopened_parented_sm = SessionManager::open(&cwd, &sessions_dir, &fresh_parented_file);
    let (reopened_parented, _) = build_engine(reopened_parented_sm, None, "reopened reply").await;
    assert_eq!(
        reopened_parented.session.agent.state().await.system_prompt,
        fresh_prompt,
        "resuming a non-forked parented session after its first turn must keep its own log"
    );
    assert!(
        reopened_parented
            .session
            .pending_next_turn_rows
            .lock()
            .unwrap()
            .iter()
            .all(|row| row.custom_type != super::super::fork_notice::SESSION_FORKED_CUSTOM_TYPE),
        "resuming a non-forked parented session must not emit session_forked"
    );
    drop(reopened_parented);

    // Forking a parented depth-0 session must anchor to that immediate source session
    // (matching its system prompt), NOT skip past it to its parent_session grandparent.
    let fork_of_parented_sm =
        SessionManager::fork_from(&fresh_parented_file, &cwd, &sessions_dir).unwrap();
    let (fork_of_parented, _) =
        build_engine(fork_of_parented_sm, None, "fork of parented reply").await;
    assert_eq!(
        fork_of_parented.session.agent.state().await.system_prompt,
        fresh_prompt,
        "fork of a parented depth-0 session must match its immediate source's system prompt"
    );
    drop(fork_of_parented);

    // Message-free fork (header-only source) still anchors to the source session's log.
    let mut empty_source_sm = SessionManager::persisted(&cwd, &sessions_dir);
    empty_source_sm.new_session(&crate::session::manager::NewSessionOptions::default());
    empty_source_sm.flush_now().unwrap();
    let empty_source_file = empty_source_sm.get_session_file().unwrap().to_path_buf();
    let empty_fork_sm = SessionManager::fork_from(&empty_source_file, &cwd, &sessions_dir).unwrap();
    let (empty_fork_engine, _) = build_engine(empty_fork_sm, None, "empty fork reply").await;
    assert!(
        empty_fork_engine
            .session
            .agent
            .state()
            .await
            .system_prompt
            .contains(&format!(
                "Conversation log: {}",
                empty_source_file.display().to_string().replace('\\', "/")
            )),
        "message-free fork must inherit its source session's conversation log"
    );
    drop(empty_fork_engine);

    // 7. Compaction on fork1 removes earlier messages from rebuilt context, yet resuming
    //    fork1 still detects the durable session_forked entry on disk and does not repeat it.
    let mut compacted_sm = SessionManager::open(&cwd, &sessions_dir, &fork1_file);
    let first_kept = compacted_sm.get_leaf_id().unwrap().to_string();
    compacted_sm
        .append_compaction(pa_types::session::CompactionEntry {
            summary: "summary after fork".to_string(),
            first_kept_entry_id: first_kept,
            tokens_before: 100,
            details: None,
            from_hook: None,
            custom_instructions: None,
            usage: None,
            harness_digest: None,
            harness_state_fingerprint: None,
        })
        .unwrap();
    let compacted_reopen = SessionManager::open(&cwd, &sessions_dir, &fork1_file);
    let (compacted_engine, _) = build_engine(compacted_reopen, None, "post-compact reply").await;
    assert_eq!(
        compacted_engine.session.agent.state().await.system_prompt,
        root_prompt,
        "post-compaction resumed fork must keep root system prompt"
    );
    assert!(
        compacted_engine
            .session
            .pending_next_turn_rows
            .lock()
            .unwrap()
            .iter()
            .all(|row| row.custom_type != super::super::fork_notice::SESSION_FORKED_CUSTOM_TYPE),
        "post-compaction resumed fork must not repeat an already-persisted session_forked notice"
    );
    drop(compacted_engine);

    // 8. Moving the active leaf before the earlier session_forked notice abandons that
    //    branch; reopening on the new active branch must queue a replacement notice.
    let mut branched_sm = SessionManager::open(&cwd, &sessions_dir, &fork1_file);
    let pre_fork_entry_id = branched_sm
        .get_branch(None)
        .iter()
        .find(|entry| matches!(entry, pa_types::session::FileEntry::Message { .. }))
        .and_then(|entry| entry.id())
        .map(str::to_string)
        .expect("inherited parent message entry id");
    branched_sm.branch(&pre_fork_entry_id);
    assert!(
        !super::super::fork_notice::has_notice_on_active_branch(&branched_sm, &fork1_file),
        "abandoned branch's session_forked notice must not suppress notice on new active branch"
    );
    let (branched_engine, _) = build_engine(branched_sm, None, "branched reply").await;
    assert!(
        branched_engine
            .session
            .pending_next_turn_rows
            .lock()
            .unwrap()
            .iter()
            .any(|row| row.custom_type == super::super::fork_notice::SESSION_FORKED_CUSTOM_TYPE),
        "reopening on a branch before the earlier session_forked row must queue a notice"
    );
}

#[tokio::test]
async fn reloading_skills_and_prompt_templates_updates_snapshots_expansion_and_system_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("project");
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(cwd.join(".agents/skills/zz-before")).unwrap();
    std::fs::create_dir_all(agent_dir.join("prompts")).unwrap();
    std::fs::write(
        cwd.join(".agents/skills/zz-before/SKILL.md"),
        "---\nname: zz-before\ndescription: Initial project skill\n---\n\nBefore skill body.\n",
    )
    .unwrap();
    std::fs::write(
        agent_dir.join("prompts/before-tmpl.md"),
        "---\ndescription: Initial prompt template\n---\n\nBEFORE_PROMPT_BODY\n",
    )
    .unwrap();

    let model = pa_agent::types::Model {
        id: "m".into(),
        name: "m".into(),
        api: "test".into(),
        provider: "test".into(),
        base_url: "http://localhost".into(),
        reasoning: false,
        cost: pa_agent::types::UsageCost::default(),
        context_window: 1_000,
        max_tokens: 100,
        max_tokens_explicit: false,
    };
    let provider = Arc::new(ScriptedProvider::new(model.clone()));
    let engine = create_session(SessionEngineConfig {
        cwd: cwd.clone(),
        agent_dir: agent_dir.clone(),
        model: Some(model),
        stream_fn: Some(provider.stream_fn()),
        session_manager: Some(SessionManager::in_memory(&cwd)),
        ..Default::default()
    })
    .await
    .unwrap();

    assert!(engine
        .skills_snapshot()
        .iter()
        .any(|s| s.name == "zz-before"));
    assert!(!engine
        .skills_snapshot()
        .iter()
        .any(|s| s.name == "zz-after"));
    assert!(engine
        .prompt_templates_snapshot()
        .iter()
        .any(|p| p.name == "before-tmpl"));
    assert!(!engine
        .prompt_templates_snapshot()
        .iter()
        .any(|p| p.name == "after-tmpl"));
    assert!(engine
        .system_prompt()
        .await
        .contains("<name>zz-before</name>"));
    assert!(!engine
        .system_prompt()
        .await
        .contains("<name>zz-after</name>"));

    std::fs::create_dir_all(cwd.join(".agents/skills/zz-after")).unwrap();
    std::fs::write(
        cwd.join(".agents/skills/zz-after/SKILL.md"),
        "---\nname: zz-after\ndescription: Added project skill\n---\n\nAfter skill body.\n",
    )
    .unwrap();
    std::fs::write(
        agent_dir.join("prompts/after-tmpl.md"),
        "---\ndescription: Added prompt template\n---\n\n/compact\n",
    )
    .unwrap();

    let reloaded = engine.discover_reloaded_skills_and_prompts().unwrap();
    engine.apply_reloaded_skills_and_prompts(reloaded).await;

    assert!(engine
        .skills_snapshot()
        .iter()
        .any(|s| s.name == "zz-after"));
    assert!(engine
        .prompt_templates_snapshot()
        .iter()
        .any(|p| p.name == "after-tmpl"));
    assert!(engine
        .expand_skill_submission("/skill:zz-after")
        .contains("After skill body."));
    assert!(engine
        .session
        .classify_session_command("/after-tmpl")
        .is_some());
    assert!(engine
        .system_prompt()
        .await
        .contains("<name>zz-after</name>"));

    std::fs::remove_dir_all(cwd.join(".agents/skills/zz-after")).unwrap();
    std::fs::remove_file(agent_dir.join("prompts/after-tmpl.md")).unwrap();

    let reloaded2 = engine.discover_reloaded_skills_and_prompts().unwrap();
    engine.apply_reloaded_skills_and_prompts(reloaded2).await;

    assert!(!engine
        .skills_snapshot()
        .iter()
        .any(|s| s.name == "zz-after"));
    assert!(!engine
        .prompt_templates_snapshot()
        .iter()
        .any(|p| p.name == "after-tmpl"));
    assert_eq!(
        engine.expand_skill_submission("/skill:zz-after"),
        "/skill:zz-after"
    );
    assert!(engine
        .session
        .classify_session_command("/after-tmpl")
        .is_none());
    assert!(!engine
        .system_prompt()
        .await
        .contains("<name>zz-after</name>"));
}
