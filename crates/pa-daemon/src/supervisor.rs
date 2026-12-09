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
#[allow(unused_imports)]
use signals_shutdown::daemon_closing_shutdown_event;
mod supervision;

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

#[allow(unused_imports)]
use supervision::{MAX_CONSECUTIVE_FAILURES, STABLE_LIFETIME_MS};

#[allow(unused_imports)]
use sessions::{saved_session_row, saved_session_summary};

pub(crate) use options::ClientRouting;
pub use options::SupervisorOptions;

#[allow(unused_imports)]
use update_restart::{salvage_command_type, salvage_id, streamed_attach_lines};

pub(crate) use clients::client_command_payload;

pub(crate) use routing::{
    client_route_timeout, ROUTE_TIMEOUT_MS, SUMMARY_TIMEOUT_MS, WORKER_NOT_CONNECTED,
    WORKER_READ_TIMED_OUT,
};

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
#[cfg(unix)]
use crate::update_prepare::PrepareState;
use crate::update_prepare::{
    marker_expires_at_iso, update_gate_refuses, write_prepared_artifacts, AbortOutcome,
    BeginOutcome, MutationDrainLatch, PrepareCoordinator, PrepareOp, UPDATE_PREPARING_MESSAGE,
};
use crate::update_roster::{
    build_update_roster, supervisor_identity, UpdateRosterInputs, WorkerSnapshot,
};
use crate::update_stop::{stop_workers_gracefully, WorkerStopVerdict, WORKER_REQUEST_TIMEOUT_MS};
use crate::{socket, util};

pub struct Supervisor {
    pub(crate) options: SupervisorOptions,
    descriptor_dir: PathBuf,
    bound_socket_identity: std::sync::Mutex<Option<socket::SocketIdentity>>,
    worker_connect_budget: std::sync::Mutex<Option<Duration>>,
    pub(crate) session_bindings: crate::session_bindings::SessionBindingTable,
    pub(crate) opening_files:
        std::sync::Mutex<std::collections::HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    telemetry: std::sync::Mutex<Option<pa_telemetry::TelemetryClient>>,
    daemon_event_counts: std::sync::Mutex<notes::DaemonEventCounts>,
    pub(crate) registry: SessionRegistry,
    pub(crate) events: broadcast::Sender<(ClientRouting, std::sync::Arc<Value>)>,
    pub(crate) session_subscribers: subscribers::SessionSubscribers,
    pub(crate) client_connections:
        std::sync::Mutex<std::collections::HashMap<String, Arc<std::sync::Mutex<String>>>>,
    pub(crate) roster: std::sync::Mutex<crate::agent_roster::AgentRoster>,
    pub(crate) last_published_roster:
        std::sync::Mutex<std::collections::HashMap<String, serde_json::Value>>,
    pub(crate) pending_registration_seeds: std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>,
    pub(crate) pending_session_names: std::sync::Mutex<std::collections::HashSet<String>>,
    pub(crate) shutting_down: AtomicBool,
    shutdown_started: AtomicBool,
    shutdown_owner: std::sync::Mutex<Option<String>>,
    accept_exit: AtomicBool,
    shutdown_notify: tokio::sync::Notify,
    log: paths::RotatingLog,
    rlm_ledger: tokio::sync::Mutex<Option<std::sync::Arc<crate::rlm_ledger::RlmSpawnLedger>>>,
    /// The usage ledger this supervisor alone writes, folded over the
    /// default sessions dir's spawn ledger.
    pub(crate) usage_ledger: Arc<crate::usage_ledger::UsageLedger>,
    update_prepare: PrepareCoordinator,
    mutation_drain: MutationDrainLatch,
    update_budget: UpdateTimeoutBudget,
    pub(crate) restore: crate::update_restore::RestoreProgress,
    pub(crate) input_pauses: crate::input_pause_lease::SupervisorPauseTable,
    pub(crate) passive_catalog:
        std::sync::Mutex<Option<crate::scheduling_catalog::PassiveCatalogSnapshot>>,
    pub(crate) passive_scan_gate: tokio::sync::Mutex<()>,
    pub(crate) passive_scan_pending: std::sync::atomic::AtomicBool,
    pub(crate) passive_catalog_epoch: std::sync::atomic::AtomicU64,
    pub(crate) compaction_journal:
        std::sync::Mutex<Option<crate::compaction_supervision::TerminalCompactionJournal>>,
    pub(crate) factory_live: std::sync::Mutex<factory_overview::FactoryLiveCache>,
    pub(crate) factory_records: std::sync::Arc<factory_overview::FactoryRecordsCache>,
}

impl Supervisor {
    /// # Errors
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

    /// # Errors
    /// # Panics
    pub async fn run(self: Arc<Self>) -> Result<()> {
        let open_file_limit = pa_core::platform::process::raise_open_file_limit();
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
        self.wire_catalog_warning_sink();
        let _ = pa_core::models::startup_refresh(&self.options.agent_dir);
        pa_core::models::spawn_hourly_refresh(&self.options.agent_dir);
        pa_core::mcp::startup_plugins_refresh(&self.options.agent_dir);
        pa_core::mcp::spawn_hourly_plugins_refresh(&self.options.agent_dir);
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
        *self.bound_socket_identity.lock().unwrap() =
            socket::socket_identity(&self.options.socket_path);
        socket::restrict_socket_path(&self.options.socket_path);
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

        {
            let supervisor = Arc::clone(&self);
            let mut adopted = adoption_signal;
            tokio::spawn(async move {
                Supervisor::wait_for_adoption_signal(&mut adopted).await;
                supervisor.spawn_passive_catalog_warmup();
            });
        }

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

pub(crate) enum Outbound {
    Line(Value),
    Raw(Vec<u8>),
}

/// # Errors
pub async fn run_supervisor(options: SupervisorOptions) -> Result<()> {
    let supervisor = Arc::new(Supervisor::new(options)?);
    supervisor.run().await
}
