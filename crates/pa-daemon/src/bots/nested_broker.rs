//! The host-brokered nested spawn and delete queue.
//!
//! A `bots=true` bot's sandbox is guest-writable by a root daemon, so
//! nothing it writes is trusted. The guest side of this module appends
//! bounded declarative requests (a name and a prompt; never a network
//! rule, an owner label, or a capability) to `bots/nested-requests.jsonl`
//! and waits for the matching reply in `bots/nested-responses.jsonl`.
//! The host side polls those files over the guest link and executes each
//! request against the host's own registry, settings, and credential
//! planner, so a rewritten `nested.json` or request file changes nothing
//! about the sandbox that gets created.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use pa_types::daemon::DaemonCommand;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tokio::time::Instant;

use super::guest::GuestClient;
use super::registry::BotRecord;
use super::replies::GuestCommands;
use super::{manager_for, BotManager, BotSpec};

/// The guest refuses to queue more than this many unanswered requests, so
/// a runaway loop cannot grow the file without bound.
pub const MAX_PENDING_REQUESTS: usize = 64;
/// The most request lines one guest read or one host poll takes, so a
/// rewritten file full of lines cannot balloon either side's work.
const MAX_REQUEST_LINES: usize = 64;
/// The most bytes of the guest's requests file either side ever reads:
/// the file is guest-writable, so both reads are capped streams, never
/// whole-file allocations.
const MAX_REQUESTS_FILE_BYTES: u64 = 2 * 1024 * 1024;
/// The most bytes of requests one host poll accepts from the link before
/// deserializing them.
const MAX_REQUESTS_PAYLOAD_BYTES: usize = 4 * 1024 * 1024;
/// Hard per-field byte caps on a guest request: every field is bounded
/// before it is parsed or answered, so an oversized field is dropped or
/// refused instead of allocated.
const MAX_REQUEST_ID_BYTES: usize = 64;
const MAX_NAME_BYTES: usize = 64;
const MAX_PROMPT_BYTES: usize = 32 * 1024;
const MAX_MODEL_BYTES: usize = 128;
const MAX_THINKING_BYTES: usize = 32;
/// The most bytes of the guest's responses file either side ever reads:
/// a bounded tail, since only the newest answers matter.
const MAX_RESPONSES_FILE_BYTES: u64 = 1024 * 1024;
/// The most response lines either side parses from that tail.
const MAX_RESPONSE_LINES: usize = 512;
/// Answered responses kept in the file for late readers.
const KEPT_RESPONSES: usize = 256;
/// The broker task's poll cadence while the followed bot runs.
const BROKER_POLL: Duration = Duration::from_secs(2);
/// The wait cadence while the bot is paused or the record is missing.
const BROKER_IDLE: Duration = Duration::from_secs(5);
/// How long the guest waits for the owner daemon's reply.
pub const AWAIT_POLL: Duration = Duration::from_millis(500);

const REQUESTS_FILE: &str = "nested-requests.jsonl";
const RESPONSES_FILE: &str = "nested-responses.jsonl";
/// A malicious guest could inflate its child's subagent depth budget; the
/// host clamps it so a nested child can never out-nest the daemon's own
/// reasonable ceiling. Honest senders pass a small remainder.
const MAX_BROKERED_RLM_DEPTH: u64 = 32;

/// Every file access on the guest's request and response files runs under
/// one process-local lock: the enqueue, the poll, and the two link-served
/// reads and writes all live in the guest's daemon process.
fn file_lock() -> &'static Mutex<()> {
    static LOCK: std::sync::OnceLock<Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NestedRequest {
    pub request_id: String,
    #[serde(flatten)]
    pub kind: NestedRequestKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "kind")]
pub enum NestedRequestKind {
    Spawn {
        name: String,
        prompt: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thinking: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        github: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cpu: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        memory_gb: Option<u32>,
        rlm_max_depth: u64,
    },
    Delete {
        bot_id: String,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NestedOutcome {
    pub request_id: String,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot: Option<Value>,
}

impl NestedOutcome {
    fn failed(request_id: &str, error: String) -> Self {
        Self {
            request_id: request_id.to_string(),
            ok: false,
            bot_id: None,
            error: Some(error),
            bot: None,
        }
    }
}

/// The `ReadNestedRequests` reply, deserialized straight from the raw
/// frame bytes: the requests array streams through a bounded visitor,
/// so neither the envelope nor its payload is ever materialized as a
/// JSON value.
#[derive(Debug, Deserialize)]
struct ReadRequestsReply {
    success: bool,
    #[serde(default)]
    error: Option<String>,
    data: ReadRequestsData,
}

#[derive(Debug, Deserialize)]
struct ReadRequestsData {
    #[serde(deserialize_with = "bounded_requests")]
    requests: Vec<NestedRequest>,
}

/// Deserializes the guest's requests array element by element: the
/// count and every field cap are enforced while the array streams, so
/// an overcounted or oversized payload is refused mid-parse instead of
/// after it materializes.
fn bounded_requests<'de, D>(deserializer: D) -> std::result::Result<Vec<NestedRequest>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct BoundedRequests;
    impl<'de> serde::de::Visitor<'de> for BoundedRequests {
        type Value = Vec<NestedRequest>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("an array of nested requests")
        }

        fn visit_seq<A>(self, mut seq: A) -> std::result::Result<Self::Value, A::Error>
        where
            A: serde::de::SeqAccess<'de>,
        {
            let mut requests = Vec::new();
            while let Some(request) = seq.next_element::<NestedRequest>()? {
                if requests.len() == MAX_REQUEST_LINES {
                    return Err(serde::de::Error::custom(format!(
                        "the guest served more than {MAX_REQUEST_LINES} nested requests at once"
                    )));
                }
                if !request_within_caps(&request) {
                    return Err(serde::de::Error::custom(
                        "a nested request field is over its byte cap",
                    ));
                }
                requests.push(request);
            }
            Ok(requests)
        }
    }
    deserializer.deserialize_seq(BoundedRequests)
}

fn requests_path(agent_dir: &Path) -> PathBuf {
    agent_dir.join("bots").join(REQUESTS_FILE)
}

fn responses_path(agent_dir: &Path) -> PathBuf {
    agent_dir.join("bots").join(RESPONSES_FILE)
}

fn whole_lines(bytes: &[u8]) -> Vec<&[u8]> {
    bytes
        .split_inclusive(|byte| *byte == b'\n')
        .filter(|line| line.last() == Some(&b'\n'))
        .collect()
}

/// Whether every field of a request sits within its byte cap. Both the
/// guest read and the host poll check this before a request is answered.
fn request_within_caps(request: &NestedRequest) -> bool {
    let id_ok = !request.request_id.is_empty() && request.request_id.len() <= MAX_REQUEST_ID_BYTES;
    let fields_ok = match &request.kind {
        NestedRequestKind::Spawn {
            name,
            prompt,
            model,
            thinking,
            ..
        } => {
            name.len() <= MAX_NAME_BYTES
                && prompt.len() <= MAX_PROMPT_BYTES
                && model
                    .as_deref()
                    .is_none_or(|model| model.len() <= MAX_MODEL_BYTES)
                && thinking
                    .as_deref()
                    .is_none_or(|level| level.len() <= MAX_THINKING_BYTES)
        }
        NestedRequestKind::Delete { bot_id } => bot_id.len() <= MAX_REQUEST_ID_BYTES,
    };
    id_ok && fields_ok
}

fn read_requests_locked(agent_dir: &Path) -> Vec<NestedRequest> {
    use std::io::Read;
    let Ok(file) = std::fs::File::open(requests_path(agent_dir)) else {
        return Vec::new();
    };
    // A capped stream, never a whole-file read: a hostile guest's
    // oversized file yields at most the first cap of bytes and the first
    // cap of lines, and a line cut short by the cap never parses.
    let mut bytes = Vec::new();
    if std::io::Read::take(file, MAX_REQUESTS_FILE_BYTES)
        .read_to_end(&mut bytes)
        .is_err()
    {
        return Vec::new();
    }
    whole_lines(&bytes)
        .into_iter()
        .take(MAX_REQUEST_LINES)
        .filter_map(|line| serde_json::from_slice(line).ok())
        .filter(request_within_caps)
        .collect()
}

/// The last `cap` bytes of a file, with any partial head line dropped: a
/// bounded read of a file whose newest lines matter, never a
/// whole-file allocation.
fn read_tail(path: &Path, cap: u64) -> Vec<u8> {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(file) = std::fs::File::open(path) else {
        return Vec::new();
    };
    let Ok(len) = file.metadata().map(|metadata| metadata.len()) else {
        return Vec::new();
    };
    let mut reader = file;
    let mut bytes = Vec::new();
    if len > cap {
        if reader.seek(SeekFrom::Start(len - cap)).is_err() {
            return Vec::new();
        }
        if reader.take(cap).read_to_end(&mut bytes).is_err() {
            return Vec::new();
        }
        // The seek may have landed mid-line: that partial head is not a
        // whole line, so drop it the same way a torn line is dropped.
        match bytes.iter().position(|byte| *byte == b'\n') {
            Some(cut) => {
                bytes.drain(..=cut);
            }
            None => bytes.clear(),
        }
    } else if reader.take(cap).read_to_end(&mut bytes).is_err() {
        return Vec::new();
    }
    bytes
}

fn read_outcomes_locked(agent_dir: &Path) -> Vec<NestedOutcome> {
    let bytes = read_tail(&responses_path(agent_dir), MAX_RESPONSES_FILE_BYTES);
    let lines = whole_lines(&bytes);
    let over = lines.len().saturating_sub(MAX_RESPONSE_LINES);
    lines
        .into_iter()
        .skip(over)
        .filter_map(|line| serde_json::from_slice(line).ok())
        .collect()
}

fn append_line(path: &Path, line: &str) -> Result<()> {
    use std::io::Write;
    if let Some(dir) = path.parent() {
        pa_core::platform::perms::create_dir_all_private(dir)?;
    }
    let torn =
        std::fs::read(path).is_ok_and(|bytes| bytes.last().is_some_and(|byte| *byte != b'\n'));
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    // One write per line: O_APPEND keeps concurrent writers' lines whole.
    let prefix = if torn { "\n" } else { "" };
    file.write_all(format!("{prefix}{line}\n").as_bytes())?;
    file.sync_all()?;
    Ok(())
}

/// The guest enqueues a declarative request and gets the handle it can
/// wait on. Answered requests are compacted away so the file stays
/// bounded across a long-lived bot.
///
/// # Errors
pub fn enqueue(agent_dir: &Path, kind: NestedRequestKind) -> Result<NestedRequest> {
    let _held = file_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let requests = read_requests_locked(agent_dir);
    let answered: BTreeSet<String> = read_outcomes_locked(agent_dir)
        .into_iter()
        .map(|outcome| outcome.request_id)
        .collect();
    let pending = requests
        .iter()
        .filter(|request| !answered.contains(&request.request_id))
        .count();
    if pending >= MAX_PENDING_REQUESTS {
        bail!("the nested request queue is full: {pending} requests await the owner daemon");
    }
    let kept: Vec<&NestedRequest> = requests
        .iter()
        .filter(|request| !answered.contains(&request.request_id))
        .collect();
    if kept.len() < requests.len() {
        let mut text = String::new();
        for request in kept {
            text.push_str(&serde_json::to_string(request)?);
            text.push('\n');
        }
        crate::descriptor::write_file_atomic(&requests_path(agent_dir), &text)?;
    }
    let outcomes = read_outcomes_locked(agent_dir);
    if outcomes.len() > KEPT_RESPONSES {
        // One newline-terminated line per kept outcome: the reader takes
        // whole lines only, so a compaction without the separators would
        // fuse every kept outcome into one unreadable line.
        let mut text = String::new();
        for outcome in &outcomes[outcomes.len() - KEPT_RESPONSES..] {
            text.push_str(&serde_json::to_string(outcome)?);
            text.push('\n');
        }
        crate::descriptor::write_file_atomic(&responses_path(agent_dir), &text)?;
    }
    let request = NestedRequest {
        request_id: format!("nreq_{}", uuid::Uuid::new_v4().simple()),
        kind,
    };
    append_line(&requests_path(agent_dir), &serde_json::to_string(&request)?)?;
    Ok(request)
}

/// The guest waits for the owner daemon's reply to its request.
///
/// # Errors
pub async fn await_outcome(
    agent_dir: &Path,
    request_id: &str,
    timeout: Duration,
) -> Result<NestedOutcome> {
    let deadline = Instant::now() + timeout;
    loop {
        {
            let _held = file_lock()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(outcome) = read_outcomes_locked(agent_dir)
                .into_iter()
                .find(|outcome| outcome.request_id == request_id)
            {
                return Ok(outcome);
            }
        }
        if Instant::now() >= deadline {
            bail!(
                "the owner daemon did not answer this nested request within {timeout:?}; it \
                 may be offline. Retry once the owner's daemon is reachable."
            );
        }
        tokio::time::sleep(AWAIT_POLL).await;
    }
}

/// Serves the host's read of the guest's pending requests over the link.
///
/// # Errors
pub fn read_requests(agent_dir: &Path) -> Result<Vec<NestedRequest>> {
    let _held = file_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    Ok(read_requests_locked(agent_dir))
}

/// Serves the host's reply write over the link.
///
/// # Errors
pub fn append_responses(agent_dir: &Path, outcomes: &[NestedOutcome]) -> Result<()> {
    let _held = file_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for outcome in outcomes {
        append_line(&responses_path(agent_dir), &serde_json::to_string(outcome)?)?;
    }
    Ok(())
}

/// The host's processed-request guard: a request id is written BEFORE the
/// request executes, so a crash between marking and replying never runs
/// the same spawn twice.
///
/// The guard is a fixed-size approximate set, not a rolling list of ids.
/// A rolling window forgets its oldest entry after a few hundred marks,
/// so a guest that floods a few hundred bogus ids could replay an early
/// request once the window rolled past it. A fixed filter never forgets:
/// a processed id stays processed for the life of the parent bot. The
/// trade is a small false-positive rate, which only makes the host
/// refuse a fresh request the guest can retry under a new id — it never
/// lets a replay through.
const PROCESSED_WORDS: usize = 8 * 1024;
const PROCESSED_HASHES: usize = 3;

#[derive(Debug)]
struct Processed {
    words: Vec<u64>,
}

impl Default for Processed {
    fn default() -> Self {
        Self {
            words: vec![0; PROCESSED_WORDS],
        }
    }
}

impl Processed {
    fn hash_indices(request_id: &str) -> [usize; PROCESSED_HASHES] {
        let mut seeds = [
            0xcbf2_9ce4_8422_2325_u64,
            0x9e37_79b9_7f4a_7c15,
            0x8a22_9d4f_1cbe_6ce1,
        ];
        for byte in request_id.as_bytes() {
            for seed in &mut seeds {
                *seed ^= u64::from(*byte);
                *seed = seed.wrapping_mul(0x100_0000_01b3);
            }
        }
        let bits = PROCESSED_WORDS * 64;
        seeds.map(|seed| (seed % bits as u64) as usize)
    }

    fn contains(&self, request_id: &str) -> bool {
        Self::hash_indices(request_id)
            .iter()
            .all(|index| self.words[index / 64] & (1 << (index % 64)) != 0)
    }

    fn mark(&mut self, request_id: &str) {
        for index in Self::hash_indices(request_id) {
            self.words[index / 64] |= 1 << (index % 64);
        }
    }

    fn encode(&self) -> String {
        use base64::Engine as _;
        let mut bytes = Vec::with_capacity(self.words.len() * 8);
        for word in &self.words {
            bytes.extend_from_slice(&word.to_le_bytes());
        }
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    fn decode(encoded: &str) -> Option<Self> {
        use base64::Engine as _;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .ok()?;
        if bytes.len() != PROCESSED_WORDS * 8 {
            return None;
        }
        let words = bytes
            .as_chunks::<8>()
            .0
            .iter()
            .map(|chunk| u64::from_le_bytes(*chunk))
            .collect();
        Some(Self { words })
    }
}

/// The cursor file's shape. `filter` is the current base64 bitmap;
/// `processed` is the pre-filter rolling list, folded into the bitmap on
/// load so an upgrade never reopens a replay window.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProcessedFile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    filter: Option<String>,
    #[serde(default, skip_serializing, rename = "processed")]
    legacy: Vec<String>,
}

fn processed_path(agent_dir: &Path, parent_bot_id: &str) -> PathBuf {
    agent_dir
        .join("bots")
        .join("nested-broker")
        .join(format!("{parent_bot_id}.json"))
}

fn load_processed(agent_dir: &Path, parent_bot_id: &str) -> Processed {
    let Some(text) = std::fs::read_to_string(processed_path(agent_dir, parent_bot_id)).ok() else {
        return Processed::default();
    };
    let Ok(file) = serde_json::from_str::<ProcessedFile>(&text) else {
        return Processed::default();
    };
    let mut processed = file
        .filter
        .as_deref()
        .and_then(Processed::decode)
        .unwrap_or_default();
    for id in file.legacy {
        processed.mark(&id);
    }
    processed
}

fn save_processed(agent_dir: &Path, parent_bot_id: &str, processed: &Processed) -> Result<()> {
    let path = processed_path(agent_dir, parent_bot_id);
    if let Some(dir) = path.parent() {
        pa_core::platform::perms::create_dir_all_private(dir)?;
    }
    let file = ProcessedFile {
        filter: Some(processed.encode()),
        legacy: Vec::new(),
    };
    crate::descriptor::write_file_atomic(&path, &serde_json::to_string(&file)?)
}

/// Reads the guest's pending requests over the link, executes each one
/// authoritatively on the host, and writes the replies back. Already
/// processed request ids are answered without running again, so a replay
/// never double-spawns.
///
/// # Errors
pub(super) async fn process_pending<G: GuestCommands>(
    agent_dir: &Path,
    manager: &BotManager,
    parent_bot_id: &str,
    guest: &mut G,
) -> Result<usize> {
    // The reply rides the guest link, so a hostile guest daemon could
    // serve any shape or size: the raw frame is capped on the wire, and
    // the requests stream through a bounded visitor while parsing, so
    // no payload is ever materialized as a JSON value.
    let raw = guest.read_nested_requests_raw().await?;
    if raw.len() > MAX_REQUESTS_PAYLOAD_BYTES {
        bail!("the guest's nested request reply is {} bytes", raw.len());
    }
    let reply: ReadRequestsReply = serde_json::from_slice(&raw)
        .map_err(|error| anyhow!("the guest's nested request reply is malformed: {error}"))?;
    if !reply.success {
        bail!(
            "the guest refused the nested request read: {}",
            reply.error.as_deref().unwrap_or("no reason given")
        );
    }
    let requests = reply.data.requests;
    let mut processed = load_processed(agent_dir, parent_bot_id);
    let mut outcomes = Vec::new();
    // The accepted batch is collected first: every fresh id is marked
    // in the replay filter and the bitmap is persisted once, off the
    // async executor, before any request in the batch runs. A crash
    // between marking and replying therefore never re-runs a request,
    // and one poll costs one bitmap write, not one per request.
    let mut fresh: Vec<NestedRequest> = Vec::new();
    let mut batch_ids: BTreeSet<String> = BTreeSet::new();
    for request in requests {
        if processed.contains(&request.request_id) || !batch_ids.insert(request.request_id.clone())
        {
            outcomes.push(NestedOutcome::failed(
                &request.request_id,
                "this request was already processed; send a new one".to_string(),
            ));
            continue;
        }
        fresh.push(request);
    }
    if !fresh.is_empty() {
        for request in &fresh {
            processed.mark(&request.request_id);
        }
        let agent_dir = agent_dir.to_path_buf();
        let parent_bot_id = parent_bot_id.to_string();
        tokio::task::spawn_blocking(move || save_processed(&agent_dir, &parent_bot_id, &processed))
            .await
            .context("the replay filter persist failed")??;
    }
    let mut executed = 0;
    for request in fresh {
        let outcome = execute(agent_dir, manager, parent_bot_id, request).await;
        if outcome.ok {
            executed += 1;
        }
        outcomes.push(outcome);
    }
    if !outcomes.is_empty() {
        let responses = outcomes
            .iter()
            .map(serde_json::to_value)
            .collect::<std::result::Result<Vec<Value>, _>>()?;
        guest
            .command(&DaemonCommand::WriteNestedResponses {
                id: None,
                responses,
                rest: Map::default(),
            })
            .await?;
    }
    Ok(executed)
}

/// Executes one guest request against the host's own registry and
/// settings. Nothing the guest wrote (nested.json, the request row, or
/// the response file) can raise a cap, relabel a sandbox, or steer a
/// network rule: every value here comes from the host.
async fn execute(
    agent_dir: &Path,
    manager: &BotManager,
    parent_bot_id: &str,
    request: NestedRequest,
) -> NestedOutcome {
    let request_id = request.request_id.clone();
    let fail = |error: String| NestedOutcome::failed(&request_id, error);
    let Some(parent) = manager.get(parent_bot_id) else {
        return fail(format!(
            "the parent bot {parent_bot_id} is unknown to the owner daemon"
        ));
    };
    let kind_may_not = "this bot may not spawn or delete bots: its owner spawned it without \
         bots=True, and bots nest two levels deep (owner -> bot -> bot). Ask the owner to \
         respawn it with rlm.spawn(..., target=\"sandbox\", bots=True)";
    match request.kind {
        NestedRequestKind::Spawn {
            name,
            prompt,
            model,
            thinking,
            github,
            cpu,
            memory_gb,
            rlm_max_depth,
        } => {
            if !parent.bots {
                return fail(kind_may_not.to_string());
            }
            if parent.parent_bot_id.is_some() {
                return fail(
                    "bots nest two levels deep (owner -> bot -> bot), so a bot's children \
                     never spawn bots"
                        .to_string(),
                );
            }
            let name = name.trim().to_string();
            if name.is_empty() {
                return fail("the requested bot name is empty".to_string());
            }
            if super::has_control_chars(&name) {
                return fail("the requested bot name contains control characters".to_string());
            }
            if manager
                .list()
                .iter()
                .any(|bot| bot.owner_session_id == parent.owner_session_id && bot.name == name)
            {
                return fail(format!(
                    "a bot named \"{name}\" already exists for this session"
                ));
            }
            let github = match github {
                Some(true) if !parent.github => {
                    return fail(
                        "this bot has no GitHub access to pass on: it was spawned without \
                         github. Spawn the child without github."
                            .to_string(),
                    );
                }
                Some(wanted) => wanted,
                None => parent.github,
            };
            if let Err(error) = manager.assert_within_size_caps(cpu, memory_gb).await {
                return fail(format!("{error:#}"));
            }
            let (github, git_identity) = match super::github::for_spawn(agent_dir, Some(github)) {
                Ok(resolved) => resolved,
                Err(error) => return fail(format!("{error:#}")),
            };
            let spec = BotSpec {
                bot_id: uuid::Uuid::new_v4().to_string(),
                name: name.clone(),
                // The top owner's session: the same owner a mirrored child
                // row carries, so the owner's bot list and cap count it.
                owner_session_id: parent.owner_session_id.clone(),
                model,
                thinking,
                prompt: prompt.clone(),
                github,
                git_identity,
                bots: false,
                cpu,
                memory_gb,
            };
            let max_bots = match read_max_bots(agent_dir).await {
                Ok(max_bots) => max_bots,
                Err(error) => return fail(format!("{error:#}")),
            };
            let owned = match manager.owner_bot_ids(&parent.owner_session_id).await {
                Ok(owned) => owned,
                Err(error) => return fail(format!("{error:#}")),
            };
            let _slot = match super::commands::reserve_owner_slot(
                &parent.owner_session_id,
                &spec.bot_id,
                &owned,
                max_bots,
            ) {
                Ok(slot) => slot,
                Err(error) => return fail(format!("{error:#}")),
            };
            let started = async {
                let record = manager.spawn_brokered_child(&spec, &parent).await?;
                let owned_now = manager.owner_bot_ids(&parent.owner_session_id).await?;
                if owned_now.len() > max_bots {
                    bail!(
                        "the owner's bot list filled while this bot started: {} of \
                         bots.maxBots {max_bots}",
                        owned_now.len()
                    );
                }
                super::commands::hand_off_task(
                    manager,
                    &record,
                    &prompt,
                    rlm_max_depth.min(MAX_BROKERED_RLM_DEPTH),
                )
                .await?;
                anyhow::Ok(record)
            }
            .await;
            match started {
                Ok(record) => {
                    let row = super::commands::bot_row(&record, false, &[], record.bots);
                    NestedOutcome {
                        request_id,
                        ok: true,
                        bot_id: Some(record.bot_id),
                        error: None,
                        bot: Some(row),
                    }
                }
                Err(error) => {
                    let cleanup = match manager.delete(&spec.bot_id).await {
                        Ok(()) => "the failed bot was deleted".to_string(),
                        Err(delete_error) => {
                            format!("the failed bot could not be deleted: {delete_error:#}")
                        }
                    };
                    fail(format!("the bot did not start: {error:#}; {cleanup}"))
                }
            }
        }
        NestedRequestKind::Delete { bot_id } => {
            if !parent.bots {
                return fail(kind_may_not.to_string());
            }
            let Some(target) = manager.get(&bot_id) else {
                return fail(format!("Unknown bot: {bot_id}"));
            };
            if target.parent_bot_id.as_deref() != Some(parent_bot_id) {
                return fail(format!(
                    "the bot {} is not this bot's child; a bot may delete only its own children",
                    target.name
                ));
            }
            match tokio::time::timeout(super::commands::BOT_DEADLINE, manager.delete(&bot_id)).await
            {
                Ok(Ok(())) => NestedOutcome {
                    request_id,
                    ok: true,
                    bot_id: Some(bot_id),
                    error: None,
                    bot: None,
                },
                Ok(Err(error)) => fail(format!("{error:#}")),
                Err(_) => fail(format!(
                    "the bot was not deleted within {:?}",
                    super::commands::BOT_DEADLINE
                )),
            }
        }
    }
}

async fn read_max_bots(agent_dir: &Path) -> Result<usize> {
    let agent_dir = agent_dir.to_path_buf();
    tokio::task::spawn_blocking(move || {
        Ok(
            pa_core::settings::SettingsManager::create(&agent_dir, &agent_dir).get_bots_max_bots()
                as usize,
        )
    })
    .await
    .context("the bots.maxBots read failed")?
}

fn broker_live() -> &'static Mutex<std::collections::BTreeSet<String>> {
    static LIVE: std::sync::OnceLock<Mutex<std::collections::BTreeSet<String>>> =
        std::sync::OnceLock::new();
    LIVE.get_or_init(|| Mutex::new(std::collections::BTreeSet::new()))
}

/// Starts the broker poll task for a followed `bots=true` bot, if it is
/// not already running. The task exits when the record is gone or loses
/// its `bots` grant, and idles while the bot is paused.
pub(super) fn ensure_broker(agent_dir: &Path, bot_id: &str) {
    {
        let mut live = broker_live()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !live.insert(bot_id.to_string()) {
            return;
        }
    }
    let agent_dir = agent_dir.to_path_buf();
    let bot_id = bot_id.to_string();
    tokio::spawn(async move {
        loop {
            let manager = match manager_for(&agent_dir) {
                Ok(manager) => manager,
                Err(error) => {
                    eprintln!("pa-daemon: bots: {bot_id}: the nested broker stopped: {error:#}");
                    break;
                }
            };
            let Some(record) = manager.get(&bot_id) else {
                break;
            };
            if !record.bots {
                break;
            }
            if record.status != super::BotStatus::Running {
                tokio::time::sleep(BROKER_IDLE).await;
                continue;
            }
            if let Err(error) = run_once(&agent_dir, &manager, &record).await {
                eprintln!("pa-daemon: bots: {bot_id}: the nested request poll failed: {error:#}");
                tokio::time::sleep(BROKER_IDLE).await;
                continue;
            }
            tokio::time::sleep(BROKER_POLL).await;
        }
        broker_live()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&bot_id);
    });
}

async fn run_once(agent_dir: &Path, manager: &BotManager, record: &BotRecord) -> Result<()> {
    let mut client = GuestClient::connect(manager, record)
        .await
        .context("the guest link could not open")?;
    process_pending(agent_dir, manager, &record.bot_id, &mut client).await?;
    Ok(())
}

#[cfg(test)]
#[path = "nested_broker_tests.rs"]
mod tests;
