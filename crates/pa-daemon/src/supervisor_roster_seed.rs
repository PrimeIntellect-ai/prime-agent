//! The roster's seeding and hydration arms: the boot ledger seed that
//! keeps passivated RLM children in the live roster, the create path's
//! edge-only family seed, and the bounded background hydration that
//! fills their durable display rows.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use pa_types::daemon::agent_roster::{roster_agent_id_for_summary, AgentRosterEntry};
use serde_json::{json, Value};

use crate::lease::canonical_session_path;
use crate::rlm_ledger::RlmLedgerEdge;
use crate::session_store::read_session_info;
use crate::supervisor::Supervisor;

impl Supervisor {
    /// Seed passivated ledger-descended children into the live roster, once per boot after adoption
    /// settles (see [`Self::spawn_roster_boot_seed`]). Only live edges descending from a root seed.
    async fn seed_roster_ledger(self: &Arc<Self>) {
        let roots = self.roster_seed_roots().await;
        if roots.is_empty() {
            return;
        }
        // The same ledger instance the family walk read, so its replay
        // cache carries deletions that land during this seed.
        let Ok(ledger) = self.rlm_spawn_ledger_for(None).await else {
            return;
        };
        let edges = match ledger.family_edges(roots) {
            Ok(edges) => edges,
            Err(error) => {
                self.log_line(&format!(
                    "Could not seed the agent roster from the spawn ledger: {error:#}"
                ));
                return;
            }
        };
        let parent_by_child: HashMap<PathBuf, PathBuf> = edges
            .iter()
            .map(|edge| (PathBuf::from(&edge.child), PathBuf::from(&edge.parent)))
            .collect();
        // Roots re-snapshot after the ledger awaits: a root that
        // stopped mid-read must not receive seeded rows.
        let roots = self.roster_seed_roots().await;
        let mut changed = Vec::new();
        let mut retry = Vec::new();
        for edge in &edges {
            let parent = Path::new(&edge.parent);
            if !family_descends_from(&parent_by_child, parent, &roots) {
                continue;
            }
            let candidate = SeededRosterEntry::edge_only(edge);
            // The collision guards run BEFORE the hydration read: a
            // rostered row never re-reads its transcript, except an
            // unhydrated seeded row.
            if let Some(existing) = self.roster_row_for_candidate(&candidate) {
                if existing.seeded_cwd == Some(true) {
                    retry.push(existing);
                }
                continue;
            }
            // Hydration reads one child at a time, outside the roster
            // lock (a large ledger must not fan out).
            let candidate = candidate.hydrate().await;
            // The hydrate awaited, so both sides of the edge are
            // revalidated: a stopped root or a tombstoned edge must
            // not receive rows.
            if !ledger.edge_is_live(&edge.child_id, &edge.child)
                || !family_descends_from(&parent_by_child, parent, &self.roster_seed_roots().await)
            {
                continue;
            }
            let mut roster = self.roster.lock().unwrap();
            // Re-check under the lock: never clobber a row that landed during the read.
            if roster.get(&candidate.agent_id).is_some()
                || roster.has_session_file(&candidate.child_file)
            {
                continue;
            }
            changed.push(roster.write_seeded(candidate.summary, candidate.seeded_cwd));
        }
        self.push_seeded_rows(changed);
        // Unhydrated seeded rows the guards found already rostered retry here.
        self.hydrate_seeded_rows(retry).await;
    }

    /// The boot seed task: `seed_roster_ledger` exactly once, in the
    /// background, once adoption has settled. Deliberate divergence from
    /// TS (which awaits its seed before adoption): the seed runs after the registry fills.
    pub(crate) fn spawn_roster_boot_seed(self: &Arc<Self>) {
        // The boot seed rides the same ordering barrier as the
        // registration seeds: spawn + register under the lock a subscribe drains.
        if let Ok(mut pending) = self.pending_registration_seeds.lock() {
            // Self-pruning: finished handles drop.
            pending.retain(|handle| !handle.is_finished());
            let supervisor = Arc::clone(self);
            pending.push(tokio::spawn(async move {
                supervisor.seed_roster_ledger().await;
            }));
        }
    }

    /// The registration seed: a worker registering after the boot seed
    /// publishes its passive ledger family in the background. Deliberate
    /// divergence from TS `applyWorkerRosterSnapshot`: the daemon walks the family here.
    pub(crate) fn spawn_roster_registration_seed(self: &Arc<Self>, root: &Path) {
        // The spawn and the registration happen under the same lock a
        // subscribe drains: a seed is either in the table a subscribe
        // takes (and is awaited before its snapshot) or it spawns after
        // the take (and its pushes land after the response - either way
        // the push cannot overtake the snapshot answer). The hydration
        // stays DETACHED inside the task: the tracked work is the
        // lightweight seed (the ledger walk and the edge-only row
        // writes), never the serial transcript reads - a subscribe must
        // not block on them (that would reintroduce the large-session
        // open latency).
        if let Ok(mut pending) = self.pending_registration_seeds.lock() {
            // Self-pruning: no one retained handle per registration.
            pending.retain(|handle| !handle.is_finished());
            let supervisor = Arc::clone(self);
            let root = root.to_path_buf();
            let handle = tokio::spawn(async move {
                let seeded = supervisor.seed_roster_family_edges(&root).await;
                if !seeded.is_empty() {
                    // The bounded background hydration reads each row's transcript once.
                    drop(supervisor.spawn_seeded_hydration(seeded));
                }
            });
            pending.push(handle);
        }
    }

    /// The seeded candidate's roster row when already present (TS
    /// `roster().has` + `hasSessionFile`): by agent id or session file.
    fn roster_row_for_candidate(&self, candidate: &SeededRosterEntry) -> Option<AgentRosterEntry> {
        let roster = self.roster.lock().unwrap();
        roster
            .get(&candidate.agent_id)
            .or_else(|| roster.by_session_file(&candidate.child_file))
            .cloned()
    }

    /// The create path's family seed: a newly resident root renders its
    /// passive descendants from the ledger edges alone, while the root is
    /// still resident. Edge-only rows carry the dirname cwd and the `seededCwd` marker.
    pub(crate) async fn seed_roster_family_edges(
        self: &Arc<Self>,
        root: &Path,
    ) -> Vec<AgentRosterEntry> {
        let Ok(ledger) = self.rlm_spawn_ledger_for(None).await else {
            return Vec::new();
        };
        let walk_ledger = Arc::clone(&ledger);
        let walk_root = root.to_path_buf();
        let walk = tokio::task::spawn_blocking(move || walk_ledger.family_edges([walk_root]))
            .await
            .unwrap_or_else(|error| Err(error.into()));
        let edges = match walk {
            Ok(edges) => edges,
            Err(error) => {
                self.log_line(&format!(
                    "Could not seed the agent roster from the spawn ledger: {error:#}"
                ));
                return Vec::new();
            }
        };
        // The root's residency is revalidated after the awaits: a dead
        // root must not receive ghost family rows (the walk holds no
        // further await).
        if !self
            .roster_seed_roots()
            .await
            .contains(&canonical_session_path(root))
        {
            return Vec::new();
        }
        let candidates: Vec<&RlmLedgerEdge> = edges
            .iter()
            // The edge snapshot predates this pass: a child deleted in
            // that window never seeds.
            .filter(|edge| ledger.edge_is_live(&edge.child_id, &edge.child))
            .collect();
        let mut changed = Vec::new();
        let mut retry = Vec::new();
        {
            let mut roster = self.roster.lock().unwrap();
            for edge in candidates {
                let candidate = SeededRosterEntry::edge_only(edge);
                // Present rows never republish; an unhydrated seeded row stays a candidate.
                if let Some(existing) = roster
                    .get(&candidate.agent_id)
                    .or_else(|| roster.by_session_file(&candidate.child_file))
                {
                    if existing.seeded_cwd == Some(true) {
                        retry.push(existing.clone());
                    }
                    continue;
                }
                changed.push(roster.write_seeded(candidate.summary, candidate.seeded_cwd));
            }
        }
        self.push_seeded_rows(changed.clone());
        // The returned hydration set: fresh rows first, then unhydrated re-finds.
        changed.extend(retry);
        changed
    }

    /// The bounded background hydration over edge-only seeded rows:
    /// serial, one read per row, write-back only while the roster still holds the snapshotted row.
    pub(crate) fn spawn_seeded_hydration(
        self: &Arc<Self>,
        seeded: Vec<AgentRosterEntry>,
    ) -> tokio::task::JoinHandle<()> {
        let supervisor = Arc::clone(self);
        tokio::spawn(async move {
            supervisor.hydrate_seeded_rows(seeded).await;
        })
    }

    /// One hydration pass over edge-only seeded rows: each reads its
    /// child transcript once, and the hydrated rows publish as one
    /// update. The identity gate is whole-entry equality, not TS's object identity.
    async fn hydrate_seeded_rows(self: &Arc<Self>, seeded: Vec<AgentRosterEntry>) {
        let mut changed = Vec::new();
        for entry in seeded {
            let Some(file) = entry
                .summary
                .get("sessionFile")
                .and_then(Value::as_str)
                .map(str::to_string)
            else {
                continue;
            };
            // Still the same unhydrated row we wrote: a replacement
            // already wins.
            if !self.seeded_row_unchanged(&entry) {
                continue;
            }
            let mut summary = entry.summary.clone();
            if !hydrate_summary_display(&mut summary, PathBuf::from(file)).await {
                continue;
            }
            {
                let mut roster = self.roster.lock().unwrap();
                // The identity gate: the write-back lands only while the roster
                // holds the pre-read row.
                if roster.get(&entry.agent_id) != Some(&entry) {
                    continue;
                }
                changed.push(roster.write_seeded(summary, false));
            }
        }
        self.push_seeded_rows(changed);
    }

    /// Publish seeded rows only while the roster still holds the exact
    /// row written (a stale snapshot would regress the subscriber's view).
    fn push_seeded_rows(&self, changed: Vec<AgentRosterEntry>) {
        let changed = {
            let roster = self.roster.lock().unwrap();
            changed
                .into_iter()
                .filter(|entry| roster.get(&entry.agent_id) == Some(entry))
                .collect::<Vec<_>>()
        };
        // The replay arm, not the guarded mutation push: re-shipping a
        // row the roster still holds is this path's contract.
        self.push_roster_update_unguarded(&changed, Vec::new());
    }

    /// Whether the roster still holds exactly the given seeded row (the
    /// identity gate's pre-read half).
    fn seeded_row_unchanged(&self, entry: &AgentRosterEntry) -> bool {
        let roster = self.roster.lock().unwrap();
        roster.get(&entry.agent_id) == Some(entry)
    }
}

/// One seeded roster row candidate: the edge-built summary, its agent
/// id, the canonical child file (duplicate guard), and the `seededCwd` marker.
struct SeededRosterEntry {
    agent_id: String,
    child_file: String,
    summary: Value,
    seeded_cwd: bool,
}

impl SeededRosterEntry {
    /// TS `rosterEntryForSpawnLedgerEdge`: the row comes from the edge
    /// alone - no transcript read; `seededCwd` rides it for lazy hydration.
    fn edge_only(edge: &RlmLedgerEdge) -> Self {
        let child = Path::new(&edge.child);
        let persisted_session_id = child
            .file_stem()
            .map(|stem| stem.to_string_lossy().to_string())
            .unwrap_or_default();
        let dirname = child
            .parent()
            .map(|dir| dir.to_string_lossy().to_string())
            .unwrap_or_default();
        let mut summary = json!({
            "id": persisted_session_id,
            "lifecycle": "live",
            "activity": "idle",
            "isSessionActive": false,
            "runtimeKind": "subagent",
            "rlmDepth": edge.depth,
            "sessionId": persisted_session_id,
            "sessionFile": edge.child,
            "sessionName": edge.name,
            "cwd": dirname,
            "isStreaming": false,
            "isCompacting": false,
            "attachedClients": 0,
            "messageCount": 0,
            "parentSessionPath": edge.parent,
            "rlmChildId": edge.child_id,
        });
        // The worker summary's flag (the agents view hides decision
        // children), carried before any worker wakes.
        if edge.decision_child {
            summary["decisionChild"] = json!(true);
        }
        // The spawn's delegation effort, so the saved-session wake replays
        // it into the revived child's create config.
        if let Some(effort) = edge.subagent_effort {
            summary["subagentEffort"] = json!(effort.wire_name());
        }
        Self {
            agent_id: roster_agent_id_for_summary(&summary),
            child_file: canonical_session_path(child).to_string_lossy().to_string(),
            summary,
            seeded_cwd: true,
        }
    }

    /// The one lazy hydration read (TS `hydratedSeedEntry`): display
    /// fields only; an unreadable file keeps the dirname fallback.
    async fn hydrate(mut self) -> Self {
        let file = self
            .summary
            .get("sessionFile")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_default();
        if hydrate_summary_display(&mut self.summary, PathBuf::from(file)).await {
            self.seeded_cwd = false;
        }
        self
    }
}

/// The one lazy display read behind both hydration paths (TS
/// `hydratedSeedEntry`): the child file's durable rows - the same rows
/// a live worker's summary reports. The parse runs on the blocking pool.
async fn hydrate_summary_display(summary: &mut Value, file: PathBuf) -> bool {
    let info = tokio::task::spawn_blocking(move || read_session_info(&file))
        .await
        .ok()
        .flatten();
    let Some(info) = info else {
        return false;
    };
    if let Some(object) = summary.as_object_mut() {
        object.insert("cwd".to_string(), json!(info.cwd));
        if let Some((provider, model_id)) = &info.model {
            object.insert(
                "model".to_string(),
                json!({ "provider": provider, "modelId": model_id }),
            );
        }
        if let Some(level) = &info.thinking_level {
            object.insert("thinkingLevel".to_string(), json!(level));
        }
    }
    true
}

/// TS `rosterFamilyDescendsFrom`: descent is membership at any step of the parent walk (workers can
/// register mid-tree), never a comparison against the ultimate root alone.
pub(crate) fn family_descends_from(
    parent_by_child: &HashMap<PathBuf, PathBuf>,
    start: &Path,
    roots: &HashSet<PathBuf>,
) -> bool {
    let mut visited = HashSet::new();
    let mut current = start.to_path_buf();
    while visited.insert(current.clone()) {
        if roots.contains(&current) {
            return true;
        }
        match parent_by_child.get(&current) {
            Some(parent) => current = parent.clone(),
            None => return false,
        }
    }
    false
}

#[cfg(test)]
pub(crate) mod tests;
