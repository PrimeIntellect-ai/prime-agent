//! RLM heartbeat operations: the agent-owned heartbeat jobs created and
//! managed through the rlm-heartbeat kernel skill (list/create/update/delete
//! plus session-teardown cancellation).

use uuid::Uuid;

use super::state::{compare_optional_iso, normalize_optional_label};
use super::{
    iso_from_millis, now_millis, AgentCronJobStore, CreateAgentCronJobInput,
    RlmHeartbeatStatusUpdate, RlmHeartbeatUpdate,
};
use crate::cron::{
    next_run_at_for_schedule, parse_agent_cron_schedule, AgentCronJob, JobStatus, ScheduleKind,
    DEFAULT_HEARTBEAT_DELIVERY_MODE,
};

impl AgentCronJobStore {
    /// List RLM heartbeat jobs for a session, failing closed on I/O or JSON errors.
    ///
    /// # Errors
    ///
    /// Returns an error when the cron jobs state cannot be read or parsed.
    pub fn try_list_rlm_heartbeats(
        &self,
        active_session_id: &str,
        include_inactive: bool,
    ) -> anyhow::Result<Vec<AgentCronJob>> {
        let mut jobs: Vec<AgentCronJob> = self
            .try_read_jobs()?
            .into_iter()
            .filter(|job| {
                if job.active_session_id != active_session_id
                    || job.source.as_deref() != Some("rlm_heartbeat")
                {
                    return false;
                }
                if include_inactive {
                    return true;
                }
                matches!(job.status, JobStatus::Active | JobStatus::Paused)
            })
            .collect();
        jobs.sort_by(|left, right| {
            compare_optional_iso(left.next_run_at.as_deref(), right.next_run_at.as_deref())
        });
        Ok(jobs)
    }

    /// Create an RLM heartbeat job for a session.
    ///
    /// # Errors
    ///
    /// Returns an error when the schedule is invalid or not recurring.
    pub fn create_rlm_heartbeat(
        &self,
        input: &CreateAgentCronJobInput,
    ) -> anyhow::Result<AgentCronJob> {
        let now = input.now.unwrap_or_else(now_millis);
        let parsed = parse_agent_cron_schedule(&input.schedule_text, now)?;
        if parsed.0.kind == ScheduleKind::Once {
            anyhow::bail!("RLM heartbeat schedule must be recurring");
        }
        let prompt = input.prompt.trim();
        if prompt.is_empty() {
            anyhow::bail!("RLM heartbeat instruction cannot be empty");
        }
        let now_iso = iso_from_millis(now);
        let job = AgentCronJob {
            id: Uuid::new_v4().to_string(),
            status: JobStatus::Active,
            source: Some("rlm_heartbeat".to_string()),
            runtime_kind: input.runtime_kind.clone(),
            delivery_mode: Some(
                input
                    .delivery_mode
                    .unwrap_or(DEFAULT_HEARTBEAT_DELIVERY_MODE),
            ),
            active_session_id: input.active_session_id.clone(),
            session_id: input.session_id.clone(),
            session_file: input.session_file.clone(),
            cwd: input.cwd.clone(),
            label: normalize_optional_label(input.label.as_deref()),
            prompt: prompt.to_string(),
            schedule: parsed.0,
            created_at: now_iso.clone(),
            updated_at: now_iso,
            next_run_at: Some(iso_from_millis(parsed.1)),
            last_run_at: None,
            last_skipped_at: None,
            last_error: None,
            run_count: 0,
        };
        let mut jobs = self.try_read_jobs()?;
        jobs.push(job.clone());
        self.write_jobs(&jobs)?;
        Ok(job)
    }

    /// Applyupdates to an RLM heartbeat job. `Ok(None)` when no matching job exists.
    ///
    /// # Errors
    ///
    /// Returns an error when a matching job exists but the update was rejected.
    #[allow(clippy::too_many_arguments)]
    pub fn update_rlm_heartbeat(
        &self,
        active_session_id: &str,
        id: &str,
        update: &RlmHeartbeatUpdate,
    ) -> anyhow::Result<Option<AgentCronJob>> {
        let now = update.now.unwrap_or_else(now_millis);
        let now_iso = iso_from_millis(now);
        let mut updated: Option<AgentCronJob> = None;
        let mut matched = false;
        let mut resume_error: Option<anyhow::Error> = None;
        let jobs: Vec<AgentCronJob> = self
            .try_read_jobs()?
            .into_iter()
            .map(|job| {
                if job.id != id
                    || job.active_session_id != active_session_id
                    || job.source.as_deref() != Some("rlm_heartbeat")
                {
                    return job;
                }
                matched = true;
                if matches!(job.status, JobStatus::Cancelled | JobStatus::Completed) {
                    return job;
                }
                let mut next = job.clone();
                if let Some(label) = &update.label {
                    next.label = normalize_optional_label(Some(label));
                }
                if let Some(delivery_mode) = &update.delivery_mode {
                    next.delivery_mode = Some(*delivery_mode);
                }
                if let Some(prompt) = &update.prompt {
                    let prompt = prompt.trim();
                    if prompt.is_empty() {
                        return job; // caller surfaces the error via !updated
                    }
                    next.prompt = prompt.to_string();
                }
                if let Some(schedule_text) = &update.schedule_text {
                    match parse_agent_cron_schedule(schedule_text, now) {
                        Ok(parsed) if parsed.0.kind != ScheduleKind::Once => {
                            next.schedule = parsed.0;
                            next.next_run_at = if next.status == JobStatus::Paused {
                                None
                            } else {
                                Some(iso_from_millis(parsed.1))
                            };
                        }
                        _ => return job,
                    }
                }
                match update.status {
                    Some(RlmHeartbeatStatusUpdate::Pause) => {
                        next.status = JobStatus::Paused;
                        next.next_run_at = None;
                    }
                    Some(RlmHeartbeatStatusUpdate::Resume) => {
                        match next_run_at_for_schedule(&next.schedule, now) {
                            Ok(next_run_at) => {
                                next.status = JobStatus::Active;
                                next.next_run_at = next_run_at.map(iso_from_millis);
                            }
                            Err(error) => {
                                resume_error = Some(error);
                                return job;
                            }
                        }
                    }
                    None => {}
                }
                next.updated_at.clone_from(&now_iso);
                updated = Some(next.clone());
                next
            })
            .collect();
        if let Some(error) = resume_error {
            return Err(error);
        }
        if matched {
            if let Some(updated_job) = &updated {
                self.write_jobs(&jobs)?;
                return Ok(Some(updated_job.clone()));
            }
            anyhow::bail!(
                "RLM heartbeat update rejected (empty instruction or non-recurring schedule)"
            );
        }
        Ok(None)
    }

    /// # Errors
    ///
    /// Returns an error when the state lock or write fails.
    pub fn delete_rlm_heartbeat(
        &self,
        active_session_id: &str,
        id: &str,
        now: u64,
    ) -> anyhow::Result<Option<AgentCronJob>> {
        let now_iso = iso_from_millis(now);
        let mut deleted = None;
        let jobs: Vec<AgentCronJob> = self
            .try_read_jobs()?
            .into_iter()
            .map(|job| {
                if job.id != id
                    || job.active_session_id != active_session_id
                    || job.source.as_deref() != Some("rlm_heartbeat")
                {
                    return job;
                }
                let cancelled = AgentCronJob {
                    status: JobStatus::Cancelled,
                    next_run_at: None,
                    updated_at: now_iso.clone(),
                    ..job
                };
                deleted = Some(cancelled.clone());
                cancelled
            })
            .collect();
        if deleted.is_some() {
            self.write_jobs(&jobs)?;
        }
        Ok(deleted)
    }

    /// # Errors
    ///
    /// Returns an error when the state lock or write fails.
    pub fn cancel_rlm_heartbeats_for_session(
        &self,
        active_session_id: &str,
        now: u64,
    ) -> anyhow::Result<Vec<AgentCronJob>> {
        let now_iso = iso_from_millis(now);
        let mut cancelled = Vec::new();
        let jobs: Vec<AgentCronJob> = self
            .try_read_jobs()?
            .into_iter()
            .map(|job| {
                if job.active_session_id != active_session_id
                    || job.source.as_deref() != Some("rlm_heartbeat")
                    || !matches!(job.status, JobStatus::Active | JobStatus::Paused)
                {
                    return job;
                }
                let cancelled_job = AgentCronJob {
                    status: JobStatus::Cancelled,
                    next_run_at: None,
                    updated_at: now_iso.clone(),
                    ..job
                };
                cancelled.push(cancelled_job.clone());
                cancelled_job
            })
            .collect();
        if !cancelled.is_empty() {
            self.write_jobs(&jobs)?;
        }
        Ok(cancelled)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cron::store::input;

    #[test]
    fn rlm_heartbeat_management() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = AgentCronJobStore::new(dir.path().join("jobs.json"));
        let now = 1_700_000_000_000;
        let mut rlm_input = input("watch pods", "every 10m", now);
        rlm_input.source = Some("rlm_heartbeat".to_string());
        let rlm = store.create_rlm_heartbeat(&rlm_input).unwrap();
        assert_eq!(
            store
                .try_list_rlm_heartbeats("live-1", false)
                .unwrap()
                .len(),
            1
        );
        let paused = store
            .update_rlm_heartbeat(
                "live-1",
                &rlm.id,
                &RlmHeartbeatUpdate {
                    status: Some(RlmHeartbeatStatusUpdate::Pause),
                    now: Some(now + 1),
                    ..Default::default()
                },
            )
            .unwrap()
            .unwrap();
        assert_eq!(paused.status, JobStatus::Paused);
        let resumed = store
            .update_rlm_heartbeat(
                "live-1",
                &rlm.id,
                &RlmHeartbeatUpdate {
                    status: Some(RlmHeartbeatStatusUpdate::Resume),
                    now: Some(now + 2),
                    ..Default::default()
                },
            )
            .unwrap()
            .unwrap();
        assert_eq!(resumed.status, JobStatus::Active);
        let deleted = store
            .delete_rlm_heartbeat("live-1", &rlm.id, now + 3)
            .unwrap()
            .unwrap();
        assert_eq!(deleted.status, JobStatus::Cancelled);
        let second = store.create_rlm_heartbeat(&rlm_input).unwrap();
        let cancelled = store
            .cancel_rlm_heartbeats_for_session("live-1", now + 4)
            .unwrap();
        assert_eq!(cancelled.len(), 1);
        assert_eq!(second.status, JobStatus::Active);
        assert_eq!(cancelled[0].status, JobStatus::Cancelled);
    }

    /// Resuming a heartbeat whose schedule has no run within a year fails like `/heartbeat` resume
    /// instead of reactivating it with no next run.
    #[test]
    fn resume_without_a_next_run_is_rejected() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = AgentCronJobStore::new(dir.path().join("jobs.json"));
        let jan_1_2028 = 1_830_297_600_000;
        let mar_1_2028 = 1_835_481_600_000;
        let mut rlm_input = input("leap day", "0 0 29 2 *", jan_1_2028);
        rlm_input.source = Some("rlm_heartbeat".to_string());
        let job = store.create_rlm_heartbeat(&rlm_input).unwrap();
        let update = |status, now| RlmHeartbeatUpdate {
            status: Some(status),
            now: Some(now),
            ..Default::default()
        };
        store
            .update_rlm_heartbeat(
                "live-1",
                &job.id,
                &update(RlmHeartbeatStatusUpdate::Pause, jan_1_2028 + 1),
            )
            .unwrap();
        let error = store
            .update_rlm_heartbeat(
                "live-1",
                &job.id,
                &update(RlmHeartbeatStatusUpdate::Resume, mar_1_2028),
            )
            .unwrap_err();
        assert!(error.to_string().contains("did not match within one year"));
        let stored = store.try_list_rlm_heartbeats("live-1", true).unwrap();
        assert_eq!(stored[0].status, JobStatus::Paused);
    }

    /// A fire rolls `nextRunAt` (claim) and bumps the run count (record): both are catalog
    /// changes, so the listeners that push `heartbeats_changed` to clients hear each one.
    #[test]
    fn a_fire_notifies_the_heartbeat_change_listeners() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let dir = tempfile::TempDir::new().unwrap();
        let mut store = AgentCronJobStore::new(dir.path().join("jobs.json"));
        let changes = std::sync::Arc::new(AtomicUsize::new(0));
        let counter = std::sync::Arc::clone(&changes);
        store.on_heartbeat_change(Box::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        }));
        let now = 1_700_000_000_000;
        let mut rlm_input = input("watch pods", "every 2m", now);
        rlm_input.source = Some("rlm_heartbeat".to_string());
        let job = store.create_rlm_heartbeat(&rlm_input).unwrap();
        let after_create = changes.load(Ordering::SeqCst);
        let due = crate::cron::parse_iso_millis(job.next_run_at.as_deref().unwrap()).unwrap();
        assert_eq!(store.claim_due(due, due).unwrap().len(), 1);
        assert_eq!(changes.load(Ordering::SeqCst), after_create + 1);
        let options = crate::cron::store::RecordRunOptions {
            now: Some(due + 1_000),
            error: None,
        };
        store.record_run_result(&job.id, &options).unwrap();
        assert_eq!(changes.load(Ordering::SeqCst), after_create + 2);
    }

    #[test]
    fn corrupt_store_fails_closed_on_rlm_heartbeat_operations() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("jobs.json");
        let store = AgentCronJobStore::new(path.clone());
        let now = 1_700_000_000_000;
        let corrupt = b"{corrupt rlm heartbeat state";
        std::fs::write(&path, corrupt).unwrap();

        assert!(store.try_list_rlm_heartbeats("live-1", false).is_err());
        assert!(store
            .create_rlm_heartbeat(&input("watch pods", "every 5m", now))
            .is_err());
        assert!(store
            .update_rlm_heartbeat(
                "live-1",
                "hb-1",
                &RlmHeartbeatUpdate {
                    status: Some(RlmHeartbeatStatusUpdate::Pause),
                    now: Some(now),
                    ..Default::default()
                },
            )
            .is_err());
        assert!(store.delete_rlm_heartbeat("live-1", "hb-1", now).is_err());
        assert!(store
            .cancel_rlm_heartbeats_for_session("live-1", now)
            .is_err());
        assert_eq!(std::fs::read(&path).unwrap(), corrupt);
    }
}
