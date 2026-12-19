use crate::utils::stream_failure::{
    ProviderError, StreamFailureError, StreamFailureInfo, StreamFailureKind,
};

/// Maximum buffered byte budget for one in-progress SSE event (24 MiB,
/// matching `providers::bedrock::eventstream::MAX_FRAME_BYTES`).
pub const MAX_SSE_EVENT_BYTES: usize = 24 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseDecodeError {
    pub buffered_bytes: usize,
    pub max_bytes: usize,
}

impl std::fmt::Display for SseDecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "SSE event exceeded maximum buffered size ({} > {} bytes)",
            self.buffered_bytes, self.max_bytes
        )
    }
}

impl std::error::Error for SseDecodeError {}

impl From<SseDecodeError> for ProviderError {
    fn from(error: SseDecodeError) -> Self {
        Self::StreamFailure(StreamFailureError {
            message: error.to_string(),
            info: StreamFailureInfo {
                kind: StreamFailureKind::MalformedResponse,
                ..StreamFailureInfo::unknown()
            },
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerSentEvent {
    pub event: Option<String>,
    pub data: String,
    pub raw: Vec<String>,
}

#[derive(Debug, Default)]
struct DecoderState {
    event: Option<String>,
    data: Vec<String>,
    raw: Vec<String>,
    buffered_bytes: usize,
}

impl DecoderState {
    fn clear(&mut self) {
        self.event = None;
        self.data.clear();
        self.raw.clear();
        self.buffered_bytes = 0;
    }

    fn flush(&mut self) -> Option<ServerSentEvent> {
        if self.event.is_none() && self.data.is_empty() {
            self.raw.clear();
            self.buffered_bytes = 0;
            return None;
        }
        self.buffered_bytes = 0;
        let event = ServerSentEvent {
            event: self.event.take(),
            data: std::mem::take(&mut self.data).join("\n"),
            raw: std::mem::take(&mut self.raw),
        };
        Some(event)
    }

    fn decode_line(
        &mut self,
        line: &str,
        max_bytes: usize,
    ) -> Result<Option<ServerSentEvent>, SseDecodeError> {
        if line.is_empty() {
            return Ok(self.flush());
        }
        let mut prev_event_len = 0usize;
        let mut added_field_len = 0usize;
        let parsed = if line.starts_with(':') {
            None
        } else {
            let (field_name, value) = match line.find(':') {
                Some(index) => {
                    let name = &line[..index];
                    let mut value = &line[index + 1..];
                    if let Some(stripped) = value.strip_prefix(' ') {
                        value = stripped;
                    }
                    (name, value)
                }
                None => (line, ""),
            };
            if field_name == "event" {
                prev_event_len = self.event.as_ref().map_or(0, String::len);
                added_field_len = value.len();
                Some((true, value))
            } else if field_name == "data" {
                added_field_len = value.len();
                Some((false, value))
            } else {
                None
            }
        };
        let next_state_bytes = self
            .buffered_bytes
            .saturating_sub(prev_event_len)
            .saturating_add(line.len())
            .saturating_add(added_field_len);
        if next_state_bytes > max_bytes {
            self.clear();
            return Err(SseDecodeError {
                buffered_bytes: next_state_bytes,
                max_bytes,
            });
        }
        self.raw.push(line.to_string());
        if let Some((is_event, value)) = parsed {
            if is_event {
                self.event = Some(value.to_string());
            } else {
                self.data.push(value.to_string());
            }
        }
        self.buffered_bytes = next_state_bytes;
        Ok(None)
    }
}

#[derive(Debug)]
pub struct SseDecoder {
    state: DecoderState,
    buffer: String,
    max_bytes: usize,
    #[cfg(test)]
    resume_index: std::cell::Cell<usize>,
}

impl Default for SseDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl SseDecoder {
    #[must_use]
    pub fn new() -> Self {
        Self::with_max_bytes(MAX_SSE_EVENT_BYTES)
    }

    #[must_use]
    pub fn with_max_bytes(max_bytes: usize) -> Self {
        Self {
            state: DecoderState::default(),
            buffer: String::new(),
            max_bytes,
            #[cfg(test)]
            resume_index: std::cell::Cell::new(0),
        }
    }

    fn check_line_budget(&mut self, content_len: usize) -> Result<(), SseDecodeError> {
        let total = self.state.buffered_bytes.saturating_add(content_len);
        if total > self.max_bytes {
            self.state.clear();
            self.buffer.clear();
            return Err(SseDecodeError {
                buffered_bytes: total,
                max_bytes: self.max_bytes,
            });
        }
        Ok(())
    }

    /// Push a decoded UTF-8 chunk into the SSE decoder and return any complete
    /// events.
    ///
    /// # Errors
    ///
    /// Returns [`SseDecodeError`] if the buffered partial line plus in-progress
    /// event state exceeds `max_bytes`.
    pub fn push_text(&mut self, text: &str) -> Result<Vec<ServerSentEvent>, SseDecodeError> {
        // The retained tail is one partial line, already scanned: resume at the
        // new chunk, one byte early when the tail ends in a held `\r` that this
        // chunk's first byte may complete as CRLF.
        #[cfg(test)]
        {
            let mut resume = self.buffer.len();
            if self.buffer.ends_with('\r') {
                resume -= 1;
            }
            self.resume_index.set(resume);
        }

        if text.is_empty() {
            return Ok(Vec::new());
        }

        let mut events = Vec::new();
        let mut remaining = text;

        // Resolve a chunk-final `\r` held from the previous chunk BEFORE
        // budgeting `text`: if the next byte is not `\n`, the `\r` completes
        // the prior line (and may flush the current event) immediately.
        if self.buffer.ends_with('\r') {
            self.buffer.pop();
            if let Some(after_lf) = remaining.strip_prefix('\n') {
                remaining = after_lf;
            }
            let line = std::mem::take(&mut self.buffer);
            if let Some(event) = self.state.decode_line(&line, self.max_bytes)? {
                events.push(event);
            }
        }

        let bytes = remaining.as_bytes();
        let mut line_start = 0usize;
        let mut index = 0usize;
        while index < bytes.len() {
            let break_len = match bytes[index] {
                b'\r' if bytes.get(index + 1) == Some(&b'\n') => 2,
                // A chunk-final `\r` may be the first half of a CRLF that the
                // next chunk completes. Hold it with the tail line without
                // counting the terminator byte against `max_bytes`.
                b'\r' if bytes.get(index + 1).is_none() => break,
                b'\r' | b'\n' => 1,
                _ => {
                    index += 1;
                    continue;
                }
            };
            let segment = &remaining[line_start..index];
            let decoded = if self.buffer.is_empty() {
                self.state.decode_line(segment, self.max_bytes)
            } else {
                let full_len = self.buffer.len().saturating_add(segment.len());
                self.check_line_budget(full_len)?;
                self.buffer.push_str(segment);
                let line = std::mem::take(&mut self.buffer);
                self.state.decode_line(&line, self.max_bytes)
            };
            match decoded {
                Ok(Some(event)) => events.push(event),
                Ok(None) => {}
                Err(error) => {
                    self.buffer.clear();
                    return Err(error);
                }
            }
            index += break_len;
            line_start = index;
        }

        let tail = &remaining[line_start..];
        if !tail.is_empty() {
            // Exclude a trailing held `\r` terminator from the content byte
            // budget so a line filling `max_bytes` followed by split `\r\n`
            // never trips an off-by-one overflow.
            let tail_content_len = tail.len() - usize::from(tail.ends_with('\r'));
            let content_len = self.buffer.len().saturating_add(tail_content_len);
            self.check_line_budget(content_len)?;
            self.buffer.push_str(tail);
        }

        Ok(events)
    }

    /// Flush any trailing line/event at EOF.
    ///
    /// # Errors
    ///
    /// Returns [`SseDecodeError`] if decoding the trailing line exceeds
    /// `max_bytes`.
    pub fn finish(&mut self) -> Result<Vec<ServerSentEvent>, SseDecodeError> {
        let mut events = Vec::new();
        if !self.buffer.is_empty() {
            let mut line = std::mem::take(&mut self.buffer);
            if line.ends_with('\r') {
                line.pop();
            }
            if let Some(event) = self.state.decode_line(&line, self.max_bytes)? {
                events.push(event);
            }
        }
        if let Some(event) = self.state.flush() {
            events.push(event);
        }
        Ok(events)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_prime_inference_capture() {
        let text = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/testdata/prime_inference_glm53_flash.sse"
        ))
        .unwrap();
        let mut decoder = SseDecoder::new();
        let events = decoder.push_text(&text).unwrap();
        let extra = decoder.finish().unwrap();
        assert_eq!(events.len() + extra.len(), 44);
        let expected_lines: Vec<&str> = text
            .lines()
            .filter(|line| line.starts_with("data: "))
            .map(|line| &line[6..])
            .collect();
        let actual: Vec<&str> = events
            .iter()
            .chain(extra.iter())
            .map(|event| event.data.as_str())
            .collect();
        assert_eq!(actual, expected_lines);
        let empty: Vec<&str> = events
            .iter()
            .chain(extra.iter())
            .filter(|e| e.data.is_empty())
            .map(|_| "empty")
            .collect();
        assert!(empty.is_empty(), "found empty data events");
        assert!(events[0].data.contains("chat.completion.chunk"));
    }

    #[test]
    fn a_crlf_split_across_chunks_is_one_line_ending_not_two() {
        let mut decoder = SseDecoder::new();
        assert!(decoder.push_text("data: a\r").unwrap().is_empty());
        let events = decoder.push_text("\ndata: b\r\n\r\n").unwrap();
        let extra = decoder.finish().unwrap();
        let data: Vec<&str> = events
            .iter()
            .chain(extra.iter())
            .map(|event| event.data.as_str())
            .collect();
        assert_eq!(data, ["a\nb"], "one event carrying both data lines");
    }

    #[test]
    fn resumes_the_scan_at_the_retained_tail() {
        let mut decoder = SseDecoder::new();
        decoder.push_text("data: kept").unwrap();
        assert_eq!(decoder.resume_index.get(), 0);
        decoder.push_text(" more").unwrap();
        assert_eq!(decoder.resume_index.get(), 10);
        decoder.push_text("\r").unwrap();
        assert_eq!(decoder.resume_index.get(), 15);
        decoder.push_text("\n\r\n").unwrap();
        assert_eq!(decoder.resume_index.get(), 15);
    }

    #[test]
    fn preserves_fragmented_line_breaks_and_raw_lines() {
        let mut decoder = SseDecoder::new();
        assert!(decoder.push_text("data: first\r").unwrap().is_empty());
        assert!(decoder.push_text("\n").unwrap().is_empty());
        assert_eq!(
            decoder.push_text("\n").unwrap(),
            vec![ServerSentEvent {
                event: None,
                data: "first".into(),
                raw: vec!["data: first".into()],
            }]
        );
        assert_eq!(
            decoder.push_text("event: update\rdata: next\n\n").unwrap(),
            vec![ServerSentEvent {
                event: Some("update".into()),
                data: "next".into(),
                raw: vec!["event: update".into(), "data: next".into()],
            }]
        );
        assert!(decoder.push_text("data: final").unwrap().is_empty());
        assert_eq!(
            decoder.finish().unwrap(),
            vec![ServerSentEvent {
                event: None,
                data: "final".into(),
                raw: vec!["data: final".into()],
            }]
        );

        let mut decoder = SseDecoder::new();
        let events = decoder
            .push_text("data: line1\r\ndata: line2\r\n\r\n: keep-alive\ndata: x\nid: 3\n\n")
            .unwrap();
        let data: Vec<&str> = events.iter().map(|event| event.data.as_str()).collect();
        assert_eq!(data, ["line1\nline2", "x"]);
    }

    #[test]
    fn flushes_trailing_event_at_eof() {
        let mut decoder = SseDecoder::new();
        decoder.push_text("data: partial").unwrap();
        let events = decoder.finish().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "partial");
    }

    #[test]
    fn keep_alive_comment_blocks_clear_raw_buffer_and_never_pollute_next_event() {
        let mut decoder = SseDecoder::with_max_bytes(64);
        for _ in 0..20 {
            assert!(decoder.push_text(": keep-alive\n\n").unwrap().is_empty());
        }
        assert!(decoder.state.raw.is_empty());
        assert_eq!(decoder.state.buffered_bytes, 0);
        let events = decoder.push_text("data: hello\n\n").unwrap();
        assert_eq!(
            events,
            vec![ServerSentEvent {
                event: None,
                data: "hello".into(),
                raw: vec!["data: hello".into()],
            }]
        );
    }

    #[test]
    fn oversized_line_or_event_returns_malformed_response_error() {
        let mut decoder = SseDecoder::with_max_bytes(32);
        let err = decoder
            .push_text("data: this line has no newline and exceeds the 32 byte cap")
            .unwrap_err();
        assert_eq!(err.max_bytes, 32);
        let provider_err: ProviderError = err.into();
        assert!(matches!(
            provider_err,
            ProviderError::StreamFailure(StreamFailureError {
                info: StreamFailureInfo {
                    kind: StreamFailureKind::MalformedResponse,
                    ..
                },
                ..
            })
        ));

        let mut multi = SseDecoder::with_max_bytes(40);
        assert!(multi.push_text("data: 12345678\n").unwrap().is_empty());
        let err = multi
            .push_text("data: 12345678\ndata: 12345678\n")
            .unwrap_err();
        assert_eq!(err.max_bytes, 40);
    }

    #[test]
    fn large_single_chunk_of_small_events_stays_within_event_budget() {
        let mut decoder = SseDecoder::with_max_bytes(64);
        let chunk = "data: ok\n\n".repeat(20);
        let events = decoder.push_text(&chunk).unwrap();
        assert_eq!(events.len(), 20);
        assert!(events.iter().all(|event| event.data == "ok"));
    }

    #[test]
    fn multi_event_chunk_near_max_bytes_does_not_charge_later_events() {
        // Each event uses 46 bytes (26 raw + 20 data), well under 64 bytes,
        // while the combined chunk is 56 bytes (28 + 28) — previously rejected
        // because pending bytes of event 2 were charged against event 1.
        let mut decoder = SseDecoder::with_max_bytes(64);
        let chunk = "data: 12345678901234567890\n\ndata: abcdefghijabcdefghij\n\n";
        let events = decoder.push_text(chunk).unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].data, "12345678901234567890");
        assert_eq!(events[1].data, "abcdefghijabcdefghij");
    }

    #[test]
    fn shorter_replacement_event_field_frees_previous_event_bytes() {
        // Retained bytes after `event: a*20` (27 raw + 20 event = 47),
        // replaced by `event:` (47 - 20 + 6 = 33), then `data: 1234567890`
        // (33 + 16 + 10 = 59 <= 64).
        let mut decoder = SseDecoder::with_max_bytes(64);
        assert!(decoder
            .push_text("event: aaaaaaaaaaaaaaaaaaaa\n")
            .unwrap()
            .is_empty());
        assert!(decoder.push_text("event:\n").unwrap().is_empty());
        assert!(decoder.push_text("data: 1234567890\n").unwrap().is_empty());
        let events = decoder.push_text("\n").unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event.as_deref(), Some(""));
        assert_eq!(events[0].data, "1234567890");
    }

    #[test]
    fn held_carriage_return_at_exact_cap_and_before_flush_succeeds() {
        // Line content is 20 bytes (`data: 12345678901234`), matching the 20-byte
        // raw line budget with a chunk-final `\r` terminator held back.
        let mut decoder = SseDecoder::with_max_bytes(34);
        assert!(decoder
            .push_text("data: 12345678901234\r")
            .unwrap()
            .is_empty());
        let events = decoder.push_text("\n\n").unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "12345678901234");

        // Held `\r` at the end of a blank line flushes the event when the next
        // chunk starts with non-`\n`, freeing the budget for the next event.
        let mut decoder = SseDecoder::with_max_bytes(34);
        assert!(decoder
            .push_text("data: 12345678901234\r\n\r")
            .unwrap()
            .is_empty());
        let events = decoder.push_text("data: nextevent12345\n\n").unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].data, "12345678901234");
        assert_eq!(events[1].data, "nextevent12345");
    }
}
