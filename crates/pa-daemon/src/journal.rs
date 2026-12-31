//! Append-only recovery journals: the worker journal records the latest
//! busy/operation state and queue snapshots.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

pub(crate) const RECOVERY_JOURNAL_SUFFIX: &str = ".recovery.jsonl";

/// The worker's orphan-process journal file suffix (TS
/// `${workerId}.orphans.jsonl`, beside the recovery journal).
pub(crate) const ORPHAN_JOURNAL_SUFFIX: &str = ".orphans.jsonl";

/// The worker's orphan-process journal path under its descriptor dir.
#[must_use]
pub(crate) fn orphan_journal_path(descriptor_dir: &Path, worker_id: &str) -> std::path::PathBuf {
    descriptor_dir.join(format!("{worker_id}{ORPHAN_JOURNAL_SUFFIX}"))
}

pub(crate) fn append_record(path: &Path, record: &Value) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("open journal {}", path.display()))?;
    let mut line = serde_json::to_string(record)?;
    line.push('\n');
    file.write_all(line.as_bytes())?;
    pa_core::platform::fsync(&file)?;
    Ok(())
}

/// Append several records as ONE durable write: the batch is
/// all-or-nothing; the on-disk bytes match the records appended one by one.
///
/// # Errors
///
/// Returns an error when the open, serialization, write, or sync fails;
/// the loader skips a partial write's truncated trailing lines.
pub(crate) fn append_records(path: &Path, records: &[Value]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("open journal {}", path.display()))?;
    let mut lines = Vec::new();
    for record in records {
        serde_json::to_writer(&mut lines, record)?;
        lines.push(b'\n');
    }
    file.write_all(&lines)?;
    pa_core::platform::fsync(&file)?;
    Ok(())
}

/// Whether the temp journal's data rides a full sync before the swap.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Finalize {
    /// Bare rename, temp synced before the swap: every failure surfaces
    /// immediately.
    Synced,
    /// Bare rename with an UNSYNCED temp: durability is owned by the
    /// append path — a lost compact falls back to the append-only history.
    Bare,
}

pub(crate) fn rewrite_records(path: &Path, records: &[Value], finalize: Finalize) -> Result<()> {
    let temp = path.with_extension(format!("jsonl.tmp-{}", std::process::id()));
    {
        let file = File::create(&temp).with_context(|| format!("create {}", temp.display()))?;
        let mut writer = BufWriter::new(file);
        for record in records {
            let mut line = serde_json::to_string(record)?;
            line.push('\n');
            writer.write_all(line.as_bytes())?;
        }
        writer.flush()?;
        if !matches!(finalize, Finalize::Bare) {
            writer.get_ref().sync_all()?;
        }
    }
    let rename = fs::rename(&temp, path);
    rename.with_context(|| format!("persist {}", path.display()))?;
    Ok(())
}

// Complete records must decode exactly before recovery can replace their history.
// Only an unterminated final JSON fragment may end with incomplete UTF-8.
pub(crate) fn decode_journal_lines<'a>(bytes: &'a [u8], path: &Path) -> Result<Vec<&'a str>> {
    let mut lines = Vec::new();
    let mut records = bytes.split(|byte| *byte == b'\n').peekable();
    while let Some(raw) = records.next() {
        match std::str::from_utf8(raw) {
            Ok(line) => lines.push(line),
            Err(error) => {
                let incomplete_final = records.peek().is_none()
                    && !bytes.ends_with(b"\n")
                    && serde_json::from_slice::<Value>(raw).is_err_and(|error| error.is_eof());
                if !incomplete_final {
                    return Err(error)
                        .with_context(|| format!("invalid UTF-8 in journal {}", path.display()));
                }
            }
        }
    }
    Ok(lines)
}

pub(crate) struct JournalWriteOwner {
    file: File,
}

impl Drop for JournalWriteOwner {
    fn drop(&mut self) {
        // Closing one descriptor can leave the lock held by an inherited copy.
        if let Err(error) = pa_core::platform::unlock_file(&self.file) {
            // Drop has no error channel; report without panicking if stderr is unavailable.
            let _ = writeln!(
                std::io::stderr(),
                "Prime Agent: failed to release journal ownership: {error}"
            );
        }
    }
}

// Keep the sidecar inode stable: unlinking can admit a second ownership inode.
// Empty sidecars remain after retirement; directory entries/inodes can accumulate.
// Explicit unlock is attempted on guard drop; a failure leaves close as fallback.
pub(crate) fn journal_write_owner(path: &Path) -> Result<JournalWriteOwner> {
    let mut ownership_path = path.as_os_str().to_os_string();
    ownership_path.push(".writer-lock");
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(std::path::PathBuf::from(ownership_path))
        .with_context(|| format!("open journal ownership {}", path.display()))?;
    pa_core::platform::try_lock_exclusive(&file)
        .with_context(|| format!("acquire journal ownership {}", path.display()))?;
    Ok(JournalWriteOwner { file })
}

pub(crate) fn tail_is_torn(path: &Path) -> Result<bool> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(error).with_context(|| format!("open journal tail {}", path.display()));
        }
    };
    if file
        .metadata()
        .with_context(|| format!("stat journal tail {}", path.display()))?
        .len()
        == 0
    {
        return Ok(false);
    }
    file.seek(SeekFrom::End(-1))
        .with_context(|| format!("seek journal tail {}", path.display()))?;
    let mut tail = [0u8];
    file.read_exact(&mut tail)
        .with_context(|| format!("read journal tail {}", path.display()))?;
    Ok(tail[0] != b'\n')
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WorkerRecoveryRecord {
    pub active_session_id: String,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_file: Option<String>,
    pub busy: bool,
    pub operation: String,
    pub recorded_at: String,
}

fn parse_worker_records(path: &Path) -> Result<HashMap<String, WorkerRecoveryRecord>> {
    let mut latest = HashMap::new();
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(latest),
        Err(error) => {
            return Err(error).with_context(|| format!("read journal {}", path.display()));
        }
    };
    for line in decode_journal_lines(&bytes, path)? {
        if line.is_empty() {
            continue;
        }
        let Ok(record) = serde_json::from_str::<WorkerRecoveryRecord>(line) else {
            continue;
        };
        latest.insert(record.active_session_id.clone(), record);
    }
    Ok(latest)
}

/// One parked queue row in a worker queue snapshot: a restored queued
/// heartbeat still delivers as the `heartbeat_prompt` component instead of
/// a plain user message.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WorkerQueueItemRecord {
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<crate::worker::QueuePriority>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_message: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_key: Option<String>,
    #[serde(default = "queue_visible_default")]
    pub queue_visible: bool,
    /// The item's turn-execution class ("queued"/"injected"/"direct"):
    /// the batch gathering's compatibility gate. A pre-field record
    /// restores as "queued" — the only class a fresh snapshot can batch.
    #[serde(default = "queue_policy_default")]
    pub policy: String,
    /// The forced-steering batch flag: a restored forced item keeps its
    /// one-turn batch semantics.
    #[serde(default)]
    pub forced_batch: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<pa_agent::types::ImageContent>,
}

fn queue_visible_default() -> bool {
    true
}

fn queue_policy_default() -> String {
    "queued".to_string()
}

impl WorkerQueueItemRecord {
    /// The record's turn-execution class; an unknown value restores as
    /// the dominant "queued" class.
    pub(crate) fn policy(&self) -> crate::worker::TurnPolicy {
        match self.policy.as_str() {
            "injected" => crate::worker::TurnPolicy::Injected,
            "direct" => crate::worker::TurnPolicy::Direct,
            _ => crate::worker::TurnPolicy::Queued,
        }
    }
}

/// A worker queue snapshot record: the pending steering/follow-up lanes so
/// a respawned worker restores its queues. Version 2 lanes carry the full
/// item records; a version-1 lane is a bare message-text array.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerQueueSnapshotRecord {
    pub version: u32,
    pub r#type: String,
    pub active_session_id: String,
    pub steering: Vec<WorkerQueueItemRecord>,
    pub follow_up: Vec<WorkerQueueItemRecord>,
    /// The queued-input suspension at snapshot time: a restored parked
    /// queue stays parked until an explicit resume site clears it.
    #[serde(default)]
    pub suspended: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub turn_started: bool,
    pub recorded_at: String,
}

/// One session's latest queue snapshot as read back for a restore: the
/// steering and follow-up lanes, and whether queued input was suspended
/// when they were recorded (a parked queue revives still parked).
pub type QueueSnapshotLanes = (Vec<WorkerQueueItemRecord>, Vec<WorkerQueueItemRecord>, bool);

/// Latest busy/operation per active session, plus the latest queue
/// snapshot per session.
pub struct WorkerRecoveryJournal {
    _write_owner: JournalWriteOwner,
    path: std::path::PathBuf,
    latest: HashMap<String, WorkerRecoveryRecord>,
    queue_snapshots: HashMap<String, WorkerQueueSnapshotRecord>,
}

impl WorkerRecoveryJournal {
    /// Open the worker journal at `path`, creating the parent directory as needed.
    ///
    /// # Errors
    ///
    /// Returns an error when write ownership cannot be acquired, the parent directory cannot
    /// be created, either
    /// record pass cannot read an existing journal, or the
    /// torn-tail heal cannot rewrite it.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let write_owner = journal_write_owner(path)?;
        let queue_snapshots = parse_queue_snapshot_records(path)?;
        let journal = WorkerRecoveryJournal {
            _write_owner: write_owner,
            path: path.to_path_buf(),
            latest: parse_worker_records(path)?,
            queue_snapshots,
        };
        if tail_is_torn(path)? {
            // Recovery can still contain busy verdicts and queued prompts.
            // Sync the replacement before it takes over their durable history.
            journal.compact(Finalize::Synced)?;
        }
        Ok(journal)
    }

    /// Read the latest worker record per active session straight from a
    /// journal file.
    ///
    /// # Errors
    ///
    /// Returns an error when an existing journal cannot be read; a missing
    /// journal reads as an empty set.
    pub fn read_latest(path: &Path) -> Result<Vec<WorkerRecoveryRecord>> {
        Ok(parse_worker_records(path)?.into_values().collect())
    }

    /// Does the journal prove live work at the worker's last exit? A
    /// restart must not mass-revive historical sessions: a latest `busy`
    /// record marks in-flight work; an unreadable journal proves nothing.
    #[must_use]
    pub fn read_interrupted(path: &Path) -> bool {
        Self::read_latest(path).is_ok_and(|records| records.iter().any(|record| record.busy))
    }

    /// The newest `busy` record's `recorded_at`, when the journal proves
    /// live work: the timestamp the boot-revival gate ages the evidence against.
    #[must_use]
    pub fn latest_busy_recorded_at(path: &Path) -> Option<String> {
        Self::read_latest(path)
            .ok()?
            .iter()
            .filter(|record| record.busy)
            .map(|record| record.recorded_at.clone())
            .max()
    }

    /// Settle every busy session to idle with `operation` (the give-up
    /// belt): stale busy evidence must not outlive the give-up that
    /// superseded it, or every boot re-storms the slot.
    ///
    /// # Errors
    ///
    /// Returns an error when the journal cannot be opened or a settle record cannot be appended.
    pub fn settle_busy_records(path: &Path, operation: &str) -> Result<()> {
        let mut journal = Self::open(path)?;
        let busy: Vec<WorkerRecoveryRecord> = journal
            .get_latest()
            .into_iter()
            .filter(|record| record.busy)
            .collect();
        for record in busy {
            journal.record(
                &record.active_session_id,
                &record.session_id,
                record.session_file.as_deref(),
                false,
                operation,
            )?;
        }
        Ok(())
    }

    /// Record the latest busy/operation state for an active session; an
    /// unchanged record is skipped.
    ///
    /// # Errors
    ///
    /// Returns an error when the record cannot be serialized or appended,
    /// or the all-idle compaction fails.
    pub fn record(
        &mut self,
        active_session_id: &str,
        session_id: &str,
        session_file: Option<&str>,
        busy: bool,
        operation: &str,
    ) -> Result<()> {
        if let Some(previous) = self.latest.get(active_session_id) {
            if previous.busy == busy
                && previous.operation == operation
                && previous.session_file.as_deref() == session_file
            {
                return Ok(());
            }
        }
        let record = WorkerRecoveryRecord {
            active_session_id: active_session_id.to_string(),
            session_id: session_id.to_string(),
            session_file: session_file.map(str::to_string),
            busy,
            operation: operation.to_string(),
            recorded_at: crate::util::now_iso(),
        };
        append_record(&self.path, &serde_json::to_value(&record)?)?;
        self.latest.insert(active_session_id.to_string(), record);
        // TS parity: the all-idle check runs AFTER the insert (TS checks
        // after `set`); checking before it, a single-session journal never
        // compacted.
        if self.latest.values().all(|entry| !entry.busy) {
            self.compact(Finalize::Bare)?;
        }
        Ok(())
    }

    #[must_use]
    pub fn get_latest(&self) -> Vec<WorkerRecoveryRecord> {
        self.latest.values().cloned().collect()
    }

    /// Persist the pending queue lanes; latest record wins per session.
    ///
    /// # Errors
    ///
    /// Returns an error when the snapshot record cannot be serialized or appended.
    pub fn record_queue_snapshot(
        &mut self,
        active_session_id: &str,
        steering: &[WorkerQueueItemRecord],
        follow_up: &[WorkerQueueItemRecord],
        suspended: bool,
    ) -> Result<()> {
        let turn_started = self
            .queue_snapshots
            .get(active_session_id)
            .is_some_and(|existing| existing.turn_started);
        let record = WorkerQueueSnapshotRecord {
            version: QUEUE_SNAPSHOT_VERSION,
            r#type: QUEUE_SNAPSHOT_RECORD_TYPE.to_string(),
            active_session_id: active_session_id.to_string(),
            steering: steering.to_vec(),
            follow_up: follow_up.to_vec(),
            suspended,
            turn_started,
            recorded_at: crate::util::now_iso(),
        };
        append_record(&self.path, &serde_json::to_value(&record)?)?;
        self.queue_snapshots
            .insert(active_session_id.to_string(), record);
        Ok(())
    }

    /// Record the queue snapshot and the busy/operation verdict in ONE
    /// durable append: the verdict never publishes over a snapshot that
    /// did not persist.
    ///
    /// # Errors
    ///
    /// Returns an error when either record cannot be serialized, the
    /// batched append fails, or the all-idle compaction fails.
    #[allow(
        clippy::too_many_arguments,
        reason = "mirrors the atomic snapshot + recovery record fields written in one append"
    )]
    pub fn record_queue_checkpoint(
        &mut self,
        active_session_id: &str,
        session_id: &str,
        session_file: Option<&str>,
        busy: bool,
        operation: &str,
        steering: &[WorkerQueueItemRecord],
        follow_up: &[WorkerQueueItemRecord],
        suspended: bool,
        turn_started: bool,
    ) -> Result<()> {
        let snapshot = WorkerQueueSnapshotRecord {
            version: QUEUE_SNAPSHOT_VERSION,
            r#type: QUEUE_SNAPSHOT_RECORD_TYPE.to_string(),
            active_session_id: active_session_id.to_string(),
            steering: steering.to_vec(),
            follow_up: follow_up.to_vec(),
            suspended,
            turn_started,
            recorded_at: crate::util::now_iso(),
        };
        let verdict_unchanged = self.latest.get(active_session_id).is_some_and(|previous| {
            previous.busy == busy
                && previous.operation == operation
                && previous.session_file.as_deref() == session_file
        });
        let record = if verdict_unchanged {
            None
        } else {
            Some(WorkerRecoveryRecord {
                active_session_id: active_session_id.to_string(),
                session_id: session_id.to_string(),
                session_file: session_file.map(str::to_string),
                busy,
                operation: operation.to_string(),
                recorded_at: crate::util::now_iso(),
            })
        };
        let mut batch = Vec::with_capacity(2);
        batch.push(serde_json::to_value(&snapshot)?);
        if let Some(record) = &record {
            batch.push(serde_json::to_value(record)?);
        }
        append_records(&self.path, &batch)?;
        self.queue_snapshots
            .insert(active_session_id.to_string(), snapshot);
        if let Some(record) = record {
            self.latest.insert(active_session_id.to_string(), record);
            // TS parity (same post-insert check as `record`): the
            // compaction fires on the all-idle map including the verdict.
            if self.latest.values().all(|entry| !entry.busy) {
                self.compact(Finalize::Bare)?;
            }
        }
        Ok(())
    }

    /// The latest persisted queue rows for `active_session_id`.
    #[must_use]
    pub fn latest_queue_snapshot(&self, active_session_id: &str) -> Option<QueueSnapshotLanes> {
        self.queue_snapshots.get(active_session_id).map(|record| {
            (
                record.steering.clone(),
                record.follow_up.clone(),
                record.suspended,
            )
        })
    }

    #[must_use]
    pub fn latest_queue_snapshot_turn_started(&self, active_session_id: &str) -> bool {
        let still_busy = self
            .latest
            .get(active_session_id)
            .is_some_and(|record| record.busy);
        still_busy
            && self
                .queue_snapshots
                .get(active_session_id)
                .is_some_and(|record| record.turn_started)
    }

    /// Read the latest queue snapshot for a session straight from a journal
    /// file (worker restore on a fresh process).
    ///
    /// # Errors
    ///
    /// Returns an error when the journal exists but cannot be read (a
    /// missing journal answers `Ok(None)`).
    pub fn read_queue_snapshot(
        path: &Path,
        active_session_id: &str,
    ) -> Result<Option<QueueSnapshotLanes>> {
        Ok(parse_queue_snapshot_records(path)?
            .remove(active_session_id)
            .map(|record| (record.steering, record.follow_up, record.suspended)))
    }

    fn compact(&self, finalize: Finalize) -> Result<()> {
        let mut records: Vec<Value> = self
            .latest
            .values()
            .map(serde_json::to_value)
            .collect::<std::result::Result<_, _>>()?;
        let snapshots: Vec<Value> = self
            .queue_snapshots
            .values()
            .map(serde_json::to_value)
            .collect::<std::result::Result<_, _>>()?;
        records.extend(snapshots);
        rewrite_records(&self.path, &records, finalize)
    }
}

const QUEUE_SNAPSHOT_RECORD_TYPE: &str = "queue_snapshot";
/// The current queue-snapshot record version: the lanes carry the full
/// item records.
const QUEUE_SNAPSHOT_VERSION: u32 = 2;

fn parse_queue_snapshot_records(path: &Path) -> Result<HashMap<String, WorkerQueueSnapshotRecord>> {
    let mut latest: HashMap<String, WorkerQueueSnapshotRecord> = HashMap::new();
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(latest),
        Err(error) => {
            return Err(error).with_context(|| format!("read journal {}", path.display()))
        }
    };
    for line in decode_journal_lines(&bytes, path)? {
        let Ok(record) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if record.get("type").and_then(Value::as_str) != Some(QUEUE_SNAPSHOT_RECORD_TYPE) {
            continue;
        }
        let version = record.get("version").and_then(Value::as_u64);
        if version != Some(1) && version != Some(u64::from(QUEUE_SNAPSHOT_VERSION)) {
            continue;
        }
        let Some(active_session_id) = record.get("active_session_id").and_then(Value::as_str)
        else {
            continue;
        };
        let entry = WorkerQueueSnapshotRecord {
            version: QUEUE_SNAPSHOT_VERSION,
            r#type: QUEUE_SNAPSHOT_RECORD_TYPE.to_string(),
            active_session_id: active_session_id.to_string(),
            steering: parse_snapshot_lane(record.get("steering")),
            follow_up: parse_snapshot_lane(record.get("follow_up")),
            suspended: record
                .get("suspended")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            turn_started: record
                .get("turn_started")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            recorded_at: record
                .get("recorded_at")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        };
        latest.insert(active_session_id.to_string(), entry);
    }
    Ok(latest)
}

/// One snapshot lane: a version-2 entry is the full item record; a
/// version-1 entry is the bare message text and restores as a plain row.
fn parse_snapshot_lane(value: Option<&Value>) -> Vec<WorkerQueueItemRecord> {
    value
        .and_then(Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter_map(|entry| match entry {
                    Value::String(message) => Some(WorkerQueueItemRecord {
                        message: message.clone(),
                        priority: None,
                        preview: None,
                        custom_message: None,
                        queue_key: None,
                        queue_visible: true,
                        policy: queue_policy_default(),
                        forced_batch: false,
                        images: Vec::new(),
                    }),
                    Value::Object(_) => serde_json::from_value(entry.clone()).ok(),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests;
