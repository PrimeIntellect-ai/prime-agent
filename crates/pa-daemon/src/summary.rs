//! Scalar accessors for daemon session summaries.

use serde_json::Value;

pub(crate) fn summary_str<'a>(summary: &'a Value, key: &str) -> &'a str {
    summary.get(key).and_then(Value::as_str).unwrap_or_default()
}

pub(crate) fn summary_u64(summary: &Value, key: &str) -> u64 {
    summary.get(key).and_then(Value::as_u64).unwrap_or_default()
}

pub(crate) fn summary_bool(summary: &Value, key: &str) -> bool {
    summary
        .get(key)
        .and_then(Value::as_bool)
        .unwrap_or_default()
}
