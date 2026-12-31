//! Evaluation suite schema, loading, and validation.
//!
//! A suite is a JSON document (or a directory containing `suite.json`) with
//! an ordered list of tasks. Each task carries a prompt, optional setup files,
//! and a shell verifier whose exit code 0 marks the task passed.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::refinement::HarnessState;

/// Schema version understood by this build.
pub const SUITE_VERSION: u32 = 1;
/// File name read when a directory path is given.
pub const SUITE_FILE_NAME: &str = "suite.json";
/// Per-task timeout used when neither the task nor the settings name one.
pub const DEFAULT_TASK_TIMEOUT_SECS: u64 = 300;

/// One held-out evaluation suite.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EvalSuite {
    pub version: u32,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub tasks: Vec<EvalTask>,
}

/// One evaluation task: a prompt, seeded files, and an objective verifier.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EvalTask {
    pub id: String,
    /// Prompt passed to the headless agent session.
    pub prompt: String,
    /// Shell command run in the task workspace; exit code 0 passes the task.
    pub verify: String,
    /// Relative files written into the task workspace before the agent runs.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub files: BTreeMap<String, String>,
    /// Agent-run timeout for this task, in seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
}

/// A validated suite together with its resolved file path and fingerprint.
#[derive(Debug, Clone)]
pub struct LoadedSuite {
    pub suite: EvalSuite,
    pub path: PathBuf,
    pub fingerprint: String,
}

/// Resolve a suite path: directories point at their `suite.json`.
#[must_use]
pub fn resolve_suite_file(path: &Path) -> PathBuf {
    if path.is_dir() {
        path.join(SUITE_FILE_NAME)
    } else {
        path.to_path_buf()
    }
}

/// Load and validate a suite from a JSON file or a directory containing one.
///
/// # Errors
///
/// Returns every diagnostic as a `Vec<String>` when the file cannot be read,
/// does not parse, or fails validation.
pub fn load_suite(path: &Path) -> Result<LoadedSuite, Vec<String>> {
    let file = resolve_suite_file(path);
    let display = file.display();
    let raw = match std::fs::read_to_string(&file) {
        Ok(raw) => raw,
        Err(error) => return Err(vec![format!("{display}: {error}")]),
    };
    let suite = match serde_json::from_str::<EvalSuite>(&raw) {
        Ok(suite) => suite,
        Err(error) => return Err(vec![format!("{display}: {error}")]),
    };
    let problems = validate_suite(&suite);
    if !problems.is_empty() {
        return Err(problems
            .into_iter()
            .map(|problem| format!("{display}: {problem}"))
            .collect());
    }
    let fingerprint = suite_fingerprint(&suite);
    Ok(LoadedSuite {
        suite,
        path: file,
        fingerprint,
    })
}

/// Validate a parsed suite, returning one diagnostic per problem.
#[must_use]
pub fn validate_suite(suite: &EvalSuite) -> Vec<String> {
    let mut problems = Vec::new();
    if suite.version != SUITE_VERSION {
        problems.push(format!(
            "version: unsupported suite version {} (expected {SUITE_VERSION})",
            suite.version
        ));
    }
    if suite.name.trim().is_empty() {
        problems.push("name: must not be empty".to_string());
    }
    if suite.tasks.is_empty() {
        problems.push("tasks: a suite needs at least one task".to_string());
    }
    let mut seen = BTreeSet::new();
    for (index, task) in suite.tasks.iter().enumerate() {
        let at = format!("tasks[{index}]");
        if task.id.trim().is_empty() {
            problems.push(format!("{at}.id: must not be empty"));
        } else if !is_valid_task_id(&task.id) {
            problems.push(format!(
                "{at}.id: {:?} may contain only ASCII letters, digits, '-', '_' and '.'",
                task.id
            ));
        } else if !seen.insert(task.id.clone()) {
            problems.push(format!("{at}.id: duplicate task id {:?}", task.id));
        }
        if task.prompt.trim().is_empty() {
            problems.push(format!("{at}.prompt: must not be empty"));
        }
        if task.verify.trim().is_empty() {
            problems.push(format!("{at}.verify: must not be empty"));
        }
        if task.timeout_secs == Some(0) {
            problems.push(format!("{at}.timeoutSecs: must be greater than zero"));
        }
        for path in task.files.keys() {
            if !is_safe_relative_path(path) {
                problems.push(format!(
                    "{at}.files: unsafe path {path:?} (must be relative and contain no '..')"
                ));
            }
        }
    }
    problems
}

/// Stable content fingerprint used to key evaluation history.
#[must_use]
pub fn suite_fingerprint(suite: &EvalSuite) -> String {
    let bytes = serde_json::to_vec(suite).unwrap_or_default();
    hex::encode(Sha256::digest(bytes))
}

/// Stable content fingerprint of a harness state for baseline caching.
#[must_use]
pub fn harness_state_fingerprint(state: &HarnessState) -> String {
    let bytes = serde_json::to_vec(state).unwrap_or_default();
    hex::encode(Sha256::digest(bytes))
}

/// One-line summary for CLI output.
#[must_use]
pub fn suite_summary(suite: &EvalSuite) -> String {
    format!(
        "{} ({} task{})",
        suite.name,
        suite.tasks.len(),
        if suite.tasks.len() == 1 { "" } else { "s" }
    )
}

fn is_valid_task_id(id: &str) -> bool {
    id.len() <= 64
        && id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
}

fn is_safe_relative_path(raw: &str) -> bool {
    if raw.is_empty() || raw.contains('\\') || raw.contains('\0') {
        return false;
    }
    let path = Path::new(raw);
    !path.is_absolute()
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
}
