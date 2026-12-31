//! The headless print runtime: single-shot prompt -> answer over the pa-core
//! session engine with a real pa-ai provider.

use std::sync::Arc;

use pa_agent::types::Model as AgentModel;
use pa_core::session::discovery::{
    find_most_recent_session_for_cwd, resolve_session_path, ResolvedSession, SessionSelectorError,
};
use pa_types::ai::Model;
use tokio::sync::Notify;

use crate::headless_autonomous::{autonomous_runtime_config, HeadlessAutonomous};
use crate::mode::{AppMode, MissingSubsystem, RunOptions};
use pa_agent::stream::{LlmContext, StreamFn, StreamRequestOptions};
use pa_core::session_engine::goal_continuation::{ContinuationTrigger, GoalContinuationDecision};
use pa_core::session_engine::provider_adapter::{
    image_downgrade_hook, json_round_trip, map_thinking_level,
    stream_once_with_image_downgrade_hook, switchable_stream_fn, ProviderTarget,
};
use pa_core::session_engine::session_events::agent_event_json;

pub struct PrintRuntime;

impl crate::mode::Runtime for PrintRuntime {
    fn run(&self, options: &RunOptions) -> Result<i32, MissingSubsystem> {
        if options.list_models.is_some() {
            return match crate::list_models::run(options) {
                Ok(code) => Ok(code),
                Err(message) => {
                    eprintln!("Error: {message}");
                    Ok(1)
                }
            };
        }
        match options.app_mode {
            // Runtime failures print themselves and exit non-zero; the typed
            // MissingSubsystem channel stays reserved for unwired subsystems.
            AppMode::Print | AppMode::Json => match run_print_mode(options) {
                Ok(code) => Ok(code),
                Err(message) => {
                    eprintln!("Error: {message}");
                    Ok(1)
                }
            },
            AppMode::Interactive => match crate::interactive_mode::run_interactive_mode(options) {
                Ok(code) => Ok(code),
                Err(error) => {
                    eprintln!("Error: {error:#}");
                    Ok(1)
                }
            },
            AppMode::Daemon => {
                match crate::daemon_mode::run_daemon_mode(options.daemon_socket.as_deref()) {
                    Ok(code) => Ok(code),
                    Err(error) => {
                        eprintln!("Error: {error:#}");
                        Ok(1)
                    }
                }
            }
            // ACP mode: a thin JSON-RPC stdio transport over a daemon
            // session.
            AppMode::Acp => match run_acp_mode(options) {
                Ok(code) => Ok(code),
                Err(error) => {
                    eprintln!("Error: {error:#}");
                    Ok(1)
                }
            },
            AppMode::A2a => match run_a2a_mode(options) {
                Ok(code) => Ok(code),
                Err(error) => {
                    eprintln!("Error: {error:#}");
                    Ok(1)
                }
            },
            AppMode::Rpc => match run_rpc_mode(options) {
                Ok(code) => Ok(code),
                Err(error) => {
                    eprintln!("Error: {error:#}");
                    Ok(1)
                }
            },
        }
    }
}

/// The ACP headless mode (TS main.ts, `useDaemonClient`): ensure a
/// supervisor is listening (spawning one detached), create the daemon
/// session the CLI session flags select, and serve the ACP surface over it
/// until the client disconnects. Any startup failure is an `Error:` exit 1
/// before the first ACP frame.
fn run_acp_mode(options: &RunOptions) -> Result<i32, String> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    rt.block_on(acp_mode_main(options))
}

async fn acp_mode_main(options: &RunOptions) -> Result<i32, String> {
    // The disclosure prints on the ACP client's stderr before any
    // transport starts (TS pushes the daemon-created session's diagnostics
    // to the client; the Rust stderr surface prints it here).
    crate::telemetry_notice::print_if_due(&options.config);
    // Flag > env > default: the same `PRIME_AGENT_DAEMON_SOCKET` contract
    // as every other mode (the `prime-agent` launcher written by
    // install-rust.sh pins that env, so the ACP path must honor it or it
    // would target the TypeScript default socket and treat the schema
    // mismatch as a stale daemon).
    let socket_path = crate::config::resolve_daemon_socket_path(options.daemon_socket.as_deref());
    crate::interactive_mode::ensure_daemon_running(&socket_path, &options.config.cwd)
        .await
        .map_err(|error| format!("{error:#}"))?;
    let (actual_cwd, create) = headless_daemon_create(options)?;
    pa_daemon::acp::daemon::run_daemon_attached_acp_mode(pa_daemon::acp::daemon::DaemonAcpOptions {
        socket_path,
        actual_cwd,
        product_version: crate::config::version().to_string(),
        create,
    })
    .await
    .map_err(|error| format!("{error:#}"))
}

/// The `--mode a2a` server: resolve the bearer token, ensure a supervisor
/// is listening, and serve until a signal or the daemon goes away.
fn run_a2a_mode(options: &RunOptions) -> Result<i32, String> {
    if options.session.fork.is_some()
        || options.session.resume.is_some()
        || options.session.resume_bare
        || options.session.continue_recent
    {
        return Err(
            "--mode a2a gives every conversation its own session; --fork, --resume, and --continue do not apply"
                .to_string(),
        );
    }
    // The token leaves the environment before the runtime starts threads:
    // the supervisor spawn and every worker's launch env read it.
    let configured = std::env::var(crate::config::ENV_A2A_TOKEN)
        .ok()
        .map(|token| token.trim().to_string())
        .filter(|token| !token.is_empty());
    std::env::remove_var(crate::config::ENV_A2A_TOKEN);
    // A single token is one implicit client.
    let single = |token: String| std::collections::BTreeMap::from([("default".to_string(), token)]);
    let (clients, minted_token_dir) = match (&options.a2a.clients_file, configured) {
        (Some(_), Some(_)) => {
            return Err(format!(
                "--a2a-clients and {} both name the A2A clients; set one",
                crate::config::ENV_A2A_TOKEN
            ))
        }
        (Some(path), None) => {
            let text = std::fs::read_to_string(path)
                .map_err(|error| format!("reading --a2a-clients {path}: {error}"))?;
            let clients = serde_json::from_str(&text).map_err(|error| {
                format!(
                    "--a2a-clients {path} must be a JSON object of client name to token: {error}"
                )
            })?;
            (clients, None)
        }
        (None, Some(token)) => (single(token), None),
        (None, None) => (
            single(format!(
                "{}{}",
                uuid::Uuid::new_v4().simple(),
                uuid::Uuid::new_v4().simple()
            )),
            Some(options.config.agent_dir.clone()),
        ),
    };
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    rt.block_on(async {
        crate::telemetry_notice::print_if_due(&options.config);
        let socket_path =
            crate::config::resolve_daemon_socket_path(options.daemon_socket.as_deref());
        crate::interactive_mode::ensure_daemon_running(&socket_path, &options.config.cwd)
            .await
            .map_err(|error| format!("{error:#}"))?;
        let (_, create) = headless_daemon_create(options)?;
        pa_daemon::a2a::run_daemon_attached_a2a_mode(pa_daemon::a2a::A2aOptions {
            socket_path,
            bind_host: options
                .a2a
                .host
                .clone()
                .unwrap_or_else(|| "127.0.0.1".to_string()),
            bind_port: options.a2a.port.unwrap_or(7800),
            clients,
            minted_token_dir,
            max_contexts: options.a2a.max_contexts.unwrap_or(64),
            public_url: options.a2a.public_url.clone(),
            product_version: crate::config::version().to_string(),
            create,
        })
        .await
        .map_err(|error| format!("{error:#}"))
    })
}

/// The headless daemon session's create for ACP and print (TS main.ts
/// `defaultSessionConfig` and the startup create): the session the flags
/// select, plus the session's cwd. The worker opens and leases the selected file
/// itself. TS `isClientOwnedDaemonSession`: an ACP session is client-owned
/// only for `--no-session`; a print session always is, so it ends with
/// the run.
pub(crate) fn headless_daemon_create(
    options: &RunOptions,
) -> Result<(std::path::PathBuf, pa_types::daemon::DaemonCommand), String> {
    use pa_types::daemon::DaemonSessionLifecycle;
    let config = &options.config;
    let session_dir = replacement_session_dir(options);
    let resident = matches!(options.app_mode, AppMode::Acp | AppMode::A2a);
    let lifecycle = if resident && !options.session.no_session {
        DaemonSessionLifecycle::Resident
    } else {
        DaemonSessionLifecycle::ClientOwned
    };
    let (cwd, session_path) = if options.session.no_session {
        (config.cwd.clone(), None)
    } else {
        match select_headless_session(options)? {
            HeadlessSession::Fork(source) => {
                let fork = pa_core::session::manager::SessionManager::fork_from(
                    &source,
                    &config.cwd,
                    &session_dir,
                )?;
                (
                    config.cwd.clone(),
                    fork.get_session_file().map(std::path::Path::to_path_buf),
                )
            }
            HeadlessSession::Open(path) => (
                stored_session_cwd(&path, &config.cwd, explicit_cwd_override(options))?,
                Some(path),
            ),
            HeadlessSession::Fresh => (config.cwd.clone(), None),
        }
    };
    // The CLI session flags, under the TS `runtimeConfigFromArgs`
    // names.
    let mut create_config = serde_json::json!({
        "cwd": cwd.display().to_string(),
        "sessionDir": session_dir.display().to_string(),
        // The telemetry execution mode (TS main.ts `executionMode: appMode`).
        "executionMode": options.app_mode.as_str(),
    });
    if let Some(provider) = &config.provider {
        create_config["provider"] = serde_json::json!(provider);
    }
    if let Some(model) = &config.model {
        create_config["model"] = serde_json::json!(model);
    }
    // ACP and A2A keep `--api-key` off their resident creates, whose config
    // is persisted; the run-scoped print session carries it like the
    // interactive create.
    if !resident {
        if let Some(api_key) = &config.api_key {
            create_config["apiKey"] = serde_json::json!(api_key);
        }
    }
    if let Some(thinking) = config.thinking {
        create_config["thinking"] = serde_json::json!(thinking.wire_name());
    }
    if let Some(effort) = config.subagent_effort {
        create_config["subagentEffort"] = serde_json::json!(effort.wire_name());
    }
    if let Some(system_prompt) = &config.system_prompt {
        create_config["systemPrompt"] = serde_json::json!(system_prompt);
    }
    if !config.append_system_prompt.is_empty() {
        create_config["appendSystemPrompt"] = serde_json::json!(config.append_system_prompt);
    }
    for (key, paths) in [
        ("skills", &config.skills),
        ("promptTemplates", &config.prompt_templates),
    ] {
        if !paths.is_empty() {
            create_config[key] = paths
                .iter()
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>()
                .into();
        }
    }
    if let Some(autonomous) = &config.autonomous {
        create_config["autonomous"] = serde_json::json!(autonomous_runtime_config(autonomous));
    }
    // Verification seam (the interactive mode's contract): a scripted daemon
    // session from a script FILE path. The product never sets it.
    if let Some(script) = std::env::var_os("PRIME_AGENT_FAUX_SCRIPT") {
        create_config["script"] = serde_json::Value::String(script.to_string_lossy().to_string());
    }
    // Verification seam (the TS child runtime inherits the parent's
    // `sessionConfig`): a scripted parent session's children run this script
    // FILE. The product never sets it.
    if let Some(child_script) = std::env::var_os("PRIME_AGENT_FAUX_CHILD_SCRIPT") {
        create_config["childScript"] =
            serde_json::Value::String(child_script.to_string_lossy().to_string());
    }
    // TS main.ts `launchEnv` (:1092 via the daemon-client create): the
    // client's own environment travels on the create so the session's
    // worker runs in the environment of the terminal that invoked it,
    // not the daemon's boot environment.
    let launch_env = {
        let env = pa_types::daemon::launch_env::collect_process_launch_env();
        (!env.is_empty()).then_some(env)
    };
    let create = pa_types::daemon::DaemonCommand::Create {
        id: None,
        session_path: session_path.map(|path| path.display().to_string()),
        continue_recent: None,
        no_session: options.session.no_session.then_some(true),
        name: None,
        config: Some(create_config),
        telemetry_disabled: crate::mode::create_telemetry_disabled(config),
        runtime_metadata: None,
        lifecycle: Some(lifecycle),
        env: None,
        launch_env,
        rest: serde_json::Map::default(),
    };
    Ok((cwd, create))
}

fn run_rpc_mode(options: &RunOptions) -> Result<i32, String> {
    // The RPC future chain is deep enough that a debug build overflows a
    // Windows main thread's default 1 MiB stack (Unix defaults to 8 MiB)
    // before the first response; drive the runtime on a thread with the
    // Unix-sized stack instead.
    let options = options.clone();
    let worker = std::thread::Builder::new()
        .stack_size(8 * 1024 * 1024)
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .map_err(|error| error.to_string())?;
            rt.block_on(rpc_mode_main(&options))
        })
        .map_err(|error| format!("could not start the rpc mode thread: {error}"))?;
    worker.join().map_err(|panic| {
        let reason = panic
            .downcast_ref::<&str>()
            .map(|message| (*message).to_string())
            .or_else(|| panic.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "unknown panic".to_string());
        format!("the rpc mode thread panicked: {reason}")
    })?
}

async fn rpc_mode_main(options: &RunOptions) -> Result<i32, String> {
    let config = &options.config;
    let mut initial_lease = None;
    let parts = build_headless_engine_parts(options, "rpc", &mut initial_lease).await?;
    if let Some(goal) = &config.initial_goal {
        parts
            .engine
            .seed_initial_goal(&goal.objective, goal.token_budget.map(u64::from))
            .await
            .map_err(|error| format!("{error:#}"))?;
    }
    let factory = rpc_engine_factory(options);
    let mut engine_handle = pa_daemon::rpc::session::RpcEngineHandle::from(parts);
    engine_handle.session_lease = initial_lease;
    let exit_code = pa_daemon::rpc::run_rpc_mode(pa_daemon::rpc::RpcOptions {
        engine: engine_handle,
        engine_factory: Some(factory),
        cwd: config.cwd.clone(),
        agent_dir: config.agent_dir.clone(),
        autonomous_config: options
            .config
            .autonomous
            .as_ref()
            .map(autonomous_runtime_config),
    })
    .await
    .map_err(|error| format!("{error:#}"))?;
    Ok(exit_code)
}

/// The engine-replacement seam the RPC mode's `new_session`/`switch_session`/
/// `fork` commands drive: pa-cli owns the assembly, the mode owns the swap.
fn rpc_engine_factory(options: &RunOptions) -> pa_daemon::rpc::session::RpcEngineFactory {
    let options = options.clone();
    std::sync::Arc::new(move |request| {
        let mut options = options.clone();
        // The replacement sessions ignore the CLI's session-selection flags.
        options.session.resume = None;
        options.session.resume_bare = false;
        options.session.continue_recent = false;
        options.session.fork = None;
        Box::pin(async move {
            let (manager, opened_lease) = match &request {
                pa_daemon::rpc::session::RpcEngineRequest::New {
                    parent_session,
                    cwd,
                } => {
                    let session_dir = replacement_session_dir(&options);
                    // The active session's cwd when the command passed one, else the CLI startup
                    // directory.
                    let cwd = cwd.clone().unwrap_or_else(|| options.config.cwd.clone());
                    let manager = match parent_session {
                        Some(parent) => {
                            let mut manager = pa_core::session::manager::SessionManager::persisted(
                                &cwd,
                                &session_dir,
                            );
                            manager.new_session(&pa_core::session::manager::NewSessionOptions {
                                parent_session: Some(parent.clone()),
                                ..Default::default()
                            });
                            manager
                        }
                        None => {
                            pa_core::session::manager::SessionManager::persisted(&cwd, &session_dir)
                        }
                    };
                    // The fresh session's file is leased BEFORE the replacement can write it.
                    let lease = pa_daemon::lease::acquire_runtime_session_lease(
                        manager
                            .get_session_file()
                            .expect("a fresh session knows its file"),
                        &options.config.agent_dir,
                    )
                    .map_err(|error| format!("{error:#}"))?;
                    (manager, Some(lease))
                }
                pa_daemon::rpc::session::RpcEngineRequest::Open {
                    session_path,
                    reuse_lease,
                    ..
                } => {
                    let session_dir = replacement_session_dir(&options);
                    let cwd = options.config.cwd.clone();
                    // A same-path reopen skips the guard (the session layer adopted it).
                    let lease = if *reuse_lease {
                        None
                    } else {
                        // The guard dials the daemon socket through the
                        // blocking transport and takes the session lease, so
                        // it must run off the async worker: on Windows a
                        // nested `Runtime::block_on` in the connect path
                        // panics the RPC runtime (discussion #4594).
                        let socket = options.daemon_socket.clone();
                        let guarded_path = session_path.clone();
                        Some(
                            tokio::task::spawn_blocking(move || {
                                session_open_guard(socket.as_deref(), &guarded_path)
                            })
                            .await
                            .map_err(|error| {
                                format!("the session open guard task failed: {error}")
                            })??,
                        )
                    };
                    // RPC sessions serve `get_session_stats` via synchronous
                    // `get_branch(None)`, which requires a full (unwindowed) manager.
                    let manager = open_session_file(session_path, &session_dir, &cwd, None, false)?;
                    // The replacement ADOPTS the opened session's own cwd: tools,
                    // settings, and file work run against the session's repository.
                    options.config.cwd = manager.get_cwd().to_path_buf();
                    (manager, lease)
                }
            };
            let kernel_ready_gate = match &request {
                pa_daemon::rpc::session::RpcEngineRequest::Open { ready_gate, .. } => {
                    ready_gate.clone()
                }
                pa_daemon::rpc::session::RpcEngineRequest::New { .. } => None,
            };
            let engine = build_engine(
                &options,
                faux_script_env()?.as_ref(),
                Some(manager),
                "rpc",
                &HeadlessEmbedding::Rpc { kernel_ready_gate },
            )
            .await?;
            let mut handle = pa_daemon::rpc::session::RpcEngineHandle::from(engine);
            handle.session_lease = opened_lease;
            Ok(handle)
        })
    })
}

fn replacement_session_dir(options: &RunOptions) -> std::path::PathBuf {
    options
        .session
        .session_dir
        .clone()
        .unwrap_or_else(|| options.config.agent_dir.join("sessions"))
}

impl From<HeadlessEngine> for pa_daemon::rpc::session::RpcEngineHandle {
    fn from(parts: HeadlessEngine) -> Self {
        Self {
            engine: std::sync::Arc::new(parts.engine),
            model: parts.model,
            api_key: parts.api_key,
            provider_target: parts.provider_target,
            bash_wake: parts
                .rpc_bash_wake
                .expect("the RPC embedding builds its background-bash wake handle"),
            session_lease: None,
        }
    }
}

fn run_print_mode(options: &RunOptions) -> Result<i32, String> {
    // TS main.ts `useDaemonClient`: with a daemon running, print drives a
    // daemon session, so the daemon holds the session lease and family
    // peers list and message it; without one, print stays daemonless. Two
    // inputs the daemon create cannot carry keep the run daemonless:
    // `--goal`, and the inline faux script of the in-process verification
    // seam (the daemon seam takes a script file).
    if options.config.initial_goal.is_none()
        && std::env::var_os("PRIME_AGENT_FAUX_SCRIPT").is_none()
    {
        if let Some(exit_code) = crate::print_daemon::run_print_mode_via_daemon(options)? {
            return Ok(exit_code);
        }
    }
    with_print_runtime(options, |options, lease| {
        Box::pin(print_mode_main(options, lease))
    })
}

/// Own the print lease through runtime shutdown, including errors and unwinding.
/// The operation seam lets the regression exercise a writer pending at shutdown.
fn with_print_runtime<Context>(
    context: &Context,
    run: impl for<'a> FnOnce(
        &'a Context,
        &'a mut Option<pa_daemon::lease::SessionLease>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<i32, String>> + 'a>,
    >,
) -> Result<i32, String> {
    // Declared first so unwinding also stops all runtime tasks before release.
    let mut lease = None;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    let result = rt.block_on(run(context, &mut lease));
    // Runtime Drop joins blocking writers and cancels async host tasks. Engine
    // Drop alone cannot do that: detached host requests retain session writers.
    drop(rt);
    result
}

async fn print_mode_main(
    options: &RunOptions,
    lease: &mut Option<pa_daemon::lease::SessionLease>,
) -> Result<i32, String> {
    // `print` or `json`: the telemetry execution mode is the app mode (TS
    // main.ts `executionMode: appMode`).
    crate::telemetry_notice::print_if_due(&options.config);
    let (session_manager, opened_lease) = select_session_manager_with_lease(options).await?;
    *lease = opened_lease;
    let mut session_manager = session_manager.unwrap_or_else(|| {
        pa_core::session::manager::SessionManager::in_memory(&options.config.cwd)
    });
    // The print root's inline-subagent node: the quiescence drive, the
    // host, and the messaging controller all hang off it. The faux
    // script (when scripted) rides the recipe down to every child.
    let faux = faux_script_env()?;
    let root_node = crate::print_rlm::root_node(options, &session_manager, faux.clone());
    if let Some(board_path) = &root_node.board_path {
        session_manager.set_ephemeral_board_path(board_path.clone());
    }
    let headless = build_engine(
        options,
        faux.as_ref(),
        Some(session_manager),
        options.app_mode.as_str(),
        &HeadlessEmbedding::Root {
            node: std::sync::Arc::clone(&root_node),
        },
    )
    .await?;
    let engine = std::sync::Arc::new(headless.engine);
    crate::print_rlm::adopt_built_engine(&root_node, &engine, &headless.model).await;
    // The CLI `--goal` seed: a fresh root branch starts the goal; a resumed
    // branch keeps its persisted goal. Depth 0 only — the print session is a root.
    if let Some(goal) = &options.config.initial_goal {
        engine
            .seed_initial_goal(&goal.objective, goal.token_budget.map(u64::from))
            .await
            .map_err(|error| format!("{error:#}"))?;
    }
    let exit = run_prompts_and_emit(
        &engine,
        &headless.model,
        headless.api_key.clone(),
        options,
        &root_node,
    )
    .await;
    // No inline descendant outlives the print process: kernels get their
    // final snapshot, drivers join, runs abort (every exit path).
    crate::print_rlm::dispose_inline_subagents(&root_node).await;
    // The root's own kernel leaves the same way (T-0327): the run no
    // longer waits out a lingering background `bash()` handle, and the
    // graceful protocol shutdown is what kills its process group — a
    // bare Drop kill would leak the detached process the model left
    // behind (the daemonless host sets no orphan journal for the reaper).
    engine.dispose_kernel().await;
    // The `--no-session` root minted the tree's board path; its inline
    // descendants are disposed above, so the board directory goes with it.
    if let Some(board_path) = &root_node.board_path {
        pa_core::session_engine::swarm_board::remove_ephemeral_board_dir(board_path);
    }
    exit
}

/// One engine build for every headless embedding: the scripted
/// verification seam when a faux script is set, the real provider
/// otherwise.
pub(crate) async fn build_engine(
    options: &RunOptions,
    faux: Option<&serde_json::Value>,
    session_manager: Option<pa_core::session::manager::SessionManager>,
    execution_mode: &str,
    embedding: &HeadlessEmbedding,
) -> Result<HeadlessEngine, String> {
    match faux {
        Some(script) => {
            build_faux_engine_with(options, script, session_manager, execution_mode, embedding)
                .await
        }
        None => {
            build_headless_engine_with(options, session_manager, execution_mode, embedding).await
        }
    }
}

/// The faux-script verification seam (`PRIME_AGENT_FAUX_SCRIPT`; never
/// set by the product): the script env parse, the per-child queues, and
/// the scripted engine build.
mod faux;

pub(crate) use faux::{
    build_faux_engine_with, faux_response_steps, faux_script_env, FauxChildQueue,
};

/// The switchable provider target the session's stream reads per call
/// (shared with the RPC mode, whose picker model switches swap it live).
pub type ProviderTargetSlot = std::sync::Arc<std::sync::RwLock<Option<ProviderTarget>>>;

/// What one engine build varies by session: the print root (inline
/// subagents over its node), a spawned inline child (its own model,
/// auth, and session), or the RPC mode (no inline subagents — today's
/// behavior).
pub(crate) enum HeadlessEmbedding {
    Root {
        node: std::sync::Arc<crate::print_rlm::InlineSessionNode>,
    },
    Child(Box<ChildEngineOverrides>),
    Rpc {
        /// A same-path reopen's gate: the replaced kernel's final snapshot flush.
        kernel_ready_gate: Option<pa_core::kernel::provisioner::KernelReadyGate>,
    },
}

/// One spawned inline child's engine deltas: its model lane, the
/// thinking level it runs, and the parent-edge identity.
pub(crate) struct ChildEngineOverrides {
    pub node: std::sync::Arc<crate::print_rlm::InlineSessionNode>,
    pub lane: ChildLane,
    pub thinking: pa_types::ai::ModelThinkingLevel,
    /// The child's delegation effort: the spawn override or the parent's
    /// effort stepped down.
    pub subagent_effort: Option<pa_types::ai::SubagentEffort>,
    pub semantic_parent_session_id: Option<String>,
    pub spawned_by_request_id: Option<String>,
    /// The spawn carried a factory run tag.
    pub factory_child: bool,
    /// The factory state's output contract from the spawn's run tag: the
    /// child's `rlm.factory.emit` checks against it.
    pub factory_contract: Option<serde_json::Value>,
}

/// A child's model source: a real-provider child carries its resolved
/// model; a scripted child runs its own faux queue.
pub(crate) enum ChildLane {
    Real(Box<Model>),
    Faux(FauxChildQueue),
}

/// The per-embedding fields both headless builders (the real provider
/// and the faux script) share: the inline host + agent-message handlers
/// with the RLM depth, the background-bash wake both engine seams fire
/// (the completion row's admission wake and the kernel's
/// background-settle callback), and the late agent-message receipt sink
/// print sessions record through.
pub(crate) struct HeadlessEmbeddingFields {
    pub(crate) rlm_subagent_host:
        Option<Arc<dyn pa_core::session_engine::rlm_host::RlmSubagentHost>>,
    pub(crate) extra_host_handlers: Option<pa_core::kernel::shared::HostRequestHandlers>,
    pub(crate) rlm_depth: Option<u32>,
    pub(crate) factory_child: bool,
    pub(crate) factory_contract: Option<serde_json::Value>,
    pub(crate) bash_wake: pa_core::session_engine::bash_notices::BashNoticeWake,
    /// The RPC mode's wake handle, carried onto the engine handle so the
    /// queue-pump listener parks on it; `None` outside the RPC embedding.
    pub(crate) rpc_bash_wake: Option<Arc<Notify>>,
    /// The late fire-and-forget `agent_message.send` receipt sink
    /// (#10-print); `None` for the RPC embedding (no print node).
    pub(crate) on_late_sent_agent_message: Option<pa_core::LateSentAgentMessageHandler>,
    pub(crate) kernel_ready_gate: Option<pa_core::kernel::provisioner::KernelReadyGate>,
}

/// The embedding-owned fields for one headless engine build: print
/// sessions wake on the inline node's activity (every quiescence park
/// listens on it), the RPC mode on the built handle's notify.
pub(crate) fn headless_embedding_fields(embedding: &HeadlessEmbedding) -> HeadlessEmbeddingFields {
    let node = match embedding {
        HeadlessEmbedding::Root { node } => Some(Arc::clone(node)),
        HeadlessEmbedding::Child(overrides) => Some(Arc::clone(&overrides.node)),
        HeadlessEmbedding::Rpc { .. } => None,
    };
    let (rlm_subagent_host, extra_host_handlers) = match &node {
        Some(node) => {
            let (host, handlers) = crate::print_rlm::inline_subagent_wiring(node);
            (Some(host), Some(handlers))
        }
        None => (None, None),
    };
    let (bash_wake, rpc_bash_wake) = if let Some(node) = &node {
        let node = Arc::clone(node);
        (
            Arc::new(move || node.activity.notify_waiters())
                as pa_core::session_engine::bash_notices::BashNoticeWake,
            None,
        )
    } else {
        let notify = Arc::new(Notify::new());
        let wake = {
            let notify = Arc::clone(&notify);
            Arc::new(move || notify.notify_waiters())
                as pa_core::session_engine::bash_notices::BashNoticeWake
        };
        (wake, Some(notify))
    };
    let on_late_sent_agent_message = node
        .as_ref()
        .map(crate::print_rlm::late_sent_agent_message_sink);
    HeadlessEmbeddingFields {
        rlm_subagent_host,
        extra_host_handlers,
        rlm_depth: match embedding {
            HeadlessEmbedding::Child(overrides) => Some(overrides.node.depth),
            HeadlessEmbedding::Root { .. } | HeadlessEmbedding::Rpc { .. } => None,
        },
        factory_child: matches!(
            embedding,
            HeadlessEmbedding::Child(overrides) if overrides.factory_child
        ),
        factory_contract: match embedding {
            HeadlessEmbedding::Child(overrides) => overrides.factory_contract.clone(),
            HeadlessEmbedding::Root { .. } | HeadlessEmbedding::Rpc { .. } => None,
        },
        bash_wake,
        rpc_bash_wake,
        on_late_sent_agent_message,
        kernel_ready_gate: match embedding {
            HeadlessEmbedding::Rpc { kernel_ready_gate } => kernel_ready_gate.clone(),
            HeadlessEmbedding::Root { .. } | HeadlessEmbedding::Child(_) => None,
        },
    }
}

/// The assembled headless engine, so host transports can drive session-command
/// executors (compact/refine) with the session's own model.
pub(crate) struct HeadlessEngine {
    pub(crate) engine: pa_core::session_engine::engine::SessionEngine,
    pub(crate) model: Model,
    pub(crate) api_key: Option<String>,
    /// The live provider target: the stream reads it per call, and the
    /// RPC mode's picker switches swap it (TS `setModel`'s stream
    /// re-registration; `set_model` swaps it without rebuilding the
    /// session).
    provider_target: ProviderTargetSlot,
    /// The RPC mode's background-bash wake handle; `None` for the print
    /// embeddings (their wake is the node's activity notify).
    pub(crate) rpc_bash_wake: Option<Arc<Notify>>,
}

/// Transfer the opened lease to its mode before fallible engine assembly.
async fn build_headless_engine_parts(
    options: &RunOptions,
    execution_mode: &str,
    lease: &mut Option<pa_daemon::lease::SessionLease>,
) -> Result<HeadlessEngine, String> {
    // Every headless mode discloses immediately (TS main: only the
    // interactive `deferTelemetryNoticeForOnboarding` holds the notice
    // back behind onboarding; `--list-models` never reaches this
    // assembly, matching the TS exit before its diagnostics report).
    crate::telemetry_notice::print_if_due(&options.config);
    let (session_manager, opened_lease) = select_session_manager_with_lease(options).await?;
    *lease = opened_lease;
    build_engine(
        options,
        faux_script_env()?.as_ref(),
        session_manager,
        execution_mode,
        &HeadlessEmbedding::Rpc {
            kernel_ready_gate: None,
        },
    )
    .await
}

/// The session-manager selection every engine build shares, returning the opened session's runtime
/// lease.
async fn select_session_manager_with_lease(
    options: &RunOptions,
) -> Result<
    (
        Option<pa_core::session::manager::SessionManager>,
        Option<pa_daemon::lease::SessionLease>,
    ),
    String,
> {
    if options.session.no_session {
        return Ok((None, None));
    }
    // Resume selection runs the synchronous open guard (a blocking daemon
    // probe plus the lease acquisition); run it off the async worker so the
    // blocking transport never nests inside the runtime (discussion #4594).
    let options = options.clone();
    let (manager, lease) =
        tokio::task::spawn_blocking(move || build_session_manager_with_lease(&options))
            .await
            .map_err(|error| format!("the session selection task failed: {error}"))??;
    Ok((Some(manager), lease))
}

/// The real-provider engine assembly over one session-manager selection:
/// model resolution, session persistence, and the engine facade.
pub(crate) async fn build_headless_engine_with(
    options: &RunOptions,
    session_manager: Option<pa_core::session::manager::SessionManager>,
    execution_mode: &str,
    embedding: &HeadlessEmbedding,
) -> Result<HeadlessEngine, String> {
    let config = &options.config;

    // Model registry: composed catalog + models.json with real auth. A
    // spawned child carries its already-resolved model and request auth
    // (the spawn resolved them against this same catalog).
    let auth = pa_core::auth::AuthStorage::create(&config.agent_dir);
    let mut registry =
        pa_core::models::ModelRegistry::create(auth, config.agent_dir.join("models.json"));
    let model = match embedding {
        HeadlessEmbedding::Child(overrides) => match &overrides.lane {
            ChildLane::Real(model) => (**model).clone(),
            ChildLane::Faux(_) => {
                return Err("a scripted child builds through the faux builder".to_string());
            }
        },
        HeadlessEmbedding::Root { .. } | HeadlessEmbedding::Rpc { .. } => {
            // The opened session's active context joins the selection (TS
            // `createAgentSession`); `--no-session` selects from no session.
            let session = session_manager
                .as_ref()
                .map(pa_core::session::manager::SessionManager::active_context);
            select_model(&mut registry, config, session.as_ref()).await?
        }
    };
    // Resolve request auth once: the stored team / `PRIME_TEAM_ID` reach the wire through these
    // headers (children resolve against the same catalog the spawn used).
    let resolved = registry.get_api_key_and_headers(&model, model.headers.as_ref());

    let provider_target: ProviderTargetSlot =
        std::sync::Arc::new(std::sync::RwLock::new(Some(ProviderTarget {
            api_key: resolved.api_key.clone(),
            model: model.clone(),
            service_tier: None,
            headers: resolved.headers.clone(),
        })));
    let agent_model: AgentModel = json_round_trip(&model).ok_or("model conversion failed")?;

    // Children serve their own provider target (the route-authoritative
    // stream would serve the parent's model, and children have no
    // image-model routing).
    let (stream_fn, image_model_router) = if matches!(embedding, HeadlessEmbedding::Child(_)) {
        (
            switchable_stream_fn(std::sync::Arc::clone(&provider_target)),
            None,
        )
    } else {
        // While an episode is armed the stream serves THIS target, so a concurrent
        // `set_model` picker write cannot redirect an in-flight routed turn.
        let armed_target: ProviderTargetSlot = std::sync::Arc::new(std::sync::RwLock::new(None));
        let stream_fn = route_authoritative_stream_fn(
            std::sync::Arc::clone(&provider_target),
            std::sync::Arc::clone(&armed_target),
        );
        // TS settings.imageModel routing: image-attaching batches on a session model
        // without image input route to the configured image model or refuse.
        (
            stream_fn,
            Some(headless_image_model_router(
                &provider_target,
                armed_target,
                config.cwd.clone(),
                config.agent_dir.clone(),
                model.clone(),
            )),
        )
    };

    let stream_fn =
        with_configured_transport(stream_fn, config.cwd.clone(), config.agent_dir.clone());

    // Telemetry: the CLI's env/settings opt-out decides; depth 0 only, enforced by the engine.
    // A spawned child never reports (the engine's depth gate holds anyway).
    let telemetry = (!config.telemetry_disabled
        && matches!(
            embedding,
            HeadlessEmbedding::Root { .. } | HeadlessEmbedding::Rpc { .. }
        ))
    .then(|| {
        let settings = pa_core::settings::SettingsManager::create(&config.cwd, &config.agent_dir);
        pa_core::session_engine::telemetry::TelemetryWiring {
            client: pa_core::session_engine::telemetry::build_client(&settings, &config.agent_dir),
            execution_mode: Some(execution_mode.to_string()),
            now: None,
            telemetry_enabled: Some(
                pa_core::session_engine::telemetry::telemetry_enabled_switch(
                    &config.cwd,
                    &config.agent_dir,
                ),
            ),
        }
    });
    let queue_settings = pa_core::settings::SettingsManager::create(&config.cwd, &config.agent_dir);
    let queue_mode = |mode: pa_core::settings::QueueModeSetting| match mode {
        pa_core::settings::QueueModeSetting::All => pa_agent::agent::QueueMode::All,
        pa_core::settings::QueueModeSetting::OneAtATime => pa_agent::agent::QueueMode::OneAtATime,
    };
    let steering_mode = Some(queue_mode(queue_settings.get_steering_mode()));
    let follow_up_mode = Some(queue_mode(queue_settings.get_follow_up_mode()));
    // Auth construction blocks; run it off the async runtime like the engine's own gating does.
    let mcp_manager = {
        let cwd = config.cwd.clone();
        let agent_dir = config.agent_dir.clone();
        let manager = tokio::task::spawn_blocking(move || {
            crate::mcp_login::cli_mcp_manager(&cwd, &agent_dir)
        })
        .await
        .map_err(|error| format!("MCP manager construction failed: {error}"))?;
        std::sync::Arc::new(std::sync::Mutex::new(manager))
    };
    // TS print mode records too (`semanticEdgeLedgerPath`): the session
    // id names the ledger under the session artifact dir; `--no-session`
    // runs on the in-memory manager (no artifact dir), so the identity is
    // ledger-less but the request ids still go on the wire.
    let session_manager = session_manager
        .unwrap_or_else(|| pa_core::session::manager::SessionManager::in_memory(&config.cwd));
    let HeadlessEmbeddingFields {
        rlm_subagent_host,
        extra_host_handlers,
        rlm_depth,
        factory_child,
        factory_contract,
        bash_wake,
        rpc_bash_wake,
        on_late_sent_agent_message,
        kernel_ready_gate,
    } = headless_embedding_fields(embedding);
    let (semantic_edges, thinking_level, subagent_effort) = match embedding {
        HeadlessEmbedding::Child(overrides) => (
            Some(
                pa_core::session_engine::semantic_edges::SemanticEdgeIdentity {
                    session_id: session_manager.get_session_id().to_string(),
                    // A spawned child's ledger lives in its rlm session dir.
                    ledger_path: pa_core::session_engine::semantic_edges::semantic_edge_ledger_path(
                        Some(std::path::Path::new(&overrides.node.session_dir)),
                        session_manager.get_session_artifact_dir().as_deref(),
                    ),
                    parent_session_id: overrides.semantic_parent_session_id.clone(),
                    spawned_by_request_id: overrides.spawned_by_request_id.clone(),
                },
            ),
            Some(pa_core::session_engine::provider_adapter::map_thinking_level(overrides.thinking)),
            overrides.subagent_effort,
        ),
        HeadlessEmbedding::Root { .. } | HeadlessEmbedding::Rpc { .. } => (
            Some(
                pa_core::session_engine::semantic_edges::SemanticEdgeIdentity {
                    session_id: session_manager.get_session_id().to_string(),
                    ledger_path: pa_core::session_engine::semantic_edges::semantic_edge_ledger_path(
                        None,
                        session_manager.get_session_artifact_dir().as_deref(),
                    ),
                    parent_session_id: None,
                    spawned_by_request_id: None,
                },
            ),
            Some(resolve_thinking_level(config, &model)),
            resolve_subagent_effort(config),
        ),
    };
    let engine = pa_core::session_engine::engine::create_session(
        pa_core::session_engine::engine::SessionEngineConfig {
            cell_wake: None,
            on_background_cell: None,
            on_late_sent_agent_message,
            board_post_hook: None,
            cron_store: None,
            semantic_edges,
            telemetry,
            steering_mode,
            follow_up_mode,
            cwd: config.cwd.clone(),
            agent_dir: config.agent_dir.clone(),
            mcp_manager: Some(mcp_manager),
            model: Some(agent_model),
            thinking_level,
            subagent_effort,
            stream_fn: Some(stream_fn),
            tools: builtin_tools(&config.cwd),
            custom_system_prompt: config.system_prompt.clone(),
            prompt_guidelines: config.append_system_prompt.clone(),
            session_manager: Some(session_manager),
            extra_host_handlers,
            conversation_log_path: None,
            additional_skill_paths: config
                .skills
                .iter()
                .map(|path| path.display().to_string())
                .collect(),
            additional_prompt_paths: config
                .prompt_templates
                .iter()
                .map(|path| path.display().to_string())
                .collect(),
            extra_builtin_skill_overrides: vec![],
            rlm_subagent_host,
            usage_store: None,

            inbox: None,
            progress_note_emit: None,
            rlm_depth,
            factory_child,
            factory_contract,
            refine_child: false,
            daemonless: true,
            model_info: Some(model.clone()),
            // The kernel boots in the background at creation; a spawned
            // child boots lazily on first use.
            prewarm_ipython_kernel: (!matches!(embedding, HeadlessEmbedding::Child(_)))
                .then_some(true),
            kernel_ready_gate,
            // The background-bash wake pair: the completion row's
            // admission fires it, and the kernel's background settle does
            // too, so the embedding's parked drive or pump re-checks.
            bash_notice_wake: Some(Arc::clone(&bash_wake)),
            on_background_work_settled: Some(bash_wake),
            queued_goal_context_purge: None,
            queued_steering_probe: None,
            should_stop_after_turn: None,
            image_model_router,
        },
    )
    .await
    .map_err(|error| format!("{error:#}"))?;
    Ok(HeadlessEngine {
        engine,
        model,
        api_key: resolved.api_key,
        provider_target,
        rpc_bash_wake,
    })
}

fn with_configured_transport(
    inner: StreamFn,
    cwd: std::path::PathBuf,
    agent_dir: std::path::PathBuf,
) -> StreamFn {
    std::sync::Arc::new(move |model, context, mut options| {
        if options.transport.is_none() {
            options.transport = pa_core::settings::SettingsManager::create(&cwd, &agent_dir)
                .get_transport()
                .request_transport();
        }
        inner(model, context, options)
    })
}

/// The armed image route stays AUTHORITATIVE while an episode is armed: a
/// `set_model` picker write to the slot lands only when the settle clears it.
fn route_authoritative_stream_fn(
    provider_target: ProviderTargetSlot,
    armed_target: ProviderTargetSlot,
) -> StreamFn {
    std::sync::Arc::new(
        move |_requested: AgentModel, context: LlmContext, options: StreamRequestOptions| {
            let armed = armed_target
                .read()
                .expect("armed image target lock")
                .clone();
            let used_armed = armed.is_some();
            let target = armed
                .or_else(|| {
                    provider_target
                        .read()
                        .expect("provider target lock")
                        .clone()
                })
                .expect("provider target set before the first stream");
            let ProviderTarget {
                api_key,
                model,
                service_tier,
                headers,
            } = target;
            let served_slot = if used_armed {
                &armed_target
            } else {
                &provider_target
            };
            let on_image_downgrade = Some(image_downgrade_hook(served_slot, &model));
            Box::pin(async move {
                stream_once_with_image_downgrade_hook(
                    &model,
                    api_key,
                    service_tier,
                    headers,
                    context,
                    options,
                    on_image_downgrade,
                )
            })
        },
    )
}

/// The routing decision for one dispatched batch (`Err` fails the turn with the
/// actionable refusal) and the serving-target swap (`None` restores the target).
fn headless_image_model_router(
    provider_target: &std::sync::Arc<
        std::sync::RwLock<Option<pa_core::session_engine::provider_adapter::ProviderTarget>>,
    >,
    armed_target: ProviderTargetSlot,
    cwd: std::path::PathBuf,
    agent_dir: std::path::PathBuf,
    session_model: pa_types::ai::Model,
) -> pa_core::session_engine::image_model_routing::ImageModelRouter {
    // The pre-route session target, captured at the FIRST arm (not at build):
    // the restore must return the SWITCHED-TO target, never the build-time one.
    let armed_from = std::sync::Arc::new(std::sync::Mutex::new(None));
    // Holds the routed target the arm wrote, so the settle can tell a slot
    // that still holds the route from one a mid-run `/model` switch rewrote.
    let armed_to = armed_target;
    let decide_agent_dir = agent_dir.clone();
    let decide_provider_target = std::sync::Arc::clone(provider_target);
    let decide_armed_from = std::sync::Arc::clone(&armed_from);
    let decide = std::sync::Arc::new(
        move |carries_images: bool,
              thinking_level: pa_types::ai::ModelThinkingLevel|
              -> Result<Option<pa_core::models::ResolvedImageModel>, String> {
            if !carries_images {
                return Ok(None);
            }
            // The routing decision needs the SESSION model: during an armed episode
            // the live slot holds the ROUTED target; un-armed, it is the live slot.
            let armed_capture = decide_armed_from
                .lock()
                .expect("armed-from lock")
                .as_ref()
                .map(
                    |target: &pa_core::session_engine::provider_adapter::ProviderTarget| {
                        target.model.clone()
                    },
                );
            let session_model = armed_capture
                .or_else(|| {
                    decide_provider_target
                        .read()
                        .expect("provider target lock")
                        .as_ref()
                        .map(|target| target.model.clone())
                })
                .unwrap_or_else(|| session_model.clone());
            let settings = pa_core::settings::SettingsManager::create(&cwd, &decide_agent_dir);
            let image_model_reference = settings.get_image_model();
            let block_images = settings.get_block_images();
            let auth = pa_core::auth::AuthStorage::create(&decide_agent_dir);
            let mut registry =
                pa_core::models::ModelRegistry::create(auth, decide_agent_dir.join("models.json"));
            let available: Vec<pa_types::ai::Model> =
                registry.get_available().into_iter().cloned().collect();
            // Route acceptance uses the same resolved-auth result the arm path
            // installs: a provider can be signed in while its key resolution still fails.
            let resolvable_auth: std::collections::HashSet<(String, String)> = available
                .iter()
                .filter(|model| {
                    registry
                        .get_api_key_and_headers(model, model.headers.as_ref())
                        .ok
                })
                .map(|model| (model.provider.clone(), model.id.clone()))
                .collect();
            pa_core::models::resolve_image_model_override(
                &pa_core::models::ImageModelRoutingInputs {
                    session_model: &session_model,
                    thinking_level,
                    service_tier: None,
                    image_model_reference: image_model_reference.as_deref(),
                    available_models: &available,
                    // Keyed (provider, id): one provider's authenticated row must not vouch for
                    // another provider's same-id model.
                    has_configured_auth: &|model| {
                        resolvable_auth.contains(&(model.provider.clone(), model.id.clone()))
                    },
                    block_images,
                },
            )
        },
    );
    let swap_target = {
        let provider_target = std::sync::Arc::clone(provider_target);
        let armed_to = std::sync::Arc::clone(&armed_to);
        std::sync::Arc::new(move |route: Option<&pa_core::models::ResolvedImageModel>| {
            if let Some(resolved) = route {
                // The first swap of the episode captures the session target it replaces.
                let mut armed_from = armed_from.lock().expect("armed-from lock");
                if armed_from.is_none() {
                    armed_from.clone_from(&provider_target.read().expect("provider target lock"));
                }
                let auth = pa_core::auth::AuthStorage::create(&agent_dir);
                let mut registry =
                    pa_core::models::ModelRegistry::create(auth, agent_dir.join("models.json"));
                let resolved_auth = registry
                    .get_api_key_and_headers(&resolved.model, resolved.model.headers.as_ref());
                let target = pa_core::session_engine::provider_adapter::ProviderTarget {
                    api_key: resolved_auth.api_key,
                    headers: resolved_auth.headers,
                    model: resolved.model.clone(),
                    service_tier: resolved.service_tier,
                };
                *armed_to.write().expect("armed-to lock") = Some(target.clone());
                *provider_target.write().expect("provider target lock") = Some(target);
            } else {
                // Restore the captured session target ONLY when the slot still holds the routed
                // target the arm wrote.
                let captured = armed_from.lock().expect("armed-from lock").take();
                let routed = armed_to.write().expect("armed-to lock").take();
                let current = provider_target
                    .read()
                    .expect("provider target lock")
                    .clone();
                // The full serving target, credentials included: a switch may keep the same
                // id while rotating its api key; the guard treats that slot as switched.
                let still_routed = match (&current, &routed) {
                    (Some(current), Some(routed)) => {
                        current.model.id == routed.model.id
                            && current.service_tier == routed.service_tier
                            && current.api_key == routed.api_key
                            && current.headers == routed.headers
                    }
                    _ => true,
                };
                if still_routed {
                    if let Some(target) = captured.or(current) {
                        *provider_target.write().expect("provider target lock") = Some(target);
                    }
                }
            }
        })
    };
    pa_core::session_engine::image_model_routing::ImageModelRouter {
        decide,
        swap_target,
    }
}

/// The session header line: the session file's `type: "session"` entry in the
/// TS wire shape and field order.
async fn session_header_json(
    engine: &pa_core::session_engine::engine::SessionEngine,
) -> Option<String> {
    let persistence = engine.session.shared_persistence();
    let session = persistence.lock().await;
    let header = session.get_header()?;
    // The TS field order, optional fields only when present.
    let mut object = serde_json::Map::new();
    let field = |map: &mut serde_json::Map<String, serde_json::Value>,
                 key: &str,
                 value: Option<serde_json::Value>| {
        if let Some(value) = value {
            map.insert(key.to_string(), value);
        }
    };
    field(&mut object, "type", Some(serde_json::json!("session")));
    field(
        &mut object,
        "version",
        header.version.map(serde_json::Value::from),
    );
    field(&mut object, "id", Some(serde_json::json!(header.id)));
    field(
        &mut object,
        "timestamp",
        Some(serde_json::json!(header.timestamp)),
    );
    field(&mut object, "cwd", Some(serde_json::json!(header.cwd)));
    field(
        &mut object,
        "parentSession",
        header
            .parent_session
            .as_ref()
            .map(|parent| serde_json::json!(parent)),
    );
    field(
        &mut object,
        "rlmDepth",
        header.rlm_depth.map(serde_json::Value::from),
    );
    field(
        &mut object,
        "git",
        header
            .git
            .as_ref()
            .map(|git| serde_json::to_value(git).unwrap_or(serde_json::Value::Null)),
    );
    Some(serde_json::Value::Object(object).to_string())
}

/// [`pa_core::models::resolve_cli_model`] with its warning on stderr, so an
/// inexact selection (a typo'd `--model`) never runs silently.
pub(crate) fn resolve_cli_model_warning_to_stderr(
    cli_provider: Option<&str>,
    cli_model: &str,
    all_models: &[Model],
) -> pa_core::models::ResolveCliModelResult {
    let resolved = pa_core::models::resolve_cli_model(cli_provider, cli_model, all_models);
    if let Some(warning) = &resolved.warning {
        eprintln!("Warning: {warning}");
    }
    resolved
}

async fn select_model(
    registry: &mut pa_core::models::ModelRegistry,
    config: &crate::mode::RuntimeConfig,
    session: Option<&pa_core::session::SessionContext>,
) -> Result<Model, String> {
    // Explicit selectors retain the CLI resolver's provider inference and do
    // not inherit an unrelated saved provider.
    if let Some(model_name) = config.model.as_deref() {
        let available: Vec<Model> = registry.get_available().into_iter().cloned().collect();
        let resolved =
            resolve_cli_model_warning_to_stderr(config.provider.as_deref(), model_name, &available);
        if let Some(error) = resolved.error {
            return Err(error);
        }
        return resolved
            .model
            .ok_or_else(|| "No matching model found.".to_string());
    }
    // A resumed session with messages restores its own model before the
    // defaults chain (TS `createAgentSession`), through the daemon restore's
    // bounded catalog-readiness wait; a miss falls through on the record.
    if let Some((provider, model_id)) = session
        .filter(|context| !context.messages.is_empty())
        .and_then(|context| context.model.as_ref())
    {
        if let Some(model) = pa_core::models::find_session_model_with_readiness_wait(
            registry,
            provider,
            model_id,
            pa_core::models::SESSION_MODEL_RESTORE_READINESS_TIMEOUT_MS,
        )
        .await
        {
            return Ok(model);
        }
        eprintln!("Could not restore model {provider}/{model_id}");
    }
    // A missed restore's readiness window may have refreshed the catalog, so
    // the defaults chain resolves against the refreshed view.
    let settings = pa_core::settings::SettingsManager::create(&config.cwd, &config.agent_dir);
    let available: Vec<Model> = registry.get_available().into_iter().cloned().collect();
    let saved_provider = settings.get_default_provider();
    let flag_provider = config.provider.as_deref();
    let saved_model = settings.get_default_model().filter(|_| {
        flag_provider.is_none_or(|provider| {
            saved_provider.is_some_and(|saved| provider.eq_ignore_ascii_case(saved))
        })
    });
    if let Some(saved_model) = saved_model {
        // Saved IDs must exist in the authenticated catalog. Do not synthesize
        // a fallback model, especially an unauthorized private Prime model.
        // The lookup is scoped like TS findInitialModel's saved default: the
        // flag, when given, has already matched the saved provider above.
        let scope = flag_provider.or(saved_provider);
        return available.iter().find(|model| {
            scope.is_none_or(|provider| model.provider.eq_ignore_ascii_case(provider))
                && (model.id.eq_ignore_ascii_case(saved_model)
                    || format!("{}/{}", model.provider, model.id).eq_ignore_ascii_case(saved_model))
        }).cloned().ok_or_else(|| format!("Configured default model \"{saved_model}\" is unavailable. Check settings.json, models.json, and provider authentication."));
    }
    // A settings defaultProvider without a defaultModel does not scope the
    // no-flag choice (TS reads the two keys together); only the flag does.
    let candidates: Vec<Model> = available
        .into_iter()
        .filter(|model| {
            flag_provider.is_none_or(|provider| model.provider.eq_ignore_ascii_case(provider))
        })
        .collect();
    let live_models: Vec<Model> = registry
        .live_prime_inference_models()
        .into_iter()
        .filter(|model| {
            flag_provider.is_none_or(|provider| model.provider.eq_ignore_ascii_case(provider))
        })
        .collect();
    pa_core::models::find_preferred_default_model(&candidates, &live_models)
        .or_else(|| pa_core::models::first_fallback_model(&candidates))
        .ok_or_else(|| match flag_provider {
            Some(provider) => format!("No available models for provider \"{provider}\". Check models.json and provider authentication."),
            None => "No authenticated models available. Configure a provider or select a model explicitly.".to_string(),
        })
}

/// The session's delegation effort: the `--subagent-effort` flag, else the
/// settings default. Unset stays unset — no prompt layer, no inheritance.
pub(crate) fn resolve_subagent_effort(
    config: &crate::mode::RuntimeConfig,
) -> Option<pa_types::ai::SubagentEffort> {
    let settings = pa_core::settings::SettingsManager::create(&config.cwd, &config.agent_dir);
    config
        .subagent_effort
        .or_else(|| settings.get_default_subagent_effort())
}

/// Resolve the session thinking level: the CLI flag, then the settings
/// default, then "medium" — always clamped to what the model supports.
fn resolve_thinking_level(
    config: &crate::mode::RuntimeConfig,
    model: &Model,
) -> pa_agent::types::ThinkingLevel {
    use pa_types::ai::ModelThinkingLevel;
    let settings = pa_core::settings::SettingsManager::create(&config.cwd, &config.agent_dir);
    let requested = config
        .thinking
        .or_else(|| {
            settings
                .get_default_thinking_level()
                .map(pa_core::settings::ThinkingLevelSetting::model_level)
        })
        .unwrap_or(ModelThinkingLevel::Medium);
    let clamped = pa_ai::models::clamp_thinking_level(model, requested);
    map_thinking_level(clamped)
}

/// The headless session selection, in the flag order of TS
/// `createSessionManager` (noSession -> fork -> resume -> continue ->
/// create). `--no-session` never reaches here: its callers skip the
/// selection.
enum HeadlessSession {
    /// Fork this source session into a fresh file.
    Fork(std::path::PathBuf),
    /// Open this existing session file.
    Open(std::path::PathBuf),
    Fresh,
}

/// main.ts `explicitCwdOverride`: with --cwd, the flag's directory wins
/// over the stored session cwd on resume.
fn explicit_cwd_override(options: &RunOptions) -> Option<&std::path::Path> {
    options
        .session
        .cwd_from_flag
        .then_some(options.config.cwd.as_path())
}

fn select_headless_session(options: &RunOptions) -> Result<HeadlessSession, String> {
    let cwd = &options.config.cwd;
    let session_dir = replacement_session_dir(options);
    // TS `createSessionManager`'s fork arm: every resolution shape forks —
    // a GLOBAL session is exactly what --fork is for (a different
    // project's session copied into this cwd) — with no daemon-active
    // guard: the copy writes a fresh file, never the hosted source.
    if let Some(selector) = &options.session.fork {
        // A leading `~` expands against the home dir (the resume
        // selector's convention; the interactive fork arm matches).
        let expanded = crate::config::expand_tilde_path(selector);
        let selector = expanded.to_string_lossy();
        let resolved = resolve_session_path(&selector, cwd, &session_dir)
            .map_err(|error| render_selector_error(&error))?;
        let source = match resolved {
            ResolvedSession::Path(path)
            | ResolvedSession::Local(path)
            | ResolvedSession::Global { path, .. } => path,
        };
        return Ok(HeadlessSession::Fork(source));
    }
    if let Some(selector) = &options.session.resume {
        let resolved = resolve_session_path(selector, cwd, &session_dir)
            .map_err(|error| render_selector_error(&error))?;
        return match resolved {
            ResolvedSession::Path(path) | ResolvedSession::Local(path) => {
                Ok(HeadlessSession::Open(
                    std::path::absolute(&path).map_err(|error| error.to_string())?,
                ))
            }
            ResolvedSession::Global {
                path: _,
                cwd: session_cwd,
            } => {
                // Headless modes have no fork prompt; mirror the TS non-TTY path.
                Err(format!(
                    "session {selector} belongs to a different project ({}). Pass --fork {selector} to use it here, or run from that project's directory.",
                    session_cwd.display()
                ))
            }
        };
    }
    if options.session.continue_recent {
        // Absolute like the resume arm (TS `setSessionFile` resolves it).
        if let Some(path) = find_most_recent_session_for_cwd(&session_dir, cwd) {
            return Ok(HeadlessSession::Open(
                std::path::absolute(&path).map_err(|error| error.to_string())?,
            ));
        }
    }
    Ok(HeadlessSession::Fresh)
}

/// The in-process session manager for the selected session. The opened
/// session's runtime lease returns alongside: the driving mode owns it for
/// its run's lifetime.
fn build_session_manager_with_lease(
    options: &RunOptions,
) -> Result<
    (
        pa_core::session::manager::SessionManager,
        Option<pa_daemon::lease::SessionLease>,
    ),
    String,
> {
    let cwd = options.config.cwd.clone();
    let session_dir = replacement_session_dir(options);
    match select_headless_session(options)? {
        HeadlessSession::Fork(source) => {
            let manager =
                pa_core::session::manager::SessionManager::fork_from(&source, &cwd, &session_dir)?;
            // The materialized fork leases its own file before the engine
            // writes it (the fresh-session rule): another process resuming
            // the new file can never become a second writer while this
            // engine appends — the source was only read, never leased.
            Ok(lease_fresh_manager(manager))
        }
        HeadlessSession::Open(path) => {
            let lease = session_open_guard(options.daemon_socket.as_deref(), &path)?;
            // A failed open's early return drops the lease (released),
            // never leaving an orphaned hold behind.
            let allow_windowed = !matches!(options.app_mode, AppMode::Rpc);
            let manager = open_session_file(
                &path,
                &session_dir,
                &cwd,
                explicit_cwd_override(options),
                allow_windowed,
            )?;
            Ok((manager, Some(lease)))
        }
        HeadlessSession::Fresh => Ok(fresh_session_with_lease(&cwd, &session_dir)),
    }
}

/// Build a FRESH persisted manager and lease its eagerly selected file before the engine can write
/// it.
fn fresh_session_with_lease(
    cwd: &std::path::Path,
    session_dir: &std::path::Path,
) -> (
    pa_core::session::manager::SessionManager,
    Option<pa_daemon::lease::SessionLease>,
) {
    let manager = pa_core::session::manager::SessionManager::persisted(cwd, session_dir);
    lease_fresh_manager(manager)
}

/// Lease a freshly materialized session file before the engine can write it: the
/// ungated runtime acquire (`Ok(None)` whenever the env gate is unset).
fn lease_fresh_manager(
    manager: pa_core::session::manager::SessionManager,
) -> (
    pa_core::session::manager::SessionManager,
    Option<pa_daemon::lease::SessionLease>,
) {
    let lease = match manager.get_session_file() {
        Some(path) => {
            match pa_daemon::lease::acquire_runtime_session_lease(
                path,
                &crate::config::get_agent_dir(),
            ) {
                Ok(lease) => Some(lease),
                Err(error) => {
                    eprintln!("prime-agent: could not lease the fresh session file: {error:#}");
                    None
                }
            }
        }
        None => None,
    };
    (manager, lease)
}

/// Guard an in-process open: probe the daemon's live roster, then acquire the
/// runtime lease. Returns the HELD lease — the caller owns its lifetime.
fn session_open_guard(
    socket_path: Option<&str>,
    session_path: &std::path::Path,
) -> Result<pa_daemon::lease::SessionLease, String> {
    let socket = crate::interactive_mode::resolve_socket_path(socket_path);
    if let Ok(mut client) = crate::daemon_client::DaemonClient::connect(&socket) {
        let list = client
            .request(pa_types::daemon::DaemonCommand::List {
                id: None,
                all: None,
                cwd: None,
                session_dir: None,
                include_client_owned: None,
                rest: serde_json::Map::default(),
            })
            .map_err(|error| format!("Could not check active sessions: {error:#}"))?;
        if list.success {
            if let Some(refusal) =
                crate::print_daemon::live_session_refusal(list.data.as_ref(), session_path)
            {
                return Err(refusal);
            }
        }
    }
    // The daemon's roster covers only its own sessions; the session store is
    // shared, so the lease table is the one cross-daemon ownership record.
    let agent_dir = crate::config::get_agent_dir();
    // Acquire, not observe: a probe leaves a window where another process acquires
    // between the check and this open — two writers on one file.
    match pa_daemon::lease::acquire_runtime_session_lease(session_path, &agent_dir) {
        Ok(lease) => Ok(lease),
        Err(error) => {
            let Some(active) = error.downcast_ref::<pa_daemon::lease::SessionAlreadyActiveError>()
            else {
                // The lease table itself failed (io, permissions): never silently proceed over an
                // undeterminable ownership record.
                return Err(format!(
                    "could not verify the session file is not held: {error:#}"
                ));
            };
            Err(pa_daemon::hold_refusal::refusal_message(
                &pa_daemon::hold_refusal::HoldIdentity {
                    pid: active.holder_pid,
                    active_session_id: active.active_session_id.clone(),
                },
                Some(session_path),
            ))
        }
    }
}

fn open_session_file(
    path: &std::path::Path,
    session_dir: &std::path::Path,
    fallback_cwd: &std::path::Path,
    explicit_cwd_override: Option<&std::path::Path>,
    allow_windowed: bool,
) -> Result<pa_core::session::manager::SessionManager, String> {
    let session_cwd = stored_session_cwd(path, fallback_cwd, explicit_cwd_override)?;
    // Windowed fast path for non-RPC headless runs (`--print`/`--continue`/
    // `--resume`): skips the whole-file read on normal Unix v3 root sessions
    // and falls back to a full read on non-windowable or parented files.
    if allow_windowed {
        Ok(pa_core::session::manager::SessionManager::open_fast(
            &session_cwd,
            session_dir,
            path,
        ))
    } else {
        Ok(pa_core::session::manager::SessionManager::open(
            &session_cwd,
            session_dir,
            path,
        ))
    }
}

/// The cwd an opened session runs in: the explicit override (main.ts
/// `explicitCwdOverride`), else the stored session cwd, else the
/// fallback. A session stored against a deleted directory must not
/// silently continue somewhere else (main.ts `getMissingSessionCwdIssue`).
fn stored_session_cwd(
    path: &std::path::Path,
    fallback_cwd: &std::path::Path,
    explicit_cwd_override: Option<&std::path::Path>,
) -> Result<std::path::PathBuf, String> {
    let session_cwd = explicit_cwd_override.map_or_else(
        || {
            let header = pa_core::session::manager::read_session_header(path);
            header.filter(|header| !header.cwd.is_empty()).map_or_else(
                || fallback_cwd.to_path_buf(),
                |header| std::path::PathBuf::from(&header.cwd),
            )
        },
        std::path::Path::to_path_buf,
    );
    if !session_cwd.exists() {
        return Err(format!(
            "Stored session working directory does not exist: {}\nSession file: {}\nCurrent working directory: {}",
            session_cwd.display(),
            path.display(),
            fallback_cwd.display()
        ));
    }
    Ok(session_cwd)
}

pub(crate) fn render_selector_error(error: &SessionSelectorError) -> String {
    format!(
        "{}.{}\nOpen prime-agent and press left-arrow to browse sessions.",
        error.message(),
        error.suggestion().unwrap_or_default()
    )
}

/// Model tools for the print runtime: `python_repl` only — the engine adds the kernel-backed tool
/// itself.
fn builtin_tools(_cwd: &std::path::Path) -> Vec<Arc<dyn pa_agent::types::AgentTool>> {
    Vec::new()
}

/// Admit prompts, stream json events when requested, and decide the exit code
/// from the headless terminal result plus the autonomous gate contract.
pub(crate) async fn run_prompts_and_emit(
    engine: &std::sync::Arc<pa_core::session_engine::engine::SessionEngine>,
    model: &Model,
    api_key: Option<String>,
    options: &RunOptions,
    root_node: &std::sync::Arc<crate::print_rlm::InlineSessionNode>,
) -> Result<i32, String> {
    let json_mode = options.app_mode == AppMode::Json;
    // The provider auto-retry wiring every admitted turn runs under — the
    // daemon engine's shared loop (`run_turn_with_auto_retry`), so a
    // transient HTTP 429/5xx backs off instead of failing the run — with
    // the Ctrl-C watcher that keeps an interrupt during a backoff
    // immediate.
    let auto_retry = crate::print_auto_retry::PrintAutoRetry::from_settings(
        &options.config.cwd,
        &options.config.agent_dir,
        model,
        json_mode,
    );
    let retry_cancel = std::sync::Arc::new(crate::print_auto_retry::PrintRetryCancel::new());
    retry_cancel.arm_ctrl_c(engine.session.agent());
    let mut boundary = crate::print_boundary::TurnBoundary::new(json_mode)
        .with_auto_retry(auto_retry, retry_cancel);
    let exit = run_prompts(
        engine,
        model,
        api_key.clone(),
        options,
        root_node,
        &mut boundary,
    )
    .await;
    // The disposal drain runs on every exit path, errors included: the
    // session drops once this returns, which aborts refinement still planning
    // (a `/refine` command's too) and loses a compact-trigger auto-refine no
    // boundary consumed. A failed `/refine` fails the run once awaited.
    boundary
        .drain_compact_auto_refine_at_disposal(engine, model, api_key)
        .await;
    let exit_code = exit?;
    Ok(if boundary.refine_command_failed() {
        1
    } else {
        exit_code
    })
}

/// The prompt loop, the quiescence drive, and the terminal selection behind
/// [`run_prompts_and_emit`], which owns the disposal drain.
async fn run_prompts(
    engine: &std::sync::Arc<pa_core::session_engine::engine::SessionEngine>,
    model: &Model,
    api_key: Option<String>,
    options: &RunOptions,
    root_node: &std::sync::Arc<crate::print_rlm::InlineSessionNode>,
    boundary: &mut crate::print_boundary::TurnBoundary,
) -> Result<i32, String> {
    let json_mode = options.app_mode == AppMode::Json;
    let mut unsubscribe: Option<pa_agent::agent::Subscription> = None;
    if json_mode {
        if let Some(header) = session_header_json(engine).await {
            println!("{header}");
        }
        unsubscribe = Some(
            engine
                .session
                .agent()
                .subscribe(|event, _signal| {
                    Box::pin(async move {
                        if let Some(json) = agent_event_json(&event) {
                            println!("{json}");
                        }
                        Ok(())
                    })
                })
                .await,
        );
    }
    // The goal continuation surface: wired in every output mode — the loop runs in text mode too,
    // only silently.
    let goal = std::sync::Arc::new(crate::print_goal::PrintGoalSurface::new(json_mode));
    goal.seed_publish_baseline(engine).await;
    let goal_updated_at_start = engine.goal_state().await.updated_at;
    let goal_accounting = goal.wire_accounting(engine, engine.session.agent()).await;
    // The autonomous run: the CLI flags enable it, a no-flag session starts disabled and
    // `/autonomous` rewrites it live.
    let autonomous = std::sync::Arc::new(match options.config.autonomous.as_ref() {
        Some(config) => HeadlessAutonomous::from_cli(config, &options.config.cwd),
        None => HeadlessAutonomous::disabled(&options.config.cwd),
    });
    let accounting = autonomous.wire_accounting(engine.session.agent()).await;
    // The composed natural-turn-end hook: the goal arm first (exclusive priority), the
    // autonomous arm on the fall-through; both arms defer while inline-subagent work is
    // unsettled.
    crate::print_autonomous::wire_continuation_hook(
        engine,
        engine.session.agent(),
        model,
        &goal,
        &autonomous,
        Some(root_node),
    );
    // The autonomous runtime state the session-command executor mutates —
    // `/autonomous` rewrites what the hook, accounting, and exit contract read.
    let autonomous_state = autonomous.state_handle();
    // A failed session command rejects the prompt wait: the raw error prints to stderr and the run
    // exits 1.
    let mut command_failure: Option<String> = None;
    // The `@file` image attachments ride the initial prompt only; the later CLI messages stay text.
    'prompts: for (prompt, images) in options
        .initial_message
        .iter()
        .map(|prompt| (prompt, options.initial_images.clone()))
        .chain(options.messages.iter().map(|prompt| (prompt, Vec::new())))
    {
        // Session commands never reach the model loop: the pre-turn boundary stays theirs to skip
        // and the prompt's turn never exists.
        if let Some(command) = engine.session.classify_session_command(prompt) {
            let execution = crate::print_session_command::execute_prompt_session_command(
                engine,
                &goal,
                model,
                api_key.clone(),
                &autonomous_state,
                boundary,
                &command,
                &images,
            )
            .await;
            if let Some(error) = execution.error {
                command_failure = Some(error);
                break 'prompts;
            }
            // A `/goal` start scheduled its continuation as queued session input: the prompt wait
            // drains it inside the same wait.
            if let Some(continuation) = execution.continuation_message {
                goal.run_session_command_continuation(
                    engine,
                    boundary,
                    model,
                    api_key.clone(),
                    &continuation,
                )
                .await?;
            }
            // The same queue drain a settled turn gets: held continuations and armed steers run as
            // this prompt's follow-up turns.
            goal.drive_boundary(engine, boundary, model, api_key.clone())
                .await?;
            continue;
        }
        boundary
            .run_pre_turn(engine, model, api_key.clone())
            .await?;
        // The prompt runs under the shared auto-retry loop: a transient
        // provider failure backs off and re-issues the turn instead of
        // failing the run (the daemon engine's contract, wired into the
        // daemonless print path).
        let settled = boundary
            .auto_retry()
            .run_turn(
                engine,
                crate::print_auto_retry::TurnAdmission::Prompt {
                    text: prompt,
                    images,
                    options: pa_core::session_engine::PromptOptions::default(),
                },
                boundary.retry_cancel(),
            )
            .await
            .map_err(|error| format!("{error:#}"))?;
        // A cancelled turn (a Ctrl-C that aborted the run or cancelled a
        // retry backoff) ends the prompt loop: the settled aborted row
        // answers the run, and the later prompts never start.
        if settled.stop_reason == pa_agent::types::StopReason::Aborted
            || boundary.retry_cancel().is_cancelled()
        {
            break 'prompts;
        }
        boundary
            .run_at_settled_turn(engine, model, api_key.clone())
            .await?;
        goal.drive_boundary(engine, boundary, model, api_key.clone())
            .await?;
        if boundary.retry_cancel().is_cancelled() {
            break 'prompts;
        }
        // The autonomous arm runs only when the goal does not own the boundary (the goal arm takes
        // exclusive priority).
        if !engine.goal_owns_continuation_wakeup().await {
            // The held threshold continuation drains as this invocation's follow-up
            // turn; the stop surfaces only through the exit contract.
            autonomous
                .drive_boundary(engine, boundary, model, api_key.clone())
                .await
                .map_err(|error| format!("{error:#}"))?;
            if boundary.retry_cancel().is_cancelled() {
                break 'prompts;
            }
        }
    }
    // The rejected prompt wait: print the raw command error to stderr and
    // exit 1 — no later prompts ran.
    if let Some(error) = command_failure {
        eprintln!("{error}");
        goal_accounting.unsubscribe().await;
        accounting.unsubscribe().await;
        if let Some(subscription) = unsubscribe {
            subscription.unsubscribe().await;
        }
        return Ok(1);
    }
    // The #2270 fix: print waits for RLM quiescence — every admitted
    // descendant settles and its replies and notices drain as turns —
    // before the terminal result is selected (json mode keeps streaming;
    // the subscription lives until after the drive). One drive loop then
    // keeps the run alive while deferred work exists: the deferred
    // goal/autonomous continuations deliver after the settle ("no
    // front": the settling child's terminal notice is read first), and
    // the boundary drain runs whatever turns it drained armed — a
    // threshold continuation, a budget steer, more descendants.
    loop {
        // A Ctrl-C that cancelled a retry backoff stops the deferred work
        // too: no continuation turn starts after the user asked to stop.
        if boundary.retry_cancel().is_cancelled() {
            break;
        }
        if crate::print_rlm::drive_to_quiescence(
            root_node,
            engine,
            boundary,
            model,
            api_key.clone(),
        )
        .await?
        {
            continue;
        }
        // Quiescence settled every descendant: only an owed continuation delivers.
        match engine
            .consult_goal_continuation(ContinuationTrigger::OwedRetry, false)
            .await
        {
            GoalContinuationDecision::Minted {
                message: continuation,
                ..
            } => {
                goal.publish_goal_update(engine).await;
                goal.run_queued_turn(engine, boundary, model, api_key.clone(), &continuation)
                    .await?;
                continue;
            }
            // A refused or failed mint can still move the goal (a failed persist fails it).
            GoalContinuationDecision::NotMinted { .. } => goal.publish_goal_update(engine).await,
            GoalContinuationDecision::NotOwned
            | GoalContinuationDecision::NothingOwed
            | GoalContinuationDecision::Owed => {}
        }
        if autonomous
            .deliver_rlm_continuation(engine, boundary, model, api_key.clone())
            .await?
        {
            continue;
        }
        // The boundary drain: turns it ran may spawn descendants or arm
        // more holds, so it reports whether it ran and the loop goes
        // around — the leading quiescence pass then waits for whatever
        // they left behind.
        let mut boundary_ran = goal
            .drive_boundary(engine, boundary, model, api_key.clone())
            .await?;
        if !engine.goal_owns_continuation_wakeup().await {
            boundary_ran |= autonomous
                .drive_boundary(engine, boundary, model, api_key.clone())
                .await?;
        }
        if boundary_ran {
            continue;
        }
        break;
    }
    goal_accounting.unsubscribe().await;
    accounting.unsubscribe().await;
    if let Some(subscription) = unsubscribe {
        subscription.unsubscribe().await;
    }
    // The print-mode exit contract: json mode never derives the exit code from the
    // terminal selection — only the autonomous gates exit non-zero.
    let mut exit_code = 0;
    if !json_mode {
        emit_goal_cap_result(
            &engine.goal_state().await,
            goal_updated_at_start,
            &mut exit_code,
        );
        let state = engine.session.agent().state().await;
        let messages: Vec<pa_types::session::AgentMessage> =
            state.messages.iter().filter_map(json_round_trip).collect();
        emit_text_terminal_result(&messages, &mut exit_code);
    }
    // The autonomous contract applies to both output modes.
    if let Some(stderr) = autonomous.exit_stderr().await {
        eprintln!("{stderr}");
        exit_code = 1;
    }
    Ok(exit_code)
}

/// The text-mode goal outcome: a goal this run drove into the no-progress
/// cap prints the cap reason to stderr and exits 1. A cap an earlier run
/// left (`updated_at` unchanged since the run started) stays silent. Both
/// print paths apply it before the terminal result.
pub(crate) fn emit_goal_cap_result(
    goal: &pa_types::goal::GoalState,
    goal_updated_at_start: Option<u64>,
    exit_code: &mut i32,
) {
    let cap_reason = pa_core::session_engine::goal_driver::CONTINUATION_NO_PROGRESS_CAP_REASON;
    if goal.status == pa_types::goal::GoalStatus::Error
        && goal.last_error.as_deref() == Some(cap_reason)
        && goal.updated_at != goal_updated_at_start
    {
        eprintln!("{cap_reason}");
        *exit_code = 1;
    }
}

/// The text-mode report of a failed refinement; json mode streams the
/// `refine_failed` event instead. Both print paths print it.
pub(crate) fn emit_refinement_failure(error: &str) {
    eprintln!("pa-cli: refinement failed: {error}");
}

/// The text-mode terminal output: the selected primary message (an error to
/// stderr with exit 1, the settled answer to stdout) and the compaction
/// outcomes after it. Both print paths read the session's messages into it.
pub(crate) fn emit_text_terminal_result(
    messages: &[pa_types::session::AgentMessage],
    exit_code: &mut i32,
) {
    let result = pa_core::session_engine::headless::select_headless_terminal_result(messages);
    if let Some(primary) = result.primary {
        if let Some(stderr) = primary.stderr_text(exit_code) {
            eprintln!("{stderr}");
        }
        if *exit_code == 0 {
            if let Some(text) = primary.stdout_text() {
                println!("{text}");
            }
        }
    }
    for outcome in result.compaction_outcomes {
        eprintln!("{}", outcome.content);
        if outcome.outcome == "failed" {
            *exit_code = 1;
        }
    }
}

#[cfg(test)]
mod tests {

    /// Runtime cancellation unblocks a pending writer; ownership must remain
    /// held until that blocking writer finishes, even on errors or unwinding.
    #[test]
    fn print_lease_outlives_runtime_writers_on_every_return_path() {
        #[derive(Clone, Copy)]
        enum Outcome {
            Success,
            Error,
            Panic,
        }
        struct Fixture {
            session_path: std::path::PathBuf,
            agent_dir: std::path::PathBuf,
            outcome: Outcome,
        }
        struct UnblockWriter(std::sync::mpsc::Sender<()>);
        impl Drop for UnblockWriter {
            fn drop(&mut self) {
                let _ = self.0.send(());
            }
        }
        for outcome in [Outcome::Success, Outcome::Error, Outcome::Panic] {
            let home = tempfile::TempDir::new().unwrap();
            let fixture = Fixture {
                session_path: home.path().join("session.jsonl"),
                agent_dir: home.path().join("agent"),
                outcome,
            };
            let held_at_write = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let writer_observation = std::sync::Arc::clone(&held_at_write);
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                super::with_print_runtime(&fixture, |fixture, lease| {
                    Box::pin(async move {
                        *lease = Some(
                            pa_daemon::lease::acquire_runtime_session_lease(
                                &fixture.session_path,
                                &fixture.agent_dir,
                            )
                            .unwrap(),
                        );
                        let (cancel_tx, cancel_rx) = std::sync::mpsc::channel();
                        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
                        tokio::spawn(async move {
                            let _unblock = UnblockWriter(cancel_tx);
                            let _ = ready_tx.send(());
                            std::future::pending::<()>().await;
                        });
                        ready_rx.await.unwrap();
                        let session_path = fixture.session_path.clone();
                        let agent_dir = fixture.agent_dir.clone();
                        let (writer_ready_tx, writer_ready_rx) = tokio::sync::oneshot::channel();
                        tokio::task::spawn_blocking(move || {
                            let _ = writer_ready_tx.send(());
                            cancel_rx.recv().unwrap();
                            writer_observation.store(
                                pa_daemon::lease::live_lease_owner(&agent_dir, &session_path)
                                    .is_some(),
                                std::sync::atomic::Ordering::SeqCst,
                            );
                            std::fs::write(&session_path, "writer settled\n").unwrap();
                        });
                        writer_ready_rx.await.unwrap();
                        match fixture.outcome {
                            Outcome::Success => Ok(0),
                            Outcome::Error => Err("failed after lease acquisition".to_string()),
                            Outcome::Panic => panic!("unwind after lease acquisition"),
                        }
                    })
                })
            }));
            match outcome {
                Outcome::Success => assert_eq!(result.unwrap(), Ok(0)),
                Outcome::Error => assert_eq!(
                    result.unwrap(),
                    Err("failed after lease acquisition".to_string())
                ),
                Outcome::Panic => assert!(result.is_err()),
            }
            assert!(held_at_write.load(std::sync::atomic::Ordering::SeqCst));
            assert_eq!(
                std::fs::read_to_string(&fixture.session_path).unwrap(),
                "writer settled\n"
            );
            assert!(
                pa_daemon::lease::live_lease_owner(&fixture.agent_dir, &fixture.session_path)
                    .is_none()
            );
        }
    }

    /// The settle restores the captured session target only while the slot still holds the route;
    /// a mid-run `/model` switch rewrote the slot, and stays.
    #[test]
    fn headless_image_router_settle_preserves_a_mid_run_model_switch() {
        fn fixture_model(id: &str) -> pa_types::ai::Model {
            pa_types::ai::Model {
                id: id.to_string(),
                name: id.to_string(),
                api: "anthropic-messages".to_string(),
                provider: "anthropic".to_string(),
                base_url: "https://x".to_string(),
                reasoning: true,
                thinking_level_map: None,
                input: vec![
                    pa_types::ai::ModelInput::Text,
                    pa_types::ai::ModelInput::Image,
                ],
                cost: pa_types::ai::ModelCost {
                    input: 1.0.into(),
                    output: 2.0.into(),
                    cache_read: 0.0.into(),
                    cache_write: 0.0.into(),
                },
                context_window: 200_000,
                max_tokens: 8192,
                max_tokens_explicit: false,
                featured: None,
                serving: None,
                headers: None,
                compat: None,
            }
        }
        fn target(
            model: pa_types::ai::Model,
        ) -> pa_core::session_engine::provider_adapter::ProviderTarget {
            pa_core::session_engine::provider_adapter::ProviderTarget {
                api_key: None,
                headers: None,
                model,
                service_tier: None,
            }
        }
        let home = tempfile::TempDir::new().unwrap();
        let agent_dir = home.path().join("agent");
        std::fs::create_dir_all(&agent_dir).unwrap();
        let session_model = fixture_model("session-model");
        let provider_target =
            std::sync::Arc::new(std::sync::RwLock::new(Some(target(session_model.clone()))));
        let armed_target: super::ProviderTargetSlot =
            std::sync::Arc::new(std::sync::RwLock::new(None));
        let router = super::headless_image_model_router(
            &provider_target,
            std::sync::Arc::clone(&armed_target),
            home.path().to_path_buf(),
            agent_dir,
            session_model,
        );
        let expected_route = pa_core::models::ResolvedImageModel {
            model: fixture_model("image-model"),
            thinking_level: pa_types::ai::ModelThinkingLevel::High,
            service_tier: None,
        };
        (router.swap_target)(Some(&expected_route));
        assert_eq!(
            provider_target.read().unwrap().as_ref().unwrap().model.id,
            "image-model"
        );
        let switched_to = target(fixture_model("switched-model"));
        *provider_target.write().unwrap() = Some(switched_to);
        (router.swap_target)(None);
        assert_eq!(
            provider_target.read().unwrap().as_ref().unwrap().model.id,
            "switched-model"
        );
        // The next episode captures the live slot at ITS first arm: its baseline is the post-switch
        // session model.
        (router.swap_target)(Some(&expected_route));
        (router.swap_target)(None);
        assert_eq!(
            provider_target.read().unwrap().as_ref().unwrap().model.id,
            "switched-model"
        );
    }

    /// Serves a settings-declared server through `mcp.config` and resolves settings LIVE: a
    /// rewrite reaches `refresh()`.
    #[tokio::test]
    async fn print_mode_mcp_manager_serves_settings_servers_and_resolves_live() {
        let home = tempfile::TempDir::new().unwrap();
        let cwd = home.path().to_path_buf();
        let agent_dir = home.path().join("agent");
        std::fs::create_dir_all(&agent_dir).unwrap();
        std::fs::write(
            agent_dir.join("settings.json"),
            serde_json::json!({
                "mcpServers": {
                    "fixture-echo": {
                        "type": "stdio",
                        "command": "python3",
                        "args": ["echo.py"]
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        let built_manager = crate::mcp_login::cli_mcp_manager(&cwd, &agent_dir);
        let manager = std::sync::Arc::new(std::sync::Mutex::new(built_manager));
        let gating_manager = std::sync::Arc::clone(&manager);
        let enabled = tokio::task::spawn_blocking(move || {
            gating_manager
                .lock()
                .unwrap()
                .get_enabled_persistent_generic_servers()
        })
        .await
        .unwrap();
        assert_eq!(enabled, vec!["fixture-echo".to_string()]);
        let mut handlers = pa_core::kernel::shared::HostRequestHandlers::default();
        pa_core::mcp::McpManager::register_host_handlers(&manager, &mut handlers);
        let config = handlers.get("mcp.config").unwrap().clone();
        let result = config(pa_core::kernel::shared::HostRequestPayload {
            data: serde_json::json!({ "server": "fixture-echo" }),
        })
        .await
        .unwrap();
        assert_eq!(result["type"], "stdio");
        assert_eq!(result["command"], "python3");
        assert_eq!(result["args"], serde_json::json!(["echo.py"]));
        std::fs::write(
            agent_dir.join("settings.json"),
            serde_json::json!({
                "mcpServers": {
                    "second-echo": {
                        "type": "stdio",
                        "command": "node",
                        "args": ["echo.mjs"]
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        let gating_manager = std::sync::Arc::clone(&manager);
        tokio::task::spawn_blocking(move || {
            let mut manager = gating_manager.lock().unwrap();
            manager.refresh();
            assert_eq!(
                manager.get_enabled_persistent_generic_servers(),
                vec!["second-echo".to_string()]
            );
        })
        .await
        .unwrap();
        let result = config(pa_core::kernel::shared::HostRequestPayload {
            data: serde_json::json!({ "server": "second-echo" }),
        })
        .await
        .unwrap();
        assert_eq!(
            result["command"], "node",
            "the already-registered handler serves the live integrations"
        );
        let withdrawn = config(pa_core::kernel::shared::HostRequestPayload {
            data: serde_json::json!({ "server": "fixture-echo" }),
        })
        .await
        .unwrap();
        assert!(
            withdrawn.as_object().unwrap().is_empty(),
            "the rewrite withdrew the old server from the live integrations"
        );
    }

    /// Local service-catalog sources reach the catalog resolution; dropping the declaration
    /// withdraws the entry on the next resolve.
    #[test]
    fn print_mode_mcp_manager_resolves_declared_catalog_sources() {
        let home = tempfile::TempDir::new().unwrap();
        let agent_dir = home.path().join("agent");
        std::fs::create_dir_all(&agent_dir).unwrap();
        let catalog = home.path().join("local-catalog.json");
        std::fs::write(
            &catalog,
            serde_json::json!({
                "version": 1,
                "entries": [{
                    "server": "my-local", "service": "my-local", "label": "My Local",
                    "url": "https://my-local.example/mcp", "aliases": [],
                    "transport": { "type": "http", "url": "https://my-local.example/mcp" },
                    "auth": { "strategy": "oauth", "clientRegistration": "dynamic" },
                    "setup": { "status": "ready" },
                    "verification": { "status": "unverified" },
                    "legacyBuiltin": false,
                    "provenance": [{ "source": "user" }]
                }]
            })
            .to_string(),
        )
        .unwrap();
        let settings = |sources: &[&str]| {
            serde_json::json!({
                "mcpCatalogSources": sources
                    .iter()
                    .map(std::string::ToString::to_string)
                    .collect::<Vec<_>>()
            })
            .to_string()
        };
        std::fs::write(
            agent_dir.join("settings.json"),
            settings(&[&catalog.display().to_string()]),
        )
        .unwrap();
        let mut manager = crate::mcp_login::cli_mcp_manager(home.path(), &agent_dir);
        let my_local = manager
            .service_descriptors()
            .iter()
            .find(|service| service.service_id == "my-local")
            .expect("declared source entry resolved");
        assert!(my_local.local_source);
        std::fs::write(agent_dir.join("settings.json"), settings(&[])).unwrap();
        manager.refresh();
        assert!(
            !manager
                .service_descriptors()
                .iter()
                .any(|service| service.service_id == "my-local"),
            "the dropped source no longer resolves"
        );
    }
    #[tokio::test]
    async fn configured_transport_applies_settings_layering_and_preserves_explicit_override() {
        use super::{with_configured_transport, LlmContext, StreamFn, StreamRequestOptions};
        use pa_agent::types::Model as AgentModel;

        let dir = tempfile::TempDir::new().unwrap();
        let cwd = dir.path().join("project");
        let agent_dir = dir.path().join("agent");
        std::fs::create_dir_all(cwd.join(".prime/agent")).unwrap();
        std::fs::create_dir_all(&agent_dir).unwrap();

        let observed = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let observed_inner = std::sync::Arc::clone(&observed);
        let inner: StreamFn = std::sync::Arc::new(move |_model, _context, options| {
            observed_inner.lock().unwrap().push(options.transport);
            Box::pin(async { Err(anyhow::anyhow!("stop")) })
        });
        let wrapped = with_configured_transport(inner, cwd.clone(), agent_dir.clone());

        // 1. Default (absent / auto) leaves options.transport as None.
        let _ = wrapped(
            AgentModel::unknown(),
            LlmContext::default(),
            StreamRequestOptions::default(),
        )
        .await;

        // 2. Persisted global "sse" pins Transport::Sse.
        std::fs::write(
            agent_dir.join("settings.json"),
            serde_json::json!({ "transport": "sse" }).to_string(),
        )
        .unwrap();
        let _ = wrapped(
            AgentModel::unknown(),
            LlmContext::default(),
            StreamRequestOptions::default(),
        )
        .await;

        // 3. Explicit per-request transport is never overwritten.
        let _ = wrapped(
            AgentModel::unknown(),
            LlmContext::default(),
            StreamRequestOptions {
                transport: Some(pa_agent::types::Transport::Websocket),
                ..Default::default()
            },
        )
        .await;

        // 4. Project settings override global settings (e.g. websocket-cached).
        std::fs::write(
            cwd.join(".prime/agent/settings.json"),
            serde_json::json!({ "transport": "websocket-cached" }).to_string(),
        )
        .unwrap();
        let _ = wrapped(
            AgentModel::unknown(),
            LlmContext::default(),
            StreamRequestOptions::default(),
        )
        .await;

        // 5. Setting project back to "auto" restores None.
        std::fs::write(
            cwd.join(".prime/agent/settings.json"),
            serde_json::json!({ "transport": "auto" }).to_string(),
        )
        .unwrap();
        let _ = wrapped(
            AgentModel::unknown(),
            LlmContext::default(),
            StreamRequestOptions::default(),
        )
        .await;

        assert_eq!(
            *observed.lock().unwrap(),
            vec![
                None,
                Some(pa_agent::types::Transport::Sse),
                Some(pa_agent::types::Transport::Websocket),
                Some(pa_agent::types::Transport::WebsocketCached),
                None,
            ]
        );
    }

    #[tokio::test]
    async fn standalone_rpc_and_daemonless_print_honor_persisted_sse_transport_over_loopback() {
        use super::{
            build_headless_engine_with, AppMode, HeadlessEmbedding, LlmContext, RunOptions,
            StreamRequestOptions,
        };
        use crate::mode::{RuntimeConfig, SessionOptions};
        use pa_agent::types::Model as AgentModel;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        // Valid dummy JWT carrying `chatgpt_account_id` required by openai-codex-responses.
        let dummy_jwt = "eyJhbGciOiJub25lIiwidHlwIjoiSldUIn0.eyJodHRwczovL2FwaS5vcGVuYWkuY29tL2F1dGgiOnsiY2hhdGdwdF9hY2NvdW50X2lkIjoiYWNjdF90ZXN0In19.sig";

        for (mode, embedding_is_rpc) in [(AppMode::Print, false), (AppMode::Rpc, true)] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let captured = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
            let captured_srv = std::sync::Arc::clone(&captured);
            let server = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                *captured_srv.lock().unwrap() = String::from_utf8_lossy(&buf[..n]).into_owned();
                let sse_data = serde_json::json!({
                    "type": "response.completed",
                    "response": {
                        "id": "resp_1",
                        "status": "completed",
                        "output": [{
                            "type": "message",
                            "id": "msg_1",
                            "role": "assistant",
                            "status": "completed",
                            "content": [{"type": "output_text", "text": "ok"}]
                        }],
                        "usage": {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2}
                    }
                });
                let sse = format!("event: response.completed\ndata: {sse_data}\n\n");
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                );
                let _ = socket.write_all(resp.as_bytes()).await;
            });

            let dir = tempfile::TempDir::new().unwrap();
            let cwd = dir.path().join("work");
            let agent_dir = dir.path().join("agent");
            std::fs::create_dir_all(&cwd).unwrap();
            std::fs::create_dir_all(&agent_dir).unwrap();
            std::fs::write(
                agent_dir.join("models.json"),
                serde_json::json!({
                    "providers": {
                        "openai-codex": {
                            "api": "openai-codex-responses",
                            "baseUrl": format!("http://{addr}"),
                            "apiKey": dummy_jwt,
                            "models": [{
                                "id": "codex-loopback",
                                "name": "Codex Loopback",
                                "contextWindow": 128_000,
                                "maxTokens": 4096
                            }]
                        }
                    }
                })
                .to_string(),
            )
            .unwrap();
            std::fs::write(
                agent_dir.join("settings.json"),
                serde_json::json!({ "transport": "sse" }).to_string(),
            )
            .unwrap();

            let run_options = RunOptions {
                app_mode: mode,
                config: RuntimeConfig {
                    cwd: cwd.clone(),
                    agent_dir: agent_dir.clone(),
                    provider: Some("openai-codex".to_string()),
                    model: Some("codex-loopback".to_string()),
                    telemetry_disabled: true,
                    ..Default::default()
                },
                session: SessionOptions {
                    no_session: true,
                    ..Default::default()
                },
                messages: Vec::new(),
                file_args: Vec::new(),
                daemon_socket: None,
                a2a: crate::args::A2aArgs::default(),
                list_models: None,
                initial_message: None,
                initial_images: Vec::new(),
                verbose: false,
                offline: false,
                agents_view_requested: false,
                attach_agent: None,
            };

            let session_manager = pa_core::session::manager::SessionManager::in_memory(&cwd);
            let embedding = if embedding_is_rpc {
                HeadlessEmbedding::Rpc {
                    kernel_ready_gate: None,
                }
            } else {
                let root_node = crate::print_rlm::root_node(&run_options, &session_manager, None);
                HeadlessEmbedding::Root { node: root_node }
            };
            let built = build_headless_engine_with(
                &run_options,
                Some(session_manager),
                if embedding_is_rpc { "rpc" } else { "print" },
                &embedding,
            )
            .await
            .expect("build headless engine");

            let stream_fn = built
                .engine
                .session
                .agent()
                .stream_fn()
                .expect("stream_fn wired")
                .clone();
            let mut stream = stream_fn(
                AgentModel::unknown(),
                LlmContext::default(),
                StreamRequestOptions::default(),
            )
            .await
            .expect("stream request");
            let _ = stream.result().await;
            server.await.unwrap();

            let req = captured.lock().unwrap().clone();
            assert!(
                req.starts_with("POST "),
                "mode={mode:?}: persisted transport=sse must issue HTTP POST SSE, got: {req}"
            );
            assert!(
                !req.to_ascii_lowercase().contains("upgrade: websocket"),
                "mode={mode:?}: persisted transport=sse must not dial WebSocket Upgrade, got: {req}"
            );
        }
    }
}

#[cfg(test)]
#[path = "print_model_tests.rs"]
mod print_model_tests;
