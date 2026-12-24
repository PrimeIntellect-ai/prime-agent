//! End-to-end coverage of RPC auto-compaction with a loopback provider.
use serde_json::{json, Value};

use super::{write_corpus_fixture, GatedSummarizerMock, Reply, TIMEOUT};

#[test]
fn rpc_goal_continuation_allows_a_concurrent_thinking_level_change() {
    let home = tempfile::TempDir::new().unwrap();
    let fixture = home.path().join("sess").join("fixture.jsonl");
    write_corpus_fixture(&fixture, 1);
    let mock = GatedSummarizerMock::start(vec![Reply::Text("done")]);
    let mut client = mock.client(&fixture);
    let (goal, _) = client.command(&json!({"type":"prompt","message":"/goal check the marker"}));
    mock.entered
        .recv_timeout(TIMEOUT)
        .expect("goal turn started");

    // Hold the provider response so the handle writer must finish during
    // the continuation, before another turn can request its read guard.
    let (change, _) = client.command(&json!({"type":"set_thinking_level","level":"high"}));
    let (response, _) = client.wait_response(&change, std::time::Duration::from_secs(5));
    mock.release();
    assert_eq!(response["success"], true, "{response}");
    let (response, _) = client.wait_response(&goal, TIMEOUT);
    assert_eq!(response["success"], true, "{response}");
    client.wait_event("agent_end", TIMEOUT);
}

#[test]
fn rpc_compacts_between_a_tool_and_the_next_provider_request() {
    let home = tempfile::TempDir::new().unwrap();
    let fixture = home.path().join("sess").join("fixture.jsonl");
    write_corpus_fixture(&fixture, 1);
    let mock = GatedSummarizerMock::start(vec![
        Reply::ToolAtThreshold,
        Reply::Text("rpc-summary-marker"),
        Reply::Text("rpc-summary-marker"),
        Reply::Text("finished"),
    ]);
    mock.release();
    let mut client = mock.client(&fixture);
    let (id, _) = client.command(&json!({"type":"prompt","message":"check the marker"}));
    let (response, prior) = client.wait_response(&id, TIMEOUT);
    assert!(
        response["success"] == true && prior.is_empty(),
        "{response}"
    );
    let (_, frames) = client.wait_event("agent_end", TIMEOUT);
    let events: Vec<_> = frames
        .iter()
        .map(|frame| frame["type"].as_str().unwrap())
        .collect();
    let compactions: Vec<_> = frames
        .iter()
        .filter(|frame| frame["reason"] == "threshold")
        .map(|frame| frame["type"].as_str().unwrap())
        .collect();
    assert_eq!(
        compactions,
        ["compaction_start", "compaction_end"],
        "{events:?}"
    );
    let requests: Vec<_> = mock
        .entered
        .try_iter()
        .map(|body| String::from_utf8(body).unwrap())
        .collect();
    assert!(requests
        .first()
        .unwrap()
        .contains("please do task number 0"));
    let next = requests.last().unwrap();
    assert!(next.contains("rpc-summary-marker"));
    assert!(next.contains("check the marker"));
    let body: Value = serde_json::from_str(next).unwrap();
    let results: Vec<_> = body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["role"] == "tool" && row["tool_call_id"] == "call_check")
        .collect();
    assert_eq!(results.len(), 1);
    assert!(
        results[0]["content"]
            .to_string()
            .contains("rpc-tool-marker"),
        "tool result {:?}",
        results[0]
    );
    assert!(!next.contains("please do task number 0"));
    let transcript = std::fs::read_to_string(fixture).unwrap();
    assert!(transcript.contains("please do task number 0"));
    assert!(transcript
        .lines()
        .any(|line| serde_json::from_str::<Value>(line).unwrap()["type"] == "compaction"));
}

#[test]
fn rpc_respects_the_live_auto_compaction_switch() {
    let home = tempfile::TempDir::new().unwrap();
    let fixture = home.path().join("sess").join("fixture.jsonl");
    write_corpus_fixture(&fixture, 1);
    let mock = GatedSummarizerMock::start(vec![Reply::ToolAtThreshold, Reply::Text("finished")]);
    mock.release();
    let mut client = mock.client(&fixture);
    let (id, _) = client.command(&json!({"type":"set_auto_compaction","enabled":false}));
    assert_eq!(client.wait_response(&id, TIMEOUT).0["success"], true);
    let (id, _) = client.command(&json!({"type":"prompt","message":"keep all the history"}));
    assert_eq!(client.wait_response(&id, TIMEOUT).0["success"], true);
    let (_, frames) = client.wait_event("agent_end", TIMEOUT);
    assert!(!frames
        .iter()
        .any(|frame| frame["type"] == "compaction_start"));
    assert_eq!(mock.entered.try_iter().count(), 2);
}

#[test]
fn rpc_can_abort_threshold_compaction_on_resume() {
    let home = tempfile::TempDir::new().unwrap();
    let fixture = home.path().join("sess").join("fixture.jsonl");
    write_corpus_fixture(&fixture, 1);
    let mut transcript = std::fs::read_to_string(&fixture).unwrap();
    let start = transcript.trim_end().rfind('\n').unwrap() + 1;
    let mut tail: Value = serde_json::from_str(&transcript[start..]).unwrap();
    tail["message"]["usage"]["input"] = json!(124_000);
    tail["message"]["usage"]["totalTokens"] = json!(124_030);
    transcript.truncate(start);
    std::fs::write(&fixture, format!("{transcript}{tail}\n")).unwrap();

    let mock = GatedSummarizerMock::start(vec![]);
    let mut client = mock.client(&fixture);
    let (id, _) = client.command(&json!({"type":"prompt","message":"new input"}));
    let (response, before) = client.wait_response(&id, TIMEOUT);
    assert!(response["success"] == true && before.is_empty());
    let (start, _) = client.wait_event("compaction_start", TIMEOUT);
    assert_eq!(start["reason"], "threshold");
    let summary = mock
        .entered
        .recv_timeout(TIMEOUT)
        .expect("summary in flight");
    assert!(!String::from_utf8(summary).unwrap().contains("new input"));
    let (state, _) = client.command(&json!({"type":"get_state"}));
    assert_eq!(
        client.wait_response(&state, TIMEOUT).0["data"]["isCompacting"],
        true
    );
    client.command(&json!({"type":"abort"}));
    let (end, _) = client.wait_event("compaction_end", TIMEOUT);
    assert_eq!(end["aborted"], true);
    // Query at compaction_end, without waiting for the turn to settle.
    let (state, _) = client.command(&json!({"type":"get_state"}));
    let (response, earlier) = client.wait_response(&state, TIMEOUT);
    assert_eq!(response["data"]["isCompacting"], false);
    if !earlier
        .iter()
        .any(|(_, frame)| frame["type"] == "agent_end")
    {
        client.wait_event("agent_end", TIMEOUT);
    }
    mock.release();
    let transcript = std::fs::read_to_string(fixture).unwrap();
    assert!(!transcript
        .lines()
        .any(|line| serde_json::from_str::<Value>(line).unwrap()["type"] == "compaction"));
}
