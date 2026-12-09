#![cfg(unix)]

mod support;

use std::os::unix::net::UnixListener;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use pa_tui::interactive::{
    run_interactive, HeadlessPlan, HeadlessStep, InteractiveOptions, UiMode,
};
use serde_json::{json, Value};

use support::{options, serve_connection, write_json, Request};

const DETECTION_WARNING: &str = "TEST anthropic subscription ban-risk warning";

const LOGIN_WARNING_NEEDLE: &str = "Anthropic subscription auth is active";

struct MockSession {
    active: &'static str,
    wire: &'static str,
    name: &'static str,
    warning_shown: Option<bool>,
}

impl MockSession {
    fn new(active: &'static str, warning_shown: Option<bool>) -> Self {
        Self {
            active,
            wire: "sess-1",
            name: "warning lifecycle session",
            warning_shown,
        }
    }
}

struct MockSupervisor {
    listener: UnixListener,
    session: MockSession,
    commands: Arc<Mutex<Vec<String>>>,
}

impl MockSupervisor {
    fn bind(socket: &std::path::Path, session: MockSession) -> Self {
        MockSupervisor {
            listener: UnixListener::bind(socket).expect("bind mock socket"),
            session,
            commands: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn serve(self) {
        let (stream, _) = self.listener.accept().expect("accept");
        serve_connection(stream, &[], |writer, Request { id, kind, .. }| {
            self.commands.lock().unwrap().push(kind.to_string());
            match kind {
                "create" => {
                    write_json(
                        writer,
                        &json!({
                            "type": "response",
                            "id": id,
                            "command": "create",
                            "success": true,
                            "data": {
                                "activeSessionId": self.session.active,
                                "id": self.session.active,
                                "sessionId": self.session.wire,
                                "sessionFile": format!("/tmp/{}.jsonl", self.session.wire),
                            },
                        }),
                    );
                }
                "attach" => {
                    write_json(writer, &attach_data(id, &self.session));
                }
                "get_state" => {
                    let mut data = json!({
                        "activeSessionId": self.session.active,
                        "sessionId": self.session.wire,
                        "model": { "provider": "anthropic", "modelId": "claude-test" },
                        "isStreaming": false,
                        "isCompacting": false,
                    });
                    if let Some(shown) = self.session.warning_shown {
                        data["anthropicWarningShown"] = json!(shown);
                    }
                    write_json(
                        writer,
                        &json!({
                            "type": "response",
                            "id": id,
                            "command": "get_state",
                            "success": true,
                            "data": data,
                        }),
                    );
                }
                "mark_anthropic_warning_shown" => {
                    write_json(
                        writer,
                        &json!({
                            "type": "response",
                            "id": id,
                            "command": "mark_anthropic_warning_shown",
                            "success": true,
                            "data": {},
                        }),
                    );
                }
                _ => return false,
            }
            true
        });
    }
}

fn attach_data(id: &str, session: &MockSession) -> Value {
    json!({
        "type": "response",
        "id": id,
        "command": "attach",
        "success": true,
        "data": {
            "protocol": { "name": "prime-agent.daemon", "version": 7 },
            "activeSessionId": session.active,
            "snapshot": {
                "activeSessionId": session.active,
                "summary": { "id": session.active, "cwd": "/tmp" },
                "state": {
                    "activeSessionId": session.active,
                    "cwd": "/tmp",
                    "sessionId": session.wire,
                    "sessionName": session.name,
                    "model": null,
                    "isStreaming": false,
                    "isCompacting": false,
                    "sessionActions": { "queuedCount": 0, "steering": [], "followUps": [] },
                },
                "messages": [],
                "lastEventSequence": 0,
                "lastEventCursor": null,
            },
            "client": { "id": "mock", "capabilities": [] },
            "lastEventSequence": 0,
            "lastEventCursor": null,
        },
    })
}

#[derive(Default)]
struct StubSettings {
    anthropic_extra_usage: bool,
}

impl pa_tui::client_settings::ClientSettings for StubSettings {
    fn compaction_threshold_percent(&self) -> f64 {
        95.0
    }
    fn set_compaction_threshold_percent(&self, _percent: f64) -> Result<()> {
        Ok(())
    }

    fn theme(&self) -> Option<String> {
        None
    }
    fn image_model(&self) -> Option<String> {
        None
    }
    fn default_service_tier(&self) -> String {
        "default".to_string()
    }
    fn set_default_service_tier(&self, _tier: &str) -> Result<()> {
        Ok(())
    }
    fn set_theme(&self, _theme: &str) -> Result<()> {
        Ok(())
    }
    fn show_images(&self) -> bool {
        true
    }
    fn set_show_images(&self, _enabled: bool) -> Result<()> {
        Ok(())
    }
    fn clear_on_shrink(&self) -> bool {
        false
    }
    fn set_clear_on_shrink(&self, _enabled: bool) -> Result<()> {
        Ok(())
    }
    fn show_terminal_progress(&self) -> bool {
        false
    }
    fn set_show_terminal_progress(&self, _enabled: bool) -> Result<()> {
        Ok(())
    }
    fn image_auto_resize(&self) -> bool {
        true
    }
    fn set_image_auto_resize(&self, _enabled: bool) -> Result<()> {
        Ok(())
    }
    fn block_images(&self) -> bool {
        false
    }
    fn set_block_images(&self, _blocked: bool) -> Result<()> {
        Ok(())
    }
    fn enable_skill_commands(&self) -> bool {
        true
    }
    fn set_enable_skill_commands(&self, _enabled: bool) -> Result<()> {
        Ok(())
    }
    fn enable_builtin_skills(&self) -> bool {
        true
    }
    fn set_enable_builtin_skills(&self, _enabled: bool) -> Result<()> {
        Ok(())
    }
    fn show_hardware_cursor(&self) -> bool {
        false
    }
    fn set_show_hardware_cursor(&self, _enabled: bool) -> Result<()> {
        Ok(())
    }
    fn editor_padding_x(&self) -> u64 {
        0
    }
    fn set_editor_padding_x(&self, _padding: u64) -> Result<()> {
        Ok(())
    }
    fn autocomplete_max_visible(&self) -> u64 {
        5
    }
    fn set_autocomplete_max_visible(&self, _max: u64) -> Result<()> {
        Ok(())
    }
    fn quiet_startup(&self) -> bool {
        false
    }
    fn set_quiet_startup(&self, _quiet: bool) -> Result<()> {
        Ok(())
    }
    fn idle_eviction_minutes(&self) -> String {
        "90".to_string()
    }
    fn set_idle_eviction_minutes(&self, _value: &str) -> Result<()> {
        Ok(())
    }
    fn mermaid_rendering_mode(&self) -> String {
        "streaming".to_string()
    }
    fn set_mermaid_rendering_mode(&self, _mode: &str) -> Result<()> {
        Ok(())
    }
    fn tree_filter_mode(&self) -> String {
        "user-only".to_string()
    }
    fn set_tree_filter_mode(&self, _mode: &str) -> Result<()> {
        Ok(())
    }
    fn chat_detail(&self) -> String {
        "overview".to_string()
    }
    fn set_chat_detail(&self, _detail: &str) -> Result<()> {
        Ok(())
    }
    fn factory_enabled(&self) -> bool {
        false
    }
    fn set_factory_enabled(&self, _enabled: bool) -> Result<()> {
        Ok(())
    }
    fn warnings_anthropic_extra_usage(&self) -> bool {
        self.anthropic_extra_usage
    }
    fn set_warnings_anthropic_extra_usage(&self, _enabled: bool) -> Result<()> {
        Ok(())
    }
    fn update_channel(&self) -> Option<String> {
        None
    }
    fn set_update_channel(&self, _channel: &str) -> Result<()> {
        Ok(())
    }
    fn telemetry_status(&self) -> String {
        String::new()
    }
    fn set_telemetry_enabled(&self, _enabled: bool) -> Result<String> {
        Ok(String::new())
    }
    fn effective_update_channel(&self, version: &str) -> String {
        if version.contains("-beta") {
            "nightly".to_string()
        } else {
            "stable".to_string()
        }
    }
}

struct SubscriptionAuth;

impl pa_tui::provider_auth::ProviderAuthCommands for SubscriptionAuth {
    fn login_options(&self) -> pa_tui::provider_auth::ProviderRowsFuture {
        Box::pin(async move {
            vec![pa_tui::provider_auth::ProviderRow {
                id: "anthropic".to_string(),
                name: "Anthropic".to_string(),
                auth_type: pa_tui::provider_auth::AuthType::Oauth,
                status: None,
                flow: pa_tui::provider_auth::AuthFlow::TerminalFlow,
                configured: false,
                available: true,
            }]
        })
    }

    fn logout_options(&self) -> pa_tui::provider_auth::ProviderRowsFuture {
        Box::pin(async move { Vec::new() })
    }

    fn login(
        &self,
        _provider: &pa_tui::provider_auth::ProviderRow,
        _api_key: Option<&str>,
    ) -> pa_tui::provider_auth::ProviderAuthFuture {
        Box::pin(async move { pa_tui::provider_auth::ProviderAuthOutcome::Cancelled })
    }

    fn login_on_panel(
        &self,
        _provider: &pa_tui::provider_auth::ProviderRow,
        _panel: pa_tui::auth_panel::AuthPanelHandle,
    ) -> pa_tui::provider_auth::ProviderAuthFuture {
        Box::pin(async move {
            pa_tui::provider_auth::ProviderAuthOutcome::Status("Connected to Anthropic".to_string())
        })
    }

    fn logout(
        &self,
        _provider: &pa_tui::provider_auth::ProviderRow,
    ) -> pa_tui::provider_auth::ProviderAuthFuture {
        Box::pin(async move { pa_tui::provider_auth::ProviderAuthOutcome::Cancelled })
    }

    fn anthropic_subscription_warning(&self) -> pa_tui::provider_auth::ProviderWarningFuture {
        Box::pin(async move { Some(DETECTION_WARNING) })
    }
}

fn run_plan(
    settings: Arc<StubSettings>,
    session: MockSession,
    steps: Vec<HeadlessStep>,
) -> (Vec<String>, Vec<String>) {
    std::env::remove_var("TMUX");
    let dir = tempfile::TempDir::new().expect("temp dir");
    let socket = dir.path().join("tui.sock");
    let supervisor = MockSupervisor::bind(&socket, session);
    let commands = supervisor.commands.clone();
    let handle = std::thread::spawn(move || supervisor.serve());

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let plan = HeadlessPlan {
        steps,
        width: 100,
        height: 30,
    };
    let auth = Some(pa_tui::provider_auth::ProviderAuthCommandsHandle(Arc::new(
        SubscriptionAuth,
    )));
    let outcome = runtime
        .block_on(run_interactive(
            InteractiveOptions {
                provider_auth: auth,
                client_settings: Some(settings),
                ..options(socket)
            },
            UiMode::Headless(plan),
        ))
        .expect("interactive run");
    handle.join().expect("mock supervisor finished");
    let sent = commands.lock().unwrap().clone();
    (outcome.frames, sent)
}

fn wait_render(needle: &str) -> HeadlessStep {
    HeadlessStep::WaitRender {
        needle: needle.to_string(),
        timeout_ms: 10_000,
    }
}

fn enter() -> HeadlessStep {
    HeadlessStep::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
}

fn warning_settings() -> Arc<StubSettings> {
    Arc::new(StubSettings {
        anthropic_extra_usage: true,
    })
}

#[test]
fn a_new_session_warns_once_and_marks_the_gate() {
    let (frames, commands) = run_plan(
        warning_settings(),
        MockSession::new("s1", Some(false)),
        vec![wait_render(DETECTION_WARNING)],
    );
    let all = frames.join("\n");
    assert!(
        all.contains(DETECTION_WARNING),
        "the new session drew the ban-risk warning:\n{all}"
    );
    let marks = commands
        .iter()
        .filter(|command| *command == "mark_anthropic_warning_shown")
        .count();
    assert_eq!(
        marks, 1,
        "the warned session marked the gate exactly once: {commands:?}"
    );
}

#[test]
fn a_marked_session_reattach_never_rewarns() {
    let (frames, commands) = run_plan(
        warning_settings(),
        MockSession::new("s1", Some(true)),
        vec![wait_render("subagents")],
    );
    let all = frames.join("\n");
    assert!(
        !all.contains(DETECTION_WARNING),
        "the reattached session did not re-render the warning:\n{all}"
    );
    assert!(
        !commands
            .iter()
            .any(|command| command == "mark_anthropic_warning_shown"),
        "the skipped warning never marked: {commands:?}"
    );
}

#[test]
fn the_settings_toggle_off_never_warns() {
    let settings = Arc::new(StubSettings {
        anthropic_extra_usage: false,
    });
    let (frames, commands) = run_plan(
        settings,
        MockSession::new("s1", Some(false)),
        vec![wait_render("subagents")],
    );
    let all = frames.join("\n");
    assert!(
        !all.contains(DETECTION_WARNING),
        "the disabled toggle kept the warning down:\n{all}"
    );
    assert!(
        !commands
            .iter()
            .any(|command| command == "mark_anthropic_warning_shown"),
        "a suppressed warning never marked: {commands:?}"
    );
}

#[test]
fn a_fresh_login_rewarns_on_a_marked_session() {
    let (frames, commands) = run_plan(
        warning_settings(),
        MockSession::new("s1", Some(true)),
        vec![
            wait_render("subagents"),
            HeadlessStep::Submit("/login".to_string()),
            wait_render("Anthropic"),
            enter(),
            wait_render(LOGIN_WARNING_NEEDLE),
        ],
    );
    let all = frames.join("\n");
    assert!(
        !all.contains(DETECTION_WARNING),
        "the open's detection arm stayed gated by the session's marker:\n{all}"
    );
    assert!(
        all.contains(LOGIN_WARNING_NEEDLE),
        "the completed login re-warned with the product warning:\n{all}"
    );
    assert!(
        all.contains("Connected to Anthropic"),
        "the login outcome's status row rendered:\n{all}"
    );
    assert!(
        commands
            .iter()
            .any(|command| command == "mark_anthropic_warning_shown"),
        "the login arm marked the gate too: {commands:?}"
    );
}

#[test]
fn a_daemon_without_the_gate_field_fails_open_and_warns() {
    let (frames, commands) = run_plan(
        warning_settings(),
        MockSession::new("s1", None),
        vec![wait_render(DETECTION_WARNING)],
    );
    let all = frames.join("\n");
    assert!(
        all.contains(DETECTION_WARNING),
        "the absent field failed open and the warning showed:\n{all}"
    );
    assert!(
        commands
            .iter()
            .any(|command| command == "mark_anthropic_warning_shown"),
        "the client still marks (the new daemon persists it): {commands:?}"
    );
}
