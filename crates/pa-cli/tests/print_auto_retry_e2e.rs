// large_futures: stack-resident futures on hot paths by design.
// too_many_lines: style gate, not correctness.
#![allow(clippy::large_futures, clippy::too_many_lines)]

//! End-to-end verification of the headless `-p` print mode's provider
//! auto-retry: a loopback mock OpenAI-compatible provider (seeded through
//! `models.json`, no faux script) answers HTTP 429 (with `Retry-After`) and
//! 503 before the healthy 200, and the real binary must back off, re-issue
//! the turn, and print the answer with exit 0 — and give up cleanly when
//! the retries exhaust or `retry.enabled` is off.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

/// One scripted HTTP exchange the mock serves per request.
#[derive(Clone)]
enum MockStep {
    /// A failure status line with an optional `Retry-After` header.
    Failure {
        status: &'static str,
        retry_after: Option<&'static str>,
    },
    /// The healthy 200 SSE stream carrying the answer.
    Answer,
}

/// The loopback mock provider: one scripted step per accepted request,
/// then `500` for anything later (over-retrying surfaces as request
/// counts, not hangs).
struct MockProvider {
    url: String,
    requests: Arc<AtomicUsize>,
}

impl MockProvider {
    fn start(steps: Vec<MockStep>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock provider");
        let port = listener.local_addr().expect("local addr").port();
        let requests = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&requests);
        // Serve the scripted steps in order: the queue drains from the
        // front, so a failure scripted first answers the first request.
        let mut queued = steps;
        queued.reverse();
        let steps = Arc::new(Mutex::new(queued));
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let step = steps
                    .lock()
                    .expect("steps lock")
                    .pop()
                    .unwrap_or(MockStep::Failure {
                        status: "500 Internal Server Error",
                        retry_after: None,
                    });
                serve(stream, &step, &counter);
            }
        });
        Self {
            url: format!("http://127.0.0.1:{port}/v1"),
            requests,
        }
    }

    fn request_count(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }
}

/// Serve one request: read the request head and body, then answer with
/// the step's response and close the connection.
fn serve(mut stream: TcpStream, step: &MockStep, requests: &AtomicUsize) {
    let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        if let Some(rest) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            content_length = rest.trim().parse().unwrap_or(0);
        }
        if line == "\r\n" {
            break;
        }
    }
    if content_length > 0 {
        let mut body = vec![0u8; content_length];
        let _ = reader.read_exact(&mut body);
    }
    requests.fetch_add(1, Ordering::SeqCst);
    let response = match step {
        MockStep::Failure {
            status,
            retry_after,
        } => {
            let body = r#"{"error":{"message":"Provider returned error"}}"#;
            let retry_header = retry_after
                .map(|wait| format!("Retry-After: {wait}\r\n"))
                .unwrap_or_default();
            format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n{retry_header}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
        }
        MockStep::Answer => {
            let body = "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"model\":\"mock-1\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Recovered on the retry.\"}}]}\n\ndata: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"model\":\"mock-1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
        }
    };
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

/// The isolated home with the mock provider seeded in `models.json` and
/// the retry ladder clamped short in `settings.json`.
fn seeded_home(mock_url: &str, retry: &Value) -> tempfile::TempDir {
    let home = tempfile::TempDir::new().unwrap();
    let agent_dir = home.path().join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    let models = json!({
        "providers": {
            "prime-inference": {
                "api": "openai-completions",
                "baseUrl": mock_url,
                "apiKey": "sk-print-auto-retry",
                "models": [{
                    "id": "mock-1",
                    "name": "Mock 1",
                    "api": "openai-completions",
                    "contextWindow": 128_000,
                    "maxTokens": 4096
                }]
            }
        }
    });
    std::fs::write(agent_dir.join("models.json"), models.to_string()).unwrap();
    let settings = json!({ "retry": retry });
    std::fs::write(agent_dir.join("settings.json"), settings.to_string()).unwrap();
    home
}

/// Run the real binary in print mode against the seeded home.
fn run_print(home: &tempfile::TempDir, args: &[&str]) -> (String, String, i32) {
    let bin = env!("CARGO_BIN_EXE_prime-agent");
    let output = Command::new(bin)
        .args(args)
        .env("HOME", home.path())
        .env("PRIME_AGENT_CODING_AGENT_DIR", home.path().join("agent"))
        // An ambient daemon must not capture the run: the daemonless
        // print path (the one this file verifies) owns the turn.
        .env(
            "PRIME_AGENT_DAEMON_SOCKET",
            home.path().join("absent-daemon.sock"),
        )
        .env_remove("PRIME_AGENT_FAUX_SCRIPT")
        .env_remove("RLM_DEPTH")
        .env("RUST_LOG", "error")
        .current_dir(home.path())
        .output()
        .expect("binary present");
    (
        String::from_utf8_lossy(&output.stdout).to_string(),
        String::from_utf8_lossy(&output.stderr).to_string(),
        output.status.code().unwrap_or(-1),
    )
}

/// A single transient HTTP 429 (with `Retry-After: 0`) must not fail the
/// headless print run: the turn backs off and re-issues, the answer
/// prints, and the process exits 0.
#[test]
fn print_mode_retries_a_429_and_prints_the_answer() {
    let mock = MockProvider::start(vec![
        MockStep::Failure {
            status: "429 Too Many Requests",
            retry_after: Some("0"),
        },
        MockStep::Answer,
    ]);
    let home = seeded_home(
        &mock.url,
        &json!({ "enabled": true, "maxRetries": 3, "baseDelayMs": 25 }),
    );
    let (stdout, stderr, code) = run_print(&home, &["-p", "say something", "--model", "mock-1"]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(stdout, "Recovered on the retry.\n");
    assert_eq!(mock.request_count(), 2, "one failure, one retry");
}

/// Two consecutive 503s back off twice and the third attempt answers.
#[test]
fn print_mode_retries_transient_503s_and_prints_the_answer() {
    let mock = MockProvider::start(vec![
        MockStep::Failure {
            status: "503 Service Unavailable",
            retry_after: None,
        },
        MockStep::Failure {
            status: "503 Service Unavailable",
            retry_after: None,
        },
        MockStep::Answer,
    ]);
    let home = seeded_home(
        &mock.url,
        &json!({ "enabled": true, "maxRetries": 3, "baseDelayMs": 25 }),
    );
    let (stdout, stderr, code) = run_print(&home, &["-p", "say something", "--model", "mock-1"]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(stdout, "Recovered on the retry.\n");
    assert_eq!(mock.request_count(), 3, "two failures, one retry");
}

/// An exhausted retry ladder fails the run cleanly: exit 1, the final
/// provider error on stderr, and exactly `maxRetries + 1` requests.
#[test]
fn print_mode_exhausts_retries_and_exits_one() {
    let mock = MockProvider::start(vec![
        MockStep::Failure {
            status: "429 Too Many Requests",
            retry_after: Some("0"),
        },
        MockStep::Failure {
            status: "429 Too Many Requests",
            retry_after: Some("0"),
        },
        MockStep::Failure {
            status: "429 Too Many Requests",
            retry_after: Some("0"),
        },
    ]);
    let home = seeded_home(
        &mock.url,
        &json!({ "enabled": true, "maxRetries": 2, "baseDelayMs": 25 }),
    );
    let (stdout, stderr, code) = run_print(&home, &["-p", "say something", "--model", "mock-1"]);
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert!(stdout.is_empty(), "no answer on stdout: {stdout}");
    assert!(
        stderr.contains("429"),
        "the final provider error surfaces: {stderr}"
    );
    assert_eq!(
        mock.request_count(),
        3,
        "one attempt per retry plus the first"
    );
}

/// `retry.enabled: false` keeps the single-shot contract: one request,
/// the failure answers the run.
#[test]
fn print_mode_respects_disabled_auto_retry() {
    let mock = MockProvider::start(vec![
        MockStep::Failure {
            status: "429 Too Many Requests",
            retry_after: Some("0"),
        },
        MockStep::Answer,
    ]);
    let home = seeded_home(
        &mock.url,
        &json!({ "enabled": false, "maxRetries": 3, "baseDelayMs": 25 }),
    );
    let (stdout, stderr, code) = run_print(&home, &["-p", "say something", "--model", "mock-1"]);
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert!(stdout.is_empty(), "no answer on stdout: {stdout}");
    assert!(
        stderr.contains("429"),
        "the provider error surfaces: {stderr}"
    );
    assert_eq!(mock.request_count(), 1, "a disabled policy never re-issues");
}

/// json mode streams the retry episode in the TS wire vocabulary
/// (`auto_retry_start` / `auto_retry_end`) around the recovered answer.
#[test]
fn print_mode_json_streams_auto_retry_events() {
    let mock = MockProvider::start(vec![
        MockStep::Failure {
            status: "429 Too Many Requests",
            retry_after: Some("0"),
        },
        MockStep::Answer,
    ]);
    let home = seeded_home(
        &mock.url,
        &json!({ "enabled": true, "maxRetries": 3, "baseDelayMs": 25 }),
    );
    let (stdout, stderr, code) = run_print(
        &home,
        &["--mode", "json", "-p", "say something", "--model", "mock-1"],
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    let events: Vec<Value> = stdout
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()
        .expect("json lines");
    let start = events
        .iter()
        .find(|event| event["type"] == "auto_retry_start")
        .expect("the auto_retry_start event");
    assert_eq!(start["attempt"], 1);
    assert_eq!(start["maxAttempts"], 3);
    assert!(
        start["errorMessage"]
            .as_str()
            .unwrap_or_default()
            .contains("429"),
        "the retry start carries the provider error: {start}"
    );
    let end = events
        .iter()
        .find(|event| event["type"] == "auto_retry_end")
        .expect("the auto_retry_end event");
    assert_eq!(end["success"], true, "the episode recovered: {end}");
    let answer = events
        .iter()
        .find(|event| {
            event["type"] == "message_end"
                && event["message"]["role"] == "assistant"
                && event["message"]["stopReason"] == "stop"
        })
        .expect("the recovered answer row");
    assert_eq!(
        answer["message"]["content"][0]["text"],
        "Recovered on the retry."
    );
}

/// Exhausted json-mode retries emit `finalError` on `auto_retry_end` (matching
/// the daemon wire shape) without setting `aborted`.
#[test]
fn print_mode_json_exhausted_retry_emits_final_error() {
    let mock = MockProvider::start(vec![
        MockStep::Failure {
            status: "429 Too Many Requests",
            retry_after: Some("0"),
        },
        MockStep::Failure {
            status: "429 Too Many Requests",
            retry_after: Some("0"),
        },
        MockStep::Failure {
            status: "429 Too Many Requests",
            retry_after: Some("0"),
        },
    ]);
    let home = seeded_home(
        &mock.url,
        &json!({ "enabled": true, "maxRetries": 2, "baseDelayMs": 25 }),
    );
    let (stdout, stderr, code) = run_print(
        &home,
        &["--mode", "json", "-p", "say something", "--model", "mock-1"],
    );
    assert_eq!(
        code, 0,
        "stdout: {stdout}
stderr: {stderr}"
    );
    let events: Vec<Value> = stdout
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()
        .expect("json lines");
    let end = events
        .iter()
        .find(|event| event["type"] == "auto_retry_end")
        .expect("the auto_retry_end event");
    assert_eq!(end["success"], false, "expected failed retry end: {end}");
    assert_eq!(end["attempt"], 2, "expected final attempt count: {end}");
    assert!(
        end.get("aborted").is_none(),
        "exhausted retry must not set aborted: {end}"
    );
    assert!(
        end["finalError"]
            .as_str()
            .unwrap_or_default()
            .contains("429"),
        "exhausted auto_retry_end must carry finalError: {end}"
    );
}
