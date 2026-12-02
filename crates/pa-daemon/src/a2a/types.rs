//! The A2A 1.0 wire types the server reads and writes (the `ProtoJSON` form
//! of the specification's protobuf messages): `camelCase` fields,
//! `SCREAMING_SNAKE` enum values, and every `oneof` as a single member
//! named by its field.
//!
//! Source: <https://a2a-protocol.org/latest/specification/>

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Opt-in A2A 1.0 extension URI for structured Prime Agent execution traces.
pub const TRACE_V1_EXTENSION_URI: &str = "https://primeintellect.ai/a2a/extensions/trace-v1";

/// Semantic-edges metadata key carried in the `trace` artifact when available.
pub const ACP_SEMANTIC_EDGES_METADATA_KEY: &str = "ai.prime.acp/semantic-edges-v1";

/// Extensions negotiated via the `A2A-Extensions` HTTP request header.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NegotiatedExtensions {
    pub trace_v1: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TaskState {
    #[serde(rename = "TASK_STATE_SUBMITTED")]
    Submitted,
    #[serde(rename = "TASK_STATE_WORKING")]
    Working,
    #[serde(rename = "TASK_STATE_COMPLETED")]
    Completed,
    #[serde(rename = "TASK_STATE_FAILED")]
    Failed,
    #[serde(rename = "TASK_STATE_CANCELED")]
    Canceled,
    #[serde(rename = "TASK_STATE_INPUT_REQUIRED")]
    InputRequired,
    #[serde(rename = "TASK_STATE_REJECTED")]
    Rejected,
    #[serde(rename = "TASK_STATE_AUTH_REQUIRED")]
    AuthRequired,
}

impl TaskState {
    /// The terminal states: a task accepts no more work and its streams
    /// close.
    #[must_use]
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Failed | Self::Canceled | Self::Rejected
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Role {
    #[serde(rename = "ROLE_USER")]
    User,
    #[serde(rename = "ROLE_AGENT")]
    Agent,
}

/// One message part: exactly one of `text`, `raw`, `url`, `data`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Part {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<BTreeMap<String, Value>>,
}

impl Part {
    #[must_use]
    pub fn text(text: impl Into<String>) -> Self {
        Part {
            text: Some(text.into()),
            raw: None,
            url: None,
            data: None,
            filename: None,
            media_type: None,
            metadata: None,
        }
    }

    #[must_use]
    pub fn data(data: Value) -> Self {
        Part {
            text: None,
            raw: None,
            url: None,
            data: Some(data),
            filename: None,
            media_type: None,
            metadata: None,
        }
    }

    fn content_members(&self) -> usize {
        usize::from(self.text.is_some())
            + usize::from(self.raw.is_some())
            + usize::from(self.url.is_some())
            + usize::from(self.data.is_some())
    }
}

/// Why a message's parts cannot become a prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PartsError {
    /// No parts, an invalid part, or no text at all (-32602).
    Invalid(&'static str),
    /// A valid non-text part (-32005: the card declares text input only).
    NotText,
}

/// The prompt text of a message: its text parts joined by newlines.
pub fn prompt_text(parts: &[Part]) -> Result<String, PartsError> {
    if parts.is_empty() {
        return Err(PartsError::Invalid("message.parts must not be empty"));
    }
    if parts.iter().any(|part| part.content_members() != 1) {
        return Err(PartsError::Invalid(
            "each part must contain exactly one of text, raw, url, data",
        ));
    }
    let texts: Option<Vec<&str>> = parts.iter().map(|part| part.text.as_deref()).collect();
    let text = texts.ok_or(PartsError::NotText)?.join("\n");
    if text.trim().is_empty() {
        return Err(PartsError::Invalid("the message carries no text"));
    }
    Ok(text)
}

/// Why a message answering `TASK_STATE_INPUT_REQUIRED` cannot select an option.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChoiceSelectionError {
    /// Missing, malformed, ambiguous, or out-of-range selection (-32602).
    Invalid(String),
    /// A `raw` or `url` part (-32005).
    UnsupportedMedia,
}

/// Parse an option index (0-based) from an A2A message answering a pending
/// `rlm.ask_user_choice` question. Accepts either:
/// - a structured `Part::data` object containing integer `choiceIndex` or
///   `optionIndex` (optionally verifying `choiceId`), or
/// - text matching an exact option label or a 0-based numeric index.
pub fn parse_choice_selection(
    parts: &[Part],
    options: &[String],
    expected_choice_id: &str,
) -> Result<usize, ChoiceSelectionError> {
    if parts.is_empty() {
        return Err(ChoiceSelectionError::Invalid(
            "message.parts must not be empty".to_string(),
        ));
    }
    if parts.iter().any(|part| part.content_members() != 1) {
        return Err(ChoiceSelectionError::Invalid(
            "each part must contain exactly one of text, raw, url, data".to_string(),
        ));
    }
    if parts
        .iter()
        .any(|part| part.raw.is_some() || part.url.is_some())
    {
        return Err(ChoiceSelectionError::UnsupportedMedia);
    }
    let data_parts: Vec<&Value> = parts.iter().filter_map(|part| part.data.as_ref()).collect();
    if !data_parts.is_empty() {
        if data_parts.len() > 1 {
            return Err(ChoiceSelectionError::Invalid(
                "expected a single data part for choice selection".to_string(),
            ));
        }
        let Some(object) = data_parts[0].as_object() else {
            return Err(ChoiceSelectionError::Invalid(
                "data part must be a JSON object with choiceIndex or optionIndex".to_string(),
            ));
        };
        if let Some(choice_id) = object.get("choiceId") {
            match choice_id.as_str() {
                Some(id) if id == expected_choice_id => {}
                Some(_) => {
                    return Err(ChoiceSelectionError::Invalid(
                        "choiceId does not match the pending choice".to_string(),
                    ));
                }
                None => {
                    return Err(ChoiceSelectionError::Invalid(
                        "choiceId must be a string".to_string(),
                    ));
                }
            }
        }
        let parse_index_field =
            |field: &str, value: &Value| -> Result<usize, ChoiceSelectionError> {
                if let Some(index) = value.as_u64() {
                    usize::try_from(index).map_err(|_| {
                        ChoiceSelectionError::Invalid(format!(
                            "{field} {index} is out of range for {} options (0..={})",
                            options.len(),
                            options.len().saturating_sub(1)
                        ))
                    })
                } else if let Some(negative) = value.as_i64() {
                    Err(ChoiceSelectionError::Invalid(format!(
                        "{field} {negative} is out of range for {} options (0..={})",
                        options.len(),
                        options.len().saturating_sub(1)
                    )))
                } else {
                    Err(ChoiceSelectionError::Invalid(format!(
                        "{field} must be a non-negative integer"
                    )))
                }
            };
        let index = match (object.get("choiceIndex"), object.get("optionIndex")) {
            (Some(choice_index), Some(option_index)) => {
                let ci = parse_index_field("choiceIndex", choice_index)?;
                let oi = parse_index_field("optionIndex", option_index)?;
                if ci != oi {
                    return Err(ChoiceSelectionError::Invalid(
                        "choiceIndex and optionIndex must agree when both are provided".to_string(),
                    ));
                }
                ci
            }
            (Some(choice_index), None) => parse_index_field("choiceIndex", choice_index)?,
            (None, Some(option_index)) => parse_index_field("optionIndex", option_index)?,
            (None, None) => {
                return Err(ChoiceSelectionError::Invalid(
                    "data part must include an integer choiceIndex or optionIndex".to_string(),
                ));
            }
        };
        if index >= options.len() {
            return Err(ChoiceSelectionError::Invalid(format!(
                "selection index {index} is out of range for {} options (0..={})",
                options.len(),
                options.len().saturating_sub(1)
            )));
        }
        return Ok(index);
    }

    let joined = parts
        .iter()
        .filter_map(|part| part.text.as_deref())
        .collect::<Vec<_>>()
        .join(
            "
",
        );
    let trimmed = joined.trim();
    if trimmed.is_empty() {
        return Err(ChoiceSelectionError::Invalid(
            "the message carries no selection".to_string(),
        ));
    }
    if let Some(index) = options.iter().position(|option| option == trimmed) {
        return Ok(index);
    }
    if let Ok(index) = trimmed.parse::<usize>() {
        if index < options.len() {
            return Ok(index);
        }
        return Err(ChoiceSelectionError::Invalid(format!(
            "selection index {index} is out of range for {} options (0..={})",
            options.len(),
            options.len().saturating_sub(1)
        )));
    }
    if let Ok(negative) = trimmed.parse::<i64>() {
        return Err(ChoiceSelectionError::Invalid(format!(
            "selection index {negative} is out of range for {} options (0..={})",
            options.len(),
            options.len().saturating_sub(1)
        )));
    }
    Err(ChoiceSelectionError::Invalid(format!(
        "selection {trimmed:?} does not match any option index (0..={}) or option label",
        options.len().saturating_sub(1)
    )))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Message {
    pub message_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    pub role: Role,
    pub parts: Vec<Part>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<BTreeMap<String, Value>>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskStatus {
    pub state: TaskState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<Message>,
    pub timestamp: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Artifact {
    pub artifact_id: String,
    pub name: String,
    pub parts: Vec<Part>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<BTreeMap<String, Value>>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Task {
    pub id: String,
    pub context_id: String,
    pub status: TaskStatus,
    /// `None` omits the field (a `ListTasks` row without `includeArtifacts`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artifacts: Option<Vec<Artifact>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub history: Vec<Message>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskStatusUpdateEvent {
    pub task_id: String,
    pub context_id: String,
    pub status: TaskStatus,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskArtifactUpdateEvent {
    pub task_id: String,
    pub context_id: String,
    pub artifact: Artifact,
    pub append: bool,
    pub last_chunk: bool,
}

/// The opening `task` frame is written from the snapshot.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum StreamResponse {
    StatusUpdate(TaskStatusUpdateEvent),
    ArtifactUpdate(TaskArtifactUpdateEvent),
}

/// One broadcast stream frame tagged with the optional extension that gates it.
/// Frames with `extension: None` go to every subscriber; frames tagged with an
/// extension URI are delivered only to streams that negotiated that extension.
#[derive(Debug, Clone, PartialEq)]
pub struct StreamEvent {
    pub frame: StreamResponse,
    pub extension: Option<&'static str>,
}

impl StreamEvent {
    #[must_use]
    pub fn core(frame: StreamResponse) -> Self {
        Self {
            frame,
            extension: None,
        }
    }

    #[must_use]
    pub fn trace(frame: StreamResponse) -> Self {
        Self {
            frame,
            extension: Some(TRACE_V1_EXTENSION_URI),
        }
    }
}

/// Token usage from one settled assistant `message_end` event.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AssistantUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_read_tokens: Option<u64>,
    pub cached_write_tokens: Option<u64>,
    pub total_tokens: u64,
}

/// Extract token usage and optional cost delta from a valid assistant
/// `message_end` event (skipping aborted/error stops via `pa_types::usage`).
#[must_use]
pub fn extract_assistant_usage(event: &Value) -> Option<(AssistantUsage, Option<f64>)> {
    if event.get("type").and_then(Value::as_str) != Some("message_end") {
        return None;
    }
    let message = event.get("message")?;
    let usage = pa_types::usage::valid_assistant_usage(message)?;
    let input_tokens = usage.get("input").and_then(Value::as_u64).unwrap_or(0);
    let output_tokens = usage.get("output").and_then(Value::as_u64).unwrap_or(0);
    let cached_read_tokens = usage.get("cacheRead").and_then(Value::as_u64);
    let cached_write_tokens = usage.get("cacheWrite").and_then(Value::as_u64);
    let total_tokens = pa_types::usage::calculate_context_tokens(&usage);
    let cost_delta = usage
        .get("cost")
        .and_then(|cost| cost.get("total"))
        .and_then(Value::as_f64)
        .filter(|amount| amount.is_finite() && *amount >= 0.0);
    Some((
        AssistantUsage {
            input_tokens,
            output_tokens,
            cached_read_tokens,
            cached_write_tokens,
            total_tokens,
        },
        cost_delta,
    ))
}

/// Accumulated token usage and cost for one settled A2A task (exposed only when
/// `trace-v1` is negotiated).
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskTraceUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cached_read_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cached_write_tokens: Option<u64>,
    pub total_tokens: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SendMessageRequest {
    pub message: Message,
    #[serde(default)]
    pub configuration: Option<SendMessageConfiguration>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SendMessageConfiguration {
    #[serde(default)]
    pub accepted_output_modes: Vec<String>,
    #[serde(default)]
    pub task_push_notification_config: Option<Value>,
    #[serde(default)]
    pub history_length: Option<u32>,
    #[serde(default)]
    pub return_immediately: bool,
}

impl SendMessageConfiguration {
    /// Whether the client takes `media_type` in the reply; no list takes
    /// anything.
    #[must_use]
    pub fn accepts_output(&self, media_type: &str) -> bool {
        self.accepted_output_modes.is_empty()
            || self.accepted_output_modes.iter().any(|mode| {
                mode.split(';')
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .eq_ignore_ascii_case(media_type)
            })
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskQuery {
    pub id: String,
    #[serde(default)]
    pub history_length: Option<u32>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListTasksParams {
    #[serde(default)]
    pub context_id: Option<String>,
    #[serde(default)]
    pub status: Option<TaskState>,
    #[serde(default)]
    pub page_size: Option<u32>,
    #[serde(default)]
    pub page_token: Option<String>,
    #[serde(default)]
    pub history_length: Option<u32>,
    #[serde(default)]
    pub status_timestamp_after: Option<String>,
    #[serde(default)]
    pub include_artifacts: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ListTasksResponse {
    pub tasks: Vec<Task>,
    pub next_page_token: String,
    pub page_size: u32,
    pub total_size: u32,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn prompt_text_joins_text_parts_and_classifies_the_rest() {
        let text = |value: Value| serde_json::from_value::<Part>(value).unwrap();
        assert_eq!(
            prompt_text(&[
                text(json!({"text": "Translate:"})),
                text(json!({"text": "Hi"}))
            ]),
            Ok("Translate:\nHi".to_string())
        );
        assert_eq!(
            prompt_text(&[text(json!({"raw": "aGk=", "mediaType": "image/png"}))]),
            Err(PartsError::NotText)
        );
        assert!(matches!(prompt_text(&[]), Err(PartsError::Invalid(_))));
        assert!(matches!(
            prompt_text(&[text(json!({"text": "a", "url": "https://x"}))]),
            Err(PartsError::Invalid(_))
        ));
        assert!(matches!(
            prompt_text(&[text(json!({"text": "  "}))]),
            Err(PartsError::Invalid(_))
        ));
    }

    #[test]
    fn parse_choice_selection_accepts_data_indices_numeric_text_and_exact_labels() {
        let options = vec!["Postgres".to_string(), "SQLite".to_string()];
        assert_eq!(
            parse_choice_selection(&[Part::data(json!({"choiceIndex": 1}))], &options, "c-1"),
            Ok(1)
        );
        assert_eq!(
            parse_choice_selection(
                &[Part::data(json!({"choiceId": "c-1", "optionIndex": 0}))],
                &options,
                "c-1"
            ),
            Ok(0)
        );
        assert_eq!(
            parse_choice_selection(&[Part::text(" 1 ")], &options, "c-1"),
            Ok(1)
        );
        assert_eq!(
            parse_choice_selection(&[Part::text("SQLite")], &options, "c-1"),
            Ok(1)
        );
        // Exact label match takes precedence when labels themselves look numeric.
        let numeric_labels = vec!["1".to_string(), "2".to_string()];
        assert_eq!(
            parse_choice_selection(&[Part::text("1")], &numeric_labels, "c-1"),
            Ok(0)
        );
        for invalid in [
            vec![],
            vec![Part::text("  ")],
            vec![Part::text("2")],
            vec![Part::text("-1")],
            vec![Part::text("MySQL")],
            vec![Part::data(json!({"choiceIndex": 2}))],
            vec![Part::data(json!({"choiceIndex": -1}))],
            vec![Part::data(json!({"choiceIndex": "0"}))],
            vec![Part::data(json!({"choiceIndex": 0, "optionIndex": 1}))],
            vec![Part::data(json!({"choiceId": "wrong", "choiceIndex": 0}))],
            vec![Part::data(json!({"other": 0}))],
            vec![Part::data(json!(0))],
        ] {
            assert!(
                matches!(
                    parse_choice_selection(&invalid, &options, "c-1"),
                    Err(ChoiceSelectionError::Invalid(_))
                ),
                "expected invalid for {invalid:?}"
            );
        }
        let raw_part = serde_json::from_value::<Part>(json!({"raw": "aGk="})).unwrap();
        assert_eq!(
            parse_choice_selection(&[raw_part], &options, "c-1"),
            Err(ChoiceSelectionError::UnsupportedMedia)
        );
    }
}
