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
    /// (verification beds, the inline-children driver) keep the
    /// single-shot contract.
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
    /// attempt admits the prompt; a retry drops the failed trailing
    /// assistant row and continues the run (the daemon's re-issue seam).
    /// Returns the turn's settled assistant message.
    ///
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
        // The admission rides only the first attempt: a retry re-issues
        // the already-admitted turn (the images and options with it).
        let mut pending_admission = Some((prompt.to_string(), images, options));
        // The episode's last error, shared with the emit closure (a
        // success End carries no error of its own).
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
                        // A retry re-issues the failed turn: the failed
                        // assistant row leaves the loop context first (TS
                        // `messages.slice(0, -1)`), then the run continues
                        // over the admitted prompt.
                        engine
                            .session
                            .drop_trailing_assistant(TrailingAssistantFilter::ErrorOnly)
                            .await;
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
            success,
            attempt,
            final_error,
            ..
        } => {
            // The daemon worker's contract: the episode's ONE durable
            // outcome row, so a resumed session shows the disclosure.
            let error = final_error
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
                    serde_json::json!({
                        "type": "auto_retry_end",
                        "success": success,
                        "attempt": attempt,
                    })
                );
            } else {
                eprintln!("pa-cli: {outcome}");
            }
        }
    }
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

    /// One backoff wait: sleeps `delay`, ending early (returning `false`)
    /// when the cancel signal trips, so a Ctrl-C cancels the wait
    /// immediately.
    async fn wait(&self, delay: std::time::Duration) -> bool {
        self.in_retry_wait.store(true, Ordering::SeqCst);
        let signal = self.signal();
        let completed = tokio::select! {
            () = tokio::time::sleep(delay) => true,
            () = signal.aborted() => false,
        };
        self.in_retry_wait.store(false, Ordering::SeqCst);
        completed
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
                agent.abort();
                cancel.controller.abort();
            }
        });
    }
}
