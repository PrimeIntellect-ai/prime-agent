use super::*;

#[test]
fn assistant_deltas_map_to_chunks() {
    let mut state = WireMappingState::default();
    let updates = wire_updates(
        &json!({
            "type": "message_update",
            "message": { "role": "assistant" },
            "assistantMessageEvent": { "type": "thinking_delta", "delta": "think" },
        }),
        &mut state,
    );
    assert_eq!(updates.len(), 1);
    assert_eq!(
        serde_json::to_value(&updates[0]).unwrap()["sessionUpdate"],
        "agent_thought_chunk"
    );
    let updates = wire_updates(
        &json!({
            "type": "message_update",
            "message": { "role": "assistant" },
            "assistantMessageEvent": { "type": "text_delta", "delta": "answer" },
        }),
        &mut state,
    );
    assert_eq!(updates.len(), 1);
    assert_eq!(
        serde_json::to_value(&updates[0]).unwrap()["sessionUpdate"],
        "agent_message_chunk"
    );
}

#[test]
fn goal_update_maps_to_the_namespaced_goal_meta() {
    // The GoalState fields the meta carries,
    // nothing else.
    let mut state = WireMappingState::default();
    let updates = wire_updates(
        &json!({
            "type": "goal_update",
            "goal": {
                "active": true,
                "status": "active",
                "goalId": "g1",
                "objective": "Name a river",
                "tokenBudget": 500,
                "tokensUsed": 0,
                "timeUsedSeconds": 0,
                "continuationsUsed": 0,
            },
        }),
        &mut state,
    );
    assert_eq!(updates.len(), 1);
    let value = serde_json::to_value(&updates[0]).unwrap();
    assert_eq!(value["sessionUpdate"], "session_info_update");
    assert_eq!(
        value["_meta"]["ai.primeintellect.prime-agent"]["goal"],
        json!({
            "status": "active",
            "objective": "Name a river",
            "tokenBudget": 500,
            "tokensUsed": 0,
        })
    );
}

#[test]
fn user_messages_and_lifecycle_events_map_to_nothing() {
    let mut state = WireMappingState::default();
    for event_type in [
        "message_start",
        "message_end",
        "turn_end",
        "agent_begin",
        "session_action_update",
        "auto_retry_start",
    ] {
        let updates = wire_updates(
            &json!({ "type": event_type, "message": { "role": "user" } }),
            &mut state,
        );
        assert!(updates.is_empty(), "{event_type} maps to nothing");
    }
}

#[test]
fn tool_calls_and_completions_map_like_the_ts_adapter() {
    let mut state = WireMappingState::default();
    let updates = wire_updates(
        &json!({
            "type": "tool_execution_start",
            "toolCallId": "call-1",
            "toolName": "ipython",
            "args": { "code": "print(1)" },
        }),
        &mut state,
    );
    let value = serde_json::to_value(&updates[0]).unwrap();
    assert_eq!(value["sessionUpdate"], "tool_call");
    assert_eq!(value["title"], "Python cell");
    assert_eq!(value["rawInput"], json!({ "code": "print(1)" }));
    let updates = wire_updates(
        &json!({
            "type": "tool_execution_end",
            "toolCallId": "call-1",
            "result": { "output": "1\n" },
            "isError": false,
        }),
        &mut state,
    );
    let value = serde_json::to_value(&updates[0]).unwrap();
    assert_eq!(value["sessionUpdate"], "tool_call_update");
    assert_eq!(value["status"], "completed");
    assert_eq!(value["content"][0]["content"]["text"], "1\n");
}

#[test]
fn compaction_end_publishes_the_meta_payload() {
    let mut state = WireMappingState::default();
    let updates = wire_updates(
        &json!({
            "type": "compaction_end",
            "result": { "tokensBefore": 4200, "summary": "a summary" },
        }),
        &mut state,
    );
    let value = serde_json::to_value(&updates[0]).unwrap();
    assert_eq!(value["sessionUpdate"], "session_info_update");
    assert_eq!(
        value["_meta"]["ai.primeintellect.prime-agent"]["compaction"],
        json!({ "tokensBefore": 4200, "summary": "a summary" })
    );
}

#[test]
fn assistant_stop_reason_is_captured_from_message_end() {
    let stop = assistant_stop(&json!({
        "type": "message_end",
        "message": { "role": "assistant", "stopReason": "length" },
    }))
    .expect("assistant message_end");
    assert_eq!(stop.stop_reason, Some(pa_types::ai::StopReason::Length));
    assert!(assistant_stop(&json!({
        "type": "message_end",
        "message": { "role": "user" },
    }))
    .is_none());
}

#[test]
fn empty_tool_results_carry_no_content() {
    let mut state = WireMappingState::default();
    let updates = wire_updates(
        &json!({
            "type": "tool_execution_end",
            "toolCallId": "t1",
            "result": { "output": "" },
            "isError": false,
        }),
        &mut state,
    );
    let value = serde_json::to_value(&updates[0]).unwrap();
    assert_eq!(value["sessionUpdate"], "tool_call_update");
    assert_eq!(value["status"], "completed");
    assert!(value.get("content").is_none(), "no empty content: {value}");
}

#[test]
fn empty_text_blocks_drop_out_of_the_joined_result() {
    let mut state = WireMappingState::default();
    let updates = wire_updates(
        &json!({
            "type": "tool_execution_end",
            "toolCallId": "t1",
            "result": { "content": [
                { "type": "text", "text": "" },
                { "type": "text", "text": "a" },
            ] },
            "isError": false,
        }),
        &mut state,
    );
    let value = serde_json::to_value(&updates[0]).unwrap();
    assert_eq!(value["content"][0]["content"]["text"], "a");
}

fn namespaced(update: &AcpSessionUpdate) -> Value {
    update.to_bare_value()["_meta"]["ai.primeintellect.prime-agent"].clone()
}

#[test]
fn rlm_child_update_maps_to_the_subagents_meta() {
    let mut state = WireMappingState::default();
    let updates = wire_updates(
        &json!({
            "type": "rlm_child_update",
            "child": {
                "id": "child-1",
                "parentId": "node-1",
                "activeSessionId": "child-live",
                "sessionName": "worker-a",
                "model": "z-ai/glm-5.3-flash",
                "label": "run the lane task",
                "status": "running",
                "durationMs": 500,
                "sessionDir": "/sessions/child-1",
            },
        }),
        &mut state,
    );
    let value = updates[0].to_bare_value();
    assert_eq!(value["sessionUpdate"], "session_info_update");
    assert_eq!(
        namespaced(&updates[0])["subagents"],
        json!([{
            "id": "child-1",
            "sessionName": "worker-a",
            "status": "running",
            "model": "z-ai/glm-5.3-flash",
        }])
    );
    let updates = wire_updates(
        &json!({
            "type": "rlm_child_update",
            "child": {
                "id": "child-2",
                "status": "cancelled",
                "error": "Deleted by parent orchestrator",
            },
        }),
        &mut state,
    );
    assert_eq!(
        namespaced(&updates[0])["subagents"],
        json!([{
            "id": "child-2",
            "status": "cancelled",
            "error": "Deleted by parent orchestrator",
        }])
    );
}

#[test]
fn refine_complete_maps_the_applied_edits_changes() {
    let mut state = WireMappingState::default();
    let updates = wire_updates(
        &json!({
            "type": "refine_complete",
            "result": {
                "id": "ref-1",
                "summary": "applied 2 edits",
                "appliedEdits": [
                    { "action": "create", "kind": "memory", "id": "x", "applied": true },
                    { "action": "update", "kind": "skill", "id": "y", "applied": true },
                    { "action": "delete", "kind": "prompt", "id": "z", "applied": false },
                ],
            },
        }),
        &mut state,
    );
    assert_eq!(
        namespaced(&updates[0])["refinement"],
        json!({
            "status": "complete",
            "summary": "applied 2 edits",
            "changes": ["create memory:x", "update skill:y"],
        })
    );
    let updates = wire_updates(
        &json!({
            "type": "refine_complete",
            "result": { "id": "ref-2", "summary": "no edits" },
        }),
        &mut state,
    );
    assert_eq!(
        namespaced(&updates[0])["refinement"],
        json!({ "status": "complete", "summary": "no edits" })
    );
}

#[test]
fn refine_failed_maps_the_error_meta() {
    let mut state = WireMappingState::default();
    let updates = wire_updates(
        &json!({ "type": "refine_failed", "error": "Summarization failed: no responses" }),
        &mut state,
    );
    assert_eq!(
        namespaced(&updates[0])["refinement"],
        json!({ "status": "failed", "error": "Summarization failed: no responses" })
    );
}

#[test]
fn ipython_sent_agent_message_maps_the_target_fallback() {
    let mut state = WireMappingState::default();
    let updates = wire_updates(
        &json!({
            "type": "ipython_sent_agent_message",
            "toolCallId": "t7",
            "message": {
                "id": "agentmsg_1",
                "message": "Ping.",
                "deliveryStatus": "delivered",
                "target": {
                    "activeSessionId": "peer-live",
                    "sessionId": "peer-session",
                    "sessionName": "Worker",
                },
            },
        }),
        &mut state,
    );
    assert_eq!(
        namespaced(&updates[0])["agentMessage"],
        json!({
            "toolCallId": "t7",
            "target": "Worker",
            "deliveryStatus": "delivered",
        })
    );
    let updates = wire_updates(
        &json!({
            "type": "ipython_sent_agent_message",
            "toolCallId": "t8",
            "message": {
                "id": "agentmsg_2",
                "message": "Ping.",
                "deliveryStatus": "queued",
                "target": {
                    "activeSessionId": "peer-live",
                    "sessionId": "peer-session",
                },
            },
        }),
        &mut state,
    );
    assert_eq!(
        namespaced(&updates[0])["agentMessage"],
        json!({
            "toolCallId": "t8",
            "target": "peer-session",
            "deliveryStatus": "queued",
        })
    );
}

#[test]
fn assistant_message_end_emits_context_usage_update() {
    let mut state = WireMappingState::default();
    state.set_context_window(128_000);
    let first = json!({
        "type": "message_end",
        "message": {
            "role": "assistant",
            "stopReason": "toolUse",
            "usage": {
                "input": 100,
                "output": 40,
                "cacheRead": 20,
                "cacheWrite": 10,
                "totalTokens": 170,
                "cost": { "total": 0.0025 },
            },
        },
    });
    let updates = wire_updates(&first, &mut state);
    assert_eq!(updates.len(), 1);
    assert_eq!(
        updates[0].to_bare_value(),
        json!({
            "sessionUpdate": "usage_update",
            "used": 170,
            "size": 128_000,
        })
    );
    assert_eq!(
        assistant_usage(&first),
        Some(AssistantUsage {
            input_tokens: 100,
            output_tokens: 40,
            cached_read_tokens: Some(20),
            cached_write_tokens: Some(10),
            total_tokens: 170,
        })
    );

    // Error and aborted stops emit no usage_update and return no usage.
    for stop_reason in ["error", "aborted"] {
        let skipped = json!({
            "type": "message_end",
            "message": {
                "role": "assistant",
                "stopReason": stop_reason,
                "usage": { "input": 10, "output": 5, "totalTokens": 15, "cost": { "total": 1.0 } },
            },
        });
        assert!(wire_updates(&skipped, &mut state).is_empty());
        assert_eq!(assistant_usage(&skipped), None);
    }

    // The settled frame keeps the last reported context usage and adds
    // the session's billed cost.
    assert_eq!(
        state.settled_usage_update(4.5).to_bare_value(),
        json!({
            "sessionUpdate": "usage_update",
            "used": 170,
            "size": 128_000,
            "cost": { "amount": 4.5, "currency": "USD" },
        })
    );
}

#[test]
fn tool_execution_update_maps_live_python_chunks() {
    let mut state = WireMappingState::default();
    let updates = wire_updates(
        &json!({
            "type": "tool_execution_update",
            "toolCallId": "py-1",
            "partialResult": {
                "content": [{ "type": "text", "text": "hello stdout\n" }],
                "details": { "status": "ok" },
            },
        }),
        &mut state,
    );
    assert_eq!(updates.len(), 1);
    let value = updates[0].to_bare_value();
    assert_eq!(value["sessionUpdate"], "tool_call_update");
    assert_eq!(value["toolCallId"], "py-1");
    assert_eq!(value["status"], "in_progress");
    assert_eq!(
        value["content"],
        json!([{ "type": "content", "content": { "type": "text", "text": "hello stdout\n" } }])
    );

    let empty = wire_updates(
        &json!({
            "type": "tool_execution_update",
            "toolCallId": "py-1",
            "partialResult": { "content": [{ "type": "text", "text": "" }] },
        }),
        &mut state,
    );
    assert!(empty.is_empty(), "empty partial updates emit no frame");
}

#[test]
fn tool_execution_end_maps_acp_image_content_and_ipython_attachments() {
    let mut state = WireMappingState::default();
    let updates = wire_updates(
        &json!({
            "type": "tool_execution_end",
            "toolCallId": "py-2",
            "isError": false,
            "result": {
                "content": [
                    { "type": "text", "text": "rendered" },
                    { "type": "image", "data": "iVBORw==", "mimeType": "image/png" },
                ],
                "details": {
                    "attachments": [
                        { "mimeType": "image/png", "path": "/tmp/a.png", "bytes": 4 },
                        { "mimeType": "video/mp4", "path": "/tmp/clip.mp4", "data": "QUJDRA==" },
                    ],
                },
            },
        }),
        &mut state,
    );
    assert_eq!(updates.len(), 1);
    let value = updates[0].to_bare_value();
    assert_eq!(value["sessionUpdate"], "tool_call_update");
    assert_eq!(value["status"], "completed");
    assert_eq!(
        value["content"],
        json!([
            { "type": "content", "content": { "type": "text", "text": "rendered" } },
            { "type": "content", "content": { "type": "image", "data": "iVBORw==", "mimeType": "image/png" } },
        ])
    );
    assert_eq!(
        namespaced(&updates[0])["ipython"]["attachments"],
        json!([
            { "mimeType": "image/png", "path": "/tmp/a.png", "bytes": 4 },
            { "mimeType": "video/mp4", "path": "/tmp/clip.mp4", "bytes": 4 },
        ])
    );
}
