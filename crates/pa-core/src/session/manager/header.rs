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

const MAX_FORK_ANCESTOR_DEPTH: usize = 32;

fn is_regular_file(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|meta| meta.is_file())
}

fn resolve_parent_log_path(current_file: &Path, parent_session: &str) -> std::path::PathBuf {
    let parent = Path::new(parent_session);
    if parent.is_absolute() || is_regular_file(parent) {
        return parent.to_path_buf();
    }
    let sibling = current_file
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(parent);
    if is_regular_file(&sibling) {
        sibling
    } else {
        parent.to_path_buf()
    }
}

fn canonical_or_raw(path: &Path) -> std::path::PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Resolve the root fork-origin session log path for prompt-prefix stability.
///
/// Walks same-depth `parent_session` links back to the original session so a
/// single or chained `--fork` keeps the `Conversation log:` line in the system
/// prompt byte-for-byte identical to the parent. Spawned subagents (including
/// legacy subagent headers without `rlm_depth`) stop before their spawning
/// parent.
#[must_use]
pub fn resolve_fork_origin_log_path(
    session_file: &Path,
    initial_header: Option<&SessionHeader>,
) -> std::path::PathBuf {
    let mut current_file = session_file.to_path_buf();
    let mut current_header = initial_header.cloned().or_else(|| {
        is_regular_file(&current_file)
            .then(|| read_session_header(&current_file))
            .flatten()
    });
    let mut visited = std::collections::HashSet::new();
    visited.insert(canonical_or_raw(&current_file));

    for _ in 0..MAX_FORK_ANCESTOR_DEPTH {
        let Some(header) = current_header.as_ref() else {
            break;
        };
        let Some(parent_session) = header
            .parent_session
            .as_deref()
            .filter(|path| !path.trim().is_empty())
        else {
            break;
        };
        // Legacy subagents may carry parent_session with no rlm_depth; do not
        // assume depth 0 when rlm_depth is absent or invalid.
        let Some(current_depth) = header.rlm_depth.filter(|depth| *depth < u64::MAX) else {
            break;
        };
        let parent_path = resolve_parent_log_path(&current_file, parent_session);
        if !visited.insert(canonical_or_raw(&parent_path)) {
            break;
        }
        let parent_header = is_regular_file(&parent_path)
            .then(|| read_session_header(&parent_path))
            .flatten();
        if let Some(parent_header) = parent_header {
            // A legacy root ancestor (no parent_session, no rlm_depth) is depth 0;
            // any parented header missing rlm_depth could be a legacy subagent.
            let parent_depth = parent_header
                .rlm_depth
                .filter(|depth| *depth < u64::MAX)
                .or_else(|| parent_header.parent_session.is_none().then_some(0));
            if parent_depth != Some(current_depth) {
                break;
            }
            current_file = parent_path;
            current_header = Some(parent_header);
        } else {
            // Depth-0 sessions are never spawned subagents, so a recorded
            // parent_session is still a fork source even if the file moved
            // (skip non-regular files such as FIFOs/directories).
            if current_depth == 0 && !parent_path.exists() {
                current_file = parent_path;
            }
            break;
        }
    }

    current_file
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

    fn write_header(path: &Path, id: &str, rlm_depth: u64, parent_session: Option<&str>) {
        let row = serde_json::json!({
            "type": "session",
            "version": 3,
            "id": id,
            "timestamp": "2026-12-17T00:00:00Z",
            "cwd": "/tmp",
            "rlmDepth": rlm_depth,
            "parentSession": parent_session,
        });
        std::fs::write(
            path,
            format!(
                "{row}
"
            ),
        )
        .unwrap();
    }

    #[test]
    fn fork_origin_keeps_own_path_when_not_forked() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root.jsonl");
        write_header(&root, "root", 0, None);
        assert_eq!(resolve_fork_origin_log_path(&root, None), root);
    }

    #[test]
    fn fork_origin_walks_single_and_chained_forks_to_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root.jsonl");
        let fork1 = dir.path().join("fork1.jsonl");
        let fork2 = dir.path().join("fork2.jsonl");
        write_header(&root, "root", 0, None);
        write_header(&fork1, "fork1", 0, Some(&root.display().to_string()));
        write_header(&fork2, "fork2", 0, Some(&fork1.display().to_string()));

        assert_eq!(resolve_fork_origin_log_path(&fork1, None), root);
        assert_eq!(resolve_fork_origin_log_path(&fork2, None), root);
    }

    #[test]
    fn fork_origin_stops_before_spawning_parent_for_subagents() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root.jsonl");
        let sub = dir.path().join("sub.jsonl");
        let sub_fork = dir.path().join("sub-fork.jsonl");
        write_header(&root, "root", 0, None);
        write_header(&sub, "sub", 1, Some(&root.display().to_string()));
        write_header(&sub_fork, "sub-fork", 1, Some(&sub.display().to_string()));

        assert_eq!(resolve_fork_origin_log_path(&sub, None), sub);
        assert_eq!(resolve_fork_origin_log_path(&sub_fork, None), sub);
    }

    #[test]
    fn fork_origin_terminates_on_parent_session_cycles() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.jsonl");
        let b = dir.path().join("b.jsonl");
        write_header(&a, "a", 0, Some(&b.display().to_string()));
        write_header(&b, "b", 0, Some(&a.display().to_string()));

        assert_eq!(resolve_fork_origin_log_path(&a, None), b);
    }

    #[test]
    fn fork_origin_falls_back_to_recorded_parent_when_depth_zero_parent_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("deleted-root.jsonl");
        let fork = dir.path().join("fork.jsonl");
        write_header(&fork, "fork", 0, Some(&missing.display().to_string()));

        assert_eq!(resolve_fork_origin_log_path(&fork, None), missing);
    }

    #[test]
    fn fork_origin_preserves_missing_relative_parent_session_verbatim() {
        let dir = tempfile::tempdir().unwrap();
        let fork = dir.path().join("nested").join("fork.jsonl");
        std::fs::create_dir_all(fork.parent().unwrap()).unwrap();
        write_header(&fork, "fork", 0, Some("./logs/missing-root.jsonl"));

        assert_eq!(
            resolve_fork_origin_log_path(&fork, None),
            std::path::PathBuf::from("./logs/missing-root.jsonl")
        );
    }

    #[test]
    fn fork_origin_ignores_legacy_subagents_without_rlm_depth() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root.jsonl");
        let legacy_sub = dir.path().join("legacy-sub.jsonl");
        write_header(&root, "root", 0, None);
        let row = serde_json::json!({
            "type": "session",
            "version": 3,
            "id": "legacy-sub",
            "timestamp": "2026-12-17T00:00:00Z",
            "cwd": "/tmp",
            "parentSession": root.display().to_string(),
        });
        std::fs::write(
            &legacy_sub,
            format!(
                "{row}
"
            ),
        )
        .unwrap();

        assert_eq!(resolve_fork_origin_log_path(&legacy_sub, None), legacy_sub);
    }

    #[cfg(unix)]
    #[test]
    fn fork_origin_does_not_hang_on_fifo_parent_session() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("parent.fifo");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("mkfifo");
        assert!(status.success());
        let fork = dir.path().join("fork.jsonl");
        write_header(&fork, "fork", 0, Some(&fifo.display().to_string()));

        assert_eq!(resolve_fork_origin_log_path(&fork, None), fork);
    }
}
