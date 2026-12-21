//! Harness-owned execution metadata of a tool result (status, duration, output lines), derived
//! from the result's `details` and `content` so every request renders it identically.

use std::fmt::Write as _;

use serde_json::{json, Map, Value};

use crate::types::{TextContent, ToolResultMessage, UserOrToolContent};

/// The execution metadata the model sees for one tool result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolResultMetadata<'a> {
    /// `ok`, `error`, or `aborted`.
    pub status: &'a str,
    pub duration_ms: Option<u64>,
    /// Lines of the result's text content.
    pub lines: usize,
    pub kernel_restarted: bool,
}

impl<'a> ToolResultMetadata<'a> {
    /// The metadata of a tool result whose `details` carry execution metadata (`status` or
    /// `durationMs`); `None` for every other result, which the model sees unchanged.
    #[must_use]
    pub fn from_message(message: &'a ToolResultMessage) -> Option<Self> {
        let details = message.details.as_ref()?;
        let duration_ms = details.get("durationMs").and_then(Value::as_u64);
        let status = match details.get("status").and_then(Value::as_str) {
            Some(status) => status,
            None if duration_ms.is_some() && message.is_error => "error",
            None if duration_ms.is_some() => "ok",
            None => return None,
        };
        let lines = message
            .content
            .iter()
            .map(|block| match block {
                UserOrToolContent::Text(text) => text.text.lines().count(),
                _ => 0,
            })
            .sum();
        Some(Self {
            status,
            duration_ms,
            lines,
            kernel_restarted: details.get("kernelRestarted") == Some(&Value::Bool(true)),
        })
    }

    /// The in-band form: `<tool_metadata status="ok" duration="1.4s" lines="38"/>`.
    #[must_use]
    pub fn tag(&self) -> String {
        let mut tag = format!("<tool_metadata status=\"{}\"", self.status);
        if let Some(duration_ms) = self.duration_ms {
            let _ = write!(tag, " duration=\"{}\"", format_duration(duration_ms));
        }
        let _ = write!(tag, " lines=\"{}\"", self.lines);
        if self.kernel_restarted {
            tag.push_str(" kernel_restarted=\"true\"");
        }
        tag.push_str("/>");
        tag
    }

    /// The out-of-band form: a JSON object for a wire field beside the content.
    #[must_use]
    pub fn to_json(self) -> Value {
        let mut metadata = json!({ "status": self.status });
        if let Some(duration_ms) = self.duration_ms {
            metadata["duration_ms"] = json!(duration_ms);
        }
        metadata["lines"] = json!(self.lines);
        if self.kernel_restarted {
            metadata["kernel_restarted"] = json!(true);
        }
        metadata
    }

    /// Append the tag on its own line at the end of the result's text: to the last text block,
    /// or as a new text block when the result has none.
    pub fn append_tag(&self, content: &mut Vec<UserOrToolContent>) {
        let tag = self.tag();
        let last_text = content.iter_mut().rev().find_map(|block| match block {
            UserOrToolContent::Text(text) => Some(text),
            _ => None,
        });
        match last_text {
            Some(text) if text.text.is_empty() => text.text = tag,
            Some(text) => {
                text.text.push('\n');
                text.text.push_str(&tag);
            }
            None => content.push(UserOrToolContent::Text(TextContent {
                text: tag,
                text_signature: None,
                rest: Map::default(),
            })),
        }
    }
}

/// `42ms` under a second, `1.4s` under a minute, `2m 5s` from a minute on (truncated).
fn format_duration(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{}.{}s", ms / 1000, ms % 1000 / 100)
    } else {
        format!("{}m {}s", ms / 60_000, ms % 60_000 / 1000)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool_result(text: &str, details: &Value, is_error: bool) -> ToolResultMessage {
        serde_json::from_value(json!({
            "toolCallId": "call_1", "toolName": "python_repl", "isError": is_error,
            "content": [{"type": "text", "text": text}], "details": details, "timestamp": 1,
        }))
        .expect("tool result")
    }

    #[test]
    fn formats_durations() {
        for (ms, expected) in [
            (0, "0ms"),
            (42, "42ms"),
            (1420, "1.4s"),
            (59_999, "59.9s"),
            (125_000, "2m 5s"),
        ] {
            assert_eq!(format_duration(ms), expected);
        }
    }

    #[test]
    fn extracts_metadata_only_from_execution_details() {
        let ok = tool_result(
            "a\nb\nc\n",
            &json!({"status": "ok", "durationMs": 1420, "kernelRestarted": false}),
            false,
        );
        let metadata = ToolResultMetadata::from_message(&ok).expect("metadata");
        assert_eq!(
            metadata.tag(),
            r#"<tool_metadata status="ok" duration="1.4s" lines="3"/>"#
        );
        assert_eq!(
            metadata.to_json(),
            json!({"status": "ok", "duration_ms": 1420, "lines": 3})
        );

        let restarted = tool_result(
            "",
            &json!({"status": "aborted", "kernelRestarted": true}),
            true,
        );
        assert_eq!(
            ToolResultMetadata::from_message(&restarted)
                .expect("metadata")
                .tag(),
            r#"<tool_metadata status="aborted" lines="0" kernel_restarted="true"/>"#
        );

        let errored_without_status = tool_result("boom", &json!({"durationMs": 7}), true);
        assert_eq!(
            ToolResultMetadata::from_message(&errored_without_status)
                .expect("metadata")
                .status,
            "error"
        );

        for details in [Value::Null, json!({"diffs": []})] {
            assert_eq!(
                ToolResultMetadata::from_message(&tool_result("x", &details, false)),
                None
            );
        }
    }

    #[test]
    fn appends_the_tag_on_its_own_line() {
        let metadata = ToolResultMetadata {
            status: "ok",
            duration_ms: Some(42),
            lines: 0,
            kernel_restarted: false,
        };
        let tag = metadata.tag();
        let text = |text: &str| {
            UserOrToolContent::Text(TextContent {
                text: text.into(),
                text_signature: None,
                rest: Map::default(),
            })
        };
        let image: UserOrToolContent = serde_json::from_value(
            json!({"type": "image", "data": "AAAA", "mimeType": "image/png"}),
        )
        .expect("image");

        let mut output = vec![text("out"), image.clone()];
        metadata.append_tag(&mut output);
        assert_eq!(output, vec![text(&format!("out\n{tag}")), image.clone()]);

        let mut empty = vec![text(""), image.clone()];
        metadata.append_tag(&mut empty);
        assert_eq!(empty, vec![text(&tag), image.clone()]);

        let mut image_only = vec![image.clone()];
        metadata.append_tag(&mut image_only);
        assert_eq!(image_only, vec![image, text(&tag)]);
    }
}
