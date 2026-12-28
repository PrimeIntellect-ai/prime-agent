//! The static assistant-message metadata line: a muted strip that can
//! sit below a finished, visible assistant message to show its wall-clock
//! time and the context fullness at that message.
//!
//! The timestamp comes from the wire `message.timestamp` field (unix ms,
//! set when the daemon persists the terminal `message_end` frame — see
//! `snapshot::message_timestamp_ms`); live and replay therefore render the
//! same instant without any schema change. Context tokens come from
//! `usage.totalTokens` on the same wire message; the window rides the
//! session-level `contextUsage`, so a session whose window is still
//! unknown degrades to a bare `ctx <used>` strip.

use crate::chat::{AssistantMessage, Detail};
use crate::chrome::format_token_count;

/// Build the metadata text for one assistant message. Returns `None`
/// when nothing eligible is available (no timestamp, no context tokens).
#[must_use]
pub(crate) fn metadata_text(
    message: &AssistantMessage,
    context_window: Option<u64>,
) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    if let Some(ms) = message.timestamp_ms {
        parts.push(format_timestamp(ms));
    }
    if let Some(model) = message.model.as_deref().filter(|m| !m.is_empty()) {
        parts.push(model.to_string());
    }
    if let Some(tokens) = message.context_tokens.filter(|tokens| *tokens > 0) {
        parts.push(format_context(tokens, context_window));
    }
    (!parts.is_empty()).then(|| parts.join(" \u{00b7} "))
}

/// A message is eligible for the metadata strip when it is finished, has
/// visible rendered text, and at least one metadata value is available.
/// Tool-call-only assistant frames (no text block) and still-streaming
/// frames are rejected.
#[must_use]
pub(crate) fn eligible(message: &AssistantMessage) -> bool {
    if message.streaming {
        return false;
    }
    let has_visible_text = message.blocks.iter().any(
        |block| matches!(block, crate::chat::MessageBlock::Text(text) if !text.trim().is_empty()),
    );
    if !has_visible_text {
        return false;
    }
    message.timestamp_ms.is_some()
        || message.model.as_deref().is_some_and(|m| !m.is_empty())
        || message.context_tokens.is_some_and(|tokens| tokens > 0)
}

/// Whether the detail level shows the metadata strip by default. The
/// per-entry toggle XORs against this (mirroring `Detail::edit_diffs_expanded`).
#[must_use]
pub(crate) fn level_shows(detail: Detail) -> bool {
    matches!(detail, Detail::All)
}

fn format_context(tokens: u64, window: Option<u64>) -> String {
    let used = format_token_count(tokens);
    match window.filter(|window| *window > 0) {
        Some(window) => {
            let percent = ((tokens as f64 / window as f64) * 100.0).round() as u64;
            format!("ctx {used}/{} ({percent}%)", format_token_count(window))
        }
        None => format!("ctx {used}"),
    }
}

/// Format one wall-clock time in the host's local timezone
/// (`YYYY-MM-DD HH:MM:SS <tz>`), falling back to UTC only when the host
/// cannot resolve a local offset (windows-gnu, or `localtime_r` failure).
fn format_timestamp(unix_ms: i64) -> String {
    let utc_secs = unix_ms.div_euclid(1_000);
    if let Some((local_offset, local_name)) = local_parts(utc_secs) {
        let local_secs = utc_secs + i64::from(local_offset);
        let (local_date, local_hour, local_minute, local_second) = break_down(local_secs);
        let tag = local_tag(local_offset, &local_name);
        format!("{local_date} {local_hour:02}:{local_minute:02}:{local_second:02} {tag}")
    } else {
        let (utc_date, utc_hour, utc_minute, utc_second) = break_down(utc_secs);
        format!("{utc_date} {utc_hour:02}:{utc_minute:02}:{utc_second:02} UTC")
    }
}

fn local_tag(offset_secs: i32, name: &str) -> String {
    let trimmed = name.trim();
    if !trimmed.is_empty() && trimmed.chars().any(|c| c.is_ascii_alphabetic()) {
        return trimmed.to_string();
    }
    let sign = if offset_secs >= 0 { '+' } else { '-' };
    let abs = offset_secs.unsigned_abs();
    let hours = abs / 3_600;
    let minutes = (abs % 3_600) / 60;
    format!("UTC{sign}{hours:02}:{minutes:02}")
}

/// Break a unix second count into `(YYYY-MM-DD, hh, mm, ss)`.
fn break_down(secs: i64) -> (String, u32, u32, u32) {
    let days = secs.div_euclid(86_400);
    let secs_of_day = secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = (secs_of_day / 3_600) as u32;
    let minute = ((secs_of_day % 3_600) / 60) as u32;
    let second = (secs_of_day % 60) as u32;
    (
        format!("{year:04}-{month:02}-{day:02}"),
        hour,
        minute,
        second,
    )
}

/// Howard Hinnant's civil-from-days algorithm (same math pa-daemon uses
/// for its ISO formatter — kept inline so this module has no cross-crate
/// dependency on daemon internals).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = if m <= 2 { y + 1 } else { y };
    (y, m, d)
}

fn local_parts(unix_secs: i64) -> Option<(i32, String)> {
    pa_types::platform::time::local_offset_and_name(unix_secs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::MessageBlock;

    #[test]
    fn timestamp_renders_local_date_time_and_zone() {
        let unix_ms = 1_767_322_245_000i64;
        let rendered = format_timestamp(unix_ms);
        // Always `YYYY-MM-DD HH:MM:SS <tz>` (single timezone, no duplicate UTC suffix).
        let parts: Vec<&str> = rendered.split_whitespace().collect();
        assert_eq!(parts.len(), 3, "{rendered}");
        assert!(parts[0].starts_with("2026-01-0"), "{rendered}");
        assert_eq!(parts[1].len(), 8, "{rendered}");
        assert!(!parts[2].is_empty(), "{rendered}");
        assert!(!rendered.contains('\u{00b7}'), "{rendered}");
    }

    #[test]
    fn context_strip_without_window_omits_total() {
        assert_eq!(format_context(42_100, None), "ctx 42k");
        assert_eq!(format_context(42_100, Some(0)), "ctx 42k");
    }

    #[test]
    fn context_strip_with_window_shows_percent() {
        let strip = format_context(42_100, Some(200_000));
        assert!(strip.starts_with("ctx 42k/"), "{strip}");
        assert!(strip.ends_with("(21%)"), "{strip}");
    }

    #[test]
    fn eligible_rejects_streaming_and_toolcall_only_messages() {
        let text = MessageBlock::Text("hi".into());
        let empty_text = MessageBlock::Text("   ".into());
        let streaming = AssistantMessage {
            blocks: vec![text.clone()],
            streaming: true,
            timestamp_ms: Some(1),
            ..Default::default()
        };
        assert!(!eligible(&streaming));
        let tool_only = AssistantMessage {
            blocks: vec![empty_text],
            streaming: false,
            timestamp_ms: Some(1),
            ..Default::default()
        };
        assert!(!eligible(&tool_only));
        let visible = AssistantMessage {
            blocks: vec![text.clone()],
            streaming: false,
            timestamp_ms: Some(1),
            ..Default::default()
        };
        assert!(eligible(&visible));
        let no_meta = AssistantMessage {
            blocks: vec![text],
            streaming: false,
            ..Default::default()
        };
        assert!(!eligible(&no_meta));
    }

    #[test]
    fn metadata_text_combines_parts() {
        let message = AssistantMessage {
            blocks: vec![MessageBlock::Text("hi".into())],
            streaming: false,
            timestamp_ms: Some(1_767_322_245_000),
            model: Some("claude-opus-4.7:high".into()),
            context_tokens: Some(42_100),
            ..Default::default()
        };
        let strip = metadata_text(&message, Some(200_000)).expect("text");
        assert!(strip.contains("2026-01-0"), "{strip}");
        assert!(strip.contains("claude-opus-4.7:high"), "{strip}");
        assert!(strip.contains("ctx 42k/"), "{strip}");
        assert!(strip.contains(" \u{00b7} "), "{strip}");
    }
}
