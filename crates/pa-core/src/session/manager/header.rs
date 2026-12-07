//! The header + rlm-depth concern: the first-line header read, the depth
//! validation, and the root depth from the environment.

use super::{Path, SessionHeader};

#[must_use]
pub fn read_session_header(file_path: &Path) -> Option<SessionHeader> {
    use std::io::BufRead;
    let file = std::fs::File::open(file_path).ok()?;
    let mut first_line = String::new();
    std::io::BufReader::new(file)
        .read_line(&mut first_line)
        .ok()?;
    let wrapper: SessionHeaderWrapper = serde_json::from_str(&first_line).ok()?;
    Some(wrapper.header)
}

#[derive(serde::Deserialize)]
struct SessionHeaderWrapper {
    #[serde(flatten)]
    header: SessionHeader,
}

/// The latest `session_info` row's name in a durable session file — the
/// authoritative name a daemon worker's rename writes when the engine's
/// own manager is pathless and never sees the row. `None` when the file
/// is unreadable or carries no name.
#[must_use]
pub fn read_latest_session_name(file_path: &Path) -> Option<String> {
    use std::io::BufRead;
    #[derive(serde::Deserialize)]
    struct SessionInfoNameRow {
        #[serde(rename = "type")]
        entry_type: String,
        name: Option<String>,
    }
    let file = std::fs::File::open(file_path).ok()?;
    let mut latest = None;
    for line in std::io::BufReader::new(file).lines() {
        let Ok(line) = line else {
            break;
        };
        if let Ok(row) = serde_json::from_str::<SessionInfoNameRow>(&line) {
            if row.entry_type == "session_info" {
                latest = row.name;
            }
        }
    }
    latest
        .filter(|name| !name.trim().is_empty())
        .map(|name| name.trim().to_string())
}

pub(super) fn is_valid_rlm_depth(value: Option<u64>) -> bool {
    value.is_some_and(|depth| depth < u64::MAX)
}

pub(super) fn root_rlm_depth_from_env() -> u64 {
    match std::env::var("RLM_DEPTH") {
        Ok(value) if value.is_empty() => 0,
        Ok(value) => value
            .parse::<u64>()
            .ok()
            .filter(|depth| is_valid_rlm_depth(Some(*depth)))
            .unwrap_or_else(|| panic!("RLM_DEPTH must be a non-negative integer")),
        Err(_) => 0,
    }
}

pub(super) fn resolve_session_rlm_depth(header: &SessionHeader, _session_path: &Path) -> u64 {
    if is_valid_rlm_depth(header.rlm_depth) {
        return header.rlm_depth.unwrap();
    }
    0
}
