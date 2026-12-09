use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use pa_agent::abort::{AbortController, AbortSignal};
use pa_agent::types::{AgentMessage, AssistantMessage, ImageContent, Message};
use pa_core::session_engine::auto_retry::{run_turn_with_auto_retry, AutoRetryEvent};
use pa_core::session_engine::engine::SessionEngine;
use pa_core::session_engine::provider_adapter::json_round_trip;
use pa_core::session_engine::provider_retry::{ProviderRetryPolicy, DEFAULT_PROVIDER_RETRY_POLICY};
use pa_core::session_engine::{PromptOptions, TrailingAssistantFilter};
use pa_types::ai::Model;

#[derive(Debug, Clone)]
pub(crate) struct PrintAutoRetry {
    policy: ProviderRetryPolicy,
    context_window: u64,
    json_mode: bool,
}

impl PrintAutoRetry {
    pub(crate) fn from_settings(
        cwd: &std::path::Path,
        agent_dir: &std::path::Path,
        model: &Model,
        json_mode: bool,
    ) -> Self {
        let settings = pa_core::settings::SettingsManager::create(cwd, agent_dir);
        Self {
            policy: settings.get_provider_retry_policy(),
            context_window: model.context_window,
            json_mode,
        }
    }

    pub(crate) fn disabled(json_mode: bool) -> Self {
        Self {
            policy: ProviderRetryPolicy {
                enabled: false,
                ..DEFAULT_PROVIDER_RETRY_POLICY
            },
            context_window: 0,
            json_mode,
        }
    }

    /// # Errors
    ///
    /// Returns the admission error when the prompt cannot be admitted or
    /// the settled turn produced no harvestable assistant row.
    pub(crate) async fn run_turn(
        &self,
        engine: &SessionEngine,
        prompt: &str,
        images: Vec<ImageContent>,
        options: PromptOptions,
        cancel: &PrintRetryCancel,
    ) -> anyhow::Result<AssistantMessage> {
        let carries_images =
            !images.is_empty() || options.batch.iter().any(|row| !row.images.is_empty());
        let mut pending_admission = Some((prompt.to_string(), images, options));
        let last_error = std::cell::RefCell::new(None);
        run_turn_with_auto_retry(
            &self.policy,
            self.context_window,
            Some(&cancel.signal()),
            || {
                let admission = pending_admission.take();
                async move {
                    if let Some((prompt, images, options)) = admission {
                        engine
                            .session
                            .prompt_with_images(&prompt, images, options)
                            .await?;
                    } else {
                        engine
                            .session
                            .drop_trailing_assistant(TrailingAssistantFilter::ErrorOnly)
                            .await;
                        if carries_images {
                            engine.session.rearm_image_model_routing(true).await?;
                        }
                        engine.session.agent().continue_run().await?;
                    }
                    engine.session.agent().wait_for_idle().await;
                    last_assistant_message(engine).await
                }
            },
            |event| {
                let last_error = &last_error;
                let json_mode = self.json_mode;
                async move {
                    emit_retry_event(engine, event, json_mode, last_error).await;
                    Ok(())
                }
            },
            |delay| async move { cancel.wait(delay).await },
            None,
            // Credential-rejection recovery is a daemon surface too: a
            // daemonless print run lets the loop's default arm handle it.
            None,
        )
        .await
    }
}

async fn last_assistant_message(engine: &SessionEngine) -> anyhow::Result<AssistantMessage> {
    let state = engine.session.agent().state().await;
    for message in state.messages.iter().rev() {
        if let AgentMessage::Standard(Message::Assistant(assistant)) = message {
            if json_round_trip::<_, pa_types::ai::AssistantMessage>(assistant).is_none() {
                anyhow::bail!("No response produced.");
            }
            return Ok(assistant.clone());
        }
    }
    anyhow::bail!("No response produced.");
}

async fn emit_retry_event(
    engine: &SessionEngine,
    event: AutoRetryEvent,
    json_mode: bool,
    last_error: &std::cell::RefCell<Option<String>>,
) {
    match event {
        AutoRetryEvent::Start {
            attempt,
            max_attempts,
            delay_ms,
            error_message,
            ..
        } => {
            *last_error.borrow_mut() = Some(error_message.clone());
            if json_mode {
                println!(
                    "{}",
                    serde_json::json!({
                        "type": "auto_retry_start",
                        "attempt": attempt,
                        "maxAttempts": max_attempts,
                        "delayMs": delay_ms,
                        "errorMessage": error_message,
                    })
                );
            } else {
                eprintln!(
                    "pa-cli: provider failure (attempt {attempt}/{max_attempts}); retrying in {:?}: {error_message}",
                    std::time::Duration::from_millis(delay_ms),
                );
            }
        }
        AutoRetryEvent::End {
            aborted,
            success,
            attempt,
            final_error,
            restored_model,
        } => {
            let error = final_error
                .clone()
                .or_else(|| last_error.borrow_mut().take())
                .unwrap_or_else(|| "Unknown error".to_string());
            engine
                .session
                .record_provider_retry_outcome(success, attempt, &error)
                .await;
            let outcome = if success {
                format!("Recovered after {attempt} retries: {error}")
            } else if attempt == 0 {
                format!("\u{26a0} Error: {error}")
            } else {
                format!("\u{26a0} Error: Retry failed after {attempt} attempts: {error}")
            };
            if json_mode {
                println!(
                    "{}",
                    auto_retry_end_json(
                        aborted,
                        success,
                        attempt,
                        final_error.as_deref(),
                        restored_model.as_deref(),
                    )
                );
            } else {
                eprintln!("pa-cli: {outcome}");
            }
        }
    }
}

fn auto_retry_end_json(
    aborted: bool,
    success: bool,
    attempt: u32,
    final_error: Option<&str>,
    restored_model: Option<&str>,
) -> serde_json::Value {
    let mut event = serde_json::json!({
        "type": "auto_retry_end",
        "success": success,
        "attempt": attempt,
    });
    if aborted {
        event["aborted"] = serde_json::json!(true);
    }
    if let Some(final_error) = final_error {
        event["finalError"] = serde_json::json!(final_error);
    }
    if let Some(restored_model) = restored_model {
        event["restoredModel"] = serde_json::json!(restored_model);
    }
    event
}

pub(crate) struct PrintRetryCancel {
    controller: AbortController,
    in_retry_wait: AtomicBool,
}

impl PrintRetryCancel {
    pub(crate) fn new() -> Self {
        Self {
            controller: AbortController::new(),
            in_retry_wait: AtomicBool::new(false),
        }
    }

    fn signal(&self) -> AbortSignal {
        self.controller.signal()
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.signal().is_aborted()
    }

    #[cfg(test)]
    pub(crate) fn abort(&self) {
        self.controller.abort();
    }

    async fn wait(&self, delay: std::time::Duration) -> bool {
        if self.is_cancelled() {
            return false;
        }
        self.in_retry_wait.store(true, Ordering::SeqCst);
        let signal = self.signal();
        let completed = tokio::select! {
            () = tokio::time::sleep(delay) => true,
            () = signal.aborted() => false,
        };
        let still_owned = self.in_retry_wait.swap(false, Ordering::SeqCst);
        if !still_owned {
            self.controller.abort();
            return false;
        }
        completed && !self.is_cancelled()
    }

    pub(crate) fn arm_ctrl_c(self: &Arc<Self>, agent: &Arc<pa_agent::agent::Agent>) {
        let cancel = Arc::clone(self);
        let agent = Arc::clone(agent);
        tokio::spawn(async move {
            loop {
                if tokio::signal::ctrl_c().await.is_err() {
                    return;
                }
                if !cancel.in_retry_wait.swap(false, Ordering::SeqCst) {
                    std::process::exit(130);
                }
                cancel.controller.abort();
                agent.abort();
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pa_agent::stream::{event_stream, AssistantMessageEvent, StreamFn};
    use pa_agent::types::{AssistantContent, StopReason, TextContent, Usage};
    use pa_core::models::ResolvedImageModel;
    use pa_core::session::manager::SessionManager;
    use pa_core::session_engine::engine::{create_session, SessionEngineConfig};
    use pa_core::session_engine::image_model_routing::ImageModelRouter;
    use pa_types::ai::ModelThinkingLevel;

    fn test_model(provider: &str, id: &str, vision: bool) -> Model {
        let input = if vision {
            serde_json::json!(["text", "image"])
        } else {
            serde_json::json!(["text"])
        };
        serde_json::from_value(serde_json::json!({
            "id": id,
            "name": id,
            "api": "openai-responses",
            "provider": provider,
            "baseUrl": "http://127.0.0.1:1",
            "reasoning": false,
            "input": input,
            "cost": { "input": 0.0, "output": 0.0, "cacheRead": 0.0, "cacheWrite": 0.0 },
            "contextWindow": 128_000,
            "maxTokens": 4_096
        }))
        .expect("valid test model")
    }

    #[test]
    fn auto_retry_end_json_matches_daemon_wire_shape() {
        assert_eq!(
            auto_retry_end_json(false, true, 1, None, None),
            serde_json::json!({
                "type": "auto_retry_end",
                "success": true,
                "attempt": 1,
            })
        );
        assert_eq!(
            auto_retry_end_json(false, false, 2, Some("429 Too Many Requests"), None),
            serde_json::json!({
                "type": "auto_retry_end",
                "success": false,
                "attempt": 2,
                "finalError": "429 Too Many Requests",
            })
        );
        assert_eq!(
            auto_retry_end_json(
                true,
                false,
                1,
                Some("Retry cancelled"),
                Some("primary/model")
            ),
            serde_json::json!({
                "type": "auto_retry_end",
                "success": false,
                "attempt": 1,
                "aborted": true,
                "finalError": "Retry cancelled",
                "restoredModel": "primary/model",
            })
        );
    }

    #[tokio::test]
    async fn image_routed_prompt_keeps_image_model_across_auto_retry() {
        let dir = tempfile::tempdir().expect("tempdir");
        let agent_dir = dir.path().join("agent");
        std::fs::create_dir_all(&agent_dir).expect("agent_dir");
        let text_model = test_model("test", "text-only", false);
        let vision_model = test_model("test", "vision-model", true);

        let armed_model_id: Arc<std::sync::Mutex<Option<String>>> =
            Arc::new(std::sync::Mutex::new(None));
        let seen_models: Arc<std::sync::Mutex<Vec<String>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let attempt = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        let armed_for_swap = Arc::clone(&armed_model_id);
        let vision_for_decide = vision_model.clone();
        let router = ImageModelRouter {
            decide: Arc::new(move |carries_images, _level| {
                if carries_images {
                    Ok(Some(ResolvedImageModel {
                        model: vision_for_decide.clone(),
                        thinking_level: ModelThinkingLevel::Off,
                        service_tier: None,
                    }))
                } else {
                    Ok(None)
                }
            }),
            swap_target: Arc::new(move |resolved| {
                let mut guard = armed_for_swap.lock().expect("armed target lock");
                *guard = resolved.map(|route| route.model.id.clone());
            }),
        };

        let armed_for_stream = Arc::clone(&armed_model_id);
        let seen_for_stream = Arc::clone(&seen_models);
        let attempt_for_stream = Arc::clone(&attempt);
        let fallback_id = text_model.id.clone();
        let stream_fn: StreamFn = Arc::new(move |requested, _ctx, _opts| {
            let active_id = armed_for_stream
                .lock()
                .expect("armed target lock")
                .clone()
                .unwrap_or_else(|| fallback_id.clone());
            seen_for_stream
                .lock()
                .expect("seen models lock")
                .push(format!("{active_id}/{}", requested.id));
            let call_index = attempt_for_stream.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                let (handle, stream) = event_stream();
                let mut msg = AssistantMessage {
                    content: Vec::new(),
                    api: requested.api.clone(),
                    provider: requested.provider.clone(),
                    model: requested.id.clone(),
                    response_model: None,
                    response_id: None,
                    usage: Usage::zero(),
                    stop_reason: StopReason::Stop,
                    error_message: None,
                    diagnostics: None,
                    stop_reason_raw: None,
                    timestamp: 0,
                };
                if call_index == 0 {
                    msg.stop_reason = StopReason::Error;
                    msg.error_message = Some("429 Too Many Requests".to_string());
                    handle.push(AssistantMessageEvent::Error {
                        reason: StopReason::Error,
                        error: msg,
                    });
                } else {
                    msg.content.push(AssistantContent::Text(TextContent {
                        text: "saw image".to_string(),
                        text_signature: None,
                    }));
                    handle.push(AssistantMessageEvent::Done {
                        reason: StopReason::Stop,
                        message: msg,
                    });
                }
                Ok(Box::new(stream) as Box<dyn pa_agent::stream::ModelStream>)
            })
        });

        let agent_model: pa_agent::types::Model =
            json_round_trip(&text_model).expect("text model crosses boundary");
        let session_manager = SessionManager::persisted(dir.path(), &dir.path().join("sessions"));
        let engine = create_session(SessionEngineConfig {
            cell_wake: None,
            on_background_cell: None,
            on_late_sent_agent_message: None,
            semantic_edges: None,
            cron_store: None,
            steering_mode: None,
            follow_up_mode: None,
            image_model_router: Some(router),
            telemetry: None,
            cwd: dir.path().to_path_buf(),
            agent_dir,
            mcp_manager: None,
            model: Some(agent_model),
            thinking_level: None,
            stream_fn: Some(stream_fn),
            tools: Vec::new(),
            custom_system_prompt: None,
            prompt_guidelines: Vec::new(),
            session_manager: Some(session_manager),
            extra_host_handlers: None,
            conversation_log_path: None,
            additional_skill_paths: Vec::new(),
            additional_prompt_paths: Vec::new(),
            extra_builtin_skill_overrides: Vec::new(),
            rlm_subagent_host: None,
            usage_store: None,
            inbox: None,
            progress_note_emit: None,
            rlm_depth: None,
            factory_child: false,
            refine_child: false,
            factory_contract: None,
            daemonless: true,
            model_info: Some(text_model.clone()),
            kernel_ready_gate: None,
            prewarm_ipython_kernel: None,
            on_background_work_settled: None,
            bash_notice_wake: None,
            queued_goal_context_purge: None,
            queued_steering_probe: None,
            should_stop_after_turn: None,
        })
        .await
        .expect("build session engine");

        let retry = PrintAutoRetry {
            policy: ProviderRetryPolicy {
                enabled: true,
                max_retries: 2,
                base_delay_ms: 1,
                ..DEFAULT_PROVIDER_RETRY_POLICY
            },
            context_window: text_model.context_window,
            json_mode: false,
        };
        let cancel = PrintRetryCancel::new();
        let settled = retry
            .run_turn(
                &engine,
                "describe this image",
                vec![ImageContent {
                    data: "AAAA".to_string(),
                    mime_type: "image/png".to_string(),
                }],
                PromptOptions::default(),
                &cancel,
            )
            .await
            .expect("image-routed turn recovers on retry");

        assert_eq!(settled.stop_reason, StopReason::Stop);
        let seen = seen_models.lock().expect("seen models lock").clone();
        assert_eq!(
            seen,
            vec![
                "vision-model/vision-model".to_string(),
                "vision-model/vision-model".to_string(),
            ],
            "both initial and retry attempts must stay on the image-routed model"
        );
    }

    #[tokio::test]
    async fn wait_returns_false_when_ctrl_c_claims_retry_wait_before_timer_clears_it() {
        let cancel = Arc::new(PrintRetryCancel::new());
        let watcher = Arc::clone(&cancel);
        let waiter =
            tokio::spawn(async move { watcher.wait(std::time::Duration::from_millis(60)).await });
        for _ in 0..50 {
            if cancel.in_retry_wait.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
        assert!(cancel.in_retry_wait.swap(false, Ordering::SeqCst));
        let completed = waiter.await.expect("wait task completes");
        assert!(
            !completed,
            "claiming in_retry_wait must prevent wait() from starting another retry"
        );
        assert!(cancel.is_cancelled());
    }
}
