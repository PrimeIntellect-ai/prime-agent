//! The scheduling surface: the worker arms for the cron/heartbeat catalog,
//! the per-session artifact store, and the scheduler that fires due jobs
//! into the session queue. Deviation: TS `promptHeartbeat` steers a running
//! turn mid-stream; this port's lanes deliver at the next turn boundary.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use tokio::sync::oneshot;

use pa_core::cron::scheduler::{AgentCronScheduler, AgentCronSchedulerHooks};
use pa_core::cron::store::{
    AgentCronJobStore, CancelJobsFilter, CreateAgentCronJobInput, HeartbeatManagementAction,
    SessionBinding,
};
use pa_core::cron::{
    is_heartbeat_cron_job, normalize_heartbeat_delivery_mode, normalize_heartbeat_schedule,
    should_defer_heartbeat_cron_job, AgentCronJob, DeliveryMode, HeartbeatSessionActivity,
    JobStatus,
};

use crate::protocol::{response_failure, response_success, DaemonResponse};
use crate::worker::{Lane, QueuedItem, SessionCore, Worker};

/// How long a fire waits for its turn to settle before answering the scheduler with a skip (a stuck
/// turn must not pin the dispatch lane forever).
const FIRE_SETTLE_TIMEOUT_MS: u64 = 15 * 60 * 1000;

/// The session-artifact directory for one session file: `<sessions>/../session-artifacts/<id>`.
pub(crate) fn session_artifact_dir(session_file: &Path, session_id: &str) -> Option<PathBuf> {
    session_file
        .parent()?
        .parent()
        .map(|root| root.join("session-artifacts").join(session_id))
}

/// The late-bound inbox seam of the queue hooks: the worker's live
/// engine (weak), the shared arrival batch the wake rows coalesce in,
/// and the agent dir the settings gate reads. Set once after the engine
/// is built; a worker whose engine never arrives keeps the direct lane.
#[derive(Clone)]
struct InboxSeam {
    engine: std::sync::Weak<crate::agent_engine::AgentSessionEngine>,
    arrivals: pa_core::session_engine::inbox::InboxArrivals,
    agent_dir: PathBuf,
}

/// The scheduler hooks: how a claimed job reaches this session.
pub(crate) struct QueueHooks {
    core: Arc<Mutex<SessionCore>>,
    work_notify: Arc<crate::worker::WorkNotify>,
    user_bash: Arc<crate::user_bash::UserBash>,
    store: Arc<AgentCronJobStore>,
    /// The worker recovery journal (the fire checkpoint's busy evidence).
    recovery: Arc<Mutex<Option<crate::journal::WorkerRecoveryJournal>>>,
    /// The client event stream (an inbox-routed fire's queue strip refresh).
    events: Arc<crate::worker::EventPump>,
    /// The late-bound inbox seam (heartbeat fires route into the session's
    /// durable inbox once it is set; `None` keeps the direct lane).
    inbox_seam: Mutex<Option<InboxSeam>>,
}

impl QueueHooks {
    /// The session's activity snapshot: busy flags off the core plus the bash slot.
    fn activity(&self) -> HeartbeatSessionActivity {
        let core = self
            .core
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        HeartbeatSessionActivity {
            is_streaming: core.busy,
            is_compacting: core.compacting,
            // The abort flag the retry lane reads: the closest live signal
            // for an in-flight retry.
            is_retrying: core.retry_abort_requested,
            is_bash_running: self.user_bash.is_running(),
            has_pending_session_work: !core.pending_next_turn.is_empty(),
            unfinished_action_count: core.steering.len() + core.follow_up.len(),
        }
    }
}

impl QueueHooks {
    /// A persisted job may only fire at a session that still exists — file
    /// present, still the job's session, still `active`.
    fn persisted_target_gone(job: &AgentCronJob) -> bool {
        if job.session_file.is_empty() {
            return true;
        }
        match crate::session_store::read_session_info(Path::new(&job.session_file)) {
            None => true,
            Some(info) => info.id != job.session_id || info.state.as_deref() != Some("active"),
        }
    }

    /// The failed-runnable cancel: the store cancels the dead session's whole
    /// job set by file, so the artifact never re-fires.
    fn cancel_jobs_for_dead_target(&self, job: &AgentCronJob) -> anyhow::Result<()> {
        self.store.cancel_jobs_for_session(
            &CancelJobsFilter {
                active_session_id: None,
                session_id: None,
                session_file: Some(job.session_file.clone()),
            },
            crate::util::now_ms(),
        )?;
        Ok(())
    }
}

impl QueueHooks {
    /// Route one heartbeat fire into the session's durable inbox: the
    /// fired prompt becomes one `heartbeat` entry and ONE coalesced wake
    /// row carries the arrival on the delivery-mode lane. The instruction
    /// is durable at admission, so the fire counts as ran (no turn-settle
    /// handshake). Answers `None` when the direct lane row serves the
    /// fire (a disabled inbox, an engine without a store, a refused
    /// admission).
    fn route_heartbeat_fire(&self, job: &AgentCronJob) -> Option<RoutedFire> {
        let seam = self
            .inbox_seam
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()?;
        let engine = seam.engine.upgrade()?;
        let (use_inbox_store, routing_cfg) =
            crate::agent_inbox::should_use_inbox_store(&engine, &seam.agent_dir);
        if !use_inbox_store {
            return Some(RoutedFire::Inline {
                truncate: routing_cfg.enabled,
                inline_max_chars: routing_cfg.inline_max_chars,
                spill_dir: engine.inline_notice_spill_dir(),
            });
        }
        let allow_inline = crate::agent_inbox::record_arrival_allow_inline(&engine);
        let inbox = engine.inbox()?;
        let closed_engine = Arc::clone(&engine);
        let closed = move || closed_engine.session_is_closed();
        let admitted = {
            let mut core = self
                .core
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !core.created || core.shutdown_requested {
                return Some(RoutedFire::Skipped);
            }
            // The LIVE job, read inside the admission's critical section
            // (`job` is the scheduler's pre-run snapshot): pause, stop,
            // delete, and rewrite write the store before their withdrawal
            // takes this lock, so a fire never lands after its withdrawal.
            let Some(live) = self.store.get_claimed_job(&job.id) else {
                return Some(RoutedFire::Skipped);
            };
            let row = pa_core::session_engine::messages::create_heartbeat_prompt_message(
                &live,
                crate::util::now_ms(),
            );
            let fields = pa_core::session_engine::inbox::heartbeat_notice_fields(&live.id, &row)?;
            // One waiting fire per job: the newest replaces the older, and
            // the arrival batch drops it so the notice never counts it. A
            // store retired since the capture skips the fire: its waiting
            // fire replays into the replacement, so a direct row would
            // deliver twice.
            let Some(withdrawn) = engine.withdraw_heartbeat_from_live_inbox(&inbox, &live.id)
            else {
                return Some(RoutedFire::Skipped);
            };
            if !withdrawn.is_empty() {
                seam.arrivals
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .retain(|message| withdrawn.iter().all(|gone| gone.id != message.id));
            }
            // Remove any older direct inline fire (`heartbeat:<id>`) waiting on
            // either lane under this admission lock so switching Inline -> Pull
            // replaces the queued fire instead of executing both.
            let queue_key = format!("heartbeat:{}", live.id);
            core.steering
                .retain(|item| item.queue_key.as_deref() != Some(queue_key.as_str()));
            core.follow_up
                .retain(|item| item.queue_key.as_deref() != Some(queue_key.as_str()));
            // TS cron fires resume the suspension before admission
            // (`resumeIfIdle: true`): a fire on a post-abort/post-compact
            // session is a resume site (the runner refuses suspended lanes).
            core.queued_input_suspended = false;
            // A heartbeat rides its delivery-mode lane; the wake row keeps it.
            let lane = if matches!(live.delivery_mode, Some(DeliveryMode::FollowUp)) {
                Lane::FollowUp
            } else {
                Lane::Steering
            };
            // A fired heartbeat is a scheduled turn: it wakes at once.
            crate::worker::admit_inbox_notice_locked_with_route(
                &mut core,
                &inbox,
                &seam.arrivals,
                fields,
                std::time::Duration::ZERO,
                allow_inline,
                lane,
                closed,
                Some(engine.as_ref()),
            )
        };
        admitted.ok()?;
        crate::worker::checkpoint_queue_recovery(
            &self.recovery,
            &self.core,
            crate::worker::QueueCheckpoint::Admitted {
                operation: "steer_queued",
            },
        );
        self.work_notify.notify_one();
        let _ = crate::worker::emit_action_update_fresh(&self.core, &self.events);
        Some(RoutedFire::Ran)
    }
}

/// The verdict of a heartbeat fire the inbox route took.
enum RoutedFire {
    /// The prompt waits in the inbox.
    Ran,
    /// The session or the live job no longer takes the fire.
    Skipped,
    /// Frequency-based routing chose direct inline delivery for this fire.
    Inline {
        truncate: bool,
        inline_max_chars: usize,
        spill_dir: Option<std::path::PathBuf>,
    },
}

impl AgentCronSchedulerHooks for QueueHooks {
    async fn run_job(&self, job: &AgentCronJob) -> anyhow::Result<Option<&'static str>> {
        // A persisted job whose target is no longer live (killed — `archived` — or deleted)
        // cancels the session's jobs and skips: a fire can never revive a stopped session.
        if Self::persisted_target_gone(job) {
            self.cancel_jobs_for_dead_target(job)?;
            return Ok(Some("skipped"));
        }
        let activity = self.activity();
        if should_defer_heartbeat_cron_job(job, &activity) {
            return Ok(Some("skipped"));
        }
        // The inbox route: a heartbeat fire lands its prompt in the
        // session's durable inbox (the `heartbeat` class) and ONE
        // coalesced wake row replaces the injected full-row turn — the
        // instruction is durable at admission, so the fire counts as ran.
        // The direct queue below serves a disabled inbox, an engine
        // without a store, and plain (non-heartbeat) cron jobs.
        let mut inline_truncation: Option<(usize, Option<std::path::PathBuf>)> = None;
        let mut revalidate_live_claim = false;
        if is_heartbeat_cron_job(job) {
            match self.route_heartbeat_fire(job) {
                Some(RoutedFire::Ran) => return Ok(None),
                Some(RoutedFire::Skipped) => return Ok(Some("skipped")),
                Some(RoutedFire::Inline {
                    truncate,
                    inline_max_chars,
                    spill_dir,
                }) => {
                    revalidate_live_claim = true;
                    if truncate {
                        inline_truncation = Some((inline_max_chars, spill_dir));
                    }
                }
                None => {}
            }
        }
        let (done_tx, done_rx) = oneshot::channel();
        let heartbeat = is_heartbeat_cron_job(job);
        let queue_key = heartbeat.then(|| format!("heartbeat:{}", job.id));
        let rides_steering = {
            let mut core = self
                .core
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !core.created || core.shutdown_requested {
                return Ok(Some("skipped"));
            }
            // For inline-routed heartbeats, revalidate the live claimed job
            // under the admission lock (just like the pull-mode inbox route):
            // pause, stop, delete, and rewrite update the store before taking
            // `core`, so a stale pre-mutation snapshot never enqueues.
            let live_job = if revalidate_live_claim {
                let Some(live) = self.store.get_claimed_job(&job.id) else {
                    return Ok(Some("skipped"));
                };
                std::borrow::Cow::Owned(live)
            } else {
                std::borrow::Cow::Borrowed(job)
            };
            if live_job.status != JobStatus::Active {
                return Ok(Some("skipped"));
            }
            // Withdraw any prior Pull-routed durable inbox entry for this heartbeat
            // and refresh wake rows under this admission lock so switching Pull -> Inline
            // replaces the older fire instead of executing both.
            if revalidate_live_claim {
                let seam = self
                    .inbox_seam
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                if let Some(seam) = seam {
                    if let Some(engine) = seam.engine.upgrade() {
                        if let Some(inbox) = engine.inbox() {
                            if let Some(withdrawn) =
                                engine.withdraw_heartbeat_from_live_inbox(&inbox, &live_job.id)
                            {
                                if !withdrawn.is_empty() {
                                    crate::worker::refresh_inbox_wake_rows_locked(
                                        &mut core,
                                        &seam.arrivals,
                                        &inbox,
                                    );
                                }
                            } else {
                                return Ok(Some("skipped"));
                            }
                        }
                    }
                }
            }
            // A heartbeat rides its live delivery-mode lane; a plain cron job queues on follow-up.
            let rides_steering =
                heartbeat && !matches!(live_job.delivery_mode, Some(DeliveryMode::FollowUp));
            // TS cron fires resume the suspension before admission (`resumeIfIdle: true`): a
            // fire on a post-abort/post-compact session is a resume site.
            core.queued_input_suspended = false;
            // The TS `heartbeat:<id>` queue key: a later fire replaces the queued one instead of
            // stacking.
            if let Some(key) = &queue_key {
                core.steering
                    .retain(|item| item.queue_key.as_deref() != Some(key.as_str()));
                core.follow_up
                    .retain(|item| item.queue_key.as_deref() != Some(key.as_str()));
            }
            let lane = if rides_steering {
                &mut core.steering
            } else {
                &mut core.follow_up
            };
            // A heartbeat fire delivers through `promptHeartbeat`: the turn IS
            // the injected `heartbeat_prompt` custom row, a plain cron job a regular prompt.
            let (message, preview, custom_message) = if heartbeat {
                let mut row = pa_core::session_engine::messages::create_heartbeat_prompt_message(
                    &live_job,
                    crate::util::now_ms(),
                );
                if let Some((inline_max_chars, spill_dir)) = inline_truncation.as_ref() {
                    pa_core::session_engine::inbox::truncate_custom_message_for_inline(
                        &mut row,
                        *inline_max_chars,
                        spill_dir.as_deref(),
                        "heartbeat",
                        None,
                    );
                }
                let content = row.content.text();
                // The parked row reads `Heartbeat prompt: <content>`, while the
                // active-action label keeps the raw content.
                let preview = format!(
                    "{}: {content}",
                    pa_core::session_engine::messages::HEARTBEAT_PROMPT_PREVIEW_LABEL
                );
                (
                    content,
                    Some(preview),
                    Some(crate::session_commands::custom_message_value(&row)),
                )
            } else {
                (live_job.prompt.clone(), None, None)
            };
            crate::worker::enqueue_priority(
                lane,
                QueuedItem {
                    priority: crate::worker::QueuePriority::Background,
                    message,
                    preview,
                    custom_message,
                    agent_message: None,
                    admission_id: None,
                    images: Vec::new(),
                    queue_key,
                    done: Some(done_tx),
                    queue_visible: true,
                    policy: crate::worker::TurnPolicy::Injected,
                    forced_batch: false,
                },
            );
            rides_steering
        };
        // The fire checkpoint (busy=true): a scheduled prompt runs unattended —
        // a crash mid-fire must revive the worker.
        crate::worker::checkpoint_queue_recovery(
            &self.recovery,
            &self.core,
            crate::worker::QueueCheckpoint::Admitted {
                operation: if rides_steering {
                    "steer_queued"
                } else {
                    "follow_up_queued"
                },
            },
        );
        self.work_notify.notify_one();
        match tokio::time::timeout(
            std::time::Duration::from_millis(FIRE_SETTLE_TIMEOUT_MS),
            done_rx,
        )
        .await
        {
            // The typed settle classifies the fire (never the error text): a
            // settled or failed turn counts as a run (the failure backoff
            // stretches the next fire; deviation: TS re-fires per schedule);
            // an aborted turn is a clean run; a withdrawn fire skips, no backoff.
            Ok(Ok(settle)) => match settle {
                crate::worker::TurnSettle::Completed | crate::worker::TurnSettle::Aborted => {
                    Ok(None)
                }
                crate::worker::TurnSettle::Withdrawn(_) => Ok(Some("skipped")),
                crate::worker::TurnSettle::Failed(error) => Err(anyhow::anyhow!(error)),
            },
            // The queued item was consumed without a settle handshake (its waiter dropped):
            // the fire ran as far as the queue could deliver it.
            Ok(Err(_)) => Ok(None),
            // The settle window expired: the fire did not run.
            Err(_) => Ok(Some("skipped")),
        }
    }
}

/// The worker's schedule catalog: the shared artifact store plus the scheduler (started when the
/// first session binds).
pub(crate) struct ScheduledJobs {
    store: Arc<AgentCronJobStore>,
    hooks: Arc<QueueHooks>,
    scheduler: tokio::sync::Mutex<Option<Arc<AgentCronScheduler<QueueHooks>>>>,
}

impl ScheduledJobs {
    pub(crate) fn new(
        core: Arc<Mutex<SessionCore>>,
        work_notify: Arc<crate::worker::WorkNotify>,
        user_bash: Arc<crate::user_bash::UserBash>,
        events: Arc<crate::worker::EventPump>,
        recovery: Arc<Mutex<Option<crate::journal::WorkerRecoveryJournal>>>,
    ) -> Self {
        let mut store = AgentCronJobStore::for_session_artifacts();
        // `cronStore.onHeartbeatChange` broadcasts `{ type: "heartbeats_changed" }`
        // to the clients; the supervisor re-broadcasts daemon-wide.
        let heartbeat_events = Arc::clone(&events);
        store.on_heartbeat_change(Box::new(move || {
            heartbeat_events.send(crate::worker::OutboundFrame::heartbeats_changed());
        }));
        let store = Arc::new(store);
        ScheduledJobs {
            hooks: Arc::new(QueueHooks {
                core,
                work_notify,
                user_bash,
                store: Arc::clone(&store),
                recovery,
                events,
                inbox_seam: Mutex::new(None),
            }),
            store,
            scheduler: tokio::sync::Mutex::new(None),
        }
    }

    pub(crate) fn store(&self) -> &Arc<AgentCronJobStore> {
        &self.store
    }

    /// Late-bind the worker's inbox seam (the live engine and the shared
    /// arrival batch) onto the queue hooks: heartbeat fires route into
    /// the session's durable inbox once it is set.
    pub(crate) fn set_inbox_seam(
        &self,
        engine: std::sync::Weak<crate::agent_engine::AgentSessionEngine>,
        arrivals: pa_core::session_engine::inbox::InboxArrivals,
        agent_dir: PathBuf,
    ) {
        *self
            .hooks
            .inbox_seam
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(InboxSeam {
            engine,
            arrivals,
            agent_dir,
        });
    }

    /// Bind the live session (TS `rebindCronJobsToState`): register the session's artifact
    /// partition, move its stored jobs onto the live ids, and start (or wake) the scheduler.
    pub(crate) async fn bind_session(
        &self,
        binding: SessionBinding,
        artifact_dir: Option<PathBuf>,
    ) -> anyhow::Result<()> {
        if let Some(dir) = artifact_dir {
            std::fs::create_dir_all(&dir)?;
            self.store
                .register_session_artifact(&binding.session_id, &dir);
        }
        if !binding.session_file.is_empty() {
            self.store.rebind_session_jobs(&binding)?;
        }
        let mut guard = self.scheduler.lock().await;
        if let Some(scheduler) = guard.as_ref() {
            scheduler.wake().await;
            return Ok(());
        }
        let scheduler = Arc::new(AgentCronScheduler::new(
            Arc::clone(&self.store),
            Arc::clone(&self.hooks),
        ));
        scheduler.start().await;
        *guard = Some(scheduler);
        Ok(())
    }

    /// Re-arm the timer after a catalog mutation (TS `cronScheduler.wake`).
    pub(crate) async fn wake(&self) {
        let guard = self.scheduler.lock().await;
        if let Some(scheduler) = guard.as_ref() {
            scheduler.wake().await;
        }
    }

    /// The kernel rlm heartbeat mutation hook (after every create/update/delete):
    /// without the wake, a heartbeat created after the bind never fires.
    pub(crate) fn mutation_hook(
        self: &std::sync::Arc<Self>,
    ) -> pa_core::session_engine::host_requests::RlmHeartbeatMutationHook {
        let scheduled = std::sync::Arc::clone(self);
        std::sync::Arc::new(move |mutation| {
            let scheduled = std::sync::Arc::clone(&scheduled);
            Box::pin(async move {
                if mutation.drop_queued {
                    scheduled.remove_queued_heartbeat_follow_up(&mutation.job);
                }
                scheduled.wake().await;
            })
        })
    }

    /// Drop the queued fire of a heartbeat job from the session's queue.
    pub(crate) fn remove_queued_heartbeat_follow_up(&self, job: &AgentCronJob) {
        if !is_heartbeat_cron_job(job) {
            return;
        }
        let key = format!("heartbeat:{}", job.id);
        // The inbox route's withdrawal seam: the live engine and its
        // store, when the fire routed into the durable inbox.
        let seam = self
            .hooks
            .inbox_seam
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        {
            let mut core = self
                .hooks
                .core
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            core.steering
                .retain(|item| item.queue_key.as_deref() != Some(key.as_str()));
            core.follow_up
                .retain(|item| item.queue_key.as_deref() != Some(key.as_str()));
            if let Some(seam) = &seam {
                if let Some(engine) = seam.engine.upgrade() {
                    if let Some(inbox) = engine.inbox() {
                        // The captured store is re-checked under the
                        // slot's own mutex, inside this critical section
                        // like the reminder's check: a replacement's
                        // successor rows never sweep for the retired
                        // store's job.
                        if engine
                            .withdraw_heartbeat_from_live_inbox(&inbox, &job.id)
                            .is_some_and(|withdrawn| !withdrawn.is_empty())
                        {
                            // The wake rows that promised the withdrawn
                            // fire refresh over what is left (an emptied
                            // inbox leaves no stale notice or reminder).
                            crate::worker::refresh_inbox_wake_rows_locked(
                                &mut core,
                                &seam.arrivals,
                                &inbox,
                            );
                        }
                    }
                }
            }
        }
        // Same settle as the other withdrawals: the verdict and snapshot must not keep the
        // withdrawn fire's busy=true (a revive would replay the deleted heartbeat's prompt).
        crate::worker::checkpoint_queue_recovery(
            &self.hooks.recovery,
            &self.hooks.core,
            crate::worker::QueueCheckpoint::Settle {
                operation: "queue_purged",
            },
        );
    }
}

/// The bind inputs of one live session plus the session's artifact partition:
/// `None` for in-memory sessions.
pub(crate) fn live_binding(core: &SessionCore) -> Option<(SessionBinding, Option<PathBuf>)> {
    let store = core.store.as_ref()?;
    if store.path.as_os_str().is_empty() {
        return None;
    }
    Some((
        SessionBinding {
            active_session_id: core.active_session_id.clone(),
            session_id: store.session_id().to_string(),
            session_file: store.path.to_string_lossy().to_string(),
            cwd: core.cwd.clone(),
        },
        session_artifact_dir(&store.path, store.session_id()),
    ))
}

impl Worker {
    /// Register the live session's artifact partition on the store (idempotent) so catalog reads
    /// see this session's jobs.
    fn bind_store_artifact(&self, core: &SessionCore) {
        let Some(store) = core.store.as_ref() else {
            return;
        };
        if store.path.as_os_str().is_empty() {
            return;
        }
        if let Some(dir) = session_artifact_dir(&store.path, store.session_id()) {
            self.scheduled
                .store()
                .register_session_artifact(store.session_id(), &dir);
        }
    }

    /// The killed close's cancel: the session's whole job set cancels by any of
    /// its three identities — durably, so the session's own heartbeats can
    /// never revive it.
    pub(crate) async fn cancel_session_scheduled_jobs(&self) -> anyhow::Result<()> {
        let (active_session_id, session_id, session_file) = {
            let core = self
                .core
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.bind_store_artifact(&core);
            let Some(store) = core.store.as_ref() else {
                return Ok(());
            };
            (
                core.active_session_id.clone(),
                store.session_id().to_string(),
                store.path.to_string_lossy().to_string(),
            )
        };
        let cancelled = self.scheduled.store().cancel_jobs_for_session(
            &pa_core::cron::store::CancelJobsFilter {
                active_session_id: Some(active_session_id),
                session_id: Some(session_id),
                session_file: Some(session_file),
            },
            crate::util::now_ms(),
        )?;
        for job in &cancelled {
            self.scheduled.remove_queued_heartbeat_follow_up(job);
        }
        if !cancelled.is_empty() {
            self.scheduled.wake().await;
        }
        Ok(())
    }

    /// Only a subagent's RLM heartbeat jobs cancel here (the plain cron jobs
    /// survive the replacement); a top-level session cancels nothing.
    pub(crate) async fn cancel_session_rlm_heartbeats(&self) -> anyhow::Result<()> {
        let (is_subagent, active_session_id) = {
            let core = self
                .core
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.bind_store_artifact(&core);
            (
                core.runtime_kind == "subagent",
                core.active_session_id.clone(),
            )
        };
        if !is_subagent {
            return Ok(());
        }
        let cancelled = self
            .scheduled
            .store()
            .cancel_rlm_heartbeats_for_session(&active_session_id, crate::util::now_ms())?;
        for job in &cancelled {
            self.scheduled.remove_queued_heartbeat_follow_up(job);
        }
        if !cancelled.is_empty() {
            self.scheduled.wake().await;
        }
        Ok(())
    }

    /// The saved-session delete's cancel: cancel the deleted file's whole job
    /// set by file (its partition derives from the file's stem); best-effort —
    /// the deletion never fails on a store error.
    pub(crate) fn cancel_deleted_session_jobs(&self, session_file: &std::path::Path) {
        let Some(session_id) = session_file
            .file_stem()
            .and_then(|stem| stem.to_str())
            .filter(|stem| !stem.is_empty())
        else {
            return;
        };
        let Some(dir) = session_artifact_dir(session_file, session_id) else {
            return;
        };
        if !dir
            .join(pa_core::cron::store::SESSION_SCHEDULED_JOBS_FILENAME)
            .is_file()
        {
            return;
        }
        self.scheduled
            .store()
            .register_session_artifact(session_id, &dir);
        if let Err(error) = self.scheduled.store().cancel_jobs_for_session(
            &pa_core::cron::store::CancelJobsFilter {
                active_session_id: None,
                session_id: None,
                session_file: Some(session_file.to_string_lossy().to_string()),
            },
            crate::util::now_ms(),
        ) {
            eprintln!("failed to cancel deleted session jobs: {error}");
        }
    }
}

// The scheduling protocol arms live in scheduled_jobs::arms as the same
// inherent impl Worker block.
mod arms;

// The inline unit battery lives in scheduled_jobs::tests.
#[cfg(test)]
mod tests;
