//! `prime-agent eval`: validate and run held-out harness evaluation suites.
//!
//! Validation reads only the suite file. Running scores the current global
//! harness state through headless task sessions and appends the report to
//! the evaluation history (`<global harness dir>/eval_history.jsonl`).

use serde_json::json;

use pa_core::harness_eval::{
    append_eval_history, generate_eval_id, load_suite, run_suite, suite_summary, AgentTaskRunner,
    EvalHistoryRecord, ProcessTaskRunner, SuiteRunRequest,
};
use pa_core::refinement::{
    get_global_harness_state_dir, load_harness_state, HarnessScope, HarnessState,
};
use pa_core::session::manager::format_iso_now;

/// The parsed `prime-agent eval` invocation.
#[derive(Debug, PartialEq, Eq)]
enum EvalCommand {
    Validate {
        suite: String,
        json: bool,
    },
    Run {
        suite: String,
        state: Option<String>,
        timeout_secs: Option<u64>,
        provider: Option<String>,
        model: Option<String>,
        no_record: bool,
        json: bool,
    },
}

fn parse_eval_command(args: &[String]) -> Result<EvalCommand, String> {
    let children: Vec<&str> = crate::command_registry::get_child_command_specs(&["eval"])
        .into_iter()
        .map(|spec| spec.path[spec.path.len() - 1])
        .collect();
    let Some(subcommand) = args.first() else {
        return Err(String::new());
    };
    if !children.contains(&subcommand.as_str()) {
        let suggestion = crate::command_registry::find_command_suggestion(subcommand, &children);
        return Err(format!(
            "Unknown eval command: {subcommand}{}",
            suggestion.map_or_else(String::new, |s| format!(" (did you mean \"{s}\"?)"))
        ));
    }
    let mut json = false;
    let mut no_record = false;
    let mut state: Option<String> = None;
    let mut timeout_secs: Option<u64> = None;
    let mut provider: Option<String> = None;
    let mut model: Option<String> = None;
    let mut operands: Vec<String> = Vec::new();
    let mut rest = args[1..].iter();
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--json" => json = true,
            "--no-record" => no_record = true,
            "--state" => {
                let Some(value) = rest.next() else {
                    return Err("--state requires a harness state file path".to_string());
                };
                state = Some(value.clone());
            }
            "--timeout-secs" => {
                let Some(value) = rest.next() else {
                    return Err("--timeout-secs requires a positive integer".to_string());
                };
                timeout_secs = Some(
                    value
                        .parse::<u64>()
                        .map_err(|_| "--timeout-secs requires a positive integer".to_string())?
                        .max(1),
                );
            }
            "--provider" => {
                let Some(value) = rest.next() else {
                    return Err("--provider requires a provider id".to_string());
                };
                provider = Some(value.clone());
            }
            "--model" => {
                let Some(value) = rest.next() else {
                    return Err("--model requires a model id".to_string());
                };
                model = Some(value.clone());
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown option {other:?}"));
            }
            other => operands.push(other.to_string()),
        }
    }
    if operands.len() != 1 {
        return Err(format!(
            "Usage: prime-agent eval {subcommand} <suite> [options]"
        ));
    }
    let suite = operands.remove(0);
    match subcommand.as_str() {
        "validate" => Ok(EvalCommand::Validate { suite, json }),
        "run" => Ok(EvalCommand::Run {
            suite,
            state,
            timeout_secs,
            provider,
            model,
            no_record,
            json,
        }),
        _ => unreachable!("validated against command specs"),
    }
}

/// Run the `eval` subcommand and return the process exit code.
pub fn run_eval_command(args: &[String]) -> i32 {
    let command = match parse_eval_command(args) {
        Ok(command) => command,
        Err(empty_hint) if empty_hint.is_empty() => {
            eprintln!("Missing eval command.");
            eprintln!("Run \"prime-agent help eval\" for usage.");
            return 1;
        }
        Err(error) => {
            eprintln!("Error: {error}");
            eprintln!("Run \"prime-agent help eval\" for usage.");
            return 1;
        }
    };
    match command {
        EvalCommand::Validate { suite, json } => run_validate(&suite, json),
        EvalCommand::Run {
            suite,
            state,
            timeout_secs,
            provider,
            model,
            no_record,
            json,
        } => run_run(
            &suite,
            state.as_deref(),
            timeout_secs,
            provider,
            model,
            no_record,
            json,
        ),
    }
}

fn run_validate(suite: &str, json: bool) -> i32 {
    let path = crate::config::expand_tilde_path(suite);
    match load_suite(&path) {
        Ok(loaded) => {
            if json {
                println!(
                    "{}",
                    json!({
                        "valid": true,
                        "name": loaded.suite.name,
                        "tasks": loaded.suite.tasks.len(),
                        "fingerprint": loaded.fingerprint,
                        "path": loaded.path.display().to_string(),
                    })
                );
            } else {
                println!(
                    "Suite valid: {} ({})",
                    suite_summary(&loaded.suite),
                    loaded.path.display()
                );
            }
            0
        }
        Err(problems) => {
            if json {
                println!("{}", json!({ "valid": false, "problems": problems }));
            } else {
                for problem in &problems {
                    eprintln!("{problem}");
                }
            }
            1
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_run(
    suite: &str,
    state: Option<&str>,
    timeout_secs: Option<u64>,
    provider: Option<String>,
    model: Option<String>,
    no_record: bool,
    json: bool,
) -> i32 {
    let suite_path = crate::config::expand_tilde_path(suite);
    let loaded = match load_suite(&suite_path) {
        Ok(loaded) => loaded,
        Err(problems) => {
            for problem in &problems {
                eprintln!("{problem}");
            }
            return 1;
        }
    };
    let agent_dir = crate::config::get_agent_dir();
    let harness_state = match state {
        Some(path) => {
            let path = crate::config::expand_tilde_path(path);
            let raw = match std::fs::read_to_string(&path) {
                Ok(raw) => raw,
                Err(error) => {
                    eprintln!("Error: read harness state {}: {error}", path.display());
                    return 1;
                }
            };
            match serde_json::from_str::<HarnessState>(&raw) {
                Ok(state) => state,
                Err(error) => {
                    eprintln!("Error: parse harness state {}: {error}", path.display());
                    return 1;
                }
            }
        }
        None => load_harness_state(
            &get_global_harness_state_dir(&agent_dir),
            HarnessScope::Global,
        ),
    };
    let mut runner = match ProcessTaskRunner::current_exe() {
        Ok(runner) => runner,
        Err(error) => {
            eprintln!("Error: {error}");
            return 1;
        }
    };
    runner.provider = provider;
    runner.model = model;
    let cwd = std::env::current_dir().unwrap_or_else(|_| agent_dir.clone());
    let settings = pa_core::settings::SettingsManager::create(&cwd, &agent_dir);
    let default_timeout_secs = timeout_secs.unwrap_or_else(|| {
        settings
            .get_harness_eval()
            .and_then(|eval| eval.timeout_secs)
            .unwrap_or(pa_core::harness_eval::DEFAULT_TASK_TIMEOUT_SECS)
            .max(1)
    });
    let report = match run_suite(&SuiteRunRequest {
        suite: &loaded,
        harness_state: &harness_state,
        agent_dir: Some(&agent_dir),
        default_timeout_secs,
        runner: &runner as &dyn AgentTaskRunner,
    }) {
        Ok(report) => report,
        Err(error) => {
            eprintln!("Error: {error:#}");
            return 1;
        }
    };
    if !no_record {
        let record = EvalHistoryRecord {
            id: generate_eval_id(),
            created_at: format_iso_now(),
            suite: report.suite.clone(),
            suite_fingerprint: report.suite_fingerprint.clone(),
            refinement_id: None,
            baseline: None,
            candidate: report.clone(),
            accepted: None,
            regressions: Vec::new(),
            improvements: Vec::new(),
            reason: None,
        };
        if let Err(error) = append_eval_history(&get_global_harness_state_dir(&agent_dir), &record)
        {
            eprintln!("Error: record evaluation history: {error:#}");
            return 1;
        }
    }
    track_eval_run(&settings, &agent_dir, &report);
    if json {
        println!(
            "{}",
            serde_json::to_value(&report).unwrap_or_else(|_| json!({}))
        );
    } else {
        for task in &report.tasks {
            let status = if task.passed { "PASS" } else { "FAIL" };
            match task.error.as_deref() {
                Some(error) => println!("{status} {} — {error}", task.id),
                None => println!("{status} {}", task.id),
            }
        }
        println!(
            "Suite {}: {}/{} passed in {}ms",
            report.suite, report.passed, report.total, report.duration_ms
        );
    }
    i32::from(report.passed != report.total)
}

fn track_eval_run(
    settings: &pa_core::settings::SettingsManager,
    agent_dir: &std::path::Path,
    report: &pa_core::harness_eval::EvalRunReport,
) {
    if crate::mode::telemetry_disabled(settings) {
        return;
    }
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return;
    };
    runtime.block_on(async {
        let client = pa_core::session_engine::telemetry::build_client(settings, agent_dir);
        let properties = pa_core::session_engine::telemetry::harness_evaluation_properties(
            "cli",
            "cli",
            "completed",
            report.passed,
            report.total,
            Some(report.duration_ms),
        );
        client.track("harness evaluation ran", properties);
        let _ = client.shutdown().await;
    });
}
