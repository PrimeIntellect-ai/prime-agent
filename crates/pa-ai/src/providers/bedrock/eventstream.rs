//! AWS `vnd.amazon.eventstream` binary framing decoder.
//!
//! Bedrock `converse-stream` responses use the AWS event-stream wire format (prelude + headers +
//! JSON payload + CRC); only the payload and the `:event-type` / `:exception-type` headers are
//! needed. Both CRCs are validated: a mismatch is a hard stream error, never a silently dropped
//! frame (the AWS `EventStream` spec terminates the stream).

/// One decoded event-stream message.
#[derive(Debug, Clone)]
#[allow(dead_code)] // full decoded header surface; the provider reads event/exception types
pub struct EventStreamMessage {
    /// `:message-type` header value when present (`event` for data events).
    pub message_type: Option<String>,
    /// `:event-type` header value (`messageStart`, `metadata`, ...).
    pub event_type: Option<String>,
    /// `:exception-type` header value for error events.
    pub exception_type: Option<String>,
    /// Raw JSON payload bytes.
    pub payload: Vec<u8>,
}

/// Incremental decoder fed with raw response body chunks.
#[derive(Default)]
pub struct EventStreamDecoder {
    buffer: Vec<u8>,
    /// The first checksum failure: the framing position is unrecoverable, so every later push
    /// fails with the same error instead of decoding unrelated bytes.
    poisoned: Option<EventStreamDecodeError>,
}

/// AWS `EventStream` maximum frame size (24 MiB).
const MAX_FRAME_BYTES: usize = 24 * 1024 * 1024;

/// Unrecoverable event-stream framing corruption: the AWS `EventStream` spec terminates the stream
/// when either checksum mismatches, so the decoder reports the failure instead of resyncing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventStreamDecodeError {
    /// The prelude CRC did not match the first 8 prelude bytes.
    InvalidPreludeCrc,
    /// The message CRC did not match the frame's contents.
    InvalidMessageCrc,
    /// The declared frame length fell outside valid bounds.
    InvalidFrameLength,
    /// The stream reached EOF with undecoded trailing bytes remaining.
    TruncatedFrame,
}

impl EventStreamDecodeError {
    /// The stream-terminating error text surfaced to the caller.
    #[must_use]
    pub fn message(self) -> &'static str {
        match self {
            EventStreamDecodeError::InvalidPreludeCrc => {
                "Bedrock event stream prelude checksum mismatch"
            }
            EventStreamDecodeError::InvalidMessageCrc => {
                "Bedrock event stream message checksum mismatch"
            }
            EventStreamDecodeError::InvalidFrameLength => {
                "Bedrock event stream frame length is invalid"
            }
            EventStreamDecodeError::TruncatedFrame => {
                "Bedrock event stream ended with a truncated frame"
            }
        }
    }
}

impl std::fmt::Display for EventStreamDecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for EventStreamDecodeError {}

/// CRC-32 (IEEE, reflected 0xEDB88320) used by the event-stream framing.
fn crc32(bytes: &[u8]) -> u32 {
    let mut table = [0u32; 256];
    for (i, entry) in table.iter_mut().enumerate() {
        // The table's iterate is 0..=255; the index is the u32 polynomial seed.
        let mut value = u32::try_from(i).expect("CRC table index is 0..=255");
        for _ in 0..8 {
            value = if value & 1 != 0 {
                (value >> 1) ^ 0xEDB8_8320
            } else {
                value >> 1
            };
        }
        *entry = value;
    }
    let mut crc = 0xFFFF_FFFFu32;
    for byte in bytes {
        crc = table[((crc ^ u32::from(*byte)) & 0xFF) as usize] ^ (crc >> 8);
    }
    !crc
}

fn read_u16(bytes: &[u8]) -> u16 {
    u16::from_be_bytes([bytes[0], bytes[1]])
}

fn read_u32(bytes: &[u8]) -> u32 {
    u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

/// Parse the header section: name (u8 len + bytes), value type u8, value. Value type 7 is a
/// length-prefixed (u16) string; other types are skipped by their fixed or encoded widths.
fn parse_headers(bytes: &[u8]) -> Vec<(String, Option<String>)> {
    let mut headers = Vec::new();
    let mut offset = 0usize;
    while offset + 2 <= bytes.len() {
        let name_len = bytes[offset] as usize;
        if offset + 1 + name_len > bytes.len() {
            break;
        }
        let name_start = offset + 1;
        let name = String::from_utf8_lossy(&bytes[name_start..name_start + name_len]).to_string();
        offset = name_start + name_len;
        if offset >= bytes.len() {
            break;
        }
        let value_type = bytes[offset];
        offset += 1;
        let value = match value_type {
            0 => Some("true".to_string()),
            1 => Some("false".to_string()),
            2 | 3 => {
                offset += 1;
                None
            }
            4 | 5 => {
                offset += 2;
                None
            }
            6 => {
                if offset + 2 > bytes.len() {
                    break;
                }
                let len = read_u16(&bytes[offset..]) as usize;
                offset += 2 + len;
                None
            }
            7 => {
                if offset + 2 > bytes.len() {
                    break;
                }
                let len = read_u16(&bytes[offset..]) as usize;
                offset += 2;
                if offset + len > bytes.len() {
                    break;
                }
                let value = String::from_utf8_lossy(&bytes[offset..offset + len]).to_string();
                offset += len;
                Some(value)
            }
            8 => {
                offset += 4;
                None
            }
            9 => {
                offset += 8;
                None
            }
            10 | 11 => {
                offset += 16;
                None
            }
            other => {
                // Unknown header value type: stop parsing the header section.
                let _ = other;
                break;
            }
        };
        headers.push((name, value));
    }
    headers
}

impl EventStreamDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed raw bytes and return every complete decoded message plus the first checksum
    /// failure, if any. A checksum failure is a hard error: the stream is corrupt from that
    /// frame on, so the caller must fail the request instead of trusting a later clean HTTP
    /// EOF (`push` keeps failing once poisoned). Frames decoded before the corrupt one are
    /// valid (their own checksums matched), so they are returned alongside the error and the
    /// caller can settle the partial reply before failing the request.
    pub fn push(
        &mut self,
        bytes: &[u8],
    ) -> (Vec<EventStreamMessage>, Option<EventStreamDecodeError>) {
        if let Some(error) = self.poisoned {
            return (Vec::new(), Some(error));
        }
        self.buffer.extend_from_slice(bytes);
        let mut messages = Vec::new();
        while self.buffer.len() >= 12 {
            // Validate the 12-byte prelude CRC before waiting for `total_len` bytes:
            // a corrupted length field (for example mutating `metadata[3] ^= 0x04`)
            // otherwise stalls until HTTP EOF and silently drops the frame.
            let prelude_crc = read_u32(&self.buffer[8..]);
            if crc32(&self.buffer[..8]) != prelude_crc {
                self.buffer.clear();
                self.poisoned = Some(EventStreamDecodeError::InvalidPreludeCrc);
                return (messages, Some(EventStreamDecodeError::InvalidPreludeCrc));
            }
            let total_len = read_u32(&self.buffer) as usize;
            if !(16..=MAX_FRAME_BYTES).contains(&total_len) {
                self.buffer.clear();
                self.poisoned = Some(EventStreamDecodeError::InvalidFrameLength);
                return (messages, Some(EventStreamDecodeError::InvalidFrameLength));
            }
            if self.buffer.len() < total_len {
                break;
            }
            let headers_len = read_u32(&self.buffer[4..]) as usize;
            let message = &self.buffer[..total_len];
            let message_crc = read_u32(&message[total_len - 4..]);
            if crc32(&message[..total_len - 4]) != message_crc {
                self.buffer.clear();
                self.poisoned = Some(EventStreamDecodeError::InvalidMessageCrc);
                return (messages, Some(EventStreamDecodeError::InvalidMessageCrc));
            }
            if headers_len > total_len - 16 {
                // Header section overruns the frame; skip past it.
                self.buffer.drain(..total_len);
                continue;
            }
            let headers = parse_headers(&message[12..12 + headers_len]);
            let payload = message[12 + headers_len..total_len - 4].to_vec();
            let header = |name: &str| {
                headers
                    .iter()
                    .find(|(key, _)| key == name)
                    .and_then(|(_, value)| value.clone())
            };
            messages.push(EventStreamMessage {
                message_type: header(":message-type"),
                event_type: header(":event-type"),
                exception_type: header(":exception-type"),
                payload,
            });
            self.buffer.drain(..total_len);
        }
        (messages, None)
    }

    pub fn finish(&mut self) -> Option<EventStreamDecodeError> {
        if let Some(error) = self.poisoned {
            return Some(error);
        }
        if !self.buffer.is_empty() {
            self.buffer.clear();
            self.poisoned = Some(EventStreamDecodeError::TruncatedFrame);
            return Some(EventStreamDecodeError::TruncatedFrame);
        }
        None
    }
}

/// Framing helpers shared by the decoder tests and the module-level converse-stream wire tests.
#[cfg(test)]
pub(crate) mod test_support {
    /// Build one framed event-stream message (mirrors the encoder format).
    pub(crate) fn frame(event_type: &str, payload: &[u8]) -> Vec<u8> {
        let mut headers = Vec::new();
        let mut push_header = |name: &str, value: &str| {
            // The framed test headers use the fixed protocol literals (lengths < 256); the wire's length fields are u8/u16.
            #[allow(clippy::cast_possible_truncation)]
            headers.push(name.len() as u8);
            headers.extend_from_slice(name.as_bytes());
            headers.push(7);
            #[allow(clippy::cast_possible_truncation)]
            headers.extend_from_slice(&(value.len() as u16).to_be_bytes());
            headers.extend_from_slice(value.as_bytes());
        };
        push_header(":message-type", "event");
        push_header(":content-type", "application/json");
        push_header(":event-type", event_type);
        let headers_len = headers.len();
        headers.extend_from_slice(payload);
        raw_frame(headers_len, &headers)
    }

    /// Frame `body` (header section + payload) with a prelude declaring `headers_len`.
    pub(crate) fn raw_frame(headers_len: usize, body: &[u8]) -> Vec<u8> {
        let mut message = Vec::new();
        let total_len = 12 + body.len() + 4;
        // Test frames are tiny; the event-stream wire lengths are u32.
        #[allow(clippy::cast_possible_truncation)]
        message.extend_from_slice(&(total_len as u32).to_be_bytes());
        #[allow(clippy::cast_possible_truncation)]
        message.extend_from_slice(&(headers_len as u32).to_be_bytes());
        message.extend_from_slice(&super::crc32(&message[..8]).to_be_bytes());
        message.extend_from_slice(body);
        message.extend_from_slice(&super::crc32(&message).to_be_bytes());
        message
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{frame, raw_frame};
    use super::*;

    #[test]
    fn decodes_framed_messages_across_chunk_boundaries() {
        let frame1 = frame("messageStart", br#"{"messageStart":{"role":"assistant"}}"#);
        let mut frame2 = frame("metadata", br#"{"metadata":{"usage":{"inputTokens":5}}}"#);
        // split the second frame across two pushes
        let split = frame2.len() / 2;
        let tail2 = frame2.split_off(split);

        let mut decoder = EventStreamDecoder::new();
        let mut all: Vec<EventStreamMessage> = Vec::new();
        all.extend(decoder.push(&frame1).0);
        all.extend(decoder.push(&frame2).0);
        all.extend(decoder.push(&tail2).0);

        assert_eq!(all.len(), 2);
        assert_eq!(all[0].event_type.as_deref(), Some("messageStart"));
        assert_eq!(
            String::from_utf8_lossy(&all[0].payload),
            r#"{"messageStart":{"role":"assistant"}}"#
        );
        assert_eq!(all[1].event_type.as_deref(), Some("metadata"));
    }

    #[test]
    fn string_header_overrunning_the_section_stops_header_parsing() {
        // Header section: name_len 0, type 7, string len 0xFF7E past the section end.
        let mut stream = raw_frame(4, &[0, 7, 255, 126]);
        stream.extend(frame("metadata", b"{}"));
        let (messages, error) = EventStreamDecoder::new().push(&stream);
        assert!(error.is_none());
        let decoded: Vec<_> = messages
            .iter()
            .map(|m| (m.event_type.as_deref(), m.payload.as_slice()))
            .collect();
        assert_eq!(decoded, [(None, &b""[..]), (Some("metadata"), &b"{}"[..])]);
    }

    #[test]
    fn frame_whose_headers_len_overruns_it_is_skipped() {
        let mut stream = raw_frame(0xFF7E, &[]);
        stream.extend(frame("metadata", b"{}"));
        let (messages, error) = EventStreamDecoder::new().push(&stream);
        assert!(error.is_none());
        let decoded: Vec<_> = messages
            .iter()
            .map(|m| (m.event_type.as_deref(), m.payload.as_slice()))
            .collect();
        assert_eq!(decoded, [(Some("metadata"), &b"{}"[..])]);
    }

    #[test]
    fn crc32_matches_reference_value() {
        // CRC-32 of "123456789" (standard IEEE check value).
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    /// Discussion #4456: an invalid prelude CRC must fail the stream, not clear the buffer and
    /// keep decoding (a later clean EOF would then report success).
    #[test]
    fn invalid_prelude_crc_fails_the_stream() {
        let mut stream = frame("messageStart", br#"{"role":"assistant"}"#);
        // Corrupt the prelude CRC (bytes 8..12) of the first frame; the total length stays valid.
        stream[10] ^= 0xFF;
        stream.extend(frame("metadata", b"{}"));

        let mut decoder = EventStreamDecoder::new();
        let (messages, error) = decoder.push(&stream);
        assert!(messages.is_empty());
        assert!(matches!(
            error,
            Some(EventStreamDecodeError::InvalidPreludeCrc)
        ));
        // The framing position is unrecoverable: later pushes fail with the same error.
        let (messages, error) = decoder.push(frame("metadata", b"{}").as_slice());
        assert!(messages.is_empty());
        assert!(matches!(
            error,
            Some(EventStreamDecodeError::InvalidPreludeCrc)
        ));
    }

    /// Discussion #4456: an invalid message CRC must fail the stream, not skip the frame — the
    /// dropped event can be the final `metadata`, whose usage would silently stay at zero.
    #[test]
    fn invalid_message_crc_fails_the_stream() {
        let mut stream = frame("messageStart", br#"{"role":"assistant"}"#);
        let mut metadata = frame("metadata", br#"{"usage":{"inputTokens":10}}"#);
        // Corrupt the trailing message CRC; the prelude stays valid.
        let last = metadata.len() - 1;
        metadata[last] ^= 0xFF;
        stream.extend(metadata);

        let mut decoder = EventStreamDecoder::new();
        // The failure surfaces as soon as the corrupt frame is complete; the reply as a whole
        // fails, so nothing decodes past it. The valid frames decoded before the corrupt one
        // still reach the caller (their own checksums matched), so a shared chunk never drops
        // already-decoded events.
        let (messages, error) = decoder.push(&stream);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].event_type.as_deref(), Some("messageStart"));
        assert!(matches!(
            error,
            Some(EventStreamDecodeError::InvalidMessageCrc)
        ));
        assert!(matches!(
            decoder.push(&[]),
            (ref messages, Some(EventStreamDecodeError::InvalidMessageCrc)) if messages.is_empty()
        ));
    }

    /// Frames decoded before a corrupt frame are delivered with the error: text, tool, or
    /// `messageStop` events sharing a chunk with the corrupt frame must still reach the caller
    /// so the partial reply can be settled before the request fails.
    #[test]
    fn valid_frames_sharing_a_chunk_with_a_corrupt_frame_are_delivered() {
        let mut stream = frame(
            "contentBlockDelta",
            br#"{"contentBlockDelta":{"delta":{"text":"partial"}}}"#,
        );
        stream.extend(frame("messageStop", br#"{"stopReason":"end_turn"}"#));
        let mut metadata = frame(
            "metadata",
            br#"{"usage":{"inputTokens":10,"outputTokens":5}}"#,
        );
        let last = metadata.len() - 1;
        metadata[last] ^= 0xFF;
        stream.extend(metadata);

        let (messages, error) = EventStreamDecoder::new().push(&stream);
        let decoded: Vec<_> = messages
            .iter()
            .map(|m| (m.event_type.as_deref(), m.payload.as_slice()))
            .collect();
        assert_eq!(
            decoded,
            [
                (
                    Some("contentBlockDelta"),
                    &br#"{"contentBlockDelta":{"delta":{"text":"partial"}}}"#[..]
                ),
                (Some("messageStop"), &br#"{"stopReason":"end_turn"}"#[..]),
            ]
        );
        assert!(matches!(
            error,
            Some(EventStreamDecodeError::InvalidMessageCrc)
        ));
    }

    /// A partial frame with a corrupted prelude CRC fails only once its full length is buffered,
    /// like a real reply whose corruption arrives mid-frame.
    #[test]
    fn invalid_prelude_crc_across_chunk_boundaries_fails_the_stream() {
        let mut stream = frame("messageStart", br#"{"role":"assistant"}"#);
        stream[10] ^= 0xFF;
        let mut decoder = EventStreamDecoder::new();
        // The first half is under the 16-byte prelude minimum: still waiting for more bytes.
        let (messages, error) = decoder.push(&stream[..8]);
        assert!(messages.is_empty());
        assert!(error.is_none());
        let (messages, error) = decoder.push(&stream[8..]);
        assert!(messages.is_empty());
        assert!(matches!(
            error,
            Some(EventStreamDecodeError::InvalidPreludeCrc)
        ));
    }

    #[test]
    fn mutated_declared_length_in_prelude_fails_before_waiting_for_full_frame() {
        let mut metadata = frame(
            "metadata",
            br#"{"usage":{"inputTokens":10,"outputTokens":5}}"#,
        );
        metadata[3] ^= 0x04;
        let mut decoder = EventStreamDecoder::new();
        let (messages, error) = decoder.push(&metadata);
        assert!(messages.is_empty());
        assert_eq!(error, Some(EventStreamDecodeError::InvalidPreludeCrc));
        assert_eq!(
            decoder.finish(),
            Some(EventStreamDecodeError::InvalidPreludeCrc)
        );
    }

    #[test]
    fn truncated_trailing_frame_at_eof_fails_via_finish() {
        let full = frame("metadata", br#"{"usage":{"inputTokens":10}}"#);
        let mut decoder = EventStreamDecoder::new();
        let (messages, error) = decoder.push(&full[..7]);
        assert!(messages.is_empty());
        assert!(error.is_none());
        assert_eq!(
            decoder.finish(),
            Some(EventStreamDecodeError::TruncatedFrame)
        );

        let mut decoder = EventStreamDecoder::new();
        let (messages, error) = decoder.push(&full[..full.len() - 3]);
        assert!(messages.is_empty());
        assert!(error.is_none());
        assert_eq!(
            decoder.finish(),
            Some(EventStreamDecodeError::TruncatedFrame)
        );
    }

    #[test]
    fn valid_fragmented_frame_across_sub_prelude_and_mid_body_chunks_decodes_cleanly() {
        let full = frame(
            "metadata",
            br#"{"usage":{"inputTokens":12,"outputTokens":6}}"#,
        );
        let mut decoder = EventStreamDecoder::new();
        let mut all = Vec::new();
        for chunk in [&full[..5], &full[5..12], &full[12..24], &full[24..]] {
            let (messages, error) = decoder.push(chunk);
            assert!(error.is_none(), "valid fragment must not fail: {error:?}");
            all.extend(messages);
        }
        assert_eq!(decoder.finish(), None);
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].event_type.as_deref(), Some("metadata"));
    }
}
