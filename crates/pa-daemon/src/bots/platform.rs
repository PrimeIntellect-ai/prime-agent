//! The sandbox operations the bot manager needs. [`PrimePlatform`] adapts the
//! Prime Sandboxes client; tests drive the manager through a fake.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures::future::BoxFuture;
use futures::FutureExt;
use pa_sandbox::{
    CommandSessionErrorCode, CommandSessionEvent, CommandSpec, GatewayOptions, HeaderRule,
    OutputChannel, PlatformGatewayAuthSource, PrimeSandboxClient, SandboxError, SandboxErrorCode,
    SandboxStatus, SendInputOptions, SendSignalOptions, StartOptions, StartRequest, UploadRequest,
    VmCreateRequest, VmSignal, MAX_PROCESS_INPUT_BYTES, NO_TIMEOUT_MINUTES,
};

use super::credentials;
use super::exec_stream::{spawn_exec_halves, ExecStreamHalves, SandboxSessions};
use super::BotStatus;
use tokio::io::AsyncReadExt;

/// The parts of a sandbox the manager reads.
#[derive(Debug, Clone, PartialEq)]
pub struct BotSandbox {
    pub id: String,
    pub name: String,
    pub status: BotStatus,
    pub labels: Vec<String>,
    /// RFC 3339; newest wins among duplicates.
    pub created_at: String,
    pub error_message: Option<String>,
}

/// One checkpoint the platform reports for a bot's sandboxes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BotCheckpoint {
    pub id: String,
    /// True once the checkpoint outlives its source sandbox and can be
    /// restored; a pending or failed one cannot.
    pub durable: bool,
    /// True when the checkpoint ended in a terminal failure state (`FAILED`).
    pub failed: bool,
    /// True when the checkpoint holds the sandbox's memory (a pause froze
    /// it): it restores only with `restore_memory`, never as a cold disk
    /// boot.
    pub has_memory: bool,
    /// RFC 3339; newest wins among the durable ones.
    pub created_at: String,
}

impl BotCheckpoint {
    /// True when the checkpoint is still uploading (neither durable nor failed).
    #[must_use]
    pub fn is_pending(&self) -> bool {
        !self.durable && !self.failed
    }
}

/// One VM create.
#[derive(Debug, Clone, PartialEq)]
pub struct BotCreate {
    pub name: String,
    pub image: String,
    pub labels: Vec<String>,
    pub idempotency_key: String,
    /// Restore the disk from this checkpoint instead of booting the image.
    pub checkpoint_id: Option<String>,
    /// Restore the checkpoint's memory too (it holds memory: a pause
    /// froze it), continuing from the paused state instead of cold-booting
    /// its disk, which the platform refuses for such a checkpoint.
    pub restore_memory: Option<bool>,
    /// Header rules that put the provider keys on the guest's API requests.
    pub network_rules: BTreeMap<String, HeaderRule>,
    /// The sandbox's vCPU count; `None` keeps the small default.
    pub cpu: Option<u32>,
    /// The sandbox's memory in GB; `None` keeps the small default.
    pub memory_gb: Option<u32>,
    /// Automatic restart policy (`"never"` or `"always"`); `None` omits the field.
    pub restart_policy: Option<String>,
    /// Minutes between automatic filesystem checkpoints (`5..=1440`).
    pub checkpoint_interval_minutes: Option<u32>,
    /// Automatic checkpoints to retain newest-first (`1..=10`).
    pub checkpoint_retention: Option<u32>,
}

/// What a guest needs to call its model provider without holding a key.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GuestCredentials {
    /// The sandbox's header rules (set at create).
    pub network_rules: BTreeMap<String, HeaderRule>,
    /// The guest's `auth.json`, holding placeholders for the injected keys.
    pub auth_json: Option<serde_json::Value>,
    /// The guest's `mcpServers` entries for the injected MCP logins.
    pub mcp_servers: Option<serde_json::Value>,
    /// The guest's MCP connection records for the injected catalog logins.
    pub mcp_connections: Option<serde_json::Value>,
    /// The guest's `~/.prime/config.json` for the `prime` CLI: the
    /// owner's non-secret fields with the placeholder key. Present when
    /// the sandbox API header rule is active, so the guest's `prime`
    /// sends the placeholder the platform swaps for the real key.
    pub prime_config_json: Option<serde_json::Value>,
}

/// One finished guest command.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ExecOutput {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// One guest command across its exec retries. Its session key makes a
/// retry attach to the process an earlier attempt may have started,
/// instead of starting a second copy of the script; `started` says an
/// attempt under this key may have reached the guest.
#[derive(Debug)]
pub struct ExecRun {
    session_uuid: String,
    started: bool,
}

impl Default for ExecRun {
    fn default() -> Self {
        Self {
            session_uuid: uuid::Uuid::new_v4().to_string(),
            started: false,
        }
    }
}

/// Platform failures, by what the manager does next.
#[derive(Debug, thiserror::Error)]
pub enum PlatformError {
    /// The sandbox or checkpoint does not exist.
    #[error("not found: {0}")]
    NotFound(String),
    /// HTTP 409; retried with backoff.
    #[error("conflict: {0}")]
    Conflict(String),
    /// Network, timeout, 429, or a 5xx other than 503; retried with
    /// backoff.
    #[error("{0}")]
    Transient(String),
    /// HTTP 503: the platform itself refuses the call — a paused sandbox
    /// no node can restore, or none with capacity to. Retried with
    /// backoff like every 5xx, but kept distinct from a local network
    /// fault, so a resume that exhausts its retries can fall back to a
    /// durable checkpoint instead of mistaking either for the other.
    #[error("{0}")]
    ServiceUnavailable(String),
    /// HTTP 429 because the team's checkpoint storage is full; not retried.
    #[error("the team's checkpoint storage is full: {0}")]
    CheckpointQuota(String),
    /// Anything else; not retried.
    #[error("{0}")]
    Other(String),
}

pub type PlatformResult<T> = Result<T, PlatformError>;

/// The lifecycle and exec calls of one Prime account.
pub trait BotPlatform: Send + Sync {
    fn create<'a>(&'a self, request: &'a BotCreate) -> BoxFuture<'a, PlatformResult<BotSandbox>>;
    fn get<'a>(&'a self, sandbox_id: &'a str) -> BoxFuture<'a, PlatformResult<BotSandbox>>;
    /// Every sandbox carrying `label`, all pages, terminated ones included.
    fn list<'a>(&'a self, label: &'a str) -> BoxFuture<'a, PlatformResult<Vec<BotSandbox>>>;
    /// A missing sandbox is success.
    fn delete<'a>(&'a self, sandbox_id: &'a str) -> BoxFuture<'a, PlatformResult<()>>;
    /// Request a pause; returns the pause checkpoint id when the platform reports one.
    fn pause<'a>(&'a self, sandbox_id: &'a str) -> BoxFuture<'a, PlatformResult<Option<String>>>;
    fn pause_with<'a>(
        &'a self,
        sandbox_id: &'a str,
        _options: &'a pa_sandbox::PauseOptions,
    ) -> BoxFuture<'a, PlatformResult<Option<String>>> {
        self.pause(sandbox_id)
    }
    fn resume<'a>(&'a self, sandbox_id: &'a str) -> BoxFuture<'a, PlatformResult<BotSandbox>>;
    /// Every checkpoint of the sandboxes carrying `label`, all pages,
    /// oldest first; deleted sandboxes' checkpoints included, so an
    /// outside pause's checkpoint stays findable after the sandbox ends.
    fn list_checkpoints<'a>(
        &'a self,
        label: &'a str,
    ) -> BoxFuture<'a, PlatformResult<Vec<BotCheckpoint>>>;
    /// Start a disk checkpoint; returns its id.
    fn checkpoint<'a>(&'a self, sandbox_id: &'a str) -> BoxFuture<'a, PlatformResult<String>>;
    /// Wait until the checkpoint is durable.
    fn wait_checkpoint<'a>(&'a self, checkpoint_id: &'a str) -> BoxFuture<'a, PlatformResult<()>>;
    /// The durable checkpoint's metadata; `None` when it is missing or not
    /// durable yet.
    fn durable_checkpoint<'a>(
        &'a self,
        checkpoint_id: &'a str,
    ) -> BoxFuture<'a, PlatformResult<Option<BotCheckpoint>>>;
    /// A missing checkpoint is success.
    fn delete_checkpoint<'a>(&'a self, checkpoint_id: &'a str)
        -> BoxFuture<'a, PlatformResult<()>>;
    /// Run `bash -c script` in the guest and wait for it; `stdin` is written to the process.
    /// Retries of one command pass the same `run`, so a retry never starts a
    /// second copy of a command an earlier attempt may have started.
    fn exec<'a>(
        &'a self,
        sandbox_id: &'a str,
        run: &'a mut ExecRun,
        script: &'a str,
        env: &'a BTreeMap<String, String>,
        stdin: Option<&'a [u8]>,
    ) -> BoxFuture<'a, PlatformResult<ExecOutput>>;
    /// Write `bytes` to `path` in the guest through the gateway's multipart
    /// transfer endpoint. The bot install uses it so one request carries the
    /// release tarball instead of one exec chunk per megabyte.
    fn upload<'a>(
        &'a self,
        sandbox_id: &'a str,
        path: &'a str,
        bytes: &'a [u8],
    ) -> BoxFuture<'a, PlatformResult<()>>;
    /// Read `path` in the guest and return its bytes, at most
    /// [`MAX_DOWNLOAD_BYTES`]. A missing file is [`PlatformError::NotFound`].
    fn download<'a>(
        &'a self,
        sandbox_id: &'a str,
        path: &'a str,
    ) -> BoxFuture<'a, PlatformResult<Vec<u8>>>;
    /// [`BotPlatform::download`] with a caller-supplied byte cap, so a
    /// caller taking a small file such as the guest harness state never
    /// receives one over its limit. The default checks the cap after
    /// the download; a streaming platform overrides this to refuse an
    /// oversized file while it is still being read.
    fn download_capped<'a>(
        &'a self,
        sandbox_id: &'a str,
        path: &'a str,
        max_bytes: usize,
    ) -> BoxFuture<'a, PlatformResult<Vec<u8>>> {
        async move {
            let bytes = self.download(sandbox_id, path).await?;
            if bytes.len() > max_bytes {
                return Err(PlatformError::Other(format!(
                    "the guest file {path} is larger than the {max_bytes}-byte download limit"
                )));
            }
            Ok(bytes)
        }
        .boxed()
    }
    /// Start `command` in the guest with its stdio as a byte stream; dropping
    /// the write half ends the process.
    fn open_stream<'a>(
        &'a self,
        sandbox_id: &'a str,
        command: &'a CommandSpec,
    ) -> BoxFuture<'a, PlatformResult<ExecStreamHalves>>;
    fn open_stream_capped<'a>(
        &'a self,
        sandbox_id: &'a str,
        command: &'a CommandSpec,
        _max_stdout_bytes: usize,
    ) -> BoxFuture<'a, PlatformResult<ExecStreamHalves>> {
        self.open_stream(sandbox_id, command)
    }
    fn credentials<'a>(
        &'a self,
        provider: Option<&'a str>,
        github: bool,
        reserved_hosts: usize,
    ) -> BoxFuture<'a, PlatformResult<GuestCredentials>>;
    /// The Prime account's fingerprint, which names its login secrets.
    fn owner(&self) -> &str;
    /// Make the platform secret `name` hold `value` (create or update),
    /// described by `description`.
    fn put_secret<'a>(
        &'a self,
        name: &'a str,
        value: &'a str,
        description: &'a str,
    ) -> BoxFuture<'a, PlatformResult<()>>;
    /// Delete the platform secret `name`; a missing secret is success.
    fn delete_secret<'a>(&'a self, name: &'a str) -> BoxFuture<'a, PlatformResult<()>>;
    /// The names of the secrets the platform holds.
    fn secret_names(&self) -> BoxFuture<'_, PlatformResult<Vec<String>>>;
    /// Whether the platform holds the secret `name`: `Some` from a
    /// successful listing, `None` when the listing itself failed (the
    /// secret's presence stays unknown).
    fn secret_present<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Option<bool>> {
        async move {
            self.secret_names()
                .await
                .ok()
                .map(|names| names.iter().any(|have| have == name))
        }
        .boxed()
    }
    /// Replace a running or paused sandbox's header rules (a paused one
    /// gets them on resume).
    fn set_network_rules<'a>(
        &'a self,
        sandbox_id: &'a str,
        rules: &'a BTreeMap<String, HeaderRule>,
    ) -> BoxFuture<'a, PlatformResult<()>>;
}

/// Map a sandbox status onto a bot status.
#[must_use]
pub fn bot_status(status: SandboxStatus) -> BotStatus {
    match status {
        SandboxStatus::Pending | SandboxStatus::Provisioning => BotStatus::Creating,
        SandboxStatus::Running => BotStatus::Running,
        SandboxStatus::Paused => BotStatus::Paused,
        SandboxStatus::Terminated | SandboxStatus::Timeout => BotStatus::Stopped,
        SandboxStatus::Error => BotStatus::Error,
    }
}

const BOT_CPU_CORES: f64 = 2.0;
const BOT_MEMORY_GB: f64 = 4.0;
const BOT_DISK_GB: f64 = 20.0;
/// Prime's published sandbox rates in USD per hour (the Pricing section of
/// docs.primeintellect.ai/sandboxes/overview.md): the sandbox API carries no price.
const USD_PER_CPU_HOUR: f64 = 0.02;
const USD_PER_MEMORY_GIB_HOUR: f64 = 0.0125;
const USD_PER_DISK_GIB_HOUR: f64 = 0.0002;
/// The estimated price of one running bot sandbox of the default size,
/// in USD per hour.
pub const BOT_HOURLY_USD_ESTIMATE: f64 = BOT_CPU_CORES * USD_PER_CPU_HOUR
    + BOT_MEMORY_GB * USD_PER_MEMORY_GIB_HOUR
    + BOT_DISK_GB * USD_PER_DISK_GIB_HOUR;
/// The estimated price of one running bot sandbox of the requested size
/// (`cpu` vCPU, `memory_gb` GB), in USD per hour. `None` sizes read as
/// the defaults.
#[must_use]
pub fn bot_hourly_usd_estimate(cpu: Option<u32>, memory_gb: Option<u32>) -> f64 {
    cpu.map_or(BOT_CPU_CORES, f64::from) * USD_PER_CPU_HOUR
        + memory_gb.map_or(BOT_MEMORY_GB, f64::from) * USD_PER_MEMORY_GIB_HOUR
        + BOT_DISK_GB * USD_PER_DISK_GIB_HOUR
}
/// The vCPU count a spawn without `cpu` gets: the size the caps compare
/// an omitted request against.
#[must_use]
pub(crate) fn default_cpu_cores() -> u32 {
    BOT_CPU_CORES as u32
}
/// The memory in GB a spawn without `memory_gb` gets.
#[must_use]
pub(crate) fn default_memory_gb() -> u32 {
    BOT_MEMORY_GB as u32
}
const CHECKPOINT_WAIT: Duration = Duration::from_mins(10);
const CHECKPOINT_POLL: Duration = Duration::from_secs(2);
/// How long a streamed guest process may take to start.
const STREAM_START_WAIT: Duration = Duration::from_secs(60);
/// A bootstrap or install command gets this long before sandboxd kills it.
const EXEC_DEADLINE_MS: u64 = 10 * 60 * 1000;
/// The daemon stops waiting on a silent gateway this long after sandboxd's kill.
const EXEC_WAIT: Duration = Duration::from_millis(EXEC_DEADLINE_MS + 60_000);
/// The multipart tarball upload's request deadline. The client's default
/// is sized for JSON calls, but one request carries a release tarball up
/// to the gateway's transfer limit, so the upload needs the exec budget's
/// order of magnitude or it times out and the install falls back to the
/// slow exec stream.
const UPLOAD_TIMEOUT: Duration = Duration::from_mins(10);
/// The daemon keeps this much of each guest output channel; the rest is dropped.
const MAX_EXEC_OUTPUT_BYTES: usize = 1024 * 1024;
/// Combined stdout+stderr bytes `run` accepts before it kills the guest
/// session: an adversarial output flood ends here, not at the exec
/// deadline.
const MAX_TOTAL_EXEC_OUTPUT_BYTES: usize = 4 * MAX_EXEC_OUTPUT_BYTES;
const MAX_STREAM_PENDING_EVENTS: usize = 8;
const MAX_STREAM_EVENT_FRAME_BYTES: usize = 256 * 1024;
/// The largest guest file one `download` returns.
pub const MAX_DOWNLOAD_BYTES: usize = 32 * 1024 * 1024;

/// [`BotPlatform`] over the Prime Sandboxes REST client and the VM command session.
pub struct PrimePlatform {
    client: Arc<PrimeSandboxClient>,
    /// One command-session client per sandbox, so every exec, link, and
    /// signal for it reuses its cached gateway credentials.
    sessions: std::sync::Mutex<std::collections::HashMap<String, Arc<SandboxSessions>>>,
    /// Where the provider keys to inject are stored.
    agent_dir: PathBuf,
    /// The Prime account's fingerprint, which names its GitHub secrets.
    owner: String,
}

impl PrimePlatform {
    #[must_use]
    pub fn new(client: PrimeSandboxClient, agent_dir: &Path, owner: String) -> Self {
        Self {
            client: Arc::new(client),
            sessions: std::sync::Mutex::default(),
            agent_dir: agent_dir.to_path_buf(),
            owner,
        }
    }

    /// The sandbox's command-session client, made at its first use.
    fn sessions(&self, sandbox_id: &str) -> PlatformResult<Arc<SandboxSessions>> {
        let mut sessions = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(existing) = sessions.get(sandbox_id) {
            return Ok(Arc::clone(existing));
        }
        let auth = PlatformGatewayAuthSource::new(Arc::clone(&self.client), sandbox_id)
            .map_err(|error| map_error(&error))?;
        let created = Arc::new(SandboxSessions::new(auth));
        sessions.insert(sandbox_id.to_string(), Arc::clone(&created));
        Ok(created)
    }

    async fn run(
        &self,
        sandbox_id: &str,
        exec_run: &mut ExecRun,
        script: &str,
        env: &BTreeMap<String, String>,
        stdin: Option<&[u8]>,
    ) -> PlatformResult<ExecOutput> {
        let sessions = self.sessions(sandbox_id)?;
        let request = StartRequest {
            command: CommandSpec {
                cmd: "bash".into(),
                args: vec!["-c".into(), script.into()],
                envs: env.clone(),
                cwd: Some("/".into()),
            },
            stdin: stdin.is_some(),
            session_uuid: exec_run.session_uuid.clone(),
        };
        // The Start is create-or-attach under the run's session key: after
        // an attempt that may have reached sandboxd, this one attaches to
        // that process instead of running the script twice at once.
        let attached = exec_run.started;
        exec_run.started = true;
        let options = StartOptions {
            connect_timeout_ms: Some(EXEC_DEADLINE_MS),
            max_pending_events: Some(MAX_STREAM_PENDING_EVENTS),
            max_event_frame_bytes: Some(MAX_STREAM_EVENT_FRAME_BYTES),
            max_stdout_bytes: None,
        };
        let started = tokio::time::timeout(STREAM_START_WAIT, sessions.start(&request, options))
            .await
            .unwrap_or_else(|_| {
                Err(pa_sandbox::CommandSessionError::timeout(
                    "the guest process sent no start event in time",
                ))
            });
        let mut stream = match started {
            Ok(stream) => stream,
            Err(error)
                if matches!(
                    error.code(),
                    CommandSessionErrorCode::InvalidRequest
                        | CommandSessionErrorCode::InvalidArgument
                        | CommandSessionErrorCode::TooLarge
                        | CommandSessionErrorCode::PermissionDenied
                        | CommandSessionErrorCode::Unauthenticated
                ) =>
            {
                return Err(PlatformError::Other(error.to_string()));
            }
            // The guest may not be up yet, or the start reached it: the
            // retry re-issues the same Start.
            Err(error) => return Err(PlatformError::Transient(error.to_string())),
        };
        if attached && stdin.is_some() {
            // An attached command may hold part of its input already, and
            // resending it would duplicate it: end the command instead (a
            // failure means it ended), and its stream's end reruns it under
            // a fresh key below.
            let _ = sessions
                .send_signal(
                    &request.session_uuid,
                    VmSignal::Terminate,
                    SendSignalOptions::default(),
                )
                .await;
        } else {
            for chunk in stdin.unwrap_or_default().chunks(MAX_PROCESS_INPUT_BYTES) {
                sessions
                    .send_input(&request.session_uuid, chunk, SendInputOptions::default())
                    .await
                    .map_err(|error| PlatformError::Other(error.to_string()))?;
            }
        }
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        let mut received_bytes = 0_usize;
        while let Some(event) = stream.next_event().await {
            let event = match event {
                Ok(event) => event,
                // The stream does not reattach on its own (a reattach loses
                // output): the retry attaches under the same key.
                Err(error) if error.is_recoverable_stream_fault() => {
                    return Err(PlatformError::Transient(error.to_string()));
                }
                Err(error) => return Err(PlatformError::Other(error.to_string())),
            };
            match event {
                CommandSessionEvent::Data { channel, data } => {
                    received_bytes = received_bytes.saturating_add(data.len());
                    if received_bytes > MAX_TOTAL_EXEC_OUTPUT_BYTES {
                        // Kill the session instead of draining an
                        // adversarial flood until the exec deadline.
                        let _ = sessions
                            .send_signal(
                                &request.session_uuid,
                                VmSignal::Terminate,
                                SendSignalOptions::default(),
                            )
                            .await;
                        return Err(PlatformError::Other(format!(
                            "the guest command streamed more than \
                             {MAX_TOTAL_EXEC_OUTPUT_BYTES} bytes of output; \
                             the session was terminated"
                        )));
                    }
                    let buffer = if channel == OutputChannel::Stderr {
                        &mut stderr
                    } else {
                        &mut stdout
                    };
                    let room = MAX_EXEC_OUTPUT_BYTES.saturating_sub(buffer.len());
                    buffer.extend_from_slice(&data[..data.len().min(room)]);
                }
                CommandSessionEvent::End(_) if attached => {
                    *exec_run = ExecRun::default();
                    return Err(PlatformError::Transient(
                        "the guest command ran without its output".into(),
                    ));
                }
                CommandSessionEvent::End(end) => {
                    return Ok(ExecOutput {
                        exit_code: end.exit_code.unwrap_or(-1),
                        stdout: String::from_utf8_lossy(&stdout).into_owned(),
                        stderr: super::scrub_controls(&String::from_utf8_lossy(&stderr)),
                    });
                }
                CommandSessionEvent::Start { .. } | CommandSessionEvent::Keepalive => {}
            }
        }
        Err(PlatformError::Other(
            "the guest command stream ended before the command exited".into(),
        ))
    }
}

fn map_error(error: &SandboxError) -> PlatformError {
    let message = error.to_string();
    match (error.code(), error.status()) {
        (SandboxErrorCode::SandboxNotFound, _) | (_, Some(404)) => PlatformError::NotFound(message),
        (SandboxErrorCode::Conflict, _) => PlatformError::Conflict(message),
        (
            SandboxErrorCode::Network
            | SandboxErrorCode::Timeout
            | SandboxErrorCode::RequestTimeout,
            _,
        ) => PlatformError::Transient(message),
        // A rate limit passes: the caller retries with backoff.
        (_, Some(429))
            if error
                .details()
                .is_some_and(|details| details.contains("Checkpoint storage limit")) =>
        {
            PlatformError::CheckpointQuota(message)
        }
        (_, Some(503)) => PlatformError::ServiceUnavailable(message),
        (_, Some(status)) if status >= 500 || status == 429 => PlatformError::Transient(message),
        _ => PlatformError::Other(message),
    }
}

fn sandbox_view(sandbox: pa_sandbox::Sandbox) -> BotSandbox {
    BotSandbox {
        status: bot_status(sandbox.status),
        id: sandbox.id,
        name: sandbox.name,
        labels: sandbox.labels,
        created_at: sandbox.created_at,
        error_message: sandbox.error_message,
    }
}

impl PrimePlatform {
    fn open_stream_with_options<'a>(
        &'a self,
        sandbox_id: &'a str,
        command: &'a CommandSpec,
        options: StartOptions,
    ) -> BoxFuture<'a, PlatformResult<ExecStreamHalves>> {
        async move {
            let sessions = self.sessions(sandbox_id)?;
            let session_uuid = uuid::Uuid::new_v4().to_string();
            let request = StartRequest {
                command: command.clone(),
                stdin: true,
                session_uuid: session_uuid.clone(),
            };
            let started = tokio::time::timeout(
                STREAM_START_WAIT,
                spawn_exec_halves(Arc::clone(&sessions), sandbox_id, &request, options),
            )
            .await;
            let error = match started {
                Ok(Ok(halves)) => return Ok(halves),
                Ok(Err(error)) => format!("{error:#}"),
                Err(_) => "the guest process sent no start event in time".to_string(),
            };
            let _ = sessions
                .send_signal(
                    &session_uuid,
                    VmSignal::Terminate,
                    SendSignalOptions::default(),
                )
                .await;
            Err(PlatformError::Transient(error))
        }
        .boxed()
    }
}

impl BotPlatform for PrimePlatform {
    fn create<'a>(&'a self, request: &'a BotCreate) -> BoxFuture<'a, PlatformResult<BotSandbox>> {
        async move {
            // A checkpoint restore carries the checkpoint's image and disk size.
            let restoring = request.checkpoint_id.is_some();
            let create = VmCreateRequest {
                name: request.name.clone(),
                docker_image: if restoring {
                    String::new()
                } else {
                    request.image.clone()
                },
                cpu_cores: request.cpu.map_or(BOT_CPU_CORES, f64::from),
                memory_gb: request.memory_gb.map_or(BOT_MEMORY_GB, f64::from),
                disk_size_gb: if restoring { 0.0 } else { BOT_DISK_GB },
                gpu_count: 0,
                gpu_type: None,
                start_command: None,
                network_allowlist: None,
                network_denylist: None,
                // No lifetime cap; the owner's daemon pauses idle bots.
                timeout_minutes: NO_TIMEOUT_MINUTES,
                idle_timeout_minutes: None,
                restart_policy: request.restart_policy.clone(),
                checkpoint_interval_minutes: request.checkpoint_interval_minutes,
                checkpoint_retention: request.checkpoint_retention,
                environment_vars: None,
                secrets: None,
                network_rules: (!request.network_rules.is_empty())
                    .then(|| request.network_rules.clone()),
                labels: request.labels.clone(),
                idempotency_key: Some(request.idempotency_key.clone()),
                checkpoint_id: request.checkpoint_id.clone(),
                restore_memory: request.restore_memory,
            };
            self.client
                .create_vm_sandbox(&create)
                .await
                .map(sandbox_view)
                .map_err(|error| map_error(&error))
        }
        .boxed()
    }

    fn get<'a>(&'a self, sandbox_id: &'a str) -> BoxFuture<'a, PlatformResult<BotSandbox>> {
        async move {
            self.client
                .get_sandbox(sandbox_id)
                .await
                .map(sandbox_view)
                .map_err(|error| map_error(&error))
        }
        .boxed()
    }

    fn list<'a>(&'a self, label: &'a str) -> BoxFuture<'a, PlatformResult<Vec<BotSandbox>>> {
        async move {
            let sandboxes = self
                .client
                .list_sandboxes(&[label.to_string()])
                .await
                .map_err(|error| map_error(&error))?;
            Ok(sandboxes.into_iter().map(sandbox_view).collect())
        }
        .boxed()
    }

    fn delete<'a>(&'a self, sandbox_id: &'a str) -> BoxFuture<'a, PlatformResult<()>> {
        async move {
            match self
                .client
                .delete_sandbox(sandbox_id)
                .await
                .map_err(|error| map_error(&error))
            {
                Ok(()) | Err(PlatformError::NotFound(_)) => {
                    // A deleted sandbox's command sessions are never used again.
                    self.sessions
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .remove(sandbox_id);
                    Ok(())
                }
                Err(error) => Err(error),
            }
        }
        .boxed()
    }

    fn pause<'a>(&'a self, sandbox_id: &'a str) -> BoxFuture<'a, PlatformResult<Option<String>>> {
        async move {
            self.client
                .pause_sandbox(sandbox_id)
                .await
                .map(|paused| paused.checkpoint_id)
                .map_err(|error| map_error(&error))
        }
        .boxed()
    }

    fn pause_with<'a>(
        &'a self,
        sandbox_id: &'a str,
        options: &'a pa_sandbox::PauseOptions,
    ) -> BoxFuture<'a, PlatformResult<Option<String>>> {
        async move {
            self.client
                .pause_sandbox_with(sandbox_id, options)
                .await
                .map(|paused| paused.checkpoint_id)
                .map_err(|error| map_error(&error))
        }
        .boxed()
    }

    fn resume<'a>(&'a self, sandbox_id: &'a str) -> BoxFuture<'a, PlatformResult<BotSandbox>> {
        async move {
            self.client
                .resume_sandbox(sandbox_id)
                .await
                .map(sandbox_view)
                .map_err(|error| map_error(&error))
        }
        .boxed()
    }

    fn list_checkpoints<'a>(
        &'a self,
        label: &'a str,
    ) -> BoxFuture<'a, PlatformResult<Vec<BotCheckpoint>>> {
        const ACTIVE_CHECKPOINT_STATES: &[&str] = &["PENDING", "FROZEN", "DURABLE", "FAILED"];
        async move {
            self.client
                .list_checkpoints_in_states(&[label.to_string()], ACTIVE_CHECKPOINT_STATES)
                .await
                .map(bot_checkpoints)
                .map_err(|error| map_error(&error))
        }
        .boxed()
    }

    fn checkpoint<'a>(&'a self, sandbox_id: &'a str) -> BoxFuture<'a, PlatformResult<String>> {
        async move {
            self.client
                .create_checkpoint(sandbox_id)
                .await
                .map(|checkpoint| checkpoint.id)
                .map_err(|error| map_error(&error))
        }
        .boxed()
    }

    fn wait_checkpoint<'a>(&'a self, checkpoint_id: &'a str) -> BoxFuture<'a, PlatformResult<()>> {
        async move {
            self.client
                .wait_for_checkpoint(checkpoint_id, CHECKPOINT_WAIT, CHECKPOINT_POLL)
                .await
                .map(drop)
                .map_err(|error| map_error(&error))
        }
        .boxed()
    }

    fn durable_checkpoint<'a>(
        &'a self,
        checkpoint_id: &'a str,
    ) -> BoxFuture<'a, PlatformResult<Option<BotCheckpoint>>> {
        async move {
            let checkpoint = match self.client.get_checkpoint(checkpoint_id).await {
                Ok(checkpoint) => checkpoint,
                Err(error) => match map_error(&error) {
                    PlatformError::NotFound(_) => return Ok(None),
                    other => return Err(other),
                },
            };
            if !checkpoint.is_durable() {
                return Ok(None);
            }
            Ok(Some(BotCheckpoint {
                id: checkpoint.id,
                durable: true,
                failed: false,
                has_memory: checkpoint.has_memory,
                created_at: checkpoint.created_at,
            }))
        }
        .boxed()
    }

    fn delete_checkpoint<'a>(
        &'a self,
        checkpoint_id: &'a str,
    ) -> BoxFuture<'a, PlatformResult<()>> {
        async move {
            match self
                .client
                .delete_checkpoint(checkpoint_id)
                .await
                .map_err(|error| map_error(&error))
            {
                Ok(()) | Err(PlatformError::NotFound(_)) => Ok(()),
                Err(error) => Err(error),
            }
        }
        .boxed()
    }

    fn exec<'a>(
        &'a self,
        sandbox_id: &'a str,
        run: &'a mut ExecRun,
        script: &'a str,
        env: &'a BTreeMap<String, String>,
        stdin: Option<&'a [u8]>,
    ) -> BoxFuture<'a, PlatformResult<ExecOutput>> {
        async move {
            tokio::time::timeout(EXEC_WAIT, self.run(sandbox_id, run, script, env, stdin))
                .await
                .unwrap_or_else(|_| {
                    Err(PlatformError::Transient(
                        "the gateway sent no command result in time".into(),
                    ))
                })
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
            let request = UploadRequest {
                path: path.to_string(),
                filename: "bot-tarball.tar.gz".to_string(),
                content: bytes,
            };
            self.client
                .upload_file(
                    sandbox_id,
                    request,
                    &GatewayOptions {
                        request_timeout: Some(UPLOAD_TIMEOUT),
                    },
                )
                .await
                .map_err(|error| map_error(&error))
        }
        .boxed()
    }

    fn download<'a>(
        &'a self,
        sandbox_id: &'a str,
        path: &'a str,
    ) -> BoxFuture<'a, PlatformResult<Vec<u8>>> {
        self.download_capped(sandbox_id, path, MAX_DOWNLOAD_BYTES)
    }

    fn download_capped<'a>(
        &'a self,
        sandbox_id: &'a str,
        path: &'a str,
        max_bytes: usize,
    ) -> BoxFuture<'a, PlatformResult<Vec<u8>>> {
        async move {
            // `cat` over the exec stream: the buffered exec path caps its
            // output at one mebibyte, too small for a harness state.
            let command = CommandSpec {
                cmd: "cat".into(),
                args: vec!["--".into(), path.to_string()],
                envs: BTreeMap::new(),
                cwd: None,
            };
            let mut halves = self
                .open_stream_with_options(
                    sandbox_id,
                    &command,
                    StartOptions {
                        connect_timeout_ms: None,
                        max_pending_events: Some(4),
                        max_event_frame_bytes: Some(256 * 1024),
                        max_stdout_bytes: Some(max_bytes),
                    },
                )
                .await?;
            let mut bytes = Vec::new();
            let mut buffer = vec![0u8; 64 * 1024];
            loop {
                let read = halves
                    .read
                    .read(&mut buffer)
                    .await
                    .map_err(|error| PlatformError::Other(error.to_string()))?;
                if read == 0 {
                    break;
                }
                bytes.extend_from_slice(&buffer[..read]);
                // The cap is checked while streaming, so an oversized
                // guest file is refused before it is fully buffered.
                if bytes.len() > max_bytes {
                    return Err(PlatformError::Other(format!(
                        "the guest file {path} is larger than the {max_bytes}-byte download limit"
                    )));
                }
            }
            let end = halves.ended.await.unwrap_or_default();
            if end.is_success() {
                return Ok(bytes);
            }
            if end.stderr_tail.contains("No such file") {
                return Err(PlatformError::NotFound(format!("no {path} in the bot")));
            }
            Err(PlatformError::Other(format!(
                "cat {path} in the bot failed: {}",
                end.explanation()
            )))
        }
        .boxed()
    }

    fn open_stream<'a>(
        &'a self,
        sandbox_id: &'a str,
        command: &'a CommandSpec,
    ) -> BoxFuture<'a, PlatformResult<ExecStreamHalves>> {
        self.open_stream_with_options(
            sandbox_id,
            command,
            StartOptions {
                connect_timeout_ms: None,
                max_pending_events: Some(MAX_STREAM_PENDING_EVENTS),
                max_event_frame_bytes: Some(MAX_STREAM_EVENT_FRAME_BYTES),
                max_stdout_bytes: None,
            },
        )
    }

    fn open_stream_capped<'a>(
        &'a self,
        sandbox_id: &'a str,
        command: &'a CommandSpec,
        max_stdout_bytes: usize,
    ) -> BoxFuture<'a, PlatformResult<ExecStreamHalves>> {
        self.open_stream_with_options(
            sandbox_id,
            command,
            StartOptions {
                connect_timeout_ms: None,
                max_pending_events: Some(MAX_STREAM_PENDING_EVENTS),
                max_event_frame_bytes: Some(MAX_STREAM_EVENT_FRAME_BYTES),
                max_stdout_bytes: Some(max_stdout_bytes),
            },
        )
    }

    fn credentials<'a>(
        &'a self,
        provider: Option<&'a str>,
        github: bool,
        reserved_hosts: usize,
    ) -> BoxFuture<'a, PlatformResult<GuestCredentials>> {
        async move {
            let mut provisioned = credentials::provision(
                &self.client,
                &self.agent_dir,
                &self.owner,
                provider,
                github,
                reserved_hosts,
            )
            .await;
            if let Some(error) = provisioned.github_error() {
                return Err(credential_error(&error.context(
                    "the platform secrets for GitHub could not be provisioned",
                )));
            }
            let auth_json = provisioned.guest_auth();
            let network_rules = match provider {
                Some(provider) => provisioned
                    .rules_for(provider)
                    .map_err(|error| credential_error(&error))?,
                None => provisioned.rules(),
            };
            Ok(GuestCredentials {
                network_rules,
                auth_json,
                mcp_servers: None,
                mcp_connections: None,
                prime_config_json: None,
            })
        }
        .boxed()
    }

    fn owner(&self) -> &str {
        &self.owner
    }

    fn put_secret<'a>(
        &'a self,
        name: &'a str,
        value: &'a str,
        description: &'a str,
    ) -> BoxFuture<'a, PlatformResult<()>> {
        async move {
            credentials::ensure_secret(&self.client, name, value, description)
                .await
                .map_err(|error| credential_error(&error))
        }
        .boxed()
    }

    fn secret_names(&self) -> BoxFuture<'_, PlatformResult<Vec<String>>> {
        async move {
            let secrets = self
                .client
                .list_secrets()
                .await
                .map_err(|error| map_error(&error))?;
            Ok(secrets.into_iter().map(|secret| secret.name).collect())
        }
        .boxed()
    }

    fn delete_secret<'a>(&'a self, name: &'a str) -> BoxFuture<'a, PlatformResult<()>> {
        async move {
            // List by name, delete by id (the API deletes by id only): a
            // name the platform no longer holds is already gone.
            let id = self
                .client
                .list_secrets()
                .await
                .map_err(|error| map_error(&error))?
                .into_iter()
                .find(|secret| secret.name == name)
                .map(|secret| secret.id);
            match id {
                Some(id) => self
                    .client
                    .delete_secret(&id)
                    .await
                    .map_err(|error| map_error(&error)),
                None => Ok(()),
            }
        }
        .boxed()
    }

    fn set_network_rules<'a>(
        &'a self,
        sandbox_id: &'a str,
        rules: &'a BTreeMap<String, HeaderRule>,
    ) -> BoxFuture<'a, PlatformResult<()>> {
        async move {
            self.client
                .set_network_rules(sandbox_id, rules)
                .await
                .map_err(|error| map_error(&error))
        }
        .boxed()
    }
}

fn bot_checkpoints(checkpoints: Vec<pa_sandbox::SandboxCheckpoint>) -> Vec<BotCheckpoint> {
    checkpoints
        .into_iter()
        .filter(|checkpoint| checkpoint.state != "DELETING")
        .map(|checkpoint| {
            let durable = checkpoint.is_durable();
            let failed = checkpoint.is_failed();
            BotCheckpoint {
                id: checkpoint.id,
                durable,
                failed,
                has_memory: checkpoint.has_memory,
                created_at: checkpoint.created_at,
            }
        })
        .collect()
}

/// A credential provisioning failure; a platform blip is retried.
fn credential_error(error: &anyhow::Error) -> PlatformError {
    let message = format!("{error:#}");
    match error.downcast_ref::<SandboxError>().map(map_error) {
        Some(PlatformError::Transient(_) | PlatformError::ServiceUnavailable(_)) => {
            PlatformError::Transient(message)
        }
        Some(PlatformError::Conflict(_)) => PlatformError::Conflict(message),
        Some(
            PlatformError::NotFound(_)
            | PlatformError::CheckpointQuota(_)
            | PlatformError::Other(_),
        )
        | None => PlatformError::Other(message),
    }
}

#[cfg(test)]
mod tests {
    use pa_sandbox::types::Method;
    use pa_sandbox::SandboxError;

    use super::{map_error, PlatformError};

    #[test]
    fn a_rate_limit_is_retried() {
        let error = SandboxError::http("Sandbox list failed with HTTP 429").with_http_context(
            Method::Get,
            "https://api.test/sandbox",
            Some(429),
            None,
        );
        assert!(matches!(map_error(&error), PlatformError::Transient(_)));
    }

    #[test]
    fn a_refused_resume_is_service_unavailable() {
        let error =
            SandboxError::http("Failed to resume sandbox: No node can restore the pause now")
                .with_http_context(
                    Method::Post,
                    "https://api.test/sandbox/sb-1/resume",
                    Some(503),
                    None,
                );
        assert!(matches!(
            map_error(&error),
            PlatformError::ServiceUnavailable(_)
        ));
    }

    #[test]
    fn another_server_error_stays_transient() {
        let error = SandboxError::http("Sandbox get failed with HTTP 502").with_http_context(
            Method::Get,
            "https://api.test/sandbox",
            Some(502),
            None,
        );
        assert!(matches!(map_error(&error), PlatformError::Transient(_)));
    }

    #[test]
    fn a_full_checkpoint_storage_is_not_retried() {
        let error = SandboxError::http("Sandbox pause failed with HTTP 429").with_http_context(
            Method::Post,
            "https://api.test/sandbox/sb-1/pause",
            Some(429),
            Some("Checkpoint storage limit reached: 27376.7GiB used of 20480GiB allowed.".into()),
        );
        assert!(matches!(
            map_error(&error),
            PlatformError::CheckpointQuota(_)
        ));
    }

    #[test]
    fn list_checkpoints_drops_deleting_and_marks_failed_checkpoints() {
        let mk = |id: &str, state: &str| pa_sandbox::SandboxCheckpoint {
            id: id.into(),
            sandbox_id: "sb-1".into(),
            parent_id: None,
            team_id: None,
            state: state.into(),
            depth: 1,
            docker_image: "prime/primeintellect/prime-agent-bot:latest".into(),
            disk_size_bytes: None,
            stored_bytes: None,
            occupied_bytes: 0,
            error: None,
            has_memory: state == "DURABLE",
            created_at: "2026-12-18T15:00:00Z".into(),
            updated_at: "2026-12-18T15:00:00Z".into(),
        };
        let mapped = super::bot_checkpoints(vec![
            mk("cp-deleting", "DELETING"),
            mk("cp-failed", "FAILED"),
            mk("cp-durable", "DURABLE"),
            mk("cp-pending", "PENDING"),
            mk("cp-frozen", "FROZEN"),
        ]);
        let rows: Vec<(&str, bool, bool, bool)> = mapped
            .iter()
            .map(|cp| (cp.id.as_str(), cp.durable, cp.failed, cp.is_pending()))
            .collect();
        assert_eq!(
            rows,
            vec![
                ("cp-failed", false, true, false),
                ("cp-durable", true, false, false),
                ("cp-pending", false, false, true),
                ("cp-frozen", false, false, true),
            ]
        );
    }
}
