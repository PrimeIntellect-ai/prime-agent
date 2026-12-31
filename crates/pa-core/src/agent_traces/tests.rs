//! The `agent_traces` unit battery: the header validation, the scripted upload's
//! request + cursor + trace-log contract, the retry/rate gates, the parent-chain +
//! git-context resolution, the preview, the find walk, and the outbox entry hash.

use super::*;
use std::collections::VecDeque;
use std::future::Future;
use std::io::Write as _;
use std::pin::Pin;
use std::sync::Mutex;

/// One captured request (url, headers, body).
type CapturedRequest = (String, Vec<(String, String)>, String);

/// A scripted transport: one PUT slot at a time with its captured
/// request and scripted answer.
pub(super) struct ScriptedTraceHttp {
    requests: Mutex<Vec<CapturedRequest>>,
    answers: Mutex<VecDeque<Result<TraceHttpResponse, TraceHttpError>>>,
}

impl ScriptedTraceHttp {
    pub(super) fn new(answers: Vec<Result<TraceHttpResponse, TraceHttpError>>) -> Self {
        ScriptedTraceHttp {
            requests: Mutex::new(Vec::new()),
            answers: Mutex::new(answers.into_iter().collect()),
        }
    }

    fn last_request(&self) -> CapturedRequest {
        self.requests.lock().unwrap().last().cloned().unwrap()
    }

    pub(super) fn request_count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }
}

impl TraceHttp for ScriptedTraceHttp {
    fn put<'a>(
        &'a self,
        url: &'a str,
        headers: Vec<(String, String)>,
        body: String,
        _timeout_ms: u64,
        _cancel: Option<&'a TraceUploadCancel>,
    ) -> Pin<Box<dyn Future<Output = Result<TraceHttpResponse, TraceHttpError>> + Send + 'a>> {
        let url = url.to_string();
        let answer = self.answers.lock().unwrap().pop_front();
        self.requests.lock().unwrap().push((url, headers, body));
        Box::pin(async move { answer.expect("a scripted answer for the request") })
    }
}

pub(super) fn response(status: u16, body: &str) -> TraceHttpResponse {
    TraceHttpResponse {
        status,
        body: body.to_string(),
        retry_after: None,
    }
}

pub(super) struct Fixture {
    /// The temp dir stays alive for the fixture's life (the paths
    /// point into it); it is never read.
    _dir: tempfile::TempDir,
    pub(super) cwd: PathBuf,
    pub(super) agent_dir: PathBuf,
    pub(super) session_dir: PathBuf,
}

impl Fixture {
    pub(super) fn new() -> Self {
        let dir = tempfile::tempdir().expect("temp dir");
        let agent_dir = dir.path().join("agent");
        let session_dir = agent_dir.join("sessions");
        std::fs::create_dir_all(&session_dir).expect("dirs");
        Fixture {
            cwd: dir.path().to_path_buf(),
            agent_dir,
            session_dir,
            _dir: dir,
        }
    }

    pub(super) fn write_session(&self, name: &str, id: &str) -> PathBuf {
        let path = self.session_dir.join(name);
        std::fs::write(
            &path,
            format!(
                "{{\"type\":\"session\",\"id\":\"{id}\",\"timestamp\":\"2026-01-01T00:00:00.000Z\",\"cwd\":\"/w\",\"version\":3}}\n{{\"type\":\"message\",\"id\":\"m1\",\"parentId\":null,\"message\":{{\"role\":\"user\",\"content\":\"hi\",\"timestamp\":0}}}}\n"
            ),
        )
        .expect("session file");
        path
    }

    fn options<'a>(
        &'a self,
        http: &'a dyn TraceHttp,
        session_file: Option<&'a Path>,
    ) -> TraceUploadOptions<'a> {
        TraceUploadOptions {
            session_file,
            cwd: &self.cwd,
            agent_dir: &self.agent_dir,
            require_enabled: false,
            reload_config: false,
            base_url: None,
            http,
            request_timeout_ms: DEFAULT_REQUEST_TIMEOUT_MS,
            cancel: None,
            on_upload_delay: None,
        }
    }
}

/// The engine reads process env (the credential keys); the tests that
/// touch it serialize on one lock.
pub(super) fn env_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Clears the credential env vars under the lock and restores the prior
/// values (or absence) on drop — including on assertion panics.
pub(super) struct TraceEnvCredentials {
    saved: [(&'static str, Option<std::ffi::OsString>); 2],
}

pub(super) fn clear_trace_credentials() -> TraceEnvCredentials {
    let saved = [
        (
            "PRIME_AGENT_TRACES_API_KEY",
            std::env::var_os("PRIME_AGENT_TRACES_API_KEY"),
        ),
        ("PRIME_API_KEY", std::env::var_os("PRIME_API_KEY")),
    ];
    std::env::remove_var("PRIME_AGENT_TRACES_API_KEY");
    std::env::remove_var("PRIME_API_KEY");
    TraceEnvCredentials { saved }
}

impl Drop for TraceEnvCredentials {
    fn drop(&mut self) {
        for (name, value) in &self.saved {
            match value {
                Some(value) => std::env::set_var(name, value),
                None => std::env::remove_var(name),
            }
        }
    }
}

#[test]
fn the_header_validation_matches_ts() {
    let fixture = Fixture::new();
    let good = fixture.write_session("good.jsonl", "s1");
    assert!(read_trace_session_header(&good).is_some());
    // A message first line is not a session header.
    let bad = fixture.session_dir.join("bad.jsonl");
    std::fs::write(
        &bad,
        "{\"type\":\"message\",\"id\":\"m\",\"timestamp\":\"t\",\"cwd\":\"/w\"}\n",
    )
    .expect("bad file");
    assert!(read_trace_session_header(&bad).is_none());
    // A blank first line has no header.
    let blank = fixture.session_dir.join("blank.jsonl");
    std::fs::write(&blank, "   \n").expect("blank file");
    assert!(read_trace_session_header(&blank).is_none());
}

#[tokio::test]
// The env lock is held across awaits by design (env must stay stable).
#[allow(clippy::await_holding_lock)]
async fn the_upload_sends_the_ts_request_and_records_the_cursor() {
    let _env = env_lock();
    let _credentials = clear_trace_credentials();
    let fixture = Fixture::new();
    let session = fixture.write_session("s.jsonl", "sid-1");
    std::env::set_var("PRIME_AGENT_TRACES_API_KEY", "trace-key");
    let http = ScriptedTraceHttp::new(vec![Ok(response(
        200,
        r#"{"session_id":"sid-1","trace_id":"tid","bytes_stored":42,"key":"k"}"#,
    ))]);
    let result = upload_trace_file(&fixture.options(&http, Some(&session))).await;
    assert_eq!(
        result,
        TraceUploadResult::Uploaded {
            session_id: "sid-1".to_string(),
            trace_id: "tid".to_string(),
            bytes_stored: 42,
            key: Some("k".to_string()),
        }
    );
    let (url, headers, body) = http.last_request();
    assert_eq!(
        url,
        "https://api.primeintellect.ai/api/v1/agent-traces/sessions/sid-1"
    );
    let header = |name: &str| {
        headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
            .unwrap()
    };
    assert_eq!(header("Authorization"), "Bearer trace-key");
    assert_eq!(header("Content-Type"), "application/x-ndjson");
    assert_eq!(header("Accept"), "application/json");
    assert_eq!(header("X-Trace-Id"), "sid-1");
    assert_eq!(header("X-Cwd"), "/w");
    assert!(header("X-Agent-Version").contains('.'));
    assert!(body.contains("\"role\":\"user\""));
    let signature = TraceUploadSignature::of(&session).expect("signature");
    let recorded = read_agent_trace_outbox_entry(&fixture.agent_dir, &session);
    assert!(signature_equals(recorded, signature));
    let log = std::fs::read_to_string(agent_traces_log_path(&fixture.agent_dir)).expect("log");
    assert!(log.contains("uploaded session sid-1 (42 bytes)"), "{log}");
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn the_upload_ends_with_the_sessions_own_request_ledger() {
    let _env = env_lock();
    let _credentials = clear_trace_credentials();
    std::env::set_var("PRIME_AGENT_TRACES_API_KEY", "trace-key");
    let fixture = Fixture::new();
    let session = fixture.write_session("sid.jsonl", "sid");
    let file = std::fs::read_to_string(&session).unwrap();
    let http = ScriptedTraceHttp::new((0..3).map(|_| Ok(response(200, "{}"))).collect());
    let mut options = fixture.options(&http, Some(&session));

    // Another session's events beside the file are not this session's.
    let foreign = concat!(
        r#"{"type":"request_started","request_id":"r0","session_id":"other"}"#,
        "\n",
        r#"{"type":"request_finished","request_id":"r0"}"#,
        "\n",
    );
    std::fs::write(fixture.session_dir.join("semantic-edges.jsonl"), foreign).unwrap();
    upload_trace_file(&options).await;
    assert_eq!(http.last_request().2, file);

    // The session's own go out as written, one of a type this build does not
    // know included, and an uncommitted append stays home.
    let ledger = fixture
        .agent_dir
        .join("session-artifacts/sid/semantic-edges.jsonl");
    std::fs::create_dir_all(ledger.parent().unwrap()).unwrap();
    let started = r#"{"type":"request_started","request_id":"r1","session_id":"sid"}"#;
    let unknown = r#"{"type":"from_a_newer_build","request_id":"r1","detail":[1, 2]}"#;
    let ledger_text = format!("{started}\n{foreign}{unknown}\n{started}");
    std::fs::write(&ledger, ledger_text).unwrap();
    crate::settings::SettingsManager::create(&fixture.cwd, &fixture.agent_dir)
        .set_agent_traces_enabled(true)
        .expect("the opt-in write");
    // The session file did not change; its ledger did.
    options.require_enabled = true;
    let result = upload_trace_file(&options).await;
    assert!(
        matches!(result, TraceUploadResult::Uploaded { .. }),
        "{result:?}"
    );
    assert_eq!(
        http.last_request().2,
        format!(
            "{file}{{\"type\":\"semantic_edges\",\"session_id\":\"sid\",\"events\":[{started},{unknown}]}}\n"
        )
    );
    assert_eq!(
        upload_trace_file(&options).await,
        TraceUploadResult::Unchanged
    );
}

#[tokio::test]
async fn the_ledger_line_follows_a_whole_row_and_never_a_torn_one() {
    let fixture = Fixture::new();
    let session = fixture.write_session("sid.jsonl", "sid");
    let event = r#"{"type":"session_registered","session_id":"sid"}"#;
    std::fs::write(
        fixture.session_dir.join("semantic-edges.jsonl"),
        format!("{event}\n"),
    )
    .unwrap();
    let line = format!(r#"{{"type":"semantic_edges","session_id":"sid","events":[{event}]}}"#);
    for (body, kept) in [
        ("{\"a\":1}\n", "{\"a\":1}\n"),
        ("{\"a\":1}\n{\"b\":2}", "{\"a\":1}\n{\"b\":2}\n"),
        ("{\"a\":1}\n{\"b\":", "{\"a\":1}\n"),
    ] {
        let mut uploaded = body.to_string();
        append_session_ledger(&mut uploaded, &session, "sid")
            .await
            .unwrap();
        assert_eq!(uploaded, format!("{kept}{line}\n"));
    }
}

#[test]
fn a_cursor_from_before_ledgers_were_uploaded_still_covers_its_file() {
    let current = TraceUploadSignature {
        size: 5,
        mtime_ms: 7,
        ledger_bytes: Some(9),
    };
    let recorded = |size, ledger_bytes| {
        Some(TraceUploadSignature {
            size,
            ledger_bytes,
            ..current
        })
    };
    assert!(signature_equals(recorded(5, None), current));
    assert!(!signature_equals(recorded(6, None), current));
    assert!(!signature_equals(recorded(5, Some(8)), current));
}

#[tokio::test]
async fn the_disabled_requirement_gate_matches_ts() {
    let fixture = Fixture::new();
    let session = fixture.write_session("s.jsonl", "sid");
    // Sharing defaults ON, so the disabled gate needs an explicit
    // opt-out on disk; `reload_config` re-reads it before the gate.
    let mut settings = crate::settings::SettingsManager::create(&fixture.cwd, &fixture.agent_dir);
    settings
        .set_agent_traces_enabled(false)
        .expect("the opt-out write");
    let http = ScriptedTraceHttp::new(vec![]);
    let mut options = fixture.options(&http, Some(&session));
    options.require_enabled = true;
    options.reload_config = true;
    let result = upload_trace_file(&options).await;
    assert_eq!(result, TraceUploadResult::Disabled);
}

#[tokio::test]
// The env lock is held across awaits by design (env must stay stable).
#[allow(clippy::await_holding_lock)]
async fn a_missing_credential_short_circuits_the_request() {
    let _env = env_lock();
    let _credentials = clear_trace_credentials();
    let fixture = Fixture::new();
    let session = fixture.write_session("s.jsonl", "sid");
    let http = ScriptedTraceHttp::new(vec![]);
    let result = upload_trace_file(&fixture.options(&http, Some(&session))).await;
    assert_eq!(result, TraceUploadResult::MissingCredentials);
}

#[tokio::test]
// The env lock is held across awaits by design (env must stay stable).
#[allow(clippy::await_holding_lock)]
async fn an_oversize_session_reports_the_limit() {
    let _env = env_lock();
    let _credentials = clear_trace_credentials();
    std::env::set_var("PRIME_AGENT_TRACES_API_KEY", "trace-key");
    let fixture = Fixture::new();
    let session = fixture.session_dir.join("big.jsonl");
    let mut file = std::fs::File::create(&session).expect("big file");
    writeln!(
        file,
        "{{\"type\":\"session\",\"id\":\"big\",\"timestamp\":\"t\",\"cwd\":\"/w\"}}"
    )
    .expect("header");
    drop(file);
    std::fs::File::options()
        .append(true)
        .open(&session)
        .expect("reopen")
        .set_len(MAX_TRACE_BYTES + 1)
        .expect("sparse size");
    let http = ScriptedTraceHttp::new(vec![]);
    let result = upload_trace_file(&fixture.options(&http, Some(&session))).await;
    assert_eq!(
        result,
        TraceUploadResult::TooLarge {
            size: MAX_TRACE_BYTES + 1,
            max_bytes: MAX_TRACE_BYTES,
        }
    );
}

#[tokio::test]
// The env lock is held across awaits by design (env must stay stable).
#[allow(clippy::await_holding_lock)]
async fn an_error_response_carries_the_status_and_message() {
    let _env = env_lock();
    let _credentials = clear_trace_credentials();
    std::env::set_var("PRIME_AGENT_TRACES_API_KEY", "trace-key");
    let fixture = Fixture::new();
    let session = fixture.write_session("s.jsonl", "sid");
    let http = ScriptedTraceHttp::new(vec![Ok(response(404, r#"{"error":{"message":"nope"}}"#))]);
    let result = upload_trace_file(&fixture.options(&http, Some(&session))).await;
    assert_eq!(
        result,
        TraceUploadResult::Failed {
            status_code: Some(404),
            message: "nope".to_string(),
            retry_after_ms: None,
        }
    );
}

#[tokio::test]
// The env lock is held across awaits by design (env must stay stable).
#[allow(clippy::await_holding_lock)]
async fn the_retriable_statuses_back_off_and_503_honors_retry_after() {
    let _env = env_lock();
    let _credentials = clear_trace_credentials();
    std::env::set_var("PRIME_AGENT_TRACES_API_KEY", "trace-key");
    let fixture = Fixture::new();
    let session = fixture.write_session("s.jsonl", "sid");
    let http = ScriptedTraceHttp::new(vec![
        Ok(TraceHttpResponse {
            status: 503,
            body: String::new(),
            retry_after: Some("1".to_string()),
        }),
        Ok(response(
            200,
            r#"{"session_id":"sid","trace_id":"sid","bytes_stored":1}"#,
        )),
    ]);
    let delays = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let observed = delays.clone();
    let mut options = fixture.options(&http, Some(&session));
    options.on_upload_delay = Some(Arc::new(move |delay| {
        if let TraceUploadDelay::RetryBackoff(ms) = delay {
            observed.fetch_max(ms, Ordering::SeqCst);
        }
    }));
    let result = upload_trace_file(&options).await;
    assert!(matches!(result, TraceUploadResult::Uploaded { .. }));
    // The Retry-After second won over the exponential backoff.
    assert_eq!(delays.load(Ordering::SeqCst), 1000);
}

#[tokio::test]
// The env lock is held across awaits by design (env must stay stable).
#[allow(clippy::await_holding_lock)]
async fn the_outbox_cursor_makes_an_enabled_upload_unchanged() {
    let _env = env_lock();
    let _credentials = clear_trace_credentials();
    std::env::set_var("PRIME_AGENT_TRACES_API_KEY", "trace-key");
    let fixture = Fixture::new();
    let session = fixture.write_session("s.jsonl", "sid");
    // The sharing flag gates the run before the cursor: an enabled
    // setting reaches the unchanged check.
    let mut settings = crate::settings::SettingsManager::create(&fixture.cwd, &fixture.agent_dir);
    settings
        .set_agent_traces_enabled(true)
        .expect("the enable write");
    let signature = TraceUploadSignature::of(&session).expect("signature");
    record_agent_trace_outbox_upload(&fixture.agent_dir, &session, signature)
        .expect("cursor write");
    let http = ScriptedTraceHttp::new(vec![]);
    let mut options = fixture.options(&http, Some(&session));
    options.require_enabled = true;
    let result = upload_trace_file(&options).await;
    assert_eq!(result, TraceUploadResult::Unchanged);
}

#[tokio::test]
async fn the_parent_chain_resolves_the_trace_id() {
    let fixture = Fixture::new();
    let parent = fixture.write_session("parent.jsonl", "root-id");
    let child = fixture.session_dir.join("child.jsonl");
    std::fs::write(
        &child,
        format!(
            "{{\"type\":\"session\",\"id\":\"child-id\",\"timestamp\":\"2026-01-01T00:00:00.000Z\",\"cwd\":\"/w\",\"parentSession\":\"{}\",\"version\":3}}\n",
            parent.display()
        ),
    )
    .expect("child file");
    let header = read_trace_session_header(&child).expect("header");
    let (trace_id, parent_session_id) = resolve_trace_context(&child, &header);
    assert_eq!(trace_id, "root-id");
    assert_eq!(parent_session_id.as_deref(), Some("root-id"));
}

#[tokio::test]
async fn the_active_git_context_walks_leaf_to_root() {
    let fixture = Fixture::new();
    let session = fixture.session_dir.join("s.jsonl");
    std::fs::write(
        &session,
        concat!(
            "{\"type\":\"session\",\"id\":\"s\",\"timestamp\":\"t\",\"cwd\":\"/w\"}\n",
            "{\"type\":\"message\",\"id\":\"m1\",\"parentId\":null,\"message\":{\"role\":\"user\",\"content\":\"hi\",\"timestamp\":0}}\n",
            "{\"type\":\"git_state\",\"id\":\"g1\",\"parentId\":\"m1\",\"git\":{\"repoUrl\":\"https://example/repo\",\"commit\":\"abc\"}}\n",
            "{\"type\":\"message\",\"id\":\"m2\",\"parentId\":\"g1\",\"message\":{\"role\":\"user\",\"content\":\"go\",\"timestamp\":1}}\n",
        ),
    )
    .expect("session file");
    let body = std::fs::read_to_string(&session).expect("body");
    let header = read_trace_session_header(&session).expect("header");
    assert_eq!(
        active_git_context(&body, &header),
        (
            Some("https://example/repo".to_string()),
            Some("abc".to_string())
        )
    );
}

#[test]
fn the_content_preview_splits_head_and_tail() {
    let body = "0123456789abcdef".repeat(4);
    // The marker takes 33 chars of the window; the remaining 6 split
    // into the head and tail halves.
    let (content, truncated) = trace_content_preview(&body, 33 + 6);
    assert!(truncated);
    let parts: Vec<&str> = content.split("... middle of trace omitted ...").collect();
    assert_eq!(parts.len(), 2);
    // The marker's newlines stay with their sides after the split.
    assert_eq!(parts[0].trim_end(), "012");
    assert_eq!(parts[1].trim_start(), "def");
    let (whole, truncated) = trace_content_preview("short", 10);
    assert_eq!(whole, "short");
    assert!(!truncated);
}

#[tokio::test]
async fn the_preview_reports_the_ts_fields() {
    let fixture = Fixture::new();
    let session = fixture.write_session("s.jsonl", "sid-1");
    match preview_trace_file(Some(&session), Some("https://api.example/"), None).await {
        TracePreviewResult::Ready(data) => {
            let (session_id, trace_id, endpoint, uploadable, truncated) = (
                data.session_id,
                data.trace_id,
                data.endpoint,
                data.uploadable,
                data.truncated,
            );
            assert_eq!(session_id, "sid-1");
            assert_eq!(trace_id, "sid-1");
            assert_eq!(
                endpoint,
                "https://api.example/api/v1/agent-traces/sessions/sid-1"
            );
            assert!(uploadable);
            assert!(!truncated);
        }
        other => panic!("expected a ready preview, got {other:?}"),
    }
    assert_eq!(
        preview_trace_file(None, None, None).await,
        TracePreviewResult::NoSessionFile
    );
}

#[tokio::test]
async fn the_find_walks_both_roots_for_headered_jsonl() {
    let fixture = Fixture::new();
    let session = fixture.write_session("s.jsonl", "sid");
    std::fs::create_dir_all(session_artifacts_root(&fixture.session_dir)).expect("artifacts dir");
    std::fs::write(
        session_artifacts_root(&fixture.session_dir).join("notes.txt"),
        "not a session",
    )
    .expect("notes");
    let files = find_trace_files(&fixture.session_dir);
    assert_eq!(files, vec![session]);
}

#[test]
fn the_retry_after_parsing_covers_seconds_and_dates() {
    assert_eq!(retry_after_delay(Some("2"), MAX_TIMER_DELAY_MS), Some(2000));
    assert_eq!(retry_after_delay(Some(""), MAX_TIMER_DELAY_MS), None);
    assert_eq!(retry_after_delay(None, MAX_TIMER_DELAY_MS), None);
    let past = format_http_date(1000);
    assert_eq!(retry_after_delay(Some(&past), MAX_TIMER_DELAY_MS), Some(0));
    let future_ms = now_ms() + 5000;
    let future = format_http_date(future_ms);
    let parsed = retry_after_delay(Some(&future), MAX_TIMER_DELAY_MS).expect("future");
    assert!((4000..=5000).contains(&parsed), "{parsed}");
}

fn format_http_date(ms: u64) -> String {
    let days = ms / 86_400_000;
    let time_ms = ms % 86_400_000;
    let (hour, minute, second) = (
        time_ms / 3_600_000,
        (time_ms % 3_600_000) / 60_000,
        (time_ms % 60_000) / 1000,
    );
    let z = days as i64 + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    let names = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let weekday = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"][((days + 4) % 7) as usize];
    format!(
        "{weekday}, {d:02} {} {y} {hour:02}:{minute:02}:{second:02} GMT",
        names[(m - 1) as usize]
    )
}

#[tokio::test]
// The env lock is held across awaits by design (env must stay stable).
#[allow(clippy::await_holding_lock)]
async fn the_upload_all_sweeps_with_the_gate_and_tallies() {
    let _env = env_lock();
    let _credentials = clear_trace_credentials();
    std::env::set_var("PRIME_AGENT_TRACES_API_KEY", "trace-key");
    let fixture = Fixture::new();
    fixture.write_session("a.jsonl", "sid-a");
    let http = ScriptedTraceHttp::new(vec![Ok(response(
        200,
        r#"{"session_id":"sid-a","bytes_stored":10}"#,
    ))]);
    let (progress_tx, mut progress_rx) =
        tokio::sync::mpsc::unbounded_channel::<TraceUploadAllProgress>();
    let options = TraceUploadAllOptions {
        session_dir: Some(&fixture.session_dir),
        cwd: &fixture.cwd,
        agent_dir: &fixture.agent_dir,
        require_enabled: false,
        reload_config: false,
        base_url: None,
        http: &http,
        request_timeout_ms: DEFAULT_REQUEST_TIMEOUT_MS,
        cancel: None,
        on_upload_delay: None,
        // One file keeps the platform rate gate out of the test's wall clock.
        concurrency: Some(1),
        progress: Some(progress_tx),
    };
    let result = upload_all_traces(&options).await;
    assert_eq!(result.total, 1);
    assert_eq!(result.uploaded, 1);
    assert_eq!(result.failed, 0);
    assert_eq!(result.skipped, 0);
    assert_eq!(result.bytes_stored, 10);
    assert_eq!(result.results.len(), 1);
    let mut notes = Vec::new();
    while let Ok(note) = progress_rx.try_recv() {
        notes.push((note.completed, note.total));
    }
    assert_eq!(
        notes,
        vec![(0, 1), (1, 1)],
        "the progress reports completion in file order"
    );
}

#[tokio::test(start_paused = true)]
// The env lock is held across awaits by design (env must stay stable).
#[allow(clippy::await_holding_lock)]
async fn the_rate_gate_reports_the_wait_and_serializes() {
    let _env = env_lock();
    let _credentials = clear_trace_credentials();
    std::env::set_var("PRIME_AGENT_TRACES_API_KEY", "trace-key");
    let fixture = Fixture::new();
    let http = ScriptedTraceHttp::new(vec![]);
    let gate = TraceRequestGate::new();
    let delays = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let observed = delays.clone();
    let options = TraceUploadOptions {
        session_file: None,
        cwd: &fixture.cwd,
        agent_dir: &fixture.agent_dir,
        require_enabled: false,
        reload_config: false,
        base_url: None,
        http: &http,
        request_timeout_ms: DEFAULT_REQUEST_TIMEOUT_MS,
        cancel: None,
        on_upload_delay: Some(Arc::new(move |delay| {
            if let TraceUploadDelay::RateLimit(ms) = delay {
                observed.fetch_max(ms, Ordering::SeqCst);
            }
        })),
    };
    // The first slot arms the interval; the second waits it out.
    gate.before_request(options.cancel, options.on_upload_delay.as_ref())
        .await
        .expect("the first slot");
    gate.before_request(None, options.on_upload_delay.as_ref())
        .await
        .expect("the second slot");
    assert!(delays.load(Ordering::SeqCst) >= TRACE_UPLOAD_ALL_MIN_REQUEST_INTERVAL_MS - 1000);
}

#[tokio::test]
// The env lock is held across awaits by design (env must stay stable).
#[allow(clippy::await_holding_lock)]
async fn the_cancel_stops_the_sweep_between_files() {
    let _env = env_lock();
    let _credentials = clear_trace_credentials();
    std::env::set_var("PRIME_AGENT_TRACES_API_KEY", "trace-key");
    let fixture = Fixture::new();
    fixture.write_session("a.jsonl", "sid-a");
    fixture.write_session("b.jsonl", "sid-b");
    let http = ScriptedTraceHttp::new(vec![]);
    let cancel = TraceUploadCancel::new();
    cancel.cancel();
    let options = TraceUploadAllOptions {
        session_dir: Some(&fixture.session_dir),
        cwd: &fixture.cwd,
        agent_dir: &fixture.agent_dir,
        require_enabled: false,
        reload_config: false,
        base_url: None,
        http: &http,
        request_timeout_ms: DEFAULT_REQUEST_TIMEOUT_MS,
        cancel: Some(&cancel),
        on_upload_delay: None,
        concurrency: Some(2),
        progress: None,
    };
    let result = upload_all_traces(&options).await;
    assert_eq!(result.total, 2);
    assert_eq!(result.uploaded, 0);
    assert_eq!(result.skipped, 2);
}

#[test]
fn the_uri_component_encoding_matches_javascript() {
    assert_eq!(encode_uri_component("abc-123_._~*'()!"), "abc-123_._~*'()!");
    assert_eq!(encode_uri_component("a/b"), "a%2Fb");
    assert_eq!(encode_uri_component("sp ace"), "sp%20ace");
    assert_eq!(encode_uri_component("ü"), "%C3%BC");
}

#[test]
fn the_outbox_entry_path_is_the_path_hash() {
    let fixture = Fixture::new();
    let session = fixture.session_dir.join("s.jsonl");
    let path = agent_trace_outbox_entry_path(&fixture.agent_dir, &session);
    assert_eq!(path.extension().and_then(|ext| ext.to_str()), Some("json"));
    assert_eq!(path.file_stem().unwrap().len(), 32);
    assert_eq!(
        agent_trace_outbox_entry_path(&fixture.agent_dir, &session),
        path
    );
    assert_ne!(
        agent_trace_outbox_entry_path(&fixture.agent_dir, &fixture.session_dir.join("t.jsonl")),
        path
    );
}

#[tokio::test(start_paused = true)]
async fn consent_revoked_during_backoff_prevents_the_next_request() {
    let fixture = Fixture::new();
    let mut settings = crate::settings::SettingsManager::create(&fixture.cwd, &fixture.agent_dir);
    settings.set_agent_traces_enabled(true).unwrap();
    let http = ScriptedTraceHttp::new(vec![Ok(response(500, "synthetic failure"))]);
    let cwd = fixture.cwd.clone();
    let agent_dir = fixture.agent_dir.clone();
    let mut options = fixture.options(&http, None);
    options.require_enabled = true;
    options.on_upload_delay = Some(Arc::new(move |_| {
        let mut settings = crate::settings::SettingsManager::create(&cwd, &agent_dir);
        settings.set_agent_traces_enabled(false).unwrap();
    }));
    let result = super::upload::fetch_with_retry(
        &options,
        "http://synthetic.invalid",
        vec![],
        String::new(),
        None,
    )
    .await;
    assert_eq!(result, Err(TraceHttpError::Cancelled));
    assert_eq!(http.requests.lock().unwrap().len(), 1);
}
