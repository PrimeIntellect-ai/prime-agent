//! Owns agent state, the steering/follow-up message queues, event listeners,
//! and the active-run lifecycle. The low-level loop comes from
//! [`crate::agent_loop`]; every event the loop emits is reduced into state here
//! and then awaited by listeners in subscription order.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use tokio::sync::watch;

use crate::abort::{AbortController, AbortSignal};
use crate::agent_loop::{
    AfterToolCallFn, AgentEventSink, AgentLoopConfig, BeforeToolCallFn, ConvertToLlmFn,
    GetContinuationMessagesFn, PollMessagesFn, RefreshContextFn, ShouldStopAfterTurnFn,
    ShouldStopBeforeTurnFn, TransformContextFn,
};
use crate::stream::StreamFn;
use crate::types::{
    AgentEvent, AgentMessage, AgentTool, ImageContent, Model, ThinkingLevel, ToolExecutionMode,
    ToolProgressCadence, Usage,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum QueueMode {
    All,
    #[default]
    OneAtATime,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum AgentContinueErrorCode {
    #[error("busy")]
    Busy,
    #[error("nothing-to-continue")]
    NothingToContinue,
}

/// Model that serves the LLM requests of a routed run, with per-request
/// fields clamped for it.
#[derive(Debug, Clone, PartialEq)]
pub struct AgentModelOverride {
    pub model: Model,
    pub thinking_level: ThinkingLevel,
}

/// Typed precondition failure from [`Agent::continue_run`], so callers
/// classify by code instead of message text.
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct AgentContinueError {
    pub code: AgentContinueErrorCode,
    message: String,
}

impl AgentContinueError {
    fn new(code: AgentContinueErrorCode, message: impl Into<String>) -> Self {
        AgentContinueError {
            code,
            message: message.into(),
        }
    }

    /// The busy refusal with the caller's message: the shared typed form
    /// every slot-refusal bail uses (callers classify the refusal instead
    /// of matching text).
    #[must_use]
    pub fn busy(message: impl Into<String>) -> Self {
        Self::new(AgentContinueErrorCode::Busy, message)
    }
}

#[derive(Clone)]
pub struct AgentStateSnapshot {
    pub system_prompt: String,
    pub model: Model,
    pub thinking_level: ThinkingLevel,
    pub tools: Vec<Arc<dyn AgentTool>>,
    pub messages: Vec<AgentMessage>,
    pub is_streaming: bool,
    pub streaming_message: Option<AgentMessage>,
    pub pending_tool_calls: HashSet<String>,
    pub error_message: Option<String>,
}

#[derive(Default)]
pub struct AgentInitialState {
    pub system_prompt: Option<String>,
    pub model: Option<Model>,
    pub thinking_level: Option<ThinkingLevel>,
    pub tools: Option<Vec<Arc<dyn AgentTool>>>,
    pub messages: Option<Vec<AgentMessage>>,
}

/// Options for constructing an [`Agent`]. The loop's request surface
/// (temperature, max tokens, reasoning, session id, API key) is carried by
/// [`crate::agent_loop::AgentLoopConfig`] / [`crate::stream::StreamRequestOptions`].
#[derive(Default)]
pub struct AgentOptions {
    pub initial_state: AgentInitialState,
    pub convert_to_llm: Option<ConvertToLlmFn>,
    pub transform_context: Option<TransformContextFn>,
    pub stream_fn: Option<StreamFn>,
    pub get_api_key: Option<crate::agent_loop::GetApiKeyFn>,
    pub before_tool_call: Option<BeforeToolCallFn>,
    pub after_tool_call: Option<AfterToolCallFn>,
    pub should_stop_after_turn: Option<ShouldStopAfterTurnFn>,
    pub should_stop_before_turn: Option<ShouldStopBeforeTurnFn>,
    pub get_continuation_messages: Option<GetContinuationMessagesFn>,
    pub steering_mode: Option<QueueMode>,
    pub follow_up_mode: Option<QueueMode>,
    pub session_id: Option<String>,
    /// The transport every request of this agent asks for (TS `AgentOptions.transport`).
    pub transport: Option<crate::types::Transport>,
    pub tool_execution: Option<ToolExecutionMode>,
    /// Heartbeat cadence for in-flight tool calls; `None` keeps the 60s
    /// default tick.
    pub tool_progress: Option<ToolProgressCadence>,
    pub on_run_start: Option<crate::agent_loop::OnRunStartFn>,
}

struct MutableAgentState {
    system_prompt: String,
    model: Model,
    thinking_level: ThinkingLevel,
    tools: Vec<Arc<dyn AgentTool>>,
    messages: Vec<AgentMessage>,
    is_streaming: bool,
    streaming_message: Option<Arc<AgentMessage>>,
    pending_tool_calls: HashSet<String>,
    error_message: Option<String>,
}

impl Default for MutableAgentState {
    fn default() -> Self {
        MutableAgentState {
            system_prompt: String::new(),
            model: Model::unknown(),
            thinking_level: ThinkingLevel::Off,
            tools: Vec::new(),
            messages: Vec::new(),
            is_streaming: false,
            streaming_message: None,
            pending_tool_calls: HashSet::new(),
            error_message: None,
        }
    }
}

struct PendingMessageQueue {
    mode: QueueMode,
    batches: Vec<Vec<AgentMessage>>,
}

impl PendingMessageQueue {
    fn new(mode: QueueMode) -> Self {
        PendingMessageQueue {
            mode,
            batches: Vec::new(),
        }
    }

    fn enqueue(&mut self, message: AgentMessageBatch) {
        match message {
            AgentMessageBatch::Single(message) => self.batches.push(vec![message]),
            AgentMessageBatch::Batch(messages) => {
                if !messages.is_empty() {
                    self.batches.push(messages);
                }
            }
        }
    }

    fn has_items(&self) -> bool {
        !self.batches.is_empty()
    }

    fn drain(&mut self) -> Vec<AgentMessage> {
        if self.mode == QueueMode::All {
            let drained: Vec<AgentMessage> = self.batches.drain(..).flatten().collect();
            return drained;
        }
        if let Some(first) = self.batches.first().cloned() {
            self.batches.remove(0);
            return first;
        }
        Vec::new()
    }

    fn clear(&mut self) {
        self.batches.clear();
    }

    fn remove_where(&mut self, predicate: &dyn Fn(&AgentMessage) -> bool) -> Vec<AgentMessage> {
        let mut removed: Vec<AgentMessage> = Vec::new();
        let mut retained: Vec<Vec<AgentMessage>> = Vec::new();
        for batch in self.batches.drain(..) {
            if batch.iter().any(predicate) {
                removed.extend(batch);
            } else {
                retained.push(batch);
            }
        }
        self.batches = retained;
        removed
    }
}

/// One queued batch's text preview: the text of the batch's user
/// messages (text parts concatenated).
fn batch_preview(batch: &[AgentMessage]) -> String {
    batch
        .iter()
        .filter_map(|message| match message {
            AgentMessage::Standard(crate::types::Message::User(user)) => {
                let text = match &user.content {
                    crate::types::UserContent::Text(text) => Some(text.clone()),
                    crate::types::UserContent::Parts(parts) => {
                        let text: Vec<&str> = parts
                            .iter()
                            .filter_map(|part| match part {
                                crate::types::UserPart::Text(text) => Some(text.text.as_str()),
                                crate::types::UserPart::Image(_)
                                | crate::types::UserPart::Video(_) => None,
                            })
                            .collect();
                        (!text.is_empty()).then(|| text.join(" "))
                    }
                };
                text
            }
            _ => None,
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// One or a batch of messages queued through `steer`/`followUp`.
// Boxing both arms would complicate every call site for no memory benefit.
#[allow(clippy::large_enum_variant)]
pub enum AgentMessageBatch {
    Single(AgentMessage),
    Batch(Vec<AgentMessage>),
}

impl From<AgentMessage> for AgentMessageBatch {
    fn from(message: AgentMessage) -> Self {
        AgentMessageBatch::Single(message)
    }
}

impl From<Vec<AgentMessage>> for AgentMessageBatch {
    fn from(messages: Vec<AgentMessage>) -> Self {
        AgentMessageBatch::Batch(messages)
    }
}

pub enum AgentPromptInput {
    Messages(Vec<AgentMessage>),
    Text {
        text: String,
        images: Vec<ImageContent>,
    },
}

impl AgentPromptInput {
    pub fn text(text: impl Into<String>) -> Self {
        AgentPromptInput::Text {
            text: text.into(),
            images: Vec::new(),
        }
    }
}

impl From<&str> for AgentPromptInput {
    fn from(text: &str) -> Self {
        AgentPromptInput::text(text)
    }
}

impl From<AgentMessage> for AgentPromptInput {
    fn from(message: AgentMessage) -> Self {
        AgentPromptInput::Messages(vec![message])
    }
}

impl From<Vec<AgentMessage>> for AgentPromptInput {
    fn from(messages: Vec<AgentMessage>) -> Self {
        AgentPromptInput::Messages(messages)
    }
}

type AgentEventListener = Arc<
    dyn Fn(AgentEvent, AbortSignal) -> crate::BoxFut<'static, anyhow::Result<()>> + Send + Sync,
>;

/// Rewrites one `MessageEnd` row just before it lands in agent state and
/// before listeners see the event: the session engine installs it to
/// apply rows parked ahead of their landing message (late
/// `agent_message.send` receipts), so live state and the persistence
/// listener's row both carry the rewrite.
pub type MessageEndTransformFn =
    Arc<dyn Fn(AgentMessage) -> crate::BoxFut<'static, AgentMessage> + Send + Sync>;

/// Unsubscribe handle: dropping it does NOT unsubscribe; call
/// [`Subscription::unsubscribe`] explicitly to remove the listener.
pub struct Subscription {
    agent: Option<Arc<AgentInner>>,
    id: u64,
}

impl Subscription {
    /// Remove the listener this handle owns.
    pub async fn unsubscribe(mut self) {
        if let Some(agent) = self.agent.take() {
            agent.remove_listener(self.id).await;
        }
    }
}

struct Shared {
    state: MutableAgentState,
    listeners: Vec<(u64, AgentEventListener)>,
    next_listener_id: u64,
}

struct ActiveRun {
    controller: AbortController,
    idle_tx: watch::Sender<bool>,
    /// Model serving the run when it started; failures stay attributed to it.
    model: Model,
}

/// An owned run slot: the claimed run's abort signal and model-override snapshot.
struct RunClaim {
    signal: AbortSignal,
    model_override: Option<AgentModelOverride>,
}

impl Shared {
    fn end_stream(&mut self) {
        self.state.is_streaming = false;
        self.state.streaming_message = None;
        self.state.pending_tool_calls.clear();
    }
}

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

struct AgentInner {
    /// Serializes state reduction and listener delivery without holding the
    /// state lock across callbacks that may read or restore that state.
    event_delivery: tokio::sync::Mutex<()>,
    shared: tokio::sync::Mutex<Shared>,
    steering_queue: Mutex<PendingMessageQueue>,
    follow_up_queue: Mutex<PendingMessageQueue>,
    /// Active-run bookkeeping. A plain mutex: never held across awaits.
    run: Mutex<Option<ActiveRun>>,
    /// Serializes run admission with idle-only context commits.
    admission: tokio::sync::Mutex<()>,
    convert_to_llm: ConvertToLlmFn,
    transform_context: Option<TransformContextFn>,
    stream_fn: Option<StreamFn>,
    get_api_key: Option<crate::agent_loop::GetApiKeyFn>,
    before_tool_call: Option<BeforeToolCallFn>,
    after_tool_call: Option<AfterToolCallFn>,
    should_stop_after_turn: Option<ShouldStopAfterTurnFn>,
    should_stop_before_turn: Option<ShouldStopBeforeTurnFn>,
    /// The natural-turn-end continuation hook: settable after construction so the session engine
    /// can install it. A plain mutex: cloned at run-config build, never held across an await.
    get_continuation_messages: Mutex<Option<GetContinuationMessagesFn>>,
    refresh_context: Mutex<Option<RefreshContextFn>>,
    /// The `MessageEnd` landing transform: settable after construction so
    /// the session engine can install it. A plain mutex: cloned at event
    /// processing entry, never held across an await.
    message_end_transform: Mutex<Option<MessageEndTransformFn>>,
    /// Per-run model override; the owner sets it right before starting a routed run and clears it
    /// before the next dispatch. A plain mutex: read at run-config build, never held across an
    /// await.
    model_override: Mutex<Option<AgentModelOverride>>,
    session_id: Option<String>,
    transport: Option<crate::types::Transport>,
    tool_execution: ToolExecutionMode,
    tool_progress: ToolProgressCadence,
    on_run_start: Option<crate::agent_loop::OnRunStartFn>,
}

impl AgentInner {
    async fn remove_listener(self: &Arc<Self>, id: u64) {
        let mut shared = self.shared.lock().await;
        shared
            .listeners
            .retain(|(listener_id, _)| *listener_id != id);
    }
}

impl AgentInner {
    fn current_signal(&self) -> Option<AbortSignal> {
        let run = self.run.lock().unwrap();
        run.as_ref().map(|run| run.controller.signal())
    }

    async fn process_events(self: &Arc<Self>, event: AgentEvent) -> anyhow::Result<()> {
        let _delivery = self.event_delivery.lock().await;
        let message_end_transform = self.message_end_transform.lock().unwrap().clone();
        let mut shared = self.shared.lock().await;
        // The landing transform rewrites a `MessageEnd` row under the same
        // shared lock as the state push: the row lands in state and reaches
        // every listener exactly once, already rewritten.
        let event = match (event, message_end_transform) {
            (AgentEvent::MessageEnd { message }, Some(transform)) => AgentEvent::MessageEnd {
                message: transform(message).await,
            },
            (event, _) => event,
        };

        match &event {
            AgentEvent::MessageStart { message } => {
                shared.state.streaming_message = Some(Arc::new(message.clone()));
            }
            AgentEvent::MessageUpdate { message, .. } => {
                shared.state.streaming_message = Some(Arc::clone(message));
            }
            AgentEvent::MessageEnd { message } => {
                shared.state.streaming_message = None;
                shared.state.messages.push(message.clone());
            }
            AgentEvent::ToolExecutionStart { tool_call_id, .. } => {
                shared.state.pending_tool_calls.insert(tool_call_id.clone());
            }
            AgentEvent::ToolExecutionEnd { tool_call_id, .. } => {
                shared.state.pending_tool_calls.remove(tool_call_id);
            }
            AgentEvent::TurnEnd { message, .. } => {
                if let AgentMessage::Standard(crate::types::Message::Assistant(assistant)) = message
                {
                    if let Some(error_message) = &assistant.error_message {
                        shared.state.error_message = Some(error_message.clone());
                    }
                }
            }
            AgentEvent::AgentEnd { .. } => {
                shared.state.streaming_message = None;
            }
            AgentEvent::AgentStart
            | AgentEvent::TurnStart
            | AgentEvent::ToolExecutionUpdate { .. }
            | AgentEvent::ToolExecutionProgress { .. } => {}
        }

        let Some(signal) = self.current_signal() else {
            return Err(anyhow::anyhow!("Agent listener invoked outside active run"));
        };

        let listeners: Vec<AgentEventListener> = shared
            .listeners
            .iter()
            .map(|(_, listener)| Arc::clone(listener))
            .collect();
        drop(shared);
        for listener in listeners {
            listener(event.clone(), signal.clone()).await?;
        }
        Ok(())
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

    fn snapshot_locked(shared: &Shared) -> crate::types::AgentContext {
        crate::types::AgentContext {
            system_prompt: shared.state.system_prompt.clone(),
            messages: shared.state.messages.clone(),
            tools: shared.state.tools.clone(),
        }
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
    async fn claim_run(&self) -> anyhow::Result<RunClaim> {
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

    async fn run_with_lifecycle<F, Fut>(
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

pub struct Agent {
    inner: Arc<AgentInner>,
}

impl Agent {
    pub fn new(options: AgentOptions) -> Self {
        let initial = options.initial_state;
        let state = MutableAgentState {
            system_prompt: initial.system_prompt.unwrap_or_default(),
            model: initial.model.unwrap_or_else(Model::unknown),
            thinking_level: initial.thinking_level.unwrap_or(ThinkingLevel::Off),
            tools: initial.tools.unwrap_or_default(),
            messages: initial.messages.unwrap_or_default(),
            ..MutableAgentState::default()
        };
        let inner = Arc::new(AgentInner {
            event_delivery: tokio::sync::Mutex::new(()),
            shared: tokio::sync::Mutex::new(Shared {
                state,
                listeners: Vec::new(),
                next_listener_id: 0,
            }),
            steering_queue: Mutex::new(PendingMessageQueue::new(
                options.steering_mode.unwrap_or(QueueMode::OneAtATime),
            )),
            follow_up_queue: Mutex::new(PendingMessageQueue::new(
                options.follow_up_mode.unwrap_or(QueueMode::OneAtATime),
            )),
            run: Mutex::new(None),
            admission: tokio::sync::Mutex::new(()),
            convert_to_llm: options
                .convert_to_llm
                .unwrap_or_else(AgentLoopConfig::default_convert_to_llm),
            transform_context: options.transform_context,
            stream_fn: options.stream_fn,
            get_api_key: options.get_api_key,
            before_tool_call: options.before_tool_call,
            after_tool_call: options.after_tool_call,
            should_stop_after_turn: options.should_stop_after_turn,
            should_stop_before_turn: options.should_stop_before_turn,
            get_continuation_messages: Mutex::new(options.get_continuation_messages),
            refresh_context: Mutex::new(None),
            message_end_transform: Mutex::new(None),
            model_override: Mutex::new(None),
            session_id: options.session_id,
            transport: options.transport,
            tool_execution: options
                .tool_execution
                .unwrap_or(ToolExecutionMode::Parallel),
            tool_progress: options.tool_progress.unwrap_or_default(),
            on_run_start: options.on_run_start,
        });
        Agent { inner }
    }

    fn from_inner(inner: Arc<AgentInner>) -> Self {
        Agent { inner }
    }

    /// Subscribe to agent lifecycle events.
    ///
    /// Listener futures are awaited in subscription order; a failing listener
    /// fails the run. The agent becomes idle only after all listeners finish.
    pub async fn subscribe<F>(&self, listener: F) -> Subscription
    where
        F: Fn(AgentEvent, AbortSignal) -> crate::BoxFut<'static, anyhow::Result<()>>
            + Send
            + Sync
            + 'static,
    {
        let mut shared = self.inner.shared.lock().await;
        let id = shared.next_listener_id;
        shared.next_listener_id += 1;
        shared.listeners.push((id, Arc::new(listener)));
        drop(shared);
        Subscription {
            agent: Some(Arc::clone(&self.inner)),
            id,
        }
    }

    /// Unsubscribe by the id returned from [`Agent::subscribe`] (for callers
    /// not holding a [`Subscription`] guard).
    pub async fn unsubscribe(&self, id: u64) {
        let mut shared = self.inner.shared.lock().await;
        shared
            .listeners
            .retain(|(listener_id, _)| *listener_id != id);
    }

    /// The session identity every request of this agent carries.
    #[must_use]
    pub fn session_id(&self) -> Option<&str> {
        self.inner.session_id.as_deref()
    }

    pub async fn state(&self) -> AgentStateSnapshot {
        let shared = self.inner.shared.lock().await;
        AgentStateSnapshot {
            system_prompt: shared.state.system_prompt.clone(),
            model: shared.state.model.clone(),
            thinking_level: shared.state.thinking_level,
            tools: shared.state.tools.clone(),
            messages: shared.state.messages.clone(),
            is_streaming: shared.state.is_streaming,
            streaming_message: shared.state.streaming_message.as_deref().cloned(),
            pending_tool_calls: shared.state.pending_tool_calls.clone(),
            error_message: shared.state.error_message.clone(),
        }
    }

    pub async fn system_prompt(&self) -> String {
        self.inner.shared.lock().await.state.system_prompt.clone()
    }

    pub async fn set_system_prompt(&self, system_prompt: impl Into<String>) {
        self.inner.shared.lock().await.state.system_prompt = system_prompt.into();
    }

    pub async fn set_model(&self, model: Model) {
        self.inner.shared.lock().await.state.model = model;
    }

    pub async fn set_thinking_level(&self, level: ThinkingLevel) {
        self.inner.shared.lock().await.state.thinking_level = level;
    }

    /// Set the model and the requested reasoning level in ONE state-lock
    /// acquisition: the loop snapshots both fields together, so a turn
    /// admitted mid-switch can never observe the new model with the old level.
    pub async fn set_model_and_thinking_level(&self, model: Model, thinking_level: ThinkingLevel) {
        let mut shared = self.inner.shared.lock().await;
        shared.state.model = model;
        shared.state.thinking_level = thinking_level;
    }

    /// Per-run model override: `None` returns to the session model.
    pub fn set_model_override(&self, model_override: Option<AgentModelOverride>) {
        *self
            .inner
            .model_override
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = model_override;
    }

    pub fn model_override(&self) -> Option<AgentModelOverride> {
        self.inner
            .model_override
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub async fn set_tools(&self, tools: Vec<Arc<dyn AgentTool>>) {
        self.inner.shared.lock().await.state.tools = tools;
    }

    pub async fn set_messages(&self, messages: Vec<AgentMessage>) {
        self.inner.shared.lock().await.state.messages = messages;
    }

    /// Append rows to the transcript under ONE state lock (the atomic
    /// form of the `state()` + `set_messages` read-modify-write).
    pub async fn append_messages(&self, messages: Vec<AgentMessage>) {
        self.inner
            .shared
            .lock()
            .await
            .state
            .messages
            .extend(messages);
    }

    /// Mutate the transcript under ONE state lock (the atomic form of the
    /// `state()` + `set_messages` read-modify-write).
    pub async fn mutate_messages(&self, mutate: impl FnOnce(&mut Vec<AgentMessage>)) {
        mutate(&mut self.inner.shared.lock().await.state.messages);
    }

    /// # Panics
    ///
    /// Panics if the `steering_queue` mutex is poisoned.
    #[must_use]
    pub fn steering_mode(&self) -> QueueMode {
        self.inner.steering_queue.lock().unwrap().mode
    }

    /// # Panics
    ///
    /// Panics if the `steering_queue` mutex is poisoned.
    pub fn set_steering_mode(&self, mode: QueueMode) {
        self.inner.steering_queue.lock().unwrap().mode = mode;
    }

    /// # Panics
    ///
    /// Panics if the `follow_up_queue` mutex is poisoned.
    #[must_use]
    pub fn follow_up_mode(&self) -> QueueMode {
        self.inner.follow_up_queue.lock().unwrap().mode
    }

    /// Install the host's turn-start history refresh for subsequent runs.
    /// The loop snapshots this hook when a run starts.
    ///
    /// # Panics
    ///
    /// Panics if the refresh context mutex is poisoned.
    pub fn set_context_refresh_hook(&self, hook: Option<RefreshContextFn>) {
        *self.inner.refresh_context.lock().unwrap() = hook;
    }

    /// Install or replace the natural-turn-end continuation hook: the embedding that owns the
    /// goal/autonomous continuation policy wires it after the agent exists. `None` uninstalls the
    /// hook.
    ///
    /// # Panics
    ///
    /// Panics if the `get_continuation_messages` mutex is poisoned.
    pub fn set_continuation_hook(&self, hook: Option<GetContinuationMessagesFn>) {
        *self.inner.get_continuation_messages.lock().unwrap() = hook;
    }

    /// Install or replace the `MessageEnd` landing transform: the owner that
    /// parks rows ahead of their landing message (the session engine's
    /// late-receipt seam) wires it after the agent exists. `None` uninstalls
    /// the transform.
    ///
    /// # Panics
    ///
    /// Panics if the `message_end_transform` mutex is poisoned.
    pub fn set_message_end_transform(&self, transform: Option<MessageEndTransformFn>) {
        *self.inner.message_end_transform.lock().unwrap() = transform;
    }

    /// # Panics
    ///
    /// Panics if the `follow_up_queue` mutex is poisoned.
    pub fn set_follow_up_mode(&self, mode: QueueMode) {
        self.inner.follow_up_queue.lock().unwrap().mode = mode;
    }

    /// Queue a message batch to be injected after the current assistant turn finishes.
    ///
    /// # Panics
    ///
    /// Panics if the `steering_queue` mutex is poisoned.
    pub fn steer(&self, message: impl Into<AgentMessageBatch>) {
        self.inner
            .steering_queue
            .lock()
            .unwrap()
            .enqueue(message.into());
    }

    /// Queue a message batch to run only after the agent would otherwise stop.
    ///
    /// # Panics
    ///
    /// Panics if the `follow_up_queue` mutex is poisoned.
    pub fn follow_up(&self, message: impl Into<AgentMessageBatch>) {
        self.inner
            .follow_up_queue
            .lock()
            .unwrap()
            .enqueue(message.into());
    }

    /// # Panics
    ///
    /// Panics if the `steering_queue` mutex is poisoned.
    pub fn clear_steering_queue(&self) {
        self.inner.steering_queue.lock().unwrap().clear();
    }

    /// # Panics
    ///
    /// Panics if the `follow_up_queue` mutex is poisoned.
    pub fn clear_follow_up_queue(&self) {
        self.inner.follow_up_queue.lock().unwrap().clear();
    }

    /// Previews of the queued steering batches (TS
    /// `getSteeringMessagePreviews`): one text preview per queued batch,
    /// in queue order.
    ///
    /// # Panics
    ///
    /// Panics if the `steering_queue` mutex is poisoned.
    #[must_use]
    pub fn steering_previews(&self) -> Vec<String> {
        self.inner
            .steering_queue
            .lock()
            .unwrap()
            .batches
            .iter()
            .map(|batch| batch_preview(batch))
            .collect()
    }

    /// Previews of the queued follow-up batches: one text preview per queued batch, in queue order.
    ///
    /// # Panics
    ///
    /// Panics if the `follow_up_queue` mutex is poisoned.
    #[must_use]
    pub fn follow_up_previews(&self) -> Vec<String> {
        self.inner
            .follow_up_queue
            .lock()
            .unwrap()
            .batches
            .iter()
            .map(|batch| batch_preview(batch))
            .collect()
    }

    /// # Panics
    ///
    /// Panics if the `steering_queue` or `follow_up_queue` mutex is poisoned.
    pub fn remove_queued_messages(
        &self,
        predicate: impl Fn(&AgentMessage) -> bool,
    ) -> Vec<AgentMessage> {
        let mut removed = Vec::new();
        {
            let mut queue = self.inner.steering_queue.lock().unwrap();
            removed.extend(queue.remove_where(&predicate));
        }
        {
            let mut queue = self.inner.follow_up_queue.lock().unwrap();
            removed.extend(queue.remove_where(&predicate));
        }
        removed
    }

    /// # Panics
    ///
    /// Panics if the `steering_queue` or `follow_up_queue` mutex is poisoned.
    #[must_use]
    pub fn has_queued_messages(&self) -> bool {
        self.inner.steering_queue.lock().unwrap().has_items()
            || self.inner.follow_up_queue.lock().unwrap().has_items()
    }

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

    pub async fn reset(&self) {
        {
            let mut shared = self.inner.shared.lock().await;
            shared.state.messages.clear();
            shared.state.is_streaming = false;
            shared.state.streaming_message = None;
            shared.state.pending_tool_calls.clear();
            shared.state.error_message = None;
        }
        self.clear_follow_up_queue();
        self.clear_steering_queue();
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

    /// The loop's event sink for external embedding: forwards events through
    /// this agent's listener processing (the TS class keeps this private).
    #[must_use]
    pub fn event_sink(self: &Arc<Self>) -> AgentEventSink {
        let inner = Arc::clone(&self.inner);
        Arc::new(move |event| {
            let inner = Arc::clone(&inner);
            Box::pin(async move { inner.process_events(event).await })
        })
    }
}

impl Clone for Agent {
    fn clone(&self) -> Self {
        Agent::from_inner(Arc::clone(&self.inner))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_message_queue_all_mode_flattens() {
        let mut queue = PendingMessageQueue::new(QueueMode::All);
        queue.enqueue(AgentMessageBatch::Single(AgentMessage::user("a")));
        queue.enqueue(AgentMessageBatch::Batch(vec![
            AgentMessage::user("b"),
            AgentMessage::user("c"),
        ]));
        let drained = queue.drain();
        assert_eq!(drained.len(), 3);
        assert!(!queue.has_items());
    }

    #[test]
    fn pending_message_queue_one_at_a_time_keeps_batches() {
        let mut queue = PendingMessageQueue::new(QueueMode::OneAtATime);
        queue.enqueue(AgentMessageBatch::Single(AgentMessage::user("a")));
        queue.enqueue(AgentMessageBatch::Batch(vec![
            AgentMessage::user("b"),
            AgentMessage::user("c"),
        ]));
        let drained = queue.drain();
        assert_eq!(drained.len(), 1);
        assert!(queue.has_items());
        assert_eq!(queue.drain().len(), 2);
    }

    #[test]
    fn remove_where_drops_matching_batches() {
        let mut queue = PendingMessageQueue::new(QueueMode::OneAtATime);
        queue.enqueue(AgentMessageBatch::Single(AgentMessage::user("drop-me")));
        queue.enqueue(AgentMessageBatch::Single(AgentMessage::user("keep-me")));
        let removed = queue.remove_where(&|m| matches!(m, AgentMessage::Standard(crate::types::Message::User(u)) if matches!(&u.content, crate::types::UserContent::Text(t) if t.contains("drop"))));
        assert_eq!(removed.len(), 1);
        assert!(queue.has_items());
    }

    #[tokio::test]
    async fn awaited_listeners_can_read_and_restore_state_before_the_next_listener() {
        let agent = Agent::new(AgentOptions::default());
        let entered = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let callback_agent = agent.clone();
        let callback_entered = entered.clone();
        let first = agent
            .subscribe(move |_event, _signal| {
                let agent = callback_agent.clone();
                let entered = callback_entered.clone();
                Box::pin(async move {
                    entered.store(true, std::sync::atomic::Ordering::SeqCst);
                    let mut model = agent.state().await.model;
                    model.id = "restored-primary".to_string();
                    agent.set_model(model).await;
                    Ok(())
                })
            })
            .await;
        let callback_agent = agent.clone();
        let second = agent
            .subscribe(move |_event, _signal| {
                let agent = callback_agent.clone();
                Box::pin(async move {
                    assert_eq!(agent.state().await.model.id, "restored-primary");
                    Ok(())
                })
            })
            .await;
        let inner = agent.inner.clone();
        let claim = agent.inner.claim_run().await.unwrap();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            agent
                .inner
                .run_with_lifecycle(claim, move |_signal, _override| async move {
                    inner.process_events(AgentEvent::AgentStart).await
                }),
        )
        .await;
        assert!(entered.load(std::sync::atomic::Ordering::SeqCst));
        result
            .expect("awaited listener deadlocked on agent state")
            .unwrap();
        first.unsubscribe().await;
        second.unsubscribe().await;
    }

    #[tokio::test]
    async fn model_override_serves_the_run_and_keeps_the_session_model() {
        use std::sync::Mutex as StdMutex;

        fn model(id: &str) -> Model {
            Model {
                id: id.to_string(),
                name: id.to_string(),
                api: "anthropic-messages".to_string(),
                provider: "anthropic".to_string(),
                base_url: String::new(),
                reasoning: true,
                cost: crate::types::UsageCost::default(),
                context_window: 200_000,
                max_tokens: 8_192,
                max_tokens_explicit: false,
            }
        }

        let stream_requested = std::sync::Arc::new(StdMutex::new(Vec::<(
            String,
            crate::types::ThinkingLevel,
        )>::new()));
        let stream_fn: crate::stream::StreamFn = {
            let stream_requested = std::sync::Arc::clone(&stream_requested);
            std::sync::Arc::new(
                move |requested: Model,
                      _context: crate::stream::LlmContext,
                      options: crate::stream::StreamRequestOptions| {
                    stream_requested
                        .lock()
                        .unwrap()
                        .push((requested.id.clone(), options.reasoning));
                    let message = crate::types::AssistantMessage {
                        content: vec![crate::types::AssistantContent::Text(
                            crate::types::TextContent {
                                text: "ok".to_string(),
                                text_signature: None,
                            },
                        )],
                        api: requested.api,
                        provider: requested.provider,
                        model: requested.id,
                        response_model: None,
                        response_id: None,
                        diagnostics: None,
                        usage: Usage::zero(),
                        stop_reason: crate::types::StopReason::Stop,
                        error_message: None,
                        stop_reason_raw: None,
                        timestamp: 0,
                    };
                    Box::pin(async move {
                        let (handle, consumer) = crate::stream::event_stream();
                        handle.push(crate::stream::AssistantMessageEvent::Done {
                            reason: crate::types::StopReason::Stop,
                            message: message.clone(),
                        });
                        handle.end(Some(message));
                        Ok(Box::new(consumer) as Box<dyn crate::stream::ModelStream>)
                    })
                },
            )
        };

        let agent = Agent::new(AgentOptions {
            initial_state: AgentInitialState {
                model: Some(model("session-model")),
                thinking_level: Some(crate::types::ThinkingLevel::Off),
                system_prompt: Some("s".to_string()),
                ..Default::default()
            },
            stream_fn: Some(stream_fn),
            ..Default::default()
        });

        agent.set_model_override(Some(AgentModelOverride {
            model: model("image-model"),
            thinking_level: crate::types::ThinkingLevel::High,
        }));
        agent
            .prompt(AgentPromptInput::text("hi"))
            .await
            .expect("run");
        agent.wait_for_idle().await;

        let calls = stream_requested.lock().unwrap().clone();
        assert_eq!(
            calls,
            vec![("image-model".to_string(), crate::types::ThinkingLevel::High)]
        );
        let state = agent.state().await;
        assert_eq!(state.model.id, "session-model");

        agent.set_model_override(None);
        agent
            .prompt(AgentPromptInput::text("again"))
            .await
            .expect("run");
        agent.wait_for_idle().await;
        let calls = stream_requested.lock().unwrap().clone();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[1].0, "session-model");
        assert_eq!(calls[1].1, crate::types::ThinkingLevel::Off);
    }

    #[tokio::test]
    async fn failed_run_tags_the_override_model() {
        fn model(id: &str) -> Model {
            Model {
                id: id.to_string(),
                name: id.to_string(),
                api: "anthropic-messages".to_string(),
                provider: "anthropic".to_string(),
                base_url: String::new(),
                reasoning: true,
                cost: crate::types::UsageCost::default(),
                context_window: 200_000,
                max_tokens: 8_192,
                max_tokens_explicit: false,
            }
        }

        let stream_fn: crate::stream::StreamFn = std::sync::Arc::new(
            |_requested: Model,
             _context: crate::stream::LlmContext,
             _options: crate::stream::StreamRequestOptions| {
                Box::pin(async { Err(anyhow::anyhow!("provider exploded")) })
            },
        );
        let agent = Agent::new(AgentOptions {
            initial_state: AgentInitialState {
                model: Some(model("session-model")),
                thinking_level: Some(crate::types::ThinkingLevel::Off),
                system_prompt: Some("s".to_string()),
                ..Default::default()
            },
            stream_fn: Some(stream_fn),
            ..Default::default()
        });
        agent.set_model_override(Some(AgentModelOverride {
            model: model("image-model"),
            thinking_level: crate::types::ThinkingLevel::Off,
        }));
        let result = agent.prompt(AgentPromptInput::text("hi")).await;
        assert!(result.is_err(), "the failing provider errors the run");
        let state = agent.state().await;
        let failure = state
            .messages
            .iter()
            .rev()
            .find_map(|m| match m {
                crate::types::AgentMessage::Standard(crate::types::Message::Assistant(a)) => {
                    Some(a.clone())
                }
                _ => None,
            })
            .expect("the failure assistant row");
        assert_eq!(failure.model, "image-model");
        assert_eq!(failure.stop_reason, crate::types::StopReason::Error);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_model_switch_updates_the_model_and_level_atomically() {
        fn model(id: &str) -> Model {
            Model {
                id: id.to_string(),
                name: id.to_string(),
                api: "anthropic-messages".to_string(),
                provider: "anthropic".to_string(),
                base_url: String::new(),
                reasoning: true,
                cost: crate::types::UsageCost::default(),
                context_window: 200_000,
                max_tokens: 8_192,
                max_tokens_explicit: false,
            }
        }

        // The initial pair matches the writer's first target pair, so a
        // reader that samples before the writer's first update observes
        // a consistent state, not the boot default.
        let agent = Arc::new(Agent::new(AgentOptions {
            initial_state: AgentInitialState {
                model: Some(model("model-a")),
                thinking_level: Some(crate::types::ThinkingLevel::High),
                ..Default::default()
            },
            ..Default::default()
        }));
        let writer = Arc::clone(&agent);
        let switcher = tokio::spawn(async move {
            for _ in 0..2_000 {
                writer
                    .set_model_and_thinking_level(
                        model("model-a"),
                        crate::types::ThinkingLevel::High,
                    )
                    .await;
                writer
                    .set_model_and_thinking_level(
                        model("model-b"),
                        crate::types::ThinkingLevel::Off,
                    )
                    .await;
            }
        });
        let reader = Arc::clone(&agent);
        let observed = tokio::spawn(async move {
            let mut mixed = 0u64;
            let mut samples = 0u64;
            while samples < 20_000 {
                let state = reader.state().await;
                let mixed_state = (state.model.id == "model-a"
                    && state.thinking_level != crate::types::ThinkingLevel::High)
                    || (state.model.id == "model-b"
                        && state.thinking_level != crate::types::ThinkingLevel::Off);
                mixed += u64::from(mixed_state);
                samples += 1;
            }
            mixed
        });
        switcher.await.unwrap();
        let mixed = observed.await.unwrap();
        assert_eq!(
            mixed, 0,
            "every snapshot carries a consistent (model, level) pair"
        );
    }

    #[tokio::test]
    async fn a_run_claimed_while_continue_run_starts_leaves_the_queue_intact() {
        fn poll_once<F: std::future::Future>(
            future: std::pin::Pin<&mut F>,
        ) -> std::task::Poll<F::Output> {
            future.poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
        }

        let agent = Agent::new(AgentOptions::default());
        agent.steer(AgentMessage::user("queued steer"));

        // The tokio mutex hands the lock to waiters in arrival order, so holding it
        // fixes the interleaving: continue_run parks first, the racing claim parks
        // behind it while holding run admission.
        let shared = agent.inner.shared.lock().await;
        let mut continuing = std::pin::pin!(agent.continue_run());
        assert!(poll_once(continuing.as_mut()).is_pending());
        let mut claiming = std::pin::pin!(agent.inner.claim_run());
        assert!(poll_once(claiming.as_mut()).is_pending());
        drop(shared);

        // continue_run passes its entry check and parks on admission; the racing
        // claim then takes the run slot.
        assert!(poll_once(continuing.as_mut()).is_pending());
        let std::task::Poll::Ready(Ok(_claim)) = poll_once(claiming.as_mut()) else {
            panic!("the racing claim takes the free run slot");
        };

        assert!(
            continuing.await.is_err(),
            "the racing claim owns the run slot"
        );
        assert!(
            agent.has_queued_messages(),
            "a continue_run that loses the run slot must leave the queued steer queued"
        );
    }

    #[tokio::test]
    async fn a_panicking_or_dropped_run_frees_the_slot_for_the_next_prompt() {
        type StreamFuture =
            crate::BoxFut<'static, anyhow::Result<Box<dyn crate::stream::ModelStream>>>;
        async fn assert_idle(agent: &Agent) {
            assert!(!agent.has_active_run(), "the lost run left the slot taken");
            assert!(
                !agent.state().await.is_streaming,
                "the lost run left is_streaming set"
            );
        }

        // Call 1 panics inside the run, call 2 never answers (its run future
        // is dropped), call 3 answers.
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let stream_fn: crate::stream::StreamFn = {
            let calls = Arc::clone(&calls);
            Arc::new(
                move |requested: Model,
                      _context: crate::stream::LlmContext,
                      _options: crate::stream::StreamRequestOptions|
                      -> StreamFuture {
                    match calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
                        0 => panic!("provider panicked mid-run"),
                        1 => Box::pin(std::future::pending()),
                        _ => {
                            let message = crate::types::AssistantMessage {
                                content: vec![crate::types::AssistantContent::Text(
                                    crate::types::TextContent {
                                        text: "ok".to_string(),
                                        text_signature: None,
                                    },
                                )],
                                api: requested.api,
                                provider: requested.provider,
                                model: requested.id,
                                response_model: None,
                                response_id: None,
                                diagnostics: None,
                                usage: Usage::zero(),
                                stop_reason: crate::types::StopReason::Stop,
                                error_message: None,
                                stop_reason_raw: None,
                                timestamp: 0,
                            };
                            Box::pin(async move {
                                let (handle, consumer) = crate::stream::event_stream();
                                handle.push(crate::stream::AssistantMessageEvent::Done {
                                    reason: crate::types::StopReason::Stop,
                                    message: message.clone(),
                                });
                                handle.end(Some(message));
                                Ok(Box::new(consumer) as Box<dyn crate::stream::ModelStream>)
                            })
                        }
                    }
                },
            )
        };
        let agent = Agent::new(AgentOptions {
            initial_state: AgentInitialState {
                model: Some(Model {
                    id: "m".to_string(),
                    name: "m".to_string(),
                    api: "anthropic-messages".to_string(),
                    provider: "anthropic".to_string(),
                    base_url: String::new(),
                    reasoning: false,
                    cost: crate::types::UsageCost::default(),
                    context_window: 200_000,
                    max_tokens: 8_192,
                    max_tokens_explicit: false,
                }),
                ..Default::default()
            },
            stream_fn: Some(stream_fn),
            ..Default::default()
        });

        let panicked = {
            let agent = agent.clone();
            tokio::spawn(async move { agent.prompt(AgentPromptInput::text("panics")).await })
        };
        assert!(panicked.await.unwrap_err().is_panic());
        assert_idle(&agent).await;

        let mut dropped = Box::pin(agent.prompt(AgentPromptInput::text("dropped")));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(std::future::Future::poll(dropped.as_mut(), &mut cx).is_pending());
        assert!(agent.has_active_run() && agent.state().await.is_streaming);
        drop(dropped);
        assert_idle(&agent).await;

        agent
            .prompt(AgentPromptInput::text("runs"))
            .await
            .expect("the next prompt runs");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 3);
    }

    #[test]
    fn batch_preview_skips_video_parts_and_preserves_wire_shape() {
        let video = crate::types::UserPart::Video(crate::types::VideoContent {
            data: "bXA0".to_string(),
            mime_type: "video/mp4".to_string(),
        });
        assert_eq!(
            serde_json::to_value(&video).unwrap(),
            serde_json::json!({
                "type": "video",
                "data": "bXA0",
                "mimeType": "video/mp4",
            })
        );
        let round_tripped: crate::types::UserPart =
            serde_json::from_value(serde_json::to_value(&video).unwrap()).unwrap();
        assert_eq!(round_tripped, video);
        let message =
            AgentMessage::Standard(crate::types::Message::User(crate::types::UserMessage {
                content: crate::types::UserContent::Parts(vec![
                    crate::types::UserPart::Text(crate::types::TextContent {
                        text: "clip ready".to_string(),
                        text_signature: None,
                    }),
                    video,
                ]),
                timestamp: 1,
            }));
        assert_eq!(batch_preview(&[message]), "clip ready");
    }
}
