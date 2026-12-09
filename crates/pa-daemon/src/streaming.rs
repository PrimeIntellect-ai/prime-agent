use std::sync::Mutex;
use std::time::Duration;

use serde_json::{json, Map};

use crate::engine::AssistantSnapshot;
use crate::protocol::{create_daemon_event_meta, DaemonOutbound};
use crate::worker::OutboundFrame;

pub(crate) const UPDATE_FLUSH_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Clone)]
struct SessionIdentity {
    active_session_id: String,
    generation: String,
}

struct PendingUpdate {
    message: AssistantSnapshot,
    kind: String,
    delta: String,
    sequence: u64,
}

pub(crate) struct TurnStreamCoalescer {
    inner: Mutex<CoalescerInner>,
    session: SessionIdentity,
}

struct CoalescerInner {
    pending: Option<PendingUpdate>,
    closed: bool,
}

impl TurnStreamCoalescer {
    pub(crate) fn new(active_session_id: String, generation: String) -> Self {
        TurnStreamCoalescer {
            inner: Mutex::new(CoalescerInner {
                pending: None,
                closed: false,
            }),
            session: SessionIdentity {
                active_session_id,
                generation,
            },
        }
    }

    pub(crate) fn park_update(
        &self,
        message: AssistantSnapshot,
        kind: &str,
        delta: &str,
        sequence: u64,
        events: &crate::worker::EventPump,
    ) -> bool {
        let mut inner = self.inner.lock().unwrap();
        if inner.closed {
            return false;
        }
        match &mut inner.pending {
            Some(pending) if pending.kind == kind => {
                pending.delta.push_str(delta);
                pending.message = message;
                pending.sequence = sequence;
            }
            _ => {
                if inner
                    .pending
                    .as_ref()
                    .is_some_and(|pending| !pending.delta.is_empty())
                {
                    self.flush_locked(&mut inner, events);
                }
                inner.pending = Some(PendingUpdate {
                    message,
                    kind: kind.to_string(),
                    delta: delta.to_string(),
                    sequence,
                });
            }
        }
        true
    }

    pub(crate) fn send_direct(&self, payloads: &[Vec<u8>], events: &crate::worker::EventPump) {
        let mut inner = self.inner.lock().unwrap();
        self.flush_locked(&mut inner, events);
        for payload in payloads {
            events.send(OutboundFrame::session_event(payload.clone()));
        }
    }

    pub(crate) fn flush_pending(&self, events: &crate::worker::EventPump) -> bool {
        let mut inner = self.inner.lock().unwrap();
        if inner.closed {
            return false;
        }
        self.flush_locked(&mut inner, events);
        true
    }

    pub(crate) fn close(&self, events: &crate::worker::EventPump, flush: bool) {
        let mut inner = self.inner.lock().unwrap();
        if flush
            && inner
                .pending
                .as_ref()
                .is_some_and(|pending| !pending.delta.is_empty())
        {
            self.flush_locked(&mut inner, events);
        }
        inner.closed = true;
        inner.pending = None;
    }

    fn flush_locked(&self, inner: &mut CoalescerInner, events: &crate::worker::EventPump) {
        let Some(pending) = inner.pending.take() else {
            return;
        };
        let Some(message) = pending.message.into_wire() else {
            return;
        };
        let mut event = json!({
            "type": "message_update",
            "message": message,
        });
        if !pending.kind.is_empty() {
            let mut stream_event = json!({ "type": pending.kind });
            if !pending.delta.is_empty() {
                stream_event["delta"] = json!(pending.delta);
            }
            event["assistantMessageEvent"] = stream_event;
        }
        let meta = create_daemon_event_meta(
            &self.session.active_session_id,
            pending.sequence,
            None,
            Some(&self.session.generation),
        );
        let outbound = DaemonOutbound::SessionEvent {
            active_session_id: self.session.active_session_id.clone(),
            event,
            meta: Some(meta),
            rest: Map::default(),
        };
        let payload = serde_json::to_vec(&outbound).unwrap_or_default();
        events.send(OutboundFrame::session_event(payload));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event_payload(event: &Value) -> Vec<u8> {
        serde_json::to_vec(&json!({ "event": event })).unwrap_or_default()
    }

    fn subscribe() -> (
        crate::worker::EventPump,
        broadcast::Receiver<Arc<OutboundFrame>>,
    ) {
        let pump = crate::worker::EventPump::new();
        let rx = pump.subscribe();
        (pump, rx)
    }

    fn session_event_of(frame: &std::sync::Arc<OutboundFrame>) -> Value {
        serde_json::from_slice::<Value>(&frame.payload).expect("session event payload")
    }

    use serde_json::Value;
    use std::sync::Arc;
    use tokio::sync::broadcast;

    #[test]
    fn direct_sends_flush_the_parked_update_first() {
        let (pump, mut rx) = subscribe();
        let coalescer = TurnStreamCoalescer::new("s1".to_string(), "g1".to_string());
        assert!(coalescer.park_update(
            AssistantSnapshot::Wire(json!({ "text": "partial" })),
            "text_delta",
            "part",
            1,
            &pump
        ));
        coalescer.send_direct(&[event_payload(&json!({ "type": "message_end" }))], &pump);
        let first = session_event_of(&rx.try_recv().unwrap());
        assert_eq!(first["event"]["type"], "message_update");
        assert_eq!(first["event"]["message"]["text"], "partial");
        let second = session_event_of(&rx.try_recv().unwrap());
        assert_eq!(second["event"]["type"], "message_end");
        assert!(rx.try_recv().is_err(), "no further frames");
    }

    #[test]
    fn a_newer_snapshot_merges_the_superseded_deltas() {
        let (pump, mut rx) = subscribe();
        let coalescer = TurnStreamCoalescer::new("s1".to_string(), "g1".to_string());
        assert!(coalescer.park_update(
            AssistantSnapshot::Wire(json!({ "text": "The" })),
            "text_delta",
            "The ",
            1,
            &pump
        ));
        assert!(coalescer.park_update(
            AssistantSnapshot::Wire(json!({ "text": "The Thames" })),
            "text_delta",
            "Thames ",
            2,
            &pump
        ));
        assert!(coalescer.park_update(
            AssistantSnapshot::Wire(json!({ "text": "The Thames flows" })),
            "text_delta",
            "flows",
            3,
            &pump
        ));
        assert!(coalescer.flush_pending(&pump));
        let flushed = session_event_of(&rx.try_recv().unwrap());
        assert_eq!(flushed["event"]["message"]["text"], "The Thames flows");
        assert_eq!(
            flushed["event"]["assistantMessageEvent"]["delta"],
            "The Thames flows"
        );
        assert_eq!(flushed["meta"]["sequence"], 3);
        assert!(
            rx.try_recv().is_err(),
            "the superseded snapshots are merged"
        );
    }

    #[test]
    fn kind_switch_flushes_parked_thinking_delta_before_text_start() {
        let (pump, mut rx) = subscribe();
        let coalescer = TurnStreamCoalescer::new("s1".to_string(), "g1".to_string());
        assert!(coalescer.park_update(
            AssistantSnapshot::Wire(json!({ "text": "think-1" })),
            "thinking_delta",
            "think ",
            1,
            &pump
        ));
        assert!(coalescer.park_update(
            AssistantSnapshot::Wire(json!({ "text": "think-2" })),
            "thinking_delta",
            "deeply",
            2,
            &pump
        ));
        assert!(coalescer.park_update(
            AssistantSnapshot::Wire(json!({ "text": "start-text" })),
            "text_start",
            "",
            3,
            &pump
        ));
        assert!(coalescer.park_update(
            AssistantSnapshot::Wire(json!({ "text": "answer" })),
            "text_delta",
            "answer",
            4,
            &pump
        ));
        coalescer.send_direct(&[event_payload(&json!({ "type": "turn_end" }))], &pump);

        let first = session_event_of(&rx.try_recv().unwrap());
        assert_eq!(
            first["event"]["assistantMessageEvent"]["type"],
            "thinking_delta"
        );
        assert_eq!(
            first["event"]["assistantMessageEvent"]["delta"],
            "think deeply"
        );
        assert_eq!(first["meta"]["sequence"], 2);

        let second = session_event_of(&rx.try_recv().unwrap());
        assert_eq!(
            second["event"]["assistantMessageEvent"]["type"],
            "text_delta"
        );
        assert_eq!(second["event"]["assistantMessageEvent"]["delta"], "answer");
        assert_eq!(second["meta"]["sequence"], 4);

        let direct = session_event_of(&rx.try_recv().unwrap());
        assert_eq!(direct["event"]["type"], "turn_end");
        assert!(rx.try_recv().is_err(), "no extra frames");
    }

    #[test]
    fn kind_switch_flushes_parked_thinking_delta_before_toolcall_start() {
        let (pump, mut rx) = subscribe();
        let coalescer = TurnStreamCoalescer::new("s1".to_string(), "g1".to_string());
        assert!(coalescer.park_update(
            AssistantSnapshot::Wire(json!({ "text": "plan" })),
            "thinking_delta",
            "plan tool call",
            1,
            &pump
        ));
        assert!(coalescer.park_update(
            AssistantSnapshot::Wire(json!({ "text": "tool" })),
            "toolcall_start",
            "",
            2,
            &pump
        ));

        let flushed = session_event_of(&rx.try_recv().unwrap());
        assert_eq!(
            flushed["event"]["assistantMessageEvent"]["type"],
            "thinking_delta"
        );
        assert_eq!(
            flushed["event"]["assistantMessageEvent"]["delta"],
            "plan tool call"
        );
        assert_eq!(flushed["meta"]["sequence"], 1);
        assert!(rx.try_recv().is_err(), "toolcall_start remains parked");
    }

    #[test]
    fn kind_switch_flushes_parked_text_delta_before_toolcall_start() {
        let (pump, mut rx) = subscribe();
        let coalescer = TurnStreamCoalescer::new("s1".to_string(), "g1".to_string());
        assert!(coalescer.park_update(
            AssistantSnapshot::Wire(json!({ "text": "calling tool" })),
            "text_delta",
            "calling tool",
            1,
            &pump
        ));
        assert!(coalescer.park_update(
            AssistantSnapshot::Wire(json!({ "text": "tool" })),
            "toolcall_start",
            "",
            2,
            &pump
        ));

        let flushed = session_event_of(&rx.try_recv().unwrap());
        assert_eq!(
            flushed["event"]["assistantMessageEvent"]["type"],
            "text_delta"
        );
        assert_eq!(
            flushed["event"]["assistantMessageEvent"]["delta"],
            "calling tool"
        );
        assert_eq!(flushed["meta"]["sequence"], 1);
        assert!(rx.try_recv().is_err(), "toolcall_start remains parked");
    }

    #[test]
    fn close_flushes_pending_delta_and_stops_parking() {
        let (pump, mut rx) = subscribe();
        let coalescer = TurnStreamCoalescer::new("s1".to_string(), "g1".to_string());
        assert!(coalescer.park_update(
            AssistantSnapshot::Wire(json!({ "text": "partial" })),
            "text_delta",
            "final bytes",
            1,
            &pump
        ));
        coalescer.close(&pump, true);
        let flushed = session_event_of(&rx.try_recv().unwrap());
        assert_eq!(
            flushed["event"]["assistantMessageEvent"]["type"],
            "text_delta"
        );
        assert_eq!(
            flushed["event"]["assistantMessageEvent"]["delta"],
            "final bytes"
        );
        assert!(!coalescer.park_update(
            AssistantSnapshot::Wire(json!({ "text": "stale" })),
            "text_delta",
            "s",
            2,
            &pump
        ));
        assert!(!coalescer.flush_pending(&pump), "the flusher stops");
        assert!(rx.try_recv().is_err(), "a closed turn parks nothing");
    }

    #[test]
    fn close_suppressed_drops_pending_delta_and_stops_parking() {
        let (pump, mut rx) = subscribe();
        let coalescer = TurnStreamCoalescer::new("s1".to_string(), "g1".to_string());
        assert!(coalescer.park_update(
            AssistantSnapshot::Wire(json!({ "text": "partial" })),
            "text_delta",
            "suppressed",
            1,
            &pump
        ));
        coalescer.close(&pump, false);
        assert!(!coalescer.park_update(
            AssistantSnapshot::Wire(json!({ "text": "stale" })),
            "text_delta",
            "s",
            2,
            &pump
        ));
        assert!(!coalescer.flush_pending(&pump), "the flusher stops");
        assert!(
            rx.try_recv().is_err(),
            "a suppressed close drops the stale partial"
        );
    }

    #[test]
    fn flush_without_parked_frames_is_a_kept_alive_noop() {
        let (pump, mut rx) = subscribe();
        let coalescer = TurnStreamCoalescer::new("s1".to_string(), "g1".to_string());
        assert!(coalescer.flush_pending(&pump));
        assert!(rx.try_recv().is_err());
    }
}
