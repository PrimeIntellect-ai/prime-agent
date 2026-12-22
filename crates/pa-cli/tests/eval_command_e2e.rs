#![cfg(unix)]
//! End-to-end `prime-agent eval` verification: suite validation and a real
//! headless task run through the scripted faux provider.

use std::path::Path;
use std::process::Command;

fn run(home: &Path, args: &[&str], script: Option<&serde_json::Value>) -> (String, String, i32) {
    let bin = env!("CARGO_BIN_EXE_prime-agent");
    let mut command = Command::new(bin);
    command
        .args(args)
        .env("HOME", home)
        .env("PRIME_AGENT_CODING_AGENT_DIR", home.join("agent"))
        .env_remove("PRIME_AGENT_FAUX_SCRIPT")
        .env_remove("PRIME_AGENT_DAEMON_SOCKET")
        .env_remove("RLM_DEPTH")
        .current_dir(home);
    if let Some(script) = script {
        command.env("PRIME_AGENT_FAUX_SCRIPT", script.to_string());
    }
    let output = command.output().expect("binary present");
    (
        String::from_utf8_lossy(&output.stdout).to_string(),
        String::from_utf8_lossy(&output.stderr).to_string(),
        output.status.code().unwrap_or(-1),
    )
}

fn write_json(path: &Path, value: &serde_json::Value) {
    std::fs::write(path, serde_json::to_string_pretty(value).unwrap()).unwrap();
}

#[test]
fn eval_validate_reports_valid_and_invalid_suites() {
    let home = tempfile::TempDir::new().unwrap();
    let valid = home.path().join("valid");
    std::fs::create_dir_all(&valid).unwrap();
    write_json(
        &valid.join("suite.json"),
        &serde_json::json!({
            "version": 1,
            "name": "smoke",
            "tasks": [{"id": "one", "prompt": "say hi", "verify": "true"}]
        }),
    );
    let (stdout, stderr, code) = run(
        home.path(),
        &["eval", "validate", valid.to_str().unwrap(), "--json"],
        None,
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    let parsed: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(parsed["valid"], true);
    assert_eq!(parsed["name"], "smoke");
    assert_eq!(parsed["tasks"], 1);

    let invalid = home.path().join("invalid.json");
    write_json(
        &invalid,
        &serde_json::json!({
            "version": 1,
            "name": "broken",
            "tasks": [
                {"id": "dup", "prompt": "a", "verify": "true"},
                {"id": "dup", "prompt": "", "verify": ""}
            ]
        }),
    );
    let (stdout, stderr, code) = run(
        home.path(),
        &["eval", "validate", invalid.to_str().unwrap()],
        None,
    );
    assert_eq!(code, 1);
    assert_eq!(stdout, "");
    assert!(stderr.contains("duplicate task id"), "{stderr}");
    assert!(stderr.contains("prompt: must not be empty"), "{stderr}");
}

#[test]
fn eval_run_scores_a_suite_with_headless_task_sessions() {
    let home = tempfile::TempDir::new().unwrap();
    let suite = home.path().join("suite.json");
    write_json(
        &suite,
        &serde_json::json!({
            "version": 1,
            "name": "smoke",
            "tasks": [
                {
                    "id": "say-hi",
                    "prompt": "say hi",
                    "verify": "grep -q 'scripted answer' \"$PRIME_AGENT_EVAL_AGENT_STDOUT\""
                },
                {
                    "id": "seeded-file",
                    "prompt": "say hi",
                    "verify": "test -f seeded.txt",
                    "files": {"seeded.txt": "hello"}
                }
            ]
        }),
    );
    let script = serde_json::json!({ "responses": ["scripted answer"] });
    let (stdout, stderr, code) = run(
        home.path(),
        &["eval", "run", suite.to_str().unwrap(), "--json"],
        Some(&script),
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    let report: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(report["suite"], "smoke");
    assert_eq!(report["passed"], 2);
    assert_eq!(report["total"], 2);
    let task_ids: Vec<&str> = report["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|task| task["id"].as_str().unwrap())
        .collect();
    assert_eq!(task_ids, vec!["say-hi", "seeded-file"]);
    let history = home.path().join("agent/harness/eval_history.jsonl");
    let recorded = std::fs::read_to_string(history).expect("history written");
    assert!(recorded.contains("\"suite\":\"smoke\""), "{recorded}");
    assert!(recorded.contains("\"passed\":2"), "{recorded}");
}

#[test]
fn eval_run_fails_when_a_verifier_fails() {
    let home = tempfile::TempDir::new().unwrap();
    let suite = home.path().join("failing.json");
    write_json(
        &suite,
        &serde_json::json!({
            "version": 1,
            "name": "failing",
            "tasks": [{"id": "bad", "prompt": "say hi", "verify": "exit 7"}]
        }),
    );
    let script = serde_json::json!({ "responses": ["hi"] });
    let (stdout, stderr, code) = run(
        home.path(),
        &[
            "eval",
            "run",
            suite.to_str().unwrap(),
            "--json",
            "--no-record",
        ],
        Some(&script),
    );
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    let report: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(report["passed"], 0);
    assert_eq!(report["total"], 1);
    let task = &report["tasks"][0];
    assert_eq!(task["passed"], false);
    assert!(task["error"]
        .as_str()
        .unwrap()
        .contains("verifier exited with code 7"));
    assert!(!home
        .path()
        .join("agent/harness/eval_history.jsonl")
        .exists());
}

#[test]
fn eval_run_accepts_a_harness_state_file() {
    let home = tempfile::TempDir::new().unwrap();
    let suite = home.path().join("suite.json");
    write_json(
        &suite,
        &serde_json::json!({
            "version": 1,
            "name": "state-file",
            "tasks": [{"id": "ok", "prompt": "say hi", "verify": "true"}]
        }),
    );
    let state = home.path().join("state.json");
    write_json(
        &state,
        &serde_json::json!({
            "schema": 1,
            "entries": {
                "memory": {
                    "m": {
                        "id": "m",
                        "kind": "memory",
                        "title": "Marker",
                        "content": "CANDIDATE_MARKER",
                        "path": "general",
                        "scope": "global",
                        "reference": {},
                        "arguments": {},
                        "metadata": {},
                        "source": "agent",
                        "created_at": "2026-01-01T00:00:00Z",
                        "updated_at": "2026-01-01T00:00:00Z",
                        "version": 1
                    }
                }
            },
            "refinements": []
        }),
    );
    let script = serde_json::json!({ "responses": ["hi"] });
    let (stdout, stderr, code) = run(
        home.path(),
        &[
            "eval",
            "run",
            suite.to_str().unwrap(),
            "--state",
            state.to_str().unwrap(),
            "--no-record",
            "--json",
        ],
        Some(&script),
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    let report: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(report["passed"], 1);
}
