//! The print-mode provider auto-retry: the headless `-p` turn driver over
//! pa-core's shared retry loop
//! ([`pa_core::session_engine::auto_retry::run_turn_with_auto_retry`]), so
//! a transient provider failure (an HTTP 429 with `Retry-After`, a 5xx)
//! backs off and re-issues the turn instead of failing the run — the same
//! loop the daemon's engine wraps every turn in. This module owns only the
//! print wiring: the admission seam (the prompt vs the retry
//! continuation), the retry event surface (json wire events / stderr
//! lines plus the durable outcome row), and the Ctrl-C-aware backoff
//! wait. There is deliberately no second retry loop here.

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
use pa_types::session::CustomMessage;

/// The retry wiring one print run shares across its turns: the policy from
/// settings (`retry.*`), the active model's context window, and the output
/// mode the retry events print in.
#[derive(Debug, Clone)]
pub(crate) struct PrintAutoRetry {
    policy: ProviderRetryPolicy,
    context_window: u64,
    json_mode: bool,
}

impl PrintAutoRetry {
    /// The settings-resolved wiring (the same read the daemon's engine
    /// makes per turn).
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

    /// The no-retry wiring: boundaries built without a settings context
    /// (verification beds) keep the single-shot contract.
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

    /// Admit one turn and drive it under the shared retry loop. The first
    /// attempt runs `admission`; a retry drops the failed trailing
    /// assistant row and continues the run (the daemon's re-issue seam).
    /// Returns the turn's settled assistant message.
    ///
    /// # Errors
    ///
    /// Returns the admission error when the turn cannot be admitted or
    /// the settled turn produced no harvestable assistant row.
    pub(crate) async fn run_turn(
        &self,
        engine: &SessionEngine,
        admission: TurnAdmission<'_>,
        cancel: &PrintRetryCancel,
    ) -> anyhow::Result<AssistantMessage> {
        // Remember whether the prompt carried images so retries re-arm the
        // image route cleared by the failed attempt's `AgentEnd` listener.
        let carries_images = matches!(
            &admission,
            TurnAdmission::Prompt { images, options, .. }
                if !images.is_empty() || options.batch.iter().any(|row| !row.images.is_empty())
        );
        // The admission rides only the first attempt: a retry re-issues
        // the already-admitted turn.
        let mut pending_admission = Some(admission);
        // The episode's last error, shared with the emit closure (a
        // success End carries no error of its own).
        let last_error = std::sync::Mutex::new(None);
        run_turn_with_auto_retry(
            &self.policy,
            self.context_window,
            Some(&cancel.signal()),
            || {
                let admission = pending_admission.take();
                async move {
                    match admission {
                        Some(TurnAdmission::Prompt {
                            text,
                            images,
                            options,
                        }) => {
                            engine
                                .session
                                .prompt_with_images(text, images, options)
                                .await?;
                        }
                        Some(TurnAdmission::Injected(message)) => {
                            engine.session.prompt_injected_message(message).await?;
                        }
                        Some(TurnAdmission::Queued) => {
                            engine.session.agent().continue_run().await?;
                        }
                        None => {
                            // A retry re-issues the failed turn: the failed
                            // assistant row leaves the loop context first (TS
                            // `messages.slice(0, -1)`), then the image route
                            // (if any) re-arms before continuing the run.
                            engine
                                .session
                                .drop_trailing_assistant(TrailingAssistantFilter::ErrorOnly)
                                .await;
                            if carries_images {
                                engine.session.rearm_image_model_routing(true).await?;
                            }
                            engine.session.agent().continue_run().await?;
                        }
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
            // The quota-park seam is a daemon surface (a parked session
            // outlives the prompt); a daemonless print run gives up on a
            // server-requested wait beyond the cap.
            None,
            // Credential-rejection recovery is a daemon surface too: a
            // daemonless print run lets the loop's default arm handle it.
            None,
        )
        .await
    }
}

/// What a turn's first attempt admits; a retry always re-issues the
/// admitted turn the same way.
pub(crate) enum TurnAdmission<'a> {
    /// A prompt with its images and options.
    Prompt {
        text: &'a str,
        images: Vec<ImageContent>,
        options: PromptOptions,
    },
    /// An injected custom message (a session command's continuation or a
    /// queued goal turn).
    Injected(&'a CustomMessage),
    /// Rows already queued on the agent: continue the run.
    Queued,
}

/// The turn's settled reply: the last assistant row of the live loop
/// context (the daemon's harvest), refusing a row that cannot
/// round-trip.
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

/// One retry event on the print surfaces: the json wire event (the
/// daemon client's `auto_retry_start` / `auto_retry_end` shapes), or the
/// text-mode stderr line, plus the episode's ONE durable outcome row.
async fn emit_retry_event(
    engine: &SessionEngine,
    event: AutoRetryEvent,
    json_mode: bool,
    last_error: &std::sync::Mutex<Option<String>>,
) {
    match event {
        AutoRetryEvent::Start {
            attempt,
            max_attempts,
            delay_ms,
            error_message,
            ..
        } => {
            *last_error.lock().unwrap() = Some(error_message.clone());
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
            // The daemon worker's contract: the episode's ONE durable
            // outcome row, so a resumed session shows the disclosure.
            let error = final_error
                .clone()
                .or_else(|| last_error.lock().unwrap().take())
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

/// Build the `auto_retry_end` JSON wire frame matching the daemon worker's
/// shape (`crates/pa-daemon/src/worker/turn.rs`).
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

/// The print run's retry-cancel state: the abort signal the retry loop
/// consults after every failed attempt and the in-wait flag the Ctrl-C
/// watcher reads.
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

    /// Whether the run's cancel signal tripped (a Ctrl-C during a retry
    /// backoff): the prompt loop and the quiescence drive stop on it.
    pub(crate) fn is_cancelled(&self) -> bool {
        self.signal().is_aborted()
    }

    /// Trip the cancel: a running backoff ends and no further retry starts.
    pub(crate) fn abort(&self) {
        self.controller.abort();
    }

    /// One backoff wait: sleeps `delay`, ending early (returning `false`)
    /// when the cancel signal trips, so a Ctrl-C cancels the wait
    /// immediately.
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
        // Claim back `in_retry_wait` atomically: if the Ctrl-C watcher already
        // swapped it to `false` between timer expiry and here, treat the wait
        // as cancelled and ensure the abort signal is tripped so no retry starts.
        let still_owned = self.in_retry_wait.swap(false, Ordering::SeqCst);
        if !still_owned {
            self.controller.abort();
            return false;
        }
        completed && !self.is_cancelled()
    }

    /// Arm the process-wide Ctrl-C watcher for the print run. Outside a
    /// retry backoff the ordinary contract is preserved (the watcher
    /// exits 130 exactly as the default SIGINT disposition would); inside
    /// one, the first Ctrl-C cancels the wait and aborts the running
    /// turn, and any later Ctrl-C exits immediately.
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
            board_post_hook: None,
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
            subagent_effort: None,
            stream_fn: Some(stream_fn),
            tools: Vec::new(),
            custom_system_prompt: None,
            prompt_guidelines: Vec::new(),
            session_manager: Some(session_manager),
            extra_host_handlers: None,
            conversation_log_path: None,
            additional_skill_paths: Vec::new(),
            additional_prompt_paths: Vec::new(),
            no_skills: false,
            no_context_files: false,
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
                TurnAdmission::Prompt {
                    text: "describe this image",
                    images: vec![ImageContent {
                        data: "AAAA".to_string(),
                        mime_type: "image/png".to_string(),
                    }],
                    options: PromptOptions::default(),
                },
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
        // Wait until `in_retry_wait` is armed, then claim it the way `arm_ctrl_c`
        // does WITHOUT aborting the controller yet — simulating the race where
        // Ctrl-C claims the flag right around timer completion.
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
