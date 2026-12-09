use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tokio::sync::{mpsc, Notify};

use crate::types::{AssistantMessage, Model, StopReason, ThinkingLevel, ToolCall};

#[derive(Debug, Clone)]
pub enum AssistantMessageEvent {
    Start {
        partial: AssistantMessage,
    },
    TextStart {
        content_index: usize,
        partial: AssistantMessage,
    },
    TextDelta {
        content_index: usize,
        delta: String,
        partial: AssistantMessage,
    },
    TextEnd {
        content_index: usize,
        content: String,
        partial: AssistantMessage,
    },
    ThinkingStart {
        content_index: usize,
        partial: AssistantMessage,
    },
    ThinkingDelta {
        content_index: usize,
        delta: String,
        partial: AssistantMessage,
    },
    ThinkingEnd {
        content_index: usize,
        partial: AssistantMessage,
    },
    ToolCallStart {
        content_index: usize,
        partial: AssistantMessage,
    },
    ToolCallDelta {
        content_index: usize,
        delta: String,
        partial: AssistantMessage,
    },
    ToolCallEnd {
        content_index: usize,
        tool_call: ToolCall,
        partial: AssistantMessage,
    },
    Done {
        reason: StopReason,
        message: AssistantMessage,
    },
    Error {
        reason: StopReason,
        error: AssistantMessage,
    },
}

impl AssistantMessageEvent {
    #[must_use]
    pub fn terminal_message(&self) -> Option<&AssistantMessage> {
        match self {
            AssistantMessageEvent::Done { message, .. } => Some(message),
            AssistantMessageEvent::Error { error, .. } => Some(error),
            _ => None,
        }
    }

    #[must_use]
    pub fn is_delta(&self) -> bool {
        matches!(
            self,
            AssistantMessageEvent::TextStart { .. }
                | AssistantMessageEvent::TextDelta { .. }
                | AssistantMessageEvent::TextEnd { .. }
                | AssistantMessageEvent::ThinkingStart { .. }
                | AssistantMessageEvent::ThinkingDelta { .. }
                | AssistantMessageEvent::ThinkingEnd { .. }
                | AssistantMessageEvent::ToolCallStart { .. }
                | AssistantMessageEvent::ToolCallDelta { .. }
                | AssistantMessageEvent::ToolCallEnd { .. }
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LlmContext {
    pub system_prompt: Option<String>,
    pub messages: Vec<crate::types::Message>,
    pub tools: Vec<ToolDefinition>,
}

#[derive(Debug, Clone)]
pub struct ProviderResponse {
    pub status: u16,
    pub headers: std::collections::BTreeMap<String, String>,
}

pub type OnPayloadHook =
    std::sync::Arc<dyn Fn(serde_json::Value, &Model) -> Option<serde_json::Value> + Send + Sync>;

pub type OnResponseHook = std::sync::Arc<dyn Fn(ProviderResponse, &Model) + Send + Sync>;

#[derive(Clone)]
pub struct StreamRequestOptions {
    pub temperature: Option<f64>,
    pub max_tokens: Option<u64>,
    pub reasoning: ThinkingLevel,
    pub session_id: Option<String>,
    pub transport: Option<crate::types::Transport>,
    pub service_tier: Option<crate::types::ServiceTier>,
    pub api_key: Option<String>,
    pub signal: crate::abort::AbortSignal,
    pub on_payload: Option<OnPayloadHook>,
    pub on_response: Option<OnResponseHook>,
    pub headers: Option<std::collections::BTreeMap<String, String>>,
}

impl std::fmt::Debug for StreamRequestOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamRequestOptions")
            .field("temperature", &self.temperature)
            .field("max_tokens", &self.max_tokens)
            .field("reasoning", &self.reasoning)
            .field("session_id", &self.session_id)
            .field("transport", &self.transport)
            .field("service_tier", &self.service_tier)
            .field("api_key", &self.api_key.as_ref().map(|_| "<set>"))
            .field("signal", &self.signal)
            .field("on_payload", &self.on_payload.is_some())
            .field("on_response", &self.on_response.is_some())
            .field("headers", &self.headers)
            .finish()
    }
}

impl Default for StreamRequestOptions {
    fn default() -> Self {
        StreamRequestOptions {
            temperature: None,
            max_tokens: None,
            reasoning: ThinkingLevel::Off,
            session_id: None,
            transport: None,
            service_tier: None,
            api_key: None,
            signal: crate::abort::AbortSignal::never(),
            on_payload: None,
            on_response: None,
            headers: None,
        }
    }
}

pub trait ModelStream: Send {
    fn next_event(&mut self) -> crate::BoxFut<'_, Option<AssistantMessageEvent>>;
    fn result(&mut self) -> crate::BoxFut<'_, anyhow::Result<AssistantMessage>>;
    fn close(&mut self) {}
}

pub type StreamFn = Arc<
    dyn Fn(
            Model,
            LlmContext,
            StreamRequestOptions,
        ) -> crate::BoxFut<'static, anyhow::Result<Box<dyn ModelStream>>>
        + Send
        + Sync,
>;

struct SharedStreamState {
    result: std::sync::Mutex<Option<AssistantMessage>>,
    notify: Notify,
    closed: std::sync::Mutex<bool>,
}

#[derive(Clone)]
pub struct AssistantMessageEventStreamHandle {
    tx: mpsc::UnboundedSender<AssistantMessageEvent>,
    shared: Arc<SharedStreamState>,
}

pub struct AssistantMessageEventStream {
    rx: mpsc::UnboundedReceiver<AssistantMessageEvent>,
    shared: Arc<SharedStreamState>,
    closed: bool,
}

#[must_use]
pub fn event_stream() -> (
    AssistantMessageEventStreamHandle,
    AssistantMessageEventStream,
) {
    let (tx, rx) = mpsc::unbounded_channel();
    let shared = Arc::new(SharedStreamState {
        result: std::sync::Mutex::new(None),
        notify: Notify::new(),
        closed: std::sync::Mutex::new(false),
    });
    (
        AssistantMessageEventStreamHandle {
            tx,
            shared: shared.clone(),
        },
        AssistantMessageEventStream {
            rx,
            shared,
            closed: false,
        },
    )
}

impl AssistantMessageEventStreamHandle {
    /// Push an event. Ignored after the stream was ended or closed, and
    /// after a terminal event resolved the result.
    ///
    /// # Panics
    ///
    /// Panics if the `closed` or `result` mutex is poisoned.
    pub fn push(&self, event: AssistantMessageEvent) {
        if *self.shared.closed.lock().unwrap() {
            return;
        }
        if let Some(message) = event.terminal_message() {
            let mut result = self.shared.result.lock().unwrap();
            if result.is_none() {
                *result = Some(message.clone());
                self.shared.notify.notify_waiters();
            }
        }
        let _ = self.tx.send(event);
    }

    /// End the stream, optionally resolving `result()`. Already-queued
    /// events are still yielded by the consumer before iteration finishes.
    ///
    /// # Panics
    ///
    /// Panics if the `closed` or `result` mutex is poisoned.
    pub fn end(&self, result: Option<AssistantMessage>) {
        *self.shared.closed.lock().unwrap() = true;
        if let Some(message) = result {
            let mut result_slot = self.shared.result.lock().unwrap();
            if result_slot.is_none() {
                *result_slot = Some(message);
            }
        }
        self.shared.notify.notify_waiters();
    }
}

impl AssistantMessageEventStream {
    fn try_next(&mut self) -> Option<AssistantMessageEvent> {
        if *self.shared.closed.lock().unwrap() {
            return self.rx.try_recv().ok();
        }
        None
    }
}

impl ModelStream for AssistantMessageEventStream {
    fn next_event(&mut self) -> crate::BoxFut<'_, Option<AssistantMessageEvent>> {
        Box::pin(async {
            if self.closed {
                return self.try_next();
            }
            loop {
                if *self.shared.closed.lock().unwrap() {
                    self.closed = true;
                    return self.try_next();
                }
                let notified = self.shared.notify.notified();
                tokio::select! {
                    event = self.rx.recv() => return event,
                    () = notified => {
                        if *self.shared.closed.lock().unwrap() {
                            self.closed = true;
                            return self.try_next();
                        }
                    }
                }
            }
        })
    }

    fn result(&mut self) -> crate::BoxFut<'_, anyhow::Result<AssistantMessage>> {
        Box::pin(async {
            loop {
                if let Some(message) = self.shared.result.lock().unwrap().clone() {
                    return Ok(message);
                }
                if *self.shared.closed.lock().unwrap() {
                    return Err(anyhow::anyhow!(
                        "Assistant message event stream ended without a terminal done/error event"
                    ));
                }
                let notified = self.shared.notify.notified();
                if let Some(message) = self.shared.result.lock().unwrap().clone() {
                    return Ok(message);
                }
                notified.await;
            }
        })
    }

    fn close(&mut self) {
        self.closed = true;
        self.rx.close();
        *self.shared.closed.lock().unwrap() = true;
        self.shared.notify.notify_waiters();
    }
}
