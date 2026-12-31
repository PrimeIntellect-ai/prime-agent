//! The refinement evaluation gate: compare baseline and candidate harness
//! states on a held-out suite and reject measured regressions.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::Context as _;

use super::history::{
    append_eval_history, generate_eval_id, load_eval_history, EvalHistoryRecord, EvalRunReport,
};
use super::runner::{effective_runner_key, run_suite, AgentTaskRunner, SuiteRunRequest};
use super::suite::{harness_state_fingerprint, load_suite, DEFAULT_TASK_TIMEOUT_SECS};
use crate::refinement::HarnessState;
use crate::settings::{HarnessEvalSettings, SettingsManager};

/// Resolved opt-in gate configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateConfig {
    pub suite_path: PathBuf,
    pub default_timeout_secs: u64,
}

/// Resolve the harness evaluation gate from live settings.
///
/// The gate is global-only and opt-in (`harnessEval.enabled` defaults to
/// false). When enabled its `suitePath` is required; relative paths resolve
/// against `agent_dir`, and `~` expands to the home directory.
///
/// # Errors
///
/// Returns a message when the gate is enabled but `suitePath` is missing or
/// the session has no agent directory to stage auth and settings from.
pub fn gate_config(
    agent_dir: Option<&Path>,
    settings: Option<&SettingsManager>,
) -> Result<Option<GateConfig>, String> {
    let raw = match settings {
        Some(settings) => settings.reopen().get_harness_eval().unwrap_or_default(),
        None => match agent_dir {
            Some(dir) => read_gate_settings_from_disk(dir),
            None => HarnessEvalSettings::default(),
        },
    };
    if raw.enabled != Some(true) {
        return Ok(None);
    }
    let suite_text = raw.suite_path.as_deref().unwrap_or_default().trim();
    if suite_text.is_empty() {
        return Err(
            "harnessEval.enabled is true but harnessEval.suitePath is not set; add a suite path in settings.json or turn the gate off"
                .to_string(),
        );
    }
    let Some(agent_dir) = agent_dir else {
        return Err(
            "harnessEval is enabled but this session has no agent directory to stage auth and settings from"
                .to_string(),
        );
    };
    let expanded = expand_tilde(suite_text);
    let suite_path = if expanded.is_absolute() {
        expanded
    } else {
        agent_dir.join(expanded)
    };
    Ok(Some(GateConfig {
        suite_path,
        default_timeout_secs: raw.timeout_secs.unwrap_or(DEFAULT_TASK_TIMEOUT_SECS).max(1),
    }))
}

fn read_gate_settings_from_disk(agent_dir: &Path) -> HarnessEvalSettings {
    std::fs::read_to_string(agent_dir.join("settings.json"))
        .ok()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        .and_then(|value| value.get("harnessEval").cloned())
        .and_then(|value| serde_json::from_value(value).ok())
        .unwrap_or_default()
}

fn expand_tilde(path: &str) -> PathBuf {
    let Some(home) = pa_types::platform::home_dir() else {
        return PathBuf::from(path);
    };
    if path == "~" {
        return home;
    }
    if let Some(rest) = path.strip_prefix("~/") {
        return home.join(rest);
    }
    #[cfg(windows)]
    if let Some(rest) = path.strip_prefix("~\\") {
        return home.join(rest);
    }
    PathBuf::from(path)
}

/// The no-regression verdict over two suite reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateVerdict {
    pub accepted: bool,
    pub baseline_passed: usize,
    pub candidate_passed: usize,
    pub total: usize,
    pub regressions: Vec<String>,
    pub improvements: Vec<String>,
    pub reason: Option<String>,
}

/// Accept a candidate when it loses no task the baseline passed and its
/// score does not drop. Any previously passing task that fails rejects.
#[must_use]
pub fn compare_no_regression(baseline: &EvalRunReport, candidate: &EvalRunReport) -> GateVerdict {
    let baseline_by_id: BTreeMap<&str, bool> = baseline
        .tasks
        .iter()
        .map(|task| (task.id.as_str(), task.passed))
        .collect();
    let candidate_by_id: BTreeMap<&str, bool> = candidate
        .tasks
        .iter()
        .map(|task| (task.id.as_str(), task.passed))
        .collect();
    let mut regressions = Vec::new();
    let mut improvements = Vec::new();
    for (id, baseline_passed) in &baseline_by_id {
        let candidate_passed = candidate_by_id.get(id).copied().unwrap_or(false);
        if *baseline_passed && !candidate_passed {
            regressions.push((*id).to_string());
        }
        if !*baseline_passed && candidate_passed {
            improvements.push((*id).to_string());
        }
    }
    regressions.sort();
    improvements.sort();
    let accepted = regressions.is_empty() && candidate.passed >= baseline.passed;
    let reason = if accepted {
        None
    } else if regressions.is_empty() {
        Some(format!(
            "score dropped from {}/{} to {}/{}",
            baseline.passed, baseline.total, candidate.passed, candidate.total
        ))
    } else {
        Some(format!(
            "regressed on {} task{}: {}",
            regressions.len(),
            if regressions.len() == 1 { "" } else { "s" },
            regressions.join(", ")
        ))
    };
    GateVerdict {
        accepted,
        baseline_passed: baseline.passed,
        candidate_passed: candidate.passed,
        total: candidate.total,
        regressions,
        improvements,
        reason,
    }
}

/// Inputs for one gate evaluation.
pub struct GateRequest<'a> {
    pub refinement_id: &'a str,
    pub suite_path: &'a Path,
    pub agent_dir: &'a Path,
    /// Global harness state directory where `eval_history.jsonl` is written.
    pub history_harness_dir: &'a Path,
    pub baseline_state: &'a HarnessState,
    pub candidate_state: &'a HarnessState,
    pub default_timeout_secs: u64,
    pub runner: &'a dyn AgentTaskRunner,
}

/// A completed gate evaluation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateOutcome {
    pub suite: String,
    pub verdict: GateVerdict,
}

/// Load the suite, score baseline and candidate, decide, and append the
/// evaluation record to the history.
///
/// # Errors
///
/// Returns an error when the suite is invalid, a suite run cannot be staged,
/// or the history record cannot be persisted.
pub fn evaluate_gate(request: &GateRequest<'_>) -> anyhow::Result<GateOutcome> {
    let suite = load_suite(request.suite_path).map_err(|problems| {
        anyhow::anyhow!(
            "harness evaluation suite is invalid: {}",
            problems.join("; ")
        )
    })?;
    let baseline_fingerprint = harness_state_fingerprint(request.baseline_state);
    let runner_key = effective_runner_key(request.runner, request.default_timeout_secs);
    let baseline = match cached_baseline(
        request.history_harness_dir,
        &suite.fingerprint,
        &baseline_fingerprint,
        runner_key.as_deref(),
    ) {
        Some(report) => report,
        None => run_suite(&SuiteRunRequest {
            suite: &suite,
            harness_state: request.baseline_state,
            agent_dir: Some(request.agent_dir),
            default_timeout_secs: request.default_timeout_secs,
            runner: request.runner,
        })
        .context("harness evaluation baseline run failed")?,
    };
    let candidate = run_suite(&SuiteRunRequest {
        suite: &suite,
        harness_state: request.candidate_state,
        agent_dir: Some(request.agent_dir),
        default_timeout_secs: request.default_timeout_secs,
        runner: request.runner,
    })
    .context("harness evaluation candidate run failed")?;
    let verdict = compare_no_regression(&baseline, &candidate);
    let record = EvalHistoryRecord {
        id: generate_eval_id(),
        created_at: crate::session::manager::format_iso_now(),
        suite: suite.suite.name.clone(),
        suite_fingerprint: suite.fingerprint.clone(),
        refinement_id: Some(request.refinement_id.to_string()),
        baseline: Some(baseline),
        candidate,
        accepted: Some(verdict.accepted),
        regressions: verdict.regressions.clone(),
        improvements: verdict.improvements.clone(),
        reason: verdict.reason.clone(),
    };
    append_eval_history(request.history_harness_dir, &record)?;
    Ok(GateOutcome {
        suite: suite.suite.name,
        verdict,
    })
}

/// Reuse a previous report for the same suite, state, runner, and timeout.
fn cached_baseline(
    history_harness_dir: &Path,
    suite_fingerprint: &str,
    state_fingerprint: &str,
    runner_key: Option<&str>,
) -> Option<EvalRunReport> {
    let runner_key = runner_key?;
    load_eval_history(history_harness_dir)
        .into_iter()
        .rev()
        .flat_map(|record| [record.baseline, Some(record.candidate)])
        .flatten()
        .find(|report| {
            report.suite_fingerprint == suite_fingerprint
                && report.state_fingerprint == state_fingerprint
                && report.runner_key.as_deref() == Some(runner_key)
        })
}
