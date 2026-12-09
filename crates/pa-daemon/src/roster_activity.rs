use std::sync::Arc;

use crate::worker::{EventPump, OutboundFrame};

pub(crate) const ROSTER_PUSH_DISABLE_ENV: &str = "PA_WORKER_DISABLE_ROSTER_PUSH";

pub(crate) const ROSTER_SESSION_EVENT_TRIGGERS: &[&str] = &[
    "turn_start",
    "turn_end",
    "agent_end",
    "rlm_progress_note",
    "bash_start",
    "bash_end",
    "compaction_start",
    "compaction_end",
    "auto_retry_start",
    "auto_retry_end",
    "tool_execution_start",
    "tool_execution_end",
    "message_end",
    "session_action_update",
    "session_info_changed",
    "thinking_level_changed",
];

pub(crate) fn frame_triggers_roster_flush(frame: &OutboundFrame) -> bool {
    #[derive(serde::Deserialize)]
    struct Envelope<'a> {
        #[serde(rename = "type", borrow)]
        kind: &'a str,
        #[serde(borrow, default)]
        event: Option<EventType<'a>>,
    }
    #[derive(serde::Deserialize)]
    struct EventType<'a> {
        #[serde(rename = "type", borrow)]
        kind: &'a str,
    }
    if frame.outbound_type != "session_event" {
        return false;
    }
    match serde_json::from_slice::<Envelope>(&frame.payload) {
        Ok(envelope) => match envelope.kind {
            "session_closed" | "session_replaced" => true,
            _ => envelope
                .event
                .is_some_and(|event| ROSTER_SESSION_EVENT_TRIGGERS.contains(&event.kind)),
        },
        Err(_) => false,
    }
}

pub(crate) struct RosterPushQueue {
    inner: Option<Arc<PushState>>,
}

struct PushState {
    notify: tokio::sync::Notify,
    pending: std::sync::atomic::AtomicBool,
}

impl Clone for RosterPushQueue {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl RosterPushQueue {
    pub(crate) fn disabled() -> Self {
        Self { inner: None }
    }

    #[cfg(test)]
    pub(crate) fn observed_for_test() -> (Self, impl Fn() -> bool) {
        let state = Arc::new(PushState {
            notify: tokio::sync::Notify::new(),
            pending: std::sync::atomic::AtomicBool::new(false),
        });
        let observed = Arc::clone(&state);
        (Self { inner: Some(state) }, move || {
            observed.pending.load(std::sync::atomic::Ordering::SeqCst)
        })
    }

    pub(crate) fn push(&self) {
        let Some(state) = &self.inner else {
            return;
        };
        if !state
            .pending
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            state.notify.notify_one();
        }
    }

    pub(crate) fn spawn(context: crate::worker::RosterPushContext) -> Self {
        if std::env::var_os(ROSTER_PUSH_DISABLE_ENV).is_some()
            || context.worker_token.is_empty()
            || context.roster_link.socket_path().as_os_str().is_empty()
        {
            return Self::disabled();
        }
        let state = Arc::new(PushState {
            notify: tokio::sync::Notify::new(),
            pending: std::sync::atomic::AtomicBool::new(false),
        });
        let consumer = Arc::clone(&state);
        tokio::spawn(async move {
            loop {
                consumer.notify.notified().await;
                consumer
                    .pending
                    .store(false, std::sync::atomic::Ordering::SeqCst);
                crate::worker::push_roster_delta(&context).await;
            }
        });
        Self { inner: Some(state) }
    }
}

pub(crate) fn spawn_running_children_watch(
    children: &crate::rlm_children::SupervisorChildSessions,
    queue: RosterPushQueue,
) {
    if queue.inner.is_none() {
        return;
    }
    let mut running = children.subscribe_running();
    tokio::spawn(async move {
        while running.changed().await.is_ok() {
            queue.push();
        }
    });
}

pub(crate) fn spawn_child_outcome_republish_watch(
    registration: &crate::registration::RegistrationHandle,
    children: &Arc<crate::rlm_children::SupervisorChildSessions>,
) {
    let mut registered = registration.subscribe_registered();
    let children = Arc::downgrade(children);
    tokio::spawn(async move {
        while registered.changed().await.is_ok() {
            let Some(children) = children.upgrade() else {
                return;
            };
            children.republish_outcomes_after_registration();
        }
    });
}

pub(crate) fn spawn_roster_activity_watch(events: &Arc<EventPump>, queue: RosterPushQueue) {
    if queue.inner.is_none() {
        return;
    }
    let mut frames = events.subscribe();
    tokio::spawn(async move {
        loop {
            match frames.recv().await {
                Ok(frame) => {
                    if frame_triggers_roster_flush(&frame) {
                        queue.push();
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => queue.push(),
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::supervisor_link::SupervisorLink;
    #[cfg(unix)]
    use crate::worker::SessionCore;
    use serde_json::json;
    #[cfg(unix)]
    use serde_json::Value;
    #[cfg(unix)]
    use std::sync::Mutex;
    #[cfg(unix)]
    use std::time::Duration;
    #[cfg(unix)]
    use tokio::io::AsyncWriteExt;

    fn session_event_frame(event: &serde_json::Value) -> OutboundFrame {
        let payload = json!({
            "type": "session_event",
            "activeSessionId": "session-1",
            "event": event,
        });
        OutboundFrame::session_event(serde_json::to_vec(&payload).unwrap())
    }

    #[test]
    fn every_ts_trigger_event_type_flushes() {
        for event_type in ROSTER_SESSION_EVENT_TRIGGERS {
            let frame = session_event_frame(&json!({ "type": event_type }));
            assert!(
                frame_triggers_roster_flush(&frame),
                "{event_type} must trigger a roster flush"
            );
        }
    }

    #[test]
    fn non_trigger_events_and_frame_kinds_stay_silent() {
        for event_type in [
            "message_start",
            "message_update",
            "tool_execution_update",
            "agent_start",
            "goal_update",
            "ipython_sent_agent_message",
        ] {
            let frame = session_event_frame(&json!({ "type": event_type }));
            assert!(
                !frame_triggers_roster_flush(&frame),
                "{event_type} must not trigger a roster flush"
            );
        }
        let side_question_payload = serde_json::to_vec(&json!({
            "type": "side_question_event",
            "activeSessionId": "s",
            "event": { "type": "message_end" },
        }))
        .unwrap();
        assert!(!frame_triggers_roster_flush(
            &OutboundFrame::side_question_event(side_question_payload)
        ));
        let closed_payload = serde_json::to_vec(&json!({
            "type": "session_closed",
            "activeSessionId": "s",
            "reason": "done",
        }))
        .unwrap();
        assert!(frame_triggers_roster_flush(&OutboundFrame::session_event(
            closed_payload
        )));
        let replaced_payload = serde_json::to_vec(&json!({
            "type": "session_replaced",
            "activeSessionId": "s",
        }))
        .unwrap();
        assert!(frame_triggers_roster_flush(&OutboundFrame::session_event(
            replaced_payload
        )));
    }

    #[test]
    fn the_disabled_queue_never_pushes() {
        let queue = RosterPushQueue::disabled();
        queue.push();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_burst_collapses_behind_a_slow_supervisor() {
        let dir = tempfile::TempDir::new().unwrap();
        let socket = dir.path().join("sup.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let recorded = Arc::new(Mutex::new(Vec::<Value>::new()));
        let sink = Arc::clone(&recorded);
        let server = tokio::spawn(async move {
            use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let sink = Arc::clone(&sink);
                tokio::spawn(async move {
                    let (reader, mut writer) = stream.into_split();
                    writer
                        .write_all(
                            br#"{"type":"daemon_hello"}
"#,
                        )
                        .await
                        .unwrap();
                    let mut lines = BufReader::new(reader);
                    loop {
                        let mut line = String::new();
                        if lines.read_line(&mut line).await.unwrap_or(0) == 0 {
                            return;
                        }
                        if line.trim().is_empty() {
                            continue;
                        }
                        let Ok(request) = serde_json::from_str::<Value>(line.trim()) else {
                            continue;
                        };
                        tokio::time::sleep(Duration::from_millis(400)).await;
                        sink.lock()
                            .unwrap()
                            .push(request["command"]["summary"].clone());
                        let response = serde_json::to_string(&crate::protocol::response_line(
                            &crate::protocol::response_success(
                                request["id"].as_str(),
                                "worker_roster_delta",
                                None,
                            ),
                        ))
                        .unwrap();
                        writer.write_all(response.as_bytes()).await.unwrap();
                        writer.write_all(b"\n").await.unwrap();
                    }
                });
            }
        });
        let engine: Arc<dyn crate::engine::SessionEngine> =
            Arc::new(crate::engine::ScriptedEngine::default());
        let queue = RosterPushQueue::spawn(crate::worker::RosterPushContext {
            core: Arc::new(Mutex::new(crate::worker::SessionCore::test_core(
                None,
                "/tmp".to_string(),
            ))),
            engine,
            user_bash: Arc::new(crate::user_bash::UserBash::new()),
            roster_link: Arc::new(SupervisorLink::new(socket)),
            worker_token: "token".to_string(),
            worker_instance_id: "instance".to_string(),
            roster_delta_sequence: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        });
        for _ in 0..50 {
            queue.push();
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
        let summaries = recorded.lock().unwrap().clone();
        assert!(
            !summaries.is_empty(),
            "the queue never flushed behind the slow supervisor"
        );
        assert!(
            summaries.len() <= 3,
            "the burst did not collapse behind the slow supervisor: {} flushes",
            summaries.len()
        );
        assert_eq!(
            summaries.last().cloned().unwrap_or(Value::Null)["activity"],
            json!("idle"),
            "the flush composed a stale or wrong state: {summaries:?}"
        );
        server.abort();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_wedged_supervisor_holds_one_in_flight_roster_push() {
        type StubArrival = (Value, tokio::net::unix::OwnedWriteHalf);
        let dir = tempfile::TempDir::new().unwrap();
        let socket = dir.path().join("sup.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let (requests_tx, mut requests_rx) = tokio::sync::mpsc::unbounded_channel::<StubArrival>();
        let server = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let requests_tx = requests_tx.clone();
                tokio::spawn(async move {
                    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
                    let (reader, mut writer) = stream.into_split();
                    writer
                        .write_all(b"{\"type\":\"daemon_hello\"}\n")
                        .await
                        .unwrap();
                    let mut line = String::new();
                    if BufReader::new(reader)
                        .read_line(&mut line)
                        .await
                        .unwrap_or(0)
                        == 0
                    {
                        return;
                    }
                    let Ok(request) = serde_json::from_str::<Value>(line.trim()) else {
                        return;
                    };
                    requests_tx.send((request, writer)).unwrap();
                });
            }
        });
        let queue = RosterPushQueue::spawn(crate::worker::RosterPushContext {
            core: Arc::new(Mutex::new(SessionCore::test_core(None, "/tmp".to_string()))),
            engine: Arc::new(crate::engine::ScriptedEngine::default()),
            user_bash: Arc::new(crate::user_bash::UserBash::new()),
            roster_link: Arc::new(SupervisorLink::new(socket)),
            worker_token: "token".to_string(),
            worker_instance_id: "instance".to_string(),
            roster_delta_sequence: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        });
        for _ in 0..5 {
            queue.push();
        }
        let (first, mut first_writer) = requests_rx.recv().await.expect("first flush");
        assert_eq!(first["command"]["sequence"], json!(1));
        for _ in 0..5 {
            queue.push();
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(200), requests_rx.recv())
                .await
                .is_err(),
            "a second roster request was in flight while the supervisor held the first open",
        );
        let response = serde_json::to_string(&crate::protocol::response_line(
            &crate::protocol::response_success(first["id"].as_str(), "worker_roster_delta", None),
        ))
        .unwrap();
        first_writer
            .write_all(format!("{response}\n").as_bytes())
            .await
            .unwrap();
        let follow_up = requests_rx.recv().await.expect("follow-up flush");
        assert_eq!(
            follow_up.0["command"]["sequence"],
            json!(2),
            "the burst behind the wedged request must collapse into one follow-up"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(200), requests_rx.recv())
                .await
                .is_err(),
            "the collapsed burst flushed more than one follow-up",
        );
        server.abort();
    }
}
