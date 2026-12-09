//! The guest daemon's relay wake-up mirror for heartbeat jobs.
//!
//! A paused bot's sandbox freezes, so its local scheduler cannot fire. When
//! the bootstrap gives the guest a relay URL, the daemon mirrors the whole
//! heartbeat schedule set (`/heartbeat` and `rlm_heartbeat` jobs alike) of
//! its LIVE sessions to the relay. The relay resumes the sandbox when one is
//! due; the local scheduler remains the only firing path, so this mirror
//! never delivers a prompt and cannot double-fire.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use futures::future::BoxFuture;
use pa_core::cron::{is_heartbeat_cron_job, parse_iso_millis, JobStatus, ScheduleKind};
use serde_json::{json, Value};
use tokio::sync::Mutex;

use super::credentials::GUEST_API_KEY_PLACEHOLDER;
use super::self_pause::{heartbeat_due_soon, SelfPauseConfig};

/// How often the mirror re-reads the schedule set when no change wakes it.
const POLL: Duration = Duration::from_secs(10);
/// How often the supervisor checks the worker-written request file.
const FILE_POLL: Duration = Duration::from_secs(1);
/// The boot mirror waits briefly for the first session artifacts.
const BOOT_DELAY: Duration = Duration::from_secs(3);
/// The mirror request's deadline.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
/// The agent-dir file a worker touches to wake the supervisor's mirror.
const SYNC_REQUEST_FILE: &str = "bot-wakeup-sync.request";

/// The daemon's live session files, as the mirror's liveness filter: a job
/// whose session has no resident worker never fires, so it must neither
/// wake the sandbox nor hold off its pause.
pub(crate) type LiveSessionFiles =
    Arc<dyn Fn() -> BoxFuture<'static, HashSet<String>> + Send + Sync>;

/// The supervisor's sync request file: the self-pause config's directory.
fn sync_request_path() -> Option<PathBuf> {
    let config = std::env::var_os(super::self_pause::SELF_PAUSE_ENV)?;
    PathBuf::from(config)
        .parent()
        .map(|dir| dir.join(SYNC_REQUEST_FILE))
}

/// Wake the guest's mirror after a heartbeat mutation or fire. Session
/// workers and the supervisor are separate processes, so the wake is the
/// request file: the supervisor's loop checks it every second.
pub(crate) fn notify() {
    if let Some(path) = sync_request_path() {
        let _ = std::fs::write(path, crate::util::now_ms().to_string());
    }
}

/// The guest's relay wake-up mirror.
pub(crate) struct WakeupSync {
    config_path: PathBuf,
    agent_dir: PathBuf,
    client: reqwest::Client,
    live_files: LiveSessionFiles,
    /// The last computed wake-up set, mirrored or not: the pause guard
    /// reads it, so a relay outage must not blind the guard to due work.
    last_set: std::sync::Mutex<Vec<Value>>,
    /// The last payload the relay accepted. A failed send leaves it
    /// untouched, so the next poll (or pre-pause sync) retries.
    last_sent: Mutex<Option<String>>,
}

impl WakeupSync {
    /// Build the mirror for one guest daemon; `live_files` answers its
    /// live session files (the liveness filter of the mirrored set).
    pub(crate) fn new(
        config_path: PathBuf,
        agent_dir: PathBuf,
        live_files: LiveSessionFiles,
    ) -> Result<Self> {
        let client = pa_ai::utils::tls::http_client_builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(REQUEST_TIMEOUT)
            .build()
            .map_err(|error| anyhow!("the relay wake-up client could not be built: {error}"))?;
        Ok(Self {
            config_path,
            agent_dir,
            client,
            live_files,
            last_set: std::sync::Mutex::new(Vec::new()),
            last_sent: Mutex::new(None),
        })
    }

    /// Whether any mirrored heartbeat is due within the next tick,
    /// including one the relay woke but the local scheduler has not fired
    /// yet: the pause guard reads the set the mirror last computed, so
    /// the guard and the relay share one filter (and one scan).
    pub(crate) fn due_soon(&self, now_ms: u64) -> bool {
        let set = self.last_set.lock().unwrap();
        heartbeat_due_soon(&set, now_ms)
    }

    /// Mirror the current set to the relay. `Ok(false)` means there is no
    /// relay configured, or the accepted payload is unchanged; `force`
    /// sends even when unchanged (the pre-pause checkpoint).
    pub(crate) async fn sync(&self, force: bool) -> Result<bool> {
        // Serialize the whole snapshot-to-PUT transaction. A background scan
        // must never publish an older snapshot after a pre-pause force sync:
        // the pre-pause sync waits here, then scans the newer state.
        let mut last_sent = self.last_sent.lock().await;
        let Some(config) = SelfPauseConfig::load_from(&self.config_path) else {
            return Ok(false);
        };
        if config.relay_url.trim().is_empty()
            || config.bot_id.is_empty()
            || config.sandbox_id.is_empty()
        {
            return Ok(false);
        }
        let live = (self.live_files)().await;
        let agent_dir = self.agent_dir.clone();
        let wakeups = tokio::task::spawn_blocking(move || wakeup_set(&agent_dir, &live))
            .await
            .context("the relay wake-up scan task failed")?;
        let body = serde_json::to_string(&json!({
            "sandboxId": config.sandbox_id,
            "wakeups": &wakeups,
        }))?;
        // The pause guard reads the computed set even when the relay
        // refuses it: an outage must not blind the guard to due work.
        *self.last_set.lock().unwrap() = wakeups;
        if !force && last_sent.as_deref() == Some(body.as_str()) {
            return Ok(false);
        }
        let endpoint = format!(
            "{}/api/bots/{}/wakeups",
            config.relay_url.trim_end_matches('/'),
            config.bot_id
        );
        let response = self
            .client
            .put(&endpoint)
            .header(
                "Authorization",
                format!("Bearer {GUEST_API_KEY_PLACEHOLDER}"),
            )
            .header("Content-Type", "application/json")
            .body(body.clone())
            .send()
            .await?;
        let status = response.status();
        if !status.is_success() {
            return Err(anyhow!("the relay answered {status}"));
        }
        *last_sent = Some(body);
        Ok(true)
    }

    /// Wake the mirror after the boot delay, then on changes and a poll.
    pub(crate) fn spawn_loop(self: &Arc<Self>) {
        let sync = Arc::clone(self);
        tokio::spawn(sync.run_loop(BOOT_DELAY, POLL));
    }

    /// The loop body, with injectable timings for tests.
    pub(crate) async fn run_loop(self: Arc<Self>, boot_delay: Duration, poll: Duration) {
        tokio::time::sleep(boot_delay).await;
        let request_path = sync_request_path();
        loop {
            // Read the request baseline before the sync: a worker request
            // that lands during it must trigger one more sync afterwards.
            let baseline = request_path
                .as_ref()
                .and_then(|path| std::fs::read_to_string(path).ok());
            if let Err(error) = self.sync(false).await {
                eprintln!("pa-daemon: bots: the relay wake-up sync failed: {error:#}");
            }
            // Keep one poll deadline across the 1s file checks: a file tick
            // must not restart the poll, so a failed PUT still retries.
            let poll_deadline = tokio::time::Instant::now() + poll;
            loop {
                tokio::select! {
                    () = tokio::time::sleep_until(poll_deadline) => break,
                    () = tokio::time::sleep(FILE_POLL) => {
                        let current = request_path
                            .as_ref()
                            .and_then(|path| std::fs::read_to_string(path).ok());
                        if current != baseline {
                            break;
                        }
                    }
                }
            }
        }
    }
}

/// The whole heartbeat set to mirror: every active heartbeat job
/// (`/heartbeat` and `rlm_heartbeat` alike) of a LIVE session in every
/// session artifact partition. Paused, cancelled, and plain cron jobs stay
/// local, and so does a job whose session has no resident worker: a
/// dormant job never fires, so it must neither wake the sandbox nor hold
/// off its pause. `nextRunAt` is unix seconds, rounded up so the relay
/// never wakes the sandbox before the native due time.
pub(crate) fn wakeup_set(agent_dir: &Path, live: &HashSet<String>) -> Vec<Value> {
    let mut wakeups: Vec<Value> = crate::update_roster::scan_all_scheduled_jobs(agent_dir)
        .into_iter()
        .filter(|job| is_heartbeat_cron_job(job) && job.status == JobStatus::Active)
        .filter(|job| {
            live.contains(
                &crate::lease::canonical_session_path(Path::new(&job.session_file))
                    .to_string_lossy()
                    .to_string(),
            )
        })
        .filter_map(|job| {
            let next = job.next_run_at.as_deref().and_then(parse_iso_millis)?;
            let mut entry = json!({
                "id": job.id,
                "nextRunAt": next.div_ceil(1000),
            });
            if job.schedule.kind == ScheduleKind::Cron {
                entry["cron"] = json!(job.schedule.expression);
            }
            Some(entry)
        })
        .collect();
    wakeups.sort_by(|left, right| {
        left["nextRunAt"]
            .as_u64()
            .cmp(&right["nextRunAt"].as_u64())
            .then_with(|| left["id"].as_str().cmp(&right["id"].as_str()))
    });
    wakeups
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use pa_core::cron::store::{
        AgentCronJobStore, CreateAgentCronJobInput, RlmHeartbeatStatusUpdate, RlmHeartbeatUpdate,
    };
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    fn add_rlm(
        store: &AgentCronJobStore,
        live: &str,
        session: &str,
        now: u64,
        schedule: &str,
    ) -> pa_core::cron::AgentCronJob {
        store
            .create_rlm_heartbeat(&CreateAgentCronJobInput {
                active_session_id: live.to_string(),
                session_id: session.to_string(),
                session_file: format!("/w/{session}.jsonl"),
                cwd: "/w".to_string(),
                prompt: "check".to_string(),
                schedule_text: schedule.to_string(),
                now: Some(now),
                ..Default::default()
            })
            .expect("rlm heartbeat")
    }

    fn add_plain(
        store: &AgentCronJobStore,
        live: &str,
        session: &str,
        now: u64,
    ) -> pa_core::cron::AgentCronJob {
        store
            .create(&CreateAgentCronJobInput {
                active_session_id: live.to_string(),
                session_id: session.to_string(),
                session_file: format!("/w/{session}.jsonl"),
                cwd: "/w".to_string(),
                prompt: "plain".to_string(),
                schedule_text: "every 10m".to_string(),
                now: Some(now),
                ..Default::default()
            })
            .expect("plain job")
    }

    fn artifact(root: &Path, session: &str) -> PathBuf {
        root.join("session-artifacts").join(session)
    }

    /// A fixed live-session set: the sessions whose jobs mirror and hold
    /// the pause guard.
    fn live_files_of(files: &[&str]) -> LiveSessionFiles {
        let live: HashSet<String> = files.iter().map(|file| (*file).to_string()).collect();
        Arc::new(move || {
            let live = live.clone();
            Box::pin(async move { live })
        })
    }

    #[test]
    fn the_wakeup_set_is_daemon_wide_and_filters_local_jobs() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        let now = crate::util::now_ms();
        let store = AgentCronJobStore::for_session_artifacts();
        let main = artifact(root, "main");
        // Child sessions nest their artifacts under the parent's partition.
        let child = main.join("session-artifacts").join("child");
        std::fs::create_dir_all(&child).unwrap();
        store.register_session_artifact("main", &main);
        store.register_session_artifact("child", &child);
        // A session with no live worker: its artifacts persist, but its
        // jobs never fire, so they must not wake the sandbox either.
        let dormant_partition = artifact(root, "dormant");
        std::fs::create_dir_all(&dormant_partition).unwrap();
        store.register_session_artifact("dormant", &dormant_partition);

        let interval = add_rlm(&store, "live-main", "main", now, "every 10m");
        let cron = add_rlm(&store, "live-main", "main", now, "*/15 * * * *");
        // A `/heartbeat` job mirrors like an `rlm_heartbeat` one: the pause
        // guard counts both, so the relay must too.
        let user_heartbeat = store
            .create(&CreateAgentCronJobInput {
                active_session_id: "live-main".to_string(),
                session_id: "main".to_string(),
                session_file: "/w/main.jsonl".to_string(),
                cwd: "/w".to_string(),
                prompt: "check".to_string(),
                schedule_text: "every 10m".to_string(),
                source: Some("heartbeat".to_string()),
                now: Some(now),
                ..Default::default()
            })
            .expect("user heartbeat");
        add_plain(&store, "live-main", "main", now);
        let paused = add_rlm(&store, "live-main", "main", now, "every 10m");
        store
            .update_rlm_heartbeat(
                "live-main",
                &paused.id,
                &RlmHeartbeatUpdate {
                    status: Some(RlmHeartbeatStatusUpdate::Pause),
                    now: Some(now + 1),
                    ..Default::default()
                },
            )
            .unwrap();
        let subagent = add_rlm(&store, "live-child", "child", now, "every 5m");
        // A live job overdue by ten minutes still mirrors: it is due, and
        // the local scheduler fires it within a tick or moves it forward.
        let late = add_rlm(
            &store,
            "live-main",
            "main",
            now - 20 * 60 * 1000,
            "every 10m",
        );
        // The dormant session's job never mirrors, however due it is.
        let dormant = add_rlm(&store, "live-dormant", "dormant", now, "every 10m");

        let live: HashSet<String> = ["/w/main.jsonl", "/w/child.jsonl"]
            .into_iter()
            .map(String::from)
            .collect();
        let set = wakeup_set(root, &live);
        assert_eq!(set.len(), 5);
        let ids: BTreeSet<&str> = set
            .iter()
            .filter_map(|entry| entry["id"].as_str())
            .collect();
        assert!(ids.contains(interval.id.as_str()));
        assert!(ids.contains(cron.id.as_str()));
        assert!(ids.contains(user_heartbeat.id.as_str()));
        assert!(ids.contains(subagent.id.as_str()));
        assert!(ids.contains(late.id.as_str()));
        assert!(!ids.contains(paused.id.as_str()));
        assert!(!ids.contains(dormant.id.as_str()));

        let cron_entry = set
            .iter()
            .find(|entry| entry["id"] == json!(cron.id))
            .expect("cron entry");
        assert_eq!(cron_entry["cron"], json!("*/15 * * * *"));
        let interval_entry = set
            .iter()
            .find(|entry| entry["id"] == json!(interval.id))
            .expect("interval entry");
        assert!(interval_entry.get("cron").is_none());
        let expected = now + 10 * 60 * 1000;
        assert_eq!(interval_entry["nextRunAt"], json!(expected.div_ceil(1000)));
    }

    async fn read_request(socket: &mut tokio::net::TcpStream) -> Vec<u8> {
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let read = socket.read(&mut chunk).await.unwrap_or(0);
            if read == 0 {
                break;
            }
            buffer.extend_from_slice(&chunk[..read]);
            if let Some(header_end) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
                let headers = String::from_utf8_lossy(&buffer[..header_end]).to_string();
                let length = headers
                    .lines()
                    .find_map(|line| line.strip_prefix("Content-Length: "))
                    .and_then(|value| value.trim().parse::<usize>().ok())
                    .unwrap_or_default();
                if buffer.len() >= header_end + 4 + length {
                    break;
                }
            }
        }
        buffer
    }

    async fn one_shot_relay() -> (std::net::SocketAddr, tokio::task::JoinHandle<Vec<u8>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let request = read_request(&mut socket).await;
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
            request
        });
        (address, server)
    }

    /// A relay that fails the first PUT and accepts the rest, counting
    /// requests so a test can see the poll retry.
    async fn flaky_relay() -> (
        std::net::SocketAddr,
        Arc<AtomicUsize>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&requests);
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let _ = read_request(&mut socket).await;
                let number = count.fetch_add(1, Ordering::SeqCst) + 1;
                let response = if number == 1 {
                    "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n"
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n"
                };
                let _ = socket.write_all(response.as_bytes()).await;
            }
        });
        (address, requests, task)
    }

    fn write_config(
        dir: &Path,
        address: std::net::SocketAddr,
        bot: &str,
        sandbox: &str,
    ) -> PathBuf {
        let path = dir.join("bot-self-pause.json");
        std::fs::write(
            &path,
            json!({
                "botId": bot,
                "sandboxId": sandbox,
                "relayUrl": format!("http://{address}"),
                "pauseUrl": "",
                "idleMinutes": 10,
            })
            .to_string(),
        )
        .unwrap();
        path
    }

    #[tokio::test]
    async fn the_mirror_puts_the_full_set_with_the_guest_token() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        let now = crate::util::now_ms();
        let store = AgentCronJobStore::for_session_artifacts();
        let main = artifact(root, "main");
        // Child sessions nest their artifacts under the parent's partition.
        let child = main.join("session-artifacts").join("child");
        std::fs::create_dir_all(&child).unwrap();
        store.register_session_artifact("main", &main);
        store.register_session_artifact("child", &child);
        let first = add_rlm(&store, "live-main", "main", now, "every 10m");
        let second = add_rlm(&store, "live-child", "child", now, "every 5m");

        let (address, server) = one_shot_relay().await;
        let config = write_config(root, address, "bot-1", "sbx-1");
        let sync = WakeupSync::new(
            config,
            root.to_path_buf(),
            live_files_of(&["/w/main.jsonl", "/w/child.jsonl"]),
        )
        .unwrap();
        assert!(sync.sync(true).await.unwrap());

        let request = server.await.unwrap();
        let request = String::from_utf8(request).unwrap();
        assert!(
            request.starts_with("PUT /api/bots/bot-1/wakeups "),
            "{request}"
        );
        assert!(request
            .to_ascii_lowercase()
            .contains("authorization: bearer injected-by-platform"));
        let body = request.split("\r\n\r\n").nth(1).unwrap_or_default();
        let body: Value = serde_json::from_str(body.trim_end()).unwrap();
        assert_eq!(body["sandboxId"], json!("sbx-1"));
        let ids: BTreeSet<&str> = body["wakeups"]
            .as_array()
            .expect("wakeups")
            .iter()
            .filter_map(|entry| entry["id"].as_str())
            .collect();
        assert!(ids.contains(first.id.as_str()));
        assert!(ids.contains(second.id.as_str()));
    }

    #[tokio::test]
    async fn the_boot_loop_mirrors_without_a_change() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        let now = crate::util::now_ms();
        let store = AgentCronJobStore::for_session_artifacts();
        let main = artifact(root, "main");
        std::fs::create_dir_all(&main).unwrap();
        store.register_session_artifact("main", &main);
        add_rlm(&store, "live-main", "main", now, "every 10m");

        let (address, server) = one_shot_relay().await;
        let config = write_config(root, address, "bot-1", "sbx-1");
        let sync = Arc::new(
            WakeupSync::new(
                config,
                root.to_path_buf(),
                live_files_of(&["/w/main.jsonl", "/w/child.jsonl"]),
            )
            .unwrap(),
        );
        let loop_task = tokio::spawn(
            Arc::clone(&sync).run_loop(Duration::from_millis(10), Duration::from_secs(3600)),
        );
        let request = tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("the boot mirror sent")
            .unwrap();
        loop_task.abort();
        let request = String::from_utf8(request).unwrap();
        assert!(
            request.starts_with("PUT /api/bots/bot-1/wakeups "),
            "{request}"
        );
    }

    #[tokio::test]
    async fn an_unchanged_set_is_not_sent_twice() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        let now = crate::util::now_ms();
        let store = AgentCronJobStore::for_session_artifacts();
        let main = artifact(root, "main");
        std::fs::create_dir_all(&main).unwrap();
        store.register_session_artifact("main", &main);
        add_rlm(&store, "live-main", "main", now, "every 10m");

        let (address, server) = one_shot_relay().await;
        let config = write_config(root, address, "bot-1", "sbx-1");
        let sync = WakeupSync::new(
            config,
            root.to_path_buf(),
            live_files_of(&["/w/main.jsonl", "/w/child.jsonl"]),
        )
        .unwrap();
        assert!(sync.sync(false).await.unwrap());
        let request = server.await.unwrap();
        assert!(!request.is_empty());
        assert!(!sync.sync(false).await.unwrap(), "unchanged set skipped");
    }

    /// A relay that refuses the PUT still leaves the computed set for the
    /// pause guard: an outage must not blind the guard to due work.
    #[tokio::test]
    async fn a_refused_put_still_feeds_the_pause_guard() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        let now = crate::util::now_ms();
        let store = AgentCronJobStore::for_session_artifacts();
        let main = artifact(root, "main");
        std::fs::create_dir_all(&main).unwrap();
        store.register_session_artifact("main", &main);
        // Due in five seconds: inside the guard's one-tick horizon.
        add_rlm(
            &store,
            "live-main",
            "main",
            now - 10 * 60 * 1000 + 5 * 1000,
            "every 10m",
        );

        let (address, requests, relay) = flaky_relay().await;
        let config = write_config(root, address, "bot-1", "sbx-1");
        let sync = WakeupSync::new(
            config,
            root.to_path_buf(),
            live_files_of(&["/w/main.jsonl"]),
        )
        .unwrap();
        assert!(sync.sync(true).await.is_err(), "the relay refused");
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        assert!(sync.due_soon(now), "the guard sees the due heartbeat");
        relay.abort();
    }

    /// A failed PUT must retry on the poll deadline. The 1s file checks
    /// must not restart that deadline.
    #[tokio::test]
    async fn a_failed_put_retries_on_the_poll_deadline() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        let now = crate::util::now_ms();
        let store = AgentCronJobStore::for_session_artifacts();
        let main = artifact(root, "main");
        std::fs::create_dir_all(&main).unwrap();
        store.register_session_artifact("main", &main);
        add_rlm(&store, "live-main", "main", now, "every 10m");

        let (address, requests, relay) = flaky_relay().await;
        let config = write_config(root, address, "bot-1", "sbx-1");
        let sync = Arc::new(
            WakeupSync::new(
                config,
                root.to_path_buf(),
                live_files_of(&["/w/main.jsonl", "/w/child.jsonl"]),
            )
            .unwrap(),
        );
        // The poll is longer than the 1s file check, so the file check
        // must not restart it.
        let loop_task = tokio::spawn(
            Arc::clone(&sync).run_loop(Duration::from_millis(10), Duration::from_millis(1200)),
        );
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while requests.load(Ordering::SeqCst) == 0 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(requests.load(Ordering::SeqCst), 1, "the boot PUT");
        // A file tick must not restart the poll.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(requests.load(Ordering::SeqCst), 1, "no early retry");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while requests.load(Ordering::SeqCst) < 2 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            requests.load(Ordering::SeqCst),
            2,
            "the poll deadline retried the failed PUT"
        );
        loop_task.abort();
        relay.abort();
    }
}
