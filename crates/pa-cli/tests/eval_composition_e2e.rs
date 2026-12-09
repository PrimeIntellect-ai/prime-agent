#![allow(
    clippy::large_futures,
    clippy::too_many_lines,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss
)]

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{json, Value};

fn isolated_home() -> tempfile::TempDir {
    tempfile::TempDir::new().unwrap()
}

fn run(home: &Path, args: &[&str], script: &Value) -> (String, String, i32) {
    let bin = env!("CARGO_BIN_EXE_prime-agent");
    let output = Command::new(bin)
        .args(args)
        .env("HOME", home)
        .env("PRIME_AGENT_FAUX_SCRIPT", script.to_string())
        .env_remove("PRIME_AGENT_CODING_AGENT_DIR")
        .env_remove("PRIME_AGENT_SESSION_DIR")
        .env_remove("PRIME_AGENT_CODING_AGENT_SESSION_DIR")
        .env_remove("PRIME_AGENT_DAEMON_SOCKET")
        .env_remove("PRIME_API_KEY")
        .current_dir(home)
        .output()
        .expect("binary present");
    (
        String::from_utf8_lossy(&output.stdout).to_string(),
        String::from_utf8_lossy(&output.stderr).to_string(),
        output.status.code().unwrap_or(-1),
    )
}

#[cfg(unix)]
fn make_executable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let mut permissions = std::fs::metadata(path).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(path, permissions).unwrap();
}

fn pass_on_second_consult_verifier(home: &Path) -> PathBuf {
    let script = home.join("verify.sh");
    let counter = home.join("verify-count").display().to_string();
    std::fs::write(
        &script,
        format!(
            "#!/usr/bin/env bash\n\
             n=$(cat \"{counter}\" 2>/dev/null || echo 0)\n\
             echo $((n+1)) > \"{counter}\"\n\
             if [ \"$n\" -ge 1 ]; then\n\
               echo \"solution verified\"\n\
               exit 0\n\
             fi\n\
             echo \"solution.txt missing\" >&2\n\
             exit 1\n"
        ),
    )
    .unwrap();
    #[cfg(unix)]
    make_executable(&script);
    script
}

fn always_failing_verifier(home: &Path) -> PathBuf {
    let script = home.join("verify-fail.sh");
    std::fs::write(
        &script,
        "#!/usr/bin/env bash\n\
         echo \"solution.txt missing\" >&2\n\
         exit 1\n",
    )
    .unwrap();
    #[cfg(unix)]
    make_executable(&script);
    script
}

fn session_files(home: &Path) -> Vec<PathBuf> {
    let dir = home.join(".prime/agent/sessions");
    let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| path.extension().and_then(|e| e.to_str()) == Some("jsonl"))
                .collect()
        })
        .unwrap_or_default();
    files.sort();
    files
}

fn read_entries(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn text_of(message: &Value) -> String {
    match &message["content"] {
        Value::String(text) => text.clone(),
        content => content
            .as_array()
            .and_then(|blocks| blocks.first())
            .and_then(|block| block.get("text"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
    }
}

fn parse_events(stdout: &str) -> Vec<Value> {
    stdout
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("stdout line parses as json"))
        .collect()
}

#[test]
fn verifier_gate_pass_stops_the_run_with_structured_events_in_run() {
    let home = isolated_home();
    let verifier = pass_on_second_consult_verifier(home.path());
    let script = json!({ "responses": ["first attempt", "fixed it"] });
    let (stdout, stderr, code) = run(
        home.path(),
        &[
            "--mode",
            "json",
            "-p",
            "build the feature",
            "--autonomous",
            "--autonomous-gate",
            verifier.to_str().unwrap(),
        ],
        &script,
    );
    assert_eq!(code, 0, "stderr: {stderr}\nstdout: {stdout}");
    let events = parse_events(&stdout);

    assert_eq!(events[0]["type"], "session");
    assert_eq!(events[0]["version"], 3);

    let assistant_texts: Vec<String> = events
        .iter()
        .filter(|event| event["type"] == "message_end" && event["message"]["role"] == "assistant")
        .map(|event| text_of(&event["message"]))
        .collect();
    assert_eq!(
        assistant_texts,
        vec!["first attempt".to_string(), "fixed it".to_string()],
        "events: {events:?}"
    );

    let continuations: Vec<&Value> = events
        .iter()
        .filter(|event| {
            event["type"] == "message_end"
                && event["message"]["role"] == "user"
                && text_of(&event["message"]).starts_with("[autonomous-continuation: gate-failed]")
        })
        .collect();
    assert_eq!(continuations.len(), 1, "events: {events:?}");
    let continuation = text_of(&continuations[0]["message"]);
    assert!(
        continuation.contains("Autonomous quality gate failed (attempt 1/3)"),
        "continuation: {continuation}"
    );
    assert!(
        continuation.contains("exited with code 1"),
        "continuation: {continuation}"
    );
    assert!(
        continuation.contains("solution.txt missing"),
        "verifier output surfaced: {continuation}"
    );

    assert!(
        !events
            .iter()
            .any(|event| { event["message"]["customType"] == "autonomous_status" }),
        "events: {events:?}"
    );
    let agent_ends = events
        .iter()
        .filter(|event| event["type"] == "agent_end")
        .count();
    assert_eq!(agent_ends, 1, "one run for the whole loop: {events:?}");
    assert_eq!(events.last().unwrap()["type"], "agent_end");
    let continuation_index = events
        .iter()
        .position(|event| {
            event["type"] == "message_end"
                && event["message"]["role"] == "user"
                && text_of(&event["message"]).starts_with("[autonomous-continuation: gate-failed]")
        })
        .expect("the continuation's wire pair");
    let preceding: Vec<&str> = events[..continuation_index]
        .iter()
        .filter_map(|event| event.get("type").and_then(Value::as_str))
        .collect();
    assert_eq!(
        preceding.iter().rev().take(3).copied().collect::<Vec<_>>(),
        vec!["message_start", "turn_start", "turn_end"],
        "turn_end -> turn_start -> the continuation row, events: {events:?}"
    );

    let files = session_files(home.path());
    assert_eq!(files.len(), 1, "one session file, got {files:?}");
    let entries = read_entries(&files[0]);
    let durable_continuations: Vec<&Value> = entries
        .iter()
        .filter(|entry| {
            entry["type"] == "message"
                && entry["message"]["role"] == "user"
                && text_of(&entry["message"]).starts_with("[autonomous-continuation: gate-failed]")
        })
        .collect();
    assert_eq!(durable_continuations.len(), 1, "entries: {entries:?}");
    assert!(
        !entries
            .iter()
            .any(|entry| entry["type"] == "custom_message"
                && entry["customType"] == "autonomous_status"),
        "entries: {entries:?}"
    );
}

#[test]
fn verifier_gate_failure_exhausts_retries_and_exits_one() {
    let home = isolated_home();
    let verifier = always_failing_verifier(home.path());
    let script = json!({ "responses": ["attempt one", "attempt two"] });
    let (stdout, stderr, code) = run(
        home.path(),
        &[
            "--mode",
            "json",
            "-p",
            "build the feature",
            "--autonomous",
            "--autonomous-gate",
            verifier.to_str().unwrap(),
            "--autonomous-gate-retries",
            "1",
        ],
        &script,
    );
    assert_eq!(code, 1, "stderr: {stderr}\nstdout: {stdout}");
    assert!(
        stderr.starts_with(
            "Autonomous quality gate still failing after attempt 2/1: exited with code 1"
        ),
        "stderr: {stderr}"
    );
    assert!(
        stdout
            .lines()
            .all(|line| { serde_json::from_str::<Value>(line).is_ok() }),
        "stdout is all json events: {stdout}"
    );
    let events = parse_events(&stdout);
    assert!(
        !events
            .iter()
            .any(|event| event["message"]["customType"] == "autonomous_status"),
        "events: {events:?}"
    );
    let files = session_files(home.path());
    let entries = read_entries(&files[0]);
    assert!(
        !entries
            .iter()
            .any(|entry| entry["type"] == "custom_message"
                && entry["customType"] == "autonomous_status"),
        "entries: {entries:?}"
    );
}

#[test]
fn text_mode_verifier_pass_prints_the_final_answer() {
    let home = isolated_home();
    let verifier = pass_on_second_consult_verifier(home.path());
    let script = json!({ "responses": ["first attempt", "fixed it"] });
    let (stdout, stderr, code) = run(
        home.path(),
        &[
            "-p",
            "build the feature",
            "--autonomous",
            "--autonomous-gate",
            verifier.to_str().unwrap(),
        ],
        &script,
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    assert_eq!(stdout, "fixed it\n");
    assert!(stderr.is_empty(), "stderr: {stderr}");

    let files = session_files(home.path());
    let entries = read_entries(&files[0]);
    assert!(
        !entries
            .iter()
            .any(|entry| entry["type"] == "custom_message"
                && entry["customType"] == "autonomous_status"),
        "entries: {entries:?}"
    );
    assert!(
        entries.iter().any(|entry| {
            entry["type"] == "message"
                && entry["message"]["role"] == "user"
                && text_of(&entry["message"]).starts_with("[autonomous-continuation: gate-failed]")
        }),
        "entries: {entries:?}"
    );
}

/// The autonomous contract without gates: a budget limit stops the run and
/// exits one with the TS "stopped before terminal evidence" line; the stop
/// writes no row.
#[test]
fn autonomous_limit_without_gates_exits_one_without_a_row() {
    let home = isolated_home();
    let script = json!({ "responses": ["still working", "more work"] });
    let (stdout, stderr, code) = run(
        home.path(),
        &[
            "-p",
            "build the feature",
            "--autonomous",
            "--autonomous-max-continuations",
            "1",
        ],
        &script,
    );
    assert_eq!(code, 1, "stderr: {stderr}");
    assert_eq!(stdout, "more work\n");
    assert!(
        stderr.starts_with(
            "Autonomous run stopped before terminal evidence; maxContinuations reached (1/1)"
        ),
        "stderr: {stderr}"
    );
    let files = session_files(home.path());
    let entries = read_entries(&files[0]);
    assert!(
        !entries
            .iter()
            .any(|entry| entry["type"] == "custom_message"
                && entry["customType"] == "autonomous_status"),
        "entries: {entries:?}"
    );
    assert!(
        entries.iter().any(|entry| {
            entry["type"] == "message"
                && entry["message"]["role"] == "user"
                && text_of(&entry["message"]).starts_with("[autonomous-continuation]")
        }),
        "entries: {entries:?}"
    );
}

#[test]
fn plain_print_run_ignores_no_autonomous_flags() {
    let home = isolated_home();
    let script = json!({ "responses": ["single answer"] });
    let (stdout, stderr, code) = run(home.path(), &["-p", "just answer"], &script);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert_eq!(stdout, "single answer\n");
    let files = session_files(home.path());
    let entries = read_entries(&files[0]);
    assert!(
        !entries
            .iter()
            .any(|entry| entry["type"] == "custom_message"
                && entry["customType"] == "autonomous_status"),
        "entries: {entries:?}"
    );
}
