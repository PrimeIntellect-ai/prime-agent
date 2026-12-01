//! The ACP surface of `rlm.ask_user_choice`. A `user_choice_requested`
//! worker event becomes an outbound `session/request_permission` request
//! with one `allow_once` option per choice option (`optionId` is the
//! 0-based index). The client's `selected` / `cancelled` outcome becomes
//! the worker's `answer_user_choice` command. A `user_choice_settled` event
//! retires the outbound request id, so a late client response is dropped.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

use pa_types::daemon::DaemonCommand;
use serde_json::{json, Map, Value};
use tokio::sync::Mutex;

use super::daemon::{DaemonAcpState, DaemonLink};
use super::jsonrpc;

/// The outbound request id allocator, scoped to the connection lifetime:
/// a new hosted session continues the sequence instead of restarting at
/// 1, so a delayed response from a closed session can never be mistaken
/// for the new session's outstanding request.
static NEXT_REQUEST_ID: AtomicU64 = AtomicU64::new(0);

/// One request still waiting for the client's response.
pub(crate) struct OutstandingChoice {
    choice_id: String,
    /// The option count the request was sent with, so a response can be
    /// validated while the mapping is still live.
    options: usize,
}

/// The `session/request_permission` requests still waiting for the client,
/// by outbound request id. Lives with the hosted session.
#[derive(Default)]
pub(crate) struct UserChoiceRequests {
    /// Outbound request id to the choice it carries.
    outstanding: HashMap<u64, OutstandingChoice>,
}

impl UserChoiceRequests {
    /// Track one worker event: a request returns the
    /// `session/request_permission` frame to send; a settlement retires its
    /// outbound request id and sends nothing.
    pub(crate) fn on_event(&mut self, event: &Value, acp_session_id: &str) -> Option<Value> {
        let choice_id = event.get("choiceId").and_then(Value::as_str)?;
        match event.get("type").and_then(Value::as_str)? {
            "user_choice_requested" => {
                let sent_options = event
                    .get("options")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len);
                let id = NEXT_REQUEST_ID.fetch_add(1, Ordering::Relaxed) + 1;
                self.outstanding.insert(
                    id,
                    OutstandingChoice {
                        choice_id: choice_id.to_string(),
                        options: sent_options,
                    },
                );
                let options: Vec<Value> = event
                    .get("options")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .enumerate()
                    .map(|(index, label)| {
                        json!({ "optionId": index.to_string(), "name": label, "kind": "allow_once" })
                    })
                    .collect();
                Some(jsonrpc::request(
                    &json!(id),
                    "session/request_permission",
                    &json!({
                        "sessionId": acp_session_id,
                        "toolCall": {
                            "toolCallId": format!("user_choice:{choice_id}"),
                            "title": event.get("question").cloned().unwrap_or(Value::Null),
                            "kind": "other",
                            "status": "pending",
                        },
                        "options": options,
                    }),
                ))
            }
            "user_choice_settled" => {
                self.outstanding
                    .retain(|_, pending| pending.choice_id != choice_id);
                None
            }
            _ => None,
        }
    }
}

/// Answer the pending choice behind one client response. A response for an
/// id no longer outstanding is dropped; everything else settles the
/// question — a `selected` optionId inside the sent range answers it, and
/// an error response, an outcome outside the two the ACP spec defines, or
/// an out-of-range optionId cancels it.
pub(crate) async fn answer_client_response(
    id: Value,
    outcome: Result<Value, Value>,
    link: &DaemonLink,
    state: &Mutex<DaemonAcpState>,
) {
    let (ask, active_session_id) = {
        let mut guard = state.lock().await;
        let Some(hosted) = guard.session.as_mut() else {
            return;
        };
        let Some(ask) = id
            .as_u64()
            .and_then(|id| hosted.user_choices.outstanding.remove(&id))
        else {
            return;
        };
        (ask, hosted.daemon_active_session_id.clone())
    };
    // The request id is consumed, so the worker's question MUST be
    // answered whatever the payload says: an error response or a shape
    // outside the two the ACP spec defines cancels it, or an untimed ask
    // would wait forever with no request left to resolve it.
    let result = match outcome {
        Ok(result) => result,
        Err(_) => json!({ "outcome": { "outcome": "cancelled" } }),
    };
    let (index, cancel) = selected_response(&result, ask.options);
    let _ = link
        .request(DaemonCommand::AnswerUserChoice {
            id: None,
            active_session_id,
            choice_id: ask.choice_id,
            index,
            cancel,
            rest: Map::default(),
        })
        .await;
}

/// Map the client's outcome to the worker's answer, validated against the
/// option count the request was sent with. The request id is consumed
/// either way, so the question must settle: an out-of-range `optionId`
/// would make the worker's `answer` reject the index and leave the
/// question pending with no request left to resolve it, so it cancels
/// like any other unanswerable shape.
pub(crate) fn selected_response(result: &Value, options: usize) -> (Option<u64>, Option<bool>) {
    match result["outcome"]["outcome"].as_str() {
        Some("selected") => match result["outcome"]["optionId"]
            .as_str()
            .and_then(|option| option.parse::<u64>().ok())
        {
            Some(index) if (index as usize) < options => (Some(index), None),
            _ => (None, Some(true)),
        },
        // `cancelled`, a JSON-RPC error response, or any other shape: the
        // id is consumed, so the question must be answered, not left
        // waiting.
        _ => (None, Some(true)),
    }
}
