//! Terminal image metadata: pixel-dimension parsing, the bounded-prefix
//! dimension read the render path uses, and the textual fallback row.
//! Every tool-result image row is the textual fallback (TS mounts `Image`
//! components with `fallbackOnly`), so the TUI never decodes a whole
//! payload: [`get_image_dimensions_prefix`] reads dimensions from a
//! bounded prefix. [`is_image_line`] stays for the exit-flush scrollback.

/// Image pixel dimensions (TS `ImageDimensions`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageDimensions {
    pub width_px: u32,
    pub height_px: u32,
}

const KITTY_PREFIX: &str = "\x1b_G";
const ITERM2_PREFIX: &str = "\x1b]1337;File=";

/// Whether a rendered row carries an image placement sequence (TS
/// `isImageLine`).
#[must_use]
pub fn is_image_line(line: &str) -> bool {
    line.contains(KITTY_PREFIX) || line.contains(ITERM2_PREFIX)
}

fn png_dimensions(bytes: &[u8]) -> Option<ImageDimensions> {
    if bytes.len() < 24 {
        return None;
    }
    if bytes[0] != 0x89 || bytes[1] != 0x50 || bytes[2] != 0x4e || bytes[3] != 0x47 {
        return None;
    }
    let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    Some(ImageDimensions {
        width_px: width,
        height_px: height,
    })
}

fn jpeg_dimensions(bytes: &[u8]) -> Option<ImageDimensions> {
    use std::cmp::min;
    if bytes.len() < 2 {
        return None;
    }
    if bytes[0] != 0xff || bytes[1] != 0xd8 {
        return None;
    }
    let mut offset = 2usize;
    while offset + 9 < bytes.len() {
        if bytes[offset] != 0xff {
            offset += 1;
            continue;
        }
        let marker = bytes[offset + 1];
        if (0xc0..=0xc2).contains(&marker) {
            let height = u16::from_be_bytes([bytes[offset + 5], bytes[offset + 6]]);
            let width = u16::from_be_bytes([bytes[offset + 7], bytes[offset + 8]]);
            return Some(ImageDimensions {
                width_px: u32::from(width),
                height_px: u32::from(height),
            });
        }
        if offset + 3 >= bytes.len() {
            return None;
        }
        let length = u16::from_be_bytes([bytes[offset + 2], bytes[offset + 3]]);
        if length < 2 {
            return None;
        }
        offset = min(offset + 2 + length as usize, bytes.len());
    }
    None
}

fn gif_dimensions(bytes: &[u8]) -> Option<ImageDimensions> {
    if bytes.len() < 10 {
        return None;
    }
    let signature = &bytes[..6];
    if signature != b"GIF87a" && signature != b"GIF89a" {
        return None;
    }
    let width = u16::from_le_bytes([bytes[6], bytes[7]]);
    let height = u16::from_le_bytes([bytes[8], bytes[9]]);
    Some(ImageDimensions {
        width_px: u32::from(width),
        height_px: u32::from(height),
    })
}

fn webp_dimensions(bytes: &[u8]) -> Option<ImageDimensions> {
    if bytes.len() < 30 {
        return None;
    }
    if &bytes[..4] != b"RIFF" || &bytes[8..12] != b"WEBP" {
        return None;
    }
    let chunk = &bytes[12..16];
    if chunk == b"VP8 " {
        let width = u16::from_le_bytes([bytes[26], bytes[27]]) & 0x3fff;
        let height = u16::from_le_bytes([bytes[28], bytes[29]]) & 0x3fff;
        Some(ImageDimensions {
            width_px: u32::from(width),
            height_px: u32::from(height),
        })
    } else if chunk == b"VP8L" {
        if bytes.len() < 25 {
            return None;
        }
        let bits = u32::from_le_bytes([bytes[21], bytes[22], bytes[23], bytes[24]]);
        let width = (bits & 0x3fff) + 1;
        let height = ((bits >> 14) & 0x3fff) + 1;
        Some(ImageDimensions {
            width_px: width,
            height_px: height,
        })
    } else if chunk == b"VP8X" {
        let width =
            (u32::from(bytes[24]) | u32::from(bytes[25]) << 8 | u32::from(bytes[26]) << 16) + 1;
        let height =
            (u32::from(bytes[27]) | u32::from(bytes[28]) << 8 | u32::from(bytes[29]) << 16) + 1;
        Some(ImageDimensions {
            width_px: width,
            height_px: height,
        })
    } else {
        None
    }
}

/// The bounded-prefix decode budget for [`get_image_dimensions_prefix`]:
/// a payload whose header spills past the budget reports `None`.
pub const IMAGE_DIMENSIONS_PREFIX_BYTES: usize = 1024;

/// Read an image's pixel dimensions from a BOUNDED PREFIX of its base64
/// payload (image-heavy tool results must never be decoded whole for a
/// metadata row). `None` for unsupported mime types, payloads that do
/// not decode at the quantum-aligned prefix, or headers that spill past
/// [`IMAGE_DIMENSIONS_PREFIX_BYTES`].
#[must_use]
pub fn get_image_dimensions_prefix(
    base64_data: &str,
    mime_type: &str,
    max_decoded_bytes: usize,
) -> Option<ImageDimensions> {
    use base64::Engine;
    // The bounded window comes first and the trim stays INSIDE it: a
    // payload padded with megabytes of trailing whitespace never pays a
    // full-suffix scan.
    let window = base64_data.trim_start();
    let take = (max_decoded_bytes.div_ceil(3) * 4).min(window.len());
    let window = window.get(..take)?.trim_end();
    // Keep the prefix at a multiple of 4 base64 characters so the slice
    // decodes as a complete unpadded sequence.
    let aligned = window.len() - window.len() % 4;
    let prefix = window.get(..aligned)?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(prefix)
        .ok()?;
    match mime_type {
        "image/png" => png_dimensions(&bytes),
        "image/jpeg" => jpeg_dimensions(&bytes),
        "image/gif" => gif_dimensions(&bytes),
        "image/webp" => webp_dimensions(&bytes),
        _ => None,
    }
}

/// The textual fallback for an image that cannot be displayed (TS
/// `imageFallback`).
#[must_use]
pub fn image_fallback(
    mime_type: &str,
    dimensions: Option<ImageDimensions>,
    filename: Option<&str>,
) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(filename) = filename {
        parts.push(filename.to_string());
    }
    parts.push(format!("[{mime_type}]"));
    if let Some(dimensions) = dimensions {
        parts.push(format!("{}x{}", dimensions.width_px, dimensions.height_px));
    }
    format!("[Image: {}]", parts.join(" "))
}

/// Which inline image graphics protocol the current terminal supports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ImageProtocol {
    /// Kitty Graphics Protocol (`\x1b_G...`); PNG only in this port.
    Kitty,
    /// iTerm2 inline-image escape (`\x1b]1337;File=...`); PNG / JPEG / GIF / WebP.
    ITerm2,
    /// No inline graphics; the metadata placeholder renders instead.
    None,
}

/// Detect the inline image protocol the host terminal supports. The
/// `PA_IMAGE_PROTOCOL` env override (`kitty`/`iterm2`/`off`/`none`)
/// wins for debugging and tests; otherwise the standard env markers for
/// each supported terminal pick the protocol.
#[must_use]
pub fn detect_image_protocol() -> ImageProtocol {
    if let Ok(value) = std::env::var("PA_IMAGE_PROTOCOL") {
        return match value.trim().to_ascii_lowercase().as_str() {
            "kitty" => ImageProtocol::Kitty,
            "iterm2" | "iterm" => ImageProtocol::ITerm2,
            _ => ImageProtocol::None,
        };
    }
    // Inside tmux or GNU screen, inherited outer TERM_PROGRAM / KITTY_WINDOW_ID
    // vars would emit raw graphics escapes without multiplexer passthrough.
    if std::env::var_os("TMUX").is_some() || std::env::var_os("STY").is_some() {
        return ImageProtocol::None;
    }
    if std::env::var_os("KITTY_WINDOW_ID").is_some()
        || std::env::var_os("GHOSTTY_RESOURCES_DIR").is_some()
    {
        return ImageProtocol::Kitty;
    }
    let term_program = std::env::var("TERM_PROGRAM")
        .unwrap_or_default()
        .to_ascii_lowercase();
    match term_program.as_str() {
        "kitty" | "ghostty" | "wezterm" | "rex" => return ImageProtocol::Kitty,
        "iterm.app" => return ImageProtocol::ITerm2,
        _ => {}
    }
    if std::env::var_os("ITERM_SESSION_ID").is_some() {
        return ImageProtocol::ITerm2;
    }
    ImageProtocol::None
}

/// Whether `protocol` can render the given mime type natively. Kitty
/// decodes PNG via `f=100`; iTerm2 accepts any of the four supported
/// web image types.
#[must_use]
pub fn protocol_supports(protocol: ImageProtocol, mime_type: &str) -> bool {
    match protocol {
        ImageProtocol::Kitty => mime_type == "image/png",
        ImageProtocol::ITerm2 => matches!(
            mime_type,
            "image/png" | "image/jpeg" | "image/gif" | "image/webp"
        ),
        ImageProtocol::None => false,
    }
}

/// The reported pixel size of one terminal cell, or a reasonable
/// 2:1 default when the host cannot report it. Queried once per call —
/// the caller caches the result for the layout pass.
#[must_use]
pub fn terminal_cell_px() -> (u16, u16) {
    const FALLBACK: (u16, u16) = (10, 20);
    match crossterm::terminal::window_size() {
        Ok(ws) if ws.columns > 0 && ws.rows > 0 && ws.width > 0 && ws.height > 0 => {
            let cell_w = (ws.width / ws.columns).max(1);
            let cell_h = (ws.height / ws.rows).max(1);
            (cell_w, cell_h)
        }
        _ => FALLBACK,
    }
}

/// Compute the `(cols, rows)` cell footprint for an image of pixel
/// size `(width, height)` painted within `content_width` columns
/// (clamped to 80) and at most 20 rows, preserving aspect ratio.
#[must_use]
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
pub fn image_cell_size(
    width_px: u32,
    height_px: u32,
    content_width: usize,
    cell_px: (u16, u16),
) -> (u16, u16) {
    #[allow(clippy::cast_possible_truncation)]
    let max_cols = content_width.clamp(1, 80) as u32;
    let max_rows: u32 = 20;
    let cell_w = u32::from(cell_px.0).max(1);
    let cell_h = u32::from(cell_px.1).max(1);
    let nat_cols = width_px.div_ceil(cell_w).max(1);
    let nat_rows = height_px.div_ceil(cell_h).max(1);
    // Scale down by the tighter axis; never scale up beyond native size.
    let scale_x = f64::from(nat_cols) / f64::from(max_cols);
    let scale_y = f64::from(nat_rows) / f64::from(max_rows);
    let scale = scale_x.max(scale_y).max(1.0);
    let cols = (f64::from(nat_cols) / scale)
        .round()
        .clamp(1.0, f64::from(max_cols)) as u32;
    let rows = (f64::from(nat_rows) / scale)
        .round()
        .clamp(1.0, f64::from(max_rows)) as u32;
    (cols as u16, rows as u16)
}

/// The Kitty "delete all placements" escape: stop existing placements
/// cleanly before emitting a fresh layout. `q=2` suppresses the
/// terminal's APC reply (nothing would otherwise read it from stdin).
#[must_use]
pub fn kitty_delete_all() -> &'static str {
    "\x1b_Ga=d,d=A,q=2\x1b\\"
}

/// Emit a chunked Kitty PNG placement: one `a=T,f=100,t=d` transmission
/// split across 4096-byte base64 chunks, all with `C=1,q=2` so the
/// terminal never moves the cursor and never replies on stdin.
#[must_use]
pub fn kitty_place_png(png_bytes: &[u8], cols: u16, rows: u16) -> String {
    use base64::Engine;
    let encoded = base64::engine::general_purpose::STANDARD.encode(png_bytes);
    kitty_place_png_b64(&encoded, cols, rows)
}

#[must_use]
fn kitty_place_png_b64(encoded: &str, cols: u16, rows: u16) -> String {
    use std::fmt::Write as _;
    let chunk_size: usize = 4096;
    let total = encoded.len();
    let mut out = String::with_capacity(total + 64);
    if total <= chunk_size {
        let _ = write!(out, "\x1b_Ga=T,f=100,t=d,c={cols},r={rows},C=1,q=2,m=0;");
        out.push_str(encoded);
        out.push_str("\x1b\\");
        return out;
    }
    let mut pos = 0;
    let mut first = true;
    while pos < total {
        let end = (pos + chunk_size).min(total);
        let more = end < total;
        let m = u8::from(more);
        if first {
            let _ = write!(out, "\x1b_Ga=T,f=100,t=d,c={cols},r={rows},C=1,q=2,m={m};");
            first = false;
        } else {
            let _ = write!(out, "\x1b_Gm={m};");
        }
        out.push_str(&encoded[pos..end]);
        out.push_str("\x1b\\");
        pos = end;
    }
    out
}

/// The iTerm2 inline-image escape: the whole payload rides one OSC
/// 1337 sequence (no chunking is specified).
#[must_use]
pub fn iterm2_place_image(image_bytes: &[u8], cols: u16, rows: u16) -> String {
    use base64::Engine;
    let encoded = base64::engine::general_purpose::STANDARD.encode(image_bytes);
    iterm2_place_image_b64(&encoded, cols, rows)
}

#[must_use]
fn iterm2_place_image_b64(encoded: &str, cols: u16, rows: u16) -> String {
    format!(
        "\x1b]1337;File=inline=1;width={cols};height={rows};preserveAspectRatio=1:{encoded}\x07"
    )
}

/// The `(len, mtime_nanos)` identity the stat-keyed cache uses for a
/// given image file. Carried through the placement marker so the
/// post-draw paint can hit the same bounded cache as the layout pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ImageIdentity {
    pub len: u64,
    pub mtime_secs: i64,
    pub mtime_nanos: u32,
}

/// One image placement reserved by the layout pass; the renderer
/// consumes these to emit the actual Kitty/iTerm2 escape sequences.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PendingImagePlacement {
    pub path: std::path::PathBuf,
    pub identity: ImageIdentity,
    pub mime_type: &'static str,
    pub cols: u16,
    pub rows: u16,
}

/// One image placement resolved to its screen (row, col), with the span
/// fitting cleanly inside the chat viewport.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ScreenImagePlacement {
    pub path: std::path::PathBuf,
    pub identity: ImageIdentity,
    pub mime_type: &'static str,
    pub cols: u16,
    pub rows: u16,
    pub screen_x: u16,
    pub screen_y: u16,
}

/// The APC marker prefix for a pending image placement: the renderer
/// detects it at zero visible width (it is a complete `\x1b_...\x1b\\`
/// APC sequence, `escape_len` reads past it). `strip_ansi` and
/// `normalize_terminal_output` already drop it before any text paint.
pub(crate) const PLACEMENT_MARKER_PREFIX: &str = "\x1b_Pi";
pub(crate) const PLACEMENT_MARKER_TERMINATOR: &str = "\x1b\\";

/// Encode `placement` as a self-contained APC marker: no thread-local
/// registry, so a cached layout can replay the marker across frames
/// and the paint can still decode the full placement.
#[must_use]
pub(crate) fn encode_placement_marker(placement: &PendingImagePlacement) -> String {
    use base64::Engine;
    let mime_idx: u8 = match placement.mime_type {
        "image/jpeg" => 1,
        "image/gif" => 2,
        "image/webp" => 3,
        _ => 0,
    };
    let path_string = placement.path.to_string_lossy();
    let path_bytes = path_string.as_bytes();
    let mut record = Vec::with_capacity(4 + 2 + 2 + 1 + 8 + 8 + 4 + 2 + path_bytes.len());
    record.extend_from_slice(b"PIMG");
    record.extend_from_slice(&placement.cols.to_le_bytes());
    record.extend_from_slice(&placement.rows.to_le_bytes());
    record.push(mime_idx);
    record.extend_from_slice(&placement.identity.len.to_le_bytes());
    record.extend_from_slice(&placement.identity.mtime_secs.to_le_bytes());
    record.extend_from_slice(&placement.identity.mtime_nanos.to_le_bytes());
    #[allow(clippy::cast_possible_truncation)]
    let path_len = path_bytes.len().min(u16::MAX as usize) as u16;
    record.extend_from_slice(&path_len.to_le_bytes());
    record.extend_from_slice(&path_bytes[..path_len as usize]);
    let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&record);
    format!("{PLACEMENT_MARKER_PREFIX}{encoded}{PLACEMENT_MARKER_TERMINATOR}")
}

/// Decode a placement marker whose APC body is the given base64
/// slice; a malformed marker returns `None` and the row paints blank.
#[must_use]
pub(crate) fn decode_placement_marker(body_b64: &str) -> Option<PendingImagePlacement> {
    use base64::Engine;
    const HEADER_LEN: usize = 4 + 2 + 2 + 1 + 8 + 8 + 4 + 2;
    let record = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(body_b64)
        .ok()?;
    if record.len() < HEADER_LEN {
        return None;
    }
    if &record[0..4] != b"PIMG" {
        return None;
    }
    let cols = u16::from_le_bytes([record[4], record[5]]);
    let rows = u16::from_le_bytes([record[6], record[7]]);
    let mime_idx = record[8];
    let len = u64::from_le_bytes([
        record[9], record[10], record[11], record[12], record[13], record[14], record[15],
        record[16],
    ]);
    let mtime_secs = i64::from_le_bytes([
        record[17], record[18], record[19], record[20], record[21], record[22], record[23],
        record[24],
    ]);
    let mtime_nanos = u32::from_le_bytes([record[25], record[26], record[27], record[28]]);
    let path_len = u16::from_le_bytes([record[29], record[30]]) as usize;
    if record.len() < HEADER_LEN + path_len {
        return None;
    }
    let path_bytes = &record[HEADER_LEN..HEADER_LEN + path_len];
    let mime_type = match mime_idx {
        1 => "image/jpeg",
        2 => "image/gif",
        3 => "image/webp",
        _ => "image/png",
    };
    // UTF-8 path reconstruction is the portable path: in practice every path reaching the
    // placement marker is already UTF-8 (resolved through `url::Url::to_file_path`/the
    // markdown source), so the lossy fallback preserves identity for every realistic path
    // without the `-F unsafe-code` violation the pa-tui crate enforces.
    let path = std::path::PathBuf::from(String::from_utf8_lossy(path_bytes).into_owned());
    Some(PendingImagePlacement {
        path,
        identity: ImageIdentity {
            len,
            mtime_secs,
            mtime_nanos,
        },
        mime_type,
        cols,
        rows,
    })
}

/// Scan a line for a placement marker span (an APC `\x1b_Pi...\x1b\\`
/// sequence at any position). `None` for a line that has none.
#[must_use]
pub(crate) fn line_placement(line: &crate::Line) -> Option<PendingImagePlacement> {
    for span in line {
        if let Some(body) = placement_body(&span.content) {
            return decode_placement_marker(body);
        }
    }
    None
}

fn placement_body(content: &str) -> Option<&str> {
    let after = content.strip_prefix(PLACEMENT_MARKER_PREFIX)?;
    let end = after.find(PLACEMENT_MARKER_TERMINATOR)?;
    Some(&after[..end])
}

/// Paint `placements` onto the real terminal using the given
/// protocol, diffing against `previous` so nothing is re-emitted when
/// nothing moved. Returns the updated `previous` list the caller
/// stores for the next paint.
///
/// # Errors
///
/// Propagates any `std::io::Error` from writing the escape sequences
/// to stdout; the caller aborts the current frame's paint on error.
pub fn paint_image_placements(
    protocol: ImageProtocol,
    previous: &[ScreenImagePlacement],
    placements: &[ScreenImagePlacement],
) -> std::io::Result<Vec<ScreenImagePlacement>> {
    use std::io::Write as _;
    if protocol == ImageProtocol::None {
        return Ok(Vec::new());
    }
    if placements == previous {
        return Ok(previous.to_vec());
    }
    let mut out = std::io::stdout().lock();
    if !previous.is_empty() && protocol == ImageProtocol::Kitty {
        out.write_all(kitty_delete_all().as_bytes())?;
    }
    for placement in placements {
        let Some(encoded) = read_image_base64_cached(placement) else {
            continue;
        };
        write!(
            out,
            "\x1b[{row};{col}H",
            row = placement.screen_y.saturating_add(1),
            col = placement.screen_x.saturating_add(1)
        )?;
        match protocol {
            ImageProtocol::Kitty => {
                out.write_all(
                    kitty_place_png_b64(&encoded, placement.cols, placement.rows).as_bytes(),
                )?;
            }
            ImageProtocol::ITerm2 => {
                out.write_all(
                    iterm2_place_image_b64(&encoded, placement.cols, placement.rows).as_bytes(),
                )?;
            }
            ImageProtocol::None => {}
        }
    }
    out.flush()?;
    Ok(placements.to_vec())
}

/// Clear every Kitty placement the terminal is currently displaying;
/// a no-op for the iTerm2 and no-protocol paths (iTerm2 images scroll
/// out with the cells they occupy).
///
/// # Errors
///
/// Propagates any `std::io::Error` from writing the clear sequence
/// to stdout.
pub fn clear_image_placements(protocol: ImageProtocol) -> std::io::Result<()> {
    use std::io::Write as _;
    if protocol != ImageProtocol::Kitty {
        return Ok(());
    }
    let mut out = std::io::stdout().lock();
    out.write_all(kitty_delete_all().as_bytes())?;
    out.flush()
}

/// Bounded-size cached base64 payload for one placement, keyed by
/// `(path, identity)` so row-by-row scrolling never re-reads or
/// re-encodes the file from disk.
fn read_image_base64_cached(placement: &ScreenImagePlacement) -> Option<std::rc::Rc<str>> {
    use base64::Engine;
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::rc::Rc;
    const MAX_BYTES: u64 = 16 * 1024 * 1024;
    const MAX_ENTRIES: usize = 8;
    thread_local! {
        static B64_CACHE: RefCell<VecDeque<(std::path::PathBuf, ImageIdentity, Rc<str>)>> =
            const { RefCell::new(VecDeque::new()) };
    }
    if let Some(hit) = B64_CACHE.with(|cache| {
        cache
            .borrow()
            .iter()
            .find(|(p, id, _)| p == &placement.path && *id == placement.identity)
            .map(|(_, _, b64)| Rc::clone(b64))
    }) {
        return Some(hit);
    }
    let meta = std::fs::metadata(&placement.path).ok()?;
    if !meta.is_file() || meta.len() > MAX_BYTES {
        return None;
    }
    let bytes = std::fs::read(&placement.path).ok()?;
    let encoded: Rc<str> = Rc::from(base64::engine::general_purpose::STANDARD.encode(&bytes));
    B64_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if cache.len() >= MAX_ENTRIES {
            cache.pop_front();
        }
        cache.push_back((
            placement.path.clone(),
            placement.identity,
            Rc::clone(&encoded),
        ));
    });
    Some(encoded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;

    fn tiny_png(width: u32, height: u32) -> String {
        let mut bytes = vec![0x89, b'P', b'N', b'G'];
        bytes.extend(vec![0u8; 12]); // length + IHDR tag
        bytes.extend(width.to_be_bytes());
        bytes.extend(height.to_be_bytes());
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    #[test]
    fn png_dimensions_parse_from_payload() {
        let data = tiny_png(64, 32);
        assert_eq!(
            get_image_dimensions_prefix(&data, "image/png", IMAGE_DIMENSIONS_PREFIX_BYTES),
            Some(ImageDimensions {
                width_px: 64,
                height_px: 32
            })
        );
        assert_eq!(
            get_image_dimensions_prefix(&data, "image/jpeg", IMAGE_DIMENSIONS_PREFIX_BYTES),
            None
        );
        assert_eq!(
            get_image_dimensions_prefix("!!!", "image/png", IMAGE_DIMENSIONS_PREFIX_BYTES),
            None
        );
    }

    #[test]
    fn jpeg_dimensions_parse_from_sof_marker() {
        let mut bytes = vec![0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10];
        bytes.extend(*b"JFIF");
        bytes.extend(vec![0u8; 12]); // APP0 body
        bytes.extend([0xff, 0xc0, 0x00, 0x11, 0x08]); // SOF0
        bytes.extend(720u16.to_be_bytes()); // height
        bytes.extend(1080u16.to_be_bytes()); // width
        bytes.extend(vec![0u8; 8]); // SOF payload tail: the scan needs
                                    // `offset + 9 < len`
        let data = base64::engine::general_purpose::STANDARD.encode(bytes);
        assert_eq!(
            get_image_dimensions_prefix(&data, "image/jpeg", IMAGE_DIMENSIONS_PREFIX_BYTES),
            Some(ImageDimensions {
                width_px: 1080,
                height_px: 720
            })
        );
    }

    #[test]
    fn gif_and_webp_dimensions_parse() {
        let mut gif = b"GIF89a".to_vec();
        gif.extend(32u16.to_le_bytes());
        gif.extend(16u16.to_le_bytes());
        let data = base64::engine::general_purpose::STANDARD.encode(gif);
        assert_eq!(
            get_image_dimensions_prefix(&data, "image/gif", IMAGE_DIMENSIONS_PREFIX_BYTES),
            Some(ImageDimensions {
                width_px: 32,
                height_px: 16
            })
        );

        let mut webp = b"RIFF".to_vec();
        webp.extend([0x24, 0x00, 0x00, 0x00]); // size
        webp.extend(b"WEBPVP8X");
        webp.extend(vec![0u8; 14]); // VP8X size + flags + canvas minus-1
        webp[24] = 0x63; // width - 1 = 99
        webp[27] = 0x4f; // height - 1 = 79
        let data = base64::engine::general_purpose::STANDARD.encode(webp);
        assert_eq!(
            get_image_dimensions_prefix(&data, "image/webp", IMAGE_DIMENSIONS_PREFIX_BYTES),
            Some(ImageDimensions {
                width_px: 100,
                height_px: 80
            })
        );
    }

    #[test]
    fn the_prefix_read_stays_bounded_around_whitespace_padding() {
        let padded = format!("{}{}", tiny_png(64, 32), " ".repeat(1 << 20));
        assert_eq!(
            get_image_dimensions_prefix(&padded, "image/png", IMAGE_DIMENSIONS_PREFIX_BYTES),
            Some(ImageDimensions {
                width_px: 64,
                height_px: 32
            })
        );
        let newline = format!("{}\n", tiny_png(64, 32));
        assert_eq!(
            get_image_dimensions_prefix(&newline, "image/png", IMAGE_DIMENSIONS_PREFIX_BYTES),
            Some(ImageDimensions {
                width_px: 64,
                height_px: 32
            })
        );
        assert_eq!(
            get_image_dimensions_prefix(
                &" ".repeat(4096),
                "image/png",
                IMAGE_DIMENSIONS_PREFIX_BYTES
            ),
            None
        );
    }

    #[test]
    fn the_prefix_read_never_touches_the_payload_past_the_budget() {
        // A payload whose prefix decodes but whose tail (past the
        // budget) is invalid base64 still reports its dimensions.
        let header = tiny_png(640, 480);
        let poisoned = format!("{header}{}{}", "A".repeat(4096), "!".repeat(64));
        assert_eq!(
            get_image_dimensions_prefix(&poisoned, "image/png", IMAGE_DIMENSIONS_PREFIX_BYTES),
            Some(ImageDimensions {
                width_px: 640,
                height_px: 480
            })
        );
        // A header that spills past the budget reports None: dims sit
        // at byte 16 here, so a 12-byte budget cannot see them.
        assert_eq!(get_image_dimensions_prefix(&header, "image/png", 12), None);
    }

    #[test]
    fn fallback_text_shapes() {
        assert_eq!(
            image_fallback("image/png", None, None),
            "[Image: [image/png]]"
        );
        assert_eq!(
            image_fallback(
                "image/png",
                Some(ImageDimensions {
                    width_px: 800,
                    height_px: 600
                }),
                None
            ),
            "[Image: [image/png] 800x600]"
        );
        assert_eq!(
            image_fallback(
                "image/png",
                Some(ImageDimensions {
                    width_px: 8,
                    height_px: 6
                }),
                Some("shot.png")
            ),
            "[Image: shot.png [image/png] 8x6]"
        );
    }

    #[test]
    fn is_image_line_detects_both_protocols() {
        assert!(is_image_line("\x1b_Ga=T;QUJD\x1b\\"));
        assert!(is_image_line("\x1b[3A\x1b_Ga=T;QUJD\x1b\\"));
        assert!(is_image_line("\x1b]1337;File=inline=1:QQ\x07"));
        assert!(!is_image_line("plain row"));
    }

    #[test]
    fn detect_image_protocol_reads_the_env_override_first() {
        let keys = [
            "PA_IMAGE_PROTOCOL",
            "TMUX",
            "STY",
            "KITTY_WINDOW_ID",
            "GHOSTTY_RESOURCES_DIR",
            "TERM_PROGRAM",
            "ITERM_SESSION_ID",
        ];
        let saved: Vec<_> = keys.iter().map(|k| (*k, std::env::var_os(k))).collect();
        for key in &keys {
            std::env::remove_var(key);
        }
        std::env::set_var("PA_IMAGE_PROTOCOL", "kitty");
        assert_eq!(detect_image_protocol(), ImageProtocol::Kitty);
        std::env::set_var("PA_IMAGE_PROTOCOL", "iterm2");
        assert_eq!(detect_image_protocol(), ImageProtocol::ITerm2);
        std::env::set_var("PA_IMAGE_PROTOCOL", "off");
        assert_eq!(detect_image_protocol(), ImageProtocol::None);
        std::env::set_var("PA_IMAGE_PROTOCOL", "none");
        assert_eq!(detect_image_protocol(), ImageProtocol::None);
        std::env::remove_var("PA_IMAGE_PROTOCOL");

        std::env::set_var("KITTY_WINDOW_ID", "1");
        assert_eq!(detect_image_protocol(), ImageProtocol::Kitty);
        std::env::remove_var("KITTY_WINDOW_ID");

        std::env::set_var("GHOSTTY_RESOURCES_DIR", "/tmp");
        assert_eq!(detect_image_protocol(), ImageProtocol::Kitty);
        std::env::remove_var("GHOSTTY_RESOURCES_DIR");

        for program in ["kitty", "Ghostty", "WEZTERM", "rex"] {
            std::env::set_var("TERM_PROGRAM", program);
            assert_eq!(
                detect_image_protocol(),
                ImageProtocol::Kitty,
                "program: {program}"
            );
        }
        std::env::set_var("TERM_PROGRAM", "iTerm.app");
        assert_eq!(detect_image_protocol(), ImageProtocol::ITerm2);
        std::env::remove_var("TERM_PROGRAM");

        std::env::set_var("ITERM_SESSION_ID", "w0t0p0");
        assert_eq!(detect_image_protocol(), ImageProtocol::ITerm2);
        std::env::remove_var("ITERM_SESSION_ID");

        // Inside tmux or GNU screen, inherited outer terminal env vars must
        // not emit raw graphics escapes unless PA_IMAGE_PROTOCOL overrides.
        std::env::set_var("TERM_PROGRAM", "rex");
        std::env::set_var("TMUX", "/tmp/tmux-1000/default,123,0");
        assert_eq!(detect_image_protocol(), ImageProtocol::None);
        std::env::set_var("PA_IMAGE_PROTOCOL", "kitty");
        assert_eq!(detect_image_protocol(), ImageProtocol::Kitty);
        std::env::remove_var("PA_IMAGE_PROTOCOL");
        std::env::remove_var("TMUX");
        std::env::set_var("STY", "1234.pts-0.host");
        assert_eq!(detect_image_protocol(), ImageProtocol::None);
        std::env::remove_var("STY");
        std::env::remove_var("TERM_PROGRAM");

        assert_eq!(detect_image_protocol(), ImageProtocol::None);
        for (key, value) in saved {
            match value {
                Some(v) => std::env::set_var(key, v),
                None => std::env::remove_var(key),
            }
        }
    }

    #[test]
    fn protocol_supports_matches_each_terminals_native_formats() {
        assert!(protocol_supports(ImageProtocol::Kitty, "image/png"));
        for mime in ["image/jpeg", "image/gif", "image/webp"] {
            assert!(!protocol_supports(ImageProtocol::Kitty, mime));
        }
        for mime in ["image/png", "image/jpeg", "image/gif", "image/webp"] {
            assert!(protocol_supports(ImageProtocol::ITerm2, mime));
        }
        for mime in ["image/png", "image/jpeg"] {
            assert!(!protocol_supports(ImageProtocol::None, mime));
        }
    }

    #[test]
    fn image_cell_size_fits_within_the_viewport_and_keeps_aspect() {
        let cell = (10, 20);
        // Wide landscape image clamps to width.
        let (cols, rows) = image_cell_size(1280, 720, 80, cell);
        assert!(cols <= 80, "cols within max_cols: {cols}");
        assert!(rows <= 20, "rows within max_rows: {rows}");
        assert!(cols >= 2 * rows, "16:9 stays wide: {cols}x{rows}");
        // Tall portrait image clamps to height.
        let (cols, rows) = image_cell_size(480, 2000, 80, cell);
        assert!(rows <= 20, "rows clamp: {rows}");
        assert!(cols < rows, "portrait stays tall: {cols}x{rows}");
        // Tiny image stays at natural size (never scaled up).
        let (cols, rows) = image_cell_size(20, 40, 80, cell);
        assert_eq!((cols, rows), (2, 2));
        // Huge image clamps to the tighter bound.
        let (cols, rows) = image_cell_size(10_000, 10_000, 80, cell);
        assert!(cols <= 80 && rows <= 20);
        assert!(cols >= 1 && rows >= 1);
        // Content width narrower than 80 clamps cols accordingly.
        let (cols, _rows) = image_cell_size(1280, 720, 30, cell);
        assert!(cols <= 30);
    }

    #[test]
    fn kitty_place_png_carries_c1_and_q2_in_a_single_chunk() {
        let bytes = vec![0u8; 128];
        let out = kitty_place_png(&bytes, 10, 5);
        assert!(out.starts_with("\x1b_Ga=T,f=100,t=d,c=10,r=5,C=1,q=2,m=0;"));
        assert!(out.ends_with("\x1b\\"));
        // One chunk only.
        assert_eq!(out.matches("\x1b_G").count(), 1);
    }

    #[test]
    fn kitty_place_png_splits_long_payloads_across_chunks_with_m_flags() {
        // 3200 raw bytes encodes to ~4268 base64 chars; two 4096 chunks.
        let bytes = vec![0xaau8; 3200];
        let out = kitty_place_png(&bytes, 20, 10);
        let chunks: Vec<&str> = out.matches("\x1b_G").collect();
        assert_eq!(chunks.len(), 2, "two Kitty chunks");
        assert!(out.contains("c=20,r=10,C=1,q=2,m=1;"));
        assert!(out.contains("\x1b_Gm=0;"));
        // Every chunk ends with the APC terminator.
        let count = out.matches("\x1b\\").count();
        assert_eq!(count, 2);
    }

    #[test]
    fn iterm2_place_image_wraps_the_base64_payload_in_osc_1337() {
        let bytes = vec![1u8, 2, 3, 4];
        let out = iterm2_place_image(&bytes, 7, 3);
        assert!(out.starts_with("\x1b]1337;File=inline=1;width=7;height=3;preserveAspectRatio=1:"));
        assert!(out.ends_with('\x07'));
        assert!(out.contains("AQIDBA==")); // base64 of [1,2,3,4]
    }

    #[test]
    fn placement_marker_roundtrips() {
        let placement = PendingImagePlacement {
            path: std::path::PathBuf::from("/tmp/plots/loss.png"),
            identity: ImageIdentity {
                len: 12_345,
                mtime_secs: 1_700_000_000,
                mtime_nanos: 456_789,
            },
            mime_type: "image/png",
            cols: 42,
            rows: 7,
        };
        let marker = encode_placement_marker(&placement);
        assert!(marker.starts_with(PLACEMENT_MARKER_PREFIX));
        assert!(marker.ends_with(PLACEMENT_MARKER_TERMINATOR));
        // The marker has zero visible width (`escape_len` reads past the APC).
        assert_eq!(crate::width::str_width(&marker), 0);
        let line = vec![crate::Span::raw(marker), crate::Span::raw(" ".repeat(10))];
        let decoded = line_placement(&line).expect("decoded placement");
        assert_eq!(decoded, placement);
    }

    #[test]
    fn line_placement_returns_none_without_a_marker() {
        let line = vec![crate::Span::raw("plain row")];
        assert!(line_placement(&line).is_none());
    }
}
