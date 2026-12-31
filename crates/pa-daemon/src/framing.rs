//! Private-frame codec re-export. The codec is the shared worker-socket wire
//! contract (served by this crate's workers, spoken by direct-attach clients
//! in pa-tui/pa-cli), so it lives in [`pa_types::daemon::framing`].

pub use pa_types::daemon::framing::*;

use tokio::io::{AsyncWrite, AsyncWriteExt};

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
