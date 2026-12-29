// large_futures: interactive headless runs hold stack futures by design.
// too_many_lines: E2E transcript setup stays inline for readability.
#![allow(clippy::large_futures, clippy::too_many_lines)]
#![cfg(unix)]

#[path = "../../pa-daemon/tests/support/daemon_socket.rs"]
mod daemon_socket;

use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use pa_tui::agents_view::{AgentsHeadlessPlan, AgentsStep, AgentsViewOptions, AgentsViewUiMode};
use pa_tui::interactive::{
    HeadlessPlan, HeadlessStep, InteractiveOptions, ModelSelection, SessionSelection, UiMode,
};

struct Supervisor {
    child: Child,
    socket: PathBuf,
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        graceful_shutdown(&self.socket);
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_file(&self.socket);
    }
}

fn graceful_shutdown(socket: &Path) {
    let Ok(stream) = UnixStream::connect(socket) else {
        return;
    };
    let Ok(write_half) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(stream);
    let mut writer = write_half;
    let mut hello = String::new();
    let _ = reader.read_line(&mut hello);
    let command = serde_json::json!({
        "type": "command",
        "id": "test-shutdown",
        "protocol": { "name": "prime-agent.daemon", "version": 7 },
        "command": { "type": "shutdown" },
    });
    let Ok(mut line) = serde_json::to_string(&command) else {
        return;
    };
    line.push('\n');
    if writer.write_all(line.as_bytes()).is_err() {
        return;
    }
    let _ = writer.flush();
    let _ = reader
        .get_ref()
        .set_read_timeout(Some(Duration::from_secs(5)));
    let mut response = String::new();
    let _ = reader.read_line(&mut response);
}

// The Supervisor holds the Child so its Drop owns the protocol shutdown,
// the kill, and the wait; the lint wants the reap inline instead.
#[allow(clippy::zombie_processes)]
fn spawn_supervisor(dir: &Path) -> Supervisor {
    let socket = dir.join("daemon.sock");
    let agent_dir = dir.join("agent");
    std::fs::create_dir_all(&agent_dir).expect("agent dir");
    let mut command = Command::new(env!("CARGO_BIN_EXE_prime-agent"));
    command
        .args(["--mode", "daemon", "--daemon-socket"])
        .arg(&socket)
        .env("PRIME_AGENT_CODING_AGENT_DIR", &agent_dir)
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
    command.env(
        pa_daemon::worker::WORKER_SUPERVISOR_LOST_EXIT_MS_ENV,
        "15000",
    );
    let child = command.spawn().expect("spawn prime-agent --mode daemon");
    daemon_socket::wait_until_listening(&socket, Duration::from_secs(15));
    Supervisor { child, socket }
}

fn write_fixture(dir: &Path, id: &str, name: &str, turns: &[(&str, &str)]) -> PathBuf {
    let path = dir.join(format!("{id}.jsonl"));
    let mut content = format!(
        "{{\"type\":\"session\",\"version\":3,\"id\":\"{id}\",\"timestamp\":\"2024-01-01T00:00:00.000Z\",\"cwd\":\"/tmp\"}}\n"
    );
    let _ = writeln!(content,
        "{{\"type\":\"session_info\",\"id\":\"{id}-info\",\"timestamp\":\"2024-01-01T00:00:00.000Z\",\"name\":\"{name}\"}}"
    );
    for (index, (user, assistant)) in turns.iter().enumerate() {
        let _ = writeln!(content,
            "{{\"type\":\"message\",\"id\":\"{id}-m{index}u\",\"timestamp\":\"2024-01-01T00:00:0{index}.000Z\",\"message\":{{\"role\":\"user\",\"content\":\"{user}\",\"timestamp\":{}}}}}",
            index * 1000
        );
        let _ = writeln!(content,
            "{{\"type\":\"message\",\"id\":\"{id}-m{index}a\",\"timestamp\":\"2024-01-01T00:00:0{index}.000Z\",\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"text\",\"text\":\"{assistant}\"}}],\"timestamp\":{}}}}}",
            index * 1000 + 1
        );
    }
    std::fs::write(&path, content).expect("write fixture");
    path
}

fn resume_keybindings() -> pa_tui::keybindings::KeybindingsManager {
    let mut cfg = pa_tui::keybindings::KeybindingsConfig::new();
    cfg.insert("app.session.resume".to_string(), vec!["f2".to_string()]);
    pa_tui::keybindings::KeybindingsManager::with_user_bindings(cfg)
}

fn session_options(
    socket: &Path,
    session_dir: &Path,
    session: SessionSelection,
    prompt_stash: std::sync::Arc<std::sync::Mutex<pa_tui::prompt_stash::PromptStashStore>>,
) -> InteractiveOptions {
    InteractiveOptions {
        socket_path: socket.to_path_buf(),
        cwd: PathBuf::from("/tmp"),
        model_catalog: Vec::new(),
        model_configured_providers: std::collections::HashSet::default(),
        model_recent_models: Vec::new(),
        default_thinking_level: None,
        session_dir: Some(session_dir.to_path_buf()),
        script_path: None,
        model_selection: ModelSelection::default(),
        no_session: false,
        session,
        initial_message: None,
        show_images: true,
        fullscreen_mouse: true,
        theme: "prime".to_string(),
        code_block_indent: "  ".to_string(),
        mermaid_mode: pa_tui::markdown::MermaidMode::default(),
        tree_filter_mode: String::new(),
        branch_summary_skip_prompt: false,
        version: "0.0.0".to_string(),
        onboarding: None,
        telemetry_disabled: None,
        client_auth: None,
        traces: None,
        provider_auth: None,
        update_commands: None,
        client_settings: None,
        telemetry: None,
        keybindings: resume_keybindings(),
        session_rlm_depth: None,
        prompt_stash,
        session_has_children: false,
        restore_dock_focus: false,
    }
}

fn view_options(socket: &Path, session_dir: &Path, origin: Option<String>) -> AgentsViewOptions {
    AgentsViewOptions {
        socket_path: socket.to_path_buf(),
        cwd: PathBuf::from("/tmp"),
        session_dir: Some(session_dir.to_path_buf()),
        theme: "prime".to_string(),
        theme_context: pa_tui::theme::ThemeLoadContext::default(),
        theme_resolution: None,
        version: "0.0.0".to_string(),
        anchor_session_id: None,
        origin_active_session_id: origin,
        scope: None,
        query: None,
        expanded_ancestors: Vec::new(),
        selected_row_identity: None,
        selected_key: None,
        status_message: None,
        keybindings: pa_tui::keybindings::KeybindingsManager::new(),
        show_hardware_cursor: false,
        incident_notice_state: None,
        client_settings: None,
        create_config: serde_json::json!({}),
    }
}

#[tokio::test]
async fn escape_returns_a_chat_opened_resume_to_the_draft_chat() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let agent_dir = dir.path().join("agent");
    let session_dir = agent_dir.join("sessions");
    std::fs::create_dir_all(&session_dir).expect("session dir");
    let supervisor = spawn_supervisor(dir.path());

    let fixture = write_fixture(
        &session_dir,
        "draft-01",
        "draft holder",
        &[("open the picker", "the picker is open")],
    );
    let prompt_stash: std::sync::Arc<std::sync::Mutex<pa_tui::prompt_stash::PromptStashStore>> =
        std::sync::Arc::default();

    let draft = "gateway draft that must survive the picker";
    let plan = HeadlessPlan {
        steps: vec![
            HeadlessStep::WaitIdle { timeout_ms: 15_000 },
            HeadlessStep::Type(draft.to_string()),
            HeadlessStep::Key(crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::F(2),
                crossterm::event::KeyModifiers::NONE,
            )),
        ],
        width: 120,
        height: 36,
    };
    let run = pa_tui::interactive::run_interactive(
        session_options(
            &supervisor.socket,
            &session_dir,
            SessionSelection::Resume(fixture),
            prompt_stash.clone(),
        ),
        UiMode::Headless(plan),
    )
    .await
    .expect("chat run with an unsubmitted draft");
    assert!(
        run.return_to_agents_view,
        "the resume key opened the picker without submitting the draft"
    );
    assert!(
        run.agents_view_scope.is_none(),
        "the chat-opened picker is the global view, not a scope"
    );
    let origin = (!run.active_session_id.is_empty())
        .then(|| run.active_session_id.clone())
        .expect("the chat names its active session");

    let plan = AgentsHeadlessPlan {
        steps: vec![
            AgentsStep::WaitSettle { timeout_ms: 2_000 },
            AgentsStep::Key("escape".to_string()),
        ],
        width: 120,
        height: 36,
    };
    let outcome = pa_tui::agents_view::run_agents_view(
        view_options(&supervisor.socket, &session_dir, Some(origin.clone())),
        AgentsViewUiMode::Headless(plan),
        None,
    )
    .await
    .expect("chat-opened picker run")
    .outcome;
    assert_eq!(
        outcome.selection,
        Some(SessionSelection::Attach(origin.clone())),
        "Escape closes the picker and returns to the originating chat"
    );
    assert!(
        !outcome.scope_back,
        "the origin return is not a scope navigation"
    );

    let plan = AgentsHeadlessPlan {
        steps: vec![
            AgentsStep::WaitSettle { timeout_ms: 2_000 },
            AgentsStep::Key("escape".to_string()),
        ],
        width: 120,
        height: 36,
    };
    let outcome = pa_tui::agents_view::run_agents_view(
        view_options(&supervisor.socket, &session_dir, None),
        AgentsViewUiMode::Headless(plan),
        None,
    )
    .await
    .expect("startup picker run")
    .outcome;
    assert!(
        outcome.selection.is_none(),
        "a picker with no originating chat still exits on Escape"
    );

    let plan = HeadlessPlan {
        steps: vec![HeadlessStep::WaitIdle { timeout_ms: 15_000 }],
        width: 120,
        height: 36,
    };
    let run = pa_tui::interactive::run_interactive(
        session_options(
            &supervisor.socket,
            &session_dir,
            SessionSelection::Attach(origin),
            prompt_stash,
        ),
        UiMode::Headless(plan),
    )
    .await
    .expect("reopened originating chat run");
    assert!(
        run.frames.iter().any(|frame| frame.contains(draft)),
        "the unsubmitted draft is restored in the reopened chat"
    );
    assert!(
        run.frames
            .iter()
            .any(|frame| frame.contains("Restored stashed prompt")),
        "the restore names the recovered draft"
    );
}
