//! Private-frame codec re-export. The codec is the shared worker-socket wire
//! contract (served by this crate's workers, spoken by direct-attach clients
//! in pa-tui/pa-cli), so it lives in [`pa_types::daemon::framing`].

pub use pa_types::daemon::framing::*;

use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};

/// Read through one newline, EOF, or `max_bytes + 1` bytes into a caller-owned buffer.
pub(crate) async fn read_line_with_limit<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    line: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<usize> {
    loop {
        let available = match reader.fill_buf().await {
            Ok(available) => available,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        let eof = available.is_empty();
        let (newline, used) = match available.iter().position(|&byte| byte == b'\n') {
            Some(index) => (true, index + 1),
            None => (false, available.len()),
        };
        let remaining = max_bytes.saturating_add(1).saturating_sub(line.len());
        let used = used.min(remaining);
        line.extend_from_slice(&available[..used]);
        reader.consume(used);
        if newline || eof || line.len() > max_bytes {
            return Ok(line.len());
        }
    }
}

/// Append one newline and write the serialized JSON line without flushing.
pub(crate) async fn write_json_line<W: AsyncWrite + Unpin>(
    writer: &mut W,
    line: &mut String,
) -> std::io::Result<usize> {
    line.push('\n');
    let bytes = line.len();
    writer.write_all(line.as_bytes()).await?;
    Ok(bytes)
}
