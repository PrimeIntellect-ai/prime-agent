//! The semantic-edge recorder battery: the ledger lifecycle and replay,
//! retry parking, the torn-tail rule, and the stream wrapper.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use pa_agent::stream::{
    AssistantMessageEvent, LlmContext, ModelStream, StreamFn, StreamRequestOptions,
};
use pa_agent::types::{AssistantMessage, Model, StopReason, Usage};
use tempfile::TempDir;

use super::{
    fold_semantic_edges, is_valid_acp_id, side_request_headers, wrap_stream_fn,
    ChildCancelledReason, CompactionStatus, RequestPurpose, SemanticEdge, SemanticEdgeIdentity,
    SemanticEdgeLedgerEvent, SemanticEdgeRecorder, AGENT_SESSION_ID_HEADER, IDEMPOTENCY_KEY_HEADER,
    MODEL_REQUEST_ID_HEADER, REQUEST_PURPOSE_HEADER, SPAWNED_BY_REQUEST_ID_HEADER,
};

const FINGERPRINT_A: [u8; 32] = [1; 32];
const FINGERPRINT_B: [u8; 32] = [2; 32];

/// One identity over a fresh tempdir ledger.
fn identity(session_id: &str) -> (SemanticEdgeIdentity, TempDir) {
    let dir = TempDir::new().unwrap();
    let identity = SemanticEdgeIdentity {
        session_id: session_id.to_string(),
        ledger_path: Some(dir.path().join(super::SEMANTIC_EDGES_LEDGER_FILENAME)),
        parent_session_id: Some("parent-session".to_string()),
        spawned_by_request_id: Some("parent-request".to_string()),
    };
    (identity, dir)
}

fn read_ledger(identity: &SemanticEdgeIdentity) -> Vec<SemanticEdgeLedgerEvent> {
    super::ledger::read_events(identity.ledger_path.as_ref().unwrap())
        .unwrap()
        .unwrap_or_default()
}

fn session_registered(session_id: &str) -> SemanticEdgeLedgerEvent {
    SemanticEdgeLedgerEvent::SessionRegistered {
        session_id: session_id.to_string(),
        parent_session_id: Some("parent-session".to_string()),
        spawned_by_request_id: Some("parent-request".to_string()),
    }
}

fn request_started(session_id: &str, request_id: &str) -> SemanticEdgeLedgerEvent {
    SemanticEdgeLedgerEvent::RequestStarted {
        request_id: request_id.to_string(),
        session_id: session_id.to_string(),
        compaction_id: None,
    }
}

fn request_started_slice(
    session_id: &str,
    compaction_id: &str,
    request_id: &str,
) -> SemanticEdgeLedgerEvent {
    SemanticEdgeLedgerEvent::RequestStarted {
        request_id: request_id.to_string(),
        session_id: session_id.to_string(),
        compaction_id: Some(compaction_id.to_string()),
    }
}

#[test]
fn a_turn_lifecycle_is_ledgered_and_reopening_replays_without_reregistering() {
    let (identity, _dir) = identity("session-a");
    let recorder = SemanticEdgeRecorder::open(identity.clone());
    let first = recorder
        .start_turn_request(FINGERPRINT_A)
        .expect("the recorder mints ids");
    recorder.finish_request(&first);
    let second = recorder
        .start_turn_request(FINGERPRINT_A)
        .expect("the recorder mints ids");
    recorder.fail_request(&second);
    drop(recorder);
    // Reopen: the ledger replays without re-registering, and the last
    // replayed request_started restores the in-flight turn a resumed
    // child's spawn anchors to.
    let reopened = SemanticEdgeRecorder::open(identity.clone());
    assert_eq!(
        reopened.last_turn_request_id().as_deref(),
        Some(second.as_str())
    );
    assert_eq!(
        read_ledger(&identity),
        vec![
            session_registered("session-a"),
            request_started("session-a", &first),
            SemanticEdgeLedgerEvent::RequestFinished {
                request_id: first.clone(),
            },
            request_started("session-a", &second),
            SemanticEdgeLedgerEvent::RequestFailed { request_id: second },
        ]
    );
}

#[test]
fn a_parked_retry_reuses_its_id_only_for_an_identical_body_in_the_same_epoch() {
    let (identity, _dir) = identity("session-b");
    let recorder = Arc::new(SemanticEdgeRecorder::open(identity.clone()));
    let first = recorder
        .start_turn_request(FINGERPRINT_A)
        .expect("the recorder mints ids");
    // The parked retry reuses the id for the identical body and re-logs
    // its request_started; a different body mints a fresh id.
    recorder.prepare_turn_retry();
    assert_eq!(
        recorder.start_turn_request(FINGERPRINT_A).as_deref(),
        Some(first.as_str())
    );
    let different_body = recorder
        .start_turn_request(FINGERPRINT_B)
        .expect("the recorder mints ids");
    assert_ne!(different_body, first);
    // A completed compaction bumps the epoch: a parked id from the old
    // epoch is not reused even for an identical body.
    recorder.begin_compaction(None).commit();
    recorder.prepare_turn_retry();
    let post_compaction = recorder
        .start_turn_request(FINGERPRINT_B)
        .expect("the recorder mints ids");
    assert_ne!(post_compaction, different_body);
    let ledger = read_ledger(&identity);
    let compaction_id = ledger
        .iter()
        .find_map(|event| match event {
            SemanticEdgeLedgerEvent::CompactionBegun { compaction_id, .. } => {
                Some(compaction_id.clone())
            }
            _ => None,
        })
        .expect("the compaction began");
    assert_eq!(
        ledger,
        vec![
            session_registered("session-b"),
            request_started("session-b", &first),
            request_started("session-b", &first),
            request_started("session-b", &different_body),
            SemanticEdgeLedgerEvent::CompactionBegun {
                compaction_id: compaction_id.clone(),
                session_id: "session-b".to_string(),
            },
            SemanticEdgeLedgerEvent::CompactionFinished {
                compaction_id,
                status: super::CompactionStatus::Completed,
            },
            request_started("session-b", &post_compaction),
        ]
    );
}

#[test]
fn a_retry_of_a_finished_request_mints_a_fresh_id() {
    let (identity, _dir) = identity("session-f");
    let recorder = Arc::new(SemanticEdgeRecorder::open(identity));
    // A failed request's retry reuses its id.
    let failed = recorder
        .start_turn_request(FINGERPRINT_A)
        .expect("the recorder mints ids");
    recorder.fail_request(&failed);
    recorder.prepare_turn_retry();
    assert_eq!(
        recorder.start_turn_request(FINGERPRINT_A).as_deref(),
        Some(failed.as_str())
    );
    // A finished request (a completed reply the turn runner rejected) is
    // never re-sent under its id, and its id still anchors child spawns.
    let finished = recorder
        .start_turn_request(FINGERPRINT_B)
        .expect("the recorder mints ids");
    recorder.finish_request(&finished);
    assert_eq!(
        recorder.last_turn_request_id().as_deref(),
        Some(finished.as_str())
    );
    recorder.prepare_turn_retry();
    let retried = recorder
        .start_turn_request(FINGERPRINT_B)
        .expect("the recorder mints ids");
    assert_ne!(retried, finished);
}

/// The parent cancels a child mid-run: one parent -> child
/// `child_cancelled` line anchored to the cancelling request, recorded at
/// most once per child — including across a reopen, whose replay rebuilds
/// the at-most-once claim (nano-rlm #202's `recordSubagentCancel`).
#[test]
fn a_child_cancel_is_ledgered_once_anchored_to_the_cancelling_request() {
    let (identity, _dir) = identity("session-h");
    let recorder = SemanticEdgeRecorder::open(identity.clone());
    let request_id = recorder
        .start_turn_request(FINGERPRINT_A)
        .expect("the recorder mints ids");
    let cancel = SemanticEdgeLedgerEvent::ChildCancelled {
        session_id: "session-h".to_string(),
        child_session_id: "child-session".to_string(),
        request_id: request_id.clone(),
        reason: super::ChildCancelledReason::UserCancel,
    };
    // The same child cancelled twice records one line.
    recorder.record_child_cancelled("child-session", super::ChildCancelledReason::UserCancel);
    recorder.record_child_cancelled("child-session", super::ChildCancelledReason::UserCancel);
    assert_eq!(
        read_ledger(&identity),
        vec![
            session_registered("session-h"),
            request_started("session-h", &request_id),
            cancel.clone(),
        ]
    );
    // A reopen replays the cancel line, so a later cancel of the same
    // child records nothing.
    drop(recorder);
    let reopened = SemanticEdgeRecorder::open(identity.clone());
    reopened.record_child_cancelled("child-session", super::ChildCancelledReason::UserCancel);
    // A different child still records, anchored to the replayed last turn.
    reopened.record_child_cancelled("child-other", super::ChildCancelledReason::ParentDelete);
    assert_eq!(
        read_ledger(&identity),
        vec![
            session_registered("session-h"),
            request_started("session-h", &request_id),
            cancel,
            SemanticEdgeLedgerEvent::ChildCancelled {
                session_id: "session-h".to_string(),
                child_session_id: "child-other".to_string(),
                request_id,
                reason: super::ChildCancelledReason::ParentDelete,
            },
        ]
    );
}

/// A cancel with no live request anchors to nothing: a recorder that
/// never started a turn, or one whose ledger is disabled, records no
/// cancel (an absent edge beats a wrong one).
#[test]
fn a_child_cancel_without_a_live_request_records_nothing() {
    let (identity, _dir) = identity("session-i");
    let recorder = SemanticEdgeRecorder::open(identity.clone());
    // No turn ever started: nothing anchors the cancel.
    recorder.record_child_cancelled("child-session", super::ChildCancelledReason::UserCancel);
    assert_eq!(
        read_ledger(&identity),
        vec![session_registered("session-i")]
    );
    // A live turn first, then a directory at the ledger path fails the
    // cancel's append and permanently disables the recorder (works as
    // root too).
    recorder
        .start_turn_request(FINGERPRINT_A)
        .expect("the recorder mints ids");
    let path = identity.ledger_path.as_ref().unwrap();
    std::fs::remove_file(path).unwrap();
    std::fs::create_dir(path).unwrap();
    recorder.record_child_cancelled("child-session", super::ChildCancelledReason::UserCancel);
    std::fs::remove_dir(path).unwrap();
    // The disabled recorder has no last turn: even a fresh child records
    // no cancel.
    recorder.record_child_cancelled("child-other", super::ChildCancelledReason::UserCancel);
    assert_eq!(read_ledger(&identity), Vec::new());
}

#[tokio::test]
async fn split_summary_slices_commit_in_resolve_order() {
    let (identity, _dir) = identity("session-g");
    let recorder = Arc::new(SemanticEdgeRecorder::open(identity.clone()));
    let mut compaction = recorder.begin_compaction(None);
    let (release_first, first_gate) = tokio::sync::oneshot::channel::<()>();
    let mut first = Box::pin(super::summary_slice_call(
        Some(&compaction),
        None,
        move |_| async move {
            let _gate = first_gate.await;
            Ok::<(), anyhow::Error>(())
        },
    ));
    // The first slice starts (ledger) and parks on its gate; the second
    // starts and resolves while the first is still in flight.
    assert!(futures::poll!(first.as_mut()).is_pending());
    super::summary_slice_call(Some(&compaction), None, |_| async {
        Ok::<(), anyhow::Error>(())
    })
    .await
    .expect("the second slice resolves");
    release_first.send(()).expect("the parked slice's gate");
    first.await.expect("the parked slice resolves");
    compaction.commit();
    // The started ids in start order; commit finishes them in resolve
    // order (TS pushes `uncommittedSlices` on resolve): b then a.
    let ledger = read_ledger(&identity);
    let compaction_id = ledger
        .iter()
        .find_map(|event| match event {
            SemanticEdgeLedgerEvent::CompactionBegun { compaction_id, .. } => {
                Some(compaction_id.clone())
            }
            _ => None,
        })
        .expect("the compaction began");
    let slices: Vec<String> = ledger
        .iter()
        .filter_map(|event| match event {
            SemanticEdgeLedgerEvent::RequestStarted {
                request_id,
                compaction_id: Some(_),
                ..
            } => Some(request_id.clone()),
            _ => None,
        })
        .collect();
    let (a, b) = (&slices[0], &slices[1]);
    assert_eq!(
        read_ledger(&identity),
        vec![
            session_registered("session-g"),
            SemanticEdgeLedgerEvent::CompactionBegun {
                compaction_id: compaction_id.clone(),
                session_id: "session-g".to_string(),
            },
            request_started_slice("session-g", &compaction_id, a),
            request_started_slice("session-g", &compaction_id, b),
            SemanticEdgeLedgerEvent::RequestFinished {
                request_id: b.clone()
            },
            SemanticEdgeLedgerEvent::RequestFinished {
                request_id: a.clone()
            },
            SemanticEdgeLedgerEvent::CompactionFinished {
                compaction_id,
                status: super::CompactionStatus::Completed,
            },
        ]
    );
}

#[test]
fn a_side_request_is_ledgered_and_stays_out_of_the_conversation() {
    let (identity, _dir) = identity("session-a");
    let recorder = SemanticEdgeRecorder::open(identity.clone());
    let first = recorder.start_turn_request(FINGERPRINT_A).unwrap();
    recorder.finish_request(&first);
    let headers = side_request_headers(
        Some(&recorder),
        RequestPurpose::SideQuestion,
        Some(BTreeMap::from([("X-Team".to_string(), "t".to_string())])),
    )
    .unwrap();
    let side = headers[MODEL_REQUEST_ID_HEADER].clone();
    let mut expected =
        expected_headers(&side, "session-a", Some("parent-request"), "side_question");
    expected.insert("X-Team".to_string(), "t".to_string());
    assert_eq!(headers, expected);
    // A child spawned now still anchors to the turn.
    assert_eq!(recorder.last_turn_request_id(), Some(first.clone()));
    let second = recorder.start_turn_request(FINGERPRINT_B).unwrap();
    recorder.finish_request(&second);

    let events = read_ledger(&identity);
    assert_eq!(
        events[3],
        SemanticEdgeLedgerEvent::SideRequest {
            request_id: side,
            session_id: "session-a".to_string(),
            purpose: RequestPurpose::SideQuestion,
        }
    );
    // The next turn continues the last one, as if nothing came between.
    assert_eq!(
        fold_semantic_edges(&[events]).edges,
        vec![SemanticEdge {
            source_request_id: first,
            target_request_id: second,
            edge_type: "continuation".to_string(),
        }]
    );
}

#[test]
fn a_ledger_failure_drops_the_spawn_anchor() {
    let (identity, _dir) = identity("session-e");
    let recorder = SemanticEdgeRecorder::open(identity.clone());
    recorder
        .start_turn_request(FINGERPRINT_A)
        .expect("the recorder mints ids");
    // A directory at the ledger path fails the next append (works as
    // root too).
    let path = identity.ledger_path.as_ref().unwrap();
    std::fs::remove_file(path).unwrap();
    std::fs::create_dir(path).unwrap();
    assert_eq!(
        (
            recorder.start_turn_request(FINGERPRINT_B),
            recorder.last_turn_request_id()
        ),
        (None, None)
    );
}

#[test]
fn a_torn_final_line_is_ignored_on_replay_and_truncated_before_the_next_append() {
    let (identity, _dir) = identity("session-c");
    let registered = session_registered("session-c");
    let mut torn = serde_json::to_string(&registered).unwrap();
    torn.push('\n');
    torn.push_str("{\"type\":\"request_st");
    std::fs::write(identity.ledger_path.as_ref().unwrap(), torn).unwrap();
    // The replay skips the unterminated final line even though its prefix
    // parses: no turn is restored.
    let recorder = SemanticEdgeRecorder::open(identity.clone());
    assert_eq!(recorder.last_turn_request_id(), None);
    let request_id = recorder
        .start_turn_request(FINGERPRINT_A)
        .expect("the recorder mints ids");
    // The append truncated the torn tail at its byte offset first: the
    // file bytes are exactly the registered line and the new event.
    let mut expected = serde_json::to_string(&registered).unwrap().into_bytes();
    expected.push(b'\n');
    expected.extend(
        serde_json::to_string(&request_started("session-c", &request_id))
            .unwrap()
            .into_bytes(),
    );
    expected.push(b'\n');
    let bytes = std::fs::read(identity.ledger_path.as_ref().unwrap()).unwrap();
    assert_eq!(bytes, expected);
}

/// A stream fn that records the request options and serves the scripted
/// events as one stream (an empty script serves a closed, unsettled
/// stream).
fn capturing_stream_fn(
    events: Vec<AssistantMessageEvent>,
) -> (Arc<Mutex<Vec<StreamRequestOptions>>>, StreamFn) {
    let captured: Arc<Mutex<Vec<StreamRequestOptions>>> = Arc::new(Mutex::new(Vec::new()));
    let stream_fn: StreamFn = {
        let captured = Arc::clone(&captured);
        Arc::new(move |_model, _context, options| {
            let captured = Arc::clone(&captured);
            let events = events.clone();
            Box::pin(async move {
                captured.lock().unwrap().push(options);
                let (handle, stream) = pa_agent::stream::event_stream();
                for event in events {
                    handle.push(event);
                }
                handle.end(None);
                Ok(Box::new(stream) as Box<dyn ModelStream>)
            })
        })
    };
    (captured, stream_fn)
}

fn terminal_event(reason: StopReason) -> AssistantMessageEvent {
    let message = AssistantMessage {
        content: Vec::new(),
        api: "test".to_string(),
        provider: "test".to_string(),
        model: "m".to_string(),
        response_model: None,
        response_id: None,
        diagnostics: None,
        usage: Usage::zero(),
        stop_reason: reason,
        stop_reason_raw: None,
        error_message: None,
        timestamp: 0,
    };
    match reason {
        StopReason::Error | StopReason::Aborted => AssistantMessageEvent::Error {
            reason,
            error: message,
        },
        _ => AssistantMessageEvent::Done { reason, message },
    }
}

/// Every header a request of the session carries.
fn expected_headers(
    id: &str,
    session_id: &str,
    spawned_by: Option<&str>,
    purpose: &str,
) -> BTreeMap<String, String> {
    [
        (MODEL_REQUEST_ID_HEADER, Some(id)),
        (
            IDEMPOTENCY_KEY_HEADER,
            matches!(purpose, "turn" | "compaction").then_some(id),
        ),
        (AGENT_SESSION_ID_HEADER, Some(session_id)),
        (SPAWNED_BY_REQUEST_ID_HEADER, spawned_by),
        (REQUEST_PURPOSE_HEADER, Some(purpose)),
    ]
    .into_iter()
    .filter_map(|(name, value)| Some((name.to_string(), value?.to_string())))
    .collect()
}

/// The request id a wrapped call carried, with exactly the headers of a turn.
fn bound_request_id(
    captured: &Mutex<Vec<StreamRequestOptions>>,
    session_id: &str,
    spawned_by: Option<&str>,
) -> String {
    let options = captured.lock().unwrap().first().expect("one call").clone();
    let headers = options.headers.expect("the wrapped call carries headers");
    let id = headers[MODEL_REQUEST_ID_HEADER].clone();
    assert_eq!(
        headers,
        expected_headers(&id, session_id, spawned_by, "turn")
    );
    id
}

async fn wrapped_call(
    recorder: &Arc<SemanticEdgeRecorder>,
    inner: StreamFn,
) -> Box<dyn ModelStream> {
    wrap_stream_fn(Arc::clone(recorder), inner)(
        Model::unknown(),
        LlmContext::default(),
        StreamRequestOptions::default(),
    )
    .await
    .expect("the wrapped stream starts")
}

#[tokio::test]
async fn turn_requests_carry_both_headers_and_settle_by_stop_reason() {
    let (identity, _dir) = identity("session-d");
    let recorder = Arc::new(SemanticEdgeRecorder::open(identity.clone()));
    // A stop stream commits, an error stream fails, and a dropped
    // unsettled stream fails.
    let (captured_stop, stop_fn) = capturing_stream_fn(vec![terminal_event(StopReason::Stop)]);
    let (captured_error, error_fn) = capturing_stream_fn(vec![terminal_event(StopReason::Error)]);
    let (captured_dropped, dropped_fn) = capturing_stream_fn(Vec::new());
    let committed_id = {
        let mut stream = wrapped_call(&recorder, stop_fn).await;
        stream.result().await.expect("the stop result");
        bound_request_id(&captured_stop, "session-d", Some("parent-request"))
    };
    let failed_id = {
        let mut stream = wrapped_call(&recorder, error_fn).await;
        stream.result().await.expect("the error result");
        bound_request_id(&captured_error, "session-d", Some("parent-request"))
    };
    let dropped_id = {
        let stream = wrapped_call(&recorder, dropped_fn).await;
        let id = bound_request_id(&captured_dropped, "session-d", Some("parent-request"));
        drop(stream);
        id
    };
    assert_eq!(
        read_ledger(&identity),
        vec![
            session_registered("session-d"),
            request_started("session-d", &committed_id),
            SemanticEdgeLedgerEvent::RequestFinished {
                request_id: committed_id,
            },
            request_started("session-d", &failed_id),
            SemanticEdgeLedgerEvent::RequestFailed {
                request_id: failed_id,
            },
            request_started("session-d", &dropped_id),
            SemanticEdgeLedgerEvent::RequestFailed {
                request_id: dropped_id,
            },
        ]
    );
}

/// A wrapped call dropped before the inner call returns — a turn abort
/// while the live-auth resolution is in flight, what the agent loop's
/// unbiased abort select does — still fails its started request: the
/// ledger keeps its one-request-one-terminal-event contract, exactly
/// like a dropped unsettled stream.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dropped_call_mid_resolution_fails_its_started_request() {
    use std::time::Duration;

    use crate::models::ResolvedRequestAuth;
    use crate::session_engine::provider_adapter::{
        switchable_stream_fn_with_live_auth, LiveAuthResolver, ProviderTarget,
    };

    let registration =
        pa_ai::faux::register_faux_provider(pa_ai::faux::RegisterFauxProviderOptions {
            api: Some("semantic-dropped-call-test".to_owned()),
            ..Default::default()
        });
    registration.set_repeat_last_response(true);
    registration.set_responses(vec![pa_ai::faux::FauxResponseStep::Message(
        pa_ai::faux::faux_assistant_text_message(
            "ok",
            pa_ai::faux::FauxAssistantMessageOptions::default(),
        ),
    )]);
    let (identity, _dir) = identity("session-dropped-mid-resolution");
    let recorder = Arc::new(SemanticEdgeRecorder::open(identity.clone()));
    // A resolver that blocks until released: the wrapped call parks on
    // the live-auth resolution after `request_started` landed.
    let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let entered_tx = Mutex::new(entered_tx);
    let release_rx = Mutex::new(release_rx);
    let resolver: LiveAuthResolver = Arc::new(move |_model| {
        let _ = entered_tx.lock().unwrap().send(());
        let _ = release_rx.lock().unwrap().recv();
        ResolvedRequestAuth::default()
    });
    let stream_fn = wrap_stream_fn(
        Arc::clone(&recorder),
        switchable_stream_fn_with_live_auth(
            Arc::new(std::sync::RwLock::new(Some(ProviderTarget {
                api_key: Some("captured-key".to_string()),
                model: registration.get_model(),
                service_tier: None,
                headers: None,
            }))),
            resolver,
        ),
    );
    let mut call = stream_fn(
        Model::unknown(),
        LlmContext::default(),
        StreamRequestOptions::default(),
    );
    let pending = futures::poll!(&mut call).is_pending();
    entered_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("the resolution entered");
    drop(call);
    release_tx.send(()).expect("the release channel is open");
    registration.unregister();
    assert!(pending, "the wrapped call parks on the resolution");
    let events = read_ledger(&identity);
    let Some(SemanticEdgeLedgerEvent::RequestStarted { request_id, .. }) = events.get(1) else {
        panic!("the ledger must carry the started request: {events:?}");
    };
    let request_id = request_id.clone();
    assert_eq!(
        events,
        vec![
            session_registered("session-dropped-mid-resolution"),
            request_started("session-dropped-mid-resolution", &request_id),
            SemanticEdgeLedgerEvent::RequestFailed { request_id },
        ]
    );
}

#[tokio::test]
async fn in_memory_recorder_tracks_continuation_edges_without_ledger_file() {
    let recorder = Arc::new(SemanticEdgeRecorder::open(SemanticEdgeIdentity {
        session_id: "ephemeral-session-1".to_string(),
        ledger_path: None,
        parent_session_id: None,
        spawned_by_request_id: None,
    }));
    let (cap1, fn1) = capturing_stream_fn(vec![terminal_event(StopReason::Stop)]);
    let req1 = {
        let mut s = wrapped_call(&recorder, fn1).await;
        s.result().await.expect("turn 1");
        bound_request_id(&cap1, "ephemeral-session-1", None)
    };
    let (cap2, fn2) = capturing_stream_fn(vec![terminal_event(StopReason::Stop)]);
    let req2 = {
        let mut s = wrapped_call(&recorder, fn2).await;
        s.result().await.expect("turn 2");
        bound_request_id(&cap2, "ephemeral-session-1", None)
    };
    let edge_set = fold_semantic_edges(&[recorder.events()]);
    assert_eq!(
        edge_set.edges,
        vec![SemanticEdge {
            source_request_id: req1,
            target_request_id: req2,
            edge_type: "continuation".to_string(),
        }]
    );
}

#[test]
fn fold_derives_compaction_subagent_and_retry_edges_with_verifiers_invariants() {
    let parent_ledger = vec![
        SemanticEdgeLedgerEvent::SessionRegistered {
            session_id: "root".to_string(),
            parent_session_id: None,
            spawned_by_request_id: None,
        },
        // Turn 1 commits.
        SemanticEdgeLedgerEvent::RequestStarted {
            request_id: "r1".to_string(),
            session_id: "root".to_string(),
            compaction_id: None,
        },
        SemanticEdgeLedgerEvent::RequestFinished {
            request_id: "r1".to_string(),
        },
        // Compaction attempt: one failed slice (uncommitted) + one committed slice.
        SemanticEdgeLedgerEvent::CompactionBegun {
            compaction_id: "c1".to_string(),
            session_id: "root".to_string(),
        },
        SemanticEdgeLedgerEvent::RequestStarted {
            request_id: "c1-bad".to_string(),
            session_id: "root".to_string(),
            compaction_id: Some("c1".to_string()),
        },
        SemanticEdgeLedgerEvent::RequestFailed {
            request_id: "c1-bad".to_string(),
        },
        SemanticEdgeLedgerEvent::RequestStarted {
            request_id: "c1-ok".to_string(),
            session_id: "root".to_string(),
            compaction_id: Some("c1".to_string()),
        },
        SemanticEdgeLedgerEvent::RequestFinished {
            request_id: "c1-ok".to_string(),
        },
        SemanticEdgeLedgerEvent::CompactionFinished {
            compaction_id: "c1".to_string(),
            status: CompactionStatus::Completed,
        },
        // Child returned before turn 2.
        SemanticEdgeLedgerEvent::ChildReturned {
            session_id: "root".to_string(),
            child_session_id: "child-1".to_string(),
            request_id: "ch1-r2".to_string(),
        },
        // Turn 2 fails first attempt, then retry re-claims compaction + child return.
        SemanticEdgeLedgerEvent::RequestStarted {
            request_id: "r2".to_string(),
            session_id: "root".to_string(),
            compaction_id: None,
        },
        SemanticEdgeLedgerEvent::RequestFailed {
            request_id: "r2".to_string(),
        },
        SemanticEdgeLedgerEvent::RequestStarted {
            request_id: "r2".to_string(),
            session_id: "root".to_string(),
            compaction_id: None,
        },
        SemanticEdgeLedgerEvent::RequestFinished {
            request_id: "r2".to_string(),
        },
        // Parent cancels child-2 during turn 2.
        SemanticEdgeLedgerEvent::ChildCancelled {
            session_id: "root".to_string(),
            child_session_id: "child-2".to_string(),
            request_id: "r2".to_string(),
            reason: ChildCancelledReason::ParentDelete,
        },
    ];
    let child1_ledger = vec![
        SemanticEdgeLedgerEvent::SessionRegistered {
            session_id: "child-1".to_string(),
            parent_session_id: Some("root".to_string()),
            spawned_by_request_id: Some("r1".to_string()),
        },
        SemanticEdgeLedgerEvent::RequestStarted {
            request_id: "ch1-r1".to_string(),
            session_id: "child-1".to_string(),
            compaction_id: None,
        },
        SemanticEdgeLedgerEvent::RequestFinished {
            request_id: "ch1-r1".to_string(),
        },
        SemanticEdgeLedgerEvent::RequestStarted {
            request_id: "ch1-r2".to_string(),
            session_id: "child-1".to_string(),
            compaction_id: None,
        },
        SemanticEdgeLedgerEvent::RequestFinished {
            request_id: "ch1-r2".to_string(),
        },
    ];
    let child2_ledger = vec![
        SemanticEdgeLedgerEvent::SessionRegistered {
            session_id: "child-2".to_string(),
            parent_session_id: Some("root".to_string()),
            spawned_by_request_id: Some("r1".to_string()),
        },
        SemanticEdgeLedgerEvent::RequestStarted {
            request_id: "ch2-r1".to_string(),
            session_id: "child-2".to_string(),
            compaction_id: None,
        },
        SemanticEdgeLedgerEvent::RequestFinished {
            request_id: "ch2-r1".to_string(),
        },
    ];

    let edge_set = fold_semantic_edges(&[parent_ledger, child1_ledger, child2_ledger]);
    assert_eq!(
        edge_set.edges,
        vec![
            SemanticEdge {
                source_request_id: "r1".to_string(),
                target_request_id: "c1-ok".to_string(),
                edge_type: "compaction_attempt".to_string(),
            },
            SemanticEdge {
                source_request_id: "c1-ok".to_string(),
                target_request_id: "r2".to_string(),
                edge_type: "compaction".to_string(),
            },
            SemanticEdge {
                source_request_id: "ch1-r2".to_string(),
                target_request_id: "r2".to_string(),
                edge_type: "subagent_return".to_string(),
            },
            SemanticEdge {
                source_request_id: "ch1-r1".to_string(),
                target_request_id: "ch1-r2".to_string(),
                edge_type: "continuation".to_string(),
            },
            SemanticEdge {
                source_request_id: "r1".to_string(),
                target_request_id: "ch1-r1".to_string(),
                edge_type: "subagent_call".to_string(),
            },
            SemanticEdge {
                source_request_id: "r1".to_string(),
                target_request_id: "ch2-r1".to_string(),
                edge_type: "subagent_call".to_string(),
            },
            SemanticEdge {
                source_request_id: "r2".to_string(),
                target_request_id: "ch2-r1".to_string(),
                edge_type: "subagent_cancel".to_string(),
            },
        ]
    );
    assert!(is_valid_acp_id("abc-123_456:789.0"));
    assert!(!is_valid_acp_id(""));
    assert!(!is_valid_acp_id("bad/slash"));
}

#[test]
fn fold_restores_claims_from_abandoned_turn_without_terminal_event() {
    let parent_ledger = vec![
        SemanticEdgeLedgerEvent::SessionRegistered {
            session_id: "root".to_string(),
            parent_session_id: None,
            spawned_by_request_id: None,
        },
        SemanticEdgeLedgerEvent::RequestStarted {
            request_id: "r1".to_string(),
            session_id: "root".to_string(),
            compaction_id: None,
        },
        SemanticEdgeLedgerEvent::RequestFinished {
            request_id: "r1".to_string(),
        },
        SemanticEdgeLedgerEvent::CompactionBegun {
            compaction_id: "c1".to_string(),
            session_id: "root".to_string(),
        },
        SemanticEdgeLedgerEvent::RequestStarted {
            request_id: "c1-ok".to_string(),
            session_id: "root".to_string(),
            compaction_id: Some("c1".to_string()),
        },
        SemanticEdgeLedgerEvent::RequestFinished {
            request_id: "c1-ok".to_string(),
        },
        SemanticEdgeLedgerEvent::CompactionFinished {
            compaction_id: "c1".to_string(),
            status: CompactionStatus::Completed,
        },
        SemanticEdgeLedgerEvent::ChildReturned {
            session_id: "root".to_string(),
            child_session_id: "child-1".to_string(),
            request_id: "ch1-r1".to_string(),
        },
        // Worker died abruptly after RequestStarted(r2-abandoned): no RequestFailed/RequestFinished.
        SemanticEdgeLedgerEvent::RequestStarted {
            request_id: "r2-abandoned".to_string(),
            session_id: "root".to_string(),
            compaction_id: None,
        },
        // Another child returned after recovery before the resumed turn starts.
        SemanticEdgeLedgerEvent::ChildReturned {
            session_id: "root".to_string(),
            child_session_id: "child-2".to_string(),
            request_id: "ch2-r1".to_string(),
        },
        // Resumed turn must reclaim r2-abandoned's compaction source and both child returns.
        SemanticEdgeLedgerEvent::RequestStarted {
            request_id: "r2-resumed".to_string(),
            session_id: "root".to_string(),
            compaction_id: None,
        },
        SemanticEdgeLedgerEvent::RequestFinished {
            request_id: "r2-resumed".to_string(),
        },
    ];
    let edge_set = fold_semantic_edges(&[parent_ledger]);
    assert_eq!(
        edge_set.edges,
        vec![
            SemanticEdge {
                source_request_id: "r1".to_string(),
                target_request_id: "c1-ok".to_string(),
                edge_type: "compaction_attempt".to_string(),
            },
            SemanticEdge {
                source_request_id: "c1-ok".to_string(),
                target_request_id: "r2-resumed".to_string(),
                edge_type: "compaction".to_string(),
            },
            SemanticEdge {
                source_request_id: "ch1-r1".to_string(),
                target_request_id: "r2-resumed".to_string(),
                edge_type: "subagent_return".to_string(),
            },
            SemanticEdge {
                source_request_id: "ch2-r1".to_string(),
                target_request_id: "r2-resumed".to_string(),
                edge_type: "subagent_return".to_string(),
            },
        ]
    );
}

#[test]
fn fold_prefers_newer_compaction_over_abandoned_turn_compaction_claim() {
    let parent_ledger = vec![
        SemanticEdgeLedgerEvent::SessionRegistered {
            session_id: "root".to_string(),
            parent_session_id: None,
            spawned_by_request_id: None,
        },
        SemanticEdgeLedgerEvent::RequestStarted {
            request_id: "r1".to_string(),
            session_id: "root".to_string(),
            compaction_id: None,
        },
        SemanticEdgeLedgerEvent::RequestFinished {
            request_id: "r1".to_string(),
        },
        SemanticEdgeLedgerEvent::CompactionBegun {
            compaction_id: "c1".to_string(),
            session_id: "root".to_string(),
        },
        SemanticEdgeLedgerEvent::RequestStarted {
            request_id: "c1-ok".to_string(),
            session_id: "root".to_string(),
            compaction_id: Some("c1".to_string()),
        },
        SemanticEdgeLedgerEvent::RequestFinished {
            request_id: "c1-ok".to_string(),
        },
        SemanticEdgeLedgerEvent::CompactionFinished {
            compaction_id: "c1".to_string(),
            status: CompactionStatus::Completed,
        },
        SemanticEdgeLedgerEvent::ChildReturned {
            session_id: "root".to_string(),
            child_session_id: "child-1".to_string(),
            request_id: "ch1-r1".to_string(),
        },
        // Abandoned turn claims c1-ok and ch1-r1.
        SemanticEdgeLedgerEvent::RequestStarted {
            request_id: "r2-abandoned".to_string(),
            session_id: "root".to_string(),
            compaction_id: None,
        },
        // Newer compaction completes before the resumed turn starts.
        SemanticEdgeLedgerEvent::CompactionBegun {
            compaction_id: "c2".to_string(),
            session_id: "root".to_string(),
        },
        SemanticEdgeLedgerEvent::RequestStarted {
            request_id: "c2-ok".to_string(),
            session_id: "root".to_string(),
            compaction_id: Some("c2".to_string()),
        },
        SemanticEdgeLedgerEvent::RequestFinished {
            request_id: "c2-ok".to_string(),
        },
        SemanticEdgeLedgerEvent::CompactionFinished {
            compaction_id: "c2".to_string(),
            status: CompactionStatus::Completed,
        },
        SemanticEdgeLedgerEvent::RequestStarted {
            request_id: "r2-resumed".to_string(),
            session_id: "root".to_string(),
            compaction_id: None,
        },
        SemanticEdgeLedgerEvent::RequestFinished {
            request_id: "r2-resumed".to_string(),
        },
    ];
    let edge_set = fold_semantic_edges(&[parent_ledger]);
    assert!(
        edge_set.edges.contains(&SemanticEdge {
            source_request_id: "c2-ok".to_string(),
            target_request_id: "r2-resumed".to_string(),
            edge_type: "compaction".to_string(),
        }),
        "newer compaction must win over abandoned turn's older compaction claim: {:?}",
        edge_set.edges
    );
    assert!(
        edge_set.edges.contains(&SemanticEdge {
            source_request_id: "ch1-r1".to_string(),
            target_request_id: "r2-resumed".to_string(),
            edge_type: "subagent_return".to_string(),
        }),
        "abandoned turn's child return must still be restored: {:?}",
        edge_set.edges
    );
    assert!(
        !edge_set
            .edges
            .iter()
            .any(|edge| edge.edge_type == "continuation"),
        "compaction boundary must not emit continuation: {:?}",
        edge_set.edges
    );
}
