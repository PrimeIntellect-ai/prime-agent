mod anomaly;
mod classify;
mod parse;
mod patterns;

pub use anomaly::{
    compute_incident_anomalies, format_incident_duration, latest_incident_stall_timeout_by_subject,
};
pub use classify::{
    classify_incident_entry, collect_incident_events, collect_worker_pid_map,
    worker_id_from_socket_path, WorkerPidMap, WorkerPidSighting,
};
pub use parse::{parse_incident_daemon_log_line, parse_incident_log_line, timestamp_to_ms};

use std::collections::HashSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IncidentSeverity {
    Critical,
    Error,
    Warn,
    Info,
}

impl IncidentSeverity {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            IncidentSeverity::Critical => "critical",
            IncidentSeverity::Error => "error",
            IncidentSeverity::Warn => "warn",
            IncidentSeverity::Info => "info",
        }
    }
}

impl IncidentSeverity {
    #[must_use]
    pub fn rank(self) -> u8 {
        match self {
            IncidentSeverity::Critical => 3,
            IncidentSeverity::Error => 2,
            IncidentSeverity::Warn => 1,
            IncidentSeverity::Info => 0,
        }
    }
}

impl std::fmt::Display for IncidentSeverity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // `f.pad` (not `write_str`): the report pads the severity label to
        // 8 columns via `{:8}`, which a `write_str` impl ignores.
        f.pad(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IncidentCategory {
    Supervisor,
    Anomaly,
    Recovery,
}

impl IncidentCategory {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            IncidentCategory::Supervisor => "supervisor",
            IncidentCategory::Anomaly => "anomaly",
            IncidentCategory::Recovery => "recovery",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct IncidentLogEntry {
    pub time_ms: i64,
    pub level: String,
    pub component: String,
    pub msg: String,
    pub socket_path: Option<String>,
    pub pid: Option<i64>,
    pub fields: crate::JsonMap,
}

#[derive(Debug, Clone, PartialEq)]
pub struct IncidentEvent {
    pub time_ms: i64,
    pub severity: IncidentSeverity,
    pub category: IncidentCategory,
    pub event_class: String,
    pub subject: String,
    pub summary: String,
    pub tokens: Vec<String>,
}

pub const TIMEOUT_STALL_WINDOW_MS: i64 = 30 * 60 * 1000;

pub(crate) const STALL_GAP_MS: i64 = 10 * 60 * 1000;

pub(crate) const ERROR_BURST_THRESHOLD: usize = 3;

pub(crate) const ERROR_BURST_WINDOW_MS: i64 = 10 * 60 * 1000;

pub(crate) const SUMMARY_TRUNCATION: usize = 120;

pub(crate) const RECOVERY_BREAKDOWN_LIMIT: usize = 4;

pub(crate) fn burst_classes() -> &'static HashSet<&'static str> {
    static CLASSES: std::sync::LazyLock<HashSet<&'static str>> =
        std::sync::LazyLock::new(|| HashSet::from(["command-failure", "auth", "diagnostic"]));
    &CLASSES
}

pub(crate) fn lifecycle_classes() -> &'static HashSet<&'static str> {
    static CLASSES: std::sync::LazyLock<HashSet<&'static str>> = std::sync::LazyLock::new(|| {
        HashSet::from([
            "worker-start",
            "worker-stop",
            "worker-crash",
            "worker-passivation",
        ])
    });
    &CLASSES
}

pub(crate) fn first_line(text: &str) -> &str {
    text.split('\n').next().unwrap_or("").trim()
}

pub(crate) fn truncate_text(text: &str, max: usize) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= max {
        return trimmed.to_string();
    }
    let cut: String = trimmed.chars().take(max).collect();
    format!("{cut}...")
}

pub(crate) fn error_message(message: &str) -> &str {
    if let Some(rest) = message.strip_prefix("Error:") {
        rest.trim_start()
    } else {
        message
    }
}
