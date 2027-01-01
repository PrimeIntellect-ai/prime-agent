//! The low-level agent loop.
//!
//! The loop works with [`types::AgentMessage`] throughout and converts to LLM-bound
//! [`types::Message`] values only at the model call boundary.

use std::sync::Arc;

use crate::abort::AbortSignal;
use crate::types::{
    AfterToolCallContext, AfterToolCallResult, AgentEvent, AgentMessage, BeforeToolCallContext,
    BeforeToolCallResult, GetContinuationMessagesContext, Message, Model,
    ShouldStopAfterTurnContext, ThinkingLevel, ToolExecutionMode,
};

/// Sink receiving the loop's events. The loop awaits every emission, so
/// listeners see events strictly in order.
pub type AgentEventSink =
    Arc<dyn Fn(AgentEvent) -> crate::BoxFut<'static, anyhow::Result<()>> + Send + Sync>;

/// `convertToLlm`: converts `AgentMessage`s to LLM-compatible `Message`s
/// before each call. Must not fail; a returned `Err` interrupts the loop like
/// a `throw` in the TS reference.
pub type ConvertToLlmFn = Arc<
    dyn Fn(Vec<AgentMessage>) -> crate::BoxFut<'static, anyhow::Result<Vec<Message>>> + Send + Sync,
>;

/// AgentMessage-level transform applied before `convert_to_llm` (context
/// pruning, external injection). It receives the model this request goes to,
/// which can differ between requests of one session.
pub type TransformContextFn = Arc<
    dyn Fn(
            Vec<AgentMessage>,
            &Model,
            AbortSignal,
        ) -> crate::BoxFut<'static, anyhow::Result<Vec<AgentMessage>>>
        + Send
        + Sync,
>;

/// Refresh the run's history from a durable rebuild before adding the
/// turn's new inputs. Returning `None` leaves the current history intact.
pub type RefreshContextFn =
    Arc<dyn Fn(AbortSignal) -> crate::BoxFut<'static, Option<Vec<AgentMessage>>> + Send + Sync>;

/// Resolves the system prompt immediately before each LLM call.
pub type GetSystemPromptFn = Arc<dyn Fn() -> String + Send + Sync>;

/// Resolves an API key dynamically for each LLM call.
pub type GetApiKeyFn =
    Arc<dyn Fn(String) -> crate::BoxFut<'static, anyhow::Result<Option<String>>> + Send + Sync>;

/// Called after each turn fully completes and `turn_end` was emitted; return
/// true to stop the run before polling steering/follow-up queues.
pub type ShouldStopAfterTurnFn = Arc<
    dyn Fn(ShouldStopAfterTurnContext) -> crate::BoxFut<'static, anyhow::Result<bool>>
        + Send
        + Sync,
>;

/// Fired at the start of every agent run so per-run state (the busy-wait
/// spin detector's streak) resets at each new turn sequence.
pub type OnRunStartFn = Arc<dyn Fn() + Send + Sync>;

/// Called synchronously after a completed turn and before polling for another
/// turn; never checked before the initial assistant turn.
pub type ShouldStopBeforeTurnFn = Arc<dyn Fn() -> bool + Send + Sync>;

/// Returns steering messages to inject mid-run.
pub type PollMessagesFn =
    Arc<dyn Fn() -> crate::BoxFut<'static, anyhow::Result<Vec<AgentMessage>>> + Send + Sync>;

/// Returns continuation messages when the agent would otherwise stop.
pub type GetContinuationMessagesFn = Arc<
    dyn Fn(
            GetContinuationMessagesContext,
            AbortSignal,
        ) -> crate::BoxFut<'static, anyhow::Result<Vec<AgentMessage>>>
        + Send
        + Sync,
>;

/// Return `{ block: true }` to prevent execution.
pub type BeforeToolCallFn = Arc<
    dyn Fn(
            BeforeToolCallContext,
            AbortSignal,
        ) -> crate::BoxFut<'static, anyhow::Result<Option<BeforeToolCallResult>>>
        + Send
        + Sync,
>;

/// Partial override of the executed tool result.
pub type AfterToolCallFn = Arc<
    dyn Fn(
            AfterToolCallContext,
            AbortSignal,
        ) -> crate::BoxFut<'static, anyhow::Result<Option<AfterToolCallResult>>>
        + Send
        + Sync,
>;

#[derive(Clone)]
pub struct AgentLoopConfig {
    pub model: Model,
    pub api_key: Option<String>,
    pub temperature: Option<f64>,
    pub max_tokens: Option<u64>,
    pub reasoning: ThinkingLevel,
    pub session_id: Option<String>,
    /// The requested provider transport; `None` leaves it to the provider.
    pub transport: Option<crate::types::Transport>,
    /// The requested service tier rides the loop config into every stream
    /// request; `None` until a host supplies one.
    pub service_tier: Option<crate::types::ServiceTier>,
    pub convert_to_llm: ConvertToLlmFn,
    pub refresh_context: Option<RefreshContextFn>,
    pub transform_context: Option<TransformContextFn>,
    pub get_system_prompt: Option<GetSystemPromptFn>,
    pub get_api_key: Option<GetApiKeyFn>,
    pub should_stop_after_turn: Option<ShouldStopAfterTurnFn>,
    pub should_stop_before_turn: Option<ShouldStopBeforeTurnFn>,
    pub get_steering_messages: Option<PollMessagesFn>,
    pub get_follow_up_messages: Option<PollMessagesFn>,
    pub get_continuation_messages: Option<GetContinuationMessagesFn>,
    pub tool_execution: ToolExecutionMode,
    /// Heartbeat cadence for in-flight tool calls (start-side trace
    /// visibility for long calls); defaults to a 60s tick.
    pub tool_progress: crate::types::ToolProgressCadence,
    pub before_tool_call: Option<BeforeToolCallFn>,
    pub after_tool_call: Option<AfterToolCallFn>,
}

impl AgentLoopConfig {
    async fn start_turn(
        &self,
        messages: &mut Vec<AgentMessage>,
        emit: &AgentEventSink,
        signal: Option<&AbortSignal>,
    ) -> anyhow::Result<()> {
        emit(AgentEvent::TurnStart).await?;
        if let Some(refresh) = &self.refresh_context {
            // The owner handles cancellation. A committed rebuild must
            // finish even if the turn was aborted during persistence.
            if let Some(rebuilt) = refresh(signal.cloned().unwrap_or_default()).await {
                *messages = rebuilt;
            }
        }
        Ok(())
    }

    /// Config with a pass-through `convert_to_llm` (keeps user/assistant/
    /// toolResult messages, filters everything else) and no hooks.
    pub fn new(model: Model, convert_to_llm: ConvertToLlmFn) -> Self {
        AgentLoopConfig {
            model,
            api_key: None,
            temperature: None,
            max_tokens: None,
            reasoning: ThinkingLevel::Off,
            session_id: None,
            transport: None,
            service_tier: None,
            convert_to_llm,
            refresh_context: None,
            transform_context: None,
            get_system_prompt: None,
            get_api_key: None,
            should_stop_after_turn: None,
            should_stop_before_turn: None,
            get_steering_messages: None,
            get_follow_up_messages: None,
            get_continuation_messages: None,
            tool_execution: ToolExecutionMode::Parallel,
            tool_progress: crate::types::ToolProgressCadence::default(),
            before_tool_call: None,
            after_tool_call: None,
        }
    }

    #[must_use]
    pub fn default_convert_to_llm() -> ConvertToLlmFn {
        Arc::new(|messages: Vec<AgentMessage>| {
            Box::pin(async move {
                Ok(messages
                    .into_iter()
                    .filter(|m| {
                        matches!(
                            m,
                            AgentMessage::Standard(
                                Message::User(_) | Message::Assistant(_) | Message::ToolResult(_),
                            )
                        )
                    })
                    .map(|m| match m {
                        AgentMessage::Standard(message) => message,
                        AgentMessage::Custom(_) => unreachable!("filtered above"),
                    })
                    .collect())
            })
        })
    }
}

mod abort;
mod entry;
mod response;
mod run;
mod tool_call;
mod tools;

pub use entry::{run_agent_loop, run_agent_loop_continue};
