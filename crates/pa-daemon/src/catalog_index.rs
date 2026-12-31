//! The compact root catalog index: a single small sidecar listing the
//! display fields and cached own/total usage of every root session in a
//! sessions directory, keyed by file name + `(len, mtime_ns)`.
//!
//! Serving the saved catalog from this index spares the cold `list_saved_sessions`
//! scan from opening per-root `.info-cache.json` sidecars (which carry the
//! full assistant-usage map and can grow to several megabytes) and from
//! reconciling family usage shards synchronously: unchanged roots serve in
//! microseconds, and only the roots whose file size or mtime changed are
//! folded through the ordinary [`crate::session_scan::read_session_info_backfilled`]
//! path.
//!
//! The index is best-effort: a missing, corrupt, or stale file never fails
//! a listing - the scan falls back to the cold path. The index owns no
//! topology; the usage ledger and the RLM spawn ledger stay authoritative.
use std::collections::HashMap;
use std::fs;
use std::io::{self, Write};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::session_store::SessionInfo;
use crate::session_usage::SessionUsageSummary;

/// The sidecar's file name inside a sessions directory.
pub(crate) const CATALOG_INDEX_FILE: &str = "catalog-index.json";

/// Bump when an older entry's content would be wrong for this build (a
/// schema change in [`SessionInfo`] or [`SessionUsageSummary`], or a new
/// field expected on every served row). Older/newer versions are ignored:
/// the scan falls back to the cold path, exactly as with no sidecar at all.
const CATALOG_INDEX_VERSION: u32 = 2;

/// One cached entry: the file-identity gate plus the display row and its
/// last-observed own + rolled-up total usage.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct CatalogEntry {
    /// The file's size when the entry was cached.
    pub len: u64,
    /// Whole seconds since Unix epoch of the file's modification time.
    pub mtime_secs: i64,
    /// Sub-second nanosecond component (`0..1_000_000_000`) of the modification time.
    pub mtime_nanos: i64,
    /// The display fields served without reopening the file.
    pub info: SessionInfo,
    /// The cached own-usage summary (own + 0): matches `SessionInfo.usage`
    /// but is also persisted here when the usage ledger's rollup updates it.
    pub own: Option<SessionUsageSummary>,
    /// The cached rolled-up family total (own + every descendant's).
    pub total: Option<SessionUsageSummary>,
}

/// The whole sidecar, versioned.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct CatalogIndex {
    pub version: u32,
    /// Keyed by the session file's base name (the stem plus extension).
    pub entries: HashMap<String, CatalogEntry>,
}

impl CatalogIndex {
    #[must_use]
    pub(crate) fn empty() -> Self {
        Self {
            version: CATALOG_INDEX_VERSION,
            entries: HashMap::new(),
        }
    }

    /// Load the index at `<sessions_dir>/catalog-index.json`. Returns an
    /// empty index on any failure (missing file, parse error, wrong
    /// version): the scan then falls back to the cold path.
    #[must_use]
    pub(crate) fn load(sessions_dir: &Path) -> Self {
        let Ok(data) = fs::read(sessions_dir.join(CATALOG_INDEX_FILE)) else {
            return Self::empty();
        };
        let Ok(index) = serde_json::from_slice::<Self>(&data) else {
            return Self::empty();
        };
        if index.version != CATALOG_INDEX_VERSION {
            return Self::empty();
        }
        index
    }

    /// Serve a cached row for `path` when the file's `(len, mtime_secs, mtime_nanos)`
    /// still matches what the entry was certified at.
    #[must_use]
    pub(crate) fn hit(&self, path: &Path, meta: &fs::Metadata) -> Option<&CatalogEntry> {
        let name = path.file_name()?.to_str()?;
        let entry = self.entries.get(name)?;
        let (len, mtime_secs, mtime_nanos) = file_identity(meta);
        (entry.len == len && entry.mtime_secs == mtime_secs && entry.mtime_nanos == mtime_nanos)
            .then_some(entry)
    }

    /// The entry a file name points at, regardless of `(len, mtime_ns)`.
    /// Callers use this when they already know the entry reflects the
    /// current scan (e.g. rebuilding the terminal response from rows the
    /// stream just folded).
    #[must_use]
    pub(crate) fn entry(&self, path: &Path) -> Option<&CatalogEntry> {
        self.entries.get(path.file_name()?.to_str()?)
    }

    /// Insert or replace one entry.
    pub(crate) fn upsert(&mut self, path: &Path, entry: CatalogEntry) {
        if let Some(name) = path.file_name().and_then(|name| name.to_str()) {
            self.entries.insert(name.to_string(), entry);
        }
    }

    /// Update just the cached own/total usage of an existing entry (used
    /// by the lazy family reconciliation, which refreshes totals without
    /// re-reading the display row). Silently ignored when the entry is
    /// absent - the next cold scan folds the row.
    pub(crate) fn update_usage(
        &mut self,
        path: &Path,
        own: Option<SessionUsageSummary>,
        total: Option<SessionUsageSummary>,
    ) {
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            return;
        };
        if let Some(entry) = self.entries.get_mut(name) {
            entry.own = own;
            entry.total = total;
        }
    }

    /// Drop entries for files that no longer appear under the sessions
    /// directory: keeps the sidecar from growing without bound as sessions
    /// are deleted. Called before a save.
    pub(crate) fn retain_present(&mut self, present: &std::collections::HashSet<String>) {
        self.entries.retain(|name, _| present.contains(name));
    }

    /// Persist the index atomically: write to a temp file beside the
    /// target and rename on top. A failed write leaves the previous (or
    /// missing) sidecar in place.
    pub(crate) fn save(&self, sessions_dir: &Path) -> io::Result<()> {
        let target = sessions_dir.join(CATALOG_INDEX_FILE);
        let temp = sessions_dir.join(format!(
            "{}.{}.tmp",
            CATALOG_INDEX_FILE,
            uuid::Uuid::new_v4()
        ));
        let result = (|| -> io::Result<()> {
            let mut options = fs::OpenOptions::new();
            options.write(true).create_new(true);
            pa_core::platform::perms::set_private_mode(&mut options);
            let mut file = io::BufWriter::new(options.open(&temp)?);
            serde_json::to_writer(&mut file, self)?;
            file.flush()?;
            pa_core::platform::rename_onto(&temp, &target)
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temp);
        }
        result
    }
}

/// The scan's identity gate on one file: `(len, mtime_secs, mtime_nanos)`.
#[must_use]
pub(crate) fn file_identity(meta: &fs::Metadata) -> (u64, i64, i64) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (meta.len(), meta.mtime(), meta.mtime_nsec())
    }
    #[cfg(not(unix))]
    {
        let (secs, nanos) = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or((0, 0), |d| {
                (d.as_secs() as i64, i64::from(d.subsec_nanos()))
            });
        (meta.len(), secs, nanos)
    }
}

/// Build a fresh [`CatalogEntry`] from a newly-folded row and its current
/// cached own/total usage from the ledger.
#[must_use]
pub(crate) fn catalog_entry_of(
    meta: &fs::Metadata,
    info: SessionInfo,
    own: Option<SessionUsageSummary>,
    total: Option<SessionUsageSummary>,
) -> CatalogEntry {
    let (len, mtime_secs, mtime_nanos) = file_identity(meta);
    CatalogEntry {
        len,
        mtime_secs,
        mtime_nanos,
        info,
        own,
        total,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    fn temp_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pa-catalog-idx-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn stub_info(id: &str) -> SessionInfo {
        SessionInfo {
            path: PathBuf::from(format!("/sessions/{id}.jsonl")),
            id: id.to_string(),
            cwd: "/x".to_string(),
            name: Some("name".to_string()),
            state: None,
            model: Some(("p".to_string(), "m".to_string())),
            thinking_level: None,
            parent_session_path: None,
            rlm_depth: 0,
            created: "2026-01-01".to_string(),
            modified: "2026-01-02".to_string(),
            message_count: 7,
            first_message: "hi".to_string(),
            usage: None,
            usage_rows: 0,
            context_tokens: None,
        }
    }

    #[test]
    fn empty_load_on_missing_file() {
        let dir = temp_dir();
        let index = CatalogIndex::load(&dir);
        assert_eq!(index.version, CATALOG_INDEX_VERSION);
        assert!(index.entries.is_empty());
    }

    #[test]
    fn round_trip_preserves_entries() {
        let dir = temp_dir();
        let file = dir.join("abc.jsonl");
        fs::write(&file, b"placeholder").unwrap();
        let mut index = CatalogIndex::empty();
        let meta = fs::metadata(&file).unwrap();
        index.upsert(&file, catalog_entry_of(&meta, stub_info("abc"), None, None));
        index.save(&dir).unwrap();

        let loaded = CatalogIndex::load(&dir);
        let entry = loaded.hit(&file, &meta).expect("should hit the cached row");
        assert_eq!(entry.info.id, "abc");
    }

    #[test]
    fn mismatched_version_falls_back_to_empty() {
        let dir = temp_dir();
        let path = dir.join(CATALOG_INDEX_FILE);
        fs::write(&path, br#"{"version": 9999, "entries": {}}"#).unwrap();
        let loaded = CatalogIndex::load(&dir);
        assert!(loaded.entries.is_empty());
    }

    #[test]
    fn corrupt_file_falls_back_to_empty() {
        let dir = temp_dir();
        let path = dir.join(CATALOG_INDEX_FILE);
        fs::write(&path, b"not-json-at-all").unwrap();
        let loaded = CatalogIndex::load(&dir);
        assert!(loaded.entries.is_empty());
    }

    #[test]
    fn size_or_mtime_change_misses() {
        let dir = temp_dir();
        let file = dir.join("abc.jsonl");
        fs::write(&file, b"placeholder").unwrap();
        let mut index = CatalogIndex::empty();
        let meta = fs::metadata(&file).unwrap();
        index.upsert(&file, catalog_entry_of(&meta, stub_info("abc"), None, None));
        fs::write(&file, b"placeholder-grew").unwrap();
        let fresh = fs::metadata(&file).unwrap();
        assert!(index.hit(&file, &fresh).is_none());
    }

    #[test]
    fn same_size_different_whole_second_mtime_misses() {
        let dir = temp_dir();
        let file = dir.join("abc.jsonl");
        fs::write(&file, b"same-length").unwrap();
        let t1 = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_001);
        let t2 = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_002);
        fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(t1)
            .unwrap();
        let meta1 = fs::metadata(&file).unwrap();
        let mut index = CatalogIndex::empty();
        index.upsert(
            &file,
            catalog_entry_of(&meta1, stub_info("abc"), None, None),
        );
        assert!(index.hit(&file, &meta1).is_some());
        fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(t2)
            .unwrap();
        let meta2 = fs::metadata(&file).unwrap();
        assert!(
            index.hit(&file, &meta2).is_none(),
            "whole-second mtime change with identical length and zero subsec nanos must miss"
        );
    }

    #[test]
    fn retain_present_drops_absent_files() {
        let dir = temp_dir();
        let present_file = dir.join("keep.jsonl");
        fs::write(&present_file, b"k").unwrap();
        let mut index = CatalogIndex::empty();
        let present_meta = fs::metadata(&present_file).unwrap();
        index.upsert(
            &present_file,
            catalog_entry_of(&present_meta, stub_info("keep"), None, None),
        );
        index.upsert(
            Path::new("absent.jsonl"),
            catalog_entry_of(&present_meta, stub_info("absent"), None, None),
        );
        let mut present_names = std::collections::HashSet::new();
        present_names.insert("keep.jsonl".to_string());
        index.retain_present(&present_names);
        assert!(index.entries.contains_key("keep.jsonl"));
        assert!(!index.entries.contains_key("absent.jsonl"));
    }
}
