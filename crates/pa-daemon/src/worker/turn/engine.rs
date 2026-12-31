use crate::engine::{AssistantSnapshot, EngineEvent, PromptRequest, SessionEngine};
use crate::protocol::{create_daemon_event_meta, DaemonOutbound};
use crate::types::SessionActionSnapshot;
use crate::worker::{
    consume_shown_inbox_items_locked, session_snapshot, EventPump, SessionCore, TurnSettle,
    ABORTED_TURN_SETTLE_ERROR,
};
use pa_core::session_engine::inbox::{InboxArrivals, SessionInbox};
use serde_json::{json, Map, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::sync::{Arc, Mutex};

#[derive(Clone, Copy)]
pub(super) struct EngineTurnInputs<'a> {
    pub(super) engine: &'a Arc<dyn SessionEngine>,
    pub(super) core: &'a Arc<Mutex<SessionCore>>,
    pub(super) events: &'a Arc<EventPump>,
    pub(super) turn_coalescer: &'a Arc<crate::streaming::TurnStreamCoalescer>,
    pub(super) herdr: &'a Arc<Mutex<crate::herdr::HerdrReporter>>,
    pub(super) agent_dir: &'a PathBuf,
    pub(super) agent_start: &'a Value,
    pub(super) turn_outcome_slot: &'a Arc<Mutex<Option<TurnSettle>>>,
    pub(super) run_open_seen: &'a Arc<AtomicBool>,
    pub(super) herdr_settle_error_seen: &'a Arc<Mutex<Option<String>>>,
    pub(super) herdr_run_end_seen: &'a Arc<AtomicBool>,
    pub(super) persist_failed_seen: &'a Arc<AtomicBool>,
    pub(super) persist_failed_probe: &'a Arc<AtomicBool>,
    pub(super) batch_len: usize,
    pub(super) custom_accepted_row: bool,
    pub(super) arrival_row: Option<usize>,
    pub(super) inbox_arrivals: &'a InboxArrivals,
    pub(super) inbox: &'a Option<Arc<SessionInbox>>,
    pub(super) accepted_prefix_seen: &'a Arc<AtomicUsize>,
}

pub(super) fn drive_engine_events(
    prompt_index: usize,
    request: PromptRequest,
    inputs: EngineTurnInputs<'_>,
) -> Option<Value> {
    let EngineTurnInputs {
        engine,
        core,
        events,
        turn_coalescer,
        herdr,
        agent_dir,
        agent_start,
        turn_outcome_slot,
        run_open_seen,
        herdr_settle_error_seen,
        herdr_run_end_seen,
        persist_failed_seen,
        persist_failed_probe,
        batch_len,
        custom_accepted_row,
        arrival_row,
        inbox_arrivals,
        inbox,
        accepted_prefix_seen,
    } = inputs;

    // The engine's own terminal `turn_end` frame keeps the
    // trailing `Done` fallback silent.
    let mut engine_turn_ended = false;
    // The picked batch's accepted rows (primary, then one per
    // batched item) that passed the abort gate and persisted.
    let mut accepted_rows = 0usize;
    let mut active_running = false;
    // Restored next-turn rows are PREFIX rows: the "Starting" row
    // drops at the accepted row. The flip closure reads the flag
    // while the prefix loop writes it, hence the Cell.
    let emitting_prefix_rows = std::cell::Cell::new(false);
    // The outcome row names the last `auto_retry_start` error on
    // success too: one row replaces TS's per-attempt error rows
    // (operator ruling 2026-09-23).
    let mut last_retry_error: Option<String> = None;
    // A failed run's `agent_end` frame, held for the frame after it.
    let mut held_run_end: Option<Value> = None;
    // Whether the run's latest `turn_end` ran tools.
    let mut last_turn_ran_tools = false;
    let mut emit = |mut event: EngineEvent| -> bool {
        // A cancelled turn stops consuming its own events, except the frames
        // TS still broadcasts for an interrupted turn: aborted row/tool settle
        // frames and the trailing `Done` (a dropped Done hung `prompt_and_wait`
        // forever).
        if matches!(event, EngineEvent::TurnEnd { .. }) {
            engine_turn_ended = true;
        }
        let aborted_row = matches!(
            &event,
            EngineEvent::AssistantMessage(message)
                | EngineEvent::AssistantUpdate { message: AssistantSnapshot::Wire(message), .. }
                | EngineEvent::TurnEnd { message, .. }
                if message.get("stopReason").and_then(Value::as_str) == Some("aborted")
        ) || matches!(
            &event,
            EngineEvent::AssistantUpdate { message: AssistantSnapshot::Loop(message), .. }
                if matches!(
                    &**message,
                    pa_agent::types::AgentMessage::Standard(pa_agent::types::Message::Assistant(
                        assistant,
                    )) if assistant.stop_reason == pa_agent::types::StopReason::Aborted
                )
        ) || matches!(
            &event,
            EngineEvent::AgentEnd { messages, .. }
                if messages.iter().any(|message| {
                    message.get("stopReason").and_then(Value::as_str) == Some("aborted")
                })
        ) || matches!(&event, EngineEvent::AutoRetryEnd { aborted: true, .. });
        let abort_settle = matches!(
            &event,
            EngineEvent::ModelChange(_)
                | EngineEvent::ToolExecutionEnd { .. }
                | EngineEvent::ToolResultMessage(_)
                | EngineEvent::TurnEnd { .. }
                | EngineEvent::AgentEnd { .. }
                | EngineEvent::Done(_)
                | EngineEvent::DoneAborted
        );
        // The turn boundary releases RLM child prompt tasks waiting on
        // it, also when the abort gate below swallows the frame. It
        // needs no core state, so it runs before SessionCore is locked
        // to keep the core lock's scope narrow.
        if persist_failed_seen.load(std::sync::atomic::Ordering::SeqCst) {
            match &event {
                EngineEvent::Done(_) | EngineEvent::DoneAborted => {
                    engine.on_turn_done();
                }
                EngineEvent::ToolExecutionEnd { tool_call_id, .. } => {
                    core.lock().unwrap().running_tool_calls.remove(tool_call_id);
                }
                _ => {}
            }
            return false;
        }
        if matches!(event, EngineEvent::Done(_) | EngineEvent::DoneAborted) {
            engine.on_turn_done();
        }
        let mut core = core.lock().unwrap();
        // The run's TRUE end — an `agent_end` with no queued work
        // taking the next turn — keys both the note clear here and
        // the pane's idle debounce below. An internal boundary that
        // hands the next turn to queued work (the async bash
        // completion that cut this run) keeps the note for the work
        // continuing in the next delivery. Clear before the frame:
        // its roster flush must not publish the stale note.
        if let EngineEvent::TurnEnd { tool_results, .. } = &event {
            last_turn_ran_tools = !tool_results.is_empty();
        }
        let agent_end = matches!(event, EngineEvent::AgentEnd { .. });
        // A queued steer cuts a run only at a tool boundary, and the
        // row that cut it stays queued until the runner takes it.
        if agent_end {
            core.run_cut_at_tool_boundary =
                last_turn_ran_tools && crate::worker::steering_cuts_run(&core, inbox.as_ref());
        }
        let more_queued = agent_end && (!core.steering.is_empty() || !core.follow_up.is_empty());
        if agent_end && !more_queued {
            engine.clear_progress_note();
        }
        // Durable model cleanup is independent of visual abort-row
        // suppression and emits no client-facing frame. An admitted user
        // row passes too: the core put it in the live context, so the
        // transcript must keep it.
        if core.abort_requested
            && !matches!(
                &event,
                EngineEvent::ModelChange(_) | EngineEvent::UserMessage(_)
            )
            && (core.suppress_aborted_row || !(abort_settle || aborted_row))
        {
            return false;
        }
        match &event {
            EngineEvent::AgentStart => {
                run_open_seen.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            EngineEvent::AgentEnd { .. } => {
                run_open_seen.store(false, std::sync::atomic::Ordering::SeqCst);
            }
            _ => {}
        }
        // The pane reporter's engine boundaries (the TS
        // `agent_start` / `agent_end` hooks and the auto-retry
        // hold): a run start or a retry keeps the pane working,
        // and the run's end settles it — an error end holds
        // working through the retry grace first, a queued-work
        // end debounces the idle. A run whose `agent_end` the
        // abort gate swallowed above never reaches here, so the
        // pane keeps its last state exactly like the TS detached
        // run.
        match &event {
            EngineEvent::AgentStart => {
                herdr.lock().unwrap().run_started();
                // A later run in the same turn (the retry, the
                // continuation) re-opens its own end: the settle
                // fallback keys on the flag, so a run start must
                // clear it or an end-swallowed abort of the
                // LATER run would skip the settle and strand the
                // pane working.
                herdr_run_end_seen.store(false, std::sync::atomic::Ordering::SeqCst);
            }
            EngineEvent::AgentEnd { messages, .. } => {
                if let Some(error_hold) = crate::herdr::error_hold_message(messages) {
                    herdr
                        .lock()
                        .unwrap()
                        .run_ended(Some(error_hold), more_queued);
                    herdr_run_end_seen.store(true, std::sync::atomic::Ordering::SeqCst);
                }
            }
            EngineEvent::AutoRetryStart { .. } => {
                herdr.lock().unwrap().retry_started();
                // The retry re-runs the turn body: its end (when
                // the abort gate lets it through) re-sets the
                // flag; clearing here lets a swallowed retry end
                // still settle at the turn's close.
                herdr_run_end_seen.store(false, std::sync::atomic::Ordering::SeqCst);
            }
            _ => {}
        }
        // The engine cuts its in-memory entries; its
        // `firstKeptEntryId` never matches this store's file ids,
        // so a verbatim copy retains nothing on the durable read.
        // Re-pin the boundary to the durable cut (TS: one store,
        // ids match by construction) before persist + broadcast.
        if let EngineEvent::Compaction {
            ref mut entry,
            event: ref mut payload,
        } = event
        {
            if !entry.is_null() {
                let repin_started = std::time::Instant::now();
                let durable_entries = core
                    .store
                    .as_ref()
                    .and_then(|store| store.branch().len().checked_sub(1))
                    .unwrap_or(0);
                if let Some(id) = core.store.as_ref().and_then(|store| {
                    store.durable_first_kept_entry_id(keep_recent_tokens(&core.cwd, agent_dir))
                }) {
                    entry["firstKeptEntryId"] = json!(id);
                    if let Some(result) = payload.get_mut("result").and_then(Value::as_object_mut) {
                        result.insert("firstKeptEntryId".to_string(), json!(id));
                    }
                }
                pa_core::session_engine::compaction_trace::trace(
                    "emit.compaction_repin",
                    &serde_json::json!({
                        "durableEntries": durable_entries,
                        "micros": repin_started.elapsed().as_micros(),
                    }),
                );
            }
        }
        let persist_err: Option<String> = match &event {
            EngineEvent::ModelChange(change) => persist_turn_entry(
                &mut core,
                "model_change",
                json!({
                    "provider": change.provider, "modelId": change.model_id,
                }),
            )
            .err(),
            EngineEvent::UserMessage(message)
            | EngineEvent::AssistantMessage(message)
            | EngineEvent::ToolResultMessage(message) => {
                persist_turn_entry(&mut core, "message", json!({ "message": message })).err()
            }
            EngineEvent::ToolExecutionStart { tool_call_id, .. } => {
                core.running_tool_calls.insert(tool_call_id.clone());
                core.tool_use_count += 1;
                None
            }
            EngineEvent::ToolExecutionEnd { tool_call_id, .. } => {
                core.running_tool_calls.remove(tool_call_id);
                None
            }
            EngineEvent::CustomMessage(message) => persist_turn_entry(
                &mut core,
                "custom_message",
                json!({
                    "customType": message.get("customType").cloned().unwrap_or(Value::Null),
                    "content": message.get("content").cloned().unwrap_or(Value::Null),
                    "display": message.get("display").cloned().unwrap_or(Value::Bool(true)),
                    "details": message.get("details").cloned().unwrap_or(Value::Null),
                }),
            )
            .err(),
            EngineEvent::Compaction { entry, .. } => {
                if entry.is_null() {
                    None
                } else {
                    let persist_started = std::time::Instant::now();
                    let result = persist_turn_entry(&mut core, "compaction", entry.clone());
                    pa_core::session_engine::compaction_trace::trace(
                        "emit.compaction_persist",
                        &serde_json::json!({
                            "micros": persist_started.elapsed().as_micros(),
                        }),
                    );
                    result.err()
                }
            }
            EngineEvent::GoalUpdate { goal } => persist_turn_entry(
                &mut core,
                "custom",
                json!({
                    "customType": pa_core::goals::GOAL_STATE_CUSTOM_TYPE,
                    "data": goal,
                }),
            )
            .err(),
            _ => None,
        };
        if let Some(error) = persist_err {
            eprintln!("pa-daemon: {error}");
            persist_failed_seen.store(true, std::sync::atomic::Ordering::SeqCst);
            core.turn_completed = false;
            core.last_turn_error = Some(error.clone());
            herdr_settle_error_seen
                .lock()
                .unwrap()
                .replace(error.clone());
            herdr_run_end_seen.store(false, std::sync::atomic::Ordering::SeqCst);
            let mut direct = Vec::new();
            if let EngineEvent::Compaction {
                event: compaction_event,
                ..
            } = &event
            {
                direct.push(encode_session_event(&mut core, compaction_event.clone()));
            }
            direct.push(encode_session_event(
                &mut core,
                json!({ "type": "turn_end", "error": error }),
            ));
            turn_coalescer.send_direct(&direct, events);
            drop(core);
            *turn_outcome_slot.lock().unwrap() = Some(TurnSettle::Failed(error));
            engine.on_turn_done();
            engine.abort_in_flight_turn();
            return false;
        }
        // The `committing`/`running` transitions ride the events that mark the moments.
        let mut action_frame: Option<SessionActionSnapshot> = None;
        if !emitting_prefix_rows.get()
            && accepted_rows < batch_len
            && (matches!(event, EngineEvent::UserMessage(_))
                || (custom_accepted_row && matches!(event, EngineEvent::CustomMessage(_))))
        {
            accepted_rows += 1;
            accepted_prefix_seen.store(accepted_rows, std::sync::atomic::Ordering::SeqCst);
            if let Some(inbox) = inbox
                .as_ref()
                .filter(|_| arrival_row == Some(accepted_rows - 1))
            {
                consume_shown_inbox_items_locked(&mut core, inbox_arrivals, inbox);
            }
            if accepted_rows == 1 {
                if let Some(active) = core.active_action.as_mut() {
                    active.phase = "committing".to_string();
                }
                action_frame = Some(session_snapshot(&core));
            }
        } else if !active_running
            && matches!(
                event,
                EngineEvent::AssistantUpdate { .. } | EngineEvent::AssistantMessage(_)
            )
        {
            active_running = true;
            if let Some(active) = core.active_action.as_mut() {
                active.phase = "running".to_string();
            }
            action_frame = Some(session_snapshot(&core));
        }
        let done_result = match &event {
            EngineEvent::Done(result) => {
                match result {
                    Ok(()) => {
                        core.turn_completed = true;
                        core.last_turn_error = None;
                    }
                    Err(error) => {
                        core.last_turn_error = Some(error.clone());
                    }
                }
                pa_core::session_engine::compaction_trace::trace(
                    "turn.done_emitted",
                    &serde_json::json!({
                        "ok": matches!(result, Ok(())),
                    }),
                );
                Some(match result {
                    Ok(()) => TurnSettle::Completed,
                    Err(error) => TurnSettle::Failed(error.clone()),
                })
            }
            // The aborted settle carries its classification
            // structurally, not through the error text.
            EngineEvent::DoneAborted => {
                core.last_turn_error = None;
                Some(TurnSettle::Aborted)
            }
            _ => None,
        };
        // The retry loop decides only after a failed run ended, so
        // that run's `agent_end` goes out after the next event's
        // frames (or at the join): a client sees the pending retry
        // (`auto_retry_start`) before the end of the attempt it
        // retries.
        let failed_run_end = matches!(
            &event,
            EngineEvent::AgentEnd { messages, aborted: false }
                if crate::herdr::error_hold_message(messages).is_some()
        );
        // One event may map to several wire frames (a custom row
        // is a message_start + message_end pair).
        let mut frames: Vec<Value> = match event {
            EngineEvent::UserMessage(message) => {
                vec![
                    json!({ "type": "message_start", "message": message }),
                    json!({ "type": "message_end", "message": message }),
                ]
            }
            EngineEvent::AssistantUpdate {
                message,
                stream_event,
            } => {
                let stream_kind = stream_event
                    .as_ref()
                    .and_then(|event| event.get("type"))
                    .and_then(Value::as_str);
                let starts_message = stream_kind == Some("start");
                // A block-end event settles the parked delta run, so it travels
                // direct (flushing the parked update first, in order).
                let settles_run = matches!(
                    stream_kind,
                    Some("text_end" | "thinking_end" | "toolcall_end")
                );
                if !starts_message && !settles_run {
                    // Streaming updates park in the coalescer; `park_update` only
                    // returns false after the turn joined, which cannot race this closure.
                    if let Ok(path) = std::env::var("PA_DAEMON_EVENT_LOG") {
                        use std::io::Write;
                        if let Some(value) = message.clone().into_wire() {
                            if let Ok(mut file) = std::fs::OpenOptions::new()
                                .create(true)
                                .append(true)
                                .open(&path)
                            {
                                let mut event = json!({
                                    "type": "message_update",
                                    "message": value,
                                });
                                if let Some(stream_event) = &stream_event {
                                    event["assistantMessageEvent"] = stream_event.clone();
                                }
                                let _ = writeln!(file, "{event}");
                            }
                        }
                    }
                    let sequence = core.last_event_sequence + 1;
                    core.last_event_sequence = sequence;
                    let delta = stream_event
                        .as_ref()
                        .and_then(|event| event.get("delta"))
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if !turn_coalescer.park_update(
                        message,
                        stream_kind.unwrap_or_default(),
                        delta,
                        sequence,
                        events,
                    ) {
                        return false;
                    }
                    Vec::new()
                } else {
                    match message.into_wire() {
                        Some(value) => {
                            let mut event = json!({
                                "type": if starts_message { "message_start" } else { "message_update" },
                                "message": value,
                            });
                            if let Some(stream_event) = stream_event {
                                event["assistantMessageEvent"] = stream_event;
                            }
                            vec![event]
                        }
                        // Unreachable for streamed partials; a
                        // failed conversion frames nothing.
                        None => Vec::new(),
                    }
                }
            }
            EngineEvent::AssistantMessage(message) => {
                vec![json!({ "type": "message_end", "message": message })]
            }
            EngineEvent::ToolExecutionStart {
                tool_call_id,
                tool_name,
                args,
            } => vec![json!({
                "type": "tool_execution_start",
                "toolCallId": tool_call_id,
                "toolName": tool_name,
                "args": args,
            })],
            EngineEvent::ToolExecutionUpdate {
                tool_call_id,
                partial_result,
            } => vec![json!({
                "type": "tool_execution_update",
                "toolCallId": tool_call_id,
                "partialResult": partial_result,
            })],
            EngineEvent::ToolExecutionEnd {
                tool_call_id,
                result,
                is_error,
            } => vec![json!({
                "type": "tool_execution_end",
                "toolCallId": tool_call_id,
                "result": result,
                "isError": is_error,
            })],
            EngineEvent::ToolResultMessage(message) | EngineEvent::CustomMessage(message) => vec![
                json!({ "type": "message_start", "message": message }),
                json!({ "type": "message_end", "message": message }),
            ],
            EngineEvent::CompactionStart { event } | EngineEvent::Compaction { event, .. } => {
                vec![event]
            }
            EngineEvent::GoalUpdate { goal } => vec![json!({
                "type": "goal_update",
                "goal": goal,
            })],
            EngineEvent::RefineComplete { result } => {
                core.last_user_refine_error = None;
                vec![json!({
                    "type": "refine_complete",
                    "result": result,
                })]
            }
            EngineEvent::RefineFailed { error, source } => {
                if source == pa_core::session_engine::refine::RefinementSource::User {
                    core.last_user_refine_error = Some(error.clone());
                }
                vec![json!({
                    "type": "refine_failed",
                    "error": error,
                    "source": source.as_str(),
                })]
            }
            // The loop's run-boundary frames (TS `agent_start`/
            // `agent_end`): the run's whole message set rides
            // `agent_end` (one frame per agent run — retried and
            // continued runs included); the rows themselves
            // already went out through their own events, so no
            // persist here. A run ending under an abort carries the
            // marker: between steps and tools the abort keeps the
            // original `toolUse` turn_end, so the marker is the one
            // wire fact that separates the aborted settle from a
            // normal one.
            EngineEvent::AgentStart => vec![agent_start.clone()],
            EngineEvent::AgentEnd { messages, aborted } => {
                let mut frame = json!({
                    "type": "agent_end",
                    "messages": messages,
                });
                if aborted {
                    frame["aborted"] = json!(true);
                }
                vec![frame]
            }
            // Turn-boundary frames: the terminal message and tool
            // results ride `turn_end`; no persist here.
            EngineEvent::TurnStart => vec![json!({ "type": "turn_start" })],
            EngineEvent::TurnEnd {
                message,
                tool_results,
            } => vec![json!({
                "type": "turn_end",
                "message": message,
                "toolResults": tool_results,
            })],
            // The fallback terminal frame, silent once the
            // engine's own frame covered the run.
            EngineEvent::Done(Ok(())) if !engine_turn_ended => {
                vec![json!({ "type": "turn_end" })]
            }
            EngineEvent::Done(Err(error)) if !engine_turn_ended => {
                herdr_settle_error_seen
                    .lock()
                    .unwrap()
                    .replace(error.clone());
                vec![json!({ "type": "turn_end", "error": error })]
            }
            EngineEvent::DoneAborted if !engine_turn_ended => vec![json!({
                "type": "turn_end",
                "error": ABORTED_TURN_SETTLE_ERROR,
                "aborted": true,
            })],
            EngineEvent::ModelChange(_)
            | EngineEvent::Done(Ok(()) | Err(_))
            | EngineEvent::DoneAborted => Vec::new(),
            EngineEvent::AutoRetryStart {
                attempt,
                max_attempts,
                delay_ms,
                error_message,
                reason,
            } => {
                last_retry_error = Some(error_message.clone());
                let mut event = json!({
                    "type": "auto_retry_start",
                    "attempt": attempt,
                    "maxAttempts": max_attempts,
                    "delayMs": delay_ms,
                    "errorMessage": error_message,
                });
                match reason {
                    pa_core::session_engine::auto_retry::RetryStartReason::Quick => {}
                    pa_core::session_engine::auto_retry::RetryStartReason::Backup {
                        backup_model,
                    } => {
                        event["reason"] = json!("backup");
                        event["backupModel"] = json!(backup_model);
                    }
                }
                vec![event]
            }
            EngineEvent::AutoRetryEnd {
                aborted,
                success,
                attempt,
                final_error,
                restored_model,
            } => {
                let mut event = json!({
                    "type": "auto_retry_end",
                    "success": success,
                    "attempt": attempt,
                });
                if aborted {
                    event["aborted"] = json!(true);
                }
                if let Some(final_error) = &final_error {
                    event["finalError"] = json!(final_error);
                }
                if let Some(restored_model) = restored_model {
                    event["restoredModel"] = json!(restored_model);
                }
                // The episode's ONE durable outcome row (operator ruling
                // 2026-09-23), instead of one error row per failed attempt.
                let error = final_error
                    .or_else(|| last_retry_error.take())
                    .unwrap_or_else(|| "Unknown error".to_string());
                last_retry_error = None;
                let outcome =
                    pa_core::session_engine::messages::create_provider_retry_outcome_message(
                        success, attempt, &error,
                    );
                let outcome = crate::session_commands::custom_message_value(&outcome);
                if outcome.is_object() {
                    if let Err(persist_error) = persist_turn_entry(
                        &mut core,
                        "custom_message",
                        json!({
                            "customType": outcome.get("customType").cloned().unwrap_or(Value::Null),
                            "content": outcome.get("content").cloned().unwrap_or(Value::Null),
                            "display": outcome.get("display").cloned().unwrap_or(Value::Bool(true)),
                            "details": outcome.get("details").cloned().unwrap_or(Value::Null),
                        }),
                    ) {
                        eprintln!("pa-daemon: {persist_error}");
                        persist_failed_seen.store(true, std::sync::atomic::Ordering::SeqCst);
                        core.turn_completed = false;
                        core.last_turn_error = Some(persist_error.clone());
                        herdr_settle_error_seen
                            .lock()
                            .unwrap()
                            .replace(persist_error.clone());
                        herdr_run_end_seen.store(false, std::sync::atomic::Ordering::SeqCst);
                        let retry_end_payload = encode_session_event(&mut core, event.clone());
                        let turn_end_payload = encode_session_event(
                            &mut core,
                            json!({ "type": "turn_end", "error": persist_error }),
                        );
                        turn_coalescer.send_direct(&[retry_end_payload, turn_end_payload], events);
                        drop(core);
                        *turn_outcome_slot.lock().unwrap() =
                            Some(TurnSettle::Failed(persist_error));
                        engine.on_turn_done();
                        engine.abort_in_flight_turn();
                        return false;
                    }
                }
                vec![
                    event,
                    json!({ "type": "message_start", "message": outcome }),
                    json!({ "type": "message_end", "message": outcome }),
                ]
            }
        };
        // The phase flip's queue-update frame rides the same batch,
        // after the row frames it follows; an unchanged projection
        // stays silent.
        if let Some(snapshot) = action_frame {
            if core.last_action_snapshot.as_ref() != Some(&snapshot) {
                core.last_action_snapshot = Some(snapshot.clone());
                frames.push(json!({
                    "type": "session_action_update",
                    "actions": snapshot,
                }));
            }
        }
        if !frames.is_empty() {
            frames.extend(held_run_end.take());
        }
        if failed_run_end {
            held_run_end = frames
                .iter()
                .position(|frame| frame["type"] == "agent_end")
                .map(|index| frames.remove(index));
        }
        // Verification seam: dump the emitted session events for
        // harness debugging (PA_DAEMON_EVENT_LOG=<path>).
        if let Ok(path) = std::env::var("PA_DAEMON_EVENT_LOG") {
            use std::io::Write;
            if let Ok(mut file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
            {
                for frame in &frames {
                    let _ = writeln!(file, "{frame}");
                }
            }
        }
        let mut direct_payloads: Vec<Vec<u8>> = Vec::new();
        for event_json in frames {
            let sequence = core.last_event_sequence + 1;
            core.last_event_sequence = sequence;
            let meta = create_daemon_event_meta(
                &core.active_session_id,
                sequence,
                None,
                Some(&core.generation),
            );
            let outbound = DaemonOutbound::SessionEvent {
                active_session_id: core.active_session_id.clone(),
                event: event_json,
                meta: Some(meta),
                rest: Map::default(),
            };
            let payload = serde_json::to_vec(&outbound).unwrap_or_default();
            direct_payloads.push(payload);
        }
        // Direct frames go out while their sequence still owns the
        // store lock, so another row cannot overtake them.
        // Flush the parked update first; pure updates stay parked.
        if !direct_payloads.is_empty() {
            turn_coalescer.send_direct(&direct_payloads, events);
        }
        drop(core);
        // The waiting response must observe the frames'
        // sequences and resolves only after the idle flip.
        if let Some(result) = done_result {
            *turn_outcome_slot.lock().unwrap() = Some(result);
        }
        true
    };
    let aborted_probe = {
        let core = Arc::clone(core);
        // `abort_retry` stops an in-flight retry without
        // aborting the turn itself.
        move || {
            core.lock().unwrap().abort_requested
                || core.lock().unwrap().retry_abort_requested
                || persist_failed_probe.load(std::sync::atomic::Ordering::SeqCst)
        }
    };
    let parked = {
        let mut core = core.lock().unwrap();
        std::mem::take(&mut core.pending_next_turn)
    };
    emitting_prefix_rows.set(!parked.is_empty());
    for row in parked {
        if !emit(EngineEvent::CustomMessage(row)) {
            break;
        }
    }
    emitting_prefix_rows.set(false);
    // Sample the worker-owned leaf in memory before the turn runs: the
    // lazy engine restores context through it. Accepted user rows
    // persist only after core admission, inside the run.
    let (file_backed, prompt_context_leaf) = {
        let core = core.lock().unwrap();
        core.store.as_ref().map_or((false, None), |store| {
            (
                !store.path.as_os_str().is_empty(),
                store.leaf_id().map(str::to_string),
            )
        })
    };
    // noSession's in-memory prefix IDs do not identify any durable
    // context the engine can restore. Only file-backed stores supply
    // this boundary; their missing-ID validation remains strict.
    if file_backed {
        engine.set_prompt_context_boundary(prompt_context_leaf);
    }
    engine.run_prompt(prompt_index, request, &aborted_probe, &mut emit);
    held_run_end
}

/// The compaction cut budget the engine ran with: the durable boundary
/// re-cut in the turn callback must pin the same cut.
fn keep_recent_tokens(cwd: &str, agent_dir: &std::path::Path) -> u64 {
    pa_core::settings::SettingsManager::create(cwd, agent_dir)
        .settings()
        .compaction
        .clone()
        .unwrap_or_default()
        .keep_recent_tokens
        .unwrap_or(pa_core::session_engine::compaction::DEFAULT_KEEP_RECENT_TOKENS)
}

fn persist_turn_entry(
    core: &mut SessionCore,
    entry_type: &str,
    payload: Value,
) -> std::result::Result<(), String> {
    let Some(store) = core.store.as_mut() else {
        return Ok(());
    };
    store
        .persist_entry(entry_type, payload)
        .map(|_| ())
        .map_err(|error| format!("Failed to persist session transcript ({entry_type}): {error:#}"))
}

fn encode_session_event(core: &mut SessionCore, event: Value) -> Vec<u8> {
    let sequence = core.last_event_sequence + 1;
    core.last_event_sequence = sequence;
    let meta = create_daemon_event_meta(
        &core.active_session_id,
        sequence,
        None,
        Some(&core.generation),
    );
    let outbound = DaemonOutbound::SessionEvent {
        active_session_id: core.active_session_id.clone(),
        event,
        meta: Some(meta),
        rest: Map::default(),
    };
    serde_json::to_vec(&outbound).unwrap_or_default()
}
