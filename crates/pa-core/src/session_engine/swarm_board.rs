use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::kernel::shared::{host_handler, HostRequestHandlers};
use crate::settings::storage::{atomic_write_with, AtomicWriteOptions};

pub const SWARM_BOARD_FILE_NAME: &str = "swarm-board.json";

pub const SWARM_BOARD_MAX_POSTS: usize = 2_000;

pub const SWARM_BOARD_READ_LIMIT_MAX: usize = 500;

pub const SWARM_BOARD_MAX_PROPOSALS: usize = 1_000;

pub const SWARM_BOARD_MAX_VOTERS_PER_PROPOSAL: usize = 256;

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as i64)
}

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
    fn evict_expired_claims(&mut self, now: i64) {
        self.claims.retain(|_, claim| claim.expires_at_ms > now);
    }

    fn latest_seq(&self) -> u64 {
        self.next_seq.saturating_sub(1)
    }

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

#[derive(Debug, Clone)]
pub struct BoardAuthor {
    pub name: Option<String>,
    pub session_id: String,
}

impl BoardAuthor {
    fn label(&self) -> &str {
        self.name.as_deref().unwrap_or(&self.session_id)
    }

    #[must_use]
    pub fn fixed_resolver(self) -> BoardAuthorResolver {
        Arc::new(move || {
            let author = self.clone();
            Box::pin(async move { author })
        })
    }
}

pub type BoardAuthorResolver =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = BoardAuthor> + Send>> + Send + Sync>;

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

fn normalize_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::ParentDir => {
                if matches!(
                    normalized.components().next_back(),
                    Some(std::path::Component::ParentDir)
                ) {
                    normalized.push(component.as_os_str());
                } else if !normalized.pop() {
                    // A bare Windows drive prefix (`C:`) is not a root: `..` stays so a
                    // drive-relative path keeps climbing; a filesystem root drops it.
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

#[must_use]
pub fn swarm_board_path(session_file: Option<&Path>) -> Option<PathBuf> {
    let file = session_file?;
    let header = crate::session::manager::read_session_header(file);
    swarm_board_path_with_header(file, header)
}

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

// The locked file discipline

struct BoardLock {
    file: std::fs::File,
}

impl Drop for BoardLock {
    fn drop(&mut self) {
        let _ = crate::platform::unlock_file(&self.file);
    }
}

fn board_lock_path(board: &Path) -> PathBuf {
    let mut path = board.as_os_str().to_os_string();
    path.push(".flock");
    PathBuf::from(path)
}

fn load_board(board: &Path) -> anyhow::Result<BoardStore> {
    match std::fs::read_to_string(board) {
        Ok(content) if content.trim().is_empty() => Ok(BoardStore::default()),
        Ok(content) => serde_json::from_str(&content)
            .map_err(|error| anyhow::anyhow!("read swarm board {}: {error}", board.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(BoardStore::default()),
        Err(error) => anyhow::bail!("read swarm board {}: {error}", board.display()),
    }
}

fn lock_board(board: &Path) -> anyhow::Result<BoardLock> {
    if let Some(parent) = board.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let lock_path = board_lock_path(board);
    let file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|error| {
            anyhow::anyhow!("open swarm board lock {}: {error}", lock_path.display())
        })?;
    crate::platform::lock_exclusive(&file)
        .map_err(|error| anyhow::anyhow!("lock swarm board {}: {error}", board.display()))?;
    Ok(BoardLock { file })
}

fn update_board<T>(
    board: &Path,
    operation: impl FnOnce(&mut BoardStore, i64) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let _lock = lock_board(board)?;
    let now = now_ms();
    let mut store = load_board(board)?;
    let result = operation(&mut store, now)?;
    let content = serde_json::to_string(&store)?;
    atomic_write_with(board, &content, AtomicWriteOptions::default())?;
    Ok(result)
}

fn read_board<T>(
    board: &Path,
    operation: impl FnOnce(&BoardStore) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let _lock = lock_board(board)?;
    let store = load_board(board)?;
    operation(&store)
}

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
    update_board(board, move |store, now| {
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
        if store.posts.len() > SWARM_BOARD_MAX_POSTS {
            let overflow = store.posts.len() - SWARM_BOARD_MAX_POSTS;
            store.posts.drain(..overflow);
        }
        Ok(json!({ "post": post, "updated": was_updated }))
    })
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
    anyhow::ensure!(
        (1..=SWARM_BOARD_READ_LIMIT_MAX).contains(&limit),
        "rlm.board.read limit must be between 1 and {SWARM_BOARD_READ_LIMIT_MAX}"
    );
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
    update_board(board, |store, now| {
        store.evict_expired_claims(now);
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

/// # Errors
///
/// Errors when the lock or the board file fails or the key is empty.
pub fn board_release(board: &Path, owner_session_id: &str, key: &str) -> anyhow::Result<Value> {
    anyhow::ensure!(
        !key.trim().is_empty(),
        "rlm.board release key must not be empty"
    );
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
    update_board(board, |store, now| {
        if !store.votes.contains_key(proposal_id) {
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
    read_board(board, |store| {
        Ok(board_tally_snapshot(store, proposal_id, quorum))
    })
}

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

        let polled = board_read(&board, Some("ops"), 3, 10).unwrap();
        assert_eq!(polled["posts"].as_array().unwrap().len(), 1);
        assert_eq!(polled["posts"][0]["seq"], 4);
        assert_eq!(polled["posts"][0]["message"], "the keyed status, revised");
        assert_eq!(polled["latest_seq"], 4);

        let all = board_read(&board, None, 0, 10).unwrap();
        let seqs: Vec<u64> = all["posts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|post| post["seq"].as_u64().unwrap())
            .collect();
        assert_eq!(seqs, [1, 2, 4]);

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
        drop(lock_board(&board).unwrap());
        let rival = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
            .unwrap();
        crate::platform::try_lock_exclusive(&rival).unwrap();
    }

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

    #[test]
    fn contribution_counts_fold_posts_and_votes_per_session() {
        let dir = tempfile::TempDir::new().unwrap();
        let board = board_file(dir.path());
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

        board_vote(&board, &author("worker-2"), "p1", "no", "").unwrap();
        let counts = board_contribution_counts(&board).unwrap();
        assert_eq!(counts.get("worker-2"), Some(&3));

        let fresh = tempfile::TempDir::new().unwrap();
        assert_eq!(
            board_contribution_counts(&fresh.path().join(SWARM_BOARD_FILE_NAME)),
            None
        );
    }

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

        let stolen = board_release(&board, "child-1", "lane-1").unwrap();
        assert_eq!(stolen["released"], false);
        let still_held = board_claim(&board, &author("child-1"), "lane-1", 60_000, "").unwrap();
        assert_eq!(still_held["acquired"], false);

        let released = board_release(&board, "root", "lane-1").unwrap();
        assert_eq!(released["released"], true);
        let taken = board_claim(&board, &author("child-1"), "lane-1", 60_000, "now mine").unwrap();
        assert_eq!(taken["acquired"], true);

        assert_eq!(
            board_release(&board, "root", "missing").unwrap()["released"],
            false
        );
    }

    #[test]
    fn expired_claim_lease_is_taken_over() {
        let dir = tempfile::TempDir::new().unwrap();
        let board = board_file(dir.path());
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
        assert_eq!(
            board_release(&board, "root", "lane-1").unwrap()["released"],
            false
        );
    }

    #[test]
    fn vote_is_idempotent_and_tally_reports_quorum_leader_and_ties() {
        let dir = tempfile::TempDir::new().unwrap();
        let board = board_file(dir.path());

        board_vote(&board, &author("root"), "p-1", "red", "cheap").unwrap();
        board_vote(&board, &author("child-1"), "p-1", "blue", "safe").unwrap();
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

        let error = board_vote(&board, &author("newcomer"), "p", "no", "")
            .unwrap_err()
            .to_string();
        assert!(error.contains("voter cap"), "{error}");

        let re_vote = board_vote(&board, &author("voter-0"), "p", "no", "").unwrap();
        assert_eq!(re_vote["vote"]["choice"], "no");
        let tally = board_tally(&board, "p", None).unwrap();
        assert_eq!(
            tally["counts"],
            json!({ "yes": SWARM_BOARD_MAX_VOTERS_PER_PROPOSAL - 1, "no": 1 })
        );
    }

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

        let tally = board_tally(&board, "proposal-0", None).unwrap();
        assert_eq!(tally["total_voters"], 0);
        board_vote(&board, &author("voter"), "proposal-0", "no", "").unwrap();
        let tally = board_tally(&board, "proposal-0", None).unwrap();
        assert_eq!(tally["counts"], json!({ "no": 1 }));
    }

    #[cfg(windows)]
    #[test]
    fn normalize_path_keeps_parent_dirs_after_a_bare_drive_prefix() {
        assert_eq!(normalize_path(Path::new("C:foo/..")), Path::new("C:"));
        assert_eq!(normalize_path(Path::new("C:foo/../..")), Path::new("C:.."));
        assert_eq!(normalize_path(Path::new("C:/a/../..")), Path::new("C:/"));
    }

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
        let store: BoardStore =
            serde_json::from_str(&std::fs::read_to_string(&board).unwrap()).unwrap();
        assert_eq!(store.claims.len(), 1);
        assert_eq!(store.claims["race-key"].owner_session_id, winner_id);
    }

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

    #[test]
    fn root_child_and_grandchild_resolve_the_same_board() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent = dir.path().join("agent");
        let sessions = agent.join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();

        let mut root_manager =
            crate::session::manager::SessionManager::persisted(dir.path(), &sessions);
        root_manager.new_session(&crate::session::manager::NewSessionOptions::default());
        root_manager.flush_now().unwrap();
        let root_file = root_manager.get_session_file().unwrap();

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
        assert_eq!(swarm_board_path(None), None);
    }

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

    #[test]
    fn deep_chains_resolve_the_true_root_and_cycles_terminate() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent = dir.path().join("agent");
        let sessions = agent.join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();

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

        let cycle_dir = agent.join("session-artifacts").join("cycle");
        let cycle_file = cycle_dir.join("cycle-self.jsonl");
        let mut cycle = crate::session::manager::SessionManager::persisted(dir.path(), &cycle_dir);
        cycle.new_session(&crate::session::manager::NewSessionOptions {
            id: Some("cycle-self".to_string()),
            parent_session: Some(cycle_file.display().to_string()),
            rlm_depth: Some(1),
        });
        cycle.flush_now().unwrap();
        assert!(swarm_board_path(Some(&cycle_file)).is_some());
    }

    #[test]
    fn fallback_header_never_rewinds_the_walk() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent = dir.path().join("agent");
        let sessions = agent.join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();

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

        assert_eq!(
            resolutions.load(std::sync::atomic::Ordering::SeqCst),
            5,
            "the three valid authoring calls plus the two invalid authoring calls resolved \
             the author; read, tally, and release never did"
        );
    }
}
