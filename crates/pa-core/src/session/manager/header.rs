//! The header + rlm-depth concern: the first-line header read, the depth
//! validation, and the root depth from the environment.

use super::{Path, SessionHeader};

#[must_use]
pub fn read_session_header(file_path: &Path) -> Option<SessionHeader> {
    use std::io::BufRead;
    let file = std::fs::File::open(file_path).ok()?;
    let mut first_line = String::new();
    std::io::BufReader::new(file)
        .read_line(&mut first_line)
        .ok()?;
    let wrapper: SessionHeaderWrapper = serde_json::from_str(&first_line).ok()?;
    Some(wrapper.header)
}

#[derive(serde::Deserialize)]
struct SessionHeaderWrapper {
    #[serde(flatten)]
    header: SessionHeader,
}

/// The latest `session_info` row's name in a durable session file — the
/// authoritative name a daemon worker's rename writes when the engine's
/// own manager is pathless and never sees the row. `None` when the file
/// is unreadable or carries no name.
///
/// The file is read from its end in bounded chunks (the newest rows are
/// at the tail), so a session file of any size costs only the bytes
/// between its end and the latest name row, not a full scan.
/// Scan backwards for the newest `session_info` row in `file_path`:
/// - `Some(Some(name))`: newest `session_info` row set a non-blank name.
/// - `Some(None)`: newest `session_info` row cleared the name (blank/missing);
///   older `session_info` rows must NOT resurrect the cleared name.
/// - `None`: no `session_info` row exists in the file (or file is unreadable).
#[must_use]
pub fn read_latest_session_info_name(file_path: &Path) -> Option<Option<String>> {
    use std::io::{Read, Seek, SeekFrom};
    #[derive(serde::Deserialize)]
    struct SessionInfoNameRow {
        #[serde(rename = "type")]
        entry_type: String,
        name: Option<String>,
    }
    let info_in = |line: &[u8]| -> Option<Option<String>> {
        let row =
            serde_json::from_str::<SessionInfoNameRow>(std::str::from_utf8(line).ok()?).ok()?;
        if row.entry_type != "session_info" {
            return None;
        }
        Some(
            row.name
                .filter(|name| !name.trim().is_empty())
                .map(|name| name.trim().to_string()),
        )
    };
    let mut file = std::fs::File::open(file_path).ok()?;
    let mut pos = file.metadata().ok()?.len();
    // `pending` holds the bytes already read of the line that straddles
    // the current chunk's start boundary; lines are parsed newest first.
    let mut pending: Vec<u8> = Vec::new();
    while pos > 0 {
        let read = pos.min(8192) as usize;
        pos -= read as u64;
        file.seek(SeekFrom::Start(pos)).ok()?;
        let mut chunk = vec![0u8; read];
        file.read_exact(&mut chunk).ok()?;
        chunk.extend_from_slice(&pending);
        pending.clear();
        let mut segments = chunk.split(|byte| *byte == b'\n');
        // The first segment may continue into an earlier chunk.
        if let Some(first) = segments.next() {
            pending = first.to_vec();
        }
        for segment in segments.rev() {
            if let Some(latest) = info_in(segment) {
                return Some(latest);
            }
        }
    }
    // The read reached the file's start: the pending bytes are the first
    // line, complete.
    info_in(&pending)
}

#[must_use]
pub fn read_latest_session_name(file_path: &Path) -> Option<String> {
    read_latest_session_info_name(file_path).flatten()
}

pub(super) fn is_valid_rlm_depth(value: Option<u64>) -> bool {
    value.is_some_and(|depth| depth < u64::MAX)
}

pub(super) fn root_rlm_depth_from_env() -> u64 {
    match std::env::var("RLM_DEPTH") {
        Ok(value) if value.is_empty() => 0,
        Ok(value) => value
            .parse::<u64>()
            .ok()
            .filter(|depth| is_valid_rlm_depth(Some(*depth)))
            .unwrap_or_else(|| panic!("RLM_DEPTH must be a non-negative integer")),
        Err(_) => 0,
    }
}

pub(super) fn resolve_session_rlm_depth(header: &SessionHeader, _session_path: &Path) -> u64 {
    if is_valid_rlm_depth(header.rlm_depth) {
        return header.rlm_depth.unwrap();
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_rows(dir: &tempfile::TempDir, rows: &[String]) -> std::path::PathBuf {
        let file = dir.path().join("session.jsonl");
        std::fs::write(&file, rows.join("\n") + "\n").unwrap();
        file
    }

    /// The latest `session_info` row wins, found from the file's end.
    #[test]
    fn read_latest_session_name_answers_the_newest_row() {
        let dir = tempfile::tempdir().unwrap();
        let file = write_rows(
            &dir,
            &[
                r#"{"type":"header","rlmDepth":0}"#.to_string(),
                r#"{"type":"session_info","name":"first"}"#.to_string(),
                r#"{"type":"message","text":"x"}"#.to_string(),
                r#"{"type":"session_info","name":"renamed"}"#.to_string(),
                r#"{"type":"message","text":"y"}"#.to_string(),
            ],
        );
        assert_eq!(read_latest_session_name(&file).as_deref(), Some("renamed"));
    }

    /// A name row straddling an 8 KiB chunk boundary reassembles: the row
    /// is split mid-line across two backward chunks and still parses whole.
    #[test]
    fn read_latest_session_name_reassembles_lines_across_chunk_boundaries() {
        let dir = tempfile::tempdir().unwrap();
        let tail_row = r#"{"type":"session_info","name":"after-the-big-line"}"#;
        // Size the first line so the 8 KiB chunk boundary falls inside the
        // name row (it starts right after the first line's newline).
        let prefix = r#"{"type":"message","text":""#;
        let suffix = r#""}"#;
        let first_line_len = 8_192 - 22;
        let padding = first_line_len - prefix.len() - suffix.len();
        let first_line = format!(r#"{{"type":"message","text":"{}"}}"#, "x".repeat(padding));
        assert_eq!(first_line.len(), first_line_len);
        let file = dir.path().join("session.jsonl");
        std::fs::write(&file, format!("{first_line}\n{tail_row}\n")).unwrap();
        let row_start = first_line.len() + 1;
        assert!(
            row_start < 8_192 && 8_192 < row_start + tail_row.len(),
            "the boundary must split the name row"
        );
        assert_eq!(
            read_latest_session_name(&file).as_deref(),
            Some("after-the-big-line")
        );
    }

    /// No name row at all, or only an empty one, answers `None`.
    #[test]
    fn read_latest_session_name_without_a_name_row_is_none() {
        let dir = tempfile::tempdir().unwrap();
        let file = write_rows(
            &dir,
            &[
                r#"{"type":"header"}"#.to_string(),
                r#"{"type":"session_info","name":"  "}"#.to_string(),
                r#"{"type":"message"}"#.to_string(),
            ],
        );
        assert_eq!(read_latest_session_name(&file), None);
        assert_eq!(
            read_latest_session_name(&dir.path().join("missing.jsonl")),
            None
        );
    }
}
