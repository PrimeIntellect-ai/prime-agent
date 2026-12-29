//! The saved-session roster scan (`list_sessions`), gated by a bounded
//! first-line header read: a parseable non-`session` first record skips the
//! file, while an unparseable or blank first line leaves the fold to decide
//! (TS never invalidates on a parse failure).

use std::cmp::Reverse;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

use crate::session_store::{
    parse_session_header_line, persist_info_sidecar, read_first_line_bounded_from,
    read_session_info_from, SessionInfo, SESSION_LIST_HEADER_READ_MAX_BYTES,
};

/// The bounded header read's verdict for one roster file.
enum HeaderGate {
    /// The complete first line is a valid `session` header: the fold fills
    /// the row.
    Header,
    /// A parseable first record that is not the `session` header: TS marks
    /// the file invalid (`acc.invalid`) — skip it without the fold.
    NotAHeader,
    /// The first line does not end within the bound (an over-long header, an
    /// unreadable file): the fold decides.
    Unjudged,
}

fn bounded_header_gate(file: &mut fs::File) -> HeaderGate {
    let Some(line) = read_first_line_bounded_from(file, SESSION_LIST_HEADER_READ_MAX_BYTES) else {
        return HeaderGate::Unjudged;
    };
    let Ok(text) = std::str::from_utf8(&line) else {
        // A full read of the file would fail on the same bytes (`read_to_string`).
        return HeaderGate::NotAHeader;
    };
    if text.trim().is_empty() {
        // A blank first line judges nothing: the fold skips blank lines and
        // may find the header on a later one.
        return HeaderGate::Unjudged;
    }
    // Parse failures never invalidate the file (TS `foldSessionScanLine`):
    // a later `session` header may still produce the row, so the fold decides.
    if serde_json::from_str::<serde_json::Value>(text).is_err() {
        return HeaderGate::Unjudged;
    }
    // A parseable first record that is not the `session` header marks the
    // file invalid (TS `acc.invalid`): the gate skips it without the fold.
    if parse_session_header_line(text).is_some() {
        HeaderGate::Header
    } else {
        HeaderGate::NotAHeader
    }
}

/// One file's roster row: `None` when the file produces none. One open serves
/// the gate and the fold, pinning both to the same inode (a rename racing two
/// handles could judge one file and fold another).
fn roster_session_info(path: &Path) -> Option<SessionInfo> {
    let mut file = fs::File::open(path).ok()?;
    match bounded_header_gate(&mut file) {
        HeaderGate::NotAHeader => None,
        HeaderGate::Header | HeaderGate::Unjudged => backfilled_session_info(&mut file, path),
    }
}

/// The supervisor's catalog-side read (the roster scan, the passive RLM walk,
/// the usage reconcile): a fold the sidecar did not cover backfills it, so the
/// next cold process loads this file's row cheaply.
pub(crate) fn read_session_info_backfilled(path: &Path) -> Option<SessionInfo> {
    let mut file = fs::File::open(path).ok()?;
    backfilled_session_info(&mut file, path)
}

fn backfilled_session_info(file: &mut fs::File, path: &Path) -> Option<SessionInfo> {
    let (info, sidecar_behind) = read_session_info_from(file, path)?;
    if sidecar_behind {
        persist_info_sidecar(path);
    }
    Some(info)
}

/// One walk over the store: the folded rows, the files after the walk, and
/// the cursor that resumes after the last walked file (`None` at the end).
pub struct SessionPage {
    pub infos: Vec<SessionInfo>,
    pub remaining: usize,
    pub next_cursor: Option<String>,
}

/// The walk order's key: newest mtime first, the file name breaking ties, so
/// the initial snapshot order is total.
type WalkKey = (Reverse<u128>, String);

struct WalkSnapshot {
    session_dir: PathBuf,
    files: Arc<Vec<PathBuf>>,
    last_used: Instant,
}

fn walk_snapshots() -> &'static Mutex<HashMap<String, WalkSnapshot>> {
    static SNAPSHOTS: OnceLock<Mutex<HashMap<String, WalkSnapshot>>> = OnceLock::new();
    SNAPSHOTS.get_or_init(Default::default)
}

fn snapshot_files(session_dir: &Path, cursor: Option<&str>) -> (String, Arc<Vec<PathBuf>>, usize) {
    if let Some((id, offset)) = cursor
        .and_then(|cursor| cursor.strip_prefix("snapshot:"))
        .and_then(|cursor| cursor.split_once(':'))
        .and_then(|(id, offset)| offset.parse::<usize>().ok().map(|offset| (id, offset)))
    {
        let mut snapshots = walk_snapshots()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        snapshots.retain(|_, snapshot| snapshot.last_used.elapsed() < Duration::from_secs(300));
        if let Some(snapshot) = snapshots.get_mut(id) {
            if snapshot.session_dir == session_dir && offset <= snapshot.files.len() {
                snapshot.last_used = Instant::now();
                return (id.to_string(), Arc::clone(&snapshot.files), offset);
            }
        }
    }
    let mut files: Vec<(WalkKey, PathBuf)> = fs::read_dir(session_dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|e| e.to_str()) == Some("jsonl"))
        .filter_map(|path| {
            let modified = fs::metadata(&path).and_then(|m| m.modified()).ok()?;
            let modified_ns = modified
                .duration_since(UNIX_EPOCH)
                .map_or(0, |since| since.as_nanos());
            let name = path.file_name()?.to_string_lossy().into_owned();
            Some(((Reverse(modified_ns), name), path))
        })
        .collect();
    files.sort_unstable();
    (
        uuid::Uuid::new_v4().to_string(),
        Arc::new(files.into_iter().map(|(_, path)| path).collect()),
        0,
    )
}

fn retain_snapshot(id: String, session_dir: &Path, files: Arc<Vec<PathBuf>>) {
    let mut snapshots = walk_snapshots()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    snapshots.retain(|_, snapshot| snapshot.last_used.elapsed() < Duration::from_secs(300));
    if !snapshots.contains_key(&id) && snapshots.len() >= 32 {
        if let Some(oldest) = snapshots
            .iter()
            .min_by_key(|(_, snapshot)| snapshot.last_used)
            .map(|(id, _)| id.clone())
        {
            snapshots.remove(&oldest);
        }
    }
    snapshots.insert(
        id,
        WalkSnapshot {
            session_dir: session_dir.to_path_buf(),
            files,
            last_used: Instant::now(),
        },
    );
}

/// List every valid session file in a directory, most recently modified first.
/// The rich-field fold runs sequentially: a measured parallel fold loses to
/// cross-core cacheline/futex costs on a loaded box (425ms vs 137ms over 1412 files).
#[must_use]
pub fn list_sessions(session_dir: &Path) -> Vec<SessionInfo> {
    list_sessions_with(session_dir, None, None, |_, _, _| true).infos
}

/// [`list_sessions`] as a page with the saved-catalog stream's per-file
/// callback. The first request snapshots the names in mtime order; continuations retain that
/// file order even when sessions change. Expired cursors restart the walk; the TUI deduplicates
/// repeated paths. At most 32 snapshots are kept, expiring after five idle minutes.
/// The fold walks only the files after `cursor`, at most `limit` of
/// them. `on_row` receives rows as each fold completes, so rows reach the
/// client DURING the scan, newest first. `false` stops the scan.
pub fn list_sessions_with(
    session_dir: &Path,
    cursor: Option<&str>,
    limit: Option<usize>,
    mut on_row: impl FnMut(usize, usize, &SessionInfo) -> bool,
) -> SessionPage {
    let (snapshot_id, snapshot, start) = snapshot_files(session_dir, cursor);
    let files = &snapshot[start..];
    let walk = limit.map_or(files.len(), |limit| limit.max(1).min(files.len()));
    let mut infos = Vec::new();
    let mut walked = 0;
    for (index, path) in files[..walk].iter().enumerate() {
        walked = index + 1;
        if let Some(info) = roster_session_info(path) {
            // `false` stops the scan: the consumer is gone, so the remaining
            // folds serve nobody — the scan returns the rows it has.
            if !on_row(index, walk, &info) {
                break;
            }
            infos.push(info);
        }
    }
    let remaining = files.len() - walked;
    let next_cursor = (remaining > 0).then(|| {
        let cursor = format!("snapshot:{snapshot_id}:{}", start + walked);
        retain_snapshot(snapshot_id, session_dir, Arc::clone(&snapshot));
        cursor
    });
    SessionPage {
        infos,
        remaining,
        next_cursor,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session_store::{read_session_info, session_file_name, SessionFile};
    use serde_json::json;
    use std::time::SystemTime;

    fn temp_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pa-daemon-scan-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Write one valid session file with `message_count` user/assistant turns
    /// and return its path. The rewrite stamps the filesystem mtime.
    fn write_session(dir: &Path, cwd: &str, name: Option<&str>, message_count: usize) -> PathBuf {
        let mut session = SessionFile::create(cwd, None, 0);
        if let Some(name) = name {
            session.append_session_info(name);
        }
        for turn in 0..message_count {
            session.append_message(&json!({
                "role": "user", "content": format!("user {turn}"), "timestamp": (turn + 1) as u64
            }));
            session.append_message(&json!({
                "role": "assistant", "content": format!("assistant {turn}"),
                "provider": "p", "model": "m", "timestamp": (turn + 1) as u64
            }));
        }
        let path = dir.join(session_file_name(session.session_id()));
        session.set_path(path.clone());
        session.rewrite().unwrap();
        path
    }

    /// The scan this module replaced: sequential folds in directory order, stable-sorted by
    /// mtime. The scan's oracle.
    fn sequential_list_sessions(session_dir: &Path) -> Vec<SessionInfo> {
        let Ok(read) = fs::read_dir(session_dir) else {
            return Vec::new();
        };
        let mut infos: Vec<(SessionInfo, SystemTime)> = read
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension().and_then(|e| e.to_str()) == Some("jsonl"))
            .filter_map(|path| {
                let modified = fs::metadata(&path).and_then(|m| m.modified()).ok()?;
                read_session_info(&path).map(|info| (info, modified))
            })
            .collect();
        infos.sort_by_key(|(_, modified)| std::cmp::Reverse(*modified));
        infos.into_iter().map(|(info, _)| info).collect()
    }

    #[test]
    fn rows_match_the_sequential_fold_and_order() {
        let dir = temp_dir();
        write_session(&dir, "/repo/a", Some("alpha"), 3);
        write_session(&dir, "/repo/b", None, 1);
        write_session(&dir, "/repo/c", Some("gamma"), 12);
        let scanned = list_sessions(&dir);
        assert_eq!(scanned, sequential_list_sessions(&dir));
        assert_eq!(scanned.len(), 3);
        assert_eq!(scanned[0].name.as_deref(), Some("gamma"));
    }

    #[test]
    fn empty_dir_lists_nothing() {
        let dir = temp_dir();
        assert!(list_sessions(&dir).is_empty());
    }

    #[test]
    fn missing_dir_lists_nothing() {
        assert!(list_sessions(&temp_dir().join("absent")).is_empty());
    }

    #[test]
    fn skips_a_file_whose_first_parseable_line_is_not_the_session_header() {
        let dir = temp_dir();
        // A session header preceded by a parseable non-session record: TS marks
        // the file invalid (`acc.invalid`) — skipped even though a header follows.
        let mistyped = dir.join("mistyped.jsonl");
        let mut session = SessionFile::create("/repo/mistyped", None, 0);
        session.set_path(mistyped.clone());
        session.rewrite().unwrap();
        let header_line = fs::read_to_string(&mistyped).unwrap();
        fs::write(
            &mistyped,
            format!("{{\"type\":\"message\",\"id\":\"x1\"}}\n{header_line}"),
        )
        .unwrap();
        // An unparseable first line with no header anywhere is no skip either: the fold decides
        // and finds no row.
        let foreign = dir.join("foreign.jsonl");
        fs::write(&foreign, "not a session file at all\n").unwrap();
        assert!(list_sessions(&dir).is_empty());
    }

    #[test]
    fn still_lists_a_file_with_an_unparseable_first_line_and_a_later_header() {
        let dir = temp_dir();
        // TS never invalidates on a parse failure: a truncated or foreign
        // first line must not hide a recoverable session.
        let path = write_session(&dir, "/repo/junk-first", None, 1);
        let content = fs::read_to_string(&path).unwrap();
        fs::write(&path, format!("not a session file at all\n{content}")).unwrap();
        let scanned = list_sessions(&dir);
        assert_eq!(scanned, sequential_list_sessions(&dir));
        assert_eq!(scanned.len(), 1);
        assert_eq!(scanned[0].cwd, "/repo/junk-first");
    }

    #[test]
    fn still_lists_a_file_with_a_leading_blank_line() {
        let dir = temp_dir();
        let path = write_session(&dir, "/repo/blank-first", Some("blank"), 1);
        let content = fs::read_to_string(&path).unwrap();
        fs::write(&path, format!("\n{content}")).unwrap();
        let scanned = list_sessions(&dir);
        assert_eq!(scanned, sequential_list_sessions(&dir));
        assert_eq!(scanned.len(), 1);
        assert_eq!(scanned[0].name.as_deref(), Some("blank"));
    }

    #[test]
    fn still_lists_a_file_with_an_over_long_header_line() {
        let dir = temp_dir();
        // A cwd long enough to push the serialized header past the 512-byte
        // bound: the bounded read refuses to judge the line, and the row
        // must still come out exactly as the fold produces it.
        let long_cwd = format!("/repo/{}", "x".repeat(600));
        write_session(&dir, &long_cwd, Some("wide"), 1);
        let scanned = list_sessions(&dir);
        assert_eq!(scanned.len(), 1);
        assert_eq!(
            scanned[0],
            read_session_info(&dir.join(session_file_name(&scanned[0].id))).unwrap()
        );
        assert_eq!(scanned[0].cwd, long_cwd);
    }

    #[test]
    // Runs on demand: `cargo test -p pa-daemon --release -- --ignored roster_scan_wall_clock
    // --nocapture`.
    #[ignore = "wall-clock probe, not a correctness test: prints timings of a real sessions dir (PA_ROSTER_BENCH_DIR)"]
    fn roster_scan_wall_clock() {
        let dir = match std::env::var_os("PA_ROSTER_BENCH_DIR") {
            Some(dir) => PathBuf::from(dir),
            None => Path::new(&std::env::var_os("HOME").unwrap_or_default())
                .join(".prime/agent/sessions"),
        };
        let warm = list_sessions(&dir);
        eprintln!("roster_scan_wall_clock: {} rows (warm pass)", warm.len());
        for _ in 0..3 {
            let started = std::time::Instant::now();
            let infos = list_sessions(&dir);
            eprintln!(
                "roster_scan_wall_clock: {} rows in {:?}",
                infos.len(),
                started.elapsed()
            );
        }
    }

    #[test]
    fn list_sessions_with_emits_rows_newest_first_with_scan_counts() {
        let dir = temp_dir();
        let base = SystemTime::now() - std::time::Duration::from_hours(1);
        for (index, name) in ["old row", "mid row", "new row"].iter().enumerate() {
            let path = write_session(&dir, "/repo/x", Some(name), 1);
            let file = fs::File::options().write(true).open(&path).unwrap();
            let modified = base + std::time::Duration::from_secs(60 * (index as u64 + 1));
            file.set_times(std::fs::FileTimes::new().set_modified(modified))
                .unwrap();
        }
        let mut seen: Vec<(usize, usize, Option<String>)> = Vec::new();
        let rows = list_sessions_with(&dir, None, None, |index, total, info| {
            seen.push((index, total, info.name.clone()));
            true
        })
        .infos;
        assert_eq!(rows.len(), 3);
        assert_eq!(seen.len(), 3, "every row emitted as its fold completes");
        assert_eq!(
            seen[0],
            (0, 3, Some("new row".to_string())),
            "the newest row emits first with scan counts 1-of-3 (the entry anchor's row is frame #1): {seen:?}"
        );
        assert_eq!(
            seen.last().map(|(index, total, _)| (*index, *total)),
            Some((2, 3)),
            "the oldest row emits last: {seen:?}"
        );
        assert_eq!(
            seen.iter()
                .map(|(_, _, name)| name.clone())
                .collect::<Vec<_>>(),
            vec![
                Some("new row".to_string()),
                Some("mid row".to_string()),
                Some("old row".to_string()),
            ],
            "the emission order is newest first: {seen:?}"
        );
    }

    #[test]
    fn list_sessions_with_stops_when_the_consumer_stops() {
        let dir = temp_dir();
        write_session(&dir, "/repo/a", Some("first"), 1);
        write_session(&dir, "/repo/b", Some("second"), 1);
        write_session(&dir, "/repo/c", Some("third"), 1);
        let mut emitted = 0usize;
        let rows = list_sessions_with(&dir, None, None, |_, _, _| {
            emitted += 1;
            emitted < 2
        })
        .infos;
        assert_eq!(emitted, 2, "the scan stops at the consumer's false");
        assert_eq!(rows.len(), 1, "only the emitted row returns: {rows:?}");
    }

    #[test]
    fn a_page_cursor_resumes_after_its_file_even_once_that_file_is_deleted() {
        let dir = temp_dir();
        let base = SystemTime::now() - std::time::Duration::from_hours(1);
        let paths: Vec<PathBuf> = (0..5)
            .map(|index| {
                let path = write_session(&dir, "/repo/x", Some(&format!("row {index}")), 1);
                let file = fs::File::options().write(true).open(&path).unwrap();
                let modified = base + std::time::Duration::from_secs(60 * index);
                file.set_times(std::fs::FileTimes::new().set_modified(modified))
                    .unwrap();
                path
            })
            .collect();
        let names = |page: &SessionPage| {
            page.infos
                .iter()
                .map(|info| info.name.clone().unwrap_or_default())
                .collect::<Vec<_>>()
        };
        let first = list_sessions_with(&dir, None, Some(2), |_, _, _| true);
        assert_eq!(names(&first), ["row 4", "row 3"]);
        assert_eq!(first.remaining, 3);
        fs::remove_file(&paths[3]).unwrap();
        let second =
            list_sessions_with(&dir, first.next_cursor.as_deref(), Some(2), |_, _, _| true);
        assert_eq!(names(&second), ["row 2", "row 1"], "no file skipped");
        assert_eq!(second.remaining, 1);
    }
    #[test]
    fn a_session_modified_between_pages_is_not_skipped() {
        let dir = temp_dir();
        let base = SystemTime::now() - Duration::from_secs(3600);
        let paths: Vec<_> = (0..3)
            .map(|index| {
                let path = write_session(&dir, "/repo/x", Some(&format!("row {index}")), 1);
                fs::File::options()
                    .write(true)
                    .open(&path)
                    .unwrap()
                    .set_modified(base + Duration::from_secs(index))
                    .unwrap();
                path
            })
            .collect();
        let first = list_sessions_with(&dir, None, Some(1), |_, _, _| true);
        assert_eq!(first.infos[0].name.as_deref(), Some("row 2"));
        fs::File::options()
            .write(true)
            .open(&paths[0])
            .unwrap()
            .set_modified(SystemTime::now())
            .unwrap();
        let second =
            list_sessions_with(&dir, first.next_cursor.as_deref(), Some(2), |_, _, _| true);
        assert_eq!(
            second
                .infos
                .iter()
                .map(|info| info.name.as_deref())
                .collect::<Vec<_>>(),
            vec![Some("row 1"), Some("row 0")]
        );
        assert!(second.next_cursor.is_none());
        let replay =
            list_sessions_with(&dir, first.next_cursor.as_deref(), Some(2), |_, _, _| true);
        assert_eq!(
            replay.infos, second.infos,
            "retrying a cursor reads the same file slice"
        );
    }

    use crate::catalog_index::{CatalogIndex, CATALOG_INDEX_FILE};

    fn write_catalog_session(dir: &Path, cwd: &str, name: &str, turns: usize) -> PathBuf {
        let mut session = SessionFile::create(cwd, None, 0);
        session.append_session_info(name);
        for turn in 0..turns {
            session.append_message(&json!({
                "role": "user", "content": format!("u-{turn}"), "timestamp": (turn + 1) as u64
            }));
        }
        let path = dir.join(session_file_name(session.session_id()));
        session.set_path(path.clone());
        session.rewrite().unwrap();
        path
    }

    #[test]
    fn catalog_scan_serves_hits_without_touching_session_files() {
        let dir = temp_dir();
        let a = write_catalog_session(&dir, "/a", "alpha", 2);
        let b = write_catalog_session(&dir, "/b", "beta", 3);
        // First scan folds both files and writes the index.
        let first = list_sessions_with_catalog(&dir, None, None, |_, _, _, _| true);
        first.catalog.save(&dir).unwrap();
        assert!(dir.join(CATALOG_INDEX_FILE).exists());

        // Second scan must serve the same rows from the index.
        let loaded = CatalogIndex::load(&dir);
        let meta_a = fs::metadata(&a).unwrap();
        let meta_b = fs::metadata(&b).unwrap();
        assert!(loaded.hit(&a, &meta_a).is_some());
        assert!(loaded.hit(&b, &meta_b).is_some());

        let mut rows_served = Vec::new();
        let _ = list_sessions_with_catalog(&dir, None, None, |_, _, info, _| {
            rows_served.push(info.id.clone());
            true
        });
        assert_eq!(rows_served.len(), 2, "both roots serve on the second scan");
    }

    #[test]
    fn catalog_scan_misses_when_file_mtime_changes() {
        let dir = temp_dir();
        let path = write_catalog_session(&dir, "/a", "alpha", 1);
        let first = list_sessions_with_catalog(&dir, None, None, |_, _, _, _| true);
        first.catalog.save(&dir).unwrap();

        // Grow the file; its (len, mtime_ns) now diverge from the cached entry.
        std::thread::sleep(std::time::Duration::from_millis(5));
        let mut session = SessionFile::create("/a", None, 0);
        session.set_path(path.clone());
        // Append an extra message by reading and re-writing with one more turn.
        session.append_session_info("alpha");
        session.append_message(&json!({"role": "user", "content": "u-0", "timestamp": 1u64}));
        session.append_message(&json!({"role": "user", "content": "u-1", "timestamp": 2u64}));
        session.rewrite().unwrap();

        let loaded = CatalogIndex::load(&dir);
        let meta = fs::metadata(&path).unwrap();
        assert!(
            loaded.hit(&path, &meta).is_none(),
            "a grown file invalidates its cached entry"
        );

        let second = list_sessions_with_catalog(&dir, None, None, |_, _, _, _| true);
        assert_eq!(second.page.infos.len(), 1);
        assert!(
            second.catalog.hit(&path, &meta).is_some(),
            "the miss folds the file and refills the entry"
        );
    }

    #[test]
    fn catalog_scan_falls_back_on_corrupt_index() {
        let dir = temp_dir();
        write_catalog_session(&dir, "/a", "alpha", 1);
        std::fs::write(dir.join(CATALOG_INDEX_FILE), b"\x00not-json").unwrap();
        let listing = list_sessions_with_catalog(&dir, None, None, |_, _, _, _| true);
        assert_eq!(listing.page.infos.len(), 1, "a corrupt sidecar folds cold");
    }

    #[test]
    fn catalog_scan_version_mismatch_falls_back() {
        let dir = temp_dir();
        write_catalog_session(&dir, "/a", "alpha", 1);
        std::fs::write(
            dir.join(CATALOG_INDEX_FILE),
            br#"{"version":9999,"entries":{}}"#,
        )
        .unwrap();
        let listing = list_sessions_with_catalog(&dir, None, None, |_, _, _, _| true);
        assert_eq!(listing.page.infos.len(), 1);
    }

    #[test]
    fn paginated_catalog_scan_preserves_entries_past_the_page_limit() {
        let dir = temp_dir();
        let a = write_catalog_session(&dir, "/a", "alpha", 1);
        // Stagger mtimes so the walk order is deterministic.
        std::thread::sleep(std::time::Duration::from_millis(10));
        let b = write_catalog_session(&dir, "/b", "beta", 1);
        std::thread::sleep(std::time::Duration::from_millis(10));
        let c = write_catalog_session(&dir, "/c", "gamma", 1);

        // Full scan + save populates the catalog with all three roots.
        let listing = list_sessions_with_catalog(&dir, None, None, |_, _, _, _| true);
        assert!(listing.walk_covers_full_snapshot);
        let mut catalog = listing.catalog;
        catalog.retain_present(&listing.names_seen);
        catalog.save(&dir).unwrap();
        assert_eq!(CatalogIndex::load(&dir).entries.len(), 3);

        // A first-page walk (limit=1) only folds one row, but the catalog
        // sidecar must NOT shed entries for the remaining roots.
        let listing = list_sessions_with_catalog(&dir, None, Some(1), |_, _, _, _| true);
        assert!(!listing.walk_covers_full_snapshot);
        assert_eq!(listing.page.infos.len(), 1);
        assert_eq!(listing.names_seen.len(), 3);
        // Simulate what the supervisor does: merge the walked entries
        // into the on-disk catalog and ONLY retain_present when the walk
        // covers the full snapshot.
        let mut merged = CatalogIndex::load(&dir);
        for (name, entry) in &listing.catalog.entries {
            merged.entries.insert(name.clone(), entry.clone());
        }
        if listing.walk_covers_full_snapshot {
            merged.retain_present(&listing.names_seen);
        }
        merged.save(&dir).unwrap();
        let after = CatalogIndex::load(&dir);
        assert_eq!(
            after.entries.len(),
            3,
            "page-1 saves must preserve entries for files past the limit"
        );
        // The roots that were NOT in the walked batch still hit.
        for path in [&a, &b, &c] {
            let meta = fs::metadata(path).unwrap();
            assert!(
                after.hit(path, &meta).is_some(),
                "entry for {} survived the paginated save",
                path.display()
            );
        }
    }
}

/// The cached own + total usage summaries for one row the catalog-aware
/// walk emits. A hit carries whatever the index stored; a miss carries the
/// freshly-folded own (from [`SessionInfo::usage`]) and the index's prior
/// total when one is still on file.
#[derive(Debug, Clone, Default)]
pub(crate) struct CachedSpend {
    pub own: Option<crate::session_usage::SessionUsageSummary>,
    pub total: Option<crate::session_usage::SessionUsageSummary>,
}

/// One catalog-aware walk: for every file in mtime order, serve the cached
/// row from the sidecar when the file's `(len, mtime_ns)` still matches, and
/// fold the misses in parallel. The composite rows are emitted in mtime
/// order, newest first, just like [`list_sessions_with`].
///
/// Returns the ordered rows, the walk continuation, the updated catalog
/// index (callers persist it), and the file names seen this walk so a save
/// can shed entries for deleted roots.
/// One classified file in the catalog scan: a row that was served from
/// the sidecar (`Hit`), a row whose fold still needs to run (`Miss`), or a
/// stat failure (`Skip`).
struct Classified {
    index: usize,
    path: PathBuf,
    kind: ClassifyKind,
}

#[allow(clippy::large_enum_variant)]
enum ClassifyKind {
    Hit(crate::session_store::SessionInfo, CachedSpend),
    Miss(fs::Metadata),
    Skip,
}

pub(crate) fn list_sessions_with_catalog(
    session_dir: &Path,
    cursor: Option<&str>,
    limit: Option<usize>,
    mut on_row: impl FnMut(usize, usize, &crate::session_store::SessionInfo, &CachedSpend) -> bool,
) -> CatalogListingPage {
    let (snapshot_id, snapshot, start) = snapshot_files(session_dir, cursor);
    let files = &snapshot[start..];
    let walk = limit.map_or(files.len(), |limit| limit.max(1).min(files.len()));
    let batch: &[PathBuf] = &files[..walk];
    let mut catalog = crate::catalog_index::CatalogIndex::load(session_dir);

    // `names_seen` must cover the WHOLE snapshot (every root file in the
    // sessions dir), not just the paginated batch - a `retain_present` on
    // the batch alone would evict every root past the current page from
    // the index. The caller's `walk_covers_full_snapshot` flag below
    // tells the save path whether it is safe to run `retain_present`.
    let mut names_seen = std::collections::HashSet::new();
    for path in snapshot.iter() {
        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            names_seen.insert(name.to_string());
        }
    }
    let walk_covers_full_snapshot = start == 0 && walk == files.len();

    let mut classified: Vec<Classified> = Vec::with_capacity(batch.len());
    for (index, path) in batch.iter().enumerate() {
        let Ok(meta) = fs::metadata(path) else {
            classified.push(Classified {
                index,
                path: path.clone(),
                kind: ClassifyKind::Skip,
            });
            continue;
        };
        let kind = if let Some(entry) = catalog.hit(path, &meta) {
            ClassifyKind::Hit(
                entry.info.clone(),
                CachedSpend {
                    own: entry.own.clone(),
                    total: entry.total.clone(),
                },
            )
        } else {
            ClassifyKind::Miss(meta)
        };
        classified.push(Classified {
            index,
            path: path.clone(),
            kind,
        });
    }

    // Parallel fold over the misses only, bounded to a small worker pool;
    // the ordinary roster gate runs inside each worker (`roster_session_info`),
    // so a misfiled first record still skips the row.
    let misses: Vec<(usize, PathBuf, fs::Metadata)> = classified
        .iter_mut()
        .filter_map(
            |row| match std::mem::replace(&mut row.kind, ClassifyKind::Skip) {
                ClassifyKind::Miss(meta) => Some((row.index, row.path.clone(), meta)),
                other => {
                    row.kind = other;
                    None
                }
            },
        )
        .collect();
    let folded = parallel_fold_misses(&misses);
    // Fold results back into classified by index.
    let mut folded_by_index: HashMap<usize, (crate::session_store::SessionInfo, fs::Metadata)> =
        HashMap::new();
    for (index, info, meta) in folded {
        folded_by_index.insert(index, (info, meta));
    }
    let mut updated_entries: Vec<(String, crate::catalog_index::CatalogEntry)> = Vec::new();
    for row in &mut classified {
        if matches!(row.kind, ClassifyKind::Skip) {
            if let Some((info, meta)) = folded_by_index.remove(&row.index) {
                let own = info.usage.clone();
                let prior_total = path_file_name(&row.path)
                    .and_then(|name| catalog.entries.get(&name))
                    .and_then(|entry| entry.total.clone());
                let total = prior_total.or_else(|| own.clone());
                let spend = CachedSpend {
                    own: own.clone(),
                    total: total.clone(),
                };
                let entry = crate::catalog_index::catalog_entry_of(&meta, info.clone(), own, total);
                if let Some(name) = path_file_name(&row.path) {
                    updated_entries.push((name, entry.clone()));
                }
                catalog.upsert(&row.path, entry);
                row.kind = ClassifyKind::Hit(info, spend);
            }
        }
    }

    let mut infos = Vec::new();
    let mut walked = 0;
    for row in &classified {
        walked = row.index + 1;
        let ClassifyKind::Hit(info, spend) = &row.kind else {
            continue;
        };
        if !on_row(row.index, walk, info, spend) {
            break;
        }
        infos.push(info.clone());
    }
    let remaining = files.len() - walked;
    let next_cursor = (remaining > 0).then(|| {
        let cursor = format!("snapshot:{snapshot_id}:{}", start + walked);
        retain_snapshot(snapshot_id, session_dir, Arc::clone(&snapshot));
        cursor
    });
    CatalogListingPage {
        page: SessionPage {
            infos,
            remaining,
            next_cursor,
        },
        catalog,
        updated_entries,
        names_seen,
        walk_covers_full_snapshot,
    }
}

/// One classified walk's product: the ordered rows, the walked catalog
/// (callers persist it), and the file names seen this walk.
pub(crate) struct CatalogListingPage {
    pub page: SessionPage,
    pub catalog: crate::catalog_index::CatalogIndex,
    /// Newly folded miss entries from this walk: the save path merges only
    /// these deltas under the I/O lock so untouched hits never clobber
    /// fresher totals written by a concurrent background reconcile.
    pub updated_entries: Vec<(String, crate::catalog_index::CatalogEntry)>,
    pub names_seen: std::collections::HashSet<String>,
    /// True when the walk covers every root in the snapshot (no cursor,
    /// no limit truncation). Only then is it safe to run
    /// `catalog.retain_present(&names_seen)`: a paginated page's walk
    /// never sees roots past the limit, so `retain_present` on a batch
    /// would evict every entry past the limit from the index.
    pub walk_covers_full_snapshot: bool,
}

fn path_file_name(path: &Path) -> Option<String> {
    path.file_name()
        .and_then(|name| name.to_str())
        .map(str::to_string)
}

/// Target parallelism for miss folds: capped at [`CATALOG_MISS_FOLD_WORKERS`]
/// so a tiny batch stays single-threaded and a large one rides a bounded pool.
const CATALOG_MISS_FOLD_WORKERS: usize = 8;

fn parallel_fold_misses(
    misses: &[(usize, PathBuf, fs::Metadata)],
) -> Vec<(usize, crate::session_store::SessionInfo, fs::Metadata)> {
    if misses.is_empty() {
        return Vec::new();
    }
    let workers = CATALOG_MISS_FOLD_WORKERS.min(misses.len()).max(1);
    if workers == 1 {
        return misses
            .iter()
            .filter_map(|(index, path, meta)| {
                roster_session_info(path).map(|info| (*index, info, meta.clone()))
            })
            .collect();
    }
    let queue = Arc::new(Mutex::new(misses.to_vec()));
    let results = Arc::new(Mutex::new(Vec::new()));
    std::thread::scope(|scope| {
        for _ in 0..workers {
            let queue = Arc::clone(&queue);
            let results = Arc::clone(&results);
            scope.spawn(move || loop {
                let next = {
                    queue
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .pop()
                };
                let Some((index, path, meta)) = next else {
                    break;
                };
                if let Some(info) = roster_session_info(&path) {
                    results
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push((index, info, meta));
                }
            });
        }
    });
    Arc::try_unwrap(results)
        .expect("results arc has only one strong ref after scope")
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
