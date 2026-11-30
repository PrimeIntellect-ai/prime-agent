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
pub const TICK_INTERVAL: Duration = Duration::from_mins(15);

/// The client id the supervisor's `refine` route carries.
const WAKE_SLEEP_CLIENT_ID: &str = "wake-sleep";

/// Observe the trigger for `agent_dir` over the session logs in
/// `sessions_root`, logging the decision when `PA_DAEMON_DEBUG` is set.
#[must_use]
pub fn observe(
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

/// Where a wake-sleep pass runs. The supervisor implements it over its live
/// sessions; implementations only pick and start, while [`tick`] owns the
/// decision and the watermark.
pub(crate) trait PassHost {
    /// The session a pass starts in.
    type Session: Send;

    /// The session the next pass should run in, or `None` when no session
    /// can host one now.
    fn pick_session(&self) -> impl Future<Output = Option<Self::Session>> + Send;

    /// Start one pass in `session`, returning once the refine child is
    /// admitted (not when it finishes).
    fn start_pass(&self, session: Self::Session)
        -> impl Future<Output = anyhow::Result<()>> + Send;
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
    /// The watermark advanced and the pass started.
    Started(Decision),
    /// The watermark advanced but the pass did not start: this cycle is
    /// skipped, never retried.
    StartFailed(String),
}

/// One timer tick at `now_ms`: read the gate, observe, and on `Run` or
/// `IdleFloor` advance the watermark, then start one pass.
///
/// The watermark is saved before the start: it is the lock against a second
/// pass (the next ticks decide `NotYet` under the pass floor), and a crash
/// after it costs one skipped cycle instead of a pass on every tick.
///
/// # Errors
///
/// Error when the measurement task fails or the watermark cannot be saved;
/// no pass starts then.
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
    Watermark::fresh(now_ms).save(agent_dir)?;
    Ok(match host.start_pass(session).await {
        Ok(()) => Tick::Started(decision),
        Err(error) => Tick::StartFailed(format!("{error:#}")),
    })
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

impl PassHost for Supervisor {
    type Session = Arc<ResidentWorker>;

    /// The live session whose log was written most recently.
    async fn pick_session(&self) -> Option<Arc<ResidentWorker>> {
        let mut newest: Option<(std::time::SystemTime, Arc<ResidentWorker>)> = None;
        for resident in self.live_workers_in_creation_order().await {
            let session_file = resident.descriptor.lock().await.session_file.clone();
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

    async fn start_pass(&self, resident: Arc<ResidentWorker>) -> anyhow::Result<()> {
        let active_session_id = resident
            .descriptor
            .lock()
            .await
            .root_active_session_id
            .clone();
        let command = DaemonCommand::Refine {
            id: None,
            active_session_id,
            instructions: None,
            rollback_id: None,
            global: None,
            rest: pa_types::JsonMap::new(),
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
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Mutex;

    use super::*;

    /// 2026-11-27 12:00 UTC: 04:00 at UTC-8, inside quiet hours.
    const NOON: i64 = 1_795_780_800_000;
    const HOUR_MS: i64 = 60 * 60 * 1_000;
    const PACIFIC: i32 = -8 * 60;

    /// A host that records the watermark on disk at each start attempt.
    struct RecordingHost {
        agent_dir: PathBuf,
        has_session: bool,
        starts: Mutex<Vec<Watermark>>,
    }

    impl RecordingHost {
        fn starts(&self) -> Vec<Watermark> {
            self.starts.lock().unwrap().clone()
        }

        fn record_start(&self) -> anyhow::Result<()> {
            let on_disk = std::fs::read_to_string(Watermark::path(&self.agent_dir))?;
            self.starts
                .lock()
                .unwrap()
                .push(serde_json::from_str(&on_disk)?);
            Ok(())
        }
    }

    impl PassHost for RecordingHost {
        type Session = ();

        fn pick_session(&self) -> impl Future<Output = Option<()>> + Send {
            std::future::ready(self.has_session.then_some(()))
        }

        fn start_pass(&self, (): ()) -> impl Future<Output = anyhow::Result<()>> + Send {
            std::future::ready(self.record_start())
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
                ) + "\n",
            )
            .unwrap();
        }
        let host = RecordingHost {
            agent_dir: dir.path().to_path_buf(),
            has_session: true,
            starts: Mutex::new(Vec::new()),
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
            assert_eq!(host.starts(), Vec::new());
            assert_eq!(watermark_bytes(&dir), before);
        }
    }

    #[tokio::test]
    async fn a_due_pass_advances_the_watermark_before_it_starts() {
        let (dir, host) = agent_dir_due(&enabled(0));
        assert_eq!(
            tick(&host, dir.path(), &dir.path().join("sessions"), NOON)
                .await
                .unwrap(),
            Tick::Started(Decision::Run {
                reason: "6 sessions >= 6".to_owned()
            })
        );
        assert_eq!(host.starts(), vec![Watermark::fresh(NOON)]);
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
        assert_eq!(host.starts().len(), 1);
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
        assert_eq!(host.starts(), Vec::new());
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
}
