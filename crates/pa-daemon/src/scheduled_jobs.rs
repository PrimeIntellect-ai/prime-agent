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
use crate::worker::{admit_inbox_notice_locked_with_route, Lane, QueuedItem, SessionCore, Worker};

const FIRE_SETTLE_TIMEOUT_MS: u64 = 15 * 60 * 1000;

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

pub(crate) struct QueueHooks {
    core: Arc<Mutex<SessionCore>>,
    work_notify: Arc<crate::worker::WorkNotify>,
    user_bash: Arc<crate::user_bash::UserBash>,
    store: Arc<AgentCronJobStore>,
    recovery: Arc<Mutex<Option<crate::journal::WorkerRecoveryJournal>>>,
    /// The client event stream (an inbox-routed fire's queue strip refresh).
    events: Arc<crate::worker::EventPump>,
    /// The late-bound inbox seam (heartbeat fires route into the session's
    /// durable inbox once it is set; `None` keeps the direct lane).
    inbox_seam: Mutex<Option<InboxSeam>>,
}

impl QueueHooks {
    fn activity(&self) -> HeartbeatSessionActivity {
        let core = self
            .core
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        HeartbeatSessionActivity {
            is_streaming: core.busy,
            is_compacting: core.compacting,
            is_retrying: core.retry_abort_requested,
            is_bash_running: self.user_bash.is_running(),
            has_pending_session_work: !core.pending_next_turn.is_empty(),
            unfinished_action_count: core.steering.len() + core.follow_up.len(),
        }
    }
}

impl QueueHooks {
    fn persisted_target_gone(job: &AgentCronJob) -> bool {
        if job.session_file.is_empty() {
            return true;
        }
        match crate::session_store::read_session_info(Path::new(&job.session_file)) {
            None => true,
            Some(info) => info.id != job.session_id || info.state.as_deref() != Some("active"),
        }
    }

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
        if !crate::agent_inbox::inbox_enabled(&engine.cwd(), &seam.agent_dir) {
            return None;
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
            admit_inbox_notice_locked_with_route(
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
        if is_heartbeat_cron_job(job) {
            match self.route_heartbeat_fire(job) {
                Some(RoutedFire::Ran) => return Ok(None),
                Some(RoutedFire::Skipped) => return Ok(Some("skipped")),
                None => {}
            }
        }
        let (done_tx, done_rx) = oneshot::channel();
        let heartbeat = is_heartbeat_cron_job(job);
        let queue_key = heartbeat.then(|| format!("heartbeat:{}", job.id));
        let rides_steering =
            heartbeat && !matches!(job.delivery_mode, Some(DeliveryMode::FollowUp));
        {
            let mut core = self
                .core
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !core.created || core.shutdown_requested || job.status != JobStatus::Active {
                return Ok(Some("skipped"));
            }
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
                let row = pa_core::session_engine::messages::create_heartbeat_prompt_message(
                    job,
                    crate::util::now_ms(),
                );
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
                (job.prompt.clone(), None, None)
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
        }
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
            Ok(Ok(settle)) => match settle {
                crate::worker::TurnSettle::Completed | crate::worker::TurnSettle::Aborted => {
                    Ok(None)
                }
                crate::worker::TurnSettle::Withdrawn(_) => Ok(Some("skipped")),
                crate::worker::TurnSettle::Failed(error) => Err(anyhow::anyhow!(error)),
            },
            Ok(Err(_)) => Ok(None),
            Err(_) => Ok(Some("skipped")),
        }
    }
}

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

    pub(crate) async fn wake(&self) {
        let guard = self.scheduler.lock().await;
        if let Some(scheduler) = guard.as_ref() {
            scheduler.wake().await;
        }
    }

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

mod arms;

#[cfg(test)]
mod tests;
