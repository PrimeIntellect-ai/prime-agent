use std::sync::Arc;

use crate::abort::AbortSignal;
use crate::agent_loop::AgentEventSink;
use crate::types::{AgentEvent, AgentMessage};

use super::{Agent, AgentEventListener, AgentInner, MessageEndTransformFn, Subscription};

impl Subscription {
    /// Remove the listener this handle owns.
    pub async fn unsubscribe(mut self) {
        if let Some(agent) = self.agent.take() {
            agent.remove_listener(self.id).await;
        }
    }
}

impl AgentInner {
    async fn remove_listener(self: &Arc<Self>, id: u64) {
        let mut shared = self.shared.lock().await;
        shared
            .listeners
            .retain(|(listener_id, _)| *listener_id != id);
    }

    pub(super) async fn process_events(self: &Arc<Self>, event: AgentEvent) -> anyhow::Result<()> {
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
}

impl Agent {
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
