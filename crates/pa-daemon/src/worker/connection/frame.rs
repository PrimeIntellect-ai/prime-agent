use super::super::{active_session_id_of, json, ConnectionRole, Worker};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tokio::sync::broadcast;

/// The supervisor fans frames out per its own routing (clients attached
/// to the session).
pub(crate) struct OutboundFrame {
    pub(crate) payload: Vec<u8>,
    pub(crate) outbound_type: &'static str,
    /// The pump-assigned broadcast sequence. Connection sinks use it as a
    /// flush position so response frames cannot overtake event frames.
    pub(crate) seq: u64,
}

impl OutboundFrame {
    pub(crate) fn session_event(payload: Vec<u8>) -> Self {
        OutboundFrame {
            payload,
            outbound_type: "session_event",
            seq: 0,
        }
    }

    pub(crate) fn side_question_event(payload: Vec<u8>) -> Self {
        OutboundFrame {
            payload,
            outbound_type: "side_question_event",
            seq: 0,
        }
    }

    /// Re-broadcast daemon-wide by the supervisor.
    pub(crate) fn heartbeats_changed() -> Self {
        OutboundFrame {
            payload: br#"{"type":"heartbeats_changed"}"#.to_vec(),
            outbound_type: "heartbeats_changed",
            seq: 0,
        }
    }

    pub(crate) fn cron_jobs_changed() -> Self {
        OutboundFrame {
            payload: br#"{"type":"cron_jobs_changed"}"#.to_vec(),
            outbound_type: "cron_jobs_changed",
            seq: 0,
        }
    }

    /// `model_catalog_changed`: a background catalog refresh changed what this worker
    /// would answer for `get_model_catalog` (Rust-only extension: the picker-open
    /// refresh lands the fresh catalog through this broadcast).
    pub(crate) fn model_catalog_changed() -> Self {
        OutboundFrame {
            payload: br#"{"type":"model_catalog_changed"}"#.to_vec(),
            outbound_type: "model_catalog_changed",
            seq: 0,
        }
    }
}

/// One sequence-stamped broadcast stream shared by every frame-emitting
/// path. Sequences are assigned under a send guard so delivery order
/// matches sequence order (flush positions stay monotonic).
pub(crate) struct EventPump {
    events: broadcast::Sender<Arc<OutboundFrame>>,
    next_seq: AtomicU64,
    send_guard: std::sync::Mutex<()>,
}

impl EventPump {
    pub(crate) fn new() -> Self {
        let (events, _) = broadcast::channel(4096);
        EventPump {
            events,
            next_seq: AtomicU64::new(0),
            send_guard: std::sync::Mutex::new(()),
        }
    }

    pub(crate) fn subscribe(&self) -> broadcast::Receiver<Arc<OutboundFrame>> {
        self.events.subscribe()
    }

    pub(crate) fn send(&self, mut frame: OutboundFrame) {
        let _guard = self.send_guard.lock().unwrap();
        frame.seq = self.next_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let _ = self.events.send(Arc::new(frame));
    }

    /// The current broadcast sequence: a response written now must wait for
    /// every frame with a sequence up to this value to be flushed.
    pub(crate) fn current_seq(&self) -> u64 {
        self.next_seq.load(Ordering::SeqCst)
    }
}

/// One connection's outbound state: the framed writer plus the fan-out's
/// flush position; response writes wait for the fan-out to catch up, so
/// a command's events precede its response.
pub(crate) struct ConnectionSink {
    pub(crate) writer:
        Arc<tokio::sync::Mutex<Box<dyn pa_types::platform::transport::AsyncWriteHalf>>>,
    /// The fan-out's flush position; `FLUSH_CLOSED` once the fan-out ended
    /// (the sink's permanent receiver keeps watch sends from dropping).
    flushed: tokio::sync::watch::Sender<u64>,
    _flushed_anchor: tokio::sync::watch::Receiver<u64>,
    /// The first broadcast sequence this connection can receive: a gate
    /// below `entry_seq` is already satisfied.
    entry_seq: u64,
}

/// The fan-out either wrote every frame or the connection ended; a waiting
/// response proceeds on both paths.
const FLUSH_CLOSED: u64 = u64::MAX;

impl ConnectionSink {
    pub(crate) fn new(
        writer: Arc<tokio::sync::Mutex<Box<dyn pa_types::platform::transport::AsyncWriteHalf>>>,
        entry_seq: u64,
    ) -> Self {
        let (flushed, flushed_anchor) = tokio::sync::watch::channel(0);
        ConnectionSink {
            writer,
            flushed,
            _flushed_anchor: flushed_anchor,
            entry_seq,
        }
    }

    /// Record the fan-out's position after one processed frame (written or
    /// skipped for role reasons: a skipped frame cannot arrive later).
    pub(crate) fn mark_flushed(&self, seq: u64) {
        let _ = self.flushed.send(seq);
    }

    /// The fan-out ended (write failure or closed stream); waiting
    /// responses stop waiting.
    pub(crate) fn mark_closed(&self) {
        let _ = self.flushed.send(FLUSH_CLOSED);
    }

    /// Block until the fan-out flushed `gate` (or ended).
    pub(crate) async fn wait_flushed(&self, gate: u64) {
        // Frames older than `entry_seq` are never delivered to this
        // connection, so a gate below them needs no wait.
        if gate < self.entry_seq {
            return;
        }
        let mut rx = self.flushed.subscribe();
        loop {
            if *rx.borrow_and_update() >= gate {
                return;
            }
            if rx.changed().await.is_err() {
                return;
            }
        }
    }
}

pub(super) fn spawn_connection_events(
    worker: &Arc<Worker>,
    sink: &Arc<ConnectionSink>,
    role: &Arc<std::sync::Mutex<ConnectionRole>>,
    subscription: broadcast::Receiver<Arc<OutboundFrame>>,
    closed_rx: tokio::sync::watch::Receiver<bool>,
) {
    // This connection's subscription. Only authenticated roles stream: the
    // supervisor always, a session client only while attached.
    {
        let worker = Arc::clone(worker);
        let sink = Arc::clone(sink);
        let role = Arc::clone(role);
        let mut closed = closed_rx;
        tokio::spawn(async move {
            let mut events = subscription;
            loop {
                tokio::select! {
                    // Release the subscription and the write half so
                    // the socket fd closes.
                    changed = closed.changed() => {
                        let _ = changed;
                        sink.mark_closed();
                        break;
                    }
                    received = events.recv() => {
                        match received {
                            Ok(frame) => {
                                // A frame this role does not stream still advances the flush
                                // position: a gated response must not wait for it.
                                if role.lock().unwrap().streams_events() {
                                    let active_session_id = active_session_id_of(&frame.payload);
                                    let header = json!({
                                        "kind": "outbound",
                                        "outboundType": frame.outbound_type,
                                        "activeSessionId": active_session_id,
                                    });
                                    if worker
                                        .write_frame(&sink.writer, &header, &frame.payload)
                                        .await
                                        .is_err()
                                    {
                                        sink.mark_closed();
                                        break;
                                    }
                                }
                                sink.mark_flushed(frame.seq);
                            }
                            Err(broadcast::error::RecvError::Lagged(_)) => {}
                            Err(broadcast::error::RecvError::Closed) => {
                                sink.mark_closed();
                                break;
                            }
                        }
                    }
                }
            }
        });
    }
}
