use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use tempfile::TempDir;

use super::gate::{compare_no_regression, evaluate_gate, gate_config, GateRequest};
use super::history::{load_eval_history, EvalRunReport, EvalTaskResult};
use super::runner::{
    run_suite, AgentRunOutcome, AgentTaskRunner, EvalTaskContext, SuiteRunRequest,
};
use super::suite::{
    load_suite, suite_fingerprint, validate_suite, EvalSuite, EvalTask, DEFAULT_TASK_TIMEOUT_SECS,
    SUITE_VERSION,
};
use crate::refinement::empty_harness_state;
use crate::settings::{HarnessEvalSettings, Settings, SettingsManager};

fn task(id: &str, prompt: &str, verify: &str) -> EvalTask {
    EvalTask {
        id: id.to_string(),
        prompt: prompt.to_string(),
        verify: verify.to_string(),
        files: BTreeMap::new(),
        timeout_secs: None,
    }
}

fn suite(tasks: Vec<EvalTask>) -> EvalSuite {
    EvalSuite {
        version: SUITE_VERSION,
        name: "core".to_string(),
        description: None,
        tasks,
    }
}

fn write_suite(dir: &TempDir, suite: &EvalSuite) {
    std::fs::write(
        dir.path().join("suite.json"),
        serde_json::to_string_pretty(suite).unwrap(),
    )
    .unwrap();
}

fn report(tasks: &[(&str, bool)]) -> EvalRunReport {
    let tasks: Vec<EvalTaskResult> = tasks
        .iter()
        .map(|(id, passed)| EvalTaskResult {
            id: (*id).to_string(),
            passed: *passed,
            duration_ms: 1,
            error: None,
        })
        .collect();
    EvalRunReport {
        suite: "core".to_string(),
        suite_fingerprint: "fp".to_string(),
        passed: tasks.iter().filter(|task| task.passed).count(),
        total: tasks.len(),
        duration_ms: 1,
        tasks,
        state_fingerprint: "state".to_string(),
        runner_key: None,
    }
}

struct FakeRunner {
    script: Mutex<Vec<(&'static str, bool)>>,
    calls: AtomicUsize,
}

impl FakeRunner {
    fn new(script: Vec<(&'static str, bool)>) -> Self {
        Self {
            script: Mutex::new(script),
            calls: AtomicUsize::new(0),
        }
    }
}

impl AgentTaskRunner for FakeRunner {
    fn run_agent(&self, _task: &EvalTask, context: &EvalTaskContext<'_>) -> AgentRunOutcome {
        self.calls.fetch_add(1, Ordering::SeqCst);
        // The fake runner only proves the workspace and staged state exist.
        assert!(context.workspace.is_dir());
        assert!(context.agent_dir.join("harness").is_dir());
        let mut script = self.script.lock().unwrap();
        let verdict = script.first().is_some_and(|(_, passed)| *passed);
        script.remove(0);
        if verdict {
            let _ = std::fs::write(context.workspace.join("answer.txt"), "ok\n");
        }
        AgentRunOutcome {
            exit_code: Some(0),
            timed_out: false,
            error: None,
        }
    }

    fn cache_key(&self) -> Option<String> {
        Some("fake-runner".to_string())
    }
}

#[test]
fn validates_a_suite_and_reports_every_problem() {
    let dir = TempDir::new().unwrap();
    let valid = suite(vec![task(
        "write-file",
        "write answer.txt",
        "test -f answer.txt",
    )]);
    write_suite(&dir, &valid);
    let loaded = load_suite(dir.path()).unwrap();
    assert_eq!(loaded.suite.name, "core");
    assert_eq!(loaded.fingerprint, suite_fingerprint(&valid));

    let mut invalid = valid;
    invalid.version = 2;
    invalid.name = " ".to_string();
    invalid.tasks.push(task("write-file", "", ""));
    let mut unsafe_task = task("../escape", "x", "true");
    unsafe_task
        .files
        .insert("../outside.txt".to_string(), "x".to_string());
    invalid.tasks.push(unsafe_task);
    let problems = validate_suite(&invalid);
    let joined = problems.join("\n");
    assert!(joined.contains("unsupported suite version"), "{joined}");
    assert!(joined.contains("name: must not be empty"), "{joined}");
    assert!(joined.contains("duplicate task id"), "{joined}");
    assert!(joined.contains("prompt: must not be empty"), "{joined}");
    assert!(joined.contains("verify: must not be empty"), "{joined}");
    assert!(joined.contains("unsafe path"), "{joined}");
}

#[test]
fn no_regression_policy_accepts_equal_and_rejects_drops() {
    let baseline = report(&[("a", true), ("b", true), ("c", false)]);
    let equal = report(&[("a", true), ("b", true), ("c", false)]);
    let accepted = compare_no_regression(&baseline, &equal);
    assert!(accepted.accepted);
    assert_eq!(accepted.regressions, Vec::<String>::new());

    let improved = report(&[("a", true), ("b", true), ("c", true)]);
    let accepted = compare_no_regression(&baseline, &improved);
    assert!(accepted.accepted);
    assert_eq!(accepted.improvements, vec!["c".to_string()]);

    let regressed = report(&[("a", true), ("b", false), ("c", true)]);
    let rejected = compare_no_regression(&baseline, &regressed);
    assert!(!rejected.accepted);
    assert_eq!(rejected.regressions, vec!["b".to_string()]);
    assert!(rejected.reason.unwrap().contains("regressed on 1 task: b"));
}

#[cfg(unix)]
#[test]
fn gate_runs_baseline_and_candidate_and_records_history() {
    let dir = TempDir::new().unwrap();
    let suite_dir = dir.path().join("suite");
    std::fs::create_dir_all(&suite_dir).unwrap();
    let suite = suite(vec![
        task("task-1", "write ok", "test -f answer.txt"),
        task("task-2", "write ok", "test -f answer.txt"),
    ]);
    std::fs::write(
        suite_dir.join("suite.json"),
        serde_json::to_string_pretty(&suite).unwrap(),
    )
    .unwrap();
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    let history_dir = dir.path().join("history");
    let baseline = empty_harness_state();
    let candidate = empty_harness_state();
    // Baseline passes both, candidate passes one: rejected.
    let runner = FakeRunner::new(vec![
        ("task-1", true),
        ("task-2", true),
        ("task-1", true),
        ("task-2", false),
    ]);
    let outcome = evaluate_gate(&GateRequest {
        refinement_id: "refine_1",
        suite_path: &suite_dir,
        agent_dir: &agent_dir,
        history_harness_dir: &history_dir,
        baseline_state: &baseline,
        candidate_state: &candidate,
        default_timeout_secs: DEFAULT_TASK_TIMEOUT_SECS,
        runner: &runner,
    })
    .unwrap();
    assert!(!outcome.verdict.accepted);
    assert_eq!(outcome.verdict.baseline_passed, 2);
    assert_eq!(outcome.verdict.candidate_passed, 1);
    assert_eq!(outcome.verdict.regressions, vec!["task-2".to_string()]);
    let records = load_eval_history(&history_dir);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].refinement_id.as_deref(), Some("refine_1"));
    assert_eq!(records[0].accepted, Some(false));
    assert_eq!(runner.calls.load(Ordering::SeqCst), 4);
}

#[cfg(unix)]
#[test]
fn suite_run_isolates_workspace_and_stages_candidate_state() {
    let dir = TempDir::new().unwrap();
    let suite = suite(vec![EvalTask {
        id: "task-1".to_string(),
        prompt: "write ok".to_string(),
        verify: "test -f answer.txt".to_string(),
        files: BTreeMap::from([("seed.txt".to_string(), "seed".to_string())]),
        timeout_secs: Some(5),
    }]);
    let state = empty_harness_state();
    let loaded = {
        let suite_dir = dir.path().join("suite");
        std::fs::create_dir_all(&suite_dir).unwrap();
        std::fs::write(
            suite_dir.join("suite.json"),
            serde_json::to_string_pretty(&suite).unwrap(),
        )
        .unwrap();
        load_suite(&suite_dir).unwrap()
    };
    let runner = FakeRunner::new(vec![("task-1", true)]);
    let report = run_suite(&SuiteRunRequest {
        suite: &loaded,
        harness_state: &state,
        agent_dir: None,
        default_timeout_secs: 5,
        runner: &runner,
    })
    .unwrap();
    assert_eq!(report.passed, 1);
    assert_eq!(report.total, 1);
    assert_eq!(runner.calls.load(Ordering::SeqCst), 1);
}

#[test]
fn gate_config_is_opt_in_and_requires_a_suite_path() {
    let dir = TempDir::new().unwrap();
    let manager = SettingsManager::in_memory(&Settings::default());
    assert!(gate_config(Some(dir.path()), Some(&manager))
        .unwrap()
        .is_none());

    let settings = Settings {
        harness_eval: Some(HarnessEvalSettings {
            enabled: Some(true),
            suite_path: None,
            timeout_secs: None,
        }),
        ..Default::default()
    };
    let manager = SettingsManager::in_memory(&settings);
    let error = gate_config(Some(dir.path()), Some(&manager)).unwrap_err();
    assert!(error.contains("suitePath is not set"), "{error}");

    let settings = Settings {
        harness_eval: Some(HarnessEvalSettings {
            enabled: Some(true),
            suite_path: Some("evals/suite.json".to_string()),
            timeout_secs: Some(12),
        }),
        ..Default::default()
    };
    let manager = SettingsManager::in_memory(&settings);
    let config = gate_config(Some(dir.path()), Some(&manager))
        .unwrap()
        .unwrap();
    assert_eq!(config.suite_path, dir.path().join("evals/suite.json"));
    assert_eq!(config.default_timeout_secs, 12);
    assert!(gate_config(None, Some(&manager)).is_err());
}

#[test]
fn suite_loader_reports_missing_and_malformed_files() {
    let dir = TempDir::new().unwrap();
    let missing = load_suite(&dir.path().join("nope.json")).unwrap_err();
    assert!(missing[0].contains("nope.json"), "{missing:?}");
    std::fs::write(dir.path().join("bad.json"), "{not json").unwrap();
    let malformed = load_suite(&dir.path().join("bad.json")).unwrap_err();
    assert!(malformed[0].contains("bad.json"), "{malformed:?}");
    // A timeout of zero is rejected too.
    let mut zero = suite(vec![task("t", "p", "true")]);
    zero.tasks[0].timeout_secs = Some(0);
    assert!(validate_suite(&zero)
        .iter()
        .any(|problem| problem.contains("timeoutSecs")));
}

#[cfg(unix)]
#[test]
fn gate_reuses_a_cached_baseline_report() {
    let dir = TempDir::new().unwrap();
    let suite_dir = dir.path().join("suite");
    std::fs::create_dir_all(&suite_dir).unwrap();
    let suite = suite(vec![task("task-1", "write ok", "test -f answer.txt")]);
    std::fs::write(
        suite_dir.join("suite.json"),
        serde_json::to_string_pretty(&suite).unwrap(),
    )
    .unwrap();
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    let history_dir = dir.path().join("history");
    let state = empty_harness_state();
    // Baseline + candidate for the first gate, then candidate only for the
    // second gate: the baseline report is reused from the first record.
    let runner = FakeRunner::new(vec![("task-1", true), ("task-1", true), ("task-1", true)]);
    let request = GateRequest {
        refinement_id: "refine_1",
        suite_path: &suite_dir,
        agent_dir: &agent_dir,
        history_harness_dir: &history_dir,
        baseline_state: &state,
        candidate_state: &state,
        default_timeout_secs: DEFAULT_TASK_TIMEOUT_SECS,
        runner: &runner,
    };
    let first = evaluate_gate(&request).unwrap();
    assert!(first.verdict.accepted);
    assert_eq!(runner.calls.load(Ordering::SeqCst), 2);
    let second = evaluate_gate(&GateRequest {
        refinement_id: "refine_2",
        ..request
    })
    .unwrap();
    assert!(second.verdict.accepted);
    assert_eq!(runner.calls.load(Ordering::SeqCst), 3);
    let records = load_eval_history(&history_dir);
    assert_eq!(records.len(), 2);
}

#[test]
fn starter_suite_is_valid_and_covers_basic_task_groups() {
    let path =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../evals/starter/suite.json");
    let loaded =
        load_suite(&path).unwrap_or_else(|problems| panic!("starter suite invalid: {problems:?}"));
    assert_eq!(loaded.suite.name, "starter");
    assert!(loaded.suite.tasks.len() >= 10);
    for expected in [
        "create-answer-file",
        "fix-average-bug",
        "rename-helper",
        "fix-rust-program",
    ] {
        assert!(
            loaded.suite.tasks.iter().any(|task| task.id == expected),
            "missing starter task {expected}"
        );
    }
}

#[test]
fn harness_evaluation_telemetry_properties_sanitise_cleanly() {
    let mut properties = crate::session_engine::telemetry::harness_evaluation_properties(
        "cli",
        "gate",
        "rejected",
        1,
        3,
        Some(42),
    );
    let dropped = pa_telemetry::sanitize("harness evaluation ran", &mut properties);
    assert_eq!(dropped, 0);
    assert_eq!(properties.get("source"), Some(&serde_json::json!("gate")));
    assert_eq!(
        properties.get("outcome"),
        Some(&serde_json::json!("rejected"))
    );
    assert_eq!(properties.get("passed"), Some(&serde_json::json!(1)));
    assert_eq!(properties.get("total"), Some(&serde_json::json!(3)));
    assert_eq!(properties.get("duration_ms"), Some(&serde_json::json!(42)));
}
