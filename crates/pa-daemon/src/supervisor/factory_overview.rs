//! The supervisor's `factory_activity` `overview` arm: the read-only,
//! all-session assembly behind the factory page's consolidated view.
//!
//! The supervisor owns the `overview` command: the request itself is
//! never forwarded to a worker or a kernel. Its live half reads every
//! owner's kernel through the non-arming `peek` action — the unscoped
//! graph minus the rehydration re-arm, an additive executor read (the
//! one executor seam this feature touches: `activity()` skips the
//! re-arm for `peek` alone), so a display refresh in one session never
//! completes another owner's interrupted flows and never boots or wakes
//! an owner. Every owner the daemon knows contributes those live runs
//! and its durable run records (the executor's registry under the
//! owner's artifact dir), both projected into the same snapshot shape
//! the scoped lane answers, keyed by owner identity, and filtered by the
//! live predicate AFTER the overlay. No registry, ownership, or control
//! behavior changes.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime};

use serde_json::{json, Value};

use super::known_sessions::{scan_known_sessions, KnownSessionRoots, ResidentFile};
use super::{
    paths, response_failure, response_success, Arc, DaemonResponse, ResidentWorker, RouteAdmission,
    Supervisor, SUMMARY_TIMEOUT_MS, WORKER_READ_TIMED_OUT,
};
use pa_core::session_engine::harness_digest::session_artifact_dir_for_log;
use pa_types::daemon::ACTIVITY_POLL_INTERVAL;

/// The executor's run-registry directory under a session's artifact dir
/// (`RUNS_DIR_NAME` in `prime-agent-runtime/src/rlm/factory.py`): one
/// `<run id>.json` per durable run, retired when the run goes terminal,
/// so the archive on disk holds only runs that are not finished.
const FACTORY_RUNS_DIR_NAME: &str = "factory-runs";

/// The run states the page keeps (the kernel's own live states and the
/// TUI's `FactoryRunSnapshot::is_live`): a live state, or children still
/// in flight.
const LIVE_RUN_STATES: [&str; 3] = ["running", "stopping", "paused"];

/// How long a durable run record of an owner with no resident worker
/// still lists on the page: the executor retires a record only when its
/// run goes terminal, so a run whose session ended, crashed, or was
/// abandoned keeps its record — and its persisted running or paused
/// state — forever, and nothing else bounds the rows the page folds. The
/// page is the view of ACTIVE machines: a record nothing has written
/// for this long belongs to a run no live kernel drives, so its row
/// stops listing (the record itself stays on disk — nothing retires or
/// resumes it). Owners with a resident worker keep every record: their
/// kernel reads the runs live, so the page routes their rows to the
/// run page and its guidance.
pub(crate) const FACTORY_SAVED_RECORD_RETENTION: Duration = Duration::from_hours(24);

/// One resident worker the overview reads live: the worker, its active
/// id (the `peek` route), and its durable owner id once the catalog scan
/// resolved it.
#[derive(Clone)]
struct ResidentOwner {
    id: String,
    active_session_id: String,
    name: Option<String>,
    session_file: Option<PathBuf>,
    resident: Arc<ResidentWorker>,
}

impl ResidentOwner {
    /// The live cache's key: the worker and the session it hosts. A worker id
    /// is fresh per launched worker, and a worker that switches sessions
    /// starts a new key, so cached rows never cross workers or sessions.
    fn live_key(&self) -> String {
        format!("{}/{}", self.resident.worker_id, self.active_session_id)
    }
}

/// One catalog owner: its identity, its display name, and its
/// conversation log (the artifact-dir derivation's input; memory-only
/// owners carry none, so they hold no durable records).
struct CatalogOwner {
    id: String,
    name: Option<String>,
    log: Option<PathBuf>,
}

/// The overview's live-half cache, keyed by worker and hosted session
/// ([`ResidentOwner::live_key`]): the last rows each
/// resident worker's kernel answered through the non-arming `peek` read,
/// each stamped with its read time, plus each worker's last real read
/// failure. A worker id is fresh per launched worker, so a read from a
/// worker that is gone has no slot and drops, and a re-admitted session's
/// new worker starts empty. The request path serves this snapshot;
/// guarded per-worker background refreshes, never awaited by a request,
/// keep each worker at most one read behind. A busy worker keeps its last
/// rows (served with the saved marker once they age past the freshness
/// bound) until its read lands again.
#[derive(Debug, Default)]
pub(crate) struct FactoryLiveCache {
    /// The last good live rows per worker.
    pub(crate) rows: BTreeMap<String, Vec<Value>>,
    /// When each worker's rows were last read: rows older than two page
    /// poll windows ([`FACTORY_LIVE_FRESH_WINDOW`]) serve with the saved
    /// marker, never as unqualified live.
    pub(crate) read_at: BTreeMap<String, Instant>,
    /// A real read failure's reason per worker (a busy, successful, or
    /// skipped read clears it).
    pub(crate) warnings: BTreeMap<String, String>,
    /// The workers with a background read in flight: at most one each.
    pub(crate) in_flight: BTreeSet<String>,
    /// The workers of the latest refresh.
    pub(crate) resident: BTreeSet<String>,
}

/// Two activity-poll windows ([`ACTIVITY_POLL_INTERVAL`] in pa-types,
/// the cadence the page's own overview poll fires at): the age beyond
/// which cached live rows can no longer be served as unqualified live.
/// Serving runs one read behind the page's cadence — the refresh a
/// poll spawns lands after that poll's reply served the cache, so a
/// healthy owner's stamp is already one window old at the next poll —
/// so the bound needs the second window of slack or healthy rows flip
/// to saved at cadence. Two windows still sit under the 5 s read budget
/// (`SUMMARY_TIMEOUT_MS`), so a read that times out leaves its rows
/// past the bound at the next serve: a busy or timed-out owner's
/// snapshot serves saved, never as unqualified live, until a later read
/// restamps it.
pub(crate) const FACTORY_LIVE_FRESH_WINDOW: Duration = ACTIVITY_POLL_INTERVAL.saturating_mul(2);

impl Supervisor {
    /// `factory_activity` action `overview`: every daemon-known session's
    /// active factory runs, machines, states, and progress, read-only.
    /// The catalog scan (saved sessions, passive RLM children, roster-
    /// known passivated owners, durable records) answers from the
    /// filesystem; the live half serves the last rows the guarded
    /// background refresh read, so no kernel read ever sits on the
    /// reply's path.
    pub(crate) async fn factory_overview(
        self: &Arc<Self>,
        command_id: &str,
        type_name: &str,
    ) -> DaemonResponse {
        let sessions_dir = match paths::sessions_dir(&self.options.agent_dir) {
            Ok(dir) => dir,
            Err(error) => {
                return response_failure(Some(command_id), type_name, &error.to_string(), None)
            }
        };
        // Every resident is read live, file or not (the catalog alone
        // omits memory-only owners). A quarantined identity or a retired
        // route is not the session's live worker: during a replacement it
        // is the one going away.
        let mut resident_owners: Vec<ResidentOwner> = Vec::new();
        for resident in self.registry.list().await {
            if resident.identity_quarantined() || resident.route_state().retired() {
                continue;
            }
            let descriptor = resident.descriptor.lock().await;
            if descriptor.root_active_session_id.is_empty() {
                continue;
            }
            resident_owners.push(ResidentOwner {
                id: descriptor
                    .root_session_id
                    .clone()
                    .filter(|id| !id.is_empty())
                    .unwrap_or_else(|| descriptor.root_active_session_id.clone()),
                active_session_id: descriptor.root_active_session_id.clone(),
                name: None,
                session_file: descriptor.session_file.as_ref().map(PathBuf::from),
                resident: Arc::clone(&resident),
            });
        }
        {
            let roster = self.roster.lock().unwrap();
            for owner in &mut resident_owners {
                owner.name = roster
                    .by_active_session_id(&owner.active_session_id)
                    .and_then(|entry| {
                        entry
                            .summary
                            .get("sessionName")
                            .and_then(Value::as_str)
                            .map(str::to_string)
                    });
            }
        }
        // The live half is a CACHE SERVE, never an awaited read: one busy
        // owner never stalls the reply. The guarded refresh keeps the cache
        // at most one read behind the page's cadence; a cold cache answers
        // the durable rows alone.
        self.spawn_factory_live_refresh(&resident_owners);
        let resident_files: Vec<ResidentFile> = resident_owners
            .iter()
            .filter_map(|owner| {
                Some(ResidentFile {
                    session_file: owner.session_file.clone()?,
                    active_session_id: owner.active_session_id.clone(),
                })
            })
            .collect();
        let roots = match self
            .known_session_roots(sessions_dir, resident_files, true)
            .await
        {
            Ok(roots) => roots,
            Err(error) => {
                return response_failure(Some(command_id), type_name, &error.to_string(), None)
            }
        };
        let records_cache = Arc::clone(&self.factory_records);
        let scan_owners = resident_owners.clone();
        let catalog_task = tokio::task::spawn_blocking(move || {
            catalog_and_records(&roots, &scan_owners, &records_cache)
        });
        let (owners, live_owner_ids, records, mut warnings) = match catalog_task.await {
            Ok(catalog) => catalog,
            Err(error) => {
                return response_failure(
                    Some(command_id),
                    type_name,
                    &format!("the factory overview catalog scan failed: {error}"),
                    None,
                )
            }
        };
        // Each owner's live worker: the first resident the scan resolved to
        // that owner.
        let mut live_worker: BTreeMap<&str, String> = BTreeMap::new();
        for (owner, id) in resident_owners.iter().zip(&live_owner_ids) {
            live_worker
                .entry(id.as_str())
                .or_insert_with(|| owner.live_key());
        }
        let (mut live_rows, live_read_at, live_warnings) = {
            let cache = self.factory_live.lock().unwrap();
            (
                cache.rows.clone(),
                cache.read_at.clone(),
                cache.warnings.values().cloned().collect::<Vec<String>>(),
            )
        };
        warnings.extend(live_warnings);
        let mut rows: Vec<Value> = Vec::new();
        for owner in owners.values() {
            // Live rows win over durable rows for the same run id; the
            // live predicate runs AFTER that overlay, so a live terminal
            // result removes an older saved running row instead of
            // resurrecting it from disk. Cached rows older than the
            // freshness bound carry the saved marker: the page never paints
            // a ticking live claim off a snapshot with no confirmed read
            // behind it.
            let worker = live_worker.get(owner.id.as_str()).map(String::as_str);
            let stale = !live_rows_are_fresh(worker.and_then(|worker| live_read_at.get(worker)));
            let mut live: Vec<Value> = worker
                .and_then(|worker| live_rows.remove(worker))
                .unwrap_or_default();
            live.reverse();
            let live_ids: Vec<String> = live
                .iter()
                .map(|row| {
                    row.get("runId")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string()
                })
                .collect();
            let durable = records.get(&owner.id).cloned().unwrap_or_default();
            let merged: Vec<(bool, Value)> = live
                .into_iter()
                .map(|row| {
                    // A live row still queued for its re-arm (`armed:
                    // false`) is listed but not executing: it reports
                    // saved, like an aged row. The marker stays on the row,
                    // since the page routes by it.
                    let saved = stale || row.get("armed") == Some(&json!(false));
                    (saved, row)
                })
                .chain(durable.into_iter().filter_map(|row| {
                    let run_id = row.get("runId").and_then(Value::as_str).unwrap_or_default();
                    (!live_ids.iter().any(|id| id == run_id)).then_some((true, row))
                }))
                .collect();
            let name = owner.name.clone().unwrap_or_default();
            for (saved, mut row) in merged {
                if let Some(object) = row.as_object_mut() {
                    object.insert("ownerId".to_string(), json!(owner.id));
                    object.insert("ownerName".to_string(), json!(name));
                    object.insert("saved".to_string(), json!(saved));
                }
                if row_is_live(&row) {
                    rows.push(row);
                }
            }
        }
        response_success(
            Some(command_id),
            type_name,
            Some(json!({ "runs": rows, "warnings": warnings })),
        )
    }

    /// Spawn the live-half refresh: one guarded background read per
    /// resident (never only the owners with durable records — a terminal
    /// run whose children still run has no record), each folding into the
    /// cache the moment it lands. The overview request never awaits any
    /// of them — the reply stays bounded by the catalog scan, a busy
    /// owner keeps its last rows until its read lands, and one owner's
    /// pending read never delays another owner's fold.
    fn spawn_factory_live_refresh(self: &Arc<Self>, owners: &[ResidentOwner]) {
        let mut guard = self.factory_live.lock().unwrap();
        let cache = &mut *guard;
        // A worker that left the resident list took its kernel with it:
        // its rows go (the session's durable records still answer).
        cache.resident = owners.iter().map(ResidentOwner::live_key).collect();
        let resident = &cache.resident;
        cache.rows.retain(|worker, _| resident.contains(worker));
        cache.read_at.retain(|worker, _| resident.contains(worker));
        cache.warnings.retain(|worker, _| resident.contains(worker));
        for owner in owners {
            if !cache.in_flight.insert(owner.live_key()) {
                continue; // this worker's read is still pending: never stack a second
            }
            let supervisor = Arc::clone(self);
            let owner = owner.clone();
            tokio::spawn(async move {
                let outcome = supervisor.read_factory_live(&owner).await;
                supervisor.fold_factory_live(&owner.live_key(), &owner.id, outcome);
            });
        }
    }

    /// One owner's live read: the non-arming `peek` through its resident.
    /// A resident that is still booting (its worker socket not yet wired,
    /// its create not yet complete) has no live rows to read yet: `None`
    /// skips it without a warning — the same silent empty the no-kernel
    /// peek answers, never a boot-window "unavailable" flash on the page.
    async fn read_factory_live(
        self: &Arc<Self>,
        owner: &ResidentOwner,
    ) -> Option<anyhow::Result<DaemonResponse>> {
        let route = owner.resident.route_state();
        if !route.connected || !route.session_ready || route.retired() {
            return None;
        }
        Some(
            self.route_command_typed(
                &owner.resident,
                "factory_activity",
                json!({
                    "activeSessionId": owner.active_session_id,
                    "action": "peek",
                }),
                SUMMARY_TIMEOUT_MS,
                RouteAdmission::SupervisorInternal,
            )
            .await,
        )
    }

    /// Fold one owner's read into the live cache: a successful read
    /// replaces its rows and stamps their read time; a timed-out read
    /// keeps them with their OLD stamp (a busy owner is not a broken one
    /// — its kernel holds the peek frame in a synchronous cell, and the
    /// rows' AGE at serve time is what bounds the live claim, so the
    /// next read that lands restores it); a real failure keeps them and
    /// carries its reason; a skipped (booting) owner keeps them through
    /// its boot window. The read's in-flight slot frees either way.
    fn fold_factory_live(
        &self,
        worker: &str,
        owner: &str,
        outcome: Option<anyhow::Result<DaemonResponse>>,
    ) {
        let mut cache = self.factory_live.lock().unwrap();
        cache.in_flight.remove(worker);
        // The worker left the resident list while its read was out: its
        // rows, timeout, or failure belong to nobody now.
        if !cache.resident.contains(worker) {
            return;
        }
        match outcome {
            // Not route-ready yet: no live rows, no warning.
            None => {
                cache.warnings.remove(worker);
            }
            Some(reply) => match live_read_outcome(&reply) {
                LiveRead::Rows(rows) => {
                    cache.rows.insert(worker.to_string(), rows);
                    cache.read_at.insert(worker.to_string(), Instant::now());
                    cache.warnings.remove(worker);
                }
                LiveRead::Busy => {
                    cache.warnings.remove(worker);
                }
                LiveRead::Failed(reason) => {
                    cache.warnings.insert(
                        worker.to_string(),
                        format!("session {owner}: live factory graph unavailable: {reason}"),
                    );
                }
            },
        }
    }
}

/// Whether an owner's cached rows are still FRESH enough to serve as
/// unqualified live: read within the freshness bound (two page poll
/// windows — serving runs one read behind the page's cadence). Rows
/// without a read time are never fresh — an unqualified live claim
/// needs a live read behind it.
fn live_rows_are_fresh(read_at: Option<&Instant>) -> bool {
    read_at.is_some_and(|read_at| read_at.elapsed() <= FACTORY_LIVE_FRESH_WINDOW)
}

/// The catalog scan's result: every known owner, each resident's durable
/// owner id (in the order the residents were passed), the owners' durable
/// run rows, and the partial-failure warnings.
type CatalogScan = (
    BTreeMap<String, CatalogOwner>,
    Vec<String>,
    BTreeMap<String, Vec<Value>>,
    Vec<String>,
);

/// One cached durable-record projection: the record file's last-seen
/// modification time and the projected row (`None` when the record
/// does not project — the malformed shape, which warns at every scan
/// exactly as a fresh parse would). An unreadable file never caches:
/// its read failure may be transient, so the next scan re-reads it.
pub(crate) struct CachedRecord {
    modified: SystemTime,
    row: Option<Value>,
}

/// The overview's durable-record cache: the last projection of every
/// record file the scan read, keyed by the file's path. The scan stats
/// a record before reading it — an unchanged file (the same
/// modification time) reuses its cached projection instead of
/// re-reading and re-parsing on every overview poll, and a changed one
/// re-reads. The scan prunes entries for records it no longer projects
/// (a retired record, an aged-out row, a gone archive), so the cache
/// holds exactly the records the page still lists.
pub(crate) type FactoryRecordsCache = std::sync::Mutex<BTreeMap<PathBuf, CachedRecord>>;

/// The catalog half of the overview: every owner the shared session
/// catalog knows (the one `list --all` reads) plus every resident, each
/// with its durable run records read and projected into the page's row
/// shape. Pure filesystem reads: no kernel, no worker, no boot.
fn catalog_and_records(
    roots: &KnownSessionRoots,
    residents: &[ResidentOwner],
    records_cache: &FactoryRecordsCache,
) -> CatalogScan {
    let known = scan_known_sessions(roots, None);
    let mut warnings = known.warnings;
    warnings.extend(known.walk_errors);
    let mut owners: BTreeMap<String, CatalogOwner> = BTreeMap::new();
    // A resident hosting a saved session is that session's owner (a
    // booting worker has no persisted id yet, and its file's records must
    // not list under a second id); any other resident owns itself.
    let file_residents: Vec<usize> = residents
        .iter()
        .enumerate()
        .filter(|(_, resident)| resident.session_file.is_some())
        .map(|(index, _)| index)
        .collect();
    let mut live_owner_ids: Vec<String> = residents
        .iter()
        .map(|resident| resident.id.clone())
        .collect();
    for (info, hosted) in &known.saved {
        let resident = hosted.map(|index| file_residents[index]);
        if let Some(index) = resident {
            live_owner_ids[index].clone_from(&info.id);
        }
        owners
            .entry(info.id.clone())
            .or_insert_with(|| CatalogOwner {
                id: info.id.clone(),
                name: info
                    .name
                    .clone()
                    .or_else(|| resident.and_then(|index| residents[index].name.clone())),
                log: Some(info.path.clone()),
            });
    }
    for child in &known.children {
        owners
            .entry(child.info.id.clone())
            .or_insert_with(|| CatalogOwner {
                id: child.info.id.clone(),
                name: child.info.name.clone(),
                log: Some(child.info.path.clone()),
            });
    }
    for (resident, id) in residents.iter().zip(&live_owner_ids) {
        owners.entry(id.clone()).or_insert_with(|| CatalogOwner {
            id: id.clone(),
            name: resident.name.clone(),
            log: resident.session_file.clone(),
        });
    }
    // The retention bound's gate: an owner with a resident worker reads its
    // runs live, so its records are reachable rows, never ghosts that age
    // out.
    let resident_ids: BTreeSet<&str> = live_owner_ids.iter().map(String::as_str).collect();
    let mut records: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    // The record paths the scan projects this pass: the cache prunes to
    // them at the end, so entries for retired or aged-out records drop
    // and the cache holds exactly the rows the page still lists.
    let mut projected: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    for owner in owners.values() {
        let Some(log) = &owner.log else { continue };
        let Some(artifact_dir) = session_artifact_dir_for_log(log) else {
            continue;
        };
        let runs_dir = artifact_dir.join(FACTORY_RUNS_DIR_NAME);
        let entries = match std::fs::read_dir(&runs_dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                warnings.push(format!(
                    "session {}: factory run records unreadable: {error}",
                    owner.id
                ));
                continue;
            }
        };
        let mut rows = Vec::new();
        // The retention bound's gate: an owner with a resident worker
        // reads its runs live, so its records are reachable rows, never
        // ghosts that age out.
        let resident = resident_ids.contains(owner.id.as_str());
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            let Ok(modified) = std::fs::metadata(&path).and_then(|metadata| metadata.modified())
            else {
                warnings.push(format!(
                    "session {}: unreadable run record {}",
                    owner.id,
                    path.display()
                ));
                continue;
            };
            // The retention bound: a durable-only row of an owner with
            // no resident worker lists only while its record is younger
            // than the window. An abandoned run's persisted running or
            // paused state is the page's only claim for it, and a
            // record nothing has written for this long has no live
            // kernel behind it — the row stops listing; the record
            // stays on disk.
            if !resident
                && modified
                    .elapsed()
                    .is_ok_and(|age| age > FACTORY_SAVED_RECORD_RETENTION)
            {
                continue;
            }
            projected.insert(path.clone());
            // The mtime-keyed cache: an unchanged record reuses its
            // last projection instead of re-reading and re-parsing on
            // every poll; a changed one re-reads below. The guard drops
            // before the read, so the miss path never re-locks against
            // itself.
            let cached = {
                let cache = records_cache.lock().unwrap();
                cache
                    .get(&path)
                    .filter(|cached| cached.modified == modified)
                    .map(|cached| cached.row.clone())
            };
            let row = if let Some(cached) = cached {
                // A cache hit re-serves the last projection, malformed
                // included: the CachedRecord contract warns the
                // malformed shape at every scan exactly as a fresh
                // parse would, so a hit whose cached row is None warns
                // again — the record's partial failure stays visible on
                // every poll, never only the scan that first read it.
                if cached.is_none() {
                    warnings.push(format!(
                        "session {}: malformed run record {}",
                        owner.id,
                        path.display()
                    ));
                }
                cached
            } else {
                let record = std::fs::read(&path)
                    .ok()
                    .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
                let Some(record) = record else {
                    warnings.push(format!(
                        "session {}: unreadable run record {}",
                        owner.id,
                        path.display()
                    ));
                    continue;
                };
                let row = saved_row(&record);
                if row.is_none() {
                    warnings.push(format!(
                        "session {}: malformed run record {}",
                        owner.id,
                        path.display()
                    ));
                }
                records_cache.lock().unwrap().insert(
                    path,
                    CachedRecord {
                        modified,
                        row: row.clone(),
                    },
                );
                row
            };
            if let Some(row) = row {
                rows.push(row);
            }
        }
        // A stable order for disk-only rows: run ids, never a monotonic
        // clock (the record's `started_at` is kernel-monotonic, not
        // comparable across boots).
        rows.sort_by(|left, right| {
            left.get("runId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .cmp(
                    right
                        .get("runId")
                        .and_then(Value::as_str)
                        .unwrap_or_default(),
                )
        });
        records.insert(owner.id.clone(), rows);
    }
    records_cache
        .lock()
        .unwrap()
        .retain(|path, _| projected.contains(path));
    (owners, live_owner_ids, records, warnings)
}

/// Whether a merged row is LIVE in the page's sense — the exact rule the
/// TUI's `FactoryRunSnapshot::is_live` reads: a live state, or children
/// still in flight (a terminal run whose residents still run stays).
fn row_is_live(row: &Value) -> bool {
    LIVE_RUN_STATES.contains(&row.get("state").and_then(Value::as_str).unwrap_or_default())
        || row
            .get("usage")
            .and_then(|usage| usage.get("running"))
            .and_then(Value::as_u64)
            .unwrap_or(0)
            > 0
}

/// The live half's fold of one successful `peek` reply: its run
/// rows, each through the display-only allowlist. `None` marks a
/// malformed reply (no `runs` list) — the warning path, never a
/// silent zero.
fn live_rows_from_snapshot(data: Option<&Value>) -> Option<Vec<Value>> {
    data.and_then(|data| data.get("runs"))
        .and_then(Value::as_array)
        .map(|runs| runs.iter().map(live_row).collect())
}

/// One owner's live-read outcome: the rows when the lane answered,
/// busy when the read outlived its budget (the route's own timeout
/// wording at `routing.rs`/`backpressure.rs`), and the real reason
/// when the read actually failed.
#[derive(Debug)]
enum LiveRead {
    Rows(Vec<Value>),
    Busy,
    Failed(String),
}

/// Classify one owner's `peek` reply: a successful reply folds its rows
/// (a malformed one fails with the reason); the read budget elapsing is
/// BUSY, never broken — a kernel whose event loop runs a synchronous
/// cell holds the frame, and the owner keeps its last rows with no
/// warning until a later poll answers; every other failure (a refused
/// reply, a gone socket) carries its real reason into the warning.
fn live_read_outcome(reply: &anyhow::Result<DaemonResponse>) -> LiveRead {
    match reply {
        Ok(response) if response.success => live_rows_from_snapshot(response.data.as_ref()).map_or(
            LiveRead::Failed("live factory graph reply malformed".to_string()),
            LiveRead::Rows,
        ),
        Ok(response) => LiveRead::Failed(
            response
                .error
                .clone()
                .unwrap_or_else(|| "the worker refused the read".to_string()),
        ),
        Err(error) if error.to_string() == WORKER_READ_TIMED_OUT => LiveRead::Busy,
        Err(error) => LiveRead::Failed(error.to_string()),
    }
}

/// The fields a live snapshot row carries into the overview: the
/// page's own row fields — the same cut the saved projection makes, so
/// no declared run block, transition guards, milestone tail, pause
/// reason, or budget ever travels to another session's page — plus
/// the live lane's own `elapsedMs` age and the peek lane's `armed`
/// marker (false only while the run still awaits its re-arm).
/// `machine` and `nodes` project one level deeper; every other key
/// drops. `usage` rides whole, so the kernel report's integer
/// counters travel inside it — the saved projection's six counters
/// plus `maxChildren`, a live-only limit the page never reads; what
/// the cut removes is the run block's own copy under `machine.run`,
/// never the counters.
const LIVE_ROW_FIELDS: &[&str] = &[
    "runId",
    "specId",
    "name",
    "state",
    "elapsedMs",
    "armed",
    "usage",
];

/// One live node row's fields: the state report's status, counters,
/// occupancy, and error — never the state-level `answerPreview` or
/// `needsVerify` hint.
const LIVE_NODE_FIELDS: &[&str] = &[
    "id",
    "status",
    "lifecycle",
    "attempts",
    "entriesUsed",
    "maxEntries",
    "running",
    "queued",
    "error",
];

/// One live entry row's fields: index, status, error. The needs-verify
/// pair — the boolean and its `provisionalAnswer`, child answer text —
/// never travels; the entry's owner reads it through its own scoped
/// surfaces.
const LIVE_ENTRY_FIELDS: &[&str] = &["index", "status", "error"];

/// One live instance row's fields: identity, status, and the live
/// child id the page's node parser reads.
const LIVE_INSTANCE_FIELDS: &[&str] = &[
    "index",
    "entry",
    "status",
    "attempt",
    "child",
    "durationMs",
    "error",
];

/// Copy one object row field by field through a key allowlist; any
/// other key drops. A non-object row projects to the empty object
/// (the page's parser drops it, the same way the scoped lane's parser
/// drops a malformed row).
fn allowed_fields(row: &Value, keys: &[&str]) -> serde_json::Map<String, Value> {
    let mut projected = serde_json::Map::new();
    if let Some(object) = row.as_object() {
        for key in keys {
            projected.insert(
                (*key).to_string(),
                object.get(*key).cloned().unwrap_or(Value::Null),
            );
        }
    }
    projected
}

/// One live snapshot row through the page's own field set — the saved
/// projection's cut (the machine's state ids alone) plus the live
/// lane's own `elapsedMs` and `armed`, with `nodes` one level deeper.
/// The scoped `graph` lane keeps its own reply contract; the overview's
/// copy never carries answer text (a paused needs-verify entry's
/// `provisionalAnswer` stays with its owner's own surfaces) — the
/// same privacy rule the saved projection applies to records, and the
/// same field cut: the run page never mounts an overview row (owned
/// rows open it over the scoped graph, foreign rows report their
/// owner), so the page's row fields are all this copy ever needs.
fn live_row(row: &Value) -> Value {
    let mut projected = allowed_fields(row, LIVE_ROW_FIELDS);
    projected.insert("machine".to_string(), saved_machine(row));
    projected.insert(
        "nodes".to_string(),
        json!(row
            .get("nodes")
            .and_then(Value::as_array)
            .map(|nodes| nodes.iter().map(live_node).collect::<Vec<_>>())
            .unwrap_or_default()),
    );
    Value::Object(projected)
}

/// One live node row through the display-only allowlist, its entries
/// and instances one level deeper.
fn live_node(node: &Value) -> Value {
    let mut projected = allowed_fields(node, LIVE_NODE_FIELDS);
    projected.insert(
        "entries".to_string(),
        json!(allowed_rows(node.get("entries"), LIVE_ENTRY_FIELDS)),
    );
    projected.insert(
        "instances".to_string(),
        json!(allowed_rows(node.get("instances"), LIVE_INSTANCE_FIELDS)),
    );
    Value::Object(projected)
}

/// The rows of one node array, each through its own allowlist.
fn allowed_rows(rows: Option<&Value>, keys: &[&str]) -> Vec<Value> {
    rows.and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .map(|row| Value::Object(allowed_fields(row, keys)))
                .collect()
        })
        .unwrap_or_default()
}

/// Project one durable registry record into the page's row shape: the
/// fields an overview row needs — identity, name, state, the machine's
/// state ids, the node statuses, and the usage counters — derived from
/// the persisted fields. The raw record never travels, and neither does
/// the persisted machine's declared shape: prompts, params, answers,
/// events, budgets, and pause reasons stay on disk (the page reads a
/// saved row's machine for its state ids alone, and paints the saved
/// marker, never a live elapsed age).
fn saved_row(record: &Value) -> Option<Value> {
    let run_id = record.get("run_id").and_then(Value::as_str)?;
    if run_id.is_empty() {
        return None;
    }
    Some(json!({
        "runId": run_id,
        "specId": record.get("spec_id").and_then(Value::as_str).unwrap_or_default(),
        "name": record.get("name"),
        "state": record.get("state").and_then(Value::as_str),
        "machine": saved_machine(record),
        "nodes": saved_nodes(record),
        "usage": saved_usage(record),
    }))
}

/// The machine's state ids alone — the cut BOTH halves make: the saved
/// projection reads the persisted record, the live allowlist the
/// kernel's own snapshot. The page's run parser reads
/// `machine.states[].id` (`FactoryState::parse` needs only the id), so
/// the declared rows — the run block with its copied defaults, the
/// transitions and their guards, the order, and every state's callable,
/// model, or subagent declaration — never travel to the page.
fn saved_machine(record: &Value) -> Value {
    json!({
        "states": record
            .get("machine")
            .and_then(Value::as_object)
            .and_then(|machine| machine.get("states"))
            .and_then(Value::as_array)
            .map(|states| {
                states
                    .iter()
                    .map(|state| json!({ "id": state.get("id") }))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default(),
    })
}

/// One run's node rows from the persisted state map, in the run's own
/// order: the status the executor derives (the last entry's status, or
/// pending/cancelled), the entry statuses, the per-stage agent occupancy,
/// and the error — never the prompts or answers the entries carry.
fn saved_nodes(record: &Value) -> Vec<Value> {
    let Some(states) = record.get("states").and_then(Value::as_object) else {
        return Vec::new();
    };
    let declared_order: Vec<&str> = record
        .get("order")
        .and_then(Value::as_array)
        .map(|ids| ids.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let mut ids: Vec<&str> = Vec::new();
    for id in declared_order {
        if states.contains_key(id) && !ids.contains(&id) {
            ids.push(id);
        }
    }
    for id in states.keys() {
        if !ids.contains(&id.as_str()) {
            ids.push(id);
        }
    }
    ids.iter()
        .filter_map(|id| states.get(*id))
        .map(saved_node)
        .collect()
}

/// One persisted state's node row.
fn saved_node(state: &Value) -> Value {
    let entries = state.get("entries").and_then(Value::as_array);
    // The executor's derived status: the last entry's status, else
    // cancelled/pending (`_StateRun.status` in rlm/factory.py).
    let last_entry_status = entries
        .and_then(|entries| entries.last())
        .and_then(|entry| entry.get("status").and_then(Value::as_str));
    let status = last_entry_status.unwrap_or(if state.get("cancelled") == Some(&json!(true)) {
        "cancelled"
    } else {
        "pending"
    });
    let instances: Vec<&Value> = entries
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.get("instances").and_then(Value::as_array))
        .flatten()
        .collect();
    json!({
        "id": state.get("state_id"),
        "status": status,
        "entriesUsed": state.get("entries_used"),
        "maxEntries": state.get("max_entries"),
        "entries": entries
            .map(|rows| {
                rows.iter()
                    .map(|entry| json!({ "status": entry.get("status") }))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default(),
        "instances": instances
            .iter()
            .map(|instance| json!({ "status": instance.get("status") }))
            .collect::<Vec<_>>(),
        "running": instances
            .iter()
            .filter(|instance| instance.get("status").and_then(Value::as_str) == Some("running"))
            .count(),
        "queued": instances
            .iter()
            .filter(|instance| instance.get("status").and_then(Value::as_str) == Some("pending"))
            .count(),
        "error": state.get("error"),
    })
}

/// The usage block derived from the persisted counters and the state map —
/// the same counts the live `_usage_report` reads.
fn saved_usage(record: &Value) -> Value {
    let running = record
        .get("states")
        .and_then(Value::as_object)
        .map_or(0, |states| {
            states
                .values()
                .filter_map(|state| state.get("entries").and_then(Value::as_array))
                .flatten()
                .filter_map(|entry| entry.get("instances").and_then(Value::as_array))
                .flatten()
                .filter(|instance| {
                    instance.get("status").and_then(Value::as_str) == Some("running")
                })
                .count()
        });
    json!({
        "spawns": record.get("spawn_count").and_then(Value::as_u64),
        "settled": record.get("settle_count").and_then(Value::as_u64),
        "toolUses": record.get("tool_use_total").and_then(Value::as_u64),
        "maxParallel": record.get("max_parallel").and_then(Value::as_u64),
        "running": running,
        "transitionsFired": record.get("transitions_fired").and_then(Value::as_u64),
    })
}

#[cfg(test)]
mod tests;
