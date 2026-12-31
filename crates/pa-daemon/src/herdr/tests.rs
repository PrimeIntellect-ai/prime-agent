use super::pane_api::{
    effective_uid, next_report_seq, next_report_seq_with, pane_socket_acceptable,
    pane_socket_is_ownable, probe_effective_uid, FenceVerdict,
};
use super::*;
use serde_json::json;
use std::sync::atomic::AtomicU64;

fn env(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect()
}

#[test]
fn the_socket_target_maps_windows_and_passes_unix_through() {
    // Unix paths pass through unchanged on both platforms.
    assert_eq!(
        herdr_socket_target("/tmp/herdr.sock", false),
        "/tmp/herdr.sock"
    );
    assert_eq!(herdr_socket_target("herdr.sock", false), "herdr.sock");
    // A Unix-style path maps into the named-pipe namespace on
    // Windows (the TS mapping).
    assert_eq!(
        herdr_socket_target("/tmp/herdr.sock", true),
        "\\\\.\\pipe\\herdr.sock".replace("herdr.sock", "/tmp/herdr.sock")
    );
    // Already-namespaced paths pass through (the case-insensitive
    // prefix check).
    assert_eq!(
        herdr_socket_target("\\\\.\\PIPE\\herdr", true),
        "\\\\.\\PIPE\\herdr"
    );
    assert_eq!(
        herdr_socket_target("\\\\?\\pipe\\herdr", true),
        "\\\\?\\pipe\\herdr"
    );
}

#[test]
fn the_config_requires_the_pane_env() {
    // No Herdr pane: no config (the connector is a no-op).
    assert!(HerdrConfig::from_env(&env(&[])).is_none());
    assert!(HerdrConfig::from_env(&env(&[("HERDR_ENV", "0")])).is_none());
    assert!(HerdrConfig::from_env(&env(&[("HERDR_ENV", "1")])).is_none());
    // The socket and the pane must both be present and non-empty.
    assert!(HerdrConfig::from_env(&env(&[
        ("HERDR_ENV", "1"),
        ("HERDR_SOCKET_PATH", "/tmp/h.sock"),
    ]))
    .is_none());
    assert!(
        HerdrConfig::from_env(&env(&[("HERDR_ENV", "1"), ("HERDR_PANE_ID", "w1:p1"),])).is_none()
    );
    assert!(HerdrConfig::from_env(&env(&[
        ("HERDR_ENV", "1"),
        ("HERDR_SOCKET_PATH", "  "),
        ("HERDR_PANE_ID", "w1:p1"),
    ]))
    .is_none());
    let config = HerdrConfig::from_env(&env(&[
        ("HERDR_ENV", "1"),
        ("HERDR_SOCKET_PATH", " /tmp/h.sock "),
        ("HERDR_PANE_ID", " w1:p1 "),
    ]))
    .expect("a pane env resolves");
    assert_eq!(config.socket_path, "/tmp/h.sock");
    assert_eq!(config.pane_id, "w1:p1");
    // The tuning defaults (250ms idle debounce, 2500ms retry grace).
    assert_eq!(config.idle_debounce, Duration::from_millis(250));
    assert_eq!(config.retry_grace, Duration::from_millis(2500));
    // The tuning env overrides; invalid values fall back.
    let tuned = HerdrConfig::from_env(&env(&[
        ("HERDR_ENV", "1"),
        ("HERDR_SOCKET_PATH", "/tmp/h.sock"),
        ("HERDR_PANE_ID", "w1:p1"),
        ("HERDR_PI_IDLE_DEBOUNCE_MS", "10"),
        ("HERDR_PI_RETRY_GRACE_MS", "30"),
    ]))
    .expect("tuned config");
    assert_eq!(tuned.idle_debounce, Duration::from_millis(10));
    assert_eq!(tuned.retry_grace, Duration::from_millis(30));
    let invalid = HerdrConfig::from_env(&env(&[
        ("HERDR_ENV", "1"),
        ("HERDR_SOCKET_PATH", "/tmp/h.sock"),
        ("HERDR_PANE_ID", "w1:p1"),
        ("HERDR_PI_IDLE_DEBOUNCE_MS", "-1"),
        ("HERDR_PI_RETRY_GRACE_MS", "later"),
    ]))
    .expect("invalid tuning falls back to the defaults");
    assert_eq!(invalid.idle_debounce, Duration::from_millis(250));
    assert_eq!(invalid.retry_grace, Duration::from_millis(2500));
}

#[test]
fn the_error_hold_reads_the_terminal_assistant_row() {
    // The terminal assistant row's error becomes the hold message.
    let messages = [
        json!({ "role": "user", "text": "hi" }),
        json!({ "role": "assistant", "stopReason": "error", "errorMessage": "overloaded" }),
    ];
    assert_eq!(
        error_hold_message(&messages),
        Some("overloaded".to_string())
    );
    // An error without a message holds with the fallback text.
    assert_eq!(
        error_hold_message(&[
            json!({ "role": "assistant", "stopReason": "error", "errorMessage": "" }),
        ]),
        Some("provider error".to_string())
    );
    // A settled row and an abort end do not hold.
    assert_eq!(
        error_hold_message(&[json!({
            "role": "assistant", "stopReason": "stop", "errorMessage": "irrelevant",
        })]),
        None
    );
    assert_eq!(
        error_hold_message(&[json!({
            "role": "assistant", "stopReason": "aborted",
        })]),
        None
    );
    // The LAST assistant row decides (an error earlier in the run
    // followed by a settled row does not hold).
    assert_eq!(
        error_hold_message(&[
            json!({ "role": "assistant", "stopReason": "error", "errorMessage": "early" }),
            json!({ "role": "assistant", "stopReason": "stop" }),
        ]),
        None
    );
    // An empty run holds nothing.
    assert_eq!(error_hold_message(&[]), None);
}

#[test]
fn the_resume_argv_rides_only_valid_targets() {
    let argv = valid_resume_argv(Some("019e71ec-e08a-75a9-b573-000000000001.jsonl"));
    assert_eq!(
        argv,
        Some(vec![
            "prime-agent".to_string(),
            "--resume".to_string(),
            "019e71ec-e08a-75a9-b573-000000000001.jsonl".to_string(),
        ])
    );
    assert_eq!(
        valid_resume_argv(Some("  trimmed-id  ")),
        Some(vec![
            "prime-agent".into(),
            "--resume".into(),
            "trimmed-id".into()
        ])
    );
    // Missing, empty, or hostile targets carry no resume command.
    assert_eq!(valid_resume_argv(None), None);
    assert_eq!(valid_resume_argv(Some("")), None);
    assert_eq!(valid_resume_argv(Some("   ")), None);
    assert_eq!(valid_resume_argv(Some("id'; rm -rf /")), None);
    assert_eq!(valid_resume_argv(Some("id\u{0007}")), None);
}

#[test]
fn the_seq_never_restarts_below_a_used_value() {
    // Deterministic seed, backward wall-clock immunity, and forward floor
    // clamping on an isolated atomic (immune to sibling test threads and
    // non-monotonic SystemTime adjustments).
    let isolated = AtomicU64::new(0);
    assert_eq!(next_report_seq_with(&isolated, 5_000), 5_000);
    // Wall clock stepping backwards never lowers the sequence.
    assert_eq!(next_report_seq_with(&isolated, 4_000), 5_001);
    assert_eq!(next_report_seq_with(&isolated, 5_000), 5_002);
    // A higher wall-clock floor jumps cleanly forward without colliding.
    assert_eq!(next_report_seq_with(&isolated, 9_000), 9_000);
    assert_eq!(next_report_seq_with(&isolated, 9_000), 9_001);
}

/// A fake Herdr socket: one listener that records every request line
/// and answers the wire success shape.
fn fake_herdr(
    socket_path: &std::path::Path,
) -> (
    std::sync::Arc<std::sync::Mutex<Vec<Value>>>,
    tokio::task::JoinHandle<()>,
) {
    let listener = tokio::net::UnixListener::bind(socket_path).unwrap();
    let requests: std::sync::Arc<std::sync::Mutex<Vec<Value>>> =
        std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = std::sync::Arc::clone(&requests);
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let seen = std::sync::Arc::clone(&seen);
            let _ = tokio::spawn(async move {
                use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
                let (reader, mut writer) = stream.split();
                let mut lines = BufReader::new(reader);
                let mut line = String::new();
                while lines.read_line(&mut line).await.unwrap_or(0) > 0 {
                    if let Ok(request) = serde_json::from_str::<Value>(line.trim()) {
                        let id = request.get("id").cloned().unwrap_or(Value::Null);
                        seen.lock().unwrap().push(request);
                        let _ = writer
                            .write_all(
                                format!("{}\n", json!({ "id": id, "result": { "type": "ok" } }))
                                    .as_bytes(),
                            )
                            .await;
                    }
                    line.clear();
                }
            })
            .await;
        }
    });
    (requests, handle)
}

async fn wait_for_requests(requests: &std::sync::Arc<std::sync::Mutex<Vec<Value>>>, count: usize) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if requests.lock().unwrap().len() >= count {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the reporter never sent {count} requests: {:?}",
            requests.lock().unwrap()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn states_of(requests: &std::sync::Arc<std::sync::Mutex<Vec<Value>>>) -> Vec<String> {
    requests
        .lock()
        .unwrap()
        .iter()
        .map(|request| request["params"]["state"].as_str().unwrap().to_string())
        .collect()
}

/// A fresh generation counter with the reporter started at epoch 1:
/// tests that exercise the stale-generation gate bump the counter.
fn start_reporter(
    config: HerdrConfig,
    session_ref: HerdrSessionRef,
) -> (HerdrReporter, std::sync::Arc<std::sync::atomic::AtomicU64>) {
    let current = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(1));
    let reporter = HerdrReporter::start(config, session_ref, 1, std::sync::Arc::clone(&current));
    (reporter, current)
}

fn temp_socket(tag: &str) -> std::path::PathBuf {
    let dir = std::path::Path::new("/tmp").join(format!("pa-herdr-{tag}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("herdr.sock")
}

fn pane_env(socket_path: &std::path::Path, pane_id: &str) -> BTreeMap<String, String> {
    env(&[
        ("HERDR_ENV", "1"),
        ("HERDR_SOCKET_PATH", &socket_path.to_string_lossy()),
        ("HERDR_PANE_ID", pane_id),
        ("HERDR_PI_IDLE_DEBOUNCE_MS", "10"),
        ("HERDR_PI_RETRY_GRACE_MS", "30"),
    ])
}

#[tokio::test]
async fn the_reporter_publishes_the_wire_contract_states() {
    let socket_path = temp_socket("wire");
    let (requests, server) = fake_herdr(&socket_path);
    let config = HerdrConfig::from_env(&pane_env(&socket_path, "w1:p1")).unwrap();
    let session_ref = HerdrSessionRef::new(
        Some("/home/me/.prime/agent/sessions/s1.jsonl".to_string()),
        Some("s1".to_string()),
    );
    let (reporter, _generation) = start_reporter(config, session_ref.clone());

    // session_start always reports (idle), refreshed with the same
    // file-backed session reference the worker resolves.
    reporter.session_started(false, session_ref);
    wait_for_requests(&requests, 1).await;
    let report = requests.lock().unwrap()[0].clone();
    assert_eq!(report["method"], "pane.report_agent");
    let params = &report["params"];
    assert_eq!(params["pane_id"], "w1:p1");
    assert_eq!(params["source"], "herdr:pi");
    assert_eq!(params["agent"], "prime-agent");
    assert_eq!(params["state"], "idle");
    assert_eq!(
        params["agent_session_path"],
        "/home/me/.prime/agent/sessions/s1.jsonl"
    );
    assert_eq!(
        params["resume_argv"],
        json!([
            "prime-agent",
            "--resume",
            "/home/me/.prime/agent/sessions/s1.jsonl"
        ])
    );
    // The id carries the source prefix; the seq is a number.
    assert!(report["id"].as_str().unwrap().starts_with("herdr:pi:"));
    assert!(params["seq"].as_u64().unwrap() > 0);
    // No message on non-blocked reports.
    assert!(params.get("message").is_none());

    // A run flips working, its end settles idle; unchanged states
    // publish once. The settle's idle may land while the working
    // write drains, so the assertion waits for the full chain.
    reporter.run_started();
    reporter.run_ended(None, false);
    wait_for_requests(&requests, 3).await;
    let states = states_of(&requests);
    assert_eq!(
        states,
        ["idle", "working", "idle"],
        "the run chain: {states:?}"
    );
    server.abort();
}

#[tokio::test]
async fn an_error_end_holds_then_blocks_with_the_message() {
    let socket_path = temp_socket("hold");
    let (requests, server) = fake_herdr(&socket_path);
    let config = HerdrConfig::from_env(&pane_env(&socket_path, "w1:p2")).unwrap();
    let (reporter, _generation) =
        start_reporter(config, HerdrSessionRef::new(None, Some("s2".to_string())));
    reporter.session_started(false, HerdrSessionRef::new(None, Some("s2".to_string())));
    wait_for_requests(&requests, 1).await;

    // An error end holds the working state (already published, so
    // the hold itself is silent) through the (30ms) grace, then
    // settles blocked with the error message.
    reporter.run_started();
    reporter.run_ended(Some("unexpected provider failure".to_string()), false);
    // The grace settle is a timer: wait for the blocked report.
    wait_for_requests(&requests, 3).await;
    let frames: Vec<Value> = requests.lock().unwrap().clone();
    let states: Vec<String> = frames
        .iter()
        .map(|request| request["params"]["state"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        states,
        ["idle", "working", "blocked"],
        "the hold then the settle: {states:?}"
    );
    let blocked = frames.last().unwrap();
    assert_eq!(blocked["params"]["message"], "unexpected provider failure");
    server.abort();
}

#[tokio::test]
async fn a_retry_within_the_grace_keeps_the_pane_working() {
    let socket_path = temp_socket("retry");
    let (requests, server) = fake_herdr(&socket_path);
    let config = HerdrConfig::from_env(&pane_env(&socket_path, "w1:p3")).unwrap();
    let (reporter, _generation) =
        start_reporter(config, HerdrSessionRef::new(None, Some("s3".to_string())));
    reporter.session_started(false, HerdrSessionRef::new(None, Some("s3".to_string())));
    wait_for_requests(&requests, 1).await;

    // The error end starts the hold; the retry (the engine's
    // auto-retry) cancels it before the grace settles the block.
    reporter.run_started();
    reporter.run_ended(Some("flaky".to_string()), false);
    tokio::time::sleep(Duration::from_millis(5)).await;
    reporter.retry_started();
    reporter.run_ended(None, false);
    // The tail is working (the retry) then idle; no blocked report.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let states = states_of(&requests);
        if states.contains(&"idle".to_string()) && states.len() >= 3 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the retry run never settled: {states:?}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let states = states_of(&requests);
    assert!(
        !states.contains(&"blocked".to_string()),
        "a retry within the grace never blocks: {states:?}"
    );
    server.abort();
}

#[tokio::test]
async fn the_release_is_the_last_write_and_never_reclaims() {
    let socket_path = temp_socket("release");
    let (requests, server) = fake_herdr(&socket_path);
    let config = HerdrConfig::from_env(&pane_env(&socket_path, "w1:p4")).unwrap();
    let (reporter, _generation) =
        start_reporter(config, HerdrSessionRef::new(None, Some("s4".to_string())));
    reporter.session_started(false, HerdrSessionRef::new(None, Some("s4".to_string())));
    wait_for_requests(&requests, 1).await;

    // The quit release: awaited, the last write.
    reporter.release().await;
    wait_for_requests(&requests, 2).await;
    {
        let frames = requests.lock().unwrap();
        let release = frames.last().unwrap();
        assert_eq!(release["method"], "pane.release_agent");
        assert_eq!(release["params"]["pane_id"], "w1:p4");
        assert_eq!(release["params"]["source"], "herdr:pi");
        assert!(release["params"]["seq"].as_u64().unwrap() > 0);
    }
    // Nothing reports after the release — a late boundary event is
    // dropped, never a pane reclaim.
    reporter.run_started();
    reporter.run_ended(None, false);
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(requests.lock().unwrap().len(), 2, "silence after release");
    server.abort();
}

/// A session replacement must not inherit the predecessor's
/// failure state: the successor's `session_start` publishes clean
/// (idle), never the old blocked/error shape.
#[tokio::test]
async fn a_replacement_resets_the_predecessor_failure_state() {
    let socket_path = temp_socket("reset");
    let (requests, server) = fake_herdr(&socket_path);
    let config = HerdrConfig::from_env(&pane_env(&socket_path, "w1:p6")).unwrap();
    let (reporter, _generation) =
        start_reporter(config, HerdrSessionRef::new(None, Some("s7".to_string())));
    reporter.session_started(false, HerdrSessionRef::new(None, Some("s7".to_string())));
    wait_for_requests(&requests, 1).await;

    // The predecessor's run fails and settles blocked with the error.
    reporter.run_started();
    reporter.run_ended(Some("overloaded".to_string()), false);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let states = states_of(&requests);
        if states.last() == Some(&"blocked".to_string()) {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the failure never settled blocked: {states:?}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // The successor session starts on the SAME pane: clean idle, the
    // predecessor's block and message do not carry over.
    reporter.session_started(false, HerdrSessionRef::new(None, Some("s8".to_string())));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let frames = requests.lock().unwrap().clone();
        if let Some(last) = frames.last() {
            if last["params"]["state"] == "idle" {
                assert!(
                    last["params"].get("message").is_none(),
                    "the successor inherited the error message: {last}"
                );
                assert_eq!(last["params"]["agent_session_id"], "s8");
                assert!(frames.len() >= 3, "the frames: {frames:?}");
                server.abort();
                return;
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the successor never reported idle: {frames:?}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// The stale-generation gate: a replaced reporter's racing boundary
/// events never reach the wire — only the successor's do.
#[tokio::test]
async fn a_stale_generation_reporter_never_writes() {
    let socket_path = temp_socket("stale");
    let (requests, server) = fake_herdr(&socket_path);
    let config = HerdrConfig::from_env(&pane_env(&socket_path, "w1:p7")).unwrap();
    let (predecessor, generation) = start_reporter(
        config.clone(),
        HerdrSessionRef::new(None, Some("s9".to_string())),
    );
    predecessor.session_started(false, HerdrSessionRef::new(None, Some("s9".to_string())));
    wait_for_requests(&requests, 1).await;

    // The worker installs a successor: the generation moves past the
    // predecessor's epoch.
    generation.store(2, std::sync::atomic::Ordering::Relaxed);
    let successor = HerdrReporter::start(
        config,
        HerdrSessionRef::new(None, Some("s10".to_string())),
        2,
        std::sync::Arc::clone(&generation),
    );
    // The predecessor's late boundary event must be dropped by the
    // gate, never sent (the wire stays at one frame until the
    // successor speaks).
    predecessor.run_started();
    tokio::time::sleep(Duration::from_millis(80)).await;
    let frames = requests.lock().unwrap().clone();
    assert_eq!(
        frames.len(),
        1,
        "a stale-generation reporter wrote: {frames:?}"
    );

    // The successor reports for its own session.
    successor.session_started(false, HerdrSessionRef::new(None, Some("s10".to_string())));
    wait_for_requests(&requests, 2).await;
    let frames = requests.lock().unwrap().clone();
    assert_eq!(frames[1]["params"]["agent_session_id"], "s10");
    server.abort();
}

/// A runaway tuning env cannot overflow the deadline arithmetic:
/// the value caps at the JS `setTimeout` bound instead of panicking
/// the reporter task with `Instant + Duration`.
#[test]
fn runaway_tuning_values_cap_instead_of_panicking() {
    let config = HerdrConfig::from_env(&env(&[
        ("HERDR_ENV", "1"),
        ("HERDR_SOCKET_PATH", "/tmp/h.sock"),
        ("HERDR_PANE_ID", "w1:p1"),
        ("HERDR_PI_IDLE_DEBOUNCE_MS", &u64::MAX.to_string()),
        ("HERDR_PI_RETRY_GRACE_MS", &u64::MAX.to_string()),
    ]))
    .expect("the runaway config still resolves");
    assert_eq!(config.idle_debounce, Duration::from_millis(2_147_483_647));
    assert_eq!(config.retry_grace, Duration::from_millis(2_147_483_647));
    // The capped deadline additions are representable.
    let _ = tokio::time::Instant::now() + config.idle_debounce;
    let _ = tokio::time::Instant::now() + config.retry_grace;
}

/// A stale-generation reporter never releases the successor's pane —
/// and the dropped release still acks so the quit close does not
/// stall on the timeout.
#[tokio::test]
async fn a_stale_release_neither_writes_nor_stalls() {
    let socket_path = temp_socket("stale-release");
    let (requests, server) = fake_herdr(&socket_path);
    let config = HerdrConfig::from_env(&pane_env(&socket_path, "w1:p8")).unwrap();
    let (predecessor, generation) =
        start_reporter(config, HerdrSessionRef::new(None, Some("s11".to_string())));
    predecessor.session_started(false, HerdrSessionRef::new(None, Some("s11".to_string())));
    wait_for_requests(&requests, 1).await;

    // The successor installs: the epoch moves past the predecessor.
    generation.store(2, std::sync::atomic::Ordering::Relaxed);
    let released_at = tokio::time::Instant::now();
    predecessor.release().await;
    let awaited = released_at.elapsed();
    assert!(
        awaited < Duration::from_secs(1),
        "a dropped release must ack promptly, took {awaited:?}"
    );
    let frames = requests.lock().unwrap().clone();
    assert_eq!(
        frames.len(),
        1,
        "a stale reporter released the successor's pane: {frames:?}"
    );
    server.abort();
}

/// The pane-socket fence decides by file type and owner: a bound
/// socket this process owns passes, a regular file and a symlink
/// (even one pointing at the legitimate socket) never do, and the
/// pure decision rejects a foreign owner (the `chown`-free mock: a
/// uid that is not ours).
#[cfg(unix)]
#[tokio::test]
async fn the_pane_socket_fence_decides_by_type_and_owner() {
    let socket_path = temp_socket("fence");
    let listener = tokio::net::UnixListener::bind(&socket_path).unwrap();
    let own_metadata = std::fs::symlink_metadata(&socket_path).unwrap();

    // The owner check is the process's own uid for a real socket
    // (the probe succeeds on this box — the cached Some carries it).
    let own_uid = effective_uid().expect("the uid probe succeeds in a writable temp dir");
    assert!(pane_socket_is_ownable(&own_metadata, own_uid));
    // A foreign owner never passes (the mocked metadata check).
    assert!(!pane_socket_is_ownable(&own_metadata, own_uid + 1));
    // A regular file is never a pane socket.
    let file_path = socket_path.with_extension("file");
    std::fs::write(&file_path, b"not a socket").unwrap();
    let file_metadata = std::fs::symlink_metadata(&file_path).unwrap();
    assert!(!pane_socket_is_ownable(&file_metadata, own_uid));
    // A symlink never passes — even one pointing at the legitimate
    // socket (lstat does not follow).
    let link_path = socket_path.with_extension("link");
    std::os::unix::fs::symlink(&socket_path, &link_path).unwrap();
    let link_metadata = std::fs::symlink_metadata(&link_path).unwrap();
    assert!(!pane_socket_is_ownable(&link_metadata, own_uid));
    // The fence end of it: the real socket passes, the file and the
    // symlink do not, and a missing target REFUSES (no connect is
    // ever attempted on it — the check-then-use window stays
    // closed; the cheap NotFound lstat re-checks on every send, so
    // reporting starts the moment the socket appears).
    assert_eq!(
        pane_socket_acceptable(socket_path.to_str().unwrap()).await,
        FenceVerdict::Accepted
    );
    assert_eq!(
        pane_socket_acceptable(file_path.to_str().unwrap()).await,
        FenceVerdict::Rejected
    );
    assert_eq!(
        pane_socket_acceptable(link_path.to_str().unwrap()).await,
        FenceVerdict::Rejected
    );
    assert_eq!(
        pane_socket_acceptable(socket_path.with_extension("absent").to_str().unwrap()).await,
        FenceVerdict::Rejected
    );
    drop(listener);
}

/// A reporter aimed at a non-socket target stays silent: the fence
/// drops the report before the connect, exactly like a missing
/// socket.
#[tokio::test]
async fn a_reporter_into_a_non_socket_target_stays_silent() {
    // A LIVE listener exists at the real path: the impostor the
    // reporter receives is a symlink pointing AT it. If the fence
    // ever followed the link (or accepted the impostor), the
    // server below would record the report — the assertion watches
    // a real, reachable sink, never a vacuous vector.
    let dir = temp_socket("not-a-socket");
    let real_socket = dir.with_extension("real.sock");
    let (requests, server) = fake_herdr(&real_socket);
    let impostor = dir.with_extension("impostor");
    std::os::unix::fs::symlink(&real_socket, &impostor).unwrap();

    let config = HerdrConfig::from_env(&pane_env(&impostor, "w1:p9")).unwrap();
    let (reporter, _generation) =
        start_reporter(config, HerdrSessionRef::new(None, Some("s12".to_string())));
    reporter.session_started(false, HerdrSessionRef::new(None, Some("s12".to_string())));
    tokio::time::sleep(Duration::from_millis(120)).await;
    let frames = requests.lock().unwrap().clone();
    assert!(
        frames.is_empty(),
        "a non-socket target produced reports: {frames:?}"
    );
    reporter.release().await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    let frames = requests.lock().unwrap().clone();
    assert!(
        frames.is_empty(),
        "a non-socket target produced a release: {frames:?}"
    );
    server.abort();
}

/// A uid probe that cannot create its file yields `None`, and the
/// fence treats `None` as reject (fail closed — the probe must never
/// fall back to uid 0, which would accept a root-owned socket).
#[cfg(unix)]
#[test]
fn a_failed_uid_probe_fails_closed() {
    assert!(probe_effective_uid(std::path::Path::new("/nonexistent-pa-herdr-probe-dir")).is_none());
    // The fence's `None` arm is its own `is_some_and` — a refused
    // uid never reaches the owner check at all.
}

/// A state whose send never reached the wire (the socket down) is
/// NOT recorded as published: the same state re-sends at the next
/// boundary once the socket exists. The old queue-time marking
/// deduped it away forever — this test fails on that shape.
#[tokio::test]
async fn a_state_is_re_sent_after_the_socket_comes_up() {
    let socket_path = temp_socket("late-boot");

    // A full turn happens with the socket MISSING: the fence
    // refuses every send (nothing ever reached the wire, and the
    // pending states were never marked published).
    let config = HerdrConfig::from_env(&pane_env(&socket_path, "w1:p10")).unwrap();
    let (reporter, _generation) =
        start_reporter(config, HerdrSessionRef::new(None, Some("s13".to_string())));
    reporter.session_started(false, HerdrSessionRef::new(None, Some("s13".to_string())));
    reporter.run_started();
    reporter.run_ended(None, false);

    // Herdr boots: the socket appears at exactly that path.
    let (requests, server) = fake_herdr(&socket_path);

    // The next turn re-sends the SAME states — and then blocks: an
    // error end produces `blocked`, a state the clean down-phase
    // turn can never deliver, and the frame the retry grace settles
    // is the RE-SENT `working` (the run start's working that never
    // reached the wire while the socket was down). The old
    // queue-time `last_state` marking deduped that working away
    // forever, so nothing but the grace's `blocked` would land. No
    // fixed sleep orders the phases: the reporter task is
    // sequential, so whether the down-phase's refused sends drained
    // before or after the listener bound, the assertion keys on the
    // observed `blocked` and its predecessor only.
    reporter.run_started();
    reporter.run_ended(Some("late provider failure".to_string()), false);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let states = states_of(&requests);
        if let Some(blocked_at) = states.iter().position(|state| state == "blocked") {
            assert!(
                blocked_at > 0 && states[blocked_at - 1] == "working",
                "the re-sent working never preceded the block: {states:?}"
            );
            let blocked = requests.lock().unwrap()[blocked_at].clone();
            assert_eq!(
                blocked["params"]["message"], "late provider failure",
                "the block carries the error: {states:?}"
            );
            server.abort();
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the re-sent turn never settled blocked: {states:?}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Concurrent seq minting never duplicates: the first-seed race's
/// loser must advance the shared counter like every other caller.
#[test]
fn concurrent_seq_mints_never_duplicate() {
    let all = std::sync::Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..8 {
            let all = &all;
            scope.spawn(move || {
                let mut mine = Vec::new();
                for _ in 0..50 {
                    mine.push(next_report_seq());
                }
                all.lock().unwrap().extend(mine);
            });
        }
    });
    let all = all.into_inner().unwrap();
    let distinct = all.iter().collect::<std::collections::HashSet<_>>().len();
    assert_eq!(distinct, all.len(), "duplicate seq minted: {all:?}");
}

#[tokio::test]
async fn a_dropped_reporter_stays_silent_without_releasing() {
    let socket_path = temp_socket("silent");
    let (requests, server) = fake_herdr(&socket_path);
    let config = HerdrConfig::from_env(&pane_env(&socket_path, "w1:p5")).unwrap();
    let (reporter, generation) = start_reporter(
        config.clone(),
        HerdrSessionRef::new(None, Some("s5".to_string())),
    );
    reporter.session_started(false, HerdrSessionRef::new(None, Some("s5".to_string())));
    wait_for_requests(&requests, 1).await;

    // A session replacement drops the old reporter: no release (the
    // pane is the successor's), and no further reports from it. The
    // frame guard is scoped: a live guard across the later waits
    // would self-deadlock the single-threaded test runtime's lock.
    drop(reporter);
    tokio::time::sleep(Duration::from_millis(80)).await;
    {
        let frames = requests.lock().unwrap();
        assert_eq!(frames.len(), 1, "no release, no reports after the drop");
        assert_eq!(frames[0]["method"], "pane.report_agent");
    }

    // A successor reporter in the same pane re-reports immediately
    // (its session_start) and its seq stays above the predecessor's.
    let successor = HerdrReporter::start(
        config,
        HerdrSessionRef::new(None, Some("s6".to_string())),
        generation.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1,
        std::sync::Arc::clone(&generation),
    );
    successor.session_started(false, HerdrSessionRef::new(None, Some("s6".to_string())));
    wait_for_requests(&requests, 2).await;
    let (predecessor_seq, successor_seq) = {
        let frames = requests.lock().unwrap();
        (
            frames[0]["params"]["seq"].as_u64().unwrap(),
            frames[1]["params"]["seq"].as_u64().unwrap(),
        )
    };
    assert!(
        successor_seq > predecessor_seq,
        "the successor's seq must stay above the predecessor's: {predecessor_seq} -> {successor_seq}"
    );
    drop(successor);
    server.abort();
}

#[test]
fn the_noop_reporter_is_inert() {
    let noop = HerdrReporter::default();
    assert!(!noop.enabled());
    // Every boundary call is a no-op (no task, no channel).
    noop.session_started(true, HerdrSessionRef::default());
    noop.run_started();
    noop.run_ended(None, false);
    noop.retry_started();
}
