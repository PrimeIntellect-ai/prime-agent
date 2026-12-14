//! The guest end of a bot's parent edge. A guest daemon started with
//! `PRIME_AGENT_REMOTE_PARENT=<owner name>` shows one parent family member.
//! A send to that member appends one line to `remote-parent.jsonl` in the
//! agent dir and answers `queued`. The owner's daemon reads the file over the
//! link (`read_remote_parent`) and delivers each line at most once. A
//! line's sequence number is its 1-based absolute line index; a read
//! whose cursor covers the head of the file compacts the acknowledged lines
//! away, so the file stays bounded by what the owner has not read yet.

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

pub const REMOTE_PARENT_ENV: &str = "PRIME_AGENT_REMOTE_PARENT";
/// The parent name a bot sees for its owner.
pub const REMOTE_PARENT_NAME: &str = "owner";
/// The family member id of the remote parent inside the guest.
pub const REMOTE_PARENT_TARGET: &str = "remote-parent";
const OUTBOX_FILE: &str = "remote-parent.jsonl";
/// The most lines one read answers: a backlog is read in pages, so one
/// answer never outgrows a link frame.
/// The compaction sidecar: how many acknowledged lines a past read
/// dropped from the head of the outbox. A line's sequence number stays
/// its absolute index (`base + local index`), so compaction never
/// renumbers what the owner's ledger already holds.
const STATE_FILE: &str = "remote-parent-state.json";
pub const READ_PAGE_LINES: usize = 64;
/// The most lines the outbox may hold ahead of the owner's read: past it
/// a send fails instead of growing an unbounded backlog.
pub const MAX_PENDING_LINES: usize = 2_000;
/// The most bytes the outbox may hold ahead of the owner's read.
pub const MAX_PENDING_BYTES: usize = 16 * 1024 * 1024;
/// The most bytes one read of the outbox ever takes: the file is
/// guest-writable, so a replaced huge file yields a bounded read, and
/// compaction waits until the whole file fits within it.
const MAX_READ_BYTES: u64 = MAX_PENDING_BYTES as u64 + 1024 * 1024;
/// The most bytes one outbox line may hold and still read back: a longer
/// line keeps its sequence number but never enters a page.
const MAX_LINE_BYTES: usize = 1024 * 1024;
/// A read compacts the acknowledged head once it holds at least this many
/// lines, so the rewrite amortizes across reads and the catch-up scan
/// never walks the whole file from byte 0 forever.
const COMPACT_MIN_LINES: usize = 128;

/// Orders every outbox mutation in this process: the append, the read's
/// ack advance, and the compaction rewrite.
static OUTBOX_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// The compaction sidecar's content.
#[derive(Debug, Default, Serialize, Deserialize)]
struct OutboxState {
    /// Lines dropped from the head of the outbox by past compactions.
    base: u64,
    /// The outbox's byte length at the last compaction: a file shorter
    /// than this was replaced or truncated, so the base resets and the
    /// whole file counts from line 1 again.
    base_bytes: u64,
}

/// The owner's name when this daemon runs inside a bot.
#[must_use]
pub fn remote_parent_name() -> Option<String> {
    std::env::var(REMOTE_PARENT_ENV)
        .ok()
        .filter(|name| !name.trim().is_empty())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteParentEntry {
    #[serde(default)]
    pub seq: u64,
    pub id: String,
    pub message: String,
    pub at_ms: u64,
}

/// Append one message for the owner, durable before it returns. The
/// outbox is bounded: past [`MAX_PENDING_LINES`] lines or
/// [`MAX_PENDING_BYTES`] bytes the append fails, so a bot whose owner
/// never reads cannot grow the guest's disk without end.
/// # Errors
/// Returns an error when the outbox file cannot be written or synced, or
/// the backlog is at its cap.
pub fn append(agent_dir: &Path, message: &str) -> Result<RemoteParentEntry> {
    let _guard = OUTBOX_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let entry = RemoteParentEntry {
        seq: 0,
        id: format!("botmsg_{}", uuid::Uuid::new_v4()),
        message: message.to_string(),
        at_ms: crate::util::now_ms(),
    };
    let mut line = serde_json::to_value(&entry)?;
    if let Some(object) = line.as_object_mut() {
        object.remove("seq");
    }
    let path = outbox_path(agent_dir);
    // The cap check counts the line about to land, not just the file as
    // it stands, and reads neither the whole file nor its whole line
    // count: the size comes from the metadata and the line count stops
    // at the cap.
    let current_bytes = std::fs::metadata(&path).map_or(0, |metadata| metadata.len());
    let current_lines = count_lines_capped(&path);
    let torn = last_byte(&path).is_some_and(|byte| byte != b'\n');
    let prefix = if torn { "\n" } else { "" };
    let payload = format!("{prefix}{line}\n");
    if current_lines >= MAX_PENDING_LINES
        || current_bytes as usize + payload.len() > MAX_PENDING_BYTES
    {
        anyhow::bail!(
            "the owner outbox is full ({current_lines} lines, {current_bytes} bytes): the              owner has not read it"
        );
    }
    let created = !path.exists();
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)?;
    // One write per line: O_APPEND keeps concurrent writers' lines whole.
    file.write_all(payload.as_bytes())?;
    file.sync_all()?;
    // The first line also makes the new file's directory entry durable.
    if created {
        pa_core::platform::fs::sync_directory(agent_dir)?;
    }
    Ok(entry)
}

/// The outbox's newline count, streamed and stopped at
/// [`MAX_PENDING_LINES`]: a replaced huge file is scanned only as far as
/// the cap needs.
fn count_lines_capped(path: &Path) -> usize {
    use std::io::Read;
    let Ok(mut file) = std::fs::File::open(path) else {
        return 0;
    };
    let mut buffer = [0u8; 8192];
    let mut lines = 0;
    loop {
        let Ok(read) = file.read(&mut buffer) else {
            return lines;
        };
        if read == 0 {
            return lines;
        }
        for byte in &buffer[..read] {
            if *byte == b'\n' {
                lines += 1;
            }
        }
        if lines >= MAX_PENDING_LINES {
            return lines;
        }
    }
}

/// The outbox's last byte, read without the rest of the file.
fn last_byte(path: &Path) -> Option<u8> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    if len == 0 {
        return None;
    }
    file.seek(SeekFrom::Start(len - 1)).ok()?;
    let mut byte = [0u8; 1];
    file.read_exact(&mut byte).ok()?;
    Some(byte[0])
}

/// sequence number. A read whose `after_seq` covers the head of the file
/// compacts it: the acknowledged lines are dropped in one atomic rewrite,
/// so a catch-up never rescans the whole file from byte 0 forever. A
/// line's sequence number is its absolute index (the compaction base plus
/// its index in the file), so compaction never renumbers a line the
/// owner's ledger already holds.
/// # Errors
///
/// Returns an error when the outbox file exists but cannot be read.
pub fn read_after(agent_dir: &Path, after_seq: u64) -> Result<Vec<RemoteParentEntry>> {
    use std::io::Read;
    let _guard = OUTBOX_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let path = outbox_path(agent_dir);
    let mut file = match std::fs::File::open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let len = file.metadata()?.len();
    // A capped stream, never a whole-file read: a directly replaced huge
    // file yields at most MAX_READ_BYTES, and compaction waits until the
    // whole file was read so it never drops an unread tail.
    let mut bytes = Vec::new();
    (&mut file).take(MAX_READ_BYTES).read_to_end(&mut bytes)?;
    let whole_file_read = len <= MAX_READ_BYTES;
    let mut state = read_state(agent_dir);
    // A file smaller than the last compaction left was replaced or
    // truncated: the base resets, and the whole file counts from line 1
    // again.
    if len < state.base_bytes {
        state.base = 0;
        state.base_bytes = 0;
    }
    let complete = complete_lines(&bytes).count() as u64;
    // A regressed cursor (a restored owner ledger) may name lines the
    // base already dropped; those are gone, so the read resumes at the
    // first line the file still holds.
    let first_seq = state.base + 1;
    // The acknowledged head: every complete line the cursor covers.
    let acked = after_seq.saturating_sub(state.base).min(complete);
    if acked >= COMPACT_MIN_LINES as u64 && whole_file_read {
        compact(agent_dir, &bytes, acked as usize, &mut state)?;
    }
    Ok(complete_lines(&bytes)
        .zip(first_seq..)
        .filter(|(_, seq)| *seq > after_seq)
        .filter_map(|(line, seq)| {
            if line.len() > MAX_LINE_BYTES {
                // An oversized line keeps its number but never reads
                // back, the same as an unparseable one.
                return None;
            }
            let entry: RemoteParentEntry = serde_json::from_slice(line).ok()?;
            Some(RemoteParentEntry { seq, ..entry })
        })
        .take(READ_PAGE_LINES)
        .collect())
}

/// The outbox file's complete (newline-terminated) lines, in order.
fn complete_lines(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    bytes
        .split_inclusive(|byte| *byte == b'\n')
        .filter(|line| line.last() == Some(&b'\n'))
}

/// Drop the first `acked` complete lines in one atomic rewrite and advance
/// the sidecar's base. The torn tail, if any, is kept byte-for-byte: it
/// never counted as a line, so it never takes a sequence number.
fn compact(agent_dir: &Path, bytes: &[u8], acked: usize, state: &mut OutboxState) -> Result<()> {
    let kept: Vec<&[u8]> = complete_lines(bytes).skip(acked).collect();
    let mut rewritten = Vec::with_capacity(bytes.len());
    for line in kept {
        rewritten.extend_from_slice(line);
    }
    // The bytes after the last newline, empty when the file ends on one.
    rewritten.extend_from_slice(
        bytes
            .split(|byte| *byte == b'\n')
            .next_back()
            .unwrap_or_default(),
    );
    let path = outbox_path(agent_dir);
    let temp = agent_dir.join(format!("{OUTBOX_FILE}.tmp{}", std::process::id()));
    std::fs::write(&temp, &rewritten)?;
    std::fs::rename(&temp, &path).with_context(|| format!("compact {}", path.display()))?;
    state.base += acked as u64;
    state.base_bytes = rewritten.len() as u64;
    write_state(agent_dir, state)
}

/// The outbox and its sidecar paths.
fn outbox_path(agent_dir: &Path) -> PathBuf {
    agent_dir.join(OUTBOX_FILE)
}

/// The compaction sidecar; a missing or torn file reads as an empty base.
fn read_state(agent_dir: &Path) -> OutboxState {
    std::fs::read_to_string(agent_dir.join(STATE_FILE))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

/// Write the compaction sidecar atomically.
fn write_state(agent_dir: &Path, state: &OutboxState) -> Result<()> {
    let path = agent_dir.join(STATE_FILE);
    let temp = agent_dir.join(format!("{STATE_FILE}.tmp{}", std::process::id()));
    std::fs::write(&temp, serde_json::to_string(state)?)?;
    std::fs::rename(&temp, &path).with_context(|| format!("write {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(agent_dir: &Path, message: &str) -> RemoteParentEntry {
        append(agent_dir, message).unwrap()
    }

    #[test]
    fn the_outbox_caps_its_pending_lines() {
        use std::fmt::Write;
        let dir = tempfile::tempdir().unwrap();
        // A backlog the owner never read, written as the guest would have.
        let mut backlog = String::new();
        for index in 0..MAX_PENDING_LINES {
            writeln!(
                backlog,
                "{{\"id\":\"m{index}\",\"message\":\"hello\",\"atMs\":1}}"
            )
            .expect("write to String");
        }
        std::fs::write(outbox_path(dir.path()), backlog).unwrap();
        let error = append(dir.path(), "one too many").unwrap_err().to_string();
        assert!(error.contains("the owner outbox is full"), "{error}");
        // The capped file still reads: the owner catches up and frees it.
        let read = read_after(dir.path(), 0).unwrap();
        assert_eq!(read.len(), READ_PAGE_LINES);
        assert_eq!(read[0].seq, 1);
        assert_eq!(read[0].message, "hello");
    }

    #[test]
    fn the_outbox_caps_its_pending_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let big = "x".repeat(1024 * 1024);
        let mut appended = 0;
        while append(dir.path(), &big).is_ok() {
            appended += 1;
            assert!(
                appended <= MAX_PENDING_BYTES / (1024 * 1024) + 1,
                "never capped"
            );
        }
        assert!(appended >= 1);
        let error = append(dir.path(), &big).unwrap_err().to_string();
        assert!(error.contains("the owner outbox is full"), "{error}");
    }

    #[test]
    fn an_ack_advancing_past_the_head_compacts_the_file() {
        let dir = tempfile::tempdir().unwrap();
        for index in 0..(COMPACT_MIN_LINES + READ_PAGE_LINES) {
            entry(dir.path(), &format!("message-{index}"));
        }
        let size_before = std::fs::read(outbox_path(dir.path())).unwrap().len();
        // The owner read every line but the last page.
        let acked_to = (COMPACT_MIN_LINES + READ_PAGE_LINES - READ_PAGE_LINES) as u64;
        let page = read_after(dir.path(), acked_to).unwrap();
        assert_eq!(page.len(), READ_PAGE_LINES);
        assert_eq!(page[0].seq, acked_to + 1);
        // The acknowledged head is gone; the sequence numbers did not move.
        let bytes = std::fs::read(outbox_path(dir.path())).unwrap();
        assert!(bytes.len() < size_before);
        assert_eq!(complete_lines(&bytes).count(), READ_PAGE_LINES);
        let again = read_after(dir.path(), acked_to).unwrap();
        assert_eq!(again.len(), READ_PAGE_LINES);
        assert_eq!(again[0].seq, acked_to + 1);
        assert_eq!(again[0].message, format!("message-{acked_to}"));
        // A fresh entry lands after the kept lines, with the next number.
        entry(dir.path(), "fresh");
        let tail = read_after(dir.path(), acked_to + READ_PAGE_LINES as u64).unwrap();
        assert_eq!(tail.len(), 1);
        assert_eq!(tail[0].message, "fresh");
        assert_eq!(
            tail[0].seq,
            (COMPACT_MIN_LINES + READ_PAGE_LINES + 1) as u64
        );
    }

    #[test]
    fn an_append_that_would_pass_the_byte_cap_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        // A backlog filled to just under the byte cap, written as the
        // guest would have: the file itself is not over the cap yet.
        let target = MAX_PENDING_BYTES - 100;
        let mut backlog = String::new();
        let filler = "x".repeat(1024);
        while backlog.len() + filler.len() < target {
            backlog.push_str(&filler);
            backlog.push('\n');
        }
        let remaining = target - backlog.len();
        if remaining > 1 {
            backlog.push_str(&"x".repeat(remaining - 1));
            backlog.push('\n');
        }
        std::fs::write(outbox_path(dir.path()), backlog).unwrap();
        assert_eq!(
            std::fs::metadata(outbox_path(dir.path())).unwrap().len() as usize,
            target
        );
        // One more line pushes it over: the append is refused before it
        // lands, not after.
        let error = append(dir.path(), &"y".repeat(200))
            .unwrap_err()
            .to_string();
        assert!(error.contains("the owner outbox is full"), "{error}");
        assert_eq!(
            std::fs::metadata(outbox_path(dir.path())).unwrap().len() as usize,
            target,
            "the file never crossed the cap"
        );
    }

    #[test]
    fn a_directly_replaced_huge_outbox_reads_bounded() {
        use std::fmt::Write as _;
        let dir = tempfile::tempdir().unwrap();
        // A replaced file far past the read cap, full of complete lines.
        let mut replaced = String::new();
        let filler = "x".repeat(1024);
        let mut lines = 0;
        while replaced.len() < 4 * MAX_READ_BYTES as usize {
            let _ = writeln!(
                replaced,
                "{{\"id\":\"m{lines}\",\"message\":\"{filler}\",\"atMs\":1}}"
            );
            lines += 1;
        }
        std::fs::write(outbox_path(dir.path()), replaced).unwrap();
        let size = std::fs::metadata(outbox_path(dir.path())).unwrap().len();

        // The read is bounded: a full page comes back, numbered from 1.
        let read = read_after(dir.path(), 0).unwrap();
        assert_eq!(read.len(), READ_PAGE_LINES);
        assert_eq!(read[0].seq, 1);
        assert_eq!(read[0].message, filler);

        // An ack deep in the file never rewrites it: compaction waits
        // until the whole file fits in one bounded read.
        let read = read_after(dir.path(), 4_000).unwrap();
        assert!(!read.is_empty());
        assert_eq!(read[0].seq, 4_001);
        assert_eq!(
            std::fs::metadata(outbox_path(dir.path())).unwrap().len(),
            size,
            "the oversized file was not compacted from a partial read"
        );

        // A single line past the per-line cap keeps its number but never
        // reads back.
        let mut mixed = String::new();
        let _ = writeln!(mixed, "{{\"id\":\"small\",\"message\":\"ok\",\"atMs\":1}}");
        let _ = writeln!(
            mixed,
            "{{\"id\":\"huge\",\"message\":\"{}\",\"atMs\":1}}",
            "y".repeat(2 * MAX_LINE_BYTES)
        );
        let _ = writeln!(mixed, "{{\"id\":\"tail\",\"message\":\"ok\",\"atMs\":1}}");
        std::fs::write(outbox_path(dir.path()), mixed).unwrap();
        let read = read_after(dir.path(), 0).unwrap();
        let messages: Vec<&str> = read.iter().map(|entry| entry.message.as_str()).collect();
        assert_eq!(messages, vec!["ok", "ok"]);
    }

    #[test]
    fn a_small_ack_does_not_rewrite_the_file() {
        let dir = tempfile::tempdir().unwrap();
        entry(dir.path(), "one");
        entry(dir.path(), "two");
        let read = read_after(dir.path(), 1).unwrap();
        assert_eq!(read.len(), 1);
        assert_eq!(read[0].message, "two");
        assert!(!dir.path().join(STATE_FILE).exists());
    }

    #[test]
    fn a_torn_tail_survives_compaction_without_a_number() {
        let dir = tempfile::tempdir().unwrap();
        for index in 0..COMPACT_MIN_LINES {
            entry(dir.path(), &format!("message-{index}"));
        }
        // A crash tore the next line: no newline, so it counts for nothing.
        let path = outbox_path(dir.path());
        let mut bytes = std::fs::read(&path).unwrap();
        bytes.extend_from_slice(b"{\"torn\"");
        std::fs::write(&path, &bytes).unwrap();
        let read = read_after(dir.path(), COMPACT_MIN_LINES as u64).unwrap();
        assert!(read.is_empty(), "the torn line never numbered");
        let after = std::fs::read(&path).unwrap();
        assert_eq!(after.last(), Some(&b'"'));
        // The next append starts the torn line on a fresh line: it
        // becomes a complete-but-unparseable line (lost, but numbered),
        // and the whole line lands after it.
        entry(dir.path(), "whole");
        let read = read_after(dir.path(), COMPACT_MIN_LINES as u64).unwrap();
        assert_eq!(read.len(), 1);
        assert_eq!(read[0].message, "whole");
        assert_eq!(read[0].seq, COMPACT_MIN_LINES as u64 + 2);
    }

    #[test]
    fn a_torn_line_loses_only_itself() {
        let dir = tempfile::tempdir().unwrap();
        append(dir.path(), "first").unwrap();
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(dir.path().join(OUTBOX_FILE))
            .unwrap();
        std::io::Write::write_all(&mut file, br#"{"id":"torn"#).unwrap();
        append(dir.path(), "second").unwrap();
        let entries = read_after(dir.path(), 0).unwrap();
        let messages: Vec<&str> = entries.iter().map(|entry| entry.message.as_str()).collect();
        assert_eq!(messages, ["first", "second"]);
        assert_eq!(entries[1].seq, 3, "the torn line keeps its own line");
    }
}
