use std::sync::Arc;

use tokio::sync::watch;

use crate::abort::{AbortController, AbortSignal};
use crate::agent_loop::{AgentEventSink, AgentLoopConfig, PollMessagesFn};
use crate::stream::StreamFn;
use crate::types::{AgentEvent, AgentMessage, Usage};

use super::{
    ActiveRun, Agent, AgentContinueError, AgentContinueErrorCode, AgentInner, AgentModelOverride,
    AgentPromptInput, RunClaim, Shared,
};

/// Ends a started run on every exit path: the normal end settles it, and a
/// dropped or panicking run future settles it on drop, so a lost run never
/// leaves the slot taken and `is_streaming` set. The stream state clears
/// before the slot frees, the order the busy checks rely on.
struct RunEndGuard(Option<Arc<AgentInner>>);

impl RunEndGuard {
    async fn settle(mut self) {
        // Stays armed across the lock wait: a cancelled settle ends the run on drop.
        let inner = self.0.as_ref().expect("a run ends once");
        inner.shared.lock().await.end_stream();
        self.0.take().expect("a run ends once").release_run();
    }
}

impl Drop for RunEndGuard {
    fn drop(&mut self) {
        let Some(inner) = self.0.take() else {
            return;
        };
        let ended = match inner.shared.try_lock() {
            Ok(mut shared) => {
                shared.end_stream();
                true
            }
            Err(_) => false,
        };
        if ended {
            inner.release_run();
        } else if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            // Another task holds the state for a moment: settle once it lets go.
            runtime.spawn(Self(Some(inner)).settle());
        }
    }
}

impl AgentInner {
    pub(super) fn current_signal(&self) -> Option<AbortSignal> {
        let run = self.run.lock().unwrap();
        run.as_ref().map(|run| run.controller.signal())
    }

    async fn handle_run_failure(self: &Arc<Self>, error: &anyhow::Error, aborted: bool) {
        let failure_message = {
            let shared = self.shared.lock().await;
            // The model that served the run when it started tags its
            // failures; a mid-run override change cannot re-attribute an
            // in-flight request to a model that never saw it.
            let model = self
                .run
                .lock()
                .unwrap()
                .as_ref()
                .map(|run| run.model.clone())
                .or_else(|| {
                    self.model_override
                        .lock()
                        .unwrap()
                        .as_ref()
                        .map(|routed| routed.model.clone())
                })
                .unwrap_or_else(|| shared.state.model.clone());
            crate::types::AssistantMessage {
                content: vec![crate::types::AssistantContent::Text(
                    crate::types::TextContent {
                        text: String::new(),
                        text_signature: None,
                    },
                )],
                api: model.api.clone(),
                provider: model.provider.clone(),
                model: model.id,
                response_model: None,
                response_id: None,
                diagnostics: if aborted {
                    None
                } else {
                    Some(vec![crate::types::assistant_message_diagnostic(
                        "agent_lifecycle_failure",
                        error,
                        Some(serde_json::json!({ "source": "run_with_lifecycle" })),
                    )])
                },
                usage: Usage::zero(),
                stop_reason: if aborted {
                    crate::types::StopReason::Aborted
                } else {
                    crate::types::StopReason::Error
                },
                error_message: Some(format!("{error:#}")),
                stop_reason_raw: None,
                timestamp: crate::now_ms(),
            }
        };
        {
            let mut shared = self.shared.lock().await;
            shared
                .state
                .error_message
                .clone_from(&failure_message.error_message);
        }
        // TS swallows listener errors on the failure path (`.catch(() => undefined)`).
        let _ = self
            .process_events(AgentEvent::MessageStart {
                message: AgentMessage::Standard(crate::types::Message::Assistant(
                    failure_message.clone(),
                )),
            })
            .await;
        let _ = self
            .process_events(AgentEvent::MessageEnd {
                message: AgentMessage::Standard(crate::types::Message::Assistant(
                    failure_message.clone(),
                )),
            })
            .await;
        let _ = self
            .process_events(AgentEvent::AgentEnd {
                aborted,
                messages: vec![AgentMessage::Standard(crate::types::Message::Assistant(
                    failure_message.clone(),
                ))],
            })
            .await;
    }

    fn loop_config(
        self: &Arc<Self>,
        shared: &Shared,
        skip_initial_steering_poll: bool,
        model_override: Option<&AgentModelOverride>,
    ) -> AgentLoopConfig {
        let skip_poll = Arc::new(std::sync::Mutex::new(skip_initial_steering_poll));
        let steering_inner = Arc::clone(self);
        let steering = {
            Arc::new(move || {
                let skip_poll = Arc::clone(&skip_poll);
                let inner = Arc::clone(&steering_inner);
                Box::pin(async move {
                    if *skip_poll.lock().unwrap() {
                        *skip_poll.lock().unwrap() = false;
                        return Ok(Vec::new());
                    }
                    Ok(inner.steering_queue.lock().unwrap().drain())
                }) as crate::BoxFut<'static, anyhow::Result<Vec<AgentMessage>>>
            }) as PollMessagesFn
        };
        let follow_up_inner = Arc::clone(self);
        let follow_up = {
            Arc::new(move || {
                let inner = Arc::clone(&follow_up_inner);
                Box::pin(async move { Ok(inner.follow_up_queue.lock().unwrap().drain()) })
                    as crate::BoxFut<'static, anyhow::Result<Vec<AgentMessage>>>
            }) as PollMessagesFn
        };
        let continuation = self.get_continuation_messages.lock().unwrap().clone();
        let should_stop_after_turn = self.should_stop_after_turn.clone();

        let (model, reasoning) = match model_override {
            Some(routed) => (routed.model.clone(), routed.thinking_level),
            None => (shared.state.model.clone(), shared.state.thinking_level),
        };
        let mut config = AgentLoopConfig::new(model, Arc::clone(&self.convert_to_llm));
        config.api_key = None;
        config.temperature = None;
        config.max_tokens = None;
        config.reasoning = reasoning;
        config.session_id.clone_from(&self.session_id);
        config.transport = self.transport;
        config.transform_context.clone_from(&self.transform_context);
        config.get_api_key.clone_from(&self.get_api_key);
        config.should_stop_after_turn = should_stop_after_turn;
        config
            .should_stop_before_turn
            .clone_from(&self.should_stop_before_turn);
        config.get_steering_messages = Some(steering);
        config.get_follow_up_messages = Some(follow_up);
        config.get_continuation_messages = continuation;
        config
            .refresh_context
            .clone_from(&self.refresh_context.lock().unwrap());
        config.tool_execution = self.tool_execution;
        config.tool_progress = self.tool_progress;
        config.before_tool_call.clone_from(&self.before_tool_call);
        config.after_tool_call.clone_from(&self.after_tool_call);
        config
    }

    /// Claims the run slot with the run's model snapshot, or fails when a run is active.
    pub(super) async fn claim_run(&self) -> anyhow::Result<RunClaim> {
        let admission = self.admission.lock().await;
        // The run's model-override snapshot, read once: a concurrent
        // `set_model_override` cannot split the run's model from its request fields.
        // Read before the run lock: the shared lock awaits, a std guard must never ride it.
        let run_override: Option<AgentModelOverride> = self.model_override.lock().unwrap().clone();
        let run_model = {
            let shared = self.shared.lock().await;
            run_override
                .as_ref()
                .map_or_else(|| shared.state.model.clone(), |routed| routed.model.clone())
        };
        let mut run = self.run.lock().unwrap();
        if run.is_some() {
            // Typed as the busy refusal (the same message): callers that
            // lost the run slot between their own check and this one
            // classify the refusal instead of matching text.
            return Err(anyhow::Error::new(AgentContinueError::new(
                AgentContinueErrorCode::Busy,
                "Agent is already processing.",
            )));
        }
        let controller = AbortController::new();
        let signal = controller.signal();
        let (idle_tx, _idle_rx) = watch::channel(false);
        *run = Some(ActiveRun {
            controller,
            idle_tx,
            model: run_model,
        });
        drop(admission);
        Ok(RunClaim {
            signal,
            model_override: run_override,
        })
    }

    fn release_run(&self) {
        if let Some(active) = self.run.lock().unwrap().take() {
            let _ = active.idle_tx.send(true);
        }
    }

    pub(super) async fn run_with_lifecycle<F, Fut>(
        self: &Arc<Self>,
        claim: RunClaim,
        executor: F,
    ) -> anyhow::Result<()>
    where
        F: FnOnce(AbortSignal, Option<AgentModelOverride>) -> Fut,
        Fut: std::future::Future<Output = anyhow::Result<()>>,
    {
        let run_end = RunEndGuard(Some(Arc::clone(self)));
        {
            let mut shared = self.shared.lock().await;
            shared.state.is_streaming = true;
            shared.state.streaming_message = None;
            shared.state.error_message = None;
        }
        if let Some(on_run_start) = &self.on_run_start {
            on_run_start();
        }

        let result = executor(claim.signal, claim.model_override).await;
        if let Err(error) = &result {
            let aborted = self
                .current_signal()
                .is_some_and(|signal| signal.is_aborted());
            self.handle_run_failure(error, aborted).await;
        }

        run_end.settle().await;
        result
    }

    async fn run_prompt_messages(
        self: &Arc<Self>,
        claim: RunClaim,
        messages: Vec<AgentMessage>,
        skip_initial_steering_poll: bool,
    ) -> anyhow::Result<()> {
        self.run_prompt_messages_with_start_signal(
            claim,
            messages,
            skip_initial_steering_poll,
            None,
        )
        .await
    }

    /// The same run, firing `started` once the run registers.
    async fn run_prompt_messages_with_start_signal(
        self: &Arc<Self>,
        claim: RunClaim,
        messages: Vec<AgentMessage>,
        skip_initial_steering_poll: bool,
        started: Option<tokio::sync::oneshot::Sender<()>>,
    ) -> anyhow::Result<()> {
        let inner = Arc::clone(self);
        self.run_with_lifecycle(claim, |signal, model_override| async move {
            if let Some(started) = started {
                let _ = started.send(());
            }
            let (context, config) = {
                let shared = inner.shared.lock().await;
                (
                    Self::snapshot_locked(&shared),
                    inner.loop_config(&shared, skip_initial_steering_poll, model_override.as_ref()),
                )
            };
            let emit: AgentEventSink = {
                let inner = Arc::clone(&inner);
                Arc::new(move |event| {
                    let inner = Arc::clone(&inner);
                    Box::pin(async move { inner.process_events(event).await })
                })
            };
            crate::agent_loop::run_agent_loop(
                messages,
                context,
                &config,
                emit,
                Some(&signal),
                inner.stream_fn.as_ref(),
            )
            .await
            .map(|_| ())
        })
        .await
    }

    async fn run_continuation(self: &Arc<Self>) -> anyhow::Result<()> {
        let claim = self.claim_run().await?;
        let inner = Arc::clone(self);
        self.run_with_lifecycle(claim, |signal, model_override| async move {
            let (context, config) = {
                let shared = inner.shared.lock().await;
                (
                    Self::snapshot_locked(&shared),
                    inner.loop_config(&shared, false, model_override.as_ref()),
                )
            };
            let emit: AgentEventSink = {
                let inner = Arc::clone(&inner);
                Arc::new(move |event| {
                    let inner = Arc::clone(&inner);
                    Box::pin(async move { inner.process_events(event).await })
                })
            };
            crate::agent_loop::run_agent_loop_continue(
                context,
                &config,
                emit,
                Some(&signal),
                inner.stream_fn.as_ref(),
            )
            .await
            .map(|_| ())
        })
        .await
    }

    /// Drains queued steering/follow-up messages as a run. Returns whether
    /// a run was started.
    async fn run_queued_messages(self: &Arc<Self>) -> anyhow::Result<bool> {
        // Claim before draining: a caller that loses the run slot to a
        // concurrent run must leave the queues for that run to deliver.
        let claim = self.claim_run().await?;
        let queued_steering = self.steering_queue.lock().unwrap().drain();
        let (messages, skip_initial_steering_poll) = if queued_steering.is_empty() {
            (self.follow_up_queue.lock().unwrap().drain(), false)
        } else {
            (queued_steering, true)
        };
        if messages.is_empty() {
            self.release_run();
            return Ok(false);
        }
        self.run_prompt_messages(claim, messages, skip_initial_steering_poll)
            .await?;
        Ok(true)
    }

    fn normalize_prompt_input(input: AgentPromptInput) -> Vec<AgentMessage> {
        match input {
            AgentPromptInput::Messages(messages) => messages,
            AgentPromptInput::Text { text, images } => {
                let mut content = vec![crate::types::UserPart::Text(crate::types::TextContent {
                    text,
                    text_signature: None,
                })];
                for image in images {
                    content.push(crate::types::UserPart::Image(image));
                }
                vec![AgentMessage::Standard(crate::types::Message::User(
                    crate::types::UserMessage {
                        content: crate::types::UserContent::Parts(content),
                        timestamp: crate::now_ms(),
                    },
                ))]
            }
        }
    }
}

impl Agent {
    /// The loop's provider stream function (the side-thread clone passes the
    /// same function to its own loop).
    #[must_use]
    pub fn stream_fn(&self) -> Option<&StreamFn> {
        self.inner.stream_fn.as_ref()
    }

    #[must_use]
    pub fn signal(&self) -> Option<AbortSignal> {
        self.inner.current_signal()
    }

    /// Whether a run occupies the active-run slot: the slot is taken before
    /// `is_streaming` flips and released after it clears, so a busy decision
    /// that must not fall into either window consults this beside the
    /// streaming state.
    ///
    /// # Panics
    ///
    /// Panics if the `run` mutex is poisoned.
    #[must_use]
    pub fn has_active_run(&self) -> bool {
        self.inner.run.lock().unwrap().is_some()
    }

    /// # Panics
    ///
    /// Panics if the `run` mutex is poisoned.
    pub fn abort(&self) {
        if let Some(run) = self.inner.run.lock().unwrap().as_ref() {
            run.controller.abort();
        }
    }

    /// Reserve an idle boundary until the returned guard is dropped.
    ///
    /// Existing runs finish normally, including tools and internal follow-ups.
    /// New run admission waits for this reservation; steering and follow-up
    /// enqueue remain independent. Callers must not await model planning or
    /// contended storage locks while holding the guard.
    ///
    /// # Panics
    ///
    /// Panics if the active-run mutex is poisoned.
    pub async fn reserve_idle(&self) -> tokio::sync::MutexGuard<'_, ()> {
        loop {
            let admission = self.inner.admission.lock().await;
            if self.inner.run.lock().unwrap().is_none() {
                return admission;
            }
            drop(admission);
            self.wait_for_idle().await;
        }
    }

    /// Resolve when the current run and all awaited event listeners have finished.
    ///
    /// # Panics
    ///
    /// Panics if the `run` mutex is poisoned.
    pub async fn wait_for_idle(&self) {
        let idle_rx = {
            let run = self.inner.run.lock().unwrap();
            run.as_ref().map(|run| run.idle_tx.subscribe())
        };
        let Some(mut idle_rx) = idle_rx else {
            return;
        };
        loop {
            if *idle_rx.borrow_and_update() {
                return;
            }
            if idle_rx.changed().await.is_err() {
                // The active run slot was taken (finished) without a final
                // notification; treat as idle.
                return;
            }
        }
    }

    /// Run the loop with a new prompt.
    ///
    /// # Errors
    ///
    /// Errors when a run is already active, or with the started run's failure.
    ///
    /// # Panics
    ///
    /// Panics if the `run` mutex is poisoned.
    pub async fn prompt(&self, input: impl Into<AgentPromptInput>) -> anyhow::Result<()> {
        self.prompt_with_start_signal(input, None).await
    }

    /// Run the prompt inline and optionally signal registration before the
    /// first turn. The caller still receives the final result of this run.
    ///
    /// # Errors
    ///
    /// Returns the admission error or the started run's failure.
    ///
    /// # Panics
    ///
    /// Panics if the `run` mutex is poisoned.
    pub async fn prompt_with_start_signal(
        &self,
        input: impl Into<AgentPromptInput>,
        started: Option<tokio::sync::oneshot::Sender<()>>,
    ) -> anyhow::Result<()> {
        if self.inner.run.lock().unwrap().is_some() {
            // The busy refusal is TYPED (the same message text): a caller
            // that lost the run slot between its own check and this one
            // classifies it instead of matching text.
            return Err(anyhow::Error::new(AgentContinueError::new(
                AgentContinueErrorCode::Busy,
                "Agent is already processing a prompt. Use steer() or followUp() to queue messages, or wait for completion.",
            )));
        }
        let messages = AgentInner::normalize_prompt_input(input.into());
        let claim = self.inner.claim_run().await?;
        self.inner
            .run_prompt_messages_with_start_signal(claim, messages, false, started)
            .await
    }

    /// Admit the prompt, return once its run registers, and let the run
    /// settle on its own; later failures ride the events, not this result.
    ///
    /// # Errors
    ///
    /// Errors when a run is already active, or the run refuses to start after admission.
    ///
    /// # Panics
    ///
    /// Panics if the `run` mutex is poisoned.
    pub async fn prompt_until_accepted(
        &self,
        input: impl Into<AgentPromptInput>,
    ) -> anyhow::Result<()> {
        if self.inner.run.lock().unwrap().is_some() {
            // The busy refusal is TYPED (the same message text): a caller
            // that lost the run slot between its own check and this one
            // classifies it instead of matching text.
            return Err(anyhow::Error::new(AgentContinueError::new(
                AgentContinueErrorCode::Busy,
                "Agent is already processing a prompt. Use steer() or followUp() to queue messages, or wait for completion.",
            )));
        }
        let messages = AgentInner::normalize_prompt_input(input.into());
        let inner = Arc::clone(&self.inner);
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (failed_tx, failed_rx) = tokio::sync::oneshot::channel::<anyhow::Error>();
        tokio::spawn(async move {
            let result = async {
                let claim = inner.claim_run().await?;
                inner
                    .run_prompt_messages_with_start_signal(claim, messages, false, Some(started_tx))
                    .await
            }
            .await;
            if let Err(error) = result {
                let _ = failed_tx.send(error);
            }
        });
        // A dropped start signal means the run refused to start before its
        // executor ran; the failure channel carries the refusal.
        if started_rx.await.is_ok() {
            return Ok(());
        }
        Err(failed_rx
            .await
            .expect("a dropped start signal answers with the refusal"))
    }

    /// Continue from the current context.
    ///
    /// Downcast failures with `error.downcast_ref::<AgentContinueError>()`.
    ///
    /// # Errors
    ///
    /// Returns an [`AgentContinueError`] in `anyhow::Error`: `Busy` or
    /// `NothingToContinue`; queued-message errors propagate too.
    ///
    /// # Panics
    ///
    /// Panics if the `run` mutex is poisoned.
    pub async fn continue_run(&self) -> anyhow::Result<()> {
        if self.inner.run.lock().unwrap().is_some() {
            return Err(anyhow::Error::new(AgentContinueError::new(
                AgentContinueErrorCode::Busy,
                "Agent is already processing. Wait for completion before continuing.",
            )));
        }

        let last_message = {
            let shared = self.inner.shared.lock().await;
            shared.state.messages.last().cloned()
        };

        let Some(last_message) = last_message else {
            if self.inner.run_queued_messages().await? {
                return Ok(());
            }
            return Err(anyhow::Error::new(AgentContinueError::new(
                AgentContinueErrorCode::NothingToContinue,
                "No messages to continue from",
            )));
        };

        let role = last_message.role().to_string();
        if role == "assistant" {
            if self.inner.run_queued_messages().await? {
                return Ok(());
            }
            return Err(anyhow::Error::new(AgentContinueError::new(
                AgentContinueErrorCode::NothingToContinue,
                "Cannot continue from message role: assistant",
            )));
        }

        if role == "custom" && self.inner.run_queued_messages().await? {
            return Ok(());
        }

        self.inner.run_continuation().await
    }
}
