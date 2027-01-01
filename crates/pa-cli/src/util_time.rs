//! Timestamp helpers for the update flow's status and intent files
//! (`YYYY-MM-DDTHH:MM:SS.mmmZ`, the TS `new Date().toISOString()` shape).

pub use pa_types::time::now_ms;

/// The current instant as ISO-8601 with millisecond precision (the TS `toISOString()` shape the
/// status file records).
#[must_use]
pub fn now_iso8601() -> String {
    pa_daemon::util::iso_from_unix_ms(now_ms())
}
