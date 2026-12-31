//! Minimal structured logger shared by pa-ai and its consumers: entries go to an injectable sink;
//! the library never writes files and logging must never throw into the caller.

use std::io::Write as _;
use std::sync::RwLock;

use pa_types::time::civil_from_days;
use serde::{Serialize, Serializer};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // full TS log surface
pub enum LogLevel {
    Debug,
    Info,
    Warn,
    Error,
}

impl Serialize for LogLevel {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl LogLevel {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            LogLevel::Debug => "debug",
            LogLevel::Info => "info",
            LogLevel::Warn => "warn",
            LogLevel::Error => "error",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct LogEntry {
    pub ts: String,
    pub level: LogLevel,
    pub component: String,
    pub msg: String,
    #[serde(flatten)]
    pub fields: serde_json::Value,
}

pub type LogSink = std::sync::Arc<dyn Fn(&LogEntry) + Send + Sync>;

static SINK: RwLock<Option<LogSink>> = RwLock::new(None);

/// Install the process-wide log sink. Pass None to restore the default.
///
/// # Panics
///
/// Panics when the sink lock is poisoned.
pub fn set_log_sink(next: Option<LogSink>) {
    *SINK.write().unwrap() = next;
}

/// Install a sink writing each entry to stderr as one JSON line.
pub fn install_stderr_log_sink() {
    set_log_sink(Some(std::sync::Arc::new(|entry: &LogEntry| {
        if let Ok(line) = serde_json::to_string(entry) {
            let _ = writeln!(std::io::stderr().lock(), "{line}");
        }
    })));
}

fn emit(level: LogLevel, component: &str, msg: &str, fields: serde_json::Value) {
    let entry = LogEntry {
        ts: iso_timestamp(),
        level,
        component: component.to_string(),
        msg: msg.to_string(),
        fields,
    };
    let sink = SINK.read().unwrap().clone();
    if let Some(sink) = sink {
        sink(&entry);
    }
}

fn iso_timestamp() -> String {
    // RFC3339 UTC timestamp without external date deps.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let secs = now.as_secs();
    let millis = now.subsec_millis();
    let days = secs / 86_400;
    // u64::MAX / 86_400 is ~2.1e14; the day count always fits i64.
    let (year, month, day) =
        civil_from_days(i64::try_from(days).expect("days since the epoch fit i64"));
    let rem = secs % 86_400;
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{millis:03}Z",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

#[derive(Clone)]
pub struct Logger {
    component: String,
}

#[allow(dead_code)] // full TS log surface
impl Logger {
    pub fn debug(&self, msg: &str, fields: serde_json::Value) {
        emit(LogLevel::Debug, &self.component, msg, fields);
    }
    pub fn info(&self, msg: &str, fields: serde_json::Value) {
        emit(LogLevel::Info, &self.component, msg, fields);
    }
    pub fn warn(&self, msg: &str, fields: serde_json::Value) {
        emit(LogLevel::Warn, &self.component, msg, fields);
    }
    pub fn error(&self, msg: &str, fields: serde_json::Value) {
        emit(LogLevel::Error, &self.component, msg, fields);
    }
}

#[must_use]
pub fn get_logger(component: &str) -> Logger {
    Logger {
        component: component.to_string(),
    }
}
