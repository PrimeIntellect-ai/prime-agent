use super::*;

fn race_knob(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

fn dump_hang_state(worker: &Worker) -> String {
    use std::fmt::Write as _;
    let core = worker.core.lock().unwrap();
    let mut dump = format!(
        "core: busy={} abort_requested={} retry_abort_requested={} \
         queued_input_suspended={} compacting={} shutdown_requested={} \
         forced_all_steering={} steering_len={} follow_up_len={} \
         running_tool_calls={}",
        core.busy,
        core.abort_requested,
        core.retry_abort_requested,
        core.queued_input_suspended,
        core.compacting,
        core.shutdown_requested,
        core.forced_all_steering,
        core.steering.len(),
        core.follow_up.len(),
        core.running_tool_calls.len(),
    );
    drop(core);
    match worker.agent_engine.as_ref().map(|engine| {
        engine
            .built_handles()
            .map(|handles| handles.turn_agent.clone())
    }) {
        Some(Some(agent)) => {
            let run_signal = match agent.signal() {
                Some(signal) => {
                    if signal.is_aborted() {
                        "aborted"
                    } else {
                        "live"
                    }
                }
                None => "no-run",
            };
            let _ = write!(dump, " turn_agent=present run_signal={run_signal}");
        }
        Some(None) => dump.push_str(" turn_agent=absent"),
        None => dump.push_str(" turn_agent=none-engine"),
    }
    dump
}

#[tokio::test]
#[ignore = "the rate harness: run with PA_RACE_* knobs (see the module docs)"]
async fn abort_and_send_idle_race_rate_harness() {
    let reps = race_knob("PA_RACE_REPS", 50).clamp(1, 100_000);
    let delay_ms = race_knob("PA_RACE_DELAY_MS", 3000).clamp(200, 600_000);
    let window_ms = race_knob("PA_RACE_IDLE_WINDOW_MS", 300).clamp(50, 600_000);
    let event_log = std::env::var("PA_RACE_EVENT_LOG").ok();
    if let Some(path) = &event_log {
        std::env::set_var("PA_DAEMON_EVENT_LOG", path);
    }
    let mut lost_aborts = 0usize;
    let mut fixture_leaks = 0usize;
    let mut green_reps = 0usize;
    for rep in 1..=reps {
        if let Some(path) = &event_log {
            if let Ok(mut file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
            {
                use std::io::Write;
                let _ = writeln!(file, "=== RATE_HARNESS rep {rep} ===");
            }
        }
        let dir = std::env::temp_dir().join(format!(
            "pa-worker-abort-race-{rep}-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let config = WorkerConfig {
            socket_path: dir.join("worker.sock"),
            supervisor_socket_path: PathBuf::new(),
            token: "token".to_string(),
            worker_instance_id: String::new(),
            active_session_id: format!("abort-race-{rep}"),
            agent_dir: dir.join("agent"),
            recovery_journal_path: dir.join("recovery.jsonl"),
            telemetry_disabled: None,
            script: Some(json!({
                "engine": "faux",
                "responses": [
                    { "text": "held reply", "delayMs": delay_ms },
                    "batch reply",
                    "follow-up reply"
                ],
            })),
        };
        let worker = std::sync::Arc::new(Worker::new(config, None));
        let created = worker
            .dispatch(
                "create",
                &json!({ "noSession": true, "cwd": "/tmp", "name": format!("abort-race-{rep}") }),
            )
            .await;
        assert!(created.success, "rep {rep}: create failed: {created:?}");
        let prompt = worker
            .dispatch(
                "prompt",
                &json!({
                    "activeSessionId": format!("abort-race-{rep}"),
                    "message": "held turn for the batch abort",
                }),
            )
            .await;
        assert!(prompt.success, "rep {rep}: prompt failed: {prompt:?}");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if worker.core.lock().unwrap().busy {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "rep {rep}: the held turn was never admitted"
            );
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        for message in ["steering one", "steering two"] {
            let steered = worker
                .dispatch("steer", &json!({ "message": message }))
                .await;
            assert!(steered.success, "rep {rep}: steer failed: {steered:?}");
        }
        let follow = worker
            .dispatch(
                "follow_up",
                &json!({ "message": "follow up after the batch" }),
            )
            .await;
        assert!(follow.success, "rep {rep}: follow_up failed: {follow:?}");
        let sent = worker.abort_and_send_queued();
        assert!(
            sent,
            "rep {rep}: the armed steering batch sent with the abort"
        );
        let idle = tokio::time::timeout(
            std::time::Duration::from_millis(window_ms),
            worker.dispatch("wait_for_idle", &json!({})),
        )
        .await;
        let idle_ok = matches!(&idle, Ok(response) if response.success);
        let first_row =
            tokio::time::timeout(std::time::Duration::from_millis(delay_ms + 10_000), async {
                loop {
                    let messages = worker.dispatch("get_messages", &json!({})).await;
                    if !messages.success {
                        anyhow::bail!("rep {rep}: get_messages failed: {messages:?}");
                    }
                    let rows = messages
                        .data
                        .as_ref()
                        .and_then(|data| data.get("messages"))
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    if let Some(index) = rows
                        .iter()
                        .position(|row| crate::types::message_role(row) == Some("assistant"))
                    {
                        let users_before = rows[..index]
                            .iter()
                            .filter(|row| crate::types::message_role(row) == Some("user"))
                            .count();
                        return Ok((rows[index].clone(), users_before));
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                }
            })
            .await;
        let mut honored = false;
        match first_row {
            Ok(Ok((row, users_before))) => {
                let aborted = row.get("stopReason").and_then(Value::as_str) == Some("aborted");
                let held_reply = crate::types::message_text(&row).contains("held reply");
                if held_reply && users_before < 2 {
                    lost_aborts += 1;
                    eprintln!(
                        "RATE_HARNESS LOST_ABORT rep {rep} of {reps}: the held turn served \"held reply\" as its own reply (users_before={users_before}) - the abort never reached the run: {}",
                        dump_hang_state(&worker)
                    );
                    let _ = tokio::time::timeout(
                        std::time::Duration::from_millis(delay_ms + 10_000),
                        worker.dispatch("wait_for_idle", &json!({})),
                    )
                    .await;
                } else {
                    honored = true;
                    if !idle_ok {
                        fixture_leaks += 1;
                        eprintln!(
                            "RATE_HARNESS FIXTURE_LEAK rep {rep} of {reps} (users_before={users_before}, aborted_row={aborted}): the consult honored the abort; the unconsumed held step leaked to the batch turn: {}",
                            dump_hang_state(&worker)
                        );
                        let settle = tokio::time::timeout(
                            std::time::Duration::from_millis(delay_ms + 10_000),
                            worker.dispatch("wait_for_idle", &json!({})),
                        )
                        .await;
                        let settle_ok = matches!(&settle, Ok(response) if response.success);
                        if !settle_ok {
                            lost_aborts += 1;
                        }
                        eprintln!(
                            "RATE_HARNESS FIXTURE_LEAK rep {rep}: post-leak settle ok={settle_ok}"
                        );
                    }
                }
            }
            Ok(Err(error)) => {
                lost_aborts += 1;
                eprintln!("RATE_HARNESS LOST_ABORT rep {rep}: {error:#}");
            }
            Err(_) => {
                lost_aborts += 1;
                eprintln!(
                    "RATE_HARNESS LOST_ABORT rep {rep} of {reps}: the first assistant row never settled past the delay: {}",
                    dump_hang_state(&worker)
                );
            }
        }
        if idle_ok && honored {
            green_reps += 1;
        }
    }
    println!(
        "RATE_HARNESS reps={reps} green={green_reps} lost_aborts={lost_aborts} fixture_leaks={fixture_leaks}"
    );
    assert!(
        lost_aborts == 0,
        "the idle race reproduced at rate: {lost_aborts}/{reps} lost aborts"
    );
}
