//! Process-wide stat-keyed read-through cache for small JSON documents.
//!
//! One shared helper used by [`crate::auth::storage`], [`crate::settings::storage`], and
//! [`crate::refinement::load_harness_state_cached`]: every reader stats the file, compares the
//! stat identity (`(dev, ino, mtime_sec, mtime_nsec, len)`) against the cached entry, and serves
//! the cached value on a match. A writer that replaces the file in place (temp file + rename, or
//! an external write) changes one of those fields, so the next stat miss re-reads the document.
//!
//! The cache stores `T: Clone`. Backends that serve raw bytes use `FileReadCache<String>`;
//! backends that parse their document once use `FileReadCache<Arc<_>>` so a hit clones only the
//! pointer.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};

/// The stat identity a cached read is validated against: every known writer renames the document
/// in place or rewrites its bytes, so a matching identity means the cached content is
/// byte-identical to a locked read now. Nanosecond precision on Unix catches same-second writes
/// that keep the inode (rare: `fs::write` and friends keep the file descriptor, but a temp-file
/// rename changes `ino`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct FileIdentity {
    pub(crate) dev: u64,
    pub(crate) ino: u64,
    pub(crate) mtime_sec: i64,
    pub(crate) mtime_nsec: i64,
    pub(crate) len: u64,
}

impl FileIdentity {
    /// The stat identity for `metadata`; `None` on platforms that cannot deliver the fields.
    #[must_use]
    pub(crate) fn from_metadata(metadata: &fs::Metadata) -> Option<Self> {
        stat_identity(metadata)
    }

    /// Stat the path; `None` when the stat fails (missing file, permission error) or the platform
    /// cannot deliver an identity.
    #[must_use]
    pub(crate) fn from_path(path: &Path) -> Option<Self> {
        fs::metadata(path).ok().as_ref().and_then(stat_identity)
    }
}

// The fallible non-Unix twin pins the Option shape across
// platforms - unwrapping only this arm would split the contract.
#[allow(clippy::unnecessary_wraps)]
#[cfg(unix)]
fn stat_identity(metadata: &fs::Metadata) -> Option<FileIdentity> {
    use std::os::unix::fs::MetadataExt;
    Some(FileIdentity {
        dev: metadata.dev(),
        ino: metadata.ino(),
        mtime_sec: metadata.mtime(),
        mtime_nsec: metadata.mtime_nsec(),
        len: metadata.len(),
    })
}

#[cfg(windows)]
fn stat_identity(metadata: &fs::Metadata) -> Option<FileIdentity> {
    let modified = metadata.modified().ok()?;
    let since = modified.duration_since(std::time::UNIX_EPOCH).ok()?;
    Some(FileIdentity {
        dev: 0,
        ino: 0,
        mtime_sec: since.as_secs() as i64,
        mtime_nsec: i64::from(since.subsec_nanos()),
        len: metadata.len(),
    })
}

#[cfg(not(any(unix, windows)))]
fn stat_identity(_metadata: &fs::Metadata) -> Option<FileIdentity> {
    None
}

struct CachedRead<T> {
    identity: FileIdentity,
    generation: u64,
    value: T,
}

/// Process-wide stat-keyed read-through cache. Lazy-initialized via [`OnceLock`] so the type can
/// sit in a `static` with no runtime initializer.
pub(crate) struct FileReadCache<T: Clone> {
    inner: OnceLock<Mutex<HashMap<PathBuf, CachedRead<T>>>>,
    next_generation: AtomicU64,
    max_entries: Option<usize>,
}

impl<T: Clone> FileReadCache<T> {
    #[must_use]
    pub(crate) const fn new() -> Self {
        Self {
            inner: OnceLock::new(),
            next_generation: AtomicU64::new(1),
            max_entries: None,
        }
    }

    /// Like [`Self::new`], bounding the cached path count so callers that scan
    /// many transient files (such as per-session local harness stores) never
    /// retain unbounded memory.
    #[must_use]
    pub(crate) const fn bounded(max_entries: usize) -> Self {
        Self {
            inner: OnceLock::new(),
            next_generation: AtomicU64::new(1),
            max_entries: Some(max_entries),
        }
    }

    fn map(&self) -> &Mutex<HashMap<PathBuf, CachedRead<T>>> {
        self.inner.get_or_init(|| Mutex::new(HashMap::new()))
    }

    /// The cached value for `path` when its identity matches `identity`.
    pub(crate) fn get(&self, path: &Path, identity: FileIdentity) -> Option<T> {
        self.get_with_generation(path, identity)
            .map(|(value, _)| value)
    }

    /// The cached value and its monotonic generation for `path` when its identity matches
    /// `identity`. The generation never repeats across insertions, making it ABA-safe as a
    /// downstream memoization key.
    pub(crate) fn get_with_generation(
        &self,
        path: &Path,
        identity: FileIdentity,
    ) -> Option<(T, u64)> {
        let guard = self.map().lock().unwrap_or_else(PoisonError::into_inner);
        guard
            .get(path)
            .filter(|entry| entry.identity == identity)
            .map(|entry| (entry.value.clone(), entry.generation))
    }

    /// Store `value` keyed by `path` and `identity`; a later stat miss re-reads.
    pub(crate) fn insert(&self, path: PathBuf, identity: FileIdentity, value: T) {
        let _ = self.insert_with_generation(path, identity, value);
    }

    /// Store `value` keyed by `path` and `identity`, returning its unique monotonic generation.
    pub(crate) fn insert_with_generation(
        &self,
        path: PathBuf,
        identity: FileIdentity,
        value: T,
    ) -> u64 {
        let generation = self.fresh_generation();
        let mut guard = self.map().lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(limit) = self.max_entries {
            if limit > 0 && !guard.contains_key(&path) && guard.len() >= limit {
                // Evict the oldest-generation entry so memory stays bounded.
                if let Some(oldest_key) = guard
                    .iter()
                    .min_by_key(|(_, entry)| entry.generation)
                    .map(|(k, _)| k.clone())
                {
                    guard.remove(&oldest_key);
                }
            }
        }
        guard.insert(
            path,
            CachedRead {
                identity,
                generation,
                value,
            },
        );
        generation
    }

    /// Mint a unique non-zero generation for an uncached read so downstream memoization never
    /// aliases it with the empty state (`0`) or a prior cached snapshot.
    pub(crate) fn fresh_generation(&self) -> u64 {
        self.next_generation.fetch_add(1, Ordering::Relaxed)
    }

    /// Forget any cached entry for `path`. Writers call this after replacing the document so a
    /// subsequent reader cannot serve stale bytes.
    pub(crate) fn invalidate(&self, path: &Path) {
        let mut guard = self.map().lock().unwrap_or_else(PoisonError::into_inner);
        guard.remove(path);
    }
}

impl<T: Clone> Default for FileReadCache<T> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn cache_serves_hits_and_misses_on_mutation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("doc.json");
        fs::write(&path, "original").unwrap();
        let cache: FileReadCache<String> = FileReadCache::new();
        let identity = FileIdentity::from_path(&path).unwrap();
        assert!(cache.get(&path, identity).is_none());
        cache.insert(path.clone(), identity, "original".to_string());
        assert_eq!(cache.get(&path, identity).as_deref(), Some("original"));

        // A different stat identity (new len) misses.
        fs::write(&path, "rewritten").unwrap();
        let new_identity = FileIdentity::from_path(&path).unwrap();
        assert_ne!(new_identity, identity);
        assert!(cache.get(&path, new_identity).is_none());
        // The stale identity still misses because the stored entry is pinned to the old one.
        assert!(cache.get(&path, new_identity).is_none());
    }

    #[test]
    fn invalidate_drops_cached_entry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("doc.json");
        fs::write(&path, "v1").unwrap();
        let cache: FileReadCache<Arc<Vec<u32>>> = FileReadCache::new();
        let identity = FileIdentity::from_path(&path).unwrap();
        cache.insert(path.clone(), identity, Arc::new(vec![1, 2, 3]));
        assert!(cache.get(&path, identity).is_some());
        cache.invalidate(&path);
        assert!(cache.get(&path, identity).is_none());
    }

    #[test]
    fn same_second_in_place_write_invalidates_via_nsec_or_len() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("doc.json");
        fs::write(&path, "aaaa").unwrap();
        let before = FileIdentity::from_path(&path).unwrap();
        let cache: FileReadCache<String> = FileReadCache::new();
        cache.insert(path.clone(), before, "aaaa".to_string());
        // Same second, different content and length: at minimum `len` differs, so the identity
        // changes without waiting for the next clock second.
        fs::write(&path, "bbbbbbbb").unwrap();
        let after = FileIdentity::from_path(&path).unwrap();
        assert_ne!(after, before);
        assert!(cache.get(&path, after).is_none());
    }

    #[test]
    fn bounded_cache_evicts_oldest_entry_at_capacity() {
        let dir = tempfile::tempdir().unwrap();
        let cache: FileReadCache<String> = FileReadCache::bounded(2);
        let p1 = dir.path().join("a.json");
        let p2 = dir.path().join("b.json");
        let p3 = dir.path().join("c.json");
        fs::write(&p1, "1").unwrap();
        fs::write(&p2, "2").unwrap();
        fs::write(&p3, "3").unwrap();
        let id1 = FileIdentity::from_path(&p1).unwrap();
        let id2 = FileIdentity::from_path(&p2).unwrap();
        let id3 = FileIdentity::from_path(&p3).unwrap();
        cache.insert(p1.clone(), id1, "1".to_string());
        cache.insert(p2.clone(), id2, "2".to_string());
        cache.insert(p3.clone(), id3, "3".to_string());
        assert!(cache.get(&p1, id1).is_none(), "oldest entry evicted");
        assert_eq!(cache.get(&p2, id2).as_deref(), Some("2"));
        assert_eq!(cache.get(&p3, id3).as_deref(), Some("3"));
    }
}
