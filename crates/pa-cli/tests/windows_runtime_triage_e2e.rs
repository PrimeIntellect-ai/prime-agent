#![allow(clippy::large_futures, clippy::too_many_lines)]

#[cfg(target_os = "linux")]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use pa_tui::interactive::{
    HeadlessPlan, HeadlessStep, InteractiveOptions, ModelSelection, SessionSelection, UiMode,
};
use serde_json::{json, Map, Value};

struct Supervisor {
    child: Child,
    socket: PathBuf,
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        stop_supervisor(self);
    }
}

fn stop_supervisor(supervisor: &mut Supervisor) {
    let socket = supervisor.socket.clone();
    let shutdown = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("shutdown runtime");
        runtime.block_on(async move {
            let Ok((client, events)) = pa_tui::daemon_client::DaemonClient::connect(&socket).await
            else {
                return;
            };
            let shutdown = pa_types::daemon::DaemonCommand::Shutdown {
                id: None,
                force: Some(true),
                rest: Map::default(),
            };
            let _ = client.request_with_timeout(shutdown, 1_500).await;
            client.close();
            drop(events);
        });
    });
    let _ = shutdown.join();
    let _ = supervisor.child.kill();
    let _ = supervisor.child.wait();
}

fn daemon_endpoint(dir: &Path) -> PathBuf {
    #[cfg(unix)]
    {
        dir.join("daemon.sock")
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|stamp| stamp.as_nanos())
            .unwrap_or_default();
        PathBuf::from(format!(
            r"\\.\pipe\prime-agent-triage-{}-{unique}",
            std::process::id()
        ))
    }
}

// The supervisor child is killed and reaped by `Supervisor`'s Drop; the lint cannot see past the spawn site.
#[allow(clippy::zombie_processes)]
fn spawn_supervisor(dir: &Path) -> Supervisor {
    let socket = daemon_endpoint(dir);
    let agent_dir = dir.join("agent");
    std::fs::create_dir_all(&agent_dir).expect("agent dir");
    let mut command = Command::new(env!("CARGO_BIN_EXE_prime-agent"));
    command
        .args(["--mode", "daemon", "--daemon-socket"])
        .arg(&socket)
        .env("PRIME_AGENT_CODING_AGENT_DIR", &agent_dir)
        .env("PI_OFFLINE", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for var in [
        pa_daemon::worker::WORKER_ROLE_ENV,
        pa_daemon::worker::WORKER_TOKEN_ENV,
        pa_daemon::worker::WORKER_ACTIVE_SESSION_ID_ENV,
        pa_daemon::worker::WORKER_RECOVERY_JOURNAL_ENV,
        pa_daemon::worker::WORKER_SUPERVISOR_SOCKET_ENV,
        pa_daemon::worker::WORKER_SOCKET_ENV,
        pa_daemon::worker::WORKER_INSTANCE_ID_ENV,
        pa_daemon::worker::WORKER_SCRIPT_ENV,
    ] {
        command.env_remove(var);
    }
    for provider in pa_ai::models_generated::get_providers() {
        if let Some(vars) = pa_ai::env_api_keys::get_api_key_env_vars(provider) {
            for var in vars {
                command.env_remove(var);
            }
        }
    }
    command.env_remove("PRIME_TEAM_ID");
    command.env(
        pa_daemon::worker::WORKER_SUPERVISOR_LOST_EXIT_MS_ENV,
        "15000",
    );
    command.env("PA_DAEMON_WORKER_CONNECT_TIMEOUT_MS", "90000");
    // Die with this test binary on Linux (the protocol teardown below is
    // the exit path; this is the backstop for a failing test).
    #[cfg(target_os = "linux")]
    unsafe {
        command.pre_exec(move || {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
            Ok(())
        });
    }
    let child = command.spawn().expect("spawn prime-agent --mode daemon");
    Supervisor { child, socket }
}

fn drain_session_lease(agent_dir: &Path, session_path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(45);
    while Instant::now() < deadline {
        if pa_daemon::lease::live_lease_owner(agent_dir, session_path).is_none() {
            return;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    panic!("the killed daemon's worker still held the session lease past the drain bound");
}

async fn wait_for_daemon(socket: &Path) {
    let deadline = Instant::now() + Duration::from_secs(90);
    while Instant::now() < deadline {
        if let Ok((client, events)) = pa_tui::daemon_client::DaemonClient::connect(socket).await {
            client.close();
            drop(events);
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("the supervisor never answered a client connect");
}

fn tui_options(socket: &Path, session_dir: &Path, script: &Path) -> InteractiveOptions {
    InteractiveOptions {
        socket_path: socket.to_path_buf(),
        cwd: session_dir.to_path_buf(),
        model_catalog: Vec::new(),
        model_configured_providers: std::collections::HashSet::default(),
        model_recent_models: Vec::new(),
        default_thinking_level: None,
        session_dir: Some(session_dir.to_path_buf()),
        script_path: Some(script.to_path_buf()),
        model_selection: ModelSelection::default(),
        no_session: false,
        session: SessionSelection::New,
        initial_message: None,
        show_images: true,
        fullscreen_mouse: true,
        theme: "prime".to_string(),
        code_block_indent: "  ".to_string(),
        tree_filter_mode: String::new(),
        branch_summary_skip_prompt: false,
        version: "0.0.0".to_string(),
        onboarding: None,
        telemetry_disabled: Some(true),
        client_auth: None,
        traces: None,
        provider_auth: None,
        update_commands: None,
        telemetry: None,
        keybindings: pa_tui::keybindings::KeybindingsManager::new(),
        session_rlm_depth: None,
        session_has_children: false,
        restore_dock_focus: false,
        client_settings: None,
        prompt_stash: std::sync::Arc::default(),
    }
}

const HEADLESS_RUN_BOUND: Duration = Duration::from_secs(180);

async fn run_headless_bounded(
    options: InteractiveOptions,
    plan: HeadlessPlan,
) -> pa_tui::interactive::InteractiveOutcome {
    match tokio::time::timeout(
        HEADLESS_RUN_BOUND,
        pa_tui::interactive::run_interactive(options, UiMode::Headless(plan)),
    )
    .await
    {
        Ok(outcome) => outcome.expect("interactive run"),
        Err(tokio::time::error::Elapsed { .. }) => {
            panic!("the headless run exceeded {HEADLESS_RUN_BOUND:?}: the wedge class - a turn never settled")
        }
    }
}

fn dump_frames(scenario: &str, frames: &[String]) {
    let Ok(dir) = std::env::var("WINDOWS_RUNTIME_TRIAGE_DUMP_DIR") else {
        eprintln!("{scenario}: WINDOWS_RUNTIME_TRIAGE_DUMP_DIR unset - no pane dump written");
        return;
    };
    let dir = PathBuf::from(dir);
    std::fs::create_dir_all(&dir).expect("create the dump dir");
    for (index, frame) in frames.iter().enumerate() {
        let path = dir.join(format!("{scenario}-frame-{index:03}.txt"));
        std::fs::write(path, frame).expect("write the pane dump");
    }
    let joined = dir.join(format!("{scenario}-frames.txt"));
    std::fs::write(joined, frames.join("\n")).expect("write the joined pane dump");
}

#[allow(clippy::too_many_arguments)]
async fn create_session_via_daemon(
    socket: &Path,
    script_path: &Path,
    script: &Value,
    cwd: &Path,
    session_dir: &Path,
    name: Option<&str>,
    parent_session_path: Option<&Path>,
    rlm_depth: Option<u64>,
) -> String {
    std::fs::write(script_path, script.to_string()).expect("write script");
    let (client, _events) = pa_tui::daemon_client::DaemonClient::connect(socket)
        .await
        .expect("connect supervisor");
    let mut config = json!({
        "cwd": cwd.display().to_string(),
        "sessionDir": session_dir.display().to_string(),
        "script": script_path.display().to_string(),
        "telemetryDisabled": true,
    });
    if let Some(parent) = parent_session_path {
        config["parentSessionPath"] = json!(parent.display().to_string());
        config["rlmDepth"] = json!(rlm_depth.unwrap_or(1));
    }
    let data = client
        .request_ok(pa_types::daemon::DaemonCommand::Create {
            id: None,
            session_path: None,
            continue_recent: None,
            no_session: None,
            name: name.map(str::to_string),
            config: Some(config),
            telemetry_disabled: None,
            runtime_metadata: None,
            lifecycle: None,
            env: None,
            launch_env: None,
            rest: Map::default(),
        })
        .await
        .expect("create session");
    client.close();
    data.get("sessionId")
        .or_else(|| data.get("id"))
        .and_then(Value::as_str)
        .expect("session id")
        .to_string()
}

fn session_files(session_dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(session_dir)
        .expect("session dir")
        .flatten()
    {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) == Some("jsonl") {
            files.push(path);
        }
    }
    files.sort();
    files
}

fn the_session_file(session_dir: &Path) -> (PathBuf, String) {
    let files = session_files(session_dir);
    assert_eq!(files.len(), 1, "exactly one session file: {files:?}");
    let path = files[0].clone();
    let header = pa_daemon::session_store::read_session_header(&path)
        .expect("the session file carries a readable header");
    (path, header.id)
}

#[tokio::test]
async fn tui_reopen_renders_the_old_history() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let agent_dir = dir.path().join("agent");
    let session_dir = agent_dir.join("sessions");
    std::fs::create_dir_all(&session_dir).expect("session dir");
    let script_path = dir.path().join("reopen-script.json");

    std::fs::write(
        &script_path,
        json!({ "responses": [
            { "text": "the reopen battery reply one" },
            { "text": "the reopen battery reply two" },
        ]})
        .to_string(),
    )
    .expect("write script");
    let mut supervisor = spawn_supervisor(dir.path());
    wait_for_daemon(&supervisor.socket).await;
    let mut options = tui_options(&supervisor.socket, &session_dir, &script_path);
    options.cwd = dir.path().to_path_buf();
    let plan = HeadlessPlan {
        steps: vec![
            HeadlessStep::Submit("the reopen battery question".to_string()),
            HeadlessStep::WaitIdle { timeout_ms: 60_000 },
            HeadlessStep::Submit("the reopen battery follow up".to_string()),
            HeadlessStep::WaitIdle { timeout_ms: 60_000 },
        ],
        width: 100,
        height: 30,
    };
    let first = run_headless_bounded(options, plan).await;
    assert!(!first.frames.is_empty(), "the first run captured frames");
    let rendered = first.frames.join("\n");
    assert!(
        rendered.contains("the reopen battery reply one"),
        "the first scripted turn rendered:\n{rendered}"
    );
    drop(first);

    let (session_path, session_id) = the_session_file(&session_dir);
    assert!(
        std::fs::read(&session_path)
            .expect("the session file persisted")
            .len()
            > 100,
        "the session file holds the turns"
    );

    stop_supervisor(&mut supervisor);
    // The killed supervisor's session workers can outlive it (unix's
    // PDEATHSIG kills only the supervisor's own child; Windows has no
    // equivalent - the worker exits on its supervisor-lost watchdog),
    // and a lingering worker holds the session's runtime lease: a
    // reopen before it exits answers the session-hold refusal, not the
    drain_session_lease(&agent_dir, &session_path);
    let second_supervisor = spawn_supervisor(dir.path());
    wait_for_daemon(&second_supervisor.socket).await;

    let mut options = tui_options(&second_supervisor.socket, &session_dir, &script_path);
    options.cwd = dir.path().to_path_buf();
    options.session = SessionSelection::Resume(session_path.clone());
    let plan = HeadlessPlan {
        steps: vec![HeadlessStep::WaitRender {
            needle: "the reopen battery reply one".to_string(),
            timeout_ms: 60_000,
        }],
        width: 100,
        height: 30,
    };
    let reopened = run_headless_bounded(options, plan).await;
    dump_frames("reopen-history", &reopened.frames);
    assert_eq!(
        reopened.session_id, session_id,
        "the reopen attached the stored session, not a new one"
    );
    let rendered = reopened.frames.join("\n");
    assert!(
        rendered.contains("the reopen battery question"),
        "the OLD user message renders on reopen (the operator's report 1):\n{rendered}"
    );
    assert!(
        rendered.contains("the reopen battery reply one"),
        "the OLD scripted reply renders on reopen (the operator's report 1):\n{rendered}"
    );
    assert!(
        rendered.contains("the reopen battery reply two"),
        "the second OLD scripted reply renders on reopen:\n{rendered}"
    );
    dump_frames("reopen-history", &reopened.frames);
}

#[tokio::test]
async fn subagent_session_stays_a_distinct_store_entry() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let agent_dir = dir.path().join("agent");
    let session_dir = agent_dir.join("sessions");
    std::fs::create_dir_all(&session_dir).expect("session dir");
    let supervisor = spawn_supervisor(dir.path());
    wait_for_daemon(&supervisor.socket).await;

    let parent_script = dir.path().join("parent-script.json");
    create_session_via_daemon(
        &supervisor.socket,
        &parent_script,
        &json!({ "responses": [ { "text": "the parent orchestrates" } ] }),
        dir.path(),
        &session_dir,
        Some("triage-parent"),
        None,
        None,
    )
    .await;
    let (parent_path, parent_id) = the_session_file(&session_dir);

    let child_script = dir.path().join("child-script.json");
    let child_id = create_session_via_daemon(
        &supervisor.socket,
        &child_script,
        &json!({ "responses": [ { "text": "the child works" } ] }),
        dir.path(),
        &session_dir,
        Some("triage-child"),
        Some(&parent_path),
        Some(1),
    )
    .await;
    assert_ne!(parent_id, child_id, "the child is its own session");

    let files = session_files(&session_dir);
    assert_eq!(files.len(), 2, "two distinct store entries: {files:?}");
    let child_path = files
        .iter()
        .find(|path| path.as_path() != parent_path.as_path())
        .expect("the child's own file")
        .clone();
    let parent_header =
        pa_daemon::session_store::read_session_header(&parent_path).expect("parent header");
    let child_header =
        pa_daemon::session_store::read_session_header(&child_path).expect("child header");
    assert_eq!(parent_header.id, parent_id);
    assert_eq!(child_header.id, child_id);
    assert_ne!(parent_path, child_path, "separate store files");
    assert_eq!(
        child_header.parent_session.as_deref().map(Path::new),
        Some(parent_path.as_path()),
        "the child's header names the parent's file"
    );
    assert_eq!(child_header.rlm_depth, Some(1), "the child's depth");
    assert!(
        parent_header.parent_session.is_none(),
        "the parent stays a root"
    );

    let (client, _events) = pa_tui::daemon_client::DaemonClient::connect(&supervisor.socket)
        .await
        .expect("connect supervisor");
    let list = client
        .request_ok(pa_types::daemon::DaemonCommand::List {
            id: None,
            all: None,
            cwd: None,
            session_dir: None,
            include_client_owned: None,
            rest: Map::default(),
        })
        .await
        .expect("list");
    client.close();
    let sessions = list["sessions"].as_array().cloned().unwrap_or_default();
    let parent_row = sessions
        .iter()
        .find(|row| row["sessionFile"] == json!(parent_path.display().to_string()))
        .expect("the parent row names the parent file");
    let child_row = sessions
        .iter()
        .find(|row| row["sessionFile"] == json!(child_path.display().to_string()))
        .expect("the child row names the child's OWN file");
    assert_eq!(
        parent_row["sessionId"],
        json!(parent_id),
        "the parent row's session id: {parent_row}"
    );
    assert_eq!(
        child_row["sessionId"],
        json!(child_id),
        "the child row's session id: {child_row}"
    );

    let options = pa_tui::agents_view::AgentsViewOptions {
        socket_path: supervisor.socket.clone(),
        cwd: dir.path().to_path_buf(),
        session_dir: Some(session_dir.clone()),
        theme: "prime".to_string(),
        theme_context: pa_tui::theme::ThemeLoadContext::default(),
        theme_resolution: None,
        version: "0.0.0".to_string(),
        anchor_session_id: None,
        scope: None,
        query: None,
        expanded_ancestors: Vec::new(),
        selected_row_identity: None,
        selected_key: None,
        status_message: None,
        keybindings: pa_tui::keybindings::KeybindingsManager::new(),
        show_hardware_cursor: false,
        incident_notice_state: None,
        create_config: serde_json::json!({}),
    };
    let plan = pa_tui::agents_view::AgentsHeadlessPlan {
        steps: vec![
            pa_tui::agents_view::AgentsStep::WaitSettle { timeout_ms: 30_000 },
            pa_tui::agents_view::AgentsStep::Key("alt+right".to_string()),
            pa_tui::agents_view::AgentsStep::WaitSettle { timeout_ms: 30_000 },
        ],
        width: 120,
        height: 36,
    };
    let view = pa_tui::agents_view::run_agents_view(
        options,
        pa_tui::agents_view::AgentsViewUiMode::Headless(plan),
        None,
    )
    .await
    .expect("agents view run")
    .outcome;
    dump_frames("subagent-distinct", &view.frames);
    let rendered = view.frames.join("\n");
    assert!(
        rendered.contains("triage-parent"),
        "the parent's own session row renders:\n{rendered}"
    );
    assert!(
        rendered.contains("triage-child"),
        "the child's own session row renders nested under the parent:\n{rendered}"
    );
    assert!(
        rendered.contains("1 subagent"),
        "the parent's summary row counts its distinct child:\n{rendered}"
    );
}

#[tokio::test]
async fn agent_message_rows_dump_their_glyphs() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let agent_dir = dir.path().join("agent");
    let session_dir = agent_dir.join("sessions");
    std::fs::create_dir_all(&session_dir).expect("session dir");
    let script_path = dir.path().join("glyph-script.json");
    std::fs::write(
        &script_path,
        json!({ "responses": [ { "text": "reply café 中文 ◆ ▸" } ] }).to_string(),
    )
    .expect("write script");
    let supervisor = spawn_supervisor(dir.path());
    wait_for_daemon(&supervisor.socket).await;
    let mut options = tui_options(&supervisor.socket, &session_dir, &script_path);
    options.cwd = dir.path().to_path_buf();
    let plan = HeadlessPlan {
        steps: vec![
            HeadlessStep::Submit("question café 中文 ◆ ▸".to_string()),
            HeadlessStep::WaitIdle { timeout_ms: 60_000 },
        ],
        width: 100,
        height: 30,
    };
    let outcome = run_headless_bounded(options, plan).await;
    dump_frames("glyph-rows", &outcome.frames);
    let rendered = outcome.frames.join("\n");
    assert!(
        rendered.contains("question café 中文 ◆ ▸"),
        "the user message row renders:\n{rendered}"
    );
    assert!(
        rendered.contains("reply café 中文 ◆ ▸"),
        "the agent message row renders:\n{rendered}"
    );
}
