//! Standalone Markdown image blocks inside assistant text: parse
//! `![alt](target)` lines, resolve local-only paths, and stat/sniff the
//! file through a bounded `(path, len, mtime)` cache so scroll and
//! repaint stay off the disk.
//!
//! The port keeps the same fallback-only contract as every other image
//! surface (see `image_component.rs` and `tool_card/layout.rs`): we
//! never emit Kitty/iTerm2 graphics for an inline Markdown image; we
//! only render the same `[mime · WxH]` metadata row the tool-card image
//! path uses, with a text fallback when the file is unavailable.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use super::MarkdownStyle;
use crate::image_load::detect_supported_image_mime_from_bytes;
use crate::terminal_image::{
    encode_placement_marker, get_image_dimensions_bytes, image_cell_size_bounded,
    protocol_supports, ImageDimensions, ImageIdentity, ImageProtocol, PendingImagePlacement,
};
use crate::{Line, Span};
use ratatui::style::Style;

/// Maximum file size we are willing to open for a Markdown image. A
/// multi-gigabyte path accidentally referenced as `![](/dev/zero)` must
/// never pull the TUI into a huge read; this mirrors the attach-image
/// skill's limit.
pub(crate) const MAX_IMAGE_BYTES: u64 = 16 * 1024 * 1024;

/// Prefix the sniff reads to detect mime type and header dimensions.
/// Four kilobytes covers the longest supported header (JPEG with large
/// APP0/APP1 segments) without touching the payload.
const SNIFF_BYTES: usize = 4100;

/// Bounded FIFO capacity for the per-session image cache. The limit
/// caps the stat/read work during one repaint across all inline images
/// in the visible transcript.
const CACHE_CAPACITY: usize = 32;

/// Resolved image file metadata; the render and count paths share one
/// lookup so geometry and paint produce the same row count.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ImageInfo {
    pub(crate) mime_type: &'static str,
    pub(crate) dimensions: Option<ImageDimensions>,
    pub(crate) byte_len: u64,
    pub(crate) filename: String,
    /// Canonical, absolute path of the resolved image file. Carried so
    /// the pixel renderer can read the bytes the sniff already proved
    /// safe (regular file, under 16 MiB, supported mime).
    pub(crate) canonical_path: std::path::PathBuf,
    /// Stat identity (len, mtime) the paint path's cache keys on.
    pub(crate) identity: ImageIdentity,
}

#[derive(Clone)]
struct CacheEntry {
    path: PathBuf,
    len: u64,
    mtime: SystemTime,
    info: ImageInfo,
}

thread_local! {
    static CACHE: RefCell<Vec<CacheEntry>> = const { RefCell::new(Vec::new()) };
}

/// Parse a single trimmed Markdown line as a `![alt](target)` image.
///
/// The parse succeeds only when the line is nothing but the image: the
/// caller is responsible for ensuring the paragraph contains exactly
/// this line, so we never reinterpret an inline image inside running
/// text. Supports the `CommonMark` image destination + optional title:
/// `![alt](<path with spaces>)`, `![alt](path "title")`, `![alt](path (title))`,
/// and nested parens inside an unbracketed destination. Rejects any
/// trailing content after the closing `)` so `![a](a.png) [x](b.zip)`
/// falls through to the inline renderer and both parts render.
pub(crate) fn parse_image_line(line: &str) -> Option<(String, String)> {
    let rest = line.strip_prefix("![")?;
    let (alt, after_bracket) = split_alt(rest)?;
    if alt.contains("![") {
        return None;
    }
    let inside = after_bracket.strip_prefix("](")?.trim_start();
    let (destination, after_dest) = image_destination(inside)?;
    let after_title = consume_optional_title(after_dest)?.trim_start();
    let ch = after_title.chars().next()?;
    if ch != ')' {
        return None;
    }
    // Reject any trailing content after the closing paren so the inline
    // renderer handles it as "image + link + ...": the image-only path
    // would hide the trailing part.
    if !after_title[ch.len_utf8()..].trim_start().is_empty() {
        return None;
    }
    let target = destination.trim();
    if target.is_empty() || target.contains("![") || target.contains('\n') {
        return None;
    }
    Some((alt.to_string(), target.to_string()))
}

/// Split the alt text at the matching unescaped `]`, allowing balanced
/// `[...]` pairs and backslash-escaped brackets inside — the same shape
/// `CommonMark`'s image syntax accepts (`![a [b] c]` and `![a \] b]`).
/// Returns `(alt, &"]..."` ) when the closer is found, `None` otherwise.
fn split_alt(src: &str) -> Option<(&str, &str)> {
    let mut iter = src.char_indices();
    let mut depth: usize = 0;
    while let Some((index, ch)) = iter.next() {
        match ch {
            '\\' => {
                // Skip the next char: the backslash escapes it regardless
                // of what it is.
                iter.next();
            }
            '[' => depth += 1,
            ']' if depth == 0 => return Some((&src[..index], &src[index..])),
            ']' => depth -= 1,
            _ => {}
        }
    }
    None
}

/// Parse an image destination: either `<path with spaces>` or an
/// unbracketed path whose parens are balanced. Returns the decoded
/// destination (`CommonMark` backslash escapes removed in the unbracketed
/// form so `plot\(1\).png` resolves to `plot(1).png`) and the remainder
/// after it (starting at the title or the `)`).
fn image_destination(src: &str) -> Option<(String, &str)> {
    if let Some(after_angle) = src.strip_prefix('<') {
        let end = after_angle.find('>')?;
        return Some((after_angle[..end].to_string(), &after_angle[end + 1..]));
    }
    let mut out = String::new();
    let mut depth: usize = 0;
    let mut iter = src.char_indices().peekable();
    while let Some((index, ch)) = iter.next() {
        match ch {
            '\\' => {
                // CommonMark: a backslash escape consumes an ASCII
                // punctuation char that follows, emitting only the
                // escaped char — so `\(` and `\)` are literal parens
                // (not nesting delimiters) and leave no backslash in
                // the destination.
                if let Some(&(_, next)) = iter.peek() {
                    if is_ascii_punct(next) {
                        out.push(next);
                        iter.next();
                        continue;
                    }
                }
                out.push('\\');
            }
            '(' => {
                depth += 1;
                out.push('(');
            }
            ')' if depth == 0 => return Some((out, &src[index..])),
            ')' => {
                depth -= 1;
                out.push(')');
            }
            _ if ch.is_whitespace() && depth == 0 => {
                return Some((out, &src[index..]));
            }
            _ => out.push(ch),
        }
    }
    None
}

/// `CommonMark` ASCII punctuation: the set `\` escapes in links and
/// destinations (`!` through `/`, `:` through `@`, `[` through `` ` ``,
/// `{` through `~`).
fn is_ascii_punct(ch: char) -> bool {
    matches!(
        ch,
        '!' | '"'
            | '#'
            | '$'
            | '%'
            | '&'
            | '\''
            | '('
            | ')'
            | '*'
            | '+'
            | ','
            | '-'
            | '.'
            | '/'
            | ':'
            | ';'
            | '<'
            | '='
            | '>'
            | '?'
            | '@'
            | '['
            | '\\'
            | ']'
            | '^'
            | '_'
            | '`'
            | '{'
            | '|'
            | '}'
            | '~'
    )
}

/// Consume an optional Markdown image title (`"..."`, `'...'`, or
/// `(...)`) preceded by whitespace; returns the remainder after it,
/// or the input unchanged when no title is present.
fn consume_optional_title(src: &str) -> Option<&str> {
    let trimmed = src.trim_start();
    let delim = trimmed.chars().next()?;
    if delim != '"' && delim != '\'' && delim != '(' {
        return Some(src);
    }
    let close = match delim {
        '"' => '"',
        '\'' => '\'',
        _ => ')',
    };
    let after_open = &trimmed[delim.len_utf8()..];
    let mut chars = after_open.char_indices();
    while let Some((index, ch)) = chars.next() {
        if ch == '\\' {
            // Skip an escaped character (`\"`, `\'`, `\)`, `\\`) so it
            // never prematurely closes the title.
            let _ = chars.next();
            continue;
        }
        if ch == close {
            return Some(&after_open[index + close.len_utf8()..]);
        }
    }
    None
}

/// Normalize a Markdown image target to a local filesystem path. Remote
/// URLs and opaque schemes return `None`; relative paths resolve against
/// the view's cwd (passed in through `base`, same as every other link
/// resolution path in the markdown renderer).
pub(crate) fn resolve_local_image_path(target: &str, base: Option<&url::Url>) -> Option<PathBuf> {
    let mut target = target.trim();
    if target.starts_with('<') && target.ends_with('>') && target.len() >= 2 {
        target = &target[1..target.len() - 1];
    }
    let lower = target.to_ascii_lowercase();
    for scheme in [
        "http://", "https://", "data:", "mailto:", "ssh://", "ftp://", "ftps://", "git:",
    ] {
        if lower.starts_with(scheme) {
            return None;
        }
    }
    if let Some(stripped) = target.strip_prefix("file://") {
        // `file:///abs/path` keeps one leading slash; `file://host/path`
        // is not a filesystem path we can read.
        let abs = stripped.strip_prefix('/')?;
        let decoded = percent_decode(abs)?;
        return Some(PathBuf::from(format!("/{decoded}")));
    }
    if target == "~" {
        return home_dir();
    }
    if let Some(rest) = target.strip_prefix("~/") {
        let decoded = percent_decode(rest)?;
        return Some(home_dir()?.join(decoded));
    }
    let decoded = percent_decode(target)?;
    let path = PathBuf::from(&decoded);
    if path.is_absolute() {
        return Some(path);
    }
    let base_path = base?.to_file_path().ok()?;
    Some(base_path.join(path))
}

fn percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16)?;
            let lo = (bytes[i + 2] as char).to_digit(16)?;
            out.push((hi * 16 + lo) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

/// Stat and sniff the given path through the bounded per-session cache.
/// Returns `None` for a missing path, a non-regular file, an unsupported
/// image format, or a file larger than [`MAX_IMAGE_BYTES`].
pub(crate) fn lookup_image(path: &Path) -> Option<ImageInfo> {
    let canonical = path.canonicalize().ok()?;
    let meta = std::fs::metadata(&canonical).ok()?;
    if !meta.is_file() {
        return None;
    }
    let byte_len = meta.len();
    if byte_len > MAX_IMAGE_BYTES {
        return None;
    }
    let mtime = meta.modified().ok()?;
    CACHE.with(|cell| {
        if let Some(entry) = cell
            .borrow()
            .iter()
            .find(|entry| entry.path == canonical && entry.len == byte_len && entry.mtime == mtime)
        {
            return Some(entry.info.clone());
        }
        let identity = identity_from(byte_len, mtime);
        let info = load_image_info(&canonical, byte_len, identity)?;
        let mut cache = cell.borrow_mut();
        cache.retain(|entry| entry.path != canonical);
        cache.push(CacheEntry {
            path: canonical,
            len: byte_len,
            mtime,
            info: info.clone(),
        });
        while cache.len() > CACHE_CAPACITY {
            cache.remove(0);
        }
        Some(info)
    })
}

fn load_image_info(path: &Path, byte_len: u64, identity: ImageIdentity) -> Option<ImageInfo> {
    use std::io::Read;
    let mut file = std::fs::File::open(path).ok()?;
    let mut buffer = vec![0u8; SNIFF_BYTES];
    let read = file.read(&mut buffer).ok()?;
    buffer.truncate(read);
    let mime_type = detect_supported_image_mime_from_bytes(&buffer)?;
    let dimensions = dimensions_from_prefix(mime_type, &buffer);
    let filename = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    Some(ImageInfo {
        mime_type,
        dimensions,
        byte_len,
        filename,
        canonical_path: path.to_path_buf(),
        identity,
    })
}

fn identity_from(byte_len: u64, mtime: SystemTime) -> ImageIdentity {
    // UNIX epoch seconds fit in i64 for ~292 billion years in either
    // direction; clamp to that range so every stored mtime is lossless.
    match mtime.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(d) => ImageIdentity {
            len: byte_len,
            mtime_secs: i64::try_from(d.as_secs()).unwrap_or(i64::MAX),
            mtime_nanos: d.subsec_nanos(),
        },
        Err(e) => ImageIdentity {
            len: byte_len,
            mtime_secs: i64::try_from(e.duration().as_secs()).map_or(i64::MIN, i64::saturating_neg),
            mtime_nanos: e.duration().subsec_nanos(),
        },
    }
}

fn dimensions_from_prefix(mime: &str, bytes: &[u8]) -> Option<ImageDimensions> {
    // The sniff already reads up to `SNIFF_BYTES` (~4 KiB), so the
    // dimension decode reads the WHOLE sniffed buffer — no second
    // narrower budget that would truncate JPEG SOF0 markers sitting
    // past byte 1024 (large APP0/APP1 headers push them further).
    get_image_dimensions_bytes(bytes, mime)
}

/// Decide whether an image block renders as a real pixel placement
/// rather than the one-line metadata row. All four gates must hold:
/// `show_images` must be on, no fullscreen fallback guard is active,
/// a protocol other than `None` is configured, and the protocol
/// natively supports the file's mime type (Kitty is PNG only).
#[must_use]
pub(crate) fn pixel_mode_active(style: &MarkdownStyle, mime_type: &str) -> bool {
    if !style.show_images || crate::image_component::fullscreen_image_fallback_active() {
        return false;
    }
    match style.image_protocol {
        Some(protocol) if protocol != ImageProtocol::None => protocol_supports(protocol, mime_type),
        _ => false,
    }
}

/// Compute the pixel placement geometry for `info`, respecting the
/// style's cached cell size and the paragraph `content_width`. The
/// viewport-bounded `image_max_rows` already excludes the caption row
/// (see `AgentView::image_max_rows`): a budget of 1 still fits a 1-row
/// image plus its caption, and a budget of 0 — a viewport too short to
/// hold any image at all — falls back to the metadata row.
#[must_use]
pub(crate) fn placement_for(
    info: &ImageInfo,
    style: &MarkdownStyle,
    content_width: usize,
) -> Option<PendingImagePlacement> {
    let dims = info.dimensions?;
    // `MarkdownStyle::image_max_rows` already subtracts the caption row (see
    // `AgentView::image_max_rows`), so a budget of 1 still fits a 1-row
    // image plus its caption. Only a 0-row budget — a viewport too short
    // to hold any image at all — falls back to the metadata row.
    if style.image_max_rows == 0 {
        return None;
    }
    let (cols, rows) = image_cell_size_bounded(
        dims.width_px,
        dims.height_px,
        content_width,
        style.image_cell_px,
        style.image_max_rows,
    );
    Some(PendingImagePlacement {
        path: info.canonical_path.clone(),
        identity: info.identity,
        mime_type: info.mime_type,
        cols,
        rows,
        row_offset: 0,
        width_px: dims.width_px,
        height_px: dims.height_px,
    })
}

/// Paint rows for a pixel-mode image block: `placement.rows` blank
/// rows (the first carries the self-contained APC marker — zero
/// visible width — so the post-draw pass knows the image's screen
/// position) plus one dim caption line under it.
pub(crate) fn pixel_image_rows(
    placement: &PendingImagePlacement,
    info: &ImageInfo,
    alt: &str,
    style: &MarkdownStyle,
) -> Vec<Line> {
    let mut rows = Vec::with_capacity(placement.rows as usize + 1);
    let pad = " ".repeat(placement.cols as usize);
    // Every image row carries its own zero-width APC marker with the
    // row offset baked in. A partly-scrolled viewport reads the FIRST
    // visible marker row to recover `clip_top` without having to find
    // a top row that has already scrolled off.
    for row in 0..placement.rows {
        let per_row = PendingImagePlacement {
            row_offset: row,
            ..placement.clone()
        };
        let line: Line = vec![
            Span::raw(encode_placement_marker(&per_row)),
            Span::raw(pad.clone()),
        ];
        rows.push(line);
    }
    rows.push(vec![Span::styled(
        pixel_caption_text(info, alt),
        pixel_caption_style(style),
    )]);
    rows
}

/// The dim caption under a pixel-mode image: `alt · WxH`, or the
/// bracketed metadata text when no alt is provided.
fn pixel_caption_text(info: &ImageInfo, alt: &str) -> String {
    let alt = alt.trim();
    match info.dimensions {
        Some(dims) if !alt.is_empty() => {
            format!("{alt} \u{b7} {}\u{d7}{}", dims.width_px, dims.height_px)
        }
        Some(dims) => format!(
            "[{} \u{b7} {}\u{d7}{}]",
            info.mime_type, dims.width_px, dims.height_px
        ),
        None if !alt.is_empty() => alt.to_string(),
        None => format!("[{}]", info.mime_type),
    }
}

fn pixel_caption_style(style: &MarkdownStyle) -> Style {
    style.body.add_modifier(ratatui::style::Modifier::DIM)
}

/// Count rows for a pixel-mode image block: the exact match of
/// [`pixel_image_rows`] (`placement.rows` blank rows plus one caption).
#[must_use]
pub(crate) fn pixel_image_row_count(placement: &PendingImagePlacement) -> usize {
    placement.rows as usize + 1
}

/// The metadata placeholder row shared with tool-card images
/// (`image_rows` in `tool_card/layout.rs`). One line, no wrap-sensitive
/// decoration; any width wider than the text keeps the row exactly one
/// line, which is the whole point of its row-count parity contract.
pub(crate) fn image_metadata_spans(info: &ImageInfo, style: &MarkdownStyle) -> Vec<Span> {
    let text = metadata_text(info);
    vec![Span::styled(text, style.body)]
}

/// The textual fallback for an unavailable image (`show_images = false`,
/// missing file, non-image data, or a remote URL). One line, so the
/// paint and count paths stay height-identical regardless of alt width
/// or path length.
pub(crate) fn image_fallback_spans(
    alt: &str,
    filename: Option<&str>,
    style: &MarkdownStyle,
) -> Vec<Span> {
    let text = fallback_text(alt, filename);
    vec![Span::styled(text, style.body)]
}

fn metadata_text(info: &ImageInfo) -> String {
    match info.dimensions {
        Some(dims) => format!(
            "    \u{2570}\u{2500} [{} \u{b7} {}\u{d7}{}]",
            info.mime_type, dims.width_px, dims.height_px
        ),
        None => format!(
            "    \u{2570}\u{2500} [{} \u{b7} {} omitted]",
            info.mime_type,
            crate::tool_card::format_size(info.byte_len as usize)
        ),
    }
}

fn fallback_text(alt: &str, filename: Option<&str>) -> String {
    let alt = alt.trim();
    match (alt.is_empty(), filename) {
        (false, Some(name)) if !name.is_empty() => format!("[Image: {alt} ({name})]"),
        (false, _) => format!("[Image: {alt}]"),
        (true, Some(name)) if !name.is_empty() => format!("[Image: {name}]"),
        (true, _) => "[Image]".to_string(),
    }
}

/// Test-only reset for the shared cache.
#[cfg(test)]
pub(crate) fn clear_cache_for_tests() {
    CACHE.with(|cell| cell.borrow_mut().clear());
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Write;

    fn tmp_dir() -> tempfile::TempDir {
        tempfile::tempdir().expect("tempdir")
    }

    fn write_png(path: &Path, width: u32, height: u32) {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]);
        bytes.extend_from_slice(&[0, 0, 0, 13]);
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.extend_from_slice(&[8, 2, 0, 0, 0, 0, 0, 0, 0]);
        let mut file = fs::File::create(path).expect("png");
        file.write_all(&bytes).expect("write png");
    }

    #[test]
    fn parses_standalone_markdown_image_line() {
        assert_eq!(
            parse_image_line("![Loss curve](/tmp/loss.png)"),
            Some(("Loss curve".into(), "/tmp/loss.png".into()))
        );
        assert_eq!(
            parse_image_line("![](relative/plot.png)"),
            Some((String::new(), "relative/plot.png".into()))
        );
    }

    #[test]
    fn rejects_non_standalone_or_malformed_image_lines() {
        assert!(parse_image_line("look: ![x](a.png)").is_none());
        assert!(parse_image_line("![x](a.png) trailing").is_none());
        assert!(parse_image_line("![nested ![x](a.png)](b.png)").is_none());
        assert!(parse_image_line("![alt]()").is_none());
        assert!(parse_image_line("![alt](a.png").is_none());
        // A trailing Markdown link must NOT be consumed as the image
        // destination — the inline renderer draws image + link instead.
        assert!(parse_image_line("![a](a.png) [download](b.zip)").is_none());
    }

    #[test]
    fn parses_titles_angle_brackets_and_nested_parens() {
        assert_eq!(
            parse_image_line(r#"![plot](plot.png "Loss curve")"#),
            Some(("plot".into(), "plot.png".into()))
        );
        assert_eq!(
            parse_image_line("![plot](<my plot.png> 'title')"),
            Some(("plot".into(), "my plot.png".into()))
        );
        assert_eq!(
            parse_image_line("![plot](plot.png (curve))"),
            Some(("plot".into(), "plot.png".into()))
        );
        assert_eq!(
            parse_image_line("![a](my(file).png)"),
            Some(("a".into(), "my(file).png".into()))
        );
    }

    #[test]
    fn resolves_local_targets_and_rejects_remote() {
        let base = url::Url::from_directory_path("/root/project").unwrap();
        assert_eq!(
            resolve_local_image_path("plots/loss.png", Some(&base)),
            Some(PathBuf::from("/root/project/plots/loss.png"))
        );
        assert_eq!(
            resolve_local_image_path("/tmp/loss.png", None),
            Some(PathBuf::from("/tmp/loss.png"))
        );
        assert_eq!(
            resolve_local_image_path("<file:///tmp/with%20space.png>", None),
            Some(PathBuf::from("/tmp/with space.png"))
        );
        assert!(resolve_local_image_path("https://example.com/x.png", None).is_none());
        assert!(resolve_local_image_path("HTTP://example.com/x.png", None).is_none());
        assert!(resolve_local_image_path("data:image/png;base64,AAA", None).is_none());
    }

    #[test]
    fn lookup_rejects_missing_non_regular_and_oversized_paths() {
        clear_cache_for_tests();
        assert!(lookup_image(Path::new("/nonexistent/x.png")).is_none());
        let dir = tmp_dir();
        assert!(lookup_image(dir.path()).is_none());
        let too_big = dir.path().join("big.png");
        {
            let f = fs::File::create(&too_big).unwrap();
            f.set_len(MAX_IMAGE_BYTES + 1).unwrap();
        }
        assert!(lookup_image(&too_big).is_none());
    }

    #[test]
    fn lookup_caches_until_the_file_changes_on_disk() {
        clear_cache_for_tests();
        let dir = tmp_dir();
        let path = dir.path().join("loss.png");
        write_png(&path, 128, 64);
        let first = lookup_image(&path).expect("sniffs png");
        assert_eq!(first.mime_type, "image/png");
        assert_eq!(
            first.dimensions,
            Some(ImageDimensions {
                width_px: 128,
                height_px: 64,
            })
        );
        write_png(&path, 640, 480);
        // Bump mtime into the future so the (len, mtime) cache key strictly
        // advances on filesystems with second-granular timestamps — no sleep.
        fs::File::options()
            .write(true)
            .open(&path)
            .and_then(|f| f.set_modified(SystemTime::now() + std::time::Duration::from_secs(5)))
            .expect("set_modified");
        let second = lookup_image(&path).expect("re-sniffs after overwrite");
        assert_eq!(
            second.dimensions,
            Some(ImageDimensions {
                width_px: 640,
                height_px: 480,
            })
        );
    }

    #[test]
    fn metadata_text_matches_tool_card_format() {
        let info = ImageInfo {
            mime_type: "image/png",
            dimensions: Some(ImageDimensions {
                width_px: 64,
                height_px: 32,
            }),
            byte_len: 12_345,
            filename: "loss.png".into(),
            canonical_path: std::path::PathBuf::from("/tmp/loss.png"),
            identity: ImageIdentity {
                len: 12_345,
                mtime_secs: 0,
                mtime_nanos: 0,
            },
        };
        assert_eq!(
            metadata_text(&info),
            "    \u{2570}\u{2500} [image/png \u{b7} 64\u{d7}32]"
        );
        let header_only = ImageInfo {
            dimensions: None,
            byte_len: 186_328,
            ..info
        };
        assert_eq!(
            metadata_text(&header_only),
            "    \u{2570}\u{2500} [image/png \u{b7} 182.0KB omitted]"
        );
    }

    #[test]
    fn fallback_text_shapes() {
        assert_eq!(
            fallback_text("Loss curve", Some("loss.png")),
            "[Image: Loss curve (loss.png)]"
        );
        assert_eq!(fallback_text("", Some("loss.png")), "[Image: loss.png]");
        assert_eq!(fallback_text("Loss curve", None), "[Image: Loss curve]");
        assert_eq!(fallback_text("", None), "[Image]");
    }

    #[test]
    fn parser_accepts_balanced_and_escaped_brackets_in_alt() {
        assert_eq!(
            parse_image_line("![a [b] c](plot.png)"),
            Some(("a [b] c".into(), "plot.png".into()))
        );
        assert_eq!(
            parse_image_line(r"![a \] b](plot.png)"),
            Some((r"a \] b".into(), "plot.png".into()))
        );
    }

    #[test]
    fn parser_trims_whitespace_inside_destination_parens() {
        assert_eq!(
            parse_image_line("![plot]( plot.png )"),
            Some(("plot".into(), "plot.png".into()))
        );
        assert_eq!(
            parse_image_line(r#"![plot](plot.png "title" )"#),
            Some(("plot".into(), "plot.png".into()))
        );
    }

    #[test]
    fn parser_unescapes_parens_in_bare_destination() {
        assert_eq!(
            parse_image_line(r"![plot](plot\(1\).png)"),
            Some(("plot".into(), "plot(1).png".into()))
        );
    }

    #[test]
    fn placement_fits_one_row_image_plus_caption_when_budget_is_one() {
        let info = ImageInfo {
            mime_type: "image/png",
            dimensions: Some(ImageDimensions {
                width_px: 10,
                height_px: 20,
            }),
            byte_len: 100,
            filename: "x.png".into(),
            canonical_path: std::path::PathBuf::from("/tmp/x.png"),
            identity: ImageIdentity {
                len: 100,
                mtime_secs: 0,
                mtime_nanos: 0,
            },
        };
        let base = crate::markdown::MarkdownStyle {
            image_cell_px: (10, 20),
            image_max_rows: 1,
            ..crate::markdown::MarkdownStyle::default()
        };
        let placement = placement_for(&info, &base, 10).expect("1-row placement fits");
        assert_eq!(placement.rows, 1);
        let zero = crate::markdown::MarkdownStyle {
            image_max_rows: 0,
            ..base
        };
        assert!(placement_for(&info, &zero, 10).is_none());
    }
}
