//! The sole producer of ACP `session/update` notifications for one session:
//! serializes publication and stamps the delivered order (a strictly
//! increasing `eventSequence`, the `promptTurnId` allocated at prompt
//! admission, and a phase). Updates published before the `session/new`
//! response is queued are held and released after it.

use std::collections::HashMap;
use std::sync::Arc;

use tokio::sync::Mutex;

use super::jsonrpc;
use super::meta::{
    prime_agent_meta, PrimeAgentEventPhase, PrimeAgentOutcome, PrimeAgentSessionMeta,
    PRIME_AGENT_META_NAMESPACE,
};
use super::types::AcpSessionUpdate;
use serde_json::{json, Value};

/// How updates leave the producer: an ordered write queue shared with the
/// response writer, so responses and notifications interleave in
/// publication order.
pub type FrameSink = tokio::sync::mpsc::UnboundedSender<Value>;

pub struct UpdateProducer {
    session_id: String,
    sink: FrameSink,
    state: Mutex<ProducerState>,
}

#[derive(Debug, Default)]
struct ProducerState {
    event_sequence: u64,
    next_prompt_turn_id: u64,
    active_prompt_turn_id: u64,
    child_origin_turn_ids: HashMap<String, u64>,
    admission: AdmissionState,
}

#[derive(Debug, Default)]
struct AdmissionState {
    mode: AdmissionMode,
    /// Updates held while `session/new` has not yet replied.
    held: Vec<Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum AdmissionMode {
    #[default]
    Buffering,
    Open,
    Closed,
}

impl UpdateProducer {
    pub fn new(session_id: impl Into<String>, sink: FrameSink) -> Arc<Self> {
        Arc::new(UpdateProducer {
            session_id: session_id.into(),
            sink,
            state: Mutex::new(ProducerState::default()),
        })
    }

    /// Allocate the causal turn for an accepted prompt. Called before the
    /// first await of the prompt handler so late events cannot relabel an
    /// update onto the next turn.
    pub async fn begin_prompt(&self) -> u64 {
        let mut state = self.state.lock().await;
        state.next_prompt_turn_id += 1;
        state.active_prompt_turn_id = state.next_prompt_turn_id;
        state.active_prompt_turn_id
    }

    /// The turn every non-child update currently belongs to.
    pub async fn active_prompt_turn(&self) -> u64 {
        self.state.lock().await.active_prompt_turn_id
    }

    /// Seed the origin turn id for a pre-existing subagent observed at session
    /// admission without overwriting a previously recorded turn.
    pub async fn seed_child_origin(&self, child_id: &str, turn_id: u64) {
        if child_id.is_empty() {
            return;
        }
        let mut state = self.state.lock().await;
        state
            .child_origin_turn_ids
            .entry(child_id.to_string())
            .or_insert(turn_id);
    }

    /// Resolve the causal turn id for one `rlm_child_update`: first sight of a
    /// child binds it to the active prompt turn, and later updates for that
    /// child keep its origin turn even after the turn settles or another turn
    /// starts.
    pub async fn turn_id_for_child(&self, child_id: &str) -> u64 {
        let mut state = self.state.lock().await;
        if child_id.is_empty() {
            return state.active_prompt_turn_id;
        }
        let active = state.active_prompt_turn_id;
        *state
            .child_origin_turn_ids
            .entry(child_id.to_string())
            .or_insert(active)
    }

    /// End the prompt turn: after this, connection-scoped updates resume
    /// turn id `0`.
    pub async fn finish_prompt(&self, turn_id: u64) {
        let mut state = self.state.lock().await;
        if state.active_prompt_turn_id == turn_id {
            state.active_prompt_turn_id = 0;
        }
    }

    /// Open admission: the `session/new` response has been queued on the
    /// sink, so held updates may now flow behind it. The flush holds the
    /// lock so a concurrent publish cannot interleave.
    pub async fn commit_session_new_response(&self) {
        let mut state = self.state.lock().await;
        if state.admission.mode != AdmissionMode::Buffering {
            return;
        }
        state.admission.mode = AdmissionMode::Open;
        let held = std::mem::take(&mut state.admission.held);
        for frame in held {
            if !self.send(frame) {
                state.admission.mode = AdmissionMode::Closed;
                break;
            }
        }
    }

    /// Fence the producer: no further updates are admitted, matching a
    /// closed session until a replacement `session/new` is admitted.
    pub async fn close(&self) {
        let mut state = self.state.lock().await;
        state.admission.mode = AdmissionMode::Closed;
        state.admission.held.clear();
    }

    /// Publish one update with its correlation fields. Returns `false` when
    /// the producer is fenced or the sink is gone; a false boundary
    /// publication fails the prompt.
    pub async fn publish(
        &self,
        update: &AcpSessionUpdate,
        turn_id: u64,
        phase: PrimeAgentEventPhase,
        outcome: Option<PrimeAgentOutcome>,
    ) -> bool {
        // Stamp and send under one lock hold so `eventSequence` order is
        // delivery order.
        let mut state = self.state.lock().await;
        state.event_sequence += 1;
        let frame = self.correlate(update, turn_id, phase, outcome, state.event_sequence);
        match state.admission.mode {
            AdmissionMode::Buffering => {
                if self.sink.is_closed() {
                    state.admission.mode = AdmissionMode::Closed;
                    state.admission.held.clear();
                    return false;
                }
                state.admission.held.push(frame);
                true
            }
            AdmissionMode::Open => {
                if self.send(frame) {
                    true
                } else {
                    state.admission.mode = AdmissionMode::Closed;
                    false
                }
            }
            AdmissionMode::Closed => false,
        }
    }

    /// Stamp the update with its `eventSequence` and namespace payload.
    fn correlate(
        &self,
        update: &AcpSessionUpdate,
        turn_id: u64,
        phase: PrimeAgentEventPhase,
        outcome: Option<PrimeAgentOutcome>,
        event_sequence: u64,
    ) -> Value {
        let mut value = update.to_bare_value();
        let correlation = PrimeAgentSessionMeta {
            prompt_turn_id: Some(turn_id),
            event_sequence: Some(event_sequence),
            phase: Some(phase),
            outcome,
            ..Default::default()
        };
        // Merge with any namespace payload the update already carries
        // (e.g. ipython rich output): correlation fields are stamped onto
        // the delivered frame, never dropped.
        let meta = value
            .as_object_mut()
            .expect("session updates are objects")
            .entry("_meta")
            .or_insert_with(|| prime_agent_meta(&PrimeAgentSessionMeta::default()));
        let namespace = meta
            .as_object_mut()
            .expect("_meta is a namespaced object")
            .entry(PRIME_AGENT_META_NAMESPACE.to_string())
            .or_insert_with(|| json!({}));
        let mut payload =
            serde_json::from_value::<PrimeAgentSessionMeta>(namespace.clone()).unwrap_or_default();
        payload.prompt_turn_id = correlation.prompt_turn_id;
        payload.event_sequence = correlation.event_sequence;
        payload.phase = correlation.phase;
        payload.outcome = correlation.outcome;
        *namespace = serde_json::to_value(&payload).expect("meta payload serializes");
        jsonrpc::notification(
            "session/update",
            &json!({ "sessionId": self.session_id, "update": value }),
        )
    }

    fn send(&self, frame: Value) -> bool {
        self.sink.send(frame).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn publish_returns_false_when_stdout_sink_is_closed() {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let producer = UpdateProducer::new("acp-1", tx);
        producer.commit_session_new_response().await;
        drop(rx);

        let update = AcpSessionUpdate::SessionInfoUpdate {
            meta: prime_agent_meta(&PrimeAgentSessionMeta::default()),
        };
        let ok = producer
            .publish(&update, 1, PrimeAgentEventPhase::Event, None)
            .await;
        assert!(!ok, "closed stdout sink must report publish failure");
    }

    #[tokio::test]
    async fn child_origin_turn_ids_stick_across_later_turns() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let producer = UpdateProducer::new("acp-1", tx);

        producer.seed_child_origin("preexisting", 0).await;
        let turn1 = producer.begin_prompt().await;
        assert_eq!(turn1, 1);
        assert_eq!(producer.turn_id_for_child("child-a").await, 1);
        assert_eq!(producer.turn_id_for_child("preexisting").await, 0);

        producer.finish_prompt(turn1).await;
        assert_eq!(producer.active_prompt_turn().await, 0);
        assert_eq!(producer.turn_id_for_child("child-a").await, 1);

        let turn2 = producer.begin_prompt().await;
        assert_eq!(turn2, 2);
        assert_eq!(producer.turn_id_for_child("child-a").await, 1);
        assert_eq!(producer.turn_id_for_child("child-b").await, 2);
    }
}
