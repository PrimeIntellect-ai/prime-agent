//! The legacy subagent topology surfaces: the pre-ledger per-parent registry reader with its
//! bounded header-line probe, and the per-child display sidecar entry with its atomic writer.
use std::io::Write as _;

use anyhow::Context as _;

use super::{fs, Deserialize, HashMap, Path, PathBuf, Result, Serialize, Value};

/// One legacy `rlm-subagents.jsonl` registry entry (the pre-ledger topology
/// store; still read for seeding and hydration metadata). The fields beyond
/// the edge (prompt, model, node ids) are display-grade.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LegacyRlmSubagentEntry {
    #[serde(default)]
    pub child_id: String,
    #[serde(default)]
    pub session_name: String,
    #[serde(default)]
    pub session_file: String,
    #[serde(default)]
    pub rlm_depth: u32,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub session_dir: String,
    #[serde(default)]
    pub parent_session_id: String,
    #[serde(default)]
    pub parent_session_file: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rlm_parent_node_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawn_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<Value>,
    #[serde(default)]
    pub created_at: u64,
}

/// The per-child display file (`rlm-subagent.json` in the child's session
/// dir): display-grade hydration metadata, never topology.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RlmSubagentDisplayEntry {
    /// Always `rlm_subagent`; a file of any other type is not a display entry and reads as absent.
    #[serde(default, rename = "type")]
    pub type_tag: String,
    #[serde(default)]
    pub child_id: String,
    #[serde(default)]
    pub session_name: String,
    #[serde(default)]
    pub session_dir: String,
    #[serde(default)]
    pub session_file: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rlm_parent_node_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawn_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<Value>,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub created_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pending_parent_notice: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_parent_notice_kind: Option<String>,
}

/// Read one child's display entry; `None` when absent, unreadable, or not
/// describing the requested child (a stale file from a re-used session dir).
#[must_use]
pub fn read_rlm_subagent_display(child_session_dir: &Path) -> Option<RlmSubagentDisplayEntry> {
    let content = fs::read_to_string(child_session_dir.join("rlm-subagent.json")).ok()?;
    let entry: RlmSubagentDisplayEntry = serde_json::from_str(&content).ok()?;
    if entry.type_tag != "rlm_subagent"
        || !matches!(
            entry.status.as_str(),
            "running" | "completed" | "error" | "deleted"
        )
    {
        return None;
    }
    Some(entry)
}

/// # Errors
pub fn record_rlm_subagent_display_error(
    child_session_dir: &Path,
    child_id: &str,
    error: &str,
    pending_parent_notice_kind: Option<&str>,
) -> Result<bool> {
    let _lock = lock_rlm_subagent_display(child_session_dir)?;
    let Some(mut display) = read_rlm_subagent_display(child_session_dir) else {
        return Ok(false);
    };
    if display.child_id != child_id
        || matches!(
            display.status.as_str(),
            "completed" | "deleted" | "cancelled"
        )
    {
        return Ok(false);
    }
    if display.status != "error" {
        display.error = Some(error.to_string());
    }
    display.status = "error".to_string();
    if let Some(kind) = pending_parent_notice_kind {
        display.pending_parent_notice = true;
        display.pending_parent_notice_kind = Some(kind.to_string());
    }
    write_rlm_subagent_display_locked(&display)
}

/// # Errors
pub fn clear_rlm_subagent_pending_parent_notice(
    child_session_dir: &Path,
    child_id: &str,
) -> Result<bool> {
    let _lock = lock_rlm_subagent_display(child_session_dir)?;
    let Some(mut display) = read_rlm_subagent_display(child_session_dir) else {
        return Ok(false);
    };
    if display.child_id != child_id || !display.pending_parent_notice {
        return Ok(false);
    }
    display.pending_parent_notice = false;
    display.pending_parent_notice_kind = None;
    write_rlm_subagent_display_locked(&display)
}

fn lock_rlm_subagent_display(dir: &Path) -> Result<fs::File> {
    fs::create_dir_all(dir)?;
    let lock_file = fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(dir.join("rlm-subagent.json.lock"))?;
    pa_core::platform::lock_exclusive(&lock_file)?;
    Ok(lock_file)
}

/// Atomically write one child's display entry (tombstone and completion guards
/// prevent overwriting deleted or completed children).
///
/// # Errors
///
/// Returns an error on a display-dir, lock, serialization, or temp-write failure.
pub fn write_rlm_subagent_display(entry: &RlmSubagentDisplayEntry) -> Result<bool> {
    let dir = Path::new(&entry.session_dir);
    let _lock = lock_rlm_subagent_display(dir)?;
    write_rlm_subagent_display_locked(entry)
}

fn write_rlm_subagent_display_locked(entry: &RlmSubagentDisplayEntry) -> Result<bool> {
    let current = read_rlm_subagent_display(Path::new(&entry.session_dir));
    if entry.status != "deleted"
        && current
            .as_ref()
            .is_some_and(|existing| existing.status == "deleted")
    {
        return Ok(false);
    }
    if entry.status == "error"
        && current
            .as_ref()
            .is_some_and(|existing| existing.status == "completed")
    {
        return Ok(false);
    }
    if matches!(entry.status.as_str(), "running" | "completed")
        && current
            .as_ref()
            .is_some_and(|existing| existing.status == "error")
    {
        return Ok(false);
    }
    let dir = Path::new(&entry.session_dir);
    fs::create_dir_all(dir)?;
    let payload = serde_json::to_string(entry)?;
    // TS `writeFileAtomicSync` temp naming: a unique temp per writer, so
    // two processes never share one temp.
    let temp = dir.join(format!(
        "rlm-subagent.json.{}.{}.tmp",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    // The temp carries the TS display writer's 0o600 mode; the rename
    // preserves it onto the final file.
    let mut options = fs::OpenOptions::new();
    options.create(true).write(true).truncate(true);
    pa_core::platform::perms::set_private_mode(&mut options);
    let mut file = options.open(&temp)?;
    file.write_all(format!("{payload}\n").as_bytes())?;
    // TS `writeFileAtomicSync(..., { fsync: true })`: the temp is durable
    // before the rename, so a crash mid-write leaves a stale temp and the
    // previous file intact - never a half-written display state.
    file.sync_all()?;
    pa_core::platform::rename_onto(&temp, &dir.join("rlm-subagent.json"))
        .with_context(|| format!("persist rlm-subagent display at {}", dir.display()))?;
    Ok(true)
}

/// The bounded header read cap for the legacy registry probe: the header id rides the file's first
/// line, so the read stays bounded; a first line longer than the cap reads as absent.
pub(super) const LEGACY_REGISTRY_HEADER_READ_MAX_BYTES: usize = 64 * 1024;

/// The legacy registry path for one parent session file: the parent's
/// artifacts dir, keyed by the session header id. The probe stays bounded
/// — the passive walk probes every parent once, so a whole-file read
/// would be linear in transcript bytes.
pub(super) fn legacy_registry_path(session_file: &Path) -> Option<PathBuf> {
    let line = crate::session_store::read_first_line_bounded(
        session_file,
        LEGACY_REGISTRY_HEADER_READ_MAX_BYTES,
    )?;
    let text = std::str::from_utf8(&line).ok()?;
    let header: Value = serde_json::from_str(text.trim()).ok()?;
    let header_id = header.get("id")?.as_str()?;
    // TS `getSessionArtifactsRoot`: the artifacts tree is the sibling of
    // the session file's directory, keyed by the session header id.
    let artifacts_root = session_file.parent()?.parent()?.join("session-artifacts");
    Some(artifacts_root.join(header_id).join("rlm-subagents.jsonl"))
}

/// Tolerant reader for a per-parent legacy registry (TS `readLegacyRlmSubagentRegistry`): latest
/// entry per childId, malformed lines ignored, a missing file an empty registry.
pub(crate) fn read_legacy_registry(session_file: &Path) -> Vec<LegacyRlmSubagentEntry> {
    let Some(registry) = legacy_registry_path(session_file) else {
        return Vec::new();
    };
    let Ok(content) = fs::read_to_string(&registry) else {
        return Vec::new();
    };
    let mut latest: HashMap<String, LegacyRlmSubagentEntry> = HashMap::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(entry) = serde_json::from_str::<LegacyRlmSubagentEntry>(trimmed) else {
            continue;
        };
        if entry.child_id.is_empty()
            || entry.session_file.is_empty()
            || !matches!(entry.status.as_str(), "running" | "completed" | "deleted")
        {
            continue;
        }
        latest.insert(entry.child_id.clone(), entry);
    }
    latest.into_values().collect()
}
