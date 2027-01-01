use super::*;
use serde_json::json;
use std::sync::Arc;

async fn created_worker(cwd: &std::path::Path) -> Arc<Worker> {
    std::fs::create_dir_all(cwd).unwrap();
    let dir = std::env::temp_dir().join(format!("pa-worker-bash-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let config = crate::worker::WorkerConfig {
        socket_path: dir.join("worker.sock"),
        supervisor_socket_path: std::path::PathBuf::new(),
        token: "token".to_string(),
        worker_instance_id: String::new(),
        active_session_id: "bash-session".to_string(),
        agent_dir: dir.join("agent"),
        recovery_journal_path: dir.join("recovery.jsonl"),
        telemetry_disabled: None,
        script: Some(json!({ "responses": ["ack"] })),
    };
    let worker = Arc::new(Worker::new(config, None));
    let created = worker
        .dispatch(
            "create",
            &json!({ "noSession": true, "cwd": cwd.to_string_lossy(), "name": "bash" }),
        )
        .await;
    assert!(created.success, "create failed: {created:?}");
    worker
}

fn bash_rows(worker: &Worker) -> Vec<Value> {
    let core = worker.core.lock().unwrap();
    core.store
        .as_ref()
        .map(|store| {
            store
                .entries()
                .iter()
                .filter(|entry| entry.type_ == "message")
                .filter_map(|entry| entry.fields.get("message").cloned())
                .filter(|message| {
                    message.get("role").and_then(Value::as_str) == Some("bashExecution")
                })
                .collect()
        })
        .unwrap_or_default()
}

#[tokio::test]
async fn execute_bash_and_wait_matches_the_ts_result_shape() {
    let cwd = tempfile::tempdir().expect("tempdir");
    let worker = created_worker(cwd.path()).await;
    let response = worker
        .dispatch(
            "execute_bash_and_wait",
            &json!({ "activeSessionId": "bash-session", "command": "echo hello" }),
        )
        .await;
    assert!(response.success, "failed: {response:?}");
    let data = response.data.expect("data");
    assert_eq!(data["output"], json!("hello\n"));
    assert_eq!(data["exitCode"], json!(0));
    assert_eq!(data["cancelled"], json!(false));
    assert_eq!(data["truncated"], json!(false));
    assert!(data.get("fullOutputPath").is_none(), "no spill: {data}");

    let rows = bash_rows(&worker);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["command"], json!("echo hello"));
    assert_eq!(rows[0]["output"], json!("hello\n"));
    assert_eq!(rows[0]["exitCode"], json!(0));
    assert!(rows[0].get("excludeFromContext").is_none());

    // Failures carry the exit status and the merged stderr.
    let response = worker
        .dispatch(
            "execute_bash_and_wait",
            &json!({ "activeSessionId": "bash-session", "command": "echo boom >&2; exit 3" }),
        )
        .await;
    assert!(response.success);
    let data = response.data.expect("data");
    assert_eq!(data["exitCode"], json!(3));
    assert_eq!(data["output"], json!("boom\n"));

    let response = worker
        .dispatch(
            "execute_bash_and_wait",
            &json!({ "activeSessionId": "bash-session" }),
        )
        .await;
    assert!(!response.success);
    assert_eq!(
        response.error.as_deref(),
        Some("execute_bash_and_wait requires a command")
    );
}

/// Multi-byte characters that straddle a pipe read decode intact: a per-read decode replaced
/// both halves with U+FFFD in the stream and the row the model reads.
#[cfg(unix)]
#[tokio::test]
async fn characters_split_across_reads_decode_intact() {
    let cwd = tempfile::tempdir().expect("tempdir");
    let worker = created_worker(cwd.path()).await;
    // 1,500 seven-byte lines cross an 8 KiB read without reaching either output cap.
    let response = worker
        .dispatch(
            "execute_bash_and_wait",
            &json!({
                "activeSessionId": "bash-session",
                "command": "yes '\u{20ac}\u{20ac}' | head -n 1500",
            }),
        )
        .await;
    assert!(response.success, "failed: {response:?}");
    let data = response.data.expect("data");
    let output = data["output"].as_str().expect("output");
    assert_eq!(output, "\u{20ac}\u{20ac}\n".repeat(1500));
}

/// A command whose shell dies by a signal reports 128 + the signal number, like a shell's
/// `$?` (TS `normalizedExitCode`): with no exit code the model would read it as a success.
#[cfg(unix)]
#[tokio::test]
async fn a_signal_death_reports_128_plus_the_signal() {
    let cwd = tempfile::tempdir().expect("tempdir");
    let worker = created_worker(cwd.path()).await;
    for (command, code) in [
        ("kill -TERM $$", 143),
        ("kill -KILL $$", 137),
        ("kill -SEGV $$", 139),
    ] {
        let response = worker
            .dispatch(
                "execute_bash_and_wait",
                &json!({ "activeSessionId": "bash-session", "command": command }),
            )
            .await;
        assert!(response.success, "failed: {response:?}");
        assert_eq!(
            response.data,
            Some(json!({
                "output": "",
                "exitCode": code,
                "cancelled": false,
                "truncated": false,
            })),
            "{command}"
        );
    }
}

#[test]
fn an_abort_stays_with_every_admitted_run_when_another_run_starts() {
    let user_bash = UserBash::new();
    let streamed = user_bash.claim().expect("claim slot");
    let first = user_bash.begin_awaited();
    let second = user_bash.begin_awaited();
    user_bash.abort();
    let later = user_bash.begin_awaited();
    assert_eq!(
        [
            streamed.is_cancelled(),
            first.cancellation.is_cancelled(),
            second.cancellation.is_cancelled(),
            later.cancellation.is_cancelled()
        ],
        [true, true, true, false],
    );
    user_bash.abort();
    assert!(later.cancellation.is_cancelled());
    user_bash.release();
    drop((first, second, later));
    assert!(!user_bash.is_running());
}

#[test]
fn an_abandoned_awaited_run_releases_the_flag() {
    let user_bash = UserBash::new();
    assert!(!user_bash.is_running());
    {
        let _awaited = user_bash.begin_awaited();
        assert!(user_bash.is_running());
    }
    assert!(
        !user_bash.is_running(),
        "the dropped bracket left the awaited count stuck on"
    );
}

#[tokio::test]
async fn an_awaited_bash_run_reports_running_to_the_connection_state() {
    let cwd = tempfile::tempdir().expect("tempdir");
    let worker = created_worker(cwd.path()).await;
    let runner = std::sync::Arc::clone(&worker);
    let run = tokio::spawn(async move {
        runner
            .dispatch(
                "execute_bash_and_wait",
                &json!({ "activeSessionId": "bash-session", "command": "sleep 1" }),
            )
            .await
    });
    let mut saw_running = false;
    for _ in 0..100 {
        let state = worker
            .dispatch(
                "get_connection_state",
                &json!({ "activeSessionId": "bash-session" }),
            )
            .await;
        if state.data.expect("state data")["isBashRunning"] == json!(true) {
            saw_running = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(
        saw_running,
        "the awaited run never reported isBashRunning to the connection state"
    );
    let response = run.await.expect("the awaited run task panicked");
    assert!(response.success, "failed: {response:?}");
    let state = worker
        .dispatch(
            "get_connection_state",
            &json!({ "activeSessionId": "bash-session" }),
        )
        .await;
    assert_eq!(
        state.data.expect("state data")["isBashRunning"],
        json!(false),
        "the settled run left the flag on"
    );
}

#[tokio::test]
async fn execute_bash_claims_the_slot_and_aborts() {
    let cwd = tempfile::tempdir().expect("tempdir");
    let worker = created_worker(cwd.path()).await;
    let response = worker
        .dispatch(
            "execute_bash",
            &json!({
                "activeSessionId": "bash-session",
                "command": "sleep 2",
                "excludeFromContext": true,
            }),
        )
        .await;
    assert!(response.success, "failed: {response:?}");
    assert!(response.data.is_none(), "responds before completion");

    let state = worker
        .dispatch(
            "get_connection_state",
            &json!({ "activeSessionId": "bash-session" }),
        )
        .await;
    assert_eq!(state.data.expect("data")["isBashRunning"], json!(true));
    let refusal = worker
        .dispatch(
            "execute_bash",
            &json!({ "activeSessionId": "bash-session", "command": "echo nope" }),
        )
        .await;
    assert!(!refusal.success);
    assert_eq!(
        refusal.error.as_deref(),
        Some("A bash command is already running")
    );

    let aborted = worker
        .dispatch("abort_bash", &json!({ "activeSessionId": "bash-session" }))
        .await;
    assert!(aborted.success, "failed: {aborted:?}");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let state = worker
            .dispatch(
                "get_connection_state",
                &json!({ "activeSessionId": "bash-session" }),
            )
            .await;
        if state.data.expect("data")["isBashRunning"] == json!(false) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "bash slot never released"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let rows = bash_rows(&worker);
    assert_eq!(rows.len(), 1, "the cancelled run still records");
    assert_eq!(rows[0]["cancelled"], json!(true));
    assert_eq!(rows[0]["excludeFromContext"], json!(true));
    assert!(
        rows[0].get("exitCode").is_none(),
        "killed runs carry no exit code"
    );
}

/// The next `session_event` of `event_type` (bounded: a missing event fails the test).
#[cfg(unix)]
async fn next_session_event(
    events: &mut tokio::sync::broadcast::Receiver<Arc<crate::worker::OutboundFrame>>,
    event_type: &str,
) -> Value {
    let next = async {
        loop {
            let frame = events.recv().await.expect("the event stream stays live");
            if frame.outbound_type != "session_event" {
                continue;
            }
            let outbound: Value = serde_json::from_slice(&frame.payload).expect("event JSON");
            if outbound["event"]["type"] == json!(event_type) {
                return outbound["event"].clone();
            }
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(10), next)
        .await
        .unwrap_or_else(|_| panic!("no {event_type} event arrived"))
}

/// The child a running user bash command forked (the shell runs `sh`, which execs `sleep`).
/// The child holds a FIFO's write end, so the FIFO reader's EOF is the child's death.
#[cfg(unix)]
struct ForkedChild {
    /// Killed on drop until [`Self::assert_killed`] saw the death: a failing run leaks nothing.
    pid: Option<i32>,
    gone: Option<tokio::task::JoinHandle<()>>,
}

#[cfg(unix)]
impl ForkedChild {
    async fn start(
        worker: &Worker,
        cwd: &std::path::Path,
        events: &mut tokio::sync::broadcast::Receiver<Arc<crate::worker::OutboundFrame>>,
    ) -> Self {
        let fifo = cwd.join("child-alive");
        let made = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("run mkfifo");
        assert!(made.success(), "mkfifo failed: {made}");
        let response = worker
                .dispatch(
                    "execute_bash",
                    &json!({
                        "activeSessionId": "bash-session",
                        "command": r#"sh -c 'exec 3<>child-alive; echo "ready $$"; exec sleep 60'; echo after"#,
                    }),
                )
                .await;
        assert!(response.success, "failed: {response:?}");
        let ready = next_session_event(events, "bash_output").await;
        let pid = ready["chunk"]
            .as_str()
            .and_then(|chunk| chunk.trim().strip_prefix("ready "))
            .and_then(|pid| pid.parse().ok());
        assert!(pid.is_some(), "the child reports its pid: {ready}");
        // The child opened its end before `ready`, so this open returns at once.
        let mut reader = std::fs::File::open(&fifo).expect("open the fifo");
        let gone = tokio::task::spawn_blocking(move || {
            std::io::copy(&mut reader, &mut std::io::sink()).expect("drain the fifo");
        });
        ForkedChild {
            pid,
            gone: Some(gone),
        }
    }

    async fn assert_killed(&mut self) {
        let gone = self.gone.take().expect("awaited once");
        tokio::time::timeout(std::time::Duration::from_secs(10), gone)
            .await
            .expect("the command's child is still running")
            .expect("the fifo reader joins");
        self.pid = None;
    }
}

#[cfg(unix)]
impl Drop for ForkedChild {
    fn drop(&mut self) {
        if let Some(pid) = self.pid {
            let _ =
                pa_core::platform::process::kill_pid(pid, pa_core::platform::process::Signal::Kill);
        }
    }
}

/// `abort_bash` kills every process the command started, not just the shell: a surviving
/// child would keep running and hold the output pipes open.
#[cfg(unix)]
#[tokio::test]
async fn abort_bash_kills_the_commands_child_processes() {
    let cwd = tempfile::tempdir().expect("tempdir");
    let worker = created_worker(cwd.path()).await;
    let mut events = worker.events.subscribe();
    let mut child = ForkedChild::start(&worker, cwd.path(), &mut events).await;
    let aborted = worker
        .dispatch("abort_bash", &json!({ "activeSessionId": "bash-session" }))
        .await;
    assert!(aborted.success, "failed: {aborted:?}");
    child.assert_killed().await;
    assert_eq!(
        next_session_event(&mut events, "bash_end").await,
        json!({
            "type": "bash_end",
            "exitCode": null,
            "cancelled": true,
            "truncated": false,
        })
    );
}

/// The graceful stop's abort reaches the command's children too: the worker's exit never
/// leaves the user's processes running.
#[cfg(unix)]
#[tokio::test]
async fn shutdown_kills_the_running_commands_child_processes() {
    let cwd = tempfile::tempdir().expect("tempdir");
    let worker = created_worker(cwd.path()).await;
    let mut events = worker.events.subscribe();
    let mut child = ForkedChild::start(&worker, cwd.path(), &mut events).await;
    let stopped = worker.dispatch("shutdown", &json!({})).await;
    assert!(stopped.success, "failed: {stopped:?}");
    assert!(
        !worker.user_bash.is_running(),
        "the stop answered before the aborted run settled"
    );
    child.assert_killed().await;
}

/// A command that backgrounds a process settles when its shell exits: the background process
/// holding the inherited output pipes does not hold the run open (TS `waitForChildProcess`).
#[cfg(unix)]
#[tokio::test]
async fn a_backgrounded_process_does_not_hold_the_run_open() {
    let cwd = tempfile::tempdir().expect("tempdir");
    let worker = created_worker(cwd.path()).await;
    let settled = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        worker.dispatch(
            "execute_bash_and_wait",
            &json!({
                "activeSessionId": "bash-session",
                "command": "sleep 60 & echo $! > background.pid; echo started",
            }),
        ),
    )
    .await;
    // The background process outlives the run (TS leaves it running too).
    if let Some(pid) = std::fs::read_to_string(cwd.path().join("background.pid"))
        .ok()
        .and_then(|pid| pid.trim().parse().ok())
    {
        let _ = pa_core::platform::process::kill_pid(pid, pa_core::platform::process::Signal::Kill);
    }
    let response = settled.expect("the run waited on the backgrounded process");
    assert!(response.success, "failed: {response:?}");
    assert_eq!(
        response.data,
        Some(json!({
            "output": "started\n",
            "exitCode": 0,
            "cancelled": false,
            "truncated": false,
        }))
    );
}

#[tokio::test]
async fn transient_execute_bash_records_nothing() {
    let cwd = tempfile::tempdir().expect("tempdir");
    let worker = created_worker(cwd.path()).await;
    let response = worker
        .dispatch(
            "execute_bash",
            &json!({
                "activeSessionId": "bash-session",
                "command": "echo transient",
                "transient": true,
            }),
        )
        .await;
    assert!(response.success, "failed: {response:?}");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let state = worker
            .dispatch(
                "get_connection_state",
                &json!({ "activeSessionId": "bash-session" }),
            )
            .await;
        if state.data.expect("data")["isBashRunning"] == json!(false) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "bash slot never released"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(bash_rows(&worker).len(), 0, "transient runs record nothing");
}

#[tokio::test]
async fn execute_bash_and_wait_refuses_a_missing_cwd() {
    let cwd = tempfile::tempdir().expect("tempdir");
    let worker = created_worker(cwd.path()).await;
    {
        let mut core = worker.core.lock().unwrap();
        core.cwd = "/nonexistent-bash-cwd".to_string();
    }
    let response = worker
        .dispatch(
            "execute_bash_and_wait",
            &json!({ "activeSessionId": "bash-session", "command": "pwd" }),
        )
        .await;
    assert!(!response.success);
    assert_eq!(
            response.error.as_deref(),
            Some(
                "Working directory does not exist: /nonexistent-bash-cwd\nCannot execute bash commands."
            )
        );
}

#[test]
fn sanitize_output_matches_the_ts_chain() {
    assert_eq!(sanitize_output("clean\r\noutput"), "clean\noutput");
    assert_eq!(
        sanitize_output("\u{1b}[32mgreen\u{1b}[0m plain"),
        "green plain"
    );
    assert_eq!(
        sanitize_output("keep\ttab\nand\x00drop"),
        "keep\ttab\nanddrop"
    );
    assert_eq!(sanitize_output("format\u{fff9}gone"), "formatgone");
}

#[test]
fn truncate_tail_keeps_the_tail_budget() {
    let (content, truncated) = truncate_tail("one\ntwo\nthree\n");
    assert!(!truncated);
    assert_eq!(content, "one\ntwo\nthree\n");

    // A long output keeps only its tail (the TS window).
    let big = "x".repeat(DEFAULT_MAX_BYTES + 10_000);
    let (kept, truncated) = truncate_tail(&big);
    assert!(truncated);
    assert!(kept.len() <= DEFAULT_MAX_BYTES);
    assert!(big.ends_with(&kept), "the tail wins");
}

/// Readiness wait for a racing thread's entered signal: the signal is
/// what the caller proceeds on — the deadline only bounds failure, it can
/// never make an assertion pass.
fn wait_for(signal: &AtomicBool) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while !signal.load(Ordering::SeqCst) {
        assert!(
            std::time::Instant::now() < deadline,
            "the racing admission never started"
        );
        std::hint::spin_loop();
        std::thread::yield_now();
    }
}

#[tokio::test]
async fn the_shutdown_gate_cannot_close_between_a_streamed_claim_and_its_registration() {
    let cwd = tempfile::tempdir().expect("tempdir");
    let worker = created_worker(cwd.path()).await;

    // Gate shut: the admission's own re-check rejects, nothing claims.
    worker.core.lock().unwrap().shutdown_requested = true;
    assert!(worker.admit_streamed_bash().is_err());
    assert!(!worker.user_bash.is_running());

    // A gate that closes while a claim waits on the admission lock: the
    // gate check and the claim are one critical section, so the claim
    // cannot slip past the close (a claim the close's abort missed would
    // leave the child running past the exit).
    {
        let mut core = worker.core.lock().unwrap();
        core.shutdown_requested = false;
    }
    let mut gate = worker.core.lock().unwrap();
    // Readiness is the racing admission's own signal, not a fixed sleep:
    // once the thread is inside its call, the held gate pins it to enter
    // the critical section only after the close.
    let entered = Arc::new(AtomicBool::new(false));
    let racing = std::thread::spawn({
        let worker = Arc::clone(&worker);
        let entered = Arc::clone(&entered);
        move || {
            entered.store(true, Ordering::SeqCst);
            worker.admit_streamed_bash().is_ok()
        }
    });
    wait_for(&entered);
    assert!(
        !worker.user_bash.is_running(),
        "the gated claim must not register"
    );
    gate.shutdown_requested = true;
    drop(gate);
    let claimed = racing.join().expect("claim thread");
    assert!(!claimed, "the closed gate must reject it");
    assert!(!worker.user_bash.is_running(), "nothing may register");
}

#[tokio::test]
async fn the_shutdown_gate_cannot_close_between_an_awaited_admission_and_its_registration() {
    let cwd = tempfile::tempdir().expect("tempdir");
    let worker = created_worker(cwd.path()).await;

    // Gate shut: the admission's own re-check rejects, nothing registers.
    worker.core.lock().unwrap().shutdown_requested = true;
    assert!(worker.admit_awaited_bash().is_err());
    assert!(!worker.user_bash.is_running());

    // A gate that closes while an admission waits on the admission
    // lock: the gate check and the registration are one critical
    // section, so the admission cannot slip past the close (a
    // registration the close's abort missed would leave the child
    // running past the exit).
    {
        let mut core = worker.core.lock().unwrap();
        core.shutdown_requested = false;
    }
    let mut gate = worker.core.lock().unwrap();
    // Readiness is the racing admission's own signal, not a fixed sleep
    // (same as the streamed claim's gate test).
    let entered = Arc::new(AtomicBool::new(false));
    let racing = std::thread::spawn({
        let worker = Arc::clone(&worker);
        let entered = Arc::clone(&entered);
        move || {
            entered.store(true, Ordering::SeqCst);
            worker.admit_awaited_bash().is_ok()
        }
    });
    wait_for(&entered);
    assert!(
        !worker.user_bash.is_running(),
        "the gated admission must not register"
    );
    gate.shutdown_requested = true;
    drop(gate);
    let admitted = racing.join().expect("admission thread");
    assert!(!admitted, "the closed gate must reject it");
    assert!(!worker.user_bash.is_running(), "nothing may register");
}

#[tokio::test]
async fn the_close_abort_cancels_an_admitted_awaited_run_and_settles_after_it() {
    let cwd = tempfile::tempdir().expect("tempdir");
    let worker = created_worker(cwd.path()).await;
    let awaited = worker.admit_awaited_bash().expect("gate open");
    assert!(worker.user_bash.is_running());
    let settle = tokio::spawn({
        let worker = Arc::clone(&worker);
        async move { worker.user_bash.abort_and_settle().await }
    });
    // The close's abort cancels the admitted run's token: the token's
    // own cancellation is the observable signal, and the bound only
    // bounds failure.
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        awaited.cancellation.cancelled(),
    )
    .await
    .expect("the abort never reached the admitted token");
    // The settle still waits: the run counts until it settles.
    assert!(!settle.is_finished());
    drop(awaited);
    tokio::time::timeout(std::time::Duration::from_secs(2), settle)
        .await
        .expect("the settle completes once the run settles")
        .expect("the settle task joins");
}

#[tokio::test]
async fn an_awaited_dispatch_against_a_closing_gate_records_no_row() {
    let cwd = tempfile::tempdir().expect("tempdir");
    let worker = created_worker(cwd.path()).await;
    worker.core.lock().unwrap().shutdown_requested = true;
    let response = worker
        .dispatch(
            "execute_bash_and_wait",
            &json!({ "activeSessionId": "bash-session", "command": "echo no" }),
        )
        .await;
    assert!(!response.success);
    assert_eq!(response.error.as_deref(), Some("Session is shutting down"));
    assert_eq!(
        bash_rows(&worker).len(),
        0,
        "a rejected run records nothing"
    );
    assert!(!worker.user_bash.is_running());
}
