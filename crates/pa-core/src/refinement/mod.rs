//! Continual harness state: entries, refinement events, persistence,
//! merge, history, and prompt rendering.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use crate::file_read_cache::{FileIdentity, FileReadCache};

/// Refinement entry kinds (the continual harness component set).
pub const REFINEMENT_KINDS: [&str; 5] = ["prompt", "memory", "skill", "subagent", "factory"];

/// Directory name under the agent dir (or session artifact dir).
pub const HARNESS_STATE_DIR_NAME: &str = "harness";
pub const REFINEMENT_HISTORY_FILE_NAME: &str = "refinement_history.jsonl";

/// Default overview limits (TS `DEFAULT_OVERVIEW_*` constants).
pub const DEFAULT_OVERVIEW_ENTRY_LIMIT: usize = 3;
pub const DEFAULT_OVERVIEW_REFINEMENT_LIMIT: usize = 10;
pub const DEFAULT_OVERVIEW_CONTENT_LIMIT: usize = 140;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RefinementKind {
    Prompt,
    Memory,
    Skill,
    Subagent,
    Factory,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RefinementAction {
    Create,
    Update,
    Delete,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HarnessScope {
    Local,
    Global,
}

/// One editable continual harness entry. The TS schema keeps
/// `created_at`/`updated_at` snake-cased (the rest of the fields are
/// single words).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HarnessEntry {
    pub id: String,
    pub kind: RefinementKind,
    pub title: String,
    pub content: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<HarnessScope>,
    pub reference: serde_json::Map<String, serde_json::Value>,
    #[serde(rename = "arguments")]
    pub arguments: serde_json::Map<String, serde_json::Value>,
    pub metadata: serde_json::Map<String, serde_json::Value>,
    pub source: String,
    #[serde(rename = "created_at")]
    pub created_at: String,
    #[serde(rename = "updated_at")]
    pub updated_at: String,
    pub version: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HarnessRefinementEvent {
    pub id: String,
    pub trigger: String,
    pub changes: Vec<String>,
    pub evidence: String,
    pub outcome: String,
    /// The TS event schema keeps the snake-cased `created_at`.
    #[serde(rename = "created_at")]
    pub created_at: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HarnessState {
    pub schema: u64,
    /// Entries keyed by kind, then id. Ordered (`BTreeMap`): the state
    /// serializes to the on-disk harness JSON, and unordered iteration
    /// would write random key order (and churn the file between runs).
    pub entries: BTreeMap<RefinementKind, BTreeMap<String, HarnessEntry>>,
    pub refinements: Vec<HarnessRefinementEvent>,
}

#[must_use]
pub fn empty_harness_state() -> HarnessState {
    HarnessState {
        schema: 1,
        entries: [
            (RefinementKind::Prompt, BTreeMap::new()),
            (RefinementKind::Memory, BTreeMap::new()),
            (RefinementKind::Skill, BTreeMap::new()),
            (RefinementKind::Subagent, BTreeMap::new()),
            (RefinementKind::Factory, BTreeMap::new()),
        ]
        .into_iter()
        .collect(),
        refinements: Vec::new(),
    }
}

fn kind_from_name(name: &str) -> RefinementKind {
    match name {
        "prompt" => RefinementKind::Prompt,
        "memory" => RefinementKind::Memory,
        "skill" => RefinementKind::Skill,
        "factory" => RefinementKind::Factory,
        _ => RefinementKind::Subagent,
    }
}

#[must_use]
pub fn get_global_harness_state_dir(agent_dir: &Path) -> PathBuf {
    agent_dir.join(HARNESS_STATE_DIR_NAME)
}

#[must_use]
pub fn get_local_harness_state_dir(session_artifact_dir: Option<&Path>) -> Option<PathBuf> {
    session_artifact_dir.map(|dir| dir.join(HARNESS_STATE_DIR_NAME))
}

#[must_use]
pub fn get_harness_state_path(harness_state_dir: &Path) -> PathBuf {
    harness_state_dir.join("harness_state.json")
}

/// The file a harness-state writer must lock and write: the state file
/// resolved through file symlinks. The kernel resolves the same way for
/// both halves (`harness.py`'s `_locked` locks `realpath(state).lock`,
/// its save replaces the real file and leaves aliases in place), so a
/// file symlink at `harness_state.json` names the real file behind it —
/// locking or renaming the alias would miss the kernel's lock entirely
/// and replace the link itself. Every other spelling stays as given: a
/// missing or regular file, or a symlinked parent directory (the OS
/// resolves those on `mkdir` and rename).
pub(crate) fn resolved_state_file(state_path: &Path) -> PathBuf {
    let mut current = state_path.to_path_buf();
    // Follow a chain of file links the way `realpath` does; the bound
    // mirrors the OS's own ELOOP guard against cyclic links.
    for _ in 0..40 {
        let Ok(target) = std::fs::read_link(&current) else {
            return current;
        };
        current = if target.is_absolute() {
            target
        } else {
            current
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join(target)
        };
    }
    current
}

/// The settings file the factory opt-in gate reads: the agent dir's
/// settings.json, the same document the kernel-side gate resolves through
/// `PRIME_AGENT_CODING_AGENT_DIR` (the host exports the session's agent
/// dir to the kernel, so both sides read one setting).
pub const FACTORY_SETTINGS_FILE_NAME: &str = "settings.json";

/// The one refusal every gated factory surface raises while the opt-in is
/// off. Byte-identical to the kernel's `FACTORY_DISABLED_MESSAGE`
/// (`prime-agent-runtime/src/rlm/factory.py`), so one exact message pins
/// both sides of the gate.
pub const FACTORY_DISABLED_MESSAGE: &str = "the factory is disabled; run /factory on to enable it";

/// The `factory.enabled` opt-in setting (default off), read leniently from
/// the agent dir's settings.json exactly like the kernel-side
/// `rlm.factory.factory_enabled()`: a missing file or key, a wrong-typed
/// value, or a corrupt document all read as the fail-closed disabled
/// default, so an unreadable setting refuses the factory instead of
/// silently enabling it.
#[must_use]
pub fn factory_enabled(agent_dir: &Path) -> bool {
    let Ok(raw) = std::fs::read_to_string(agent_dir.join(FACTORY_SETTINGS_FILE_NAME)) else {
        return false;
    };
    let Ok(document) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return false;
    };
    document
        .get("factory")
        .and_then(|factory| factory.get("enabled"))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
}

/// The intermediate deserialization shape for [`load_harness_state`]: parse the document's
/// top-level once, keep each entry and refinement as a `&RawValue` so malformed individual rows
/// can be skipped without re-parsing the whole document into a `serde_json::Value` tree.
#[derive(Deserialize)]
struct ParsedHarnessState<'a> {
    #[serde(default, borrow)]
    schema: Option<&'a RawValue>,
    #[serde(default, borrow)]
    entries: Option<&'a RawValue>,
    #[serde(default, borrow)]
    refinements: Option<&'a RawValue>,
}

fn parse_harness_state(raw: &str, scope: HarnessScope) -> anyhow::Result<HarnessState> {
    if !raw.trim_start().starts_with('{') {
        anyhow::bail!("expected top-level JSON object");
    }
    let parsed = serde_json::from_str::<ParsedHarnessState<'_>>(raw)?;
    let mut state = empty_harness_state();
    state.schema = parsed
        .schema
        .and_then(|raw_schema| serde_json::from_str::<u64>(raw_schema.get()).ok())
        .unwrap_or(1);
    // Only known kind sections populate buckets; unknown top-level keys under `entries` are
    // skipped, matching the previous `for kind in REFINEMENT_KINDS` loop.
    if let Some(entries_map) = parsed.entries.and_then(|raw_entries| {
        serde_json::from_str::<BTreeMap<String, &RawValue>>(raw_entries.get()).ok()
    }) {
        for kind in REFINEMENT_KINDS {
            let Some(records) = entries_map.get(kind).and_then(|raw_bucket| {
                serde_json::from_str::<BTreeMap<String, &RawValue>>(raw_bucket.get()).ok()
            }) else {
                continue;
            };
            let kind_key = kind_from_name(kind);
            let bucket = state.entries.get_mut(&kind_key).unwrap();
            for (id, raw_entry) in records {
                let Ok(mut entry) = serde_json::from_str::<HarnessEntry>(raw_entry.get()) else {
                    continue;
                };
                entry.scope = Some(entry.scope.unwrap_or(scope));
                bucket.insert(id, entry);
            }
        }
    }
    if let Some(refinements) = parsed.refinements.and_then(|raw_refinements| {
        serde_json::from_str::<Vec<&RawValue>>(raw_refinements.get()).ok()
    }) {
        state.refinements = refinements
            .iter()
            .filter_map(|event| serde_json::from_str::<HarnessRefinementEvent>(event.get()).ok())
            .collect();
    }
    Ok(state)
}

/// Per-scope process-wide caches of parsed harness states so loading the same directory under
/// `Global` vs `Local` can never cross-contaminate default entry scopes.
/// `LOCAL_HARNESS_STATE_CACHE` is bounded because saved-session enumeration probes many
/// per-session local harness files over a daemon's lifetime.
static GLOBAL_HARNESS_STATE_CACHE: FileReadCache<Arc<HarnessState>> = FileReadCache::new();
static LOCAL_HARNESS_STATE_CACHE: FileReadCache<Arc<HarnessState>> = FileReadCache::bounded(64);

fn harness_cache_for_scope(scope: HarnessScope) -> &'static FileReadCache<Arc<HarnessState>> {
    match scope {
        HarnessScope::Global => &GLOBAL_HARNESS_STATE_CACHE,
        HarnessScope::Local => &LOCAL_HARNESS_STATE_CACHE,
    }
}

fn shared_empty_harness_state() -> Arc<HarnessState> {
    static EMPTY: OnceLock<Arc<HarnessState>> = OnceLock::new();
    Arc::clone(EMPTY.get_or_init(|| Arc::new(empty_harness_state())))
}

/// Load harness state; a corrupt or unreadable file degrades to empty rather
/// than throwing (prompt builds run on every turn).
#[must_use]
pub fn load_harness_state(harness_state_dir: &Path, scope: HarnessScope) -> HarnessState {
    let shared = load_harness_state_cached(harness_state_dir, scope);
    // Clone the shared state so the public signature's by-value `HarnessState` contract holds;
    // callers that only read can call [`load_harness_state_cached`] and keep the `Arc`.
    (*shared).clone()
}

/// Load harness state through the process-wide parsed-state cache: a stat identity match returns
/// the shared `Arc<HarnessState>`, a miss parses the document once and stores the result.
///
/// Callers that only read the state (counting entries, rendering the digest, fingerprinting)
/// avoid both the parse and the deep clone the by-value [`load_harness_state`] has to pay.
#[must_use]
pub fn load_harness_state_cached(
    harness_state_dir: &Path,
    scope: HarnessScope,
) -> Arc<HarnessState> {
    load_harness_state_cached_with_generation(harness_state_dir, scope).0
}

/// Same as [`load_harness_state_cached`], returning an ABA-safe monotonic generation (`0` for the
/// shared empty state when no file exists) suitable for downstream memoization keys.
#[must_use]
pub(crate) fn load_harness_state_cached_with_generation(
    harness_state_dir: &Path,
    scope: HarnessScope,
) -> (Arc<HarnessState>, u64) {
    let state_path = get_harness_state_path(harness_state_dir);
    let cache = harness_cache_for_scope(scope);
    if let Some(identity) = FileIdentity::from_path(&state_path) {
        if let Some(cached) = cache.get_with_generation(&state_path, identity) {
            return cached;
        }
    }
    // Read directly from one open descriptor and close it immediately before
    // parsing or re-stating, so Windows concurrent renames never hit a held
    // reader handle while still matching `fd_identity` to the exact bytes read.
    let (raw, fd_identity) = {
        let Ok(mut file) = std::fs::File::open(&state_path) else {
            cache.invalidate(&state_path);
            return (shared_empty_harness_state(), 0);
        };
        let fd_identity = file
            .metadata()
            .ok()
            .as_ref()
            .and_then(FileIdentity::from_metadata);
        let mut raw = String::new();
        if std::io::Read::read_to_string(&mut file, &mut raw).is_err() {
            return (shared_empty_harness_state(), 0);
        }
        (raw, fd_identity)
    };
    let parsed =
        Arc::new(parse_harness_state(&raw, scope).unwrap_or_else(|_| empty_harness_state()));
    // Only cache when the path still points to the same file we read, so an
    // in-flight reader cannot reinsert an older snapshot after a concurrent save.
    if let Some(identity) = fd_identity {
        if FileIdentity::from_path(&state_path) == Some(identity) {
            let generation = cache.insert_with_generation(state_path, identity, parsed.clone());
            return (parsed, generation);
        }
    }
    (parsed, cache.fresh_generation())
}

/// Load `harness_state.json` directly from disk for a mutating update (uncached).
/// Returns an empty state only when the file does not exist (`NotFound`); I/O errors,
/// malformed JSON, and non-object documents return `Err` so updates never overwrite
/// corrupt files with empty state.
///
/// # Errors
///
/// Returns an error if reading or parsing an existing `harness_state.json` fails.
///
/// # Panics
///
/// The `get_mut(kind).unwrap()` cannot panic: the empty state pre-populates every kind map.
pub fn try_load_harness_state_for_update(
    harness_state_dir: &Path,
    scope: HarnessScope,
) -> anyhow::Result<HarnessState> {
    let state_path = get_harness_state_path(harness_state_dir);
    let raw = match std::fs::read_to_string(&state_path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(empty_harness_state()),
        Err(err) => {
            return Err(anyhow::anyhow!(
                "Failed to read harness state {}: {err}",
                state_path.display()
            ));
        }
    };
    parse_harness_state(&raw, scope).map_err(|err| {
        anyhow::anyhow!(
            "Refusing to overwrite unreadable harness state {}: {err}",
            state_path.display()
        )
    })
}

/// Merge global + local states: local ids conflict-prefixed with their scope.
///
/// # Panics
///
/// The `get_mut(kind).unwrap()` cannot panic: the empty state pre-populates every kind map.
#[must_use]
pub fn merge_harness_states(
    global_state: &HarnessState,
    local_state: Option<&HarnessState>,
) -> HarnessState {
    let mut merged = empty_harness_state();
    merged.schema = global_state
        .schema
        .max(local_state.map_or(1, |state| state.schema));
    for kind in REFINEMENT_KINDS {
        let kind_key = kind_from_name(kind);
        let global_entries = &global_state.entries[&kind_key];
        for (id, entry) in global_entries {
            let mut scoped = entry.clone();
            scoped.scope = Some(HarnessScope::Global);
            merged
                .entries
                .get_mut(&kind_key)
                .unwrap()
                .insert(id.clone(), scoped);
        }
        if let Some(local_entries) = local_state.map(|state| &state.entries[&kind_key]) {
            for (id, entry) in local_entries {
                let mut scoped = entry.clone();
                scoped.scope = Some(HarnessScope::Local);
                let merged_id = if merged.entries[&kind_key].contains_key(id) {
                    format!("local:{id}")
                } else {
                    id.clone()
                };
                merged
                    .entries
                    .get_mut(&kind_key)
                    .unwrap()
                    .insert(merged_id, scoped);
            }
        }
    }
    merged.refinements.clone_from(&global_state.refinements);
    if let Some(local_state) = local_state {
        merged.refinements.extend(local_state.refinements.clone());
    }
    merged
}

/// Atomically save harness state (0o600 for new files).
///
/// # Errors
///
/// Error when the directory cannot be created, serialization fails, or the atomic write fails.
pub fn save_harness_state(
    harness_state_dir: &Path,
    state: &HarnessState,
) -> anyhow::Result<PathBuf> {
    std::fs::create_dir_all(harness_state_dir)?;
    // Replace the real file behind a state symlink, never the alias: the
    // link survives and both writers keep naming one file.
    let state_path = resolved_state_file(&get_harness_state_path(harness_state_dir));
    let content = format!("{}\n", serde_json::to_string_pretty(state)?);
    crate::settings::storage::atomic_write_with(
        &state_path,
        &content,
        crate::settings::storage::AtomicWriteOptions { fsync: true },
    )?;
    // The stat identity shifts after the rename, so a reader would miss anyway; invalidate
    // explicitly so the next load reparses from fresh bytes without relying on stat granularity.
    GLOBAL_HARNESS_STATE_CACHE.invalidate(&state_path);
    LOCAL_HARNESS_STATE_CACHE.invalidate(&state_path);
    // The caller's `harness_state_path` may be an alias of the resolved file (symlink chain);
    // invalidate it too so a reader following the alias also re-reads.
    let alias = get_harness_state_path(harness_state_dir);
    if alias != state_path {
        GLOBAL_HARNESS_STATE_CACHE.invalidate(&alias);
        LOCAL_HARNESS_STATE_CACHE.invalidate(&alias);
    }
    Ok(state_path)
}

/// Locked read-modify-write of the harness state file: both writer sides
/// (the kernel and refine) take `{file}.lock` around the reload and the save.
///
/// # Errors
///
/// Error when the directory cannot be created, the state lock cannot be acquired, or the atomic write fails.
pub fn update_harness_state<R>(
    harness_state_dir: &Path,
    scope: HarnessScope,
    update: impl FnOnce(&mut HarnessState) -> R,
) -> anyhow::Result<(R, PathBuf)> {
    try_update_harness_state(harness_state_dir, scope, |state| Ok(update(state)))
}

/// A rejected update must exit before saving, including an apply-time setting gate.
pub(crate) fn try_update_harness_state<R>(
    harness_state_dir: &Path,
    scope: HarnessScope,
    update: impl FnOnce(&mut HarnessState) -> anyhow::Result<R>,
) -> anyhow::Result<(R, PathBuf)> {
    std::fs::create_dir_all(harness_state_dir)?;
    // Lock the file the kernel locks: the real file behind a state
    // symlink, so both writers contend on one lock directory.
    let state_path = resolved_state_file(&get_harness_state_path(harness_state_dir));
    let lock = crate::platform::lock_dir::LockDir::acquire_owned_retrying(
        &state_path,
        std::time::Duration::from_secs(10),
        50,
        std::time::Duration::from_millis(20),
    )?;
    let mut state = try_load_harness_state_for_update(harness_state_dir, scope)?;
    let result = update(&mut state)?;
    lock.ensure_owned()?;
    let written = save_harness_state(harness_state_dir, &state)?;
    Ok((result, written))
}

#[must_use]
pub fn get_refinement_history_path(harness_state_dir: &Path) -> PathBuf {
    harness_state_dir.join(REFINEMENT_HISTORY_FILE_NAME)
}

/// One refinement outcome (applied-edit record), persisted for rollback.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RefinementResult {
    pub id: String,
    pub summary: String,
    pub rationale: String,
    pub expected_outcome: String,
    pub applied_edits: Vec<AppliedRefinementEdit>,
    pub harness_state_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollback_of: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<HarnessScope>,
}

/// One applied (or failed) edit with before/after snapshots: the TS
/// `AppliedRefinementEdit extends RefinementEdit` shape — the planned
/// edit's own fields ride along with the snapshots.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppliedRefinementEdit {
    pub action: RefinementAction,
    pub kind: RefinementKind,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference: Option<serde_json::Map<String, serde_json::Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments: Option<serde_json::Map<String, serde_json::Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<serde_json::Map<String, serde_json::Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<HarnessEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<HarnessEntry>,
    pub applied: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl AppliedRefinementEdit {
    /// Start one applied-edit row from a planned edit (the TS wire shape
    /// carries the plan's own fields); the applying branch fills the
    /// action/kind/id resolution and the outcome fields.
    fn planned(
        edit: &planner::RefinementEdit,
        action: RefinementAction,
        kind: RefinementKind,
        id: String,
    ) -> Self {
        Self {
            action,
            kind,
            id,
            title: edit.title.clone(),
            content: edit.content.clone(),
            path: edit.path.clone(),
            reference: edit.reference.clone(),
            arguments: edit.arguments.clone(),
            metadata: edit.metadata.clone(),
            before: None,
            after: None,
            applied: false,
            error: None,
            reason: edit.reason.clone(),
        }
    }
}

#[must_use]
pub fn infer_refinement_result_scope(result: &RefinementResult) -> Option<HarnessScope> {
    if let Some(scope) = result.scope {
        return Some(scope);
    }
    let mut scopes: Vec<HarnessScope> = Vec::new();
    for edit in &result.applied_edits {
        let scope = edit
            .after
            .as_ref()
            .or(edit.before.as_ref())
            .and_then(|entry| entry.scope);
        if let Some(scope) = scope {
            if !scopes.contains(&scope) {
                scopes.push(scope);
            }
        }
    }
    (scopes.len() == 1).then(|| scopes[0])
}

/// Append a refinement to the global history log (JSONL).
///
/// # Errors
///
/// Error when the directory cannot be created, serialization fails, or the
/// history append fails.
pub fn append_global_refinement(
    harness_state_dir: &Path,
    result: &RefinementResult,
) -> anyhow::Result<PathBuf> {
    use std::io::Write;
    std::fs::create_dir_all(harness_state_dir)?;
    let history_path = get_refinement_history_path(harness_state_dir);
    let mut line = serde_json::to_string(result)?;
    line.push('\n');
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    crate::platform::perms::set_private_mode(&mut options);
    let mut file = options.open(&history_path)?;
    file.write_all(line.as_bytes())?;
    Ok(history_path)
}

/// Load the global refinement history; malformed lines are skipped.
#[must_use]
pub fn load_global_refinement_history(harness_state_dir: &Path) -> Vec<RefinementResult> {
    let history_path = get_refinement_history_path(harness_state_dir);
    let Ok(content) = std::fs::read_to_string(&history_path) else {
        return Vec::new();
    };
    let mut results = Vec::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(mut result) = serde_json::from_str::<RefinementResult>(trimmed) {
            if result.scope.is_none() {
                result.scope = Some(HarnessScope::Global);
            }
            results.push(result);
        }
    }
    results
}

/// Merge global and session history by id; session entries win, inheriting an
/// existing scope when they carry none.
#[must_use]
pub fn merge_refinement_history(
    global: &[RefinementResult],
    session: &[RefinementResult],
) -> Vec<RefinementResult> {
    let mut by_id: std::collections::BTreeMap<String, RefinementResult> =
        std::collections::BTreeMap::default();
    for result in global {
        by_id.insert(result.id.clone(), result.clone());
    }
    for result in session {
        let entry = match by_id.get(&result.id) {
            Some(existing) if result.scope.is_none() && existing.scope.is_some() => {
                let mut merged = result.clone();
                merged.scope = existing.scope;
                merged
            }
            _ => result.clone(),
        };
        by_id.insert(result.id.clone(), entry);
    }
    by_id.into_values().collect()
}

pub(crate) fn compact_text(text: &str, max_length: usize) -> String {
    let normalized: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.chars().count() <= max_length {
        return normalized;
    }
    let keep = max_length.saturating_sub(3);
    let truncated: String = normalized.chars().take(keep).collect();
    format!("{truncated}...")
}

/// Digest-notation notice body for a refinement.
#[must_use]
pub fn format_refinement_notice_body(result: &RefinementResult) -> String {
    let mut lines = vec![compact_text(
        &result.summary,
        DEFAULT_OVERVIEW_CONTENT_LIMIT,
    )];
    for edit in &result.applied_edits {
        if !edit.applied {
            continue;
        }
        let entry = edit.after.as_ref().or(edit.before.as_ref());
        let scope = entry
            .and_then(|entry| entry.scope)
            .or(result.scope)
            .unwrap_or(HarnessScope::Local);
        let title = entry.map_or(edit.id.as_str(), |entry| entry.title.as_str());
        let content = entry
            .map(|entry| entry.content.as_str())
            .unwrap_or_default();
        lines.push(format!(
            "- {} {} [{}] {}: {}",
            action_name(edit.action),
            kind_name(edit.kind),
            scope_prefix(scope, &edit.id),
            title,
            compact_text(content, DEFAULT_OVERVIEW_CONTENT_LIMIT)
        ));
    }
    lines.join("\n")
}

fn action_name(action: RefinementAction) -> &'static str {
    match action {
        RefinementAction::Create => "create",
        RefinementAction::Update => "update",
        RefinementAction::Delete => "delete",
    }
}

fn kind_name(kind: RefinementKind) -> &'static str {
    match kind {
        RefinementKind::Prompt => "prompt",
        RefinementKind::Memory => "memory",
        RefinementKind::Skill => "skill",
        RefinementKind::Subagent => "subagent",
        RefinementKind::Factory => "factory",
    }
}

fn scope_prefix(scope: HarnessScope, id: &str) -> String {
    format!(
        "{}:{id}",
        match scope {
            HarnessScope::Local => "local",
            HarnessScope::Global => "global",
        }
    )
}

pub mod executor;
pub mod planner;
pub mod ranking;

// Export the compact-text helper for the digest formatter.
pub(crate) use compact_text as compact_harness_text;

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, kind: RefinementKind, scope: HarnessScope, content: &str) -> HarnessEntry {
        HarnessEntry {
            id: id.to_string(),
            kind,
            title: format!("Entry {id}"),
            content: content.to_string(),
            path: format!("/h/{id}"),
            scope: Some(scope),
            reference: serde_json::Map::default(),
            arguments: serde_json::Map::default(),
            metadata: serde_json::Map::default(),
            source: "test".to_string(),
            created_at: "2024-01-01T00:00:00.000Z".to_string(),
            updated_at: "2024-01-01T00:00:00.000Z".to_string(),
            version: 1,
        }
    }

    #[test]
    fn try_update_harness_state_refuses_corrupt_or_non_object_file_without_overwriting() {
        for raw in [b"not valid json".as_slice(), b"[1, 2, 3]".as_slice()] {
            let dir = tempfile::tempdir().unwrap();
            let path = get_harness_state_path(dir.path());
            std::fs::write(&path, raw).unwrap();
            let result = update_harness_state(dir.path(), HarnessScope::Global, |state| {
                state
                    .entries
                    .get_mut(&RefinementKind::Memory)
                    .unwrap()
                    .insert(
                        "m1".to_string(),
                        entry("m1", RefinementKind::Memory, HarnessScope::Global, "fact"),
                    );
            });
            assert!(
                result.is_err(),
                "must refuse to overwrite corrupt harness_state.json"
            );
            assert_eq!(
                std::fs::read(&path).unwrap(),
                raw,
                "corrupt harness_state.json bytes must remain untouched on disk"
            );
        }
    }

    #[test]
    fn rejected_harness_update_preserves_saved_state() {
        let dir = tempfile::tempdir().unwrap();
        let state = empty_harness_state();
        let path = save_harness_state(dir.path(), &state).unwrap();
        let before = std::fs::read(&path).unwrap();
        let result: anyhow::Result<((), PathBuf)> =
            try_update_harness_state(dir.path(), HarnessScope::Global, |state| {
                state.schema = 99;
                anyhow::bail!("disabled before commit")
            });
        assert!(result.is_err());
        assert_eq!(std::fs::read(path).unwrap(), before);
    }

    #[test]
    fn factory_opt_in_reads_leniently_and_fails_closed() {
        let tmp = tempfile::tempdir().unwrap();
        // No settings file: the opt-in default is disabled.
        assert!(!factory_enabled(tmp.path()));
        // The enabled shape the settings surface writes.
        std::fs::write(
            tmp.path().join(FACTORY_SETTINGS_FILE_NAME),
            r#"{"factory": {"enabled": true}, "compaction": {"enabled": true}}"#,
        )
        .unwrap();
        assert!(factory_enabled(tmp.path()));
        // An explicit false stays disabled.
        std::fs::write(
            tmp.path().join(FACTORY_SETTINGS_FILE_NAME),
            r#"{"factory": {"enabled": false}}"#,
        )
        .unwrap();
        assert!(!factory_enabled(tmp.path()));
        // A wrong-typed value reads as unset, which means disabled.
        std::fs::write(
            tmp.path().join(FACTORY_SETTINGS_FILE_NAME),
            r#"{"factory": {"enabled": "yes"}, "factory.enabled": true}"#,
        )
        .unwrap();
        assert!(!factory_enabled(tmp.path()));
        // A missing key is unset.
        std::fs::write(
            tmp.path().join(FACTORY_SETTINGS_FILE_NAME),
            r#"{"compaction": {}}"#,
        )
        .unwrap();
        assert!(!factory_enabled(tmp.path()));
        // A corrupt document reads as the disabled default, never a crash.
        std::fs::write(tmp.path().join(FACTORY_SETTINGS_FILE_NAME), "{ not json").unwrap();
        assert!(!factory_enabled(tmp.path()));
        // The refusal is the one exact message, byte-identical to the
        // kernel-side FACTORY_DISABLED_MESSAGE (rlm/factory.py).
        assert_eq!(
            FACTORY_DISABLED_MESSAGE,
            "the factory is disabled; run /factory on to enable it"
        );
    }

    #[test]
    fn state_round_trips_and_degrades_gracefully() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = get_global_harness_state_dir(tmp.path());

        let state = load_harness_state(&dir, HarnessScope::Global);
        assert!(state.refinements.is_empty());

        let mut state = empty_harness_state();
        state
            .entries
            .get_mut(&RefinementKind::Memory)
            .unwrap()
            .insert(
                "m1".to_string(),
                entry("m1", RefinementKind::Memory, HarnessScope::Global, "a fact"),
            );
        save_harness_state(&dir, &state).unwrap();
        let loaded = load_harness_state(&dir, HarnessScope::Global);
        assert_eq!(
            loaded.entries[&RefinementKind::Memory]["m1"].content,
            "a fact"
        );

        std::fs::write(get_harness_state_path(&dir), "not json").unwrap();
        assert!(
            load_harness_state(&dir, HarnessScope::Global).entries[&RefinementKind::Memory]
                .is_empty()
        );
    }

    #[test]
    fn harness_save_takes_exactly_one_fsync() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = get_global_harness_state_dir(tmp.path());
        let mut state = empty_harness_state();
        state
            .entries
            .get_mut(&RefinementKind::Memory)
            .unwrap()
            .insert(
                "m1".to_string(),
                entry("m1", RefinementKind::Memory, HarnessScope::Global, "a fact"),
            );
        let expected = format!("{}\n", serde_json::to_string_pretty(&state).unwrap());
        let before = crate::settings::storage::opt_in_fsync_calls();
        let written = save_harness_state(&dir, &state).unwrap();
        assert_eq!(
            crate::settings::storage::opt_in_fsync_calls(),
            before + 1,
            "the harness save must flush the temp file before the rename"
        );
        assert_eq!(written, get_harness_state_path(&dir));
        assert_eq!(
            std::fs::read_to_string(get_harness_state_path(&dir)).unwrap(),
            expected
        );
    }

    #[test]
    fn concurrent_update_harness_state_writes_all_land() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = get_global_harness_state_dir(tmp.path());
        // Each round, two fresh writers race one read-modify-write. The lock
        // is unfair and its wait is bounded (~1s, shared with the kernel), so
        // no writer loops back into it while the other polls: a waiter faces
        // one foreign hold.
        for round in 0..40u32 {
            std::thread::scope(|scope| {
                for worker in 0..2u32 {
                    let dir = &dir;
                    scope.spawn(move || {
                        let id = format!("m-{worker}-{round}");
                        update_harness_state(dir, HarnessScope::Global, |state| {
                            let memories = state.entries.get_mut(&RefinementKind::Memory).unwrap();
                            memories.insert(
                                id.clone(),
                                entry(&id, RefinementKind::Memory, HarnessScope::Global, "a fact"),
                            );
                            memories.len()
                        })
                        .unwrap();
                    });
                }
            });
        }
        let loaded = load_harness_state(&dir, HarnessScope::Global);
        assert_eq!(loaded.entries[&RefinementKind::Memory].len(), 80);
    }

    #[test]
    fn merge_prefixed_local_conflicts() {
        let mut global = empty_harness_state();
        global
            .entries
            .get_mut(&RefinementKind::Memory)
            .unwrap()
            .insert(
                "m1".to_string(),
                entry(
                    "m1",
                    RefinementKind::Memory,
                    HarnessScope::Global,
                    "global fact",
                ),
            );
        let mut local = empty_harness_state();
        local
            .entries
            .get_mut(&RefinementKind::Memory)
            .unwrap()
            .insert(
                "m1".to_string(),
                entry(
                    "m1",
                    RefinementKind::Memory,
                    HarnessScope::Local,
                    "local fact",
                ),
            );
        local
            .entries
            .get_mut(&RefinementKind::Memory)
            .unwrap()
            .insert(
                "m2".to_string(),
                entry(
                    "m2",
                    RefinementKind::Memory,
                    HarnessScope::Local,
                    "local only",
                ),
            );
        let merged = merge_harness_states(&global, Some(&local));
        let memories = &merged.entries[&RefinementKind::Memory];
        assert_eq!(memories.len(), 3);
        assert_eq!(memories["m1"].scope, Some(HarnessScope::Global));
        assert_eq!(memories["local:m1"].scope, Some(HarnessScope::Local));
        assert_eq!(memories["m2"].content, "local only");
    }

    #[test]
    fn history_append_load_merge() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = get_global_harness_state_dir(tmp.path());
        let result = RefinementResult {
            id: "r1".to_string(),
            summary: "add a memory".to_string(),
            rationale: "reused twice".to_string(),
            expected_outcome: "faster routing".to_string(),
            applied_edits: vec![],
            harness_state_path: get_harness_state_path(&dir).display().to_string(),
            rollback_of: None,
            scope: None,
        };
        append_global_refinement(&dir, &result).unwrap();
        let loaded = load_global_refinement_history(&dir);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].scope, Some(HarnessScope::Global));

        let mut session_result = result;
        session_result.summary = "session version".to_string();
        let merged = merge_refinement_history(&loaded, &[session_result]);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].summary, "session version");
        assert_eq!(merged[0].scope, Some(HarnessScope::Global));
    }

    #[test]
    fn notice_body_digest_notation() {
        let result = RefinementResult {
            id: "r1".to_string(),
            summary: "created a memory about the flaky test".to_string(),
            rationale: String::new(),
            expected_outcome: String::new(),
            applied_edits: vec![AppliedRefinementEdit {
                action: RefinementAction::Create,
                kind: RefinementKind::Memory,
                id: "m1".to_string(),
                before: None,
                after: Some(entry(
                    "m1",
                    RefinementKind::Memory,
                    HarnessScope::Global,
                    "dup tests are flaky",
                )),
                applied: true,
                error: None,
                reason: None,
                title: None,
                content: None,
                path: None,
                reference: None,
                arguments: None,
                metadata: None,
            }],
            harness_state_path: String::new(),
            rollback_of: None,
            scope: None,
        };
        let body = format_refinement_notice_body(&result);
        assert!(body.starts_with("created a memory about the flaky test"));
        assert!(body.contains("- create memory [global:m1] Entry m1: dup tests are flaky"));

        assert_eq!(
            infer_refinement_result_scope(&result),
            Some(HarnessScope::Global)
        );
    }

    /// Malformed individual entries (bad per-entry JSON, missing required fields) skip without
    /// aborting the whole load; the sibling entries land unchanged. The pre-refactor loader
    /// passed each row through `serde_json::from_value` on a clone of the row's `Value`; the
    /// refactored loader goes through `&RawValue`, so malformed rows surface the same way: a
    /// skip.
    #[test]
    fn malformed_individual_entries_are_skipped_without_losing_siblings() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = get_global_harness_state_dir(tmp.path());
        std::fs::create_dir_all(&dir).unwrap();
        // Hand-write the state file with a valid entry, a malformed entry (missing required
        // fields), and an entry that is not even a JSON object.
        let good = entry("good", RefinementKind::Memory, HarnessScope::Global, "ok");
        let good_json = serde_json::to_value(&good).unwrap();
        let state_blob = serde_json::json!({
            "schema": 1,
            "entries": {
                "memory": {
                    "good": good_json,
                    "bad_missing": { "id": "bad_missing" },
                    "bad_not_object": 42,
                },
                "prompt": {},
                "skill": {},
                "subagent": {},
                "factory": {},
            },
            "refinements": []
        });
        std::fs::write(
            get_harness_state_path(&dir),
            serde_json::to_string_pretty(&state_blob).unwrap(),
        )
        .unwrap();
        let loaded = load_harness_state(&dir, HarnessScope::Global);
        // The sibling landed; both malformed rows were skipped silently.
        assert!(loaded.entries[&RefinementKind::Memory].contains_key("good"));
        assert_eq!(loaded.entries[&RefinementKind::Memory].len(), 1);
        assert_eq!(
            loaded.entries[&RefinementKind::Memory]["good"].content,
            "ok"
        );
        // A completely malformed document still degrades to empty, matching the pre-refactor contract.
        std::fs::write(get_harness_state_path(&dir), "not json").unwrap();
        assert!(
            load_harness_state(&dir, HarnessScope::Global).entries[&RefinementKind::Memory]
                .is_empty()
        );
    }

    /// Unknown top-level keys under `entries` are ignored (the pre-refactor loop walked only
    /// `REFINEMENT_KINDS`; an unknown section fell outside it). The new `RawValue` loader keeps
    /// the same contract: unknown sections never reroute into Subagent.
    #[test]
    fn unknown_entry_sections_are_ignored() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = get_global_harness_state_dir(tmp.path());
        std::fs::create_dir_all(&dir).unwrap();
        let good = entry("s", RefinementKind::Subagent, HarnessScope::Global, "ok");
        let good_json = serde_json::to_value(&good).unwrap();
        // "mystery" is not one of REFINEMENT_KINDS; its row must NOT appear anywhere, including
        // in Subagent (the fallback kind of `kind_from_name`).
        let mystery = entry("mystery", RefinementKind::Memory, HarnessScope::Global, "x");
        let mystery_json = serde_json::to_value(&mystery).unwrap();
        let state_blob = serde_json::json!({
            "schema": 1,
            "entries": {
                "subagent": {"s": good_json},
                "mystery": {"mystery": mystery_json},
            },
            "refinements": []
        });
        std::fs::write(
            get_harness_state_path(&dir),
            serde_json::to_string_pretty(&state_blob).unwrap(),
        )
        .unwrap();
        let loaded = load_harness_state(&dir, HarnessScope::Global);
        assert!(loaded.entries[&RefinementKind::Subagent].contains_key("s"));
        assert_eq!(loaded.entries[&RefinementKind::Subagent].len(), 1);
    }

    /// `save_harness_state` invalidates the parse cache so a subsequent cached load sees the new
    /// bytes even on filesystems whose stat granularity would miss the write.
    #[test]
    fn save_invalidates_the_parse_cache() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = get_global_harness_state_dir(tmp.path());
        let mut state = empty_harness_state();
        state
            .entries
            .get_mut(&RefinementKind::Memory)
            .unwrap()
            .insert(
                "m1".to_string(),
                entry("m1", RefinementKind::Memory, HarnessScope::Global, "v1"),
            );
        save_harness_state(&dir, &state).unwrap();
        let first = load_harness_state_cached(&dir, HarnessScope::Global);
        assert_eq!(first.entries[&RefinementKind::Memory]["m1"].content, "v1");
        // Update in place and save; the cache must be invalidated and a fresh load see "v2".
        state
            .entries
            .get_mut(&RefinementKind::Memory)
            .unwrap()
            .get_mut("m1")
            .unwrap()
            .content = "v2".to_string();
        save_harness_state(&dir, &state).unwrap();
        let second = load_harness_state_cached(&dir, HarnessScope::Global);
        assert_eq!(second.entries[&RefinementKind::Memory]["m1"].content, "v2");
    }

    #[test]
    fn try_update_harness_state_ignores_stale_cached_entry() {
        let dir = tempfile::tempdir().unwrap();
        let state_path = get_harness_state_path(dir.path());
        let mut on_disk = empty_harness_state();
        on_disk
            .entries
            .get_mut(&RefinementKind::Memory)
            .unwrap()
            .insert(
                "real".to_string(),
                entry(
                    "real",
                    RefinementKind::Memory,
                    HarnessScope::Local,
                    "from disk",
                ),
            );
        save_harness_state(dir.path(), &on_disk).unwrap();

        // Poison the local cache with an empty snapshot stamped with the real file's identity.
        let id = FileIdentity::from_path(&state_path).unwrap();
        LOCAL_HARNESS_STATE_CACHE.insert(state_path, id, Arc::new(empty_harness_state()));
        // A locked update must reload directly from disk, preserving `"real"`.
        let (count, _) = try_update_harness_state(dir.path(), HarnessScope::Local, |state| {
            Ok(state.entries[&RefinementKind::Memory].len())
        })
        .unwrap();
        assert_eq!(count, 1);
        let reloaded = load_harness_state(dir.path(), HarnessScope::Local);
        assert!(reloaded.entries[&RefinementKind::Memory].contains_key("real"));
    }
}
