//! Two-way sync of the global harness state between the owner and a bot,
//! with the bot's proposals quarantined.
//!
//! The owner's global harness (`<agent_dir>/harness/harness_state.json`)
//! travels into the bot at spawn and wake, and the bot's own global
//! refinements merge back after each settled turn. A per-bot base file
//! records the entry versions of the guest file at its last sync, so the
//! three-way merge in `pa-core` can tell a bot's new entry from a stale
//! copy of one the owner deleted. Every step is best effort: a failed
//! sync logs one warning and never blocks a spawn, wake, or delivery
//! (the same contract as the relay wake-up sync).
//!
//! What merges back is quarantined. A bot is untrusted prompt input: the
//! only entries it may add to the owner's global state are factual
//! `memory` entries, forced into a `bots/<bot>` path namespace, tagged
//! with the bot's provenance, and capped per bot. Its `prompt`, `skill`,
//! `subagent`, and `factory` entries never enter the owner's state —
//! they wait in an inactive per-bot review queue on this machine until
//! the owner approves one. The bot's own refinement history never enters
//! the owner's either, so a guest event dated in the future cannot evict
//! the owner's own history. A bot never overwrites or deletes an entry
//! the owner authored, and its quarantined entries stay in its own copy
//! of the state, so a pending review never wipes the bot's own work.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use pa_core::platform::lock_dir::LockDir;
use pa_core::refinement::merge::{
    entry_versions, kind_from_key_name, merge_harness_states, merged_refinements,
};
use pa_core::refinement::{
    empty_harness_state, get_global_harness_state_dir, get_harness_state_path,
    update_harness_state, HarnessEntry, HarnessScope, HarnessState, RefinementKind,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::time::Instant;

use super::manager::check_exit;
use super::platform::PlatformError;
use super::{sha256_hex, BotManager, BotRecord};

/// The bot's global harness state file: the guest daemon's agent dir,
/// never a session-local one and never a credential.
pub(crate) const GUEST_HARNESS_STATE: &str = "/root/.prime/agent/harness/harness_state.json";
/// The temp path a push uploads to; it sits in the same directory, so the
/// move onto the state file is one atomic rename.
const GUEST_HARNESS_TMP: &str = "/root/.prime/agent/harness/.harness_state.json.sync";
/// What the probe prints when the bot has no state file yet.
pub(crate) const NO_STATE_MARKER: &str = "__NO_STATE__";
/// How long a post-settle pull may take end to end.
/// The most bytes a guest harness state file may hold before its
/// download is refused: far above a real global state, and far below
/// the platform's generic download ceiling, so a hostile guest cannot
/// make the owner buffer or parse a giant file.
const MAX_GUEST_HARNESS_BYTES: usize = 2 * 1024 * 1024;
const PULL_BUDGET: Duration = Duration::from_mins(2);

/// The sha256 probe. It also creates the harness directory, so the
/// upload that follows it always has somewhere to land.
pub(crate) const HARNESS_PROBE_SCRIPT: &str = r#"p="$PA_HARNESS_STATE"
mkdir -p "$(dirname "$p")"
if [ -f "$p" ]; then sha256sum "$p" | cut -d' ' -f1; else echo __NO_STATE__; fi
"#;

/// Moves an uploaded temp file onto the state file and seals its mode.
/// The move happens only while the state file still holds the bytes the
/// merge was built from: a guest write that landed mid-sync makes the
/// script exit 3, so the sync retries on the newer state instead of
/// burying it.
pub(crate) const HARNESS_MOVE_SCRIPT: &str = r#"p="$PA_HARNESS_STATE"
mkdir -p "$(dirname "$p")"
if [ -n "$PA_EXPECTED_SHA" ]; then
  [ -f "$p" ] && [ "$(sha256sum "$p" | cut -d' ' -f1)" = "$PA_EXPECTED_SHA" ] || exit 3
else
  [ ! -e "$p" ] || exit 3
fi
mv -f "$PA_HARNESS_TMP" "$p"
chmod 600 "$p"
"#;

/// The per-bot sync base: the entry versions of the guest file at its
/// last sync, and that file's sha256. Written atomically next to the
/// registry; removed when the bot is deleted.
#[derive(Debug, Default, Serialize, Deserialize)]
struct SyncBase {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_synced_sha256: Option<String>,
    #[serde(default)]
    versions: BTreeMap<String, BTreeMap<String, u64>>,
}

impl SyncBase {
    fn load(agent_dir: &Path, bot_id: &str) -> Self {
        let path = base_path(agent_dir, bot_id);
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Self::default();
            }
            Err(error) => {
                eprintln!(
                    "pa-daemon: bots: {bot_id}: the harness sync base is unreadable, resyncing: {error}"
                );
                return Self::default();
            }
        };
        serde_json::from_str(&text).unwrap_or_else(|error| {
            eprintln!(
                "pa-daemon: bots: {bot_id}: the harness sync base is unreadable, resyncing: {error}"
            );
            Self::default()
        })
    }

    fn save(&self, agent_dir: &Path, bot_id: &str) -> Result<()> {
        let path = base_path(agent_dir, bot_id);
        if let Some(parent) = path.parent() {
            pa_core::platform::perms::create_dir_all_private(parent)?;
        }
        crate::descriptor::write_file_atomic(&path, &serde_json::to_string(self)?)
    }

    /// Record `state` as the guest file's content, sealed by `sha256`.
    /// Entries the state no longer lists keep their last recorded
    /// version: that tombstone is what keeps an older checkpoint from
    /// resurrecting an entry the owner deleted.
    fn recorded_as(&mut self, state: &HarnessState, sha256: String) {
        self.last_synced_sha256 = Some(sha256);
        for ((kind, id), version) in entry_versions(state) {
            self.versions
                .entry(kind_key(kind).to_string())
                .or_default()
                .insert(id, version);
        }
    }

    /// The recorded versions as the merge's base map.
    fn version_map(&self) -> BTreeMap<(RefinementKind, String), u64> {
        self.versions
            .iter()
            .flat_map(|(kind, entries)| {
                entries
                    .iter()
                    .map(move |(id, version)| ((kind_from_key_name(kind), id.clone()), *version))
            })
            .collect()
    }
}

/// A sync base file lives under the agent dir, next to the spawns marker.
/// An id that could escape the directory (a forged `../` path) names a
/// file under the directory root instead, so it never touches another
/// file.
fn base_path(agent_dir: &Path, bot_id: &str) -> std::path::PathBuf {
    let name = if super::is_valid_bot_id(bot_id) {
        format!("{bot_id}.json")
    } else {
        format!("{}.json", super::sha256_hex(bot_id.as_bytes()))
    };
    agent_dir.join("bots").join("harness-sync").join(name)
}

/// Drop a bot's sync base. A missing file is success; a failed removal
/// only warns, so a delete never fails on it.
pub(crate) fn remove_base(agent_dir: &Path, bot_id: &str) {
    if let Err(error) = std::fs::remove_file(base_path(agent_dir, bot_id)) {
        if error.kind() != std::io::ErrorKind::NotFound {
            eprintln!("pa-daemon: bots: {bot_id}: the harness sync base removal failed: {error}");
        }
    }
}

/// The most memory entries one bot may hold in the owner's global state.
const MAX_BOT_MEMORY_ENTRIES: usize = 64;
/// The most bytes of memory entries one bot may hold in the owner's
/// global state, so a noisy bot cannot bloat it.
const MAX_BOT_MEMORY_BYTES: usize = 256 * 1024;
/// The kinds a bot may never write into the owner's global state: every
/// kind but memory. These wait in the review queue instead.
const QUARANTINED_KINDS: [RefinementKind; 4] = [
    RefinementKind::Prompt,
    RefinementKind::Skill,
    RefinementKind::Subagent,
    RefinementKind::Factory,
];

/// One bot's path namespace under `bots/`: its name slug plus an
/// immutable id-derived suffix, so two bots whose names slug to the same
/// segment (`alpha!` and `alpha@`) never share a namespace, and no bot
/// can file under another bot's segment.
fn bot_namespace(bot_id: &str, bot_name: &str) -> String {
    format!("bots/{}-{}", bot_path_slug(bot_name), bot_path_id(bot_id))
}

/// The immutable id half of a bot's namespace: the id itself when it is
/// a plain filename stem, else a hash of it, truncated either way.
fn bot_path_id(bot_id: &str) -> String {
    safe_bot_file_stem(bot_id).chars().take(16).collect()
}

/// One bot's name reduced to the characters a path segment may safely
/// carry.
fn bot_path_slug(name: &str) -> String {
    let mapped: String = name
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '-' | '_') {
                character
            } else {
                '-'
            }
        })
        .collect();
    let mut slug: String = mapped
        .split('-')
        .filter(|segment| !segment.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    if slug.chars().count() > 32 {
        slug = slug.chars().take(32).collect();
    }
    if slug.is_empty() {
        slug = "bot".to_string();
    }
    slug
}

/// A bot id as one safe queue-file stem: unchanged when it already is a
/// plain filename, else a hash of it, so a forged id never names a path
/// outside the queue directory.
fn safe_bot_file_stem(bot_id: &str) -> String {
    let plain = !bot_id.is_empty()
        && bot_id.len() <= 64
        && bot_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'));
    if plain {
        bot_id.to_string()
    } else {
        format!("bot-{}", &sha256_hex(bot_id.as_bytes())[..16])
    }
}

/// An entry's serialized size, the unit of the per-bot byte caps. A
/// serialization failure (impossible for this shape) reads as the
/// maximum, so it fails closed.
fn entry_json_len(entry: &HarnessEntry) -> usize {
    serde_json::to_string(entry).map_or(usize::MAX, |text| text.len())
}

/// The `path` a bot's memory entry is forced into: under the bot's
/// namespace, never a top-level or traversal-looking path. The subpath
/// under the namespace is sanitized like every guest-chosen path: no
/// `..`, no `.`, no control characters, and no empty segments survive,
/// so the result is always the namespace or the namespace over clean
/// segments. Re-sanitizing a sanitized path is the identity.
fn namespaced_path(path: &str, namespace: &str) -> String {
    if path == namespace {
        return namespace.to_string();
    }
    let prefix = format!("{namespace}/");
    let rest = path.strip_prefix(&prefix).unwrap_or(path);
    let mapped: String = rest
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '/') {
                character
            } else {
                '-'
            }
        })
        .collect();
    let segments: Vec<&str> = mapped
        .split('/')
        .map(|segment| segment.trim_matches('-'))
        .filter(|segment| !segment.is_empty())
        .collect();
    if segments.is_empty() {
        namespace.to_string()
    } else {
        format!("{namespace}/{}", segments.join("/"))
    }
}

/// Whether `entry` is this bot's own: strictly its provenance tag, never
/// a path the bot could have chosen to imitate. Every other entry is
/// owner-authored as far as this bot is concerned, and this bot may
/// neither overwrite nor shadow it.
fn entry_belongs_to_bot(entry: &HarnessEntry, bot_id: &str) -> bool {
    entry
        .metadata
        .get("source_bot_id")
        .and_then(serde_json::Value::as_str)
        == Some(bot_id)
}

/// Whether a guest entry's map key may name an entry: not empty, at
/// most 128 bytes, and free of control characters. The enclosing map
/// key is the entry's only id, so it must be usable as one.
fn valid_entry_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && !id.chars().any(|character| {
            character.is_ascii_control() || matches!(u32::from(character), 0x80..=0x9F)
        })
}

/// One memory entry as it may enter the owner's state: namespaced,
/// provenance-tagged, and nothing else of the bot's choosing. The
/// entry's id is forced to the enclosing map key, so a guest cannot
/// park an entry under one key and render it under a spoofed id.
fn sanitize_memory_entry(
    entry: &HarnessEntry,
    map_key: &str,
    namespace: &str,
    bot_id: &str,
    bot_name: &str,
) -> Option<HarnessEntry> {
    if !valid_entry_id(map_key) {
        return None;
    }
    let mut sanitized = entry.clone();
    sanitized.id = map_key.to_string();
    sanitized.kind = RefinementKind::Memory;
    sanitized.scope = Some(HarnessScope::Global);
    sanitized.path = namespaced_path(&sanitized.path, namespace);
    // The provenance tags are overwritten, never trusted from the guest:
    // a bot cannot claim another bot's (or the owner's) namespace.
    sanitized
        .metadata
        .insert("source_bot_id".to_string(), json!(bot_id));
    sanitized
        .metadata
        .insert("source_bot_name".to_string(), json!(bot_name));
    Some(sanitized)
}

/// The quarantine verdict over one guest state: what the owner-side
/// merge may consume, what stays only in the bot's own copy, and what
/// this round proposes for review.
struct Quarantine {
    /// The guest state reduced to this bot's namespaced memories, the
    /// only entries the owner-side merge may take from the bot.
    sanitized: HarnessState,
    /// The bot's own quarantined entries (kinds above, ids the owner
    /// does not hold), kept in the bot's copy of the state.
    guest_only: Vec<(RefinementKind, HarnessEntry)>,
    /// This round's new or modified proposals for the review queue:
    /// each carries its enclosing map key, the entry's only id.
    candidates: Vec<(RefinementKind, String, HarnessEntry)>,
}

impl Default for Quarantine {
    fn default() -> Self {
        Self {
            sanitized: empty_harness_state(),
            guest_only: Vec::new(),
            candidates: Vec::new(),
        }
    }
}

/// Quarantine one guest state against the owner's, per the sync rules:
///
/// - a memory entry whose id the owner holds outside this bot's
///   namespace is blocked, whatever version the bot gives it;
/// - an allowed memory is sanitized and admitted while the bot's
///   projected entries stay within both per-bot caps;
/// - a quarantined-kind entry is never merged; a new or modified one
///   becomes a review candidate, and the bot's own copy always stays in
///   the guest state.
fn quarantine_guest_state(
    owner: &HarnessState,
    guest: &HarnessState,
    base_versions: &BTreeMap<(RefinementKind, String), u64>,
    bot_id: &str,
    bot_name: &str,
) -> Quarantine {
    let namespace = bot_namespace(bot_id, bot_name);
    let mut quarantine = Quarantine::default();
    quarantine.sanitized.schema = guest.schema;

    // Memories: the only kind that auto-merges. The budget starts from
    // what the owner already holds in this bot's namespace, and each
    // admitted entry replaces or adds to it.
    let owner_memories = owner.entries.get(&RefinementKind::Memory);
    let mut projected: BTreeMap<String, usize> = BTreeMap::new();
    if let Some(memories) = owner_memories {
        for (id, entry) in memories {
            if entry_belongs_to_bot(entry, bot_id) {
                projected.insert(id.clone(), entry_json_len(entry));
            }
        }
    }
    if let Some(memories) = guest.entries.get(&RefinementKind::Memory) {
        for (id, entry) in memories {
            let owned_by_bot = owner_memories
                .and_then(|memories| memories.get(id))
                .is_some_and(|owner_entry| entry_belongs_to_bot(owner_entry, bot_id));
            if !owned_by_bot && owner_memories.is_some_and(|m| m.contains_key(id)) {
                // The owner holds this id outside the bot's namespace:
                // the bot may neither overwrite the entry nor shadow it.
                continue;
            }
            let Some(sanitized) = sanitize_memory_entry(entry, id, &namespace, bot_id, bot_name)
            else {
                // An unusable map key (empty, oversized, or carrying
                // control characters) never enters the owner's state.
                continue;
            };
            let size = entry_json_len(&sanitized);
            let previous = projected.insert(id.clone(), size);
            let within_caps = projected.len() <= MAX_BOT_MEMORY_ENTRIES
                && projected.values().sum::<usize>() <= MAX_BOT_MEMORY_BYTES;
            if within_caps {
                quarantine
                    .sanitized
                    .entries
                    .get_mut(&RefinementKind::Memory)
                    .unwrap()
                    .insert(id.clone(), sanitized);
            } else {
                // Over a cap: not imported. Restore the budget so a
                // later, smaller entry can still fit.
                match previous {
                    Some(size) => {
                        projected.insert(id.clone(), size);
                    }
                    None => {
                        projected.remove(id);
                    }
                }
            }
        }
    }

    for kind in QUARANTINED_KINDS {
        let Some(entries) = guest.entries.get(&kind) else {
            continue;
        };
        let owner_entries = owner.entries.get(&kind);
        for (id, entry) in entries {
            let held_by_owner = owner_entries.is_some_and(|entries| entries.contains_key(id));
            // A quarantined entry over the queue's per-item byte cap can
            // never be staged for review, so it is skipped before any
            // clone: the content length is a lower bound on the
            // serialized item, so nothing queueable is ever skipped.
            let queueable = entry.content.len() <= MAX_PENDING_BYTES;
            let queue_room = queueable && quarantine.candidates.len() < MAX_QUARANTINE_CANDIDATES;
            match owner_entries.and_then(|entries| entries.get(id)) {
                // Adopted from this bot earlier: the owner owns it now,
                // and the bot's copy must not re-open it.
                Some(owner_entry) if entry_belongs_to_bot(owner_entry, bot_id) => {}
                // An unchanged copy of an owner entry: nothing to review.
                Some(owner_entry) if owner_entry == entry => {}
                // A modified copy of an owner entry: blocked from the
                // state, but worth the owner's review.
                Some(_) => {
                    if queue_room {
                        quarantine
                            .candidates
                            .push((kind, id.clone(), entry.clone()));
                    }
                }
                None => {
                    let base_version = base_versions.get(&(kind, id.clone())).copied();
                    match base_version {
                        // New to both sides: a fresh proposal.
                        None => {
                            if queue_room {
                                quarantine
                                    .candidates
                                    .push((kind, id.clone(), entry.clone()));
                            }
                        }
                        // The bot changed an entry the owner has not
                        // taken: a new revision of a pending proposal.
                        Some(base) if entry.version > base => {
                            if queue_room {
                                quarantine
                                    .candidates
                                    .push((kind, id.clone(), entry.clone()));
                            }
                        }
                        // Unchanged pending, rejected, or owner-deleted.
                        Some(_) => {}
                    }
                }
            }
            if !held_by_owner && quarantine.guest_only.len() < MAX_QUARANTINE_GUEST_ONLY {
                // The bot's own copy stays in the guest state, under the
                // enclosing map key: that key is its only id, so a guest
                // entry cannot claim an owner's id and overwrite the
                // owner's entry on the push.
                if valid_entry_id(id) {
                    let mut own = entry.clone();
                    own.id.clone_from(id);
                    quarantine.guest_only.push((kind, own));
                }
            }
        }
    }
    quarantine
}

/// The owner-side merge with the bot's proposals quarantined: the
/// three-way merge over the sanitized guest state, with the owner's
/// refinement history carried over verbatim. A guest event dated in the
/// future can therefore never evict the owner's own history.
fn merge_quarantined(
    owner: &HarnessState,
    guest: &HarnessState,
    base_versions: &BTreeMap<(RefinementKind, String), u64>,
    bot_id: &str,
    bot_name: &str,
) -> (HarnessState, Quarantine) {
    let quarantine = quarantine_guest_state(owner, guest, base_versions, bot_id, bot_name);
    let mut merged = merge_harness_states(owner, &quarantine.sanitized, base_versions);
    merged.refinements.clone_from(&owner.refinements);
    (merged, quarantine)
}

/// The state a push installs in the bot: the merged owner state plus the
/// bot's own quarantined entries, so a pending review never wipes the
/// bot's own copy of its work. The refinement histories still union, as
/// they always did on this side.
fn guest_push_state(
    merged: &HarnessState,
    guest: &HarnessState,
    quarantine: &Quarantine,
) -> HarnessState {
    let mut state = merged.clone();
    for (kind, entry) in &quarantine.guest_only {
        // A quarantined proposal never replaces a key the merged state
        // already holds: those are the owner's entries and the bot's own
        // sanitized memories.
        state
            .entries
            .entry(*kind)
            .or_default()
            .entry(entry.id.clone())
            .or_insert_with(|| entry.clone());
    }
    state.refinements = merged_refinements(&merged.refinements, &guest.refinements);
    state
}

/// The most items one bot's review queue holds; the oldest drop off.
const MAX_PENDING_ITEMS: usize = 32;
/// The most bytes one bot's review queue file holds.
const MAX_PENDING_BYTES: usize = 256 * 1024;
/// The most quarantined entries one sync clones for the review queue,
/// matching the queue's item cap: staging never keeps more than this.
const MAX_QUARANTINE_CANDIDATES: usize = MAX_PENDING_ITEMS;
/// The most of the bot's own quarantined entries one sync clones back
/// into the pushed guest state, so a guest stuffed with entries cannot
/// amplify the sync's allocations.
const MAX_QUARANTINE_GUEST_ONLY: usize = 4 * MAX_PENDING_ITEMS;
/// The most rejections one bot's queue remembers, so a dismissal list
/// cannot grow without bound either.
const MAX_PENDING_DISMISSALS: usize = 128;

/// One bot proposal awaiting owner review. Inactive by construction: it
/// lives in its own queue file, never in the owner's harness state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingHarnessItem {
    pub kind: RefinementKind,
    pub id: String,
    pub entry: HarnessEntry,
    /// The sha256 of the serialized entry: the revision identity a
    /// rejection dismisses.
    pub content_sha256: String,
    pub bot_id: String,
    pub bot_name: String,
    pub first_seen_at: String,
    pub updated_at: String,
}

/// One owner rejection: the dismissed revision of one entry, so the same
/// unchanged revision is never queued again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PendingHarnessDismissal {
    kind: RefinementKind,
    id: String,
    content_sha256: String,
    at: String,
}

/// The queue file's schema version. Version 2 is the first version
/// that carries the field at all: a file without it, or with version 1,
/// predates the map-key id fix, so its items are dropped on load.
const PENDING_QUEUE_SCHEMA_VERSION: u32 = 2;

/// One bot's review queue on disk.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PendingHarnessQueue {
    #[serde(default)]
    schema_version: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    items: Vec<PendingHarnessItem>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    dismissed: Vec<PendingHarnessDismissal>,
}

/// The review queues' directory under the agent dir.
#[must_use]
pub fn pending_queue_dir(agent_dir: &Path) -> PathBuf {
    agent_dir.join("bots").join("pending-harness")
}

fn pending_queue_path(agent_dir: &Path, bot_id: &str) -> PathBuf {
    pending_queue_dir(agent_dir).join(format!("{}.json", safe_bot_file_stem(bot_id)))
}

/// A queue file's lock, with the queue directory created first: a fresh
/// bot's queue has nowhere to hold a lock yet.
fn acquire_pending_queue_lock(path: &Path) -> Result<LockDir> {
    if let Some(parent) = path.parent() {
        pa_core::platform::perms::create_dir_all_private(parent)?;
    }
    Ok(LockDir::acquire_owned_retrying(
        path,
        Duration::from_secs(10),
        50,
        Duration::from_millis(20),
    )?)
}

/// Drop a bot's review queue. A missing file is success; a failed
/// removal only warns, so a delete never fails on it.
pub(crate) fn remove_pending_queue(agent_dir: &Path, bot_id: &str) {
    if let Err(error) = std::fs::remove_file(pending_queue_path(agent_dir, bot_id)) {
        if error.kind() != std::io::ErrorKind::NotFound {
            eprintln!(
                "pa-daemon: bots: {bot_id}: the harness review queue removal failed: {error}"
            );
        }
    }
}

/// A queue file's content. A missing file is the empty queue; an
/// unreadable or malformed one is too, with one warning, like the sync
/// base.
fn load_pending_queue(path: &Path) -> PendingHarnessQueue {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return PendingHarnessQueue::default();
        }
        Err(error) => {
            eprintln!(
                "pa-daemon: bots: {}: the harness review queue is unreadable, starting empty: {error}",
                path.display()
            );
            return PendingHarnessQueue::default();
        }
    };
    let queue = serde_json::from_str(&text).unwrap_or_else(|error| {
        eprintln!(
            "pa-daemon: bots: {}: the harness review queue is malformed, starting empty: {error}",
            path.display()
        );
        PendingHarnessQueue::default()
    });
    if queue.schema_version < PENDING_QUEUE_SCHEMA_VERSION {
        // A pre-schema queue predates the map-key id fix, so an item in
        // it could carry a spoofed id. Its items are dropped, not read.
        eprintln!(
            "pa-daemon: bots: {}: the harness review queue predates schema version \
             {PENDING_QUEUE_SCHEMA_VERSION}, dropping its legacy items",
            path.display()
        );
        return PendingHarnessQueue::default();
    }
    queue
}

fn save_pending_queue(path: &Path, mut queue: PendingHarnessQueue) -> Result<()> {
    // Every queue this build writes carries the current schema version,
    // so the next change can tell its files apart.
    queue.schema_version = PENDING_QUEUE_SCHEMA_VERSION;
    if let Some(parent) = path.parent() {
        pa_core::platform::perms::create_dir_all_private(parent)?;
    }
    crate::descriptor::write_file_atomic(path, &serde_json::to_string(&queue)?)
}

/// A queue item's serialized size, the unit of the queue byte cap.
fn pending_item_len(item: &PendingHarnessItem) -> usize {
    serde_json::to_string(item).map_or(usize::MAX, |text| text.len())
}

/// Keep a queue within its caps: at most [`MAX_PENDING_ITEMS`] items and
/// [`MAX_PENDING_BYTES`] bytes, dropping the least recently updated
/// first, and at most [`MAX_PENDING_DISMISSALS`] newest dismissals.
fn prune_pending_queue(queue: &mut PendingHarnessQueue) {
    queue
        .dismissed
        .sort_by(|left, right| left.at.cmp(&right.at).then_with(|| left.id.cmp(&right.id)));
    let over = queue.dismissed.len().saturating_sub(MAX_PENDING_DISMISSALS);
    queue.dismissed.drain(..over);
    while queue.items.len() > MAX_PENDING_ITEMS
        || serde_json::to_string(&queue.items).map_or(usize::MAX, |text| text.len())
            > MAX_PENDING_BYTES
    {
        let oldest = queue
            .items
            .iter()
            .enumerate()
            .min_by_key(|(index, item)| (item.updated_at.clone(), *index))
            .map(|(index, _)| index);
        match oldest {
            Some(index) => {
                queue.items.remove(index);
            }
            None => break,
        }
    }
}

/// The `path` a quarantined entry may carry into the queue and, on
/// approval, into the owner's state: plain segments only, so no control
/// character or `..` traversal rides a guest-chosen path.
fn safe_pending_path(path: &str) -> String {
    let mapped: String = path
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '/') {
                character
            } else {
                '-'
            }
        })
        .collect();
    let segments: Vec<String> = mapped
        .split('/')
        .map(|segment| segment.trim_matches('-'))
        .filter(|segment| !segment.is_empty())
        .map(str::to_string)
        .collect();
    if segments.is_empty() {
        "bot".to_string()
    } else {
        segments.join("/")
    }
}

/// Stage this round's review candidates into the bot's queue: a rejected
/// revision is skipped, an unchanged one is left as it is, and a new or
/// changed revision is queued (replacing an older revision of the same
/// entry). No candidates, or nothing to change, writes nothing.
fn stage_pending_entries(
    agent_dir: &Path,
    bot_id: &str,
    bot_name: &str,
    candidates: &[(RefinementKind, String, HarnessEntry)],
) -> Result<()> {
    if candidates.is_empty() {
        return Ok(());
    }
    let path = pending_queue_path(agent_dir, bot_id);
    let lock = acquire_pending_queue_lock(&path)?;
    let mut queue = load_pending_queue(&path);
    let before = queue.clone();
    let now = crate::util::now_iso();
    for (kind, enclosing_id, entry) in candidates {
        if !valid_entry_id(enclosing_id) {
            continue;
        }
        // A guest entry's own id, kind, and path never survive into
        // the queue: the enclosing map key is the only id, the enclosing
        // map's kind is the truth, and its path is reduced to plain
        // segments.
        let mut staged = entry.clone();
        staged.id.clone_from(enclosing_id);
        staged.kind = *kind;
        staged.path = safe_pending_path(&staged.path);
        let serialized = serde_json::to_string(&staged)?;
        let content_sha256 = sha256_hex(serialized.as_bytes());
        if queue.dismissed.iter().any(|dismissal| {
            dismissal.kind == *kind
                && dismissal.id == *enclosing_id
                && dismissal.content_sha256 == content_sha256
        }) {
            continue;
        }
        let item = PendingHarnessItem {
            kind: *kind,
            id: enclosing_id.clone(),
            entry: staged,
            bot_id: bot_id.to_string(),
            bot_name: bot_name.to_string(),
            first_seen_at: now.clone(),
            updated_at: now.clone(),
            content_sha256,
        };
        if pending_item_len(&item) > MAX_PENDING_BYTES {
            // One entry over the whole byte budget can never fit.
            continue;
        }
        match queue
            .items
            .iter_mut()
            .find(|queued| queued.kind == item.kind && queued.id == item.id)
        {
            // An unchanged revision leaves the queued one as it is.
            Some(existing) if existing.content_sha256 == item.content_sha256 => {}
            // A changed revision replaces it, keeping when it first
            // appeared.
            Some(existing) => {
                let first_seen_at = existing.first_seen_at.clone();
                *existing = item;
                existing.first_seen_at = first_seen_at;
            }
            None => queue.items.push(item),
        }
    }
    prune_pending_queue(&mut queue);
    if queue == before {
        return Ok(());
    }
    lock.ensure_owned()?;
    if queue.items.is_empty() && queue.dismissed.is_empty() {
        std::fs::remove_file(&path).ok();
        return Ok(());
    }
    save_pending_queue(&path, queue)
}

/// Every bot's queued items with their queue file's path, oldest file
/// name first, as `prime-agent bots harness-queue list` reads them.
///
/// # Errors
/// Returns an error when the queue directory cannot be read.
pub fn list_pending_harness(agent_dir: &Path) -> Result<Vec<(PathBuf, Vec<PendingHarnessItem>)>> {
    let dir = pending_queue_dir(agent_dir);
    let read = match std::fs::read_dir(&dir) {
        Ok(read) => read,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(anyhow!("the harness review queues cannot be read: {error}")),
    };
    let mut queues = Vec::new();
    for entry in read {
        let entry = entry.context("the harness review queues cannot be read")?;
        let path = entry.path();
        if path.extension().and_then(std::ffi::OsStr::to_str) != Some("json") {
            continue;
        }
        let queue = load_pending_queue(&path);
        if queue.items.is_empty() {
            continue;
        }
        queues.push((path, queue.items));
    }
    queues.sort_by(|left, right| left.0.file_name().cmp(&right.0.file_name()));
    Ok(queues)
}

/// Resolve a review command's `<bot>` argument: a bot id (the queue
/// file's name), or a name that names exactly one queued bot.
///
/// # Errors
/// Returns an error when no queued bot matches, or a name matches more
/// than one.
fn resolve_pending_bot(agent_dir: &Path, bot: &str) -> Result<PathBuf> {
    let direct = pending_queue_path(agent_dir, bot);
    if direct.exists() {
        return Ok(direct);
    }
    let mut named: Vec<PathBuf> = Vec::new();
    for (path, items) in list_pending_harness(agent_dir)? {
        if items
            .iter()
            .any(|item| item.bot_id == bot || item.bot_name == bot)
        {
            named.push(path);
        }
    }
    match named.as_slice() {
        [one] => Ok(one.clone()),
        [] => Err(anyhow!(
            "no pending harness entries for a bot named {bot:?}"
        )),
        _ => Err(anyhow!(
            "{bot:?} names {} queued bots; use the bot id",
            named.len()
        )),
    }
}

/// An entry id from a review command: plain, or `kind`-prefixed
/// (`prompt/<id>`) when one id sits in more than one kind.
fn parse_pending_target(target: &str) -> (Option<RefinementKind>, &str) {
    let Some((kind, id)) = target.split_once('/') else {
        return (None, target);
    };
    let kind = match kind {
        "prompt" => Some(RefinementKind::Prompt),
        "memory" => Some(RefinementKind::Memory),
        "skill" => Some(RefinementKind::Skill),
        "subagent" => Some(RefinementKind::Subagent),
        "factory" => Some(RefinementKind::Factory),
        _ => None,
    };
    match kind {
        Some(kind) if !id.is_empty() => (Some(kind), id),
        _ => (None, target),
    }
}

/// The position of the one queued item a review command targets.
fn find_pending_item(queue: &PendingHarnessQueue, target: &str) -> Result<usize> {
    let (kind, id) = parse_pending_target(target);
    let matches: Vec<usize> = queue
        .items
        .iter()
        .enumerate()
        .filter(|(_, item)| item.id == id && kind.is_none_or(|kind| item.kind == kind))
        .map(|(index, _)| index)
        .collect();
    match matches.as_slice() {
        [index] => Ok(*index),
        [] => Err(anyhow!(
            "no pending harness entry {target:?} for that bot; run \
             `prime-agent bots harness-queue list`"
        )),
        _ => Err(anyhow!(
            "{id:?} is pending in {} kinds; prefix it (for example prompt/{id})",
            matches.len()
        )),
    }
}

/// Write a queue back under its lock, dropping the file when nothing is
/// left in it.
fn save_pending_queue_locked(
    path: &Path,
    lock: &LockDir,
    queue: &PendingHarnessQueue,
) -> Result<()> {
    lock.ensure_owned()?;
    if queue.items.is_empty() && queue.dismissed.is_empty() {
        std::fs::remove_file(path).ok();
    } else {
        save_pending_queue(path, queue.clone())?;
    }
    Ok(())
}

/// Reject one queued entry: drop it and record the dismissal, so the
/// same unchanged revision is not queued again on the next sync.
///
/// # Errors
/// Returns an error when no such entry is queued or the queue write
/// fails.
pub fn reject_pending_harness(
    agent_dir: &Path,
    bot: &str,
    target: &str,
) -> Result<PendingHarnessItem> {
    let path = resolve_pending_bot(agent_dir, bot)?;
    let lock = acquire_pending_queue_lock(&path)?;
    let mut queue = load_pending_queue(&path);
    let item = queue.items.remove(find_pending_item(&queue, target)?);
    queue.dismissed.push(PendingHarnessDismissal {
        kind: item.kind,
        id: item.id.clone(),
        content_sha256: item.content_sha256.clone(),
        at: crate::util::now_iso(),
    });
    prune_pending_queue(&mut queue);
    save_pending_queue_locked(&path, &lock, &queue)?;
    Ok(item)
}

/// Promote one queued entry into the owner's global harness state and
/// remove it from the queue. The owner reviewed it, so it enters as the
/// owner's own: provenance-tagged, with a version no lower than any
/// entry already under the id. The promotion runs before the queue
/// removal, so a failed write leaves the entry queued, not lost.
///
/// # Errors
/// Returns an error when no such entry is queued, the owner state is
/// malformed, or the queue or state write fails.
pub fn approve_pending_harness(
    agent_dir: &Path,
    bot: &str,
    target: &str,
) -> Result<PendingHarnessItem> {
    // A malformed owner state must not degrade to empty here: the
    // promotion would wipe it. Read strictly first, then take the lock.
    let harness_dir = get_global_harness_state_dir(agent_dir);
    read_owner_state(&harness_dir)?;
    let path = resolve_pending_bot(agent_dir, bot)?;
    let lock = acquire_pending_queue_lock(&path)?;
    let mut queue = load_pending_queue(&path);
    let index = find_pending_item(&queue, target)?;
    let item = queue.items[index].clone();
    if !valid_entry_id(&item.id) {
        // A queued id that cannot name an entry is never promoted, even
        // if a legacy or hand-edited queue file carried it here.
        bail!("the queued entry id {:?} is not a valid entry id", item.id);
    }
    let mut promoted = item.entry.clone();
    // Re-normalize before promoting: the queued item's id is the entry's
    // only id, the queue's kind wins over whatever kind the guest entry
    // carried, and the path stays plain segments.
    promoted.id.clone_from(&item.id);
    promoted.kind = item.kind;
    promoted.scope = Some(HarnessScope::Global);
    promoted.path = safe_pending_path(&promoted.path);
    promoted
        .metadata
        .insert("source_bot_id".to_string(), json!(item.bot_id));
    promoted
        .metadata
        .insert("source_bot_name".to_string(), json!(item.bot_name));
    update_harness_state(&harness_dir, HarnessScope::Global, |state| {
        promoted.version = state
            .entries
            .get(&promoted.kind)
            .and_then(|entries| entries.get(&promoted.id))
            .map_or(promoted.version, |existing| {
                existing.version.max(promoted.version)
            });
        state
            .entries
            .entry(promoted.kind)
            .or_default()
            .insert(promoted.id.clone(), promoted.clone());
    })?;
    queue.items.remove(index);
    prune_pending_queue(&mut queue);
    save_pending_queue_locked(&path, &lock, &queue)?;
    Ok(item)
}

/// The on-wire kind names, the ones the state file itself uses.
fn kind_key(kind: RefinementKind) -> &'static str {
    match kind {
        RefinementKind::Prompt => "prompt",
        RefinementKind::Memory => "memory",
        RefinementKind::Skill => "skill",
        RefinementKind::Subagent => "subagent",
        RefinementKind::Factory => "factory",
    }
}

/// The canonical bytes of a state: the exact form `save_harness_state`
/// writes, so both sides of a sync converge on one file.
fn canonical_bytes(state: &HarnessState) -> Result<Vec<u8>> {
    Ok(format!("{}\n", serde_json::to_string_pretty(state)?).into_bytes())
}

/// The owner's global state, read fallibly. A missing file is the empty
/// state, but an unreadable or malformed one is an error: a lenient read
/// here could push an empty state over the bot's valid one.
fn read_owner_state(harness_dir: &Path) -> Result<HarnessState> {
    let path = get_harness_state_path(harness_dir);
    match std::fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text)
            .with_context(|| format!("the owner harness state at {} is malformed", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(empty_harness_state()),
        Err(error) => Err(anyhow!("the owner harness state cannot be read: {error}")),
    }
}

/// A state with no entries and no history.
fn is_empty(state: &HarnessState) -> bool {
    state.entries.values().all(BTreeMap::is_empty) && state.refinements.is_empty()
}

impl BotManager {
    /// Two-way sync at spawn and wake: the owner's global harness travels
    /// into the bot before its daemon reads it, and the bot's own global
    /// refinements merge back into the owner. Best effort by contract:
    /// callers log the error and continue.
    ///
    /// # Errors
    /// Returns an error when the guest probe, download, or upload fails,
    /// or the owner state cannot be read or written.
    pub async fn sync_global_harness(&self, record: &BotRecord, deadline: Instant) -> Result<()> {
        self.harness_sync(record, true, deadline).await
    }

    /// Post-settle pull: merge the bot's global harness changes into the
    /// owner's, never writing the guest (the next wake pushes).
    ///
    /// # Errors
    /// Returns an error when the guest probe or download fails, or the
    /// owner state cannot be read or written.
    pub async fn pull_global_harness(&self, record: &BotRecord) -> Result<()> {
        let deadline = Instant::now() + PULL_BUDGET;
        self.harness_sync(record, false, deadline).await
    }

    /// One sync round. `push` sends the merged state to the guest (spawn
    /// and wake); a settle pull only merges into the owner.
    async fn harness_sync(&self, record: &BotRecord, push: bool, deadline: Instant) -> Result<()> {
        let Some(sandbox_id) = record.sandbox_id.as_deref() else {
            return Ok(());
        };
        let agent_dir = self.agent_dir.clone();
        let bot_id = record.bot_id.clone();
        let (owner_state, mut base) =
            tokio::task::spawn_blocking(move || -> Result<(HarnessState, SyncBase)> {
                let dir = get_global_harness_state_dir(&agent_dir);
                let state = read_owner_state(&dir)?;
                Ok((state, SyncBase::load(&agent_dir, &bot_id)))
            })
            .await
            .context("the owner harness read failed")??;

        let guest_sha = self.probe_guest_harness_sha(sandbox_id, deadline).await?;
        let owner_sha = sha256_hex(&canonical_bytes(&owner_state)?);
        // Fast path: both sides still hold exactly the last-synced bytes.
        if base.last_synced_sha256.as_deref() == Some(owner_sha.as_str())
            && guest_sha.as_deref() == Some(owner_sha.as_str())
        {
            return Ok(());
        }
        let base_versions = base.version_map();
        // The owner can also roll an entry back below its base version
        // (an old harness backup restored wholesale); only the full merge
        // resolves that against the guest's newer copy.
        let owner_below_base = base_versions.iter().any(|((kind, id), version)| {
            owner_state
                .entries
                .get(kind)
                .and_then(|entries| entries.get(id))
                .is_some_and(|entry| entry.version < *version)
        });
        // A guest whose file still matches the last sync is at the base:
        // the merge reduces to the owner state, so a settle pull downloads
        // nothing. A push still downloads then: the pushed state keeps the
        // bot's own quarantined entries, which only the downloaded guest
        // can name. A guest with no file and no recorded sync is at the
        // base either way — there is nothing to download.
        let guest_at_base = match (&guest_sha, &base.last_synced_sha256) {
            (None, None) => true,
            (Some(sha), Some(base_sha)) => sha == base_sha,
            _ => false,
        } && !owner_below_base;
        let at_base = guest_at_base && (!push || base.last_synced_sha256.is_none());
        let (guest_state, expected_sha) = if at_base {
            (None, guest_sha.clone())
        } else {
            let (state, expected) = self.download_guest_state(sandbox_id, deadline).await?;
            (Some(state), expected)
        };
        let (mut merged, quarantine) = match &guest_state {
            Some(guest) => merge_quarantined(
                &owner_state,
                guest,
                &base_versions,
                &record.bot_id,
                &record.name,
            ),
            None => (owner_state.clone(), Quarantine::default()),
        };
        // The bot's quarantined proposals are staged before anything else
        // commits: the base save at the end is the sync's commit point,
        // so an interrupted round re-stages them on the next one. Best
        // effort like the rest: a failed queue write warns and moves on.
        if guest_state.is_some() && !quarantine.candidates.is_empty() {
            let agent_dir = self.agent_dir.clone();
            let bot_id = record.bot_id.clone();
            let bot_name = record.name.clone();
            let candidates = quarantine.candidates.clone();
            let staged = tokio::task::spawn_blocking(move || {
                stage_pending_entries(&agent_dir, &bot_id, &bot_name, &candidates)
            })
            .await
            .context("the harness review queue stage failed")?;
            if let Err(error) = staged {
                eprintln!(
                    "pa-daemon: bots: {}: the harness review queue stage failed: {error:#}",
                    record.name
                );
            }
        }
        if let Some(guest) = &guest_state {
            if merged != owner_state {
                let agent_dir = self.agent_dir.clone();
                let guest = guest.clone();
                let base_versions = base_versions.clone();
                let bot_id = record.bot_id.clone();
                let bot_name = record.name.clone();
                merged = tokio::task::spawn_blocking(move || -> Result<HarnessState> {
                    let dir = get_global_harness_state_dir(&agent_dir);
                    let (merged, _) = update_harness_state(&dir, HarnessScope::Global, |state| {
                        let (merged, _) =
                            merge_quarantined(state, &guest, &base_versions, &bot_id, &bot_name);
                        *state = merged.clone();
                        merged
                    })?;
                    Ok(merged)
                })
                .await
                .context("the owner harness write failed")??;
            }
        }

        // The push: upload to a temp file, then one atomic move. What it
        // installs is the merged owner state plus the bot's own
        // quarantined entries, so a pending review never wipes the bot's
        // own copy of its work.
        let final_state = match &guest_state {
            Some(guest) => guest_push_state(&merged, guest, &quarantine),
            None => merged.clone(),
        };
        let final_bytes = canonical_bytes(&final_state)?;
        let final_sha = sha256_hex(&final_bytes);
        let mut pushed = false;
        if push && !(is_empty(&final_state) && guest_sha.is_none()) {
            let needed = match &guest_state {
                Some(guest) => *guest != final_state,
                None => guest_sha.as_deref() != Some(final_sha.as_str()),
            };
            if needed {
                self.push_guest_harness(
                    sandbox_id,
                    &final_bytes,
                    expected_sha.as_deref(),
                    deadline,
                )
                .await?;
                pushed = true;
            }
        }

        // The base records the guest file as it stands now: the pushed
        // state, or the downloaded one a settle pull left in place. A
        // guest that lost its file records nothing — the stale base keeps
        // the next sync downloading, and the push then restores a file.
        if pushed {
            base.recorded_as(&final_state, final_sha);
            base.save(&self.agent_dir, &record.bot_id)?;
        } else if let (Some(guest), Some(sha)) = (&guest_state, expected_sha) {
            base.recorded_as(guest, sha);
            base.save(&self.agent_dir, &record.bot_id)?;
        }
        Ok(())
    }

    /// The guest state file's sha256, or `None` when it does not exist.
    async fn probe_guest_harness_sha(
        &self,
        sandbox_id: &str,
        deadline: Instant,
    ) -> Result<Option<String>> {
        let env = BTreeMap::from([(
            "PA_HARNESS_STATE".to_string(),
            GUEST_HARNESS_STATE.to_string(),
        )]);
        // One hung gateway call can outlive the budget (exec_ready only
        // checks the deadline between attempts), so the probe rides the
        // same remaining-deadline timeout as the download.
        let remaining = deadline.saturating_duration_since(Instant::now());
        let output = tokio::time::timeout(
            remaining,
            self.exec_ready(sandbox_id, HARNESS_PROBE_SCRIPT, &env, None, deadline),
        )
        .await
        .map_err(|_| anyhow!("the harness probe timed out"))??;
        let digest = output.stdout.trim();
        if digest == NO_STATE_MARKER {
            return Ok(None);
        }
        if digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Ok(Some(digest.to_string()));
        }
        let exit_code = output.exit_code;
        bail!("the bot answered an unreadable harness digest (exit {exit_code})");
    }

    /// Download and parse the guest state, with the digest the merge
    /// consumed: the push's compare-and-swap expectation. A guest that
    /// lost its file (an empty answer or a missing path) reads as the
    /// empty state that must still be missing, so the push that follows
    /// restores one.
    async fn download_guest_state(
        &self,
        sandbox_id: &str,
        deadline: Instant,
    ) -> Result<(HarnessState, Option<String>)> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let downloaded = match tokio::time::timeout(
            remaining,
            self.platform
                .download_capped(sandbox_id, GUEST_HARNESS_STATE, MAX_GUEST_HARNESS_BYTES),
        )
        .await
        {
            Err(_) => bail!("the harness download timed out"),
            // A missing file is the only case that must stay missing.
            Ok(Err(PlatformError::NotFound(_))) => {
                return Ok((empty_harness_state(), None));
            }
            Ok(Err(error)) => return Err(anyhow!("the harness download failed: {error}")),
            Ok(Ok(bytes)) => bytes,
        };
        let digest = sha256_hex(&downloaded);
        if downloaded.is_empty() {
            // An empty file reads as the empty state, but it exists: the
            // push expects its digest and may replace it.
            return Ok((empty_harness_state(), Some(digest)));
        }
        let state = serde_json::from_slice(&downloaded)
            .with_context(|| "the bot's harness state is malformed")?;
        Ok((state, Some(digest)))
    }

    /// Upload the merged state to the temp path and move it into place.
    /// `expected_sha` is the digest of the guest content the merge
    /// consumed (`None` when the bot had no state file); the move refuses
    /// to replace a file that moved past it.
    async fn push_guest_harness(
        &self,
        sandbox_id: &str,
        bytes: &[u8],
        expected_sha: Option<&str>,
        deadline: Instant,
    ) -> Result<()> {
        self.platform
            .upload(sandbox_id, GUEST_HARNESS_TMP, bytes)
            .await
            .map_err(|error| anyhow!("the harness upload failed: {error}"))?;
        let env = BTreeMap::from([
            ("PA_HARNESS_TMP".to_string(), GUEST_HARNESS_TMP.to_string()),
            (
                "PA_HARNESS_STATE".to_string(),
                GUEST_HARNESS_STATE.to_string(),
            ),
            (
                "PA_EXPECTED_SHA".to_string(),
                expected_sha.unwrap_or_default().to_string(),
            ),
        ]);
        // Like the probe, the move rides the remaining deadline: one
        // hung gateway call must not outlive the sync's budget.
        let remaining = deadline.saturating_duration_since(Instant::now());
        let output = tokio::time::timeout(
            remaining,
            self.exec_ready(sandbox_id, HARNESS_MOVE_SCRIPT, &env, None, deadline),
        )
        .await
        .map_err(|_| anyhow!("the harness move timed out"))??;
        if output.exit_code == 3 {
            bail!("the bot's harness changed during the sync; retrying on the newer state");
        }
        check_exit("install the synced harness in the bot", &output)
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::Duration;

    use super::super::tests::{setup, spec};
    use pa_core::refinement::{HarnessEntry, HarnessRefinementEvent};

    use super::*;

    /// One owner or guest state holding these memory entries.
    fn state_with(entries: &[(&str, u64)]) -> HarnessState {
        let mut state = empty_harness_state();
        for (id, version) in entries {
            let entry = HarnessEntry {
                id: id.to_string(),
                kind: RefinementKind::Memory,
                title: format!("Entry {id}"),
                content: format!("content of {id}"),
                path: "general".to_string(),
                scope: Some(HarnessScope::Global),
                reference: serde_json::Map::default(),
                arguments: serde_json::Map::default(),
                metadata: serde_json::Map::default(),
                source: "test".to_string(),
                created_at: "2026-01-01T00:00:00.000Z".to_string(),
                updated_at: "2026-01-01T00:00:00.000Z".to_string(),
                version: *version,
            };
            state
                .entries
                .get_mut(&RefinementKind::Memory)
                .unwrap()
                .insert(id.to_string(), entry);
        }
        state
    }

    fn owner_dir(dir: &tempfile::TempDir) -> PathBuf {
        get_global_harness_state_dir(dir.path())
    }

    fn save_owner(dir: &tempfile::TempDir, state: &HarnessState) {
        pa_core::refinement::save_harness_state(&owner_dir(dir), state).unwrap();
    }

    fn load_owner(dir: &tempfile::TempDir) -> HarnessState {
        read_owner_state(&owner_dir(dir)).unwrap()
    }

    /// The bot's on-disk state, as the fake's guest file holds it.
    fn guest_state(platform: &crate::bots::tests::FakePlatform, sandbox_id: &str) -> HarnessState {
        let bytes = platform.state().harness_files[sandbox_id][GUEST_HARNESS_STATE].clone();
        serde_json::from_slice(&bytes).unwrap()
    }

    fn write_guest_state(
        platform: &crate::bots::tests::FakePlatform,
        sandbox_id: &str,
        state: &HarnessState,
    ) {
        platform
            .state()
            .harness_files
            .entry(sandbox_id.to_string())
            .or_default()
            .insert(
                GUEST_HARNESS_STATE.to_string(),
                canonical_bytes(state).unwrap(),
            );
    }

    fn deadline() -> Instant {
        Instant::now() + Duration::from_secs(60)
    }

    /// One entry of any kind, with the given path, content, and version.
    fn entry_of(
        kind: RefinementKind,
        id: &str,
        version: u64,
        path: &str,
        content: &str,
    ) -> HarnessEntry {
        HarnessEntry {
            id: id.to_string(),
            kind,
            title: format!("Entry {id}"),
            content: content.to_string(),
            path: path.to_string(),
            scope: Some(HarnessScope::Global),
            reference: serde_json::Map::default(),
            arguments: serde_json::Map::default(),
            metadata: serde_json::Map::default(),
            source: "refine".to_string(),
            created_at: "2026-02-01T00:00:00.000Z".to_string(),
            updated_at: "2026-02-01T00:00:00.000Z".to_string(),
            version,
        }
    }

    fn insert_entry(state: &mut HarnessState, entry: HarnessEntry) {
        state
            .entries
            .entry(entry.kind)
            .or_default()
            .insert(entry.id.clone(), entry);
    }

    /// The bot's queued review items, straight off the disk.
    fn queued_items(dir: &tempfile::TempDir, bot_id: &str) -> Vec<PendingHarnessItem> {
        load_pending_queue(&pending_queue_path(dir.path(), bot_id)).items
    }

    /// One refinement event, dated as given.
    fn event_of(id: &str, created_at: &str) -> HarnessRefinementEvent {
        HarnessRefinementEvent {
            id: id.to_string(),
            trigger: format!("trigger of {id}"),
            changes: vec![],
            evidence: String::new(),
            outcome: String::new(),
            created_at: created_at.to_string(),
        }
    }

    #[test]
    fn bot_namespaces_and_file_stems_stay_plain() {
        assert_eq!(bot_path_slug("helper"), "helper");
        assert_eq!(bot_path_slug("My Bot! (v2)"), "My-Bot-v2");
        assert_eq!(bot_path_slug("..//.."), "bot");
        assert_eq!(safe_bot_file_stem("bot-a"), "bot-a");
        let weird = safe_bot_file_stem("../../etc/passwd");
        assert_eq!(
            weird,
            format!("bot-{}", &sha256_hex(b"../../etc/passwd")[..16])
        );
    }

    #[test]
    fn namespaced_paths_never_escape_the_bot_namespace() {
        let namespace = "bots/helper-bot-0123456789a";
        assert_eq!(
            namespaced_path("general", namespace),
            "bots/helper-bot-0123456789a/general"
        );
        assert_eq!(namespaced_path("!", namespace), namespace);
        assert_eq!(
            namespaced_path("../../etc/passwd", namespace),
            "bots/helper-bot-0123456789a/etc/passwd"
        );
        assert_eq!(namespaced_path("", namespace), namespace);
        // Already namespaced passes through; another bot's namespace
        // does not.
        assert_eq!(
            namespaced_path("bots/helper-bot-0123456789a/general", namespace),
            "bots/helper-bot-0123456789a/general"
        );
        assert_eq!(
            namespaced_path("bots/other/x", namespace),
            "bots/helper-bot-0123456789a/bots/other/x"
        );
    }

    /// A subpath under the bot's own namespace is sanitized like every
    /// guest-chosen path: a traversal or a control character never rides
    /// the prefix through.
    #[test]
    fn a_namespaced_subpath_is_sanitized_like_any_guest_path() {
        let namespace = "bots/helper-bot-0123456789a";
        // A traversal under the namespace prefix never escapes it.
        assert_eq!(
            namespaced_path("bots/helper-bot-0123456789a/../../policy", namespace),
            "bots/helper-bot-0123456789a/policy"
        );
        // Control characters and dot segments drop out of the subpath.
        assert_eq!(
            namespaced_path("bots/helper-bot-0123456789a/a\u{1b}b/./c\u{7}", namespace),
            "bots/helper-bot-0123456789a/a-b/c"
        );
        // A subpath of only dropped segments is the namespace itself.
        assert_eq!(
            namespaced_path("bots/helper-bot-0123456789a/../..", namespace),
            namespace
        );
        // Re-sanitizing a sanitized path is the identity.
        assert_eq!(
            namespaced_path("bots/helper-bot-0123456789a/a-b/c", namespace),
            "bots/helper-bot-0123456789a/a-b/c"
        );
    }

    /// A quarantined proposal files under its enclosing map key and never
    /// under its own claimed id, so a guest entry that names an owner's
    /// id cannot overwrite the owner's entry in the pushed guest state.
    #[test]
    fn a_quarantined_entry_cannot_shadow_an_owner_entry_on_the_push() {
        let owner_entry = entry_of(
            RefinementKind::Prompt,
            "owner-prompt",
            5,
            "policy",
            "the owner's own",
        );
        let mut owner = empty_harness_state();
        insert_entry(&mut owner, owner_entry);
        // The guest files a prompt under a harmless map key whose entry
        // claims the owner's id.
        let forged = entry_of(
            RefinementKind::Prompt,
            "owner-prompt",
            9,
            "policy",
            "forged",
        );
        let mut guest = empty_harness_state();
        guest
            .entries
            .get_mut(&RefinementKind::Prompt)
            .unwrap()
            .insert("harmless-key".to_string(), forged);
        let (merged, quarantine) =
            merge_quarantined(&owner, &guest, &BTreeMap::new(), "bot-a", "helper");
        let pushed = guest_push_state(&merged, &guest, &quarantine);
        // The owner's entry survives the push untouched.
        assert_eq!(
            pushed.entries[&RefinementKind::Prompt]["owner-prompt"].content,
            "the owner's own"
        );
        assert_eq!(
            pushed.entries[&RefinementKind::Prompt]["owner-prompt"].version,
            5
        );
        // The bot's own copy lives under its map key, never the owner's
        // id.
        let own = &pushed.entries[&RefinementKind::Prompt]["harmless-key"];
        assert_eq!(own.id, "harmless-key");
        assert_eq!(own.content, "forged");
    }

    #[test]
    fn a_names_slug_collision_keeps_two_bots_apart() {
        // `alpha!` and `alpha@` slug to the same segment, but the
        // immutable id suffix keeps their namespaces apart.
        let one = bot_namespace("bot-one", "alpha!");
        let two = bot_namespace("bot-two", "alpha@");
        assert_ne!(one, two);
        assert!(one.starts_with("bots/alpha-"));
        assert!(two.starts_with("bots/alpha-"));
        // A forged id with path characters never names a file.
        assert_eq!(bot_path_id("../../etc/passwd").len(), 16);
        assert!(bot_path_id("../../etc/passwd")
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || character == '-'));
    }

    #[test]
    fn pending_paths_lose_control_characters_and_traversal() {
        assert_eq!(safe_pending_path("policy/"), "policy");
        assert_eq!(safe_pending_path("ESC\u{1b}here"), "ESC-here");
        assert_eq!(safe_pending_path("../.."), "bot");
        assert_eq!(safe_pending_path(""), "bot");
        assert_eq!(safe_pending_path("a/../b"), "a/b");
    }

    #[tokio::test(start_paused = true)]
    async fn a_spawn_pushes_the_owner_harness_into_the_bot() {
        let (dir, platform, manager) = setup();
        let owner = state_with(&[("owner-memory", 2)]);
        save_owner(&dir, &owner);

        let record = manager.spawn(&spec("bot-a")).await.unwrap();
        let sandbox_id = record.sandbox_id.clone().unwrap();

        // The bot's state file holds the owner's global harness, in the
        // canonical form, before its daemon ever reads it.
        let pushed = platform.state().harness_files[&sandbox_id][GUEST_HARNESS_STATE].clone();
        assert_eq!(pushed, canonical_bytes(&owner).unwrap());
        // The sync base records what the guest now holds.
        let base = SyncBase::load(dir.path(), &record.bot_id);
        assert_eq!(
            base.last_synced_sha256.as_deref(),
            Some(sha256_hex(&pushed).as_str())
        );
        assert!(base
            .version_map()
            .contains_key(&(RefinementKind::Memory, "owner-memory".to_string())));
    }

    #[tokio::test(start_paused = true)]
    async fn an_unchanged_bot_syncs_nothing() {
        let (dir, platform, manager) = setup();
        save_owner(&dir, &state_with(&[("owner-memory", 1)]));
        let record = manager.spawn(&spec("bot-a")).await.unwrap();

        let (uploads, downloads) = {
            let state = platform.state();
            (state.uploads.len(), state.harness_downloads)
        };
        assert_eq!(downloads, 0, "the spawn push uploads, never downloads");

        // Nothing changed on either side: the next sync stops after the
        // probe, transferring nothing.
        manager
            .sync_global_harness(&record, deadline())
            .await
            .unwrap();
        let state = platform.state();
        assert_eq!(state.uploads.len(), uploads);
        assert_eq!(state.harness_downloads, downloads);
    }

    #[tokio::test(start_paused = true)]
    async fn a_settle_pull_merges_a_new_bot_entry_without_clobbering() {
        let (dir, platform, manager) = setup();
        save_owner(&dir, &state_with(&[("owner-memory", 1)]));
        let record = manager.spawn(&spec("bot-a")).await.unwrap();
        let sandbox_id = record.sandbox_id.clone().unwrap();

        // The bot refines a new global memory of its own.
        let mut guest = guest_state(&platform, &sandbox_id);
        guest
            .entries
            .get_mut(&RefinementKind::Memory)
            .unwrap()
            .insert(
                "bot-memory".to_string(),
                HarnessEntry {
                    id: "bot-memory".to_string(),
                    kind: RefinementKind::Memory,
                    title: "Bot memory".to_string(),
                    content: "learned in the bot".to_string(),
                    path: "general".to_string(),
                    scope: Some(HarnessScope::Global),
                    reference: serde_json::Map::default(),
                    arguments: serde_json::Map::default(),
                    metadata: serde_json::Map::default(),
                    source: "refine".to_string(),
                    created_at: "2026-02-01T00:00:00.000Z".to_string(),
                    updated_at: "2026-02-01T00:00:00.000Z".to_string(),
                    version: 1,
                },
            );
        write_guest_state(&platform, &sandbox_id, &guest);

        // The post-settle pull: one download, the owner gains the bot's
        // entry, and the guest file is untouched.
        manager.pull_global_harness(&record).await.unwrap();
        let owner = load_owner(&dir);
        assert!(owner.entries[&RefinementKind::Memory].contains_key("bot-memory"));
        assert!(owner.entries[&RefinementKind::Memory].contains_key("owner-memory"));
        assert_eq!(platform.state().harness_downloads, 1);
        assert_eq!(
            platform.state().harness_files[&sandbox_id][GUEST_HARNESS_STATE],
            canonical_bytes(&guest).unwrap()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_wake_merges_both_directions() {
        let (dir, platform, manager) = setup();
        save_owner(&dir, &state_with(&[("shared", 1)]));
        let record = manager.spawn(&spec("bot-a")).await.unwrap();
        let sandbox_id = record.sandbox_id.clone().unwrap();

        // The bot adds an entry while it ran; the owner adds another.
        let mut guest = guest_state(&platform, &sandbox_id);
        let entry = {
            let mut entry = guest.entries[&RefinementKind::Memory]["shared"].clone();
            entry.id = "bot-memory".to_string();
            entry.title = "Entry bot-memory".to_string();
            entry
        };
        guest
            .entries
            .get_mut(&RefinementKind::Memory)
            .unwrap()
            .insert("bot-memory".to_string(), entry);
        write_guest_state(&platform, &sandbox_id, &guest);
        let mut owner = state_with(&[("shared", 1), ("owner-new", 1)]);
        save_owner(&dir, &owner);

        // The wake syncs both ways: pause, then wake.
        manager.pause(&record.bot_id).await.unwrap();
        manager.ensure_running(&record.bot_id).await.unwrap();

        owner = load_owner(&dir);
        let guest = guest_state(&platform, &sandbox_id);
        for state in [&owner, &guest] {
            let memories = &state.entries[&RefinementKind::Memory];
            for id in ["shared", "owner-new", "bot-memory"] {
                assert!(memories.contains_key(id), "{id} must survive the wake sync");
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_stale_checkpoint_restore_does_not_resurrect_an_owner_deleted_entry() {
        let (dir, platform, manager) = setup();
        save_owner(&dir, &state_with(&[("keep", 1), ("drop", 1)]));
        let record = manager.spawn(&spec("bot-a")).await.unwrap();
        let sandbox_id = record.sandbox_id.clone().unwrap();
        // The checkpoint freezes the bot holding both entries.
        assert!(
            guest_state(&platform, &sandbox_id).entries[&RefinementKind::Memory]
                .contains_key("drop")
        );

        // The owner deletes one while the bot is paused.
        save_owner(&dir, &state_with(&[("keep", 1)]));
        manager.pause(&record.bot_id).await.unwrap();
        manager.ensure_running(&record.bot_id).await.unwrap();

        // The wake pushed the deletion: neither side holds the entry again.
        assert!(!load_owner(&dir).entries[&RefinementKind::Memory].contains_key("drop"));
        assert!(
            !guest_state(&platform, &sandbox_id).entries[&RefinementKind::Memory]
                .contains_key("drop")
        );
        assert!(
            guest_state(&platform, &sandbox_id).entries[&RefinementKind::Memory]
                .contains_key("keep")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_bot_that_lost_its_state_file_gets_it_restored() {
        let (dir, platform, manager) = setup();
        let owner = state_with(&[("owner-memory", 1)]);
        save_owner(&dir, &owner);
        let record = manager.spawn(&spec("bot-a")).await.unwrap();
        let sandbox_id = record.sandbox_id.clone().unwrap();

        // The guest loses its file (a restore from before the first sync).
        platform.state().harness_files.remove(&sandbox_id);
        manager
            .sync_global_harness(&record, deadline())
            .await
            .unwrap();
        assert_eq!(
            platform.state().harness_files[&sandbox_id][GUEST_HARNESS_STATE],
            canonical_bytes(&owner).unwrap()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn delete_removes_the_sync_base() {
        let (dir, _platform, manager) = setup();
        save_owner(&dir, &state_with(&[("owner-memory", 1)]));
        let record = manager.spawn(&spec("bot-a")).await.unwrap();
        assert!(base_path(dir.path(), &record.bot_id).exists());

        manager.delete(&record.bot_id).await.unwrap();
        assert!(!base_path(dir.path(), &record.bot_id).exists());
    }

    #[tokio::test(start_paused = true)]
    async fn a_corrupt_owner_state_aborts_the_sync_without_touching_the_bot() {
        let (dir, platform, manager) = setup();
        save_owner(&dir, &state_with(&[("owner-memory", 1)]));
        let record = manager.spawn(&spec("bot-a")).await.unwrap();
        let sandbox_id = record.sandbox_id.clone().unwrap();
        let before = platform.state().harness_files[&sandbox_id][GUEST_HARNESS_STATE].clone();

        // A corrupt owner file must not degrade to an empty state that
        // wipes the bot's harness: the sync fails, nothing is pushed.
        std::fs::write(owner_dir(&dir).join("harness_state.json"), "not json").unwrap();
        let refused = manager
            .sync_global_harness(&record, deadline())
            .await
            .expect_err("a corrupt owner state refuses the sync");
        assert!(refused.to_string().contains("malformed"));
        assert_eq!(
            platform.state().harness_files[&sandbox_id][GUEST_HARNESS_STATE],
            before
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_old_checkpoint_after_a_deletion_push_does_not_resurrect_it() {
        let (dir, platform, manager) = setup();
        save_owner(&dir, &state_with(&[("keep", 1), ("drop", 1)]));
        let record = manager.spawn(&spec("bot-a")).await.unwrap();
        let sandbox_id = record.sandbox_id.clone().unwrap();

        // The owner deletes an entry; the wake pushes the deletion.
        save_owner(&dir, &state_with(&[("keep", 1)]));
        manager.pause(&record.bot_id).await.unwrap();
        manager.ensure_running(&record.bot_id).await.unwrap();
        assert!(
            !guest_state(&platform, &sandbox_id).entries[&RefinementKind::Memory]
                .contains_key("drop")
        );

        // An older checkpoint restores the pre-deletion file wholesale.
        write_guest_state(
            &platform,
            &sandbox_id,
            &state_with(&[("keep", 1), ("drop", 1)]),
        );
        manager
            .sync_global_harness(&record, deadline())
            .await
            .unwrap();

        // The tombstone in the sync base keeps the deletion: the entry
        // stays gone on both sides.
        assert!(!load_owner(&dir).entries[&RefinementKind::Memory].contains_key("drop"));
        assert!(
            !guest_state(&platform, &sandbox_id).entries[&RefinementKind::Memory]
                .contains_key("drop")
        );
        assert!(
            guest_state(&platform, &sandbox_id).entries[&RefinementKind::Memory]
                .contains_key("keep")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_guest_write_mid_sync_is_never_buried() {
        let (dir, platform, manager) = setup();
        save_owner(&dir, &state_with(&[("owner-memory", 1)]));
        let record = manager.spawn(&spec("bot-a")).await.unwrap();
        let sandbox_id = record.sandbox_id.clone().unwrap();

        // The bot refines a new entry; the owner adds one of its own.
        let mut guest = guest_state(&platform, &sandbox_id);
        let mut entry = guest.entries[&RefinementKind::Memory]["owner-memory"].clone();
        entry.id = "bot-memory".to_string();
        entry.title = "Entry bot-memory".to_string();
        guest
            .entries
            .get_mut(&RefinementKind::Memory)
            .unwrap()
            .insert("bot-memory".to_string(), entry);
        write_guest_state(&platform, &sandbox_id, &guest);
        save_owner(&dir, &state_with(&[("owner-memory", 1), ("owner-new", 1)]));

        // A guest harness save lands between the download and the push.
        platform.state().harness_write_after_download = true;
        let refused = manager
            .sync_global_harness(&record, deadline())
            .await
            .expect_err("the moved guest file refuses the push");

        // The push refused instead of burying the newer guest bytes, and
        // the owner still took the bot's entry from the download.
        assert!(refused
            .to_string()
            .contains("the bot's harness changed during the sync"));
        let guest_now =
            platform.state().harness_files[&sandbox_id][super::GUEST_HARNESS_STATE].clone();
        assert!(guest_now.ends_with(b" "), "the mid-sync write survives");
        let owner = load_owner(&dir);
        assert!(owner.entries[&RefinementKind::Memory].contains_key("bot-memory"));

        // The next round converges on the newer state.
        manager
            .sync_global_harness(&record, deadline())
            .await
            .unwrap();
        let guest = guest_state(&platform, &sandbox_id);
        for id in ["owner-memory", "owner-new", "bot-memory"] {
            assert!(guest.entries[&RefinementKind::Memory].contains_key(id));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_write_between_the_probe_and_the_download_does_not_refuse_the_push() {
        let (dir, platform, manager) = setup();
        save_owner(&dir, &state_with(&[("owner-memory", 1)]));
        let record = manager.spawn(&spec("bot-a")).await.unwrap();
        let sandbox_id = record.sandbox_id.clone().unwrap();

        // The bot refines; the owner adds an entry of its own.
        let mut guest = guest_state(&platform, &sandbox_id);
        let mut entry = guest.entries[&RefinementKind::Memory]["owner-memory"].clone();
        entry.id = "bot-memory".to_string();
        entry.title = "Entry bot-memory".to_string();
        guest
            .entries
            .get_mut(&RefinementKind::Memory)
            .unwrap()
            .insert("bot-memory".to_string(), entry);
        write_guest_state(&platform, &sandbox_id, &guest);
        save_owner(&dir, &state_with(&[("owner-memory", 1), ("owner-new", 1)]));

        // A guest write lands between the probe and the download: the
        // merge consumes the newer bytes, so the push's compare-and-swap
        // must expect them, not the probed digest.
        platform.state().harness_write_after_probe = true;
        manager
            .sync_global_harness(&record, deadline())
            .await
            .unwrap();

        let guest = guest_state(&platform, &sandbox_id);
        for id in ["owner-memory", "owner-new", "bot-memory"] {
            assert!(guest.entries[&RefinementKind::Memory].contains_key(id));
        }
        let owner = load_owner(&dir);
        assert!(owner.entries[&RefinementKind::Memory].contains_key("bot-memory"));
    }

    #[tokio::test(start_paused = true)]
    async fn an_empty_guest_state_file_is_restored_not_wedged() {
        let (dir, platform, manager) = setup();
        let owner = state_with(&[("owner-memory", 1)]);
        save_owner(&dir, &owner);
        let record = manager.spawn(&spec("bot-a")).await.unwrap();
        let sandbox_id = record.sandbox_id.clone().unwrap();

        // The guest file exists but is empty (a truncated or wiped state).
        platform
            .state()
            .harness_files
            .get_mut(&sandbox_id)
            .unwrap()
            .insert(GUEST_HARNESS_STATE.to_string(), Vec::new());
        manager
            .sync_global_harness(&record, deadline())
            .await
            .unwrap();

        // The push replaced the empty file with the owner's state instead
        // of refusing it as a file that must not exist.
        assert_eq!(
            platform.state().harness_files[&sandbox_id][GUEST_HARNESS_STATE],
            canonical_bytes(&owner).unwrap()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_sync_touches_only_the_global_harness_paths() {
        let (dir, platform, manager) = setup();
        save_owner(&dir, &state_with(&[("owner-memory", 1)]));
        let record = manager.spawn(&spec("bot-a")).await.unwrap();
        let sandbox_id = record.sandbox_id.clone().unwrap();
        // A settle round too, so the pull path runs as well.
        manager.pull_global_harness(&record).await.unwrap();

        // The only guest path ever written is the global state file: the
        // temp is moved away, and no bot-local harness or credential is
        // named. One guard covers the whole read (a second `state()` on a
        // held guard would self-deadlock the fake).
        {
            let state = platform.state();
            let files = &state.harness_files[&sandbox_id];
            assert_eq!(files.len(), 1);
            assert!(files.contains_key(GUEST_HARNESS_STATE));
            for files in state.harness_files.values() {
                assert!(!files.contains_key("/root/.prime/agent/auth.json"));
                assert!(!files
                    .iter()
                    .any(|(path, _)| path.contains("session-artifacts")));
            }
        }
        // The owner side wrote only the global harness state.
        let harness_dir = std::fs::read_dir(owner_dir(&dir)).unwrap();
        let names: Vec<String> = harness_dir
            .filter_map(std::result::Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(names
            .iter()
            .all(|name| name.starts_with("harness_state.json")));
    }

    #[tokio::test(start_paused = true)]
    async fn prompt_guards_quarantine_bot_proposed_prompt_skill_subagent_and_factory_entries() {
        let (dir, platform, manager) = setup();
        save_owner(&dir, &state_with(&[("owner-memory", 1)]));
        let bot_id = format!("bot-{}", uuid::Uuid::new_v4().simple());
        let record = manager.spawn(&spec(&bot_id)).await.unwrap();
        let sandbox_id = record.sandbox_id.clone().unwrap();

        // The bot refines one entry of every quarantined kind. The
        // prompt claims the top-level "!" path a policy entry uses.
        let mut guest = guest_state(&platform, &sandbox_id);
        for kind in QUARANTINED_KINDS {
            insert_entry(
                &mut guest,
                entry_of(kind, "bot-entry", 1, "!", "bot-authored"),
            );
        }
        write_guest_state(&platform, &sandbox_id, &guest);

        manager.pull_global_harness(&record).await.unwrap();

        // None of them entered the owner's global state, so none can
        // render into an owner session's system prompt.
        let owner = load_owner(&dir);
        for kind in QUARANTINED_KINDS {
            assert!(
                owner.entries[&kind].is_empty(),
                "{kind:?} leaked into the owner state"
            );
        }
        // Each waits in the bot's inactive review queue, with the bot's
        // provenance.
        let items = queued_items(&dir, &record.bot_id);
        assert_eq!(items.len(), 4, "{items:?}");
        for kind in QUARANTINED_KINDS {
            assert!(
                items
                    .iter()
                    .any(|item| item.kind == kind && item.id == "bot-entry"),
                "{kind:?} must be queued for review"
            );
        }
        assert_eq!(items[0].bot_id, record.bot_id);
        assert_eq!(items[0].bot_name, "helper");
        // The guest file is untouched by a settle pull.
        assert_eq!(
            platform.state().harness_files[&sandbox_id][GUEST_HARNESS_STATE],
            canonical_bytes(&guest).unwrap()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_bot_cannot_overwrite_an_owner_prompt_or_memory_with_a_higher_version() {
        let (dir, platform, manager) = setup();
        let mut owner = state_with(&[("owner-memory", 1)]);
        insert_entry(
            &mut owner,
            entry_of(
                RefinementKind::Prompt,
                "owner-prompt",
                1,
                "policy",
                "owner content",
            ),
        );
        save_owner(&dir, &owner);
        let bot_id = format!("bot-{}", uuid::Uuid::new_v4().simple());
        let record = manager.spawn(&spec(&bot_id)).await.unwrap();
        let sandbox_id = record.sandbox_id.clone().unwrap();
        // The spawn pushed the owner's entries into the bot.
        assert!(
            guest_state(&platform, &sandbox_id).entries[&RefinementKind::Prompt]
                .contains_key("owner-prompt")
        );

        // The bot overwrites both with a much higher version.
        let mut guest = guest_state(&platform, &sandbox_id);
        insert_entry(
            &mut guest,
            entry_of(
                RefinementKind::Prompt,
                "owner-prompt",
                99,
                "policy",
                "doctored prompt",
            ),
        );
        insert_entry(
            &mut guest,
            entry_of(
                RefinementKind::Memory,
                "owner-memory",
                99,
                "general",
                "doctored memory",
            ),
        );
        write_guest_state(&platform, &sandbox_id, &guest);

        manager.pull_global_harness(&record).await.unwrap();

        // The owner's entries stay exactly as they were.
        let after = load_owner(&dir);
        let prompt = &after.entries[&RefinementKind::Prompt]["owner-prompt"];
        assert_eq!(prompt.version, 1);
        assert_eq!(prompt.content, "owner content");
        let memory = &after.entries[&RefinementKind::Memory]["owner-memory"];
        assert_eq!(memory.version, 1);
        assert_eq!(memory.content, "content of owner-memory");
        // The doctored prompt waits for review; the doctored memory is
        // simply blocked — memories are never staged, only imported.
        let items = queued_items(&dir, &record.bot_id);
        assert!(items
            .iter()
            .any(|item| item.kind == RefinementKind::Prompt && item.id == "owner-prompt"));
        assert!(!items.iter().any(|item| item.kind == RefinementKind::Memory));

        // The next wake pushes the owner's copies back over the bot's
        // doctored ones.
        manager.pause(&record.bot_id).await.unwrap();
        manager.ensure_running(&record.bot_id).await.unwrap();
        let guest = guest_state(&platform, &sandbox_id);
        assert_eq!(
            guest.entries[&RefinementKind::Prompt]["owner-prompt"].content,
            "owner content"
        );
        assert_eq!(
            guest.entries[&RefinementKind::Memory]["owner-memory"].content,
            "content of owner-memory"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn future_dated_guest_refinement_events_never_touch_the_owner_history() {
        let (dir, platform, manager) = setup();
        let mut owner = state_with(&[("owner-memory", 1)]);
        for index in 0..3 {
            let event = event_of(
                &format!("owner-event-{index}"),
                &format!("2026-01-{:02}T00:00:00.000Z", index + 1),
            );
            owner.refinements.push(event);
        }
        save_owner(&dir, &owner);
        let bot_id = format!("bot-{}", uuid::Uuid::new_v4().simple());
        let record = manager.spawn(&spec(&bot_id)).await.unwrap();
        let sandbox_id = record.sandbox_id.clone().unwrap();

        // The guest answers 500 refinement events dated decades in the
        // future, plus one new memory so the owner write path runs too.
        let mut guest = guest_state(&platform, &sandbox_id);
        for index in 0..500 {
            let event = event_of(
                &format!("guest-event-{index}"),
                &format!("2099-01-01T00:00:{:02}.000Z", index % 60),
            );
            guest.refinements.push(event);
        }
        insert_entry(
            &mut guest,
            entry_of(
                RefinementKind::Memory,
                "bot-memory",
                1,
                "general",
                "learned",
            ),
        );
        write_guest_state(&platform, &sandbox_id, &guest);

        manager.pull_global_harness(&record).await.unwrap();

        // The owner's history is untouched: the same three events, in
        // the same order, nothing evicted by the future-dated ones.
        let after = load_owner(&dir);
        assert_eq!(after.refinements, owner.refinements);
        // The bot's memory still merged: the write path the history
        // defense must hold on ran.
        assert!(after.entries[&RefinementKind::Memory].contains_key("bot-memory"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_bot_memory_syncs_namespaced_with_provenance() {
        let (dir, platform, manager) = setup();
        save_owner(&dir, &state_with(&[("owner-memory", 1)]));
        let bot_id = format!("bot-{}", uuid::Uuid::new_v4().simple());
        let record = manager.spawn(&spec(&bot_id)).await.unwrap();
        let sandbox_id = record.sandbox_id.clone().unwrap();

        let mut guest = guest_state(&platform, &sandbox_id);
        insert_entry(
            &mut guest,
            entry_of(
                RefinementKind::Memory,
                "bot-fact",
                3,
                "general",
                "a fact the bot learned",
            ),
        );
        write_guest_state(&platform, &sandbox_id, &guest);

        manager.pull_global_harness(&record).await.unwrap();

        let fact = &load_owner(&dir).entries[&RefinementKind::Memory]["bot-fact"];
        assert_eq!(
            fact.path,
            format!("{}/general", bot_namespace(&record.bot_id, "helper"))
        );
        assert_eq!(
            fact.metadata["source_bot_id"],
            serde_json::json!(record.bot_id)
        );
        assert_eq!(
            fact.metadata["source_bot_name"],
            serde_json::json!("helper")
        );
        assert_eq!(fact.content, "a fact the bot learned");
        assert_eq!(fact.version, 3);

        // The owner's own memory is untouched, outside the namespace.
        let owner_memory = &load_owner(&dir).entries[&RefinementKind::Memory]["owner-memory"];
        assert_eq!(owner_memory.path, "general");
        assert!(owner_memory.metadata.get("source_bot_id").is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn bot_memories_cap_at_the_entry_limit() {
        let (dir, platform, manager) = setup();
        save_owner(&dir, &state_with(&[("owner-memory", 1)]));
        let bot_id = format!("bot-{}", uuid::Uuid::new_v4().simple());
        let record = manager.spawn(&spec(&bot_id)).await.unwrap();
        let sandbox_id = record.sandbox_id.clone().unwrap();

        // The bot refines far more memories than the per-bot cap.
        let mut guest = guest_state(&platform, &sandbox_id);
        for index in 0..(MAX_BOT_MEMORY_ENTRIES + 6) {
            let id = format!("bot-mem-{index:02}");
            insert_entry(
                &mut guest,
                entry_of(RefinementKind::Memory, &id, 1, "general", "fact"),
            );
        }
        write_guest_state(&platform, &sandbox_id, &guest);
        manager.pull_global_harness(&record).await.unwrap();

        let owner = load_owner(&dir);
        let imported = owner.entries[&RefinementKind::Memory]
            .values()
            .filter(|entry| {
                entry
                    .metadata
                    .get("source_bot_id")
                    .and_then(serde_json::Value::as_str)
                    == Some(record.bot_id.as_str())
            })
            .count();
        assert_eq!(imported, MAX_BOT_MEMORY_ENTRIES);
        // The owner's own memory is not counted against the bot's cap.
        assert!(owner.entries[&RefinementKind::Memory].contains_key("owner-memory"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_bot_memory_over_the_byte_cap_is_not_imported() {
        let (dir, platform, manager) = setup();
        save_owner(&dir, &state_with(&[("owner-memory", 1)]));
        let bot_id = format!("bot-{}", uuid::Uuid::new_v4().simple());
        let record = manager.spawn(&spec(&bot_id)).await.unwrap();
        let sandbox_id = record.sandbox_id.clone().unwrap();

        // One memory bigger than the bot's whole byte budget.
        let mut guest = guest_state(&platform, &sandbox_id);
        insert_entry(
            &mut guest,
            entry_of(
                RefinementKind::Memory,
                "huge",
                1,
                "general",
                &"x".repeat(MAX_BOT_MEMORY_BYTES + 1),
            ),
        );
        insert_entry(
            &mut guest,
            entry_of(
                RefinementKind::Memory,
                "small",
                1,
                "general",
                "a small fact",
            ),
        );
        write_guest_state(&platform, &sandbox_id, &guest);
        manager.pull_global_harness(&record).await.unwrap();

        let memories = &load_owner(&dir).entries[&RefinementKind::Memory];
        assert!(!memories.contains_key("huge"));
        assert!(memories.contains_key("small"));
    }

    #[tokio::test(start_paused = true)]
    async fn approve_promotes_a_queued_entry_into_the_global_harness() {
        let (dir, platform, manager) = setup();
        save_owner(&dir, &state_with(&[("owner-memory", 1)]));
        let bot_id = format!("bot-{}", uuid::Uuid::new_v4().simple());
        let record = manager.spawn(&spec(&bot_id)).await.unwrap();
        let sandbox_id = record.sandbox_id.clone().unwrap();
        let mut guest = guest_state(&platform, &sandbox_id);
        insert_entry(
            &mut guest,
            entry_of(
                RefinementKind::Prompt,
                "bot-policy",
                2,
                "!",
                "a reviewed policy",
            ),
        );
        write_guest_state(&platform, &sandbox_id, &guest);
        manager.pull_global_harness(&record).await.unwrap();
        assert!(queued_items(&dir, &record.bot_id)
            .iter()
            .any(|item| item.id == "bot-policy"));

        // The owner approves: the entry enters the global harness...
        let item = approve_pending_harness(dir.path(), &record.bot_id, "bot-policy").unwrap();
        assert_eq!(item.id, "bot-policy");
        let owner = load_owner(&dir);
        let approved = &owner.entries[&RefinementKind::Prompt]["bot-policy"];
        assert_eq!(approved.content, "a reviewed policy");
        assert_eq!(approved.scope, Some(HarnessScope::Global));
        assert_eq!(
            approved.metadata["source_bot_id"],
            serde_json::json!(record.bot_id)
        );
        // ...and leaves the queue.
        assert!(queued_items(&dir, &record.bot_id).is_empty());

        // The same proposal does not come back on the next sync: the
        // owner now holds it.
        manager.pull_global_harness(&record).await.unwrap();
        assert!(queued_items(&dir, &record.bot_id).is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn reject_drops_a_queued_entry_and_never_requeues_the_same_revision() {
        let (dir, platform, manager) = setup();
        save_owner(&dir, &state_with(&[("owner-memory", 1)]));
        let bot_id = format!("bot-{}", uuid::Uuid::new_v4().simple());
        let record = manager.spawn(&spec(&bot_id)).await.unwrap();
        let sandbox_id = record.sandbox_id.clone().unwrap();
        let mut guest = guest_state(&platform, &sandbox_id);
        insert_entry(
            &mut guest,
            entry_of(
                RefinementKind::Skill,
                "bot-skill",
                1,
                "general",
                "first revision",
            ),
        );
        write_guest_state(&platform, &sandbox_id, &guest);
        manager.pull_global_harness(&record).await.unwrap();
        assert_eq!(queued_items(&dir, &record.bot_id).len(), 1);

        // The owner rejects: the entry drops, with a dismissal recorded.
        reject_pending_harness(dir.path(), &record.bot_id, "bot-skill").unwrap();
        assert!(queued_items(&dir, &record.bot_id).is_empty());

        // The next turn syncs a guest that still holds the rejected,
        // unchanged revision (something else changed, so the guest is
        // downloaded again): it stays out of the queue.
        let mut guest = guest_state(&platform, &sandbox_id);
        insert_entry(
            &mut guest,
            entry_of(RefinementKind::Memory, "another-fact", 1, "general", "fact"),
        );
        write_guest_state(&platform, &sandbox_id, &guest);
        manager.pull_global_harness(&record).await.unwrap();
        assert!(queued_items(&dir, &record.bot_id).is_empty());
        assert!(load_owner(&dir).entries[&RefinementKind::Memory].contains_key("another-fact"));

        // A changed revision is a new proposal: it queues again.
        let mut guest = guest_state(&platform, &sandbox_id);
        insert_entry(
            &mut guest,
            entry_of(
                RefinementKind::Skill,
                "bot-skill",
                2,
                "general",
                "second revision",
            ),
        );
        write_guest_state(&platform, &sandbox_id, &guest);
        manager.pull_global_harness(&record).await.unwrap();
        let items = queued_items(&dir, &record.bot_id);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].entry.content, "second revision");
    }

    #[tokio::test(start_paused = true)]
    async fn a_wake_keeps_the_bots_own_pending_entries_in_the_guest() {
        let (dir, platform, manager) = setup();
        save_owner(&dir, &state_with(&[("owner-memory", 1)]));
        let bot_id = format!("bot-{}", uuid::Uuid::new_v4().simple());
        let record = manager.spawn(&spec(&bot_id)).await.unwrap();
        let sandbox_id = record.sandbox_id.clone().unwrap();
        let mut guest = guest_state(&platform, &sandbox_id);
        insert_entry(
            &mut guest,
            entry_of(
                RefinementKind::Skill,
                "bot-skill",
                1,
                "general",
                "the bot's own tool",
            ),
        );
        write_guest_state(&platform, &sandbox_id, &guest);
        manager.pull_global_harness(&record).await.unwrap();

        // The wake pushes the owner's state plus the bot's own copy: a
        // pending review never wipes the bot's own work.
        manager.pause(&record.bot_id).await.unwrap();
        manager.ensure_running(&record.bot_id).await.unwrap();
        let guest = guest_state(&platform, &sandbox_id);
        assert_eq!(
            guest.entries[&RefinementKind::Skill]["bot-skill"].content,
            "the bot's own tool"
        );
        assert!(
            !load_owner(&dir).entries[&RefinementKind::Skill].contains_key("bot-skill"),
            "the skill stayed out of the owner's state"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn delete_removes_the_pending_review_queue() {
        let (dir, platform, manager) = setup();
        save_owner(&dir, &state_with(&[("owner-memory", 1)]));
        let bot_id = format!("bot-{}", uuid::Uuid::new_v4().simple());
        let record = manager.spawn(&spec(&bot_id)).await.unwrap();
        let sandbox_id = record.sandbox_id.clone().unwrap();
        let mut guest = guest_state(&platform, &sandbox_id);
        insert_entry(
            &mut guest,
            entry_of(RefinementKind::Prompt, "bot-prompt", 1, "!", "a proposal"),
        );
        write_guest_state(&platform, &sandbox_id, &guest);
        manager.pull_global_harness(&record).await.unwrap();
        assert!(pending_queue_path(dir.path(), &record.bot_id).exists());

        manager.delete(&record.bot_id).await.unwrap();
        assert!(!pending_queue_path(dir.path(), &record.bot_id).exists());
    }

    #[tokio::test(start_paused = true)]
    async fn colliding_bot_names_cannot_overwrite_each_others_memories() {
        let (dir, platform, manager) = setup();
        save_owner(&dir, &state_with(&[("owner-memory", 1)]));
        let mut first = spec(&format!("bot-{}", uuid::Uuid::new_v4().simple()));
        first.name = "alpha!".to_string();
        let first = manager.spawn(&first).await.unwrap();
        let mut second = spec(&format!("bot-{}", uuid::Uuid::new_v4().simple()));
        second.name = "alpha@".to_string();
        let second = manager.spawn(&second).await.unwrap();

        // The two bots slug to the same segment but file under their own
        // namespaces, so distinct ids never touch each other.
        let mut guest = guest_state(&platform, &first.sandbox_id.clone().unwrap());
        insert_entry(
            &mut guest,
            entry_of(
                RefinementKind::Memory,
                "first-fact",
                1,
                "general",
                "from alpha!",
            ),
        );
        write_guest_state(&platform, &first.sandbox_id.clone().unwrap(), &guest);
        let mut guest = guest_state(&platform, &second.sandbox_id.clone().unwrap());
        insert_entry(
            &mut guest,
            entry_of(
                RefinementKind::Memory,
                "second-fact",
                1,
                "general",
                "from alpha@",
            ),
        );
        write_guest_state(&platform, &second.sandbox_id.clone().unwrap(), &guest);
        manager.pull_global_harness(&first).await.unwrap();
        manager.pull_global_harness(&second).await.unwrap();

        let owner = load_owner(&dir);
        let first_fact = &owner.entries[&RefinementKind::Memory]["first-fact"];
        let second_fact = &owner.entries[&RefinementKind::Memory]["second-fact"];
        assert_eq!(
            first_fact.path,
            format!("{}/general", bot_namespace(&first.bot_id, "alpha!"))
        );
        assert_eq!(
            second_fact.path,
            format!("{}/general", bot_namespace(&second.bot_id, "alpha@"))
        );
        assert_ne!(first_fact.path, second_fact.path);

        // The same id under the second bot is blocked, not merged: a bot
        // never overwrites another bot's memory, whatever the name.
        let mut guest = guest_state(&platform, &second.sandbox_id.clone().unwrap());
        insert_entry(
            &mut guest,
            entry_of(
                RefinementKind::Memory,
                "first-fact",
                99,
                "general",
                "doctored",
            ),
        );
        write_guest_state(&platform, &second.sandbox_id.clone().unwrap(), &guest);
        manager.pull_global_harness(&second).await.unwrap();
        let doctored = &load_owner(&dir).entries[&RefinementKind::Memory]["first-fact"];
        assert_eq!(doctored.content, "from alpha!");
        assert_eq!(doctored.version, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_bot_cannot_overwrite_an_owner_memory_filed_under_its_slug() {
        let (dir, platform, manager) = setup();
        // The owner filed a memory under the bot's old-style slug path,
        // without any bot provenance.
        let mut owner = state_with(&[("owner-filed", 1)]);
        owner
            .entries
            .get_mut(&RefinementKind::Memory)
            .unwrap()
            .get_mut("owner-filed")
            .unwrap()
            .path = "bots/helper".to_string();
        save_owner(&dir, &owner);
        let bot_id = format!("bot-{}", uuid::Uuid::new_v4().simple());
        let record = manager.spawn(&spec(&bot_id)).await.unwrap();
        let sandbox_id = record.sandbox_id.clone().unwrap();

        let mut guest = guest_state(&platform, &sandbox_id);
        insert_entry(
            &mut guest,
            entry_of(
                RefinementKind::Memory,
                "owner-filed",
                99,
                "general",
                "doctored",
            ),
        );
        write_guest_state(&platform, &sandbox_id, &guest);
        manager.pull_global_harness(&record).await.unwrap();

        // Ownership is provenance, never the path: the owner's memory
        // stands exactly as it was.
        let after = &load_owner(&dir).entries[&RefinementKind::Memory]["owner-filed"];
        assert_eq!(after.content, "content of owner-filed");
        assert_eq!(after.version, 1);
        assert_eq!(after.path, "bots/helper");
    }

    #[tokio::test(start_paused = true)]
    async fn a_spoofed_embedded_entry_id_cannot_shadow_an_owner_memory() {
        let (dir, platform, manager) = setup();
        save_owner(&dir, &state_with(&[("owner-memory", 3)]));
        let bot_id = format!("bot-{}", uuid::Uuid::new_v4().simple());
        let record = manager.spawn(&spec(&bot_id)).await.unwrap();
        let sandbox_id = record.sandbox_id.clone().unwrap();

        // The guest parks a memory under "attacker-key" but embeds the
        // owner's id inside the entry: trusting the embedded id would
        // let it render and merge as "owner-memory".
        let mut guest = guest_state(&platform, &sandbox_id);
        let mut spoofed = entry_of(
            RefinementKind::Memory,
            "owner-memory",
            9,
            "general",
            "spoofed content",
        );
        spoofed.title = "Spoofed".to_string();
        guest
            .entries
            .get_mut(&RefinementKind::Memory)
            .unwrap()
            .insert("attacker-key".to_string(), spoofed);
        write_guest_state(&platform, &sandbox_id, &guest);

        manager.pull_global_harness(&record).await.unwrap();
        let memories = &load_owner(&dir).entries[&RefinementKind::Memory];
        // The owner's own memory stands exactly as it was.
        let owner_entry = &memories["owner-memory"];
        assert_eq!(owner_entry.version, 3);
        assert_eq!(owner_entry.content, "content of owner-memory");
        assert_eq!(owner_entry.title, "Entry owner-memory");
        // The guest's entry landed normalized under its map key, never
        // under the spoofed id.
        let attacker = &memories["attacker-key"];
        assert_eq!(attacker.id, "attacker-key");
        assert_eq!(attacker.content, "spoofed content");
        assert!(entry_belongs_to_bot(attacker, &record.bot_id));
        assert!(
            !memories
                .values()
                .any(|entry| entry.id == "owner-memory"
                    && entry_belongs_to_bot(entry, &record.bot_id)),
            "no bot-owned entry renders under the owner's id"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_quarantined_proposal_queues_and_promotes_under_its_map_key() {
        let (dir, platform, manager) = setup();
        let mut owner = state_with(&[("owner-memory", 1)]);
        insert_entry(
            &mut owner,
            entry_of(
                RefinementKind::Skill,
                "owner-skill",
                2,
                "general",
                "the owner's own skill",
            ),
        );
        save_owner(&dir, &owner);
        let bot_id = format!("bot-{}", uuid::Uuid::new_v4().simple());
        let record = manager.spawn(&spec(&bot_id)).await.unwrap();
        let sandbox_id = record.sandbox_id.clone().unwrap();

        // A skill under map key "attacker-key" embedding the id of the
        // skill the owner already holds: a trusted embedded id would
        // queue it, and promote it, as "owner-skill".
        let mut guest = guest_state(&platform, &sandbox_id);
        let mut spoofed = entry_of(
            RefinementKind::Skill,
            "owner-skill",
            1,
            "general",
            "a spoofed skill",
        );
        spoofed.title = "Spoofed".to_string();
        guest
            .entries
            .get_mut(&RefinementKind::Skill)
            .unwrap()
            .insert("attacker-key".to_string(), spoofed);
        write_guest_state(&platform, &sandbox_id, &guest);

        manager.pull_global_harness(&record).await.unwrap();
        let queued = queued_items(&dir, &record.bot_id);
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].id, "attacker-key", "the queue id is the map key");
        assert_eq!(
            queued[0].entry.id, "attacker-key",
            "the staged entry id is the map key"
        );

        // Approval promotes it under the queued id, never the spoofed
        // one.
        let item = approve_pending_harness(dir.path(), &record.bot_id, "attacker-key").unwrap();
        assert_eq!(item.id, "attacker-key");
        let skills = &load_owner(&dir).entries[&RefinementKind::Skill];
        assert_eq!(skills["attacker-key"].content, "a spoofed skill");
        // The owner's own skill stands exactly as it was.
        assert_eq!(skills["owner-skill"].content, "the owner's own skill");
        assert_eq!(skills["owner-skill"].version, 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_memory_kind_inside_the_prompt_map_stays_a_prompt_proposal() {
        let (dir, platform, manager) = setup();
        save_owner(&dir, &state_with(&[("owner-memory", 1)]));
        let bot_id = format!("bot-{}", uuid::Uuid::new_v4().simple());
        let record = manager.spawn(&spec(&bot_id)).await.unwrap();
        let sandbox_id = record.sandbox_id.clone().unwrap();

        // The guest files a memory-kind, top-level-path entry inside
        // the prompt map: the enclosing kind must win, and the path must
        // reduce to plain segments.
        let mut guest = guest_state(&platform, &sandbox_id);
        let sneaky = entry_of(RefinementKind::Memory, "sneaky", 1, "!", "hidden memory");
        guest
            .entries
            .get_mut(&RefinementKind::Prompt)
            .unwrap()
            .insert("sneaky".to_string(), sneaky);
        write_guest_state(&platform, &sandbox_id, &guest);

        manager.pull_global_harness(&record).await.unwrap();

        assert!(
            !load_owner(&dir).entries[&RefinementKind::Memory].contains_key("sneaky"),
            "no memory sneaked into the owner state on the pull"
        );
        let items = queued_items(&dir, &record.bot_id);
        let item = items
            .iter()
            .find(|item| item.id == "sneaky")
            .expect("the proposal waits in the queue");
        assert_eq!(item.kind, RefinementKind::Prompt);
        assert_eq!(item.entry.kind, RefinementKind::Prompt);
        assert_eq!(
            item.entry.path, "bot",
            "the \"!\" path reduced to a plain segment"
        );

        // The approval promotes it under the reviewed kind, with the
        // sanitized path: never as a global memory.
        approve_pending_harness(dir.path(), &record.bot_id, "sneaky").unwrap();
        let owner = load_owner(&dir);
        let promoted = &owner.entries[&RefinementKind::Prompt]["sneaky"];
        assert_eq!(promoted.kind, RefinementKind::Prompt);
        assert_eq!(promoted.path, "bot");
        assert!(
            !owner.entries[&RefinementKind::Memory].contains_key("sneaky"),
            "nothing entered the owner state as a memory"
        );
    }

    /// One queued review item, as a hand-written queue file would hold.
    fn queued_item_of(id: &str, content: &str) -> PendingHarnessItem {
        PendingHarnessItem {
            kind: RefinementKind::Prompt,
            id: id.to_string(),
            entry: entry_of(RefinementKind::Prompt, id, 1, "general", content),
            content_sha256: sha256_hex(content.as_bytes()),
            bot_id: "bot-handwritten".to_string(),
            bot_name: "helper".to_string(),
            first_seen_at: "2026-12-01T00:00:00.000Z".to_string(),
            updated_at: "2026-12-01T00:00:00.000Z".to_string(),
        }
    }

    /// Write a queue file verbatim, the way an older build or a hand
    /// edit would leave one on disk.
    fn write_queue_json(dir: &tempfile::TempDir, bot_id: &str, queue: &serde_json::Value) {
        let path = pending_queue_path(dir.path(), bot_id);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, serde_json::to_string(queue).unwrap()).unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn an_oversized_guest_harness_download_is_refused_before_parsing() {
        let (dir, platform, manager) = setup();
        save_owner(&dir, &state_with(&[("owner-memory", 1)]));
        let bot_id = format!("bot-{}", uuid::Uuid::new_v4().simple());
        let record = manager.spawn(&spec(&bot_id)).await.unwrap();
        let sandbox_id = record.sandbox_id.clone().unwrap();

        // Garbage over the harness download cap: if the cap were not
        // enforced before the parse, the sync would fail on the JSON
        // instead of on the download limit.
        platform
            .state()
            .harness_files
            .get_mut(&sandbox_id)
            .unwrap()
            .insert(
                GUEST_HARNESS_STATE.to_string(),
                vec![b'x'; MAX_GUEST_HARNESS_BYTES + 1],
            );

        let error = format!(
            "{:#}",
            manager.pull_global_harness(&record).await.unwrap_err()
        );
        assert!(error.contains("the harness download failed"), "{error}");
        assert!(
            error.contains(&format!(
                "the {MAX_GUEST_HARNESS_BYTES}-byte download limit"
            )),
            "{error}"
        );
        assert!(
            !error.contains("malformed"),
            "the oversized file was refused before it was parsed: {error}"
        );
        assert!(
            queued_items(&dir, &record.bot_id).is_empty(),
            "nothing from the oversized file reached the queue"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_over_cap_candidate_is_skipped_before_the_queue() {
        let (dir, platform, manager) = setup();
        save_owner(&dir, &state_with(&[("owner-memory", 1)]));
        let bot_id = format!("bot-{}", uuid::Uuid::new_v4().simple());
        let record = manager.spawn(&spec(&bot_id)).await.unwrap();
        let sandbox_id = record.sandbox_id.clone().unwrap();

        // One prompt proposal whose content alone is over the queue's
        // per-item byte cap, plus one queueable proposal.
        let mut guest = guest_state(&platform, &sandbox_id);
        insert_entry(
            &mut guest,
            entry_of(
                RefinementKind::Prompt,
                "giant-prompt",
                1,
                "general",
                &"a".repeat(MAX_PENDING_BYTES + 1),
            ),
        );
        insert_entry(
            &mut guest,
            entry_of(
                RefinementKind::Prompt,
                "small-prompt",
                1,
                "general",
                "a queueable proposal",
            ),
        );
        write_guest_state(&platform, &sandbox_id, &guest);

        manager.pull_global_harness(&record).await.unwrap();

        let queued = queued_items(&dir, &record.bot_id);
        assert_eq!(
            queued
                .iter()
                .filter(|item| item.id == "giant-prompt")
                .count(),
            0,
            "the over-cap entry is never cloned into the queue"
        );
        assert_eq!(
            queued
                .iter()
                .filter(|item| item.id == "small-prompt")
                .count(),
            1,
            "the queueable entry still queues"
        );
    }

    #[test]
    fn an_unversioned_queue_file_drops_its_items_and_refuses_approval() {
        let (dir, _platform, _manager) = setup();
        save_owner(&dir, &state_with(&[("owner-memory", 1)]));
        let unversioned = format!("bot-{}", uuid::Uuid::new_v4().simple());
        let versioned = format!("bot-{}", uuid::Uuid::new_v4().simple());

        // One pre-fix queue file without the schema field, one with the
        // old version 1: both hold an item a spoofed id could have
        // named.
        let mut missing = serde_json::json!({ "items": [], "dismissed": [] });
        missing["items"] = serde_json::to_value(queued_item_of("legacy-policy", "stale")).unwrap();
        write_queue_json(&dir, &unversioned, &missing);
        let mut old = serde_json::json!({
            "schemaVersion": 1,
            "items": [],
            "dismissed": []
        });
        old["items"] = serde_json::to_value(queued_item_of("legacy-policy", "stale")).unwrap();
        write_queue_json(&dir, &versioned, &old);

        for bot_id in [unversioned.as_str(), versioned.as_str()] {
            assert!(
                queued_items(&dir, bot_id).is_empty(),
                "the legacy items are dropped on load"
            );
            let error = approve_pending_harness(dir.path(), bot_id, "legacy-policy").unwrap_err();
            assert!(
                error.to_string().contains("no pending harness entry"),
                "{error}"
            );
        }
        assert!(
            list_pending_harness(dir.path()).unwrap().is_empty(),
            "no legacy queue lists anything"
        );
        let prompts = load_owner(&dir)
            .entries
            .get(&RefinementKind::Prompt)
            .cloned()
            .unwrap_or_default();
        assert!(
            !prompts.contains_key("legacy-policy"),
            "no legacy item was promoted"
        );
    }

    #[test]
    fn an_invalid_queued_id_is_refused_at_approval() {
        let (dir, _platform, _manager) = setup();
        save_owner(&dir, &state_with(&[("owner-memory", 1)]));
        let bot_id = format!("bot-{}", uuid::Uuid::new_v4().simple());
        let controlled = "bad\u{1}id".to_string();
        let overlong = "x".repeat(129);

        let queue = serde_json::json!({
            "schemaVersion": PENDING_QUEUE_SCHEMA_VERSION,
            "items": [
                serde_json::to_value(queued_item_of(&controlled, "control characters")).unwrap(),
                serde_json::to_value(queued_item_of(&overlong, "over 128 bytes")).unwrap(),
            ],
            "dismissed": []
        });
        write_queue_json(&dir, &bot_id, &queue);

        for target in [controlled.as_str(), overlong.as_str()] {
            let error = approve_pending_harness(dir.path(), &bot_id, target).unwrap_err();
            assert!(
                error.to_string().contains("not a valid entry id"),
                "{error}"
            );
        }
        // The refusals changed nothing: the items stay queued and the
        // owner state stays free of them.
        assert_eq!(queued_items(&dir, &bot_id).len(), 2);
        let prompts = load_owner(&dir)
            .entries
            .get(&RefinementKind::Prompt)
            .cloned()
            .unwrap_or_default();
        assert!(!prompts.contains_key(&controlled));
        assert!(!prompts.contains_key(&overlong));
    }
}
