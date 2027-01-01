use std::sync::Arc;

use crate::agent_loop::{GetContinuationMessagesFn, RefreshContextFn};
use crate::types::{AgentMessage, AgentTool, Model, ThinkingLevel};

use super::{Agent, AgentInner, AgentModelOverride, AgentStateSnapshot, Shared};

impl Shared {
    pub(super) fn end_stream(&mut self) {
        self.state.is_streaming = false;
        self.state.streaming_message = None;
        self.state.pending_tool_calls.clear();
    }
}

impl AgentInner {
    pub(super) fn snapshot_locked(shared: &Shared) -> crate::types::AgentContext {
        crate::types::AgentContext {
            system_prompt: shared.state.system_prompt.clone(),
            messages: shared.state.messages.clone(),
            tools: shared.state.tools.clone(),
        }
    }
}

impl Agent {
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
}
