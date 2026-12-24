//! Wires the session runtime (goal + rlm-heartbeat host bridge) and the Python kernel
//! into the session engine build (the product-path equivalent of the TS `AgentSession`
//! host-request controllers): the kernel provisioner receives the host-handler registry,
//! and the agent loop gains the `ipython` tool backed by that kernel.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use super::runtime::QueuedGoalContextPurge;
use crate::kernel::bootstrap::KernelPythonSkill;
use crate::kernel::provisioner::{
    IpythonKernelProvisioner as KernelProvisioner, IpythonKernelProvisionerOptions,
};
use crate::kernel::shared::HostRequestHandlers;
use crate::session::manager::SessionManager;
use crate::skills::{get_python_skill_runtime_info, Skill};
use crate::tools::ipython::{
    CellStop, IpythonKernelProvisioner, IpythonToolOptions, KernelAttachment, KernelErrorInfo,
    KernelExecuteOptions, KernelExecutor,
};

use super::host_requests::SessionBinding;
use super::rlm_host::{register_rlm_host_handlers, RlmHostBridge, RlmSubagentHost};
use super::runtime::SessionRuntime;

/// RLM inputs the session composition supplies: a fixed model registry and the daemon
/// child-session host; defaults derive from `agent_dir` or the no-children behavior.
#[derive(Default)]
pub struct RlmWiring {
    /// A fixed registry for `rlm.find_models`; `None` builds a fresh
    /// `agent_dir` registry per call.
    pub model_registry: Option<Arc<crate::models::registry::ModelRegistry>>,
    /// Child-session machinery backing `rlm.spawn`/`rlm.create_session` and
    /// the roster/collect/delete surface.
    pub subagent_host: Option<Arc<dyn RlmSubagentHost>>,
    pub usage_store: Option<Arc<dyn super::usage_store::UsageStore>>,
    /// Announces every accepted `rlm.progress.note`; `None` keeps the store
    /// the only surface.
    pub progress_note_emit: Option<super::rlm_host::RlmProgressNoteEmit>,
    /// The daemon-owned agent inbox whose `rlm.inbox.*` host requests
    /// register here; `None` (daemonless) keeps the requests unregistered.
    pub inbox: Option<Arc<super::inbox::SessionInbox>>,
    /// The durable conversation-log path for sessions whose manager is
    /// pathless (the daemon worker's in-memory manager over the worker's
    /// durable file): the tree-scoped `rlm.board.*` host requests resolve
    /// the shared board from this file when the manager names none.
    pub board_log_path: Option<std::path::PathBuf>,
    pub board_post_hook: Option<super::swarm_board::BoardPostHook>,
}

/// The embedding's cron wiring for the kernel's `rlm_heartbeat.*` host
/// requests: the shared store plus the durable session identity the
/// kernel-created jobs bind to.
#[derive(Clone)]
pub struct KernelCronWiring {
    /// The daemon worker's scheduled-jobs store.
    pub store: std::sync::Arc<crate::cron::store::AgentCronJobStore>,
    /// `None` until the embedding knows it (the engine falls back to the
    /// in-memory manager's identity).
    pub binding: Option<KernelCronBinding>,
    /// The post-mutation seam for kernel `rlm_heartbeat.*` requests;
    /// `None` leaves mutations unannounced (the embedded default).
    pub mutation_hook: Option<super::host_requests::RlmHeartbeatMutationHook>,
}

/// The live/durable session identity for kernel-created rlm heartbeats.
#[derive(Clone, Debug)]
pub struct KernelCronBinding {
    /// The live active session id the daemon routes commands by.
    pub active_session_id: String,
    /// The durable session id the store partitions by.
    pub session_id: String,
    /// The durable session file the rebind pass moves jobs through.
    pub session_file: String,
    /// The session working directory.
    pub cwd: String,
}

// Opaque like the store it carries: the store handle has no meaningful
// debug form, and config structs embedding the wiring derive `Debug`.
impl std::fmt::Debug for KernelCronWiring {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KernelCronWiring")
            .field("binding", &self.binding)
            // `..` documents the deliberately-opaque store + hook.
            .finish_non_exhaustive()
    }
}

/// Session-scoped runtime wiring: the shared session manager handle,
/// the kernel host-handler registry, and the runtime itself.
pub struct SessionKernelWiring {
    pub session: Arc<tokio::sync::Mutex<SessionManager>>,
    pub handlers: HostRequestHandlers,
    pub runtime: Arc<SessionRuntime>,
    /// The RLM bridge: progress-note state the daemon roster reads.
    pub rlm: Arc<RlmHostBridge>,
    /// The session's durable usage store (the embedding's, else the
    /// session manager's own).
    pub usage_store: Arc<dyn super::usage_store::UsageStore>,
}

/// Build the session runtime and register the `goal.*`, `rlm.*`, the
/// `rlm.inbox.*` requests when an inbox store is supplied, and — only
/// when `cron_store` wiring exists — the `rlm_heartbeat.*` host
/// handlers; `goal_complete_purge` is the embedding's queued-goal-context purge.
#[must_use]
pub fn wire_session_runtime(
    session: SessionManager,
    agent_dir: &std::path::Path,
    rlm: RlmWiring,
    goal_complete_purge: Option<QueuedGoalContextPurge>,
    cron_store: Option<KernelCronWiring>,
) -> SessionKernelWiring {
    // The embedding's durable session identity overrides the in-memory manager's
    // when supplied: kernel-created rlm heartbeats must bind the live session id the
    // supervisor routes by, plus the durable id + file (the partition the store writes
    // and the rebind pass moves onto live sessions).
    let fallback_binding = || {
        (
            session.get_session_id().to_string(),
            SessionBinding {
                session_id: session.get_session_id().to_string(),
                session_file: session
                    .get_session_file()
                    .map(|path| path.display().to_string())
                    .unwrap_or_default(),
                cwd: session.get_cwd().display().to_string(),
            },
        )
    };
    let (active_session_id, binding) = match cron_store
        .as_ref()
        .and_then(|wiring| wiring.binding.as_ref())
    {
        Some(binding) => (
            binding.active_session_id.clone(),
            SessionBinding {
                session_id: binding.session_id.clone(),
                session_file: binding.session_file.clone(),
                cwd: binding.cwd.clone(),
            },
        ),
        None => fallback_binding(),
    };
    // An embedding-owned store, so kernel `rlm_heartbeat.*` writes reach
    // the daemon catalog. Kernel heartbeat requests need the embedding's
    // scheduler to fire the jobs they create: without cron wiring they
    // stay unregistered (TS registers only with the heartbeat controller).
    let mutation_hook = cron_store
        .as_ref()
        .and_then(|wiring| wiring.mutation_hook.clone());
    let cron_store = cron_store.map(|wiring| wiring.store);
    let mut runtime = SessionRuntime::new(&session, cron_store, active_session_id, binding);
    if let Some(purge) = goal_complete_purge {
        runtime.set_goal_complete_purge(purge);
    }
    if let Some(hook) = mutation_hook {
        runtime.set_cron_mutation_hook(hook);
    }
    let runtime = Arc::new(runtime);
    // The tree-scoped swarm board (`rlm.board.*`): one durable file at the
    // root of this session's tree, shared by every descendant session —
    // daemon workers and inline children alike. A pathless manager (the
    // daemon worker's) reads the board root off the wiring's log path.
    let explicit_board_path = session.ephemeral_board_path().map(std::path::PathBuf::from);
    let board_session_file = rlm
        .board_log_path
        .clone()
        .or_else(|| session.get_session_file().map(std::path::PathBuf::from));
    // The board's author identity resolves per request off the live
    // session state (the durable session file's name row first, the
    // manager's in-memory rows otherwise), so `rlm.rename` mid-session is
    // reflected on later board posts instead of the name captured at
    // wiring time.
    let board_session_id = session.get_session_id().to_string();
    let board_path = super::swarm_board::resolve_board_path_with_fallback(
        explicit_board_path,
        board_session_file.as_deref(),
        session.get_header().cloned(),
        (!board_session_id.is_empty()).then_some(board_session_id.as_str()),
    );
    let session = Arc::new(tokio::sync::Mutex::new(session));
    let mut handlers = HostRequestHandlers::default();
    runtime.register_host_handlers(session.clone(), &mut handlers);
    super::swarm_board::register_board_host_handlers_with_hook(
        board_path.as_deref(),
        &board_session_id,
        &super::swarm_board::live_board_author(
            Arc::clone(&session),
            board_session_file,
            board_session_id.clone(),
        ),
        rlm.board_post_hook.as_ref(),
        &mut handlers,
    );
    let usage_store = rlm
        .usage_store
        .unwrap_or_else(|| Arc::new(super::usage_store::SessionUsageStore(session.clone())));
    // The daemon supplies the child-session host; an embedding without
    // one keeps the no-children behavior, whose self-rename appends the
    // session's own `session_info` name row.
    let subagent_host = rlm
        .subagent_host
        .unwrap_or_else(|| Arc::new(super::rlm_host::NoRlmChildren::new(session.clone())));
    let rlm_bridge = Arc::new(RlmHostBridge::new(
        agent_dir,
        rlm.model_registry,
        subagent_host,
        rlm.progress_note_emit,
    ));
    register_rlm_host_handlers(&mut handlers, &rlm_bridge);
    super::factory_host::register_factory_compile_host_handler(&mut handlers, agent_dir);
    super::factory_host::register_factory_check_host_handler(&mut handlers);
    if let Some(inbox) = &rlm.inbox {
        super::inbox::register_inbox_host_handlers(inbox, &mut handlers);
    }
    SessionKernelWiring {
        session,
        handlers,
        runtime,
        rlm: rlm_bridge,
        usage_store,
    }
}

/// Bundled skills whose kernel host requests are controller-backed: the
/// skill is model-visible only when its host request is registered (the
/// registry decides, like TS `_modelVisibleSkills` reads its controllers).
const CONTROLLER_BACKED_SKILLS: [(&str, &str); 3] = [
    // skills/agent-message sends `agent_message.send`.
    ("agent-message", "agent_message.send"),
    // skills/agent-observe sends `agent_observe.list`.
    ("agent-observe", "agent_observe.list"),
    // skills/rlm-heartbeat sends `rlm_heartbeat.create`.
    ("rlm-heartbeat", "rlm_heartbeat.create"),
];

/// The model-visible skill list for a final host-handler registry: a
/// controller-backed bundled skill whose host request is not registered
/// (print/RPC builds without that wiring) drops out.
#[must_use]
pub fn model_visible_skills(skills: Vec<Skill>, handlers: &HostRequestHandlers) -> Vec<Skill> {
    skills
        .into_iter()
        .filter(|skill| {
            !CONTROLLER_BACKED_SKILLS
                .iter()
                .any(|(name, request)| skill.name == *name && handlers.get(request).is_none())
        })
        .collect()
}

/// Kernel-side Python skill modules, pre-imported at bootstrap.
#[must_use]
pub fn kernel_python_skills(skills: &[Skill]) -> Vec<KernelPythonSkill> {
    get_python_skill_runtime_info(skills)
        .into_iter()
        .map(|info| KernelPythonSkill {
            name: info.name,
            import_name: info.import_name,
            package_path: info.package_path,
            pyproject_path: info.pyproject_path,
        })
        .collect()
}

/// Build the kernel provisioner for a session: host handlers for the goal/heartbeat bridge
/// plus the pre-imported skills. The session's agent dir is propagated into the kernel env
/// (`PRIME_AGENT_CODING_AGENT_DIR`): an embedding host whose ambient env differs must not
/// leak its own paths into the kernel (#109). A persistent session's artifact dir is
/// likewise propagated (`RLM_SESSION_DIR` + `RLM_HARNESS_STATE_DIR`), so kernel-side
/// harness writes land in the session-local store. The artifact dir is keyed by the
/// durable session id (the session file's stem), exported as `RLM_SESSION_ID` for the
/// persistent `bash()` shells' assignment. `RLM_DAEMONLESS` tells the kernel its session's
/// children live in this process (`--print`), so a factory run cannot outlive it. `cwd` is
/// the SESSION's working directory.
/// `shell_path` is the session-start-resolved kernel shell: an invalid `shellPath` fails
/// `create_session`, not the kernel boot.
#[allow(clippy::too_many_arguments)] // one wiring funnel, same style as AgentSession::from_session_arc
#[must_use]
pub fn kernel_provisioner(
    session_id: String,
    handlers: HostRequestHandlers,
    python_skills: Vec<KernelPythonSkill>,
    cwd: std::path::PathBuf,
    agent_dir: &std::path::Path,
    shell_path: Option<std::path::PathBuf>,
    command_prefix: Option<String>,
    websearch_env: Vec<(String, String)>,
    session_artifact_dir: Option<std::path::PathBuf>,
    cell_timeout_ms: Option<u64>,
    bash_await_timeout_ms: Option<u64>,
    cell_wake: Arc<crate::kernel::cell_wake::CellWake>,
    on_background_cell: Option<crate::kernel::shared::BackgroundCellCallback>,
    on_restore: Option<crate::kernel::provisioner::RestoreCallback>,
    on_background_work_settled: Option<crate::kernel::shared::BackgroundWorkSettledCallback>,
    on_unavailable_skills: Option<crate::kernel::provisioner::UnavailableSkillsCallback>,
    on_bootstrap_result: Option<crate::kernel::provisioner::KernelBootstrapResultHandler>,
    ready_gate: Option<crate::kernel::provisioner::KernelReadyGate>,
    daemonless: bool,
    refine_child: bool,
    context_search_policy: crate::settings::ContextSearchPolicy,
) -> Arc<KernelProvisioner> {
    let mut env = HashMap::with_capacity(4);
    env.insert(
        "PRIME_AGENT_CODING_AGENT_DIR".to_string(),
        agent_dir.to_string_lossy().to_string(),
    );
    // Always set: an unsaved session blanks an inherited id (a run started inside another
    // session's kernel), so its persistent shells never join that session.
    let rlm_session_id = session_artifact_dir
        .as_deref()
        .and_then(std::path::Path::file_name)
        .map(|id| id.to_string_lossy().to_string())
        .unwrap_or_default();
    env.insert("RLM_SESSION_ID".to_string(), rlm_session_id);
    // Always set too: a daemon kernel must not inherit a `--print` ancestor's flag.
    env.insert(
        "RLM_DAEMONLESS".to_string(),
        if daemonless { "1" } else { "" }.to_string(),
    );
    for (key, value) in [
        ("RLM_SESSION_DIR", session_artifact_dir.clone()),
        (
            "RLM_HARNESS_STATE_DIR",
            crate::refinement::get_local_harness_state_dir(session_artifact_dir.as_deref()),
        ),
    ] {
        if let Some(value) = value {
            env.insert(key.to_string(), value.to_string_lossy().to_string());
        }
    }
    // A refinement child proposes harness edits in its final message and
    // its parent commits them: the kernel's harness writes refuse.
    if refine_child {
        env.insert("RLM_HARNESS_READ_ONLY".to_string(), "1".to_string());
    }
    env.extend(websearch_env);
    if let Some(bash_await_timeout_ms) = bash_await_timeout_ms.filter(|ms| *ms > 0) {
        env.insert(
            "PRIME_AGENT_BASH_AWAIT_TIMEOUT_MS".to_string(),
            bash_await_timeout_ms.to_string(),
        );
    }
    // The `claude` policy attaches the context covering the files a cell
    // opened, which the kernel reports only when asked.
    match context_search_policy {
        crate::settings::ContextSearchPolicy::Default => {}
        crate::settings::ContextSearchPolicy::Claude => {
            env.insert("PRIME_AGENT_TRACK_FILE_OPENS".to_string(), "1".to_string());
        }
    }
    Arc::new(KernelProvisioner::new(
        cwd,
        IpythonKernelProvisionerOptions {
            python: None,
            env,
            command_prefix,
            shell_path,
            session_id: Some(session_id),
            host_handlers: handlers,
            python_skills,
            // Only persistent sessions (which have an artifact dir) get
            // a revivable snapshot (TS `snapshotDir`).
            snapshot_dir: session_artifact_dir,
            // The installation's owner-only snapshot MAC key, resolved from
            // THIS session's agent dir (not the host process's ambient
            // default): a session opened under a custom agent directory
            // keeps signing and verifying with its own installation key.
            snapshot_mac_key: Some(
                agent_dir.join(crate::kernel::snapshot_mac::SNAPSHOT_MAC_KEY_NAME),
            ),
            // The engine-resolved default cell wait budget (`None`: daemonless;
            // the runtime bootstrap and state ops never arm it).
            cell_timeout_ms,
            cell_wake: Some(cell_wake),
            on_background_cell,
            ready_gate,
            on_restore,
            on_background_work_settled,
            on_unavailable_skills,
            on_bootstrap_result,
        },
    ))
}

/// The websearch skill's kernel env, only when a websearch skill is loaded:
/// the selected provider (`PRIME_AGENT_WEBSEARCH_PROVIDER`, so the settings
/// choice stays host-side) and, per TS `_addWebsearchKeyEnv`
/// (agent-session.ts:11137-11158), the provider's stored key under its env
/// var when the ambient env does not already carry a nonblank one and the
/// stored credential is an api key that resolves non-empty. The websearch
/// skill's own `!command` key refs cannot resolve in-kernel, so the host
/// resolves them here; the caller reads the credential and runs this off the
/// async runtime, because a `!command` key can block.
#[must_use]
pub(crate) fn websearch_env(
    skills: &[Skill],
    provider: crate::settings::WebSearchProvider,
    credential: Option<crate::auth::AuthCredential>,
) -> Vec<(String, String)> {
    if !skills.iter().any(|skill| skill.name == "websearch") {
        return Vec::new();
    }
    let mut env = vec![(
        "PRIME_AGENT_WEBSEARCH_PROVIDER".to_string(),
        provider.id().to_string(),
    )];
    if std::env::var(provider.api_key_env()).is_ok_and(|value| !value.trim().is_empty()) {
        return env;
    }
    let key = match credential {
        Some(crate::auth::AuthCredential::ApiKey { key, .. }) => {
            crate::auth::resolve_config_value::resolve_config_value(&key)
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        }
        _ => None,
    };
    if let Some(key) = key {
        env.push((provider.api_key_env().to_string(), key));
    }
    env
}

impl IpythonKernelProvisioner for KernelProvisioner {
    fn ensure(
        &self,
        on_progress: Option<crate::tools::ipython::BootstrapProgressHandler>,
        signal: Option<crate::tools::tool_definition::AbortSignal>,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<Box<dyn KernelExecutor>>> + Send>> {
        let this = self.clone();
        Box::pin(async move {
            // The tool contract uses the raw cancellation token; the kernel
            // wraps it in its own abort signal.
            let signal = signal.map(crate::kernel::cancellation::AbortSignal::from_token);
            let manager = this.ensure(on_progress, signal).await?;
            let cell_timeout_ms = this.cell_timeout_ms();
            let cell_wake = this.cell_wake();
            let on_background_cell = this.on_background_cell();
            Ok(Box::new(KernelManagerExecutor {
                manager,
                cell_timeout_ms,
                cell_wake,
                on_background_cell,
            }) as Box<dyn KernelExecutor>)
        })
    }

    fn kill(&self) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        let this = self.clone();
        Box::pin(async move { this.kill_and_wait().await })
    }

    fn stop_cell(&self, cell_id: &str) -> Pin<Box<dyn Future<Output = CellStop> + Send>> {
        let manager = self.manager();
        let cell_id = cell_id.to_string();
        Box::pin(async move {
            let Some(manager) = manager else {
                return CellStop::NotRunning;
            };
            if !manager.stop_detached_execution(&cell_id).await {
                return CellStop::NotRunning;
            }
            if manager.retired_for_ignored_interrupt() {
                CellStop::KernelRetired
            } else {
                CellStop::Stopped
            }
        })
    }

    fn take_kernel_restart_note(&self) -> bool {
        self.take_kernel_restart_note()
    }

    fn has_background_work(&self) -> bool {
        self.background_work_count() > 0
    }
}

/// Adapts the kernel manager to the ipython tool's executor contract.
struct KernelManagerExecutor {
    manager: crate::kernel::manager::ReplKernelManager,
    /// The session's default cell wait budget (`None`: never armed; `0`: disabled).
    cell_timeout_ms: Option<u64>,
    /// The session's shared cell wake (`None`: waits never end early).
    cell_wake: Option<Arc<crate::kernel::cell_wake::CellWake>>,
    /// Receives auto-backgrounded cells' late completions (`None`: dropped).
    on_background_cell: Option<crate::kernel::shared::BackgroundCellCallback>,
}

impl KernelExecutor for KernelManagerExecutor {
    fn execute(
        &self,
        code: &str,
        options: KernelExecuteOptions,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<crate::tools::ipython::ExecuteResult>> + Send>>
    {
        let manager = self.manager.clone();
        let code = code.to_string();
        let signal = options.signal;
        let on_stream: Option<crate::kernel::shared::StreamCallback> =
            options.on_stream.map(|cb| {
                let forwarded: crate::kernel::shared::StreamCallback = Arc::new(
                    move |chunk: &str, stream: crate::kernel::shared::StreamName| {
                        let name = match stream {
                            crate::kernel::shared::StreamName::Stdout => "stdout",
                            crate::kernel::shared::StreamName::Stderr => "stderr",
                        };
                        cb(chunk, name);
                    },
                );
                forwarded
            });
        let on_late_sent_agent_message = options.on_late_sent_agent_message;
        // The session decides whether cells are budgeted at all; the model's
        // per-call `timeout` only replaces the default budget.
        let cell_timeout_ms = self
            .cell_timeout_ms
            .filter(|ms| *ms > 0)
            .map(|default_ms| options.timeout_ms.unwrap_or(default_ms));
        let cell_wake = self.cell_wake.clone();
        let on_background_cell = self.on_background_cell.clone();
        Box::pin(async move {
            let result = manager
                .execute(
                    &code,
                    crate::kernel::shared::ExecuteOptions {
                        signal: signal.map(crate::kernel::cancellation::AbortSignal::from_token),
                        on_stream,
                        on_late_sent_agent_message,
                        cell_timeout_ms,
                        wake: cell_wake,
                        on_background_cell,
                        ..Default::default()
                    },
                )
                .await?;
            Ok(convert_execute_result(result))
        })
    }
}

/// Whether the cell time limit arms for this session: it arms exactly when a
/// lane can deliver an auto-backgrounded cell's completion — the embedding's
/// own `on_background_cell` sink (the daemon worker), or the in-process
/// notice lane the engine defaults for a daemonless embedding with a wake
/// (the print host). #3523's unbounded over-limit cell stays only where no
/// lane exists at all (a daemonless embedding with neither sink nor wake):
/// detaching there would silently drop the completion. `0` is the explicit
/// disable and still reaches the executor as an armed zero budget.
pub(crate) fn arm_cell_timeout_ms(
    on_background_cell: Option<&crate::kernel::shared::BackgroundCellCallback>,
    settings_ms: u64,
) -> Option<u64> {
    on_background_cell.is_some().then_some(settings_ms)
}

fn convert_status(
    status: crate::kernel::shared::ExecuteStatus,
) -> crate::tools::ipython::ExecuteStatus {
    match status {
        crate::kernel::shared::ExecuteStatus::Ok => crate::tools::ipython::ExecuteStatus::Ok,
        crate::kernel::shared::ExecuteStatus::Error => crate::tools::ipython::ExecuteStatus::Error,
        crate::kernel::shared::ExecuteStatus::Aborted => {
            crate::tools::ipython::ExecuteStatus::Aborted
        }
    }
}

/// The ONE kernel-to-tool settled-result conversion: the foreground tool
/// result and the background completion notice both compose through it,
/// so the two lanes share one result shape and one formatter.
pub(crate) fn convert_execute_result(
    result: crate::kernel::shared::ExecuteResult,
) -> crate::tools::ipython::ExecuteResult {
    crate::tools::ipython::ExecuteResult {
        status: convert_status(result.status),
        stdout: result.stdout,
        stderr: result.stderr,
        result: result.result,
        duration_ms: Some(result.duration_ms),
        background_output: result.background_output,
        error: result.error.map(|error| KernelErrorInfo {
            ename: error.ename,
            evalue: error.evalue,
            traceback: error.traceback,
        }),
        attachments: result
            .attachments
            .unwrap_or_default()
            .into_iter()
            .map(|attachment| KernelAttachment {
                mime_type: attachment.mime_type,
                data: attachment.data,
                path: attachment.path,
            })
            .collect(),
        diffs: result.diffs.unwrap_or_default(),
        sent_agent_messages: result.sent_agent_messages.unwrap_or_default(),
        bash_commands: result.bash_commands,
        transcript_reads: result.transcript_reads.unwrap_or_default(),
        inbox_messages: result.inbox_messages.unwrap_or_default(),
        detached: result.detached,
        ended_turn: result.ended_turn,
        opened_paths: result.opened_paths,
    }
}

/// Build the ipython tool options for a wired kernel provisioner.
#[must_use]
pub fn ipython_tool_options(
    provisioner: Arc<KernelProvisioner>,
    on_late_sent_agent_message: Option<crate::tools::ipython::LateSentAgentMessageHandler>,
    spin_detector: Option<crate::tools::busy_wait::BusyWaitSpinDetectorHandle>,
) -> IpythonToolOptions {
    IpythonToolOptions {
        provisioner,
        on_late_sent_agent_message,
        spin_detector,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cron::store::AgentCronJobStore;
    use crate::kernel::shared::{host_handler, HostRequestHandlers};
    use serde_json::Value;

    fn cron_wiring(dir: &std::path::Path) -> KernelCronWiring {
        KernelCronWiring {
            store: Arc::new(AgentCronJobStore::new(dir.join("jobs.json"))),
            binding: None,
            mutation_hook: None,
        }
    }

    /// An engine build without cron wiring (print/RPC) serves no
    /// `rlm_heartbeat.*` requests: no scheduler fires the jobs they create.
    #[test]
    fn without_cron_wiring_the_rlm_heartbeat_handlers_stay_unregistered() {
        let dir = tempfile::tempdir().unwrap();
        let session = SessionManager::in_memory(dir.path());
        let wiring = wire_session_runtime(session, dir.path(), RlmWiring::default(), None, None);
        assert!(wiring.handlers.get("rlm_heartbeat.create").is_none());
        assert!(wiring.handlers.get("rlm_heartbeat.list").is_none());
        // The goal surface needs no scheduler and stays registered.
        assert!(wiring.handlers.get("goal.get").is_some());
    }

    #[test]
    fn with_cron_wiring_the_rlm_heartbeat_handlers_register() {
        let dir = tempfile::tempdir().unwrap();
        let session = SessionManager::in_memory(dir.path());
        let wiring = wire_session_runtime(
            session,
            dir.path(),
            RlmWiring::default(),
            None,
            Some(cron_wiring(dir.path())),
        );
        assert!(wiring.handlers.get("rlm_heartbeat.create").is_some());
    }

    fn skill_named(name: &str) -> crate::skills::Skill {
        use crate::skills::{create_synthetic_source_info, SkillKind, SourceScope};
        crate::skills::Skill {
            name: name.to_string(),
            description: "a skill".to_string(),
            file_path: std::path::PathBuf::from("/skills/SKILL.md"),
            base_dir: std::path::PathBuf::from("/skills"),
            source_info: create_synthetic_source_info("/skills", "user", SourceScope::User, None),
            disable_model_invocation: false,
            kind: SkillKind::Markdown,
            python: None,
        }
    }

    /// A controller-backed bundled skill whose host request is not
    /// registered drops out; the registered ones and plain skills stay.
    #[test]
    fn model_visible_skills_follow_the_handler_registry() {
        let skills = vec![
            skill_named("agent-message"),
            skill_named("agent-observe"),
            skill_named("rlm-heartbeat"),
            skill_named("websearch"),
        ];
        let mut handlers = HostRequestHandlers::default();
        handlers.register(
            "agent_message.send",
            host_handler(|_payload| Box::pin(async { Ok(Value::Null) })),
        );
        let visible = model_visible_skills(skills, &handlers);
        let names: Vec<&str> = visible.iter().map(|skill| skill.name.as_str()).collect();
        assert_eq!(names, ["agent-message", "websearch"]);

        handlers.register(
            "agent_observe.list",
            host_handler(|_payload| Box::pin(async { Ok(Value::Null) })),
        );
        handlers.register(
            "rlm_heartbeat.create",
            host_handler(|_payload| Box::pin(async { Ok(Value::Null) })),
        );
        let visible = model_visible_skills(
            vec![
                skill_named("agent-message"),
                skill_named("agent-observe"),
                skill_named("rlm-heartbeat"),
            ],
            &handlers,
        );
        assert_eq!(visible.len(), 3);
    }

    /// A rename mid-session is reflected on later board posts: the board
    /// author resolves per request off the live session manager, not the
    /// name captured at wiring time.
    #[tokio::test]
    async fn board_author_follows_a_rename() {
        use crate::kernel::shared::HostRequestPayload;
        use serde_json::json;

        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("agent").join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let mut manager = SessionManager::persisted(dir.path(), &sessions);
        manager.new_session(&crate::session::manager::NewSessionOptions::default());
        manager.flush_now().unwrap();
        let session_id = manager.get_session_id().to_string();
        let wiring = wire_session_runtime(manager, dir.path(), RlmWiring::default(), None, None);
        let post = wiring
            .handlers
            .get("rlm.board.post")
            .expect("the board handlers register")
            .clone();

        // An unnamed session's posts carry the session id as the author.
        let first = post(HostRequestPayload {
            data: json!({ "topic": "ops", "message": "before the rename" }),
        })
        .await
        .unwrap();
        assert_eq!(first["post"]["author"], json!(session_id));

        // `rlm.rename` appends the session-info name row the resolver reads.
        wiring
            .session
            .lock()
            .await
            .append_session_info("renamed")
            .unwrap();
        let second = post(HostRequestPayload {
            data: json!({ "topic": "ops", "message": "after the rename" }),
        })
        .await
        .unwrap();
        assert_eq!(second["post"]["author"], json!("renamed"));

        // The daemon-worker shape: a pathless engine manager over a
        // durable file whose `session_info` row the worker's rename wrote
        // directly (the manager never sees it) — the durable row answers.
        let durable = sessions.join("worker-session.jsonl");
        std::fs::copy(
            wiring.session.lock().await.get_session_file().unwrap(),
            &durable,
        )
        .unwrap();
        let mut worker_manager = SessionManager::in_memory_in_session_dir(dir.path(), &sessions);
        worker_manager.new_session(&crate::session::manager::NewSessionOptions {
            id: Some(session_id.clone()),
            ..Default::default()
        });
        let worker_wiring = wire_session_runtime(
            worker_manager,
            dir.path(),
            RlmWiring {
                board_log_path: Some(durable.clone()),
                ..Default::default()
            },
            None,
            None,
        );
        let worker_post = worker_wiring
            .handlers
            .get("rlm.board.post")
            .unwrap()
            .clone();
        let third = worker_post(HostRequestPayload {
            data: json!({ "topic": "ops", "message": "from the worker" }),
        })
        .await
        .unwrap();
        assert_eq!(third["post"]["author"], json!("renamed"));
        // The worker's own rename writes only the durable row.
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&durable)
            .unwrap();
        std::io::Write::write_all(
            &mut file,
            br#"{"type":"session_info","id":"n1","timestamp":"t","name":"worker-renamed"}"#,
        )
        .unwrap();
        std::io::Write::write_all(&mut file, b"\n").unwrap();
        let fourth = worker_post(HostRequestPayload {
            data: json!({ "topic": "ops", "message": "after the worker rename" }),
        })
        .await
        .unwrap();
        assert_eq!(fourth["post"]["author"], json!("worker-renamed"));
    }

    #[test]
    fn cell_timeout_arms_exactly_when_a_completion_lane_exists() {
        // T-0328: the budget keys on a deliverable completion lane, not on
        // the daemon flag — the daemonless print host's in-process lane
        // arms it too, while a daemonless embedding with no lane (no
        // `on_background_cell` sink) keeps #3523's unbounded cell.
        let sink: crate::kernel::shared::BackgroundCellCallback = Arc::new(|_| {});
        assert_eq!(arm_cell_timeout_ms(Some(&sink), 60_000), Some(60_000));
        assert_eq!(arm_cell_timeout_ms(None, 60_000), None);
        // A zero setting is the explicit disable: it must reach the
        // executor as an armed zero budget, not fall back to a default.
        assert_eq!(arm_cell_timeout_ms(Some(&sink), 0), Some(0));
    }
}
