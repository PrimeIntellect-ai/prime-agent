//! Evaluation reports and append-only regression history.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::platform::perms::set_private_mode;

/// History file name inside the global harness state directory.
pub const EVAL_HISTORY_FILE_NAME: &str = "eval_history.jsonl";

/// Outcome of one evaluation task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EvalTaskResult {
    pub id: String,
    pub passed: bool,
    pub duration_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Outcome of one suite run against one harness state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EvalRunReport {
    pub suite: String,
    pub suite_fingerprint: String,
    pub passed: usize,
    pub total: usize,
    pub duration_ms: u64,
    pub tasks: Vec<EvalTaskResult>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub state_fingerprint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runner_key: Option<String>,
}

/// One persisted evaluation record: manual runs have no baseline or verdict;
/// gate evaluations carry both sides and the decision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EvalHistoryRecord {
    pub id: String,
    pub created_at: String,
    pub suite: String,
    pub suite_fingerprint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refinement_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline: Option<EvalRunReport>,
    pub candidate: EvalRunReport,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accepted: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub regressions: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub improvements: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Path of the evaluation history log for a global harness state directory.
#[must_use]
pub fn eval_history_path(harness_state_dir: &Path) -> PathBuf {
    harness_state_dir.join(EVAL_HISTORY_FILE_NAME)
}

/// Append one record to the JSONL evaluation history.
///
/// # Errors
///
/// Returns an error when the directory cannot be created, the file cannot be
/// opened, or the record cannot be serialized or written.
pub fn append_eval_history(
    harness_state_dir: &Path,
    record: &EvalHistoryRecord,
) -> anyhow::Result<PathBuf> {
    let path = eval_history_path(harness_state_dir);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    set_private_mode(&mut options);
    let mut file = options.open(&path)?;
    let _ = crate::platform::perms::restrict_file(&path);
    writeln!(file, "{}", serde_json::to_string(record)?)?;
    Ok(path)
}

/// Load every parseable record from the JSONL evaluation history.
#[must_use]
pub fn load_eval_history(harness_state_dir: &Path) -> Vec<EvalHistoryRecord> {
    let Ok(raw) = std::fs::read_to_string(eval_history_path(harness_state_dir)) else {
        return Vec::new();
    };
    raw.lines()
        .filter_map(|line| serde_json::from_str::<EvalHistoryRecord>(line).ok())
        .collect()
}

/// Mint a record id in the same timestamp style as refinement ids.
#[must_use]
pub fn generate_eval_id() -> String {
    let iso = crate::session::manager::format_iso_now();
    let digits: String = iso.chars().filter(char::is_ascii_digit).collect();
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    format!("eval_{}_{}", &digits[..digits.len().min(17)], &suffix[..6])
}
