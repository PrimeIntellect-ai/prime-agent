#![cfg(unix)]
#![allow(clippy::too_many_lines)]

mod support;

use anyhow::Result;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use pa_tui::interactive::{HeadlessPlan, HeadlessStep, InteractiveOptions};
use serde_json::json;

use support::{
    attach_response, create_response, detach_response, options, run_headless, serve_connection,
    session_stats_response, write_json, MockSupervisor, Request,
};

impl MockSupervisor {
    fn serve(self) {
        let (stream, _) = self.listener.accept().expect("accept");
        serve_connection(stream, &[], |writer, Request { id, kind, .. }| {
            match kind {
                "create" => {
                    write_json(writer, &create_response(id));
                }
                "attach" => {
                    write_json(writer, &attach_response(id, "esc ladder"));
                }
                "get_commands" => {
                    write_json(
                        writer,
                        &json!({
                            "type": "response",
                            "id": id,
                            "command": "get_commands",
                            "success": true,
                            "data": { "commands": [] },
                        }),
                    );
                }
                "get_session_stats" => {
                    write_json(writer, &session_stats_response(id));
                }
                "get_session_tree" => {
                    write_json(
                        writer,
                        &json!({
                            "type": "response",
                            "id": id,
                            "command": "get_session_tree",
                            "success": true,
                            "data": {
                                "flatNodes": [
                                    {
                                        "entry": {
                                            "type": "message",
                                            "id": "n0",
                                            "parentId": null,
                                            "timestamp": "2024-01-01T00:00:00.000Z",
                                            "message": {
                                                "role": "user",
                                                "content": "first",
                                                "timestamp": 0,
                                            },
                                        },
                                    },
                                    {
                                        "entry": {
                                            "type": "message",
                                            "id": "n1",
                                            "parentId": "n0",
                                            "timestamp": "2024-01-01T00:00:01.000Z",
                                            "message": {
                                                "role": "assistant",
                                                "content": "second",
                                                "timestamp": 1,
                                            },
                                        },
                                    },
                                ],
                                "leafId": "n1",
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

struct StubSettings;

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
        "auto".to_string()
    }
    fn set_default_service_tier(&self, _tier: &str) -> Result<()> {
        Ok(())
    }
    fn chat_detail(&self) -> String {
        "collapsed".to_string()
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
    fn effective_update_channel(&self, _version: &str) -> String {
        "stable".to_string()
    }
}

fn esc() -> HeadlessStep {
    HeadlessStep::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
}

fn run_plan(steps: Vec<HeadlessStep>) -> Vec<String> {
    let outcome = run_headless(
        HeadlessPlan {
            steps,
            width: 100,
            height: 30,
        },
        |socket| InteractiveOptions {
            client_settings: Some(std::sync::Arc::new(StubSettings)),
            ..options(socket)
        },
        |socket| {
            let supervisor = MockSupervisor::bind(socket);
            move || supervisor.serve()
        },
    );
    outcome.frames
}

const TREE_PANE: &str = "Session Tree";

#[test]
fn repeated_escape_converges_to_the_inert_empty_state() {
    let mut steps = vec![HeadlessStep::WaitMs(300)];
    for _ in 0..60 {
        steps.push(esc());
    }
    steps.push(HeadlessStep::WaitMs(200));
    let frames = run_plan(steps);

    let tree_frames = frames
        .iter()
        .filter(|frame| frame.contains(TREE_PANE))
        .count();
    assert_eq!(
        tree_frames, 1,
        "the double-Esc gesture opens the tree selector exactly once; a cycling ladder reopens it every second press"
    );

    let last = frames.last().expect("the run captured frames");
    assert!(
        !last.contains(TREE_PANE),
        "the final frame is the inert empty editor, not the reopened selector: {last}"
    );
    assert!(
        last.contains('>') && !last.contains("No entries in session"),
        "the final frame shows the empty prompt, not a tree or note row: {last}"
    );
}

#[test]
fn a_non_escape_key_re_arms_the_double_escape_gesture() {
    let mut steps = vec![HeadlessStep::WaitMs(300)];
    for _ in 0..60 {
        steps.push(esc());
    }
    steps.push(HeadlessStep::Key(KeyEvent::new(
        KeyCode::Right,
        KeyModifiers::NONE,
    )));
    steps.push(esc());
    steps.push(esc());
    steps.push(esc());
    steps.push(HeadlessStep::WaitMs(200));
    let frames = run_plan(steps);

    let tree_frames = frames
        .iter()
        .filter(|frame| frame.contains(TREE_PANE))
        .count();
    assert_eq!(
        tree_frames, 2,
        "the gesture fires once per input chain: the first chain's open plus the re-armed second"
    );

    let last = frames.last().expect("the run captured frames");
    assert!(
        !last.contains(TREE_PANE),
        "the second chain's selector also dismisses back to the empty editor: {last}"
    );
}
