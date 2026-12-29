use super::*;

use proptest::prelude::*;
use proptest::test_runner::RngSeed;

/// The cargo test config sets `DO_NOT_TRACK=1`; the daemon's live
/// recording gate reads it (env before settings). Tests that exercise
/// gated daemon-event paths hold this guard while the three override
/// vars are scrubbed, and restore them after. The env is process-wide,
/// so these tests serialize through the crate-wide
/// `test_support::TELEMETRY_ENV_MUTEX` (shared with `agent_engine`'s
/// `telemetry_opt_in`) while they hold it.
const TELEMETRY_ENV_VARS: [&str; 3] = ["DO_NOT_TRACK", "PI_OFFLINE", "PRIME_AGENT_TELEMETRY"];

struct CleanTelemetryEnv {
    saved: Vec<(&'static str, Option<String>)>,
    _env_lock: std::sync::MutexGuard<'static, ()>,
}

impl Default for CleanTelemetryEnv {
    fn default() -> Self {
        // Held first: the vars may not be touched while another env test
        // runs.
        let env_lock = crate::test_support::TELEMETRY_ENV_MUTEX
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let saved = TELEMETRY_ENV_VARS
            .iter()
            .map(|var| {
                let value = std::env::var(var).ok();
                std::env::remove_var(var);
                (*var, value)
            })
            .collect();
        Self {
            saved,
            _env_lock: env_lock,
        }
    }
}

impl Drop for CleanTelemetryEnv {
    fn drop(&mut self) {
        // The manual drop runs before the field drops: the restore lands
        // while the env lock is still held.
        for (var, value) in self.saved.drain(..) {
            match value {
                Some(value) => std::env::set_var(var, value),
                None => std::env::remove_var(var),
            }
        }
    }
}

/// The crash-path failure count: spawn-dies-fast churn accumulates to
/// the give-up cap (the storm's counter could never grow while
/// relaunch-spawns kept resetting it); a child that lived past the
/// stable window was healthy, so its death starts a fresh count.
#[test]
fn churn_accumulates_and_a_stable_lifetime_resets() {
    let descriptor: DaemonWorkerDescriptor = serde_json::from_value(serde_json::json!({
        "version": 2,
        "workerId": "test-worker",
        "pid": 0,
        "socketPath": "/tmp/none.sock",
        "recoveryJournalPath": "/tmp/none.jsonl",
        "supervisorSocketPath": "/tmp/none.sock",
        "authenticationToken": "test",
        "rootActiveSessionId": "none",
        "createdAt": "2026-09-23T00:00:00Z",
        "updatedAt": "2026-09-23T00:00:00Z",
        "lifecycle": "ready",
        "createCommand": {},
        "consecutiveFailures": 0,
    }))
    .expect("descriptor");
    let resident = ResidentWorker::new(
        "test-worker".to_string(),
        descriptor,
        std::path::PathBuf::from("/tmp/none"),
    );
    let now = 1_000_000_000u64;
    // No spawn time (an adopted pid): plain accumulation.
    assert_eq!(Supervisor::next_failure_count(&resident, now), 1);
    assert_eq!(Supervisor::next_failure_count(&resident, now), 2);

    resident
        .spawned_at_ms
        .store(now - STABLE_LIFETIME_MS - 1, Ordering::SeqCst);
    assert_eq!(Supervisor::next_failure_count(&resident, now), 1);
    // A spawn that lived past the stable window but died young still accumulates.
    resident
        .spawned_at_ms
        .store(now - STABLE_LIFETIME_MS + 10_000, Ordering::SeqCst);
    assert_eq!(Supervisor::next_failure_count(&resident, now), 2);
}

/// A failed relaunch produced no worker, so the count accumulates instead of
/// resetting.
#[tokio::test(start_paused = true)]
async fn a_failed_relaunch_accumulates_to_the_give_up_cap() {
    let dir = crate::test_support::restricted_temp_dir();
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    // The relaunch fails deterministically: a file stands where the logs dir would
    // go, so every spawn dies at the worker stderr log's open.
    std::fs::write(agent_dir.join("logs"), "not a directory").unwrap();
    let supervisor = Arc::new(
        Supervisor::new(SupervisorOptions {
            socket_path: dir.path().join("daemon.sock"),
            agent_dir: agent_dir.clone(),
        })
        .expect("supervisor"),
    );
    let descriptor: DaemonWorkerDescriptor = serde_json::from_value(serde_json::json!({
        "version": 2,
        "workerId": "w-relaunch",
        "pid": 0,
        "socketPath": "/tmp/none.sock",
        "recoveryJournalPath": dir.path().join("journal.jsonl").to_string_lossy(),
        "supervisorSocketPath": "/tmp/none.sock",
        "authenticationToken": "token",
        "rootActiveSessionId": "w-relaunch",
        "createdAt": "t",
        "updatedAt": "t",
        "lifecycle": "ready",
        "createCommand": {},
        "consecutiveFailures": 0,
    }))
    .expect("descriptor");
    let resident = Arc::new(ResidentWorker::new(
        "w-relaunch".to_string(),
        descriptor,
        dir.path().join("w-relaunch.descriptor.json"),
    ));
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("the clock is after the epoch")
        .as_millis() as u64;
    resident
        .spawned_at_ms
        .store(now_ms - STABLE_LIFETIME_MS - 1, Ordering::SeqCst);
    supervisor.registry.insert(Arc::clone(&resident)).await;
    tokio::time::timeout(
        Duration::from_secs(60),
        Arc::clone(&supervisor).watch_worker(Arc::clone(&resident), None, 0, None),
    )
    .await
    .expect("the watch loop gives up instead of spinning");
    assert!(
        supervisor.registry.get("w-relaunch").await.is_none(),
        "the give-up removes the worker from the registry"
    );
    assert_eq!(
        resident.descriptor.lock().await.lifecycle,
        DaemonWorkerLifecycle::Failed
    );
}

#[tokio::test(start_paused = true)]
async fn a_stop_during_the_storm_leaves_the_terminal_state_to_the_stop() {
    let dir = crate::test_support::restricted_temp_dir();
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::write(agent_dir.join("logs"), "not a directory").unwrap();
    let supervisor = Arc::new(
        Supervisor::new(SupervisorOptions {
            socket_path: dir.path().join("daemon.sock"),
            agent_dir: agent_dir.clone(),
        })
        .expect("supervisor"),
    );
    let descriptor: DaemonWorkerDescriptor = serde_json::from_value(serde_json::json!({
        "version": 2,
        "workerId": "w-storm-stop",
        "pid": 0,
        "socketPath": "/tmp/none.sock",
        "recoveryJournalPath": dir.path().join("journal.jsonl").to_string_lossy(),
        "supervisorSocketPath": "/tmp/none.sock",
        "authenticationToken": "token",
        "rootActiveSessionId": "w-storm-stop",
        "createdAt": "t",
        "updatedAt": "t",
        "lifecycle": "ready",
        "createCommand": {},
        "consecutiveFailures": 0,
    }))
    .expect("descriptor");
    let resident = Arc::new(ResidentWorker::new(
        "w-storm-stop".to_string(),
        descriptor,
        dir.path().join("w-storm-stop.descriptor.json"),
    ));
    // The storm is at the cap and the stop already landed (the stop sets the flag
    // first).
    resident
        .consecutive_failures
        .store(MAX_CONSECUTIVE_FAILURES, Ordering::SeqCst);
    resident.transition(crate::registry::WorkerTransition::RequestStop);
    supervisor.registry.insert(Arc::clone(&resident)).await;
    tokio::time::timeout(
        Duration::from_secs(60),
        Arc::clone(&supervisor).watch_worker(Arc::clone(&resident), None, 0, None),
    )
    .await
    .expect("the give-up arm returns instead of spinning");
    assert_eq!(
        resident.descriptor.lock().await.lifecycle,
        DaemonWorkerLifecycle::Ready,
        "the give-up must not persist Failed over a concurrent stop"
    );
    assert!(
        supervisor.registry.get("w-storm-stop").await.is_some(),
        "the stop path owns the worker's removal"
    );
}

/// An adopted worker's watch parks on the kernel's exit notification and
/// hands the exit to whoever owns the resident now - a stop that landed,
/// or a relaunch elsewhere that took the resident's pid. Both cases return
/// at the exit without entering the crash arm, and with no timer in the
/// runtime the paused clock cannot advance.
#[cfg(any(target_os = "linux", target_os = "macos"))] // the kernel-watch arms
#[tokio::test(start_paused = true)]
async fn an_adopted_watch_hands_off_at_exit_without_a_timer() {
    let dir = crate::test_support::restricted_temp_dir();
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    // A hand-off the watch misses (the unfixed tree) reaches the crash
    // arm: its relaunch must fail deterministically (the logs dir cannot
    // be created - a file stands where it would go) instead of spawning
    // the test binary as a worker.
    std::fs::write(agent_dir.join("logs"), "not a directory").unwrap();
    let supervisor = Arc::new(
        Supervisor::new(SupervisorOptions {
            socket_path: dir.path().join("daemon.sock"),
            agent_dir: agent_dir.clone(),
        })
        .expect("supervisor"),
    );
    {
        // A stop that landed owns the exit's terminal state.
        let mut worker = std::process::Command::new("sleep")
            .arg("600")
            .spawn()
            .expect("spawn sleep");
        let resident = adopted_watch_resident(dir.path(), worker.id());
        let started = tokio::time::Instant::now();
        let mut watch = std::pin::pin!(Arc::clone(&supervisor).watch_worker(
            Arc::clone(&resident),
            None,
            u64::from(worker.id()),
            None
        ));
        assert!(
            futures::poll!(watch.as_mut()).is_pending(),
            "a live adopted worker keeps the watch parked"
        );
        resident.transition(crate::registry::WorkerTransition::RequestStop);
        worker.kill().expect("kill sleep");
        worker.wait().expect("reap sleep");
        watch.await;
        assert_eq!(
            tokio::time::Instant::now(),
            started,
            "the kernel exit notification woke the watch; no poll timer fired"
        );
    }
    {
        // An explicit new monitor (an update abandon's relaunch) took the
        // resident. The old watch returns at the exit instead of running
        // the crash arm over the new owner's process.
        let mut worker = std::process::Command::new("sleep")
            .arg("600")
            .spawn()
            .expect("spawn sleep");
        let resident = adopted_watch_resident(dir.path(), worker.id());
        let started = tokio::time::Instant::now();
        let mut watch = std::pin::pin!(Arc::clone(&supervisor).watch_worker(
            Arc::clone(&resident),
            None,
            u64::from(worker.id()),
            None
        ));
        assert!(
            futures::poll!(watch.as_mut()).is_pending(),
            "a live adopted worker keeps the watch parked"
        );
        supervisor.spawn_monitor(
            Arc::clone(&resident),
            None,
            u64::from(std::process::id()),
            None,
        );
        worker.kill().expect("kill sleep");
        worker.wait().expect("reap sleep");
        watch.await;
        assert_eq!(
            tokio::time::Instant::now(),
            started,
            "the kernel exit notification woke the watch; no poll timer fired"
        );
    }
}

/// Manual retry can replace the descriptor's pid without arming a monitor.
/// The adopted predecessor must still hand off, even with an unchanged epoch.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::test(start_paused = true)]
async fn a_pid_only_replacement_keeps_the_adopted_predecessor_out_of_crash_recovery() {
    let dir = crate::test_support::restricted_temp_dir();
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    // A missed handoff must not spawn the test executable as a worker.
    std::fs::write(agent_dir.join("logs"), "not a directory").unwrap();
    let supervisor = Arc::new(
        Supervisor::new(SupervisorOptions {
            socket_path: dir.path().join("daemon.sock"),
            agent_dir,
        })
        .expect("supervisor"),
    );
    let mut predecessor = tokio::process::Command::new("sleep")
        .arg("600")
        .kill_on_drop(true)
        .spawn()
        .expect("spawn isolated predecessor");
    let mut replacement = tokio::process::Command::new("sleep")
        .arg("600")
        .kill_on_drop(true)
        .spawn()
        .expect("spawn isolated replacement");
    let predecessor_pid = predecessor.id().unwrap();
    let resident = adopted_watch_resident(dir.path(), predecessor_pid);
    supervisor.registry.insert(Arc::clone(&resident)).await;
    let mut watch = std::pin::pin!(Arc::clone(&supervisor).watch_worker(
        Arc::clone(&resident),
        None,
        u64::from(predecessor_pid),
        None
    ));
    assert!(futures::poll!(watch.as_mut()).is_pending());
    let epoch = resident.monitor_epoch.load(Ordering::SeqCst);
    resident.descriptor.lock().await.pid = u64::from(replacement.id().unwrap());
    assert_eq!(resident.monitor_epoch.load(Ordering::SeqCst), epoch);
    // Reap both test-owned processes before checking the watch's result.
    predecessor.kill().await.expect("reap isolated predecessor");
    replacement.kill().await.expect("reap isolated replacement");
    watch.await;
    assert_eq!(resident.consecutive_failures.load(Ordering::SeqCst), 0);
    assert_eq!(
        resident.descriptor.lock().await.lifecycle,
        DaemonWorkerLifecycle::Ready
    );
    assert!(supervisor.registry.get("w-adopted-watch").await.is_some());
}

/// The watched adopted worker's resident, with the descriptor carrying the
/// watched pid (the post-exit ownership check compares against it).
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn adopted_watch_resident(dir: &std::path::Path, pid: u32) -> Arc<ResidentWorker> {
    let descriptor: DaemonWorkerDescriptor = serde_json::from_value(serde_json::json!({
        "version": 2,
        "workerId": "w-adopted-watch",
        "pid": pid,
        "socketPath": "/tmp/none.sock",
        "recoveryJournalPath": dir.join("journal.jsonl").to_string_lossy(),
        "supervisorSocketPath": "/tmp/none.sock",
        "authenticationToken": "token",
        "rootActiveSessionId": "w-adopted-watch",
        "createdAt": "t",
        "updatedAt": "t",
        "lifecycle": "ready",
        "createCommand": {},
        "consecutiveFailures": 0,
    }))
    .expect("descriptor");
    ResidentWorker::new(
        "w-adopted-watch".to_string(),
        descriptor,
        dir.join("w-adopted-watch.descriptor.json"),
    )
}

/// The red-first headline: a replacement registration for a resident the
/// supervisor watches over an adopted pid must transfer the watch to the
/// registrant's process. On the unfixed tree the predecessor's exit
/// returned the watch (the pid no longer matched) and the replacement's
/// death went unobserved: no give-up, no cleanup, a dead resident still
/// in the registry.
#[cfg(any(target_os = "linux", target_os = "macos"))] // the kernel-watch arms
#[tokio::test]
async fn a_registered_replacement_pid_is_monitored_after_the_predecessor_exits() {
    let dir = crate::test_support::restricted_temp_dir();
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    let supervisor = Arc::new(
        Supervisor::new(SupervisorOptions {
            socket_path: dir.path().join("daemon.sock"),
            agent_dir,
        })
        .expect("supervisor"),
    );
    let mut predecessor = std::process::Command::new("sleep")
        .arg("600")
        .spawn()
        .expect("spawn the predecessor");
    let mut replacement = std::process::Command::new("sleep")
        .arg("600")
        .spawn()
        .expect("spawn the replacement");
    let resident = adopted_watch_resident(dir.path(), predecessor.id());
    let predecessor_journal = dir.path().join("predecessor.orphans.jsonl");
    let retained = b"";
    std::fs::write(&predecessor_journal, retained).unwrap();
    resident.descriptor.lock().await.orphan_process_journal_path =
        Some(predecessor_journal.to_string_lossy().into_owned());
    // The give-up budget is at the cap: a supervised death must reach the
    // give-up at once, so the predecessor's unbookkept exit is observable.
    resident
        .consecutive_failures
        .store(MAX_CONSECUTIVE_FAILURES, Ordering::SeqCst);
    supervisor.registry.insert(Arc::clone(&resident)).await;
    let mut old_watch = std::pin::pin!(Arc::clone(&supervisor).watch_worker(
        Arc::clone(&resident),
        None,
        u64::from(predecessor.id()),
        None
    ));
    assert!(
        futures::poll!(old_watch.as_mut()).is_pending(),
        "a live adopted worker keeps the watch parked"
    );
    // The replacement registers: a new process for the same resident.
    let command = DaemonCommand::WorkerRegister {
        id: None,
        active_session_id: "w-adopted-watch".into(),
        session_id: None,
        socket_path: dir
            .path()
            .join("replacement.sock")
            .to_string_lossy()
            .to_string(),
        worker_instance_id: "replacement-instance".into(),
        token: "token".into(),
        pid: u64::from(replacement.id()),
        rest: Map::default(),
    };
    let registered = supervisor
        .handle_worker_register("register-1", "worker_register", &command)
        .await;
    assert!(
        registered.success,
        "the replacement registers: {registered:?}"
    );
    let mut registered_descriptor = resident.descriptor.lock().await.clone();
    let unknown_journal = registered_descriptor
        .orphan_process_journal_path
        .clone()
        .expect("unknown generation reserves an unused path");
    assert_ne!(Path::new(&unknown_journal), predecessor_journal);
    assert!(!Path::new(&unknown_journal).exists());
    crate::descriptor::backfill_orphan_journal_path(
        &supervisor.descriptor_dir,
        &mut registered_descriptor,
    );
    assert_eq!(
        registered_descriptor.orphan_process_journal_path.as_deref(),
        Some(unknown_journal.as_str())
    );
    // The predecessor's exit retires the old watch without crash bookkeeping.
    predecessor.kill().expect("kill the predecessor");
    predecessor.wait().expect("reap the predecessor");
    tokio::time::timeout(Duration::from_secs(2), old_watch)
        .await
        .expect("the old watch returns at the predecessor's exit");
    assert_eq!(
        resident.consecutive_failures.load(Ordering::SeqCst),
        MAX_CONSECUTIVE_FAILURES
    );
    assert_eq!(
        resident.descriptor.lock().await.lifecycle,
        DaemonWorkerLifecycle::Ready
    );
    // The replacement's death is supervised: the give-up runs at the cap.
    replacement.kill().expect("kill the replacement");
    replacement.wait().expect("reap the replacement");
    tokio::time::timeout(Duration::from_secs(5), async {
        while supervisor.registry.get("w-adopted-watch").await.is_some() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the replacement's death reaches the give-up");
    assert_eq!(
        std::fs::read(&predecessor_journal).unwrap(),
        retained,
        "a mismatched registration must not reap the predecessor's journal",
    );
    let mut reloaded: crate::descriptor::WorkerDescriptor =
        serde_json::from_slice(&std::fs::read(&resident.descriptor_path).unwrap()).unwrap();
    crate::descriptor::backfill_orphan_journal_path(&supervisor.descriptor_dir, &mut reloaded);
    assert_eq!(
        reloaded.orphan_process_journal_path.as_deref(),
        Some(unknown_journal.as_str())
    );
    assert_eq!(
        resident.consecutive_failures.load(Ordering::SeqCst),
        MAX_CONSECUTIVE_FAILURES + 1
    );
    assert_eq!(
        resident.descriptor.lock().await.lifecycle,
        DaemonWorkerLifecycle::Failed
    );
}

/// A second explicit monitor arm retires the old watch at the exit: the
/// superseded generation must not run crash bookkeeping over the resident
/// the new arm owns. On the unfixed tree the unchanged pid falls through
/// to the crash arm and the death counts a failure.
#[cfg(any(target_os = "linux", target_os = "macos"))] // the kernel-watch arms
#[tokio::test]
async fn a_superseded_watch_leaves_the_failure_count_to_the_new_monitor() {
    let dir = crate::test_support::restricted_temp_dir();
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    let supervisor = Arc::new(
        Supervisor::new(SupervisorOptions {
            socket_path: dir.path().join("daemon.sock"),
            agent_dir,
        })
        .expect("supervisor"),
    );
    let mut worker = std::process::Command::new("sleep")
        .arg("600")
        .spawn()
        .expect("spawn sleep");
    let resident = adopted_watch_resident(dir.path(), worker.id());
    let old_journal = dir.path().join("old.orphans.jsonl");
    let new_journal = dir.path().join("new.orphans.jsonl");
    std::fs::write(&old_journal, "").unwrap();
    std::fs::write(&new_journal, "replacement records").unwrap();
    let generation = super::supervision::OrphanGeneration {
        pid: worker.id(),
        path: old_journal.to_string_lossy().into_owned(),
    };
    // The cap is armed: an unsupervised crash arm would give up at once.
    resident
        .consecutive_failures
        .store(MAX_CONSECUTIVE_FAILURES, Ordering::SeqCst);
    supervisor.registry.insert(Arc::clone(&resident)).await;
    let mut watch = std::pin::pin!(Arc::clone(&supervisor).watch_worker(
        Arc::clone(&resident),
        None,
        u64::from(worker.id()),
        Some(generation)
    ));
    assert!(
        futures::poll!(watch.as_mut()).is_pending(),
        "a live adopted worker keeps the watch parked"
    );
    // A new generation owns a distinct journal before the old exit arrives.
    resident.descriptor.lock().await.orphan_process_journal_path =
        Some(new_journal.to_string_lossy().into_owned());
    supervisor.spawn_monitor(
        Arc::clone(&resident),
        None,
        u64::from(std::process::id()),
        None,
    );
    worker.kill().expect("kill sleep");
    worker.wait().expect("reap sleep");
    tokio::time::timeout(Duration::from_secs(2), watch)
        .await
        .expect("the superseded watch returns at the exit");
    assert!(
        !old_journal.exists(),
        "the superseded monitor still reaps its generation"
    );
    assert_eq!(std::fs::read(&new_journal).unwrap(), b"replacement records");
    assert_eq!(
        resident.consecutive_failures.load(Ordering::SeqCst),
        MAX_CONSECUTIVE_FAILURES,
        "the superseded watch must not count the exit as a failure"
    );
    assert_eq!(
        resident.descriptor.lock().await.lifecycle,
        DaemonWorkerLifecycle::Ready
    );
    assert!(
        supervisor.registry.get("w-adopted-watch").await.is_some(),
        "the resident stays owned by the new generation"
    );
}

/// A watch parked in the crash backoff must not relaunch over the resident
/// when another arm claimed it during the sleep: the generation moved on
/// while this watch was backed off.
#[cfg(any(target_os = "linux", target_os = "macos"))] // the kernel-watch arms
#[tokio::test(start_paused = true)]
async fn a_superseded_watch_in_backoff_does_not_relaunch_over_the_new_owner() {
    let dir = crate::test_support::restricted_temp_dir();
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    // An unsupervised relaunch would fail deterministically here: a file
    // stands where the logs dir would go.
    std::fs::write(agent_dir.join("logs"), "not a directory").unwrap();
    let supervisor = Arc::new(
        Supervisor::new(SupervisorOptions {
            socket_path: dir.path().join("daemon.sock"),
            agent_dir,
        })
        .expect("supervisor"),
    );
    let mut worker = std::process::Command::new("sleep")
        .arg("600")
        .spawn()
        .expect("spawn sleep");
    let resident = adopted_watch_resident(dir.path(), worker.id());
    supervisor.registry.insert(Arc::clone(&resident)).await;
    // A spawned watch, like production's spawn_monitor arms it: the parked
    // task registers a real waker with the kernel exit watch.
    let mut watch = tokio::spawn(Arc::clone(&supervisor).watch_worker(
        Arc::clone(&resident),
        None,
        u64::from(worker.id()),
        None,
    ));
    tokio::task::yield_now().await;
    assert!(
        futures::poll!(&mut watch).is_pending(),
        "a live adopted worker keeps the watch parked"
    );
    worker.kill().expect("kill sleep");
    worker.wait().expect("reap sleep");
    // The crash arm counts its failure, then parks in its backoff: the
    // millisecond poll parks the runtime long enough to deliver the exit
    // event while the paused clock stays deep inside the backoff window.
    tokio::time::timeout(Duration::from_secs(5), async {
        while resident.consecutive_failures.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the crash arm counts the exit before its backoff");
    // Another arm claims the resident while the watch is backed off.
    supervisor.spawn_monitor(
        Arc::clone(&resident),
        None,
        u64::from(std::process::id()),
        None,
    );
    tokio::time::timeout(Duration::from_secs(5), watch)
        .await
        .expect("the superseded watch returns after the backoff")
        .expect("the watch task completes");
    assert_eq!(
        resident.consecutive_failures.load(Ordering::SeqCst),
        1,
        "no relaunch arm ran over the new owner"
    );
    assert_eq!(
        resident.descriptor.lock().await.lifecycle,
        DaemonWorkerLifecycle::Ready
    );
    assert!(
        supervisor.registry.get("w-adopted-watch").await.is_some(),
        "the resident stays owned by the new generation"
    );
}

/// The abandon-update resident: the commit's stop acked and exited, with
/// the give-up budget at the cap so a supervised failure settles at once.
fn abandon_update_resident(dir: &std::path::Path, worker_id: &str) -> Arc<ResidentWorker> {
    let descriptor: DaemonWorkerDescriptor = serde_json::from_value(serde_json::json!({
        "version": 2,
        "workerId": worker_id,
        "pid": 0,
        "socketPath": "/tmp/none.sock",
        "recoveryJournalPath": dir.join(format!("{worker_id}.recovery.jsonl")).to_string_lossy(),
        "supervisorSocketPath": "/tmp/none.sock",
        "authenticationToken": "token",
        "rootActiveSessionId": worker_id,
        "createdAt": "t",
        "updatedAt": "t",
        "lifecycle": "ready",
        "createCommand": {},
        "consecutiveFailures": 0,
    }))
    .expect("descriptor");
    let resident = ResidentWorker::new(
        worker_id.to_string(),
        descriptor,
        dir.join(format!("{worker_id}.descriptor.json")),
    );
    resident
        .consecutive_failures
        .store(MAX_CONSECUTIVE_FAILURES, Ordering::SeqCst);
    resident
}

/// The update commit's abandon (a stop refusal in the budget) re-opens
/// supervision for the worker that already stopped: when the relaunch
/// fails, the resident is handed back to the crash path instead of
/// staying unsupervised in the registry. On the unfixed tree the failed
/// relaunch is only logged.
#[tokio::test(start_paused = true)]
async fn an_abandoned_updates_failed_relaunch_arms_supervision_again() {
    let dir = crate::test_support::restricted_temp_dir();
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    // The abandon's relaunch fails deterministically: a file stands where
    // the logs dir would go.
    std::fs::write(agent_dir.join("logs"), "not a directory").unwrap();
    let supervisor = Arc::new(
        Supervisor::new(SupervisorOptions {
            socket_path: dir.path().join("daemon.sock"),
            agent_dir,
        })
        .expect("supervisor"),
    );
    // The stopped worker acks the graceful stop (pid 0 is already gone for
    // the exit wait); the refuser never answers inside the budget.
    let stopped = abandon_update_resident(dir.path(), "w-abandon-stopped");
    let (stopped_tx, mut stopped_rx) = mpsc::channel::<WorkerRequest>(1);
    stopped
        .install_command_channel(stopped.begin_connection(), stopped_tx)
        .await;
    let pump_resident = Arc::clone(&stopped);
    // What a client has already received when the first worker is told to stop.
    let mut client_events = supervisor.events.subscribe();
    let (seen_tx, seen_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let request = stopped_rx.recv().await.expect("the stop routes a shutdown");
        let _ = seen_tx.send(client_events.try_recv().ok().map(|(_, frame)| frame));
        let reply = pump_resident
            .pending
            .lock()
            .await
            .remove(&request.request_id)
            .expect("the routed shutdown holds a reply slot");
        let _ = reply.send(WorkerReply::Typed(crate::protocol::response_success(
            None, "shutdown", None,
        )));
    });
    supervisor.registry.insert(Arc::clone(&stopped)).await;
    let refused = abandon_update_resident(dir.path(), "w-abandon-refused");
    let (refused_tx, mut refused_rx) = mpsc::channel::<WorkerRequest>(1);
    refused
        .install_command_channel(refused.begin_connection(), refused_tx)
        .await;
    tokio::spawn(async move {
        // The refuser never answers: the shutdown request runs out of budget.
        let _ = refused_rx.recv().await;
    });
    supervisor.registry.insert(Arc::clone(&refused)).await;
    // A refuser whose process already exited: its late exit was read as the stop's own.
    let refused_gone = abandon_update_resident(dir.path(), "w-abandon-refused-gone");
    let mut exited = std::process::Command::new("true").spawn().unwrap();
    refused_gone.descriptor.lock().await.pid = u64::from(exited.id());
    exited.wait().unwrap();
    let (refused_gone_tx, mut refused_gone_rx) = mpsc::channel::<WorkerRequest>(1);
    refused_gone
        .install_command_channel(refused_gone.begin_connection(), refused_gone_tx)
        .await;
    tokio::spawn(async move {
        let _ = refused_gone_rx.recv().await;
    });
    supervisor.registry.insert(Arc::clone(&refused_gone)).await;

    // Reach the committed stop window without the prepare machinery's
    // snapshot phase: the update state machine is driven directly.
    let update_id = UpdateId::from("u-abandon".to_string());
    let budget = UpdateTimeoutBudget::from_env();
    supervisor
        .update_prepare
        .begin(update_id.clone(), util::now_ms(), &budget);
    supervisor.update_prepare.drain_complete(&update_id);
    supervisor
        .update_prepare
        .snapshot_written(&update_id, util::now_ms(), &budget);
    supervisor.update_prepare.prepare_acked(&update_id);
    let command = DaemonCommand::CommitUpdateRestart {
        id: None,
        update_id: Some("u-abandon".to_string()),
        rest: Map::default(),
    };
    let (lines, ok) = supervisor
        .handle_commit_update_restart("commit-1", "commit_update_restart", &command)
        .await;
    assert!(!ok, "the refusal abandons the update: {lines:?}");
    let seen = seen_rx
        .await
        .unwrap()
        .expect("a frame before the first stop");
    assert_eq!(
        (seen["type"].as_str(), seen["reason"].as_str()),
        (Some("daemon_closing"), Some("update")),
        "the update notice reaches clients before any worker stops"
    );

    // The stopped worker's failed relaunch re-arms supervision: the give-up
    // (the resident's budget was at the cap) removes the resident instead
    // of leaving the dead channel in the registry.
    tokio::time::timeout(Duration::from_secs(5), async {
        while supervisor.registry.get("w-abandon-stopped").await.is_some()
            || supervisor
                .registry
                .get("w-abandon-refused-gone")
                .await
                .is_some()
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the abandoned relaunches (the stopped worker and the gone refuser) reach the give-up");
    assert_eq!(
        stopped.descriptor.lock().await.lifecycle,
        DaemonWorkerLifecycle::Failed
    );
    assert_eq!(
        stopped.consecutive_failures.load(Ordering::SeqCst),
        MAX_CONSECUTIVE_FAILURES + 1
    );
    // The refuser's session is untouched: it keeps running.
    assert!(
        supervisor.registry.get("w-abandon-refused").await.is_some(),
        "the refusal keeps its session running"
    );
}

/// A catalog row carries the session's own stored factory specs (its local harness store's factory
/// entries), read from disk without a kernel; a session without any carries no field.
#[tokio::test]
async fn saved_session_rows_count_the_sessions_stored_factory_specs() {
    let ledger = test_usage_ledger();
    let models = test_models();
    let root = std::env::temp_dir().join(format!("pa-saved-fs-{}", uuid::Uuid::new_v4()));
    let sessions = root.join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    let mut session = crate::session_store::SessionFile::create("/tmp", None, 0);
    let path = sessions.join(format!("{}.jsonl", session.session_id()));
    session.set_path(path.clone());
    session.rewrite().unwrap();
    let info = crate::session_store::read_session_info(&path).unwrap();
    let shells = std::collections::HashMap::new();
    let specs = super::sessions::stored_factory_specs(vec![info.clone()])
        .await
        .unwrap();
    assert!(saved_session_row(&info, &shells, &specs, &ledger, &models)
        .get("factorySpecs")
        .is_none());
    let harness = pa_core::refinement::get_local_harness_state_dir(
        crate::scheduled_jobs::session_artifact_dir(&path, &info.id).as_deref(),
    )
    .unwrap();
    crate::test_support::write_factory_specs(&harness, &["a", "b"]);
    let specs = super::sessions::stored_factory_specs(vec![info.clone()])
        .await
        .unwrap();
    assert_eq!(
        saved_session_row(&info, &shells, &specs, &ledger, &models)["factorySpecs"],
        json!(2)
    );
    #[cfg(unix)]
    {
        let state_path = pa_core::refinement::get_harness_state_path(&harness);
        let specs = crate::test_support::assert_async_file_read(
            &state_path,
            super::sessions::stored_factory_specs(vec![info.clone()]),
        )
        .await
        .expect("asynchronous factory spec read");
        assert_eq!(
            saved_session_row(&info, &shells, &specs, &ledger, &models)["factorySpecs"],
            json!(2)
        );
    }
    std::fs::remove_dir_all(&root).unwrap();
}

/// One catalog listing reads each session's harness store once: the streamed rows and the final
/// response share that read, so they publish the same rows.
#[cfg(unix)]
#[tokio::test]
async fn a_saved_session_listing_reads_each_sessions_harness_store_once() {
    let root = std::env::temp_dir().join(format!("pa-saved-once-{}", uuid::Uuid::new_v4()));
    let sessions = root.join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    let mut counters = Vec::new();
    for specs in [&["a"][..], &["a", "b"][..]] {
        let mut session = crate::session_store::SessionFile::create("/tmp", None, 0);
        let path = sessions.join(format!("{}.jsonl", session.session_id()));
        session.set_path(path.clone());
        session.rewrite().unwrap();
        let harness = pa_core::refinement::get_local_harness_state_dir(
            crate::scheduled_jobs::session_artifact_dir(&path, session.session_id()).as_deref(),
        )
        .unwrap();
        crate::test_support::write_factory_specs(&harness, specs);
        counters.push(crate::test_support::count_file_reads(
            &pa_core::refinement::get_harness_state_path(&harness),
        ));
    }
    std::fs::create_dir_all(root.join("agent")).unwrap();
    std::fs::write(
        root.join("agent/settings.json"),
        json!({ "factory": { "enabled": true } }).to_string(),
    )
    .unwrap();
    let supervisor = Arc::new(
        Supervisor::new(SupervisorOptions {
            socket_path: root.join("daemon.sock"),
            agent_dir: root.join("agent"),
        })
        .expect("supervisor"),
    );
    let command = DaemonCommand::ListSavedSessions {
        id: None,
        active_session_id: None,
        cwd: Some("/tmp".to_string()),
        session_dir: Some(sessions.to_string_lossy().to_string()),
        scope: Value::Null,
        limit: None,
        cursor: None,
        include_passive_children: None,
        root_session_file: None,
        rest: Map::new(),
    };
    let (stream, mut frames) = mpsc::channel(64);
    let lines = supervisor
        .handle_saved_session_list(&command, "list", &stream)
        .await;
    drop(stream);
    let reads: Vec<usize> = counters
        .into_iter()
        .map(crate::test_support::FileReadCounter::finish)
        .collect();
    assert_eq!(reads, [1, 1], "one harness read per session per listing");
    let mut streamed = Vec::new();
    while let Some((bundle, _)) = frames.recv().await {
        for frame in bundle {
            if let Outbound::Line(line) = frame {
                if line["type"] == "session_list_item" {
                    streamed.push(line["session"].clone());
                }
            }
        }
    }
    let sessions_served = lines[0]["data"]["sessions"].as_array().unwrap();
    assert_eq!(&streamed, sessions_served);
    let mut specs: Vec<u64> = streamed
        .iter()
        .map(|row| row["factorySpecs"].as_u64().unwrap())
        .collect();
    specs.sort_unstable();
    assert_eq!(specs, [1, 2]);
    std::fs::remove_dir_all(&root).unwrap();
}

/// While the factory stays off (the opt-in gate), the catalog reads no stored factory specs: a
/// session holding specs carries no `factorySpecs`.
#[tokio::test]
async fn a_saved_session_listing_skips_stored_factory_specs_while_the_factory_is_off() {
    let root = std::env::temp_dir().join(format!("pa-saved-off-{}", uuid::Uuid::new_v4()));
    let sessions = root.join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    let mut session = crate::session_store::SessionFile::create("/tmp", None, 0);
    let path = sessions.join(format!("{}.jsonl", session.session_id()));
    session.set_path(path.clone());
    session.rewrite().unwrap();
    let harness = pa_core::refinement::get_local_harness_state_dir(
        crate::scheduled_jobs::session_artifact_dir(&path, session.session_id()).as_deref(),
    )
    .unwrap();
    crate::test_support::write_factory_specs(&harness, &["a"]);
    let supervisor = Arc::new(
        Supervisor::new(SupervisorOptions {
            socket_path: root.join("daemon.sock"),
            agent_dir: root.join("agent"),
        })
        .expect("supervisor"),
    );
    let command = DaemonCommand::ListSavedSessions {
        id: None,
        active_session_id: None,
        cwd: Some("/tmp".to_string()),
        session_dir: Some(sessions.to_string_lossy().to_string()),
        scope: Value::Null,
        limit: None,
        cursor: None,
        include_passive_children: None,
        root_session_file: None,
        rest: Map::new(),
    };
    let (stream, _frames) = mpsc::channel(64);
    let lines = supervisor
        .handle_saved_session_list(&command, "list", &stream)
        .await;
    let rows = lines[0]["data"]["sessions"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert!(rows[0].get("factorySpecs").is_none(), "{rows:?}");
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn saved_session_rows_carry_the_persisted_thinking_level() {
    let ledger = test_usage_ledger();
    let models = test_models();
    let dir = std::env::temp_dir().join(format!("pa-saved-tl-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut session = crate::session_store::SessionFile::create("/tmp", None, 0);
    let path = dir.join(format!("{}.jsonl", session.session_id()));
    session.set_path(path.clone());
    session.append_model_change("p", "m");
    session.append_thinking_level_change("high");
    session.append_message(&json!({"role": "user", "content": "hi", "timestamp": 1u64}));
    session.rewrite().unwrap();
    let info = crate::session_store::read_session_info(&path).unwrap();
    assert_eq!(info.thinking_level.as_deref(), Some("high"));
    let summary = saved_session_summary(&info, &ledger);
    assert_eq!(summary["thinkingLevel"], json!("high"));
    assert!(summary["model"].is_null(), "saved rows carry no model");
    let row = saved_session_row(
        &info,
        &std::collections::HashMap::new(),
        &std::collections::HashMap::new(),
        &ledger,
        &models,
    );
    assert_eq!(row["thinkingLevel"], json!("high"));
    assert_eq!(row["model"], json!({ "provider": "p", "modelId": "m" }));
    // A session file without a persisted level stays bare (a fresh
    // draft, or a model that cannot think).
    let mut draft = crate::session_store::SessionFile::create("/tmp", None, 0);
    let draft_path = dir.join(format!("{}.jsonl", draft.session_id()));
    draft.set_path(draft_path.clone());
    draft.rewrite().unwrap();
    let draft_info = crate::session_store::read_session_info(&draft_path).unwrap();
    assert_eq!(draft_info.thinking_level, None);
    assert!(saved_session_summary(&draft_info, &ledger)
        .get("thinkingLevel")
        .is_none());
    assert!(saved_session_row(
        &draft_info,
        &std::collections::HashMap::new(),
        &std::collections::HashMap::new(),
        &ledger,
        &models
    )
    .get("thinkingLevel")
    .is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

/// No billable work stays bare, like TS's undefined serialization.
#[test]
fn saved_session_rows_publish_the_own_usage_summary() {
    let ledger = test_usage_ledger();
    let models = test_models();
    let dir = std::env::temp_dir().join(format!("pa-saved-usage-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut session = crate::session_store::SessionFile::create("/tmp", None, 0);
    let path = dir.join(format!("{}.jsonl", session.session_id()));
    session.set_path(path.clone());
    session.append_message(&json!({
        "role": "assistant", "content": "done", "provider": "p", "model": "m",
        "timestamp": 1u64,
        "usage": {
            "input": 100, "output": 10, "cacheRead": 5, "cacheWrite": 0,
            "totalTokens": 115,
            "cost": { "input": 0.0, "output": 0.25, "cacheRead": 0.0, "cacheWrite": 0.0, "total": 0.25 }
        }
    }));
    session.rewrite().unwrap();
    let info = crate::session_store::read_session_info(&path).unwrap();
    // The listing reconciles the family before it stamps the row.
    ledger.reconcile_family(&path).unwrap();
    let row = saved_session_row(
        &info,
        &std::collections::HashMap::new(),
        &std::collections::HashMap::new(),
        &ledger,
        &models,
    );
    assert_eq!(
        row["usage"],
        json!({ "inputTokens": 105, "outputTokens": 10, "cacheReadTokens": 5, "cost": 0.25 })
    );
    let summary = saved_session_summary(&info, &ledger);
    assert_eq!(
        summary["usage"],
        json!({ "inputTokens": 105, "outputTokens": 10, "cacheReadTokens": 5, "cost": 0.25 })
    );
    // A draft with no billable work stays bare on both surfaces.
    let mut draft = crate::session_store::SessionFile::create("/tmp", None, 0);
    let draft_path = dir.join(format!("{}.jsonl", draft.session_id()));
    draft.set_path(draft_path.clone());
    draft.rewrite().unwrap();
    let draft_info = crate::session_store::read_session_info(&draft_path).unwrap();
    assert!(saved_session_row(
        &draft_info,
        &std::collections::HashMap::new(),
        &std::collections::HashMap::new(),
        &ledger,
        &models
    )
    .get("usage")
    .is_none());
    assert!(saved_session_summary(&draft_info, &ledger)
        .get("usage")
        .is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

/// The whole catalog row on one fixture that exercises every optional key
/// (name, state, model, thinking level, parent binding, usage): one literal
/// comparison, so any wire change — a key added, renamed, or dropped — fails
/// here first, before any client depends on the new shape.
#[test]
fn saved_session_rows_match_the_catalog_row_golden() {
    let ledger = test_usage_ledger();
    let models = test_models();
    let dir = std::env::temp_dir().join(format!("pa-saved-golden-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut session =
        crate::session_store::SessionFile::create("/repo", Some("/s/parent.jsonl"), 1);
    // The row's id and created timestamp read from the session header: pin
    // both, so the golden stays one literal.
    session.header.id = "golden-session".to_string();
    session.header.timestamp = "2026-09-21T00:00:00.000Z".to_string();
    let path = dir.join("golden-session.jsonl");
    session.set_path(path.clone());
    session.append_session_info("golden name");
    // An assistant message with provider/model later overrides the change,
    // pinning the fold's last-write-wins row.
    session.append_model_change("prime", "superb");
    session.append_thinking_level_change("high");
    session.append_session_state("active");
    session.append_message(&json!({
        "role": "user", "content": "fix the login bug", "timestamp": 1_790_000_000_000_u64
    }));
    session.append_message(&json!({
        "role": "assistant",
        "content": [{ "type": "text", "text": "fixed in auth.rs" }],
        "provider": "p", "model": "m", "timestamp": 1_790_000_060_000_u64,
        "usage": {
            "input": 100, "output": 10, "cacheRead": 5, "cacheWrite": 0,
            "totalTokens": 115,
            "cost": { "input": 0.0, "output": 0.25, "cacheRead": 0.0, "cacheWrite": 0.0, "total": 0.25 }
        }
    }));
    session.rewrite().unwrap();

    let info = crate::session_store::read_session_info(&path).unwrap();
    ledger.reconcile_family(&path).unwrap();
    assert_eq!(
        saved_session_row(
            &info,
            &std::collections::HashMap::new(),
            &std::collections::HashMap::new(),
            &ledger,
            &models
        ),
        json!({
            "path": path.to_string_lossy(),
            "id": "golden-session",
            "cwd": "/repo",
            "rlmDepth": 1,
            "created": "2026-09-21T00:00:00.000Z",
            "modified": "2026-09-21T14:14:20.000Z",
            "messageCount": 2,
            "firstMessage": "fix the login bug",
            "state": { "status": "active" },
            "name": "golden name",
            "parentSessionPath": "/s/parent.jsonl",
            "model": { "provider": "p", "modelId": "m" },
            "contextWindow": 200_000,
            "contextTokens": 115,
            "usage": { "inputTokens": 105, "outputTokens": 10, "cacheReadTokens": 5, "cost": 0.25 },
            "totalUsage": { "inputTokens": 105, "outputTokens": 10, "cacheReadTokens": 5, "cost": 0.25 },
            "thinkingLevel": "high"
        })
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `parentSessionPath` only when one is recorded (TS's `undefined` is omitted), so a
/// non-resident bound session keeps its family edge.
#[test]
fn saved_session_summaries_carry_the_parent_binding() {
    let ledger = test_usage_ledger();
    let dir = std::env::temp_dir().join(format!("pa-saved-binding-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut bound = crate::session_store::SessionFile::create("/tmp", Some("/s/p.jsonl"), 1);
    let bound_path = dir.join(format!("{}.jsonl", bound.session_id()));
    bound.set_path(bound_path.clone());
    bound.append_message(&json!({"role": "user", "content": "hi", "timestamp": 1u64}));
    bound.rewrite().unwrap();
    let bound_info = crate::session_store::read_session_info(&bound_path).unwrap();
    let summary = saved_session_summary(&bound_info, &ledger);
    assert_eq!(
        (summary.get("parentSessionPath"), summary.get("rlmDepth")),
        (Some(&json!("/s/p.jsonl")), Some(&json!(1)))
    );

    let mut root = crate::session_store::SessionFile::create("/tmp", None, 0);
    let root_path = dir.join(format!("{}.jsonl", root.session_id()));
    root.set_path(root_path.clone());
    root.append_message(&json!({"role": "user", "content": "hi", "timestamp": 1u64}));
    root.rewrite().unwrap();
    let root_info = crate::session_store::read_session_info(&root_path).unwrap();
    let summary = saved_session_summary(&root_info, &ledger);
    assert_eq!(
        (summary.get("parentSessionPath"), summary.get("rlmDepth")),
        (None, Some(&json!(0)))
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn worker_probe_fails_at_the_deadline_and_names_the_worker() {
    let dir = std::env::temp_dir().join(format!("pa-probe-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    pa_core::platform::perms::restrict_dir(&dir).unwrap();
    let socket = dir.join("never.sock");
    let expired = tokio::time::Instant::now() - Duration::from_millis(1);
    let error = probe_worker_socket("worker-abc", &socket, expired)
        .await
        .expect_err("expired budget errors");
    assert_eq!(
        error.to_string(),
        "session worker worker-abc did not come up in time"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn worker_probe_accepts_a_live_socket() {
    let dir = Path::new("/tmp").join(format!("pa-probe-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    pa_core::platform::perms::restrict_dir(&dir).unwrap();
    let socket = dir.join("live.sock");
    let listener = pa_types::platform::transport::bind_transport(&socket)
        .await
        .unwrap();
    let deadline = worker_connect_deadline();
    probe_worker_socket("worker-abc", &socket, deadline)
        .await
        .expect("a live worker socket satisfies the probe");
    let _ = std::fs::remove_file(&socket);
    drop(listener);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The spawn admission projects the create config's delegation effort onto
/// the ledger edge, so both wake paths can replay it into the revived
/// child's create (a dropped key would revive the child at the settings
/// default instead of its configured layer).
#[tokio::test]
async fn the_child_admission_records_the_delegation_effort_on_the_edge() {
    let dir = crate::test_support::restricted_temp_dir();
    let agent_dir = dir.path().join("agent");
    let sessions_dir = agent_dir.join("sessions");
    std::fs::create_dir_all(&sessions_dir).unwrap();
    let parent_file = sessions_dir.join("parent.jsonl");
    let child_file = sessions_dir.join("child.jsonl");
    for path in [&parent_file, &child_file] {
        std::fs::write(
            path,
            "{\"type\":\"session\",\"version\":3,\"id\":\"x\",\"timestamp\":\"t\",\"cwd\":\"/c\"}
",
        )
        .unwrap();
    }
    let supervisor = Arc::new(
        Supervisor::new(SupervisorOptions {
            socket_path: dir.path().join("daemon.sock"),
            agent_dir: agent_dir.clone(),
        })
        .unwrap(),
    );
    let command = DaemonCommand::Create {
        id: None,
        session_path: Some(child_file.to_string_lossy().into_owned()),
        continue_recent: None,
        no_session: None,
        name: None,
        config: Some(json!({
            "subagentEffort": "low",
            "parentSessionPath": parent_file.to_string_lossy(),
        })),
        telemetry_disabled: None,
        runtime_metadata: Some(json!({
            "kind": "subagent",
            "rlmChildId": "sub-effort",
            "rlmDepth": 1,
            "parentSessionFile": parent_file.to_string_lossy(),
        })),
        lifecycle: None,
        env: None,
        launch_env: None,
        rest: Map::default(),
    };
    let summary = json!({ "sessionFile": child_file.to_string_lossy() });
    supervisor
        .record_rlm_child_admission(&command, &summary)
        .await
        .expect("the admission records");
    let ledger = supervisor
        .rlm_spawn_ledger_for(None)
        .await
        .expect("the spawn ledger resolves");
    let edges = ledger.edges(false).expect("the recorded edges");
    assert_eq!(edges.len(), 1, "one edge: {edges:?}");
    assert_eq!(
        edges[0].subagent_effort,
        Some(pa_types::ai::SubagentEffort::Low),
        "the edge carries the create config's effort"
    );
    // A create without the key records no effort on the edge.
    let mut plain = command;
    if let DaemonCommand::Create {
        config: Some(config),
        ..
    } = &mut plain
    {
        config
            .as_object_mut()
            .expect("the config object")
            .remove("subagentEffort");
    }
    let plain_summary =
        json!({ "sessionFile": sessions_dir.join("plain.jsonl").to_string_lossy() });
    supervisor
        .record_rlm_child_admission(&plain, &plain_summary)
        .await
        .expect("the plain admission records");
    let edges = ledger.edges(false).expect("the edges after");
    let plain_edge = edges
        .iter()
        .find(|edge| edge.child.ends_with("plain.jsonl"))
        .expect("the plain edge");
    assert_eq!(plain_edge.subagent_effort, None);
}

#[tokio::test]
async fn adoption_settles_then_seeds_the_roster_once() {
    let dir = std::env::temp_dir().join(format!("pa-adopt-seed-{}", uuid::Uuid::new_v4()));
    let agent_dir = dir.join("agent");
    let sessions_dir = agent_dir.join("sessions");
    std::fs::create_dir_all(&sessions_dir).unwrap();
    let root_file = sessions_dir.join("root-1.jsonl");
    let child_file = sessions_dir.join("sub-9.jsonl");
    for path in [&root_file, &child_file] {
        std::fs::write(
            path,
            "{\"type\":\"session\",\"version\":3,\"id\":\"persisted-id\",\"timestamp\":\"t\",\"cwd\":\"/the/real/cwd\"}\n{\"type\":\"model_change\",\"id\":\"m1\",\"parentId\":null,\"timestamp\":\"t\",\"provider\":\"p\",\"modelId\":\"m\"}\n{\"type\":\"thinking_level_change\",\"id\":\"t1\",\"parentId\":\"m1\",\"timestamp\":\"t\",\"thinkingLevel\":\"high\"}\n",
        )
        .unwrap();
    }
    let supervisor = Arc::new(
        Supervisor::new(SupervisorOptions {
            socket_path: dir.join("daemon.sock"),
            agent_dir: agent_dir.clone(),
        })
        .unwrap(),
    );
    let ledger = crate::rlm_ledger::RlmSpawnLedger::new(&agent_dir, &sessions_dir, |_| {});
    ledger
        .append_spawn(&crate::rlm_ledger::RlmSpawnInput {
            child_id: "sub-9".to_string(),
            parent: root_file.to_string_lossy().to_string(),
            child: child_file.to_string_lossy().to_string(),
            depth: 1,
            name: "lane".to_string(),
            factory: None,
            decision_child: false,
            refine_child: false,
            subagent_effort: None,
        })
        .unwrap();
    let descriptor = pa_types::daemon::DaemonWorkerDescriptor {
        version: 1,
        worker_id: "w-root".to_string(),
        pid: 4242,
        process_start_id: None,
        socket_path: "/tmp/none.sock".to_string(),
        recovery_journal_path: "/tmp/none.jsonl".to_string(),
        orphan_process_journal_path: None,
        supervisor_socket_path: "/tmp/none.sock".to_string(),
        authentication_token: "root-token".to_string(),
        worker_instance_id: None,
        root_active_session_id: "w-root".to_string(),
        owner_client_id: None,
        root_session_id: None,
        session_file: Some(root_file.to_string_lossy().to_string()),
        session_dir: Some(sessions_dir.to_string_lossy().to_string()),
        telemetry_disabled: Some(true),
        created_at: "t".to_string(),
        updated_at: "t".to_string(),
        lifecycle: DaemonWorkerLifecycle::Ready,
        create_command: pa_types::daemon::DurableDaemonCreateCommand {
            session_path: None,
            no_session: None,
            rest: Map::default(),
        },
        consecutive_failures: 0,
        stop_requested_at: None,
        archive_on_stop: None,
        last_failure_at: None,
        last_error: None,
        rest: Map::default(),
    };
    supervisor
        .registry
        .insert(ResidentWorker::new(
            "w-root".to_string(),
            descriptor,
            root_file.with_extension("descriptor.json"),
        ))
        .await;

    // Adoption adopts nothing (the descriptor dir is empty) and hands
    // back the boot seed task; the seed publishes the anchored family.
    supervisor
        .adopt_persisted_workers(AdoptionBoot::PlainStartup)
        .await;
    crate::supervisor_roster_seed::tests::drain_pending_seeds_for_tests(&supervisor).await;
    let row = supervisor
        .roster
        .lock()
        .unwrap()
        .entries()
        .into_iter()
        .find(|entry| entry.summary.get("rlmChildId").and_then(Value::as_str) == Some("sub-9"))
        .expect("the boot seed hydrated the family");
    assert_eq!(row.summary["cwd"], "/the/real/cwd");
    assert_eq!(
        row.summary["model"],
        json!({ "provider": "p", "modelId": "m" })
    );
    assert_eq!(row.summary["thinkingLevel"], json!("high"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_create_while_shutting_down_is_refused() {
    let dir = crate::test_support::restricted_temp_dir();
    let options = SupervisorOptions {
        socket_path: dir.path().join("daemon.sock"),
        agent_dir: dir.path().join("agent"),
    };
    let supervisor = Arc::new(Supervisor::new(options).expect("supervisor"));
    supervisor.shutting_down.store(true, Ordering::SeqCst);
    let create = DaemonCommand::Create {
        id: None,
        session_path: None,
        continue_recent: None,
        no_session: None,
        name: None,
        config: None,
        telemetry_disabled: None,
        runtime_metadata: None,
        lifecycle: None,
        env: None,
        launch_env: None,
        rest: Map::default(),
    };
    let refused = supervisor
        .launch_worker(&create, None, RosterFamilySeedOwner::Registration)
        .await
        .err()
        .expect("the shutting-down supervisor accepted a create");
    assert_eq!(
        refused.to_string(),
        "Supervisor is shutting down",
        "the refusal error: {refused:#}"
    );
}

/// A worker registering with a supervisor in its stop pass gets the typed refusal, so its
/// registration loop can tell the stop pass from a rejected identity.
#[tokio::test]
async fn a_stop_pass_refuses_worker_registration_with_the_typed_info() {
    let dir = tempfile::TempDir::new().unwrap();
    let supervisor = Arc::new(
        Supervisor::new(SupervisorOptions {
            socket_path: dir.path().join("daemon.sock"),
            agent_dir: dir.path().join("agent"),
        })
        .expect("supervisor"),
    );
    supervisor.shutting_down.store(true, Ordering::SeqCst);
    let command = DaemonCommand::WorkerRegister {
        id: None,
        active_session_id: "w-late".to_string(),
        session_id: None,
        socket_path: "/tmp/none.sock".to_string(),
        worker_instance_id: String::new(),
        token: "token".to_string(),
        pid: 4242,
        rest: Map::default(),
    };
    let response = supervisor
        .handle_worker_register("r1", "worker_register", &command)
        .await;
    assert_eq!(
        (response.success, response.error_info),
        (
            false,
            Some(pa_types::daemon::DaemonErrorInfo::SupervisorShuttingDown)
        )
    );
}

#[tokio::test]
async fn begin_shutdown_sets_the_accept_exit_after_the_stop_pass() {
    let dir = crate::test_support::restricted_temp_dir();
    let options = SupervisorOptions {
        socket_path: dir.path().join("daemon.sock"),
        agent_dir: dir.path().join("agent"),
    };
    let supervisor = Arc::new(Supervisor::new(options).expect("supervisor"));
    supervisor.shutting_down.store(true, Ordering::SeqCst);
    assert!(
        !supervisor.accept_exit.load(Ordering::SeqCst),
        "the gate alone must not exit the accept loop"
    );
    supervisor.begin_shutdown().await;
    assert!(
        supervisor.accept_exit.load(Ordering::SeqCst),
        "the completed stop pass must exit the accept loop"
    );
}

/// The stop's only `Err` (tombstone persist) leaves the worker untouched and the kill
/// retryable.
#[tokio::test]
async fn a_failed_stop_persist_gates_the_kill_stop_belt() {
    let dir = crate::test_support::restricted_temp_dir();
    let agent_dir = dir.path().join("agent");
    let sessions_dir = agent_dir.join("sessions");
    std::fs::create_dir_all(&sessions_dir).unwrap();
    let session_file = sessions_dir.join("live-1.jsonl");
    std::fs::write(
        &session_file,
        "{\"type\":\"session\",\"version\":3,\"id\":\"live-1\",\"timestamp\":\"t\",\"cwd\":\"/c\"}\n",
    )
    .unwrap();
    // The live child's artifact partition: a ledger delete's belt
    // would sweep it; the gated belt must leave it in place.
    let artifacts = agent_dir.join("session-artifacts").join("live-1");
    std::fs::create_dir_all(&artifacts).unwrap();
    std::fs::write(artifacts.join("scheduled-jobs.json"), "{}").unwrap();
    let supervisor = Arc::new(
        Supervisor::new(SupervisorOptions {
            socket_path: dir.path().join("daemon.sock"),
            agent_dir: agent_dir.clone(),
        })
        .expect("supervisor"),
    );
    let descriptor = pa_types::daemon::DaemonWorkerDescriptor {
        version: 1,
        worker_id: "w-live".to_string(),
        pid: 4242,
        process_start_id: None,
        socket_path: "/tmp/none.sock".to_string(),
        recovery_journal_path: "/tmp/none.jsonl".to_string(),
        orphan_process_journal_path: None,
        supervisor_socket_path: "/tmp/none.sock".to_string(),
        authentication_token: "token".to_string(),
        worker_instance_id: None,
        root_active_session_id: "w-live".to_string(),
        owner_client_id: None,
        root_session_id: Some("live-1".to_string()),
        session_file: Some(session_file.to_string_lossy().to_string()),
        session_dir: Some(sessions_dir.to_string_lossy().to_string()),
        telemetry_disabled: None,
        created_at: "t".to_string(),
        updated_at: "t".to_string(),
        lifecycle: DaemonWorkerLifecycle::Ready,
        create_command: pa_types::daemon::DurableDaemonCreateCommand {
            session_path: None,
            no_session: None,
            rest: Map::default(),
        },
        consecutive_failures: 0,
        stop_requested_at: None,
        archive_on_stop: None,
        last_failure_at: None,
        last_error: None,
        rest: Map::default(),
    };
    // The persist target is a directory: the atomic write's rename cannot land there,
    // so the stop never durably starts.
    let persist_target = sessions_dir.join("w.d");
    std::fs::create_dir(&persist_target).unwrap();
    let resident = ResidentWorker::new("w-live".to_string(), descriptor, persist_target);
    supervisor.registry.insert(resident.clone()).await;

    // A ledger-delete kill (delete_subagent's shape: the rest carries
    // the marker, so the plain-kill path owns it).
    let rest = Map::from_iter([
        ("rlmLedgerDelete".to_string(), json!("user")),
        ("rlmChildId".to_string(), json!("child-1")),
    ]);
    assert!(
        !supervisor.finish_plain_kill_stop(&resident, &rest).await,
        "a failed stop_worker returns false so callers know the stop stays retryable"
    );

    // The stop never started: the resident stays owned (retryable)
    // and the live child's artifacts survive the belt.
    assert!(
        supervisor.registry.get("w-live").await.is_some(),
        "the stop never durably started, so the worker stays owned"
    );
    assert!(
        artifacts.join("scheduled-jobs.json").is_file(),
        "a belt gated behind a failed stop must not sweep a live child's artifacts"
    );
}

/// The durable intent is already on disk, so the stop proceeds instead of aborting.
#[tokio::test]
async fn an_existing_tombstone_carries_the_stop_past_its_failed_re_write() {
    let dir = crate::test_support::restricted_temp_dir();
    let agent_dir = dir.path().join("agent");
    let sessions_dir = agent_dir.join("sessions");
    std::fs::create_dir_all(&sessions_dir).unwrap();
    let supervisor = Arc::new(
        Supervisor::new(SupervisorOptions {
            socket_path: dir.path().join("daemon.sock"),
            agent_dir: agent_dir.clone(),
        })
        .expect("supervisor"),
    );
    let descriptor = pa_types::daemon::DaemonWorkerDescriptor {
        version: 1,
        worker_id: "w-live".to_string(),
        pid: 4242,
        process_start_id: None,
        socket_path: "/tmp/none.sock".to_string(),
        recovery_journal_path: "/tmp/none.jsonl".to_string(),
        orphan_process_journal_path: None,
        supervisor_socket_path: "/tmp/none.sock".to_string(),
        authentication_token: "token".to_string(),
        worker_instance_id: None,
        root_active_session_id: "w-live".to_string(),
        owner_client_id: None,
        root_session_id: Some("live-1".to_string()),
        session_file: None,
        session_dir: Some(sessions_dir.to_string_lossy().to_string()),
        telemetry_disabled: None,
        created_at: "t".to_string(),
        updated_at: "t".to_string(),
        lifecycle: DaemonWorkerLifecycle::Ready,
        create_command: pa_types::daemon::DurableDaemonCreateCommand {
            session_path: None,
            no_session: None,
            rest: Map::default(),
        },
        consecutive_failures: 0,
        // The route-side tombstone the plain kill's pre-route persist
        // wrote before the forward.
        stop_requested_at: Some("2026-09-26T00:00:00Z".to_string()),
        archive_on_stop: Some(true),
        last_failure_at: None,
        last_error: None,
        rest: Map::default(),
    };
    // The persist target is a directory: the tombstone's redundant
    // re-write fails (the rename onto a directory cannot land).
    let persist_target = sessions_dir.join("w.d");
    std::fs::create_dir(&persist_target).unwrap();
    let resident = ResidentWorker::new("w-live".to_string(), descriptor, persist_target);
    supervisor.registry.insert(resident.clone()).await;

    supervisor
        .stop_worker(&resident)
        .await
        .expect("the durable tombstone must carry the stop past its failed re-write");

    assert!(
        supervisor.registry.get("w-live").await.is_none(),
        "the stop completed: the worker left the registry"
    );
    assert!(
        resident.route_state().stop_requested(),
        "the stop is intentional"
    );
}

/// The fake worker holds its `shutdown` reply on a test-controlled settle, so a stop
/// pass that does not wait for the flush barrier fails below.
#[cfg(unix)] // the signal-drain state machine: unix signal source
#[tokio::test]
async fn first_signal_drains_a_settling_turn_and_rejects_new_work() {
    let dir = crate::test_support::restricted_temp_dir();
    let options = SupervisorOptions {
        socket_path: dir.path().join("daemon.sock"),
        agent_dir: dir.path().join("agent"),
    };
    let supervisor = Arc::new(Supervisor::new(options).expect("supervisor"));
    let descriptor: DaemonWorkerDescriptor = serde_json::from_value(serde_json::json!({
        "version": 2,
        "workerId": "w-signal",
        "pid": 0,
        "socketPath": "/tmp/none.sock",
        "recoveryJournalPath": "/tmp/none.jsonl",
        "supervisorSocketPath": "/tmp/none.sock",
        "authenticationToken": "test",
        "rootActiveSessionId": "w-signal",
        "createdAt": "t",
        "updatedAt": "t",
        "lifecycle": "ready",
        "createCommand": {},
        "consecutiveFailures": 0,
    }))
    .expect("descriptor");
    let descriptor_dir = dir.path().join("descriptors");
    std::fs::create_dir_all(&descriptor_dir).unwrap();
    let descriptor_path = descriptor_dir.join("w-signal.descriptor.json");
    let resident = Arc::new(ResidentWorker::new(
        "w-signal".to_string(),
        descriptor,
        descriptor_path.clone(),
    ));
    // The fake worker connection: the routed `shutdown` reply is the flush barrier, held
    // until the test releases the settle. One channel slot is plenty.
    let (cmd_tx, mut cmd_rx) = mpsc::channel::<WorkerRequest>(1);
    resident
        .install_command_channel(resident.begin_connection(), cmd_tx)
        .await;
    let (shutdown_routed_tx, shutdown_routed_rx) = oneshot::channel::<()>();
    let (turn_settled_tx, turn_settled_rx) = oneshot::channel::<()>();
    let (settle_release_tx, settle_release_rx) = oneshot::channel::<()>();
    let pump_resident = Arc::clone(&resident);
    let pump = tokio::spawn(async move {
        let request = cmd_rx.recv().await.expect("the drain routes a command");
        assert_eq!(request.command_type, "shutdown");
        let _ = shutdown_routed_tx.send(());
        settle_release_rx.await.expect("the turn settles first");
        let _ = turn_settled_tx.send(());
        let reply = pump_resident
            .pending
            .lock()
            .await
            .remove(&request.request_id)
            .expect("the routed shutdown holds a reply slot");
        let _ = reply.send(WorkerReply::Typed(crate::protocol::response_success(
            None, "shutdown", None,
        )));
    });
    supervisor.registry.insert(Arc::clone(&resident)).await;
    let mut events = supervisor.events.subscribe();
    let create = DaemonCommand::Create {
        id: None,
        session_path: None,
        continue_recent: None,
        no_session: None,
        name: None,
        config: None,
        telemetry_disabled: None,
        runtime_metadata: None,
        lifecycle: None,
        env: None,
        launch_env: None,
        rest: Map::default(),
    };
    assert!(
        supervisor.begin_signal_drain(),
        "the first signal must start the drain"
    );
    let refused = supervisor
        .launch_worker(&create, None, RosterFamilySeedOwner::Registration)
        .await
        .err()
        .expect("a create during the drain must be rejected");
    assert_eq!(
        refused.to_string(),
        "Supervisor is shutting down",
        "the refusal error: {refused:#}"
    );
    let (routing, closing) = tokio::time::timeout(Duration::from_secs(2), events.recv())
        .await
        .expect("the drain broadcasts daemon_closing")
        .expect("the events channel stays open");
    assert!(
        matches!(routing, ClientRouting::Broadcast),
        "every client learns the closing"
    );
    assert_eq!(
        *closing,
        json!({ "type": "daemon_closing", "reason": "shutdown" })
    );
    tokio::time::timeout(Duration::from_secs(2), shutdown_routed_rx)
        .await
        .expect("the drain routes the worker's shutdown")
        .expect("the routed channel stays open");
    // While the settle is held the pass can never finish, so assert it stays unexited
    // across a polled window: a fire-and-forget drain fails here deterministically,
    // not on one fixed sleep.
    let hold_deadline = std::time::Instant::now() + Duration::from_millis(100);
    while std::time::Instant::now() < hold_deadline {
        assert!(
            !supervisor.accept_exit.load(Ordering::SeqCst),
            "the stop pass must wait for the settling turn"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let _ = settle_release_tx.send(());
    tokio::time::timeout(Duration::from_secs(2), turn_settled_rx)
        .await
        .expect("the turn settles within the drain")
        .expect("the settle channel stays open");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !supervisor.accept_exit.load(Ordering::SeqCst) {
        assert!(
            std::time::Instant::now() < deadline,
            "the completed stop pass must exit the accept loop"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        supervisor.registry.list().await.is_empty(),
        "the drained worker leaves the registry"
    );
    assert!(
        !descriptor_path.exists(),
        "the drained worker's descriptor is retired with it"
    );
    assert!(
        !supervisor.begin_signal_drain(),
        "a second signal while shutting down forces"
    );
    pump.abort();
}

/// A turn-long client route rides TS's 24 h worker-request budget
/// (`WORKER_REQUEST_TIMEOUT_MS`, daemon-supervisor.ts:204), not the
/// invented ten-minute cap: a `prompt_and_wait` whose worker answers a
/// virtual hour later still succeeds.
#[tokio::test(start_paused = true)]
async fn a_prompt_and_wait_route_outlives_the_old_ten_minute_cap() {
    let dir = crate::test_support::restricted_temp_dir();
    let options = SupervisorOptions {
        socket_path: dir.path().join("daemon.sock"),
        agent_dir: dir.path().join("agent"),
    };
    let supervisor = Arc::new(Supervisor::new(options).expect("supervisor"));
    let descriptor: DaemonWorkerDescriptor = serde_json::from_value(serde_json::json!({
        "version": 2,
        "workerId": "w-longroute",
        "pid": 0,
        "socketPath": "/tmp/none.sock",
        "recoveryJournalPath": "/tmp/none.jsonl",
        "supervisorSocketPath": "/tmp/none.sock",
        "authenticationToken": "test",
        "rootActiveSessionId": "w-longroute",
        "createdAt": "t",
        "updatedAt": "t",
        "lifecycle": "ready",
        "createCommand": {},
        "consecutiveFailures": 0,
    }))
    .expect("descriptor");
    let descriptor_dir = dir.path().join("descriptors");
    std::fs::create_dir_all(&descriptor_dir).unwrap();
    let resident = Arc::new(ResidentWorker::new(
        "w-longroute".to_string(),
        descriptor,
        descriptor_dir.join("w-longroute.descriptor.json"),
    ));
    // The fake worker holds the turn for a virtual hour — past the old
    // ten-minute cap, inside the 24 h worker-request budget.
    let (cmd_tx, mut cmd_rx) = mpsc::channel::<WorkerRequest>(1);
    resident
        .install_command_channel(resident.begin_connection(), cmd_tx)
        .await;
    let pump_resident = Arc::clone(&resident);
    tokio::spawn(async move {
        let request = cmd_rx.recv().await.expect("the route lands the prompt");
        tokio::time::sleep(Duration::from_hours(1)).await;
        let reply = pump_resident
            .pending
            .lock()
            .await
            .remove(&request.request_id)
            .expect("the routed prompt holds a reply slot");
        let _ = reply.send(WorkerReply::Typed(crate::protocol::response_success(
            None,
            "prompt_and_wait",
            None,
        )));
    });
    supervisor.registry.insert(Arc::clone(&resident)).await;
    resident.transition(crate::registry::WorkerTransition::SessionReady);
    let (targeted_tx, _targeted_rx) = tokio::sync::mpsc::channel::<Arc<Value>>(16);
    let attached = subscribers::ClientSubscriptions::new("c".to_string(), targeted_tx);
    let command: DaemonCommand = serde_json::from_value(serde_json::json!({
        "type": "prompt_and_wait",
        "activeSessionId": "w-longroute",
        "message": "go",
    }))
    .expect("command");
    let route = {
        let supervisor = Arc::clone(&supervisor);
        tokio::spawn(async move {
            supervisor
                .route_client_command(
                    &command,
                    "c",
                    &attached,
                    "p-1".to_string(),
                    "prompt_and_wait".to_string(),
                    None,
                )
                .await
        })
    };
    let (lines, stop) = route.await.expect("the route task lives");
    assert!(!stop);
    let line = lines.first().expect("the route answers with one line");
    assert_eq!(line["success"], json!(true));
}

/// Every signal that finds a shutdown already in flight is the force
/// request: the drain's own second signal, a signal racing the
/// shutdown command's gate, and a signal racing an update exit - the
/// last without flipping the gate, so the update's
/// descriptor-preserving exit never becomes a terminal stop pass.
#[cfg(unix)] // the signal-drain state machine: unix signal source
#[tokio::test]
async fn a_signal_during_an_in_flight_shutdown_forces() {
    let dir = crate::test_support::restricted_temp_dir();
    let options = SupervisorOptions {
        socket_path: dir.path().join("daemon.sock"),
        agent_dir: dir.path().join("agent"),
    };
    let supervisor = Arc::new(Supervisor::new(options).expect("supervisor"));
    assert!(
        supervisor.begin_signal_drain(),
        "the first signal starts the drain"
    );
    assert!(
        !supervisor.begin_signal_drain(),
        "the second signal forces the exit"
    );

    // A client-command shutdown already flipped the gate: a signal
    // racing it forces.
    let dir = crate::test_support::restricted_temp_dir();
    let options = SupervisorOptions {
        socket_path: dir.path().join("daemon.sock"),
        agent_dir: dir.path().join("agent"),
    };
    let supervisor = Arc::new(Supervisor::new(options).expect("supervisor"));
    supervisor.shutting_down.store(true, Ordering::SeqCst);
    assert!(
        !supervisor.begin_signal_drain(),
        "a signal racing the shutdown command forces"
    );

    // An update exit published accept_exit before the gate: the
    // signal forces without flipping the gate.
    let dir = crate::test_support::restricted_temp_dir();
    let options = SupervisorOptions {
        socket_path: dir.path().join("daemon.sock"),
        agent_dir: dir.path().join("agent"),
    };
    let supervisor = Arc::new(Supervisor::new(options).expect("supervisor"));
    supervisor.accept_exit.store(true, Ordering::SeqCst);
    assert!(
        !supervisor.begin_signal_drain(),
        "a signal racing the update exit forces"
    );
    assert!(
        !supervisor.shutting_down.load(Ordering::SeqCst),
        "the update exit must not become a terminal stop pass"
    );

    // The update's committed stop window: a signal forces without flipping
    // the gate, so the terminal pass can never tombstone and delete the
    // descriptors the successor must adopt.
    let dir = crate::test_support::restricted_temp_dir();
    let options = SupervisorOptions {
        socket_path: dir.path().join("daemon.sock"),
        agent_dir: dir.path().join("agent"),
    };
    let supervisor = Arc::new(Supervisor::new(options).expect("supervisor"));
    let update_id = UpdateId::from("u-signal".to_string());
    let budget = UpdateTimeoutBudget::from_env();
    supervisor
        .update_prepare
        .begin(update_id.clone(), util::now_ms(), &budget);
    supervisor.update_prepare.drain_complete(&update_id);
    supervisor
        .update_prepare
        .snapshot_written(&update_id, util::now_ms(), &budget);
    supervisor.update_prepare.prepare_acked(&update_id);
    supervisor.update_prepare.commit(&update_id);
    assert_eq!(
        supervisor.update_prepare.active_state(),
        Some(PrepareState::Stopping),
        "the transaction reached the committed stop window"
    );
    assert!(
        !supervisor.begin_signal_drain(),
        "a signal racing the committed update stop forces"
    );
    assert!(
        !supervisor.shutting_down.load(Ordering::SeqCst),
        "the committed update stop must not become a terminal stop pass"
    );
}

#[tokio::test]
async fn idle_passivation_requires_the_worker_token() {
    let dir = crate::test_support::restricted_temp_dir();
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    let supervisor = Arc::new(
        Supervisor::new(SupervisorOptions {
            socket_path: dir.path().join("daemon.sock"),
            agent_dir: agent_dir.clone(),
        })
        .expect("supervisor"),
    );
    // An unknown token answers the authentication failure.
    let response = supervisor
        .handle_worker_idle_passivation("c1", "worker_idle_passivation", "no-such-token", Some(1))
        .await;
    assert!(!response.success);
    assert!(
        response
            .error
            .as_deref()
            .unwrap_or("")
            .contains("authentication failed"),
        "the unauthenticated ask is refused: {response:?}"
    );
}

#[tokio::test]
async fn idle_passivation_refuses_a_client_owned_worker() {
    // The owner refusal (TS `canEvictWorker`'s `hasOwnerClient` arm):
    // ownership alone carries it (TS `clientOwned: noSession`). An
    // unowned root passes this gate; with a route in flight, its ask
    // defers instead of stopping the worker underneath it (the e2e
    // drives the pass side end to end).
    let dir = crate::test_support::restricted_temp_dir();
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    let supervisor = Arc::new(
        Supervisor::new(SupervisorOptions {
            socket_path: dir.path().join("daemon.sock"),
            agent_dir: agent_dir.clone(),
        })
        .expect("supervisor"),
    );
    let descriptor = pa_types::daemon::DaemonWorkerDescriptor {
        version: 1,
        worker_id: "w-owned".to_string(),
        pid: 4242,
        process_start_id: None,
        socket_path: "/tmp/none.sock".to_string(),
        recovery_journal_path: "/tmp/none.jsonl".to_string(),
        orphan_process_journal_path: None,
        supervisor_socket_path: "/tmp/none.sock".to_string(),
        authentication_token: "owned-token".to_string(),
        worker_instance_id: None,
        root_active_session_id: "w-owned".to_string(),
        owner_client_id: Some("client-1".to_string()),
        root_session_id: Some("root-1".to_string()),
        session_file: None,
        session_dir: None,
        telemetry_disabled: None,
        created_at: "t".to_string(),
        updated_at: "t".to_string(),
        lifecycle: DaemonWorkerLifecycle::Ready,
        create_command: pa_types::daemon::DurableDaemonCreateCommand {
            session_path: None,
            no_session: None,
            rest: Map::default(),
        },
        consecutive_failures: 0,
        stop_requested_at: None,
        archive_on_stop: None,
        last_failure_at: None,
        last_error: None,
        rest: Map::default(),
    };
    let idle = pa_types::daemon::DaemonWorkerDescriptor {
        worker_id: "w-idle".to_string(),
        authentication_token: "idle-token".to_string(),
        owner_client_id: None,
        ..descriptor.clone()
    };
    let resident = ResidentWorker::new("w-owned".to_string(), descriptor, dir.path().join("w.d"));
    supervisor.registry.insert(resident).await;
    let response = supervisor
        .handle_worker_idle_passivation("c1", "worker_idle_passivation", "owned-token", Some(1))
        .await;
    assert!(!response.success);
    assert!(
        response
            .error
            .as_deref()
            .unwrap_or("")
            .contains("client-owned worker"),
        "the client-owned worker's ask is refused: {response:?}"
    );
    // The eviction fence (TS `withEvictionFence`): a request in flight
    // when the ask arrives defers the passivation — no stop, no
    // tombstone — and the same ask stops the worker once the route
    // drains.
    let resident = ResidentWorker::new("w-idle".to_string(), idle, dir.path().join("w-idle.d"));
    supervisor.registry.insert(resident.clone()).await;
    let in_flight = Arc::clone(&resident.inflight).try_acquire_owned().unwrap();
    supervisor
        .handle_worker_idle_passivation("c3", "worker_idle_passivation", "idle-token", None)
        .await;
    assert!(
        supervisor.registry.get("w-idle").await.is_some(),
        "the deferred ask never stopped the worker"
    );
    assert!(
        resident.descriptor.lock().await.stop_requested_at.is_none(),
        "the deferred ask left no stop tombstone on the live worker"
    );
    drop(in_flight);
    supervisor
        .handle_worker_idle_passivation("c4", "worker_idle_passivation", "idle-token", None)
        .await;
    assert!(
        supervisor.registry.get("w-idle").await.is_none(),
        "the drained worker's ask stops it"
    );
}

#[tokio::test]
async fn a_passivated_row_prompt_joins_an_already_hosting_resident() {
    let dir = crate::test_support::restricted_temp_dir();
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    // The child's file lives in the session-artifacts tree: the saved-session catalog
    // never resolves it, so the wake falls to the roster row.
    let artifacts = agent_dir.join("session-artifacts").join("child-1");
    std::fs::create_dir_all(&artifacts).unwrap();
    let session_file = artifacts.join("child-1.jsonl");
    std::fs::write(
        &session_file,
        "{\"type\":\"session\",\"version\":3,\"id\":\"child-1\",\"timestamp\":\"t\",\"cwd\":\"/c\"}\n",
    )
    .unwrap();
    let supervisor = Arc::new(
        Supervisor::new(SupervisorOptions {
            socket_path: dir.path().join("daemon.sock"),
            agent_dir: agent_dir.clone(),
        })
        .expect("supervisor"),
    );
    // The passive roster row: the active-session id the stripped routing
    // left and the durable session file.
    supervisor.roster.lock().unwrap().write_seeded(
        json!({
            "agentId": "sub-passive-1",
            "type": "subagent",
            "name": "child-1",
            "activeSessionId": "passive-routing-1",
            "sessionFile": session_file.to_string_lossy(),
            "status": "done",
        }),
        false,
    );
    // The concurrent revival's resident: already hosting the row's file.
    let descriptor = pa_types::daemon::DaemonWorkerDescriptor {
        version: 1,
        worker_id: "w-revived".to_string(),
        pid: 4243,
        process_start_id: None,
        socket_path: "/tmp/none.sock".to_string(),
        recovery_journal_path: "/tmp/none.jsonl".to_string(),
        orphan_process_journal_path: None,
        supervisor_socket_path: "/tmp/none.sock".to_string(),
        authentication_token: "token".to_string(),
        worker_instance_id: None,
        root_active_session_id: "w-revived".to_string(),
        owner_client_id: None,
        root_session_id: Some("child-1".to_string()),
        session_file: Some(session_file.to_string_lossy().into_owned()),
        session_dir: Some(artifacts.to_string_lossy().into_owned()),
        telemetry_disabled: None,
        created_at: "t".to_string(),
        updated_at: "t".to_string(),
        lifecycle: DaemonWorkerLifecycle::Ready,
        create_command: pa_types::daemon::DurableDaemonCreateCommand {
            session_path: None,
            no_session: None,
            rest: Map::default(),
        },
        consecutive_failures: 0,
        stop_requested_at: None,
        archive_on_stop: None,
        last_failure_at: None,
        last_error: None,
        rest: Map::default(),
    };
    let resident = ResidentWorker::new("w-revived".to_string(), descriptor, artifacts.join("w.d"));
    supervisor
        .registry
        .insert(std::sync::Arc::clone(&resident))
        .await;
    let before = supervisor.registry.list().await.len();
    // The wake: the roster row resolves, the reuse arm finds the hosting
    // resident, and NO second launch runs.
    let route = supervisor
        .wake_saved_session("passive-routing-1", None)
        .await;
    match route {
        super::routing::WakeRoute::Woken(woken) => {
            assert!(
                std::sync::Arc::ptr_eq(&woken, &resident),
                "the wake must join the already-hosting resident"
            );
        }
        super::routing::WakeRoute::Fallthrough(message) => {
            panic!("expected a woken resident, got the fallthrough: {message}");
        }
    }
    assert_eq!(
        supervisor.registry.list().await.len(),
        before,
        "the reuse arm must not launch a second worker"
    );
}

#[tokio::test]
async fn a_passivated_row_prompt_with_no_rival_falls_through_the_failed_launch() {
    let dir = crate::test_support::restricted_temp_dir();
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    let artifacts = agent_dir.join("session-artifacts").join("child-2");
    std::fs::create_dir_all(&artifacts).unwrap();
    let session_file = artifacts.join("child-2.jsonl");
    std::fs::write(
        &session_file,
        "{\"type\":\"session\",\"version\":3,\"id\":\"child-2\",\"timestamp\":\"t\",\"cwd\":\"/c\"}\n",
    )
    .unwrap();
    let supervisor = Arc::new(
        Supervisor::new(SupervisorOptions {
            socket_path: dir.path().join("daemon.sock"),
            agent_dir: agent_dir.clone(),
        })
        .expect("supervisor"),
    );
    supervisor.roster.lock().unwrap().write_seeded(
        json!({
            "agentId": "sub-passive-2",
            "type": "subagent",
            "name": "child-2",
            "activeSessionId": "passive-routing-2",
            "sessionFile": session_file.to_string_lossy(),
            "status": "done",
        }),
        false,
    );
    // The launch gate: any launch is refused (a deterministic stand-in
    // for the race's losing launch).
    supervisor.shutting_down.store(true, Ordering::SeqCst);
    let route = supervisor
        .wake_saved_session("passive-routing-2", None)
        .await;
    match route {
        super::routing::WakeRoute::Fallthrough(message) => {
            assert!(
                message.contains("shutting down") || message.contains("Unknown active session"),
                "the failed launch must surface, got: {message}"
            );
        }
        super::routing::WakeRoute::Woken(woken) => {
            panic!(
                "expected a fallthrough, got a woken resident: {:?}",
                woken.worker_id
            );
        }
    }
}

#[tokio::test]
async fn a_ledger_delete_of_a_stopped_child_tombstones_without_a_worker() {
    let dir = crate::test_support::restricted_temp_dir();
    let agent_dir = dir.path().join("agent");
    let sessions_dir = agent_dir.join("sessions");
    std::fs::create_dir_all(&sessions_dir).unwrap();
    let supervisor = Arc::new(
        Supervisor::new(SupervisorOptions {
            socket_path: dir.path().join("daemon.sock"),
            agent_dir: agent_dir.clone(),
        })
        .expect("supervisor"),
    );
    // A live ledger edge for a stopped child (the passivation's leftover:
    // the session file survives, the worker is gone).
    let child_file = sessions_dir.join("child-gone.jsonl");
    std::fs::write(
        &child_file,
        "{\"type\":\"session\",\"version\":3,\"id\":\"child-gone\",\"timestamp\":\"t\",\"cwd\":\"/c\"}\n",
    )
    .unwrap();
    // The child's artifact partition exists (the stopped child's leftover):
    // the delete must sweep it exactly like a live child's kill route.
    let artifacts = agent_dir.join("session-artifacts").join("child-gone");
    std::fs::create_dir_all(&artifacts).unwrap();
    std::fs::write(artifacts.join("scheduled-jobs.json"), "{}").unwrap();
    let parent_file = sessions_dir.join("parent.jsonl");
    std::fs::write(&parent_file, "{\"type\":\"session\",\"id\":\"p\"}\n").unwrap();
    let ledger = supervisor
        .rlm_spawn_ledger_for(None)
        .await
        .expect("the spawn ledger resolves");
    ledger
        .append_spawn(&crate::rlm_ledger::RlmSpawnInput {
            child_id: "sub-gone".to_string(),
            parent: parent_file.to_string_lossy().into_owned(),
            child: child_file.to_string_lossy().into_owned(),
            depth: 1,
            name: "parked-worker".to_string(),
            factory: None,
            decision_child: false,
            refine_child: false,
            subagent_effort: None,
        })
        .expect("the spawn edge appends");
    assert_eq!(ledger.live_edges().expect("edges").len(), 1);

    // The parent's delete rides the kill route with the marker; the arm must answer
    // success WITH the tombstone applied.
    let outcome = supervisor
        .tombstone_saved_rlm_child(
            "child-gone",
            Some("sub-gone"),
            crate::rlm_ledger::RlmLedgerDeleteReason::User,
        )
        .await;
    assert!(
        outcome.is_ok(),
        "the stopped child's delete must tombstone: {outcome:?}"
    );
    let edges = ledger.live_edges().expect("edges after");
    assert!(
        edges.is_empty(),
        "the tombstone retires the live edge: {edges:?}"
    );
    let tombstones = ledger.edges(true).expect("tombstones");
    assert_eq!(
        tombstones[0].deleted,
        Some(crate::rlm_ledger::RlmLedgerDeleteReason::User)
    );

    // An unknown selector with no ledger edge is a clean failure (the
    // caller answers the delete error, never a silent success).
    let miss = supervisor
        .tombstone_saved_rlm_child(
            "no-such-child",
            None,
            crate::rlm_ledger::RlmLedgerDeleteReason::User,
        )
        .await;
    assert!(miss.is_err(), "a selector with no edge must not delete");
    // The teardown mirrors the resident delete: the artifact partition is swept and the
    // session file carries the archived state.
    assert!(
        !artifacts.exists(),
        "the deleted child's artifact partition must be swept"
    );
    assert!(
        std::fs::read_to_string(&child_file)
            .expect("the child file survives (archived, not unlinked)")
            .contains("archived"),
        "the stopped child's delete must archive the session file"
    );
}

/// The stopped-child delete settles the roster the way the resident
/// delete does (the D1b composition with the idle passivation): a
/// `rlmLedgerDelete` aimed at an idle-passivated child finds no stop to
/// settle the row, so the delete's own push removes the passivation's
/// lingering unowned row.
#[tokio::test]
async fn the_stopped_childs_delete_removes_its_row() {
    let dir = crate::test_support::restricted_temp_dir();
    let agent_dir = dir.path().join("agent");
    let sessions_dir = agent_dir.join("sessions");
    std::fs::create_dir_all(&sessions_dir).unwrap();
    let supervisor = Arc::new(
        Supervisor::new(SupervisorOptions {
            socket_path: dir.path().join("daemon.sock"),
            agent_dir: agent_dir.clone(),
        })
        .expect("supervisor"),
    );
    // The parent's roster row: the bucket's target.
    let parent_file = sessions_dir.join("parent.jsonl");
    std::fs::write(&parent_file, "{\"type\":\"session\",\"id\":\"p\"}\n").unwrap();
    let parent_row = json!({
        "sessionId": "p",
        "activeSessionId": "p-live",
        "runtimeKind": "top-level",
        "sessionFile": parent_file.to_string_lossy(),
        "sessionName": "parent",
        "status": "idle",
    });
    supervisor.write_roster_summary(&parent_row, None);
    // The idle-passivated child: its transcript lives under
    // session-artifacts (the real RLM-delete shape - the flat catalog
    // never lists it, so the bucket is its only billing surface), one
    // billed assistant turn ($0.30) the delete captures into the
    // tombstone, and the passivation's lingering unowned roster row.
    let child_transcript = agent_dir
        .join("session-artifacts")
        .join("root-1")
        .join("sub-gone")
        .join("sub-gone.jsonl");
    std::fs::create_dir_all(child_transcript.parent().expect("artifact dir")).unwrap();
    {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&child_transcript)
            .expect("open the child transcript");
        writeln!(
            file,
            "{}",
            json!({
                "type": "session", "version": 3, "id": "sub-gone",
                "timestamp": "2026-09-29T00:00:00.000Z", "cwd": "/the/stopped/cwd",
                "parentSession": parent_file.to_string_lossy(), "rlmDepth": 1
            })
        )
        .expect("the child header");
        writeln!(
            file,
            "{}",
            json!({
                "type": "message", "id": "dm1a", "parentId": null,
                "timestamp": "2026-09-29T00:00:02.100Z",
                "message": {
                    "role": "assistant",
                    "content": [{"type": "text", "text": "parked work"}],
                    "timestamp": 2100,
                    "usage": {
                        "input": 60, "output": 6, "cacheRead": 0, "cacheWrite": 0,
                        "totalTokens": 66,
                        "cost": {"input": 0.0, "output": 0.3, "cacheRead": 0.0, "cacheWrite": 0.0, "total": 0.3}
                    }
                }
            })
        )
        .expect("the billed turn");
    }
    let child_row = json!({
        "sessionId": "sub-gone-persisted",
        "activeSessionId": "sub-gone-live",
        "runtimeKind": "subagent",
        "rlmChildId": "sub-gone",
        "rlmDepth": 1,
        "sessionFile": child_transcript.to_string_lossy(),
        "sessionName": "parked-worker",
        "cwd": "/the/stopped/cwd",
        "parentSessionPath": parent_file.to_string_lossy(),
        "status": "done",
        "usage": { "inputTokens": 60, "outputTokens": 6, "cost": 0.3 },
    });
    let child_agent_id = supervisor
        .write_roster_summary(&child_row, None)
        .expect("the child row")
        .agent_id;
    // A live ledger edge for the stopped child (the whole-worker idle
    // stop left the edge behind).
    let ledger = supervisor
        .rlm_spawn_ledger_for(None)
        .await
        .expect("the spawn ledger resolves");
    ledger
        .append_spawn(&crate::rlm_ledger::RlmSpawnInput {
            child_id: "sub-gone".to_string(),
            parent: parent_file.to_string_lossy().into_owned(),
            child: child_transcript.to_string_lossy().into_owned(),
            depth: 1,
            name: "parked-worker".to_string(),
            factory: None,
            decision_child: false,
            refine_child: false,
            subagent_effort: None,
        })
        .expect("the spawn edge appends");
    let mut events = supervisor.events.subscribe();
    // The parent's delete of its stopped child.
    supervisor
        .tombstone_saved_rlm_child(
            "sub-gone",
            Some("sub-gone"),
            crate::rlm_ledger::RlmLedgerDeleteReason::User,
        )
        .await
        .expect("the stopped child's delete tombstones");
    // ONE push removes the lingering row.
    let mut pushes = Vec::new();
    loop {
        match events.try_recv() {
            Ok((ClientRouting::RosterSubscribers, payload)) => pushes.push((*payload).clone()),
            Ok(_) => {}
            Err(
                tokio::sync::broadcast::error::TryRecvError::Empty
                | tokio::sync::broadcast::error::TryRecvError::Closed,
            ) => break,
            Err(tokio::sync::broadcast::error::TryRecvError::Lagged(missed)) => {
                panic!("roster push subscriber lagged by {missed}");
            }
        }
    }
    assert_eq!(
        pushes.len(),
        1,
        "the stopped child's delete settles in one push: {pushes:?}"
    );
    assert_eq!(
        pushes[0]["removed"],
        json!([child_agent_id]),
        "the lingering row is removed in the same push: {pushes:?}"
    );
    assert!(
        supervisor
            .roster
            .lock()
            .unwrap()
            .entries()
            .into_iter()
            .all(|entry| {
                entry.summary.get("rlmChildId").and_then(Value::as_str) != Some("sub-gone")
            }),
        "the deleted child's row is gone from the roster"
    );
}

/// The delete's edge resolution must match BOTH the selector's stem and
/// the explicit child id on the SAME edge (Macroscope's shared-id
/// finding): two live edges sharing a child id never let a delete
/// tombstone the unrelated one.
#[tokio::test]
async fn a_ledger_delete_never_tombstones_an_unrelated_edge_sharing_the_child_id() {
    let dir = crate::test_support::restricted_temp_dir();
    let agent_dir = dir.path().canonicalize().unwrap().join("agent");
    let sessions_dir = agent_dir.join("sessions");
    std::fs::create_dir_all(&sessions_dir).unwrap();
    let supervisor = Arc::new(
        Supervisor::new(SupervisorOptions {
            socket_path: dir.path().join("daemon.sock"),
            agent_dir: agent_dir.clone(),
        })
        .expect("supervisor"),
    );
    let seed = |stem: &str| {
        let file = sessions_dir.join(format!("{stem}.jsonl"));
        std::fs::write(
            &file,
            format!("{{\"type\":\"session\",\"version\":3,\"id\":\"{stem}\",\"timestamp\":\"t\",\"cwd\":\"/c\"}}\n"),
        )
        .unwrap();
        file.to_string_lossy().into_owned()
    };
    let file_a = seed("child-a");
    let file_b = seed("child-b");
    let parent = seed("parent");
    let ledger = supervisor
        .rlm_spawn_ledger_for(None)
        .await
        .expect("the spawn ledger resolves");
    for (child, stem) in [(&file_a, "child-a"), (&file_b, "child-b")] {
        ledger
            .append_spawn(&crate::rlm_ledger::RlmSpawnInput {
                child_id: "sub-shared".to_string(),
                parent: parent.clone(),
                child: child.clone(),
                depth: 1,
                name: stem.to_string(),
                factory: None,
                decision_child: false,
                refine_child: false,
                subagent_effort: None,
            })
            .expect("the spawn edge appends");
    }
    assert_eq!(ledger.live_edges().expect("edges").len(), 2);
    // The delete targets child-a by its stem WITH the shared id: only
    // child-a's edge may retire.
    supervisor
        .tombstone_saved_rlm_child(
            "child-a",
            Some("sub-shared"),
            crate::rlm_ledger::RlmLedgerDeleteReason::User,
        )
        .await
        .expect("the delete resolves the stem-matching edge");
    let live = ledger.live_edges().expect("edges after");
    assert_eq!(
        live.len(),
        1,
        "the unrelated edge sharing the child id must stay live: {live:?}"
    );
    assert_eq!(live[0].child, file_b, "the survivor is child-b's edge");
}

#[tokio::test]
async fn a_ledger_child_wake_joins_an_already_hosting_resident() {
    let dir = crate::test_support::restricted_temp_dir();
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    let artifacts = agent_dir.join("session-artifacts").join("kid-1");
    std::fs::create_dir_all(&artifacts).unwrap();
    let session_file = artifacts.join("kid-1.jsonl");
    std::fs::write(
        &session_file,
        "{\"type\":\"session\",\"version\":3,\"id\":\"kid-1\",\"timestamp\":\"t\",\"cwd\":\"/c\",\"rlmDepth\":1}\n",
    )
    .unwrap();
    let sessions_dir = agent_dir.join("sessions");
    std::fs::create_dir_all(&sessions_dir).unwrap();
    let parent_file = sessions_dir.join("parent.jsonl");
    std::fs::write(&parent_file, "{\"type\":\"session\",\"id\":\"p\"}\n").unwrap();
    let supervisor = Arc::new(
        Supervisor::new(SupervisorOptions {
            socket_path: dir.path().join("daemon.sock"),
            agent_dir: agent_dir.clone(),
        })
        .expect("supervisor"),
    );
    supervisor.roster.lock().unwrap().write_seeded(
        json!({
            "agentId": "sub-kid-1",
            "type": "subagent",
            "name": "kid-1",
            "activeSessionId": "kid-routing-1",
            "sessionFile": session_file.to_string_lossy(),
            "status": "done",
        }),
        false,
    );
    let ledger = supervisor
        .rlm_spawn_ledger_for(None)
        .await
        .expect("the spawn ledger resolves");
    ledger
        .append_spawn(&crate::rlm_ledger::RlmSpawnInput {
            child_id: "sub-kid-1".to_string(),
            parent: parent_file.to_string_lossy().into_owned(),
            child: session_file.to_string_lossy().into_owned(),
            depth: 1,
            name: "kid-1".to_string(),
            factory: None,
            decision_child: false,
            refine_child: false,
            subagent_effort: None,
        })
        .expect("the spawn edge appends");
    // The concurrent revival's resident already hosting the child's file.
    let descriptor = pa_types::daemon::DaemonWorkerDescriptor {
        version: 1,
        worker_id: "w-kid".to_string(),
        pid: 4244,
        process_start_id: None,
        socket_path: "/tmp/none.sock".to_string(),
        recovery_journal_path: "/tmp/none.jsonl".to_string(),
        orphan_process_journal_path: None,
        supervisor_socket_path: "/tmp/none.sock".to_string(),
        authentication_token: "token".to_string(),
        worker_instance_id: None,
        root_active_session_id: "w-kid".to_string(),
        owner_client_id: None,
        root_session_id: Some("kid-1".to_string()),
        session_file: Some(session_file.to_string_lossy().into_owned()),
        session_dir: Some(artifacts.to_string_lossy().into_owned()),
        telemetry_disabled: None,
        created_at: "t".to_string(),
        updated_at: "t".to_string(),
        lifecycle: DaemonWorkerLifecycle::Ready,
        create_command: pa_types::daemon::DurableDaemonCreateCommand {
            session_path: None,
            no_session: None,
            rest: Map::default(),
        },
        consecutive_failures: 0,
        stop_requested_at: None,
        archive_on_stop: None,
        last_failure_at: None,
        last_error: None,
        rest: Map::default(),
    };
    let resident = ResidentWorker::new("w-kid".to_string(), descriptor, artifacts.join("w.d"));
    supervisor
        .registry
        .insert(std::sync::Arc::clone(&resident))
        .await;
    let before = supervisor.registry.list().await.len();
    // The wake by the child's NAME: the catalog misses (the artifacts tree), the ledger
    // matches, and the REUSE arm joins — no second launch.
    let route = supervisor.wake_saved_session("kid-1", None).await;
    match route {
        super::routing::WakeRoute::Woken(woken) => {
            assert!(
                std::sync::Arc::ptr_eq(&woken, &resident),
                "the ledger wake must join the already-hosting resident"
            );
        }
        super::routing::WakeRoute::Fallthrough(message) => {
            panic!("expected a woken resident, got the fallthrough: {message}");
        }
    }
    assert_eq!(
        supervisor.registry.list().await.len(),
        before,
        "the ledger wake's reuse arm must not launch a second worker"
    );
}

/// The daemon's exit sends the partial `daemon event` summary of the
/// current window (the window is under an hour, so no count sent it yet).
#[tokio::test]
async fn the_exit_flush_sends_the_partial_daemon_event_summary() {
    let _env = CleanTelemetryEnv::default();
    let dir = crate::test_support::restricted_temp_dir();
    let supervisor = Supervisor::new(SupervisorOptions {
        socket_path: dir.path().join("daemon.sock"),
        agent_dir: dir.path().join("agent"),
    })
    .expect("supervisor");
    let mock = Arc::new(pa_telemetry::MockSink::new());
    let mut config = pa_telemetry::TelemetryClientConfig::new("install-1");
    config.sinks = vec![mock.clone() as Arc<dyn pa_telemetry::TelemetrySink>];
    *supervisor.telemetry.lock().unwrap() =
        Some(pa_telemetry::TelemetryClient::spawn(config).unwrap());
    supervisor.note_daemon_event("attach", None);
    supervisor.note_daemon_event("attach", None);
    assert!(mock.events().is_empty(), "the window is still open");
    supervisor.flush_telemetry_on_exit().await;
    let events = mock.events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].name, "daemon event");
    assert_eq!(
        events[0].properties.get("kind"),
        Some(&Value::from("summary"))
    );
    assert_eq!(
        events[0].properties.get("attach_count"),
        Some(&Value::from(2))
    );
}

/// The daemon's live gate counts only while telemetry is on: events
/// that fire during a settings opt-out window never ride the summary
/// after a re-enable. The counters skip while off (they are not
/// severed), so the on-period count before the window still reports.
#[tokio::test]
async fn off_window_daemon_events_never_count_into_the_summary() {
    let _env = CleanTelemetryEnv::default();
    let dir = crate::test_support::restricted_temp_dir();
    let agent_dir = dir.path().join("agent");
    let mut settings = pa_core::settings::SettingsManager::create(dir.path(), &agent_dir);
    settings.set_telemetry_enabled(false).unwrap();
    let supervisor = Supervisor::new(SupervisorOptions {
        socket_path: dir.path().join("daemon.sock"),
        agent_dir: agent_dir.clone(),
    })
    .expect("supervisor");
    let mock = Arc::new(pa_telemetry::MockSink::new());
    let mut config = pa_telemetry::TelemetryClientConfig::new("install-1");
    config.sinks = vec![mock.clone() as Arc<dyn pa_telemetry::TelemetrySink>];
    *supervisor.telemetry.lock().unwrap() =
        Some(pa_telemetry::TelemetryClient::spawn(config).unwrap());
    // Off: the event skips, so nothing counts.
    supervisor.note_daemon_event("attach", None);
    settings.set_telemetry_enabled(true).unwrap();
    // Back on: the event counts again.
    supervisor.note_daemon_event("attach", None);
    supervisor.flush_telemetry_on_exit().await;
    let events = mock.events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].name, "daemon event");
    assert_eq!(
        events[0].properties.get("attach_count"),
        Some(&Value::from(1)),
        "the off-window attach never counts"
    );
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 64,
        rng_seed: RngSeed::Fixed(0x1145_2f6a),
        ..ProptestConfig::default()
    })]

    // The live rename ladder: TS `routeClientCommand` wraps the forward in the name reservation.
    #[test]
    fn live_renames_reserve_family_names(
        rows in prop::collection::vec(
            (prop::sample::select(vec!["delta", "kilo"]), 0u32..=2, 0u8..=1),
            1..=4,
        ),
        (requested, pad) in (prop::sample::select(vec!["delta", "kilo"]), any::<bool>()),
        kind in prop::sample::select(vec!["rename", "set_session_name"]),
        pre_reserved in prop::bool::weighted(0.25),
    ) {
        let requested = if pad { format!(" {requested} ") } else { requested.to_string() };
        let trimmed = requested.trim();
        let (_, target_depth, target_parent) = *rows.last().expect("the last row");
        // TS sameAgentSessionNameParent: depth-0 rows share one scope.
        let conflict = rows[..rows.len() - 1].iter().any(|(name, depth, parent)| {
            *name == trimmed
                && *depth == target_depth
                && (target_depth == 0 || *parent == target_parent)
        });
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("the per-case runtime");
        runtime.block_on(async {
            let dir = crate::test_support::restricted_temp_dir();
            let agent_dir = dir.path().join("agent");
            let sessions_dir = agent_dir.join("sessions");
            std::fs::create_dir_all(&sessions_dir).expect("sessions dir");
            let parents = [sessions_dir.join("pa.jsonl"), sessions_dir.join("pb.jsonl")];
            let options = SupervisorOptions { socket_path: dir.path().join("d.sock"), agent_dir };
            let supervisor = Arc::new(Supervisor::new(options).expect("supervisor"));
            let active = format!("r{}-live", rows.len() - 1);
            for (index, (name, depth, parent)) in rows.iter().enumerate() {
                let summary = json!({
                    "sessionId": format!("r{index}"), "activeSessionId": format!("r{index}-live"),
                    "runtimeKind": "subagent", "rlmDepth": depth, "sessionName": name,
                    "parentSessionPath": parents[*parent as usize].to_string_lossy(),
                });
                supervisor.write_roster_summary(&summary, Some(format!("r{index}-live").as_str()));
            }
            let descriptor = serde_json::from_value::<DaemonWorkerDescriptor>(json!({
                "version": 2, "workerId": &active, "pid": 4242, "socketPath": "/tmp/none.sock",
                "recoveryJournalPath": "/tmp/none.jsonl", "supervisorSocketPath": "/tmp/none.sock",
                "authenticationToken": "token", "rootActiveSessionId": &active, "createdAt": "t",
                "updatedAt": "t", "lifecycle": "ready", "createCommand": {},
                "consecutiveFailures": 0,
            }))
            .expect("descriptor");
            let resident = ResidentWorker::new(active.clone(), descriptor, PathBuf::from("none"));
            supervisor.registry.insert(resident.clone()).await;
            // Retired: a forward past the ladder fails fast with WORKER_NOT_CONNECTED.
            resident.transition(crate::registry::WorkerTransition::GiveUp);
            let pre_key = pre_reserved.then(|| {
                let scope = supervisor
                    .live_session_name_scope(&active, trimmed.into())
                    .expect("the target's own roster row");
                let key = reservation_key(&scope);
                supervisor.pending_session_names.lock().unwrap().insert(key.clone());
                key
            });
            let command: DaemonCommand = serde_json::from_value(
                json!({"type": kind, "activeSessionId": &active, "name": &requested}),
            )
            .expect("command");
            let (queue_tx, _queue_rx) = tokio::sync::mpsc::channel(4);
            let attached = subscribers::ClientSubscriptions::new("conn".to_string(), queue_tx);
            let type_name = command_type_name(&command).to_string();
            let (lines, stop) = supervisor
                .route_client_command(&command, "client", &attached, "c1".into(), type_name, None)
                .await;
            prop_assert!(!stop);
            prop_assert_eq!(&lines[0]["success"], &json!(false));
            let expected = if conflict || pre_key.is_some() {
                format!("Agent name \"{trimmed}\" is unavailable: an agent of that name already exists at depth {target_depth} under this parent")
            } else {
                WORKER_NOT_CONNECTED.to_string()
            };
            prop_assert_eq!(lines[0]["error"].as_str(), Some(expected.as_str()));
            let pending = supervisor.pending_session_names.lock().unwrap().clone();
            let expected_pending: std::collections::HashSet<String> = pre_key.into_iter().collect();
            prop_assert_eq!(pending, expected_pending);
            Ok(())
        })?;
    }
}

#[tokio::test]
async fn a_restarted_supervisors_registration_seeds_the_roster_family() {
    let (dir, supervisor, root_file, child_file) =
        crate::supervisor_roster_seed::tests::roster_fixture().await;
    let agent_dir = dir.join("agent");
    crate::supervisor_roster_seed::tests::append_family_edge(
        &agent_dir,
        &agent_dir.join("sessions"),
        "sub-9",
        &root_file,
        &child_file,
    );
    crate::supervisor_roster_seed::tests::register_root_worker(&supervisor, "w-root", &root_file)
        .await;
    let command = DaemonCommand::WorkerRegister {
        id: None,
        active_session_id: "w-root".to_string(),
        session_id: None,
        socket_path: "/tmp/none.sock".to_string(),
        worker_instance_id: String::new(),
        token: "w-root-token".to_string(),
        pid: 4242,
        rest: Map::default(),
    };
    let registered = supervisor
        .handle_worker_register("r1", "worker_register", &command)
        .await;
    assert!(registered.success, "registration refused: {registered:?}");
    assert_eq!(
        registered.data.expect("registration response")["epoch"],
        1,
        "the re-registration is the first under the restarted supervisor"
    );
    crate::supervisor_roster_seed::tests::drain_pending_seeds_for_tests(&supervisor).await;
    let row = crate::supervisor_roster_seed::tests::roster_row_for_child(&supervisor, "sub-9");
    assert_eq!(row.summary["rlmChildId"], "sub-9");
    assert_eq!(
        row.summary["parentSessionPath"],
        root_file.to_string_lossy().to_string()
    );
    assert_eq!(row.summary["runtimeKind"], "subagent");
    assert_eq!(row.worker_id, None, "the seeded row, never a worker's");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn supervisor_catalog_skip_warning_writes_to_daemon_log_once_per_fresh_fetch() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let compiled = pa_models::transports::compiled_models();
    let anthropic = compiled
        .iter()
        .find(|m| m.provider == "anthropic")
        .expect("compiled anthropic");
    let body = serde_json::to_string(&serde_json::json!({
        "schemaVersion": 1,
        "models": [
            {
                "id": "good-sup-model",
                "name": "good-sup-model",
                "api": anthropic.api,
                "provider": anthropic.provider,
                "baseUrl": anthropic.base_url,
                "reasoning": false,
                "input": ["text"],
                "cost": {"input": 1, "output": 2, "cacheRead": 0, "cacheWrite": 0},
                "contextWindow": 128_000,
                "maxTokens": 4_096,
            },
            {
                "id": "bad-sup-neg-cost",
                "name": "bad-sup-neg-cost",
                "api": anthropic.api,
                "provider": anthropic.provider,
                "baseUrl": anthropic.base_url,
                "reasoning": false,
                "input": ["text"],
                "cost": {"input": -1, "output": 2, "cacheRead": 0, "cacheWrite": 0},
                "contextWindow": 128_000,
                "maxTokens": 4_096,
            }
        ]
    }))
    .unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let ok_resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nETag: \"sup-v1\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let not_mod_resp = "HTTP/1.1 304 Not Modified\r\nETag: \"sup-v1\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string();
        for response in [ok_resp, not_mod_resp] {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf).await;
            stream.write_all(response.as_bytes()).await.unwrap();
            stream.shutdown().await.unwrap();
        }
    });

    let dir = crate::test_support::restricted_temp_dir();
    let agent_dir = dir.path().join("agent");
    let socket_path = dir.path().join("daemon.sock");
    let catalog_url = format!("http://{addr}/catalog");
    let catalog = Arc::new(pa_models::ModelCatalog::with_urls(
        Some(agent_dir.join("models")),
        Some(dir.path().to_path_buf()),
        &catalog_url,
        "http://catalog.test/api/v1",
    ));
    pa_core::models::install_catalog(&agent_dir.join("models.json"), Arc::clone(&catalog));

    let supervisor = Supervisor::new(SupervisorOptions {
        socket_path: socket_path.clone(),
        agent_dir: agent_dir.clone(),
    })
    .expect("supervisor");
    supervisor.wire_catalog_warning_sink();

    let fresh = catalog.refresh(true).await.expect("fresh 200");
    assert_eq!(fresh.len(), 1);
    let not_mod = catalog.refresh(true).await.expect("304 keeps snapshot");
    assert_eq!(not_mod.len(), 1);
    server.await.unwrap();

    let log_path = crate::paths::daemon_log_path(&socket_path, &agent_dir);
    let log_text = std::fs::read_to_string(&log_path).expect("daemon log written");
    let matching: Vec<&str> = log_text
        .lines()
        .filter(|line| line.contains("pa-models: catalog refresh skipped"))
        .collect();
    assert_eq!(
        matching.len(),
        1,
        "expected exactly one skip warning in daemon log: {log_text}"
    );
    assert!(
        matching[0].contains(
            "pa-models: catalog refresh skipped 1 invalid of 2 entries (kept=1, sample_ids=[\"bad-sup-neg-cost\"])"
        ),
        "unexpected daemon log line: {}",
        matching[0]
    );
}

/// A usage ledger over a fresh temp agent dir (the saved-row builders stamp from it).
/// A registry whose one custom model (`p/m`) has a 200k context window.
fn test_models() -> pa_core::models::ModelRegistry {
    let agent_dir = std::env::temp_dir().join(format!("pa-models-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::write(
        agent_dir.join("models.json"),
        json!({ "providers": { "p": {
            "baseUrl": "http://localhost:9", "apiKey": "test-key", "api": "openai-completions",
            "models": [{ "id": "m", "name": "M", "contextWindow": 200_000, "maxTokens": 100 }]
        } } })
        .to_string(),
    )
    .unwrap();
    crate::state_getters::worker_model_registry(&agent_dir)
}

fn test_usage_ledger() -> crate::usage_ledger::UsageLedger {
    let agent_dir = std::env::temp_dir().join(format!("pa-usage-{}", uuid::Uuid::new_v4()));
    let spawns = Arc::new(crate::rlm_ledger::RlmSpawnLedger::new(
        &agent_dir,
        &agent_dir.join("sessions"),
        |_| {},
    ));
    crate::usage_ledger::UsageLedger::new(&agent_dir, spawns)
}

/// `include_passive_children=false` serves root rows with cached totals and
/// `descendantCount` from the spawn ledger - no passive-child merge, no
/// child-file opens.
#[tokio::test]
async fn saved_session_listing_without_passive_children_stamps_descendant_count() {
    let root = std::env::temp_dir().join(format!("pa-cold-root-{}", uuid::Uuid::new_v4()));
    let agent = root.join("agent");
    let sessions = agent.join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    // One root session with one ledger-bound child.
    let mut root_session = crate::session_store::SessionFile::create("/tmp", None, 0);
    let root_id = root_session.session_id().to_string();
    let root_path = sessions.join(format!("{root_id}.jsonl"));
    root_session.set_path(root_path.clone());
    root_session.rewrite().unwrap();
    // Passive children live under session-artifacts, not sessions/, so the
    // root scan stays root-only. The ledger edge below is the authority.
    let artifacts = agent
        .join("session-artifacts")
        .join(&root_id)
        .join("rlm-children");
    std::fs::create_dir_all(&artifacts).unwrap();
    let mut child_session = crate::session_store::SessionFile::create(
        "/tmp/sub",
        Some(&root_path.to_string_lossy()),
        1,
    );
    let child_id = child_session.session_id().to_string();
    let child_path = artifacts.join(format!("{child_id}.jsonl"));
    child_session.set_path(child_path.clone());
    child_session.rewrite().unwrap();

    let supervisor = Arc::new(
        Supervisor::new(SupervisorOptions {
            socket_path: root.join("daemon.sock"),
            agent_dir: agent.clone(),
        })
        .expect("supervisor"),
    );
    let ledger = supervisor.rlm_spawn_ledger_for(None).await.unwrap();
    ledger
        .append_spawn(&crate::rlm_ledger::RlmSpawnInput {
            parent: root_path.to_string_lossy().to_string(),
            child: child_path.to_string_lossy().to_string(),
            child_id: child_id.clone(),
            depth: 1,
            name: "worker".to_string(),
            decision_child: false,
            refine_child: false,
            factory: None,
            subagent_effort: None,
        })
        .unwrap();

    let command = DaemonCommand::ListSavedSessions {
        id: None,
        active_session_id: None,
        cwd: Some("/tmp".to_string()),
        session_dir: Some(sessions.to_string_lossy().to_string()),
        scope: Value::Null,
        limit: None,
        cursor: None,
        include_passive_children: Some(false),
        root_session_file: None,
        rest: Map::new(),
    };
    let (stream, mut frames) = mpsc::channel(64);
    let lines = supervisor
        .handle_saved_session_list(&command, "list", &stream)
        .await;
    drop(stream);
    let mut streamed = Vec::new();
    while let Some((bundle, _)) = frames.recv().await {
        for frame in bundle {
            if let Outbound::Line(line) = frame {
                if line["type"] == "session_list_item" {
                    streamed.push(line["session"].clone());
                }
            }
        }
    }
    // One root streams; no passive child row joins it.
    let ids: Vec<&str> = streamed
        .iter()
        .map(|row| row["id"].as_str().unwrap_or(""))
        .collect();
    assert_eq!(
        ids,
        vec![root_id.as_str()],
        "root-only streaming leaves the child behind"
    );
    // The root row carries the ledger-derived descendant count.
    let descendant_count = streamed[0]["descendantCount"]
        .as_u64()
        .expect("descendantCount stamped on the root row");
    assert_eq!(descendant_count, 1);
    // The terminal response matches the stream.
    let sessions_served = lines[0]["data"]["sessions"].as_array().unwrap();
    assert_eq!(&streamed, sessions_served);
    std::fs::remove_dir_all(&root).unwrap();
}

/// `root_session_file` is the targeted family fetch: only this root's
/// passive descendants stream, no root scan runs.
#[tokio::test]
async fn saved_session_listing_targeted_root_fetch_returns_only_that_family() {
    let root = std::env::temp_dir().join(format!("pa-cold-family-{}", uuid::Uuid::new_v4()));
    let agent = root.join("agent");
    let sessions = agent.join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    let mut a_root = crate::session_store::SessionFile::create("/tmp", None, 0);
    let a_root_id = a_root.session_id().to_string();
    let a_path = sessions.join(format!("{a_root_id}.jsonl"));
    a_root.set_path(a_path.clone());
    a_root.rewrite().unwrap();
    let a_artifacts = agent
        .join("session-artifacts")
        .join(&a_root_id)
        .join("rlm-children");
    std::fs::create_dir_all(&a_artifacts).unwrap();
    let mut a_child =
        crate::session_store::SessionFile::create("/tmp/sub", Some(&a_path.to_string_lossy()), 1);
    let a_child_id = a_child.session_id().to_string();
    let a_child_path = a_artifacts.join(format!("{a_child_id}.jsonl"));
    a_child.set_path(a_child_path.clone());
    a_child.rewrite().unwrap();

    let mut b_root = crate::session_store::SessionFile::create("/tmp", None, 0);
    let b_root_id = b_root.session_id().to_string();
    let b_path = sessions.join(format!("{b_root_id}.jsonl"));
    b_root.set_path(b_path.clone());
    b_root.rewrite().unwrap();
    let b_artifacts = agent
        .join("session-artifacts")
        .join(&b_root_id)
        .join("rlm-children");
    std::fs::create_dir_all(&b_artifacts).unwrap();
    let mut b_child =
        crate::session_store::SessionFile::create("/tmp/sub2", Some(&b_path.to_string_lossy()), 1);
    let b_child_id = b_child.session_id().to_string();
    let b_child_path = b_artifacts.join(format!("{b_child_id}.jsonl"));
    b_child.set_path(b_child_path.clone());
    b_child.rewrite().unwrap();

    let supervisor = Arc::new(
        Supervisor::new(SupervisorOptions {
            socket_path: root.join("daemon.sock"),
            agent_dir: agent.clone(),
        })
        .expect("supervisor"),
    );
    let ledger = supervisor.rlm_spawn_ledger_for(None).await.unwrap();
    ledger
        .append_spawn(&crate::rlm_ledger::RlmSpawnInput {
            parent: a_path.to_string_lossy().to_string(),
            child: a_child_path.to_string_lossy().to_string(),
            child_id: a_child_id.clone(),
            depth: 1,
            name: "a-sub".to_string(),
            decision_child: false,
            refine_child: false,
            factory: None,
            subagent_effort: None,
        })
        .unwrap();
    ledger
        .append_spawn(&crate::rlm_ledger::RlmSpawnInput {
            parent: b_path.to_string_lossy().to_string(),
            child: b_child_path.to_string_lossy().to_string(),
            child_id: b_child_id.clone(),
            depth: 1,
            name: "b-sub".to_string(),
            decision_child: false,
            refine_child: false,
            factory: None,
            subagent_effort: None,
        })
        .unwrap();

    let command = DaemonCommand::ListSavedSessions {
        id: None,
        active_session_id: None,
        cwd: Some("/tmp".to_string()),
        session_dir: Some(sessions.to_string_lossy().to_string()),
        scope: Value::Null,
        limit: None,
        cursor: None,
        include_passive_children: None,
        root_session_file: Some(a_path.to_string_lossy().to_string()),
        rest: Map::new(),
    };
    let (stream, mut frames) = mpsc::channel(64);
    let lines = supervisor
        .handle_saved_session_list(&command, "list", &stream)
        .await;
    drop(stream);
    let mut streamed = Vec::new();
    while let Some((bundle, _)) = frames.recv().await {
        for frame in bundle {
            if let Outbound::Line(line) = frame {
                if line["type"] == "session_list_item" {
                    streamed.push(line["session"].clone());
                }
            }
        }
    }
    let ids: Vec<&str> = streamed
        .iter()
        .map(|row| row["id"].as_str().unwrap_or(""))
        .collect();
    assert_eq!(
        ids,
        vec![a_child_id.as_str()],
        "the targeted fetch returns only the named root's family, no root rows"
    );
    let sessions_served = lines[0]["data"]["sessions"].as_array().unwrap();
    assert_eq!(&streamed, sessions_served);
    std::fs::remove_dir_all(&root).unwrap();
}

/// On cold start (no in-memory usage ledger entries), the terminal
/// response stamps `totalUsage` from the compact catalog index sidecar -
/// the stream and the terminal rebuild agree, and the daemon's
/// yet-to-run `reconcile_family` does not overwrite the cached value.
#[tokio::test]
async fn cold_terminal_response_preserves_cached_total_usage_from_catalog_index() {
    use crate::catalog_index::{catalog_entry_of, CatalogEntry, CatalogIndex};
    let root = std::env::temp_dir().join(format!("pa-cold-cached-{}", uuid::Uuid::new_v4()));
    let agent = root.join("agent");
    let sessions = agent.join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    let mut session = crate::session_store::SessionFile::create("/tmp", None, 0);
    let session_id = session.session_id().to_string();
    let path = sessions.join(format!("{session_id}.jsonl"));
    session.set_path(path.clone());
    session.rewrite().unwrap();

    // Seed the catalog-index sidecar with a known `totalUsage`. The
    // daemon's cold open serves this entry without touching the usage
    // ledger, and the terminal response must match the streamed value.
    let info = crate::session_store::read_session_info(&path).unwrap();
    let total = crate::session_usage::SessionUsageSummary {
        input_tokens: 1200,
        output_tokens: 300,
        cache_read_tokens: 100,
        cost: 0.75,
    };
    let own = crate::session_usage::SessionUsageSummary {
        input_tokens: 400,
        output_tokens: 100,
        cache_read_tokens: 20,
        cost: 0.25,
    };
    let meta = std::fs::metadata(&path).unwrap();
    let mut index = CatalogIndex::empty();
    index.upsert(
        &path,
        catalog_entry_of(&meta, info, Some(own.clone()), Some(total.clone())),
    );
    // Sanity: the entry round-trips through load/save.
    index.save(&sessions).unwrap();
    let _ = CatalogIndex::load(&sessions);
    // Suppress dead_code on `CatalogEntry` fields in this test context.
    let _ = CatalogEntry {
        len: 0,
        mtime_ns: 0,
        info: crate::session_store::read_session_info(&path).unwrap(),
        own: None,
        total: None,
    };

    let supervisor = Arc::new(
        Supervisor::new(SupervisorOptions {
            socket_path: root.join("daemon.sock"),
            agent_dir: agent.clone(),
        })
        .expect("supervisor"),
    );
    let command = DaemonCommand::ListSavedSessions {
        id: None,
        active_session_id: None,
        cwd: Some("/tmp".to_string()),
        session_dir: Some(sessions.to_string_lossy().to_string()),
        scope: Value::Null,
        limit: None,
        cursor: None,
        include_passive_children: Some(false),
        root_session_file: None,
        rest: Map::new(),
    };
    let (stream, mut frames) = mpsc::channel(64);
    let lines = supervisor
        .handle_saved_session_list(&command, "list", &stream)
        .await;
    drop(stream);
    let mut streamed = Vec::new();
    while let Some((bundle, _)) = frames.recv().await {
        for frame in bundle {
            if let Outbound::Line(line) = frame {
                if line["type"] == "session_list_item" {
                    streamed.push(line["session"].clone());
                }
            }
        }
    }
    assert_eq!(streamed.len(), 1);
    assert_eq!(
        streamed[0]["totalUsage"],
        json!({
            "inputTokens": 1200u64,
            "outputTokens": 300u64,
            "cacheReadTokens": 100u64,
            "cost": 0.75,
        }),
        "the stream serves the catalog-cached total"
    );
    let sessions_served = lines[0]["data"]["sessions"].as_array().unwrap();
    assert_eq!(
        sessions_served[0]["totalUsage"], streamed[0]["totalUsage"],
        "the terminal rebuild must match the stream (pre-reconcile ledger has no entry for this session)"
    );
    std::fs::remove_dir_all(&root).unwrap();
}
