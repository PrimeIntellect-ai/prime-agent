use serde_json::Value;

use crate::models::calculate_cost;
use crate::types::{AssistantContent, StopReason, Usage, UsageCost};
use crate::utils_inner::stream_failure::{
    classify_stream_failure, ProviderError, StreamFailureError, StreamFailureInfo,
    StreamFailureKind,
};

use super::ResponsesStreamProcessor;

impl ResponsesStreamProcessor<'_> {
    /// Record a terminal response's reported usage on the output message: split the token
    /// buckets (#4451), price them at the model's configured rates, then apply the
    /// service-tier hook.
    pub(super) fn record_response_usage(&mut self, response: &Value) {
        if let Some(usage) = response.get("usage") {
            let input_details = usage.get("input_tokens_details");
            let cached_tokens = input_details
                .and_then(|details| details.get("cached_tokens"))
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
            let cache_write_tokens = input_details
                .and_then(|details| details.get("cache_write_tokens"))
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
            let input_tokens = usage
                .get("input_tokens")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
            // OpenAI includes cached and cache-written tokens in input_tokens; subtract
            // both so each bucket is priced at its own rate (#4451).
            self.output.usage = Usage {
                input: input_tokens
                    .saturating_sub(cached_tokens)
                    .saturating_sub(cache_write_tokens),
                output: usage
                    .get("output_tokens")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0),
                cache_read: cached_tokens,
                cache_write: cache_write_tokens,
                total_tokens: usage
                    .get("total_tokens")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0),
                cost: UsageCost::default(),
            };
        }
        calculate_cost(self.model, &mut self.output.usage, None);
        if let Some(apply) = &self.hooks.apply_service_tier_pricing {
            let response_tier = response
                .get("service_tier")
                .and_then(|value| value.as_str())
                .map(std::string::ToString::to_string);
            let request_tier = self.hooks.request_service_tier.map(|tier| {
                serde_json::to_value(tier)
                    .unwrap_or_default()
                    .as_str()
                    .unwrap_or_default()
                    .to_string()
            });
            let service_tier = match &self.hooks.resolve_service_tier {
                Some(resolve) => resolve(response_tier, request_tier),
                None => response_tier.or(request_tier),
            };
            apply(&mut self.output.usage, service_tier);
        }
    }

    /// Retain a `response.failed` event's reported usage on the output message (#4501): the
    /// stream error still surfaces, but the billed tokens and cost are not dropped with it.
    /// A failed event without a usage object invents none. Codex's mapper converts the event
    /// to its own error before the shared processor sees it, so its transport loops call this
    /// directly.
    pub(crate) fn record_failed_response_usage(&mut self, event: &Value) {
        if event.get("type").and_then(serde_json::Value::as_str) != Some("response.failed") {
            return;
        }
        let Some(response) = event.get("response") else {
            return;
        };
        if !response
            .get("usage")
            .is_some_and(serde_json::Value::is_object)
        {
            return;
        }
        self.record_response_usage(response);
    }

    /// Terminal stop reason of the message under construction (read through the processor so
    /// error-path checks can run while the borrow of the output message lives here).
    pub fn stop_reason(&self) -> StopReason {
        self.output.stop_reason
    }

    /// Raw stop-reason string of the message under construction.
    pub fn stop_reason_raw(&self) -> Option<&str> {
        self.output.stop_reason_raw.as_deref()
    }

    /// The TS catch settle: finalize tool-call blocks whose parsed preview may lag the accumulated
    /// text under the growth throttle. The outer providers call this on their error paths before
    /// the error event carries the message.
    pub fn settle_partial_tool_calls(&mut self) {
        for slot in self.slots.values_mut() {
            let Some(parsed) = slot.partial_json.flush() else {
                continue;
            };
            if let Some(AssistantContent::ToolCall(tool_call)) =
                self.output.content.get_mut(slot.content_index)
            {
                tool_call.arguments = parsed.as_object().cloned().unwrap_or_default();
            }
        }
    }

    /// Check invariants after the stream ended (port of the trailing checks).
    pub fn finish(&self) -> Result<(), ProviderError> {
        if self.model.provider == "xai" && !self.saw_terminal_response {
            return Err(ProviderError::StreamFailure(StreamFailureError {
                message: "xAI Responses stream ended before a terminal response event".to_string(),
                info: StreamFailureInfo {
                    kind: StreamFailureKind::Unknown,
                    ..StreamFailureInfo::unknown()
                },
            }));
        }
        Ok(())
    }
}

pub(super) fn map_responses_stop_reason(status: Option<&str>) -> StopReason {
    match status {
        None | Some("completed" | "in_progress" | "queued") => StopReason::Stop,
        Some("incomplete") => StopReason::Length,
        Some(_) => StopReason::Error,
    }
}

/// Largest compact-JSON form of a redacted error event kept in a diagnostic, in bytes.
pub(super) const RESPONSES_ERROR_RAW_SNIPPET_BYTES: usize = 512;

/// Explicit allowlist of safe scalar metadata keys retained when an `error` SSE
/// event carries no recognizable `code`, `message`, or `type`. Unrecognized
/// fields and their values are omitted so raw upstream headers/payloads never
/// leak into RPC error diagnostics.
const RESPONSES_ERROR_SAFE_FIELDS: &[&str] = &[
    "type",
    "code",
    "message",
    "param",
    "status",
    "event_id",
    "sequence_number",
];

struct ResponsesErrorDetails {
    code: Option<String>,
    message: Option<String>,
    error_type: Option<String>,
    param: Option<String>,
}

/// Read one error detail from an error event object, accepting string or numeric values and
/// skipping blank strings and nulls.
fn responses_error_field(object: Option<&Value>, key: &str) -> Option<String> {
    let field = object?.get(key)?;
    match field {
        Value::String(text) if !text.is_empty() => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

/// Collect the diagnostic fields of an `error` SSE event. The `openai` API puts `code`,
/// `message`, and `param` at the top level; gateways often nest them under an `error` object
/// instead. The
/// top-level `type` is the SSE event discriminator, so a nested error type wins there and the
/// bare `error` discriminator is never reported as a provider type.
fn responses_error_details(event: &Value) -> ResponsesErrorDetails {
    let nested = event.get("error").filter(|error| error.is_object());
    ResponsesErrorDetails {
        code: responses_error_field(Some(event), "code")
            .or_else(|| responses_error_field(nested, "code")),
        message: responses_error_field(Some(event), "message")
            .or_else(|| responses_error_field(nested, "message")),
        error_type: responses_error_field(nested, "type")
            .or_else(|| responses_error_field(Some(event), "type"))
            .filter(|error_type| error_type != "error"),
        param: responses_error_field(Some(event), "param")
            .or_else(|| responses_error_field(nested, "param")),
    }
}

fn redact_responses_error_object(
    object: &serde_json::Map<String, Value>,
    allow_nested_error: bool,
) -> serde_json::Map<String, Value> {
    let mut redacted = serde_json::Map::new();
    for &key in RESPONSES_ERROR_SAFE_FIELDS {
        if let Some(value) = object.get(key) {
            if matches!(
                value,
                Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_)
            ) {
                redacted.insert(key.to_string(), value.clone());
            }
        }
    }
    if allow_nested_error {
        if let Some(Value::Object(nested)) = object.get("error") {
            redacted.insert(
                "error".to_string(),
                Value::Object(redact_responses_error_object(nested, false)),
            );
        }
    }
    redacted
}

/// Compact JSON form of the redacted error event, keeping only allowlisted
/// metadata fields and bounded to [`RESPONSES_ERROR_RAW_SNIPPET_BYTES`] so an
/// unrecognized shape still leaves a diagnosable trace without leaking raw
/// unknown fields.
fn responses_error_redacted_snippet(event: &Value) -> Option<String> {
    let redacted = match event.as_object() {
        Some(object) => Value::Object(redact_responses_error_object(object, true)),
        None => Value::Object(serde_json::Map::new()),
    };
    let compact = serde_json::to_string(&redacted).ok()?;
    if compact.len() <= RESPONSES_ERROR_RAW_SNIPPET_BYTES {
        return Some(compact);
    }
    let mut end = RESPONSES_ERROR_RAW_SNIPPET_BYTES;
    while end > 0 && !compact.is_char_boundary(end) {
        end -= 1;
    }
    Some(format!("{}\u{2026}", &compact[..end]))
}

/// Build the stream failure for an `error` SSE event, preserving valid provider code/message
/// values and never rendering a blank diagnostic: an event with no recognizable code, message,
/// or type falls back to a bounded, allowlist-redacted snippet.
pub(super) fn responses_error_stream_failure(event: &Value) -> StreamFailureError {
    use std::fmt::Write as _;
    let details = responses_error_details(event);
    let raw_snippet = responses_error_redacted_snippet(event);
    let provider_error_type = details.code.clone().or_else(|| details.error_type.clone());
    let mut message = match (&details.code, &details.message) {
        (Some(code), Some(text)) => format!("Error Code {code}: {text}"),
        (Some(code), None) => format!("Error Code {code}"),
        (None, Some(text)) => format!("Error: {text}"),
        (None, None) => String::new(),
    };
    let mut extras: Vec<String> = Vec::new();
    if let Some(error_type) = &details.error_type {
        if message.is_empty() {
            message = format!("Error type {error_type}");
        } else {
            extras.push(format!("type {error_type}"));
        }
    }
    if let Some(param) = &details.param {
        extras.push(format!("param {param}"));
    }
    if message.is_empty() {
        message = format!(
            "Error event with no code or message: {}",
            raw_snippet.as_deref().unwrap_or("{}")
        );
    } else if !extras.is_empty() {
        let _ = write!(message, " ({})", extras.join(", "));
    }
    // A numeric code in the HTTP status range is a gateway echoing that status: feed it to the
    // status arms so rate-limit and server failures classify. Other numeric codes (e.g. `1001`)
    // are gateway-specific and stay unclassified. The code classifies first and a nested error
    // type is the fallback, so a gateway `type` is not ignored whenever a code is present.
    let status = details
        .code
        .as_deref()
        .and_then(|code| code.parse::<u16>().ok())
        .filter(|status| (100..=599).contains(status));
    let kind = match classify_stream_failure(details.code.as_deref(), status) {
        StreamFailureKind::Unknown => {
            classify_stream_failure(details.error_type.as_deref(), status)
        }
        kind => kind,
    };
    StreamFailureError {
        message,
        info: StreamFailureInfo {
            kind,
            provider_error_type,
            status,
            raw: if details.code.is_none() && details.message.is_none() {
                raw_snippet
            } else {
                None
            },
            ..StreamFailureInfo::unknown()
        },
    }
}
