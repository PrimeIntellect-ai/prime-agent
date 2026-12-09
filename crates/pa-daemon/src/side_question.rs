use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Map, Value};

use crate::engine::{
    side_question_event_value, SessionEngine, SideQuestionOutcome, SideQuestionRequest,
    SIDE_QUESTION_STATUS_RUNNING,
};
use crate::protocol::{response_failure, response_success, DaemonOutbound, DaemonResponse};
use crate::worker::{EventPump, OutboundFrame};
use pa_core::session_engine::side_question::{SideQuestionSink, SideQuestionTurn};

struct SideQuestionRun {
    client_id: String,
    abort: pa_agent::abort::AbortController,
}

pub(crate) struct SideQuestionManager {
    engine: Arc<dyn SessionEngine>,
    events: Arc<EventPump>,
    active_session_id: String,
    runs: Arc<Mutex<HashMap<String, SideQuestionRun>>>,
    closing: AtomicBool,
}

impl SideQuestionManager {
    pub(crate) fn new(
        engine: Arc<dyn SessionEngine>,
        events: Arc<EventPump>,
        active_session_id: String,
    ) -> Self {
        SideQuestionManager {
            engine,
            events,
            active_session_id,
            runs: Arc::new(Mutex::new(HashMap::new())),
            closing: AtomicBool::new(false),
        }
    }

    pub(crate) fn start(&self, payload: &Value) -> DaemonResponse {
        let side_question_id = payload
            .get("sideQuestionId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if side_question_id.is_empty() {
            return response_failure(
                None,
                "start_side_question",
                "Side question id is required",
                None,
            );
        }
        let question = payload
            .get("question")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if question.is_empty() {
            return response_failure(
                None,
                "start_side_question",
                "Question cannot be empty",
                None,
            );
        }
        let client_id = payload
            .get("clientId")
            .and_then(Value::as_str)
            .unwrap_or("anonymous")
            .to_string();
        let previous_turns: Vec<SideQuestionTurn> = payload
            .get("previousTurns")
            .and_then(Value::as_array)
            .map(|turns| {
                turns
                    .iter()
                    .filter_map(|turn| serde_json::from_value(turn.clone()).ok())
                    .collect()
            })
            .unwrap_or_default();

        let controller = pa_agent::abort::AbortController::new();
        {
            let mut runs = self.runs.lock().unwrap();
            if self.closing.load(Ordering::SeqCst) {
                return response_failure(
                    None,
                    "start_side_question",
                    &format!("Active session {} is closing", self.active_session_id),
                    None,
                );
            }
            if runs.contains_key(&side_question_id) {
                return response_failure(
                    None,
                    "start_side_question",
                    &format!("Side question already exists: {side_question_id}"),
                    None,
                );
            }
            if runs.values().any(|run| run.client_id == client_id) {
                return response_failure(
                    None,
                    "start_side_question",
                    "A side question is already running for this client and session",
                    None,
                );
            }
            runs.insert(
                side_question_id.clone(),
                SideQuestionRun {
                    client_id,
                    abort: controller.clone(),
                },
            );
        }
        self.spawn_run(side_question_id, question, previous_turns, controller);
        response_success(None, "start_side_question", None)
    }

    pub(crate) fn abort(&self, payload: &Value) -> DaemonResponse {
        let side_question_id = payload
            .get("sideQuestionId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let client_id = payload
            .get("clientId")
            .and_then(Value::as_str)
            .unwrap_or("anonymous")
            .to_string();
        let runs = self.runs.lock().unwrap();
        let aborted = match runs.get(&side_question_id) {
            Some(run) if run.client_id == client_id => {
                run.abort.abort();
                true
            }
            _ => false,
        };
        response_success(
            None,
            "abort_side_question",
            Some(json!({ "aborted": aborted })),
        )
    }

    pub(crate) fn abort_for_client(&self, client_id: &str) {
        let runs = self.runs.lock().unwrap();
        for run in runs.values() {
            if run.client_id == client_id {
                run.abort.abort();
            }
        }
    }

    pub(crate) fn abort_all(&self) {
        let runs = self.runs.lock().unwrap();
        self.closing.store(true, Ordering::SeqCst);
        for run in runs.values() {
            run.abort.abort();
        }
    }

    pub(crate) async fn abort_all_and_settle(&self, settle_timeout: Duration) {
        self.abort_all();
        let deadline = tokio::time::Instant::now() + settle_timeout;
        loop {
            let drained = self.runs.lock().unwrap().is_empty();
            if drained || tokio::time::Instant::now() >= deadline {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn spawn_run(
        &self,
        side_question_id: String,
        question: String,
        previous_turns: Vec<SideQuestionTurn>,
        controller: pa_agent::abort::AbortController,
    ) {
        let engine = Arc::clone(&self.engine);
        let runs = Arc::clone(&self.runs);
        let sink_events = self.events.clone();
        let sink_active_session_id = self.active_session_id.clone();
        let events = self.events.clone();
        let active_session_id = self.active_session_id.clone();
        let sink_request = SideQuestionRequest {
            side_question_id: side_question_id.clone(),
            question: question.clone(),
            previous_turns: Vec::new(),
        };
        let engine_request = SideQuestionRequest {
            side_question_id: side_question_id.clone(),
            question: question.clone(),
            previous_turns,
        };
        let sink: SideQuestionSink = Arc::new(move |answer| {
            let event = side_question_event_value(
                &sink_request,
                answer,
                SIDE_QUESTION_STATUS_RUNNING,
                None,
            );
            emit_side_question_frame(&sink_events, &sink_active_session_id, event);
            true
        });
        tokio::spawn(async move {
            let initial = SideQuestionRequest {
                side_question_id: side_question_id.clone(),
                question: question.clone(),
                previous_turns: Vec::new(),
            };
            emit_side_question_frame(
                &events,
                &active_session_id,
                side_question_event_value(&initial, "", SIDE_QUESTION_STATUS_RUNNING, None),
            );
            let outcome = {
                let engine = Arc::clone(&engine);
                let signal = controller.signal();
                let sink = Arc::clone(&sink);
                tokio::task::spawn_blocking(move || {
                    engine.run_side_question(engine_request, &signal, &sink)
                })
                .await
            };
            let outcome = outcome.unwrap_or_else(|join_error| SideQuestionOutcome::Failed {
                answer: String::new(),
                error: format!("side question run failed: {join_error}"),
            });
            let event_request = SideQuestionRequest {
                side_question_id: side_question_id.clone(),
                question,
                previous_turns: Vec::new(),
            };
            let event = side_question_event_value(
                &event_request,
                outcome.answer(),
                outcome.status_str(),
                outcome.error_message(),
            );
            {
                let mut runs = runs.lock().unwrap();
                runs.remove(&side_question_id);
                emit_side_question_frame(&events, &active_session_id, event);
            }
        });
    }
}

fn emit_side_question_frame(events: &Arc<EventPump>, active_session_id: &str, event: Value) {
    let outbound = DaemonOutbound::SideQuestionEvent {
        active_session_id: active_session_id.to_string(),
        event,
        rest: Map::default(),
    };
    let payload = serde_json::to_vec(&outbound).unwrap_or_default();
    events.send(OutboundFrame::side_question_event(payload));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{
        BranchSummaryOutcome, BranchSummaryRequest, CompactionOutcome, CompactionRequest,
        EngineEvent, PromptRequest, SessionEngine, SideQuestionOutcome, SideQuestionRequest,
    };

    struct AbortableEngine {
        settle_gate: Option<Arc<AtomicBool>>,
    }

    impl AbortableEngine {
        fn parking() -> Self {
            AbortableEngine { settle_gate: None }
        }

        fn gated(settle_gate: Arc<AtomicBool>) -> Self {
            AbortableEngine {
                settle_gate: Some(settle_gate),
            }
        }
    }

    impl SessionEngine for AbortableEngine {
        fn run_prompt(
            &self,
            _prompt_index: usize,
            _request: PromptRequest,
            _aborted: &dyn Fn() -> bool,
            emit: &mut dyn FnMut(EngineEvent) -> bool,
        ) {
            emit(EngineEvent::Done(Ok(())));
        }

        fn run_side_question(
            &self,
            _request: SideQuestionRequest,
            signal: &pa_agent::abort::AbortSignal,
            _sink: &pa_core::session_engine::side_question::SideQuestionSink,
        ) -> SideQuestionOutcome {
            while !signal.is_aborted() {
                std::thread::sleep(Duration::from_millis(5));
            }
            if let Some(settle_gate) = &self.settle_gate {
                while !settle_gate.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            SideQuestionOutcome::Aborted {
                answer: "partial".to_string(),
            }
        }

        fn run_compaction(
            &self,
            _request: CompactionRequest,
            _signal: &pa_agent::abort::AbortSignal,
        ) -> CompactionOutcome {
            CompactionOutcome::Skipped {
                message: "nothing to compact".to_string(),
            }
        }

        fn run_branch_summary(
            &self,
            _request: BranchSummaryRequest,
            _signal: &pa_agent::abort::AbortSignal,
        ) -> BranchSummaryOutcome {
            BranchSummaryOutcome::Failed {
                error: "unsupported".to_string(),
            }
        }

        fn rebuild_session_context(
            &self,
            _branch_entries: Vec<pa_types::session::FileEntry>,
            _goal_reload: pa_core::session_engine::goal_driver::GoalBranchReload,
        ) -> anyhow::Result<()> {
            Ok(())
        }
    }

    fn start_payload(id: &str, client: &str) -> Value {
        json!({
            "sideQuestionId": id,
            "clientId": client,
            "question": "what?",
        })
    }

    fn probe_no_cancelled_frame_while_registry_held(
        manager: &SideQuestionManager,
        receiver: &mut tokio::sync::broadcast::Receiver<Arc<OutboundFrame>>,
        settle_gate: &AtomicBool,
    ) {
        let runs = manager.runs.lock().unwrap();
        assert!(
            runs.contains_key("sq-1"),
            "the aborted run is still registered when the hold opens"
        );
        settle_gate.store(true, Ordering::SeqCst);
        let deadline = std::time::Instant::now() + Duration::from_millis(500);
        while std::time::Instant::now() < deadline {
            while let Ok(frame) = receiver.try_recv() {
                let payload: Value = serde_json::from_slice(&frame.payload).unwrap();
                let event = payload.get("event").expect("side question event");
                let status = event
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                assert_ne!(
                    status, "cancelled",
                    "the cancelled frame queued while the registry hold was taken: \
                     the terminal emit no longer rides the removal's hold"
                );
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        drop(runs);
    }

    #[tokio::test]
    async fn shutdown_settle_queues_the_cancelled_events() {
        let pump = Arc::new(EventPump::new());
        let mut receiver = pump.subscribe();
        let manager = SideQuestionManager::new(
            Arc::new(AbortableEngine::parking()),
            Arc::clone(&pump),
            "sess-1".to_string(),
        );
        let response = manager.start(&start_payload("sq-1", "client-1"));
        assert!(response.success, "{response:?}");

        manager.abort_all_and_settle(Duration::from_secs(2)).await;

        let mut statuses = Vec::new();
        while let Ok(frame) = receiver.try_recv() {
            let payload: Value = serde_json::from_slice(&frame.payload).unwrap();
            let event = payload.get("event").expect("side question event");
            statuses.push(
                event
                    .get("status")
                    .and_then(Value::as_str)
                    .expect("status")
                    .to_string(),
            );
        }
        assert_eq!(
            statuses,
            vec!["running".to_string(), "cancelled".to_string()],
            "the initial running event and the terminal cancelled event both queued"
        );
        assert!(
            manager.runs.lock().unwrap().is_empty(),
            "the settled run left the registry"
        );
    }

    #[tokio::test]
    async fn start_during_the_close_is_rejected() {
        let pump = Arc::new(EventPump::new());
        let manager = SideQuestionManager::new(
            Arc::new(AbortableEngine::parking()),
            Arc::clone(&pump),
            "sess-1".to_string(),
        );
        let response = manager.start(&start_payload("sq-1", "client-1"));
        assert!(response.success, "{response:?}");

        manager.abort_all_and_settle(Duration::from_secs(2)).await;

        let late = manager.start(&start_payload("sq-2", "client-1"));
        assert!(!late.success, "a start after the close began is rejected");
        assert!(
            late.error
                .as_deref()
                .is_some_and(|message| message.contains("is closing")),
            "the rejection says the session is closing: {late:?}"
        );
    }

    #[tokio::test]
    async fn detach_abort_settles_the_entry_it_aborts() {
        let pump = Arc::new(EventPump::new());
        let mut receiver = pump.subscribe();
        let manager = SideQuestionManager::new(
            Arc::new(AbortableEngine::parking()),
            Arc::clone(&pump),
            "sess-1".to_string(),
        );
        let response = manager.start(&start_payload("sq-1", "client-1"));
        assert!(response.success, "{response:?}");

        manager.abort_for_client("client-1");

        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !manager.runs.lock().unwrap().is_empty() {
            assert!(
                std::time::Instant::now() < deadline,
                "the detached run's entry never settled out of the registry"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let mut statuses = Vec::new();
        while let Ok(frame) = receiver.try_recv() {
            let payload: Value = serde_json::from_slice(&frame.payload).unwrap();
            let event = payload.get("event").expect("side question event");
            statuses.push(
                event
                    .get("status")
                    .and_then(Value::as_str)
                    .expect("status")
                    .to_string(),
            );
        }
        assert_eq!(
            statuses,
            vec!["running".to_string(), "cancelled".to_string()],
            "the detached run still queued its terminal cancelled event"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn same_id_restart_after_the_cancelled_event_is_admitted() {
        let pump = Arc::new(EventPump::new());
        let mut receiver = pump.subscribe();
        let settle_gate = Arc::new(AtomicBool::new(false));
        let manager = SideQuestionManager::new(
            Arc::new(AbortableEngine::gated(Arc::clone(&settle_gate))),
            Arc::clone(&pump),
            "sess-1".to_string(),
        );
        let response = manager.start(&start_payload("sq-1", "client-1"));
        assert!(response.success, "{response:?}");

        manager.abort_for_client("client-1");
        probe_no_cancelled_frame_while_registry_held(&manager, &mut receiver, &settle_gate);

        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let cancelled = loop {
            if let Ok(frame) = receiver.try_recv() {
                let payload: Value = serde_json::from_slice(&frame.payload).unwrap();
                let event = payload.get("event").expect("side question event");
                if event.get("status").and_then(Value::as_str) == Some("cancelled") {
                    break event.clone();
                }
                continue;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the cancelled frame never queued after the hold released"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        };
        assert_eq!(cancelled.get("id"), Some(&serde_json::json!("sq-1")));

        let restart = manager.start(&start_payload("sq-1", "client-1"));
        assert!(restart.success, "same-id restart after cancel: {restart:?}");

        manager.abort_for_client("client-1");
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !manager.runs.lock().unwrap().is_empty() {
            assert!(
                std::time::Instant::now() < deadline,
                "the restarted run's entry never settled out of the registry"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}
