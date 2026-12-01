//! The daemon's side of the wake-sleep refinement trigger: the machine's one
//! timer, owned by the supervisor, that observes the trigger every
//! [`TICK_INTERVAL`] and starts a refinement pass when the rule says so.
//!
//! The timer does nothing unless the global `wakeSleep.enabled` setting is
//! `true`. A pass is the refine child a user's `/refine` starts, routed to a
//! live session as the same `refine` command.

use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::bail;
use pa_core::refinement::wake_sleep::{self, Decision, Gate, Observation, Watermark};
use pa_types::daemon::DaemonCommand;

use crate::backpressure::RouteAdmission;
use crate::registry::ResidentWorker;
use crate::supervisor::{client_command_payload, Supervisor, ROUTE_TIMEOUT_MS};

/// How often the supervisor observes the trigger.
const TICK_INTERVAL: Duration = Duration::from_mins(15);

/// The client id the supervisor's `refine` route carries.
const WAKE_SLEEP_CLIENT_ID: &str = "wake-sleep";

/// Observe the trigger for `agent_dir` over the session logs in
/// `sessions_root`, logging the decision when `PA_DAEMON_DEBUG` is set.
#[must_use]
fn observe(
    agent_dir: &Path,
    sessions_root: &Path,
    now_ms: i64,
    utc_offset_minutes: i32,
) -> Observation {
    let observation = wake_sleep::observe(agent_dir, sessions_root, now_ms, utc_offset_minutes);
    if std::env::var_os("PA_DAEMON_DEBUG").is_some() {
        let Observation { decision, scan } = &observation;
        eprintln!(
            "[wake-sleep] {decision:?} volume={:?} skipped={}",
            scan.volume, scan.skipped
        );
    }
    observation
}

/// Outcome of attempting to start one wake-sleep pass atomically in a host
/// session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StartOutcome {
    /// The refine child was admitted.
    Started,
    /// The host session already runs an RLM child or refinement (a manual
    /// `/refine` plan, an earlier pass, or an active subagent); nothing was
    /// admitted.
    Busy,
}

/// Where a wake-sleep pass runs. The supervisor implements it over its live
/// sessions; implementations only pick and start, while [`tick`] owns the
/// decision and the watermark.
pub(crate) trait PassHost {
    /// The session a pass starts in.
    type Session: Send;

    /// The session the next pass should run in, or `None` when no session
    /// can host one now.
    fn pick_session(&self) -> impl Future<Output = Option<Self::Session>> + Send;

    /// Atomically verify that `session` has no conflicting running child or
    /// refinement and admit one pass, returning once the refine child is
    /// admitted (not when it finishes) or [`StartOutcome::Busy`] when the
    /// worker refuses admission.
    fn start_pass(
        &self,
        session: Self::Session,
    ) -> impl Future<Output = anyhow::Result<StartOutcome>> + Send;
}

/// What one tick did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Tick {
    /// `wakeSleep.enabled` is not `true`: nothing was measured.
    Disabled,
    /// Enabled without `wakeSleep.utcOffsetMinutes`: nothing was measured.
    NoUtcOffset,
    /// The rule holds the pass (`NotYet` or `Defer`). Nothing is scheduled:
    /// the next regular tick decides again.
    Held(Decision),
    /// A pass is due but no session can host it; the watermark is unchanged.
    NoHost(Decision),
    /// The host session already runs an RLM child (a manual `/refine` plan
    /// or an earlier pass); the watermark is unchanged and the next tick
    /// decides again.
    Busy(Decision),
    /// The watermark advanced and the pass started.
    Started(Decision),
    /// The watermark advanced but the pass did not start: this cycle is
    /// skipped, never retried.
    StartFailed(String),
}

/// One timer tick at `now_ms`: read the gate, observe, and on `Run` or
/// `IdleFloor` attempt an atomic start in the chosen host session.
///
/// The busy check and refine-child admission happen atomically in the host
/// worker under its refinement spawn lock, so a concurrent manual `/refine`
/// and a wake-sleep pass can never both be admitted. The fresh watermark is
/// persisted before `start_pass` runs so a disk write failure never spawns a
/// child with a stale due watermark; [`StartOutcome::Started`] and start
/// failures keep that saved watermark so the cycle is never retried on every
/// tick, while [`StartOutcome::Busy`] restores the previous watermark
/// (best-effort) so the next tick decides again.
///
/// # Errors
///
/// Error when the measurement task fails or the watermark cannot be saved.
pub(crate) async fn tick<H>(
    host: &H,
    agent_dir: &Path,
    sessions_root: &Path,
    now_ms: i64,
) -> anyhow::Result<Tick>
where
    H: PassHost + Sync,
{
    let utc_offset_minutes = match wake_sleep::gate(agent_dir) {
        Gate::Off => return Ok(Tick::Disabled),
        Gate::NoUtcOffset => return Ok(Tick::NoUtcOffset),
        Gate::On { utc_offset_minutes } => utc_offset_minutes,
    };
    // Start the idle clock on the first enabled tick: `observe` alone reads a
    // fresh watermark at its own `now_ms` every time and never clears the 2 h
    // floor. A saved watermark is left untouched.
    let previous_watermark = Watermark::load_or_init(agent_dir, now_ms)?;
    let (observed_dir, observed_root) = (agent_dir.to_path_buf(), sessions_root.to_path_buf());
    let Observation { decision, .. } = tokio::task::spawn_blocking(move || {
        observe(&observed_dir, &observed_root, now_ms, utc_offset_minutes)
    })
    .await?;
    if !decision.starts_pass() {
        return Ok(Tick::Held(decision));
    }
    let Some(session) = host.pick_session().await else {
        return Ok(Tick::NoHost(decision));
    };
    // Advance the watermark before spawning: if saving fails, return the error
    // immediately without admitting any child.
    Watermark::fresh(now_ms).save(agent_dir)?;
    match host.start_pass(session).await {
        Ok(StartOutcome::Busy) => {
            // Best-effort restore so the next tick retries; if restoring fails,
            // worst case one cycle is skipped rather than re-spawning forever.
            let _ = previous_watermark.save(agent_dir);
            Ok(Tick::Busy(decision))
        }
        Ok(StartOutcome::Started) => Ok(Tick::Started(decision)),
        Err(error) => Ok(Tick::StartFailed(format!("{error:#}"))),
    }
}

impl Supervisor {
    /// The machine's one wake-sleep timer: a tick every [`TICK_INTERVAL`],
    /// the first one interval after boot. Only ticks that do something
    /// (or fail) are logged.
    pub(crate) async fn run_wake_sleep_timer(self: Arc<Self>) {
        let agent_dir = &self.options.agent_dir;
        // `Supervisor::new` already resolved this same path, so it cannot fail here.
        let Ok(sessions_root) = crate::paths::sessions_dir(agent_dir) else {
            return;
        };
        let first = tokio::time::Instant::now() + TICK_INTERVAL;
        let mut ticks = tokio::time::interval_at(first, TICK_INTERVAL);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticks.tick().await;
            let now_ms = i64::try_from(crate::util::now_ms()).unwrap_or(i64::MAX);
            match tick(self.as_ref(), agent_dir, &sessions_root, now_ms).await {
                Ok(Tick::Disabled | Tick::Held(_)) => {}
                Ok(outcome) => self.log_line(&format!("wake-sleep: {outcome:?}")),
                Err(error) => self.log_line(&format!("wake-sleep tick failed: {error:#}")),
            }
        }
    }
}

/// Whether a durable create belongs to a child runtime: an RLM subagent, a
/// refinement child, or any session spawned from a parent path. Such a
/// session cannot host a pass.
fn is_child_create(create: &pa_types::JsonMap) -> bool {
    let kind = create
        .get("runtimeMetadata")
        .and_then(|metadata| metadata.get("kind"))
        .and_then(serde_json::Value::as_str);
    matches!(kind, Some("subagent" | "refine"))
        || create
            .get("parentSessionPath")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|path| !path.is_empty())
}

impl PassHost for Supervisor {
    type Session = Arc<ResidentWorker>;

    /// The live top-level session whose log was written most recently.
    ///
    /// Subagent and refinement children never host a pass: their `refine`
    /// route is refused, and the refusal would come after the watermark was
    /// saved, burning the due cycle.
    async fn pick_session(&self) -> Option<Arc<ResidentWorker>> {
        let mut newest: Option<(std::time::SystemTime, Arc<ResidentWorker>)> = None;
        for resident in self.live_workers_in_creation_order().await {
            let (session_file, is_child) = {
                let descriptor = resident.descriptor.lock().await;
                (
                    descriptor.session_file.clone(),
                    is_child_create(&descriptor.create_command.rest),
                )
            };
            if is_child {
                continue;
            }
            let Some(modified) = session_file
                .and_then(|file| std::fs::metadata(file).ok())
                .and_then(|metadata| metadata.modified().ok())
            else {
                continue;
            };
            if newest.as_ref().is_none_or(|(at, _)| modified > *at) {
                newest = Some((modified, resident));
            }
        }
        newest.map(|(_, resident)| resident)
    }

    async fn start_pass(&self, resident: Arc<ResidentWorker>) -> anyhow::Result<StartOutcome> {
        let active_session_id = resident
            .descriptor
            .lock()
            .await
            .root_active_session_id
            .clone();
        let mut rest = pa_types::JsonMap::new();
        rest.insert("wakeSleep".to_owned(), serde_json::json!(true));
        let command = DaemonCommand::Refine {
            id: None,
            active_session_id,
            instructions: None,
            rollback_id: None,
            global: None,
            rest,
        };
        let (command_type, payload) = client_command_payload(&command, WAKE_SLEEP_CLIENT_ID)?;
        let response = self
            .route_command_typed(
                &resident,
                command_type,
                payload,
                ROUTE_TIMEOUT_MS,
                RouteAdmission::SupervisorInternal,
            )
            .await?;
        if !response.success {
            bail!(response.error.unwrap_or_else(|| "refine failed".to_owned()));
        }
        if response
            .data
            .as_ref()
            .and_then(|data| data.get("busy"))
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
        {
            return Ok(StartOutcome::Busy);
        }
        Ok(StartOutcome::Started)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    /// 2026-11-27 12:00 UTC: 04:00 at UTC-8, inside quiet hours.
    const NOON: i64 = 1_795_780_800_000;
    const HOUR_MS: i64 = 60 * 60 * 1_000;
    const PACIFIC: i32 = -8 * 60;

    /// A host that records admitted starts and simulates busy or failing
    /// atomic worker admission.
    struct RecordingHost {
        has_session: bool,
        busy: bool,
        fail: Option<String>,
        starts: Mutex<usize>,
    }

    impl RecordingHost {
        fn starts(&self) -> usize {
            *self.starts.lock().unwrap()
        }

        fn attempt_start(&self) -> anyhow::Result<StartOutcome> {
            if let Some(error) = &self.fail {
                bail!("{error}");
            }
            if self.busy {
                return Ok(StartOutcome::Busy);
            }
            *self.starts.lock().unwrap() += 1;
            Ok(StartOutcome::Started)
        }
    }

    impl PassHost for RecordingHost {
        type Session = ();

        fn pick_session(&self) -> impl Future<Output = Option<()>> + Send {
            std::future::ready(self.has_session.then_some(()))
        }

        fn start_pass(&self, (): ()) -> impl Future<Output = anyhow::Result<StartOutcome>> + Send {
            std::future::ready(self.attempt_start())
        }
    }

    /// An agent dir with `settings`, a last pass three hours before NOON, and
    /// enough session logs since then to cross the session threshold.
    fn agent_dir_due(settings: &str) -> (tempfile::TempDir, RecordingHost) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("settings.json"), settings).unwrap();
        Watermark::fresh(NOON - 3 * HOUR_MS)
            .save(dir.path())
            .unwrap();
        let sessions = dir.path().join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let at = pa_core::session::manager::format_iso(NOON - HOUR_MS);
        for index in 0..wake_sleep::SESSION_THRESHOLD {
            std::fs::write(
                sessions.join(format!("session-{index}.jsonl")),
                format!(
                    r#"{{"type":"message","timestamp":"{at}","message":{{"role":"assistant"}}}}"#
                ) + "
",
            )
            .unwrap();
        }
        let host = RecordingHost {
            has_session: true,
            busy: false,
            fail: None,
            starts: Mutex::new(0),
        };
        (dir, host)
    }

    fn enabled(utc_offset_minutes: i32) -> String {
        format!(r#"{{"wakeSleep": {{"enabled": true, "utcOffsetMinutes": {utc_offset_minutes}}}}}"#)
    }

    fn watermark_bytes(dir: &tempfile::TempDir) -> Vec<u8> {
        std::fs::read(Watermark::path(dir.path())).unwrap()
    }

    #[tokio::test]
    async fn disabled_never_measures_and_never_starts_a_pass() {
        for settings in [
            "{}",
            r#"{"wakeSleep": {"enabled": false, "utcOffsetMinutes": 0}}"#,
        ] {
            let (dir, host) = agent_dir_due(settings);
            let before = watermark_bytes(&dir);
            assert_eq!(
                tick(&host, dir.path(), &dir.path().join("sessions"), NOON)
                    .await
                    .unwrap(),
                Tick::Disabled
            );
            assert_eq!(host.starts(), 0);
            assert_eq!(watermark_bytes(&dir), before);
        }
    }

    #[tokio::test]
    async fn a_due_pass_starts_and_advances_the_watermark() {
        let (dir, host) = agent_dir_due(&enabled(0));
        assert_eq!(
            tick(&host, dir.path(), &dir.path().join("sessions"), NOON)
                .await
                .unwrap(),
            Tick::Started(Decision::Run {
                reason: "6 sessions >= 6".to_owned()
            })
        );
        assert_eq!(host.starts(), 1);
        assert_eq!(
            Watermark::load(dir.path(), NOON + 1),
            Watermark::fresh(NOON)
        );
    }

    #[tokio::test]
    async fn a_second_tick_while_a_pass_runs_starts_no_other() {
        let (dir, host) = agent_dir_due(&enabled(0));
        assert!(matches!(
            tick(&host, dir.path(), &dir.path().join("sessions"), NOON)
                .await
                .unwrap(),
            Tick::Started(_)
        ));
        let next = NOON + i64::try_from(TICK_INTERVAL.as_millis()).unwrap();
        assert!(matches!(
            tick(&host, dir.path(), &dir.path().join("sessions"), next)
                .await
                .unwrap(),
            Tick::Held(Decision::NotYet { .. })
        ));
        assert_eq!(host.starts(), 1);
    }

    #[tokio::test]
    async fn a_deferred_pass_waits_for_a_regular_tick_after_quiet_hours() {
        let (dir, host) = agent_dir_due(&enabled(PACIFIC));
        let before = watermark_bytes(&dir);
        let eight_am = NOON + 4 * HOUR_MS;
        for now in [NOON, NOON + 60_000] {
            assert_eq!(
                tick(&host, dir.path(), &dir.path().join("sessions"), now)
                    .await
                    .unwrap(),
                Tick::Held(Decision::Defer {
                    until_ms: eight_am,
                    reason: "6 sessions >= 6, deferred past quiet hours".to_owned()
                })
            );
        }
        assert_eq!(host.starts(), 0);
        assert_eq!(watermark_bytes(&dir), before);
        assert!(matches!(
            tick(&host, dir.path(), &dir.path().join("sessions"), eight_am)
                .await
                .unwrap(),
            Tick::Started(_)
        ));
    }

    #[tokio::test]
    async fn a_due_pass_without_a_host_keeps_the_watermark() {
        let (dir, mut host) = agent_dir_due(&enabled(0));
        host.has_session = false;
        let before = watermark_bytes(&dir);
        assert!(matches!(
            tick(&host, dir.path(), &dir.path().join("sessions"), NOON)
                .await
                .unwrap(),
            Tick::NoHost(_)
        ));
        assert_eq!(watermark_bytes(&dir), before);
    }

    #[tokio::test]
    async fn a_running_refinement_holds_the_tick_without_advancing_the_watermark() {
        struct InspectingBusyHost {
            agent_dir: std::path::PathBuf,
            busy: std::sync::atomic::AtomicBool,
            watermark_seen_during_start: Mutex<Option<Watermark>>,
            starts: Mutex<usize>,
        }

        impl PassHost for InspectingBusyHost {
            type Session = ();

            fn pick_session(&self) -> impl Future<Output = Option<()>> + Send {
                std::future::ready(Some(()))
            }

            fn start_pass(
                &self,
                (): (),
            ) -> impl Future<Output = anyhow::Result<StartOutcome>> + Send {
                *self.watermark_seen_during_start.lock().unwrap() =
                    Some(Watermark::load(&self.agent_dir, NOON + 1));
                if self.busy.load(std::sync::atomic::Ordering::SeqCst) {
                    return std::future::ready(Ok(StartOutcome::Busy));
                }
                *self.starts.lock().unwrap() += 1;
                std::future::ready(Ok(StartOutcome::Started))
            }
        }

        let (dir, _unused_host) = agent_dir_due(&enabled(0));
        let host = InspectingBusyHost {
            agent_dir: dir.path().to_path_buf(),
            busy: std::sync::atomic::AtomicBool::new(true),
            watermark_seen_during_start: Mutex::new(None),
            starts: Mutex::new(0),
        };
        let before = watermark_bytes(&dir);
        assert_eq!(
            tick(&host, dir.path(), &dir.path().join("sessions"), NOON)
                .await
                .unwrap(),
            Tick::Busy(Decision::Run {
                reason: "6 sessions >= 6".to_owned()
            })
        );
        assert_eq!(
            *host.watermark_seen_during_start.lock().unwrap(),
            Some(Watermark::fresh(NOON)),
            "fresh watermark must be persisted before start_pass runs"
        );
        assert_eq!(*host.starts.lock().unwrap(), 0);
        assert_eq!(
            watermark_bytes(&dir),
            before,
            "Busy must restore the previous watermark on disk"
        );

        // Once the session is no longer busy, the next tick sees the restored
        // due watermark and starts the pass.
        host.busy.store(false, std::sync::atomic::Ordering::SeqCst);
        let next = NOON + i64::try_from(TICK_INTERVAL.as_millis()).unwrap();
        assert_eq!(
            tick(&host, dir.path(), &dir.path().join("sessions"), next)
                .await
                .unwrap(),
            Tick::Started(Decision::Run {
                reason: "6 sessions >= 6".to_owned()
            })
        );
        assert_eq!(*host.starts.lock().unwrap(), 1);
        assert_eq!(
            Watermark::load(dir.path(), next + 1),
            Watermark::fresh(next)
        );
    }

    #[tokio::test]
    async fn a_failed_watermark_save_prevents_start_pass_from_running() {
        struct BlockSaveOnPickHost {
            watermark_path: std::path::PathBuf,
            start_attempts: Mutex<usize>,
        }

        impl PassHost for BlockSaveOnPickHost {
            type Session = ();

            fn pick_session(&self) -> impl Future<Output = Option<()>> + Send {
                // Replace the watermark file with a non-empty directory after
                // `load_or_init` and `observe` have succeeded so the pre-spawn
                // `Watermark::save` fails on every platform (even as root).
                std::fs::remove_file(&self.watermark_path).unwrap();
                std::fs::create_dir_all(&self.watermark_path).unwrap();
                std::fs::write(self.watermark_path.join("blocker"), b"x").unwrap();
                std::future::ready(Some(()))
            }

            fn start_pass(
                &self,
                (): (),
            ) -> impl Future<Output = anyhow::Result<StartOutcome>> + Send {
                *self.start_attempts.lock().unwrap() += 1;
                std::future::ready(Ok(StartOutcome::Started))
            }
        }

        let (dir, _unused_host) = agent_dir_due(&enabled(0));
        let host = BlockSaveOnPickHost {
            watermark_path: Watermark::path(dir.path()),
            start_attempts: Mutex::new(0),
        };
        let err = tick(&host, dir.path(), &dir.path().join("sessions"), NOON)
            .await
            .expect_err("failed watermark save must error");
        assert!(
            !err.to_string().is_empty(),
            "save error should surface: {err:#}"
        );
        assert_eq!(
            *host.start_attempts.lock().unwrap(),
            0,
            "start_pass must never run when saving the fresh watermark fails"
        );
    }

    #[tokio::test]
    async fn a_failed_start_advances_the_watermark_to_skip_the_cycle() {
        let (dir, mut host) = agent_dir_due(&enabled(0));
        host.fail = Some("worker refine failed".to_owned());
        assert_eq!(
            tick(&host, dir.path(), &dir.path().join("sessions"), NOON)
                .await
                .unwrap(),
            Tick::StartFailed("worker refine failed".to_owned())
        );
        assert_eq!(host.starts(), 0);
        assert_eq!(
            Watermark::load(dir.path(), NOON + 1),
            Watermark::fresh(NOON)
        );
    }

    /// A log of one assistant row per session, every row at `at`.
    fn write_session_logs(sessions: &Path, at: i64) {
        let at = pa_core::session::manager::format_iso(at);
        for index in 0..wake_sleep::SESSION_THRESHOLD {
            std::fs::write(
                sessions.join(format!("session-{index}.jsonl")),
                format!(
                    r#"{{"type":"message","timestamp":"{at}","message":{{"role":"assistant"}}}}"#
                ) + "
",
            )
            .unwrap();
        }
    }

    fn agent_dir_without_watermark(settings: &str) -> (tempfile::TempDir, RecordingHost) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("settings.json"), settings).unwrap();
        std::fs::create_dir_all(dir.path().join("sessions")).unwrap();
        let host = RecordingHost {
            has_session: true,
            busy: false,
            fail: None,
            starts: Mutex::new(0),
        };
        (dir, host)
    }

    #[tokio::test]
    async fn a_missing_watermark_is_saved_once_and_a_later_tick_starts_the_pass() {
        let (dir, host) = agent_dir_without_watermark(&enabled(0));
        let sessions = dir.path().join("sessions");
        write_session_logs(&sessions, NOON - HOUR_MS);
        assert_eq!(
            tick(&host, dir.path(), &sessions, NOON).await.unwrap(),
            Tick::Held(Decision::NotYet {
                reason: "2 h floor: last pass 0 min ago".to_owned()
            })
        );
        // The first enabled tick saved the starting clock, so the next one
        // measures from it instead of resetting the floor again.
        assert_eq!(
            Watermark::load(dir.path(), NOON + 1),
            Watermark::fresh(NOON)
        );
        write_session_logs(&sessions, NOON + HOUR_MS);
        assert_eq!(
            tick(&host, dir.path(), &sessions, NOON + 2 * HOUR_MS)
                .await
                .unwrap(),
            Tick::Started(Decision::Run {
                reason: "6 sessions >= 6".to_owned()
            })
        );
        assert_eq!(host.starts(), 1);
        assert_eq!(
            Watermark::load(dir.path(), NOON + 2 * HOUR_MS + 1),
            Watermark::fresh(NOON + 2 * HOUR_MS)
        );
    }

    fn create(value: &serde_json::Value) -> pa_types::JsonMap {
        value.as_object().unwrap().clone()
    }

    #[test]
    fn child_creates_never_host_a_pass() {
        for value in [
            serde_json::json!({"runtimeMetadata": {"kind": "subagent"}}),
            serde_json::json!({"runtimeMetadata": {"kind": "refine"}}),
            serde_json::json!({"parentSessionPath": "/tmp/parent.jsonl"}),
        ] {
            assert!(is_child_create(&create(&value)), "{value}");
        }
        for value in [
            serde_json::json!({}),
            serde_json::json!({"runtimeMetadata": {"kind": "top-level"}}),
            serde_json::json!({"parentSessionPath": ""}),
        ] {
            assert!(!is_child_create(&create(&value)), "{value}");
        }
    }
}
