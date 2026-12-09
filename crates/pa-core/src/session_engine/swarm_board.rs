//! The tree-scoped shared swarm board: one durable JSON file every session
//! of a tree — the root and each descendant, daemon worker or inline child
//! alike — resolves to the same path, so siblings and parent/child workers
//! coordinate without racing.
//!
//! Three bounded stores ride the one file: a capped post log (a keyed post
//! upserts in place with a fresh `seq`), expiring claims (one owner per
//! key, atomic under the exclusive file lock), and one vote per session
//! per proposal with tallies (capped voters per proposal, capped retained
//! proposals).
//! Every mutation runs under an exclusive OS advisory lock on a sidecar of
//! the board file and persists through
//! [`atomic_write_with`](crate::settings::storage::atomic_write_with), so
//! concurrent processes never lose updates; read paths take the same lock
//! but never write. The OS releases the lock on process death, so no
//! stale-lock reclamation exists to race a live holder.
//!
//! The board file lives at the ROOT session's artifact dir
//! (`<agent-dir>/session-artifacts/<root-session-id>/swarm-board.json`):
//! [`swarm_board_path`] walks a session file's `parentSession` chain (one
//! hop per depth-1-or-greater header; a depth-0 fork keeps its own board)
//! up to the tree's root
//! session and joins the board name onto its artifact dir — the same layout
//! rule `harness_digest::session_artifact_dir_for_log` applies.

use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::kernel::shared::{host_handler, HostRequestHandlers};
use crate::settings::storage::{atomic_write_with, AtomicWriteOptions};

/// The board file's name inside the root session's artifact dir.
pub const SWARM_BOARD_FILE_NAME: &str = "swarm-board.json";

/// Cap on retained posts: the log keeps the most recent posts, so a
/// long-lived tree cannot grow the board without bound.
pub const SWARM_BOARD_MAX_POSTS: usize = 2_000;

/// Upper bound for one `rlm.board.read` page.
pub const SWARM_BOARD_READ_LIMIT_MAX: usize = 500;

/// Cap on retained proposals: past it the least-recently-voted proposal is
/// evicted, so a long-lived tree cannot grow the vote store without bound.
pub const SWARM_BOARD_MAX_PROPOSALS: usize = 1_000;

/// Cap on distinct voters recorded for one proposal: a new voter past the
/// cap is refused with an explicit error (never a silently dropped vote).
pub const SWARM_BOARD_MAX_VOTERS_PER_PROPOSAL: usize = 256;

/// UTF-8 byte cap on one board string field (`topic`, `key`, `message`,
/// `note`, `rationale`, `choice`, `proposal_id`): a larger field is refused
/// with an explicit error, never silently truncated.
pub const SWARM_BOARD_MAX_FIELD_BYTES: usize = 16 * 1024;

/// Byte cap on one post's serialized `metadata` JSON.
pub const SWARM_BOARD_MAX_METADATA_BYTES: usize = 16 * 1024;

/// Nesting-depth cap accepted in one post's `metadata` JSON: deeper input
/// is refused before it is serialized or stored.
pub const SWARM_BOARD_MAX_METADATA_DEPTH: usize = 32;

/// Cap on simultaneously held (unexpired) claims: a new claim past the cap
/// is refused with an explicit error.
pub const SWARM_BOARD_MAX_CLAIMS: usize = 1_024;

/// Host-side ceiling on one claim's TTL in milliseconds (30 days), matching
/// the runtime's `board.py` client cap so a raw `rlm.host_request` cannot
/// mint a longer lease than the documented API allows.
pub const SWARM_BOARD_MAX_CLAIM_TTL_MS: i64 = 2_592_000_000;

/// Cap on the whole board file's size, checked before reading (a metadata
/// probe plus a bounded read, so a file that grows mid-read cannot exhaust
/// memory) and before writing. The legitimate worst case (the post cap
/// times the field caps) stays under it.
pub const SWARM_BOARD_MAX_FILE_BYTES: u64 = 128 * 1024 * 1024;

/// Refuse a string field above the UTF-8 byte cap (Rust `str` lengths are
/// bytes): the check rides every authoring operation, so no caller — the
/// host request surface included — can store an oversized field.
fn ensure_field_cap(request: &str, name: &str, value: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        value.len() <= SWARM_BOARD_MAX_FIELD_BYTES,
        "{request} {name} exceeds {SWARM_BOARD_MAX_FIELD_BYTES} UTF-8 bytes"
    );
    Ok(())
}

/// The nesting depth of a JSON value (scalars are 0).
fn json_depth(value: &Value) -> usize {
    match value {
        Value::Array(items) => items
            .iter()
            .map(json_depth)
            .max()
            .map_or(0, |depth| depth + 1),
        Value::Object(fields) => fields
            .values()
            .map(json_depth)
            .max()
            .map_or(0, |depth| depth + 1),
        _ => 0,
    }
}

/// Refuse `metadata` above the serialized-byte or nesting-depth caps.
fn ensure_metadata_cap(metadata: &Value) -> anyhow::Result<()> {
    let depth = json_depth(metadata);
    anyhow::ensure!(
        depth <= SWARM_BOARD_MAX_METADATA_DEPTH,
        "rlm.board.post metadata exceeds the nesting depth cap of {SWARM_BOARD_MAX_METADATA_DEPTH}"
    );
    let serialized = serde_json::to_string(metadata)
        .map_err(|error| anyhow::anyhow!("rlm.board.post metadata is not serializable: {error}"))?;
    anyhow::ensure!(
        serialized.len() <= SWARM_BOARD_MAX_METADATA_BYTES,
        "rlm.board.post metadata exceeds {SWARM_BOARD_MAX_METADATA_BYTES} serialized bytes"
    );
    Ok(())
}

/// Epoch milliseconds now (a zero clock degrades to 0, never panics).
fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as i64)
}

// The durable stores

/// One board post. A `key` provided on two posts in the same topic makes
/// the second an in-place update of the first: the row is rewritten with a
/// fresh `seq` and moved to the tail, so `since_seq` pollers observe the
/// revision.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct BoardPost {
    pub seq: u64,
    pub topic: String,
    pub author: String,
    pub author_session_id: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Value>,
    pub created_at_ms: i64,
}

/// One held claim: exclusive until `expires_at_ms`, renewable by the owning
/// session, releasable by no one else.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct BoardClaim {
    pub key: String,
    pub owner: String,
    pub owner_session_id: String,
    pub note: String,
    pub acquired_at_ms: i64,
    pub expires_at_ms: i64,
}

/// One session's vote on a proposal: a later vote by the same session
/// replaces it (idempotent update).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct BoardVote {
    pub voter: String,
    pub voter_session_id: String,
    pub choice: String,
    pub rationale: String,
    pub voted_at_ms: i64,
}

fn default_next_seq() -> u64 {
    1
}

/// The whole durable board state: one JSON document under the exclusive
/// lock. `next_seq` is the next post's monotonic sequence number (1 for a
/// fresh board); `latest_seq` answers report `next_seq - 1` so a reader can
/// poll with `since_seq` even after old posts were capped away.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct BoardStore {
    #[serde(default = "default_next_seq")]
    pub next_seq: u64,
    #[serde(default)]
    pub posts: Vec<BoardPost>,
    #[serde(default)]
    pub claims: BTreeMap<String, BoardClaim>,
    #[serde(default)]
    pub votes: BTreeMap<String, BTreeMap<String, BoardVote>>,
}

impl Default for BoardStore {
    fn default() -> Self {
        Self {
            next_seq: default_next_seq(),
            posts: Vec::new(),
            claims: BTreeMap::new(),
            votes: BTreeMap::new(),
        }
    }
}

impl BoardStore {
    /// Drop every claim whose lease expired at `now`. Called inside the
    /// exclusive lock before any claim decision, so an expired lease is
    /// free for a new owner to take.
    fn evict_expired_claims(&mut self, now: i64) {
        self.claims.retain(|_, claim| claim.expires_at_ms > now);
    }

    /// The last assigned sequence number (0 for a board with no posts).
    fn latest_seq(&self) -> u64 {
        self.next_seq.saturating_sub(1)
    }

    /// Make room for one new proposal under
    /// [`SWARM_BOARD_MAX_PROPOSALS`] by evicting the
    /// least-recently-voted proposals (a proposal's recency is its newest
    /// vote's `voted_at_ms`). Called only when a vote introduces a
    /// proposal the store does not carry yet, so an active proposal is
    /// never the one evicted.
    fn evict_overflow_proposals(&mut self) {
        while self.votes.len() >= SWARM_BOARD_MAX_PROPOSALS {
            let least_recent = self
                .votes
                .iter()
                .filter_map(|(id, voters)| {
                    voters
                        .values()
                        .map(|vote| vote.voted_at_ms)
                        .max()
                        .map(|voted_at| (voted_at, id.as_str()))
                })
                .min_by_key(|(voted_at, _)| *voted_at)
                .map(|(_, id)| id.to_string());
            let Some(least_recent) = least_recent else {
                break;
            };
            self.votes.remove(&least_recent);
        }
    }
}

/// The acting session every board operation records: its durable session id
/// and display name (the id stands in when no name is recorded).
#[derive(Debug, Clone)]
pub struct BoardAuthor {
    pub name: Option<String>,
    pub session_id: String,
}

impl BoardAuthor {
    fn label(&self) -> &str {
        self.name.as_deref().unwrap_or(&self.session_id)
    }

    /// A resolver that always answers this fixed author (tests and
    /// embeddings without a live session manager).
    #[must_use]
    pub fn fixed_resolver(self) -> BoardAuthorResolver {
        Arc::new(move || {
            let author = self.clone();
            Box::pin(async move { author })
        })
    }
}

/// Resolves the acting session's [`BoardAuthor`] per request, so a rename
/// that lands mid-session is recorded on every later board operation
/// instead of the name captured at wiring time.
pub type BoardAuthorResolver =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = BoardAuthor> + Send>> + Send + Sync>;

/// A resolver over the live session state: each authoring request (post,
/// claim, vote) reads the current session name, so `rlm.rename` is
/// reflected on later mutations. The durable session file's latest
/// `session_info` row is authoritative (a daemon worker's rename writes it
/// through the worker's own store, which a pathless engine manager never
/// sees; the row is found by a bounded backward tail scan, not a full-file
/// read); the manager's in-memory rows answer when the file carries no
/// name. The read-only requests never resolve the author at all.
#[must_use]
pub fn live_board_author(
    session: Arc<tokio::sync::Mutex<crate::session::manager::SessionManager>>,
    session_file: Option<PathBuf>,
    session_id: String,
) -> BoardAuthorResolver {
    Arc::new(move || {
        let session = Arc::clone(&session);
        let session_file = session_file.clone();
        let session_id = session_id.clone();
        Box::pin(async move {
            let durable = match session_file {
                Some(file) => tokio::task::spawn_blocking(move || {
                    crate::session::manager::read_latest_session_name(&file)
                })
                .await
                .ok()
                .flatten(),
                None => None,
            };
            let name = match durable {
                Some(name) => Some(name),
                None => session.lock().await.get_session_name(),
            };
            BoardAuthor { name, session_id }
        })
    })
}

// Path resolution

/// Lexically normalize a joined path: resolve `.` and `..` components
/// without touching the filesystem (the walk joins relative parent links
/// against session directories; the joined form must equal the absolute
/// target it resolves to).
fn normalize_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::ParentDir => {
                if matches!(
                    normalized.components().next_back(),
                    Some(std::path::Component::ParentDir)
                ) {
                    // Consecutive `..` stack: the second does not cancel
                    // the first.
                    normalized.push(component.as_os_str());
                } else if !normalized.pop() {
                    // Nothing to pop. A leading `..` on a genuinely
                    // relative path (nothing accumulated yet) stays. A
                    // non-empty path with no parent either ends at a
                    // filesystem root — `/`, `C:\`, or a rooted-no-drive
                    // path — where `..` is the root itself and drops, or
                    // is a bare Windows drive prefix (`C:` with no root
                    // separator), which is NOT a root: the `..` stays so a
                    // drive-relative parent link keeps climbing instead of
                    // silently pointing at the drive.
                    if normalized.as_os_str().is_empty()
                        || !matches!(
                            normalized.components().next_back(),
                            Some(std::path::Component::RootDir)
                        )
                    {
                        normalized.push(component.as_os_str());
                    }
                }
            }
            std::path::Component::CurDir => {}
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

/// The shared board file for one session tree: walk the session file's
/// `parentSession` chain — one hop per `rlmDepth >= 1` header, so a
/// forked depth-0 session keeps its own board — to the root session, then
/// join the board name onto its artifact dir. The walk is unbounded (a
/// valid tree of any depth resolves its true root) and a visited-set guard
/// terminates a malformed cycle. `None` when the session has no durable
/// file (an unpersisted session has no tree to share).
#[must_use]
pub fn swarm_board_path(session_file: Option<&Path>) -> Option<PathBuf> {
    let file = session_file?;
    let header = crate::session::manager::read_session_header(file);
    swarm_board_path_with_header(file, header)
}

/// [`swarm_board_path`] with a fallback header: the session file's own
/// header is read first, and the supplied in-memory one answers only when
/// the file's is not yet readable — a freshly created child wires its
/// kernel before its first flush, and the walk must still resolve the
/// tree's root, not a child-local board. (The file's header stays
/// authoritative: a pathless manager's in-memory header never overrides
/// the durable parent link a daemon worker's file carries.)
#[must_use]
pub fn swarm_board_path_with_header(
    session_file: &Path,
    header: Option<pa_types::session::SessionHeader>,
) -> Option<PathBuf> {
    let mut file = session_file.to_path_buf();
    let mut pending = header;
    let mut seen: HashSet<PathBuf> = HashSet::new();
    loop {
        if !seen.insert(file.clone()) {
            break;
        }
        let header = match crate::session::manager::read_session_header(&file) {
            Some(header) => {
                // The fallback header is only for the starting file: once
                // any file's own header reads, the in-memory one is
                // dropped so an unreadable LATER ancestor cannot rewind
                // the walk onto a stale parent link.
                pending = None;
                header
            }
            None => match pending.take() {
                Some(header) => header,
                None => break,
            },
        };
        let Some(parent) = header
            .parent_session
            .filter(|_| header.rlm_depth.unwrap_or(0) > 0)
        else {
            break;
        };
        // A relative parent link resolves against the current session
        // file's directory — never the process working directory — so the
        // walk lands on the same root regardless of where the process
        // runs.
        let parent = PathBuf::from(parent);
        file = if parent.is_absolute() {
            parent
        } else {
            match file.parent() {
                Some(dir) => normalize_path(&dir.join(parent)),
                None => parent,
            }
        };
    }
    super::harness_digest::session_artifact_dir_for_log(&file)
        .map(|dir| dir.join(SWARM_BOARD_FILE_NAME))
}

/// Ephemeral tree-scoped board path for `--no-session` trees (which have no
/// durable session file). Keyed by a sanitized tree id inside a dedicated temp
/// subdirectory so the board JSON, lock sidecar, and atomic write temp files
/// stay co-located and are created lazily on first `rlm.board.*` use.
#[must_use]
pub fn ephemeral_swarm_board_path(tree_id: &str) -> PathBuf {
    let safe_id: String = tree_id
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    let dir_name = if safe_id.is_empty() {
        "prime-agent-board-ephemeral".to_string()
    } else {
        format!("prime-agent-board-{safe_id}")
    };
    std::env::temp_dir()
        .join(dir_name)
        .join(SWARM_BOARD_FILE_NAME)
}

/// Resolve the tree's board path with `--no-session` ephemeral fallback:
/// 1. `explicit_board_path` (a shared ephemeral board inherited across a
///    `--no-session` tree) wins unconditionally.
/// 2. `session_file` walks the persisted ancestor chain via [`swarm_board_path_with_header`].
/// 3. `ephemeral_tree_id` falls back to [`ephemeral_swarm_board_path`] so
///    standalone `--no-session` sessions still have a working board.
#[must_use]
pub fn resolve_board_path_with_fallback(
    explicit_board_path: Option<PathBuf>,
    session_file: Option<&Path>,
    fallback_header: Option<pa_types::session::SessionHeader>,
    ephemeral_tree_id: Option<&str>,
) -> Option<PathBuf> {
    if let Some(explicit) = explicit_board_path {
        return Some(explicit);
    }
    if let Some(file) = session_file {
        return swarm_board_path_with_header(file, fallback_header);
    }
    ephemeral_tree_id
        .filter(|id| !id.trim().is_empty())
        .map(ephemeral_swarm_board_path)
}

// The locked file discipline

/// The board's exclusive cross-process lock: an OS advisory lock
/// ([`crate::platform::try_lock_exclusive`]) on a sidecar file, held by
/// the guard's open file description. The OS releases it when the fd
/// closes or the process dies, so there is no stale-lock reclamation
/// path at all — a slow holder can never lose its lock to a reclaimer,
/// and no reclaimer can ever delete a successor's lock.
struct BoardLock {
    /// The locked fd; the field's drop releases the OS lock with it.
    file: std::fs::File,
}

impl Drop for BoardLock {
    fn drop(&mut self) {
        // Closing the fd releases the lock; the explicit unlock keeps the
        // release visible in code.
        let _ = crate::platform::unlock_file(&self.file);
    }
}

/// The advisory-lock sidecar path for one board file.
fn board_lock_path(board: &Path) -> PathBuf {
    let mut path = board.as_os_str().to_os_string();
    path.push(".flock");
    PathBuf::from(path)
}

/// Load the board under a held lock: a missing file is a fresh board; a
/// malformed file is an explicit error, never a silent reset. The read is
/// bounded twice over — a metadata probe refuses an oversized file up
/// front, and the read itself is capped so a file that grows between the
/// two checks cannot exhaust memory.
fn load_board_capped(board: &Path, max_file_bytes: u64) -> anyhow::Result<BoardStore> {
    let file = match std::fs::File::open(board) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(BoardStore::default());
        }
        Err(error) => anyhow::bail!("read swarm board {}: {error}", board.display()),
    };
    let stat = file
        .metadata()
        .map_err(|error| anyhow::anyhow!("stat swarm board {}: {error}", board.display()))?;
    anyhow::ensure!(
        stat.len() <= max_file_bytes,
        "swarm board {} exceeds the size cap of {max_file_bytes} bytes",
        board.display()
    );
    let mut content = String::new();
    file.take(max_file_bytes.saturating_add(1))
        .read_to_string(&mut content)
        .map_err(|error| anyhow::anyhow!("read swarm board {}: {error}", board.display()))?;
    anyhow::ensure!(
        content.len() as u64 <= max_file_bytes,
        "swarm board {} exceeds the size cap of {max_file_bytes} bytes",
        board.display()
    );
    if content.trim().is_empty() {
        return Ok(BoardStore::default());
    }
    serde_json::from_str(&content)
        .map_err(|error| anyhow::anyhow!("read swarm board {}: {error}", board.display()))
}

/// Acquire the board's exclusive cross-process OS advisory lock. The
/// parent (the session's artifact dir) is created first, so the very
/// first request on a fresh root session — a read as much as a write —
/// never fails with `NotFound` on the missing directory.
fn lock_board(board: &Path) -> anyhow::Result<BoardLock> {
    if let Some(parent) = board.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let lock_path = board_lock_path(board);
    // The sidecar holds no content — the OS lock rides the open file
    // description — so an existing file is never truncated.
    let file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|error| {
            anyhow::anyhow!("open swarm board lock {}: {error}", lock_path.display())
        })?;
    // The blocking form: the request already runs on the blocking
    // executor, a holder only does one read plus an atomic rename, and
    // the OS releases the lock on process death — so waiting exactly as
    // long as the holder holds is both correct and simpler than a retry
    // budget (the same shape `agent_traces.rs` uses).
    crate::platform::lock_exclusive(&file)
        .map_err(|error| anyhow::anyhow!("lock swarm board {}: {error}", board.display()))?;
    Ok(BoardLock { file })
}

/// Run one mutation under the exclusive OS advisory lock and persist the
/// result. `flock` locks per open file description, so two opens in one
/// process contend exactly like two processes; the lock rides the guard's
/// open fd until it drops, and no reclamation path exists to strip a live
/// lock mid-operation.
fn update_board<T>(
    board: &Path,
    operation: impl FnOnce(&mut BoardStore, i64) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    update_board_capped(board, SWARM_BOARD_MAX_FILE_BYTES, operation)
}

fn update_board_capped<T>(
    board: &Path,
    max_file_bytes: u64,
    operation: impl FnOnce(&mut BoardStore, i64) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let _lock = lock_board(board)?;
    let now = now_ms();
    let mut store = load_board_capped(board, max_file_bytes)?;
    let result = operation(&mut store, now)?;
    let content = serde_json::to_string(&store)?;
    anyhow::ensure!(
        content.len() as u64 <= max_file_bytes,
        "swarm board {} would exceed the size cap of {max_file_bytes} bytes",
        board.display()
    );
    atomic_write_with(board, &content, AtomicWriteOptions::default())?;
    Ok(result)
}

/// Run one read under the exclusive lock without writing.
fn read_board<T>(
    board: &Path,
    operation: impl FnOnce(&BoardStore) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    read_board_capped(board, SWARM_BOARD_MAX_FILE_BYTES, operation)
}

fn read_board_capped<T>(
    board: &Path,
    max_file_bytes: u64,
    operation: impl FnOnce(&BoardStore) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let _lock = lock_board(board)?;
    let store = load_board_capped(board, max_file_bytes)?;
    operation(&store)
}

// The operations

/// Append a post (or update the keyed post in place) and answer the stored
/// post with whether it updated an existing row. A keyed update rewrites
/// the row with a fresh `seq` and moves it to the tail (the log stays
/// sorted by `seq`, and `since_seq` pollers observe the revision); an
/// omitted `metadata` preserves the stored row's metadata.
///
/// # Errors
///
/// Errors when the lock or the board file fails, or the topic or message is
/// empty.
pub fn board_post(
    board: &Path,
    author: &BoardAuthor,
    topic: &str,
    message: &str,
    key: Option<&str>,
    metadata: Option<Value>,
) -> anyhow::Result<Value> {
    anyhow::ensure!(
        !topic.trim().is_empty(),
        "rlm.board topic must not be empty"
    );
    anyhow::ensure!(
        !message.trim().is_empty(),
        "rlm.board message must not be empty"
    );
    ensure_field_cap("rlm.board.post", "topic", topic)?;
    ensure_field_cap("rlm.board.post", "message", message)?;
    if let Some(key) = key {
        ensure_field_cap("rlm.board.post", "key", key)?;
    }
    if let Some(metadata) = &metadata {
        ensure_metadata_cap(metadata)?;
    }
    update_board(board, move |store, now| {
        // The keyed upsert: the newest post with the same topic+key is
        // rewritten with a fresh seq and moved to the tail, so the log
        // stays sorted and pollers see the revision.
        let mut updated = None;
        if let Some(key) = key {
            if let Some(index) = store
                .posts
                .iter()
                .rposition(|post| post.topic == topic && post.key.as_deref() == Some(key))
            {
                let mut post = store.posts.remove(index);
                post.message = message.to_string();
                if let Some(metadata) = &metadata {
                    post.metadata = Some(metadata.clone());
                }
                post.author = author.label().to_string();
                post.author_session_id.clone_from(&author.session_id);
                post.created_at_ms = now;
                post.seq = store.next_seq;
                store.next_seq = store.next_seq.saturating_add(1);
                store.posts.push(post.clone());
                updated = Some(post);
            }
        }
        let was_updated = updated.is_some();
        let post = if let Some(post) = updated {
            post
        } else {
            let post = BoardPost {
                seq: store.next_seq,
                topic: topic.to_string(),
                author: author.label().to_string(),
                author_session_id: author.session_id.clone(),
                message: message.to_string(),
                key: key.map(str::to_string),
                metadata: metadata.clone(),
                created_at_ms: now,
            };
            store.next_seq = store.next_seq.saturating_add(1);
            store.posts.push(post.clone());
            post
        };
        // Cap the log: keep the newest posts.
        if store.posts.len() > SWARM_BOARD_MAX_POSTS {
            let overflow = store.posts.len() - SWARM_BOARD_MAX_POSTS;
            store.posts.drain(..overflow);
        }
        Ok(json!({ "post": post, "updated": was_updated }))
    })
}

/// Read one page of posts in `seq` order: `topic` filters, `since_seq` is
/// exclusive, `limit` bounds the page. Answers the posts and `latest_seq`.
/// `latest_seq` is the board-wide high-water mark, not the last post of
/// this page: when the page is full, continue from the last returned
/// post's `seq` until the remaining pages are drained, then poll for new
/// posts with `latest_seq` as the next `since_seq`.
///
/// # Errors
///
/// Errors when the lock or the board file fails or the limit is out of
/// bounds.
pub fn board_read(
    board: &Path,
    topic: Option<&str>,
    since_seq: u64,
    limit: usize,
) -> anyhow::Result<Value> {
    anyhow::ensure!(
        (1..=SWARM_BOARD_READ_LIMIT_MAX).contains(&limit),
        "rlm.board.read limit must be between 1 and {SWARM_BOARD_READ_LIMIT_MAX}"
    );
    if let Some(topic) = topic {
        ensure_field_cap("rlm.board.read", "topic", topic)?;
    }
    read_board(board, |store| {
        let posts: Vec<&BoardPost> = store
            .posts
            .iter()
            .filter(|post| post.seq > since_seq)
            .filter(|post| topic.is_none_or(|topic| post.topic == topic))
            .take(limit)
            .collect();
        Ok(json!({
            "posts": posts,
            "latest_seq": store.latest_seq(),
        }))
    })
}

/// Each authoring session's contribution count (its posts plus its votes)
/// in one board read: `rlm.collect` reads this once per call and
/// attributes each child by its durable session id. `None` when the board
/// file does not exist yet, and best-effort `None` on an unreadable board
/// (telemetry never fails the collect).
#[must_use]
pub fn board_contribution_counts(board: &Path) -> Option<std::collections::HashMap<String, u64>> {
    if !board.exists() {
        return None;
    }
    read_board(board, |store| {
        let mut counts: std::collections::HashMap<String, u64> = std::collections::HashMap::new();
        for post in &store.posts {
            *counts.entry(post.author_session_id.clone()).or_insert(0) += 1;
        }
        for voters in store.votes.values() {
            for vote in voters.values() {
                *counts.entry(vote.voter_session_id.clone()).or_insert(0) += 1;
            }
        }
        Ok(counts)
    })
    .ok()
}

/// Claim `key` atomically: acquire when free or expired, renew when the
/// caller already owns it, otherwise answer `acquired: false` with the
/// current owner's claim.
///
/// # Errors
///
/// Errors when the lock or the board file fails, the key is empty, or the
/// TTL is not positive.
pub fn board_claim(
    board: &Path,
    author: &BoardAuthor,
    key: &str,
    ttl_ms: i64,
    note: &str,
) -> anyhow::Result<Value> {
    anyhow::ensure!(
        !key.trim().is_empty(),
        "rlm.board claim key must not be empty"
    );
    anyhow::ensure!(ttl_ms > 0, "rlm.board claim ttl must be positive");
    anyhow::ensure!(
        ttl_ms <= SWARM_BOARD_MAX_CLAIM_TTL_MS,
        "rlm.board claim ttl must not exceed {SWARM_BOARD_MAX_CLAIM_TTL_MS} ms (30 days)"
    );
    ensure_field_cap("rlm.board.claim", "key", key)?;
    ensure_field_cap("rlm.board.claim", "note", note)?;
    update_board(board, |store, now| {
        store.evict_expired_claims(now);
        if !store.claims.contains_key(key) && store.claims.len() >= SWARM_BOARD_MAX_CLAIMS {
            anyhow::bail!(
                "rlm.board claim store is at its cap of {SWARM_BOARD_MAX_CLAIMS} live claims"
            );
        }
        let acquired = match store.claims.get(key) {
            Some(claim) if claim.owner_session_id != author.session_id => {
                return Ok(json!({ "acquired": false, "claim": claim.clone() }));
            }
            _ => true,
        };
        let claim = BoardClaim {
            key: key.to_string(),
            owner: author.label().to_string(),
            owner_session_id: author.session_id.clone(),
            note: note.to_string(),
            acquired_at_ms: now,
            expires_at_ms: now.saturating_add(ttl_ms),
        };
        store.claims.insert(key.to_string(), claim.clone());
        Ok(json!({ "acquired": acquired, "claim": claim }))
    })
}

/// Release `key`, but only when the caller's session owns the live claim:
/// another session's claim is never stolen or released.
///
/// # Errors
///
/// Errors when the lock or the board file fails or the key is empty.
pub fn board_release(board: &Path, owner_session_id: &str, key: &str) -> anyhow::Result<Value> {
    anyhow::ensure!(
        !key.trim().is_empty(),
        "rlm.board release key must not be empty"
    );
    ensure_field_cap("rlm.board.release", "key", key)?;
    update_board(board, |store, now| {
        store.evict_expired_claims(now);
        let released = matches!(
            store.claims.get(key),
            Some(claim) if claim.owner_session_id == owner_session_id
        );
        if released {
            store.claims.remove(key);
        }
        Ok(json!({ "released": released }))
    })
}

/// The live tally of one proposal: per-choice counts, the voter count, the
/// quorum verdict, and the leader (a unique top choice; `tied` reports a
/// split top).
#[must_use]
pub fn board_tally_snapshot(store: &BoardStore, proposal_id: &str, quorum: Option<usize>) -> Value {
    let votes = store.votes.get(proposal_id);
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    if let Some(votes) = votes {
        for vote in votes.values() {
            *counts.entry(vote.choice.as_str()).or_default() += 1;
        }
    }
    let total_voters = votes.map_or(0, BTreeMap::len);
    let leader = counts
        .iter()
        .max_by_key(|(choice, count)| (**count, *choice))
        .map(|(choice, _)| *choice);
    let tied = leader.is_some_and(|leader| {
        counts
            .get(leader)
            .is_some_and(|top| counts.values().filter(|count| *count == top).count() > 1)
    });
    json!({
        "proposal_id": proposal_id,
        "counts": counts,
        "total_voters": total_voters,
        "quorum": quorum,
        "quorum_met": quorum.is_some_and(|quorum| total_voters >= quorum),
        "leader": if tied { None } else { leader },
        "tied": tied,
        "votes": votes.map_or(Vec::new(), |votes| votes.values().cloned().collect::<Vec<_>>()),
    })
}

/// Record or update this session's vote on a proposal and answer the vote
/// with the live tally. The vote store stays bounded: at most
/// [`SWARM_BOARD_MAX_VOTERS_PER_PROPOSAL`] voters per proposal and at most
/// [`SWARM_BOARD_MAX_PROPOSALS`] retained proposals (the least-recently-voted
/// evicted first).
///
/// # Errors
///
/// Errors when the lock or the board file fails, the proposal id or choice
/// is empty, or the proposal is already at its voter cap.
pub fn board_vote(
    board: &Path,
    author: &BoardAuthor,
    proposal_id: &str,
    choice: &str,
    rationale: &str,
) -> anyhow::Result<Value> {
    anyhow::ensure!(
        !proposal_id.trim().is_empty(),
        "rlm.board vote proposal_id must not be empty"
    );
    anyhow::ensure!(
        !choice.trim().is_empty(),
        "rlm.board vote choice must not be empty"
    );
    ensure_field_cap("rlm.board.vote", "proposal_id", proposal_id)?;
    ensure_field_cap("rlm.board.vote", "choice", choice)?;
    ensure_field_cap("rlm.board.vote", "rationale", rationale)?;
    update_board(board, |store, now| {
        if !store.votes.contains_key(proposal_id) {
            // A new proposal: evict past the cap first, so the insert
            // cannot push the store beyond it.
            store.evict_overflow_proposals();
        }
        let voters = store.votes.entry(proposal_id.to_string()).or_default();
        if !voters.contains_key(&author.session_id)
            && voters.len() >= SWARM_BOARD_MAX_VOTERS_PER_PROPOSAL
        {
            anyhow::bail!(
                "rlm.board vote proposal \"{proposal_id}\" is at its voter cap                  ({SWARM_BOARD_MAX_VOTERS_PER_PROPOSAL})"
            );
        }
        let vote = BoardVote {
            voter: author.label().to_string(),
            voter_session_id: author.session_id.clone(),
            choice: choice.to_string(),
            rationale: rationale.to_string(),
            voted_at_ms: now,
        };
        voters.insert(author.session_id.clone(), vote.clone());
        Ok(json!({ "vote": vote, "tally": board_tally_snapshot(store, proposal_id, None) }))
    })
}

/// Answer one proposal's tally with an optional quorum.
///
/// # Errors
///
/// Errors when the lock or the board file fails or the proposal id is
/// empty.
pub fn board_tally(
    board: &Path,
    proposal_id: &str,
    quorum: Option<usize>,
) -> anyhow::Result<Value> {
    anyhow::ensure!(
        !proposal_id.trim().is_empty(),
        "rlm.board tally proposal_id must not be empty"
    );
    ensure_field_cap("rlm.board.tally", "proposal_id", proposal_id)?;
    read_board(board, |store| {
        Ok(board_tally_snapshot(store, proposal_id, quorum))
    })
}

// The host surface

/// Register the `rlm.board.*` host requests over one session tree's board.
/// `board` is the resolved shared path; when it is `None` (an unpersisted
/// session) every request answers the instructive refusal instead of
/// silently writing elsewhere. `resolve_author` supplies the acting
/// session's identity per request, so a rename mid-session is recorded —
/// but only the authoring requests (`post`, `claim`, `vote`) resolve it:
/// `read`, `tally`, and `release` never use the display name (release
/// binds the caller by `session_id` alone), so a polling reader never
/// re-resolves the author at all. The synchronous file I/O runs on the
/// blocking executor.
pub fn register_board_host_handlers(
    board: Option<&Path>,
    session_id: &str,
    resolve_author: &BoardAuthorResolver,
    handlers: &mut HostRequestHandlers,
) {
    for request_type in [
        "rlm.board.post",
        "rlm.board.read",
        "rlm.board.claim",
        "rlm.board.release",
        "rlm.board.vote",
        "rlm.board.tally",
    ] {
        let board = board.map(Path::to_path_buf);
        let resolve_author = Arc::clone(resolve_author);
        let session_id = session_id.to_string();
        handlers.register(
            request_type,
            host_handler(move |payload| {
                let board = board.clone();
                let resolve_author = Arc::clone(&resolve_author);
                let session_id = session_id.clone();
                let data = payload.data;
                Box::pin(async move {
                    let author = if matches!(
                        request_type,
                        "rlm.board.post" | "rlm.board.claim" | "rlm.board.vote"
                    ) {
                        Some(resolve_author().await)
                    } else {
                        None
                    };
                    tokio::task::spawn_blocking(move || {
                        handle_board_host_request(
                            request_type,
                            &data,
                            board.as_deref(),
                            author.as_ref(),
                            &session_id,
                        )
                    })
                    .await
                    .map_err(|error| anyhow::anyhow!("Swarm board request failed: {error}"))?
                })
            }),
        );
    }
}

/// One `rlm.board.*` request: payload validation (the Python side validates
/// the same contract; the host re-checks what a foreign caller could send)
/// and dispatch onto the board file. `author` is supplied only for the
/// authoring requests (`post`, `claim`, `vote`); `release` binds the
/// caller by `session_id` alone and the read-only requests use neither.
///
/// # Errors
///
/// Returns the instructive refusal when this session has no board (no
/// durable session tree), and the payload/operation errors above.
fn handle_board_host_request(
    request_type: &str,
    payload: &Value,
    board: Option<&Path>,
    author: Option<&BoardAuthor>,
    session_id: &str,
) -> anyhow::Result<Value> {
    let Some(board) = board else {
        anyhow::bail!(
            "rlm.board requires a persisted session tree: this session has no durable session file"
        );
    };
    let field = |name: &str| -> anyhow::Result<&str> {
        payload
            .get(name)
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| anyhow::anyhow!("{request_type} {name} must be a non-empty string"))
    };
    let optional_field = |name: &str| -> anyhow::Result<Option<String>> {
        match payload.get(name) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(value)) => Ok(Some(value.clone())),
            Some(_) => anyhow::bail!("{request_type} {name} must be a string when provided"),
        }
    };
    let required_author = || -> anyhow::Result<&BoardAuthor> {
        author.ok_or_else(|| anyhow::anyhow!("{request_type} requires the acting author"))
    };
    match request_type {
        "rlm.board.post" => Ok(board_post(
            board,
            required_author()?,
            field("topic")?,
            field("message")?,
            optional_field("key")?.as_deref(),
            payload
                .get("metadata")
                .filter(|value| !value.is_null())
                .cloned(),
        )?),
        "rlm.board.read" => {
            let topic = optional_field("topic")?;
            let since_seq = match payload.get("since_seq") {
                None | Some(Value::Null) => 0,
                Some(value) => value.as_u64().ok_or_else(|| {
                    anyhow::anyhow!("{request_type} since_seq must be a non-negative integer")
                })?,
            };
            let limit = match payload.get("limit") {
                None | Some(Value::Null) => 100,
                Some(value) => value
                    .as_u64()
                    .and_then(|limit| usize::try_from(limit).ok())
                    .ok_or_else(|| {
                        anyhow::anyhow!("{request_type} limit must be a positive integer")
                    })?,
            };
            Ok(board_read(board, topic.as_deref(), since_seq, limit)?)
        }
        "rlm.board.claim" => {
            let ttl_ms = match payload.get("ttl_ms") {
                None | Some(Value::Null) => 300_000,
                Some(value) => value.as_i64().filter(|ttl| *ttl > 0).ok_or_else(|| {
                    anyhow::anyhow!("{request_type} ttl_ms must be a positive integer")
                })?,
            };
            Ok(board_claim(
                board,
                required_author()?,
                field("key")?,
                ttl_ms,
                optional_field("note")?.as_deref().unwrap_or(""),
            )?)
        }
        "rlm.board.release" => Ok(board_release(board, session_id, field("key")?)?),
        "rlm.board.vote" => Ok(board_vote(
            board,
            required_author()?,
            field("proposal_id")?,
            field("choice")?,
            optional_field("rationale")?.as_deref().unwrap_or(""),
        )?),
        "rlm.board.tally" => {
            let quorum = match payload.get("quorum") {
                None | Some(Value::Null) => None,
                Some(value) => Some(
                    value
                        .as_u64()
                        .and_then(|quorum| usize::try_from(quorum).ok())
                        .filter(|quorum| *quorum > 0)
                        .ok_or_else(|| {
                            anyhow::anyhow!("{request_type} quorum must be a positive integer")
                        })?,
                ),
            };
            Ok(board_tally(board, field("proposal_id")?, quorum)?)
        }
        _ => anyhow::bail!("unknown rlm.board request type \"{request_type}\""),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn author(session_id: &str) -> BoardAuthor {
        BoardAuthor {
            name: Some(format!("agent-{session_id}")),
            session_id: session_id.to_string(),
        }
    }

    fn board_file(dir: &std::path::Path) -> std::path::PathBuf {
        let path = dir.join(SWARM_BOARD_FILE_NAME);
        board_post(&path, &author("root"), "ops", "first post", None, None).unwrap();
        path
    }

    /// Posts append with monotonic seqs; a keyed post upserts in place with
    /// a fresh seq at the tail, and a different topic's keyed post never
    /// collides.
    #[test]
    fn post_appends_and_keyed_upserts_in_place() {
        let dir = tempfile::TempDir::new().unwrap();
        let board = board_file(dir.path());
        let second = board_post(&board, &author("root"), "ops", "second post", None, None).unwrap();
        assert_eq!(second["post"]["seq"], 2);
        assert_eq!(second["updated"], false);

        let keyed = board_post(
            &board,
            &author("child-1"),
            "ops",
            "the keyed status",
            Some("status"),
            Some(json!({ "step": 1 })),
        )
        .unwrap();
        assert_eq!(keyed["post"]["seq"], 3);
        assert_eq!(keyed["post"]["author_session_id"], "child-1");

        let updated = board_post(
            &board,
            &author("child-2"),
            "ops",
            "the keyed status, revised",
            Some("status"),
            Some(json!({ "step": 2 })),
        )
        .unwrap();
        assert_eq!(updated["updated"], true);
        assert_eq!(
            updated["post"]["seq"], 4,
            "the keyed upsert takes a fresh seq"
        );
        assert_eq!(updated["post"]["message"], "the keyed status, revised");
        assert_eq!(updated["post"]["author_session_id"], "child-2");

        // A since_seq poller observes the revision: seq 3 was consumed, the
        // rewrite lands as 4.
        let polled = board_read(&board, Some("ops"), 3, 10).unwrap();
        assert_eq!(polled["posts"].as_array().unwrap().len(), 1);
        assert_eq!(polled["posts"][0]["seq"], 4);
        assert_eq!(polled["posts"][0]["message"], "the keyed status, revised");
        assert_eq!(polled["latest_seq"], 4);

        // The revision moved to the tail: the log stays sorted by seq.
        let all = board_read(&board, None, 0, 10).unwrap();
        let seqs: Vec<u64> = all["posts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|post| post["seq"].as_u64().unwrap())
            .collect();
        assert_eq!(seqs, [1, 2, 4]);

        // The same key in another topic is a different post.
        let other_topic = board_post(
            &board,
            &author("child-2"),
            "other",
            "unrelated keyed post",
            Some("status"),
            None,
        )
        .unwrap();
        assert_eq!(other_topic["updated"], false);
        assert_eq!(other_topic["post"]["seq"], 5);
    }

    /// An omitted `metadata` on a keyed upsert preserves the stored row's
    /// metadata; a provided one overwrites it.
    #[test]
    fn keyed_upsert_preserves_metadata_when_omitted() {
        let dir = tempfile::TempDir::new().unwrap();
        let board = board_file(dir.path());
        board_post(
            &board,
            &author("root"),
            "ops",
            "the keyed status",
            Some("status"),
            Some(json!({ "step": 1 })),
        )
        .unwrap();
        // Omitted metadata: the stored metadata survives the update.
        let updated = board_post(
            &board,
            &author("root"),
            "ops",
            "revised",
            Some("status"),
            None,
        )
        .unwrap();
        assert_eq!(updated["updated"], true);
        assert_eq!(updated["post"]["metadata"], json!({ "step": 1 }));
        // Provided metadata: the stored metadata is replaced.
        let replaced = board_post(
            &board,
            &author("root"),
            "ops",
            "revised again",
            Some("status"),
            Some(json!({ "step": 2 })),
        )
        .unwrap();
        assert_eq!(replaced["post"]["metadata"], json!({ "step": 2 }));
    }

    /// The very first board request on a fresh root session — a read as
    /// much as a write — succeeds even though the artifact directory does
    /// not exist yet: the lock creates the parent before acquiring.
    #[test]
    fn first_request_on_a_fresh_root_creates_the_artifact_dir() {
        let dir = tempfile::TempDir::new().unwrap();
        let board = dir
            .path()
            .join("session-artifacts")
            .join("fresh-root")
            .join(SWARM_BOARD_FILE_NAME);
        assert!(
            !board.parent().unwrap().exists(),
            "the artifact dir does not exist yet"
        );
        let read = board_read(&board, None, 0, 10).unwrap();
        assert_eq!(read["posts"].as_array().unwrap().len(), 0);
        assert_eq!(read["latest_seq"], 0);
        let posted = board_post(&board, &author("root"), "ops", "first post", None, None).unwrap();
        assert_eq!(posted["post"]["seq"], 1);
        assert_eq!(
            board_claim(&board, &author("root"), "lane-1", 60_000, "").unwrap()["acquired"],
            true
        );
        board_vote(&board, &author("root"), "p-1", "yes", "").unwrap();
        assert_eq!(
            board_tally(&board, "p-1", None).unwrap()["counts"],
            json!({ "yes": 1 })
        );
        assert!(board.is_file(), "the board file was created");
    }

    /// The board lock is an OS advisory lock on a sidecar file: a rival
    /// open contends while the guard holds it, and the lock releases on
    /// drop. There is no stale-lock reclamation to race a live holder.
    #[test]
    fn board_lock_is_an_os_advisory_lock_without_reclaim() {
        let dir = tempfile::TempDir::new().unwrap();
        let board = dir.path().join(SWARM_BOARD_FILE_NAME);
        let lock_path = board_lock_path(&board);
        {
            let _lock = lock_board(&board).unwrap();
            assert!(
                lock_path.is_file(),
                "the advisory-lock sidecar exists beside the board file"
            );
            // A second open contends: the OS lock rides the guard's open
            // file description, held until the guard drops.
            let rival = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&lock_path)
                .unwrap();
            assert_eq!(
                crate::platform::try_lock_exclusive(&rival)
                    .unwrap_err()
                    .kind(),
                std::io::ErrorKind::WouldBlock,
                "a live holder is never reclaimable: the rival must contend"
            );
        }
        // Released on drop: a fresh acquisition succeeds, and a rival
        // open no longer contends once that acquisition drops too.
        drop(lock_board(&board).unwrap());
        let rival = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
            .unwrap();
        crate::platform::try_lock_exclusive(&rival).unwrap();
    }

    /// The post cap keeps the newest posts and `latest_seq` keeps counting.
    #[test]
    fn post_cap_keeps_the_newest_posts() {
        let dir = tempfile::TempDir::new().unwrap();
        let board = dir.path().join(SWARM_BOARD_FILE_NAME);
        for seq in 0..(SWARM_BOARD_MAX_POSTS + 25) {
            board_post(
                &board,
                &author("root"),
                "ops",
                &format!("post {seq}"),
                None,
                None,
            )
            .unwrap();
        }
        // The read page is limit-bounded; the cap itself is the store's.
        let read = board_read(&board, None, 0, SWARM_BOARD_READ_LIMIT_MAX).unwrap();
        assert_eq!(
            read["posts"].as_array().unwrap().len(),
            SWARM_BOARD_READ_LIMIT_MAX
        );
        let store: BoardStore =
            serde_json::from_str(&std::fs::read_to_string(&board).unwrap()).unwrap();
        assert_eq!(store.posts.len(), SWARM_BOARD_MAX_POSTS);
        assert_eq!(
            store.posts.first().unwrap().message,
            "post 25",
            "the oldest posts drained first"
        );
        assert_eq!(
            read["latest_seq"],
            json!((SWARM_BOARD_MAX_POSTS + 25) as u64),
            "latest_seq stays the assigned counter"
        );
    }

    /// Read filters by topic, honors the exclusive `since_seq` cursor, and
    /// bounds the page.
    #[test]
    fn read_filters_topic_since_seq_and_limit() {
        let dir = tempfile::TempDir::new().unwrap();
        let board = board_file(dir.path());
        board_post(&board, &author("root"), "alpha", "a1", None, None).unwrap();
        board_post(&board, &author("root"), "beta", "b1", None, None).unwrap();
        board_post(&board, &author("root"), "alpha", "a2", None, None).unwrap();

        let all = board_read(&board, None, 0, 10).unwrap();
        assert_eq!(all["posts"].as_array().unwrap().len(), 4);
        assert_eq!(all["latest_seq"], 4);

        let alpha = board_read(&board, Some("alpha"), 0, 10).unwrap();
        let messages: Vec<&str> = alpha["posts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|post| post["message"].as_str().unwrap())
            .collect();
        assert_eq!(
            messages,
            ["a1", "a2"],
            "the topic filter keeps other topics out"
        );

        let since = board_read(&board, Some("alpha"), 2, 10).unwrap();
        let messages: Vec<&str> = since["posts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|post| post["message"].as_str().unwrap())
            .collect();
        assert_eq!(messages, ["a2"]);

        let page = board_read(&board, None, 0, 2).unwrap();
        assert_eq!(page["posts"].as_array().unwrap().len(), 2);

        assert!(board_read(&board, None, 0, 0).is_err());
        assert!(board_read(&board, None, 0, SWARM_BOARD_READ_LIMIT_MAX + 1).is_err());
    }

    /// The contribution count folds each session's posts and votes in one
    /// read, and a tree without a board file answers `None`.
    #[test]
    fn contribution_counts_fold_posts_and_votes_per_session() {
        let dir = tempfile::TempDir::new().unwrap();
        let board = board_file(dir.path());
        // worker-1 posts once, worker-2 posts once and votes twice, and
        // the board_file helper's seed post belongs to root.
        board_post(&board, &author("worker-1"), "ops", "mine", None, None).unwrap();
        board_post(&board, &author("worker-2"), "ops", "theirs", None, None).unwrap();
        board_vote(&board, &author("worker-2"), "p1", "yes", "").unwrap();
        board_vote(&board, &author("worker-2"), "p2", "no", "why not").unwrap();
        board_vote(&board, &author("root"), "p1", "yes", "").unwrap();

        let counts = board_contribution_counts(&board).unwrap();
        assert_eq!(counts.get("worker-1"), Some(&1));
        assert_eq!(counts.get("worker-2"), Some(&3));
        assert_eq!(counts.get("root"), Some(&2));
        assert_eq!(counts.get("ghost"), None);

        // A re-vote replaces in place, so it never double counts.
        board_vote(&board, &author("worker-2"), "p1", "no", "").unwrap();
        let counts = board_contribution_counts(&board).unwrap();
        assert_eq!(counts.get("worker-2"), Some(&3));

        // No board file yet: the count is absent, not empty.
        let fresh = tempfile::TempDir::new().unwrap();
        assert_eq!(
            board_contribution_counts(&fresh.path().join(SWARM_BOARD_FILE_NAME)),
            None
        );
    }

    /// A claim is exclusive per key: the owner renews, a rival is refused
    /// with the owner's claim, and only the owner releases.
    #[test]
    fn claim_is_exclusive_renewable_and_owner_released() {
        let dir = tempfile::TempDir::new().unwrap();
        let board = board_file(dir.path());

        let first = board_claim(&board, &author("root"), "lane-1", 60_000, "mine").unwrap();
        assert_eq!(first["acquired"], true);
        assert_eq!(first["claim"]["owner_session_id"], "root");

        let renew = board_claim(&board, &author("root"), "lane-1", 60_000, "still mine").unwrap();
        assert_eq!(renew["acquired"], true);
        assert_eq!(renew["claim"]["note"], "still mine");

        let rival = board_claim(&board, &author("child-1"), "lane-1", 60_000, "mine?").unwrap();
        assert_eq!(rival["acquired"], false);
        assert_eq!(rival["claim"]["owner_session_id"], "root");

        // A rival cannot release the owner's claim.
        let stolen = board_release(&board, "child-1", "lane-1").unwrap();
        assert_eq!(stolen["released"], false);
        let still_held = board_claim(&board, &author("child-1"), "lane-1", 60_000, "").unwrap();
        assert_eq!(still_held["acquired"], false);

        let released = board_release(&board, "root", "lane-1").unwrap();
        assert_eq!(released["released"], true);
        let taken = board_claim(&board, &author("child-1"), "lane-1", 60_000, "now mine").unwrap();
        assert_eq!(taken["acquired"], true);

        // Releasing an absent or unknown key is a clean false.
        assert_eq!(
            board_release(&board, "root", "missing").unwrap()["released"],
            false
        );
    }

    /// An expired lease is free for a new owner without any release.
    #[test]
    fn expired_claim_lease_is_taken_over() {
        let dir = tempfile::TempDir::new().unwrap();
        let board = board_file(dir.path());
        // A lease already in the past expires at the next mutation's clock
        // read: write it through the store directly.
        update_board(&board, |store, _| {
            store.claims.insert(
                "lane-1".to_string(),
                BoardClaim {
                    key: "lane-1".to_string(),
                    owner: "root".to_string(),
                    owner_session_id: "root".to_string(),
                    note: String::new(),
                    acquired_at_ms: 0,
                    expires_at_ms: 1,
                },
            );
            Ok(())
        })
        .unwrap();
        let takeover =
            board_claim(&board, &author("child-1"), "lane-1", 60_000, "revived").unwrap();
        assert_eq!(takeover["acquired"], true);
        assert_eq!(takeover["claim"]["owner_session_id"], "child-1");
        // The dead lease is gone: the old owner cannot release the new one.
        assert_eq!(
            board_release(&board, "root", "lane-1").unwrap()["released"],
            false
        );
    }

    /// Votes are one per session per proposal (idempotent update), and the
    /// tally reports counts, quorum, leader, and ties.
    #[test]
    fn vote_is_idempotent_and_tally_reports_quorum_leader_and_ties() {
        let dir = tempfile::TempDir::new().unwrap();
        let board = board_file(dir.path());

        board_vote(&board, &author("root"), "p-1", "red", "cheap").unwrap();
        board_vote(&board, &author("child-1"), "p-1", "blue", "safe").unwrap();
        // child-1 changes its mind: the update replaces the vote.
        let changed =
            board_vote(&board, &author("child-1"), "p-1", "red", "actually cheap").unwrap();
        assert_eq!(changed["vote"]["choice"], "red");
        assert_eq!(changed["tally"]["counts"], json!({ "red": 2 }));
        assert_eq!(changed["tally"]["total_voters"], 2);

        let quorum_met = board_tally(&board, "p-1", Some(2)).unwrap();
        assert_eq!(quorum_met["quorum"], 2);
        assert_eq!(quorum_met["quorum_met"], true);
        assert_eq!(quorum_met["leader"], "red");
        assert_eq!(quorum_met["tied"], false);

        let quorum_unmet = board_tally(&board, "p-1", Some(3)).unwrap();
        assert_eq!(quorum_unmet["quorum_met"], false);

        board_vote(&board, &author("child-2"), "p-1", "blue", "").unwrap();
        let tied = board_tally(&board, "p-1", None).unwrap();
        assert_eq!(tied["counts"], json!({ "blue": 1, "red": 2 }));
        board_vote(&board, &author("child-3"), "p-1", "blue", "").unwrap();
        let tied = board_tally(&board, "p-1", None).unwrap();
        assert_eq!(tied["counts"], json!({ "blue": 2, "red": 2 }));
        assert_eq!(tied["tied"], true);
        assert_eq!(tied["leader"], Value::Null, "a split top has no leader");

        let empty = board_tally(&board, "p-2", None).unwrap();
        assert_eq!(empty["total_voters"], 0);
        assert_eq!(empty["leader"], Value::Null);
        assert_eq!(empty["tied"], false);
        assert_eq!(empty["votes"].as_array().unwrap().len(), 0);
    }

    /// The vote store stays bounded: a proposal at its voter cap refuses a
    /// new voter with an explicit error, while an existing voter's re-vote
    /// still updates in place.
    #[test]
    fn vote_voter_cap_refuses_new_voters_and_keeps_re_votes() {
        let dir = tempfile::tempdir().unwrap();
        let board = board_file(dir.path());
        let mut full: BTreeMap<String, BoardVote> = BTreeMap::new();
        for n in 0..SWARM_BOARD_MAX_VOTERS_PER_PROPOSAL {
            full.insert(
                format!("voter-{n}"),
                BoardVote {
                    voter: format!("voter-{n}"),
                    voter_session_id: format!("voter-{n}"),
                    choice: "yes".to_string(),
                    rationale: String::new(),
                    voted_at_ms: 5,
                },
            );
        }
        let mut store = BoardStore::default();
        store.votes.insert("p".to_string(), full);
        std::fs::write(&board, serde_json::to_string(&store).unwrap()).unwrap();

        // A new voter past the cap is refused, never silently recorded.
        let error = board_vote(&board, &author("newcomer"), "p", "no", "")
            .unwrap_err()
            .to_string();
        assert!(error.contains("voter cap"), "{error}");

        // An existing voter's re-vote still updates in place.
        let re_vote = board_vote(&board, &author("voter-0"), "p", "no", "").unwrap();
        assert_eq!(re_vote["vote"]["choice"], "no");
        let tally = board_tally(&board, "p", None).unwrap();
        assert_eq!(
            tally["counts"],
            json!({ "yes": SWARM_BOARD_MAX_VOTERS_PER_PROPOSAL - 1, "no": 1 })
        );
    }

    /// A new proposal past the proposal cap evicts the least-recently-voted
    /// proposal, and an evicted proposal simply tallies zero (a later vote
    /// recreates it).
    #[test]
    fn new_proposals_evict_the_least_recently_voted_past_the_cap() {
        let dir = tempfile::tempdir().unwrap();
        let board = board_file(dir.path());
        let mut store = BoardStore::default();
        for n in 0..SWARM_BOARD_MAX_PROPOSALS {
            let voted_at = if n == 0 { 1 } else { 2 + n as i64 };
            store.votes.insert(
                format!("proposal-{n}"),
                BTreeMap::from([(
                    "voter".to_string(),
                    BoardVote {
                        voter: "voter".to_string(),
                        voter_session_id: "voter".to_string(),
                        choice: "yes".to_string(),
                        rationale: String::new(),
                        voted_at_ms: voted_at,
                    },
                )]),
            );
        }
        std::fs::write(&board, serde_json::to_string(&store).unwrap()).unwrap();

        // proposal-0 is the least recently voted: the new proposal evicts it.
        let voted = board_vote(&board, &author("voter"), "fresh", "yes", "").unwrap();
        assert_eq!(voted["tally"]["counts"], json!({ "yes": 1 }));
        let on_disk: BoardStore =
            serde_json::from_str(&std::fs::read_to_string(&board).unwrap()).unwrap();
        assert_eq!(on_disk.votes.len(), SWARM_BOARD_MAX_PROPOSALS);
        assert!(
            !on_disk.votes.contains_key("proposal-0"),
            "the stale one went"
        );
        assert!(on_disk.votes.contains_key("fresh"), "the new one stayed");
        assert!(
            on_disk.votes.contains_key("proposal-1"),
            "recent ones stayed"
        );

        // The evicted proposal tallies zero; a later vote recreates it.
        let tally = board_tally(&board, "proposal-0", None).unwrap();
        assert_eq!(tally["total_voters"], 0);
        board_vote(&board, &author("voter"), "proposal-0", "no", "").unwrap();
        let tally = board_tally(&board, "proposal-0", None).unwrap();
        assert_eq!(tally["counts"], json!({ "no": 1 }));
    }

    /// A bare Windows drive prefix is not a root: `..` after it stays
    /// drive-relative instead of being dropped (a drive root like `C:\`
    /// still drops it — `..` at a real root is the root itself).
    #[cfg(windows)]
    #[test]
    fn normalize_path_keeps_parent_dirs_after_a_bare_drive_prefix() {
        assert_eq!(normalize_path(Path::new("C:foo/..")), Path::new("C:"));
        assert_eq!(normalize_path(Path::new("C:foo/../..")), Path::new("C:.."));
        assert_eq!(normalize_path(Path::new("C:/a/../..")), Path::new("C:/"));
    }

    /// N concurrent contenders on one key: exactly one winner, every loser
    /// sees the winner's claim, and the board file stays parseable. The
    /// handles are collected before any join, and a barrier starts every
    /// contender together, so the workers truly contend for the lock.
    #[test]
    fn concurrent_claims_have_exactly_one_winner() {
        let dir = tempfile::TempDir::new().unwrap();
        let board = board_file(dir.path());
        let contenders = 16;
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(contenders));
        let handles: Vec<_> = (0..contenders)
            .map(|n| {
                let board = board.clone();
                let barrier = std::sync::Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    board_claim(
                        &board,
                        &author(&format!("session-{n}")),
                        "race-key",
                        60_000,
                        "",
                    )
                    .unwrap()
                })
            })
            .collect();
        let results: Vec<Value> = handles
            .into_iter()
            .map(|handle| handle.join().expect("contender thread"))
            .collect();
        let winners: Vec<&Value> = results
            .iter()
            .filter(|result| result["acquired"] == true)
            .collect();
        assert_eq!(winners.len(), 1, "exactly one contender won: {results:?}");
        let winner_id = winners[0]["claim"]["owner_session_id"].as_str().unwrap();
        for result in &results {
            if result["acquired"] == false {
                assert_eq!(
                    result["claim"]["owner_session_id"].as_str().unwrap(),
                    winner_id,
                    "every loser sees the winner's claim"
                );
            }
        }
        // The store on disk is consistent JSON with the one claim.
        let store: BoardStore =
            serde_json::from_str(&std::fs::read_to_string(&board).unwrap()).unwrap();
        assert_eq!(store.claims.len(), 1);
        assert_eq!(store.claims["race-key"].owner_session_id, winner_id);
    }

    /// Concurrent posts from many processes never lose an update: every
    /// post lands with its own seq. The handles are collected before any
    /// join, and a barrier starts every writer together, so the workers
    /// truly contend for the lock.
    #[test]
    fn concurrent_posts_never_lose_an_update() {
        let dir = tempfile::TempDir::new().unwrap();
        let board = board_file(dir.path());
        let writers = 8;
        let per_writer = 10;
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(writers));
        let handles: Vec<_> = (0..writers)
            .map(|n| {
                let board = board.clone();
                let barrier = std::sync::Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    for i in 0..per_writer {
                        board_post(
                            &board,
                            &author(&format!("session-{n}")),
                            "fan-in",
                            &format!("post {n}-{i}"),
                            None,
                            None,
                        )
                        .unwrap();
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().expect("writer thread");
        }
        let read = board_read(&board, Some("fan-in"), 0, SWARM_BOARD_READ_LIMIT_MAX).unwrap();
        let posts = read["posts"].as_array().unwrap();
        assert_eq!(posts.len(), writers * per_writer);
        let seqs: Vec<u64> = posts
            .iter()
            .map(|post| post["seq"].as_u64().unwrap())
            .collect();
        let mut sorted = seqs.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), posts.len(), "every post has a unique seq");
        assert_eq!(seqs, sorted, "the page is in seq order");
    }

    /// The tree-root resolution: a root, its child, and its grandchild all
    /// resolve the same board file (the daemon layout: children live under
    /// `session-artifacts/<parent id>/<child id>/`, grandchildren under the
    /// child's own id).
    #[test]
    fn root_child_and_grandchild_resolve_the_same_board() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent = dir.path().join("agent");
        let sessions = agent.join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();

        // The root session's durable file.
        let mut root_manager =
            crate::session::manager::SessionManager::persisted(dir.path(), &sessions);
        root_manager.new_session(&crate::session::manager::NewSessionOptions::default());
        root_manager.flush_now().unwrap();
        let root_file = root_manager.get_session_file().unwrap();

        // The child: its dir under the root's artifacts tree, its header
        // carrying the parent edge and depth 1.
        let root_id = root_manager.get_session_id();
        let child_dir = agent.join("session-artifacts").join(root_id).join("sub-1");
        let mut child_manager =
            crate::session::manager::SessionManager::persisted(dir.path(), &child_dir);
        child_manager.new_session(&crate::session::manager::NewSessionOptions {
            parent_session: Some(root_file.display().to_string()),
            rlm_depth: Some(1),
            ..Default::default()
        });
        child_manager.flush_now().unwrap();
        let child_file = child_manager.get_session_file().unwrap();

        // The grandchild: keyed by the CHILD's session id (the daemon's
        // `rlm_child_session_dir` rule), parent edge to the child, depth 2.
        let child_id = child_manager.get_session_id();
        let grandchild_dir = agent.join("session-artifacts").join(child_id).join("sub-2");
        let mut grandchild_manager =
            crate::session::manager::SessionManager::persisted(dir.path(), &grandchild_dir);
        grandchild_manager.new_session(&crate::session::manager::NewSessionOptions {
            parent_session: Some(child_file.display().to_string()),
            rlm_depth: Some(2),
            ..Default::default()
        });
        grandchild_manager.flush_now().unwrap();
        let grandchild_file = grandchild_manager.get_session_file().unwrap();

        let expected = agent
            .join("session-artifacts")
            .join(root_id)
            .join(SWARM_BOARD_FILE_NAME);
        assert_eq!(swarm_board_path(Some(root_file)), Some(expected.clone()));
        assert_eq!(swarm_board_path(Some(child_file)), Some(expected.clone()));
        assert_eq!(
            swarm_board_path(Some(grandchild_file)),
            Some(expected),
            "the grandchild walks the child's parent edge to the root"
        );
        // An unpersisted session has no board.
        assert_eq!(swarm_board_path(None), None);
    }

    /// A depth-0 fork keeps its own board: the fork's `parentSession` points
    /// at its source, but a depth-0 header never walks up.
    #[test]
    fn forked_depth_zero_session_keeps_its_own_board() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent = dir.path().join("agent");
        let sessions = agent.join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let mut source = crate::session::manager::SessionManager::persisted(dir.path(), &sessions);
        source.new_session(&crate::session::manager::NewSessionOptions::default());
        source.flush_now().unwrap();
        let source_file = source.get_session_file().unwrap();
        let source_id = source.get_session_id().to_string();

        let fork =
            crate::session::manager::SessionManager::fork_from(source_file, dir.path(), &sessions)
                .unwrap();
        let fork_file = fork.get_session_file().unwrap();
        let fork_id = fork.get_session_id().to_string();
        assert_eq!(
            swarm_board_path(Some(fork_file)),
            Some(
                agent
                    .join("session-artifacts")
                    .join(fork_id)
                    .join(SWARM_BOARD_FILE_NAME)
            ),
            "the fork resolves its own artifact dir, not the source's"
        );
        assert_eq!(
            swarm_board_path(Some(source_file)),
            Some(
                agent
                    .join("session-artifacts")
                    .join(source_id)
                    .join(SWARM_BOARD_FILE_NAME)
            )
        );
    }

    /// The parent walk is unbounded: a valid tree deeper than any fixed hop
    /// count resolves its true root, and a malformed cycle terminates.
    #[test]
    fn deep_chains_resolve_the_true_root_and_cycles_terminate() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent = dir.path().join("agent");
        let sessions = agent.join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();

        // A chain of 100 sessions, each parented at the previous one. The
        // chain's root lives in the top-level sessions dir (the artifact
        // dir the board resolves for it), each link in its own dir.
        let mut file = None;
        let mut root_file = None;
        let mut root_id = None;
        for depth in 0..100u64 {
            let manager_dir = if depth == 0 {
                sessions.clone()
            } else {
                agent
                    .join("session-artifacts")
                    .join(format!("link-{depth}"))
            };
            let mut manager =
                crate::session::manager::SessionManager::persisted(dir.path(), &manager_dir);
            manager.new_session(&crate::session::manager::NewSessionOptions {
                parent_session: file.clone(),
                rlm_depth: Some(depth),
                ..Default::default()
            });
            manager.flush_now().unwrap();
            let this_file = manager.get_session_file().unwrap().display().to_string();
            if depth == 0 {
                root_file = Some(this_file.clone());
                root_id = Some(manager.get_session_id().to_string());
            }
            file = Some(this_file);
        }
        let root_file = PathBuf::from(root_file.unwrap());
        let root_id = root_id.unwrap();
        let expected = agent
            .join("session-artifacts")
            .join(&root_id)
            .join(SWARM_BOARD_FILE_NAME);
        assert_eq!(swarm_board_path(Some(&root_file)), Some(expected.clone()));
        assert_eq!(
            swarm_board_path(Some(&PathBuf::from(file.unwrap()))),
            Some(expected),
            "the deep leaf resolves the chain's true root"
        );

        // A malformed cycle (a session parented at itself) terminates
        // instead of looping.
        let cycle_dir = agent.join("session-artifacts").join("cycle");
        let cycle_file = cycle_dir.join("cycle-self.jsonl");
        let mut cycle = crate::session::manager::SessionManager::persisted(dir.path(), &cycle_dir);
        cycle.new_session(&crate::session::manager::NewSessionOptions {
            id: Some("cycle-self".to_string()),
            parent_session: Some(cycle_file.display().to_string()),
            rlm_depth: Some(1),
        });
        cycle.flush_now().unwrap();
        // The walk terminates (no hang) and still answers a path.
        assert!(swarm_board_path(Some(&cycle_file)).is_some());
    }

    /// The fallback (in-memory) header applies only to the starting
    /// file: once any file's own header reads, it is dropped, so an
    /// unreadable LATER ancestor breaks the walk where it stands instead
    /// of rewinding it onto a stale parent link.
    #[test]
    fn fallback_header_never_rewinds_the_walk() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent = dir.path().join("agent");
        let sessions = agent.join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();

        // root -> child -> grandchild, all flushed; then the ROOT's file
        // disappears (an unreadable ancestor two hops up).
        let mut root = crate::session::manager::SessionManager::persisted(dir.path(), &sessions);
        root.new_session(&crate::session::manager::NewSessionOptions::default());
        root.flush_now().unwrap();
        let root_file = root.get_session_file().unwrap();
        let root_id = root.get_session_id().to_string();

        let child_dir = agent.join("session-artifacts").join(&root_id).join("sub");
        let mut child = crate::session::manager::SessionManager::persisted(dir.path(), &child_dir);
        child.new_session(&crate::session::manager::NewSessionOptions {
            parent_session: Some(root_file.display().to_string()),
            rlm_depth: Some(1),
            ..Default::default()
        });
        child.flush_now().unwrap();
        let child_file = child.get_session_file().unwrap();
        let child_id = child.get_session_id().to_string();

        let grandchild_dir = agent.join("session-artifacts").join(&child_id).join("sub");
        let mut grandchild =
            crate::session::manager::SessionManager::persisted(dir.path(), &grandchild_dir);
        grandchild.new_session(&crate::session::manager::NewSessionOptions {
            parent_session: Some(child_file.display().to_string()),
            rlm_depth: Some(2),
            ..Default::default()
        });
        grandchild.flush_now().unwrap();
        let grandchild_file = grandchild.get_session_file().unwrap();
        let grandchild_header = crate::session::manager::read_session_header(grandchild_file);

        std::fs::remove_file(root_file).unwrap();

        // The walk breaks at the (deleted) root, not the child: the stale
        // in-memory header never re-points the walk at the grandchild's
        // own parent link.
        assert_eq!(
            swarm_board_path_with_header(grandchild_file, grandchild_header),
            Some(
                agent
                    .join("session-artifacts")
                    .join(&root_id)
                    .join(SWARM_BOARD_FILE_NAME)
            ),
            "the unreadable ancestor breaks the walk at the root, not the child"
        );
    }

    /// Consecutive `..` components stack (the second never cancels the
    /// first), `.` drops, and a `..` at the filesystem root is the root.
    #[test]
    fn normalize_path_stacks_consecutive_parent_dirs() {
        assert_eq!(normalize_path(Path::new("../..")), Path::new("../.."));
        assert_eq!(normalize_path(Path::new("a/../../b")), Path::new("../b"));
        assert_eq!(
            normalize_path(Path::new("/a/b/../../../c")),
            Path::new("/c")
        );
        assert_eq!(normalize_path(Path::new("a/./b/../c")), Path::new("a/c"));
    }

    /// A relative `parentSession` link resolves against the child's own
    /// directory, not the process working directory, so the child still
    /// resolves the root's board.
    #[test]
    fn relative_parent_links_resolve_against_the_session_directory() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent = dir.path().join("agent");
        let sessions = agent.join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let mut root = crate::session::manager::SessionManager::persisted(dir.path(), &sessions);
        root.new_session(&crate::session::manager::NewSessionOptions::default());
        root.flush_now().unwrap();
        let root_id = root.get_session_id().to_string();

        let child_dir = agent.join("session-artifacts").join(&root_id).join("sub");
        let mut child = crate::session::manager::SessionManager::persisted(dir.path(), &child_dir);
        // A RELATIVE parent link: correct only from the child's directory
        // (child dir -> root id -> session-artifacts -> agent, then into
        // sessions/<root id>.jsonl).
        let relative = format!("../../../sessions/{root_id}.jsonl");
        child.new_session(&crate::session::manager::NewSessionOptions {
            parent_session: Some(relative),
            rlm_depth: Some(1),
            ..Default::default()
        });
        child.flush_now().unwrap();
        assert_eq!(
            swarm_board_path(child.get_session_file()),
            Some(
                agent
                    .join("session-artifacts")
                    .join(&root_id)
                    .join(SWARM_BOARD_FILE_NAME)
            ),
            "the relative link resolves against the child's directory, not the cwd"
        );
    }

    /// The host surface: registration, payload validation, the authoring
    /// identity, and the no-board refusal.
    #[tokio::test]
    async fn host_requests_validate_and_record_the_session_identity() {
        let dir = tempfile::TempDir::new().unwrap();
        let board = dir.path().join(SWARM_BOARD_FILE_NAME);
        let mut handlers = HostRequestHandlers::default();
        let resolutions = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted: BoardAuthorResolver = {
            let resolutions = std::sync::Arc::clone(&resolutions);
            Arc::new(move || {
                let resolutions = std::sync::Arc::clone(&resolutions);
                Box::pin(async move {
                    resolutions.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    BoardAuthor {
                        name: Some("root-session".to_string()),
                        session_id: "sess-root".to_string(),
                    }
                })
            })
        };
        register_board_host_handlers(Some(&board), "sess-root", &counted, &mut handlers);
        let call = |request_type: &str, data: Value| {
            let handler = handlers.get(request_type).unwrap().clone();
            let payload = crate::kernel::shared::HostRequestPayload { data };
            Box::pin(async move { handler(payload).await })
                as std::pin::Pin<
                    Box<dyn std::future::Future<Output = anyhow::Result<Value>> + Send>,
                >
        };

        let posted = call(
            "rlm.board.post",
            json!({ "topic": "ops", "message": "hello board", "metadata": { "n": 1 } }),
        )
        .await
        .unwrap();
        assert_eq!(posted["post"]["author"], "root-session");
        assert_eq!(posted["post"]["author_session_id"], "sess-root");
        assert_eq!(posted["post"]["metadata"], json!({ "n": 1 }));

        let read = call("rlm.board.read", json!({ "topic": "ops" }))
            .await
            .unwrap();
        assert_eq!(read["posts"].as_array().unwrap().len(), 1);

        let claimed = call("rlm.board.claim", json!({ "key": "lane", "ttl_ms": 5000 }))
            .await
            .unwrap();
        assert_eq!(claimed["acquired"], true);
        assert_eq!(claimed["claim"]["owner"], "root-session");

        let released = call("rlm.board.release", json!({ "key": "lane" }))
            .await
            .unwrap();
        assert_eq!(released["released"], true);

        let voted = call(
            "rlm.board.vote",
            json!({ "proposal_id": "p", "choice": "yes" }),
        )
        .await
        .unwrap();
        assert_eq!(voted["tally"]["counts"], json!({ "yes": 1 }));
        let tallied = call(
            "rlm.board.tally",
            json!({ "proposal_id": "p", "quorum": 1 }),
        )
        .await
        .unwrap();
        assert_eq!(tallied["quorum_met"], true);

        // Validation: the shapes the Python side already rejects fail on
        // the host too (a foreign caller cannot bypass them).
        let error = call("rlm.board.post", json!({ "topic": " ", "message": "x" }))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("topic"));
        let error = call("rlm.board.claim", json!({ "key": "lane", "ttl_ms": 0 }))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("ttl"));
        let error = call("rlm.board.read", json!({ "limit": 10_000 }))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("limit"));

        // No board (an unpersisted session): the instructive refusal.
        let mut refusal = HostRequestHandlers::default();
        let ephemeral = BoardAuthor {
            name: None,
            session_id: "sess-ephemeral".to_string(),
        };
        register_board_host_handlers(
            None,
            "sess-ephemeral",
            &ephemeral.fixed_resolver(),
            &mut refusal,
        );
        let handler = refusal.get("rlm.board.read").unwrap().clone();
        let error = handler(crate::kernel::shared::HostRequestPayload { data: json!({}) })
            .await
            .unwrap_err();
        assert!(error.to_string().contains("no durable session file"));

        // Only the authoring requests resolved the author: the reads,
        // tallies, and releases above never did (a polling reader never
        // re-resolves the session name).
        assert_eq!(
            resolutions.load(std::sync::atomic::Ordering::SeqCst),
            5,
            "the three valid authoring calls plus the two invalid authoring calls resolved \
             the author; read, tally, and release never did"
        );
    }

    #[test]
    fn oversized_fields_are_refused() {
        let dir = tempfile::TempDir::new().unwrap();
        let board = board_file(dir.path());
        let big = "x".repeat(SWARM_BOARD_MAX_FIELD_BYTES + 1);
        let author = author("root");
        assert!(board_post(&board, &author, &big, "m", None, None).is_err());
        assert!(board_post(&board, &author, "t", &big, None, None).is_err());
        assert!(board_post(&board, &author, "t", "m", Some(&big), None).is_err());
        assert!(board_claim(&board, &author, &big, 1_000, "").is_err());
        assert!(board_claim(&board, &author, "k", 1_000, &big).is_err());
        assert!(board_vote(&board, &author, &big, "c", "").is_err());
        assert!(board_vote(&board, &author, "p", &big, "").is_err());
        assert!(board_vote(&board, &author, "p", "c", &big).is_err());
        assert!(board_tally(&board, &big, None).is_err());
        assert!(board_read(&board, Some(&big), 0, 10).is_err());
        // A field at exactly the cap still lands.
        let exact = "x".repeat(SWARM_BOARD_MAX_FIELD_BYTES);
        assert!(board_post(&board, &author, "caps", &exact, None, None).is_ok());
    }

    /// Serialized metadata is capped in bytes and nesting depth.
    #[test]
    fn oversized_or_deep_metadata_is_refused() {
        let dir = tempfile::TempDir::new().unwrap();
        let board = board_file(dir.path());
        let author = author("root");
        let big = json!({ "blob": "x".repeat(SWARM_BOARD_MAX_METADATA_BYTES) });
        assert!(board_post(&board, &author, "caps", "m", None, Some(big)).is_err());
        let mut deep = json!({ "leaf": 1 });
        for _ in 0..=SWARM_BOARD_MAX_METADATA_DEPTH {
            deep = json!({ "wrap": deep });
        }
        assert!(
            board_post(&board, &author, "caps", "m", None, Some(deep)).is_err(),
            "deeply nested metadata must be refused"
        );
        let flat = json!({ "step": 1 });
        assert!(board_post(&board, &author, "caps", "m", None, Some(flat)).is_ok());
    }

    /// The host-side claim TTL ceiling matches the runtime client's 30-day
    /// cap, so a raw host request cannot mint a longer lease.
    #[test]
    fn claim_ttl_is_capped_at_thirty_days() {
        assert_eq!(SWARM_BOARD_MAX_CLAIM_TTL_MS, 2_592_000_000);
        let dir = tempfile::TempDir::new().unwrap();
        let board = board_file(dir.path());
        let author = author("root");
        assert!(
            board_claim(&board, &author, "k", SWARM_BOARD_MAX_CLAIM_TTL_MS, "").is_ok(),
            "the ceiling itself is acquirable"
        );
        assert!(board_claim(&board, &author, "k2", SWARM_BOARD_MAX_CLAIM_TTL_MS + 1, "").is_err());
    }

    /// The claim store refuses new keys past its live-claim cap; renewing an
    /// owned key and replacing an expired lease still work at the cap.
    #[test]
    fn claims_are_capped_at_the_live_claim_count() {
        let dir = tempfile::TempDir::new().unwrap();
        let board = board_file(dir.path());
        let author = author("root");
        for i in 0..SWARM_BOARD_MAX_CLAIMS {
            board_claim(&board, &author, &format!("key-{i}"), 60_000, "").unwrap();
        }
        let refused = board_claim(&board, &author, "one-too-many", 60_000, "").unwrap_err();
        assert!(
            refused.to_string().contains("cap"),
            "the refusal names the cap: {refused}"
        );
        // Renewal of an owned key is not a new claim.
        assert!(board_claim(&board, &author, "key-0", 60_000, "").is_ok());
    }

    /// The board file itself is size-capped on read and write: an oversized
    /// file is refused before its bytes are read, and a mutation whose
    /// serialized result would exceed the cap is refused before the write.
    #[test]
    fn the_board_file_is_size_capped_on_read_and_write() {
        let dir = tempfile::TempDir::new().unwrap();
        let board = board_file(dir.path());
        let stat = std::fs::metadata(&board).unwrap();
        let tiny_cap = stat.len();
        assert!(load_board_capped(&board, tiny_cap).is_ok());
        let refused = load_board_capped(&board, tiny_cap - 1).unwrap_err();
        assert!(
            refused.to_string().contains("size cap"),
            "the read refusal names the cap: {refused}"
        );
        let big_message = "x".repeat(4_096);
        let write = update_board_capped(&board, tiny_cap, |store, now| {
            store.posts.push(BoardPost {
                seq: store.next_seq,
                topic: "caps".to_string(),
                author: "root".to_string(),
                author_session_id: "root".to_string(),
                message: big_message,
                key: None,
                metadata: None,
                created_at_ms: now,
            });
            store.next_seq = store.next_seq.saturating_add(1);
            Ok(())
        });
        assert!(write.is_err(), "an over-cap write must be refused");
        // The refused write never landed: the board still reads clean.
        assert!(load_board_capped(&board, tiny_cap).is_ok());
    }

    #[test]
    fn ephemeral_swarm_board_path_sanitizes_tree_id_and_stays_under_temp_dir() {
        let path = ephemeral_swarm_board_path("../evil/tree:id");
        assert!(path.starts_with(std::env::temp_dir()));
        assert_eq!(
            path.file_name().and_then(std::ffi::OsStr::to_str),
            Some(SWARM_BOARD_FILE_NAME)
        );
        let parent_name = path
            .parent()
            .and_then(Path::file_name)
            .and_then(std::ffi::OsStr::to_str)
            .unwrap();
        assert_eq!(parent_name, "prime-agent-board-___evil_tree_id");
    }

    #[tokio::test]
    async fn no_session_root_and_child_share_one_ephemeral_board_via_fallback_resolver() {
        let tree_id = format!("t0335-test-{}", uuid::Uuid::new_v4().simple());
        let shared = ephemeral_swarm_board_path(&tree_id);
        let shared_dir = shared.parent().unwrap().to_path_buf();
        assert!(
            !shared_dir.exists(),
            "ephemeral board directory must be created lazily on first use"
        );

        let root_board = resolve_board_path_with_fallback(None, None, None, Some(&tree_id));
        let child_board =
            resolve_board_path_with_fallback(Some(shared.clone()), None, None, Some("child"));
        assert_eq!(root_board.as_ref(), Some(&shared));
        assert_eq!(child_board.as_ref(), Some(&shared));

        let root_author: BoardAuthorResolver = Arc::new(|| {
            Box::pin(async {
                BoardAuthor {
                    name: Some("root".to_string()),
                    session_id: "sess-root".to_string(),
                }
            })
        });
        let child_author: BoardAuthorResolver = Arc::new(|| {
            Box::pin(async {
                BoardAuthor {
                    name: Some("worker-1".to_string()),
                    session_id: "sess-child".to_string(),
                }
            })
        });
        let mut root_handlers = HostRequestHandlers::default();
        register_board_host_handlers(
            root_board.as_deref(),
            "sess-root",
            &root_author,
            &mut root_handlers,
        );
        let mut child_handlers = HostRequestHandlers::default();
        register_board_host_handlers(
            child_board.as_deref(),
            "sess-child",
            &child_author,
            &mut child_handlers,
        );

        let root_post = root_handlers.get("rlm.board.post").unwrap();
        root_post(crate::kernel::shared::HostRequestPayload {
            data: json!({"topic": "eval", "message": "kickoff", "key": "status"}),
        })
        .await
        .expect("root post on ephemeral board");
        let root_claim = root_handlers.get("rlm.board.claim").unwrap();
        let claimed = root_claim(crate::kernel::shared::HostRequestPayload {
            data: json!({"key": "task-1", "ttl_s": 60}),
        })
        .await
        .expect("root claim");
        assert_eq!(claimed["acquired"], true);

        let child_read = child_handlers.get("rlm.board.read").unwrap();
        let read = child_read(crate::kernel::shared::HostRequestPayload {
            data: json!({"topic": "eval"}),
        })
        .await
        .expect("child read on shared ephemeral board");
        assert_eq!(read["posts"][0]["message"], "kickoff");
        assert_eq!(read["posts"][0]["author"], "root");

        let child_claim = child_handlers.get("rlm.board.claim").unwrap();
        let contested = child_claim(crate::kernel::shared::HostRequestPayload {
            data: json!({"key": "task-1", "ttl_s": 60}),
        })
        .await
        .expect("child contested claim");
        assert_eq!(contested["acquired"], false);

        let child_vote = child_handlers.get("rlm.board.vote").unwrap();
        child_vote(crate::kernel::shared::HostRequestPayload {
            data: json!({"proposal_id": "p1", "choice": "yes"}),
        })
        .await
        .expect("child vote");

        let counts = board_contribution_counts(&shared).expect("ephemeral board contributions");
        assert_eq!(counts.get("sess-root"), Some(&1));
        assert_eq!(counts.get("sess-child"), Some(&1));

        let _ = std::fs::remove_dir_all(&shared_dir);
    }
}
