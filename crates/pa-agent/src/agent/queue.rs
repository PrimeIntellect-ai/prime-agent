use crate::types::AgentMessage;

use super::{Agent, AgentMessageBatch, PendingMessageQueue, QueueMode};

impl PendingMessageQueue {
    pub(super) fn new(mode: QueueMode) -> Self {
        PendingMessageQueue {
            mode,
            batches: Vec::new(),
        }
    }

    pub(super) fn enqueue(&mut self, message: AgentMessageBatch) {
        match message {
            AgentMessageBatch::Single(message) => self.batches.push(vec![message]),
            AgentMessageBatch::Batch(messages) => {
                if !messages.is_empty() {
                    self.batches.push(messages);
                }
            }
        }
    }

    pub(super) fn has_items(&self) -> bool {
        !self.batches.is_empty()
    }

    pub(super) fn drain(&mut self) -> Vec<AgentMessage> {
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

    pub(super) fn remove_where(
        &mut self,
        predicate: &dyn Fn(&AgentMessage) -> bool,
    ) -> Vec<AgentMessage> {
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
pub(super) fn batch_preview(batch: &[AgentMessage]) -> String {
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

impl Agent {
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
}
