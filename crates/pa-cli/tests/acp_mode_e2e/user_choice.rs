//! `rlm.ask_user_choice` over ACP: a pending choice reaches the client as a
//! `session/request_permission` request, and the client's outcome answers
//! the kernel's question.

use super::{
    daemon_request, initialize_and_new_session, kernel_python, live_sessions, AcpChild, TIMEOUT,
};
use serde_json::{json, Value};

/// The turn's cell asks one question and prints what came back.
fn choice_script() -> Value {
    let cell = "try:\n    picked = await rlm.ask_user_choice(\"Which color?\", [\"red\", \"green\", \"blue\"])\n    print(f\"PICKED={picked}\")\nexcept rlm.UserChoiceCancelled as error:\n    print(f\"CANCELLED={error}\")";
    json!({
        "engine": "faux",
        "responses": [
            { "content": [
                { "type": "toolCall", "name": "python_repl", "arguments": { "code": cell } },
            ] },
            { "text": "choice turn done" },
        ],
    })
}

/// Start the choice turn and return the client, the session id, the prompt
/// request id, and the `session/request_permission` frame it produced.
fn ask(kernel_python: &std::path::Path) -> (AcpChild, String, u64, Value) {
    let mut client =
        AcpChild::spawn_with_kernel(&["--mode", "acp"], &choice_script(), kernel_python);
    let session_id = initialize_and_new_session(&mut client);
    let prompt = client.request(
        "session/prompt",
        &json!({ "sessionId": session_id, "prompt": [{ "type": "text", "text": "ask me" }] }),
    );
    let request = client.wait_frame(TIMEOUT, |frame| {
        eprintln!("FRAME {frame}");
        frame["method"] == "session/request_permission"
    });
    (client, session_id, prompt, request)
}

/// The prompt's settled turn, as one string to search for the cell output.
fn settled_turn(client: &mut AcpChild, prompt: u64) -> String {
    let (response, updates) = client.wait_response(prompt, TIMEOUT);
    assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");
    Value::Array(updates).to_string()
}

fn respond(client: &mut AcpChild, request: &Value, outcome: &Value) {
    client
        .send(&json!({ "jsonrpc": "2.0", "id": request["id"], "result": { "outcome": outcome } }));
}

#[test]
fn a_selected_option_answers_the_pending_choice_with_its_index() {
    let Some(kernel_python) = kernel_python() else {
        return;
    };
    let (mut client, session_id, prompt, request) = ask(&kernel_python);
    let tool_call_id = request["params"]["toolCall"]["toolCallId"]
        .as_str()
        .expect("the tool call id")
        .to_string();
    assert!(tool_call_id.starts_with("user_choice:uc_"), "{request}");
    assert_eq!(
        request["params"],
        json!({
            "sessionId": session_id,
            "toolCall": {
                "toolCallId": tool_call_id,
                "title": "Which color?",
                "kind": "other",
                "status": "pending",
            },
            "options": [
                { "optionId": "0", "name": "red", "kind": "allow_once" },
                { "optionId": "1", "name": "green", "kind": "allow_once" },
                { "optionId": "2", "name": "blue", "kind": "allow_once" },
            ],
        })
    );
    respond(
        &mut client,
        &request,
        &json!({ "outcome": "selected", "optionId": "2" }),
    );
    let turn = settled_turn(&mut client, prompt);
    assert!(turn.contains("PICKED=2"), "{turn}");
}

#[test]
fn a_cancelled_outcome_cancels_the_pending_choice() {
    let Some(kernel_python) = kernel_python() else {
        return;
    };
    let (mut client, _, prompt, request) = ask(&kernel_python);
    respond(&mut client, &request, &json!({ "outcome": "cancelled" }));
    let turn = settled_turn(&mut client, prompt);
    assert!(
        turn.contains("CANCELLED=ask_user_choice: cancelled (user)"),
        "{turn}"
    );
}

/// Another client settles the choice first: the ACP client's late answer
/// either finds its request id retired or gets "not pending" from the
/// worker, and in both cases nothing reaches the client and the adapter
/// keeps serving.
#[test]
fn a_late_answer_to_a_settled_choice_is_dropped() {
    let Some(kernel_python) = kernel_python() else {
        return;
    };
    let (mut client, _, prompt, request) = ask(&kernel_python);
    let choice_id = request["params"]["toolCall"]["toolCallId"]
        .as_str()
        .and_then(|id| id.strip_prefix("user_choice:"))
        .expect("the choice id")
        .to_string();
    let socket = client.socket.clone();
    let active_session_id = live_sessions(&socket)[0]["activeSessionId"]
        .as_str()
        .expect("the session id")
        .to_string();
    let answered = daemon_request(
        &socket,
        "other-client",
        &json!({
            "type": "answer_user_choice",
            "activeSessionId": active_session_id,
            "choiceId": choice_id,
            "index": 0,
        }),
    );
    assert_eq!(answered["success"], true, "{answered}");
    let turn = settled_turn(&mut client, prompt);
    assert!(turn.contains("PICKED=0"), "{turn}");

    respond(
        &mut client,
        &request,
        &json!({ "outcome": "selected", "optionId": "2" }),
    );
    let probe = client.request("initialize", &super::initialize_params());
    let (probe_response, frames) = client.wait_response(probe, TIMEOUT);
    assert!(probe_response.get("result").is_some(), "{probe_response}");
    assert!(
        frames.is_empty(),
        "the late answer sent nothing: {frames:?}"
    );
}
