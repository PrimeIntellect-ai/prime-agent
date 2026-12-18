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
#[must_use]
pub fn read_latest_session_name(file_path: &Path) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    #[derive(serde::Deserialize)]
    struct SessionInfoNameRow {
        #[serde(rename = "type")]
        entry_type: String,
        name: Option<String>,
    }
    let name_in = |line: &[u8]| -> Option<String> {
        let row =
            serde_json::from_str::<SessionInfoNameRow>(std::str::from_utf8(line).ok()?).ok()?;
        let name = if row.entry_type == "session_info" {
            row.name
        } else {
            None
        };
        name.filter(|name| !name.trim().is_empty())
            .map(|name| name.trim().to_string())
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
            if let Some(name) = name_in(segment) {
                return Some(name);
            }
        }
    }
    // The read reached the file's start: the pending bytes are the first
    // line, complete.
    name_in(&pending)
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

pub const FORK_ORIGIN_LOG_HEADER_KEY: &str = "forkOriginLog";

fn is_regular_file(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|meta| meta.is_file())
}

/// Extract the explicit fork-origin conversation log recorded on a session header
/// created by `SessionManager::fork_from`.
#[must_use]
pub fn header_fork_origin_log(header: &SessionHeader) -> Option<&str> {
    header
        .rest
        .get(FORK_ORIGIN_LOG_HEADER_KEY)
        .and_then(serde_json::Value::as_str)
        .filter(|path| !path.trim().is_empty())
}

/// Resolve the prompt-prefix `Conversation log:` path for a session file.
///
/// Sessions created via `SessionManager::fork_from` record `forkOriginLog`
/// directly in their header (carrying the root origin verbatim across single
/// and chained forks). All other sessions — including spawned subagents,
/// legacy subagents, and fresh parented sessions created via `new_session` —
/// have no `forkOriginLog` and keep their own `session_file`.
#[must_use]
pub fn resolve_fork_origin_log_path(
    session_file: &Path,
    initial_header: Option<&SessionHeader>,
) -> std::path::PathBuf {
    let from_initial = initial_header.and_then(header_fork_origin_log);
    if let Some(origin) = from_initial {
        return std::path::PathBuf::from(origin);
    }
    let from_disk = is_regular_file(session_file)
        .then(|| read_session_header(session_file))
        .flatten();
    if let Some(origin) = from_disk.as_ref().and_then(header_fork_origin_log) {
        return std::path::PathBuf::from(origin);
    }
    session_file.to_path_buf()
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

    fn write_header(
        path: &Path,
        id: &str,
        rlm_depth: Option<u64>,
        parent_session: Option<&str>,
        fork_origin_log: Option<&str>,
    ) {
        let mut obj = serde_json::Map::new();
        obj.insert("type".into(), serde_json::json!("session"));
        obj.insert("version".into(), serde_json::json!(3));
        obj.insert("id".into(), serde_json::json!(id));
        obj.insert(
            "timestamp".into(),
            serde_json::json!("2026-12-17T00:00:00Z"),
        );
        obj.insert("cwd".into(), serde_json::json!("/tmp"));
        if let Some(depth) = rlm_depth {
            obj.insert("rlmDepth".into(), serde_json::json!(depth));
        }
        if let Some(parent) = parent_session {
            obj.insert("parentSession".into(), serde_json::json!(parent));
        }
        if let Some(origin) = fork_origin_log {
            obj.insert(FORK_ORIGIN_LOG_HEADER_KEY.into(), serde_json::json!(origin));
        }
        std::fs::write(path, format!("{}\n", serde_json::Value::Object(obj))).unwrap();
    }

    #[test]
    fn fork_origin_keeps_own_path_without_explicit_fork_origin() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root.jsonl");
        let parented = dir.path().join("parented.jsonl");
        let legacy_sub = dir.path().join("legacy-sub.jsonl");
        write_header(&root, "root", Some(0), None, None);
        write_header(
            &parented,
            "parented",
            Some(0),
            Some(&root.display().to_string()),
            None,
        );
        write_header(
            &legacy_sub,
            "legacy-sub",
            None,
            Some(&root.display().to_string()),
            None,
        );

        assert_eq!(resolve_fork_origin_log_path(&root, None), root);
        assert_eq!(resolve_fork_origin_log_path(&parented, None), parented);
        assert_eq!(resolve_fork_origin_log_path(&legacy_sub, None), legacy_sub);
    }

    #[test]
    fn fork_origin_returns_recorded_origin_verbatim_even_when_missing_or_relative() {
        let dir = tempfile::tempdir().unwrap();
        let fork = dir.path().join("nested").join("fork.jsonl");
        std::fs::create_dir_all(fork.parent().unwrap()).unwrap();
        write_header(
            &fork,
            "fork",
            Some(0),
            Some("./logs/root.jsonl"),
            Some("./logs/root.jsonl"),
        );

        assert_eq!(
            resolve_fork_origin_log_path(&fork, None),
            std::path::PathBuf::from("./logs/root.jsonl")
        );
    }

    #[cfg(unix)]
    #[test]
    fn fork_origin_does_not_hang_on_fifo_session_path() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("session.fifo");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("mkfifo");
        assert!(status.success());

        assert_eq!(resolve_fork_origin_log_path(&fifo, None), fifo);
    }
}
