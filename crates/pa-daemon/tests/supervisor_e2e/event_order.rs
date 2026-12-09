use super::*;

const SOCKET_SLACK: usize = 1 << 20;

#[test]
fn slow_client_reads_turn_events_before_the_reply() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let socket = dir.path().join("daemon.sock");
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(&agent_dir).expect("agent dir");
    let script_path = dir.path().join("script.json");
    std::fs::write(
        &script_path,
        serde_json::json!({
            "engine": "faux",
            "tokensPerSecond": 12000,
            "responses": [{ "text": "y".repeat(150_000) }],
        })
        .to_string(),
    )
    .expect("write script");
    let _daemon = spawn_daemon(&socket, &agent_dir);
    let (mut slow, _hello) = Client::connect(&socket);
    slow.send_command(
        "c1",
        &serde_json::json!({
            "type": "create",
            "config": {
                "cwd": dir.path().to_string_lossy(),
                "sessionDir": agent_dir.join("sessions").to_string_lossy(),
                "script": script_path.to_string_lossy(),
            },
        }),
    );
    let created = slow.read_response("c1");
    assert_eq!(created["success"], true, "create failed: {created}");
    let session_id = created["data"]["id"]
        .as_str()
        .or_else(|| created["data"]["sessionId"].as_str())
        .expect("session id in create response")
        .to_string();
    slow.send_command(
        "a1",
        &serde_json::json!({ "type": "attach", "activeSessionId": session_id }),
    );
    assert_eq!(slow.read_response("a1")["success"], true, "attach failed");
    let (mut probe, _hello) = Client::connect(&socket);
    probe.send_command(
        "a2",
        &serde_json::json!({ "type": "attach", "activeSessionId": session_id }),
    );
    let (probe_attach, mut probe_lines) = probe.read_response_and_lines("a2");
    assert_eq!(
        probe_attach["success"], true,
        "probe attach failed: {probe_attach}"
    );
    slow.send_command(
        "p1",
        &serde_json::json!({
            "type": "prompt_and_wait",
            "activeSessionId": session_id,
            "message": "give me a long answer",
        }),
    );
    let _ = probe.take_session_event(&mut probe_lines, "agent_start");
    probe.send_command(
        "w1",
        &serde_json::json!({ "type": "wait_for_idle", "activeSessionId": session_id }),
    );
    let idle = probe.read_response("w1");
    assert_eq!(idle["success"], true, "wait_for_idle failed: {idle}");
    let mut wire_offset = 0usize;
    let mut queued_before_reply = 0usize;
    let mut saw_turn_end = false;
    let mut saw_agent_end = false;
    let reply = loop {
        let line = slow.read_line();
        if line.get("id").and_then(|value| value.as_str()) == Some("p1") {
            break line;
        }
        if line["type"] == "session_event" {
            if wire_offset >= SOCKET_SLACK {
                queued_before_reply += 1;
            }
            match line["event"]["type"].as_str() {
                Some("turn_end") => saw_turn_end = true,
                Some("agent_end") => saw_agent_end = true,
                _ => {}
            }
        }
        wire_offset += serde_json::to_string(&line)
            .expect("re-serialize line")
            .len();
    };
    assert_eq!(reply["success"], true, "prompt_and_wait failed: {reply}");
    assert!(
        queued_before_reply >= 8,
        "the reply must trail >= 8 session events past the slack, got {queued_before_reply}"
    );
    assert!(saw_turn_end, "the turn's turn_end must precede the reply");
    assert!(saw_agent_end, "the turn's agent_end must precede the reply");
}
