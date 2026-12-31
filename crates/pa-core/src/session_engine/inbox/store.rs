use std::collections::BTreeMap;
use std::fs::File;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use super::types::{
    InboxMessage, InboxNotice, InboxReadFilter, InboxReadHook, INBOX_JOURNAL_FILE,
    INBOX_PERSISTENCE_ERROR_CLAUSE, MAX_INBOX_BYTES, MAX_INBOX_ITEMS,
};

/// The journal size below which removals never compact it. Above it, a
/// removal compacts once the file has doubled since the last compaction,
/// so the file stays within twice the live set (or this floor) and each
/// rewrite is paid for by the appends before it.
pub(super) const JOURNAL_COMPACT_MIN_BYTES: u64 = 1024 * 1024;

/// The number in an `inbox-<n>` message id.
fn id_number(id: &str) -> Option<u64> {
    id.strip_prefix("inbox-")?.parse().ok()
}

/// The open journal: one append handle kept across records, the file's
/// length, and the length at which the next removal compacts it.
#[derive(Debug)]
pub(super) struct Journal {
    path: PathBuf,
    /// `None` until the first append and after a failed write or a
    /// compaction (the next append reopens it).
    file: Option<File>,
    len: u64,
    compact_at: u64,
}

impl Journal {
    pub(super) fn new(path: PathBuf) -> Self {
        Self {
            path,
            file: None,
            len: 0,
            compact_at: JOURNAL_COMPACT_MIN_BYTES,
        }
    }

    /// Append one record line. A failed write truncates its partial
    /// bytes and drops the handle; the reopen writes a missing line
    /// boundary first, so a fragment the truncate could not remove stays
    /// its own (skipped) line instead of swallowing the next record.
    fn append(&mut self, line: &[u8]) -> std::io::Result<()> {
        let file = if let Some(file) = &mut self.file {
            file
        } else {
            let (file, len) = open_for_append(&self.path)?;
            self.len = len;
            self.file.insert(file)
        };
        if let Err(error) = file.write_all(line) {
            let _ = file.set_len(self.len);
            self.file = None;
            return Err(error);
        }
        self.len += line.len() as u64;
        Ok(())
    }
}

/// Open the journal for appending and end it on a line boundary.
fn open_for_append(path: &Path) -> std::io::Result<(File, u64)> {
    use std::io::{Read as _, Seek as _};
    let mut options = std::fs::OpenOptions::new();
    options.create(true).read(true).append(true);
    crate::platform::perms::set_private_mode(&mut options);
    let mut file = options.open(path)?;
    let mut len = file.metadata()?.len();
    if len > 0 {
        let mut last = [0u8; 1];
        file.seek(std::io::SeekFrom::End(-1))?;
        file.read_exact(&mut last)?;
        if last[0] != b'\n' {
            file.write_all(b"\n")?;
            len += 1;
        }
    }
    Ok((file, len))
}

#[derive(Debug, Default)]
pub(super) struct InboxState {
    /// The waiting messages by id number (ids are issued in arrival
    /// order, so this is arrival order too).
    pub(super) messages: BTreeMap<u64, InboxMessage>,
    /// The waiting count per class, kept with `messages`.
    pub(super) classes: BTreeMap<String, u64>,
    pub(super) next_id: u64,
    /// `None` for an in-memory store and for a journal that could not be
    /// read (nothing may write over records the store never saw).
    pub(super) journal: Option<Journal>,
    /// The journal's degradation, surfaced in the notice text (the
    /// [`INBOX_PERSISTENCE_ERROR_CLAUSE`] rides it): a failed append sets
    /// it and only a full rewrite that re-persists the pending set clears
    /// it (an unreadable journal never rewrites, so its instance keeps
    /// the slot).
    pub(super) persistence_error: Option<String>,
}

impl InboxState {
    fn insert(&mut self, message: InboxMessage) {
        if let Some(number) = id_number(&message.id) {
            *self.classes.entry(message.class.clone()).or_default() += 1;
            self.messages.insert(number, message);
        }
    }

    fn remove(&mut self, id: &str) -> Option<InboxMessage> {
        let message = self.messages.remove(&id_number(id)?)?;
        self.uncount(&message.class);
        Some(message)
    }

    fn uncount(&mut self, class: &str) {
        if let Some(count) = self.classes.get_mut(class) {
            *count -= 1;
            if *count == 0 {
                self.classes.remove(class);
            }
        }
    }

    /// Journal one record. Failures degrade durability only: the
    /// in-process surface stays truthful, and the error slot names the
    /// degradation in the notices until a full rewrite re-persists the
    /// pending set. A successful append never clears it: the journal is
    /// append-only, so a later write does not persist the records whose
    /// appends failed.
    fn append(&mut self, record: &InboxRecord) {
        let Some(journal) = &mut self.journal else {
            return;
        };
        let mut line = serde_json::to_vec(record).unwrap_or_default();
        line.push(b'\n');
        if let Err(error) = journal.append(&line) {
            eprintln!(
                "pa-daemon: inbox journal append failed ({}): {error}",
                journal.path.display()
            );
            self.persistence_error = Some(format!("{}: {error}", journal.path.display()));
        }
    }

    /// Rewrite the journal to the id counter and the pending messages
    /// (at open, and when removals let the file outgrow the live set),
    /// so drained history does not accumulate and the counter never
    /// resets to zero on a drained restart.
    pub(super) fn compact(&mut self) {
        let Some(journal) = &mut self.journal else {
            return;
        };
        let mut lines = String::new();
        let counter = InboxRecord::Counter {
            next_id: self.next_id,
        };
        lines.push_str(&serde_json::to_string(&counter).unwrap_or_default());
        lines.push('\n');
        for message in self.messages.values() {
            let record = InboxRecord::Message(message.clone());
            lines.push_str(&serde_json::to_string(&record).unwrap_or_default());
            lines.push('\n');
        }
        // The rewrite replaces every pending record: it must be durable
        // before the rename can drop the old file on a crash, so this
        // call site opts into the atomic write's pre-rename fsync and
        // the post-rename directory sync. The append handle closes first:
        // Windows cannot rename over an open file, and a rename that
        // succeeds before a failed directory sync must not leave appends
        // going to the replaced file.
        journal.file = None;
        let rewrite = crate::settings::storage::atomic_write_with(
            &journal.path,
            &lines,
            crate::settings::storage::AtomicWriteOptions { fsync: true },
        );
        match rewrite {
            Ok(()) => {
                journal.len = lines.len() as u64;
                journal.compact_at = JOURNAL_COMPACT_MIN_BYTES.max(2 * journal.len);
                // The rewrite re-persisted every pending message: the
                // degradation epoch is over (the only append-only-safe
                // clear).
                self.persistence_error = None;
            }
            Err(error) => {
                eprintln!(
                    "pa-daemon: inbox journal compaction failed ({}): {error}",
                    journal.path.display()
                );
                self.persistence_error = Some(format!("{}: {error}", journal.path.display()));
            }
        }
    }
}

/// The per-session inbox store: the in-memory waiting messages plus the
/// durable journal under the session dir. Every push and removal
/// appends one journal record, and `open` replays the journal so a
/// daemon restart keeps unread messages.
pub struct SessionInbox {
    state: Mutex<InboxState>,
    /// The daemon's post-drain seam (set once at session build): every
    /// successful read runs it so the queued wake rows can retract or
    /// re-render over what is left.
    read_hook: Mutex<Option<InboxReadHook>>,
}

impl std::fmt::Debug for SessionInbox {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SessionInbox")
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

/// One journal record: a message arrival, the ids one removal took (a
/// read, a clear, a withdrawal), or the id counter's high-water mark
/// (compaction persists it so a drained restart never reuses a spent
/// id).
#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub(super) enum InboxRecord {
    Message(InboxMessage),
    /// The v0.10.6 betas journaled a targeted read as `read` with the
    /// same shape.
    #[serde(alias = "read")]
    Removed {
        ids: Vec<String>,
    },
    #[serde(rename_all = "camelCase")]
    Counter {
        next_id: u64,
    },
    /// Written by the v0.10.6 betas (a full drain); replayed only.
    Drained,
    /// Written by the v0.10.6 betas (one withdrawn id); replayed only.
    Withdrawn {
        id: String,
    },
}

impl SessionInbox {
    /// Open the inbox over one session dir: replay the journal and
    /// rewrite it compacted to the pending messages. A missing journal
    /// starts empty; a journal that cannot be read starts empty but stays
    /// untouched — and the instance stays memory-only, never appending,
    /// so nothing it does can obscure the records a later open reads;
    /// journal write failures degrade to in-process durability only.
    #[must_use]
    pub fn open(dir: Option<&Path>) -> Self {
        // The artifact dir may not exist yet on a fresh session; the
        // journal append creates the file but never the directory.
        if let Some(dir) = dir {
            let _ = std::fs::create_dir_all(dir);
        }
        let Some(path) = dir.map(|dir| dir.join(INBOX_JOURNAL_FILE)) else {
            return Self::in_memory();
        };
        match replay_journal(&path) {
            Some(mut state) => {
                state.journal = Some(Journal::new(path));
                state.compact();
                Self::with_state(state)
            }
            // Unreadable records are out of reach: a removal appended now
            // would erase them for a future readable replay, so the
            // memory-only instance detaches from the path entirely and
            // names the degradation from the first notice on.
            None => Self::with_state(InboxState {
                persistence_error: Some(format!("{}: unreadable", path.display())),
                ..InboxState::default()
            }),
        }
    }

    pub(super) fn with_state(state: InboxState) -> Self {
        Self {
            state: Mutex::new(state),
            read_hook: Mutex::new(None),
        }
    }

    pub(super) fn lock(&self) -> MutexGuard<'_, InboxState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The journal path this store writes (the reopen/reuse seam).
    #[must_use]
    pub fn journal_path(&self) -> Option<PathBuf> {
        self.lock()
            .journal
            .as_ref()
            .map(|journal| journal.path.clone())
    }

    /// Open the store for one session dir, REUSING the existing store
    /// when it already serves the same journal: a failed build can leave
    /// its published store writable while the next attempt reopens the
    /// same journal, and a fresh open's compaction would race those
    /// appends. A different journal (or none) opens fresh.
    #[must_use]
    pub fn open_or_reuse(
        existing: Option<&std::sync::Arc<SessionInbox>>,
        dir: Option<&Path>,
    ) -> std::sync::Arc<SessionInbox> {
        let wanted = dir.map(|dir| dir.join(INBOX_JOURNAL_FILE));
        if let (Some(existing), Some(wanted)) = (existing, wanted.as_deref()) {
            if existing.journal_path().as_deref() == Some(wanted) {
                return std::sync::Arc::clone(existing);
            }
        }
        std::sync::Arc::new(Self::open(dir))
    }

    /// Install the daemon's post-drain seam (the worker's wake-row
    /// refresh); the kernel's read handler runs it after every drain.
    pub fn set_read_hook(&self, hook: InboxReadHook) {
        *self
            .read_hook
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(hook);
    }

    /// The installed post-drain seam, when one is set.
    #[must_use]
    pub fn read_hook(&self) -> Option<InboxReadHook> {
        self.read_hook
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// The in-memory inbox (no journal).
    #[must_use]
    pub fn in_memory() -> Self {
        Self::with_state(InboxState::default())
    }

    /// The journal's last write failure, while the inbox is memory-only:
    /// the notice texts carry the [`INBOX_PERSISTENCE_ERROR_CLAUSE`]
    /// until a write succeeds again.
    #[must_use]
    pub fn persistence_error(&self) -> Option<String> {
        self.lock().persistence_error.clone()
    }

    /// One notice text with the degradation named while the journal's
    /// last write failed (the arrival, reminder, and withdrawal
    /// re-render sites share this decoration, so a re-rendered queued row
    /// never loses the clause its row was queued with).
    #[must_use]
    pub fn with_persistence_error_clause(&self, text: String) -> String {
        if self.persistence_error().is_some() {
            if let Some(prefix) = text.strip_suffix("</harness_notice>") {
                format!("{prefix} {INBOX_PERSISTENCE_ERROR_CLAUSE}</harness_notice>")
            } else {
                format!("{text} {INBOX_PERSISTENCE_ERROR_CLAUSE}")
            }
        } else {
            text
        }
    }

    fn stored_message_bytes(message: &InboxMessage) -> usize {
        message.text.len()
            + message.sender.as_deref().map_or(0, str::len)
            + serde_json::to_vec(&message.meta).map_or(0, |bytes| bytes.len())
    }

    fn notice_bytes(notice: &InboxNotice) -> usize {
        notice.text.len()
            + notice.sender.as_deref().map_or(0, str::len)
            + serde_json::to_vec(&notice.meta).map_or(0, |bytes| bytes.len())
    }

    /// Admit one notice into the inbox while enforcing hard per-session item
    /// and aggregate byte quotas.
    ///
    /// # Errors
    ///
    /// Returns a rejection error when the inbox already holds
    /// [`MAX_INBOX_ITEMS`] unread items or admitting this notice would exceed
    /// [`MAX_INBOX_BYTES`].
    pub fn try_push(
        &self,
        notice: InboxNotice,
        arrived_at_ms: u64,
    ) -> Result<InboxMessage, String> {
        let incoming_bytes = Self::notice_bytes(&notice);
        let mut state = self.lock();
        if state.messages.len() >= MAX_INBOX_ITEMS {
            return Err(format!(
                "Target session's inbox is full ({MAX_INBOX_ITEMS} unread items); retry after it reads its inbox"
            ));
        }
        let current_bytes: usize = state
            .messages
            .values()
            .map(Self::stored_message_bytes)
            .sum();
        if current_bytes.saturating_add(incoming_bytes) > MAX_INBOX_BYTES {
            return Err(format!(
                "Target session's inbox is full ({MAX_INBOX_BYTES}-byte limit); retry after it reads its inbox"
            ));
        }
        Ok(Self::push_locked(&mut state, notice, arrived_at_ms))
    }

    /// Append one message: durable journal first, then the store. The
    /// id is a fresh monotonic `inbox-<n>`.
    pub fn push(&self, notice: InboxNotice, arrived_at_ms: u64) -> InboxMessage {
        Self::push_locked(&mut self.lock(), notice, arrived_at_ms)
    }

    fn push_locked(
        state: &mut InboxState,
        notice: InboxNotice,
        arrived_at_ms: u64,
    ) -> InboxMessage {
        state.next_id += 1;
        let message = InboxMessage {
            id: format!("inbox-{}", state.next_id),
            class: notice.class.to_string(),
            arrived_at_ms,
            sender: notice.sender,
            text: notice.text,
            meta: notice.meta,
        };
        state.append(&InboxRecord::Message(message.clone()));
        state.insert(message.clone());
        message
    }

    /// Remove every waiting message the predicate matches and return
    /// them in arrival order: the one removal path (reads, clears, and
    /// withdrawals). The journal records the taken ids before the store
    /// drops them, so a crash between the two never resurrects a removed
    /// message; a removal that takes nothing writes nothing.
    pub fn remove_where(
        &self,
        mut matches: impl FnMut(&InboxMessage) -> bool,
    ) -> Vec<InboxMessage> {
        let mut state = self.lock();
        let ids = state
            .messages
            .values()
            .filter(|message| matches(message))
            .map(|message| message.id.clone())
            .collect::<Vec<_>>();
        if ids.is_empty() {
            return Vec::new();
        }
        state.append(&InboxRecord::Removed { ids: ids.clone() });
        let removed = ids.iter().filter_map(|id| state.remove(id)).collect();
        if state
            .journal
            .as_ref()
            .is_some_and(|journal| journal.len >= journal.compact_at)
        {
            state.compact();
        }
        removed
    }

    /// Read drains: the messages the filter matches (all of them for the
    /// default filter) return in arrival order and leave the store.
    pub fn read(&self, filter: &InboxReadFilter) -> Vec<InboxMessage> {
        self.remove_where(|message| filter.matches(message))
    }

    /// The waiting messages in arrival order: the wake-row refresh
    /// rebuilds an unknown recovered batch from them.
    #[must_use]
    pub fn waiting_messages(&self) -> Vec<InboxMessage> {
        self.lock().messages.values().cloned().collect()
    }

    /// The waiting message ids, one snapshot (a delivery trims its batch
    /// and counts the rest against the same set).
    #[must_use]
    pub fn waiting_ids(&self) -> std::collections::BTreeSet<String> {
        self.lock()
            .messages
            .values()
            .map(|message| message.id.clone())
            .collect()
    }

    /// Whether the message with this id is still waiting.
    #[must_use]
    pub fn is_waiting(&self, id: &str) -> bool {
        id_number(id).is_some_and(|number| self.lock().messages.contains_key(&number))
    }

    /// The waiting count.
    #[must_use]
    pub fn len(&self) -> usize {
        self.lock().messages.len()
    }

    /// Whether nothing is waiting.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The waiting count, its oldest arrival time, and the per-class
    /// breakdown.
    pub fn count(&self) -> (usize, Option<u64>, BTreeMap<String, u64>) {
        let state = self.lock();
        (
            state.messages.len(),
            state
                .messages
                .values()
                .next()
                .map(|message| message.arrived_at_ms),
            state.classes.clone(),
        )
    }
}

/// Replay one journal: apply every complete record in order. A torn
/// tail (a crash mid-append) degrades to the records that parse — the
/// compacted rewrite that follows drops the fragment. `None` for a
/// journal that cannot be read at all, so the open never compacts over
/// it.
fn replay_journal(journal: &Path) -> Option<InboxState> {
    let mut state = InboxState::default();
    let bytes = match std::fs::read(journal) {
        Ok(bytes) => bytes,
        // A missing journal starts fresh; the open's compaction
        // creates it.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Some(state),
        Err(error) => {
            eprintln!(
                "pa-daemon: inbox journal read failed ({}): {error}",
                journal.display()
            );
            return None;
        }
    };
    for line in bytes.split(|byte| *byte == b'\n') {
        let Ok(record) = serde_json::from_slice::<InboxRecord>(line.trim_ascii()) else {
            continue;
        };
        match record {
            InboxRecord::Message(message) => {
                if let Some(number) = id_number(&message.id) {
                    state.next_id = state.next_id.max(number);
                }
                state.insert(message);
            }
            InboxRecord::Removed { ids } => {
                for id in &ids {
                    state.remove(id);
                }
            }
            InboxRecord::Withdrawn { id } => {
                state.remove(&id);
            }
            InboxRecord::Drained => {
                state.messages.clear();
                state.classes.clear();
            }
            InboxRecord::Counter { next_id } => state.next_id = state.next_id.max(next_id),
        }
    }
    Some(state)
}
