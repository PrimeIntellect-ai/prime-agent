//! Owns agent state, the steering/follow-up message queues, event listeners,
//! and the active-run lifecycle. The low-level loop comes from
//! [`crate::agent_loop`]; every event the loop emits is reduced into state here
//! and then awaited by listeners in subscription order.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use tokio::sync::watch;

use crate::abort::{AbortController, AbortSignal};
use crate::agent_loop::{
    AfterToolCallFn, AgentLoopConfig, BeforeToolCallFn, ConvertToLlmFn, GetContinuationMessagesFn,
    RefreshContextFn, ShouldStopAfterTurnFn, ShouldStopBeforeTurnFn, TransformContextFn,
};
use crate::stream::StreamFn;
use crate::types::{
    AgentEvent, AgentMessage, AgentTool, ImageContent, Model, ThinkingLevel, ToolExecutionMode,
    ToolProgressCadence,
};

mod events;
mod loop_runner;
mod queue;
mod state;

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

/// One or a batch of messages queued through `steer`/`followUp`.
// Boxing both arms would complicate every call site for no memory benefit.
#[allow(
    clippy::large_enum_variant,
    reason = "Boxing both arms would complicate every call site for no memory benefit."
)]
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
}

impl Clone for Agent {
    fn clone(&self) -> Self {
        Agent::from_inner(Arc::clone(&self.inner))
    }
}

#[cfg(test)]
mod tests;
