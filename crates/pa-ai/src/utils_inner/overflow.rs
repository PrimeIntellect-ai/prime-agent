use regex::Regex;
use std::sync::OnceLock;

use crate::types::{AssistantContent, AssistantMessage, StopReason};

fn overflow_patterns() -> &'static Vec<Regex> {
    static PATTERNS: OnceLock<Vec<Regex>> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        [
            r"prompt is too long",
            r"request_too_large",
            r"input is too long for requested model",
            r"exceeds the context window",
            r"(?i)input token count.*exceeds the maximum",
            r"(?i)maximum prompt length is \d+",
            r"(?i)reduce the length of the messages",
            r"(?i)maximum context length is \d+ tokens",
            r"(?i)exceeds the model's maximum context length",
            r"(?i)exceeds the limit of \d+",
            r"(?i)exceeds the available context size",
            r"(?i)greater than the context length",
            r"(?i)context window exceeds limit",
            r"(?i)exceeded model token limit",
            r"(?i)too large for model with \d+ maximum context length",
            r"(?i)model_context_window_exceeded",
            r"(?i)combined input and output tokens",
            r"(?i)accepts at most \d+ combined",
            r"(?i)reduce the input length or requested output length",
            r"(?i)prompt too long; exceeded (?:max )?context length",
            r"(?i)context[_ ]length[_ ]exceeded",
            r"(?i)too many tokens",
            r"(?i)token limit exceeded",
            r"(?i)^4(?:00|13)\s*(?:status code)?\s*\(no body\)",
            // Any HTTP 413 is a request-size overflow regardless of provider or body
            // wording: an oversized request body can never succeed on retry, so
            // it belongs with the compact-and-retry arm, not the error ladder.
            // The primary claim is the structured status on the
            // `provider_stream_failure` diagnostic (`is_context_overflow` reads
            // it); the arms below cover message-text-only paths - the
            // SDK-composed `"413 <body>"`, the `"X API error (413): ..."`
            // composition, and the 413 wording families.
            r"(?i)^(?:[\w -]+ API error \(413\):|413(?:\s|:|$))",
            // "413 Request Entity Too Large" (nginx), "request entity too large"
            // (express/body-parser), "request body too large" (Go MaxBytesReader).
            r"(?i)request[_ ](?:body|entity)[_ ](?:is[_ ])?too[_ ]large",
            r"(?i)exceeds the body size limit",
            r"(?i)payload too large", // the HTTP 413 reason phrase
        ]
        .iter()
        .map(|pattern| Regex::new(pattern).expect("static regex"))
        .collect()
    })
}

fn non_overflow_patterns() -> &'static Vec<Regex> {
    static PATTERNS: OnceLock<Vec<Regex>> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        [
            r"(?i)^(Throttling error|Service unavailable):",
            r"(?i)rate limit",
            r"(?i)too many requests",
        ]
        .iter()
        .map(|pattern| Regex::new(pattern).expect("static regex"))
        .collect()
    })
}

fn stream_failure_status(message: &AssistantMessage) -> Option<u16> {
    message
        .diagnostics
        .as_ref()?
        .iter()
        .find(|diagnostic| diagnostic.type_ == "provider_stream_failure")
        .and_then(|diagnostic| diagnostic.details.as_ref())
        .and_then(|details| details.get("status"))
        .and_then(serde_json::Value::as_u64)
        .and_then(|status| u16::try_from(status).ok())
}

#[must_use]
pub fn is_context_overflow(message: &AssistantMessage, context_window: Option<u64>) -> bool {
    if message.stop_reason == StopReason::Error {
        // A 413 recorded on the failure diagnostic is the request-size overflow regardless of
        if stream_failure_status(message) == Some(413) {
            return true;
        }
        if let Some(error_message) = &message.error_message {
            let is_non_overflow = non_overflow_patterns()
                .iter()
                .any(|p| p.is_match(error_message));
            if !is_non_overflow
                && overflow_patterns()
                    .iter()
                    .any(|p| p.is_match(error_message))
            {
                return true;
            }
        }
    }

    if let Some(context_window) = context_window {
        if message.stop_reason == StopReason::Stop {
            let input_tokens = message.usage.input + message.usage.cache_read;
            if input_tokens > context_window {
                return true;
            }
        }

        // Length-stop overflow (Xiaomi MiMo style): server truncates oversized input to fit the
        // context window, leaving no room for output.
        if message.stop_reason == StopReason::Length && message.usage.output == 0 {
            let input_tokens = message.usage.input + message.usage.cache_read;
            // The 0.99 ratio threshold is the TS port's f64 comparison; token counts sit far below 2^53.
            #[allow(clippy::cast_precision_loss)]
            if (input_tokens as f64) >= context_window as f64 * 0.99 {
                return true;
            }
        }
    }

    false
}

#[must_use]
pub fn error_message_has_overflow(error_message: &str) -> bool {
    let is_non_overflow = non_overflow_patterns()
        .iter()
        .any(|p| p.is_match(error_message));
    !is_non_overflow
        && overflow_patterns()
            .iter()
            .any(|p| p.is_match(error_message))
}

#[allow(dead_code)]
fn content_text(message: &AssistantMessage) -> String {
    message
        .content
        .iter()
        .map(|block| match block {
            AssistantContent::Text(text) => text.text.clone(),
            _ => String::new(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{Usage, UsageCost};
    use crate::utils_inner::stream_failure::{
        format_stream_failure_message, record_stream_failure, ProviderError,
    };
    use serde_json::Map;
    use std::collections::HashMap;

    fn message(
        stop_reason: StopReason,
        error_message: Option<&str>,
        usage: Usage,
    ) -> AssistantMessage {
        AssistantMessage {
            content: Vec::new(),
            api: "openai-completions".into(),
            provider: "test".into(),
            model: "m".into(),
            response_model: None,
            response_id: None,
            diagnostics: None,
            usage,
            stop_reason,
            stop_reason_raw: None,
            error_message: error_message.map(std::string::ToString::to_string),
            timestamp: 0,
            rest: Map::default(),
        }
    }

    fn usage(input: u64, output: u64, cache_read: u64) -> Usage {
        Usage {
            input,
            output,
            cache_read,
            cache_write: 0,
            total_tokens: input + output + cache_read,
            cost: UsageCost::default(),
        }
    }

    #[test]
    fn detects_error_overflow() {
        // The Anthropic wording, the live Prime Inference combined input + output 400 (no
        // single-part wording matches an older pattern), and its remedy text alone.
        for text in [
            "prompt is too long: 213462 tokens > 200000 maximum",
            "Error: 400 This model configuration accepts at most 1048576 combined input and output tokens. However, your request has 1017457 input tokens and asks for 32000 output tokens (1049457 tokens total). Please reduce the input length or requested output length and try again.",
            "400: Please reduce the input length or requested output length and try again.",
        ] {
            let m = message(StopReason::Error, Some(text), usage(0, 0, 0));
            assert!(is_context_overflow(&m, None), "{text}");
            assert!(error_message_has_overflow(text), "{text}");
        }
    }

    #[test]
    fn excludes_rate_limit_noise() {
        let m = message(
            StopReason::Error,
            Some("Throttling error: Too many tokens, please wait before trying again."),
            usage(0, 0, 0),
        );
        assert!(!is_context_overflow(&m, None));
        let m = message(StopReason::Stop, None, usage(100, 10, 0));
        assert!(!is_context_overflow(&m, Some(100_000)));
    }

    #[test]
    fn detects_silent_overflow() {
        let m = message(StopReason::Stop, None, usage(100_001, 10, 0));
        assert!(is_context_overflow(&m, Some(100_000)));
        let m = message(StopReason::Length, None, usage(99_500, 0, 0));
        assert!(is_context_overflow(&m, Some(100_000)));
    }

    #[test]
    fn four13_status_prefix_classifies() {
        let live = message(
            StopReason::Error,
            Some("413 Hosted decision request exceeds the body size limit."),
            usage(0, 0, 0),
        );
        assert!(is_context_overflow(&live, Some(1_048_576)));
        assert!(error_message_has_overflow(
            live.error_message.as_deref().unwrap()
        ));

        // The same status arm covers the bodyless 413 and providers whose
        // message carries the status inside a prefix instead of at the start.
        for text in [
            "413 status code (no body)",
            "413 Content Too Large",
            "Mistral API error (413): API error occurred: Status 413. Body: \"\"",
        ] {
            let m = message(StopReason::Error, Some(text), usage(0, 0, 0));
            assert!(is_context_overflow(&m, None), "unrecognized: {text}");
        }

        // A typed 413 through the real provider terminal path: `from_http_status_body` rewrites
        // the message to `Provider rejected the request (<type>, 413): <detail>`, which the
        // status-prefix arm misses, so the status recorded on the `provider_stream_failure`
        // diagnostic must claim it, whatever the detail wording.
        for detail in [
            "Request entity too large",
            "upload exceeds the allowed size",
        ] {
            let error = ProviderError::from_http_status_body(
                413,
                &format!(
                    r#"{{"type":"error","error":{{"type":"invalid_request_error","message":"{detail}"}}}}"#
                ),
                HashMap::default(),
            );
            let text = format_stream_failure_message(&error);
            let mut m = message(StopReason::Error, Some(&text), usage(0, 0, 0));
            record_stream_failure(
                ("anthropic", "claude-sonnet-4-5", "anthropic"),
                &mut m,
                &error,
            );
            assert!(is_context_overflow(&m, None), "{text}");
        }
    }

    #[test]
    fn byte_oversize_wordings_classify() {
        for text in [
            "Request body too large",
            "Request body is too large",
            "payload too large",
            "Request entity too large",
            "Hosted decision request exceeds the body size limit.",
            r#"{"code":"request_body_too_large","message":"request body too large"}"#,
        ] {
            let m = message(StopReason::Error, Some(text), usage(0, 0, 0));
            assert!(is_context_overflow(&m, None), "unrecognized: {text}");
        }
    }

    #[test]
    fn byte_oversize_negatives_stay_out() {
        for text in [
            "429 Rate limit: too many requests, retry later",
            "4131 tokens remaining in the window",
        ] {
            let m = message(StopReason::Error, Some(text), usage(0, 0, 0));
            assert!(!is_context_overflow(&m, None), "false positive: {text}");
        }

        let error = ProviderError::from_http_status_body(
            500,
            r#"{"type":"error","error":{"type":"server_error","message":"internal failure"}}"#,
            HashMap::default(),
        );
        let text = format_stream_failure_message(&error);
        assert_eq!(
            text,
            "Provider server error (server_error, 500): internal failure",
        );
        let mut m = message(StopReason::Error, Some(&text), usage(0, 0, 0));
        record_stream_failure(
            ("anthropic", "claude-sonnet-4-5", "anthropic"),
            &mut m,
            &error,
        );
        assert!(!is_context_overflow(&m, None));
    }
}
