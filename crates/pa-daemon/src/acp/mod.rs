mod config_options;
pub mod daemon;
mod jsonrpc;
mod mcp;
mod meta;
mod producer;
mod sessions;
mod types;
mod wire_config;
mod wire_events;

use std::path::{Path, PathBuf};

use serde_json::{json, Value};

fn internal_error(id: &Value, details: &str) -> Value {
    jsonrpc::error_response(
        id,
        jsonrpc::INTERNAL_ERROR,
        "Internal error",
        Some(&json!({ "details": details })),
    )
}

fn turn_failure_error(id: &Value, failure: &str, details: &str) -> Value {
    let classification = pa_core::session_engine::error_classify::classify_error_message(failure);
    let context_overflow = pa_ai::utils::overflow::error_message_has_overflow(failure);
    let kind = if context_overflow {
        "context_limit"
    } else if classification.is_model_transport() {
        "model_transport"
    } else {
        classification.category
    };
    let category = if context_overflow {
        kind
    } else {
        classification.category
    };
    jsonrpc::error_response(
        id,
        jsonrpc::INTERNAL_ERROR,
        "Internal error",
        Some(&json!({
            "details": details,
            "kind": kind,
            "category": category,
            "retryable": kind == "model_transport",
        })),
    )
}

fn same_cwd(requested: &Path, actual: &Path) -> bool {
    let canonical = |path: &Path| -> PathBuf {
        std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
    };
    let requested = canonical(requested);
    let actual = canonical(actual);
    if requested == actual {
        return true;
    }
    #[cfg(unix)]
    {
        let identity = |path: &Path| -> Option<(u64, u64)> {
            use std::os::unix::fs::MetadataExt;
            let metadata = std::fs::metadata(path).ok()?;
            if metadata.dev() == 0 || metadata.ino() == 0 {
                return None;
            }
            Some((metadata.dev(), metadata.ino()))
        };
        if let (Some(left), Some(right)) = (identity(&requested), identity(&actual)) {
            return left == right;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn error_data(failure: &str) -> Value {
        turn_failure_error(&json!(1), failure, "prime-agent turn failed")["error"]["data"].clone()
    }

    #[test]
    fn transport_failures_carry_the_model_transport_contract() {
        for failure in [
            "ECONNRESET: model connection reset mid-stream",
            "Connection error.",
            "Request timed out.",
        ] {
            let data = error_data(failure);
            assert_eq!(data["kind"], "model_transport", "{failure}: {data}");
            assert_eq!(data["retryable"], true, "{failure}: {data}");
            assert_eq!(data["details"], "prime-agent turn failed");
        }
        let network = error_data("ECONNRESET: model connection reset mid-stream");
        assert_eq!(network["category"], "network");
        let timeout = error_data("Request timed out.");
        assert_eq!(timeout["category"], "timeout");
    }

    #[test]
    fn only_model_transport_is_retryable() {
        for failure in [
            "API Error: 429 rate limit exceeded",
            "402 insufficient credits",
            "401 unauthorized",
            "Provider server error",
        ] {
            let data = error_data(failure);
            assert_eq!(data["retryable"], false, "{failure}: {data}");
            assert_ne!(data["kind"], "model_transport", "{failure}: {data}");
        }
        let rate_limited = error_data("API Error: 429 rate limit exceeded");
        assert_eq!(rate_limited["kind"], "rate_limit");
        assert_eq!(rate_limited["category"], "rate_limit");
        let auth = error_data("401 unauthorized");
        assert_eq!(auth["kind"], "authentication");
        assert_eq!(auth["category"], "authentication");
    }

    #[test]
    fn context_overflow_keeps_the_context_limit_kind() {
        let data = error_data("prompt is too long: 213462 tokens > 200000 maximum");
        assert_eq!(data["kind"], "context_limit");
        assert_eq!(data["category"], "context_limit");
        assert_eq!(data["retryable"], false);
        let data = error_data("context_length_exceeded");
        assert_eq!(data["kind"], "context_limit");
        assert_eq!(data["retryable"], false);
    }

    #[test]
    fn an_http_408_is_a_provider_category_not_transport() {
        let data = error_data("408 Request Timeout");
        assert_eq!(data["kind"], "timeout");
        assert_eq!(data["category"], "timeout");
        assert_eq!(data["retryable"], false);
    }

    #[test]
    fn unclassified_and_link_failures_are_classified_not_retryable() {
        for failure in [
            "Prompt cannot be empty",
            "the daemon connection closed mid-request",
            "an opaque harness crash",
            "Failed to publish ACP completion",
        ] {
            let data = error_data(failure);
            assert_eq!(data["kind"], "other", "{failure}: {data}");
            assert_eq!(data["category"], "other", "{failure}: {data}");
            assert_eq!(data["retryable"], false, "{failure}: {data}");
        }
    }
}
