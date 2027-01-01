//! Supervisor runtime: one process spawning one worker per active session:
//! clients connect over a JSONL Unix socket; the supervisor spawns a dedicated
//! worker per session, supervises it (restart with backoff, bounded attempts),
//! and persists worker descriptors so a restarted supervisor can adopt live sessions.

mod accept_loop;
mod adoption;
mod clients;
mod factory_overview;
mod known_sessions;
mod launch_budget;
mod notes;
mod options;
mod root_identity;
mod routing;
mod sessions;
mod signals_shutdown;
pub(crate) mod subscribers;
mod update_restart;
mod worker_lifecycle;

use adoption::AdoptionBoot;
use launch_budget::WORKER_AUTH_FLOOR_MS;
// Called only by the clients sibling module (its `use super::*` glob); unused on the lib target.
#[allow(unused_imports)]
use signals_shutdown::daemon_closing_shutdown_event;
mod supervision;

#[cfg(test)]
mod child_outcome_restart_tests;
#[cfg(all(test, unix))]
mod dead_child_delete_tests;
#[cfg(test)]
mod handshake_tests;
#[cfg(test)]
mod spawn_record_tests;
#[cfg(test)]
mod spend_invariant_tests;
#[cfg(test)]
mod tests;

// Read only by this facade's in-file tests; the lib-target import is flagged unused.
#[allow(unused_imports)]
use supervision::{MAX_CONSECUTIVE_FAILURES, STABLE_LIFETIME_MS};

// Called only by this facade's in-file test modules; the lib-target import is unused.
#[allow(unused_imports)]
use sessions::{saved_session_row, saved_session_summary};

pub(crate) use options::ClientRouting;
pub use options::SupervisorOptions;

// Called only by the routing and clients siblings (their `use super::*` globs); lib-unused.
#[allow(unused_imports)]
use update_restart::{salvage_command_type, salvage_id, streamed_attach_lines};

pub(crate) use clients::client_command_payload;

// The routing consts and refusal string keep their crate::supervisor::* paths stable
// (external callers: supervisor_parent_death, create_reuse, prompt_admission, update_restore).
pub(crate) use routing::{
    client_route_timeout, ROUTE_TIMEOUT_MS, SUMMARY_TIMEOUT_MS, WORKER_NOT_CONNECTED,
    WORKER_READ_TIMED_OUT,
};

// Called only by the supervision sibling module and in-file tests; lib-target unused.
pub(crate) use worker_lifecycle::RosterFamilySeedOwner;
#[allow(unused_imports)]
use worker_lifecycle::{probe_worker_socket, worker_connect_deadline};

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use futures::future::join_all;
use pa_types::daemon::{
    DaemonCommand, DaemonErrorInfo, DaemonOutbound, DaemonSessionLifecycle, DaemonWorkerDescriptor,
    DaemonWorkerLifecycle, DurableDaemonCreateCommand, SnapshotPurpose, UpdateId,
    UpdatePreparedMarker, UpdateTimeoutBudget,
};
use pa_types::platform::transport::{bind_transport, connect_transport, TransportStream};
use serde_json::{json, Map, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{broadcast, mpsc, oneshot};

use crate::backpressure::RouteAdmission;
use crate::descriptor::{
    create_command_payload, load_descriptors, persist_supervisor_config, persist_worker,
    persist_worker_at, PersistedSupervisorConfig, TempSync, SUPERVISOR_CONFIG_FILE_NAME,
};
use crate::engine::EngineModelSelection;
use crate::framing::{write_frame, PrivateFrameReader, DEFAULT_PRIVATE_FRAME_LIMITS};
use crate::paths;
use crate::prompt_admission::input_admission_id;
use crate::protocol::{
    app_version, command_active_session_id, command_type_name, current_protocol_info,
    parse_supervisor_command_line, response_failure, response_line, response_success,
    DaemonResponse, DaemonRuntimeIdentity, EnvelopeParseError, TypedCreateRejection,
    DAEMON_SCHEMA_ID, DAEMON_SCHEMA_REVISION,
};
use crate::registry::{
    ResidentWorker, SessionRegistry, WorkerRegistration, WorkerReply, WorkerRequest,
    WorkerTransition,
};
use crate::saved_session_commands::{name_unavailable_error, reservation_key, NameScope};
use crate::snapshot_stream::{attach_client_capabilities, stream_attach, wants_chunked};
use crate::update_prepare::{
    marker_expires_at_iso, update_gate_refuses, write_prepared_artifacts, AbortOutcome,
    BeginOutcome, MutationDrainLatch, PrepareCoordinator, PrepareOp, UPDATE_PREPARING_MESSAGE,
};
// The drain-state machine that names it is the unix signal path.
#[cfg(unix)]
use crate::update_prepare::PrepareState;
use crate::update_roster::{
    build_update_roster, supervisor_identity, UpdateRosterInputs, WorkerSnapshot,
};
use crate::update_stop::{stop_workers_gracefully, WorkerStopVerdict, WORKER_REQUEST_TIMEOUT_MS};
use crate::{socket, util};

/// Per-family reconciliation state tracked by [`Supervisor::reconciled_families`].
/// Absent = not started; `InFlight` = reconciliation running (if `rerun` is
/// flagged by a concurrent transcript change or forced fetch, completion clears
/// back to absent instead of marking `Clean` so a fresh pass runs); `Clean` =
/// reconciled and safe to read `usage_ledger.spend_summaries` directly.
#[derive(Clone)]
pub(crate) enum FamilyReconcileState {
    Clean,
    InFlight {
        notify: Arc<tokio::sync::Notify>,
        rerun: bool,
    },
}

pub struct Supervisor {
    pub(crate) options: SupervisorOptions,
    descriptor_dir: PathBuf,
    /// The bind-time filesystem identity of this supervisor's socket file
    /// (TS `DaemonSupervisor` captures `socketIdentity` right after
    /// `listen`, daemon-supervisor.ts:879): the exit cleanup passes it as
    /// the unlink's expected identity, so a file REPLACED at the path
    /// after this bind - an external sweep plus a successor's bind - is
    /// never unlinked by this process. `None` until `run` binds (named
    /// pipes keep `None`: there is no file to stat).
    bound_socket_identity: std::sync::Mutex<Option<socket::SocketIdentity>>,
    /// The per-supervisor launch-probe budget override: `None` rides the
    /// process-wide env seam (`PA_DAEMON_WORKER_CONNECT_TIMEOUT_MS`),
    /// a pinned budget keeps a launch oracle's probe immediate without
    /// mutating that env var (a set value would leak into every
    /// parallel test's launch).
    worker_connect_budget: std::sync::Mutex<Option<Duration>>,
    /// The durable session-binding table (the stale-active-id rebind
    /// surface): every active id the supervisor has routed stays
    /// addressable through its session's durable identity, so a client
    /// holding a superseded id resolves to the session's current
    /// resident instead of `Unknown active session`.
    pub(crate) session_bindings: crate::session_bindings::SessionBindingTable,
    /// Per-session-file single-flight for opens (TS `openingWorkers`): a concurrent create
    /// reuses the first one's worker instead of losing the runtime session lease.
    pub(crate) opening_files:
        std::sync::Mutex<std::collections::HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Daemon-lifecycle telemetry (`daemon event` schema v1), resolved at
    /// run start (None = opted out); never blocks supervision paths.
    telemetry: std::sync::Mutex<Option<pa_telemetry::TelemetryClient>>,
    /// The frequent supervision events (attach/detach, worker exits and
    /// restarts, overloads, saved-session listings), counted and sent as
    /// one `daemon event` summary per window instead of one event each.
    daemon_event_counts: std::sync::Mutex<notes::DaemonEventCounts>,
    pub(crate) registry: SessionRegistry,
    /// Worker outbound frames, with their client routing. The payload is shared (`Arc`):
    /// a per-receiver deep `Value` clone would multiply the heap by the connection
    /// count on every event.
    pub(crate) events: broadcast::Sender<(ClientRouting, std::sync::Arc<Value>)>,
    /// Session-event subscribers: the send-time routing index (TS parity —
    /// `handleWorkerFrame` evaluates the attached set in the same pass that
    /// writes the socket). Broadcast-class events keep the ring above.
    pub(crate) session_subscribers: subscribers::SessionSubscribers,
    pub(crate) direct_session_subscribers: subscribers::SessionSubscribers,
    /// Live client connections: connection id -> the connection's
    /// effective client id (TS `this.clients` + `protocolClientId`).
    pub(crate) client_connections:
        std::sync::Mutex<std::collections::HashMap<String, Arc<std::sync::Mutex<String>>>>,
    /// The supervisor's agent roster (classified entries; the roster arms
    /// live in `supervisor_roster.rs`).
    pub(crate) roster: std::sync::Mutex<crate::agent_roster::AgentRoster>,
    /// The last `roster_update` content published per agent id (the content-diff
    /// guard): an unchanged row is dropped from the push.
    pub(crate) last_published_roster:
        std::sync::Mutex<std::collections::HashMap<String, serde_json::Value>>,
    /// In-flight registration-seed tasks: a `roster_subscribe` drains and awaits
    /// them before building its snapshot, so a seeded row's push never overtakes
    /// the answer.
    pub(crate) pending_registration_seeds: std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>,
    /// In-flight name reservations (TS `pendingSessionNames`): one per `[depth, parent, name]`
    /// scope, shared by the rename ladder and the subagent spawn admission, so a concurrent
    /// same-name rename or spawn fails the second caller.
    pub(crate) pending_session_names: std::sync::Mutex<std::collections::HashSet<String>>,
    pub(crate) shutting_down: AtomicBool,
    /// Whether some path has taken ownership of the one terminal stop pass: exactly one
    /// connection runs `begin_shutdown`, even if several clients notice the shutdown.
    shutdown_started: AtomicBool,
    /// The connection that accepted the one terminal shutdown request: only it may
    /// run the stop pass from its response-write or disconnect paths.
    shutdown_owner: std::sync::Mutex<Option<String>>,
    /// The accept loop's exit flag: the loop must stay up until
    /// [`Supervisor::begin_shutdown`] has stopped every resident worker — an
    /// inbound connection must not fall it out mid-stop.
    accept_exit: AtomicBool,
    /// Wakes the accept loop when [`Supervisor::begin_shutdown`] sets [`Self::accept_exit`]:
    /// a socket blocking in `accept` must be interrupted by the completed shutdown.
    shutdown_notify: tokio::sync::Notify,
    log: paths::RotatingLog,
    /// Memoized ledger over the default sessions dir (ledgers are per
    /// sessions-dir families; another dir gets a fresh instance).
    rlm_ledger: tokio::sync::Mutex<Option<std::sync::Arc<crate::rlm_ledger::RlmSpawnLedger>>>,
    /// The usage ledger this supervisor alone writes, folded over the
    /// default sessions dir's spawn ledger.
    pub(crate) usage_ledger: Arc<crate::usage_ledger::UsageLedger>,
    /// Canonical root session paths whose usage family reconciliation state
    /// is tracked in this daemon process.
    pub(crate) reconciled_families:
        Arc<std::sync::Mutex<std::collections::HashMap<PathBuf, FamilyReconcileState>>>,
    /// Serializes catalog-index.json load/save cycles so a listing's
    /// post-scan save and a background reconcile's usage-only update
    /// never clobber each other.
    pub(crate) catalog_index_io: Arc<std::sync::Mutex<()>>,
    /// The update-prepare transaction: at most one per supervisor;
    /// empty = `Serving`.
    update_prepare: PrepareCoordinator,
    /// In-flight mutating-command counter feeding the prepare transaction's `Draining` wait.
    mutation_drain: MutationDrainLatch,
    /// Timeout budget of the update flow (`PRIME_AGENT_UPDATE_*_MS`
    /// overridable for CI).
    update_budget: UpdateTimeoutBudget,
    /// The boot-time restore pass (spec §6): sweep + roster restore + scheduled-work
    /// re-arm; read by the hello resume contract and the `update_restore_status` RPC.
    pub(crate) restore: crate::update_restore::RestoreProgress,
    /// The session input-pause leases: pause id -> lease, the bookkeeping
    /// behind `acquire`/`release_session_input_pause`.
    pub(crate) input_pauses: crate::input_pause_lease::SupervisorPauseTable,
    /// The passive scheduled-jobs snapshot the catalog READ paths serve: the
    /// session-artifacts tree scans once per generation instead of once per request;
    /// daemon-owned mutations drop it through `invalidate_passive_catalog`.
    pub(crate) passive_catalog:
        std::sync::Mutex<Option<crate::scheduling_catalog::PassiveCatalogSnapshot>>,
    /// One passive-catalog scan at a time: concurrent cold reads share one in-flight scan.
    pub(crate) passive_scan_gate: tokio::sync::Mutex<()>,
    /// A stale refresh is already queued: readers that arrive while it runs share it.
    pub(crate) passive_scan_pending: std::sync::atomic::AtomicBool,
    /// The passive snapshot's publish epoch: an invalidation claims a newer epoch, so a
    /// scan that raced the invalidation cannot republish its pre-mutation rows as fresh.
    pub(crate) passive_catalog_epoch: std::sync::atomic::AtomicU64,
    /// The terminal-compaction journal: durable record of compactions declared aborted
    /// when the worker could not answer; feeds the replacement-worker create replay,
    /// cleared by a landed `compaction_end`.
    pub(crate) compaction_journal:
        std::sync::Mutex<Option<crate::compaction_supervision::TerminalCompactionJournal>>,
    /// The factory overview's live half: the last rows each resident
    /// owner's kernel answered through the non-arming `peek` read, each
    /// stamped with its read time, plus the live warnings that carry a
    /// real read failure. The overview request SERVES this snapshot and
    /// never awaits a kernel read; guarded per-owner background refreshes
    /// update it, so one busy owner can neither stall the reply nor hold
    /// another owner's refresh back — and rows older than two page poll
    /// windows serve with the saved marker, never as unqualified live.
    pub(crate) factory_live: std::sync::Mutex<factory_overview::FactoryLiveCache>,
    /// The overview's durable-record cache: the last projection of every
    /// record file the catalog scan read, keyed by path with the file's
    /// last-seen modification time (`factory_overview` owns the scan's
    /// use). Each scan prunes entries for records it no longer projects,
    /// so the cache holds exactly the records the page still lists.
    pub(crate) factory_records: std::sync::Arc<factory_overview::FactoryRecordsCache>,
}

impl Supervisor {
    /// Build the supervisor: descriptor dir, persisted config, event channel, and log.
    ///
    /// # Errors
    ///
    /// Returns an error when the descriptor dir, sessions dir, or config cannot be opened.
    pub fn new(options: SupervisorOptions) -> Result<Self> {
        let descriptor_dir =
            crate::descriptor::descriptor_dir(&options.agent_dir, &options.socket_path);
        paths::ensure_dir(&descriptor_dir)?;
        persist_supervisor_config(
            &descriptor_dir.join(SUPERVISOR_CONFIG_FILE_NAME),
            &PersistedSupervisorConfig {
                version: 1,
                socket_path: options.socket_path.to_string_lossy().to_string(),
                default_session_dir: Some(
                    paths::sessions_dir(&options.agent_dir)?
                        .to_string_lossy()
                        .to_string(),
                ),
            },
        )?;
        let (events, _) = broadcast::channel(crate::backpressure::EVENT_RING_CAPACITY);
        let log = paths::RotatingLog::new(paths::daemon_log_path(
            &options.socket_path,
            &options.agent_dir,
        ));
        let spawn_log = paths::RotatingLog::new(paths::daemon_log_path(
            &options.socket_path,
            &options.agent_dir,
        ));
        let rlm_ledger = Arc::new(crate::rlm_ledger::RlmSpawnLedger::new(
            &options.agent_dir,
            &paths::sessions_dir(&options.agent_dir)?,
            move |message| {
                spawn_log.append(&format!("[{}] {message}", util::now_iso()));
            },
        ));
        let usage_ledger = Arc::new(crate::usage_ledger::UsageLedger::new(
            &options.agent_dir,
            Arc::clone(&rlm_ledger),
        ));
        Ok(Supervisor {
            options,
            descriptor_dir,
            bound_socket_identity: std::sync::Mutex::new(None),
            worker_connect_budget: std::sync::Mutex::new(None),
            session_bindings: crate::session_bindings::SessionBindingTable::new(),
            opening_files: std::sync::Mutex::new(std::collections::HashMap::new()),
            telemetry: std::sync::Mutex::new(None),
            daemon_event_counts: std::sync::Mutex::default(),
            registry: SessionRegistry::new(),
            events,
            session_subscribers: subscribers::SessionSubscribers::new(),
            direct_session_subscribers: subscribers::SessionSubscribers::new(),
            client_connections: std::sync::Mutex::new(std::collections::HashMap::new()),
            roster: std::sync::Mutex::new(crate::agent_roster::AgentRoster::new(Arc::clone(
                &usage_ledger,
            ))),
            last_published_roster: std::sync::Mutex::new(std::collections::HashMap::new()),
            pending_registration_seeds: std::sync::Mutex::new(Vec::new()),
            pending_session_names: std::sync::Mutex::new(std::collections::HashSet::new()),
            shutting_down: AtomicBool::new(false),
            shutdown_started: AtomicBool::new(false),
            shutdown_owner: std::sync::Mutex::new(None),
            accept_exit: AtomicBool::new(false),
            shutdown_notify: tokio::sync::Notify::new(),
            log,
            rlm_ledger: tokio::sync::Mutex::new(Some(rlm_ledger)),
            usage_ledger,
            reconciled_families: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            catalog_index_io: Arc::new(std::sync::Mutex::new(())),
            update_prepare: PrepareCoordinator::new(),
            mutation_drain: MutationDrainLatch::new(),
            update_budget: UpdateTimeoutBudget::from_env(),
            restore: crate::update_restore::RestoreProgress::new(),
            input_pauses: crate::input_pause_lease::SupervisorPauseTable::default(),
            passive_catalog: std::sync::Mutex::new(None),
            passive_scan_gate: tokio::sync::Mutex::new(()),
            passive_scan_pending: std::sync::atomic::AtomicBool::new(false),
            passive_catalog_epoch: std::sync::atomic::AtomicU64::new(0),
            compaction_journal: std::sync::Mutex::new(None),
            factory_live: std::sync::Mutex::new(factory_overview::FactoryLiveCache::default()),
            factory_records: std::sync::Arc::new(factory_overview::FactoryRecordsCache::default()),
        })
    }

    /// Route fresh provider-catalog skipped-entry warnings into the supervisor's
    /// rotating daemon log (`paths::daemon_log_path`).
    pub(crate) fn wire_catalog_warning_sink(&self) {
        let catalog_log = paths::RotatingLog::new(paths::daemon_log_path(
            &self.options.socket_path,
            &self.options.agent_dir,
        ));
        let catalog =
            pa_core::models::catalog_for(Some(&self.options.agent_dir.join("models.json")));
        catalog.set_warning_sink(move |message| {
            catalog_log.append(&format!("[{}] {message}", util::now_iso()));
        });
    }

    /// Bind the client socket, adopt or relaunch persisted workers, serve.
    ///
    /// # Errors
    ///
    /// Returns an error when the socket path cannot be prepared (already in use), the
    /// socket cannot be bound, the recovery journal cannot be opened, or the accept loop
    /// exhausts its give-up budget.
    ///
    /// # Panics
    ///
    /// Panics when the telemetry mutex is poisoned (the holder panicked mid-lock).
    pub async fn run(self: Arc<Self>) -> Result<()> {
        // Before any socket or worker exists: workers and their kernels
        // inherit the raised limit.
        let open_file_limit = pa_core::platform::process::raise_open_file_limit();
        // Daemon telemetry: same env/settings posture as the sessions
        // (the supervisor is the `daemon` execution mode). Only an
        // environment opt-out skips the client: a settings opt-out is the
        // client's live switch, so `/telemetry on` resumes without a
        // daemon restart.
        {
            let settings = pa_core::settings::SettingsManager::create(
                std::env::current_dir().unwrap_or_default(),
                &self.options.agent_dir,
            );
            let env_forced_off = matches!(
                pa_core::session_engine::telemetry::telemetry_switch(&settings),
                pa_core::session_engine::telemetry::TelemetrySwitch::Env { enabled: false, .. }
            );
            *self.telemetry.lock().unwrap() = (!env_forced_off).then(|| {
                pa_core::session_engine::telemetry::build_client(&settings, &self.options.agent_dir)
            });
        }
        // Live model catalog (both fetch layers): the supervisor keeps the disk caches warm
        // for every worker it spawns — startup refresh plus the hourly loop, fire-and-forget.
        // Detached supervisors discard stderr, so route fresh-fetch skip summaries into the
        // rotating daemon log before the startup and hourly refreshes fire.
        self.wire_catalog_warning_sink();
        let _ = pa_core::models::startup_refresh(&self.options.agent_dir);
        pa_core::models::spawn_hourly_refresh(&self.options.agent_dir);
        // The plugins service catalog's keep-warm (the `/mcp` view's remote catalog): same
        // cadence — startup refresh plus the hourly loop, failures keep the last-good cache.
        pa_core::mcp::startup_plugins_refresh(&self.options.agent_dir);
        pa_core::mcp::spawn_hourly_plugins_refresh(&self.options.agent_dir);
        // Adoption telemetry: one `daemon event` (kind `catalog_refresh`) when the startup
        // refresh settles — the served model count, primitives only.
        {
            let supervisor = Arc::clone(&self);
            tokio::spawn(async move {
                let agent_dir = &supervisor.options.agent_dir;
                let catalog = pa_core::models::catalog_for(Some(&agent_dir.join("models.json")));
                let credentials = pa_core::models::prime_credentials_for_dir(agent_dir);
                catalog
                    .refresh_with_credentials(false, credentials.as_ref())
                    .await;
                let count = catalog.resolve(credentials.as_ref()).len();
                supervisor.note_catalog_refresh(count);
            });
        }
        // The first open's family walk reads the spawn ledger: replay it
        // while that open's worker launches, not on its reply path.
        {
            let supervisor = Arc::clone(&self);
            tokio::spawn(async move {
                if let Ok(ledger) = supervisor.rlm_spawn_ledger_for(None).await {
                    drop(tokio::task::spawn_blocking(move || ledger.warm()).await);
                }
            });
        }
        socket::prepare_socket_path(&self.options.socket_path).await?;
        let listener = bind_transport(&self.options.socket_path)
            .await
            .with_context(|| {
                format!(
                    "bind supervisor socket {}",
                    self.options.socket_path.display()
                )
            })?;
        socket::bind_capture_gap().await;
        // Capture the bound file's identity before anything can replace
        // it (TS daemon-supervisor.ts:879, between `listen` and
        // `restrictDaemonSocketPath`): the exit cleanup below compares
        // against THIS value, never a fresh read, so a successor's file
        // at the same path survives this supervisor's exit.
        // `bind_transport` already restricted the socket to 0600.
        *self.bound_socket_identity.lock().unwrap() =
            socket::socket_identity(&self.options.socket_path);
        match crate::compaction_supervision::TerminalCompactionJournal::open(
            &self.descriptor_dir.join("compaction-supervision.jsonl"),
        ) {
            Ok(journal) => {
                *self
                    .compaction_journal
                    .lock()
                    .expect("compaction journal lock") = Some(journal);
            }
            Err(error) => {
                drop(listener);
                let identity = self.bound_socket_identity.lock().unwrap().clone();
                socket::cleanup_socket_path_after_close(&self.options.socket_path, identity);
                return Err(error);
            }
        }
        self.log
            .append(&format!("supervisor started pid {}", std::process::id()));
        match open_file_limit {
            Ok(Some(limit)) => self.log.append(&format!("open file limit {limit}")),
            Ok(None) => {}
            Err(error) => self
                .log
                .append(&format!("open file limit raise failed: {error}")),
        }

        // The OS-signal drain (the loop lives in `crate::signal_drain`): `install` registers
        // the handlers synchronously here — before the boot passes and their first await —
        // so no signal can land with the default disposition still active.
        tokio::spawn(crate::signal_drain::install(Arc::clone(&self)));

        // The boot reap (the operator's same-socket predecessor rule): leftover workers of a
        // dead predecessor — alive, still holding their session leases — die here, and a
        // wedged predecessor supervisor dies with them; workers on OTHER sockets are never touched.
        crate::boot_reap::reap_predecessors(&self).await;

        // Update boot (spec §6): consume the roster from the spawn env BEFORE the sweep deletes
        // the file it points at, then run the restore + re-arm pass concurrently with serving —
        // reconnecting clients must see the resume contract (§10.3).
        let roster = crate::update_restore::consume_roster_env();
        self.restore.begin(roster.as_ref());
        crate::update_restore::boot_sweep(&self.options.agent_dir, &self.options.socket_path);
        // Descriptor adoption runs concurrently with the accept loop: a
        // supervisor restarted over live sessions must accept their
        // self-registrations immediately, not behind the whole descriptor
        // scan. The fan-out is capped (recovery_pacing) so a large
        // sessions dir cannot starve the control plane. The restore pass
        // awaits this task (spec §6 step 2's create-or-adopt order: kept
        // workers relaunch from their descriptors first, the roster covers
        // the rest).
        // The adopt pass's completion signal: the passive-catalog warmup
        // waits on it (see below) while the restore pass keeps awaiting
        // the task handle itself.
        let (adoption_tx, adoption_signal) = tokio::sync::watch::channel(false);
        let adoption = {
            let supervisor = Arc::clone(&self);
            let boot = match roster.as_ref() {
                Some(roster) => AdoptionBoot::UpdateRoster {
                    kept: Arc::new(
                        roster
                            .workers
                            .iter()
                            .map(|worker| worker.worker_id.clone())
                            .collect(),
                    ),
                },
                None => AdoptionBoot::PlainStartup,
            };
            tokio::spawn(async move {
                supervisor.adopt_persisted_workers(boot).await;
                let _ = adoption_tx.send(true);
            })
        };
        {
            let supervisor = Arc::clone(&self);
            tokio::spawn(async move {
                crate::update_restore::restore_pass(&supervisor, adoption, roster).await;
            });
        }

        // Warm the passive scheduled-jobs snapshot (the input-latency
        // lane): the first selector-less `heartbeats_list`/`cron_list`
        // after boot would otherwise scan the whole session-artifacts tree
        // inline while the interactive client's open waits on it. The scan
        // waits out the boot's adopt pass first (the pre-bar review's
        // race finding): the scan's live-worker filter consults the
        // registry, so a scan that raced the adopt pass would cache the
        // just-adopted worker's artifacts as a passive row and serve the
        // stale row for the snapshot's whole refresh window — adoption
        // never invalidates the catalog. After the signal (a plain
        // startup's adopt pass is ms-scale) the scan still lands well
        // before the first client read; every invalidation and refresh
        // rule is unchanged. The signal is fail-open: an adopt pass that
        // died without signaling still warms (a degraded boot keeps the
        // pre-warmup cold-read behavior, never a colder one).
        {
            let supervisor = Arc::clone(&self);
            let mut adopted = adoption_signal;
            tokio::spawn(async move {
                Supervisor::wait_for_adoption_signal(&mut adopted).await;
                supervisor.spawn_passive_catalog_warmup();
            });
        }

        // Journals without verifiable ownership and flat TS update status
        // records stay intact: a missing descriptor or a dead coordinator
        // does not prove that no worker or waiting caller still needs them.
        {
            let supervisor = Arc::clone(&self);
            tokio::task::spawn_blocking(move || {
                let leases = crate::lease::reclaim_dead_owner_leases(&supervisor.options.agent_dir);
                let logs = crate::worker_stderr::prune_socket_logs(
                    &supervisor.options.agent_dir,
                    &supervisor.options.socket_path,
                );
                let leftovers =
                    crate::ts_era::sweep_ts_era_leftovers(&supervisor.options.agent_dir);
                if leases + logs + leftovers > 0 {
                    supervisor.log_line(&format!(
                        "boot cleanup: removed {leases} dead-owner lease dir(s), {logs} old socket log(s), {leftovers} TS-era leftover(s)"
                    ));
                }
            });
        }

        // Update-prepare watchdog: aborts deadline- or self-expiry-breached
        // prepare transactions even when no command arrives to re-check.
        {
            let supervisor = Arc::clone(&self);
            tokio::spawn(async move {
                supervisor.update_prepare_watchdog().await;
            });
        }

        accept_loop::serve(&self, listener).await?;
        // The accept loop OWNED the listener, so its return already
        // closed it (TS daemon-supervisor.ts:7436-7491 awaits the
        // "daemon server" close step before the "daemon socket" cleanup
        // step): the cleanup below probes the path with the owner's
        // listener provably closed, so a successor's live socket at the
        // path survives even a poisoned bind-time capture.
        let expected_identity = self.bound_socket_identity.lock().unwrap().clone();
        socket::cleanup_socket_path_after_close(&self.options.socket_path, expected_identity);
        self.flush_telemetry_on_exit().await;
        Ok(())
    }
}

/// One outbound client-socket line: a JSON value the connection serializes, or the
/// pre-serialized bytes of a relayed worker response.
pub(crate) enum Outbound {
    Line(Value),
    Raw(Vec<u8>),
}

/// Entry point for the supervisor process.
///
/// # Errors
///
/// Returns an error when the supervisor cannot start or its serve loop fails.
pub async fn run_supervisor(options: SupervisorOptions) -> Result<()> {
    let supervisor = Arc::new(Supervisor::new(options)?);
    supervisor.run().await
}
