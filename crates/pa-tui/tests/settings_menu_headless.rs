#![cfg(unix)]
#![warn(clippy::allow_attributes_without_reason)]

mod support;

use std::sync::{Arc, Mutex};

use anyhow::Result;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use pa_tui::interactive::{HeadlessPlan, HeadlessStep, InteractiveOptions};
use serde_json::json;

use support::{
    attach_response, create_response, detach_response, options, run_headless, serve_connection,
    session_stats_response, write_json, MockSupervisor, Request,
};

const RULE: &str = "\u{2500}";

impl MockSupervisor {
    fn serve(self) {
        let (stream, _) = self.listener.accept().expect("accept");
        serve_connection(stream, &[], |writer, Request { id, kind, .. }| {
            match kind {
                "create" => {
                    write_json(writer, &create_response(id));
                }
                "get_commands" => {
                    write_json(
                        writer,
                        &json!({
                            "type": "response",
                            "id": id,
                            "command": "get_commands",
                            "success": true,
                            "data": { "commands": [] }
                        }),
                    );
                }
                "attach" => {
                    write_json(writer, &attach_response(id, "settings session"));
                }
                "get_session_stats" => {
                    write_json(writer, &session_stats_response(id));
                }
                "get_connection_state" => {
                    write_json(
                        writer,
                        &json!({
                            "type": "response",
                            "id": id,
                            "command": "get_connection_state",
                            "success": true,
                            "data": {
                                "activeSessionId": "s1",
                                "sessionId": "sess-1",
                                "sessionName": "settings session",
                                "autoCompactionEnabled": true,
                                "steeringMode": "all",
                                "followUpMode": "one-at-a-time",
                                "thinkingLevel": "low",
                                "availableThinkingLevels": ["low", "high"],
                                "isStreaming": false,
                            },
                        }),
                    );
                }
                "detach" => {
                    write_json(writer, &detach_response(id));
                }
                _ => return false,
            }
            true
        });
    }
}

struct RecordingSettings {
    writes: Mutex<Vec<String>>,
}

impl Default for RecordingSettings {
    fn default() -> Self {
        Self {
            writes: Mutex::new(Vec::new()),
        }
    }
}

impl RecordingSettings {
    #[expect(
        clippy::unnecessary_wraps,
        reason = "returns the ClientSettings setters' Result so each setter can tail-call it"
    )]
    fn record(&self, entry: &str) -> Result<()> {
        self.writes
            .lock()
            .expect("writes lock")
            .push(entry.to_string());
        Ok(())
    }

    fn log(&self) -> Vec<String> {
        self.writes.lock().expect("writes lock").clone()
    }
}

impl pa_tui::client_settings::ClientSettings for RecordingSettings {
    fn compaction_threshold_percent(&self) -> f64 {
        95.0
    }
    fn set_compaction_threshold_percent(&self, percent: f64) -> Result<()> {
        self.record(&format!("threshold={percent}"))
    }

    fn theme(&self) -> Option<String> {
        None
    }
    fn set_theme(&self, theme: &str) -> Result<()> {
        self.record(&format!("theme={theme}"))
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
    fn set_autocomplete_max_visible(&self, _max_visible: u64) -> Result<()> {
        Ok(())
    }
    fn quiet_startup(&self) -> bool {
        false
    }
    fn set_quiet_startup(&self, quiet: bool) -> Result<()> {
        self.record(&format!("quiet-startup={quiet}"))
    }
    fn idle_eviction_minutes(&self) -> String {
        "90".to_string()
    }
    fn set_idle_eviction_minutes(&self, value: &str) -> Result<()> {
        self.record(&format!("idle-eviction-minutes={value}"))
    }
    fn set_web_search_provider(&self, provider: &str) -> Result<()> {
        self.record(&format!("web-search-provider={provider}"))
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

fn run_plan(steps: Vec<HeadlessStep>) -> (Vec<String>, Arc<RecordingSettings>) {
    let settings = Arc::new(RecordingSettings::default());
    let outcome = run_headless(
        HeadlessPlan {
            steps,
            width: 100,
            height: 30,
        },
        |socket| InteractiveOptions {
            client_settings: Some(settings.clone()),
            ..options(socket)
        },
        |socket| {
            let supervisor = MockSupervisor::bind(socket);
            move || supervisor.serve()
        },
    );
    (outcome.frames, settings)
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn frame_rows(frame: &str) -> Vec<String> {
    frame
        .split('\n')
        .map(|row| row.trim_end().to_string())
        .collect()
}

fn frame_with(frames: &[String], needle: &str) -> Vec<String> {
    frames
        .iter()
        .rev()
        .find(|frame| frame.contains(needle))
        .map_or_else(
            || panic!("no frame contains {needle:?}"),
            |frame| frame_rows(frame),
        )
}

fn open_settings() -> Vec<HeadlessStep> {
    vec![
        HeadlessStep::WaitMs(300),
        HeadlessStep::Submit("/settings".to_string()),
        HeadlessStep::WaitRender {
            needle: "General".to_string(),
            timeout_ms: 5000,
        },
    ]
}

#[test]
fn the_settings_page_renders_the_spacing_and_the_new_keys() {
    let (frames, _) = run_plan(open_settings());
    let rows = frame_with(&frames, "Type to search");
    let strip_index = rows
        .iter()
        .position(|row| row.starts_with("  1 General"))
        .expect("the tab strip renders");
    assert_eq!(
        rows[strip_index], "  1 General    2 Models    3 Display    4 Editor    5 Agents",
        "the tabs sit four spaces apart (the spacing pass)"
    );
    assert_eq!(rows[strip_index - 1], "", "the blank above the strip");
    assert_eq!(
        rows[strip_index - 2],
        RULE.repeat(100),
        "the search field's bottom rule rides above the blank"
    );
    assert_eq!(rows[strip_index + 1], "", "the blank below the strip");
    assert!(
        rows[strip_index + 2].starts_with("\u{203a} Auto-compact"),
        "the settings list begins below the blank"
    );
    let hint_index = rows
        .iter()
        .position(|row| row.starts_with("  Type to search"))
        .expect("the hint row renders");
    assert_eq!(
        rows[hint_index - 1],
        RULE.repeat(100),
        "the separator rule rides below the description, above the hint"
    );
    assert!(
        rows[hint_index - 2].starts_with("  Automatically compact"),
        "the description rides above the rule with its padding"
    );
    assert!(
        rows[hint_index].starts_with(
            "  Type to search · Tab/1-5 tabs · \u{2190}/\u{2192}/Enter/Space change · Esc close"
        ),
        "the hint names the Tab/number tab keys and the arrow value keys: {:?}",
        rows[hint_index]
    );
    assert!(
        !frames.join("\n").contains("Fullscreen rendering"),
        "the fullscreen setting no longer lists"
    );
}

/// Right flips the Quiet startup toggle, left flips it back, Enter keeps its cycle; the
/// multi-option Idle eviction and Web search provider rows walk their lists the same way.
#[test]
fn the_arrows_cycle_values_and_the_writes_persist() {
    let mut steps = open_settings();
    // Down x3 lands the selection on Quiet startup (General's fourth row).
    for _ in 0..3 {
        steps.push(HeadlessStep::Key(key(KeyCode::Down)));
    }
    steps.push(HeadlessStep::WaitMs(100));
    steps.push(HeadlessStep::Key(key(KeyCode::Right)));
    steps.push(HeadlessStep::WaitMs(100));
    steps.push(HeadlessStep::Key(key(KeyCode::Left)));
    steps.push(HeadlessStep::WaitMs(100));
    steps.push(HeadlessStep::Key(key(KeyCode::Enter)));
    steps.push(HeadlessStep::WaitMs(100));
    steps.push(HeadlessStep::Key(key(KeyCode::Char('5'))));
    steps.push(HeadlessStep::WaitMs(100));
    steps.push(HeadlessStep::Key(key(KeyCode::Down)));
    steps.push(HeadlessStep::Key(key(KeyCode::Down)));
    steps.push(HeadlessStep::Key(key(KeyCode::Right)));
    steps.push(HeadlessStep::WaitMs(100));
    steps.push(HeadlessStep::Key(key(KeyCode::Left)));
    steps.push(HeadlessStep::WaitMs(100));
    // Down x3 more lands on Web search provider (the Agents tab's last row).
    for _ in 0..3 {
        steps.push(HeadlessStep::Key(key(KeyCode::Down)));
    }
    steps.push(HeadlessStep::Key(key(KeyCode::Right)));
    steps.push(HeadlessStep::WaitMs(150));
    let (frames, settings) = run_plan(steps);
    let rows = frame_with(&frames, "Quiet startup");
    let row = rows
        .iter()
        .find(|row| row.contains("Quiet startup"))
        .expect("the quiet-startup row renders");
    assert!(row.contains("true"), "the cycled value shows: {row}");
    assert_eq!(
        settings.log(),
        vec![
            "quiet-startup=true",
            "quiet-startup=false",
            "quiet-startup=true",
            "idle-eviction-minutes=180",
            "idle-eviction-minutes=90",
            "web-search-provider=eco",
        ],
        "every arrow cycle persisted through the settings seam"
    );
}

#[test]
fn tab_and_the_number_keys_move_the_tabs_not_the_arrows() {
    let mut steps = open_settings();
    steps.push(HeadlessStep::Key(key(KeyCode::Right)));
    steps.push(HeadlessStep::WaitMs(100));
    steps.push(HeadlessStep::Key(key(KeyCode::Tab)));
    steps.push(HeadlessStep::WaitMs(100));
    steps.push(HeadlessStep::Key(key(KeyCode::Char('1'))));
    steps.push(HeadlessStep::WaitMs(100));
    steps.push(HeadlessStep::Key(key(KeyCode::Char('3'))));
    steps.push(HeadlessStep::WaitMs(150));
    let (frames, _) = run_plan(steps);
    let after_right = frame_with(&frames, "Auto-compact");
    assert!(after_right.iter().any(|row| row.contains("Steering mode")));
    assert!(!after_right.iter().any(|row| row.contains("Transport")));
    let after_tab = frame_with(&frames, "Transport");
    assert!(after_tab.iter().any(|row| row.contains("Thinking level")));
    assert!(frame_with(&frames, "Warnings")
        .iter()
        .any(|row| row.contains("Quiet startup")));
    let display = frame_with(&frames, "Mermaid diagrams");
    assert!(display.iter().any(|row| row.contains("Theme")));
    assert!(
        !display
            .iter()
            .any(|row| row.contains("Fullscreen rendering")),
        "the retired setting does not render"
    );
}

#[test]
fn opening_into_a_setting_keeps_the_bar_and_the_padding() {
    let mut steps = open_settings();
    steps.push(HeadlessStep::Key(key(KeyCode::Char('2'))));
    steps.push(HeadlessStep::WaitMs(100));
    steps.push(HeadlessStep::Key(key(KeyCode::Enter)));
    steps.push(HeadlessStep::WaitRender {
        needle: "Thinking Level".to_string(),
        timeout_ms: 5000,
    });
    steps.push(HeadlessStep::WaitMs(150));
    let (frames, _) = run_plan(steps);
    let rows = frame_with(&frames, "Thinking Level");
    let title_index = rows
        .iter()
        .position(|row| row == "  Thinking Level")
        .expect("the submenu title renders with its padding");
    assert_eq!(
        rows[title_index - 1],
        RULE.repeat(100),
        "the menu's top bar stays over the submenu"
    );
    let description = rows
        .iter()
        .find(|row| row.starts_with("  Select reasoning depth"))
        .expect("the padded description renders");
    assert!(description.contains("Select reasoning depth for thinking-capable models"));
    assert!(rows.iter().any(|row| row.contains("\u{203a} low")));
    assert!(rows.iter().any(|row| row.contains("high")));
    assert!(rows
        .iter()
        .any(|row| row.starts_with("  Enter select · Esc back")));
}

#[test]
fn the_fullscreen_setting_and_command_are_retired() {
    let mut steps = open_settings();
    for digit in ['1', '2', '3', '4', '5'] {
        steps.push(HeadlessStep::Key(key(KeyCode::Char(digit))));
        steps.push(HeadlessStep::WaitMs(100));
    }
    steps.push(HeadlessStep::WaitMs(150));
    let (frames, _) = run_plan(steps);
    let all = frames.join("\n");
    assert!(
        !all.contains("Fullscreen rendering"),
        "no tab lists the retired setting: {all}"
    );
    assert!(
        !all.contains("Alternate-screen UI"),
        "the retired setting's description is gone: {all}"
    );

    let (frames, _) = run_plan(vec![
        HeadlessStep::WaitMs(300),
        HeadlessStep::Type("/full".to_string()),
        HeadlessStep::SettleIdle,
        HeadlessStep::WaitMs(200),
    ]);
    let all = frames.join("\n");
    assert!(
        !all.contains("Toggle fullscreen"),
        "the retired command no longer completes: {all}"
    );
    assert!(
        !all.contains("Fullscreen (alternate screen)"),
        "the retired command's description is gone: {all}"
    );
}

#[test]
fn a_no_match_query_backspaces_away_and_space_still_cycles() {
    let mut steps = open_settings();
    for c in ['z', 'q', 'x'] {
        steps.push(HeadlessStep::Key(key(KeyCode::Char(c))));
    }
    steps.push(HeadlessStep::WaitRender {
        needle: "No matching settings".to_string(),
        timeout_ms: 5000,
    });
    for _ in 0..3 {
        steps.push(HeadlessStep::Key(key(KeyCode::Backspace)));
    }
    steps.push(HeadlessStep::WaitRender {
        needle: "Auto-compact".to_string(),
        timeout_ms: 5000,
    });
    steps.push(HeadlessStep::Key(key(KeyCode::Char(' '))));
    steps.push(HeadlessStep::WaitMs(300));
    let (frames, _) = run_plan(steps);
    let rows = frame_rows(frames.last().expect("the run captured frames"));
    let row = rows
        .iter()
        .find(|row| row.contains("Auto-compact"))
        .expect("the settings rows return once the query is backspaced away");
    assert!(
        row.contains("false"),
        "Space still cycles the selected row: {row}"
    );
}

#[test]
fn threshold_percentage_cycles_through_the_persistence_seam() {
    let mut steps = open_settings();
    for character in "threshold".chars() {
        steps.push(HeadlessStep::Key(key(KeyCode::Char(character))));
    }
    steps.push(HeadlessStep::Key(key(KeyCode::Right)));
    steps.push(HeadlessStep::WaitRender {
        needle: "› Auto-compact threshold (%)".into(),
        timeout_ms: 5000,
    });
    let (frames, settings) = run_plan(steps);
    assert_eq!(settings.log(), vec!["threshold=100"]);
    let rows = frame_with(&frames, "› Auto-compact threshold (%)");
    assert!(rows
        .iter()
        .any(|row| row.contains("Auto-compact threshold (%)") && row.contains("100")));
}
