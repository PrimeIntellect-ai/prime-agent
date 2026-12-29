//! The queries concern: derived state + accessors - the active context and
//! history snapshot, the branch scans, the window-backed reads, and the getters.

use super::{FileEntry, Path, RefineTranscriptParts, SessionHeader, SessionManager, SessionTree};

impl SessionManager {
    /// The active compacted context without hydrating old message bodies: an
    /// attached window contributes only its settings overlay.
    #[must_use]
    pub fn active_context(&self) -> super::SessionContext {
        let mut context = super::build_session_context(&self.file_entries, self.get_leaf_id());
        if let Some(window) = &self.window {
            if !window.full_history() {
                let settings = window.settings();
                context.thinking_level.clone_from(&settings.thinking_level);
                context.service_tier = settings.service_tier;
                context.model.clone_from(&settings.model);
            }
        }
        context
    }
    /// Capture a historical read request while locked; await it after
    /// releasing the session mutex. A full-history window under the sole
    /// lease serves the retained rows directly.
    ///
    /// # Errors
    ///
    /// The future errors when the file read or blocking join fails; the
    /// retained arms never touch the disk.
    pub fn history_snapshot(
        &self,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<FileEntry>>> + Send + 'static {
        let path = self
            .window
            .as_ref()
            .map(|window| window.source_path().to_owned());
        let retained = self.file_entries.clone();
        // Full-history fast path: the retained copy is exactly the file's rows
        // plus the unpersisted tail; without the lease the gate stays closed.
        let fast_path = self
            .window
            .as_ref()
            .is_some_and(super::window::WindowedSessionStore::retained_whole_file)
            && self.append_ownership == super::window::AppendOwnership::SessionLeaseHeld;
        async move {
            if fast_path {
                return Ok(retained);
            }
            let Some(path) = path else {
                return Ok(retained);
            };
            let mut entries = tokio::task::spawn_blocking(move || {
                std::fs::read_to_string(path).map(|text| super::parse_session_entries(&text))
            })
            .await??;
            let ids: std::collections::HashSet<String> = entries
                .iter()
                .filter_map(|entry| entry.id().map(str::to_owned))
                .collect();
            entries.extend(
                retained
                    .into_iter()
                    .filter(|entry| entry.id().is_some_and(|id| !ids.contains(id))),
            );
            Ok(entries)
        }
    }

    /// Extract the refine transcript's consumed artifacts without an owned
    /// copy of every entry (see [`RefineTranscriptParts`]); a boundary window
    /// keeps the historical read (its pre-window rows live only on disk).
    /// Capture while locked; await after releasing it, like [`Self::history_snapshot`].
    ///
    /// # Errors
    ///
    /// Errors when the historical read fails; the retained arms cannot fail.
    ///
    /// The compacted read arm does not materialize the whole on-disk JSONL.
    /// It serves retained messages directly, reverse-reads the file only far
    /// enough to cover the refinement planner's tail-cap plus a safety
    /// margin, and byte-line-scans the file for refinement audit rows
    /// without JSON-parsing unrelated lines.
    pub fn refine_transcript_parts(
        &self,
    ) -> impl std::future::Future<Output = anyhow::Result<RefineTranscriptParts>> + Send + 'static
    {
        let retained_serves = self.window.is_none()
            || (self
                .window
                .as_ref()
                .is_some_and(super::window::WindowedSessionStore::retained_whole_file)
                && self.append_ownership == super::window::AppendOwnership::SessionLeaseHeld);
        let fast_retained = retained_serves.then(|| self.file_entries.clone());
        // Post-adoption appends only: `WindowedSessionStore::take_retained`
        // empties the window's own buffer, so every row the manager's
        // `append_entry` pushes next lands in `window.entries()`. Those are
        // the rows a concurrent `persist_entry` may not have reached disk
        // for yet — merging anything OLDER would duplicate rows the
        // reverse tail-scan already cannot see past its char-cap.
        let appends_since_adoption: Vec<FileEntry> = self
            .window
            .as_ref()
            .map(|window| window.entries().to_vec())
            .unwrap_or_default();
        let path = self
            .window
            .as_ref()
            .map(|window| window.source_path().to_owned());
        async move {
            if let Some(retained) = fast_retained {
                return Ok(build_parts_from_retained(&retained));
            }
            let Some(path) = path else {
                return Ok(build_parts_from_appends(&appends_since_adoption));
            };
            let (file_messages, file_refinement_entries) =
                tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
                    let messages = read_message_tail(&path, REFINE_MESSAGE_TAIL_CHAR_CAP)?;
                    let refinements = read_refinement_entries(&path)?;
                    Ok((messages, refinements))
                })
                .await??;
            Ok(merge_refine_transcript_parts(
                file_messages,
                file_refinement_entries,
                &appends_since_adoption,
            ))
        }
    }

    /// Loaded current-context records; not a whole-history view.
    #[must_use]
    pub fn retained_entries(&self) -> &[FileEntry] {
        &self.file_entries
    }

    pub fn has_thinking_level(&self) -> bool {
        self.window
            .as_ref()
            .is_some_and(super::window::WindowedSessionStore::has_thinking_level)
            || self
                .active_branch_entries()
                .iter()
                .any(|entry| matches!(entry, FileEntry::ThinkingLevelChange { .. }))
    }

    pub fn has_service_tier(&self) -> bool {
        self.window
            .as_ref()
            .is_some_and(super::window::WindowedSessionStore::has_service_tier)
            || self
                .active_branch_entries()
                .iter()
                .any(|entry| matches!(entry, FileEntry::ServiceTierChange { .. }))
    }

    fn active_branch_entries(&self) -> Vec<&FileEntry> {
        let mut branch = Vec::new();
        let mut visited = std::collections::HashSet::new();
        let mut id = self.leaf_id.as_deref();
        while let Some(index) = id.and_then(|id| self.by_id.get(id)).copied() {
            // A corrupt file can hold a parent cycle; opening must not hang.
            if !visited.insert(index) {
                break;
            }
            let entry = &self.file_entries[index];
            branch.push(entry);
            id = entry.parent_id();
        }
        branch.reverse();
        branch
    }

    /// Whether the active branch still grows through `prefix_leaf` — the
    /// leaf a compaction prepared against — with no compaction row between
    /// the two. The compaction commit's structural-prefix check: a plain
    /// append chains onto the leaf behind `prefix_leaf` and stays on the
    /// path (it joins the retained tail behind the committed summary);
    /// a branch switch or another compaction rebuilds the path and
    /// invalidates the prepared cut.
    pub(crate) fn compaction_prefix_intact(&self, prefix_leaf: Option<&str>) -> bool {
        let Some(prefix_leaf) = prefix_leaf else {
            return self.leaf_id.is_none();
        };
        let mut visited = std::collections::HashSet::new();
        let mut id = self.leaf_id.as_deref();
        while let Some(current) = id {
            // A corrupt file can hold a parent cycle; the check must not hang.
            if !visited.insert(current) {
                return false;
            }
            // The prefix counts only as an entry of the active branch: a
            // dangling parent id that left the tree is a different branch.
            let Some(&index) = self.by_id.get(current) else {
                return false;
            };
            if current == prefix_leaf {
                return true;
            }
            if matches!(self.file_entries[index], FileEntry::Compaction { .. }) {
                return false;
            }
            id = self.file_entries[index].parent_id();
        }
        false
    }

    #[must_use]
    pub fn active_goal_state(&self) -> Option<crate::goals::GoalState> {
        if let Some(window) = &self.window {
            return window.goal_state().cloned();
        }
        self.active_branch_entries().iter().rev().find_map(|entry| {
            let FileEntry::Custom { payload, .. } = entry else {
                return None;
            };
            let data = payload.data.as_ref()?;
            if payload.custom_type != crate::goals::GOAL_STATE_CUSTOM_TYPE
                || !crate::goals::is_persisted_goal_state(data)
            {
                return None;
            }
            serde_json::from_value(data.clone())
                .ok()
                .map(crate::goals::normalize_goal_state)
        })
    }

    /// The branch's newest un-resumed quota park, reachable without
    /// hydration (newest first): the loaded active branch entries first,
    /// then — for a windowed store — the window's pre-boundary metadata.
    #[must_use]
    pub fn latest_quota_park(
        &self,
    ) -> Option<crate::session_engine::provider_park::PersistedQuotaPark> {
        use crate::session_engine::provider_park::{scan_quota_park_entries, BranchParkScan};
        // The loaded branch is a borrow scan; the windowed fallback below
        // reads the older metadata records line by line.
        let branch: Vec<FileEntry> = self.active_branch_entries().into_iter().cloned().collect();
        match scan_quota_park_entries(&branch) {
            BranchParkScan::Park(park) => return Some(park),
            // A newer resume entry ends the episode; older records restore nothing.
            BranchParkScan::Resumed => return None,
            BranchParkScan::None => {}
        }
        let window = self.window.as_ref()?;
        for line in window.metadata_entries().iter().rev() {
            let Ok(entry) = serde_json::from_str::<FileEntry>(line) else {
                continue;
            };
            match scan_quota_park_entries(std::slice::from_ref(&entry)) {
                BranchParkScan::Park(park) => return Some(park),
                BranchParkScan::Resumed => return None,
                BranchParkScan::None => {}
            }
        }
        None
    }

    /// Newest `git_state` reachable without hydration: the loaded active
    /// branch first, then the window's pre-boundary metadata (newest first).
    pub(crate) fn latest_git_context(&self) -> Option<pa_types::session::GitContext> {
        let on_branch = self.active_branch_entries().iter().rev().find_map(|entry| {
            if let FileEntry::GitState { payload, .. } = entry {
                Some(payload.git.clone())
            } else {
                None
            }
        });
        if on_branch.is_some() {
            return on_branch;
        }
        // metadata_entries is file order; the newest wins.
        self.window
            .as_ref()?
            .metadata_entries()
            .iter()
            .rev()
            .find_map(|line| match serde_json::from_str::<FileEntry>(line) {
                Ok(FileEntry::GitState { payload, .. }) => Some(payload.git),
                _ => None,
            })
    }

    /// The restore-resurrection guard: `Some(failure_text)` when the newest
    /// goal-state row is `active` but a terminal provider failure (stop
    /// reason `error`, not quota park) settled after it; the rehydrating
    /// driver adopts the failure as the goal's terminal state.
    #[must_use]
    pub fn stale_active_goal_failure(&self) -> Option<String> {
        let branch: Vec<FileEntry> = self.active_branch_entries().into_iter().cloned().collect();
        crate::goals::stale_active_goal_failure(&branch)
    }

    pub fn has_non_bootstrap_entries(&self) -> bool {
        self.window
            .as_ref()
            .is_some_and(super::window::WindowedSessionStore::has_non_bootstrap_entries)
            || self.file_entries.iter().any(|entry| {
                !matches!(
                    entry,
                    FileEntry::Header { .. }
                        | FileEntry::ModelChange { .. }
                        | FileEntry::ThinkingLevelChange { .. }
                        | FileEntry::ServiceTierChange { .. }
                )
            })
    }

    pub fn refinement_history(&self) -> Vec<crate::refinement::RefinementResult> {
        let mut history = self.window.as_ref().map_or_else(Vec::new, |window| {
            let entries: Vec<FileEntry> = window
                .metadata_entries()
                .iter()
                .filter_map(|line| serde_json::from_str(line).ok())
                .collect();
            crate::session_engine::refine::session_refinement_history(&entries)
        });
        history.extend(crate::session_engine::refine::session_refinement_history(
            &self.file_entries,
        ));
        history
    }

    #[cfg(test)]
    #[must_use]
    pub fn is_full_history(&self) -> bool {
        self.window.is_none()
    }

    /// Hydrate before historical reads or mutation. Loading uses a blocking
    /// worker; the selected leaf is retained and disk appends are preserved.
    ///
    /// # Errors
    ///
    /// Error when the window's full-history hydration fails; a windowless
    /// manager is already hydrated.
    pub async fn ensure_full_history(&mut self) -> anyhow::Result<()> {
        let Some(window) = self.window.as_mut() else {
            return Ok(());
        };
        window.ensure_full_history().await?;
        let mut entries = window.entries().to_vec();
        let loaded_ids: std::collections::HashSet<String> = entries
            .iter()
            .filter_map(|entry| entry.id().map(str::to_owned))
            .collect();
        entries.extend(
            self.file_entries
                .iter()
                .filter(|entry| entry.id().is_some_and(|id| !loaded_ids.contains(id)))
                .cloned(),
        );
        let leaf = self.leaf_id.clone();
        self.refresh_has_assistant_entry(&entries);
        self.file_entries = entries;
        self.build_index();
        self.leaf_id = leaf;
        self.window = None;
        Ok(())
    }
    /// Session artifact directory (`dirname(sessionDir)/session-artifacts/<id>`);
    /// only persisted sessions have one.
    #[must_use]
    pub fn get_session_artifact_dir(&self) -> Option<std::path::PathBuf> {
        self.persist
            .then(|| {
                self.session_dir
                    .parent()
                    .map(|root| root.join("session-artifacts"))
            })
            .flatten()
            .map(|root| root.join(&self.session_id))
    }

    #[must_use]
    pub fn get_cwd(&self) -> &Path {
        &self.cwd
    }

    #[must_use]
    pub fn get_session_dir(&self) -> &Path {
        &self.session_dir
    }

    #[must_use]
    pub fn get_session_id(&self) -> &str {
        &self.session_id
    }

    #[must_use]
    pub fn get_session_file(&self) -> Option<&Path> {
        self.session_file.as_deref()
    }

    /// Entries excluding the session header.
    ///
    /// # Panics
    ///
    /// Asserts that the manager holds no windowed store: hydrate the full session history first.
    #[must_use]
    pub fn get_entries(&self) -> Vec<FileEntry> {
        assert!(
            self.window.is_none(),
            "hydrate full session history before this operation"
        );
        self.file_entries
            .iter()
            .filter(|entry| !matches!(entry, FileEntry::Header { .. }))
            .cloned()
            .collect()
    }

    /// All entries including the header (whole-file views).
    ///
    /// # Panics
    ///
    /// Asserts that the manager holds no windowed store: hydrate the full session history first.
    #[must_use]
    pub fn get_all_entries(&self) -> &[FileEntry] {
        assert!(
            self.window.is_none(),
            "hydrate full session history before this operation"
        );
        &self.file_entries
    }

    /// The persisted late `agent_message.send` receipts on the active
    /// branch, oldest first: an engine build patches them onto the rebuilt
    /// `python_repl` tool results (TS `_restoreLateIpythonSentAgentMessages`).
    #[must_use]
    pub fn late_sent_agent_messages(
        &self,
    ) -> Vec<crate::session_engine::late_sent_messages::PersistedSentAgentMessage> {
        crate::session_engine::late_sent_messages::scan_sent_agent_message_entries(
            self.active_branch_entries(),
        )
    }

    #[must_use]
    pub fn get_leaf_id(&self) -> Option<&str> {
        self.leaf_id.as_deref()
    }

    #[must_use]
    pub fn get_header(&self) -> Option<&SessionHeader> {
        self.file_entries.iter().find_map(|entry| match entry {
            FileEntry::Header { header } => Some(header),
            _ => None,
        })
    }

    #[must_use]
    pub fn get_session_name(&self) -> Option<String> {
        if let Some(window) = &self.window {
            return self
                .file_entries
                .iter()
                .rev()
                .find_map(|entry| match entry {
                    FileEntry::SessionInfo { payload, .. } => Some(payload.name.clone()),
                    _ => None,
                })
                .unwrap_or_else(|| {
                    window
                        .metadata_entries()
                        .iter()
                        .rev()
                        .find_map(|raw| match serde_json::from_str::<FileEntry>(raw).ok()? {
                            FileEntry::SessionInfo { payload, .. } => Some(payload.name),
                            _ => None,
                        })
                        .flatten()
                });
        }
        self.file_entries
            .iter()
            .rev()
            .find_map(|entry| match entry {
                FileEntry::SessionInfo { payload, .. } => Some(payload.name.clone()),
                _ => None,
            })
            .flatten()
    }
    /// The session tree (branch children + label state) over current entries.
    ///
    /// # Panics
    ///
    /// Asserts that the manager holds no windowed store: hydrate the full session history first.
    #[must_use]
    pub fn get_tree(&self) -> SessionTree {
        assert!(
            self.window.is_none(),
            "hydrate full session history before this operation"
        );
        SessionTree::build(&self.file_entries)
    }
    /// Look up an entry by id (file position index).
    ///
    /// # Panics
    ///
    /// Asserts that the manager holds no windowed store: hydrate the full session history first.
    #[must_use]
    pub fn get_entry_by_id(&self, id: &str) -> Option<&FileEntry> {
        assert!(
            self.window.is_none(),
            "hydrate full session history before this operation"
        );
        self.by_id.get(id).map(|&index| &self.file_entries[index])
    }

    /// The active label for a target entry id.
    ///
    /// # Panics
    ///
    /// Asserts that the manager holds no windowed store: hydrate the full session history first.
    #[must_use]
    pub fn get_label(&self, target_id: &str) -> Option<String> {
        assert!(
            self.window.is_none(),
            "hydrate full session history before this operation"
        );
        self.labels_by_id.get(target_id).cloned()
    }

    /// The timestamp of the label entry that set the target's active label.
    ///
    /// # Panics
    ///
    /// Asserts that the manager holds no windowed store: hydrate the full session history first.
    #[must_use]
    pub fn get_label_timestamp(&self, target_id: &str) -> Option<String> {
        assert!(
            self.window.is_none(),
            "hydrate full session history before this operation"
        );
        self.label_timestamps_by_id.get(target_id).cloned()
    }
}

/// The refine prompt's tail-cap ([`crate::refinement::executor::planner_request`]
/// serializes `80_000` chars; the review path serializes `40_000`); this budget
/// leaves generous headroom for the tail trim to find its cap-length window.
const REFINE_MESSAGE_TAIL_CHAR_CAP: usize = 160_000;

/// Produce `RefineTranscriptParts` from retained rows (the fast arm's shape):
/// the caller gates this path on `retained_serves` or an absent on-disk source.
fn build_parts_from_retained(retained: &[FileEntry]) -> RefineTranscriptParts {
    RefineTranscriptParts {
        messages: retained
            .iter()
            .filter_map(|entry| match entry {
                FileEntry::Message { message, .. } => Some(message.clone()),
                _ => None,
            })
            .collect(),
        refinement_history: crate::session_engine::refine::session_refinement_history(retained),
    }
}

/// Merge the file's tail message rows and refinement audit rows with the
/// post-adoption appends that live only in memory (persisted or not).
/// File rows lead in file order; the appends-since-adoption rows whose
/// ids did not already appear on disk follow, in append order. Only the
/// window's own append buffer (entries made after `adopt_window`) is a
/// safe merge source: older retained rows either already live inside the
/// file tail we read or sit before it, so re-appending them here would
/// corrupt transcript order (the tail reader cannot see past its char
/// cap, so their absence from the seen-id set is not evidence they were
/// unpersisted).
fn merge_refine_transcript_parts(
    file_messages: Vec<FileEntry>,
    file_refinement_entries: Vec<FileEntry>,
    appends_since_adoption: &[FileEntry],
) -> RefineTranscriptParts {
    let mut seen_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    for entry in file_messages.iter().chain(file_refinement_entries.iter()) {
        if let Some(id) = entry.id() {
            seen_ids.insert(id.to_owned());
        }
    }
    let mut messages: Vec<pa_types::session::AgentMessage> = file_messages
        .into_iter()
        .filter_map(|entry| match entry {
            FileEntry::Message { message, .. } => Some(message),
            _ => None,
        })
        .collect();
    let mut refinement_entries = file_refinement_entries;
    for entry in appends_since_adoption {
        let Some(id) = entry.id() else { continue };
        if seen_ids.contains(id) {
            continue;
        }
        match entry {
            FileEntry::Message { message, .. } => messages.push(message.clone()),
            FileEntry::Custom { payload, base }
                if payload.custom_type
                    == crate::session_engine::refine::REFINEMENT_AUDIT_CUSTOM_TYPE =>
            {
                refinement_entries.push(FileEntry::Custom {
                    payload: payload.clone(),
                    base: base.clone(),
                });
            }
            _ => {}
        }
    }
    let refinement_history =
        crate::session_engine::refine::session_refinement_history(&refinement_entries);
    RefineTranscriptParts {
        messages,
        refinement_history,
    }
}

/// The no-file arm of the slow path (e.g., an in-memory session without
/// an on-disk JSONL): there is nothing to tail-scan, so the appends-since-
/// adoption buffer is the whole slow-arm answer.
fn build_parts_from_appends(appends: &[FileEntry]) -> RefineTranscriptParts {
    RefineTranscriptParts {
        messages: appends
            .iter()
            .filter_map(|entry| match entry {
                FileEntry::Message { message, .. } => Some(message.clone()),
                _ => None,
            })
            .collect(),
        refinement_history: crate::session_engine::refine::session_refinement_history(appends),
    }
}

/// The scan window used to classify a JSONL line as a `message` entry.
/// The writer always emits `type` first (see
/// `session_store::write::session_header_line`), so the canonical prefix
/// hits inside this probe; any legitimate reordering by an external
/// writer still has its `"type": "message"` tag near the line's head.
const LINE_TYPE_PROBE_BYTES: usize = 256;

/// Reverse-read the JSONL and collect message rows (parsing only lines
/// that look like a `message` entry) until their aggregate serialized
/// text reaches `cap` characters. The retained tail trim in
/// [`crate::refinement::executor::conversation_text`] produces the final
/// planner-visible slice.
fn read_message_tail(path: &Path, cap: usize) -> std::io::Result<Vec<FileEntry>> {
    use std::io::{Seek, SeekFrom};

    let mut file = std::fs::File::open(path)?;
    let size = file.seek(SeekFrom::End(0))?;
    let mut reader = super::super::window::ReverseLines {
        file,
        position: size,
        pending: Vec::new(),
        line_start: 0,
        reads: super::super::window::WindowReadStats::default(),
    };
    let mut messages_newest_first: Vec<FileEntry> = Vec::new();
    let mut tool_call_indices: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    let mut tool_call_index: usize = 0;
    let mut accumulated_chars: usize = 0;
    while let Some(line) = reader.next()? {
        if !line_is_message_entry(&line) {
            continue;
        }
        let Ok(entry) = serde_json::from_slice::<FileEntry>(&line) else {
            continue;
        };
        if let FileEntry::Message { message, .. } = &entry {
            let mut parts: Vec<String> = Vec::new();
            crate::session_engine::compaction_utils::append_message_parts(
                message,
                &mut parts,
                &mut tool_call_indices,
                &mut tool_call_index,
            );
            for part in &parts {
                accumulated_chars = accumulated_chars.saturating_add(part.chars().count());
            }
            if !parts.is_empty() {
                // "\n\n" separator between produced parts.
                accumulated_chars =
                    accumulated_chars.saturating_add(parts.len().saturating_sub(1) * 2);
                // The inter-message separator for the next-newer message.
                if !messages_newest_first.is_empty() {
                    accumulated_chars = accumulated_chars.saturating_add(2);
                }
            }
            messages_newest_first.push(entry);
            if accumulated_chars >= cap {
                break;
            }
        }
    }
    messages_newest_first.reverse();
    Ok(messages_newest_first)
}

/// Streaming chunk scan for the refinement audit custom rows
/// ([`crate::session_engine::refine::REFINEMENT_AUDIT_CUSTOM_TYPE`]).
/// 256 KiB chunks are read raw and searched for the custom-type tag via
/// `str::contains` (which, for valid UTF-8, runs stdlib's SIMD Two-Way
/// search); only when a chunk matches is the enclosing JSONL line
/// extracted and parsed. The chunk carries any trailing partial line
/// into the next read so a hit straddling a chunk boundary is still
/// extractable, bounded so a stream without newlines cannot grow the
/// buffer without bound. The order preserves the file's append order,
/// like a full JSONL parse would.
fn read_refinement_entries(path: &Path) -> std::io::Result<Vec<FileEntry>> {
    use std::io::Read;

    const CHUNK_BYTES: usize = 256 * 1024;
    // The straddle slack: the longest JSONL line we expect to extract
    // when a needle hit sits across a chunk boundary. The refinement
    // planner's payload is bounded (summary + rationale + applied-edit
    // snapshots), so a megabyte of slack around the needle is far more
    // than enough; `extract_line_around` refuses to return a line
    // whose edges are not both visible yet, so no unbounded growth.
    const STRADDLE_SLACK: usize = 1024 * 1024;

    let needle = crate::session_engine::refine::REFINEMENT_AUDIT_CUSTOM_TYPE;
    let needle_bytes = needle.as_bytes();
    let mut file = std::fs::File::open(path)?;
    let mut entries: Vec<FileEntry> = Vec::new();
    let mut buffer: Vec<u8> = Vec::with_capacity(CHUNK_BYTES);

    loop {
        let fill_from = buffer.len();
        buffer.resize(fill_from + CHUNK_BYTES, 0);
        let read = file.read(&mut buffer[fill_from..])?;
        buffer.truncate(fill_from + read);
        if buffer.is_empty() {
            break;
        }
        let scan_until = buffer.len();
        let (valid_prefix, invalid_from) = match std::str::from_utf8(&buffer[..scan_until]) {
            Ok(text) => (text, scan_until),
            Err(error) => {
                let valid_up_to = error.valid_up_to();
                // SAFETY: `from_utf8` certifies the prefix as valid UTF-8.
                let text = unsafe { std::str::from_utf8_unchecked(&buffer[..valid_up_to]) };
                (text, valid_up_to)
            }
        };
        if valid_prefix.contains(needle) {
            let mut search_from = 0;
            while let Some(relative) = valid_prefix[search_from..].find(needle) {
                let hit = search_from + relative;
                if let Some(line_bytes) = extract_line_around(&buffer, hit, needle_bytes.len()) {
                    if let Ok(entry) = serde_json::from_slice::<FileEntry>(line_bytes) {
                        if let FileEntry::Custom { payload, .. } = &entry {
                            if payload.custom_type == needle {
                                entries.push(entry);
                            }
                        }
                    }
                }
                search_from = hit + needle_bytes.len();
            }
        }
        if read == 0 {
            break;
        }
        // Carry the trailing partial line (plus any unused UTF-8 tail)
        // into the next chunk so a line straddling the chunk boundary is
        // still extractable; the slack cap forces forward progress on a
        // pathological no-newline stream.
        let last_newline = buffer[..invalid_from]
            .iter()
            .rposition(|byte| *byte == b'\n')
            .map_or(0, |index| index + 1);
        let drop_until = last_newline.max(invalid_from.saturating_sub(STRADDLE_SLACK));
        if drop_until > 0 {
            buffer.drain(..drop_until);
        }
    }
    Ok(entries)
}

/// Extract the complete JSONL line containing the byte range
/// `[hit, hit + needle_len)` from `buffer`; returns `None` when the
/// line's trailing edge is not yet visible (the next chunk read will
/// bring it in). Leading edges are always present: a hit before the
/// buffer's first newline sits in the first line, which starts at
/// byte 0.
fn extract_line_around(buffer: &[u8], hit: usize, needle_len: usize) -> Option<&[u8]> {
    let line_start = buffer[..hit]
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(0, |index| index + 1);
    let hit_end = hit + needle_len;
    let relative_end = buffer[hit_end..].iter().position(|byte| *byte == b'\n')?;
    let line_end = hit_end + relative_end;
    Some(
        buffer[line_start..line_end]
            .strip_suffix(b"\r")
            .unwrap_or(&buffer[line_start..line_end]),
    )
}

/// Whether a JSONL line declares the `message` entry type. The
/// canonical writer emits `"type":"message"` as the first field, so the
/// byte prefix almost always settles the question; externally produced
/// lines with reordered or spaced fields still hit the `str::contains`
/// probe within the first 256 bytes.
fn line_is_message_entry(line: &[u8]) -> bool {
    if line.starts_with(b"{\"type\":\"message\"") {
        return true;
    }
    let probe_len = line.len().min(LINE_TYPE_PROBE_BYTES);
    match std::str::from_utf8(&line[..probe_len]) {
        Ok(text) => text.contains("\"type\":\"message\"") || text.contains("\"type\": \"message\""),
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pa_types::ai::{UserContent, UserMessage};
    use pa_types::session::{AgentMessage, CustomEntry, EntryBase, FileEntry};

    fn user_entry(id: &str, text: &str) -> FileEntry {
        FileEntry::Message {
            message: AgentMessage::User(UserMessage {
                content: UserContent::Text(text.to_string()),
                timestamp: 0,
                rest: serde_json::Map::default(),
            }),
            base: EntryBase {
                id: Some(id.to_string()),
                parent_id: None,
                timestamp: Some("1970-01-01T00:00:00.000Z".to_string()),
                rest: serde_json::Map::default(),
            },
        }
    }

    fn refinement_entry(id: &str) -> FileEntry {
        FileEntry::Custom {
            payload: CustomEntry {
                custom_type: crate::session_engine::refine::REFINEMENT_AUDIT_CUSTOM_TYPE
                    .to_string(),
                data: Some(serde_json::json!({
                    "id": id,
                    "summary": "summary",
                    "rationale": "rationale",
                    "expectedOutcome": "outcome",
                    "appliedEdits": [],
                    "harnessStatePath": "/tmp/harness",
                })),
            },
            base: EntryBase {
                id: Some(id.to_string()),
                parent_id: None,
                timestamp: Some("1970-01-01T00:00:00.000Z".to_string()),
                rest: serde_json::Map::default(),
            },
        }
    }

    #[test]
    fn merge_appends_only_unseen_rows_after_the_file_tail() {
        // The scenario the parent-review spotted: the file tail reader
        // only captured the newest two file messages (m3, m4), so m1 and
        // m2 are on disk but NOT in `seen_ids`. The merge must NOT
        // append m1/m2 again: only the appends-since-adoption buffer
        // feeds the merge, and its unseen ids (u1) land at the end.
        let file_tail = vec![user_entry("m3", "three"), user_entry("m4", "four")];
        let file_refinements: Vec<FileEntry> = Vec::new();
        let appends = vec![
            // m3 was persisted post-adoption and already rides in the
            // file tail; dedup by id drops it.
            user_entry("m3", "three"),
            user_entry("u1", "unpersisted"),
        ];
        let parts = merge_refine_transcript_parts(file_tail, file_refinements, &appends);
        let texts: Vec<String> = parts
            .messages
            .iter()
            .filter_map(|message| match message {
                AgentMessage::User(user) => match &user.content {
                    UserContent::Text(text) => Some(text.clone()),
                    UserContent::Blocks(_) => None,
                },
                _ => None,
            })
            .collect();
        assert_eq!(texts, vec!["three", "four", "unpersisted"]);
    }

    #[test]
    fn merge_collects_refinement_audit_rows_from_disk_and_appends() {
        let file_tail: Vec<FileEntry> = Vec::new();
        let file_refinements = vec![refinement_entry("r1"), refinement_entry("r2")];
        // A post-adoption refinement that has not yet been written to
        // disk, plus a duplicate that already rode in from the file scan.
        let appends = vec![refinement_entry("r2"), refinement_entry("r3")];
        let parts = merge_refine_transcript_parts(file_tail, file_refinements, &appends);
        let ids: Vec<String> = parts
            .refinement_history
            .iter()
            .map(|result| result.id.clone())
            .collect();
        assert_eq!(ids, vec!["r1", "r2", "r3"]);
    }

    #[test]
    fn line_is_message_entry_accepts_canonical_and_spaced_tags() {
        assert!(line_is_message_entry(
            b"{\"type\":\"message\",\"id\":\"a\"}"
        ));
        assert!(line_is_message_entry(
            b"{\"id\":\"a\",\"type\": \"message\"}"
        ));
        assert!(!line_is_message_entry(b"{\"type\":\"custom\"}"));
        assert!(!line_is_message_entry(b"not json"));
    }

    #[test]
    fn extract_line_around_returns_none_before_trailing_newline_is_seen() {
        let buffer = b"{\"type\":\"custom\",\"customType\":\"prime-agent.refinement\"";
        let hit = buffer
            .windows(b"prime-agent.refinement".len())
            .position(|window| window == b"prime-agent.refinement")
            .unwrap();
        assert!(extract_line_around(buffer, hit, b"prime-agent.refinement".len()).is_none());
    }

    #[test]
    fn extract_line_around_returns_the_enclosing_line() {
        let body = b"older-row\n{\"type\":\"custom\",\"customType\":\"prime-agent.refinement\",\"id\":\"r1\"}\nnewer-row\n";
        let needle = b"prime-agent.refinement";
        let hit = body
            .windows(needle.len())
            .position(|window| window == needle)
            .unwrap();
        let line = extract_line_around(body, hit, needle.len()).unwrap();
        let text = std::str::from_utf8(line).unwrap();
        assert!(text.starts_with("{\"type\":\"custom\""));
        assert!(text.ends_with("\"id\":\"r1\"}"));
    }
}
