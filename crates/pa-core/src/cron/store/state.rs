//! State save/load for the cron job store: cross-process file locking
//! (lockfile with stale takeover), state read/write/merge helpers, and the
//! in-state due-claim / interrupted-dispatch recovery transitions.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use uuid::Uuid;

use super::{
    iso_from_millis, AgentCronDispatch, AgentCronDispatchRecord, AgentCronJob, AgentCronJobStore,
    CronJobsState,
};
use crate::cron::{
    is_due_job, next_run_at_for_schedule, parse_iso_millis, JobStatus, ScheduleKind,
};

const LOCK_STALE_MS: u64 = 30_000;

impl AgentCronJobStore {
    pub(crate) fn try_read_jobs(&self) -> anyhow::Result<Vec<AgentCronJob>> {
        Ok(self
            .try_read_states()?
            .into_iter()
            .flat_map(|state| state.jobs)
            .collect())
    }

    pub(crate) fn try_read_states(&self) -> anyhow::Result<Vec<CronJobsState>> {
        if self.session_artifact_mode {
            let paths: Vec<PathBuf> = self
                .session_artifact_files
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .values()
                .cloned()
                .collect();
            return paths.iter().map(|path| try_read_jobs_state(path)).collect();
        }
        Ok(vec![try_read_jobs_state(&self.require_file_path())?])
    }

    pub(crate) fn read_jobs(&self) -> Vec<AgentCronJob> {
        self.read_states()
            .into_iter()
            .flat_map(|state| state.jobs)
            .collect()
    }

    pub(crate) fn read_states(&self) -> Vec<CronJobsState> {
        if self.session_artifact_mode {
            let paths: Vec<PathBuf> = self
                .session_artifact_files
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .values()
                .cloned()
                .collect();
            return paths.iter().map(|path| read_jobs_state(path)).collect();
        }
        vec![read_jobs_state(&self.require_file_path())]
    }

    pub(crate) fn mutate_states(
        &self,
        mut mutator: impl FnMut(&mut CronJobsState) -> Vec<AgentCronDispatch>,
    ) -> anyhow::Result<Vec<AgentCronDispatch>> {
        let paths: Vec<PathBuf> = if self.session_artifact_mode {
            self.session_artifact_files
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .values()
                .cloned()
                .collect()
        } else {
            vec![self.require_file_path()]
        };
        let mut jobs_changed = false;
        let mut heartbeat_changed = false;
        let dispatches = with_state_locks(&paths, || {
            let mut states: Vec<(&PathBuf, CronJobsState, String)> =
                Vec::with_capacity(paths.len());
            for path in &paths {
                let state = try_read_jobs_state(path)?;
                let before = serde_json::to_string(&state)?;
                states.push((path, state, before));
            }
            let previous_jobs: Vec<AgentCronJob> = states
                .iter()
                .flat_map(|(_, state, _)| state.jobs.iter().cloned())
                .collect();
            let previous_heartbeats = Self::heartbeat_catalog_signature(&previous_jobs);
            let mut changed = false;
            let mut dispatches = Vec::new();
            for (path, state, before) in &mut states {
                dispatches.extend(mutator(state));
                if serde_json::to_string(&*state)? != *before {
                    write_jobs_state(path, state)?;
                    changed = true;
                }
            }
            if changed {
                jobs_changed = true;
                let next_jobs: Vec<AgentCronJob> = states
                    .iter()
                    .flat_map(|(_, state, _)| state.jobs.iter().cloned())
                    .collect();
                heartbeat_changed =
                    Self::heartbeat_catalog_signature(&next_jobs) != previous_heartbeats;
            }
            Ok::<_, anyhow::Error>(dispatches)
        })
        .ok_or_else(|| anyhow::anyhow!("cron jobs state lock not acquired; skipped"))??;
        if jobs_changed {
            self.notify_jobs_change();
        }
        if heartbeat_changed {
            self.notify_heartbeat_change();
        }
        Ok(dispatches)
    }

    pub(crate) fn write_jobs(&self, jobs: &[AgentCronJob]) -> anyhow::Result<()> {
        let before = self.try_read_jobs()?;
        let previous_jobs = Self::jobs_catalog_signature(&before);
        let previous_heartbeats = Self::heartbeat_catalog_signature(&before);
        if self.session_artifact_mode {
            self.write_jobs_session_artifacts(jobs)?;
        } else {
            let path = self.require_file_path();
            with_state_locks(std::slice::from_ref(&path), || {
                write_jobs_file(&path, jobs, true)
            })
            .ok_or_else(|| anyhow::anyhow!("cron jobs state lock not acquired; skipped"))??;
        }
        let after = self.try_read_jobs()?;
        if Self::jobs_catalog_signature(&after) != previous_jobs {
            self.notify_jobs_change();
        }
        if Self::heartbeat_catalog_signature(&after) != previous_heartbeats {
            self.notify_heartbeat_change();
        }
        Ok(())
    }

    pub(crate) fn require_file_path(&self) -> PathBuf {
        self.file_path
            .clone()
            .expect("Cron job store requires a file path")
    }
}

pub(crate) fn resolve_path(path: &str) -> String {
    let clean = std::path::Path::new(path);
    let mut components: Vec<std::ffi::OsString> = Vec::new();
    for component in clean.components() {
        use std::path::Component;
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                components.pop();
            }
            other => components.push(other.as_os_str().to_os_string()),
        }
    }
    let mut resolved = PathBuf::from("/");
    for component in components {
        resolved.push(component);
    }
    resolved.to_string_lossy().to_string()
}

pub(crate) fn compare_optional_iso(left: Option<&str>, right: Option<&str>) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    match (left, right) {
        (left, right) if left == right => Ordering::Equal,
        (None, _) => Ordering::Greater,
        (_, None) => Ordering::Less,
        (Some(left), Some(right)) => parse_iso_millis(left)
            .unwrap_or(0)
            .cmp(&parse_iso_millis(right).unwrap_or(0)),
    }
}

pub(crate) fn normalize_optional_label(label: Option<&str>) -> Option<String> {
    let trimmed = label.map(str::trim).filter(|label| !label.is_empty());
    trimmed.map(std::string::ToString::to_string)
}

pub(crate) fn merge_fresh_jobs(
    current_jobs: Vec<AgentCronJob>,
    next_jobs: Vec<AgentCronJob>,
) -> Vec<AgentCronJob> {
    let mut merged: HashMap<String, AgentCronJob> = HashMap::new();
    for job in current_jobs {
        merged.insert(job.id.clone(), job);
    }
    for job in next_jobs {
        let is_fresh = merged
            .get(&job.id)
            .is_none_or(|current| is_at_least_as_fresh(&job, current));
        if is_fresh {
            merged.insert(job.id.clone(), job);
        }
    }
    merged.into_values().collect()
}

fn is_at_least_as_fresh(candidate: &AgentCronJob, current: &AgentCronJob) -> bool {
    let Some(current_time) = parse_iso_millis(&current.updated_at) else {
        return true;
    };
    let Some(candidate_time) = parse_iso_millis(&candidate.updated_at) else {
        return false;
    };
    candidate_time >= current_time
}

/// Roll a job's next run from `after`. A schedule with no next run in the scan window (a Feb 29
/// cron after its leap day) pauses the job with the error instead of leaving it Active and never
/// due.
pub(crate) fn roll_next_run(job: &mut AgentCronJob, after: u64) {
    match next_run_at_for_schedule(&job.schedule, after) {
        Ok(next) => job.next_run_at = next.map(iso_from_millis),
        Err(error) => {
            job.status = JobStatus::Paused;
            job.next_run_at = None;
            job.last_error = Some(error.to_string());
        }
    }
}

/// A recurring job whose claim could not roll its schedule is Active with no next run; settling
/// its dispatch rolls again so the schedule error pauses it.
pub(crate) fn settle_unrolled_schedule(job: &mut AgentCronJob, now: u64) {
    if job.status == JobStatus::Active && job.next_run_at.is_none() {
        roll_next_run(job, now);
    }
}

pub(crate) fn claim_due_in_state(
    state: &mut CronJobsState,
    due_at: u64,
    claimed_at: u64,
) -> Vec<AgentCronDispatch> {
    let claimed_iso = iso_from_millis(claimed_at);
    let claimed_job_ids: std::collections::HashSet<String> = state
        .dispatches
        .iter()
        .map(|dispatch| dispatch.job_id.clone())
        .collect();
    let mut dispatches = Vec::new();
    let jobs = std::mem::take(&mut state.jobs);
    let mut new_jobs = Vec::with_capacity(jobs.len());
    for mut job in jobs {
        if !is_due_job(&job, due_at) {
            new_jobs.push(job);
            continue;
        }
        let scheduled_for = job.next_run_at.clone().unwrap_or_default();
        // A schedule error keeps the job Active so this due run still dispatches; settling the
        // dispatch (`settle_unrolled_schedule`) pauses it with the error.
        job.next_run_at = next_run_at_for_schedule(&job.schedule, claimed_at)
            .ok()
            .flatten()
            .map(iso_from_millis);
        job.updated_at.clone_from(&claimed_iso);
        if claimed_job_ids.contains(&job.id) {
            job.last_skipped_at = Some(claimed_iso.clone());
            new_jobs.push(job);
            continue;
        }
        let dispatch = AgentCronDispatchRecord {
            id: Uuid::new_v4().to_string(),
            job_id: job.id.clone(),
            claimed_at: claimed_iso.clone(),
            scheduled_for,
        };
        state.dispatches.push(dispatch.clone());
        dispatches.push(AgentCronDispatch {
            id: dispatch.id,
            job: job.clone(),
        });
        new_jobs.push(job);
    }
    state.jobs = new_jobs;
    dispatches
}

pub(crate) fn recover_interrupted_in_state(
    state: &mut CronJobsState,
    now: u64,
    recovered: &mut Vec<AgentCronJob>,
    dispatch_ids: Option<&std::collections::HashSet<String>>,
) {
    let interrupted: Vec<AgentCronDispatchRecord> = match dispatch_ids {
        Some(ids) => state
            .dispatches
            .iter()
            .filter(|dispatch| ids.contains(&dispatch.id))
            .cloned()
            .collect(),
        None => state.dispatches.clone(),
    };
    if interrupted.is_empty() {
        return;
    }
    let interrupted_ids: std::collections::HashSet<String> = interrupted
        .iter()
        .map(|dispatch| dispatch.job_id.clone())
        .collect();
    match dispatch_ids {
        Some(ids) => state
            .dispatches
            .retain(|dispatch| !ids.contains(&dispatch.id)),
        None => state.dispatches.clear(),
    }
    state.jobs = state
        .jobs
        .clone()
        .into_iter()
        .map(|mut job| {
            if !interrupted_ids.contains(&job.id) || job.status != JobStatus::Active {
                return job;
            }
            job.status = if job.schedule.kind == ScheduleKind::Once {
                JobStatus::Completed
            } else {
                job.status
            };
            job.last_error = Some("Interrupted before scheduled operation completion".to_string());
            job.updated_at = iso_from_millis(now);
            settle_unrolled_schedule(&mut job, now);
            recovered.push(job.clone());
            job
        })
        .collect();
}

/// Cross-process state locks: lockfile with stale takeover, sorted by path.
pub(crate) fn with_state_locks<T>(paths: &[PathBuf], action: impl FnOnce() -> T) -> Option<T> {
    let mut unique: Vec<PathBuf> = paths.to_vec();
    unique.sort();
    unique.dedup();
    let mut guards: Vec<crate::platform::lock_dir::LockDir> = Vec::new();
    for path in &unique {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        // TS `withCronJobsStateLocks`: proper-lockfile, 100 attempts x
        // 10ms, 30s staleness takeover.
        let stale = std::time::Duration::from_millis(LOCK_STALE_MS);
        match crate::platform::lock_dir::LockDir::acquire_retrying(
            path,
            stale,
            100,
            std::time::Duration::from_millis(10),
        ) {
            Ok(guard) => guards.push(guard),
            Err(error) => {
                tracing::warn!(
                    error = %error,
                    path = %path.display(),
                    "cron jobs state lock not acquired; skipped"
                );
                return None;
            }
        }
    }
    let result = action();
    drop(guards);
    Some(result)
}

pub(crate) fn try_read_jobs_state(path: &Path) -> anyhow::Result<CronJobsState> {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(CronJobsState::default());
        }
        Err(error) => {
            return Err(anyhow::Error::new(error).context(format!(
                "failed to read cron jobs state: {}",
                path.display()
            )));
        }
    };
    let parsed: serde_json::Value = serde_json::from_str(&raw).map_err(|error| {
        anyhow::Error::new(error).context(format!(
            "failed to parse cron jobs state: {}",
            path.display()
        ))
    })?;
    if !parsed.is_object() {
        anyhow::bail!(
            "failed to parse cron jobs state: {} (expected JSON object)",
            path.display()
        );
    }
    serde_json::from_value::<CronJobsState>(parsed).map_err(|error| {
        anyhow::Error::new(error).context(format!(
            "failed to parse cron jobs state: {}",
            path.display()
        ))
    })
}

pub(crate) fn read_jobs_state(path: &Path) -> CronJobsState {
    match try_read_jobs_state(path) {
        Ok(state) => state,
        Err(error) => {
            tracing::warn!(
                error = %error,
                path = %path.display(),
                "failed to read cron jobs state; treating as empty for read-only listing"
            );
            CronJobsState::default()
        }
    }
}

fn write_jobs_file(path: &Path, jobs: &[AgentCronJob], merge_current: bool) -> anyhow::Result<()> {
    let current = try_read_jobs_state(path)?;
    let jobs = if merge_current {
        merge_fresh_jobs(current.jobs, jobs.to_vec())
    } else {
        jobs.to_vec()
    };
    write_jobs_state(
        path,
        &CronJobsState {
            jobs,
            dispatches: current.dispatches,
        },
    )
}

pub(crate) fn write_jobs_state(path: &Path, state: &CronJobsState) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let serialized = serde_json::to_string_pretty(state)?;
    // Cron state opts into the shared durable write (TS `writeJobsState`
    // passes `{ mode: 0o600, fsync: true }`).
    crate::settings::storage::atomic_write_with(
        path,
        &format!("{serialized}\n"),
        crate::settings::storage::AtomicWriteOptions { fsync: true },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jobs_state_write_propagates_physical_failure() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("jobs.json");
        std::fs::create_dir(&path).unwrap();
        assert!(write_jobs_state(&path, &CronJobsState::default()).is_err());
    }

    /// The cron state write opts in (the TS test pins `{ fsync: true, mode: 0o600 }`)
    /// `to_string_pretty(state) + "\n"` bytes.
    #[test]
    fn jobs_state_write_keeps_exactly_one_fsync() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("jobs.json");
        let state = CronJobsState::default();
        let expected = format!("{}\n", serde_json::to_string_pretty(&state).unwrap());
        let before = crate::settings::storage::opt_in_fsync_calls();
        write_jobs_state(&path, &state).unwrap();
        assert_eq!(
            crate::settings::storage::opt_in_fsync_calls(),
            before + 1,
            "the cron state write must keep its one opt-in fsync"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), expected);
        #[cfg(unix)]
        assert_eq!(
            crate::platform::perms::file_mode(&path),
            Some(0o600),
            "the durable write keeps the private mode"
        );
    }

    #[test]
    fn try_read_jobs_state_returns_default_only_when_missing_or_empty_object() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.json");
        assert_eq!(
            try_read_jobs_state(&missing).unwrap(),
            CronJobsState::default()
        );

        let empty_obj = dir.path().join("empty.json");
        std::fs::write(&empty_obj, "{}").unwrap();
        assert_eq!(
            try_read_jobs_state(&empty_obj).unwrap(),
            CronJobsState::default()
        );

        let jobs_only = dir.path().join("jobs-only.json");
        std::fs::write(&jobs_only, r#"{"jobs":[]}"#).unwrap();
        assert_eq!(
            try_read_jobs_state(&jobs_only).unwrap(),
            CronJobsState::default()
        );
    }

    #[test]
    fn try_read_jobs_state_rejects_io_errors_and_corruption() {
        let dir = tempfile::tempdir().unwrap();

        let unreadable = dir.path().join("as-dir.json");
        std::fs::create_dir(&unreadable).unwrap();
        assert!(try_read_jobs_state(&unreadable).is_err());

        for (name, payload) in [
            ("malformed.json", "{not valid json"),
            ("empty.json", ""),
            ("array.json", "[]"),
            ("null.json", "null"),
            ("bad-jobs-type.json", r#"{"jobs":"oops"}"#),
            (
                "corrupt-job.json",
                r#"{"jobs":[{"id":"broken"}],"dispatches":[]}"#,
            ),
            (
                "corrupt-dispatch.json",
                r#"{"jobs":[],"dispatches":[{"id":"broken"}]}"#,
            ),
        ] {
            let path = dir.path().join(name);
            std::fs::write(&path, payload).unwrap();
            assert!(
                try_read_jobs_state(&path).is_err(),
                "{name} ({payload}) must fail closed"
            );
        }
    }
}
