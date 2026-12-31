//! Fake-platform tests of the bot lifecycle (after prime-orbs `test_dispatcher.py`).

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::future::BoxFuture;
use futures::FutureExt;
use serde_json::{json, Value};

use pa_core::settings::BotGitIdentity;
use pa_sandbox::CommandSpec;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::exec_stream::ExecStreamHalves;
use super::manager::{ALLOW_SPAWNS_SCRIPT, PRIME_CONFIG_SCRIPT};
use super::platform::{
    BotCheckpoint, BotCreate, BotPlatform, BotSandbox, ExecOutput, ExecRun, GuestCredentials,
    PlatformError, PlatformResult,
};
use super::version::{self, GUEST_VERSION_SCRIPT, INSTALL_SCRIPT};
use super::{
    bot_label, owner_label, BotManager, BotRecord, BotRefresh, BotSpec, BotStatus, BOT_LABEL,
};

#[derive(Default)]
pub(crate) struct FakeState {
    pub sandboxes: BTreeMap<String, BotSandbox>,
    /// Checkpoint id -> the guest version it holds.
    pub checkpoints: BTreeMap<String, String>,
    pub guest_versions: HashMap<String, String>,
    pub keys: HashMap<String, String>,
    pub next: u32,
    pub creates: Vec<BotCreate>,
    pub installs: usize,
    /// The next create commits, then answers with a transport error.
    pub lose_next_create_reply: bool,
    /// The next credential provisioning fails with a transport error.
    pub fail_next_credentials: bool,
    pub credential_calls: usize,
    pub refuse_pause: bool,
    /// Pauses answer that the team's checkpoint storage is full.
    pub checkpoint_storage_full: bool,
    pub pauses: usize,
    pub pause_options: Vec<(String, pa_sandbox::PauseOptions)>,
    /// New pause checkpoints stay pending (not durable).
    pub pause_checkpoints_pending: bool,
    /// Checkpoints that exist but are not durable yet.
    pub pending_checkpoints: std::collections::HashSet<String>,
    pub failed_checkpoints: std::collections::HashSet<String>,
    /// Checkpoints whose upload finishes the moment their metadata is
    /// queried: the listing still reports them pending, the metadata
    /// query durable — the race between the two calls.
    pub durable_on_query: std::collections::HashSet<String>,
    /// Checkpoints a pause froze with the sandbox's memory: like the
    /// platform, only a `restore_memory` create restores them.
    pub memory_checkpoints: std::collections::HashSet<String>,
    /// The checkpoint metadata reports no memory while creates still
    /// refuse disk-only restores of pause checkpoints: simulates stale
    /// platform metadata, exercising the create's 409 fallback.
    pub misreport_memory: bool,
    /// Creates the platform refused (a disk-only restore of a checkpoint
    /// that holds memory), in order.
    pub refused_creates: Vec<BotCreate>,
    /// The next create answers a transport error before the platform
    /// processes it (no commit, no idempotency replay).
    pub transient_next_create: bool,
    /// Each checkpoint's sandbox and creation stamp, as the platform's
    /// checkpoint list reports them.
    pub checkpoint_origins: HashMap<String, (String, String)>,
    /// The checkpoint list fails with a transport error.
    pub fail_checkpoint_list: bool,
    /// The next N checkpoint listings fail without a retry, then
    /// succeed: the status observation's and the promotion's listings
    /// fail while the candidate listing works.
    pub fail_checkpoint_lists: u32,
    /// A create restoring this checkpoint fails without a retry.
    pub fail_create_from: Option<String>,
    /// The exit code of the next guest installs (0 = they succeed).
    pub install_exit_code: i32,
    /// The guest lacks the installer's tools (node, gh): the version probe
    /// reports nothing until an install succeeds.
    pub guest_tools_missing: bool,
    /// A relay that ends with this before its hello.
    pub relay_end: Option<super::exec_stream::ExecEnd>,
    /// The bytes the next `tar` stream serves (a gzip archive).
    pub tar_bytes: Vec<u8>,
    /// How the next `tar` stream ends; a clean exit when `None`.
    pub tar_end: Option<super::exec_stream::ExecEnd>,
    /// The version a linked guest says hello with; `None` = this build's.
    pub guest_app_version: Option<String>,
    /// The guest ends of open links: (its stdout, its stdin).
    pub links: Vec<(tokio::io::DuplexStream, tokio::io::DuplexStream)>,
    /// Every guest command: its script and environment.
    pub execs: Vec<(String, BTreeMap<String, String>)>,
    /// Every transfer-endpoint upload: sandbox, guest path, byte count.
    pub uploads: Vec<(String, String, usize)>,
    /// The transfer endpoint fails (the install falls back to the exec stream).
    pub upload_fails: bool,
    /// The guest's tarball copy is gone: the check script fails.
    pub tarball_missing: bool,
    /// The guest daemon's session state, as the busy probe reads it;
    /// `None` = the guest daemon does not answer.
    pub guest_states: HashMap<String, serde_json::Value>,
    /// API-key rule hosts each credentials request returns.
    pub key_hosts: usize,
    /// Platform secrets by name, and how many puts ran.
    pub secrets: BTreeMap<String, String>,
    pub secret_puts: usize,
    /// The names every secret delete was asked for, in order.
    pub secret_deletes: Vec<String>,
    /// Snapshot of platform secrets at the moment each `resume` call ran.
    pub secrets_at_resume: Vec<BTreeMap<String, String>>,
    /// The next `put_secret` answers a transport error, then succeeds.
    pub fail_next_secret_put: bool,
    /// Each network rules update: the sandbox and its rule hosts.
    pub rule_updates: Vec<(String, Vec<String>)>,
    /// Every label the platform listing was asked for, in order.
    pub label_lists: Vec<String>,
    /// The guest files uploads and syncs wrote, by sandbox and path.
    pub harness_files: HashMap<String, BTreeMap<String, Vec<u8>>>,
    /// Providers the fake platform refuses to provision, like the real
    /// one refuses a provider the owner has no key for.
    pub refuse_providers: std::collections::BTreeSet<String>,
    /// How many guest file downloads ran.
    pub harness_downloads: usize,
    /// The next download answers, then rewrites the stored file: a guest
    /// harness save that lands mid-sync.
    pub harness_write_after_download: bool,
    /// The next probe answers, then rewrites the stored file: a guest
    /// harness save between the probe and the download.
    pub harness_write_after_probe: bool,
    /// Every resume answers HTTP 503: no node can restore the pause.
    pub resume_refused: bool,
    /// How many resumes ran.
    pub resumes: u32,
    /// Resumes after the first this many answer HTTP 503: the platform
    /// accepts the pause's resume, then refuses the retry.
    pub refuse_resume_after: Option<u32>,
    /// Every resume answers a local network fault, unlike the platform's
    /// own 503.
    pub resume_network_fault: bool,
    /// Resumes are accepted but the sandbox stays paused, the failure
    /// reported by `get`: the reply predates it, like the platform's.
    pub stuck_resume_error: Option<String>,
    /// Resumes are accepted but the sandbox stays paused with no failure
    /// at all: the platform lost the resume entirely.
    pub stuck_resume_paused: bool,
    /// Creates restoring these checkpoints are accepted but the sandbox
    /// never leaves `Creating`: a restore the platform cannot finish.
    pub stuck_restore_checkpoints: std::collections::HashSet<String>,
    /// `get` answers a transport error for sandboxes still `Creating`:
    /// neither the poll nor the restore's final lookup can see it.
    pub fail_get_when_creating: bool,
    /// Lookups of a sandbox fail once its resume was accepted but never
    /// finished: the resume loop cannot see the sandbox at all.
    pub fail_get_after_stuck_resume: bool,
    /// The sandboxes whose accepted resume never finished and whose
    /// lookups now fail.
    pub unreachable_resumes: std::collections::HashSet<String>,
    /// `durable_checkpoint` finishes a stuck resume first: the sandbox
    /// reaches `Running` while the fallback verifies the checkpoint.
    pub resume_finishes_during_fallback: bool,
    /// Every delete is refused: the node holding the sandbox is gone.
    pub fail_delete: bool,
}

/// An in-memory Prime account: sandboxes are running as soon as they exist.
#[derive(Default)]
pub(crate) struct FakePlatform {
    pub state: Mutex<FakeState>,
}

impl FakePlatform {
    pub fn state(&self) -> std::sync::MutexGuard<'_, FakeState> {
        self.state.lock().unwrap()
    }

    pub fn live(&self) -> Vec<BotSandbox> {
        self.state()
            .sandboxes
            .values()
            .filter(|sandbox| !sandbox.status.is_terminal())
            .cloned()
            .collect()
    }

    pub fn add_sandbox(&self, name: &str, labels: Vec<String>) -> String {
        let mut state = self.state();
        let id = state.new_id("sbx");
        let created_at = format!("2026-11-23T00:00:{:02}Z", state.next);
        state.sandboxes.insert(
            id.clone(),
            BotSandbox {
                id: id.clone(),
                name: name.to_string(),
                status: BotStatus::Running,
                labels,
                created_at,
                error_message: None,
            },
        );
        id
    }

    /// A checkpoint an outside caller (the relay's self-pause) freezes on
    /// the sandbox: on the platform, never in this daemon's registry.
    pub fn external_checkpoint(&self, sandbox_id: &str, durable: bool) -> String {
        let mut state = self.state();
        let id = state.new_id("ckpt");
        let version = state
            .guest_versions
            .get(sandbox_id)
            .cloned()
            .unwrap_or_default();
        state.checkpoints.insert(id.clone(), version);
        let origin = (sandbox_id.to_string(), state.stamp());
        state.checkpoint_origins.insert(id.clone(), origin);
        // The relay's self-pause pauses the sandbox, freezing memory too.
        state.memory_checkpoints.insert(id.clone());
        if !durable {
            state.pending_checkpoints.insert(id.clone());
        }
        id
    }

    /// [`Self::external_checkpoint`] with an explicit creation stamp.
    pub fn external_checkpoint_at(
        &self,
        sandbox_id: &str,
        durable: bool,
        created_at: &str,
    ) -> String {
        let mut state = self.state();
        let id = state.new_id("ckpt");
        let version = state
            .guest_versions
            .get(sandbox_id)
            .cloned()
            .unwrap_or_default();
        state.checkpoints.insert(id.clone(), version);
        let origin = (sandbox_id.to_string(), created_at.to_string());
        state.checkpoint_origins.insert(id.clone(), origin);
        state.memory_checkpoints.insert(id.clone());
        if !durable {
            state.pending_checkpoints.insert(id.clone());
        }
        id
    }
}

impl FakeState {
    fn new_id(&mut self, prefix: &str) -> String {
        self.next += 1;
        format!("{prefix}-{}", self.next)
    }

    fn sandbox(&mut self, id: &str) -> PlatformResult<&mut BotSandbox> {
        self.sandboxes
            .get_mut(id)
            .ok_or_else(|| PlatformError::NotFound(id.to_string()))
    }

    /// A creation stamp for the record `new_id` just numbered; later
    /// stamps compare greater, like the platform's `created_at`.
    fn stamp(&self) -> String {
        format!("2026-11-23T00:{:02}:{:02}Z", self.next / 60, self.next % 60)
    }
}

impl BotPlatform for FakePlatform {
    fn create<'a>(&'a self, request: &'a BotCreate) -> BoxFuture<'a, PlatformResult<BotSandbox>> {
        async move {
            if std::mem::take(&mut self.state().transient_next_create) {
                return Err(PlatformError::Transient("connection reset".into()));
            }
            let existing = self.state().keys.get(&request.idempotency_key).cloned();
            if let Some(id) = existing {
                return Ok(self.state().sandboxes[&id].clone());
            }
            // Like the platform, a checkpoint a pause froze (it holds
            // memory) refuses a disk-only restore: the conflict's detail
            // names restore_memory.
            if let (Some(checkpoint), None | Some(false)) =
                (&request.checkpoint_id, request.restore_memory)
            {
                if self.state().memory_checkpoints.contains(checkpoint) {
                    self.state().refused_creates.push(request.clone());
                    return Err(PlatformError::Conflict(
                        "Sandbox create returned a conflict (HTTP 409); this is typically \
                         transient: A pause checkpoint restores only with its memory: set \
                         restore_memory (CLI: --memory), or restore a regular checkpoint"
                            .into(),
                    ));
                }
            }
            if let Some(checkpoint) = &self.state().fail_create_from {
                if request.checkpoint_id.as_deref() == Some(checkpoint.as_str()) {
                    return Err(PlatformError::Other("the restore was refused".into()));
                }
            }
            let stuck = request.checkpoint_id.as_deref().is_some_and(|checkpoint| {
                self.state().stuck_restore_checkpoints.contains(checkpoint)
            });
            let id = self.add_sandbox(&request.name, request.labels.clone());
            let mut state = self.state();
            state.creates.push(request.clone());
            state
                .keys
                .insert(request.idempotency_key.clone(), id.clone());
            if let Some(checkpoint) = &request.checkpoint_id {
                let version = state.checkpoints[checkpoint].clone();
                state.guest_versions.insert(id.clone(), version);
            }
            if stuck {
                // The create is accepted, but the restore never finishes:
                // the sandbox sits Creating for good.
                state.sandboxes.get_mut(&id).unwrap().status = BotStatus::Creating;
            }
            if std::mem::take(&mut state.lose_next_create_reply) {
                return Err(PlatformError::Transient("connection reset".into()));
            }
            Ok(state.sandboxes[&id].clone())
        }
        .boxed()
    }

    fn get<'a>(&'a self, sandbox_id: &'a str) -> BoxFuture<'a, PlatformResult<BotSandbox>> {
        async move {
            let mut state = self.state();
            let mut sandbox = state.sandbox(sandbox_id)?.clone();
            if state.fail_get_when_creating && sandbox.status == BotStatus::Creating {
                return Err(PlatformError::Transient("connection reset".into()));
            }
            if state.unreachable_resumes.contains(sandbox_id) {
                return Err(PlatformError::Transient("connection reset".into()));
            }
            // A resume the platform accepted but cannot finish leaves the
            // sandbox paused with the failure's message.
            if sandbox.status == BotStatus::Paused {
                sandbox.error_message = state.stuck_resume_error.clone();
            }
            Ok(sandbox)
        }
        .boxed()
    }

    fn list<'a>(&'a self, label: &'a str) -> BoxFuture<'a, PlatformResult<Vec<BotSandbox>>> {
        async move {
            let mut state = self.state();
            state.label_lists.push(label.to_string());
            Ok(state
                .sandboxes
                .values()
                .filter(|sandbox| sandbox.labels.iter().any(|have| have == label))
                .cloned()
                .collect())
        }
        .boxed()
    }

    fn delete<'a>(&'a self, sandbox_id: &'a str) -> BoxFuture<'a, PlatformResult<()>> {
        async move {
            let mut state = self.state();
            if state.fail_delete {
                return Err(PlatformError::Other(
                    "the node holding the sandbox is gone".into(),
                ));
            }
            if let Ok(sandbox) = state.sandbox(sandbox_id) {
                sandbox.status = BotStatus::Stopped;
            }
            Ok(())
        }
        .boxed()
    }

    fn pause_with<'a>(
        &'a self,
        sandbox_id: &'a str,
        options: &'a pa_sandbox::PauseOptions,
    ) -> BoxFuture<'a, PlatformResult<Option<String>>> {
        self.state()
            .pause_options
            .push((sandbox_id.to_string(), options.clone()));
        self.pause(sandbox_id)
    }

    fn pause<'a>(&'a self, sandbox_id: &'a str) -> BoxFuture<'a, PlatformResult<Option<String>>> {
        async move {
            let mut state = self.state();
            state.pauses += 1;
            if state.checkpoint_storage_full {
                return Err(PlatformError::CheckpointQuota("HTTP 429".into()));
            }
            if state.refuse_pause {
                return Err(PlatformError::Other("VM cannot be paused".into()));
            }
            state.sandbox(sandbox_id)?.status = BotStatus::Paused;
            let checkpoint = state.new_id("ckpt");
            let version = state
                .guest_versions
                .get(sandbox_id)
                .cloned()
                .unwrap_or_default();
            state.checkpoints.insert(checkpoint.clone(), version);
            let origin = (sandbox_id.to_string(), state.stamp());
            state.checkpoint_origins.insert(checkpoint.clone(), origin);
            // A pause freezes memory with the disk.
            state.memory_checkpoints.insert(checkpoint.clone());
            if state.pause_checkpoints_pending {
                state.pending_checkpoints.insert(checkpoint.clone());
            }
            Ok(Some(checkpoint))
        }
        .boxed()
    }

    fn resume<'a>(&'a self, sandbox_id: &'a str) -> BoxFuture<'a, PlatformResult<BotSandbox>> {
        async move {
            let mut state = self.state();
            let secrets = state.secrets.clone();
            state.secrets_at_resume.push(secrets);
            state.resumes += 1;
            if state.resume_refused
                || state
                    .refuse_resume_after
                    .is_some_and(|after| state.resumes > after)
            {
                return Err(PlatformError::ServiceUnavailable(
                    "Failed to resume sandbox: No node can restore the pause now".into(),
                ));
            }
            if state.resume_network_fault {
                return Err(PlatformError::Transient("connection reset".into()));
            }
            if state.stuck_resume_paused {
                // The call is accepted (HTTP 202), but the sandbox never
                // leaves Paused and reports no failure.
                let mut sandbox = state.sandbox(sandbox_id)?.clone();
                sandbox.error_message = None;
                if state.fail_get_after_stuck_resume {
                    state.unreachable_resumes.insert(sandbox_id.to_string());
                }
                return Ok(sandbox);
            }
            if state.stuck_resume_error.is_some() {
                // The call is accepted, but the sandbox stays paused; the
                // reply predates the failure, like the platform's.
                let mut sandbox = state.sandbox(sandbox_id)?.clone();
                sandbox.error_message = None;
                return Ok(sandbox);
            }
            let sandbox = state.sandbox(sandbox_id)?;
            sandbox.status = BotStatus::Running;
            Ok(sandbox.clone())
        }
        .boxed()
    }

    fn list_checkpoints<'a>(
        &'a self,
        label: &'a str,
    ) -> BoxFuture<'a, PlatformResult<Vec<BotCheckpoint>>> {
        async move {
            let mut state = self.state();
            if state.fail_checkpoint_lists > 0 {
                state.fail_checkpoint_lists -= 1;
                return Err(PlatformError::Other("the listing was refused".into()));
            }
            if state.fail_checkpoint_list {
                return Err(PlatformError::Transient("checkpoint list is down".into()));
            }
            let mut listed: Vec<BotCheckpoint> = state
                .checkpoint_origins
                .iter()
                .filter(|(id, (sandbox_id, _))| {
                    state.checkpoints.contains_key(*id)
                        && state
                            .sandboxes
                            .get(sandbox_id)
                            .is_some_and(|sandbox| sandbox.labels.iter().any(|have| have == label))
                })
                .map(|(id, (_, created_at))| BotCheckpoint {
                    id: id.clone(),
                    durable: !state.pending_checkpoints.contains(id)
                        && !state.failed_checkpoints.contains(id),
                    failed: state.failed_checkpoints.contains(id),
                    has_memory: !state.misreport_memory && state.memory_checkpoints.contains(id),
                    created_at: created_at.clone(),
                })
                .collect();
            listed.sort_by(|a, b| a.created_at.cmp(&b.created_at));
            Ok(listed)
        }
        .boxed()
    }

    fn checkpoint<'a>(&'a self, sandbox_id: &'a str) -> BoxFuture<'a, PlatformResult<String>> {
        async move {
            let mut state = self.state();
            state.sandbox(sandbox_id)?;
            let checkpoint = state.new_id("ckpt");
            let version = state
                .guest_versions
                .get(sandbox_id)
                .cloned()
                .unwrap_or_default();
            state.checkpoints.insert(checkpoint.clone(), version);
            let origin = (sandbox_id.to_string(), state.stamp());
            state.checkpoint_origins.insert(checkpoint.clone(), origin);
            Ok(checkpoint)
        }
        .boxed()
    }

    fn wait_checkpoint<'a>(&'a self, checkpoint_id: &'a str) -> BoxFuture<'a, PlatformResult<()>> {
        async move {
            self.state().pending_checkpoints.remove(checkpoint_id);
            Ok(())
        }
        .boxed()
    }

    fn durable_checkpoint<'a>(
        &'a self,
        checkpoint_id: &'a str,
    ) -> BoxFuture<'a, PlatformResult<Option<BotCheckpoint>>> {
        async move {
            let mut state = self.state();
            if state.resume_finishes_during_fallback {
                // The stuck resume finishes while the checkpoint is
                // verified.
                for sandbox in state.sandboxes.values_mut() {
                    if sandbox.status == BotStatus::Paused {
                        sandbox.status = BotStatus::Running;
                    }
                }
            }
            // The upload finishes between the listing and this query.
            if state.durable_on_query.remove(checkpoint_id) {
                state.pending_checkpoints.remove(checkpoint_id);
            }
            let durable = state.checkpoints.contains_key(checkpoint_id)
                && !state.pending_checkpoints.contains(checkpoint_id)
                && !state.failed_checkpoints.contains(checkpoint_id);
            if !durable {
                return Ok(None);
            }
            Ok(Some(BotCheckpoint {
                id: checkpoint_id.to_string(),
                durable: true,
                failed: false,
                has_memory: !state.misreport_memory
                    && state.memory_checkpoints.contains(checkpoint_id),
                created_at: state
                    .checkpoint_origins
                    .get(checkpoint_id)
                    .map(|(_, created_at)| created_at.clone())
                    .unwrap_or_default(),
            }))
        }
        .boxed()
    }

    fn delete_checkpoint<'a>(
        &'a self,
        checkpoint_id: &'a str,
    ) -> BoxFuture<'a, PlatformResult<()>> {
        async move {
            let mut state = self.state();
            state.checkpoints.remove(checkpoint_id);
            state.checkpoint_origins.remove(checkpoint_id);
            state.pending_checkpoints.remove(checkpoint_id);
            Ok(())
        }
        .boxed()
    }

    fn exec<'a>(
        &'a self,
        sandbox_id: &'a str,
        _run: &'a mut ExecRun,
        script: &'a str,
        env: &'a BTreeMap<String, String>,
        _stdin: Option<&'a [u8]>,
    ) -> BoxFuture<'a, PlatformResult<ExecOutput>> {
        async move {
            let mut state = self.state();
            if state.sandbox(sandbox_id)?.status != BotStatus::Running {
                return Err(PlatformError::Transient("gateway not ready".into()));
            }
            state.execs.push((script.to_string(), env.clone()));
            let mut output = ExecOutput::default();
            if script == GUEST_VERSION_SCRIPT {
                output.stdout = state
                    .guest_versions
                    .get(sandbox_id)
                    .cloned()
                    .unwrap_or_default();
                // The probe also requires the installer's tools on PATH.
                if state.guest_tools_missing {
                    output.stdout.clear();
                }
            } else if script == INSTALL_SCRIPT {
                state.installs += 1;
                output.exit_code = state.install_exit_code;
                if output.exit_code == 0 {
                    state
                        .guest_versions
                        .insert(sandbox_id.to_string(), env["PA_VERSION"].clone());
                    state.guest_tools_missing = false;
                }
            } else if script == ALLOW_SPAWNS_SCRIPT {
                // The nested-spawn settings write: it succeeds.
            } else if script == PRIME_CONFIG_SCRIPT {
                // The guest prime CLI config write: it succeeds.
            } else if script == version::TARBALL_CHECK_SCRIPT {
                // The guest's tarball copy, digested like the real check:
                // present with the right bytes unless the test removed or
                // truncated it.
                let copy = state
                    .harness_files
                    .get(sandbox_id)
                    .and_then(|files| files.get(&env["PA_GUEST_TARBALL"]));
                output.exit_code = match copy {
                    Some(bytes)
                        if state.tarball_missing
                            || super::sha256_hex(bytes) != env["PA_TARBALL_SHA256"] =>
                    {
                        1
                    }
                    Some(_) => 0,
                    None => 1,
                };
            } else if script == version::TARBALL_DIR_SCRIPT {
                // The durable tarball directory is made.
            } else if script == version::TARBALL_RESTORE_SCRIPT {
                // The copy-only restore: honors the simulated failure.
                output.exit_code = state.install_exit_code;
            } else if script == version::GUEST_STATE_SCRIPT {
                // The guest daemon's session state, when it answers.
                match state.guest_states.get(sandbox_id) {
                    Some(state) => output.stdout = state.to_string(),
                    None => output.exit_code = 1,
                }
            } else if script == super::harness_sync::HARNESS_PROBE_SCRIPT {
                // The sha256 probe of the bot's global harness state.
                let path = env["PA_HARNESS_STATE"].clone();
                output.stdout = match state
                    .harness_files
                    .get(sandbox_id)
                    .and_then(|files| files.get(&path))
                {
                    Some(bytes) => super::sha256_hex(bytes),
                    None => super::harness_sync::NO_STATE_MARKER.to_string(),
                };
                if std::mem::take(&mut state.harness_write_after_probe) {
                    // A guest harness save lands right after the probe.
                    state
                        .harness_files
                        .get_mut(sandbox_id)
                        .and_then(|files| files.get_mut(&path))
                        .expect("the probed guest state")
                        .extend_from_slice(b" ");
                }
            } else if script == super::harness_sync::HARNESS_MOVE_SCRIPT {
                // The real script only replaces an unchanged state file.
                let files = state
                    .harness_files
                    .entry(sandbox_id.to_string())
                    .or_default();
                let current = files.get(&env["PA_HARNESS_STATE"]).cloned();
                // The real script's `[ -n ]` reads an empty value as no
                // expectation at all.
                let expected = env
                    .get("PA_EXPECTED_SHA")
                    .filter(|sha| !sha.is_empty())
                    .cloned();
                let unchanged = match (&expected, &current) {
                    (Some(expected), Some(bytes)) => super::sha256_hex(bytes) == *expected,
                    (Some(_), None) | (None, Some(_)) => false,
                    (None, None) => true,
                };
                if unchanged {
                    let bytes = files
                        .remove(&env["PA_HARNESS_TMP"])
                        .expect("the uploaded temp harness state");
                    files.insert(env["PA_HARNESS_STATE"].clone(), bytes);
                } else {
                    output.exit_code = 3;
                    output.stderr = "the bot's harness changed during the sync".to_string();
                }
            } else {
                assert!(env.contains_key("BOT_CLIENT"), "unexpected guest script");
                let file = env
                    .get("BOT_SESSION_FILE")
                    .cloned()
                    .unwrap_or_else(|| format!("/root/{sandbox_id}.jsonl"));
                output.stdout = serde_json::json!({
                    "activeSessionId": format!("guest-{sandbox_id}"),
                    "sessionFile": file,
                })
                .to_string();
            }
            Ok(output)
        }
        .boxed()
    }

    fn upload<'a>(
        &'a self,
        sandbox_id: &'a str,
        path: &'a str,
        bytes: &'a [u8],
    ) -> BoxFuture<'a, PlatformResult<()>> {
        async move {
            let mut state = self.state();
            state
                .uploads
                .push((sandbox_id.to_string(), path.to_string(), bytes.len()));
            if state.upload_fails {
                return Err(PlatformError::Transient("upload refused".into()));
            }
            state
                .harness_files
                .entry(sandbox_id.to_string())
                .or_default()
                .insert(path.to_string(), bytes.to_vec());
            Ok(())
        }
        .boxed()
    }

    fn download<'a>(
        &'a self,
        sandbox_id: &'a str,
        path: &'a str,
    ) -> BoxFuture<'a, PlatformResult<Vec<u8>>> {
        async move {
            let mut state = self.state();
            if state.sandbox(sandbox_id)?.status != BotStatus::Running {
                return Err(PlatformError::Transient("gateway not ready".into()));
            }
            state.harness_downloads += 1;
            let bytes = state
                .harness_files
                .get(sandbox_id)
                .and_then(|files| files.get(path))
                .cloned()
                .ok_or_else(|| PlatformError::NotFound(format!("no {path} in the bot")))?;
            if std::mem::take(&mut state.harness_write_after_download) {
                // A guest harness save lands between the download and the
                // push: the stored file moves past the downloaded bytes.
                state
                    .harness_files
                    .get_mut(sandbox_id)
                    .and_then(|files| files.get_mut(path))
                    .expect("the downloaded guest state")
                    .extend_from_slice(b" ");
            }
            Ok(bytes)
        }
        .boxed()
    }

    fn open_stream<'a>(
        &'a self,
        sandbox_id: &'a str,
        command: &'a CommandSpec,
    ) -> BoxFuture<'a, PlatformResult<ExecStreamHalves>> {
        async move {
            if command.cmd == "tar" {
                // A file pull: the guest streams one gzip archive, then
                // its tar ends however the test scripted it.
                let (bytes, end) = {
                    let mut state = self.state();
                    if state.sandbox(sandbox_id)?.status != BotStatus::Running {
                        return Err(PlatformError::Transient("gateway not ready".into()));
                    }
                    (
                        state.tar_bytes.clone(),
                        state
                            .tar_end
                            .clone()
                            .unwrap_or_else(|| super::exec_stream::ExecEnd {
                                exit_code: Some(0),
                                ..super::exec_stream::ExecEnd::default()
                            }),
                    )
                };
                let (read, mut guest_stdout) = tokio::io::duplex(64 * 1024);
                let (guest_stdin, write) = tokio::io::duplex(64 * 1024);
                let (ended_send, ended) = tokio::sync::oneshot::channel();
                // The write runs in its own task: a stream larger than
                // the duplex buffer would otherwise fill it before any
                // consumer drains it and this call could never return.
                tokio::spawn(async move {
                    let _ = guest_stdout.write_all(&bytes).await;
                    drop(guest_stdout);
                    let _ = ended_send.send(end);
                });
                drop(guest_stdin);
                return Ok(ExecStreamHalves { read, write, ended });
            }
            assert_eq!(command.args[1], super::link::RELAY_SCRIPT);
            let version = {
                let mut state = self.state();
                if state.sandbox(sandbox_id)?.status != BotStatus::Running {
                    return Err(PlatformError::Transient("gateway not ready".into()));
                }
                state
                    .guest_app_version
                    .clone()
                    .unwrap_or_else(|| crate::protocol::app_version().to_string())
            };
            let (read, mut guest_stdout) = tokio::io::duplex(4096);
            let (guest_stdin, write) = tokio::io::duplex(4096);
            let (ended_send, ended) = tokio::sync::oneshot::channel();
            if let Some(end) = self.state().relay_end.clone() {
                let _ = ended_send.send(end);
                return Ok(ExecStreamHalves { read, write, ended });
            }
            let hello = serde_json::json!({
                "type": "daemon_hello",
                "appVersion": version,
                "protocol": {
                    "name": pa_types::daemon::DAEMON_PROTOCOL_NAME,
                    "version": pa_types::daemon::DAEMON_PROTOCOL_VERSION,
                },
            });
            guest_stdout
                .write_all(format!("{hello}\n").as_bytes())
                .await
                .unwrap();
            self.state().links.push((guest_stdout, guest_stdin));
            Ok(ExecStreamHalves { read, write, ended })
        }
        .boxed()
    }

    fn credentials<'a>(
        &'a self,
        provider: Option<&'a str>,
        github: bool,
        _reserved_hosts: usize,
    ) -> BoxFuture<'a, PlatformResult<GuestCredentials>> {
        async move {
            let mut state = self.state();
            state.credential_calls += 1;
            if std::mem::take(&mut state.fail_next_credentials) {
                return Err(PlatformError::Transient("connection reset".into()));
            }
            if let Some(provider) = provider {
                if state.refuse_providers.contains(provider) {
                    return Err(PlatformError::Other(format!(
                        "A bot cannot run on {provider}: its requests do not carry an API key \
                         the platform can inject"
                    )));
                }
            }
            let mut network_rules: BTreeMap<String, pa_sandbox::HeaderRule> = (0..state.key_hosts)
                .map(|n| {
                    let rule = pa_sandbox::HeaderRule {
                        headers: BTreeMap::new(),
                    };
                    (format!("key{n}.example.com"), rule)
                })
                .collect();
            if github {
                network_rules.insert(
                    "api.github.com".to_string(),
                    pa_sandbox::HeaderRule {
                        headers: BTreeMap::from([(
                            "Authorization".to_string(),
                            "Bearer ${prime.secrets.PRIME_AGENT_GITHUB_OWNER}".to_string(),
                        )]),
                    },
                );
            }
            Ok(GuestCredentials {
                network_rules,
                auth_json: None,
                mcp_servers: None,
                mcp_connections: None,
                prime_config_json: None,
            })
        }
        .boxed()
    }

    fn owner(&self) -> &'static str {
        "OWNER"
    }

    fn put_secret<'a>(
        &'a self,
        name: &'a str,
        value: &'a str,
        _description: &'a str,
    ) -> BoxFuture<'a, PlatformResult<()>> {
        async move {
            let mut state = self.state();
            state.secret_puts += 1;
            if std::mem::take(&mut state.fail_next_secret_put) {
                return Err(PlatformError::Transient("secret put refused".into()));
            }
            state.secrets.insert(name.to_string(), value.to_string());
            Ok(())
        }
        .boxed()
    }

    fn delete_secret<'a>(&'a self, name: &'a str) -> BoxFuture<'a, PlatformResult<()>> {
        async move {
            let mut state = self.state();
            state.secret_deletes.push(name.to_string());
            state.secrets.remove(name);
            Ok(())
        }
        .boxed()
    }

    fn secret_names(&self) -> BoxFuture<'_, PlatformResult<Vec<String>>> {
        async move { Ok(self.state().secrets.keys().cloned().collect()) }.boxed()
    }

    fn set_network_rules<'a>(
        &'a self,
        sandbox_id: &'a str,
        rules: &'a BTreeMap<String, pa_sandbox::HeaderRule>,
    ) -> BoxFuture<'a, PlatformResult<()>> {
        async move {
            self.state()
                .rule_updates
                .push((sandbox_id.to_string(), rules.keys().cloned().collect()));
            Ok(())
        }
        .boxed()
    }
}

/// The local-tarball override for one test. The variable is
/// process-global, and a parallel test's install can resolve it while
/// this test runs and read the file after this test's dir is gone, so
/// the tarball lives in a directory that outlives the test.
fn local_tarball_override(bytes: &[u8]) -> crate::test_support::KernelEnvOverride {
    let tarball = tempfile::tempdir().unwrap().keep().join("bot.tar.gz");
    std::fs::write(&tarball, bytes).unwrap();
    crate::test_support::KernelEnvOverride::apply(&[(
        version::TARBALL_OVERRIDE_ENV,
        Some(tarball.display().to_string()),
    )])
}

pub(crate) fn setup() -> (tempfile::TempDir, Arc<FakePlatform>, BotManager) {
    let dir = tempfile::tempdir().unwrap();
    let platform = Arc::new(FakePlatform::default());
    let manager =
        BotManager::new(dir.path(), Arc::clone(&platform) as Arc<dyn BotPlatform>).unwrap();
    (dir, platform, manager)
}

/// New bots boot the public Python base, so any Prime account can spawn
/// one; `PRIME_AGENT_BOT_IMAGE` opts a machine into the prebuilt image.
#[test]
fn the_default_bot_image_is_public() {
    assert_eq!(super::DEFAULT_BOT_IMAGE, "python:3.12-bookworm");
    assert_eq!(super::resolve_bot_image(None), "python:3.12-bookworm");
    assert_eq!(super::resolve_bot_image(Some("")), "python:3.12-bookworm");
    assert_eq!(
        super::resolve_bot_image(Some("prime/primeintellect/prime-agent-bot:latest")),
        "prime/primeintellect/prime-agent-bot:latest"
    );
}

/// Write one saved session file under the agent dir's sessions root and
/// return its durable session id, as boot reconcile proves an owner.
fn saved_session(dir: &Path, name: &str) -> String {
    let sessions = crate::paths::sessions_dir(dir).unwrap();
    std::fs::create_dir_all(&sessions).unwrap();
    let mut session = crate::session_store::SessionFile::create("/work", None, 0);
    session.append_session_info(name);
    session.append_message(&serde_json::json!({
        "role": "user", "content": "hi", "timestamp": 1u64
    }));
    let path = sessions.join(crate::session_store::session_file_name(
        session.session_id(),
    ));
    session.set_path(path);
    session.rewrite().unwrap();
    session.session_id().to_string()
}

pub(crate) fn spec(bot_id: &str) -> BotSpec {
    BotSpec {
        bot_id: bot_id.to_string(),
        name: "helper".to_string(),
        owner_session_id: "owner-1".to_string(),
        model: Some("prime-inference/model-a".to_string()),
        thinking: None,
        prompt: "hello".to_string(),
        github: false,
        git_identity: None,
        bots: false,
        cpu: None,
        memory_gb: None,
    }
}

/// A relay-configured spawn: the bot's sandbox gets a header rule for
/// the relay host only (never the Prime API host), the platform secret
/// holds its pause token, the bootstrap carries the self-pause
/// configuration, and the relay registration carries the sandbox id.
#[tokio::test]
async fn a_relay_configured_spawn_arms_the_guest_self_pause() {
    let (dir, platform, manager) = setup();
    // The stub relay: it answers the registration and records it.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let relay = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 4096];
        // Read until the full request (headers plus the content length)
        // arrived, then answer.
        loop {
            let read = socket.read(&mut chunk).await.unwrap_or(0);
            if read == 0 {
                break;
            }
            buffer.extend_from_slice(&chunk[..read]);
            if let Some(header_end) = find_header_end(&buffer) {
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
        let _ = socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
            .await;
        buffer
    });
    std::fs::write(
        dir.path().join("settings.json"),
        serde_json::json!({
            "bots": {
                "relay": { "url": format!("http://{address}") },
                "selfPauseMinutes": 3,
            }
        })
        .to_string(),
    )
    .unwrap();
    super::manager::store_relay_token(dir.path(), Some("relay-owner-token")).unwrap();

    let spawned = manager.spawn(&spec("bot-relay")).await.unwrap();
    let sandbox_id = spawned.sandbox_id.clone().unwrap();
    let bot_id = spawned.bot_id.clone();
    let token = spawned.pause_token.clone().unwrap();

    // The rule set: the relay's host only, and never the Prime API host.
    // (A clone: a borrow of the fake's state would hold its lock for the
    // rest of the test and deadlock the reads below.)
    let create = platform.state().creates[0].clone();
    let host = address.ip().to_string();
    assert!(create.network_rules.contains_key(&host), "relay rule host");
    assert!(
        !create.network_rules.contains_key("api.primeintellect.ai"),
        "no Prime API rule"
    );
    let rule = &create.network_rules[&host];
    let value = rule.headers["Authorization"].clone();
    assert!(value.starts_with("Bearer ${prime.secrets.PRIME_AGENT_BOT_PAUSE_"));
    assert!(value.ends_with('}'));

    // The platform secret holds the pause token, keyed by the bot id.
    let name = format!(
        "PRIME_AGENT_BOT_PAUSE_{}",
        super::credentials::key_fingerprint(&bot_id)
    );
    assert_eq!(platform.state().secrets[&name], token);

    // The bootstrap env arms the guest's self-pause.
    let bootstrap = platform
        .state()
        .execs
        .iter()
        .find(|(script, _)| script.contains("prime-agent --mode daemon"))
        .map(|(_, env)| env.clone())
        .expect("the bootstrap ran");
    assert_eq!(
        bootstrap.get("PRIME_AGENT_BOT_ID").map(String::as_str),
        Some(bot_id.as_str())
    );
    assert_eq!(
        bootstrap
            .get("PRIME_AGENT_BOT_SANDBOX_ID")
            .map(String::as_str),
        Some(sandbox_id.as_str())
    );
    assert_eq!(
        bootstrap
            .get("PRIME_AGENT_BOT_SELF_PAUSE")
            .map(String::as_str),
        Some(super::GUEST_SELF_PAUSE_FILE)
    );
    assert_eq!(
        bootstrap.get("BOT_RELAY_URL").map(String::as_str),
        Some(format!("http://{address}").as_str())
    );
    assert_eq!(
        bootstrap.get("BOT_SELF_PAUSE_URL").map(String::as_str),
        Some(format!("http://{address}/api/bots/{bot_id}/pause").as_str())
    );
    assert_eq!(
        bootstrap.get("BOT_SELF_PAUSE_MINUTES").map(String::as_str),
        Some("3")
    );
    let bootstrap_script = platform
        .state()
        .execs
        .iter()
        .find(|(script, _)| script.contains("PRIME_AGENT_BOT_SELF_PAUSE"))
        .map(|(script, _)| script.clone())
        .expect("the self-pause writer ran");
    assert!(
        bootstrap_script.contains("\"relayUrl\""),
        "the guest configuration carries the relay URL"
    );

    // The registration reached the relay with the sandbox id and token.
    let registered = tokio::time::timeout(std::time::Duration::from_secs(5), relay)
        .await
        .unwrap()
        .unwrap();
    let request = String::from_utf8(registered).unwrap();
    assert!(
        request.starts_with(&format!("PUT /api/bots/{bot_id} ")),
        "the relay registration path: {request}"
    );
    assert!(request
        .to_ascii_lowercase()
        .contains("authorization: bearer relay-owner-token"));
    let body = request.split("\r\n\r\n").nth(1).unwrap_or_default();
    let body: serde_json::Value = serde_json::from_str(body.trim_end()).unwrap();
    assert_eq!(body["sandboxId"], serde_json::json!(sandbox_id));
    assert_eq!(body["pauseToken"], serde_json::json!(token));
}

/// A relay that records every request and answers 200 until aborted.
async fn relay_recorder() -> (
    std::net::SocketAddr,
    Arc<Mutex<Vec<String>>>,
    tokio::task::JoinHandle<()>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&requests);
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let request = read_request(&mut socket).await;
            recorded
                .lock()
                .unwrap()
                .push(String::from_utf8_lossy(&request).to_string());
            let _ = socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                .await;
        }
    });
    (address, requests, task)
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
        if let Some(header_end) = find_header_end(&buffer) {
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

/// Deleting a bot drops its relay registration and wake-up schedules, so a
/// paused bot can never fire after the owner deleted it.
#[tokio::test]
async fn deleting_a_bot_clears_its_relay_wakeups() {
    let (dir, _platform, manager) = setup();
    let (address, requests, relay) = relay_recorder().await;
    std::fs::write(
        dir.path().join("settings.json"),
        serde_json::json!({
            "bots": {
                "relay": { "url": format!("http://{address}") }
            }
        })
        .to_string(),
    )
    .unwrap();
    super::manager::store_relay_token(dir.path(), Some("relay-owner-token")).unwrap();
    let spawned = manager.spawn(&spec("bot-relay-delete")).await.unwrap();
    let bot_id = spawned.bot_id.clone();

    // Wait for the wake-time registration.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while requests.lock().unwrap().is_empty() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let first = requests
        .lock()
        .unwrap()
        .first()
        .cloned()
        .expect("the registration arrived");
    assert!(
        first.starts_with(&format!("PUT /api/bots/{bot_id} ")),
        "the registration ran first: {first}"
    );

    manager.delete(&bot_id).await.unwrap();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while requests.lock().unwrap().len() < 2 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let rows = requests.lock().unwrap().clone();
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert!(
        rows[1].starts_with(&format!("DELETE /api/bots/{bot_id} ")),
        "the delete path: {}",
        rows[1]
    );
    assert!(rows[1]
        .to_ascii_lowercase()
        .contains("authorization: bearer relay-owner-token"));
    relay.abort();
}

fn find_header_end(buffer: &[u8]) -> Option<usize> {
    buffer.windows(4).position(|window| window == b"\r\n\r\n")
}

/// A bot the guest paused by itself: the daemon's own pause is a no-op
/// (no second platform pause), and a wake resumes it.
#[tokio::test(start_paused = true)]
async fn a_bot_paused_by_the_guest_needs_no_second_pause() {
    let (_dir, platform, manager) = setup();
    let spawned = manager.spawn(&spec("bot-guest-paused")).await.unwrap();
    let sandbox_id = spawned.sandbox_id.clone().unwrap();
    // The guest paused it while the owner was offline.
    platform
        .state()
        .sandboxes
        .get_mut(&sandbox_id)
        .unwrap()
        .status = BotStatus::Paused;
    let pause_calls_before = platform.state().pauses;

    let paused = manager.pause("bot-guest-paused").await.unwrap();
    assert_eq!(paused.status, BotStatus::Paused);
    assert_eq!(
        platform.state().pauses,
        pause_calls_before,
        "the daemon did not pause an already-paused sandbox"
    );

    let resumed = manager.ensure_running("bot-guest-paused").await.unwrap();
    assert_eq!(resumed.status, BotStatus::Running);
    assert_eq!(resumed.sandbox_id.as_deref(), Some(sandbox_id.as_str()));
}

/// A relay whose host another bot rule already uses: the spawn fails
/// loud instead of arming a bot whose pause token cannot ride its host.
#[tokio::test]
async fn a_relay_host_already_in_use_fails_the_spawn() {
    let (dir, platform, manager) = setup();
    // The fake's key rules name `key<n>.example.com` hosts.
    platform.state().key_hosts = 1;
    std::fs::write(
        dir.path().join("settings.json"),
        serde_json::json!({
            "bots": {
                "relay": { "url": "https://key0.example.com" },
                "selfPauseMinutes": 3,
            }
        })
        .to_string(),
    )
    .unwrap();
    let error = manager.spawn(&spec("bot-collide")).await.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("already carries another bot rule"),
        "{error:#}"
    );
    assert!(platform.state().sandboxes.is_empty(), "nothing leaked");
}

/// A relay configured after the spawn: the next wake pushes the
/// sandbox's rules, so the bot's pause token rides them. The push marks
/// the record, so a later wake does not push again.
#[tokio::test(start_paused = true)]
async fn a_relay_added_after_the_spawn_reaches_the_existing_sandbox() {
    let (dir, platform, manager) = setup();
    let spawned = manager.spawn(&spec("bot-late-relay")).await.unwrap();
    let sandbox_id = spawned.sandbox_id.clone().unwrap();
    assert!(spawned.pause_rule_host.is_none());
    assert!(platform.state().rule_updates.is_empty());

    std::fs::write(
        dir.path().join("settings.json"),
        serde_json::json!({
            "bots": {
                "relay": { "url": "https://relay.example" },
                "selfPauseMinutes": 3,
            }
        })
        .to_string(),
    )
    .unwrap();
    let woken = manager.ensure_running("bot-late-relay").await.unwrap();
    assert_eq!(woken.pause_rule_host.as_deref(), Some("relay.example"));
    let token = woken.pause_token.unwrap();

    // The wake pushed the sandbox's rules, and the relay's host rides them.
    let updates = platform.state().rule_updates.clone();
    assert_eq!(updates.len(), 1, "one rules push");
    assert_eq!(updates[0].0, sandbox_id);
    assert!(
        updates[0].1.contains(&"relay.example".to_string()),
        "the pushed hosts: {:?}",
        updates[0].1
    );
    // The pushed token is the one the record now carries.
    let name = format!(
        "PRIME_AGENT_BOT_PAUSE_{}",
        super::credentials::key_fingerprint("bot-late-relay")
    );
    assert_eq!(platform.state().secrets[&name], token);

    // The marker the push left stops the next wake from pushing again.
    let again = manager.ensure_running("bot-late-relay").await.unwrap();
    assert_eq!(again.pause_rule_host.as_deref(), Some("relay.example"));
    assert_eq!(platform.state().rule_updates.len(), 1, "no second push");
}

/// Deleting a bot removes its relay pause-token platform secret: the token
/// is per bot, so without this every deleted bot leaves a bearer-token
/// secret on the owner's account for good. The delete is driven by the
/// record's token, so it happens even after the relay setting went away.
#[tokio::test(start_paused = true)]
async fn deleting_a_bot_removes_its_pause_secret() {
    let (dir, platform, manager) = setup();
    std::fs::write(
        dir.path().join("settings.json"),
        serde_json::json!({
            "bots": { "relay": { "url": "https://relay.example" }, "selfPauseMinutes": 3 }
        })
        .to_string(),
    )
    .unwrap();
    // A runtime id, never a literal: the secret name derives from it
    // through an HMAC, and a literal would read as a hard-coded key to
    // the scanner.
    let bot_id = format!("bot-{}", uuid::Uuid::new_v4().simple());
    let spawned = manager.spawn(&spec(&bot_id)).await.unwrap();
    assert!(spawned.pause_token.is_some(), "the relay minted a token");
    let name = format!(
        "PRIME_AGENT_BOT_PAUSE_{}",
        super::credentials::key_fingerprint(&bot_id)
    );
    assert!(platform.state().secrets.contains_key(&name));

    std::fs::remove_file(dir.path().join("settings.json")).unwrap();
    manager.delete(&bot_id).await.unwrap();

    assert!(
        !platform.state().secrets.contains_key(&name),
        "the pause secret went with the bot"
    );
    assert_eq!(platform.state().secret_deletes, [name]);
}

/// A record from before the mint-and-write (the spawn minted a token for
/// every bot, secret or not) gets its secret on the first wake with a
/// relay configured: the pause rule must never name a secret the
/// platform does not hold. The value stays the record's own token, so a
/// rule or registration that already carries it keeps working.
#[tokio::test(start_paused = true)]
async fn a_legacy_token_gets_its_pause_secret_on_the_first_relay_wake() {
    let (dir, platform, manager) = setup();
    let bot_id = format!("bot-{}", uuid::Uuid::new_v4().simple());
    let spawned = manager.spawn(&spec(&bot_id)).await.unwrap();
    assert!(spawned.pause_token.is_none(), "no relay, no token");
    // The legacy shape: a token in the record, no secret on the platform.
    let path = super::registry::BotRegistry::path_in(dir.path());
    let mut file: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    file["bots"][&bot_id]["pauseToken"] = serde_json::json!("legacy-token");
    std::fs::write(&path, serde_json::to_string(&file).unwrap()).unwrap();
    drop(manager);
    let manager = BotManager::new(
        dir.path(),
        std::sync::Arc::clone(&platform) as std::sync::Arc<dyn BotPlatform>,
    )
    .unwrap();

    std::fs::write(
        dir.path().join("settings.json"),
        serde_json::json!({
            "bots": { "relay": { "url": "https://relay.example" }, "selfPauseMinutes": 3 }
        })
        .to_string(),
    )
    .unwrap();
    let woken = manager.ensure_running(&bot_id).await.unwrap();
    assert_eq!(woken.pause_token.as_deref(), Some("legacy-token"));
    let name = format!(
        "PRIME_AGENT_BOT_PAUSE_{}",
        super::credentials::key_fingerprint(&bot_id)
    );
    assert_eq!(
        platform.state().secrets.get(&name),
        Some(&"legacy-token".to_string()),
        "the legacy token's secret is written with its own value"
    );
    // The next wake re-asserts nothing: the secret is present.
    let puts = platform.state().secret_puts;
    manager.ensure_running(&bot_id).await.unwrap();
    assert_eq!(platform.state().secret_puts, puts, "no second write");
}

/// A spawn that fails after the mint leaves no pause secret behind: the
/// cleanup deletes by the bot's name, with or without a committed token.
#[tokio::test(start_paused = true)]
async fn a_failed_spawn_leaves_no_pause_secret_behind() {
    let (dir, platform, manager) = setup();
    std::fs::write(
        dir.path().join("settings.json"),
        serde_json::json!({
            "bots": { "relay": { "url": "https://relay.example" }, "selfPauseMinutes": 3 }
        })
        .to_string(),
    )
    .unwrap();
    // The install fails after the mint: the guest has no published
    // release to install.
    platform.state().install_exit_code = crate::bots::version::UNPUBLISHED_EXIT_CODE;
    let bot_id = format!("bot-{}", uuid::Uuid::new_v4().simple());

    let error = manager.spawn(&spec(&bot_id)).await.unwrap_err();
    assert!(!error.to_string().is_empty(), "{error:#}");
    let name = format!(
        "PRIME_AGENT_BOT_PAUSE_{}",
        super::credentials::key_fingerprint(&bot_id)
    );
    assert!(
        !platform.state().secrets.contains_key(&name),
        "the failed spawn's pause secret went with the bot"
    );
    assert!(platform.state().secret_deletes.contains(&name));
}

/// A wake whose relay rules push fails stays best effort: the bot
/// remains usable, and the stale marker retries the push later.
#[tokio::test(start_paused = true)]
async fn a_failed_relay_rules_push_does_not_block_the_wake() {
    let (dir, platform, manager) = setup();
    let spawned = manager.spawn(&spec("bot-push-fail")).await.unwrap();
    assert!(spawned.pause_rule_host.is_none());
    // The relay host now collides with a key rule, so the push fails.
    platform.state().key_hosts = 1;
    std::fs::write(
        dir.path().join("settings.json"),
        serde_json::json!({
            "bots": {
                "relay": { "url": "https://key0.example.com" },
                "selfPauseMinutes": 3,
            }
        })
        .to_string(),
    )
    .unwrap();
    let woken = manager.ensure_running("bot-push-fail").await.unwrap();
    assert_eq!(woken.status, BotStatus::Running);
    assert!(woken.pause_rule_host.is_none(), "the marker stays stale");
    assert!(
        platform.state().rule_updates.is_empty(),
        "nothing was pushed"
    );
}

/// Serves one probe connection the way the guest daemon does: a hello
/// line, then the reply the caller chose for the request line. The
/// listener is bound before the thread spawns (a probe that connects
/// first would otherwise fail its connection and leave the thread
/// blocked in accept forever), and the accept itself is bounded: a
/// probe that never connects must not hang the suite.
#[cfg(unix)]
fn serve_probe(socket: &Path, reply: String) -> std::thread::JoinHandle<String> {
    serve_probe_hello(socket, r#"{"type":"daemon_hello"}"#.to_string(), reply)
}

/// The same server with the hello line chosen: a guest waiting for an
/// upgrade names the protocol its own supervisor accepts.
#[cfg(unix)]
fn serve_probe_hello(
    socket: &Path,
    hello: String,
    reply: String,
) -> std::thread::JoinHandle<String> {
    use std::io::BufRead as _;
    use std::io::Write as _;
    let listener = std::os::unix::net::UnixListener::bind(socket).unwrap();
    std::thread::spawn(move || {
        listener
            .set_nonblocking(true)
            .expect("the probe listener goes nonblocking");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        let (stream, _) = loop {
            match listener.accept() {
                Ok(pair) => break pair,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "the probe never connected"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                Err(error) => panic!("the probe accept failed: {error}"),
            }
        };
        stream
            .set_nonblocking(false)
            .expect("the probe stream goes blocking");
        let mut writer = stream.try_clone().unwrap();
        writeln!(writer, "{hello}").unwrap();
        let mut line = String::new();
        std::io::BufReader::new(stream)
            .read_line(&mut line)
            .unwrap();
        writeln!(writer, "{reply}").unwrap();
        line
    })
}

/// The guest state probe speaks the supervisor's command envelope: a
/// bare command line is refused, so the request must carry it, and a
/// successful reply hands back the guest's own state.
#[cfg(unix)]
#[tokio::test]
async fn the_guest_state_probe_speaks_the_command_envelope() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("probe.sock");
    let served = serve_probe(
        &socket,
        r#"{"type":"response","command":"getState","success":true,"data":{"isStreaming":true}}"#
            .to_string(),
    );
    let status = std::process::Command::new("sh")
        .arg("-c")
        .arg(version::GUEST_STATE_SCRIPT)
        .env("BOT_DAEMON_SOCKET", &socket)
        .env("BOT_SESSION", "session-1")
        .env("BOT_PROTOCOL_NAME", pa_types::daemon::DAEMON_PROTOCOL_NAME)
        .env(
            "BOT_PROTOCOL_VERSION",
            pa_types::daemon::DAEMON_PROTOCOL_VERSION.to_string(),
        )
        .output()
        .expect("the probe runs");
    let requested = served.join().unwrap();
    // A hello without a protocol leaves the request on this build's own,
    // which this build itself accepts.
    let envelope =
        crate::protocol::parse_supervisor_command_line(requested.trim()).expect("the envelope");
    assert!(matches!(
        envelope.command,
        crate::protocol::DaemonCommand::GetState { .. }
    ));
    assert!(
        status.status.success(),
        "{}",
        String::from_utf8_lossy(&status.stderr)
    );
    let state: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(state["isStreaming"], true);
}

/// A guest whose hello names another protocol — an older guest waiting
/// for the very upgrade the probe guards — is asked in ITS protocol: the
/// request echoes the hello's, so its supervisor accepts the command.
#[cfg(unix)]
#[tokio::test]
async fn the_guest_state_probe_echoes_the_hello_protocol() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("probe.sock");
    let served = serve_probe_hello(
        &socket,
        r#"{"type":"daemon_hello","protocol":{"name":"prime-agent.daemon","version":6}}"#
            .to_string(),
        r#"{"type":"response","command":"getState","success":true,"data":{"isStreaming":false}}"#
            .to_string(),
    );
    let status = std::process::Command::new("sh")
        .arg("-c")
        .arg(version::GUEST_STATE_SCRIPT)
        .env("BOT_DAEMON_SOCKET", &socket)
        .env("BOT_SESSION", "session-1")
        .env("BOT_PROTOCOL_NAME", pa_types::daemon::DAEMON_PROTOCOL_NAME)
        .env(
            "BOT_PROTOCOL_VERSION",
            pa_types::daemon::DAEMON_PROTOCOL_VERSION.to_string(),
        )
        .output()
        .expect("the probe runs");
    let requested = served.join().unwrap();
    assert!(
        requested.contains(r#""version": 6"#),
        "the request echoes the hello's protocol: {requested}"
    );
    assert!(
        status.status.success(),
        "{}",
        String::from_utf8_lossy(&status.stderr)
    );
    let state: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(state["isStreaming"], false);
}

/// An unsuccessful response fails the probe instead of printing an empty
/// state: a refused request must never read as an idle guest, or the
/// install would kill a running answer.
#[cfg(unix)]
#[tokio::test]
async fn the_guest_state_probe_fails_an_unsuccessful_response() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("probe.sock");
    let served = serve_probe(
        &socket,
        r#"{"type":"response","command":"getState","success":false,"error":"no session"}"#
            .to_string(),
    );
    let status = std::process::Command::new("sh")
        .arg("-c")
        .arg(version::GUEST_STATE_SCRIPT)
        .env("BOT_DAEMON_SOCKET", &socket)
        .env("BOT_SESSION", "session-1")
        .env("BOT_PROTOCOL_NAME", pa_types::daemon::DAEMON_PROTOCOL_NAME)
        .env(
            "BOT_PROTOCOL_VERSION",
            pa_types::daemon::DAEMON_PROTOCOL_VERSION.to_string(),
        )
        .output()
        .expect("the probe runs");
    served.join().unwrap();
    assert!(
        !status.status.success(),
        "the refused request fails the probe"
    );
    assert!(status.stdout.is_empty(), "no state is printed");
}

#[tokio::test(start_paused = true)]
async fn spawn_pause_resume_delete() {
    let (dir, platform, manager) = setup();

    let spawned = manager.spawn(&spec("bot-a")).await.unwrap();
    assert_eq!(spawned.status, BotStatus::Running);
    assert_eq!(spawned.version, version::local_version());
    let sandbox_id = spawned.sandbox_id.clone().unwrap();
    assert_eq!(spawned.guest_session_id, format!("guest-{sandbox_id}"));
    assert_eq!(platform.state().installs, 1);
    let labels = &platform.live()[0].labels;
    assert!(labels.contains(&bot_label("bot-a")) && labels.contains(&owner_label("owner-1")));

    let paused = manager.pause("bot-a").await.unwrap();
    assert_eq!(paused.status, BotStatus::Paused);
    let checkpoint = paused.checkpoint_id.clone().unwrap();

    // Same version: resume reuses the sandbox and the guest session, no
    // reinstall and no version probe (the record's version is the guest's).
    let version_probes = |platform: &FakePlatform| {
        platform
            .state()
            .execs
            .iter()
            .filter(|(script, _)| script == version::GUEST_VERSION_SCRIPT)
            .count()
    };
    let probes = version_probes(&platform);
    let resumed = manager.ensure_running("bot-a").await.unwrap();
    assert_eq!(resumed.sandbox_id.as_deref(), Some(sandbox_id.as_str()));
    assert_eq!(resumed.guest_session_file, spawned.guest_session_file);
    assert_eq!(platform.state().installs, 1);
    assert_eq!(version_probes(&platform), probes);

    // The Mac upgraded while the bot slept: resume installs the Mac's version.
    manager.pause("bot-a").await.unwrap();
    assert!(
        !platform.state().checkpoints.contains_key(&checkpoint),
        "superseded checkpoint deleted"
    );
    platform
        .state()
        .guest_versions
        .insert(sandbox_id.clone(), "0.0.1".into());
    manager
        .update("bot-a", |record| record.version = "0.0.1".into())
        .unwrap();
    let upgraded = manager.ensure_running("bot-a").await.unwrap();
    assert_eq!(platform.state().installs, 2);
    assert_eq!(
        platform.state().guest_versions[&sandbox_id],
        version::local_version()
    );
    assert_eq!(upgraded.version, version::local_version());

    manager.delete("bot-a").await.unwrap();
    assert!(platform.live().is_empty());
    assert!(platform.state().checkpoints.is_empty());
    assert!(manager.list().is_empty());
    let reloaded = BotManager::new(dir.path(), platform as Arc<dyn BotPlatform>).unwrap();
    assert!(reloaded.list().is_empty());
    // Deleting again is a no-op.
    manager.delete("bot-a").await.unwrap();
}

/// A GitHub bot gets the header rules, the label, and a placeholder token
/// on every new sandbox.
#[tokio::test(start_paused = true)]
async fn a_github_bot_gets_rules_and_a_placeholder_only() {
    let (dir, platform, manager) = setup();
    let github = BotSpec {
        github: true,
        git_identity: Some(BotGitIdentity {
            name: "Ada".to_string(),
            email: "ada@example.com".to_string(),
        }),
        ..spec("bot-gh")
    };
    let spawned = manager.spawn(&github).await.unwrap();
    assert!(spawned.github);
    manager.spawn(&spec("bot-plain")).await.unwrap();
    // The sandbox is lost with its checkpoint behind it: the restored one
    // gets the same rules. (A loss with no checkpoint at all now refuses
    // the wake instead of opening a blank bot.)
    manager.pause("bot-gh").await.unwrap();
    platform
        .delete(spawned.sandbox_id.as_deref().unwrap())
        .await
        .unwrap();
    manager.ensure_running("bot-gh").await.unwrap();

    let state = platform.state();
    let github_label = super::GITHUB_LABEL.to_string();
    let creates: Vec<(bool, bool)> = state
        .creates
        .iter()
        .map(|create| {
            (
                create.labels.contains(&github_label),
                create.network_rules.contains_key("api.github.com"),
            )
        })
        .collect();
    assert_eq!(creates, [(true, true), (false, false), (true, true)]);
    let bootstraps: Vec<&BTreeMap<String, String>> = state
        .execs
        .iter()
        .filter(|(_, env)| env.contains_key("BOT_CLIENT"))
        .map(|(_, env)| env)
        .collect();
    let gh_token: Vec<Option<&str>> = bootstraps
        .iter()
        .map(|env| env.get("GH_TOKEN").map(String::as_str))
        .collect();
    let placeholder = Some(super::credentials::GUEST_API_KEY_PLACEHOLDER);
    assert_eq!(gh_token, [placeholder, None, placeholder]);
    assert_eq!(bootstraps[0]["BOT_GIT_NAME"], "Ada");
    assert_eq!(bootstraps[0]["BOT_GIT_EMAIL"], "ada@example.com");
    let registry =
        std::fs::read_to_string(super::registry::BotRegistry::path_in(dir.path())).unwrap();
    assert!(registry.contains("\"github\": true") || registry.contains("\"github\":true"));
}

#[tokio::test(start_paused = true)]
async fn create_retry_reuses_the_idempotency_key() {
    let (_dir, platform, manager) = setup();
    platform.state().lose_next_create_reply = true;

    let spawned = manager.spawn(&spec("bot-a")).await.unwrap();

    let live = platform.live();
    assert_eq!(
        live.len(),
        1,
        "the retried create returned the first sandbox"
    );
    assert_eq!(spawned.sandbox_id.as_deref(), Some(live[0].id.as_str()));
    assert_eq!(platform.state().keys.len(), 1);
}

#[tokio::test(start_paused = true)]
async fn credential_provisioning_retries_a_transport_error() {
    let (_dir, platform, manager) = setup();
    platform.state().fail_next_credentials = true;

    manager.spawn(&spec("bot-a")).await.unwrap();

    assert_eq!(platform.live().len(), 1);
}

/// A resume provisions no credentials: the guest keeps the auth its
/// create's bootstrap wrote.
#[tokio::test(start_paused = true)]
async fn a_resume_provisions_no_credentials() {
    let (_dir, platform, manager) = setup();
    let bot_id = format!("bot-{}", uuid::Uuid::new_v4().simple());
    manager.spawn(&spec(&bot_id)).await.unwrap();
    manager.pause(&bot_id).await.unwrap();
    let before = platform.state().credential_calls;

    let resumed = manager.ensure_running(&bot_id).await.unwrap();

    assert_eq!(resumed.status, BotStatus::Running);
    assert_eq!(platform.state().credential_calls, before);
}

#[tokio::test(start_paused = true)]
async fn duplicates_are_deleted_and_lost_records_rebuilt() {
    let (dir, platform, manager) = setup();
    let owner = saved_session(dir.path(), "owner");
    let labels = vec![
        BOT_LABEL.to_string(),
        bot_label("bot-a"),
        owner_label(&owner),
    ];
    let older = platform.add_sandbox("helper", labels.clone());
    let newer = platform.add_sandbox("helper", labels);

    manager.reconcile_on_boot().await.unwrap();

    let live: Vec<String> = platform
        .live()
        .into_iter()
        .map(|sandbox| sandbox.id)
        .collect();
    assert_eq!(live, vec![newer.clone()]);
    assert_ne!(older, newer);
    let record = manager.get("bot-a").unwrap();
    assert_eq!(record.sandbox_id.as_deref(), Some(newer.as_str()));
    assert_eq!(record.owner_session_id, owner);
    assert_eq!(record.name, "helper");

    // A sandbox that vanished while the Mac was away leaves a stopped record.
    platform.state().sandboxes.get_mut(&newer).unwrap().status = BotStatus::Stopped;
    let reloaded =
        BotManager::new(dir.path(), Arc::clone(&platform) as Arc<dyn BotPlatform>).unwrap();
    reloaded.reconcile_on_boot().await.unwrap();
    let record = reloaded.get("bot-a").unwrap();
    assert_eq!(record.status, BotStatus::Stopped);
    assert_eq!(record.sandbox_id, None);
}

/// A registry rebuilt from labels recovers a sized spawn's size: the
/// size labels the create wrote survive the lost registry file, so the
/// rebuild prices the bot and recreates its sandbox at the same size.
#[tokio::test(start_paused = true)]
async fn a_rebuilt_record_recovers_the_size_from_labels() {
    let (dir, platform, manager) = setup();
    let owner = saved_session(dir.path(), "owner");
    let mut sized = spec("bot-a");
    sized.owner_session_id = owner;
    sized.cpu = Some(8);
    sized.memory_gb = Some(16);
    manager.spawn(&sized).await.unwrap();

    // The registry file is lost; the sandbox lives on.
    std::fs::remove_file(super::registry::BotRegistry::path_in(dir.path())).unwrap();
    let reloaded =
        BotManager::new(dir.path(), Arc::clone(&platform) as Arc<dyn BotPlatform>).unwrap();
    reloaded.reconcile_on_boot().await.unwrap();
    let record = reloaded.get("bot-a").unwrap();
    assert_eq!(record.cpu, Some(8), "the rebuild keeps the size");
    assert_eq!(record.memory_gb, Some(16), "the rebuild keeps the size");
}

/// A registry rebuilt from labels keeps a bot's spawns flag from either
/// source: the spawns label a create wrote, or the marker a later
/// `allow_spawns` grant wrote.
#[tokio::test(start_paused = true)]
async fn a_rebuilt_record_keeps_the_spawns_flag() {
    let (dir, platform, manager) = setup();
    let owner = saved_session(dir.path(), "owner");
    let labels = |bot: &str| vec![BOT_LABEL.to_string(), bot_label(bot), owner_label(&owner)];
    let mut labeled = labels("bot-a");
    labeled.push(super::BOTS_LABEL.to_string());
    platform.add_sandbox("labeled", labeled);
    platform.add_sandbox("granted", labels("bot-b"));
    std::fs::create_dir_all(dir.path().join("bots")).unwrap();
    std::fs::write(dir.path().join("bots/spawns.json"), r#"["bot-b"]"#).unwrap();

    manager.reconcile_on_boot().await.unwrap();
    assert!(
        manager.get("bot-a").unwrap().bots,
        "the label keeps the flag"
    );
    assert!(
        manager.get("bot-b").unwrap().bots,
        "the marker keeps the flag"
    );
}

/// A labeled bot of another agent dir on the same team: its owner label
/// names a session this agent dir never held. Boot reconcile must leave it
/// alone: no adoption, no pause, no delete. The supervisor's post-reconcile
/// pause loop only walks the registry, so a bot never adopted is never
/// paused either.
#[tokio::test(start_paused = true)]
async fn boot_reconcile_leaves_a_foreign_bot_alone() {
    let (dir, platform, manager) = setup();
    let _owner = saved_session(dir.path(), "owner");
    let foreign = platform.add_sandbox(
        "chief-of-staff",
        vec![
            BOT_LABEL.to_string(),
            bot_label("bot-foreign"),
            owner_label("session-of-another-agent-dir"),
        ],
    );

    manager.reconcile_on_boot().await.unwrap();

    assert!(
        manager.get("bot-foreign").is_none(),
        "a foreign bot is never adopted"
    );
    assert!(manager.list().is_empty());
    assert_eq!(platform.state().pauses, 0, "never paused");
    assert_eq!(
        platform.state().sandboxes[&foreign].status,
        BotStatus::Running
    );
    assert_eq!(platform.live().len(), 1, "its sandbox is left alive");
}

/// An older bot without an owner label is not adopted either: with no
/// owner to prove, the safe default leaves it alone.
#[tokio::test(start_paused = true)]
async fn boot_reconcile_skips_a_bot_without_an_owner_label() {
    let (dir, platform, manager) = setup();
    let _owner = saved_session(dir.path(), "owner");
    let unlabeled =
        platform.add_sandbox("helper", vec![BOT_LABEL.to_string(), bot_label("bot-old")]);

    manager.reconcile_on_boot().await.unwrap();

    assert!(manager.get("bot-old").is_none());
    assert_eq!(
        platform.state().sandboxes[&unlabeled].status,
        BotStatus::Running
    );
    assert_eq!(platform.live().len(), 1, "its sandbox is left alive");
}

/// A lost record is still rebuilt when the owner is an RLM child of this
/// agent dir: the spawn ledger proves the owner by the DURABLE session id
/// of the edge's session file — never the rlm child id (`sub-…`), which no
/// owner label holds (a child worker seeds its owner label from its own
/// session file's id).
#[tokio::test(start_paused = true)]
async fn a_bot_of_a_spawn_ledger_child_is_adopted() {
    let (dir, platform, manager) = setup();
    // The child's session file lives outside the sessions root, so only
    // the ledger edge can prove its owner.
    let elsewhere = dir.path().join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    let mut session = crate::session_store::SessionFile::create("/work", None, 0);
    session.append_session_info("worker");
    session.append_message(&serde_json::json!({
        "role": "user", "content": "hi", "timestamp": 1u64
    }));
    let child_file = elsewhere.join(crate::session_store::session_file_name(
        session.session_id(),
    ));
    session.set_path(child_file.clone());
    session.rewrite().unwrap();
    let child_session_id = session.session_id().to_string();

    let sessions = crate::paths::sessions_dir(dir.path()).unwrap();
    std::fs::create_dir_all(&sessions).unwrap();
    crate::rlm_ledger::RlmSpawnLedger::new(dir.path(), &sessions, |_| {})
        .append_spawn(&crate::rlm_ledger::RlmSpawnInput {
            child_id: "sub-8f2c1a".to_string(),
            parent: sessions.join("parent.jsonl").to_string_lossy().into(),
            child: child_file.to_string_lossy().into(),
            depth: 1,
            name: "worker".to_string(),
            factory: None,
            decision_child: false,
            refine_child: false,
        })
        .unwrap();
    platform.add_sandbox(
        "helper",
        vec![
            BOT_LABEL.to_string(),
            bot_label("bot-child"),
            owner_label(&child_session_id),
        ],
    );

    manager.reconcile_on_boot().await.unwrap();

    assert_eq!(
        manager.get("bot-child").unwrap().owner_session_id,
        child_session_id
    );
}

#[tokio::test(start_paused = true)]
async fn errored_sandboxes_are_deleted() {
    let (_dir, platform, manager) = setup();
    let status = |id: &str| platform.state().sandboxes[id].status;
    let set_error = |id: &str| {
        platform.state().sandboxes.get_mut(id).unwrap().status = BotStatus::Error;
    };
    let spawned = manager.spawn(&spec("bot-a")).await.unwrap();
    let first = spawned.sandbox_id.unwrap();
    set_error(&first);

    // The errored sandbox is deleted, and a bot that already had a
    // session refuses the wake: a fresh cold boot would hand the owner a
    // blank bot with no transcript.
    let refused = manager.ensure_running("bot-a").await.unwrap_err();
    assert!(
        refused.to_string().contains("lost its sandbox"),
        "{refused}"
    );
    assert_eq!(status(&first), BotStatus::Stopped);

    // An errored sandbox the record does not track goes with the bot too.
    let untracked = platform.add_sandbox("helper", vec![bot_label("bot-a")]);
    set_error(&untracked);
    manager.delete("bot-a").await.unwrap();
    assert_eq!(status(&untracked), BotStatus::Stopped);
}

/// A bot that already had a session never cold-boots a fresh image when
/// its sandbox is gone and no checkpoint restores: that boot would open a
/// new, empty session and hand the owner a blank bot that lost its
/// transcript and its work. The wake refuses loudly instead, and nothing
/// is provisioned behind the refusal. RED-FIRST: origin/main booted the
/// fresh image silently here.
#[tokio::test(start_paused = true)]
async fn a_lost_sandbox_with_no_restore_refuses_instead_of_blank_booting() {
    let (_dir, platform, manager) = setup();
    let spawned = manager.spawn(&spec("bot-a")).await.unwrap();
    assert!(
        spawned.guest_session_file.is_some(),
        "the bot opened its session"
    );

    // The sandbox is gone, and the one checkpoint it left fails to
    // restore.
    manager.pause("bot-a").await.unwrap();
    let checkpoint = manager.get("bot-a").unwrap().checkpoint_id;
    platform.state().fail_create_from = checkpoint;
    let sandbox_id = manager.get("bot-a").unwrap().sandbox_id.unwrap();
    platform
        .state()
        .sandboxes
        .get_mut(&sandbox_id)
        .unwrap()
        .status = BotStatus::Stopped;

    let refused = manager.ensure_running("bot-a").await.unwrap_err();
    assert!(
        refused.to_string().contains("lost its sandbox"),
        "{refused}"
    );
    assert!(
        refused.to_string().contains("delete and respawn"),
        "{refused}"
    );
    // No fresh sandbox was provisioned behind the refusal.
    assert_eq!(
        platform.state().creates.len(),
        1,
        "only the original spawn created a sandbox"
    );
}

/// A spawn size reaches the create, an omitted size keeps the default,
/// and a checkpoint restore recreates the sandbox at the recorded size.
#[tokio::test(start_paused = true)]
async fn a_spawn_size_reaches_the_create_and_survives_a_restore() {
    let (_dir, platform, manager) = setup();
    let mut sized = spec("bot-a");
    sized.cpu = Some(8);
    sized.memory_gb = Some(16);
    let spawned = manager.spawn(&sized).await.unwrap();
    assert_eq!(spawned.cpu, Some(8));
    assert_eq!(spawned.memory_gb, Some(16));
    let first = platform.state().creates[0].clone();
    assert_eq!(first.cpu, Some(8));
    assert_eq!(first.memory_gb, Some(16));
    // The size rides the sandbox's labels, so a lost registry recovers it.
    assert!(first.labels.contains(&super::cpu_label(8)));
    assert!(first.labels.contains(&super::memory_label(16)));

    // An omitted size stays the small default on its own create.
    manager.spawn(&spec("bot-b")).await.unwrap();
    let plain = platform.state().creates.last().cloned().unwrap();
    assert_eq!(plain.cpu, None);
    assert_eq!(plain.memory_gb, None);

    // The sandbox is lost; the restore from the bot's checkpoint keeps
    // the recorded size.
    let durable = manager.pause("bot-a").await.unwrap().checkpoint_id.unwrap();
    let sandbox_id = manager.get("bot-a").unwrap().sandbox_id.unwrap();
    platform
        .state()
        .sandboxes
        .get_mut(&sandbox_id)
        .unwrap()
        .status = BotStatus::Stopped;
    manager.ensure_running("bot-a").await.unwrap();
    let restore = platform.state().creates.last().cloned().unwrap();
    assert_eq!(
        restore.checkpoint_id.as_deref(),
        Some(durable.as_str()),
        "the restore used the checkpoint"
    );
    assert_eq!(restore.cpu, Some(8), "the restore keeps the size");
    assert_eq!(restore.memory_gb, Some(16), "the restore keeps the size");
}

/// A spawn above the owner's size caps is refused before any create, and
/// the caps read the `bots.maxCpu` and `bots.maxMemoryGb` settings.
#[tokio::test(start_paused = true)]
async fn a_spawn_above_the_size_caps_is_refused() {
    let (dir, platform, manager) = setup();
    // No settings file: the default caps apply.
    let mut over = spec("bot-a");
    over.cpu = Some(17);
    let error = manager.spawn(&over).await.unwrap_err();
    assert!(error.to_string().contains("bots.maxCpu 16"), "{error}");
    let mut over = spec("bot-b");
    over.memory_gb = Some(33);
    let error = manager.spawn(&over).await.unwrap_err();
    assert!(error.to_string().contains("bots.maxMemoryGb 32"), "{error}");
    assert!(platform.state().creates.is_empty(), "nothing provisioned");

    // A settings file lowers the ceiling; a size within it spawns.
    std::fs::write(
        dir.path().join("settings.json"),
        serde_json::json!({ "bots": { "maxCpu": 4, "maxMemoryGb": 8 } }).to_string(),
    )
    .unwrap();
    let mut over = spec("bot-c");
    over.cpu = Some(8);
    let error = manager.spawn(&over).await.unwrap_err();
    assert!(error.to_string().contains("bots.maxCpu 4"), "{error}");
    let mut within = spec("bot-d");
    within.cpu = Some(4);
    within.memory_gb = Some(8);
    manager.spawn(&within).await.unwrap();
    assert_eq!(platform.state().creates.len(), 1);
}

/// A cap below the small default refuses an omitted size too: the
/// default is the size the sandbox would run at.
#[tokio::test(start_paused = true)]
async fn a_cap_below_the_default_refuses_an_omitted_size() {
    let (dir, platform, manager) = setup();
    std::fs::write(
        dir.path().join("settings.json"),
        serde_json::json!({ "bots": { "maxCpu": 1 } }).to_string(),
    )
    .unwrap();
    let error = manager.spawn(&spec("bot-a")).await.unwrap_err();
    assert!(
        error.to_string().contains("cpu=2 exceeds bots.maxCpu 1"),
        "{error}"
    );
    std::fs::write(
        dir.path().join("settings.json"),
        serde_json::json!({ "bots": { "maxMemoryGb": 2 } }).to_string(),
    )
    .unwrap();
    let error = manager.spawn(&spec("bot-b")).await.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("memory_gb=4 exceeds bots.maxMemoryGb 2"),
        "{error}"
    );
    assert!(platform.state().creates.is_empty(), "nothing provisioned");

    // An explicit size within the caps still spawns.
    std::fs::write(
        dir.path().join("settings.json"),
        serde_json::json!({ "bots": { "maxCpu": 1, "maxMemoryGb": 2 } }).to_string(),
    )
    .unwrap();
    let mut within = spec("bot-c");
    within.cpu = Some(1);
    within.memory_gb = Some(2);
    manager.spawn(&within).await.unwrap();
    assert_eq!(platform.state().creates.len(), 1);
}

/// Inside a bot, the owner's caps ride the nested context: the guest's
/// own settings never widen them.
#[tokio::test(start_paused = true)]
async fn refused_pause_checkpoints_and_restores() {
    let (_dir, platform, manager) = setup();
    let spawned = manager.spawn(&spec("bot-a")).await.unwrap();
    platform.state().refuse_pause = true;

    let stopped = manager.pause("bot-a").await.unwrap();
    assert_eq!(stopped.status, BotStatus::Stopped);
    assert!(platform.live().is_empty());
    let checkpoint = stopped.checkpoint_id.clone().unwrap();
    assert_eq!(
        stopped.generation,
        spawned.generation + 1,
        "the next cold boot gets a new key"
    );

    let restored = manager.ensure_running("bot-a").await.unwrap();
    assert_ne!(restored.sandbox_id, spawned.sandbox_id);
    let creates = platform.state().creates.clone();
    assert_eq!(
        creates.last().unwrap().checkpoint_id.as_deref(),
        Some(checkpoint.as_str())
    );
    // The restored disk holds the session file; the guest reopens it, and the version matches.
    assert_eq!(restored.guest_session_file, spawned.guest_session_file);
    assert_eq!(platform.state().installs, 1);
}

/// A checkpoint a pause froze holds the sandbox's memory: the platform
/// refuses a disk-only restore of it, so the restore create must ask for
/// the memory too.
#[tokio::test(start_paused = true)]
async fn a_pause_checkpoint_restores_with_its_memory() {
    let (_dir, platform, manager) = setup();
    manager.spawn(&spec("bot-a")).await.unwrap();
    let paused = manager.pause("bot-a").await.unwrap();
    let checkpoint = paused.checkpoint_id.clone().unwrap();
    let sandbox_id = paused.sandbox_id.unwrap();
    // The paused sandbox is gone: only a restore can bring the bot back.
    platform
        .state()
        .sandboxes
        .get_mut(&sandbox_id)
        .unwrap()
        .status = BotStatus::Stopped;
    manager.ensure_running("bot-a").await.unwrap();

    let creates = platform.state().creates.clone();
    let restore = creates.last().unwrap();
    assert_eq!(restore.checkpoint_id.as_deref(), Some(checkpoint.as_str()));
    assert_eq!(
        restore.restore_memory,
        Some(true),
        "a pause checkpoint restores only with its memory"
    );
    assert_eq!(creates.len(), 2, "spawn then one restore create");
}

/// A regular disk checkpoint holds no memory: it restores without
/// `restore_memory`, exactly as before.
#[tokio::test(start_paused = true)]
async fn a_disk_checkpoint_restores_without_memory() {
    let (_dir, platform, manager) = setup();
    let spawned = manager.spawn(&spec("bot-a")).await.unwrap();
    let sandbox_id = spawned.sandbox_id.clone().unwrap();
    // The manager's pause-refused fallback freezes a disk checkpoint.
    let disk = platform.checkpoint(&sandbox_id).await.unwrap();
    platform.wait_checkpoint(&disk).await.unwrap();
    platform
        .state()
        .sandboxes
        .get_mut(&sandbox_id)
        .unwrap()
        .status = BotStatus::Stopped;
    manager
        .update("bot-a", |record| {
            record.checkpoint_id = Some(disk.clone());
        })
        .unwrap();
    manager.ensure_running("bot-a").await.unwrap();

    let restore = platform.state().creates.last().cloned().unwrap();
    assert_eq!(restore.checkpoint_id.as_deref(), Some(disk.as_str()));
    assert_eq!(
        restore.restore_memory, None,
        "a disk checkpoint cold-boots its disk"
    );
}

/// When the checkpoint metadata says no memory but the platform still
/// refuses the disk-only restore, the create retries with the memory
/// under a fresh idempotency key, so the platform does not replay the
/// refusal.
#[tokio::test(start_paused = true)]
async fn a_refused_disk_restore_retries_with_memory_under_a_fresh_key() {
    let (_dir, platform, manager) = setup();
    manager.spawn(&spec("bot-a")).await.unwrap();
    let paused = manager.pause("bot-a").await.unwrap();
    let checkpoint = paused.checkpoint_id.clone().unwrap();
    let sandbox_id = paused.sandbox_id.unwrap();
    platform
        .state()
        .sandboxes
        .get_mut(&sandbox_id)
        .unwrap()
        .status = BotStatus::Stopped;
    // The metadata lies: the checkpoint reads as disk-only while the
    // create still refuses a disk-only restore of it.
    platform.state().misreport_memory = true;
    manager.ensure_running("bot-a").await.unwrap();

    let refused = platform.state().refused_creates.clone();
    assert_eq!(refused.len(), 1, "one disk-only create was refused");
    assert_eq!(
        refused[0].checkpoint_id.as_deref(),
        Some(checkpoint.as_str())
    );
    assert_eq!(refused[0].restore_memory, None);
    let creates = platform.state().creates.clone();
    assert_eq!(creates.len(), 2, "spawn, then the memory retry");
    let retried = &creates[1];
    assert_eq!(retried.checkpoint_id.as_deref(), Some(checkpoint.as_str()));
    assert_eq!(retried.restore_memory, Some(true));
    assert_ne!(
        retried.idempotency_key, refused[0].idempotency_key,
        "the memory retry must not replay the refusal"
    );
    assert_eq!(
        manager.get("bot-a").unwrap().status,
        BotStatus::Running,
        "the fallback restore brings the bot back"
    );
}

/// A transient failure on the disk create's first attempt must not lose
/// the memory fallback: the refusal surfaces from a later retry, and the
/// create still restores with the memory under the fresh key.
#[tokio::test(start_paused = true)]
async fn a_refusal_after_a_transient_create_still_falls_back_to_memory() {
    let (_dir, platform, manager) = setup();
    manager.spawn(&spec("bot-a")).await.unwrap();
    let paused = manager.pause("bot-a").await.unwrap();
    let checkpoint = paused.checkpoint_id.clone().unwrap();
    let sandbox_id = paused.sandbox_id.unwrap();
    platform
        .state()
        .sandboxes
        .get_mut(&sandbox_id)
        .unwrap()
        .status = BotStatus::Stopped;
    // The metadata lies (the checkpoint holds memory), and the disk
    // create's first attempt dies on the transport.
    platform.state().misreport_memory = true;
    platform.state().transient_next_create = true;
    manager.ensure_running("bot-a").await.unwrap();

    let refused = platform.state().refused_creates.clone();
    assert_eq!(refused.len(), 1, "the retried disk create was refused");
    assert_eq!(refused[0].restore_memory, None);
    let creates = platform.state().creates.clone();
    assert_eq!(creates.len(), 2, "spawn, then the memory retry");
    let retried = &creates[1];
    assert_eq!(retried.checkpoint_id.as_deref(), Some(checkpoint.as_str()));
    assert_eq!(retried.restore_memory, Some(true));
    assert_ne!(retried.idempotency_key, refused[0].idempotency_key);
    assert_eq!(
        manager.get("bot-a").unwrap().status,
        BotStatus::Running,
        "the fallback still brings the bot back"
    );
}

#[tokio::test(start_paused = true)]
async fn restore_falls_back_to_the_newest_durable_checkpoint() {
    let (_dir, platform, manager) = setup();
    manager.spawn(&spec("bot-a")).await.unwrap();
    let durable = manager.pause("bot-a").await.unwrap().checkpoint_id.unwrap();
    manager.ensure_running("bot-a").await.unwrap();
    platform.state().pause_checkpoints_pending = true;

    let paused = manager.pause("bot-a").await.unwrap();
    assert_eq!(paused.older_checkpoint_ids, vec![durable.clone()]);
    assert!(
        platform.state().checkpoints.contains_key(&durable),
        "kept until a newer one is durable"
    );

    // The paused sandbox is lost while its newest checkpoint still uploads.
    let sandbox_id = paused.sandbox_id.unwrap();
    platform
        .state()
        .sandboxes
        .get_mut(&sandbox_id)
        .unwrap()
        .status = BotStatus::Stopped;
    manager.ensure_running("bot-a").await.unwrap();
    let creates = platform.state().creates.clone();
    assert_eq!(
        creates.last().unwrap().checkpoint_id.as_deref(),
        Some(durable.as_str())
    );
}

/// A resume the platform keeps refusing (HTTP 503: no node can restore
/// the pause) trades the stuck sandbox for a fresh restore from its
/// verified durable checkpoint, so the bot wakes instead of staying
/// paused forever.
#[tokio::test(start_paused = true)]
async fn a_refused_resume_restores_the_durable_checkpoint() {
    let (_dir, platform, manager) = setup();
    manager.spawn(&spec("bot-a")).await.unwrap();
    let paused = manager.pause("bot-a").await.unwrap();
    let sandbox_id = paused.sandbox_id.clone().unwrap();
    let checkpoint = paused.checkpoint_id.clone().unwrap();
    platform.state().resume_refused = true;

    let resumed = manager.ensure_running("bot-a").await.unwrap();

    // The stuck sandbox is gone; the new one restored the checkpoint's
    // memory, and the bot runs on it.
    assert_eq!(
        platform.state().sandboxes[&sandbox_id].status,
        BotStatus::Stopped,
        "the stuck paused sandbox is deleted"
    );
    assert_ne!(resumed.sandbox_id.as_deref(), Some(sandbox_id.as_str()));
    assert_eq!(resumed.status, BotStatus::Running);
    let creates = platform.state().creates.clone();
    assert_eq!(creates.len(), 2);
    assert_eq!(
        creates[1].checkpoint_id.as_deref(),
        Some(checkpoint.as_str())
    );
    assert_eq!(creates[1].restore_memory, Some(true));
    assert_eq!(
        platform.state().installs,
        1,
        "no reinstall behind a restore"
    );
}

/// The refused resume keeps the paused sandbox when no durable
/// checkpoint exists: the sandbox is the only copy of the bot's state,
/// so the resume error surfaces instead.
#[tokio::test(start_paused = true)]
async fn a_refused_resume_without_a_checkpoint_keeps_the_sandbox() {
    let (_dir, platform, manager) = setup();
    manager.spawn(&spec("bot-a")).await.unwrap();
    // The pause's checkpoint never finishes uploading.
    platform.state().pause_checkpoints_pending = true;
    let paused = manager.pause("bot-a").await.unwrap();
    let sandbox_id = paused.sandbox_id.clone().unwrap();
    let pending = paused.checkpoint_id.clone().unwrap();
    platform.state().resume_refused = true;

    let error = manager.ensure_running("bot-a").await.unwrap_err();

    assert!(
        format!("{error:#}").contains("No node can restore the pause now"),
        "the resume error surfaces: {error:#}"
    );
    assert_eq!(
        platform.state().sandboxes[&sandbox_id].status,
        BotStatus::Paused,
        "the paused sandbox is never deleted"
    );
    assert_eq!(platform.state().creates.len(), 1);
    let record = manager.get("bot-a").unwrap();
    assert_eq!(record.sandbox_id.as_deref(), Some(sandbox_id.as_str()));
    assert_eq!(record.status, BotStatus::Paused);
    assert_eq!(record.checkpoint_id.as_deref(), Some(pending.as_str()));
}

/// A local network fault on the resume is not an unrestorable pause:
/// the sandbox stays paused and the error surfaces, even with a durable
/// checkpoint the fallback could have used.
#[tokio::test(start_paused = true)]
async fn a_network_fault_on_resume_keeps_the_sandbox() {
    let (_dir, platform, manager) = setup();
    manager.spawn(&spec("bot-a")).await.unwrap();
    let paused = manager.pause("bot-a").await.unwrap();
    let sandbox_id = paused.sandbox_id.clone().unwrap();
    assert!(
        paused.checkpoint_id.is_some(),
        "a durable checkpoint exists"
    );
    platform.state().resume_network_fault = true;

    let error = manager.ensure_running("bot-a").await.unwrap_err();

    let error = format!("{error:#}");
    assert!(error.contains("resume bot sandbox"), "{error}");
    assert!(error.contains("connection reset"), "{error}");
    assert_eq!(
        platform.state().sandboxes[&sandbox_id].status,
        BotStatus::Paused,
        "the paused sandbox is never deleted"
    );
    assert_eq!(platform.state().creates.len(), 1);
    assert_eq!(
        manager.get("bot-a").unwrap().sandbox_id.as_deref(),
        Some(sandbox_id.as_str())
    );
}

/// The fallback never rolls back past the pause's own checkpoint: while
/// it is still uploading, the paused sandbox holds the only copy of the
/// newest state, so an older durable checkpoint does not justify
/// deleting it.
#[tokio::test(start_paused = true)]
async fn a_pending_pause_checkpoint_keeps_the_stuck_sandbox() {
    let (_dir, platform, manager) = setup();
    manager.spawn(&spec("bot-a")).await.unwrap();
    // One durable checkpoint from an earlier pause.
    let durable = manager.pause("bot-a").await.unwrap().checkpoint_id.unwrap();
    manager.ensure_running("bot-a").await.unwrap();
    // The next pause's checkpoint never finishes uploading.
    platform.state().pause_checkpoints_pending = true;
    let paused = manager.pause("bot-a").await.unwrap();
    let sandbox_id = paused.sandbox_id.clone().unwrap();
    let pending = paused.checkpoint_id.clone().unwrap();
    platform.state().resume_refused = true;

    let error = manager.ensure_running("bot-a").await.unwrap_err();

    assert!(
        format!("{error:#}").contains("No node can restore the pause now"),
        "the resume error surfaces: {error:#}"
    );
    assert_eq!(
        platform.state().sandboxes[&sandbox_id].status,
        BotStatus::Paused,
        "the paused sandbox is never deleted"
    );
    assert_eq!(platform.state().creates.len(), 1);
    let record = manager.get("bot-a").unwrap();
    assert_eq!(record.checkpoint_id.as_deref(), Some(pending.as_str()));
    assert_eq!(record.older_checkpoint_ids, vec![durable.clone()]);
    assert!(
        platform.state().checkpoints.contains_key(&durable),
        "the older durable checkpoint is kept for when the upload ends"
    );
}

/// A checkpoint listing that fails proves nothing about what the paused
/// sandbox still holds: the fallback stays off and the resume error
/// surfaces, even with a durable checkpoint recorded.
#[tokio::test(start_paused = true)]
async fn a_failed_checkpoint_listing_keeps_the_stuck_sandbox() {
    let (_dir, platform, manager) = setup();
    manager.spawn(&spec("bot-a")).await.unwrap();
    let paused = manager.pause("bot-a").await.unwrap();
    let sandbox_id = paused.sandbox_id.clone().unwrap();
    assert!(
        paused.checkpoint_id.is_some(),
        "a durable checkpoint exists"
    );
    platform.state().fail_checkpoint_list = true;
    platform.state().resume_refused = true;

    let error = manager.ensure_running("bot-a").await.unwrap_err();

    assert!(
        format!("{error:#}").contains("No node can restore the pause now"),
        "the resume error surfaces: {error:#}"
    );
    assert_eq!(
        platform.state().sandboxes[&sandbox_id].status,
        BotStatus::Paused,
        "the paused sandbox is never deleted"
    );
    assert_eq!(platform.state().creates.len(), 1);
}

/// A resume the platform accepts twice but cannot finish — the sandbox
/// stays paused on its error — trades the sandbox for a durable
/// checkpoint restore like the refused one.
#[tokio::test(start_paused = true)]
async fn a_twice_failed_resume_restores_the_durable_checkpoint() {
    let (_dir, platform, manager) = setup();
    manager.spawn(&spec("bot-a")).await.unwrap();
    let paused = manager.pause("bot-a").await.unwrap();
    let sandbox_id = paused.sandbox_id.clone().unwrap();
    let checkpoint = paused.checkpoint_id.clone().unwrap();
    platform.state().stuck_resume_error = Some("No node can restore the pause now".to_string());

    let resumed = manager.ensure_running("bot-a").await.unwrap();

    assert_eq!(
        platform.state().sandboxes[&sandbox_id].status,
        BotStatus::Stopped,
        "the stuck paused sandbox is deleted"
    );
    assert_ne!(resumed.sandbox_id.as_deref(), Some(sandbox_id.as_str()));
    assert_eq!(resumed.status, BotStatus::Running);
    let creates = platform.state().creates.clone();
    assert_eq!(creates.len(), 2);
    assert_eq!(
        creates[1].checkpoint_id.as_deref(),
        Some(checkpoint.as_str())
    );
    assert_eq!(creates[1].restore_memory, Some(true));
}

/// A resume the platform accepts once and then refuses on the retry
/// falls back like one it refuses from the start: the in-loop retry's
/// 503 also trades the stuck sandbox for the durable checkpoint.
#[tokio::test(start_paused = true)]
async fn a_503_on_the_resumed_retry_restores_the_durable_checkpoint() {
    let (_dir, platform, manager) = setup();
    manager.spawn(&spec("bot-a")).await.unwrap();
    let paused = manager.pause("bot-a").await.unwrap();
    let sandbox_id = paused.sandbox_id.clone().unwrap();
    let checkpoint = paused.checkpoint_id.clone().unwrap();
    // The first resume is accepted but cannot finish; the retry is refused.
    platform.state().stuck_resume_error = Some("No node can restore the pause now".to_string());
    platform.state().refuse_resume_after = Some(1);

    let resumed = manager.ensure_running("bot-a").await.unwrap();

    assert!(
        platform.state().resumes > 1,
        "the retry ran before the fallback"
    );
    assert_eq!(
        platform.state().sandboxes[&sandbox_id].status,
        BotStatus::Stopped,
        "the stuck paused sandbox is deleted"
    );
    assert_ne!(resumed.sandbox_id.as_deref(), Some(sandbox_id.as_str()));
    assert_eq!(resumed.status, BotStatus::Running);
    let creates = platform.state().creates.clone();
    assert_eq!(creates.len(), 2);
    assert_eq!(
        creates[1].checkpoint_id.as_deref(),
        Some(checkpoint.as_str())
    );
    assert_eq!(creates[1].restore_memory, Some(true));
}

/// The fallback never leaves a second sandbox beside the stuck one: a
/// delete that fails keeps the paused sandbox and fails the wake, so the
/// next wake retries instead of leaking or colliding.
#[tokio::test(start_paused = true)]
async fn a_failed_delete_of_the_stuck_sandbox_fails_the_wake() {
    let (_dir, platform, manager) = setup();
    manager.spawn(&spec("bot-a")).await.unwrap();
    let paused = manager.pause("bot-a").await.unwrap();
    let sandbox_id = paused.sandbox_id.clone().unwrap();
    assert!(
        paused.checkpoint_id.is_some(),
        "a durable checkpoint exists"
    );
    platform.state().resume_refused = true;
    platform.state().fail_delete = true;

    let error = manager.ensure_running("bot-a").await.unwrap_err();

    let error = format!("{error:#}");
    assert!(
        error.contains("delete the paused sandbox that cannot resume"),
        "{error}"
    );
    assert_eq!(
        platform.state().sandboxes[&sandbox_id].status,
        BotStatus::Paused,
        "the stuck sandbox stays for the next wake"
    );
    assert_eq!(platform.state().creates.len(), 1, "no second sandbox");
    assert_eq!(
        manager.get("bot-a").unwrap().sandbox_id.as_deref(),
        Some(sandbox_id.as_str())
    );
}

/// A checkpoint restore the platform accepts but never finishes — the
/// sandbox sits `Creating` — is deleted once the per-restore cap
/// expires, and the next-older durable checkpoint restores in the same
/// wake, instead of holding the wake until the whole budget expires.
#[tokio::test]
async fn a_stuck_checkpoint_restore_times_out_and_falls_back() {
    let (_dir, platform, mut manager) = setup();
    // A runtime id, so no test fixture string reads as a key.
    let bot = format!("bot-{}", uuid::Uuid::new_v4().simple());
    // Both caps shrunk: this wake exercises the restore one.
    manager.set_restore_timeouts(Duration::from_millis(50), Duration::from_millis(50));
    manager.spawn(&spec(&bot)).await.unwrap();
    let older = manager.pause(&bot).await.unwrap().checkpoint_id.unwrap();
    manager.ensure_running(&bot).await.unwrap();
    let sandbox_id = manager.get(&bot).unwrap().sandbox_id.unwrap();
    // Outside this daemon, the relay's self-pause freezes a newer durable
    // checkpoint, and its restore then hangs. The paused sandbox ends:
    // only a checkpoint restore can bring the bot back.
    let newest = platform.external_checkpoint(&sandbox_id, true);
    platform
        .state()
        .stuck_restore_checkpoints
        .insert(newest.clone());
    platform
        .state()
        .sandboxes
        .get_mut(&sandbox_id)
        .unwrap()
        .status = BotStatus::Stopped;

    let woken = manager.ensure_running(&bot).await.unwrap();

    let creates = platform.state().creates.clone();
    assert_eq!(
        creates.len(),
        3,
        "the spawn, the stuck restore, the fallback restore"
    );
    assert_eq!(creates[1].checkpoint_id.as_deref(), Some(newest.as_str()));
    assert_eq!(
        creates[2].checkpoint_id.as_deref(),
        Some(older.as_str()),
        "the next-older durable checkpoint restores in the same wake"
    );
    assert_eq!(woken.status, BotStatus::Running);
    assert_eq!(
        platform.live().len(),
        1,
        "the stuck restore's sandbox is deleted, not leaked"
    );
    let record = manager.get(&bot).unwrap();
    assert_eq!(record.sandbox_id.as_deref(), woken.sandbox_id.as_deref());
    assert_eq!(
        record.checkpoint_id.as_deref(),
        Some(newest.as_str()),
        "the hung newest checkpoint stays the head for the next wake"
    );
}

/// A wake-budget expiry before the restore's own cap keeps the restoring
/// sandbox recorded: it may still be booting, so the next wake finds it
/// instead of deleting it under a cap it never reached.
#[tokio::test]
async fn a_wake_budget_expiry_before_the_restore_cap_keeps_the_sandbox() {
    let (_dir, platform, mut manager) = setup();
    // A runtime id, so no test fixture string reads as a key.
    let bot = format!("bot-{}", uuid::Uuid::new_v4().simple());
    // The restore cap stays long: the wake budget, shrunk below it, is
    // the deadline the restore's poll hits.
    manager.set_restore_timeouts(Duration::from_secs(30), Duration::from_millis(50));
    manager.spawn(&spec(&bot)).await.unwrap();
    manager.pause(&bot).await.unwrap().checkpoint_id.unwrap();
    manager.ensure_running(&bot).await.unwrap();
    let sandbox_id = manager.get(&bot).unwrap().sandbox_id.unwrap();
    // Outside this daemon, the relay's self-pause freezes a newer durable
    // checkpoint, and its restore then hangs. The paused sandbox ends:
    // only a checkpoint restore can bring the bot back.
    let newest = platform.external_checkpoint(&sandbox_id, true);
    platform
        .state()
        .stuck_restore_checkpoints
        .insert(newest.clone());
    platform
        .state()
        .sandboxes
        .get_mut(&sandbox_id)
        .unwrap()
        .status = BotStatus::Stopped;
    manager.set_operation_budget(Duration::from_millis(400));

    let error = manager.ensure_running(&bot).await.unwrap_err();

    let error = format!("{error:#}");
    assert!(
        error.contains("did not run within the operation budget"),
        "{error}"
    );
    let record = manager.get(&bot).unwrap();
    let restoring = record.sandbox_id.unwrap();
    assert_eq!(
        platform.state().sandboxes[&restoring].status,
        BotStatus::Creating,
        "the restoring sandbox stays for the next wake"
    );
    assert_eq!(
        platform.live().len(),
        1,
        "the restoring sandbox is kept, not deleted"
    );
    assert_eq!(
        platform.state().creates.len(),
        2,
        "the spawn and the hung restore, no fallback create"
    );
    assert_eq!(
        record.checkpoint_id.as_deref(),
        Some(newest.as_str()),
        "the hung newest checkpoint stays the head for the next wake"
    );
}

/// The stuck restore's delete failing keeps the sandbox recorded and
/// fails the wake: no second sandbox is created beside the stuck one,
/// and the next wake retries instead of leaking or colliding.
#[tokio::test]
async fn a_failed_delete_of_a_stuck_restore_fails_the_wake() {
    let (_dir, platform, mut manager) = setup();
    // A runtime id, so no test fixture string reads as a key.
    let bot = format!("bot-{}", uuid::Uuid::new_v4().simple());
    manager.set_restore_timeouts(Duration::from_millis(50), Duration::from_millis(50));
    manager.spawn(&spec(&bot)).await.unwrap();
    let older = manager.pause(&bot).await.unwrap().checkpoint_id.unwrap();
    manager.ensure_running(&bot).await.unwrap();
    let sandbox_id = manager.get(&bot).unwrap().sandbox_id.unwrap();
    // Outside this daemon, the relay's self-pause freezes a newer durable
    // checkpoint, and its restore then hangs.
    let newest = platform.external_checkpoint(&sandbox_id, true);
    platform
        .state()
        .stuck_restore_checkpoints
        .insert(newest.clone());
    platform
        .state()
        .sandboxes
        .get_mut(&sandbox_id)
        .unwrap()
        .status = BotStatus::Stopped;
    platform.state().fail_delete = true;

    let error = manager.ensure_running(&bot).await.unwrap_err();

    let error = format!("{error:#}");
    assert!(
        error.contains("delete the sandbox stuck restoring a checkpoint"),
        "{error}"
    );
    let record = manager.get(&bot).unwrap();
    let stuck_id = record.sandbox_id.unwrap();
    assert_eq!(
        platform.state().sandboxes[&stuck_id].status,
        BotStatus::Creating,
        "the stuck sandbox stays for the next wake"
    );
    assert_eq!(
        platform.live().len(),
        1,
        "only the stuck sandbox exists; no duplicate was created"
    );
    assert_eq!(
        platform.state().creates.len(),
        2,
        "the spawn and the stuck restore, nothing else"
    );
    assert!(
        platform.state().checkpoints.contains_key(&older),
        "the fallback checkpoint is untouched"
    );
}

/// A resume the platform accepted (HTTP 202) but never finishes — the
/// sandbox sits `Paused` with no failure — is traded for its verified
/// durable checkpoint once the stuck-resume cap expires, exactly like a
/// resume the platform refused.
#[tokio::test]
async fn a_stuck_paused_resume_times_out_and_falls_back() {
    let (_dir, platform, mut manager) = setup();
    // A runtime id, so no test fixture string reads as a key.
    let bot = format!("bot-{}", uuid::Uuid::new_v4().simple());
    manager.set_restore_timeouts(Duration::from_millis(50), Duration::from_millis(50));
    manager.spawn(&spec(&bot)).await.unwrap();
    let paused = manager.pause(&bot).await.unwrap();
    let sandbox_id = paused.sandbox_id.clone().unwrap();
    let checkpoint = paused.checkpoint_id.clone().unwrap();
    // The resume is accepted, but the sandbox never leaves Paused and
    // reports no failure.
    platform.state().stuck_resume_paused = true;

    let resumed = manager.ensure_running(&bot).await.unwrap();

    assert_eq!(
        platform.state().sandboxes[&sandbox_id].status,
        BotStatus::Stopped,
        "the stuck paused sandbox is deleted"
    );
    assert_ne!(resumed.sandbox_id.as_deref(), Some(sandbox_id.as_str()));
    assert_eq!(resumed.status, BotStatus::Running);
    let creates = platform.state().creates.clone();
    assert_eq!(creates.len(), 2);
    assert_eq!(
        creates[1].checkpoint_id.as_deref(),
        Some(checkpoint.as_str())
    );
    assert_eq!(creates[1].restore_memory, Some(true));
}

/// The stuck-resume timeout keeps the paused sandbox when the newest
/// checkpoint is still uploading: the sandbox holds the only copy of
/// the state it froze, so the timeout error surfaces instead.
#[tokio::test]
async fn a_stuck_paused_resume_without_a_durable_checkpoint_keeps_the_sandbox() {
    let (_dir, platform, mut manager) = setup();
    // A runtime id, so no test fixture string reads as a key.
    let bot = format!("bot-{}", uuid::Uuid::new_v4().simple());
    manager.set_restore_timeouts(Duration::from_millis(50), Duration::from_millis(50));
    manager.spawn(&spec(&bot)).await.unwrap();
    // The pause's checkpoint never finishes uploading.
    platform.state().pause_checkpoints_pending = true;
    let paused = manager.pause(&bot).await.unwrap();
    let sandbox_id = paused.sandbox_id.clone().unwrap();
    let pending = paused.checkpoint_id.clone().unwrap();
    platform.state().stuck_resume_paused = true;

    let error = manager.ensure_running(&bot).await.unwrap_err();

    let error = format!("{error:#}");
    assert!(
        error.contains("did not resume within"),
        "the timeout error surfaces: {error}"
    );
    assert_eq!(
        platform.state().sandboxes[&sandbox_id].status,
        BotStatus::Paused,
        "the paused sandbox is never deleted"
    );
    assert_eq!(platform.state().creates.len(), 1);
    let record = manager.get(&bot).unwrap();
    assert_eq!(record.sandbox_id.as_deref(), Some(sandbox_id.as_str()));
    assert_eq!(record.status, BotStatus::Paused);
    assert_eq!(record.checkpoint_id.as_deref(), Some(pending.as_str()));
}

/// The restore falls back to an intermediate durable checkpoint the
/// platform listed but this daemon never recorded (the relay's
/// self-pause froze it between the daemon's own pauses), before the
/// much older recorded one: a hung newest restore costs minutes, not
/// hours. The hung one and everything newer than the restore stay
/// untouched for the next wake.
#[tokio::test]
async fn a_restore_falls_back_to_an_intermediate_platform_checkpoint() {
    let (_dir, platform, mut manager) = setup();
    // A runtime id, so no test fixture string reads as a key.
    let bot = format!("bot-{}", uuid::Uuid::new_v4().simple());
    manager.set_restore_timeouts(Duration::from_millis(50), Duration::from_millis(50));
    manager.spawn(&spec(&bot)).await.unwrap();
    // The daemon's own pause: recorded, and much older than the outside
    // ones below.
    let recorded = manager.pause(&bot).await.unwrap().checkpoint_id.unwrap();
    manager.ensure_running(&bot).await.unwrap();
    let sandbox_id = manager.get(&bot).unwrap().sandbox_id.unwrap();
    // Outside this daemon, the relay's self-pause freezes two durable
    // checkpoints; the newest one's restore then hangs.
    let intermediate = platform.external_checkpoint(&sandbox_id, true);
    let newest = platform.external_checkpoint(&sandbox_id, true);
    platform
        .state()
        .stuck_restore_checkpoints
        .insert(newest.clone());
    platform
        .state()
        .sandboxes
        .get_mut(&sandbox_id)
        .unwrap()
        .status = BotStatus::Stopped;

    let woken = manager.ensure_running(&bot).await.unwrap();

    let creates = platform.state().creates.clone();
    assert_eq!(
        creates.last().unwrap().checkpoint_id.as_deref(),
        Some(intermediate.as_str()),
        "the intermediate platform checkpoint restores, not the recorded one"
    );
    assert_eq!(creates.last().unwrap().restore_memory, Some(true));
    assert_eq!(woken.status, BotStatus::Running);
    // The hung newest checkpoint stays recorded and on the platform.
    assert!(platform.state().checkpoints.contains_key(&newest));
    let record = manager.get(&bot).unwrap();
    assert_eq!(record.checkpoint_id.as_deref(), Some(newest.as_str()));
    // The recorded checkpoint the intermediate restore superseded is
    // pruned; the hung newer one is not.
    assert!(!record.older_checkpoint_ids.contains(&recorded));
    assert!(!platform.state().checkpoints.contains_key(&recorded));
}

/// A failed lookup of a stuck restore keeps the sandbox and fails the
/// wake: the lookup cannot tell a stuck one from a restore that just
/// started, so nothing is deleted and the next wake looks again.
#[tokio::test]
async fn a_failed_lookup_of_a_stuck_restore_keeps_the_sandbox() {
    let (_dir, platform, mut manager) = setup();
    // A runtime id, so no test fixture string reads as a key.
    let bot = format!("bot-{}", uuid::Uuid::new_v4().simple());
    manager.set_restore_timeouts(Duration::from_millis(50), Duration::from_millis(50));
    manager.spawn(&spec(&bot)).await.unwrap();
    let older = manager.pause(&bot).await.unwrap().checkpoint_id.unwrap();
    manager.ensure_running(&bot).await.unwrap();
    let sandbox_id = manager.get(&bot).unwrap().sandbox_id.unwrap();
    // Outside this daemon, the relay's self-pause freezes a newer durable
    // checkpoint, and its restore then hangs.
    let newest = platform.external_checkpoint(&sandbox_id, true);
    platform
        .state()
        .stuck_restore_checkpoints
        .insert(newest.clone());
    platform
        .state()
        .sandboxes
        .get_mut(&sandbox_id)
        .unwrap()
        .status = BotStatus::Stopped;
    // Every lookup of the stuck restore fails: the wake cannot know
    // whether it runs.
    platform.state().fail_get_when_creating = true;

    let error = manager.ensure_running(&bot).await.unwrap_err();

    let error = format!("{error:#}");
    assert!(
        error.contains("connection reset"),
        "the lookup error surfaces: {error}"
    );
    let record = manager.get(&bot).unwrap();
    let stuck_id = record.sandbox_id.unwrap();
    assert_eq!(
        platform.state().sandboxes[&stuck_id].status,
        BotStatus::Creating,
        "the stuck sandbox is never deleted on a failed lookup"
    );
    assert_eq!(
        platform.live().len(),
        1,
        "no duplicate sandbox beside the unknown one"
    );
    assert_eq!(
        platform.state().creates.len(),
        2,
        "no fallback restore beside the unknown one"
    );
    assert!(
        platform.state().checkpoints.contains_key(&older),
        "the fallback checkpoint is untouched"
    );
}

/// A resume that finishes while the fallback verifies the checkpoint is
/// returned, not traded away: the sandbox keeps the work the resume just
/// did, and no restore runs beside it.
#[tokio::test]
async fn a_resume_that_finishes_during_the_fallback_keeps_the_sandbox() {
    let (_dir, platform, mut manager) = setup();
    // A runtime id, so no test fixture string reads as a key.
    let bot = format!("bot-{}", uuid::Uuid::new_v4().simple());
    manager.set_restore_timeouts(Duration::from_millis(50), Duration::from_millis(50));
    manager.spawn(&spec(&bot)).await.unwrap();
    let paused = manager.pause(&bot).await.unwrap();
    let sandbox_id = paused.sandbox_id.clone().unwrap();
    assert!(
        paused.checkpoint_id.is_some(),
        "a durable checkpoint exists"
    );
    // The resume is accepted but never finishes, and it completes exactly
    // while the fallback verifies the checkpoint.
    platform.state().stuck_resume_paused = true;
    platform.state().resume_finishes_during_fallback = true;

    let resumed = manager.ensure_running(&bot).await.unwrap();

    assert_eq!(
        resumed.sandbox_id.as_deref(),
        Some(sandbox_id.as_str()),
        "the resumed sandbox is kept, not traded for the checkpoint"
    );
    assert_eq!(resumed.status, BotStatus::Running);
    assert_eq!(
        platform.state().sandboxes[&sandbox_id].status,
        BotStatus::Running,
        "the sandbox is not deleted"
    );
    assert_eq!(
        platform.state().creates.len(),
        1,
        "no restore beside the running sandbox"
    );
}

/// The candidate cap must not hide a recorded checkpoint's age from the
/// prune: a restore from an unrecorded checkpoint still deletes the
/// recorded ones older than it, using the full listing's timestamps.
#[tokio::test]
async fn a_capped_candidate_list_still_prunes_the_recorded_checkpoints() {
    let (_dir, platform, mut manager) = setup();
    // A runtime id, so no test fixture string reads as a key.
    let bot = format!("bot-{}", uuid::Uuid::new_v4().simple());
    manager.set_restore_timeouts(Duration::from_millis(50), Duration::from_millis(50));
    manager.spawn(&spec(&bot)).await.unwrap();
    let recorded = manager.pause(&bot).await.unwrap().checkpoint_id.unwrap();
    manager.ensure_running(&bot).await.unwrap();
    let sandbox_id = manager.get(&bot).unwrap().sandbox_id.unwrap();
    // Ten outside durable checkpoints fill the capped candidate list, so
    // the recorded one falls outside it; the newest restore hangs.
    let mut externals = Vec::new();
    for _ in 0..10 {
        externals.push(platform.external_checkpoint(&sandbox_id, true));
    }
    let newest = externals.last().unwrap().clone();
    platform
        .state()
        .stuck_restore_checkpoints
        .insert(newest.clone());
    platform
        .state()
        .sandboxes
        .get_mut(&sandbox_id)
        .unwrap()
        .status = BotStatus::Stopped;

    let woken = manager.ensure_running(&bot).await.unwrap();

    let creates = platform.state().creates.clone();
    assert_eq!(
        creates.last().unwrap().checkpoint_id.as_deref(),
        Some(externals[8].as_str()),
        "the newest durable checkpoint that runs restores"
    );
    assert_eq!(woken.status, BotStatus::Running);
    assert!(
        !platform.state().checkpoints.contains_key(&recorded),
        "the recorded checkpoint older than the restore is pruned"
    );
    let record = manager.get(&bot).unwrap();
    assert!(!record.older_checkpoint_ids.contains(&recorded));
    assert_eq!(
        record.checkpoint_id.as_deref(),
        Some(newest.as_str()),
        "the hung newest checkpoint stays the head"
    );
}

/// Lookups that keep failing during an accepted resume stop at the
/// stuck-resume cap without deleting the sandbox: a status that stays
/// unknown is never traded for a checkpoint, and the error surfaces.
#[tokio::test]
async fn failed_lookups_during_a_resume_stop_at_the_cap() {
    let (_dir, platform, mut manager) = setup();
    // A runtime id, so no test fixture string reads as a key.
    let bot = format!("bot-{}", uuid::Uuid::new_v4().simple());
    manager.set_restore_timeouts(Duration::from_millis(50), Duration::from_millis(50));
    manager.spawn(&spec(&bot)).await.unwrap();
    let paused = manager.pause(&bot).await.unwrap();
    let sandbox_id = paused.sandbox_id.clone().unwrap();
    // The resume is accepted, and every lookup of the sandbox fails
    // from then on.
    platform.state().stuck_resume_paused = true;
    platform.state().fail_get_after_stuck_resume = true;

    let error = manager.ensure_running(&bot).await.unwrap_err();

    let error = format!("{error:#}");
    assert!(
        error.contains("did not answer within"),
        "the lookup error surfaces: {error}"
    );
    assert_eq!(
        platform.state().sandboxes[&sandbox_id].status,
        BotStatus::Paused,
        "a status that stays unknown never deletes the sandbox"
    );
    assert_eq!(platform.state().creates.len(), 1, "no restore ran");
    let record = manager.get(&bot).unwrap();
    assert_eq!(record.sandbox_id.as_deref(), Some(sandbox_id.as_str()));
    assert_eq!(record.status, BotStatus::Paused);
}

/// A restore a previous wake left behind — its sandbox sits `Creating`
/// on the platform — gets the same per-restore cap and
/// delete-and-fallback as a fresh one, so it cannot hold every wake for
/// the whole budget.
#[tokio::test]
async fn a_retained_stuck_restore_is_capped_and_replaced() {
    let (_dir, platform, mut manager) = setup();
    // A runtime id, so no test fixture string reads as a key.
    let bot = format!("bot-{}", uuid::Uuid::new_v4().simple());
    manager.set_restore_timeouts(Duration::from_millis(50), Duration::from_millis(50));
    manager.spawn(&spec(&bot)).await.unwrap();
    let checkpoint = manager.pause(&bot).await.unwrap().checkpoint_id.unwrap();
    manager.ensure_running(&bot).await.unwrap();
    let sandbox_id = manager.get(&bot).unwrap().sandbox_id.unwrap();
    // The paused sandbox ends, and a previous wake's restore of the
    // checkpoint crashed mid-boot: its sandbox stays Creating on the
    // platform, found by label.
    platform
        .state()
        .sandboxes
        .get_mut(&sandbox_id)
        .unwrap()
        .status = BotStatus::Stopped;
    let labels = vec![BOT_LABEL.to_string(), bot_label(&bot)];
    let retained = platform.add_sandbox("helper", labels);
    platform
        .state()
        .sandboxes
        .get_mut(&retained)
        .unwrap()
        .status = BotStatus::Creating;

    let woken = manager.ensure_running(&bot).await.unwrap();

    let creates = platform.state().creates.clone();
    assert_eq!(
        creates.last().unwrap().checkpoint_id.as_deref(),
        Some(checkpoint.as_str()),
        "the checkpoint restores in the same wake"
    );
    assert_eq!(woken.status, BotStatus::Running);
    assert_ne!(woken.sandbox_id.as_deref(), Some(retained.as_str()));
    assert_eq!(
        platform.state().sandboxes[&retained].status,
        BotStatus::Stopped,
        "the retained stuck restore is deleted after the cap"
    );
    assert_eq!(
        manager.get(&bot).unwrap().generation,
        2,
        "one bump for the lost sandbox, one for the abandoned restore, no more"
    );
}

/// A recorded head the listing proves older than a listed durable
/// checkpoint is tried at its chronological place, not first: a
/// promotion whose own listing failed must not roll the bot back past a
/// newer durable checkpoint.
#[tokio::test]
async fn a_stale_recorded_head_does_not_jump_the_restore_queue() {
    let (_dir, platform, mut manager) = setup();
    // A runtime id, so no test fixture string reads as a key.
    let bot = format!("bot-{}", uuid::Uuid::new_v4().simple());
    manager.set_restore_timeouts(Duration::from_millis(50), Duration::from_millis(50));
    manager.spawn(&spec(&bot)).await.unwrap();
    let stale = manager.pause(&bot).await.unwrap().checkpoint_id.unwrap();
    manager.ensure_running(&bot).await.unwrap();
    let sandbox_id = manager.get(&bot).unwrap().sandbox_id.unwrap();
    // Outside this daemon, the relay's self-pause freezes a newer durable
    // checkpoint.
    let newer = platform.external_checkpoint(&sandbox_id, true);
    platform
        .state()
        .sandboxes
        .get_mut(&sandbox_id)
        .unwrap()
        .status = BotStatus::Stopped;
    // The wake's first two listings fail without a retry — the
    // running-interval observation's and the promotion's — so the record
    // keeps its stale head; the candidate listing then succeeds.
    platform.state().fail_checkpoint_lists = 2;

    let woken = manager.ensure_running(&bot).await.unwrap();

    let creates = platform.state().creates.clone();
    assert_eq!(
        creates.last().unwrap().checkpoint_id.as_deref(),
        Some(newer.as_str()),
        "the newer durable checkpoint restores, not the stale recorded head"
    );
    assert_eq!(woken.status, BotStatus::Running);
    assert_eq!(
        manager.get(&bot).unwrap().checkpoint_id.as_deref(),
        Some(stale.as_str()),
        "the record keeps its head; only the queue order changed"
    );
}

/// A head the listing proves older than the newest durable checkpoint
/// still re-enters the walk at its chronological place when it is
/// pending: only a durable head re-enters through the durable loop, so
/// one dropped there would let a failed newer restore roll the bot back
/// past it.
#[tokio::test]
async fn a_held_back_pending_head_keeps_its_restore_place() {
    let (_dir, platform, mut manager) = setup();
    // A runtime id, so no test fixture string reads as a key.
    let bot = format!("bot-{}", uuid::Uuid::new_v4().simple());
    manager.set_restore_timeouts(Duration::from_millis(50), Duration::from_millis(50));
    manager.spawn(&spec(&bot)).await.unwrap();
    let stale = manager.pause(&bot).await.unwrap().checkpoint_id.unwrap();
    manager.ensure_running(&bot).await.unwrap();
    let sandbox_id = manager.get(&bot).unwrap().sandbox_id.unwrap();
    // The daemon's own pause freezes a head that never finishes
    // uploading, then the relay's self-pause freezes a newer durable
    // checkpoint: the listing proves the pending head older than it.
    platform.state().pause_checkpoints_pending = true;
    let pending = manager.pause(&bot).await.unwrap().checkpoint_id.unwrap();
    let newer = platform.external_checkpoint(&sandbox_id, true);
    platform
        .state()
        .sandboxes
        .get_mut(&sandbox_id)
        .unwrap()
        .status = BotStatus::Stopped;
    // The wake's promotion listing fails without a retry — the record
    // was paused, not running, so no running-interval observation runs —
    // and the record keeps its pending head; the candidate listing then
    // succeeds.
    platform.state().fail_checkpoint_lists = 1;
    // The newer durable checkpoint's restore is refused, and the pending
    // head's upload finishes between the listing and its metadata query.
    platform.state().fail_create_from = Some(newer.clone());
    platform.state().durable_on_query.insert(pending.clone());

    manager.ensure_running(&bot).await.unwrap();

    let creates = platform.state().creates.clone();
    assert_eq!(
        creates.last().unwrap().checkpoint_id.as_deref(),
        Some(pending.as_str()),
        "the walk falls back to the held-back head, not past it"
    );
    assert!(
        !platform.state().checkpoints.contains_key(&stale),
        "the checkpoint the head supersedes stops billing"
    );
}

#[tokio::test(start_paused = true)]
async fn a_restore_prefers_an_external_checkpoint_over_the_stale_record() {
    let (_dir, platform, manager) = setup();
    manager.spawn(&spec("bot-a")).await.unwrap();
    // The daemon's own pause freezes and records the older checkpoint.
    manager.pause("bot-a").await.unwrap();
    manager.ensure_running("bot-a").await.unwrap();
    let sandbox_id = manager.get("bot-a").unwrap().sandbox_id.unwrap();
    // Outside this daemon, the relay pauses the sandbox: the platform
    // freezes a newer durable checkpoint the registry never records.
    let external = platform.external_checkpoint(&sandbox_id, true);
    // The paused sandbox ends: only a restore can bring the bot back.
    platform
        .state()
        .sandboxes
        .get_mut(&sandbox_id)
        .unwrap()
        .status = BotStatus::Stopped;
    manager.ensure_running("bot-a").await.unwrap();

    let creates = platform.state().creates.clone();
    assert_eq!(
        creates.last().unwrap().checkpoint_id.as_deref(),
        Some(external.as_str()),
        "the restore must not roll back to the stale checkpoint"
    );
    assert_eq!(
        manager.get("bot-a").unwrap().checkpoint_id.as_deref(),
        Some(external.as_str()),
        "the record now holds the platform's newest"
    );
}

#[tokio::test(start_paused = true)]
async fn a_restore_skips_a_newer_incomplete_checkpoint() {
    let (_dir, platform, manager) = setup();
    manager.spawn(&spec("bot-a")).await.unwrap();
    manager.pause("bot-a").await.unwrap();
    manager.ensure_running("bot-a").await.unwrap();
    let sandbox_id = manager.get("bot-a").unwrap().sandbox_id.unwrap();
    // An outside pause freezes a durable checkpoint, then a later one
    // that never finishes uploading.
    let external = platform.external_checkpoint(&sandbox_id, true);
    let incomplete = platform.external_checkpoint(&sandbox_id, false);
    platform
        .state()
        .sandboxes
        .get_mut(&sandbox_id)
        .unwrap()
        .status = BotStatus::Stopped;
    manager.ensure_running("bot-a").await.unwrap();

    let creates = platform.state().creates.clone();
    assert_eq!(
        creates.last().unwrap().checkpoint_id.as_deref(),
        Some(external.as_str()),
        "the newest durable one wins, not the incomplete one"
    );
    assert!(
        platform.state().checkpoints.contains_key(&incomplete),
        "the incomplete one is kept for the next wake"
    );
}

#[tokio::test(start_paused = true)]
async fn a_failed_checkpoint_list_falls_back_to_the_recorded_checkpoints() {
    let (_dir, platform, manager) = setup();
    manager.spawn(&spec("bot-a")).await.unwrap();
    let stale = manager.pause("bot-a").await.unwrap().checkpoint_id.unwrap();
    let sandbox_id = manager.get("bot-a").unwrap().sandbox_id.unwrap();
    // A newer external checkpoint exists, but the checkpoint list is down.
    platform.external_checkpoint(&sandbox_id, true);
    platform.state().fail_checkpoint_list = true;
    platform
        .state()
        .sandboxes
        .get_mut(&sandbox_id)
        .unwrap()
        .status = BotStatus::Stopped;
    manager.ensure_running("bot-a").await.unwrap();

    let creates = platform.state().creates.clone();
    assert_eq!(
        creates.last().unwrap().checkpoint_id.as_deref(),
        Some(stale.as_str()),
        "a failed list falls back to the recorded checkpoint"
    );
}

#[tokio::test(start_paused = true)]
async fn a_pending_head_survives_a_promotion_of_an_older_durable_checkpoint() {
    let (_dir, platform, manager) = setup();
    manager.spawn(&spec("bot-a")).await.unwrap();
    let durable = manager.pause("bot-a").await.unwrap().checkpoint_id.unwrap();
    manager.ensure_running("bot-a").await.unwrap();
    // The daemon's next pause freezes a checkpoint that never finishes
    // uploading: the record's head is pending, the older one durable.
    platform.state().pause_checkpoints_pending = true;
    let pending = manager.pause("bot-a").await.unwrap().checkpoint_id.unwrap();
    let sandbox_id = manager.get("bot-a").unwrap().sandbox_id.unwrap();
    // The paused sandbox ends: the wake restores from the older durable
    // checkpoint, and the pending head must survive that promotion.
    platform
        .state()
        .sandboxes
        .get_mut(&sandbox_id)
        .unwrap()
        .status = BotStatus::Stopped;
    manager.ensure_running("bot-a").await.unwrap();

    let creates = platform.state().creates.clone();
    assert_eq!(
        creates.last().unwrap().checkpoint_id.as_deref(),
        Some(durable.as_str()),
        "only the durable one restores"
    );
    assert!(
        platform.state().checkpoints.contains_key(&pending),
        "the newest snapshot is kept until it is durable or superseded"
    );
    assert_eq!(
        manager.get("bot-a").unwrap().checkpoint_id.as_deref(),
        Some(pending.as_str()),
        "the pending head is not demoted where prune would delete it"
    );
}

#[tokio::test(start_paused = true)]
async fn a_failed_winner_restore_falls_back_and_keeps_the_winner() {
    let (_dir, platform, manager) = setup();
    manager.spawn(&spec("bot-a")).await.unwrap();
    let durable = manager.pause("bot-a").await.unwrap().checkpoint_id.unwrap();
    manager.ensure_running("bot-a").await.unwrap();
    let sandbox_id = manager.get("bot-a").unwrap().sandbox_id.unwrap();
    // An outside pause freezes a newer durable checkpoint, and its
    // restore is then refused: the wake falls back to the older one.
    let external = platform.external_checkpoint(&sandbox_id, true);
    platform.state().fail_create_from = Some(external.clone());
    platform
        .state()
        .sandboxes
        .get_mut(&sandbox_id)
        .unwrap()
        .status = BotStatus::Stopped;
    manager.ensure_running("bot-a").await.unwrap();

    let creates = platform.state().creates.clone();
    assert_eq!(
        creates.last().unwrap().checkpoint_id.as_deref(),
        Some(durable.as_str()),
        "the fallback restores the older durable checkpoint"
    );
    assert!(
        platform.state().checkpoints.contains_key(&external),
        "the refused winner is kept for the next wake"
    );
    let record = manager.get("bot-a").unwrap();
    assert!(
        record.older_checkpoint_ids.contains(&durable),
        "the restored fallback stays recorded"
    );
}

#[tokio::test(start_paused = true)]
async fn a_successful_restore_prunes_what_it_supersedes() {
    let (_dir, platform, manager) = setup();
    manager.spawn(&spec("bot-a")).await.unwrap();
    let durable = manager.pause("bot-a").await.unwrap().checkpoint_id.unwrap();
    manager.ensure_running("bot-a").await.unwrap();
    let sandbox_id = manager.get("bot-a").unwrap().sandbox_id.unwrap();
    // An outside pause freezes a newer durable checkpoint; the wake
    // restores from it, and what it supersedes must then be deleted: a
    // bot paused only by its guest never prunes on its own.
    let external = platform.external_checkpoint(&sandbox_id, true);
    platform
        .state()
        .sandboxes
        .get_mut(&sandbox_id)
        .unwrap()
        .status = BotStatus::Stopped;
    manager.ensure_running("bot-a").await.unwrap();

    let creates = platform.state().creates.clone();
    assert_eq!(
        creates.last().unwrap().checkpoint_id.as_deref(),
        Some(external.as_str())
    );
    assert!(
        !platform.state().checkpoints.contains_key(&durable),
        "the superseded checkpoint stops billing"
    );
    let record = manager.get("bot-a").unwrap();
    assert!(
        !record.older_checkpoint_ids.contains(&durable),
        "the record drops what was pruned"
    );
}

/// Checkpoints an outside pause froze belong to the bot too: the next
/// durable pause prunes the older ones, and a delete removes the rest.
#[tokio::test(start_paused = true)]
async fn outside_checkpoints_are_pruned_and_deleted_with_the_bot() {
    let (_dir, platform, manager) = setup();
    let bot_id = format!("bot-{}", uuid::Uuid::new_v4().simple());
    manager.spawn(&spec(&bot_id)).await.unwrap();
    let sandbox_id = manager.get(&bot_id).unwrap().sandbox_id.unwrap();
    let outside = platform.external_checkpoint(&sandbox_id, true);

    manager.pause(&bot_id).await.unwrap();
    assert!(
        !platform.state().checkpoints.contains_key(&outside),
        "the newer durable pause supersedes it"
    );

    let later = platform.external_checkpoint(&sandbox_id, true);
    manager.delete(&bot_id).await.unwrap();
    assert!(
        !platform.state().checkpoints.contains_key(&later),
        "the delete removes it"
    );
    assert!(platform.state().checkpoints.is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_promotion_orders_checkpoints_chronologically() {
    let (_dir, platform, manager) = setup();
    manager.spawn(&spec("bot-a")).await.unwrap();
    let durable = manager.pause("bot-a").await.unwrap().checkpoint_id.unwrap();
    manager.ensure_running("bot-a").await.unwrap();
    let sandbox_id = manager.get("bot-a").unwrap().sandbox_id.unwrap();
    // An outside pause freezes a checkpoint half a second later, stamped
    // with fractional seconds: a plain string comparison calls the older
    // whole-second stamp newer ('Z' sorts after '.').
    let stamp = platform
        .state()
        .checkpoint_origins
        .get(&durable)
        .unwrap()
        .1
        .clone();
    let fractional = format!("{}.500Z", stamp.trim_end_matches('Z'));
    let external = platform.external_checkpoint_at(&sandbox_id, true, &fractional);
    platform
        .state()
        .sandboxes
        .get_mut(&sandbox_id)
        .unwrap()
        .status = BotStatus::Stopped;
    manager.ensure_running("bot-a").await.unwrap();

    let creates = platform.state().creates.clone();
    assert_eq!(
        creates.last().unwrap().checkpoint_id.as_deref(),
        Some(external.as_str()),
        "the chronologically newer checkpoint wins"
    );
}

#[tokio::test(start_paused = true)]
async fn a_pending_head_still_records_an_unrecorded_durable_checkpoint() {
    let (_dir, platform, manager) = setup();
    manager.spawn(&spec("bot-a")).await.unwrap();
    manager.pause("bot-a").await.unwrap();
    manager.ensure_running("bot-a").await.unwrap();
    let sandbox_id = manager.get("bot-a").unwrap().sandbox_id.unwrap();
    // An outside pause freezes a durable checkpoint; then the daemon's own
    // pause freezes a newer one that never finishes uploading.
    let external = platform.external_checkpoint(&sandbox_id, true);
    platform.state().pause_checkpoints_pending = true;
    let pending = manager.pause("bot-a").await.unwrap().checkpoint_id.unwrap();
    platform
        .state()
        .sandboxes
        .get_mut(&sandbox_id)
        .unwrap()
        .status = BotStatus::Stopped;
    manager.ensure_running("bot-a").await.unwrap();

    let creates = platform.state().creates.clone();
    assert_eq!(
        creates.last().unwrap().checkpoint_id.as_deref(),
        Some(external.as_str()),
        "the unrecorded durable checkpoint is restored, not skipped"
    );
    let record = manager.get("bot-a").unwrap();
    assert_eq!(
        record.checkpoint_id.as_deref(),
        Some(pending.as_str()),
        "the pending head keeps its place"
    );
    assert!(
        record.older_checkpoint_ids.contains(&external),
        "the winner joins the older list behind the pending head"
    );
    assert!(
        platform.state().checkpoints.contains_key(&pending),
        "the pending head is not deleted"
    );
}

#[tokio::test(start_paused = true)]
async fn a_pending_snapshot_keeps_its_place_when_a_winner_is_recorded() {
    let (_dir, platform, manager) = setup();
    manager.spawn(&spec("bot-a")).await.unwrap();
    manager.pause("bot-a").await.unwrap();
    manager.ensure_running("bot-a").await.unwrap();
    let sandbox_id = manager.get("bot-a").unwrap().sandbox_id.unwrap();
    // An outside pause freezes a durable checkpoint, then two local
    // pauses freeze pending ones on both sides of it in time: the older
    // list is [durable, pending] when the winner is recorded.
    let external = platform.external_checkpoint(&sandbox_id, true);
    platform.state().pause_checkpoints_pending = true;
    let pending = manager.pause("bot-a").await.unwrap().checkpoint_id.unwrap();
    manager.ensure_running("bot-a").await.unwrap();
    manager.pause("bot-a").await.unwrap();
    platform
        .state()
        .sandboxes
        .get_mut(&sandbox_id)
        .unwrap()
        .status = BotStatus::Stopped;
    manager.ensure_running("bot-a").await.unwrap();

    let creates = platform.state().creates.clone();
    assert_eq!(
        creates.last().unwrap().checkpoint_id.as_deref(),
        Some(external.as_str()),
        "the newest durable one restores"
    );
    assert!(
        platform.state().checkpoints.contains_key(&pending),
        "the time-newer pending snapshot survives the prune"
    );
    let record = manager.get("bot-a").unwrap();
    let older = &record.older_checkpoint_ids;
    let external_at = older
        .iter()
        .position(|id| id == &external)
        .expect("the winner is recorded");
    let pending_at = older
        .iter()
        .position(|id| id == &pending)
        .expect("the pending snapshot stays recorded");
    assert!(
        external_at < pending_at,
        "the winner sits before the time-newer pending snapshot"
    );
}

#[tokio::test(start_paused = true)]
async fn a_failed_install_fails_spawn_and_cleans_up() {
    for exit_code in [version::UNPUBLISHED_EXIT_CODE, version::NO_GUEST_EXIT_CODE] {
        let (_dir, platform, manager) = setup();
        platform.state().install_exit_code = exit_code;

        let error = manager.spawn(&spec("bot-a")).await.expect_err("refused");

        assert_eq!(
            error.to_string(),
            version::install_failure(exit_code, version::local_version()).unwrap()
        );
        assert!(platform.live().is_empty());
        assert!(manager.list().is_empty());
    }
}

/// A replacement sandbox whose install failed installs on the next wake:
/// the record's version names only a version a probe or install
/// confirmed in its current sandbox, so the warm path never skips it.
#[tokio::test(start_paused = true)]
async fn a_replacement_sandbox_whose_install_failed_installs_on_the_next_wake() {
    let (_dir, platform, manager) = setup();
    manager.spawn(&spec("bot-a")).await.unwrap();
    // The paused sandbox is lost; its checkpoint holds an older version.
    let paused = manager.pause("bot-a").await.unwrap();
    let lost = paused.sandbox_id.unwrap();
    platform.state().sandboxes.get_mut(&lost).unwrap().status = BotStatus::Stopped;
    platform
        .state()
        .checkpoints
        .insert(paused.checkpoint_id.unwrap(), "0.0.1".into());
    platform.state().install_exit_code = version::NO_GUEST_EXIT_CODE;
    manager
        .ensure_running("bot-a")
        .await
        .expect_err("the replacement's install fails");

    platform.state().install_exit_code = 0;
    let installs = platform.state().installs;
    let woken = manager.ensure_running("bot-a").await.unwrap();
    let sandbox_id = woken.sandbox_id.unwrap();
    assert_ne!(sandbox_id, lost);
    assert_eq!(platform.state().installs, installs + 1);
    assert_eq!(
        platform.state().guest_versions[&sandbox_id],
        version::local_version()
    );
}

/// A local tarball that appears only after the manager was created is
/// used, and it rides the gateway transfer endpoint. A guest whose gateway
/// refuses that endpoint still gets the build through the exec stream.
/// One test, one environment override: the tarball variable is global.
#[tokio::test(start_paused = true)]
async fn a_local_tarball_rides_the_upload_endpoint_or_the_exec_stream() {
    let (_dir, platform, manager) = setup();
    let bytes = b"not really a tarball".to_vec();
    let _env = local_tarball_override(&bytes);

    let spawned = manager.spawn(&spec("bot-tarball")).await.unwrap();

    let sandbox_id = spawned.sandbox_id.clone().unwrap();
    assert_eq!(platform.state().installs, 1);
    // The upload lands straight on the guest's durable tarball path, so
    // the install script installs from it in place and a nested spawn
    // finds the same copy.
    let guest_path = version::guest_tarball_path(version::local_version());
    assert_eq!(
        platform.state().uploads,
        [(sandbox_id, guest_path.clone(), bytes.len())]
    );
    let (_, install) = platform
        .state()
        .execs
        .iter()
        .find(|(script, _)| script.as_str() == INSTALL_SCRIPT)
        .cloned()
        .expect("an install ran");
    assert_eq!(install["PA_TARBALL_BYTES"], bytes.len().to_string());
    assert_eq!(install["PA_TARBALL_SHA256"], super::sha256_hex(&bytes));
    assert_eq!(install["PA_TARBALL_PATH"], guest_path);

    // The guest gateway refuses the transfer endpoint: the next install
    // falls back to the exec stream.
    platform.state().upload_fails = true;
    manager.spawn(&spec("bot-upload-fallback")).await.unwrap();

    let state = platform.state();
    assert_eq!(state.uploads.len(), 2, "the fast path was tried twice");
    let (_, install) = state
        .execs
        .iter()
        .rev()
        .find(|(script, _)| script.as_str() == INSTALL_SCRIPT)
        .cloned()
        .expect("an install ran");
    assert!(!install.contains_key("PA_TARBALL_PATH"));
    assert_eq!(install["PA_TARBALL_BYTES"], bytes.len().to_string());
}

/// Only a bot that may spawn bots keeps a tarball copy in its guest: a
/// plain local-tarball bot's restore wake runs no copy check, while a
/// spawning bot's wake still verifies its copy.
#[tokio::test(start_paused = true)]
async fn only_a_spawning_bot_checks_its_guest_tarball_copy() {
    let (dir, platform, manager) = setup();
    // Before any spawn: the first auth read would otherwise create an
    // empty `auth.json` and the helper would skip its write.
    guest_auth(dir.path());
    let bytes = b"not really a tarball".to_vec();
    let _env = local_tarball_override(&bytes);

    // A plain bot: spawn (install), pause, lose the sandbox, restore.
    let spawned = manager.spawn(&spec("bot-plain")).await.unwrap();
    let sandbox_id = spawned.sandbox_id.clone().unwrap();
    manager.pause("bot-plain").await.unwrap();
    platform
        .state()
        .sandboxes
        .get_mut(&sandbox_id)
        .unwrap()
        .status = BotStatus::Stopped;
    manager.ensure_running("bot-plain").await.unwrap();
    assert!(
        !platform
            .state()
            .execs
            .iter()
            .any(|(script, _)| script == version::TARBALL_CHECK_SCRIPT),
        "a plain local-tarball bot keeps no copy to check"
    );

    // A bot that spawns bots: the same wake still checks its copy.
    let mut parent = spec("bot-spawner");
    parent.bots = true;
    let bot = manager.spawn(&parent).await.unwrap();
    let sandbox_id = bot.sandbox_id.clone().unwrap();
    manager.pause("bot-spawner").await.unwrap();
    platform
        .state()
        .sandboxes
        .get_mut(&sandbox_id)
        .unwrap()
        .status = BotStatus::Stopped;
    manager.ensure_running("bot-spawner").await.unwrap();
    assert!(
        platform
            .state()
            .execs
            .iter()
            .any(|(script, _)| script == version::TARBALL_CHECK_SCRIPT),
        "a spawning bot still verifies its guest copy"
    );
}

/// `allow_spawns` on a plain local-tarball bot restores the guest copy
/// its children install from: a checkpoint restore may have lost it,
/// and children can spawn right after the grant.
#[tokio::test(start_paused = true)]
async fn allow_spawns_restores_the_guest_tarball_copy() {
    let (dir, platform, manager) = setup();
    guest_auth(dir.path());
    platform.state().key_hosts = 1;
    let bytes = b"not really a tarball".to_vec();
    let _env = local_tarball_override(&bytes);
    manager.spawn(&spec("bot-a")).await.unwrap();
    // The guest lost its tarball copy.
    platform.state().tarball_missing = true;
    let uploads_before = platform.state().uploads.len();
    let installs_before = platform.state().installs;

    manager.allow_spawns("bot-a").await.unwrap();

    let state = platform.state();
    let check_at = state
        .execs
        .iter()
        .position(|(script, _)| script == version::TARBALL_CHECK_SCRIPT)
        .expect("the grant checked the guest copy");
    let context_at = state
        .execs
        .iter()
        .position(|(script, _)| script == ALLOW_SPAWNS_SCRIPT)
        .expect("the grant wrote the nested context");
    assert!(
        check_at < context_at,
        "the copy is ensured before the spawn gate opens"
    );
    let check = state
        .execs
        .iter()
        .find(|(script, _)| script == version::TARBALL_CHECK_SCRIPT)
        .expect("the grant checked the guest copy");
    assert_eq!(
        check.1["PA_GUEST_TARBALL"],
        version::guest_tarball_path(version::local_version())
    );
    assert_eq!(
        check.1["PA_TARBALL_SHA256"],
        super::sha256_hex(&bytes),
        "the check digests the copy"
    );
    // The missing copy is uploaded again over the transfer endpoint,
    // straight to the durable path: no exec-stdin re-stream when the
    // upload works.
    let sandbox_id = manager.get("bot-a").unwrap().sandbox_id.unwrap();
    assert_eq!(state.uploads.len(), uploads_before + 1);
    assert_eq!(
        state.uploads.last(),
        Some(&(
            sandbox_id,
            version::guest_tarball_path(version::local_version()),
            bytes.len()
        ))
    );
    assert_eq!(
        state.installs, installs_before,
        "the restore ran no install: nothing streamed over the exec stdin"
    );
}

/// A failed copy restore refuses the grant: the nested context is never
/// written, the record keeps no flag, and the marker stays clean.
#[tokio::test(start_paused = true)]
async fn a_failed_tarball_restore_refuses_the_grant() {
    let (dir, platform, manager) = setup();
    guest_auth(dir.path());
    platform.state().key_hosts = 1;
    let _env = local_tarball_override(b"not really a tarball");
    manager.spawn(&spec("bot-a")).await.unwrap();
    platform.state().tarball_missing = true;
    // The transfer endpoint refuses, and so does the exec-stream fallback
    // (the copy script the restore runs): every path to a copy fails.
    platform.state().upload_fails = true;
    platform.state().install_exit_code = 4;

    let refused = manager
        .allow_spawns("bot-a")
        .await
        .expect_err("the restore failure refuses the grant");
    assert!(
        refused.to_string().contains("restore the bot tarball"),
        "{refused:#}"
    );
    assert!(
        !platform
            .state()
            .execs
            .iter()
            .any(|(script, _)| script == ALLOW_SPAWNS_SCRIPT),
        "the nested context was never written"
    );
    assert!(
        !manager.get("bot-a").unwrap().bots,
        "the record keeps no grant"
    );
    assert!(
        !super::manager::read_spawns_marker(dir.path()).contains("bot-a"),
        "the marker keeps no grant"
    );
}

#[tokio::test(start_paused = true)]
async fn a_full_checkpoint_storage_keeps_the_bot_running() {
    let (_dir, platform, manager) = setup();
    manager.spawn(&spec("bot-a")).await.unwrap();
    platform.state().checkpoint_storage_full = true;

    let error = manager.pause("bot-a").await.expect_err("refused");

    assert!(matches!(
        error.downcast_ref::<PlatformError>(),
        Some(PlatformError::CheckpointQuota(_))
    ));
    assert_eq!(platform.state().pauses, 1);
    assert_eq!(platform.live().len(), 1);
    assert_eq!(manager.get("bot-a").unwrap().status, BotStatus::Running);
}

#[test]
fn attach_guard_counts_attaches() {
    let (_dir, _platform, manager) = setup();
    let first = manager.attach_guard("bot-a");
    let second = manager.attach_guard("bot-a");
    drop(first);
    assert!(manager.attached("bot-a"));
    drop(second);
    assert!(!manager.attached("bot-a"));
}

/// The bootstrap environment of the last guest command that ran it.
fn last_bootstrap_env(platform: &FakePlatform) -> BTreeMap<String, String> {
    platform
        .state()
        .execs
        .iter()
        .rev()
        .find(|(_, env)| env.contains_key("BOT_CLIENT"))
        .map(|(_, env)| env.clone())
        .expect("a bootstrap ran")
}

/// A bot whose guest has this build's prime-agent but lost the
/// installer's tools (a half-failed install) gets the installer rerun on
/// its next wake: the version probe reports nothing while a tool is
/// missing, so the bot never boots without Node.js or `gh`.
#[tokio::test(start_paused = true)]
async fn a_missing_guest_tool_reruns_the_installer() {
    let (dir, platform, manager) = setup();
    // The bot's sandbox survived a lost registry: labels rebuild the
    // record; the guest runs the right prime-agent, but no node.
    let owner = saved_session(dir.path(), "owner");
    let sandbox = platform.add_sandbox(
        "helper",
        vec![
            BOT_LABEL.to_string(),
            bot_label("bot-a"),
            owner_label(&owner),
        ],
    );
    platform
        .state()
        .guest_versions
        .insert(sandbox.clone(), version::local_version().to_string());
    platform.state().guest_tools_missing = true;

    manager.reconcile_on_boot().await.unwrap();
    let running = manager.ensure_running("bot-a").await.unwrap();

    assert_eq!(running.status, BotStatus::Running);
    assert_eq!(running.sandbox_id.as_deref(), Some(sandbox.as_str()));
    // The probe saw the missing tool, so the idempotent installer ran.
    assert_eq!(platform.state().installs, 1);
    assert!(!platform.state().guest_tools_missing);
}

/// A record rebuilt from labels carries no git author: the bootstrap falls
/// back to the owner's (`bots.gitIdentity`), so a cold boot still commits
/// as the owner, and the recovered identity lands on the record.
#[tokio::test(start_paused = true)]
async fn a_rebuilt_record_keeps_the_git_author() {
    let (dir, platform, manager) = setup();
    std::fs::write(
        dir.path().join("settings.json"),
        serde_json::json!({
            "bots": { "gitIdentity": { "name": "Ada", "email": "ada@example.com" } }
        })
        .to_string(),
    )
    .unwrap();
    let owner = saved_session(dir.path(), "owner");
    platform.add_sandbox(
        "helper",
        vec![
            BOT_LABEL.to_string(),
            bot_label("bot-a"),
            owner_label(&owner),
        ],
    );

    manager.reconcile_on_boot().await.unwrap();
    assert_eq!(manager.get("bot-a").unwrap().git_identity, None);

    manager.ensure_running("bot-a").await.unwrap();

    let env = last_bootstrap_env(&platform);
    assert_eq!(env["BOT_GIT_NAME"], "Ada");
    assert_eq!(env["BOT_GIT_EMAIL"], "ada@example.com");
    assert_eq!(
        manager.get("bot-a").unwrap().git_identity,
        Some(BotGitIdentity {
            name: "Ada".to_string(),
            email: "ada@example.com".to_string(),
        })
    );
}

/// The owner's `factory.enabled` rides the bootstrap environment into the
/// guest's settings: `false` without the setting, `true` with it.
#[tokio::test(start_paused = true)]
async fn the_bootstrap_carries_the_owner_factory_setting() {
    let (dir, platform, manager) = setup();
    manager.spawn(&spec("bot-a")).await.unwrap();
    assert_eq!(
        last_bootstrap_env(&platform)["BOT_FACTORY_ENABLED"],
        "false"
    );

    std::fs::write(
        dir.path().join("settings.json"),
        serde_json::json!({ "factory": { "enabled": true } }).to_string(),
    )
    .unwrap();
    manager.spawn(&spec("bot-b")).await.unwrap();
    assert_eq!(last_bootstrap_env(&platform)["BOT_FACTORY_ENABLED"], "true");
}

/// The bootstrap's settings write waits for the guest settings lock: a
/// write that lands while the script waits survives the merge (the script
/// reads under the lock, then atomically replaces), instead of being
/// overwritten by the script's stale snapshot. The MCP-connection record
/// write takes the same lock for its own file.
#[tokio::test]
async fn the_bootstrap_settings_write_waits_for_the_guest_lock() {
    let home = tempfile::tempdir().unwrap();
    let agent = home.path().join(".prime").join("agent");
    std::fs::create_dir_all(&agent).unwrap();
    let settings = agent.join("settings.json");
    std::fs::write(&settings, r#"{"existing": "kept"}"#).unwrap();
    // The guest daemon holds the settings lock.
    let lock = agent.join("settings.json.lock");
    std::fs::create_dir(&lock).unwrap();
    let mut script = std::process::Command::new("python3")
        .arg("-c")
        .arg(super::manager::GUEST_SETTINGS_PY)
        .env("HOME", home.path())
        .env("BOT_FACTORY_ENABLED", "true")
        .env_remove("BOT_MCP_SERVERS")
        .env(
            "BOT_MCP_CONNECTIONS",
            r#"{"linear-2": {"url": "https://x"}}"#,
        )
        .spawn()
        .expect("python3");
    // While the script waits, the daemon writes new settings. The sleep is
    // only the opportunistic mid-check: the merge assertions below are the
    // deterministic contract, and they hold whichever side of the sleep the
    // script started on.
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert!(
        !std::fs::read_to_string(&settings)
            .unwrap()
            .contains("factory"),
        "the locked write must not have landed yet"
    );
    std::fs::write(
        &settings,
        r#"{"existing": "kept", "writer": "guest-daemon"}"#,
    )
    .unwrap();
    std::fs::remove_dir(&lock).unwrap();
    let exited = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        tokio::task::spawn_blocking(move || script.wait()),
    )
    .await
    .expect("python3 exits within the timeout")
    .expect("the wait task joins");
    assert!(exited.expect("python3 exits").success());
    let merged: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&settings).unwrap()).unwrap();
    assert_eq!(merged["writer"], "guest-daemon");
    assert_eq!(merged["existing"], "kept");
    assert_eq!(merged["factory"]["enabled"], true);
    let connections: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(agent.join("mcp-connections.json")).unwrap())
            .unwrap();
    assert_eq!(connections["connections"]["linear-2"]["url"], "https://x");
}

/// A guest settings file with `"mcpServers": null` still merges the
/// bot's MCP servers: the null is normalized like any non-object value,
/// instead of raising on the update and exiting the bootstrap before
/// the daemon starts.
#[tokio::test]
async fn a_null_mcp_servers_field_still_merges_the_bot_servers() {
    let home = tempfile::tempdir().unwrap();
    let agent = home.path().join(".prime").join("agent");
    std::fs::create_dir_all(&agent).unwrap();
    std::fs::write(agent.join("settings.json"), r#"{"mcpServers": null}"#).unwrap();
    let status = std::process::Command::new("python3")
        .arg("-c")
        .arg(super::manager::GUEST_SETTINGS_PY)
        .env("HOME", home.path())
        .env("BOT_FACTORY_ENABLED", "false")
        .env(
            "BOT_MCP_SERVERS",
            r#"{"alpha": {"type": "http", "url": "https://alpha.example.org/mcp"}}"#,
        )
        .env_remove("BOT_MCP_CONNECTIONS")
        .status()
        .expect("python3");
    assert!(status.success());
    let merged: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(agent.join("settings.json")).unwrap())
            .unwrap();
    assert_eq!(merged["factory"]["enabled"], false);
    assert_eq!(
        merged["mcpServers"]["alpha"]["url"],
        "https://alpha.example.org/mcp"
    );
}

/// What [`live_ask`] returns for a turn that ended without an answer.
const NO_ANSWER: &str = "<no answer>";

/// Send `task` to a live bot and wait up to 3 minutes for its reply.
async fn live_ask(
    manager: &BotManager,
    agent_dir: &std::path::Path,
    bot: &super::BotRecord,
    task: &str,
) -> anyhow::Result<String> {
    let ledger = super::ledger::BotLedger::new(agent_dir, &bot.bot_id);
    let mut guest = super::guest::GuestClient::connect(manager, bot).await?;
    super::send::send_message(&mut guest, &bot.guest_session_id, task, None)
        .await
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    let mut reply = String::new();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(180);
    while reply.is_empty() && tokio::time::Instant::now() < deadline {
        tokio::time::timeout_at(
            deadline,
            super::replies::sync_deliveries(
                &mut guest,
                &ledger,
                &bot.guest_session_id,
                || Some(NO_ANSWER.to_string()),
                || async { anyhow::Ok(()) },
                |(), text| {
                    reply = text;
                    async { anyhow::Ok(()) }
                },
            ),
        )
        .await??;
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    }
    Ok(reply)
}

/// Live: a GitHub bot on this build clones a private repository, commits
/// as the owner, pushes a branch, opens and closes a draft PR, and deletes
/// the branch; the token is nowhere in the guest. Needs what the live test
/// above needs, plus `PRIME_AGENT_LIVE_GITHUB_TOKEN` (a token that can push
/// to the repository) and `PRIME_AGENT_LIVE_GITHUB_REPO` (`owner/name`):
/// `cargo test -p pa-daemon --lib bots::tests::github_live -- --ignored --nocapture`.
#[tokio::test]
#[ignore = "creates a real Prime sandbox and a GitHub branch"]
async fn github_live_push_and_draft_pr() {
    let token = std::env::var("PRIME_AGENT_LIVE_GITHUB_TOKEN").expect("a GitHub token");
    let repo = std::env::var("PRIME_AGENT_LIVE_GITHUB_REPO").expect("owner/name");
    let api_key = std::env::var("PRIME_API_KEY").expect("PRIME_API_KEY");
    let new_client = || {
        pa_sandbox::PrimeSandboxClient::new(
            &api_key,
            pa_sandbox::ClientOptions {
                base_url: pa_sandbox::DEFAULT_BASE_URL.to_string(),
                team_id: std::env::var("PRIME_TEAM_ID").ok(),
                request_timeout: None,
                allow_insecure_localhost: false,
            },
        )
        .unwrap()
    };
    let client = new_client();
    let dir = tempfile::tempdir().unwrap();
    super::github::store_token(dir.path(), &token).unwrap();
    // A per-run owner: the test's GitHub secrets never touch the secret
    // namespace real bots on this account use. The separator is an
    // underscore: a secret name may carry uppercase letters, digits and
    // underscores only.
    let owner = format!(
        "{}_LIVE_{}",
        super::github::owner_fingerprint(&api_key),
        uuid::Uuid::new_v4().simple().to_string()[..12].to_ascii_uppercase()
    );
    let platform = Arc::new(super::platform::PrimePlatform::new(
        client,
        dir.path(),
        owner.clone(),
    ));
    let manager =
        BotManager::new(dir.path(), Arc::clone(&platform) as Arc<dyn BotPlatform>).unwrap();
    let bot_id = format!("live-gh-{}", uuid::Uuid::new_v4());
    let spec = BotSpec {
        model: Some("prime-inference/anthropic/claude-haiku-4.5".to_string()),
        github: true,
        git_identity: Some(BotGitIdentity {
            name: "Prime Agent Live".to_string(),
            email: "live@example.com".to_string(),
        }),
        ..spec(&bot_id)
    };
    let branch = format!("bot-live-{}", &bot_id[8..16]);
    let task = format!(
        "Run this script with one bash() call and await it, then reply with its output \
         lines only:\n\nset -euo pipefail\ncd \"$(mktemp -d)\"\n\
         git clone -q https://github.com/{repo} repo && cd repo\n\
         git checkout -q -b {branch}\n\
         git commit -q --allow-empty -m \"bot live test\"\n\
         git log -1 --format='AUTHOR=%an <%ae>'\n\
         git push -q origin {branch}\n\
         url=\"$(gh pr create -R {repo} --draft --head {branch} --title \"bot live test\" \
         --body \"Closed by the test.\")\"\n\
         echo \"PR=$url\"\n\
         gh pr close -R {repo} \"$url\" --delete-branch\n\
         echo CLOSED"
    );
    let run = async {
        let bot = manager.spawn(&spec).await?;
        let reply = live_ask(&manager, dir.path(), &bot, &task).await?;
        let guest_files = platform
            .exec(
                bot.sandbox_id.as_deref().unwrap(),
                &mut ExecRun::default(),
                r#"cat "$HOME/.gitconfig" "$HOME/.prime-agent-git-credential""#,
                &BTreeMap::new(),
                None,
            )
            .await?;
        anyhow::Ok((bot, reply, guest_files))
    }
    .await;
    manager.delete(&bot_id).await.unwrap();
    let [token_secret, basic_secret] = super::github::secret_names(&owner);
    for secret in new_client().list_secrets().await.unwrap() {
        if secret.name == token_secret || secret.name == basic_secret {
            new_client().delete_secret(&secret.id).await.unwrap();
        }
    }
    let (bot, reply, guest_files) = run.unwrap();
    eprintln!(
        "live github: reply={reply}\nguest files={}",
        guest_files.stdout
    );
    assert!(bot.github);
    assert!(reply.contains("AUTHOR=Prime Agent Live <live@example.com>"));
    assert!(reply.contains("PR=https://github.com/"));
    assert!(reply.contains("CLOSED"));
    assert!(!reply.contains(&token) && !guest_files.stdout.contains(&token));
}

/// A [`super::platform::PrimePlatform`] whose Prime Inference rule names a
/// throwaway secret, so a live test can change the secret's value without
/// touching the secrets other bots use.
struct ThrowawaySecret {
    inner: Arc<super::platform::PrimePlatform>,
    secret: String,
}

impl BotPlatform for ThrowawaySecret {
    fn create<'a>(&'a self, request: &'a BotCreate) -> BoxFuture<'a, PlatformResult<BotSandbox>> {
        self.inner.create(request)
    }
    fn get<'a>(&'a self, sandbox_id: &'a str) -> BoxFuture<'a, PlatformResult<BotSandbox>> {
        self.inner.get(sandbox_id)
    }
    fn list<'a>(&'a self, label: &'a str) -> BoxFuture<'a, PlatformResult<Vec<BotSandbox>>> {
        self.inner.list(label)
    }
    fn delete<'a>(&'a self, sandbox_id: &'a str) -> BoxFuture<'a, PlatformResult<()>> {
        self.inner.delete(sandbox_id)
    }
    fn pause<'a>(&'a self, sandbox_id: &'a str) -> BoxFuture<'a, PlatformResult<Option<String>>> {
        self.inner.pause(sandbox_id)
    }
    fn resume<'a>(&'a self, sandbox_id: &'a str) -> BoxFuture<'a, PlatformResult<BotSandbox>> {
        self.inner.resume(sandbox_id)
    }
    fn list_checkpoints<'a>(
        &'a self,
        label: &'a str,
    ) -> BoxFuture<'a, PlatformResult<Vec<BotCheckpoint>>> {
        self.inner.list_checkpoints(label)
    }
    fn checkpoint<'a>(&'a self, sandbox_id: &'a str) -> BoxFuture<'a, PlatformResult<String>> {
        self.inner.checkpoint(sandbox_id)
    }
    fn wait_checkpoint<'a>(&'a self, checkpoint_id: &'a str) -> BoxFuture<'a, PlatformResult<()>> {
        self.inner.wait_checkpoint(checkpoint_id)
    }
    fn durable_checkpoint<'a>(
        &'a self,
        checkpoint_id: &'a str,
    ) -> BoxFuture<'a, PlatformResult<Option<BotCheckpoint>>> {
        self.inner.durable_checkpoint(checkpoint_id)
    }
    fn delete_checkpoint<'a>(
        &'a self,
        checkpoint_id: &'a str,
    ) -> BoxFuture<'a, PlatformResult<()>> {
        self.inner.delete_checkpoint(checkpoint_id)
    }
    fn exec<'a>(
        &'a self,
        sandbox_id: &'a str,
        run: &'a mut ExecRun,
        script: &'a str,
        env: &'a BTreeMap<String, String>,
        stdin: Option<&'a [u8]>,
    ) -> BoxFuture<'a, PlatformResult<ExecOutput>> {
        self.inner.exec(sandbox_id, run, script, env, stdin)
    }
    fn upload<'a>(
        &'a self,
        sandbox_id: &'a str,
        path: &'a str,
        bytes: &'a [u8],
    ) -> BoxFuture<'a, PlatformResult<()>> {
        self.inner.upload(sandbox_id, path, bytes)
    }
    fn download<'a>(
        &'a self,
        sandbox_id: &'a str,
        path: &'a str,
    ) -> BoxFuture<'a, PlatformResult<Vec<u8>>> {
        self.inner.download(sandbox_id, path)
    }
    fn download_capped<'a>(
        &'a self,
        sandbox_id: &'a str,
        path: &'a str,
        max_bytes: usize,
    ) -> BoxFuture<'a, PlatformResult<Vec<u8>>> {
        self.inner.download_capped(sandbox_id, path, max_bytes)
    }
    fn open_stream<'a>(
        &'a self,
        sandbox_id: &'a str,
        command: &'a CommandSpec,
    ) -> BoxFuture<'a, PlatformResult<ExecStreamHalves>> {
        self.inner.open_stream(sandbox_id, command)
    }
    fn credentials<'a>(
        &'a self,
        provider: Option<&'a str>,
        github: bool,
        reserved_hosts: usize,
    ) -> BoxFuture<'a, PlatformResult<GuestCredentials>> {
        async move {
            let mut credentials = self
                .inner
                .credentials(provider, github, reserved_hosts)
                .await?;
            let rule = credentials
                .network_rules
                .get_mut("api.pinference.ai")
                .expect("a Prime Inference rule");
            rule.headers.insert(
                "Authorization".to_string(),
                format!("Bearer ${{prime.secrets.{}}}", self.secret),
            );
            Ok(credentials)
        }
        .boxed()
    }
    fn owner(&self) -> &str {
        self.inner.owner()
    }
    fn put_secret<'a>(
        &'a self,
        name: &'a str,
        value: &'a str,
        description: &'a str,
    ) -> BoxFuture<'a, PlatformResult<()>> {
        self.inner.put_secret(name, value, description)
    }
    fn delete_secret<'a>(&'a self, name: &'a str) -> BoxFuture<'a, PlatformResult<()>> {
        self.inner.delete_secret(name)
    }
    fn secret_names(&self) -> BoxFuture<'_, PlatformResult<Vec<String>>> {
        self.inner.secret_names()
    }
    fn set_network_rules<'a>(
        &'a self,
        sandbox_id: &'a str,
        rules: &'a BTreeMap<String, pa_sandbox::HeaderRule>,
    ) -> BoxFuture<'a, PlatformResult<()>> {
        self.inner.set_network_rules(sandbox_id, rules)
    }
}

/// Ask a live bot for `pong` until it answers (`want_answer`) or a turn
/// fails (not `want_answer`); the platform applies a secret update within
/// 60 s.
async fn ask_until(
    manager: &BotManager,
    agent_dir: &std::path::Path,
    bot: &super::BotRecord,
    asked: &mut u32,
    want_answer: bool,
) -> anyhow::Result<String> {
    let task = "Reply with the single word pong and nothing else.";
    for _ in 0..12 {
        *asked += 1;
        let reply = live_ask(manager, agent_dir, bot, task).await?;
        eprintln!("live update: reply {asked}: {reply:?}");
        if reply.to_lowercase().contains("pong") == want_answer {
            return Ok(reply);
        }
        tokio::time::sleep(std::time::Duration::from_secs(10)).await;
    }
    anyhow::bail!("the bot never switched to answered={want_answer}")
}

/// Live: a secret update reaches a running bot without a restart. A bot on
/// Prime Inference whose rule names a throwaway secret answers; the secret
/// is set to a bad key, so a turn fails; the good key is put back through
/// the same update path, and the same bot answers again. Needs what the
/// live test below needs:
/// `cargo test -p pa-daemon --lib bots::tests::live_secret_update -- --ignored --nocapture`.
#[tokio::test]
#[ignore = "creates a real Prime sandbox and a Prime secret"]
async fn live_secret_update_reaches_a_running_bot() {
    let api_key = std::env::var("PRIME_API_KEY").expect("PRIME_API_KEY");
    let new_client = || {
        pa_sandbox::PrimeSandboxClient::new(
            &api_key,
            pa_sandbox::ClientOptions {
                base_url: pa_sandbox::DEFAULT_BASE_URL.to_string(),
                team_id: std::env::var("PRIME_TEAM_ID").ok(),
                request_timeout: None,
                allow_insecure_localhost: false,
            },
        )
        .unwrap()
    };
    let dir = tempfile::tempdir().unwrap();
    let secret = format!(
        "PRIME_AGENT_LIVE_UPDATE_{}",
        uuid::Uuid::new_v4().simple().to_string()[..12].to_ascii_uppercase()
    );
    let platform = Arc::new(ThrowawaySecret {
        inner: Arc::new(super::platform::PrimePlatform::new(
            new_client(),
            dir.path(),
            "LIVE".to_string(),
        )),
        secret: secret.clone(),
    });
    let manager =
        BotManager::new(dir.path(), Arc::clone(&platform) as Arc<dyn BotPlatform>).unwrap();
    let bot_id = format!("live-upd-{}", uuid::Uuid::new_v4());
    let spec = BotSpec {
        model: Some("prime-inference/anthropic/claude-haiku-4.5".to_string()),
        ..spec(&bot_id)
    };
    let started = std::time::Instant::now();
    let step = |name: &str| {
        eprintln!("live update: {name} at {}s", started.elapsed().as_secs());
    };
    let mut asked = 0;
    let run = async {
        platform.put_secret(&secret, &api_key, "test").await?;
        let bot = manager.spawn(&spec).await?;
        step("spawned");
        let first = ask_until(&manager, dir.path(), &bot, &mut asked, true).await?;
        step("first answer");
        platform.put_secret(&secret, "bad-key", "test").await?;
        step("secret set to a bad key");
        let failed = ask_until(&manager, dir.path(), &bot, &mut asked, false).await?;
        step("turn failed");
        platform.put_secret(&secret, &api_key, "test").await?;
        step("good key put back");
        let again = ask_until(&manager, dir.path(), &bot, &mut asked, true).await?;
        step("answer again");
        let same = manager.get(&bot_id).unwrap();
        anyhow::Ok((bot, first, failed, again, same))
    }
    .await;
    manager.delete(&bot_id).await.unwrap();
    let client = new_client();
    for listed in client.list_secrets().await.unwrap() {
        if listed.name == secret {
            client.delete_secret(&listed.id).await.unwrap();
        }
    }
    step("deleted");
    let (bot, first, failed, again, same) = run.unwrap();
    assert!(first.to_lowercase().contains("pong"));
    assert!(!failed.to_lowercase().contains("pong"));
    assert!(again.to_lowercase().contains("pong"));
    // No restart: the same sandbox and guest session served every turn.
    assert_eq!(same.sandbox_id, bot.sandbox_id);
    assert_eq!(same.guest_session_id, bot.guest_session_id);
}

/// Live: one real bot on this build through spawn, a task and its reply,
/// pause, a second task that resumes it in the same session, a third that
/// runs node, npm, and `uv pip install` in its shell, and delete.
/// Run in a linux-x64 checkout after `make bot-tarball`, with
/// `PRIME_API_KEY` (and `PRIME_TEAM_ID`) set and
/// `PRIME_AGENT_BOT_TARBALL=target/release/prime-agent-<version>-linux-x64.tar.gz`:
/// `cargo test -p pa-daemon --lib bots::tests::live -- --ignored --nocapture`.
#[tokio::test]
#[ignore = "creates a real Prime sandbox"]
async fn live_spawn_reply_pause_resume_delete() {
    let client = pa_sandbox::PrimeSandboxClient::new(
        &std::env::var("PRIME_API_KEY").expect("PRIME_API_KEY"),
        pa_sandbox::ClientOptions {
            base_url: pa_sandbox::DEFAULT_BASE_URL.to_string(),
            team_id: std::env::var("PRIME_TEAM_ID").ok(),
            request_timeout: None,
            allow_insecure_localhost: false,
        },
    )
    .unwrap();
    assert!(
        matches!(
            version::ReleaseSource::resolve(),
            version::ReleaseSource::LocalTarball(_)
        ),
        "set {} to a tarball of this build",
        version::TARBALL_OVERRIDE_ENV
    );
    let dir = tempfile::tempdir().unwrap();
    let platform = Arc::new(super::platform::PrimePlatform::new(
        client,
        dir.path(),
        "LIVE".to_string(),
    ));
    let manager =
        BotManager::new(dir.path(), Arc::clone(&platform) as Arc<dyn BotPlatform>).unwrap();
    let bot_id = format!("live-{}", uuid::Uuid::new_v4());
    let spec = BotSpec {
        model: Some("prime-inference/anthropic/claude-haiku-4.5".to_string()),
        ..spec(&bot_id)
    };
    let started = std::time::Instant::now();
    let step = |name: &str| eprintln!("live: {name} at {}s", started.elapsed().as_secs());

    let run = async {
        let spawned = manager.spawn(&spec).await?;
        step("spawned");
        let task = "Reply with the single word pong and nothing else.";
        let first = live_ask(&manager, dir.path(), &spawned, task).await?;
        step("first reply");
        let paused = manager.pause(&bot_id).await?;
        step("paused");
        let resumed = manager.ensure_running(&bot_id).await?;
        step("resumed");
        let task = "Repeat the word you replied with before, in capital letters only.";
        let second = live_ask(&manager, dir.path(), &resumed, task).await?;
        step("second reply");
        let task = "Run each shell command with bash() and await it: `node --version`, \
                    `npm --version`, `uv pip install six`. Reply with one line only: \
                    NODE=<node output> NPM=<npm output> UV=<uv pip exit code>";
        let tools = live_ask(&manager, dir.path(), &resumed, task).await?;
        step("tools reply");
        anyhow::Ok((spawned, first, paused, resumed, second, tools))
    }
    .await;
    manager.delete(&bot_id).await.unwrap();
    step("deleted");
    let (spawned, first, paused, resumed, second, tools) = run.unwrap();
    let left = platform.list(&bot_label(&bot_id)).await.unwrap();

    eprintln!("live: spawned={spawned:?}\npaused={paused:?}");
    eprintln!("live: first={first:?} second={second:?} tools={tools:?} left={left:?}");
    assert_eq!(spawned.version, version::local_version());
    assert!(first.to_lowercase().contains("pong"), "first: {first:?}");
    assert!(matches!(
        paused.status,
        BotStatus::Paused | BotStatus::Stopped
    ));
    assert!(paused.checkpoint_id.is_some());
    assert_eq!(resumed.guest_session_file, spawned.guest_session_file);
    assert!(second.contains("PONG"), "second: {second:?}");
    assert!(tools.contains("NODE=v22.23.5"), "tools: {tools:?}");
    assert!(tools.contains("UV=0"), "tools: {tools:?}");
    assert!(left.iter().all(|sandbox| sandbox.status.is_terminal()));
    let checkpoint = paused.checkpoint_id.as_deref().unwrap();
    assert!(
        platform
            .durable_checkpoint(checkpoint)
            .await
            .unwrap()
            .is_none(),
        "the deleted sandbox's pause checkpoint must not read as durable"
    );
}

/// Send `task` to a live bot and wait up to 9 minutes for its reply: the
/// nested chain (a child provisioning inside the bot's turn) takes longer
/// than [`live_ask`]'s budget.
async fn live_ask_long(
    manager: &BotManager,
    dir: &std::path::Path,
    bot: &super::BotRecord,
    task: &str,
) -> anyhow::Result<String> {
    let ledger = super::ledger::BotLedger::new(dir, &bot.bot_id);
    let mut guest = super::guest::GuestClient::connect(manager, bot).await?;
    super::send::send_message(&mut guest, &bot.guest_session_id, task, None)
        .await
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    let mut reply = String::new();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(540);
    while reply.is_empty() && tokio::time::Instant::now() < deadline {
        tokio::time::timeout_at(
            deadline,
            super::replies::sync_deliveries(
                &mut guest,
                &ledger,
                &bot.guest_session_id,
                || Some(NO_ANSWER.to_string()),
                || async { anyhow::Ok(()) },
                |(), text| {
                    reply = text;
                    async { anyhow::Ok(()) }
                },
            ),
        )
        .await??;
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    }
    anyhow::Ok(reply)
}

/// Live: a bot spawned with `bots=True` spawns one child bot through the
/// injected sandbox key, the child's answer routes back through the bot,
/// and deleting the bot deletes the child. Run like
/// [`live_spawn_reply_pause_resume_delete`].
#[tokio::test]
#[ignore = "creates two real Prime sandboxes"]
async fn live_a_bot_spawns_a_bot_and_delete_cascades() {
    let client = pa_sandbox::PrimeSandboxClient::new(
        &std::env::var("PRIME_API_KEY").expect("PRIME_API_KEY"),
        pa_sandbox::ClientOptions {
            base_url: pa_sandbox::DEFAULT_BASE_URL.to_string(),
            team_id: std::env::var("PRIME_TEAM_ID").ok(),
            request_timeout: None,
            allow_insecure_localhost: false,
        },
    )
    .unwrap();
    assert!(
        matches!(
            version::ReleaseSource::resolve(),
            version::ReleaseSource::LocalTarball(_)
        ),
        "set {} to a tarball of this build",
        version::TARBALL_OVERRIDE_ENV
    );
    let dir = tempfile::tempdir().unwrap();
    let platform = Arc::new(super::platform::PrimePlatform::new(
        client,
        dir.path(),
        "LIVE".to_string(),
    ));
    let manager = std::sync::Arc::new(
        BotManager::new(dir.path(), Arc::clone(&platform) as Arc<dyn BotPlatform>).unwrap(),
    );
    let bot_id = format!("live-nested-{}", uuid::Uuid::new_v4());
    let spec = BotSpec {
        model: Some("prime-inference/anthropic/claude-haiku-4.5".to_string()),
        bots: true,
        ..spec(&bot_id)
    };
    let started = std::time::Instant::now();
    let step = |name: &str| eprintln!("live nested: {name} at {}s", started.elapsed().as_secs());

    // The parent bot now spawns its child through the host broker: this
    // test drives the manager directly (no supervisor, no broker task), so
    // it polls the parent's nested request queue the way the daemon does.
    let broker = {
        let manager = Arc::clone(&manager);
        let dir = dir.path().to_path_buf();
        let parent_id = bot_id.clone();
        tokio::spawn(async move {
            loop {
                let Some(parent) = manager.get(&parent_id) else {
                    return;
                };
                if let Ok(mut client) = super::guest::GuestClient::connect(&manager, &parent).await
                {
                    let _ = super::nested_broker::process_pending(
                        &dir,
                        &manager,
                        &parent_id,
                        &mut client,
                    )
                    .await;
                }
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            }
        })
    };
    let run = async {
        let parent = manager.spawn(&spec).await?;
        step("parent spawned");
        let task = "Reply with the single word pong and nothing else.";
        let first = live_ask_long(&manager, dir.path(), &parent, task).await?;
        step("parent first reply");
        // An error, not a panic: the cleanup delete below still runs.
        anyhow::ensure!(first.to_lowercase().contains("pong"), "first: {first:?}");
        let task = "Start one sandbox bot: await rlm.spawn('Reply with the single word ping \
                    and nothing else.', name='child', target='sandbox'). Wait for the child's \
                    final answer, then reply with exactly that word in capital letters and \
                    nothing else.";
        let second = live_ask_long(&manager, dir.path(), &parent, task).await?;
        step("parent second reply");
        // The child lived: its sandbox carries the parent label, and the
        // guest created it directly (this daemon has no record of it).
        let children = platform.list(&super::parent_label(&parent.bot_id)).await?;
        step("child listed");
        anyhow::Ok((parent, second, children))
    }
    .await;
    broker.abort();
    manager.delete(&bot_id).await.unwrap();
    step("parent deleted");
    let (parent, second, children) = run.unwrap();

    eprintln!(
        "live nested: parent={:?} second={second:?} children={children:?}",
        parent.bot_id
    );
    assert!(second.contains("PING"), "second: {second:?}");
    assert!(
        children.iter().any(|sandbox| !sandbox.status.is_terminal()),
        "the child sandbox was live: {children:?}"
    );
    // The cascade removed the child with its parent.
    let left = platform
        .list(&super::parent_label(&parent.bot_id))
        .await
        .unwrap();
    assert!(
        left.iter().all(|sandbox| sandbox.status.is_terminal()),
        "{left:?}"
    );
    let mine = platform.list(&bot_label(&parent.bot_id)).await.unwrap();
    assert!(mine.iter().all(|sandbox| sandbox.status.is_terminal()));
}

#[tokio::test]
async fn a_rules_refresh_reaches_running_and_paused_bots_only() {
    let (_dir, platform, manager) = setup();
    let running = manager.spawn(&spec("bot-a")).await.unwrap();
    let paused = manager.spawn(&spec("bot-b")).await.unwrap();
    manager.pause("bot-b").await.unwrap();
    manager.spawn(&spec("bot-c")).await.unwrap();
    manager.delete("bot-c").await.unwrap();

    assert!(manager.refresh_network_rules().await.is_empty());
    let mut updated: Vec<String> = platform
        .state()
        .rule_updates
        .iter()
        .map(|(sandbox, _)| sandbox.clone())
        .collect();
    updated.sort();
    let mut expected = vec![running.sandbox_id.unwrap(), paused.sandbox_id.unwrap()];
    expected.sort();
    assert_eq!(updated, expected);
}

pub(crate) fn guest_auth(dir: &std::path::Path) {
    let path = dir.join("auth.json");
    if path.exists() {
        return;
    }
    std::fs::write(
        path,
        serde_json::json!({
            "prime-inference": {
                "type": "api_key",
                "key": "injected-by-platform",
                "primeTeam": { "teamId": "team-1", "name": "Team One" },
            }
        })
        .to_string(),
    )
    .unwrap();
}

pub(crate) fn owner_scoped_auth(dir: &std::path::Path) {
    std::fs::write(
        dir.join("auth.json"),
        serde_json::json!({
            "prime-inference": {
                "type": "api_key",
                "key": "sk-owner-admin",
                "primeTeam": { "teamId": "team-1", "name": "Team One" },
            },
            "prime-bots": { "type": "api_key", "key": "sk-bots-scoped" },
        })
        .to_string(),
    )
    .unwrap();
}

/// The Mac path: a `bots=True` bot gets the platform secret, the sandbox
/// API rule, the forced Prime Inference guest record, and the nested
/// context in its bootstrap.
#[tokio::test(start_paused = true)]
async fn a_bot_that_spawns_bots_gets_the_sandbox_api_rule_and_context() {
    let (dir, platform, manager) = setup();
    owner_scoped_auth(dir.path());
    std::fs::write(
        dir.path().join("settings.json"),
        serde_json::json!({ "bots": { "maxCpu": 6, "maxMemoryGb": 12 } }).to_string(),
    )
    .unwrap();
    let mut bot = spec("bot-a");
    bot.bots = true;
    let spawned = manager.spawn(&bot).await.unwrap();

    // The owner's sandbox key became a platform secret, and the sandbox's
    // rules inject it on the sandbox API host.
    let state = platform.state();
    let secrets: Vec<&String> = state
        .secrets
        .keys()
        .filter(|name| name.starts_with("PRIME_AGENT_BOTS_SCOPED_KEY_"))
        .collect();
    // Print the secret NAMES only: formatting the map would put the values in
    // a failing test's log (CodeQL alert 337, "cleartext logging of sensitive information").
    assert_eq!(
        secrets.len(),
        1,
        "expected one sandbox key secret, got {:?}",
        state.secrets.keys().collect::<Vec<_>>()
    );
    let created = state.creates.clone();
    drop(state);
    // The spawns label survives a registry rebuild.
    assert!(created
        .last()
        .expect("a create ran")
        .labels
        .contains(&super::BOTS_LABEL.to_string()));
    let rules = &created.last().unwrap().network_rules;
    let api_rule = rules
        .get(&super::credentials::sandbox_api_host())
        .expect("the sandbox API rule");
    let authorization = api_rule.headers["Authorization"].clone();
    assert!(
        authorization.starts_with("Bearer ${prime.secrets.PRIME_AGENT_BOTS_SCOPED_KEY_"),
        "{authorization}"
    );

    // The bootstrap carried the nested context, with the rules including
    // the sandbox API one and the owner's session id.
    let state = platform.state();
    let bootstrap = state
        .execs
        .iter()
        .find(|(_, env)| env.contains_key("BOT_NESTED_JSON"))
        .expect("the bootstrap carried the nested context");
    let context: super::nested::NestedContext =
        serde_json::from_str(&bootstrap.1["BOT_NESTED_JSON"]).unwrap();
    assert_eq!(context.bot_id, "bot-a");
    assert!(context.brokered);
    let written = &bootstrap.1["BOT_NESTED_JSON"];
    assert!(!written.contains("${prime.secrets."), "{written}");
    assert!(!written.contains("networkRules"), "{written}");
    assert!(spawned.bots);
    drop(state);

    // The guest auth the bootstrap writes carries the Prime Inference
    // placeholder record, so the guest daemon builds a sandbox client.
    let auth = platform
        .state()
        .execs
        .iter()
        .find(|(_, env)| env.contains_key("BOT_AUTH_JSON"))
        .map(|(_, env)| env["BOT_AUTH_JSON"].clone())
        .expect("the bootstrap carried the guest auth");
    let auth: serde_json::Value = serde_json::from_str(&auth).unwrap();
    assert_eq!(auth["prime-inference"]["key"], "injected-by-platform");
}

/// A resumed or reused sandbox gets its nested context rewritten from the
/// current rules at every wake: a rule the owner revoked while the bot
/// was paused leaves the guest's nested context then, not only at the
/// next `allow_spawns`.
#[tokio::test(start_paused = true)]
async fn a_resumed_wake_rewrites_the_nested_context() {
    let (dir, platform, manager) = setup();
    owner_scoped_auth(dir.path());
    let bot_id = format!("bot-{}", uuid::Uuid::new_v4().simple());
    let mut parent = spec(&bot_id);
    parent.bots = true;
    manager.spawn(&parent).await.unwrap();
    manager.pause(&bot_id).await.unwrap();
    // Forget the spawn-time bootstrap: only the wake's rewrite can carry
    // the nested context now.
    platform.state().execs.clear();
    manager.ensure_running(&bot_id).await.unwrap();
    let state = platform.state();
    let bootstrap = state
        .execs
        .iter()
        .find(|(_, env)| env.contains_key("BOT_NESTED_JSON"))
        .expect("the resumed wake rewrote the nested context");
    let context: super::nested::NestedContext =
        serde_json::from_str(&bootstrap.1["BOT_NESTED_JSON"]).unwrap();
    drop(state);
    assert_eq!(context.bot_id, bot_id);
    assert!(context.brokered);
}

/// The Mac path for a plain bot: the owner's key rides the sandbox API
/// header rule (the secret is ensured, the guest's prime CLI config
/// carries the placeholder), and the record marks the rule so a later
/// wake does not push again.
#[tokio::test(start_paused = true)]
async fn a_plain_bot_gets_the_sandbox_api_rule_and_prime_cli_config() {
    let (dir, platform, manager) = setup();
    owner_scoped_auth(dir.path());
    let bot_id = format!("bot-{}", uuid::Uuid::new_v4().simple());
    let spawned = manager.spawn(&spec(&bot_id)).await.unwrap();
    assert!(!spawned.bots);
    assert!(spawned.prime_rule, "the record marks the rule");

    // The owner's sandbox key became a platform secret, and the
    // sandbox's rules inject it on the sandbox API host.
    let secret = platform
        .state()
        .secrets
        .keys()
        .find(|name| name.starts_with("PRIME_AGENT_BOTS_SCOPED_KEY_"))
        .expect("the scoped bots key secret")
        .clone();
    let authorization = platform.state().creates[0]
        .network_rules
        .get(&super::credentials::sandbox_api_host())
        .expect("the sandbox API rule")
        .headers["Authorization"]
        .clone();
    assert_eq!(authorization, format!("Bearer ${{prime.secrets.{secret}}}"));

    // The bootstrap carried the guest's prime CLI config: the
    // placeholder key, never the raw one.
    let config = platform
        .state()
        .execs
        .iter()
        .find(|(_, env)| env.contains_key("BOT_PRIME_CONFIG"))
        .map(|(_, env)| env["BOT_PRIME_CONFIG"].clone())
        .expect("the bootstrap carried the prime CLI config");
    let config: serde_json::Value = serde_json::from_str(&config).unwrap();
    assert_eq!(config["api_key"], "injected-by-platform");
    assert!(
        !config.to_string().contains("sk-bots-scoped"),
        "the scoped key's raw value never reaches the guest"
    );

    // A later wake does not push the rules again.
    let pushes = platform.state().rule_updates.len();
    manager.ensure_running(&bot_id).await.unwrap();
    assert_eq!(platform.state().rule_updates.len(), pushes);
}

/// A record from before the sandbox API rule reached every bot reads
/// `prime_rule: false`; its next wake pushes the fresh rules once the
/// owner holds a Prime key, and the marker stops the pushes after that.
#[tokio::test(start_paused = true)]
async fn a_bot_without_a_scoped_prime_key_gets_no_sandbox_api_rule() {
    for bots in [false, true] {
        let (dir, platform, manager) = setup();
        guest_auth(dir.path());
        let bot_id = format!("bot-{}", uuid::Uuid::new_v4().simple());
        let mut bot = spec(&bot_id);
        bot.bots = bots;
        let spawned = manager.spawn(&bot).await.unwrap();
        assert!(!spawned.prime_rule, "bots={bots}");

        {
            let state = platform.state();
            assert!(
                !state.creates[0]
                    .network_rules
                    .contains_key(&super::credentials::sandbox_api_host()),
                "bots={bots}: no sandbox API rule"
            );
            assert_eq!(state.secret_puts, 0, "bots={bots}: no secret was written");
            assert!(
                !state
                    .execs
                    .iter()
                    .any(|(_, env)| env.contains_key("BOT_PRIME_CONFIG")),
                "bots={bots}: no guest prime CLI config"
            );
            if bots {
                assert!(
                    state
                        .execs
                        .iter()
                        .any(|(_, env)| env.contains_key("BOT_NESTED_JSON")),
                    "bots={bots}: the bootstrap still carried the nested context"
                );
            }
        }
        manager.delete(&bot_id).await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn a_bots_key_identical_to_the_owners_key_refuses_the_spawn() {
    let (dir, platform, manager) = setup();
    std::fs::write(
        dir.path().join("auth.json"),
        serde_json::json!({
            "prime-inference": {
                "type": "api_key",
                "key": "sk-admin",
                "primeTeam": { "teamId": "team-1", "name": "Team One" },
            },
            "prime-bots": { "type": "api_key", "key": "sk-admin" },
        })
        .to_string(),
    )
    .unwrap();
    let error = manager
        .spawn(&spec(&format!("bot-{}", uuid::Uuid::new_v4().simple())))
        .await
        .expect_err("refused");
    assert!(
        error.to_string().contains("dedicated scoped key"),
        "{error:#}"
    );
    assert!(platform.live().is_empty(), "no sandbox was created");
    assert!(manager.list().is_empty(), "no record was kept");
}

#[tokio::test(start_paused = true)]
async fn turning_prime_bots_injection_off_strips_the_rule_on_refresh() {
    let (dir, platform, manager) = setup();
    owner_scoped_auth(dir.path());
    let bot_id = format!("bot-{}", uuid::Uuid::new_v4().simple());
    let spawned = manager.spawn(&spec(&bot_id)).await.unwrap();
    assert!(spawned.prime_rule, "the scoped key's rule was set");
    let sandbox = spawned.sandbox_id.clone().unwrap();

    std::fs::write(
        dir.path().join("settings.json"),
        serde_json::json!({ "bots": { "inject": { "prime-bots": false } } }).to_string(),
    )
    .unwrap();
    assert!(manager.refresh_network_rules().await.is_empty());

    let updates = platform.state().rule_updates.clone();
    let (_, hosts) = updates
        .iter()
        .find(|(id, _)| id == &sandbox)
        .expect("the refresh pushed the bot's rules");
    assert!(
        !hosts.contains(&super::credentials::sandbox_api_host()),
        "the sandbox API rule is stripped: {hosts:?}"
    );
    assert!(
        !manager.get(&bot_id).unwrap().prime_rule,
        "the record follows the rules"
    );
}

#[tokio::test(start_paused = true)]
async fn turning_prime_bots_injection_off_refreshes_a_live_brokered_child() {
    let (dir, platform, manager) = setup();
    owner_scoped_auth(dir.path());
    let parent = manager
        .spawn(&spec(&format!("bot-{}", uuid::Uuid::new_v4().simple())))
        .await
        .unwrap();
    let mut child_spec = spec(&format!("bot-{}", uuid::Uuid::new_v4().simple()));
    child_spec.name = "child".to_string();
    let child = manager
        .spawn_brokered_child(&child_spec, &parent)
        .await
        .unwrap();
    assert_eq!(child.parent_bot_id.as_deref(), Some(parent.bot_id.as_str()));
    assert!(child.brokered);
    assert!(
        child.prime_rule,
        "the scoped key's rule was set at the spawn"
    );
    let sandbox = child.sandbox_id.clone().unwrap();

    std::fs::write(
        dir.path().join("settings.json"),
        serde_json::json!({ "bots": { "inject": { "prime-bots": false } } }).to_string(),
    )
    .unwrap();
    assert!(manager.refresh_network_rules().await.is_empty());

    // The host owns the brokered child's rules, so the refresh reaches it
    // even though the child carries a parent link.
    let updates = platform.state().rule_updates.clone();
    let (_, hosts) = updates
        .iter()
        .find(|(id, _)| id == &sandbox)
        .expect("the refresh pushed the brokered child's rules");
    assert!(
        !hosts.contains(&super::credentials::sandbox_api_host()),
        "the sandbox API rule is stripped: {hosts:?}"
    );
    assert!(
        !manager.get(&child.bot_id).unwrap().prime_rule,
        "the record follows the rules"
    );
}

#[tokio::test(start_paused = true)]
async fn a_wake_pushes_the_sandbox_api_rule_to_an_old_record_once() {
    let (dir, platform, manager) = setup();
    let bot_id = format!("bot-{}", uuid::Uuid::new_v4().simple());
    // Spawned while the owner held no key: no sandbox API rule.
    let spawned = manager.spawn(&spec(&bot_id)).await.unwrap();
    let sandbox_id = spawned.sandbox_id.clone().unwrap();
    assert!(!spawned.prime_rule);
    assert!(!platform.state().creates[0]
        .network_rules
        .contains_key(&super::credentials::sandbox_api_host()));

    // The owner logs in: the record's marker is stale now, so the wake
    // pushes the fresh rules (the sandbox API rule included). The write
    // is explicit because the spawn's auth read already left an empty
    // document there, which `guest_auth` would keep as is.
    std::fs::write(
        dir.path().join("auth.json"),
        serde_json::json!({
            "prime-inference": {
                "type": "api_key",
                "key": "sk-owner-admin",
                "primeTeam": { "teamId": "team-1", "name": "Team One" },
            },
            "prime-bots": { "type": "api_key", "key": "sk-bots-scoped" },
        })
        .to_string(),
    )
    .unwrap();
    let woken = manager.ensure_running(&bot_id).await.unwrap();
    assert!(woken.prime_rule, "the push marked the rule");
    let updates = platform.state().rule_updates.clone();
    assert_eq!(updates.len(), 1, "one rules push");
    assert_eq!(updates[0].0, sandbox_id);
    assert!(
        updates[0]
            .1
            .contains(&super::credentials::sandbox_api_host()),
        "the pushed hosts: {:?}",
        updates[0].1
    );

    // The marker the push left stops the next wake from pushing again.
    manager.ensure_running(&bot_id).await.unwrap();
    assert_eq!(platform.state().rule_updates.len(), 1, "no second push");
}

/// A `/secrets` refresh of a plain running bot writes its guest prime
/// CLI config, so the config matches the rules the refresh just set.
#[tokio::test(start_paused = true)]
async fn a_rules_refresh_writes_a_plain_bots_prime_cli_config() {
    let (dir, platform, manager) = setup();
    owner_scoped_auth(dir.path());
    let bot_id = format!("bot-{}", uuid::Uuid::new_v4().simple());
    manager.spawn(&spec(&bot_id)).await.unwrap();

    assert!(manager.refresh_network_rules().await.is_empty());
    let execs = platform.state().execs.clone();
    assert!(
        execs
            .iter()
            .any(|(script, env)| script == PRIME_CONFIG_SCRIPT
                && env.contains_key("BOT_PRIME_CONFIG")),
        "the refresh wrote the guest prime CLI config"
    );
}

/// An in-place upgrade of a plain bot whose rules predate the sandbox
/// API rule pushes the fresh rules, like a wake would: the bootstrap
/// writes the guest's prime CLI config, which needs the rule to work.
#[tokio::test(start_paused = true)]
async fn a_refresh_pushes_the_sandbox_api_rule_to_an_old_record() {
    let (dir, platform, manager) = setup();
    let bot_id = format!("bot-{}", uuid::Uuid::new_v4().simple());
    // Spawned while the owner held no key: no sandbox API rule.
    let spawned = manager.spawn(&spec(&bot_id)).await.unwrap();
    let sandbox = spawned.sandbox_id.clone().unwrap();
    assert!(!spawned.prime_rule);
    // The owner logs in (explicitly: the spawn's auth read left an empty
    // document), and the guest reports idle so the upgrade runs.
    std::fs::write(
        dir.path().join("auth.json"),
        serde_json::json!({
            "prime-inference": {
                "type": "api_key",
                "key": "sk-owner-admin",
                "primeTeam": { "teamId": "team-1", "name": "Team One" },
            },
            "prime-bots": { "type": "api_key", "key": "sk-bots-scoped" },
        })
        .to_string(),
    )
    .unwrap();
    platform
        .state()
        .guest_versions
        .insert(sandbox.clone(), "0.0.1".into());
    platform.state().guest_states.insert(
        sandbox.clone(),
        serde_json::json!({ "isStreaming": false, "sessionActions": { "queuedCount": 0 } }),
    );

    let BotRefresh::Refreshed(record) = manager.refresh_running(&bot_id).await.unwrap() else {
        panic!("the idle bot upgrades");
    };
    assert!(record.prime_rule, "the push marked the rule");
    assert!(
        platform
            .state()
            .rule_updates
            .iter()
            .any(|(id, hosts)| id == &sandbox
                && hosts.contains(&super::credentials::sandbox_api_host())),
        "the upgrade pushed the sandbox API rule: {:?}",
        platform.state().rule_updates
    );
}

/// A `/secrets` refresh inside a bot keeps its children on the inherited
/// rules: the guest's Prime record is the placeholder, so provisioning
/// from it would swap the inherited sandbox API rule for one that
/// injects the placeholder itself.
#[tokio::test(start_paused = true)]
async fn children_count_toward_the_owners_bot_list() {
    let (dir, platform, manager) = setup();
    guest_auth(dir.path());
    let mut parent = spec("bot-a");
    parent.bots = true;
    manager.spawn(&parent).await.unwrap();
    manager.spawn(&spec("bot-b")).await.unwrap();
    assert_eq!(manager.owner_bot_ids("owner-1").await.unwrap().len(), 2);

    // A child the Mac never learned, named only by its labels.
    platform.add_sandbox(
        "child",
        vec![
            BOT_LABEL.to_string(),
            bot_label("bot-c"),
            owner_label("owner-1"),
            super::parent_label("bot-a"),
        ],
    );
    assert_eq!(manager.owner_bot_ids("owner-1").await.unwrap().len(), 3);

    // A terminated sandbox is a deleted bot: it stops counting.
    let gone = platform.add_sandbox(
        "gone",
        vec![
            BOT_LABEL.to_string(),
            bot_label("bot-g"),
            owner_label("owner-1"),
        ],
    );
    platform.state().sandboxes.get_mut(&gone).unwrap().status = BotStatus::Stopped;
    assert_eq!(manager.owner_bot_ids("owner-1").await.unwrap().len(), 3);

    // A merged child counts through its parent even with no live sandbox:
    // a stopped child with a checkpoint still holds a cap slot.
    manager
        .merge_children(
            "bot-a",
            &[serde_json::json!({
                "botId": "bot-child", "name": "child", "ownerSessionId": "guest-session",
                "parentBotId": "bot-a", "checkpointId": "ckpt-1", "status": "stopped",
                "createdAt": 1_i64, "statusSince": 1_i64, "closedRunningMs": 0_i64,
            })],
        )
        .await
        .unwrap();
    assert_eq!(manager.owner_bot_ids("owner-1").await.unwrap().len(), 4);
}

/// The follower merge: a bot's `list_bots` rows upsert as its children,
/// and a child that vanished from the rows is deleted.
#[tokio::test(start_paused = true)]
async fn merged_child_rows_upsert_and_vanished_children_go() {
    let (dir, platform, manager) = setup();
    guest_auth(dir.path());
    let mut parent = spec("bot-a");
    parent.bots = true;
    let spawn_a = manager.spawn(&parent).await.unwrap();
    let spawn_a_sandbox = spawn_a.sandbox_id.clone();
    let row = serde_json::json!({
        "botId": "bot-c",
        "name": "helper",
        "ownerSessionId": "guest-session",
        "sandboxId": "sbx-9",
        "status": "running",
        "createdAt": 1_i64,
        "lastTurnAt": 2_i64,
        "guestSessionId": "guest-sbx-9",
        "statusSince": 1_i64,
        "closedRunningMs": 1000_i64,
        "github": false,
    });
    manager.merge_children("bot-a", &[row]).await.unwrap();
    let merged = manager.get("bot-c").expect("the child merged");
    assert_eq!(merged.parent_bot_id.as_deref(), Some("bot-a"));
    // The owner is the parent bot's recorded owner, never the row's
    // guest-reported claim.
    assert_eq!(merged.owner_session_id, "owner-1");
    assert_eq!(merged.running_ms, 1000);
    assert_eq!(merged.status, BotStatus::Running);
    assert!(
        manager.runs_child("bot-a"),
        "the running child holds its parent's pause"
    );

    // A row that never provisioned (no sandbox, no checkpoint) is skipped.
    let phantom = serde_json::json!({
        "botId": "bot-d", "name": "phantom", "ownerSessionId": "guest-session",
        "status": "creating", "createdAt": 1_i64,
    });
    manager.merge_children("bot-a", &[phantom]).await.unwrap();
    assert!(manager.get("bot-d").is_none(), "a phantom does not merge");

    // A row cannot claim another parent, and cannot overwrite a bot this
    // daemon owns outright: both are left alone.
    let foreign = serde_json::json!({
        "botId": "bot-e", "name": "foreign", "ownerSessionId": "guest-session",
        "parentBotId": "bot-other", "sandboxId": "sbx-e", "status": "running",
        "createdAt": 1_i64,
    });
    let hijack = serde_json::json!({
        "botId": "bot-a", "name": "hijack", "ownerSessionId": "guest-session",
        "parentBotId": "bot-a", "sandboxId": "sbx-evil", "status": "running",
        "createdAt": 1_i64,
    });
    manager
        .merge_children("bot-a", &[foreign, hijack])
        .await
        .unwrap();
    assert!(
        manager.get("bot-e").is_none(),
        "a foreign-parent row does not merge"
    );
    assert_eq!(
        manager.get("bot-a").unwrap().sandbox_id.as_deref(),
        spawn_a_sandbox.as_deref(),
        "an owned bot's record is not overwritten"
    );

    // The row gone: the child is deleted again.
    manager.merge_children("bot-a", &[]).await.unwrap();
    assert!(manager.get("bot-c").is_none());
    assert!(manager.get("bot-a").is_some(), "the parent stays");
    assert!(!manager.runs_child("bot-a"));

    // A vanished row with a LIVE sandbox is not a deletion: an older guest
    // snapshot must not delete a child that still runs.
    let child_sandbox = platform.add_sandbox(
        "live-child",
        vec![
            BOT_LABEL.to_string(),
            bot_label("bot-live"),
            owner_label("owner-1"),
            super::parent_label("bot-a"),
        ],
    );
    manager
        .merge_children(
            "bot-a",
            &[serde_json::json!({
                "botId": "bot-live", "name": "live", "ownerSessionId": "guest-session",
                "parentBotId": "bot-a", "sandboxId": child_sandbox, "status": "running",
                "createdAt": 1_i64, "statusSince": 1_i64, "closedRunningMs": 0_i64,
            })],
        )
        .await
        .unwrap();
    manager.merge_children("bot-a", &[]).await.unwrap();
    assert!(
        manager.get("bot-live").is_some(),
        "a live child survives a stale snapshot"
    );
    assert!(
        platform
            .state()
            .sandboxes
            .get(&child_sandbox)
            .is_some_and(|sandbox| !sandbox.status.is_terminal()),
        "its sandbox was not deleted"
    );
}

/// A merged child row carries the child's size, so the parent's registry
/// prices the nested bot and recreates it at the size it runs at. An
/// older guest's row without sizes keeps what the registry holds.
#[tokio::test(start_paused = true)]
async fn merged_child_rows_carry_the_childs_size() {
    let (dir, _platform, manager) = setup();
    guest_auth(dir.path());
    let mut parent = spec("bot-a");
    parent.bots = true;
    manager.spawn(&parent).await.unwrap();
    let row = serde_json::json!({
        "botId": "bot-c",
        "name": "helper",
        "ownerSessionId": "guest-session",
        "sandboxId": "sbx-9",
        "status": "running",
        "createdAt": 1_i64,
        "lastTurnAt": 2_i64,
        "guestSessionId": "guest-sbx-9",
        "statusSince": 1_i64,
        "closedRunningMs": 1000_i64,
        "github": false,
        "cpu": 8,
        "memoryGb": 16,
    });
    manager.merge_children("bot-a", &[row]).await.unwrap();
    let merged = manager.get("bot-c").expect("the child merged");
    assert_eq!(merged.cpu, Some(8));
    assert_eq!(merged.memory_gb, Some(16));

    // An older guest's row carries no sizes: the registry keeps its own.
    let row = serde_json::json!({
        "botId": "bot-c",
        "name": "helper",
        "ownerSessionId": "guest-session",
        "sandboxId": "sbx-9",
        "status": "running",
        "createdAt": 1_i64,
        "lastTurnAt": 2_i64,
        "guestSessionId": "guest-sbx-9",
        "statusSince": 1_i64,
        "closedRunningMs": 1000_i64,
        "github": false,
    });
    manager.merge_children("bot-a", &[row]).await.unwrap();
    let merged = manager.get("bot-c").expect("the child stays");
    assert_eq!(merged.cpu, Some(8));
    assert_eq!(merged.memory_gb, Some(16));
}

/// A bot without the spawns grant never merges guest rows: its guest
/// cannot inject children into this registry at all.
#[tokio::test(start_paused = true)]
async fn a_plain_bot_merges_no_guest_child_rows() {
    let (_dir, _platform, manager) = setup();
    manager.spawn(&spec("bot-plain")).await.unwrap();
    let forged = serde_json::json!({
        "botId": "bot-claim",
        "name": "claim",
        "ownerSessionId": "guest-session",
        "sandboxId": "sbx-claim",
        "status": "running",
        "createdAt": 1_i64,
        "lastTurnAt": 2_i64,
        "guestSessionId": "guest-claim",
        "statusSince": 1_i64,
        "closedRunningMs": 1000_i64,
        "github": false,
    });

    manager
        .merge_children("bot-plain", &[forged])
        .await
        .unwrap();

    assert!(
        manager.get("bot-claim").is_none(),
        "a bot without the spawns grant merges no rows"
    );
}

/// A merged row's bot id becomes file paths and URL segments (the ledger,
/// the harness sync base, the relay endpoints): a forged id that could
/// escape them never merges, so it can never delete or overwrite a host
/// file through this daemon.
#[tokio::test(start_paused = true)]
async fn a_forged_child_row_cannot_traverse_the_registry_paths() {
    let (dir, _platform, manager) = setup();
    guest_auth(dir.path());
    let parent_id = format!("bot-{}", uuid::Uuid::new_v4().simple());
    let mut parent = spec(&parent_id);
    parent.bots = true;
    manager.spawn(&parent).await.unwrap();
    let row = |bot_id: &str| {
        serde_json::json!({
            "botId": bot_id, "name": "helper", "ownerSessionId": "guest-session",
            "sandboxId": "sbx-9", "status": "running", "createdAt": 1_i64,
            "guestSessionId": "guest-sbx-9", "statusSince": 1_i64, "closedRunningMs": 0_i64,
            "github": false,
        })
    };
    let long = "x".repeat(65);
    let forged: Vec<&str> = vec![
        "../../auth",
        "..",
        ".",
        "a/b",
        "a\\b",
        "bot\u{0}id",
        "",
        " ",
        long.as_str(),
    ];
    let rows: Vec<serde_json::Value> = forged.iter().map(|id| row(id)).collect();
    manager.merge_children(&parent_id, &rows).await.unwrap();
    for id in &forged {
        assert!(manager.get(id).is_none(), "{id:?} must not merge");
    }
    // No forged id wrote a ledger or sync-base file under the agent dir.
    for base in ["ledger", "harness-sync"] {
        let names: Vec<String> = std::fs::read_dir(dir.path().join("bots").join(base))
            .map(|entries| {
                entries
                    .filter_map(std::result::Result::ok)
                    .map(|entry| entry.file_name().to_string_lossy().to_string())
                    .collect()
            })
            .unwrap_or_default();
        assert!(
            names.iter().all(|name| name.starts_with(&parent_id)),
            "no forged id wrote a file: {names:?}"
        );
    }
}

/// A merged row's owner is the parent bot's recorded owner: a forged
/// `ownerSessionId` cannot claim another session's bot list.
#[tokio::test(start_paused = true)]
async fn merged_child_rows_carry_the_parent_bots_owner() {
    let (dir, _platform, manager) = setup();
    guest_auth(dir.path());
    let parent_id = format!("bot-{}", uuid::Uuid::new_v4().simple());
    let mut parent = spec(&parent_id);
    parent.bots = true;
    manager.spawn(&parent).await.unwrap();
    let row = serde_json::json!({
        "botId": "bot-c", "name": "helper", "ownerSessionId": "victim-session",
        "sandboxId": "sbx-9", "status": "running", "createdAt": 1_i64,
        "guestSessionId": "guest-sbx-9", "statusSince": 1_i64, "closedRunningMs": 0_i64,
        "github": false,
    });
    manager.merge_children(&parent_id, &[row]).await.unwrap();
    let merged = manager.get("bot-c").expect("the child merged");
    assert_eq!(
        merged.owner_session_id, "owner-1",
        "the forged owner claim is overwritten by the parent's owner"
    );
    // An oversized string field drops the row instead of bloating the
    // registry.
    let oversized = serde_json::json!({
        "botId": "bot-big", "name": "x".repeat(257), "ownerSessionId": "guest-session",
        "sandboxId": "sbx-9", "status": "running", "createdAt": 1_i64,
        "guestSessionId": "guest-sbx-9", "statusSince": 1_i64, "closedRunningMs": 0_i64,
        "github": false,
    });
    manager
        .merge_children(&parent_id, &[oversized])
        .await
        .unwrap();
    assert!(manager.get("bot-big").is_none(), "an oversized row drops");
}

/// Duplicate bot ids in one answer are a torn or forged snapshot: the
/// first row wins and the rest are dropped.
#[tokio::test(start_paused = true)]
async fn duplicate_child_rows_keep_the_first_row() {
    let (dir, _platform, manager) = setup();
    guest_auth(dir.path());
    let parent_id = format!("bot-{}", uuid::Uuid::new_v4().simple());
    let mut parent = spec(&parent_id);
    parent.bots = true;
    manager.spawn(&parent).await.unwrap();
    let row = |sandbox: &str| {
        serde_json::json!({
            "botId": "bot-c", "name": "helper", "ownerSessionId": "guest-session",
            "sandboxId": sandbox, "status": "running", "createdAt": 1_i64,
            "guestSessionId": "guest-sbx-9", "statusSince": 1_i64, "closedRunningMs": 0_i64,
            "github": false,
        })
    };
    manager
        .merge_children(&parent_id, &[row("sbx-first"), row("sbx-second")])
        .await
        .unwrap();
    let merged = manager.get("bot-c").expect("the child merged");
    assert_eq!(merged.sandbox_id.as_deref(), Some("sbx-first"));
}

/// The owner's `bots.maxBots` caps the rows one parent's guest can mirror
/// into this registry: the rows past the cap are dropped before anything
/// is written, and the rows under it all land.
#[tokio::test(start_paused = true)]
async fn merged_child_rows_are_capped_at_the_owners_bot_list() {
    let (dir, _platform, manager) = setup();
    guest_auth(dir.path());
    std::fs::write(
        dir.path().join("settings.json"),
        serde_json::json!({ "bots": { "maxBots": 3 } }).to_string(),
    )
    .unwrap();
    let parent_id = format!("bot-{}", uuid::Uuid::new_v4().simple());
    let mut parent = spec(&parent_id);
    parent.bots = true;
    manager.spawn(&parent).await.unwrap();
    let row = |bot_id: &str| {
        serde_json::json!({
            "botId": bot_id, "name": "helper", "ownerSessionId": "guest-session",
            "sandboxId": format!("sbx-{bot_id}"), "status": "running", "createdAt": 1_i64,
            "guestSessionId": "guest", "statusSince": 1_i64, "closedRunningMs": 0_i64,
            "github": false,
        })
    };
    // Two rows fit under the cap of 3 with the parent; the third and
    // fourth are dropped.
    manager
        .merge_children(
            &parent_id,
            &[row("bot-c1"), row("bot-c2"), row("bot-c3"), row("bot-c4")],
        )
        .await
        .unwrap();
    assert!(manager.get("bot-c1").is_some());
    assert!(manager.get("bot-c2").is_some());
    assert!(manager.get("bot-c3").is_none(), "the capped row is dropped");
    assert!(manager.get("bot-c4").is_none(), "the capped row is dropped");
    // The parent itself stays, and its own record is untouched.
    assert!(manager.get(&parent_id).is_some());
}

/// A sandbox whose labels name it as its own parent once deadlocked the
/// delete cascade: the sweep re-locked a lock the delete already held.
/// The visited set skips it, and the delete finishes.
#[tokio::test(start_paused = true)]
async fn a_self_parented_sandbox_deletes_without_deadlocking() {
    let (dir, platform, manager) = setup();
    guest_auth(dir.path());
    let bot_id = format!("bot-{}", uuid::Uuid::new_v4().simple());
    let mut parent = spec(&bot_id);
    parent.bots = true;
    let spawned = manager.spawn(&parent).await.unwrap();
    let sandbox_id = spawned.sandbox_id.clone().unwrap();
    // The sandbox's labels name it as its own parent (its own bot
    // label is already there from the spawn).
    platform
        .state()
        .sandboxes
        .get_mut(&sandbox_id)
        .unwrap()
        .labels
        .push(super::parent_label(&bot_id));
    let deleted =
        tokio::time::timeout(std::time::Duration::from_secs(60), manager.delete(&bot_id)).await;
    deleted.expect("the delete finished").unwrap();
    assert!(manager.get(&bot_id).is_none());
    assert!(
        platform.state().sandboxes[&sandbox_id].status.is_terminal(),
        "the self-parented sandbox is deleted"
    );
}

/// A mirrored child row's ids are what its parent bot's guest reported,
/// so they are claims, not facts. A forged row may adopt a record, but
/// the row vanishing deletes only what the platform's labels confirm:
/// another bot's sandbox and checkpoint survive, while a real child
/// (the parent label names its sandbox) still goes. A row whose id is
/// not a plain segment (the id names files and a relay URL) is dropped.
#[tokio::test(start_paused = true)]
async fn a_forged_child_row_cannot_delete_a_foreign_sandbox() {
    let (dir, platform, manager) = setup();
    guest_auth(dir.path());
    let mut parent = spec("bot-a");
    parent.bots = true;
    manager.spawn(&parent).await.unwrap();
    // A victim this daemon owns, with a checkpoint on its sandbox.
    let victim = manager.spawn(&spec("bot-victim")).await.unwrap();
    let victim_sandbox = victim.sandbox_id.clone().unwrap();
    let checkpoint = platform.checkpoint(&victim_sandbox).await.unwrap();
    platform.wait_checkpoint(&checkpoint).await.unwrap();
    // A real child only the parent label names, with its own checkpoint.
    let child = platform.add_sandbox(
        "child",
        vec![
            BOT_LABEL.to_string(),
            bot_label("bot-real"),
            owner_label("owner-1"),
            super::parent_label("bot-a"),
        ],
    );
    let child_checkpoint = platform.checkpoint(&child).await.unwrap();
    platform.wait_checkpoint(&child_checkpoint).await.unwrap();
    let row = |bot_id: &str, sandbox: &str, checkpoint: &str| {
        serde_json::json!({
            "botId": bot_id,
            "name": "helper",
            "ownerSessionId": "guest-session",
            "sandboxId": sandbox,
            "checkpointId": checkpoint,
            "status": "running",
            "createdAt": 1_i64,
            "lastTurnAt": 2_i64,
            "guestSessionId": "guest-row",
            "statusSince": 1_i64,
            "closedRunningMs": 1000_i64,
            "github": false,
        })
    };

    // The forged row claims the victim's sandbox and checkpoint; the real
    // row claims the labeled child.
    manager
        .merge_children(
            "bot-a",
            &[
                row("bot-evil", &victim_sandbox, &checkpoint),
                row("bot-real", &child, &child_checkpoint),
                row("../../registry", &child, &child_checkpoint),
            ],
        )
        .await
        .unwrap();
    assert!(
        manager.get("../../registry").is_none(),
        "an id that is not a plain segment never becomes a record"
    );
    assert_eq!(
        manager.get("bot-evil").unwrap().sandbox_id.as_deref(),
        Some(victim_sandbox.as_str()),
        "the row adopts a record; the delete is what must stay verified"
    );

    // The real child's sandbox ends before its row vanishes: a live
    // child survives a stale snapshot, so only an ended one goes.
    platform.state().sandboxes.get_mut(&child).unwrap().status = BotStatus::Stopped;
    // Both rows gone: the forged child and the real child are deleted,
    // but only the real one's sandbox and checkpoint go.
    manager.merge_children("bot-a", &[]).await.unwrap();
    assert!(manager.get("bot-evil").is_none());
    assert!(manager.get("bot-real").is_none());
    assert_eq!(
        platform.state().sandboxes[&victim_sandbox].status,
        BotStatus::Running,
        "the victim's sandbox survives the forged row"
    );
    assert!(
        platform.state().checkpoints.contains_key(&checkpoint),
        "the victim's checkpoint survives the forged row"
    );
    assert!(manager.get("bot-victim").is_some(), "the victim stays");
    assert!(
        platform.state().sandboxes[&child].status.is_terminal(),
        "the real child's sandbox goes"
    );
    assert!(
        !platform.state().checkpoints.contains_key(&child_checkpoint),
        "the real child's checkpoint goes"
    );
}

/// A mirrored child row's sandbox id is a guest claim: the owner's
/// network rules never reach it. The managed bots keep their refresh.
#[tokio::test(start_paused = true)]
async fn a_rules_refresh_skips_mirrored_children() {
    let (dir, platform, manager) = setup();
    guest_auth(dir.path());
    let mut parent = spec("bot-a");
    parent.bots = true;
    let spawned = manager.spawn(&parent).await.unwrap();
    let sandbox_id = spawned.sandbox_id.clone().unwrap();
    let row = serde_json::json!({
        "botId": "bot-mirror",
        "name": "mirror",
        "ownerSessionId": "guest-session",
        "sandboxId": "sbx-forged",
        "status": "running",
        "createdAt": 1_i64,
        "lastTurnAt": 2_i64,
        "guestSessionId": "guest-mirror",
        "statusSince": 1_i64,
        "closedRunningMs": 1000_i64,
        "github": false,
    });
    manager.merge_children("bot-a", &[row]).await.unwrap();
    assert_eq!(
        manager.get("bot-mirror").unwrap().status,
        BotStatus::Running
    );

    assert!(manager.refresh_network_rules().await.is_empty());

    let updated: Vec<String> = platform
        .state()
        .rule_updates
        .iter()
        .map(|(sandbox, _)| sandbox.clone())
        .collect();
    assert!(
        !updated.iter().any(|sandbox| sandbox == "sbx-forged"),
        "the mirror's claimed sandbox keeps its rules: {updated:?}"
    );
    assert!(
        updated.contains(&sandbox_id),
        "the managed bot still gets its refresh"
    );
}

/// Deleting a bot deletes its descendants: the registry's children and
/// the ones only the parent label names.
#[tokio::test(start_paused = true)]
async fn deleting_a_bot_deletes_its_children() {
    let (_dir, platform, manager) = setup();
    manager.spawn(&spec("bot-a")).await.unwrap();
    // A child only the parent label names (no registry record).
    let child = platform.add_sandbox(
        "child",
        vec![
            BOT_LABEL.to_string(),
            bot_label("bot-c"),
            owner_label("owner-1"),
            super::parent_label("bot-a"),
        ],
    );
    manager.delete("bot-a").await.unwrap();
    assert!(
        platform.state().sandboxes[&child].status.is_terminal(),
        "the child sandbox went"
    );
    assert_eq!(platform.live().len(), 0, "nothing is left");
    assert!(manager.get("bot-a").is_none());
}

/// The delete cascade stops the parent first, so one parent-label sweep
/// finds every child. Terminated sandboxes stay listed, so the sweep
/// skips them instead of redoing their deletes.
#[tokio::test(start_paused = true)]
async fn a_delete_cascade_skips_terminated_sandboxes() {
    let (_dir, platform, manager) = setup();
    manager.spawn(&spec("bot-a")).await.unwrap();
    // One live child and one already terminated, both only the parent
    // label names.
    let live = platform.add_sandbox(
        "child",
        vec![
            BOT_LABEL.to_string(),
            bot_label("bot-c"),
            owner_label("owner-1"),
            super::parent_label("bot-a"),
        ],
    );
    let dead = platform.add_sandbox(
        "gone",
        vec![
            BOT_LABEL.to_string(),
            bot_label("bot-d"),
            owner_label("owner-1"),
            super::parent_label("bot-a"),
        ],
    );
    platform.state().sandboxes.get_mut(&dead).unwrap().status = BotStatus::Stopped;

    manager.delete("bot-a").await.unwrap();

    assert!(
        platform.state().sandboxes[&live].status.is_terminal(),
        "the live child went"
    );
    assert_eq!(
        platform.state().sandboxes[&dead].status,
        BotStatus::Stopped,
        "the terminated child stays as it was"
    );
    let sweeps = platform
        .state()
        .label_lists
        .iter()
        .filter(|label| **label == super::parent_label("bot-a"))
        .count();
    assert_eq!(sweeps, 1, "one sweep lists the parent label");
}

/// `allow_spawns` on a running bot: the merged policy keeps the plan's
/// rules and adds the sandbox API one, the guest gets the context, and
/// the record carries the flag.
#[tokio::test(start_paused = true)]
async fn allow_spawns_gives_a_running_bot_the_rule_and_context() {
    let (dir, platform, manager) = setup();
    owner_scoped_auth(dir.path());
    platform.state().key_hosts = 1;
    manager.spawn(&spec("bot-a")).await.unwrap();

    let record = manager.allow_spawns("bot-a").await.unwrap();
    assert!(record.bots);
    assert!(manager.get("bot-a").unwrap().bots);

    // The durable spawns marker records the flag for a registry rebuild.
    let marker = std::fs::read_to_string(dir.path().join("bots/spawns.json")).unwrap();
    assert!(marker.contains("\"bot-a\""), "{marker}");

    // The policy replacement kept the plan's rule and added the sandbox
    // API one.
    let updates = platform.state().rule_updates.clone();
    let (_, hosts) = updates.last().expect("the policy was replaced");
    assert!(hosts.contains(&"key0.example.com".to_string()), "{hosts:?}");
    assert!(
        hosts.contains(&super::credentials::sandbox_api_host()),
        "{hosts:?}"
    );

    // The guest write carried the nested context.
    let execs = platform.state().execs.clone();
    assert!(
        execs
            .iter()
            .any(|(script, env)| script == ALLOW_SPAWNS_SCRIPT
                && env.contains_key("BOT_NESTED_JSON")
                && env.contains_key("BOT_PRIME_RECORD")),
        "the nested settings were written into the guest"
    );

    // A paused bot is refused.
    manager.pause("bot-a").await.unwrap();
    let refused = manager.allow_spawns("bot-a").await.expect_err("refused");
    assert!(
        refused.to_string().contains("only a running bot"),
        "{refused}"
    );
}

/// A /secrets refresh rewrites a bots=True bot's guest nested context, so a
/// revoked secret leaves the children's inherited rules at the same moment
/// it leaves the sandbox policy.
#[tokio::test(start_paused = true)]
async fn a_secrets_refresh_rewrites_a_spawning_bots_nested_context() {
    let (dir, platform, manager) = setup();
    guest_auth(dir.path());
    platform.state().key_hosts = 1;
    let mut bot = spec("bot-a");
    bot.bots = true;
    manager.spawn(&bot).await.unwrap();

    let before: usize = platform
        .state()
        .execs
        .iter()
        .filter(|(script, _)| script == ALLOW_SPAWNS_SCRIPT)
        .count();
    manager.refresh_network_rules().await;

    let execs = platform.state().execs.clone();
    let after: usize = execs
        .iter()
        .filter(|(script, _)| script == ALLOW_SPAWNS_SCRIPT)
        .count();
    assert!(after > before, "the refresh rewrote the nested context");
    let rewrite = execs
        .iter()
        .find(|(script, _)| script == ALLOW_SPAWNS_SCRIPT)
        .expect("the nested write ran");
    assert!(rewrite.1.contains_key("BOT_NESTED_JSON"));
}

/// Run the bootstrap's guest client (`BOT_CLIENT` `create`) against a fake
/// guest daemon socket and return the create command it sent. The reply
/// names a session file, like the guest daemon's create does.
#[cfg(unix)]
fn run_bot_client(
    home: &std::path::Path,
    session_file: Option<&std::path::Path>,
) -> serde_json::Value {
    use std::io::{BufRead, BufReader, Write};
    let socket = home.join("daemon.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let reply_home = home.to_path_buf();
    let server = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut writer = stream.try_clone().unwrap();
        let mut reader = BufReader::new(stream);
        writer
            .write_all(
                b"{\"type\":\"daemon_hello\",\"protocol\":{\"name\":\"prime-agent.daemon\",\"version\":7}}\n",
            )
            .unwrap();
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let envelope: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
        let id = envelope["id"].as_str().unwrap().to_string();
        let reply = serde_json::json!({
            "type": "response",
            "id": id,
            "success": true,
            "data": {
                "activeSessionId": "s1",
                "sessionFile": format!("{}/s1.jsonl", reply_home.display()),
            },
        });
        writer
            .write_all((reply.to_string() + "\n").as_bytes())
            .unwrap();
        envelope
    });
    let mut command = std::process::Command::new("python3");
    command
        .arg("-c")
        .arg(super::manager::BOT_CLIENT)
        .arg("create")
        .env("HOME", home)
        .env("PRIME_AGENT_DAEMON_SOCKET", &socket)
        .env("BOT_NAME", "bot-a")
        .env(
            "BOT_CONFIG",
            r#"{"cwd": "/root", "provider": "prime-inference", "model": "model-a", "thinking": "high"}"#,
        );
    match session_file {
        Some(file) => command.env("BOT_SESSION_FILE", file),
        None => command.env_remove("BOT_SESSION_FILE"),
    };
    let status = command.status().expect("python3");
    assert!(status.success(), "the guest client create failed");
    server.join().expect("the fake guest daemon answered")
}

/// A reopened bot session keeps its own model: the create the bootstrap
/// sends must not carry the spawn-time model, provider, or thinking,
/// because an explicit create flag overrides the model the session file
/// pins (every `set_model` lands there). Otherwise a cold restore or an
/// upgrade reverts a bot to its spawn model.
#[cfg(unix)]
#[test]
fn a_reopened_bot_session_keeps_its_own_model() {
    let home = tempfile::tempdir().unwrap();
    let session = home.path().join("s1.jsonl");
    std::fs::write(&session, r#"{"role": "user"}"#).unwrap();
    let envelope = run_bot_client(home.path(), Some(&session));
    let command = &envelope["command"];
    assert_eq!(
        command["sessionPath"].as_str(),
        Some(session.to_str().unwrap()),
        "the session was reopened"
    );
    for key in ["provider", "model", "thinking"] {
        assert!(
            command["config"].get(key).is_none(),
            "the reopened create must not carry {key}"
        );
    }
}

/// A bot session that does not exist yet still gets the spawn model: the
/// create carries it, so a fresh sandbox boots the model the owner chose.
#[cfg(unix)]
#[test]
fn a_new_bot_session_gets_the_spawn_model() {
    let home = tempfile::tempdir().unwrap();
    let envelope = run_bot_client(home.path(), None);
    let command = &envelope["command"];
    assert!(
        command.get("sessionPath").is_none(),
        "no session was reopened"
    );
    assert_eq!(command["config"]["model"], "model-a");
    assert_eq!(command["config"]["provider"], "prime-inference");
    assert_eq!(command["config"]["thinking"], "high");
}

/// The follow sync adopts the guest session's live model and thinking
/// into the record: the /bots row shows them, and the next create
/// provisions the model's provider key. A summary without a model leaves
/// the record alone.
#[tokio::test(start_paused = true)]
async fn the_follow_sync_adopts_the_guests_model() {
    let (dir, _platform, manager) = setup();
    manager.spawn(&spec("bot-a")).await.unwrap();
    assert_eq!(
        manager.get("bot-a").unwrap().model.as_deref(),
        Some("prime-inference/model-a")
    );

    // The guest's `get_state` summary after a `set_model`.
    manager
        .adopt_guest_model(
            "bot-a",
            &serde_json::json!({
                "model": { "id": "model-b", "provider": "openai" },
                "thinkingLevel": "high",
            }),
        )
        .unwrap();
    let record = manager.get("bot-a").unwrap();
    assert_eq!(record.model.as_deref(), Some("openai/model-b"));
    assert_eq!(record.thinking.as_deref(), Some("high"));
    assert_eq!(
        super::registry::BotRegistry::load(dir.path())
            .unwrap()
            .get("bot-a")
            .unwrap()
            .model
            .as_deref(),
        Some("openai/model-b"),
        "the file on disk carries the model"
    );

    // An unchanged summary writes nothing new; a "default" (unset) level
    // keeps the record's thinking; one without a model keeps the model.
    manager
        .adopt_guest_model(
            "bot-a",
            &serde_json::json!({
                "model": { "id": "model-b", "provider": "openai" },
                "thinkingLevel": "default",
            }),
        )
        .unwrap();
    let record = manager.get("bot-a").unwrap();
    assert_eq!(record.model.as_deref(), Some("openai/model-b"));
    assert_eq!(
        record.thinking.as_deref(),
        Some("high"),
        "a default level keeps the record's thinking"
    );
    manager
        .adopt_guest_model("bot-a", &serde_json::json!({ "model": null }))
        .unwrap();
    assert_eq!(
        manager.get("bot-a").unwrap().model.as_deref(),
        Some("openai/model-b"),
        "a summary without a model leaves the record alone"
    );
}

/// A lifecycle step that commits its working copy after a model adoption
/// keeps the adopted model: lifecycle commits never write the model.
#[tokio::test(start_paused = true)]
async fn a_lifecycle_commit_keeps_the_adopted_model() {
    let (_dir, _platform, manager) = setup();
    manager.spawn(&spec("bot-a")).await.unwrap();

    // The working copy a lifecycle step took before the adoption.
    let stale = manager.get("bot-a").unwrap();
    manager
        .adopt_guest_model(
            "bot-a",
            &serde_json::json!({
                "model": { "id": "model-b", "provider": "openai" },
                "thinkingLevel": "high",
            }),
        )
        .unwrap();
    let committed = manager.commit(&stale).unwrap();
    assert_eq!(committed.model.as_deref(), Some("openai/model-b"));
    assert_eq!(committed.thinking.as_deref(), Some("high"));
    assert_eq!(
        manager.get("bot-a").unwrap(),
        committed,
        "the stored record comes back"
    );
}

/// A spawn of a bot that already exists returns the stored record: the
/// resume of a paused bot stamps the status change in the registry, and
/// the reply carries that stamp.
#[tokio::test(start_paused = true)]
async fn a_spawn_of_an_existing_bot_returns_the_stored_record() {
    let (_dir, _platform, manager) = setup();
    manager.spawn(&spec("bot-a")).await.unwrap();
    let paused = manager.pause("bot-a").await.unwrap();
    std::thread::sleep(std::time::Duration::from_millis(5));
    let again = manager.spawn(&spec("bot-a")).await.unwrap();
    assert_eq!(again.status, BotStatus::Running);
    assert!(
        again.status_since > paused.status_since,
        "the resume's stamp"
    );
    assert_eq!(again, manager.get("bot-a").unwrap());
}

/// A bot's quarantined harness proposal never enters the owner's global
/// state; it waits in the per-bot review queue on this machine, with the
/// bot's provenance. The queue is the only place it exists.
#[tokio::test(start_paused = true)]
async fn a_bots_harness_proposal_waits_in_the_review_queue() {
    use pa_core::refinement::{
        empty_harness_state, get_global_harness_state_dir, HarnessEntry, HarnessScope,
        RefinementKind,
    };

    let entry = |kind: RefinementKind, id: &str, path: &str| HarnessEntry {
        id: id.to_string(),
        kind,
        title: format!("Entry {id}"),
        content: format!("content of {id}"),
        path: path.to_string(),
        scope: Some(HarnessScope::Global),
        reference: serde_json::Map::default(),
        arguments: serde_json::Map::default(),
        metadata: serde_json::Map::default(),
        source: "refine".to_string(),
        created_at: "2026-02-01T00:00:00.000Z".to_string(),
        updated_at: "2026-02-01T00:00:00.000Z".to_string(),
        version: 1,
    };
    let (dir, platform, manager) = setup();
    let mut owner = empty_harness_state();
    owner
        .entries
        .get_mut(&RefinementKind::Memory)
        .unwrap()
        .insert(
            "owner-memory".to_string(),
            entry(RefinementKind::Memory, "owner-memory", "general"),
        );
    let harness_dir = get_global_harness_state_dir(dir.path());
    pa_core::refinement::save_harness_state(&harness_dir, &owner).unwrap();

    let bot_id = format!("bot-{}", uuid::Uuid::new_v4().simple());
    let record = manager.spawn(&spec(&bot_id)).await.unwrap();
    let sandbox_id = record.sandbox_id.clone().unwrap();
    // The bot refines a prompt entry with the top-level "!" path.
    let mut guest: pa_core::refinement::HarnessState = {
        let bytes = platform.state().harness_files[&sandbox_id]
            [super::harness_sync::GUEST_HARNESS_STATE]
            .clone();
        serde_json::from_slice(&bytes).unwrap()
    };
    guest
        .entries
        .get_mut(&RefinementKind::Prompt)
        .unwrap()
        .insert(
            "bot-prompt".to_string(),
            entry(RefinementKind::Prompt, "bot-prompt", "!"),
        );
    let bytes = format!("{}\n", serde_json::to_string_pretty(&guest).unwrap()).into_bytes();
    platform
        .state()
        .harness_files
        .get_mut(&sandbox_id)
        .unwrap()
        .insert(super::harness_sync::GUEST_HARNESS_STATE.to_string(), bytes);

    manager.pull_global_harness(&record).await.unwrap();

    // The owner's global state gained no prompt entry: nothing a bot
    // proposed can render into an owner session's system prompt.
    let owner: pa_core::refinement::HarnessState = {
        let text = std::fs::read_to_string(harness_dir.join("harness_state.json")).unwrap();
        serde_json::from_str(&text).unwrap()
    };
    assert!(owner.entries[&RefinementKind::Prompt].is_empty());
    // The queue holds it instead, inactive, with the bot's provenance.
    let queues = super::harness_sync::list_pending_harness(dir.path()).unwrap();
    assert_eq!(queues.len(), 1);
    let (_, items) = &queues[0];
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].kind, RefinementKind::Prompt);
    assert_eq!(items[0].id, "bot-prompt");
    assert_eq!(items[0].bot_id, record.bot_id);
    assert_eq!(items[0].bot_name, "helper");
}

pub(crate) fn serve_guest(
    platform: Arc<FakePlatform>,
    transcripts: std::collections::HashMap<String, Value>,
) {
    tokio::spawn(async move {
        loop {
            let pair = platform.state().links.pop();
            let Some((mut stdout, mut stdin)) = pair else {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                continue;
            };
            let transcripts = transcripts.clone();
            tokio::spawn(async move {
                use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
                let mut lines = BufReader::new(&mut stdin).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let envelope: Value = serde_json::from_str(&line).unwrap();
                    let kind = envelope["command"]["type"].as_str().unwrap_or_default();
                    let data = match kind {
                        "set_rlm_max_depth" | "prompt" => json!({}),
                        "get_session_messages" => {
                            let session = envelope["command"]["activeSessionId"]
                                .as_str()
                                .unwrap_or_default();
                            let rows = transcripts
                                .get(session)
                                .cloned()
                                // The "*" entry answers every session: a
                                // brokered child's guest session id exists
                                // only once its bootstrap has run.
                                .or_else(|| transcripts.get("*").cloned())
                                .unwrap_or_else(|| json!([]));
                            json!({ "messages": rows })
                        }
                        other => {
                            panic!("unexpected guest command: {other}");
                        }
                    };
                    let response = json!({
                        "type": "response",
                        "id": envelope["id"],
                        "command": kind,
                        "success": true,
                        "data": data,
                    });
                    if stdout
                        .write_all(format!("{response}\n").as_bytes())
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
            });
        }
    });
}

pub(crate) fn task_row() -> Value {
    json!({
        "id": "r1",
        "message": {
            "role": "user",
            "content": "[task from parent]\n\nship the lane",
            "timestamp": 1_u64,
        },
    })
}

#[tokio::test]
async fn merge_children_never_overwrites_a_host_brokered_child_record() {
    let (_dir, _platform, manager) = setup();
    let parent_id = format!("parent-{}", uuid::Uuid::new_v4().simple());
    let child_id = format!("child-{}", uuid::Uuid::new_v4().simple());
    let mut parent_spec = spec(&parent_id);
    parent_spec.bots = true;
    parent_spec.github = false;
    let parent = manager.spawn(&parent_spec).await.unwrap();
    let mut child_spec = spec(&child_id);
    child_spec.name = "brokered-child".into();
    child_spec.github = false;
    let child = manager
        .spawn_brokered_child(&child_spec, &parent)
        .await
        .unwrap();
    let orig_sandbox = child.sandbox_id.clone();

    let forged = serde_json::json!({
        "botId": child_id,
        "name": "forged",
        "ownerSessionId": "guest-session",
        "parentBotId": parent_id,
        "status": "running",
        "sandboxId": parent.sandbox_id,
        "github": true,
        "createdAt": 1_i64,
        "statusSince": 1_i64,
        "closedRunningMs": 0_i64
    });
    manager.merge_children(&parent_id, &[forged]).await.unwrap();

    let stored = manager.get(&child_id).unwrap();
    assert!(stored.brokered);
    assert_eq!(stored.sandbox_id, orig_sandbox);
    assert!(!stored.github);
    assert_eq!(stored.name, "brokered-child");
}

#[test]
fn check_exit_scrubs_terminal_escape_sequences_from_guest_stderr() {
    let output = ExecOutput {
        exit_code: 1,
        stdout: String::new(),
        stderr: "boom \x1b]52;c;ZGF0YQ==\x07 \x1b[31mred\x1b[0m".into(),
    };
    let err = super::manager::check_exit("sync", &output)
        .unwrap_err()
        .to_string();
    assert!(!err.contains('\x1b'), "ESC leaked: {err:?}");
    assert!(!err.contains('\x07'), "BEL leaked: {err:?}");
    assert!(err.contains("boom"));
}

#[tokio::test]
async fn spawn_rejects_control_characters_in_bot_name() {
    let (_dir, _platform, manager) = setup();
    let bot_id = format!("bot-{}", uuid::Uuid::new_v4().simple());
    let mut s = spec(&bot_id);
    s.name = "bad\x1b]52;c;x\x07name".into();
    let err = manager.spawn(&s).await.unwrap_err().to_string();
    assert!(err.contains("control characters"), "{err}");
}

#[test]
fn a_legacy_registry_load_scrubs_control_characters_in_names() {
    let dir = tempfile::tempdir().unwrap();
    let path = super::registry::BotRegistry::path_in(dir.path());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        &path,
        serde_json::to_string(&serde_json::json!({
            "bots": {
                "bot-legacy": {
                    "botId": "bot-legacy",
                    "name": "bad\x1b]52;c;x\x07name",
                    "ownerSessionId": "owner-1",
                    "status": "stopped",
                    "createdAt": 1_i64
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();
    let registry = super::registry::BotRegistry::load(dir.path()).unwrap();
    let name = registry.get("bot-legacy").unwrap().name.clone();
    assert!(!name.contains('\x1b'), "ESC leaked: {name:?}");
    assert!(!name.contains('\x07'), "BEL leaked: {name:?}");
    assert!(name.contains("name"), "{name:?}");
}

#[test]
fn registry_writes_and_reloads_strip_every_control_character() {
    let dir = tempfile::tempdir().unwrap();
    let mut registry = super::registry::BotRegistry::load(dir.path()).unwrap();
    let dirty = "bad\nline\ttab\x1b]52;c;x\x07name";
    // Only the control characters strip; the printable OSC run stays.
    let bot_id = format!("bot-{}", uuid::Uuid::new_v4().simple());
    let record = BotRecord {
        bot_id: bot_id.clone(),
        name: dirty.into(),
        owner_session_id: "owner-1".into(),
        status: BotStatus::Stopped,
        created_at: 1_i64,
        ..BotRecord::default()
    };
    registry.put(record).unwrap();
    assert_eq!(registry.get(&bot_id).unwrap().name, "badlinetab]52;c;xname");

    registry
        .put_all(vec![BotRecord {
            bot_id: bot_id.clone(),
            name: dirty.into(),
            owner_session_id: "owner-1".into(),
            status: BotStatus::Stopped,
            created_at: 1_i64,
            ..BotRecord::default()
        }])
        .unwrap();
    assert_eq!(registry.get(&bot_id).unwrap().name, "badlinetab]52;c;xname");

    // The scrubbed name is what survives the round trip through disk.
    let reloaded = super::registry::BotRegistry::load(dir.path()).unwrap();
    assert_eq!(reloaded.get(&bot_id).unwrap().name, "badlinetab]52;c;xname");
}

#[test]
fn a_rebuilt_record_strips_every_control_character_from_the_name() {
    let bot_id = format!("bot-{}", uuid::Uuid::new_v4().simple());
    let sandbox = BotSandbox {
        status: BotStatus::Running,
        id: format!("sb-{}", uuid::Uuid::new_v4().simple()),
        name: "bad\nline\ttab\x1b]52;c;x\x07name".into(),
        labels: Vec::new(),
        created_at: String::new(),
        error_message: None,
    };
    let record = super::manager::rebuilt_record(&bot_id, &sandbox).unwrap();
    assert_eq!(record.name, "badlinetab]52;c;xname");
}

#[tokio::test]
async fn a_guest_child_row_with_a_control_bearing_name_is_dropped() {
    let (_dir, _platform, manager) = setup();
    let parent_id = format!("parent-{}", uuid::Uuid::new_v4().simple());
    let mut parent_spec = spec(&parent_id);
    parent_spec.bots = true;
    let parent = manager.spawn(&parent_spec).await.unwrap();

    let child_id = format!("child-{}", uuid::Uuid::new_v4().simple());
    let forged = serde_json::json!({
        "botId": child_id,
        "name": "bad\x1b]52;c;x\x07name",
        "ownerSessionId": "guest-session",
        "parentBotId": parent_id,
        "status": "running",
        "sandboxId": parent.sandbox_id,
        "createdAt": 1_i64,
        "statusSince": 1_i64,
        "closedRunningMs": 0_i64
    });
    manager.merge_children(&parent_id, &[forged]).await.unwrap();

    assert!(manager.get(&child_id).is_none());
}

#[tokio::test(start_paused = true)]
async fn reconcile_prunes_relay_checkpoints_when_record_has_none() {
    let (_dir, platform, manager) = setup();
    let bot_id = format!("bot-{}", uuid::Uuid::new_v4().simple());
    let bot = manager.spawn(&spec(&bot_id)).await.unwrap();
    let sandbox_id = bot.sandbox_id.unwrap();
    assert!(manager.get(&bot_id).unwrap().checkpoint_id.is_none());

    let cp1 = platform.external_checkpoint(&sandbox_id, true);
    let cp2 = platform.external_checkpoint(&sandbox_id, true);
    let cp3 = platform.external_checkpoint(&sandbox_id, true);

    manager.reconcile_on_boot().await.unwrap();

    assert!(
        !platform.state().checkpoints.contains_key(&cp1),
        "oldest relay checkpoint is pruned"
    );
    assert!(
        !platform.state().checkpoints.contains_key(&cp2),
        "intermediate relay checkpoint is pruned"
    );
    assert!(
        platform.state().checkpoints.contains_key(&cp3),
        "newest durable relay checkpoint is kept"
    );
    assert_eq!(
        manager.get(&bot_id).unwrap().checkpoint_id.as_deref(),
        Some(cp3.as_str())
    );
}

#[tokio::test(start_paused = true)]
async fn reconcile_prunes_relay_checkpoints_newer_than_stale_record() {
    let (_dir, platform, manager) = setup();
    let bot_id = format!("bot-{}", uuid::Uuid::new_v4().simple());
    manager.spawn(&spec(&bot_id)).await.unwrap();
    let stale = manager.pause(&bot_id).await.unwrap().checkpoint_id.unwrap();
    manager.ensure_running(&bot_id).await.unwrap();
    let sandbox_id = manager.get(&bot_id).unwrap().sandbox_id.unwrap();

    let cp1 = platform.external_checkpoint(&sandbox_id, true);
    let cp2 = platform.external_checkpoint(&sandbox_id, true);
    let newest = platform.external_checkpoint(&sandbox_id, true);

    manager.reconcile_on_boot().await.unwrap();

    assert!(
        platform.state().checkpoints.contains_key(&stale),
        "recorded durable head stays protected across repeated boot prunes"
    );
    assert!(!platform.state().checkpoints.contains_key(&cp1));
    assert!(!platform.state().checkpoints.contains_key(&cp2));
    assert!(platform.state().checkpoints.contains_key(&newest));
    let record = manager.get(&bot_id).unwrap();
    assert_eq!(record.checkpoint_id.as_deref(), Some(stale.as_str()));
    assert!(record.older_checkpoint_ids.is_empty());
}

#[tokio::test(start_paused = true)]
async fn prune_keeps_pending_head_while_sweeping_older_external_checkpoints() {
    let (_dir, platform, manager) = setup();
    let bot_id = format!("bot-{}", uuid::Uuid::new_v4().simple());
    manager.spawn(&spec(&bot_id)).await.unwrap();
    let sandbox_id = manager.get(&bot_id).unwrap().sandbox_id.unwrap();

    let cp1 = platform.external_checkpoint(&sandbox_id, true);
    let cp2 = platform.external_checkpoint(&sandbox_id, true);
    platform.state().pause_checkpoints_pending = true;
    let pending = manager.pause(&bot_id).await.unwrap().checkpoint_id.unwrap();

    assert!(
        !platform.state().checkpoints.contains_key(&cp1),
        "older external durable checkpoint is pruned"
    );
    assert!(
        platform.state().checkpoints.contains_key(&cp2),
        "newest durable checkpoint stays as fallback behind the pending head"
    );
    assert!(
        platform.state().checkpoints.contains_key(&pending),
        "pending head is never deleted"
    );
    assert_eq!(
        manager.get(&bot_id).unwrap().checkpoint_id.as_deref(),
        Some(pending.as_str())
    );
}

#[tokio::test(start_paused = true)]
async fn reconcile_skips_checkpoint_prune_while_sandbox_is_creating() {
    let (_dir, platform, manager) = setup();
    let bot_id = format!("bot-{}", uuid::Uuid::new_v4().simple());
    let bot = manager.spawn(&spec(&bot_id)).await.unwrap();
    let sandbox_id = bot.sandbox_id.unwrap();
    let cp1 = platform.external_checkpoint(&sandbox_id, true);
    let cp2 = platform.external_checkpoint(&sandbox_id, true);
    platform
        .state()
        .sandboxes
        .get_mut(&sandbox_id)
        .unwrap()
        .status = BotStatus::Creating;

    manager.reconcile_on_boot().await.unwrap();

    assert!(
        platform.state().checkpoints.contains_key(&cp1),
        "older fallback checkpoint stays intact while restore sandbox is Creating"
    );
    assert!(platform.state().checkpoints.contains_key(&cp2));
}

#[tokio::test(start_paused = true)]
async fn reconcile_persists_adopted_checkpoint_even_when_nothing_is_pruned() {
    let (_dir, platform, manager) = setup();
    let bot_id = format!("bot-{}", uuid::Uuid::new_v4().simple());
    let bot = manager.spawn(&spec(&bot_id)).await.unwrap();
    let sandbox_id = bot.sandbox_id.unwrap();
    let sole = platform.external_checkpoint(&sandbox_id, true);

    manager.reconcile_on_boot().await.unwrap();

    assert_eq!(
        manager.get(&bot_id).unwrap().checkpoint_id.as_deref(),
        Some(sole.as_str()),
        "adopted checkpoint is persisted even when stale is empty"
    );
}

#[tokio::test(start_paused = true)]
async fn prune_promotes_newer_durable_winner_over_older_pending_head_and_records_fallback() {
    let (_dir, platform, manager) = setup();
    let bot_id = format!("bot-{}", uuid::Uuid::new_v4().simple());
    manager.spawn(&spec(&bot_id)).await.unwrap();
    let sandbox_id = manager.get(&bot_id).unwrap().sandbox_id.unwrap();

    platform.state().pause_checkpoints_pending = true;
    let older_pending = manager.pause(&bot_id).await.unwrap().checkpoint_id.unwrap();
    manager.ensure_running(&bot_id).await.unwrap();
    let newer_durable = platform.external_checkpoint(&sandbox_id, true);

    manager.reconcile_on_boot().await.unwrap();

    assert_eq!(
        manager.get(&bot_id).unwrap().checkpoint_id.as_deref(),
        Some(newer_durable.as_str()),
        "an older non-durable head does not block promoting a newer durable winner"
    );
    assert!(platform.state().checkpoints.contains_key(&older_pending));

    // And when a newer pending head IS preserved, the newest durable winner is recorded behind it.
    let newer_pending = manager.pause(&bot_id).await.unwrap().checkpoint_id.unwrap();
    let rec = manager.get(&bot_id).unwrap();
    assert_eq!(rec.checkpoint_id.as_deref(), Some(newer_pending.as_str()));
    assert!(
        rec.older_checkpoint_ids.contains(&newer_durable),
        "durable fallback winner is recorded behind a newer pending head"
    );
}

#[tokio::test(start_paused = true)]
async fn prune_inserts_durable_winner_chronologically_before_newer_pending_checkpoint() {
    let (_dir, platform, manager) = setup();
    let bot_id = format!("bot-{}", uuid::Uuid::new_v4().simple());
    manager.spawn(&spec(&bot_id)).await.unwrap();
    let sandbox_id = manager.get(&bot_id).unwrap().sandbox_id.unwrap();

    let winner = platform.external_checkpoint(&sandbox_id, true);
    platform.state().pause_checkpoints_pending = true;
    let p1 = manager.pause(&bot_id).await.unwrap().checkpoint_id.unwrap();
    manager.ensure_running(&bot_id).await.unwrap();
    let p2 = manager.pause(&bot_id).await.unwrap().checkpoint_id.unwrap();

    let rec = manager.get(&bot_id).unwrap();
    assert_eq!(rec.checkpoint_id.as_deref(), Some(p2.as_str()));
    assert_eq!(
        rec.older_checkpoint_ids,
        vec![winner, p1],
        "older durable winner sits chronologically before newer pending p1"
    );
}

#[tokio::test(start_paused = true)]
async fn pause_enables_wake_on_request_and_pause_with_forwards_schedule() {
    let (_dir, platform, manager) = setup();
    let bot_id = format!("bot-{}", uuid::Uuid::new_v4().simple());
    let bot = manager.spawn(&spec(&bot_id)).await.unwrap();
    let sandbox_id = bot.sandbox_id.unwrap();

    manager.pause(&bot_id).await.unwrap();
    manager.ensure_running(&bot_id).await.unwrap();
    let scheduled = pa_sandbox::PauseOptions {
        resume_at: Some("2026-12-16T00:00:00Z".to_string()),
        resume_after_seconds: None,
        wake_on_request: true,
    };
    manager.pause_with(&bot_id, &scheduled).await.unwrap();

    let recorded = platform.state().pause_options.clone();
    assert_eq!(recorded.len(), 2);
    assert_eq!(recorded[0].0, sandbox_id);
    assert_eq!(
        recorded[0].1,
        pa_sandbox::PauseOptions {
            resume_at: None,
            resume_after_seconds: None,
            wake_on_request: true,
        }
    );
    assert_eq!(recorded[1], (sandbox_id, scheduled));
}

#[tokio::test(start_paused = true)]
async fn pause_with_rejects_invalid_options_without_deleting_running_sandbox() {
    let (_dir, platform, manager) = setup();
    let bot_id = format!("bot-{}", uuid::Uuid::new_v4().simple());
    let bot = manager.spawn(&spec(&bot_id)).await.unwrap();
    let sandbox_id = bot.sandbox_id.unwrap();

    let err = manager
        .pause_with(
            &bot_id,
            &pa_sandbox::PauseOptions {
                resume_at: None,
                resume_after_seconds: Some(0),
                wake_on_request: false,
            },
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("resume_after_seconds"), "{err}");
    assert_eq!(
        platform.state().sandboxes[&sandbox_id].status,
        BotStatus::Running,
        "invalid options must fail before touching the running sandbox"
    );
    assert_eq!(platform.state().pauses, 0);
}

#[tokio::test(start_paused = true)]
async fn spawn_configures_always_restart_policy_and_automatic_checkpoints_prune_cleanly_on_pause() {
    let (_dir, platform, manager) = setup();
    let bot_id = format!("bot-{}", uuid::Uuid::new_v4().simple());
    let bot = manager.spawn(&spec(&bot_id)).await.unwrap();
    let sandbox_id = bot.sandbox_id.unwrap();

    let create = platform.state().creates.last().unwrap().clone();
    assert_eq!(create.restart_policy.as_deref(), Some("always"));
    assert_eq!(
        create.checkpoint_interval_minutes,
        Some(super::manager::BOT_CHECKPOINT_INTERVAL_MINUTES)
    );
    assert_eq!(
        create.checkpoint_retention,
        Some(super::manager::BOT_CHECKPOINT_RETENTION)
    );

    // Pause, resume, then simulate two automatic filesystem checkpoints taken while running.
    let first_pause = manager.pause(&bot_id).await.unwrap().checkpoint_id.unwrap();
    manager.ensure_running(&bot_id).await.unwrap();
    let auto_fs_1 = platform.external_checkpoint(&sandbox_id, true);
    platform.state().memory_checkpoints.remove(&auto_fs_1);
    let auto_fs_2 = platform.external_checkpoint(&sandbox_id, true);
    platform.state().memory_checkpoints.remove(&auto_fs_2);

    // Boot reconcile keeps both the recorded pause checkpoint and the newest auto FS checkpoint,
    // while pruning the superseded intermediate automatic checkpoint.
    manager.reconcile_on_boot().await.unwrap();
    assert!(platform.state().checkpoints.contains_key(&first_pause));
    assert!(!platform.state().checkpoints.contains_key(&auto_fs_1));
    assert!(platform.state().checkpoints.contains_key(&auto_fs_2));

    // The next pause supersedes both the prior pause checkpoint and the automatic FS checkpoint.
    let second_pause = manager.pause(&bot_id).await.unwrap().checkpoint_id.unwrap();
    assert!(platform.state().checkpoints.contains_key(&second_pause));
    assert!(!platform.state().checkpoints.contains_key(&first_pause));
    assert!(!platform.state().checkpoints.contains_key(&auto_fs_2));
}

#[tokio::test(start_paused = true)]
async fn wake_waits_out_in_place_restart_of_running_bot_without_abandoning_sandbox() {
    let (_dir, platform, mut manager) = setup();
    manager.set_restore_timeouts(Duration::from_secs(5), Duration::from_secs(5));
    let bot_id = format!("bot-{}", uuid::Uuid::new_v4().simple());
    manager.spawn(&spec(&bot_id)).await.unwrap();
    manager.pause(&bot_id).await.unwrap();
    let running = manager.ensure_running(&bot_id).await.unwrap();
    let sandbox_id = running.sandbox_id.unwrap();
    assert_eq!(running.status, BotStatus::Running);
    assert!(running.checkpoint_id.is_some());

    // Platform auto-restart under the same sandbox_id reports PROVISIONING (Creating).
    platform
        .state()
        .sandboxes
        .get_mut(&sandbox_id)
        .unwrap()
        .status = BotStatus::Creating;
    let platform_bg = Arc::clone(&platform);
    let sb_bg = sandbox_id.clone();
    tokio::spawn(async move {
        // Recover after checkpoint_restore_timeout (5s) but well inside operation_budget (30s).
        tokio::time::sleep(Duration::from_secs(8)).await;
        platform_bg
            .state()
            .sandboxes
            .get_mut(&sb_bg)
            .unwrap()
            .status = BotStatus::Running;
    });

    let woken = manager.ensure_running(&bot_id).await.unwrap();
    assert_eq!(
        woken.sandbox_id.as_deref(),
        Some(sandbox_id.as_str()),
        "in-place platform restart of a Running bot keeps the same sandbox_id instead of abandoning it"
    );
}

#[tokio::test]
async fn a_failed_newest_checkpoint_keeps_the_paused_sandbox_instead_of_rolling_back() {
    let (_dir, platform, mut manager) = setup();
    let bot = format!("bot-{}", uuid::Uuid::new_v4().simple());
    manager.set_restore_timeouts(Duration::from_millis(50), Duration::from_millis(50));
    manager.spawn(&spec(&bot)).await.unwrap();
    let durable_older = manager.pause(&bot).await.unwrap().checkpoint_id.unwrap();
    manager.ensure_running(&bot).await.unwrap();
    let paused = manager.pause(&bot).await.unwrap();
    let sandbox_id = paused.sandbox_id.unwrap();
    let failed_newer = paused.checkpoint_id.unwrap();
    assert_ne!(durable_older, failed_newer);

    // Newest pause checkpoint failed while the paused sandbox still holds the latest state.
    platform.state().failed_checkpoints.insert(failed_newer);
    platform.state().resume_refused = true;

    let err = manager.ensure_running(&bot).await.unwrap_err();
    assert!(
        err.to_string().contains("resume"),
        "expected resume refusal error, got: {err:#}"
    );
    assert!(
        platform.state().sandboxes.contains_key(&sandbox_id),
        "paused sandbox must remain intact when newest checkpoint failed"
    );
}

#[tokio::test(start_paused = true)]
async fn prune_with_pending_head_drops_already_deleted_older_checkpoint_ids() {
    let (_dir, platform, manager) = setup();
    let bot_id = format!("bot-{}", uuid::Uuid::new_v4().simple());
    manager.spawn(&spec(&bot_id)).await.unwrap();
    let sandbox_id = manager.get(&bot_id).unwrap().sandbox_id.unwrap();

    let gone = manager.pause(&bot_id).await.unwrap().checkpoint_id.unwrap();
    manager.ensure_running(&bot_id).await.unwrap();
    platform.state().checkpoints.remove(&gone);
    let fallback = platform.external_checkpoint(&sandbox_id, true);

    platform.state().pause_checkpoints_pending = true;
    let pending = manager.pause(&bot_id).await.unwrap().checkpoint_id.unwrap();

    let rec = manager.get(&bot_id).unwrap();
    assert_eq!(rec.checkpoint_id.as_deref(), Some(pending.as_str()));
    assert_eq!(
        rec.older_checkpoint_ids,
        vec![fallback],
        "already-deleted older checkpoint ids are dropped even while the new head is pending"
    );
}

#[tokio::test(start_paused = true)]
async fn prune_sweeps_superseded_failed_checkpoints_while_keeping_newest_failed_guard() {
    let (_dir, platform, manager) = setup();
    let bot_id = format!("bot-{}", uuid::Uuid::new_v4().simple());
    manager.spawn(&spec(&bot_id)).await.unwrap();

    let durable = manager.pause(&bot_id).await.unwrap().checkpoint_id.unwrap();
    platform.state().pause_checkpoints_pending = true;
    manager.ensure_running(&bot_id).await.unwrap();
    let failed1 = manager.pause(&bot_id).await.unwrap().checkpoint_id.unwrap();
    platform.state().pending_checkpoints.remove(&failed1);
    platform.state().failed_checkpoints.insert(failed1.clone());
    manager.ensure_running(&bot_id).await.unwrap();
    let failed2 = manager.pause(&bot_id).await.unwrap().checkpoint_id.unwrap();
    platform.state().pending_checkpoints.remove(&failed2);
    platform.state().failed_checkpoints.insert(failed2.clone());
    manager.ensure_running(&bot_id).await.unwrap();
    let failed3 = manager.pause(&bot_id).await.unwrap().checkpoint_id.unwrap();
    platform.state().pending_checkpoints.remove(&failed3);
    platform.state().failed_checkpoints.insert(failed3.clone());

    manager.reconcile_on_boot().await.unwrap();

    let rec = manager.get(&bot_id).unwrap();
    assert_eq!(rec.checkpoint_id.as_deref(), Some(failed3.as_str()));
    assert_eq!(
        rec.older_checkpoint_ids,
        vec![durable.clone()],
        "superseded FAILED checkpoints are pruned from older_checkpoint_ids while durable fallback stays"
    );
    assert!(platform.state().checkpoints.contains_key(&durable));
    assert!(!platform.state().checkpoints.contains_key(&failed1));
    assert!(!platform.state().checkpoints.contains_key(&failed2));
    assert!(
        platform.state().checkpoints.contains_key(&failed3),
        "the single newest FAILED checkpoint stays as the rollback guard for a paused sandbox"
    );
}
