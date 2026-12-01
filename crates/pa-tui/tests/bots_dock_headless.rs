//! Headless e2e for the dock's bots gate (`bots.enabled`): the group
//! stays off the dock until `/bots on` mounts it live (no client
//! restart), `/bots off` unmounts it again, and a focused selection
//! that sat on the hidden group heals to a rendered one (the goal
//! group's own unmount rule). The mock daemon advertises the
//! kernel-bash lane (the dock poll's arm) and answers `list_bots` with
//! an empty roster.
#![cfg(unix)]

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;

use anyhow::Result;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use pa_tui::interactive::{
    run_interactive, HeadlessPlan, HeadlessStep, InteractiveOptions, ModelSelection,
    SessionSelection, UiMode,
};
use serde_json::{json, Value};

/// One scripted daemon: the session it attaches, plus an empty
/// `list_bots` roster (the group's counts stay zero; the gate is the
/// object under test, not the rows).
struct MockSupervisor {
    listener: UnixListener,
}

impl MockSupervisor {
    fn bind(socket: &std::path::Path) -> Self {
        MockSupervisor {
            listener: UnixListener::bind(socket).expect("bind mock socket"),
        }
    }

    /// Serve one connection: attach an empty session, then answer the
    /// loop's requests.
    #[expect(
        clippy::too_many_lines,
        reason = "mock daemon request loop: one match arm per scripted request method"
    )]
    fn serve(self) {
        let MockSupervisor { listener } = self;
        let (stream, _) = listener.accept().expect("accept");
        let write_stream = stream.try_clone().expect("clone mock socket");
        let mut writer = write_stream;
        let mut reader = BufReader::new(stream);

        let hello = json!({
            "type": "daemon_hello",
            "protocol": { "name": "prime-agent.daemon", "version": 7 },
            // The kernel-bash lane arms the 2s poll that refreshes the
            // dock's bots count while the gate is on.
            "serverCapabilities": ["kernel_bash_activity"],
            "clientId": "mock",
        });
        write_json(&mut writer, &hello);

        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            let Ok(envelope) = serde_json::from_str::<Value>(line.trim()) else {
                continue;
            };
            let id = envelope.get("id").and_then(Value::as_str).unwrap_or("");
            let command = envelope.get("command").cloned().unwrap_or(Value::Null);
            let command_type = command
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            match command_type.as_str() {
                "create" => {
                    write_json(
                        &mut writer,
                        &json!({
                            "type": "response",
                            "id": id,
                            "command": "create",
                            "success": true,
                            "data": {
                                "activeSessionId": "s1",
                                "id": "s1",
                                "sessionId": "sess-1",
                                "sessionFile": "/tmp/sess-1.jsonl",
                            },
                        }),
                    );
                }
                "attach" => {
                    write_json(&mut writer, &attach_data(id));
                }
                "get_session_stats" => {
                    write_json(
                        &mut writer,
                        &json!({
                            "type": "response",
                            "id": id,
                            "command": "get_session_stats",
                            "success": true,
                            "data": {
                                "contextUsage": { "tokens": 1200, "contextWindow": 200_000 },
                                "cost": 0.01,
                            },
                        }),
                    );
                }
                "detach" => {
                    write_json(
                        &mut writer,
                        &json!({
                            "type": "response",
                            "id": id,
                            "command": "detach",
                            "success": true,
                        }),
                    );
                }
                "list_bots" => {
                    write_json(
                        &mut writer,
                        &json!({
                            "type": "response",
                            "id": id,
                            "command": "list_bots",
                            "success": true,
                            "data": { "bots": [] },
                        }),
                    );
                }
                _ => {
                    write_json(
                        &mut writer,
                        &json!({
                            "type": "response",
                            "id": id,
                            "command": command_type,
                            "success": true,
                            "data": {},
                        }),
                    );
                }
            }
        }
    }
}

fn write_json(writer: &mut UnixStream, value: &Value) {
    let mut line = serde_json::to_string(value).expect("serialize mock frame");
    line.push('\n');
    writer.write_all(line.as_bytes()).expect("write mock frame");
    writer.flush().expect("flush mock frame");
}

/// The slim attach result: one empty session.
fn attach_data(id: &str) -> Value {
    json!({
        "type": "response",
        "id": id,
        "command": "attach",
        "success": true,
        "data": {
            "protocol": { "name": "prime-agent.daemon", "version": 7 },
            "activeSessionId": "s1",
            "snapshot": {
                "activeSessionId": "s1",
                "summary": { "id": "s1", "cwd": "/tmp" },
                "state": {
                    "activeSessionId": "s1",
                    "cwd": "/tmp",
                    "sessionId": "sess-1",
                    "sessionName": "dock gate session",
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

/// A minimal settings seam for the harness: the bots gate reads and
/// writes through a recording cell (the opt-in default is disabled),
/// and every other getter returns its TS default with no-op writes.
#[derive(Default)]
struct RecordingSettings {
    bots_enabled: std::sync::Mutex<bool>,
}

impl pa_tui::client_settings::ClientSettings for RecordingSettings {
    fn compaction_threshold_percent(&self) -> f64 {
        95.0
    }
    fn set_compaction_threshold_percent(&self, _percent: f64) -> Result<()> {
        Ok(())
    }

    fn theme(&self) -> Option<String> {
        None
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
    fn image_model(&self) -> Option<String> {
        None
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
    fn default_service_tier(&self) -> String {
        "default".to_string()
    }
    fn set_default_service_tier(&self, _tier: &str) -> Result<()> {
        Ok(())
    }
    fn chat_detail(&self) -> String {
        "details".to_string()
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
    fn bots_enabled(&self) -> bool {
        *self.bots_enabled.lock().expect("bots gate lock")
    }
    fn set_bots_enabled(&self, enabled: bool) -> Result<()> {
        *self.bots_enabled.lock().expect("bots gate lock") = enabled;
        Ok(())
    }
    fn telemetry_status(&self) -> String {
        "telemetry enabled".to_string()
    }
    fn set_telemetry_enabled(&self, _enabled: bool) -> Result<String> {
        Ok("telemetry enabled".to_string())
    }
    fn warnings_anthropic_extra_usage(&self) -> bool {
        true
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
    fn effective_update_channel(&self, _version: &str) -> String {
        "stable".to_string()
    }
}

/// The harness entry with the `bots.enabled` gate's starting state
/// chosen (the off default, or the startup-enabled path).
fn run_plan_with_bots(bots_enabled: bool, steps: Vec<HeadlessStep>) -> Vec<String> {
    std::env::remove_var("TMUX");
    let dir = tempfile::TempDir::new().expect("temp dir");
    let socket = dir.path().join("tui.sock");
    let supervisor = MockSupervisor::bind(&socket);
    let handle = std::thread::spawn(move || supervisor.serve());

    let settings = RecordingSettings {
        bots_enabled: std::sync::Mutex::new(bots_enabled),
    };
    let options = InteractiveOptions {
        socket_path: socket,
        cwd: PathBuf::from("/tmp"),
        session_dir: None,
        script_path: None,
        model_selection: ModelSelection::default(),
        model_catalog: Vec::new(),
        model_configured_providers: std::collections::HashSet::default(),
        model_recent_models: Vec::new(),
        default_thinking_level: None,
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
        telemetry_disabled: None,
        client_auth: None,
        traces: None,
        provider_auth: None,
        update_commands: None,
        telemetry: None,
        keybindings: pa_tui::keybindings::KeybindingsManager::new(),
        session_rlm_depth: None,
        prompt_stash: std::sync::Arc::default(),
        session_has_children: false,
        restore_dock_focus: false,
        client_settings: Some(std::sync::Arc::new(settings)),
    };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let plan = HeadlessPlan {
        steps,
        width: 100,
        height: 30,
    };
    let outcome = runtime
        .block_on(run_interactive(options, UiMode::Headless(plan)))
        .expect("interactive run");
    handle.join().expect("mock supervisor finished");
    outcome.frames
}

/// The newest frame that contains `needle`.
fn last_frame_with<'a>(frames: &'a [String], needle: &str) -> &'a str {
    frames
        .iter()
        .rev()
        .find(|frame| frame.contains(needle))
        .unwrap_or_else(|| panic!("no frame contains {needle}"))
}

/// One alt+a key event (the dock's focus hand-off, `app.subagents.focus`).
fn alt_a() -> KeyEvent {
    KeyEvent::new(KeyCode::Char('a'), KeyModifiers::ALT)
}

/// One down-arrow key event (`tui.select.down`: the dock's next row).
fn down() -> KeyEvent {
    KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)
}

/// One plain Enter key event (the dock's focused-section open).
fn enter() -> KeyEvent {
    KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)
}

/// The disabled default hides the group from every dock surface — no
/// collapsed segment, no expanded row — and `/bots status` reports the
/// off default without mounting one; `/bots on` mounts the segment on
/// the same frame (no client restart), and `/bots off` unmounts it
/// again.
#[test]
fn the_gate_hides_the_bots_group_until_on_and_remounts_it_live() {
    let steps = vec![
        // The off default: the dock line ends at the shells segment.
        HeadlessStep::WaitRender {
            needle: "\u{25b8} 0 shells".to_string(),
            timeout_ms: 5_000,
        },
        HeadlessStep::WaitMs(200),
        HeadlessStep::Submit("/bots status".to_string()),
        HeadlessStep::WaitRender {
            needle: "Bots are disabled (off by default)".to_string(),
            timeout_ms: 5_000,
        },
        HeadlessStep::Submit("/bots on".to_string()),
        HeadlessStep::WaitRender {
            needle: "\u{25c8} 0 bots".to_string(),
            timeout_ms: 5_000,
        },
        HeadlessStep::WaitMs(200),
        HeadlessStep::Submit("/bots off".to_string()),
        HeadlessStep::WaitGone {
            needle: "\u{25c8} 0 bots".to_string(),
            timeout_ms: 5_000,
        },
        HeadlessStep::WaitMs(200),
    ];
    let frames = run_plan_with_bots(false, steps);
    // Before the toggle: the dock line carries no bots segment. Every
    // frame before the status note is checked, so the placeholder dock
    // and the landed dock both stay clean (a submitted command echoes
    // nothing locally — the note is the first bots text a frame can
    // carry).
    let note_at = frames
        .iter()
        .position(|frame| frame.contains("Bots are disabled (off by default)"))
        .expect("the status note rendered");
    for quiet in &frames[..note_at] {
        assert!(
            !quiet.contains("bots"),
            "the off default renders no bots segment anywhere:\n{quiet}"
        );
    }
    // The enabled gate mounts the segment in the collapsed line, right
    // after the shells segment.
    let enabled = last_frame_with(&frames, "\u{25c8} 0 bots");
    assert!(
        enabled.contains("\u{25b8} 0 shells  \u{b7}  \u{25c8} 0 bots"),
        "the bots segment follows the shells segment:\n{enabled}"
    );
    // The off write unmounts it again: the newest dock line ends at the
    // shells segment.
    let last = frames.last().cloned().unwrap_or_default();
    assert!(
        !last.contains("0 bots"),
        "the off write unmounted the segment:\n{last}"
    );
    assert!(
        last.contains("\u{25b8} 0 shells"),
        "the dock still renders:\n{last}"
    );
}

/// A focused selection on the bots group heals when `/bots off` hides
/// the group: the re-focused dock lands on a rendered row (the last
/// one), so Enter opens that row's page — never the hidden group's.
/// The startup-enabled path rides the same battery (the group mounts
/// before any toggle).
#[test]
fn turning_the_gate_off_heals_a_selection_on_the_hidden_group() {
    let steps = vec![
        // The startup-enabled path: the group mounts with the session.
        HeadlessStep::WaitRender {
            needle: "\u{25c8} 0 bots".to_string(),
            timeout_ms: 5_000,
        },
        // Focus the dock and step subagents -> heartbeats -> shells ->
        // bots; the expanded bots row renders.
        HeadlessStep::Key(alt_a()),
        HeadlessStep::WaitRender {
            needle: "\u{25c8} bots".to_string(),
            timeout_ms: 5_000,
        },
        HeadlessStep::Key(down()),
        HeadlessStep::Key(down()),
        HeadlessStep::Key(down()),
        HeadlessStep::WaitMs(100),
        // The off write hides the row (the typing releases the dock
        // focus; the selection still sits on the bots group).
        HeadlessStep::Submit("/bots off".to_string()),
        HeadlessStep::WaitGone {
            needle: "\u{25c8} bots".to_string(),
            timeout_ms: 5_000,
        },
        // Re-focus: the dangling selection heals to the row's last
        // group (shells), so Enter opens the shells page.
        HeadlessStep::Key(alt_a()),
        HeadlessStep::WaitMs(100),
        HeadlessStep::Key(enter()),
        HeadlessStep::WaitRender {
            needle: "No background commands".to_string(),
            timeout_ms: 5_000,
        },
        HeadlessStep::WaitMs(200),
    ];
    let frames = run_plan_with_bots(true, steps);
    let all = frames.join("\n");
    assert!(
        !all.contains("sandboxes this Mac owns"),
        "the hidden group's page never opened:\n{all}"
    );
    let last = frames.last().cloned().unwrap_or_default();
    assert!(
        last.contains("No background commands"),
        "Enter opened the healed row's page:\n{last}"
    );
}
