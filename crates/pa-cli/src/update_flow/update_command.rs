use std::path::PathBuf;

use anyhow::{Context, Result};
use pa_types::daemon::update_flow::{UpdateState, UpdateStatus, UpdateTimeoutBudget};

use super::intent::{acquire, hand_over, release, status_path_for, AcquireOutcome};
use super::plan::{plan, UpdatePlan};
use super::report::UpdateReport;
use super::status::UPDATE_TELEMETRY_STATE_NAMES;
use super::status::{read_status, StatusWriter};

const TAIL_PROGRESS_TIMEOUT_MS: u64 = 30 * 60_000;
const TAIL_LIVENESS_TIMEOUT_MS: u64 = 180_000;
const TAIL_SWEEP_GRACE_MS: u64 = 60_000;
const TAIL_POLL: std::time::Duration = std::time::Duration::from_millis(50);

pub struct UpdateCommandOptions {
    pub force: bool,
    pub rollback: bool,
    pub channel: Option<pa_core::update::version::UpdateChannel>,
    pub archive: Option<std::path::PathBuf>,
    pub source: Option<String>,
}

/// # Errors
/// Returns an error when the binary is not installer-owned or a phase,
/// the lock, a status write, or the coordinator spawn fails.
pub async fn run_update_command(options: &UpdateCommandOptions) -> Result<i32> {
    let agent_dir = crate::config::get_agent_dir();
    let socket_path = pa_daemon::socket::default_daemon_socket_path();
    let install_root = super::activation_root().map_err(|_| {
        anyhow::anyhow!(
            "This compiled application is not owned by the Prime Agent installer. Update it using its original installer."
        )
    })?;
    let update_id = pa_types::daemon::update_flow::UpdateId::from(uuid::Uuid::now_v7().to_string());
    let status_path = status_path_for(&agent_dir, &socket_path.to_string_lossy());

    match acquire(
        &agent_dir,
        &socket_path.to_string_lossy(),
        &update_id,
        &status_path,
    )? {
        AcquireOutcome::Join { status_path } => {
            let status = tail_status(&status_path).await;
            print_terminal(&status);
            return Ok(i32::from(status.state != UpdateState::Complete));
        }
        AcquireOutcome::Acquired => {}
    }
    let mut writer = StatusWriter::new(&status_path, &update_id, &socket_path.to_string_lossy())?;
    let mut phases = PhaseTelemetry::open();
    writer.set_state(UpdateState::Planning)?;
    let budget = UpdateTimeoutBudget::from_env();
    let download_base = std::env::var("PRIME_AGENT_DOWNLOAD_BASE_URL").ok();
    let planned = if options.archive.is_some() {
        plan_direct(&install_root, options).await
    } else {
        plan(
            &install_root,
            options.force,
            options.rollback,
            options.channel,
            download_base.as_deref(),
        )
        .await
    };
    let (coordinator_exe, candidate_dir) = match planned {
        Ok(UpdatePlan::Update {
            version,
            archive_url,
            archive_sha256,
            base_url,
        }) => {
            phases.target_version = Some(version.clone());
            writer.set_state(UpdateState::Downloading)?;
            phases.phase(writer.current());
            let archive = agent_dir.join(format!("update-{update_id}.tar.gz"));
            pa_core::update::download::download_archive(
                &archive_url,
                &archive_sha256,
                &archive,
                pa_core::update::download::DownloadBudget {
                    total_ms: budget.download_ms,
                    attempts: budget.download_attempts,
                },
                &pa_core::update::release::update_user_agent(version.as_str()),
            )
            .await
            .with_context(|| "the release download failed; the installed version was kept")?;
            writer.set_state(UpdateState::Staged)?;
            phases.phase(writer.current());
            let release_dir = pa_core::update::download::stage_archive(
                &archive,
                &archive_sha256,
                &install_root,
                &version,
                base_url.as_str(),
            )?;
            let _ = std::fs::remove_file(&archive);
            super::swap::validate_candidate(&release_dir.join("prime-agent"), &version).await?;
            (release_dir.join("prime-agent"), release_dir)
        }
        Ok(UpdatePlan::Direct {
            version,
            candidate_dir,
        }) => {
            writer.set_state(UpdateState::Staged)?;
            phases.phase(writer.current());
            super::swap::validate_candidate(&candidate_dir.join("prime-agent"), &version).await?;
            (candidate_dir.join("prime-agent"), candidate_dir)
        }
        Ok(UpdatePlan::Rollback {
            coordinator_exe,
            candidate_dir,
            ..
        }) => {
            writer.set_state(UpdateState::Staged)?;
            (coordinator_exe, candidate_dir)
        }
        Ok(UpdatePlan::Skipped { reason }) => {
            writer.set_state(UpdateState::Skipped)?;
            writer.set_message(Some(reason.clone()))?;
            release(&agent_dir, &socket_path.to_string_lossy())?;
            track_update_completed(writer.current()).await;
            println!("{reason}");
            let interactive_child =
                std::env::var(crate::public_command::SELF_UPDATE_INTERACTIVE_CHILD_ENV).as_deref()
                    == Ok("1");
            return Ok(if interactive_child { 75 } else { 0 });
        }
        Err(error) => {
            writer.set_state(UpdateState::Aborted)?;
            writer.set_message(Some(error.to_string()))?;
            release(&agent_dir, &socket_path.to_string_lossy())?;
            track_update_completed(writer.current()).await;
            anyhow::bail!("{error:#}");
        }
    };

    let mut command = std::process::Command::new(&coordinator_exe);
    command
        .args([
            "update",
            crate::public_command::DAEMON_UPDATE_RESTART_COORDINATOR_FLAG,
            "--daemon-socket",
        ])
        .arg(&socket_path)
        .arg(crate::public_command::DAEMON_UPDATE_RESTART_STATUS_FLAG)
        .arg(&status_path)
        .env(super::coordinator::UPDATE_CANDIDATE_DIR_ENV, &candidate_dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(unix)]
    pa_core::platform::process::set_new_session(&mut command);
    #[cfg(not(unix))]
    pa_core::platform::process::set_new_process_group(&mut command);
    let mut child = command.spawn().with_context(|| {
        format!(
            "spawn the update coordinator at {}",
            coordinator_exe.display()
        )
    })?;
    hand_over(
        &agent_dir,
        &socket_path.to_string_lossy(),
        &update_id,
        u64::from(child.id()),
        &status_path,
    )?;
    let status = tail_status_with(&status_path, Some(&mut child), &mut |observed, _fresh| {
        phases.phase(observed);
        if let Some(line) = phase_status_line(observed.state) {
            println!("{line}");
        }
    })
    .await;
    std::thread::spawn(move || {
        if let Err(error) = child.wait() {
            eprintln!("Warning: could not reap the update coordinator: {error}");
        }
    });
    phases.finish().await;
    track_update_completed(&status).await;
    print_terminal(&status);
    Ok(i32::from(status.state != UpdateState::Complete))
}

async fn plan_direct(
    install_root: &std::path::Path,
    options: &UpdateCommandOptions,
) -> Result<UpdatePlan> {
    let archive = options
        .archive
        .as_deref()
        .context("the direct install needs a release payload")?;
    let source = options.source.as_deref().context(
        "the direct install needs --source <https-url> (recorded as the release's install origin)",
    )?;
    if !archive.exists() {
        anyhow::bail!("the release payload {} does not exist", archive.display());
    }
    if pa_core::update::install::read_installation(
        install_root,
        pa_core::update::install::CURRENT_LAUNCHER,
    )
    .is_err()
    {
        anyhow::bail!(
            "The active launcher does not point at a valid managed release. Repair the installation (reinstall with the published installer) before a direct install."
        );
    }
    let (candidate_dir, version) =
        pa_core::update::download::stage_local_payload(archive, install_root, source).await?;
    Ok(UpdatePlan::Direct {
        version,
        candidate_dir,
    })
}

async fn tail_status(status_path: &std::path::Path) -> UpdateStatus {
    tail_status_with(status_path, None, &mut |_, _| {}).await
}

async fn tail_status_with(
    status_path: &std::path::Path,
    mut coordinator: Option<&mut std::process::Child>,
    observe: &mut dyn FnMut(&UpdateStatus, bool),
) -> UpdateStatus {
    let started = std::time::Instant::now();
    let mut last_liveness = std::time::Instant::now();
    let mut last_epoch: Option<u64> = None;
    let mut last_state: Option<UpdateState> = None;
    let mut missing_since: Option<std::time::Instant> = None;
    loop {
        if let Some(status) = read_status(status_path) {
            if Some(status.epoch) != last_epoch {
                last_epoch = Some(status.epoch);
                last_liveness = std::time::Instant::now();
            }
            missing_since = None;
            if last_state != Some(status.state) {
                let fresh = last_state.is_some();
                last_state = Some(status.state);
                observe(&status, fresh);
            }
            if status.state.is_terminal() {
                return status;
            }
        } else if missing_since.is_none() && last_epoch.is_some() {
            missing_since = Some(std::time::Instant::now());
        }
        if let Some(child) = coordinator.as_deref_mut() {
            match child.try_wait() {
                Ok(Some(exit)) => {
                    if let Some(status) =
                        read_status(status_path).filter(|status| status.state.is_terminal())
                    {
                        return status;
                    }
                    return unreported(
                        status_path,
                        &format!(
                            "the update coordinator exited with {exit} before reporting completion"
                        ),
                    );
                }
                Ok(None) => {}
                Err(error) => {
                    return unreported(
                        status_path,
                        &format!("could not check the update coordinator: {error}"),
                    );
                }
            }
        }
        let swept = missing_since
            .is_some_and(|seen| (seen.elapsed().as_millis() as u64) < TAIL_SWEEP_GRACE_MS);
        if !swept && last_liveness.elapsed().as_millis() as u64 >= TAIL_LIVENESS_TIMEOUT_MS {
            return unreported(
                status_path,
                "the update coordinator stopped reporting liveness",
            );
        }
        if started.elapsed().as_millis() as u64 >= TAIL_PROGRESS_TIMEOUT_MS {
            return unreported(status_path, "timed out waiting for update progress");
        }
        tokio::time::sleep(TAIL_POLL).await;
    }
}

fn unreported(status_path: &std::path::Path, message: &str) -> UpdateStatus {
    let mut status = read_status(status_path).unwrap_or_else(|| UpdateStatus {
        version: 1,
        update_id: pa_types::daemon::update_flow::UpdateId::from(String::new()),
        socket_path: String::new(),
        state: UpdateState::Failed,
        epoch: 0,
        coordinator: None,
        predecessor: None,
        successor: None,
        counts: pa_types::daemon::update_flow::UpdateStatusCounts::default(),
        failures: Vec::new(),
        message: Some(message.to_string()),
        started_at: String::new(),
        updated_at: String::new(),
        heartbeat_at: None,
        rest: serde_json::Map::default(),
    });
    status.state = UpdateState::Failed;
    status.message = Some(message.to_string());
    status
}

fn print_terminal(status: &UpdateStatus) {
    UpdateReport::build(status).print();
    if let Some(message) = &status.message {
        match status.state {
            UpdateState::Complete | UpdateState::Skipped => println!("{message}"),
            _ => eprintln!("{message}"),
        }
    }
}

fn phase_status_line(state: UpdateState) -> Option<&'static str> {
    match state {
        UpdateState::Preparing => Some("Preparing the daemon for the update…"),
        UpdateState::Prepared => Some("Prepared — stopping sessions"),
        UpdateState::Stopping => Some("Stopping sessions gracefully…"),
        UpdateState::Activating | UpdateState::Booting => Some("Activating → booting"),
        UpdateState::Restoring => Some("Restoring sessions…"),
        UpdateState::Rollback => Some("Rolling back"),
        UpdateState::Acquire
        | UpdateState::Join
        | UpdateState::Downloading
        | UpdateState::Staged
        | UpdateState::Stopped
        | UpdateState::Planning
        | UpdateState::Skipped
        | UpdateState::Complete
        | UpdateState::Aborted
        | UpdateState::Failed => None,
    }
}

struct PhaseTelemetry {
    client: Option<pa_telemetry::TelemetryClient>,
    last_observed: Option<std::time::Instant>,
    emitted: Vec<UpdateState>,
    from_version: Option<String>,
    target_version: Option<String>,
}

impl PhaseTelemetry {
    fn open() -> Self {
        let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
        let agent_dir = crate::config::get_agent_dir();
        let settings = pa_core::settings::SettingsManager::create(&cwd, &agent_dir);
        let client = if crate::mode::telemetry_disabled(&settings) {
            None
        } else {
            Some(pa_core::session_engine::telemetry::build_client(
                &settings, &agent_dir,
            ))
        };
        PhaseTelemetry {
            client,
            last_observed: None,
            emitted: Vec::new(),
            from_version: Some(crate::config::version().to_string()),
            target_version: None,
        }
    }

    fn phase(&mut self, status: &UpdateStatus) {
        let Some(client) = &self.client else { return };
        if self.emitted.contains(&status.state) {
            return;
        }
        let v2_stage = installation_stage(status.state);
        let v1_event = phase_event_name(status.state);
        if v2_stage.is_none() && v1_event.is_none() {
            return;
        }
        self.emitted.push(status.state);
        let now = std::time::Instant::now();
        let duration_ms = self
            .last_observed
            .map_or(0, |last| now.duration_since(last).as_millis() as u64);
        self.last_observed = Some(now);
        self.installation_stage(status, duration_ms, v2_stage);
        let Some(event) = v1_event else {
            return;
        };
        let mut properties = pa_telemetry::base_properties("cli");
        properties.set("phase", serde_json::Value::from(event));
        properties.set("duration_ms", serde_json::Value::from(duration_ms));
        if status.state.is_terminal() {
            properties.set(
                "sessions_total",
                serde_json::Value::from(status.counts.total),
            );
            properties.set(
                "sessions_restored",
                serde_json::Value::from(status.counts.restored),
            );
            properties.set(
                "sessions_failed",
                serde_json::Value::from(status.counts.failed),
            );
        }
        client.track(event, properties);
    }

    fn installation_stage(
        &self,
        status: &UpdateStatus,
        duration_ms: u64,
        mapping: Option<(&'static str, &'static str, Option<&'static str>)>,
    ) {
        let Some(client) = &self.client else { return };
        let Some((stage, outcome, reason)) = mapping else {
            return;
        };
        let mut event = pa_telemetry::AgentInstallationStage {
            installation_attempt_id: status.update_id.to_string(),
            installation_action: "update",
            installation_source: "cli",
            stage,
            outcome,
            reason,
            from_version: self.from_version.clone(),
            target_version: self.target_version.clone(),
            observed_version: None,
            duration_ms: Some(duration_ms),
            exit_code: None,
            session_restore_total: None,
            session_restore_failed: None,
        };
        if status.state.is_terminal() {
            event.session_restore_total = Some(status.counts.total);
            event.session_restore_failed = Some(status.counts.failed);
        }
        event.track(client);
    }

    async fn finish(self) {
        if let Some(client) = self.client {
            let _ = client.shutdown().await;
        }
    }
}

fn installation_stage(
    state: UpdateState,
) -> Option<(&'static str, &'static str, Option<&'static str>)> {
    match state {
        UpdateState::Downloading => Some(("download", "started", None)),
        UpdateState::Staged => Some(("verification", "success", None)),
        UpdateState::Preparing => Some(("daemon_restart", "started", None)),
        UpdateState::Prepared => Some(("daemon_restart", "success", None)),
        UpdateState::Stopping => Some(("package_install", "started", None)),
        UpdateState::Activating | UpdateState::Booting => {
            Some(("package_install", "success", None))
        }
        UpdateState::Restoring => Some(("session_restore", "started", None)),
        UpdateState::Complete => Some(("completed", "success", None)),
        UpdateState::Rollback => Some(("completed", "failed", Some("install_failed"))),
        UpdateState::Aborted => Some(("completed", "cancelled", Some("interrupted"))),
        UpdateState::Failed => Some(("completed", "failed", None)),
        UpdateState::Skipped => Some(("completed", "skipped", Some("up_to_date"))),
        UpdateState::Acquire | UpdateState::Join | UpdateState::Stopped | UpdateState::Planning => {
            None
        }
    }
}

fn phase_event_name(state: UpdateState) -> Option<&'static str> {
    match state {
        UpdateState::Downloading => Some("update_download_started"),
        UpdateState::Staged => Some("update_staged"),
        UpdateState::Preparing => Some("update_prepare_started"),
        UpdateState::Prepared => Some("update_prepared"),
        UpdateState::Stopping => Some("update_stopping"),
        UpdateState::Activating | UpdateState::Booting => Some("update_restarting"),
        UpdateState::Restoring => Some("update_restoring"),
        UpdateState::Complete => Some("update_complete"),
        UpdateState::Rollback => Some("update_rollback"),
        UpdateState::Aborted => Some("update_aborted"),
        UpdateState::Failed => Some("update_failed"),
        UpdateState::Acquire
        | UpdateState::Join
        | UpdateState::Stopped
        | UpdateState::Planning
        | UpdateState::Skipped => None,
    }
}

async fn track_update_completed(status: &UpdateStatus) {
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let agent_dir = crate::config::get_agent_dir();
    let settings = pa_core::settings::SettingsManager::create(&cwd, &agent_dir);
    if crate::mode::telemetry_disabled(&settings) {
        return;
    }
    let client = pa_core::session_engine::telemetry::build_client(&settings, &agent_dir);
    let mut properties = pa_telemetry::base_properties("cli");
    properties.set(
        "outcome",
        serde_json::Value::from(
            UPDATE_TELEMETRY_STATE_NAMES
                .iter()
                .find(|(state, _)| *state == status.state)
                .map_or("unknown", |(_, name)| *name),
        ),
    );
    properties.set(
        "sessions_total",
        serde_json::Value::from(status.counts.total),
    );
    properties.set(
        "sessions_restored",
        serde_json::Value::from(status.counts.restored),
    );
    properties.set(
        "sessions_failed",
        serde_json::Value::from(status.counts.failed),
    );
    client.track("update completed", properties);
    let _ = client.shutdown().await;
}

/// # Errors
/// Returns an error when adoption or a status write fails; an invalid
/// invocation is reported on stderr and returns `Ok(1)`.
pub async fn run_coordinator_mode(
    socket_path: PathBuf,
    status_path: PathBuf,
    origin: Option<&str>,
) -> Result<i32> {
    let agent_dir = crate::config::get_agent_dir();
    let restarts_dir = pa_types::daemon::update_flow::update_restarts_dir(&agent_dir);
    if !status_path.starts_with(&restarts_dir) {
        eprintln!("Invalid daemon update restart coordinator invocation.");
        return Ok(1);
    }
    let legacy_handoff = match std::fs::read(&status_path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
        Err(error) => return Err(error.into()),
        Ok(bytes) => {
            let value: serde_json::Value = serde_json::from_slice(&bytes)?;
            value.get("state").is_none()
                && value
                    .get("requestId")
                    .is_some_and(serde_json::Value::is_string)
                && value.get("phase").and_then(serde_json::Value::as_str) == Some("starting")
        }
    };
    if legacy_handoff {
        return super::legacy_restart::run(&socket_path, &status_path, &agent_dir, origin).await;
    }
    let options = super::coordinator::CoordinatorOptions {
        agent_dir,
        socket_path,
        status_path,
        budget: UpdateTimeoutBudget::from_env(),
    };
    let status = super::coordinator::run(&options).await?;
    print_terminal(&status);
    Ok(i32::from(status.state != UpdateState::Complete))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn an_exited_coordinator_fails_without_waiting_for_the_heartbeat_timeout() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("status.json");
        let id = pa_types::daemon::update_flow::UpdateId::from("exited-child".to_string());
        let mut writer = StatusWriter::new(&path, &id, "/tmp/unused-update.sock").unwrap();
        writer.set_state(UpdateState::Planning).unwrap();
        writer.set_state(UpdateState::Downloading).unwrap();
        writer.set_state(UpdateState::Staged).unwrap();
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "exit 7"])
            .spawn()
            .unwrap();
        let observed = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            tail_status_with(&path, Some(&mut child), &mut |_, _| {}),
        )
        .await
        .expect("an exited child must not consume the 180-second liveness budget");
        let exit = child.wait().unwrap();
        let mut expected = writer.current().clone();
        expected.state = UpdateState::Failed;
        expected.message = Some(format!(
            "the update coordinator exited with {exit} before reporting completion"
        ));
        assert_eq!(observed, expected);
    }
}
