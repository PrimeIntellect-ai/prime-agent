//! Boot sweep + roster restore + the dormant scheduled-jobs report (spec §6):
//! the durable truth rehydrates from recovery journals and session files.
//!
//! THE NO-AUTO-RESUME CONTRACT: a boot never creates a worker the user did
//! not ask for; due heartbeats stay dormant (restore never fails the boot).

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Mutex;

use anyhow::{Context, Result};
use pa_types::daemon::update_flow::DaemonUpdateResume;
use pa_types::daemon::update_flow::{
    legacy_update_restart_status, legacy_update_restarts_dir, socket_update_dir, UpdateRoster,
    UpdateRosterSession, UpdateStatusCounts, UpdateStatusFailure, UPDATE_ROSTER_ENV,
};
use pa_types::daemon::{DaemonCommand, UpdateId};
use serde_json::json;
use tokio::sync::Notify;

use crate::backpressure::RouteAdmission;
use crate::registry::ResidentWorker;
use crate::supervisor::Supervisor;

/// The client id the supervisor uses for roster-row creates.
pub(crate) const UPDATE_RESTORE_CLIENT_ID: &str = "update-restore";

/// TS `UPDATE_RESTART_CONTINUATION_PROMPT`, verbatim (spec §10.5).
pub(crate) const UPDATE_RESTART_CONTINUATION_PROMPT: &str = "Prime Agent restarted after an update. Continue the interrupted task from the saved transcript and restored tool/kernel state. Inspect current state before retrying commands when needed.";

/// How long a client attach queues behind an in-flight restore pass (spec §10.4).
const RESTORE_ATTACH_WAIT_MS: u64 = 120_000;

// Shared restore state (hello contract, status RPC, queued attaches)

/// One roster row's settle outcome, for attach queuing (spec §10.4).
#[derive(Debug, Clone)]
struct RestoreTarget {
    active_session_id: String,
    session_file: String,
    /// The row's session name: `SessionRegistry::resolve` accepts name selectors.
    name: Option<String>,
    /// The row needs the TS-parity continuation treatment (§10.5): an
    /// early settle must not wake its waiters ahead of the prompt.
    needs_continuation: bool,
    /// Set the moment the pass finishes this row (or adoption brings the worker up).
    settled: bool,
    failure: Option<String>,
}

/// The supervisor's restore pass state (hello contract, `update_restore_status` RPC, attach queue):
/// a brief `std` mutex, no awaits inside; waiters park on the notify.
#[derive(Debug, Default)]
pub(crate) struct RestoreProgress {
    update_id: Mutex<Option<UpdateId>>,
    state: Mutex<RestoreInner>,
    notify: Notify,
}

#[derive(Debug, Default)]
struct RestoreInner {
    done: bool,
    /// Bumped on every row settle: the per-row waiters' budget re-arms
    /// while the pass keeps making progress.
    settled_generation: u64,
    targets: BTreeMap<String, RestoreTarget>,
    counts: UpdateStatusCounts,
    failures: Vec<UpdateStatusFailure>,
}

impl RestoreProgress {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Record the boot's update identity before serving, and register
    /// the roster rows: a mid-recovery reconnect queues behind its row (spec §10.4).
    pub(crate) fn begin(&self, roster: Option<&UpdateRoster>) {
        *self.update_id.lock().unwrap() = roster.map(|roster| roster.update_id.clone());
        if let Some(roster) = roster {
            self.register_targets(roster);
        }
    }

    pub(crate) fn update_id(&self) -> Option<UpdateId> {
        self.update_id.lock().unwrap().clone()
    }

    /// The hello resume contract (spec §10.3).
    pub(crate) fn hello_resume(&self) -> DaemonUpdateResume {
        let state = self.state.lock().unwrap();
        DaemonUpdateResume {
            update_id: self.update_id(),
            complete: state.done,
        }
    }

    /// Register the roster rows the restore pass will settle.
    fn register_targets(&self, roster: &UpdateRoster) {
        let mut state = self.state.lock().unwrap();
        for row in &roster.sessions {
            state.targets.insert(
                row.session_id.clone(),
                RestoreTarget {
                    active_session_id: row.active_session_id.clone(),
                    session_file: row.session_file.clone(),
                    name: row.name.clone(),
                    needs_continuation: roster
                        .rest
                        .get("legacy_ts_restart")
                        .and_then(serde_json::Value::as_bool)
                        == Some(true)
                        || (row.should_resume && row.in_flight.streaming),
                    settled: false,
                    failure: None,
                },
            );
        }
    }

    /// Record one row's settle outcome the moment the recovery finishes
    /// it: the row's waiters wake immediately. Idempotent.
    pub(crate) fn settle_target(&self, selector: &str, failure: Option<String>) {
        {
            let mut state = self.state.lock().unwrap();
            let Some(target) = restore_target_mut(&mut state.targets, selector) else {
                return;
            };
            if target.settled {
                return;
            }
            target.settled = true;
            target.failure = failure;
            state.settled_generation += 1;
        }
        self.notify.notify_waiters();
    }

    /// Settle a row an adoption or live (re-)registration brought up, not
    /// the pass itself; a row pending its continuation treatment (§10.5)
    /// stays queued — the skip still bumps the generation.
    pub(crate) fn settle_adopted(&self, selector: &str) {
        {
            let mut state = self.state.lock().unwrap();
            let Some(target) = restore_target_mut(&mut state.targets, selector) else {
                return;
            };
            if target.settled {
                return;
            }
            if target.needs_continuation {
                state.settled_generation += 1;
            } else {
                target.settled = true;
                state.settled_generation += 1;
            }
        }
        self.notify.notify_waiters();
    }

    /// Mark the pass settled: per-row outcomes, counts, and the waiters' wakeup. Idempotent.
    fn settle(&self, counts: UpdateStatusCounts, failures: Vec<UpdateStatusFailure>) {
        {
            let mut state = self.state.lock().unwrap();
            if state.done {
                return;
            }
            state.done = true;
            state.counts = counts;
            let mut by_file: BTreeMap<&str, &str> = BTreeMap::new();
            for failure in &failures {
                by_file.insert(failure.session_file.as_str(), failure.message.as_str());
            }
            for target in state.targets.values_mut() {
                target.settled = true;
                target.failure = by_file
                    .get(target.session_file.as_str())
                    .map(std::string::ToString::to_string);
            }
            state.settled_generation += 1;
            state.failures = failures;
        }
        self.notify.notify_waiters();
    }

    /// One row's failure message once settled, if any (spec §10.4).
    fn settled_failure(&self, selector: &str) -> Option<(String, String)> {
        let state = self.state.lock().unwrap();
        let target = restore_target(&state.targets, selector)?;
        target
            .failure
            .as_ref()
            .map(|message| (target.session_file.clone(), message.clone()))
    }

    /// Whether an in-flight pass owns the selector: any roster row the
    /// registry-shaped selector resolves to.
    fn owns_target(&self, selector: &str) -> bool {
        let state = self.state.lock().unwrap();
        !state.done && restore_target(&state.targets, selector).is_some()
    }

    /// Wait for one target's settle outcome, not the whole pass (spec
    /// §10.4). The deadline bounds the queue's quiet time: every settle
    /// progress re-arms it, so a wedged pass cannot hold a client.
    async fn wait_for_settle_target(&self, selector: &str) {
        let quiet = std::time::Duration::from_millis(RESTORE_ATTACH_WAIT_MS.max(1));
        let (mut last_generation, mut deadline) = {
            let state = self.state.lock().unwrap();
            (
                state.settled_generation,
                tokio::time::Instant::now() + quiet,
            )
        };
        loop {
            // Register interest before re-checking: a settle that runs
            // between the check and the registration must still wake us.
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let (settled, generation) = {
                let state = self.state.lock().unwrap();
                (
                    state.done
                        || restore_target(&state.targets, selector)
                            .is_none_or(|target| target.settled),
                    state.settled_generation,
                )
            };
            if settled {
                return;
            }
            if generation != last_generation {
                last_generation = generation;
                deadline = tokio::time::Instant::now() + quiet;
            }
            if tokio::time::Instant::now() >= deadline {
                return;
            }
            tokio::select! {
                () = notified => {}
                () = tokio::time::sleep_until(deadline) => {}
            }
        }
    }
}

/// Whether one target answers the registry-shaped selector (the durable
/// id is the map key, checked first) — the same shapes `SessionRegistry::resolve` accepts.
fn matches_selector(target: &RestoreTarget, selector: &str) -> bool {
    if target.active_session_id == selector {
        return true;
    }
    let stem = Path::new(&target.session_file)
        .file_stem()
        .map(|stem| stem.to_string_lossy().to_string())
        .unwrap_or_default();
    if crate::registry::selector_matches(&target.active_session_id, selector)
        || (!stem.is_empty() && crate::registry::selector_matches(&stem, selector))
    {
        return true;
    }
    target
        .name
        .as_deref()
        .is_some_and(|name| !name.is_empty() && name == selector)
}

/// The map key a selector addresses: the exact durable id, or the key
/// of the single row the selector matches (ambiguous matches nothing).
fn restore_target_key(targets: &BTreeMap<String, RestoreTarget>, selector: &str) -> Option<String> {
    if targets.contains_key(selector) {
        return Some(selector.to_string());
    }
    let mut matches = targets
        .iter()
        .filter(|(_, target)| matches_selector(target, selector));
    let (key, _) = matches.next()?;
    matches.next().is_none().then(|| key.clone())
}

/// The roster row a selector addresses: any selector shape the registry
/// accepts, resolved to exactly one row.
fn restore_target<'a>(
    targets: &'a BTreeMap<String, RestoreTarget>,
    selector: &str,
) -> Option<&'a RestoreTarget> {
    restore_target_key(targets, selector).and_then(|key| targets.get(&key))
}

/// The mutable counterpart of [`restore_target`].
fn restore_target_mut<'a>(
    targets: &'a mut BTreeMap<String, RestoreTarget>,
    selector: &str,
) -> Option<&'a mut RestoreTarget> {
    restore_target_key(targets, selector).and_then(|key| targets.get_mut(&key))
}

// Spec §6 step 1: the boot sweep

/// Delete this socket's scratch directory and stale legacy names after consuming
/// the roster env. Keep a TS manifest while its socket-bound prepare attempt is
/// pending: an ordinary boot after a lost reply must not destroy recovery input.
/// Flat TS status records remain available to callers waiting for their result.
pub(crate) fn boot_sweep(agent_dir: &Path, socket_path: &Path) {
    let socket_hash = crate::paths::hash_key(&socket_path.to_string_lossy(), 64);
    let _ = std::fs::remove_dir_all(socket_update_dir(agent_dir, &socket_hash));
    let legacy_dir = legacy_update_restarts_dir(agent_dir);
    if legacy_dir.is_symlink() {
        // Never walk a symlink while deleting scratch entries.
        let _ = std::fs::remove_file(&legacy_dir);
    } else if let Ok(entries) = std::fs::read_dir(&legacy_dir) {
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    eprintln!("pa-daemon: could not inspect legacy update scratch: {error}");
                    continue;
                }
            };
            let path = entry.path();
            let pending = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .is_some_and(|key| {
                    if path.extension().and_then(|extension| extension.to_str()) != Some("json") {
                        return false;
                    }
                    let attempt_path = agent_dir
                        .join("legacy-update-recovery")
                        .join(format!("{key}.attempt.json"));
                    let attempt = std::fs::read(attempt_path)
                        .ok()
                        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());
                    let Some(attempt) = attempt else {
                        return false;
                    };
                    let Some(socket) = attempt["socket"]
                        .as_str()
                        .filter(|socket| !socket.is_empty())
                    else {
                        return false;
                    };
                    // Retain attempts for every socket, including older target versions.
                    // The CLI owns full predecessor/freshness validation and removes the
                    // attempt only after confirmed restoration or a safe prepare refusal.
                    crate::paths::hash_key(socket, 64) == key
                        && attempt["version"]
                            .as_str()
                            .is_some_and(|version| !version.is_empty())
                        && attempt["updateId"]
                            .as_str()
                            .is_some_and(|id| !id.is_empty())
                        && attempt["startedAt"].as_u64().is_some()
                        && attempt["hello"]["supervisorPid"]
                            .as_u64()
                            .is_some_and(|pid| pid > 0)
                        && attempt["hello"]["supervisorProcessStartId"]
                            .as_str()
                            .is_some_and(|id| !id.is_empty())
                        && attempt["hello"]["supervisorGeneration"]
                            .as_str()
                            .is_some_and(|generation| !generation.is_empty())
                });
            if !pending {
                if path.is_dir() {
                    let _ = std::fs::remove_dir_all(path);
                } else {
                    let _ = std::fs::remove_file(path);
                }
            }
        }
        // Only remove an empty directory; pending sources keep their original paths.
        let _ = std::fs::remove_dir(&legacy_dir);
    }
    let _ = std::fs::remove_file(legacy_update_restart_status(agent_dir));
}

// Spec §6 step 2: consume the roster from the spawn env

/// Read `PRIME_AGENT_UPDATE_ROSTER`: a coordinator-passed path, never
/// discovered. `None` on a normal boot; a malformed roster never fails the boot (spec §9).
pub(crate) fn consume_roster_env() -> Option<UpdateRoster> {
    let path = std::env::var(UPDATE_ROSTER_ENV).ok()?;
    let path = Path::new(&path);
    let content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(error) => {
            eprintln!(
                "pa-daemon: could not read the update roster at {}: {error}",
                path.display()
            );
            return None;
        }
    };
    match serde_json::from_str(&content) {
        Ok(roster) => Some(roster),
        Err(error) => {
            eprintln!(
                "pa-daemon: malformed update roster at {}: {error}",
                path.display()
            );
            None
        }
    }
}

// Spec §6 steps 2-3: the restore pass + the re-arm

/// Order roster rows bottom-up (spec §8): deepest first so parents attach to existing children;
/// subagents before top-level rows of equal depth; stable by session id otherwise.
fn sort_rows_bottom_up(rows: &mut [&UpdateRosterSession]) {
    rows.sort_by(|a, b| {
        b.rlm_depth.cmp(&a.rlm_depth).then_with(|| {
            let subagent = |row: &UpdateRosterSession| {
                row.kind == pa_types::daemon::update_flow::UpdateRosterSessionKind::Subagent
            };
            u8::from(subagent(b)).cmp(&u8::from(subagent(a)))
        })
    });
}

/// The boot restore driver: run after the descriptor-adoption task
/// settles, then walk Rust rows bottom-up (spec §8), or TS rows parent-first
/// so their fresh active handles can be remapped. NOT-RUNNING
/// sessions stay down; the dormant report runs AFTER the replay.
pub(crate) async fn restore_pass(
    supervisor: &std::sync::Arc<Supervisor>,
    adoption: tokio::task::JoinHandle<()>,
    roster: Option<UpdateRoster>,
) {
    let _ = adoption.await;
    let Some(roster) = roster else {
        report_dormant_scheduled_jobs(supervisor).await;
        supervisor
            .restore
            .settle(UpdateStatusCounts::default(), Vec::new());
        return;
    };
    let mut rows: Vec<&UpdateRosterSession> = roster.sessions.iter().collect();
    let legacy = roster
        .rest
        .get("legacy_ts_restart")
        .and_then(serde_json::Value::as_bool)
        == Some(true);
    if legacy {
        rows.sort_by_key(|row| row.rlm_depth);
    } else {
        sort_rows_bottom_up(&mut rows);
    }
    let mut restored_ids = BTreeMap::new();
    let mut counts = UpdateStatusCounts::default();
    let mut failures: Vec<UpdateStatusFailure> = Vec::new();
    for row in rows {
        counts.total += 1;
        let restored = match supervisor
            .registry
            .find_by_session_file(&row.session_file)
            .await
        {
            Some(resident) => Ok(resident),
            None => {
                restore_session(supervisor, &roster, row, legacy.then_some(&restored_ids)).await
            }
        };
        let restored = match restored {
            Ok(resident) if legacy => {
                restored_ids.insert(
                    row.active_session_id.clone(),
                    resident
                        .descriptor
                        .lock()
                        .await
                        .root_active_session_id
                        .clone(),
                );
                let origin = roster
                    .rest
                    .get("restart_origin_active_session_id")
                    .and_then(serde_json::Value::as_str);
                match restore_legacy_session(
                    row,
                    origin,
                    &roster.binary.to_version,
                    |command, payload| {
                        supervisor.route_command_typed(
                            &resident,
                            command,
                            payload,
                            crate::supervisor::ROUTE_TIMEOUT_MS,
                            RouteAdmission::SupervisorInternal,
                        )
                    },
                )
                .await
                {
                    Ok(resumed) => {
                        counts.resumed += u64::from(resumed);
                        Ok(resident)
                    }
                    Err(error) => Err(error),
                }
            }
            Ok(resident) => {
                supervisor.restore.settle_target(&row.session_id, None);
                continuation_treatment(supervisor, &resident, row, &mut counts).await;
                Ok(resident)
            }
            Err(error) => Err(error),
        };
        match restored {
            Ok(_) => {
                counts.restored += 1;
                supervisor.restore.settle_target(&row.session_id, None);
            }
            Err(error) => {
                let message = format!("{error:#}");
                supervisor.log_line(&format!(
                    "update restore: could not restore {}: {message}",
                    row.session_file
                ));
                supervisor
                    .restore
                    .settle_target(&row.session_id, Some(message.clone()));
                failures.push(UpdateStatusFailure {
                    session_file: row.session_file.clone(),
                    message,
                });
                counts.failed += 1;
            }
        }
    }
    // The dormant report runs here, AFTER the replay: only the sessions that stayed down count.
    report_dormant_scheduled_jobs(supervisor).await;
    supervisor.restore.settle(counts, failures);
}

/// Replay the TS manifest, whose queues have no Rust recovery journal. The
/// command boundary is injectable so regression tests exercise the same ordering
/// and acknowledgement handling as the live supervisor route.
async fn restore_legacy_session<F, Fut>(
    row: &UpdateRosterSession,
    origin: Option<&str>,
    version: &str,
    mut route: F,
) -> Result<bool>
where
    F: FnMut(&'static str, serde_json::Value) -> Fut,
    Fut: std::future::Future<Output = Result<crate::protocol::DaemonResponse>>,
{
    let actions = row
        .queue
        .actions
        .get("actions")
        .and_then(serde_json::Value::as_array);
    let has_actions = actions.is_some_and(|actions| !actions.is_empty());
    // restore_actions wakes Rust's runner immediately. Hold its existing input
    // pause across queue replay and continuation admission, including unrelated
    // wakeups, so a follow-up cannot overtake the interrupted turn.
    let pause = if row.should_resume && has_actions {
        let response = route(
            "acquire_session_input_pause",
            json!({
                "leaseKey": "legacy-update-restore", "clientId": UPDATE_RESTORE_CLIENT_ID,
            }),
        )
        .await?;
        anyhow::ensure!(
            response.success,
            "legacy update acquire_session_input_pause: {}",
            response.error.unwrap_or_default()
        );
        Some(
            response
                .data
                .as_ref()
                .and_then(|data| data.get("pauseId"))
                .and_then(serde_json::Value::as_str)
                .context("legacy update input pause returned no pause id")?
                .to_string(),
        )
    } else {
        None
    };
    let outcome: Result<bool> = async {
        let mut commands = Vec::new();
        if origin == Some(row.active_session_id.as_str()) {
            commands.push(("append_custom_message", json!({ "message": {
                "customType": "prime-agent.update_complete",
                "content": format!("[update-complete]\n\nPrime Agent updated to v{version}. This daemon session was restored after the update."),
                "display": true,
                "details": { "version": version },
            }})));
        }
        if !row.queue.next_turn.is_empty() {
            commands.push((
                "restore_next_turn",
                json!({ "messages": row.queue.next_turn }),
            ));
        }
        if row.should_resume && has_actions {
            commands.push(("restore_actions", json!({ "snapshot": row.queue.actions })));
        }
        for (command, payload) in commands {
            let response = route(command, payload)
                .await
                .with_context(|| format!("legacy update {command}"))?;
            anyhow::ensure!(
                response.success,
                "legacy update {command}: {}",
                response.error.unwrap_or_default()
            );
        }
        if !row.should_resume {
            return Ok(false);
        }
        let accepted_turn = actions.is_some_and(|actions| {
            actions.iter().any(|action| {
                let payload = &action["payload"];
                payload["kind"] == "turn"
                    && payload["queueVisible"] == false
                    && payload["acceptedBeforeCompletion"] == true
            })
        });
        let in_flight = row.in_flight;
        let interrupted = in_flight.streaming
            || in_flight.compacting
            || in_flight.bash_running
            || in_flight.rlm_children
            || in_flight.retrying
            || in_flight.prompt_in_flight;
        let mut resumed = false;
        if interrupted && !accepted_turn {
            let response = route(
                "prompt",
                json!({
                    "message": UPDATE_RESTART_CONTINUATION_PROMPT, "expandPromptTemplates": false,
                }),
            )
            .await?;
            resumed = response.success;
            if !resumed {
                anyhow::bail!(
                    "legacy update continuation: {}",
                    response.error.unwrap_or_default()
                );
            }
        }
        Ok(resumed || has_actions)
    }
    .await;
    if let Some(pause_id) = pause {
        // A partial restore remains parked on failure, but release the temporary
        // lease so the ordinary user resume action can recover the session.
        if outcome.is_err() {
            // Best-effort abort: its failure must not skip the release below
            // and leave the input pause held.
            match route("abort", json!({})).await {
                Ok(response) if response.success => {}
                Ok(response) => eprintln!(
                    "pa-daemon: legacy update abort after failed restore also failed: {}",
                    response.error.unwrap_or_default()
                ),
                Err(error) => eprintln!(
                    "pa-daemon: legacy update abort after failed restore also failed: {error:#}"
                ),
            }
        }
        let response = route(
            "release_session_input_pause",
            json!({
                "pauseId": pause_id, "clientId": UPDATE_RESTORE_CLIENT_ID,
            }),
        )
        .await?;
        anyhow::ensure!(
            response.success,
            "legacy update release_session_input_pause: {}",
            response.error.unwrap_or_default()
        );
    }
    outcome
}

/// Re-create one roster row's session from the durable create command the roster captured (spec §8
/// `runtime_config`): the supervisor's own create path, under the restore client id.
async fn restore_session(
    supervisor: &std::sync::Arc<Supervisor>,
    roster: &UpdateRoster,
    row: &UpdateRosterSession,
    restored_ids: Option<&BTreeMap<String, String>>,
) -> Result<std::sync::Arc<ResidentWorker>> {
    let command = restore_create_command(roster, row, restored_ids)?;
    let summary = supervisor
        .handle_create(&command, UPDATE_RESTORE_CLIENT_ID.to_string())
        .await?;
    let session_id = summary.get("sessionId").and_then(|value| value.as_str());
    if session_id.is_none() {
        anyhow::bail!("the create reply carries no session id");
    }
    supervisor
        .registry
        .find_by_session_file(&row.session_file)
        .await
        .context("the restored session did not register")
}

/// The roster row's create command. The durable create does not carry the telemetry
/// opt-out; the row's worker launch env does, and a telemetry-disabled client can only
/// reattach to a worker that kept it.
fn restore_create_command(
    roster: &UpdateRoster,
    row: &UpdateRosterSession,
    restored_ids: Option<&BTreeMap<String, String>>,
) -> Result<DaemonCommand> {
    let durable = row
        .runtime_config
        .get("create")
        .cloned()
        .context("the roster row carries no create command")?;
    let durable: pa_types::daemon::DurableDaemonCreateCommand =
        serde_json::from_value(durable).context("parse the roster row's create command")?;
    let mut payload = crate::descriptor::create_command_payload(&durable);
    if let Some(restored_ids) = restored_ids {
        remap_legacy_parent(&mut payload, restored_ids);
    }
    let telemetry_disabled = roster.workers.iter().any(|worker| {
        worker.sessions.contains(&row.session_id)
            && worker
                .launch_env
                .get(crate::worker::WORKER_TELEMETRY_DISABLED_ENV)
                .is_some_and(|value| value == "1")
    });
    if telemetry_disabled {
        payload["telemetryDisabled"] = json!(true);
    }
    serde_json::from_value(payload).context("rebuild the create command")
}

/// TS restores parent sessions first and substitutes their new active handles;
/// omit an unavailable parent handle instead of retaining a dead TS handle.
fn remap_legacy_parent(payload: &mut serde_json::Value, restored_ids: &BTreeMap<String, String>) {
    let Some(metadata) = payload
        .get_mut("runtimeMetadata")
        .and_then(serde_json::Value::as_object_mut)
    else {
        return;
    };
    if metadata.get("kind").and_then(serde_json::Value::as_str) != Some("subagent") {
        return;
    }
    let Some(old_parent) = metadata.remove("parentActiveSessionId") else {
        return;
    };
    if let Some(new_parent) = old_parent.as_str().and_then(|id| restored_ids.get(id)) {
        metadata.insert("parentActiveSessionId".into(), json!(new_parent));
    }
}

/// The TS-parity continuation treatment (spec §10.5): a row mid-turn when the snapshot was taken
/// gets the continuation prompt; a failed prompt is a resume failure, not a restore failure.
async fn continuation_treatment(
    supervisor: &std::sync::Arc<Supervisor>,
    resident: &std::sync::Arc<ResidentWorker>,
    row: &UpdateRosterSession,
    counts: &mut UpdateStatusCounts,
) {
    if !row.should_resume {
        return;
    }
    if !row.in_flight.streaming {
        // Queued work: the relaunch/create replay restored the lanes.
        counts.resumed += 1;
        return;
    }
    let response = supervisor
        .route_command_typed(
            resident,
            "prompt",
            json!({ "message": UPDATE_RESTART_CONTINUATION_PROMPT }),
            crate::supervisor::ROUTE_TIMEOUT_MS,
            RouteAdmission::SupervisorInternal,
        )
        .await;
    match response {
        Ok(response) if response.success => counts.resumed += 1,
        Ok(response) => supervisor.log_line(&format!(
            "update restore: could not resume {}: {}",
            row.session_file,
            response.error.unwrap_or_default()
        )),
        Err(error) => supervisor.log_line(&format!(
            "update restore: could not resume {}: {error:#}",
            row.session_file
        )),
    }
}

/// The boot's dormant-scheduled-jobs report (the no-auto-resume contract): report ACTIVE, DUE jobs
/// whose session has no live worker — never wake them.
async fn report_dormant_scheduled_jobs(supervisor: &std::sync::Arc<Supervisor>) {
    let jobs = crate::update_roster::scan_scheduled_jobs(&supervisor.options.agent_dir);
    let now = crate::util::now_ms();
    let live = supervisor.live_session_files().await;
    let dormant: Vec<&pa_core::cron::AgentCronJob> = jobs
        .iter()
        .filter(|job| {
            job.status == pa_core::cron::JobStatus::Active
                && pa_core::cron::is_due_job(job, now)
                && !job.session_file.is_empty()
                && !live.contains(
                    &crate::lease::canonical_session_path(std::path::Path::new(&job.session_file))
                        .to_string_lossy()
                        .to_string(),
                )
        })
        .collect();
    if dormant.is_empty() {
        return;
    }
    // One log line per dormant job keeps the log greppable (job id + session file).
    for job in &dormant {
        supervisor.log_line(&format!(
            "scheduled job {} on {} is due but stays dormant: no session auto-boots on daemon start (resume the session to arm its schedule; the heartbeat catalog surfaces it)",
            job.id, job.session_file
        ));
    }
    supervisor.log_line(&format!(
        "{} due scheduled job(s) stayed dormant on not-running sessions (no auto-resume)",
        dormant.len()
    ));
}

// Supervisor integration helpers

impl Supervisor {
    /// Spec §10.4: queue behind an in-flight restore pass that owns the
    /// selector, then re-resolve or fail typed against the settled outcome.
    pub(crate) async fn await_restore_target(&self, selector: &str) {
        if !self.restore.owns_target(selector) {
            // No pass is in flight, or the selector is not a roster row:
            // an unrelated dead session must fail immediately.
            return;
        }
        // Queue behind this session's own row only (spec §10.4).
        self.restore.wait_for_settle_target(selector).await;
    }

    /// Spec §10.4: the settled per-row failure, as the typed attach
    /// error with the session file path and the manual-resume hint.
    pub(crate) fn restore_failure_for(&self, selector: &str) -> Option<String> {
        self.restore
            .settled_failure(selector)
            .map(|(session_file, message)| {
                format!(
                    "Session {selector} failed to restore: {message}. The session file is at \
                     {session_file} — run `prime-agent attach` to resume it manually."
                )
            })
    }

    /// The `update_restore_status` RPC body (the coordinator's `Restoring` report, spec §9).
    pub(crate) fn restore_status_body(&self) -> serde_json::Value {
        let state = self.restore.state.lock().unwrap();
        json!({
            "updateId": self.restore.update_id().map(|id| id.to_string()),
            "inFlight": !state.done,
            "complete": state.done,
            "counts": {
                "total": state.counts.total,
                "restored": state.counts.restored,
                "resumed": state.counts.resumed,
                "failed": state.counts.failed,
            },
            "failures": state.failures,
        })
    }
}

#[cfg(test)]
mod tests;
