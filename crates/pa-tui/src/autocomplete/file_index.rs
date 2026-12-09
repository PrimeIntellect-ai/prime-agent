use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::num::NonZeroUsize;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Condvar, Mutex, PoisonError, Weak};
use std::thread;

use ignore::WalkState;
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};

use super::fuzzy_file_search::{
    fd_printed_form, suggestions, to_display_path, top_ranked, walk_builder, AtSearch, RankedForm,
    GIT_DIR,
};
use super::Suggestions;

pub(super) const MAX_INDEX_ENTRIES: usize = 1_000_000;

pub(super) const SCAN_CHUNK_MIN: usize = 4_096;

pub(super) enum IndexScope {
    Unscoped,
    Prefix(String),
    Outside,
}

pub(super) enum Answer {
    Served(Option<Suggestions>),
    Walk,
}

#[derive(Clone)]
pub(super) struct FileIndex {
    shared: Arc<Shared>,
}

struct Shared {
    state: Mutex<IndexState>,
    ready: Condvar,
}

enum IndexState {
    Unbuilt,
    Building,
    Ready {
        entries: Arc<Vec<Box<str>>>,
        _watcher: RecommendedWatcher,
    },
    Disabled,
}

impl Shared {
    fn lock(&self) -> std::sync::MutexGuard<'_, IndexState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl FileIndex {
    pub(super) fn new() -> Self {
        Self {
            shared: Arc::new(Shared {
                state: Mutex::new(IndexState::Unbuilt),
                ready: Condvar::new(),
            }),
        }
    }

    pub(super) fn query(&self, base: &Path, scope: &IndexScope, search: &AtSearch<'_>) -> Answer {
        let guard = self.shared.lock();
        if matches!(*guard, IndexState::Unbuilt) {
            drop(guard);
            self.start_build(base);
            return Answer::Walk;
        }
        let IndexState::Ready { entries, .. } = &*guard else {
            return Answer::Walk;
        };
        let entries = Arc::clone(entries);
        drop(guard);
        let prefix = match scope {
            IndexScope::Outside => return Answer::Walk,
            IndexScope::Prefix(prefix) if !prefix.is_empty() && !contains(&entries, prefix) => {
                return Answer::Walk;
            }
            IndexScope::Prefix(prefix) => prefix.as_str(),
            IndexScope::Unscoped => "",
        };
        Answer::Served(suggestions(scan(&entries, prefix, search), search))
    }

    pub(super) fn start_build(&self, base: &Path) {
        let index = self.clone();
        let base = base.to_path_buf();
        thread::spawn(move || index.build(&base, MAX_INDEX_ENTRIES));
    }

    pub(super) fn build(&self, base: &Path, cap: usize) -> bool {
        {
            let mut guard = self.shared.lock();
            if !matches!(&*guard, IndexState::Unbuilt) {
                return matches!(&*guard, IndexState::Ready { .. });
            }
            *guard = IndexState::Building;
        }
        let Some((watcher, events)) = watch(base) else {
            self.replace(IndexState::Disabled);
            return false;
        };
        let canonical_base = base.canonicalize().unwrap_or_else(|_| base.to_path_buf());
        drop(spawn_applier(
            Arc::downgrade(&self.shared),
            events,
            base.to_path_buf(),
            canonical_base,
        ));
        if let Some(entries) = walk_index_entries(base, cap) {
            self.replace(IndexState::Ready {
                entries: Arc::new(entries),
                _watcher: watcher,
            });
            true
        } else {
            self.replace(IndexState::Disabled);
            false
        }
    }

    fn replace(&self, state: IndexState) {
        let mut guard = self.shared.lock();
        *guard = state;
        self.shared.ready.notify_all();
    }
}

fn scan<'entries>(
    entries: &'entries [Box<str>],
    prefix: &str,
    search: &AtSearch<'_>,
) -> Vec<RankedForm<'entries>> {
    let candidates = &entries[range_under(entries, prefix)];
    let base = search.walk_base.to_string_lossy();
    let scan_chunk = |chunk: &'entries [Box<str>], search: &AtSearch<'_>| {
        let mut target = String::new();
        top_ranked(
            chunk
                .iter()
                .take_while(|_| !search.cancel.load(Ordering::Relaxed))
                .map(|form| &form[prefix.len()..])
                .filter(|form| search.matches(&base, form, &mut target))
                .filter_map(|form| search.score(form)),
        )
    };
    // `available_parallelism` reads cgroup files on Linux: only a slice worth splitting
    // pays for it.
    let chunks = match candidates.len() / SCAN_CHUNK_MIN {
        0 | 1 => 1,
        wanted => wanted.min(thread::available_parallelism().map_or(1, NonZeroUsize::get)),
    };
    if chunks == 1 {
        return scan_chunk(candidates, search);
    }
    let scan_chunk = &scan_chunk;
    thread::scope(|scope| {
        let handles: Vec<_> = candidates
            .chunks(candidates.len().div_ceil(chunks))
            .map(|chunk| {
                scope.spawn(move || {
                    let regex = search.regex.cloned();
                    scan_chunk(
                        chunk,
                        &AtSearch {
                            regex: regex.as_ref(),
                            ..*search
                        },
                    )
                })
            })
            .collect();
        top_ranked(handles.into_iter().flat_map(|handle| {
            handle
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
        }))
    })
}

fn watch(base: &Path) -> Option<(RecommendedWatcher, Receiver<notify::Result<Event>>)> {
    let (tx, events) = mpsc::channel();
    let mut watcher = notify::recommended_watcher(tx).ok()?;
    watcher.watch(base, RecursiveMode::Recursive).ok()?;
    Some((watcher, events))
}

fn walk_index_entries(base: &Path, cap: usize) -> Option<Vec<Box<str>>> {
    let count = AtomicUsize::new(0);
    let sink = Mutex::new(Vec::new());
    walk_builder(base).build_parallel().run(|| {
        let count = &count;
        let mut collected = ThreadEntries {
            entries: Vec::new(),
            sink: &sink,
        };
        Box::new(move |entry| {
            let Ok(entry) = entry else {
                return WalkState::Continue;
            };
            let Some(form) = fd_printed_form(&entry, base) else {
                return WalkState::Continue;
            };
            if count.fetch_add(1, Ordering::Relaxed) >= cap {
                return WalkState::Quit;
            }
            collected.entries.push(Box::from(form));
            WalkState::Continue
        })
    });
    if count.into_inner() > cap {
        return None;
    }
    let buffers = sink.into_inner().unwrap_or_else(PoisonError::into_inner);
    let mut entries = Vec::with_capacity(buffers.iter().map(Vec::len).sum());
    for buffer in buffers {
        entries.extend(buffer);
    }
    entries.sort_unstable();
    Some(entries)
}

struct ThreadEntries<'sink> {
    entries: Vec<Box<str>>,
    sink: &'sink Mutex<Vec<Vec<Box<str>>>>,
}

impl Drop for ThreadEntries<'_> {
    fn drop(&mut self) {
        self.sink
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(std::mem::take(&mut self.entries));
    }
}

fn spawn_applier(
    shared: Weak<Shared>,
    events: Receiver<notify::Result<Event>>,
    base: PathBuf,
    canonical_base: PathBuf,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        while let Ok(first) = events.recv() {
            let Some(shared) = shared.upgrade() else {
                return;
            };
            let mut batch = vec![first];
            while let Ok(event) = events.try_recv() {
                batch.push(event);
            }
            let mut guard = shared.lock();
            let entries = loop {
                match &*guard {
                    IndexState::Building => {
                        guard = shared
                            .ready
                            .wait(guard)
                            .unwrap_or_else(PoisonError::into_inner);
                    }
                    IndexState::Ready { entries, .. } => break Arc::clone(entries),
                    IndexState::Unbuilt | IndexState::Disabled => return,
                }
            };
            drop(guard);
            let update = plan_batch(&entries, &batch, &base, &canonical_base);
            if matches!(update, Update::Unchanged) {
                continue;
            }
            let mut guard = shared.lock();
            update.publish(&mut guard);
            #[cfg(test)]
            shared.ready.notify_all();
            if !matches!(*guard, IndexState::Ready { .. }) {
                return;
            }
        }
    })
}

enum Update {
    Unchanged,
    Rebuild,
    Disable,
    Replace(Vec<Box<str>>),
}

impl Update {
    fn publish(self, state: &mut IndexState) {
        match self {
            Update::Unchanged => {}
            Update::Rebuild => *state = IndexState::Unbuilt,
            Update::Disable => *state = IndexState::Disabled,
            Update::Replace(new) => {
                if let IndexState::Ready { entries, .. } = state {
                    *entries = Arc::new(new);
                }
            }
        }
    }
}

fn plan_batch(
    entries: &[Box<str>],
    batch: &[notify::Result<Event>],
    base: &Path,
    canonical_base: &Path,
) -> Update {
    if batch.iter().any(Result::is_err) {
        return Update::Disable;
    }
    let mut rels: BTreeSet<String> = BTreeSet::new();
    let mut replaced: BTreeSet<String> = BTreeSet::new();
    for event in batch.iter().flatten() {
        if event.need_rescan() {
            return Update::Rebuild;
        }
        // Reads change nothing the index tracks — and the walker's own
        // directory opens (plus any search over the session tree) arrive as
        // an access flood, on Linux one event per opened directory.
        if event.kind.is_access() {
            continue;
        }
        for raw_rel in event
            .paths
            .iter()
            .filter_map(|path| event_rel(path, base, canonical_base))
        {
            let rel = to_display_path(&raw_rel.to_string_lossy());
            // Display keys normalize separators and replace invalid UTF-8. They
            // cannot locate every real filename (or distinguish all collisions).
            // Rebuild through the shared walker instead of mutating a wrong key.
            if Path::new(&rel) != raw_rel {
                return Update::Rebuild;
            }
            if matches!(
                event.kind,
                notify::EventKind::Create(_)
                    | notify::EventKind::Remove(_)
                    | notify::EventKind::Modify(
                        notify::event::ModifyKind::Name(_)
                            | notify::event::ModifyKind::Any
                            | notify::event::ModifyKind::Other,
                    )
                    | notify::EventKind::Any
                    | notify::EventKind::Other
            ) {
                replaced.insert(rel.clone());
            }
            rels.insert(rel);
        }
    }
    // Creating/removing a repository boundary changes whether gitignore
    // applies. A worktree's .git file may also change its gitdir pointer.
    if rels.iter().any(|rel| {
        rel.rsplit('/').next() == Some(GIT_DIR)
            && (replaced.contains(rel) || base.join(rel).is_file())
    }) {
        return Update::Rebuild;
    }
    let rels: Vec<String> = rels
        .iter()
        .filter(|rel| !rel.split('/').any(|component| component == GIT_DIR))
        .cloned()
        .collect();
    if rels.iter().any(|rel| is_ignore_rules_name(rel)) {
        return Update::Rebuild;
    }
    let mut removals: Vec<Range<usize>> = Vec::new();
    let mut gone: Vec<String> = Vec::new();
    let mut rewalked: BTreeSet<&str> = BTreeSet::new();
    let mut inserted: BTreeMap<String, Vec<(String, bool)>> = BTreeMap::new();
    for rel in &rels {
        if rel
            .match_indices('/')
            .any(|(index, _)| rewalked.contains(&rel[..index]))
        {
            continue;
        }
        let metadata = std::fs::metadata(base.join(rel));
        let Ok(metadata) = metadata else {
            gone.push(rel.clone());
            continue;
        };
        let is_directory = metadata.is_dir();
        let form = if is_directory {
            format!("{rel}/")
        } else {
            rel.clone()
        };
        if is_directory && replaced.contains(rel) {
            if rel.is_empty() {
                return Update::Rebuild;
            }
            if contains(entries, &form) {
                removals.push(range_under(entries, &form));
                rewalked.insert(rel);
                continue;
            }
        }
        if contains(entries, &form) {
            continue;
        }
        let parent = parent_form(rel);
        if !parent.is_empty() && !contains(entries, &parent) {
            continue;
        }
        if is_directory {
            removals.extend(find(entries, rel).map(|index| index..index + 1));
        } else {
            remove_subtree(entries, rel, &mut removals);
        }
        inserted
            .entry(parent)
            .or_default()
            .push((rel.clone(), is_directory));
    }
    for rel in &gone {
        if rel.is_empty() {
            return Update::Rebuild;
        }
        remove_subtree(entries, rel, &mut removals);
    }
    let mut additions: Vec<Box<str>> = Vec::new();
    for rel in rewalked {
        if !walk_subtree(base, rel, &mut additions) {
            return Update::Disable;
        }
    }
    for (parent, paths) in inserted {
        let parent_dir = base.join(&parent);
        let listed: Vec<String> = walk_builder(&parent_dir)
            .max_depth(Some(1))
            .build()
            .filter_map(Result::ok)
            .filter_map(|entry| fd_printed_form(&entry, &parent_dir))
            .collect();
        let listed: HashSet<&str> = listed.iter().map(String::as_str).collect();
        for (rel, is_directory) in paths {
            let name = rel
                .trim_end_matches('/')
                .rsplit('/')
                .next()
                .unwrap_or_default();
            let name_form = if is_directory {
                format!("{name}/")
            } else {
                name.to_string()
            };
            if !listed.contains(name_form.as_str()) {
                continue;
            }
            additions.push(Box::from(if is_directory {
                format!("{rel}/")
            } else {
                rel.clone()
            }));
            if is_directory && !walk_subtree(base, &rel, &mut additions) {
                return Update::Disable;
            }
        }
    }
    if removals.iter().all(Range::is_empty) && additions.is_empty() {
        return Update::Unchanged;
    }
    let mut merged = entries.to_vec();
    remove_ranges(&mut merged, removals);
    merged.extend(additions);
    merged.sort();
    merged.dedup();
    if merged.len() > MAX_INDEX_ENTRIES {
        return Update::Disable;
    }
    Update::Replace(merged)
}

fn walk_subtree(base: &Path, rel: &str, additions: &mut Vec<Box<str>>) -> bool {
    for form in walk_builder(&base.join(rel))
        .build()
        .filter_map(Result::ok)
        .filter_map(|entry| fd_printed_form(&entry, base))
    {
        additions.push(Box::from(form));
        if additions.len() > MAX_INDEX_ENTRIES {
            return false;
        }
    }
    true
}

fn event_rel<'a>(path: &'a Path, base: &Path, canonical_base: &Path) -> Option<&'a Path> {
    path.strip_prefix(base)
        .or_else(|_| path.strip_prefix(canonical_base))
        .ok()
}

fn parent_form(rel: &str) -> String {
    match rel.rfind('/') {
        Some(index) => rel[..=index].to_string(),
        None => String::new(),
    }
}

fn is_ignore_rules_name(rel: &str) -> bool {
    matches!(
        rel.trim_end_matches('/').rsplit('/').next(),
        Some(".gitignore" | ".ignore")
    )
}

fn contains(entries: &[Box<str>], form: &str) -> bool {
    find(entries, form).is_some()
}

fn find(entries: &[Box<str>], form: &str) -> Option<usize> {
    entries.binary_search_by(|entry| (**entry).cmp(form)).ok()
}

fn range_under(entries: &[Box<str>], prefix: &str) -> Range<usize> {
    let start = entries.partition_point(|entry| **entry <= *prefix);
    start..start + entries[start..].partition_point(|entry| entry.starts_with(prefix))
}

fn remove_subtree(entries: &[Box<str>], rel: &str, removals: &mut Vec<Range<usize>>) {
    let prefix = format!("{rel}/");
    removals.extend(find(entries, rel).map(|index| index..index + 1));
    removals.extend(find(entries, &prefix).map(|index| index..index + 1));
    removals.push(range_under(entries, &prefix));
}

fn remove_ranges(entries: &mut Vec<Box<str>>, mut removals: Vec<Range<usize>>) {
    removals.retain(|range| !range.is_empty());
    if removals.is_empty() {
        return;
    }
    removals.sort_unstable_by_key(|range| range.start);
    let mut removals = removals.into_iter().peekable();
    let mut index = 0;
    entries.retain(|_| {
        while removals.next_if(|range| range.end <= index).is_some() {}
        let removed = removals.peek().is_some_and(|range| range.start <= index);
        index += 1;
        !removed
    });
}

#[cfg(test)]
mod query_tests {
    use super::*;
    use crate::autocomplete::fuzzy_file_search::resolve_search;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn query_walks_while_the_index_builds() {
        let index = FileIndex::new();
        index.replace(IndexState::Building);
        let base = Path::new("base");
        let cancel = AtomicBool::new(false);
        let mut answer = None;
        let token = crate::path_token::at_token_before(&['@'], None).expect("token");
        resolve_search(base, &token, &cancel, |search, scope| {
            answer = Some(index.query(base, scope, search));
            None
        });
        assert!(matches!(answer, Some(Answer::Walk)));
    }
}

#[cfg(test)]
mod freshness_tests {
    use super::*;
    use notify::event::{CreateKind, ModifyKind, RemoveKind, RenameMode};

    fn snapshot(base: &Path) -> IndexState {
        IndexState::Ready {
            entries: Arc::new(walk_index_entries(base, MAX_INDEX_ENTRIES).expect("walk")),
            _watcher: notify::recommended_watcher(|_: notify::Result<Event>| {}).expect("watcher"),
        }
    }

    fn apply_batch(state: &mut IndexState, batch: &[notify::Result<Event>], base: &Path) {
        let IndexState::Ready { entries, .. } = state else {
            panic!("ready state");
        };
        plan_batch(entries, batch, base, base).publish(state);
    }

    fn assert_matches_live_walk(state: &IndexState, base: &Path) {
        let expected = walk_index_entries(base, MAX_INDEX_ENTRIES).expect("live walk");
        let actual = match state {
            IndexState::Ready { entries, .. } => entries.to_vec(),
            IndexState::Unbuilt => walk_index_entries(base, MAX_INDEX_ENTRIES).expect("rebuild"),
            _ => panic!("unexpected state"),
        };
        assert_eq!(actual, expected);
    }

    #[test]
    fn invalidated_watcher_cannot_disable_a_rebuilt_index() {
        let outer = tempfile::tempdir().expect("tempdir");
        let base = outer.path();
        std::fs::write(base.join("visible.rs"), "visible").expect("write");
        let shared = Arc::new(Shared {
            state: Mutex::new(snapshot(base)),
            ready: Condvar::new(),
        });
        let (sender, events) = mpsc::channel();
        let worker = spawn_applier(
            Arc::downgrade(&shared),
            events,
            base.to_path_buf(),
            base.to_path_buf(),
        );
        sender
            .send(Ok(Event::new(notify::EventKind::Create(CreateKind::File))
                .add_path(base.join(".ignore"))))
            .expect("invalidate");
        let guard = shared.state.lock().expect("lock");
        let (mut guard, timeout) = shared
            .ready
            .wait_timeout_while(guard, std::time::Duration::from_secs(30), |state| {
                matches!(state, IndexState::Ready { .. })
            })
            .expect("wait for invalidation");
        assert!(!timeout.timed_out(), "watcher never invalidated its index");
        assert!(matches!(*guard, IndexState::Unbuilt));
        *guard = snapshot(base);
        let _ = sender.send(Err(notify::Error::generic("old watcher error")));
        drop(sender);
        drop(guard);
        worker.join().expect("applier exits");
        let guard = shared.state.lock().expect("lock");
        assert!(matches!(*guard, IndexState::Ready { .. }));
        assert_matches_live_walk(&guard, base);
    }

    #[test]
    fn unknown_directory_modify_refreshes_descendants() {
        for kind in [ModifyKind::Any, ModifyKind::Other] {
            let outer = tempfile::tempdir().expect("tempdir");
            let base = outer.path();
            std::fs::create_dir(base.join("dir")).expect("mkdir");
            std::fs::write(base.join("dir/old.rs"), "old").expect("write");
            let mut state = snapshot(base);
            std::fs::remove_dir_all(base.join("dir")).expect("remove");
            std::fs::create_dir(base.join("dir")).expect("mkdir");
            std::fs::write(base.join("dir/new.rs"), "new").expect("write");
            let event = Event::new(notify::EventKind::Modify(kind)).add_path(base.join("dir"));
            apply_batch(&mut state, &[Ok(event)], base);
            assert_matches_live_walk(&state, base);
        }
    }

    #[cfg(unix)]
    #[test]
    fn saving_backslash_filename_preserves_live_walk_results() {
        let outer = tempfile::tempdir().expect("tempdir");
        let base = outer.path();
        let path = base.join(r"a\b.rs");
        std::fs::write(&path, "before").expect("write");
        let mut state = snapshot(base);
        std::fs::write(&path, "after").expect("save");
        let event = Event::new(notify::EventKind::Modify(ModifyKind::Data(
            notify::event::DataChange::Content,
        )))
        .add_path(path);
        apply_batch(&mut state, &[Ok(event)], base);
        assert_matches_live_walk(&state, base);
    }

    // macOS APFS rejects invalid UTF-8 names before the watcher can see them.
    #[cfg(target_os = "linux")]
    #[test]
    fn saving_non_utf8_filename_preserves_live_walk_results() {
        use std::os::unix::ffi::OsStringExt;

        let outer = tempfile::tempdir().expect("tempdir");
        let base = outer.path();
        let path = base.join(std::ffi::OsString::from_vec(b"invalid-\xff.rs".to_vec()));
        std::fs::write(&path, "before").expect("write");
        let mut state = snapshot(base);
        std::fs::write(&path, "after").expect("save");
        let event = Event::new(notify::EventKind::Modify(ModifyKind::Data(
            notify::event::DataChange::Content,
        )))
        .add_path(path);
        apply_batch(&mut state, &[Ok(event)], base);
        assert_matches_live_walk(&state, base);
    }

    #[test]
    fn overlapping_directory_refreshes_count_each_descendant_once() {
        let outer = tempfile::tempdir().expect("tempdir");
        let base = outer.path();
        std::fs::create_dir_all(base.join("dir/nested")).expect("mkdir");
        std::fs::create_dir(base.join("dir-other")).expect("mkdir sibling");
        std::fs::write(base.join("dir/nested/file.rs"), "file").expect("write");
        std::fs::write(base.join("dir-other/sibling.rs"), "sibling").expect("write");
        let mut state = snapshot(base);
        let IndexState::Ready { entries, .. } = &mut state else {
            panic!("ready snapshot");
        };
        let entries = Arc::make_mut(entries);
        for index in entries.len()..MAX_INDEX_ENTRIES {
            entries.push(format!("unaffected-{index:07}.rs").into_boxed_str());
        }
        entries.sort();
        let expected = entries.clone();
        let events = [
            Ok(Event::new(notify::EventKind::Create(CreateKind::Folder))
                .add_path(base.join("dir"))),
            Ok(Event::new(notify::EventKind::Create(CreateKind::Folder))
                .add_path(base.join("dir-other"))),
            Ok(Event::new(notify::EventKind::Create(CreateKind::Folder))
                .add_path(base.join("dir/nested"))),
        ];
        apply_batch(&mut state, &events, base);
        let IndexState::Ready { entries, .. } = state else {
            panic!("overlapping refreshes must not disable an index within the cap");
        };
        assert_eq!(*entries, expected);
    }

    #[test]
    fn directory_renamed_onto_indexed_empty_destination_refreshes_descendants() {
        let outer = tempfile::tempdir().expect("tempdir");
        let base = outer.path().join("base");
        std::fs::create_dir_all(base.join("dest")).expect("mkdir");
        let mut state = snapshot(&base);
        let source = outer.path().join("source");
        std::fs::create_dir(&source).expect("mkdir");
        std::fs::write(source.join("new.rs"), "new").expect("write");
        std::fs::remove_dir(base.join("dest")).expect("remove empty destination");
        std::fs::rename(&source, base.join("dest")).expect("rename");
        let event = Event::new(notify::EventKind::Modify(ModifyKind::Name(RenameMode::To)))
            .add_path(base.join("dest"));
        apply_batch(&mut state, &[Ok(event)], &base);
        assert_matches_live_walk(&state, &base);
    }

    #[test]
    fn coalesced_directory_replacement_removes_old_descendants() {
        let outer = tempfile::tempdir().expect("tempdir");
        let base = outer.path().join("base");
        std::fs::create_dir_all(base.join("dest")).expect("mkdir");
        std::fs::write(base.join("dest/old.rs"), "old").expect("write");
        let mut state = snapshot(&base);
        std::fs::rename(base.join("dest"), outer.path().join("old")).expect("rename out");
        std::fs::create_dir(base.join("dest")).expect("mkdir");
        std::fs::write(base.join("dest/new.rs"), "new").expect("write");
        let events = [
            Ok(Event::new(notify::EventKind::Remove(RemoveKind::Folder))
                .add_path(base.join("dest"))),
            Ok(Event::new(notify::EventKind::Create(CreateKind::Folder))
                .add_path(base.join("dest"))),
        ];
        apply_batch(&mut state, &events, &base);
        assert_matches_live_walk(&state, &base);
    }

    #[test]
    fn coalesced_base_replacement_drops_the_old_tree() {
        let outer = tempfile::tempdir().expect("tempdir");
        let base = outer.path().join("base");
        std::fs::create_dir(&base).expect("mkdir");
        std::fs::write(base.join("old.rs"), "old").expect("write");
        let mut state = snapshot(&base);
        std::fs::rename(&base, outer.path().join("old")).expect("rename out");
        std::fs::create_dir(&base).expect("mkdir");
        std::fs::write(base.join("new.rs"), "new").expect("write");
        let event =
            Event::new(notify::EventKind::Remove(RemoveKind::Folder)).add_path(base.clone());
        apply_batch(&mut state, &[Ok(event)], &base);
        assert_matches_live_walk(&state, &base);
    }

    #[test]
    fn git_directory_metadata_keeps_the_ready_index() {
        let outer = tempfile::tempdir().expect("tempdir");
        let base = outer.path();
        std::fs::create_dir(base.join(".git")).expect("git init");
        std::fs::write(base.join("visible.rs"), "visible").expect("write");
        let mut state = snapshot(base);
        let event = Event::new(notify::EventKind::Modify(ModifyKind::Metadata(
            notify::event::MetadataKind::WriteTime,
        )))
        .add_path(base.join(".git"));
        apply_batch(&mut state, &[Ok(event)], base);
        assert!(
            matches!(state, IndexState::Ready { .. }),
            "ordinary Git directory metadata must not rebuild the index"
        );
        assert_matches_live_walk(&state, base);
    }

    #[test]
    fn git_marker_creation_and_removal_refresh_ignore_rules() {
        let outer = tempfile::tempdir().expect("tempdir");
        let base = outer.path();
        std::fs::write(base.join(".gitignore"), "generated/\n").expect("write");
        std::fs::create_dir(base.join("generated")).expect("mkdir");
        std::fs::write(base.join("generated/output.rs"), "generated").expect("write");
        let mut state = snapshot(base);
        std::fs::create_dir(base.join(".git")).expect("git init");
        let event =
            Event::new(notify::EventKind::Create(CreateKind::Folder)).add_path(base.join(".git"));
        apply_batch(&mut state, &[Ok(event)], base);
        assert_matches_live_walk(&state, base);
        let mut state = snapshot(base);
        std::fs::remove_dir(base.join(".git")).expect("remove git marker");
        let event =
            Event::new(notify::EventKind::Remove(RemoveKind::Folder)).add_path(base.join(".git"));
        apply_batch(&mut state, &[Ok(event)], base);
        assert_matches_live_walk(&state, base);
    }
}
