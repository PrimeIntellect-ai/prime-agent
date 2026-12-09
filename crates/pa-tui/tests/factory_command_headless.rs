#![cfg(unix)]
#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss
)]
#![allow(clippy::too_many_lines)]
#![allow(clippy::struct_excessive_bools, clippy::fn_params_excessive_bools)]
#![allow(clippy::large_futures)]
#![allow(clippy::unnecessary_wraps)]

mod support;

use std::os::unix::net::UnixListener;
use std::path::PathBuf;

use anyhow::Result;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use pa_tui::interactive::{HeadlessPlan, HeadlessStep, InteractiveOptions};
use serde_json::{json, Value};

use support::{
    attach_response, create_response, detach_response, run_headless, serve_connection,
    session_stats_response, write_json, Request,
};

struct MockSupervisor {
    listener: UnixListener,
    server_capabilities: Vec<String>,
    factory_graph: Option<Value>,
    factory_graph_error: Option<String>,
}

impl MockSupervisor {
    fn bind_with(
        socket: &std::path::Path,
        server_capabilities: Vec<String>,
        factory_graph: Option<Value>,
        factory_graph_error: Option<String>,
    ) -> Self {
        MockSupervisor {
            listener: UnixListener::bind(socket).expect("bind mock socket"),
            server_capabilities,
            factory_graph,
            factory_graph_error,
        }
    }

    fn serve(self) {
        let MockSupervisor {
            listener,
            server_capabilities,
            factory_graph,
            factory_graph_error,
        } = self;
        let (stream, _) = listener.accept().expect("accept");
        let capabilities: Vec<&str> = server_capabilities.iter().map(String::as_str).collect();
        let mut session_closed = false;
        let mut node_requests = 0;
        serve_connection(
            stream,
            &capabilities,
            |writer, Request { id, kind, command }| {
                match kind {
                    "create" => {
                        write_json(writer, &create_response(id));
                    }
                    "attach" => {
                        write_json(writer, &attach_response(id, "factory session"));
                    }
                    "get_session_stats" => {
                        write_json(writer, &session_stats_response(id));
                    }
                    "detach" => {
                        write_json(writer, &detach_response(id));
                    }
                    "factory_activity" => {
                        // The lane's mock: a graph action answers the
                        // configured refusal (the worker arm's exact
                        // kernel-not-running wire shape) or the configured
                        // runs reply; the overview action answers the same
                        // configured runs owned by the attached session (the
                        // page's all-session lane in this battery); every other
                        // action answers empty data (the guard reads the graph
                        // list only).
                        if command.get("action").and_then(Value::as_str) == Some("stop") {
                            write_json(
                                writer,
                                &json!({
                                    "type": "response",
                                    "id": id,
                                    "command": "factory_activity",
                                    "success": true,
                                    "data": { "state": "stopping" },
                                }),
                            );
                            write_json(
                                writer,
                                &json!({
                                    "type": "session_closed",
                                    "activeSessionId": "s1",
                                    "reason": "killed",
                                }),
                            );
                            session_closed = true;
                            return true;
                        }
                        if command.get("action").and_then(Value::as_str) == Some("graph") {
                            let error = if session_closed {
                                Some("Unknown active session: s1".to_string())
                            } else {
                                factory_graph_error.clone()
                            };
                            if let Some(error) = error.as_ref() {
                                write_json(
                                    writer,
                                    &json!({
                                        "type": "response",
                                        "id": id,
                                        "command": "factory_activity",
                                        "success": false,
                                        "error": error,
                                    }),
                                );
                                return true;
                            }
                        }
                        let data = match (
                            factory_graph.as_ref(),
                            command.get("action").and_then(Value::as_str),
                        ) {
                            (Some(runs), Some("graph")) => runs.clone(),
                            // The page's overview lane: the same configured
                            // runs, owned by the attached session (`sess-1`), so
                            // the page's rows and its owned drill-in behave
                            // exactly as they did on the scoped graph.
                            (Some(runs), Some("overview")) => {
                                let owned: Vec<Value> = runs
                                    .get("runs")
                                    .and_then(Value::as_array)
                                    .map(|rows| {
                                        rows.iter()
                                            .cloned()
                                            .map(|mut row| {
                                                if let Some(object) = row.as_object_mut() {
                                                    object.insert(
                                                        "ownerId".to_string(),
                                                        json!("sess-1"),
                                                    );
                                                    object
                                                        .insert("ownerName".to_string(), json!(""));
                                                    object
                                                        .insert("saved".to_string(), json!(false));
                                                    // The daemon's live-cache rows carry the
                                                    // peek lane's `armed` marker (null for an
                                                    // executing run): the page routes an
                                                    // owned row's Enter by it.
                                                    object.insert("armed".to_string(), json!(null));
                                                }
                                                row
                                            })
                                            .collect()
                                    })
                                    .unwrap_or_default();
                                json!({ "runs": owned, "warnings": [] })
                            }
                            // The node view's lane: the fixture answers the requested
                            // entry and instance; a refresh answers the updated document.
                            (_, Some("node")) => {
                                node_requests += 1;
                                let entry =
                                    command.get("entry").and_then(Value::as_u64).unwrap_or(1);
                                let index =
                                    command.get("instance").and_then(Value::as_u64).unwrap_or(1);
                                json!({
                                    "name": "node-run",
                                    "specId": "sw",
                                    "state": {
                                        "id": "worker",
                                        "status": "running",
                                        "instances": [
                                            {"index": 0, "entry": 0, "status": "done", "child": "child-0"},
                                            {"index": 1, "entry": 1, "status": "running", "child": "child-1"},
                                        ],
                                    },
                                    "entry": {"index": entry, "status": "running"},
                                    "instance": {
                                        "index": index,
                                        "entry": entry,
                                        "status": "running",
                                        "child": format!("child-{index}"),
                                        "prompt": if index == 0 { "Earlier node prompt" } else if node_requests > 1 { "Updated node prompt" } else { "Node prompt fixture" },
                                        "inputs": "{}",
                                        "answer": if node_requests > 1 { "Updated node answer" } else { "Node answer fixture" },
                                    },
                                })
                            }
                            // The factory page's machine list: an empty library.
                            (_, Some("library")) => json!({"machines": [], "warnings": []}),
                            _ => json!({}),
                        };
                        write_json(
                            writer,
                            &json!({
                                "type": "response",
                                "id": id,
                                "command": "factory_activity",
                                "success": true,
                                "data": data,
                            }),
                        );
                    }
                    _ => return false,
                }
                true
            },
        );
    }
}

#[derive(Default)]
struct RecordingSettings {
    factory_enabled: std::sync::Mutex<bool>,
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
        *self.factory_enabled.lock().expect("factory gate lock")
    }
    fn set_factory_enabled(&self, enabled: bool) -> Result<()> {
        *self.factory_enabled.lock().expect("factory gate lock") = enabled;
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

fn options(socket: PathBuf) -> InteractiveOptions {
    InteractiveOptions {
        client_settings: Some(std::sync::Arc::new(RecordingSettings::default())),
        ..support::options(socket)
    }
}

fn run_plan(steps: Vec<HeadlessStep>) -> Vec<String> {
    run_plan_config(Vec::new(), None, steps)
}

fn run_plan_config(
    server_capabilities: Vec<String>,
    factory_graph: Option<Value>,
    steps: Vec<HeadlessStep>,
) -> Vec<String> {
    run_plan_config_with_graph_error(server_capabilities, factory_graph, None, steps)
}

fn run_plan_config_with_graph_error(
    server_capabilities: Vec<String>,
    factory_graph: Option<Value>,
    factory_graph_error: Option<String>,
    steps: Vec<HeadlessStep>,
) -> Vec<String> {
    let outcome = run_headless(
        HeadlessPlan {
            steps,
            width: 100,
            height: 30,
        },
        options,
        |socket| {
            let supervisor = MockSupervisor::bind_with(
                socket,
                server_capabilities,
                factory_graph,
                factory_graph_error,
            );
            move || supervisor.serve()
        },
    );
    outcome.frames
}

fn flat_text(frames: &[String]) -> String {
    frames
        .join("\n")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

#[test]
fn factory_status_reports_the_disabled_default_without_a_factory_group() {
    let steps = vec![
        HeadlessStep::Submit("/factory status".to_string()),
        HeadlessStep::WaitMs(200),
        HeadlessStep::Submit("/factory".to_string()),
        HeadlessStep::WaitMs(200),
    ];
    let frames = run_plan(steps);
    assert!(!frames.is_empty(), "frames were captured");
    let all = flat_text(&frames);
    assert!(
        all.contains(
            "The factory is disabled (off by default). Run /factory on to enable it (takes effect on the next client start)."
        ),
        "the disabled status note rendered:\n{all}"
    );
    assert!(
        !frames.join("\n").contains('⚙'),
        "no factory group renders while the lane is unadvertised:\n{all}"
    );
}

#[test]
fn factory_on_and_off_round_trip_the_gate_through_the_seam() {
    let steps = vec![
        HeadlessStep::Submit("/factory on".to_string()),
        HeadlessStep::WaitMs(200),
        HeadlessStep::Submit("/factory status".to_string()),
        HeadlessStep::WaitMs(200),
        HeadlessStep::Submit("/factory off".to_string()),
        HeadlessStep::WaitMs(200),
        HeadlessStep::Submit("/factory status".to_string()),
        HeadlessStep::WaitMs(200),
        HeadlessStep::Submit("/factory maybe".to_string()),
        HeadlessStep::WaitMs(200),
    ];
    let frames = run_plan(steps);
    let all = flat_text(&frames);
    assert!(
        all.contains(
            "The factory is enabled. Restart the client to surface the machines group (the machines page and the agent-side factory API follow the same gate)."
        ),
        "the enabled note rendered:\n{all}"
    );
    assert!(
        all.contains("The factory is enabled. Run /factory off to disable it."),
        "the enabled status read back:\n{all}"
    );
    assert!(
        all.contains(
            "The factory is disabled. The machines group and page disappear on the next client start."
        ),
        "the off note rendered:\n{all}"
    );
    assert!(
        all.contains(
            "The factory is disabled (off by default). Run /factory on to enable it (takes effect on the next client start)."
        ),
        "the disabled status read back:\n{all}"
    );
    assert!(
        all.contains("Usage: /factory [on|off|status]"),
        "the usage error rendered:\n{all}"
    );
}

fn factory_run_row(id: &str, state: &str, running_children: u64) -> Value {
    json!({
        "runId": id,
        "specId": "sw",
        "state": state,
        "elapsedMs": 100,
        "machine": { "states": [], "transitions": [] },
        "nodes": [],
        "usage": { "running": running_children },
    })
}

#[test]
fn factory_off_refuses_while_runs_are_live() {
    let graph = json!({
        "runs": [
            factory_run_row("terminal", "done", 0),
            factory_run_row("resident", "done", 2),
            factory_run_row("live", "running", 1),
        ]
    });
    let steps = vec![
        HeadlessStep::Submit("/factory on".to_string()),
        HeadlessStep::WaitMs(200),
        HeadlessStep::Submit("/factory off".to_string()),
        HeadlessStep::WaitMs(400),
        HeadlessStep::Submit("/factory status".to_string()),
        HeadlessStep::WaitMs(200),
    ];
    let frames = run_plan_config(vec!["factory_activity".to_string()], Some(graph), steps);
    let all = flat_text(&frames);
    assert!(
        all.contains(
            "Cannot disable the factory while 2 runs are still live — stop them first (the run page's stop action or rlm.factory.stop), then /factory off."
        ),
        "the refusal names the live count:\n{all}"
    );
    assert!(
        all.contains("The factory is enabled. Run /factory off to disable it."),
        "the gate stayed enabled after the refused off:\n{all}"
    );
    assert!(
        !all.contains("The factory is disabled. The machines group and page disappear on the next client start."),
        "the off note never rendered:\n{all}"
    );
}

#[test]
fn factory_off_proceeds_once_no_runs_are_live() {
    let graph = json!({
        "runs": [factory_run_row("terminal", "done", 0)]
    });
    let steps = vec![
        HeadlessStep::Submit("/factory on".to_string()),
        HeadlessStep::WaitMs(200),
        HeadlessStep::Submit("/factory off".to_string()),
        HeadlessStep::WaitMs(400),
        HeadlessStep::Submit("/factory status".to_string()),
        HeadlessStep::WaitMs(200),
    ];
    let frames = run_plan_config(vec!["factory_activity".to_string()], Some(graph), steps);
    let all = flat_text(&frames);
    assert!(
        all.contains("The factory is disabled. The machines group and page disappear on the next client start."),
        "the off proceeded with only terminal runs:\n{all}"
    );
    assert!(
        all.contains("The factory is disabled (off by default). Run /factory on to enable it (takes effect on the next client start)."),
        "the disabled status read back:\n{all}"
    );
}

#[test]
fn factory_off_refuses_on_a_client_whose_hello_predates_the_gate() {
    let graph = json!({
        "runs": [factory_run_row("live", "running", 1)]
    });
    let steps = vec![
        HeadlessStep::Submit("/factory on".to_string()),
        HeadlessStep::WaitMs(200),
        HeadlessStep::Submit("/factory off".to_string()),
        HeadlessStep::WaitMs(400),
    ];
    let frames = run_plan_config(Vec::new(), Some(graph), steps);
    let all = flat_text(&frames);
    assert!(
        all.contains(
            "Cannot disable the factory while 1 run is still live — stop it first (the run page's stop action or rlm.factory.stop), then /factory off."
        ),
        "the unadvertised-lane guard still refused:\n{all}"
    );
}

#[test]
fn factory_off_proceeds_when_the_lane_cannot_report() {
    let steps = vec![
        HeadlessStep::Submit("/factory on".to_string()),
        HeadlessStep::WaitMs(200),
        HeadlessStep::Submit("/factory off".to_string()),
        HeadlessStep::WaitMs(400),
    ];
    let frames = run_plan_config(Vec::new(), None, steps);
    let all = flat_text(&frames);
    assert!(
        all.contains("The factory is disabled. The machines group and page disappear on the next client start."),
        "the unreadable count never blocked off:\n{all}"
    );
    assert!(
        !all.contains("Cannot disable the factory"),
        "no refusal without a readable count:\n{all}"
    );
}

#[test]
fn factory_off_refuses_when_the_advertised_lane_cannot_count() {
    let steps = vec![
        HeadlessStep::Submit("/factory on".to_string()),
        HeadlessStep::WaitMs(200),
        HeadlessStep::Submit("/factory off".to_string()),
        HeadlessStep::WaitMs(400),
        HeadlessStep::Submit("/factory status".to_string()),
        HeadlessStep::WaitMs(200),
    ];
    let frames = run_plan_config(vec!["factory_activity".to_string()], None, steps);
    let all = flat_text(&frames);
    assert!(
        all.contains(
            "Cannot disable the factory: the live-run count could not be read from the factory lane — try /factory off again once it answers."
        ),
        "the unreadable count refused the off:\n{all}"
    );
    assert!(
        all.contains("The factory is enabled. Run /factory off to disable it."),
        "the gate stayed enabled after the refused off:\n{all}"
    );
}

#[test]
fn factory_off_proceeds_when_the_kernel_is_not_running() {
    let steps = vec![
        HeadlessStep::Submit("/factory on".to_string()),
        HeadlessStep::WaitMs(200),
        HeadlessStep::Submit("/factory off".to_string()),
        HeadlessStep::WaitMs(400),
        HeadlessStep::Submit("/factory status".to_string()),
        HeadlessStep::WaitMs(200),
    ];
    let frames = run_plan_config_with_graph_error(
        vec!["factory_activity".to_string()],
        None,
        Some("Kernel is not running".to_string()),
        steps,
    );
    let all = flat_text(&frames);
    assert!(
        all.contains("The factory is disabled. The machines group and page disappear on the next client start."),
        "the no-kernel count never blocked off:\n{all}"
    );
    assert!(
        all.contains("The factory is disabled (off by default). Run /factory on to enable it (takes effect on the next client start)."),
        "the disabled status read back:\n{all}"
    );
    assert!(
        !all.contains("Cannot disable the factory"),
        "no refusal without a kernel to host live runs:\n{all}"
    );
}

/// One live named run row for the page battery (the wire shape the
/// kernel's graph lane sends): the name the panel header paints.
fn factory_page_run(id: &str, name: &str) -> Value {
    json!({
        "runId": id,
        "specId": "sw",
        "name": name,
        "state": "running",
        "elapsedMs": 100,
        "machine": { "states": [ { "id": "entry", "entry": true } ], "transitions": [] },
        "nodes": [],
        "usage": { "running": 0 },
    })
}

/// One live run whose single state has a running instance: the node view battery's run.
fn factory_node_run() -> Value {
    json!({
        "runId": "node-run",
        "specId": "sw",
        "name": "node-run",
        "state": "running",
        "elapsedMs": 100,
        "machine": {
            "states": [{"id": "worker", "entry": true, "subagent": "worker"}],
            "transitions": [],
        },
        "nodes": [{
            "id": "worker",
            "status": "running",
            "instances": [{"index": 0, "entry": 0, "status": "running", "child": "child-1"}],
        }],
        "usage": { "running": 1 },
    })
}

/// One alt+a key event (the dock's focus hand-off).
fn alt_a() -> KeyEvent {
    KeyEvent::new(KeyCode::Char('a'), KeyModifiers::ALT)
}

/// One down-arrow key event (`tui.select.down`: the dock's next row, the page's next row).
fn down() -> KeyEvent {
    KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)
}

/// One plain Enter key event (the dock's focused-section open).
fn enter() -> KeyEvent {
    KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)
}

/// One ctrl+x key event (`app.agents.delete`: the page's two-press stop).
fn ctrl_x() -> KeyEvent {
    KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL)
}

/// One Esc key event (`tui.select.cancel`: the open page closes).
fn escape() -> KeyEvent {
    KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)
}

/// The page's picker keys repaint on the key itself, never waiting for
/// the 2-second refresh poll (the input loop's render contract: every
/// dispatched input paints — the same TS `handleInput` parity that
/// carries the dock's keys and every other picker key). The pin closes
/// the page on the input right after the arrow, so no poll window can
/// sit between the move and the paint: the moved selection marker must
/// land in a captured frame on the arrow's own repaint — and the poll
/// alone could never produce it, because a fold preserves the selected
/// run id, so a picker key that skipped its repaint would leave the
/// marker on the old run forever (the fold repaints the same unmoved
/// selection).
#[test]
fn factory_page_picker_keys_paint_the_moved_selection_on_the_key() {
    // Oldest first on the wire (the reply's start order): the machines
    // page lists the runs in the reply's order and anchors on the first
    // row, so first-run is the opening selection and Enter opens its run
    // page.
    let graph = json!({
        "runs": [
            factory_page_run("run-old", "first-run"),
            factory_page_run("run-new", "second-run"),
        ]
    });
    let steps = vec![
        // Focus the dock and step down to the factory row (subagents ->
        // heartbeats -> shells -> factory rows); Enter opens the page.
        HeadlessStep::Key(alt_a()),
        HeadlessStep::Key(down()),
        HeadlessStep::Key(down()),
        HeadlessStep::Key(down()),
        HeadlessStep::Key(enter()),
        // The machines page lists the runs in the reply's order; the
        // anchored marker sits on the first row, and Enter opens that
        // row's run page.
        HeadlessStep::WaitRender {
            needle: "\u{25b8} \u{21b3} first-run".to_string(),
            timeout_ms: 5_000,
        },
        HeadlessStep::Key(enter()),
        HeadlessStep::WaitRender {
            needle: "run: first-run".to_string(),
            timeout_ms: 5_000,
        },
        HeadlessStep::Key(down()),
        HeadlessStep::Key(escape()),
        HeadlessStep::WaitMs(200),
    ];
    let frames = run_plan_config(vec!["factory_activity".to_string()], Some(graph), steps);
    let all = flat_text(&frames);
    assert!(
        all.contains("run: first-run"),
        "the page mounted on the anchored run:\n{all}"
    );
    assert!(
        all.contains("\u{2503} entry"),
        "the arrow's own repaint painted the moved selection before the page closed:\n{all}"
    );
}

/// A paste while the factory page owns the frame never lands in the editor hidden behind it: the
/// page has no text input, so it consumes the paste like the other input-less frame owners.
#[test]
fn a_paste_on_the_factory_page_stays_out_of_the_hidden_editor() {
    let graph = json!({ "runs": [factory_page_run("run-1", "only-run")] });
    let steps = vec![
        HeadlessStep::Key(alt_a()),
        HeadlessStep::Key(down()),
        HeadlessStep::Key(down()),
        HeadlessStep::Key(down()),
        HeadlessStep::Key(enter()),
        HeadlessStep::WaitRender {
            needle: "\u{21b3} only-run".to_string(),
            timeout_ms: 5_000,
        },
        HeadlessStep::Key(enter()),
        HeadlessStep::WaitRender {
            needle: "run: only-run".to_string(),
            timeout_ms: 5_000,
        },
        HeadlessStep::Paste("zq-stray-paste".to_string()),
        // The first Esc returns to the machines page, the second closes it and uncovers the
        // editor, where a leaked paste would show.
        HeadlessStep::Key(escape()),
        HeadlessStep::WaitGone {
            needle: "run: only-run".to_string(),
            timeout_ms: 5_000,
        },
        HeadlessStep::Key(escape()),
        HeadlessStep::WaitGone {
            needle: "machines \u{b7}".to_string(),
            timeout_ms: 5_000,
        },
    ];
    let frames = run_plan_config(vec!["factory_activity".to_string()], Some(graph), steps);
    let all = flat_text(&frames);
    assert!(
        all.contains("run: only-run"),
        "the run page mounted before the paste:\n{all}"
    );
    let last = flat_text(&frames[frames.len() - 1..]);
    assert!(
        !last.contains("machines \u{b7}"),
        "both pages closed, so the editor shows:\n{last}"
    );
    assert!(
        !all.contains("zq-stray-paste"),
        "the paste must not reach the editor behind the page:\n{all}"
    );
}

/// A paste while the machines page owns the frame never lands in the editor hidden behind it: the
/// page has no text input, so it consumes the paste like the other input-less frame owners.
#[test]
fn a_paste_on_the_machines_page_stays_out_of_the_hidden_editor() {
    let graph = json!({ "runs": [factory_page_run("run-1", "only-run")] });
    let steps = vec![
        HeadlessStep::Key(alt_a()),
        HeadlessStep::Key(down()),
        HeadlessStep::Key(down()),
        HeadlessStep::Key(down()),
        HeadlessStep::Key(enter()),
        HeadlessStep::WaitRender {
            needle: "\u{21b3} only-run".to_string(),
            timeout_ms: 5_000,
        },
        HeadlessStep::Paste("zq-stray-paste".to_string()),
        HeadlessStep::Key(escape()),
        HeadlessStep::WaitGone {
            needle: "\u{21b3} only-run".to_string(),
            timeout_ms: 5_000,
        },
    ];
    let frames = run_plan_config(vec!["factory_activity".to_string()], Some(graph), steps);
    let all = flat_text(&frames);
    assert!(
        all.contains("\u{21b3} only-run"),
        "the page mounted before the paste:\n{all}"
    );
    assert!(
        !all.contains("zq-stray-paste"),
        "the paste must not reach the editor behind the page:\n{all}"
    );
}

#[test]
fn a_closed_session_clears_the_run_cards_and_the_run_page() {
    let graph = json!({ "runs": [factory_page_run("run-1", "only-run")] });
    let steps = vec![
        HeadlessStep::Key(alt_a()),
        HeadlessStep::Key(down()),
        HeadlessStep::Key(down()),
        HeadlessStep::Key(down()),
        HeadlessStep::Key(enter()),
        HeadlessStep::WaitRender {
            needle: "\u{21b3} only-run".to_string(),
            timeout_ms: 5_000,
        },
        HeadlessStep::Key(enter()),
        HeadlessStep::WaitRender {
            needle: "run: only-run".to_string(),
            timeout_ms: 5_000,
        },
        HeadlessStep::Key(ctrl_x()),
        HeadlessStep::Key(ctrl_x()),
        HeadlessStep::WaitRender {
            needle: "No live factory runs.".to_string(),
            timeout_ms: 5_000,
        },
        HeadlessStep::WaitMs(200),
    ];
    let frames = run_plan_config(vec!["factory_activity".to_string()], Some(graph), steps);
    let last = flat_text(&frames[frames.len() - 1..]);
    assert!(
        last.contains("No live factory runs.") && !last.contains("only-run"),
        "the closed session's page drops its run cards:\n{last}"
    );
}

/// The node view battery's opening: the machines page row, its run page, then Enter on the
/// run's one state opens the node view.
fn open_node_steps() -> Vec<HeadlessStep> {
    vec![
        HeadlessStep::Key(alt_a()),
        HeadlessStep::Key(down()),
        HeadlessStep::Key(down()),
        HeadlessStep::Key(down()),
        HeadlessStep::Key(enter()),
        HeadlessStep::WaitRender {
            needle: "\u{21b3} node-run".to_string(),
            timeout_ms: 5_000,
        },
        HeadlessStep::Key(enter()),
        HeadlessStep::WaitRender {
            needle: "run: node-run".to_string(),
            timeout_ms: 5_000,
        },
        HeadlessStep::Key(down()),
        HeadlessStep::Key(enter()),
        HeadlessStep::WaitRender {
            needle: "Node prompt fixture".to_string(),
            timeout_ms: 5_000,
        },
    ]
}

/// Moving the instance walk fetches the selected entry and instance once.
#[test]
fn factory_node_navigation_fetches_the_selected_entry_and_instance() {
    let mut steps = open_node_steps();
    steps.extend([
        HeadlessStep::Key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE)),
        HeadlessStep::WaitRender {
            needle: "Earlier node prompt".to_string(),
            timeout_ms: 5_000,
        },
    ]);
    let frames = run_plan_config(
        vec!["factory_activity".to_string()],
        Some(json!({"runs": [factory_node_run()]})),
        steps,
    );
    assert!(flat_text(&frames).contains("Earlier node prompt"));
}

/// The mounted node view refreshes with the run's graph refresh.
#[test]
fn factory_node_refreshes_the_mounted_document() {
    let mut steps = open_node_steps();
    steps.push(HeadlessStep::WaitRender {
        needle: "Updated node prompt".to_string(),
        timeout_ms: 5_000,
    });
    let frames = run_plan_config(
        vec!["factory_activity".to_string()],
        Some(json!({"runs": [factory_node_run()]})),
        steps,
    );
    assert!(flat_text(&frames).contains("Updated node prompt"));
}
