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
/// memory) and before writing. This is the hard bound on the board: the
/// post, vote, and field caps alone allow a larger file, so a full board
/// refuses writes that would grow it.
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

/// The most distinct `@mentions` one post may wake, bounding per-post wake fan-out.
pub const SWARM_BOARD_MAX_MENTIONS_PER_POST: usize = 16;

/// Extract `@mention` names from one board message in first-seen order,
/// deduplicated and capped at [`SWARM_BOARD_MAX_MENTIONS_PER_POST`].
///
/// A mention is an `@` at a word boundary (the preceding byte is neither an
/// ASCII word byte nor another `@`) followed by one or more of `[A-Za-z0-9_-]`.
/// Emails such as `foo@bar.com` never match.
#[must_use]
pub fn parse_board_mentions(message: &str) -> Vec<String> {
    let bytes = message.as_bytes();
    let mut mentions: Vec<String> = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] != b'@' {
            index += 1;
            continue;
        }
        let boundary = index == 0
            || !(bytes[index - 1].is_ascii_alphanumeric()
                || bytes[index - 1] == b'_'
                || bytes[index - 1] == b'@');
        let start = index + 1;
        let mut end = start;
        while end < bytes.len()
            && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_' || bytes[end] == b'-')
        {
            end += 1;
        }
        if boundary && end > start {
            let name = message[start..end].to_string();
            if !mentions.contains(&name) {
                if mentions.len() == SWARM_BOARD_MAX_MENTIONS_PER_POST {
                    return mentions;
                }
                mentions.push(name);
            }
        }
        index = end.max(index + 1);
    }
    mentions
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
/// durable session file). One dedicated temp subdirectory per tree — named
/// for the current user (the daemon socket dir's `prime-agent-<uid>`
/// shape, so users on a shared machine never collide on or contend for one
/// board directory) and a sanitized tree id (a `UUIDv7` session id, so the
/// name is not guessable) — keeps the board JSON, lock sidecar, and atomic
/// write temp files co-located. The directory is created lazily on first
/// `rlm.board.*` use, owner-only (see [`lock_board`]), and the tree root that
/// minted the path removes it on teardown ([`remove_ephemeral_board_dir`]).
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
    #[cfg(unix)]
    let user = crate::platform::process::current_user_id().to_string();
    #[cfg(not(unix))]
    let user = "user".to_string();
    let dir_name = if safe_id.is_empty() {
        format!("prime-agent-board-{user}")
    } else {
        format!("prime-agent-board-{user}-{safe_id}")
    };
    std::env::temp_dir()
        .join(dir_name)
        .join(SWARM_BOARD_FILE_NAME)
}

/// Remove the dedicated directory of an [`ephemeral_swarm_board_path`] board.
/// Only the tree root that minted the path calls this, after its descendants
/// closed; descendants inherit the path and never remove it. A board that was
/// never used has no directory, so a missing one is not an error.
pub fn remove_ephemeral_board_dir(board_path: &Path) {
    if let Some(dir) = board_path.parent() {
        let _ = std::fs::remove_dir_all(dir);
    }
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

/// Create or validate a board directory as the current user's private dir:
/// a real directory (never a symlink stand-in), owned by this uid, mode
/// `0700`. Ephemeral boards live under the shared temp dir, so another
/// local user must not be able to pre-create a stand-in directory and open
/// the `0644`-mode lock sidecar inside it — every later board request would
/// then block in [`lock_board`]. A stand-in is refused with an error before
/// any lock is taken; the same discipline guards the durable board's
/// artifact dir (the daemon socket dir's `prepare_owned_socket_dir` shape).
/// Windows relies on the per-user `%TEMP%` and profile ACLs.
fn ensure_owner_only_board_dir(dir: &Path) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        crate::platform::perms::create_dir_all_private(dir)?;
        let metadata = std::fs::symlink_metadata(dir)?;
        anyhow::ensure!(
            metadata.is_dir(),
            "swarm board directory is a symlink or not a directory: {}",
            dir.display()
        );
        let uid = crate::platform::process::current_user_id();
        anyhow::ensure!(
            metadata.uid() == uid,
            "swarm board directory {} is owned by uid {}, not the current user (uid {uid})",
            dir.display(),
            metadata.uid()
        );
        crate::platform::perms::restrict_dir(dir)?;
    }
    #[cfg(not(unix))]
    {
        // Windows: inherited ACLs carry the access decision.
        std::fs::create_dir_all(dir)?;
    }
    Ok(())
}

/// Acquire the board's exclusive cross-process OS advisory lock. The
/// parent (the session's artifact dir) is created first, owner-only, so
/// the very first request on a fresh root session — a read as much as a
/// write — never fails with `NotFound` on the missing directory and never
/// locks through a directory another user could read or pre-create.
fn lock_board(board: &Path) -> anyhow::Result<BoardLock> {
    if let Some(parent) = board.parent() {
        ensure_owner_only_board_dir(parent)?;
    }
    let lock_path = board_lock_path(board);
    // The sidecar holds no content — the OS lock rides the open file
    // description — so an existing file is never truncated. It is created
    // owner-only (`0600`), matching the board file's private write mode.
    let mut open = std::fs::OpenOptions::new();
    open.create(true).read(true).write(true).truncate(false);
    crate::platform::perms::set_private_mode(&mut open);
    let file = open.open(&lock_path).map_err(|error| {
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
/// One consistent in-memory snapshot of the swarm board for reuse across
/// batched read and tally operations without re-locking or re-parsing.
#[derive(Debug, Clone)]
pub struct BoardSnapshot(BoardStore);

/// Load one consistent snapshot of the swarm board.
///
/// # Errors
///
/// Errors when the board file lock or JSON parse fails.
pub fn load_board_snapshot(board: &Path) -> anyhow::Result<BoardSnapshot> {
    read_board(board, |store| Ok(BoardSnapshot(store.clone())))
}

/// Serve `rlm.board.read` from an already-loaded [`BoardSnapshot`].
///
/// # Errors
///
/// Errors when `limit` is out of bounds.
pub fn board_read_from_snapshot(
    snapshot: &BoardSnapshot,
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
    let store = &snapshot.0;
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
}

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
    let snapshot = load_board_snapshot(board)?;
    board_read_from_snapshot(&snapshot, topic, since_seq, limit)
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
/// Serve `rlm.board.tally` from an already-loaded [`BoardSnapshot`].
///
/// # Errors
///
/// Errors when `proposal_id` is empty.
pub fn board_tally_from_snapshot(
    snapshot: &BoardSnapshot,
    proposal_id: &str,
    quorum: Option<usize>,
) -> anyhow::Result<Value> {
    anyhow::ensure!(
        !proposal_id.trim().is_empty(),
        "rlm.board tally proposal_id must not be empty"
    );
    ensure_field_cap("rlm.board.tally", "proposal_id", proposal_id)?;
    Ok(board_tally_snapshot(&snapshot.0, proposal_id, quorum))
}

/// # Errors
///
/// Errors when the lock or the board file fails or the proposal id is
/// empty.
pub fn board_tally(
    board: &Path,
    proposal_id: &str,
    quorum: Option<usize>,
) -> anyhow::Result<Value> {
    let snapshot = load_board_snapshot(board)?;
    board_tally_from_snapshot(&snapshot, proposal_id, quorum)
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
/// One committed board post handed to the host's post hook so it can wake
/// `@mentioned` workers (see [`parse_board_mentions`]).
#[derive(Debug, Clone)]
pub struct BoardPostEvent {
    pub topic: String,
    pub author: String,
    pub author_session_id: String,
    pub message: String,
    pub seq: u64,
}

/// Post-commit hook invoked once per successful `rlm.board.post`.
pub type BoardPostHook =
    Arc<dyn Fn(BoardPostEvent) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

pub fn register_board_host_handlers(
    board: Option<&Path>,
    session_id: &str,
    resolve_author: &BoardAuthorResolver,
    handlers: &mut HostRequestHandlers,
) {
    register_board_host_handlers_with_hook(board, session_id, resolve_author, None, handlers);
}

pub fn register_board_host_handlers_with_hook(
    board: Option<&Path>,
    session_id: &str,
    resolve_author: &BoardAuthorResolver,
    post_hook: Option<&BoardPostHook>,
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
        let post_hook = post_hook.cloned();
        handlers.register(
            request_type,
            host_handler(move |payload| {
                let board = board.clone();
                let resolve_author = Arc::clone(&resolve_author);
                let session_id = session_id.clone();
                let post_hook = post_hook.clone();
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
                    let outcome = tokio::task::spawn_blocking(move || {
                        handle_board_host_request(
                            request_type,
                            &data,
                            board.as_deref(),
                            author.as_ref(),
                            &session_id,
                        )
                    })
                    .await
                    .map_err(|error| anyhow::anyhow!("Swarm board request failed: {error}"))??;
                    if request_type == "rlm.board.post" {
                        if let Some(hook) = post_hook {
                            if let Some(event) = board_post_event(&outcome) {
                                hook(event).await;
                            }
                        }
                    }
                    Ok(outcome)
                })
            }),
        );
    }
}

#[must_use]
fn board_post_event(outcome: &Value) -> Option<BoardPostEvent> {
    let post = outcome.get("post")?;
    Some(BoardPostEvent {
        topic: post.get("topic")?.as_str()?.to_string(),
        author: post.get("author")?.as_str()?.to_string(),
        author_session_id: post.get("author_session_id")?.as_str()?.to_string(),
        message: post.get("message")?.as_str()?.to_string(),
        seq: post.get("seq")?.as_u64()?,
    })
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
mod tests;
