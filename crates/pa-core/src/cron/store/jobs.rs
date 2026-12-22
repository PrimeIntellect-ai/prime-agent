//! Generic cron job operations: create/list/cancel, session binding and
//! rebinding, run result recording, and due-claim dispatch with
//! result recording and interrupted-dispatch recovery.

use uuid::Uuid;

use super::state::{
    claim_due_in_state, compare_optional_iso, normalize_optional_label,
    recover_interrupted_in_state, resolve_path, roll_next_run, settle_unrolled_schedule,
};
use super::{
    iso_from_millis, now_millis, AgentCronDispatch, AgentCronJobStore, CancelJobsFilter,
    CreateAgentCronJobInput, DispatchResultOptions, RecordRunOptions, SessionBinding,
};
use crate::cron::{
    is_due_job, next_run_at_for_schedule, parse_agent_cron_schedule, parse_iso_millis,
    AgentCronJob, JobStatus, ScheduleKind,
};

impl AgentCronJobStore {
    pub fn list(&self) -> Vec<AgentCronJob> {
        let mut jobs = self.read_jobs();
        jobs.sort_by(|left, right| {
            compare_optional_iso(left.next_run_at.as_deref(), right.next_run_at.as_deref())
        });
        jobs
    }

    /// List all stored cron jobs, failing closed on I/O errors or corrupt JSON.
    ///
    /// # Errors
    ///
    /// Returns an error when the cron jobs state cannot be read or parsed.
    pub fn try_list(&self) -> anyhow::Result<Vec<AgentCronJob>> {
        let mut jobs = self.try_read_jobs()?;
        jobs.sort_by(|left, right| {
            compare_optional_iso(left.next_run_at.as_deref(), right.next_run_at.as_deref())
        });
        Ok(jobs)
    }

    /// Create a cron job from the input schedule and prompt.
    ///
    /// # Errors
    ///
    /// Returns an error when the prompt is empty, the schedule text cannot be
    /// parsed, or the cron store cannot be read, locked, or written.
    pub fn create(&self, input: &CreateAgentCronJobInput) -> anyhow::Result<AgentCronJob> {
        let prompt = input.prompt.trim();
        if prompt.is_empty() {
            anyhow::bail!("Cron job prompt cannot be empty");
        }
        let now = input.now.unwrap_or_else(now_millis);
        let parsed = parse_agent_cron_schedule(&input.schedule_text, now)?;
        let now_iso = iso_from_millis(now);
        let job = AgentCronJob {
            id: Uuid::new_v4().to_string(),
            status: JobStatus::Active,
            source: Some(input.source.clone().unwrap_or_else(|| "cron".to_string())),
            runtime_kind: input.runtime_kind.clone(),
            delivery_mode: None,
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

    /// Bind jobs stored for a session file to a live session id on restore, or
    /// move a live session's jobs to a new file when it switches.
    ///
    /// # Errors
    ///
    /// Returns an error when the state cannot be read, locked, or written.
    pub fn rebind_session_jobs(&self, input: &SessionBinding) -> anyhow::Result<Vec<AgentCronJob>> {
        let target_session_file = resolve_path(&input.session_file);
        let mut rebound_jobs = Vec::new();
        let jobs: Vec<AgentCronJob> = self
            .try_read_jobs()?
            .into_iter()
            .map(|job| {
                if job.active_session_id != input.active_session_id
                    && resolve_path(&job.session_file) != target_session_file
                {
                    return job;
                }
                if job.active_session_id == input.active_session_id
                    && job.session_id == input.session_id
                    && resolve_path(&job.session_file) == target_session_file
                    && job.cwd == input.cwd
                {
                    return job;
                }
                let rebound = AgentCronJob {
                    active_session_id: input.active_session_id.clone(),
                    session_id: input.session_id.clone(),
                    session_file: input.session_file.clone(),
                    cwd: input.cwd.clone(),
                    ..job
                };
                rebound_jobs.push(rebound.clone());
                rebound
            })
            .collect();
        if !rebound_jobs.is_empty() {
            self.write_jobs(&jobs)?;
        }
        Ok(rebound_jobs)
    }
    /// # Errors
    ///
    /// Returns an error when the state lock or write fails.
    pub fn cancel_jobs_for_session(
        &self,
        input: &CancelJobsFilter,
        now: u64,
    ) -> anyhow::Result<Vec<AgentCronJob>> {
        let now_iso = iso_from_millis(now);
        let target_session_file = input.session_file.as_ref().map(|file| resolve_path(file));
        let mut cancelled = Vec::new();
        let jobs: Vec<AgentCronJob> = self
            .try_read_jobs()?
            .into_iter()
            .map(|job| {
                let matches = input
                    .active_session_id
                    .as_ref()
                    .is_some_and(|id| *id == job.active_session_id)
                    || input
                        .session_id
                        .as_ref()
                        .is_some_and(|id| *id == job.session_id)
                    || target_session_file
                        .as_ref()
                        .is_some_and(|file| resolve_path(&job.session_file) == *file);
                if !matches || !matches!(job.status, JobStatus::Active | JobStatus::Paused) {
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
    /// # Errors
    ///
    /// Returns an error when the state lock or write fails.
    pub fn cancel(&self, id: &str, now: u64) -> anyhow::Result<Option<AgentCronJob>> {
        let now_iso = iso_from_millis(now);
        let mut cancelled = None;
        let jobs: Vec<AgentCronJob> = self
            .try_read_jobs()?
            .into_iter()
            .map(|job| {
                if job.id != id || job.status == JobStatus::Cancelled {
                    return job;
                }
                let cancelled_job = AgentCronJob {
                    status: JobStatus::Cancelled,
                    next_run_at: None,
                    updated_at: now_iso.clone(),
                    ..job
                };
                cancelled = Some(cancelled_job.clone());
                cancelled_job
            })
            .collect();
        if cancelled.is_some() {
            self.write_jobs(&jobs)?;
        }
        Ok(cancelled)
    }

    /// Record one run: bump counters, roll `nextRunAt`, complete one-shots.
    ///
    /// # Errors
    ///
    /// Returns an error when the state cannot be read, locked, or written.
    pub fn record_run_result(
        &self,
        id: &str,
        result: &RecordRunOptions,
    ) -> anyhow::Result<Option<AgentCronJob>> {
        let now = result.now.unwrap_or_else(now_millis);
        let now_iso = iso_from_millis(now);
        let mut updated = None;
        let jobs: Vec<AgentCronJob> = self
            .try_read_jobs()?
            .into_iter()
            .map(|mut job| {
                if job.id != id {
                    return job;
                }
                if job.status != JobStatus::Active {
                    updated = Some(job.clone());
                    return job;
                }
                let next_run_at = match job.schedule.kind {
                    ScheduleKind::Cron => next_run_at_for_schedule(&job.schedule, now + 1)
                        .ok()
                        .flatten()
                        .map(iso_from_millis),
                    ScheduleKind::Interval => next_run_at_for_schedule(&job.schedule, now)
                        .ok()
                        .flatten()
                        .map(iso_from_millis),
                    ScheduleKind::Once => None,
                };
                job.status = if job.schedule.kind == ScheduleKind::Once {
                    JobStatus::Completed
                } else {
                    JobStatus::Active
                };
                job.next_run_at = next_run_at;
                job.last_run_at = Some(now_iso.clone());
                job.last_error.clone_from(&result.error);
                job.run_count += 1;
                job.updated_at.clone_from(&now_iso);
                updated = Some(job.clone());
                job
            })
            .collect();
        if updated.is_some() {
            self.write_jobs(&jobs)?;
        }
        Ok(updated)
    }

    /// Push a job's next run later, never earlier (the scheduler's consecutive-failure backoff); an
    /// already-later `nextRunAt` wins.
    ///
    /// Runs under the store's state locks: a cancel landing between the failure and this
    /// defer must stay cancelled, so the status check and the write are one atomic
    /// state mutation.
    ///
    /// # Errors
    ///
    /// Returns an error when the state lock or write fails.
    pub fn defer_next_run(&self, id: &str, until_ms: u64) -> anyhow::Result<Option<AgentCronJob>> {
        let until_iso = iso_from_millis(until_ms);
        let mut updated = None;
        self.mutate_states(|state| {
            state.jobs = state
                .jobs
                .clone()
                .into_iter()
                .map(|mut job| {
                    if job.id != id || job.status != JobStatus::Active {
                        return job;
                    }
                    if let Some(current) = job.next_run_at.as_deref().and_then(parse_iso_millis) {
                        if current >= until_ms {
                            return job;
                        }
                    }
                    job.next_run_at = Some(until_iso.clone());
                    job.updated_at = iso_from_millis(now_millis());
                    updated = Some(job.clone());
                    job
                })
                .collect();
            Vec::new()
        })?;
        Ok(updated)
    }

    pub fn due(&self, now: u64) -> Vec<AgentCronJob> {
        self.read_jobs()
            .into_iter()
            .filter(|job| is_due_job(job, now))
            .collect()
    }

    /// Atomically claim due jobs: advance their schedule and record dispatches.
    ///
    /// # Errors
    ///
    /// Returns an error when the state lock or write fails.
    pub fn claim_due(
        &self,
        due_at: u64,
        claimed_at: u64,
    ) -> anyhow::Result<Vec<AgentCronDispatch>> {
        self.mutate_states(|state| claim_due_in_state(state, due_at, claimed_at))
    }

    /// Look up an active claimed job, failing closed on I/O errors or corrupt JSON.
    ///
    /// # Errors
    ///
    /// Returns an error when the cron jobs state cannot be read or parsed.
    pub fn try_get_claimed_job(&self, id: &str) -> anyhow::Result<Option<AgentCronJob>> {
        for state in self.try_read_states()? {
            if !state
                .dispatches
                .iter()
                .any(|dispatch| dispatch.job_id == id)
            {
                continue;
            }
            return Ok(state
                .jobs
                .into_iter()
                .find(|job| job.id == id && job.status == JobStatus::Active));
        }
        Ok(None)
    }

    pub fn get_claimed_job(&self, id: &str) -> Option<AgentCronJob> {
        for state in self.read_states() {
            if !state
                .dispatches
                .iter()
                .any(|dispatch| dispatch.job_id == id)
            {
                continue;
            }
            return state
                .jobs
                .into_iter()
                .find(|job| job.id == id && job.status == JobStatus::Active);
        }
        None
    }

    /// Record the outcome of a claimed dispatch: release the claim, roll the job's next run, and
    /// complete one-shots. Returns the updated job.
    ///
    /// # Errors
    ///
    /// Returns an error when the state lock or write fails.
    pub fn record_dispatch_result(
        &self,
        dispatch_id: &str,
        result: &DispatchResultOptions,
    ) -> anyhow::Result<Option<AgentCronJob>> {
        let now = result.now.unwrap_or_else(now_millis);
        let now_iso = iso_from_millis(now);
        let mut updated = None;
        self.mutate_states(|state| {
            let Some(dispatch) = state
                .dispatches
                .iter()
                .find(|candidate| candidate.id == dispatch_id)
                .cloned()
            else {
                return Vec::new();
            };
            state
                .dispatches
                .retain(|candidate| candidate.id != dispatch_id);
            state.jobs = state
                .jobs
                .clone()
                .into_iter()
                .map(|mut job| {
                    if job.id != dispatch.job_id || job.status != JobStatus::Active {
                        return job;
                    }
                    if result.outcome == "skipped" && result.error.is_none() {
                        job.status = if job.schedule.kind == ScheduleKind::Once {
                            JobStatus::Completed
                        } else {
                            job.status
                        };
                        roll_next_run(&mut job, now);
                        job.last_skipped_at = Some(now_iso.clone());
                        job.updated_at.clone_from(&now_iso);
                    } else {
                        job.status = if job.schedule.kind == ScheduleKind::Once {
                            JobStatus::Completed
                        } else {
                            job.status
                        };
                        job.last_run_at = Some(now_iso.clone());
                        job.last_error.clone_from(&result.error);
                        job.run_count += 1;
                        job.updated_at.clone_from(&now_iso);
                        settle_unrolled_schedule(&mut job, now);
                    }
                    updated = Some(job.clone());
                    job
                })
                .collect();
            Vec::new()
        })?;
        Ok(updated)
    }

    /// # Errors
    ///
    /// Returns an error when the state lock or write fails.
    pub fn recover_interrupted_dispatches(&self, now: u64) -> anyhow::Result<Vec<AgentCronJob>> {
        let mut recovered = Vec::new();
        self.mutate_states(|state| {
            recover_interrupted_in_state(state, now, &mut recovered, None);
            Vec::new()
        })?;
        Ok(recovered)
    }

    /// # Errors
    ///
    /// Returns an error when the state lock or write fails.
    pub fn recover_interrupted_dispatches_by_id(
        &self,
        dispatch_ids: &[String],
        now: u64,
    ) -> anyhow::Result<Vec<AgentCronJob>> {
        let mut recovered = Vec::new();
        let dispatch_ids: std::collections::HashSet<String> =
            dispatch_ids.iter().cloned().collect();
        self.mutate_states(|state| {
            recover_interrupted_in_state(state, now, &mut recovered, Some(&dispatch_ids));
            Vec::new()
        })?;
        Ok(recovered)
    }

    pub fn get_due_job(&self, id: &str, now: u64) -> Option<AgentCronJob> {
        self.read_jobs()
            .into_iter()
            .find(|job| job.id == id && is_due_job(job, now))
    }

    /// Earliest scheduled run timestamp across all active cron jobs.
    ///
    /// # Errors
    /// Returns an error if any cron job store file cannot be read or parsed.
    pub fn try_next_active_run_at(&self) -> anyhow::Result<Option<u64>> {
        Ok(self
            .try_read_jobs()?
            .iter()
            .filter(|job| job.status == JobStatus::Active)
            .filter_map(|job| job.next_run_at.as_deref().and_then(parse_iso_millis))
            .min())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cron::store::input;

    #[test]
    fn create_list_and_cancel() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = AgentCronJobStore::new(dir.path().join("jobs.json"));
        let now = 1_700_000_000_000;
        let job = store
            .create(&input("check the build", "every 10m", now))
            .unwrap();
        assert_eq!(job.status, JobStatus::Active);
        assert_eq!(job.source.as_deref(), Some("cron"));
        assert_eq!(job.schedule.kind, ScheduleKind::Interval);
        assert_eq!(store.list().len(), 1);
        let due = store.due(now + 600_000);
        assert!(due.iter().any(|found| found.id == job.id));
        let cancelled = store.cancel(&job.id, now + 1).unwrap().unwrap();
        assert_eq!(cancelled.status, JobStatus::Cancelled);
        assert_eq!(store.list()[0].status, JobStatus::Cancelled);
        assert!(store.create(&input("  ", "every 10m", now)).is_err());
    }

    #[test]
    fn cancel_does_not_ack_when_state_lock_is_held() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("jobs.json");
        let store = AgentCronJobStore::new(path.clone());
        let now = 1_700_000_000_000;
        let job = store.create(&input("tick", "every 10m", now)).unwrap();
        let before = std::fs::read(&path).unwrap();
        let held =
            crate::platform::lock_dir::LockDir::acquire(&path, std::time::Duration::from_secs(30))
                .unwrap();
        assert!(store.cancel(&job.id, now + 1).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), before);
        drop(held);
        assert_eq!(store.list(), vec![job]);
    }

    #[test]
    fn claim_dispatch_and_result_recording() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = AgentCronJobStore::new(dir.path().join("jobs.json"));
        let now = 1_700_000_000_000;
        let job = store.create(&input("tick", "every 10m", now)).unwrap();
        assert!(store.claim_due(now, now).unwrap().is_empty());
        let dispatches = store.claim_due(now + 600_000, now + 600_000).unwrap();
        assert_eq!(dispatches.len(), 1);
        assert_eq!(dispatches[0].job.id, job.id);
        assert_eq!(
            dispatches[0].job.next_run_at.as_deref(),
            Some(iso_from_millis(now + 1_200_000).as_str())
        );
        assert!(store.get_claimed_job(&job.id).is_some());
        let updated = store
            .record_dispatch_result(
                &dispatches[0].id,
                &DispatchResultOptions {
                    now: Some(now + 600_001),
                    outcome: "ran",
                    error: None,
                },
            )
            .unwrap()
            .unwrap();
        assert_eq!(updated.run_count, 1);
        assert!(store.get_claimed_job(&job.id).is_none());
        let second = store.claim_due(now + 1_200_000, now + 1_200_000).unwrap();
        assert_eq!(second.len(), 1);
        let recovered = store
            .recover_interrupted_dispatches(now + 1_300_000)
            .unwrap();
        assert_eq!(recovered.len(), 1);
        assert_eq!(
            recovered[0].last_error.as_deref(),
            Some("Interrupted before scheduled operation completion")
        );
    }

    #[test]
    fn run_and_skip_results_roll_schedules() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = AgentCronJobStore::new(dir.path().join("jobs.json"));
        let now = 1_700_000_000_000;
        let job = store.create(&input("tick", "every 10m", now)).unwrap();
        let updated = store
            .record_run_result(
                &job.id,
                &RecordRunOptions {
                    now: Some(now),
                    error: None,
                },
            )
            .unwrap()
            .unwrap();
        assert_eq!(updated.run_count, 1);
        assert_eq!(
            updated.last_run_at.as_deref(),
            Some(iso_from_millis(now).as_str())
        );
        let mut once_input = input("one and done", "in 10m", now);
        once_input.session_id = "session-once".to_string();
        let once = store.create(&once_input).unwrap();
        let once_done = store
            .record_run_result(
                &once.id,
                &RecordRunOptions {
                    now: Some(now),
                    error: None,
                },
            )
            .unwrap()
            .unwrap();
        assert_eq!(once_done.status, JobStatus::Completed);
        let dispatches = store.claim_due(now + 600_000, now + 600_000).unwrap();
        assert_eq!(dispatches.len(), 1);
        let skipped = store
            .record_dispatch_result(
                &dispatches[0].id,
                &DispatchResultOptions {
                    now: Some(now + 600_000),
                    outcome: "skipped",
                    error: None,
                },
            )
            .unwrap()
            .unwrap();
        assert_eq!(
            skipped.last_skipped_at.as_deref(),
            Some(iso_from_millis(now + 600_000).as_str())
        );
        assert_eq!(skipped.run_count, 1, "a skip is not a run");
    }

    /// `0 0 29 2 *` has no run within a year after a leap day: the leap-day run still dispatches,
    /// then the job pauses with the schedule error instead of staying Active and never due.
    #[test]
    fn a_schedule_without_a_next_run_pauses_after_its_last_run() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = AgentCronJobStore::new(dir.path().join("jobs.json"));
        let jan_1_2028 = 1_830_297_600_000;
        let feb_29_2028 = 1_835_395_200_000;
        let job = store
            .create(&input("leap day", "0 0 29 2 *", jan_1_2028))
            .unwrap();
        assert_eq!(
            job.next_run_at.as_deref(),
            Some(iso_from_millis(feb_29_2028).as_str())
        );
        let dispatches = store.claim_due(feb_29_2028, feb_29_2028).unwrap();
        assert_eq!(dispatches.len(), 1);
        assert!(
            store.try_get_claimed_job(&job.id).unwrap().is_some(),
            "the leap-day run itself still runs"
        );
        let settled = store
            .record_dispatch_result(
                &dispatches[0].id,
                &DispatchResultOptions {
                    now: Some(feb_29_2028 + 1_000),
                    outcome: "ran",
                    error: None,
                },
            )
            .unwrap()
            .unwrap();
        assert_eq!(settled.run_count, 1);
        assert_eq!(settled.status, JobStatus::Paused);
        assert_eq!(settled.next_run_at, None);
        assert!(settled
            .last_error
            .as_deref()
            .is_some_and(|error| error.contains("did not match within one year")));
    }

    /// An interrupted leap-day dispatch settles the same way on recovery.
    #[test]
    fn recovering_an_unrollable_dispatch_pauses_the_job() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = AgentCronJobStore::new(dir.path().join("jobs.json"));
        let jan_1_2028 = 1_830_297_600_000;
        let feb_29_2028 = 1_835_395_200_000;
        store
            .create(&input("leap day", "0 0 29 2 *", jan_1_2028))
            .unwrap();
        assert_eq!(store.claim_due(feb_29_2028, feb_29_2028).unwrap().len(), 1);
        let recovered = store
            .recover_interrupted_dispatches(feb_29_2028 + 1_000)
            .unwrap();
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].status, JobStatus::Paused);
        assert!(recovered[0]
            .last_error
            .as_deref()
            .is_some_and(|error| error.contains("did not match within one year")));
    }

    #[test]
    fn claim_due_skips_while_the_state_lock_is_held() {
        let dir = tempfile::tempdir().unwrap();
        let store = AgentCronJobStore::new(dir.path().join("jobs.json"));
        let now = 1_700_000_000_000;
        let job = store.create(&input("tick", "every 10m", now)).unwrap();
        let path = store.require_file_path();
        let before = std::fs::read(&path).unwrap();
        {
            let _held = crate::platform::lock_dir::LockDir::acquire(
                &path,
                std::time::Duration::from_secs(30),
            )
            .unwrap();
            assert!(store.claim_due(now + 600_000, now + 600_000).is_err());
            assert_eq!(std::fs::read(&path).unwrap(), before);
        }
        let dispatches = store.claim_due(now + 600_000, now + 600_000).unwrap();
        assert_eq!(dispatches.len(), 1);
        assert_eq!(dispatches[0].job.id, job.id);
    }

    #[test]
    fn defer_next_run_pushes_only_later() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = AgentCronJobStore::new(dir.path().join("jobs.json"));
        let now = 1_700_000_000_000;
        let job = store.create(&input("tick", "every 10m", now)).unwrap();
        let scheduled_next = now + 600_000;
        assert!(store
            .defer_next_run(&job.id, now + 60_000)
            .unwrap()
            .is_none());
        let current = store.list().pop().expect("job kept");
        assert_eq!(
            crate::cron::parse_iso_millis(current.next_run_at.as_deref().unwrap()),
            Some(scheduled_next)
        );
        let deferred = now + 900_000;
        let updated = store
            .defer_next_run(&job.id, deferred)
            .unwrap()
            .expect("deferred");
        assert_eq!(
            crate::cron::parse_iso_millis(updated.next_run_at.as_deref().unwrap()),
            Some(deferred)
        );
        assert!(store
            .defer_next_run(&job.id, now + 120_000)
            .unwrap()
            .is_none());
        let current = store.list().pop().expect("job kept");
        assert_eq!(
            crate::cron::parse_iso_millis(current.next_run_at.as_deref().unwrap()),
            Some(deferred)
        );
        // Cancelled jobs are never deferred. Fresh clock: the jobs file merges on
        // `updatedAt` freshness, so a stale stamp would lose the cancel.
        store.cancel(&job.id, now_millis()).unwrap();
        assert!(store
            .defer_next_run(&job.id, now + 2_000_000)
            .unwrap()
            .is_none());
    }

    #[test]
    fn corrupt_store_fails_closed_without_clobbering_or_reporting_absent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("jobs.json");
        let store = AgentCronJobStore::new(path.clone());
        let now = 1_700_000_000_000;
        let corrupt = b"{not valid json";
        std::fs::write(&path, corrupt).unwrap();

        assert!(store.try_list().is_err());
        assert!(store.try_get_claimed_job("job-1").is_err());
        assert!(
            store.create(&input("tick", "every 10m", now)).is_err(),
            "create must fail closed on corrupt store"
        );
        assert_eq!(
            std::fs::read(&path).unwrap(),
            corrupt,
            "create must not overwrite corrupt store"
        );
        assert!(
            store.cancel("job-1", now).is_err(),
            "cancel must fail closed instead of reporting job absent"
        );
        assert!(
            store
                .cancel_jobs_for_session(
                    &CancelJobsFilter {
                        session_id: Some("session-1".to_string()),
                        ..Default::default()
                    },
                    now,
                )
                .is_err(),
            "cancel_jobs_for_session must fail closed"
        );
        assert!(
            store
                .rebind_session_jobs(&SessionBinding {
                    active_session_id: "live-2".to_string(),
                    session_id: "session-1".to_string(),
                    session_file: "/w/session.jsonl".to_string(),
                    cwd: "/w".to_string(),
                })
                .is_err(),
            "rebind_session_jobs must fail closed"
        );
        assert!(store.claim_due(now, now).is_err());
        assert!(store.recover_interrupted_dispatches(now).is_err());
        assert!(store
            .record_run_result("job-1", &RecordRunOptions::default())
            .is_err());
        assert!(store.defer_next_run("job-1", now + 60_000).is_err());
        assert!(store
            .record_dispatch_result(
                "dispatch-1",
                &DispatchResultOptions {
                    now: Some(now),
                    outcome: "ran",
                    error: None,
                },
            )
            .is_err());
        assert_eq!(
            std::fs::read(&path).unwrap(),
            corrupt,
            "corrupt file must remain untouched across all mutating operations"
        );
    }

    #[test]
    fn unreadable_store_path_fails_closed_on_mutations() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("jobs.json");
        std::fs::create_dir(&path).unwrap();
        let store = AgentCronJobStore::new(path);
        let now = 1_700_000_000_000;

        assert!(store.try_list().is_err());
        assert!(store.try_get_claimed_job("job-1").is_err());
        assert!(store.create(&input("tick", "every 10m", now)).is_err());
        assert!(store.cancel("job-1", now).is_err());
        assert!(store.claim_due(now, now).is_err());
        assert!(store.recover_interrupted_dispatches(now).is_err());
    }

    #[test]
    fn corrupt_single_job_entry_is_not_silently_dropped_on_write() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("jobs.json");
        let store = AgentCronJobStore::new(path.clone());
        let now = 1_700_000_000_000;
        let payload = br#"{"jobs":[{"id":"broken-only-id"}],"dispatches":[]}"#;
        std::fs::write(&path, payload).unwrap();

        assert!(store.try_list().is_err());
        assert!(store.create(&input("tick", "every 10m", now)).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), payload);
    }
}
