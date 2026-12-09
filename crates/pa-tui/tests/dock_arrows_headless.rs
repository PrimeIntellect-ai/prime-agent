#![cfg(unix)]
#![warn(clippy::allow_attributes_without_reason)]

mod support;

use std::os::unix::net::UnixListener;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use pa_tui::agents_view::AgentsViewScope;
use pa_tui::interactive::{HeadlessPlan, HeadlessStep, InteractiveOptions};
use serde_json::{json, Value};

use support::{
    accept_within_idle_window, attach_response, create_response, options, run_headless,
    serve_connection, write_json, write_session_event, Request,
};

struct MockSupervisor {
    listener: UnixListener,
    heartbeats: Option<Value>,
    goal: Option<Value>,
    roster: Vec<Value>,
    pushes: Vec<Value>,
    factory_lane: bool,
}

impl MockSupervisor {
    fn bind(
        socket: &std::path::Path,
        heartbeats: Option<Value>,
        goal: Option<Value>,
        roster: Vec<Value>,
        pushes: Vec<Value>,
        factory_lane: bool,
    ) -> Self {
        MockSupervisor {
            listener: UnixListener::bind(socket).expect("bind mock socket"),
            heartbeats,
            goal,
            roster,
            pushes,
            factory_lane,
        }
    }

    fn serve(self) {
        let Some(stream) = accept_within_idle_window(&self.listener) else {
            return;
        };
        let mut subscribe = 0usize;
        let capabilities: &[&str] = if self.factory_lane {
            &["factory_activity"]
        } else {
            &[]
        };
        serve_connection(
            stream,
            capabilities,
            |writer, Request { id, kind, command }| {
                match kind {
                    "create" => {
                        write_json(writer, &create_response(id));
                    }
                    "attach" => {
                        write_json(writer, &attach_response(id, "dock arrows session"));
                        if let Some(goal) = &self.goal {
                            write_session_event(writer, goal);
                        }
                    }
                    "heartbeats_list" => {
                        write_json(
                            writer,
                            &json!({
                                "type": "response",
                                "id": id,
                                "command": "heartbeats_list",
                                "success": true,
                                "data": self.heartbeats.clone().unwrap_or_else(|| json!({})),
                            }),
                        );
                    }
                    "factory_activity" => {
                        // The dock's graph poll and the machines page's
                        // fetches share the lane: the library's list action
                        // answers the machine list (an empty library), every
                        // other action answers the runs.
                        let data = match (
                            command.get("action").and_then(Value::as_str),
                            command.get("specId").and_then(Value::as_str),
                        ) {
                            (Some("library"), None) => json!({ "machines": [], "warnings": [] }),
                            _ => json!({ "runs": [] }),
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
                    "roster_subscribe" => {
                        let snapshot = self
                            .roster
                            .get(subscribe)
                            .or_else(|| self.roster.last())
                            .cloned()
                            .unwrap_or_else(|| json!({}));
                        subscribe += 1;
                        write_json(
                            writer,
                            &json!({
                                "type": "response",
                                "id": id,
                                "command": "roster_subscribe",
                                "success": true,
                                "data": snapshot,
                            }),
                        );
                        for frame in &self.pushes {
                            write_json(writer, frame);
                        }
                    }
                    _ => return false,
                }
                true
            },
        );
    }
}

fn live_goal() -> Value {
    json!({
        "type": "goal_update",
        "goal": {
            "active": true,
            "status": "active",
            "goalId": "g-dock",
            "objective": "ship the dock arrows",
            "tokensUsed": 0,
            "timeUsedSeconds": 0,
            "continuationsUsed": 0,
        },
    })
}

fn canary_heartbeats() -> Value {
    json!({
        "heartbeats": [
            {
                "job": {
                    "id": "hb-1",
                    "status": "active",
                    "source": "heartbeat",
                    "activeSessionId": "s1",
                    "sessionId": "sess-1",
                    "label": "lane canary",
                    "schedule": { "kind": "interval", "expression": "every 30m" },
                },
            },
        ],
    })
}

fn alt_a() -> KeyEvent {
    KeyEvent::new(KeyCode::Char('a'), KeyModifiers::ALT)
}

fn right() -> KeyEvent {
    KeyEvent::new(KeyCode::Right, KeyModifiers::NONE)
}

fn down() -> KeyEvent {
    KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)
}

fn up() -> KeyEvent {
    KeyEvent::new(KeyCode::Up, KeyModifiers::NONE)
}

fn enter() -> KeyEvent {
    KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)
}

fn escape() -> KeyEvent {
    KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)
}

fn run_plan(
    steps: Vec<HeadlessStep>,
    heartbeats: Option<Value>,
    goal: Option<Value>,
) -> pa_tui::interactive::InteractiveOutcome {
    run_plan_with_roster(steps, heartbeats, goal, Vec::new(), Vec::new())
}

fn run_plan_with_roster(
    steps: Vec<HeadlessStep>,
    heartbeats: Option<Value>,
    goal: Option<Value>,
    roster: Vec<Value>,
    pushes: Vec<Value>,
) -> pa_tui::interactive::InteractiveOutcome {
    run_scenario(
        steps,
        heartbeats,
        goal,
        roster,
        pushes,
        false,
        pa_tui::keybindings::KeybindingsManager::new(),
    )
}

fn run_scenario(
    steps: Vec<HeadlessStep>,
    heartbeats: Option<Value>,
    goal: Option<Value>,
    roster: Vec<Value>,
    pushes: Vec<Value>,
    factory_lane: bool,
    keybindings: pa_tui::keybindings::KeybindingsManager,
) -> pa_tui::interactive::InteractiveOutcome {
    run_headless(
        HeadlessPlan {
            steps,
            width: 100,
            height: 40,
        },
        |socket| InteractiveOptions {
            fullscreen_mouse: false,
            keybindings,
            ..options(socket)
        },
        |socket| {
            let supervisor =
                MockSupervisor::bind(socket, heartbeats, goal, roster, pushes, factory_lane);
            move || supervisor.serve()
        },
    )
}

fn line_of(frame: &str, needle: &str) -> Option<usize> {
    frame.lines().position(|line| line.contains(needle))
}

#[test]
fn focus_expands_the_dock_into_one_row_per_group_and_unfocus_collapses_it() {
    let collapsed =
        " \u{25c6} 0 subagents  \u{b7}  \u{25f7} 1 heartbeat  \u{b7}  \u{25b8} 0 shells  \u{b7}  Pursuing goal (0s)";
    let steps = vec![
        HeadlessStep::WaitRender {
            needle: collapsed.to_string(),
            timeout_ms: 5_000,
        },
        HeadlessStep::Key(alt_a()),
        HeadlessStep::WaitRender {
            needle: "\u{25c6} subagents".to_string(),
            timeout_ms: 5_000,
        },
        HeadlessStep::Key(escape()),
        HeadlessStep::WaitGone {
            needle: "\u{25c6} subagents".to_string(),
            timeout_ms: 5_000,
        },
    ];
    let outcome = run_plan(steps, Some(canary_heartbeats()), Some(live_goal()));
    let all = outcome.frames.join("\n");
    let expanded = outcome
        .frames
        .iter()
        .find(|frame| frame.contains("\u{25c6} subagents"))
        .unwrap_or_else(|| panic!("the focused dock never expanded:\n{all}"));
    let rows: Vec<Option<usize>> = [
        "\u{25c6} subagents",
        "\u{25f7} heartbeats",
        "\u{25b8} shells",
        "Pursuing goal (0s)",
    ]
    .iter()
    .map(|needle| line_of(expanded, needle))
    .collect();
    let first = rows[0].unwrap_or_else(|| panic!("no subagents row:\n{expanded}"));
    assert_eq!(
        rows,
        (first..first + 4).map(Some).collect::<Vec<_>>(),
        "one row per group, stacked in the groups' order:\n{expanded}"
    );
    assert!(
        expanded
            .lines()
            .nth(first + 1)
            .is_some_and(|row| row.contains("lane canary")),
        "the heartbeats row lists the active heartbeat:\n{expanded}"
    );
    assert!(
        !expanded.contains("\u{25c6} 0 subagents"),
        "the expanded dock replaces the collapsed line:\n{expanded}"
    );
    let last = outcome.frames.last().cloned().unwrap_or_default();
    assert!(
        last.contains(collapsed) && !last.contains("\u{25c6} subagents"),
        "Esc collapsed the dock back to its single line:\n{all}"
    );
}

#[test]
fn enter_and_right_open_every_rows_page_and_down_wraps_to_the_top() {
    for open in [enter(), right()] {
        let steps = vec![
            HeadlessStep::WaitRender {
                needle: "\u{2699} 0 machines  \u{b7}  Pursuing goal (0s)".to_string(),
                timeout_ms: 5_000,
            },
            HeadlessStep::Key(alt_a()),
            HeadlessStep::WaitMs(100),
            HeadlessStep::Key(down()),
            HeadlessStep::Key(open),
            HeadlessStep::WaitRender {
                needle: "No running or paused heartbeats".to_string(),
                timeout_ms: 5_000,
            },
            HeadlessStep::Key(escape()),
            HeadlessStep::WaitMs(100),
            HeadlessStep::Key(down()),
            HeadlessStep::Key(open),
            HeadlessStep::WaitRender {
                needle: "No background commands".to_string(),
                timeout_ms: 5_000,
            },
            HeadlessStep::Key(escape()),
            HeadlessStep::WaitMs(100),
            HeadlessStep::Key(down()),
            HeadlessStep::Key(open),
            HeadlessStep::WaitRender {
                needle: "No machines in the library".to_string(),
                timeout_ms: 5_000,
            },
            HeadlessStep::Key(escape()),
            HeadlessStep::WaitMs(100),
            HeadlessStep::Key(down()),
            HeadlessStep::Key(open),
            HeadlessStep::WaitRender {
                needle: "status   active".to_string(),
                timeout_ms: 5_000,
            },
            HeadlessStep::Key(escape()),
            HeadlessStep::WaitMs(100),
            HeadlessStep::Key(down()),
            HeadlessStep::Key(open),
            HeadlessStep::WaitMs(300),
        ];
        let outcome = run_scenario(
            steps,
            None,
            Some(live_goal()),
            Vec::new(),
            Vec::new(),
            true,
            pa_tui::keybindings::KeybindingsManager::new(),
        );
        let all = outcome.frames.join("\n");
        for page in [
            "No running or paused heartbeats",
            "No background commands",
            "No machines in the library",
            "status   active",
        ] {
            assert!(all.contains(page), "{open:?} did not open {page:?}:\n{all}");
        }
        assert!(
            outcome.return_to_agents_view,
            "Down wrapped to the subagents row and {open:?} opened the agents view:\n{all}"
        );
    }
}

#[test]
fn up_from_a_lower_row_steps_to_the_row_above() {
    let steps = vec![
        HeadlessStep::WaitRender {
            needle: "Pursuing goal (0s)".to_string(),
            timeout_ms: 5_000,
        },
        HeadlessStep::Key(alt_a()),
        HeadlessStep::Key(down()),
        HeadlessStep::Key(up()),
        HeadlessStep::Key(enter()),
        HeadlessStep::WaitMs(300),
    ];
    let outcome = run_plan(steps, None, Some(live_goal()));
    assert!(
        outcome.return_to_agents_view,
        "Up returned to the subagents row and Enter opened the agents view:\n{}",
        outcome.frames.join("\n")
    );
}

#[test]
fn a_rebound_right_keeps_its_configured_action() {
    let keybindings = pa_tui::keybindings::KeybindingsManager::with_user_bindings(
        [("tui.select.up".to_string(), vec!["right".to_string()])]
            .into_iter()
            .collect(),
    );
    let steps = vec![
        HeadlessStep::WaitRender {
            needle: "Pursuing goal (0s)".to_string(),
            timeout_ms: 5_000,
        },
        HeadlessStep::Key(alt_a()),
        HeadlessStep::Key(down()),
        HeadlessStep::Key(right()),
        HeadlessStep::Key(enter()),
        HeadlessStep::WaitMs(300),
    ];
    let outcome = run_scenario(
        steps,
        None,
        Some(live_goal()),
        Vec::new(),
        Vec::new(),
        false,
        keybindings,
    );
    let all = outcome.frames.join("\n");
    assert!(
        outcome.return_to_agents_view && !all.contains("No running or paused heartbeats"),
        "the rebound Right stepped up to the subagents row, whose Enter opened the agents view:\n{all}"
    );
}

#[test]
fn an_all_zero_dock_renders_and_opens_the_empty_scoped_agents_view() {
    let steps = vec![
        HeadlessStep::WaitRender {
            needle:
                " \u{25c6} 0 subagents  \u{b7}  \u{25f7} 0 heartbeats  \u{b7}  \u{25b8} 0 shells"
                    .to_string(),
            timeout_ms: 5_000,
        },
        HeadlessStep::Key(alt_a()),
        HeadlessStep::Key(enter()),
    ];
    let outcome = run_plan(steps, None, None);
    let all = outcome.frames.join("\n");
    assert!(
        all.contains(
            " \u{25c6} 0 subagents  \u{b7}  \u{25f7} 0 heartbeats  \u{b7}  \u{25b8} 0 shells"
        ),
        "the all-zero dock renders:\n{all}"
    );
    assert!(
        outcome.return_to_agents_view,
        "Enter opened the scoped agents view"
    );
    assert_eq!(
        outcome.agents_view_scope,
        Some(AgentsViewScope {
            session_id: Some("sess-1".to_string()),
            active_session_id: Some("s1".to_string()),
            session_name: Some("dock arrows session".to_string()),
        })
    );
}

fn parent_row() -> Value {
    json!({
        "agentId": "s1",
        "status": "idle",
        "summary": {
            "sessionId": "sess-1",
            "activeSessionId": "s1",
            "sessionFile": "/tmp/sess-1.jsonl",
            "lifecycle": "live",
            "runtimeKind": "top-level",
        },
    })
}

fn child_row(id: &str, status: &str, cost: f64) -> Value {
    json!({
        "agentId": id,
        "status": status,
        "summary": {
            "sessionId": format!("{id}-sess"),
            "activeSessionId": format!("{id}-live"),
            "sessionFile": format!("/tmp/{id}.jsonl"),
            "lifecycle": "live",
            "runtimeKind": "subagent",
            "parentActiveSessionId": "s1",
            "usage": { "cost": cost },
        },
    })
}

fn roster_push(changed: &[Value]) -> Value {
    json!({ "type": "roster_update", "changed": changed, "removed": [], "resync": false })
}

fn roster_snapshot(rows: &[Value]) -> Value {
    json!({ "roster": rows })
}

fn goal_event_push(seconds: u64) -> Value {
    json!({
        "type": "session_event",
        "activeSessionId": "s1",
        "event": {
            "type": "goal_update",
            "goal": {
                "active": true,
                "status": "active",
                "goalId": "g-dock",
                "objective": "ship the event-driven dock",
                "tokensUsed": 0,
                "timeUsedSeconds": seconds,
                "continuationsUsed": 0,
            },
        },
    })
}

#[test]
fn a_roster_push_alone_remounts_the_dock_count_and_the_title_cost() {
    let steps = vec![
        HeadlessStep::WaitRender {
            needle: "\u{25c6} 1 subagent".to_string(),
            timeout_ms: 5_000,
        },
        HeadlessStep::WaitRender {
            needle: "$0.42".to_string(),
            timeout_ms: 5_000,
        },
    ];
    // The parent publishes its family total (its own spend plus the child's).
    let mut parent = parent_row();
    parent["summary"]["totalUsage"] = json!({ "cost": 0.42 });
    let pushes = vec![roster_push(&[parent, child_row("c1", "running", 0.42)])];
    let outcome = run_plan_with_roster(steps, None, None, Vec::new(), pushes);
    let last = outcome.frames.last().cloned().unwrap_or_default();
    assert!(
        last.contains("\u{25c6} 1 subagent") && last.contains("$0.42"),
        "the roster push repainted the dock's running count and the title's family cost:\n{}",
        outcome.frames.join("\n")
    );
}

#[test]
fn b_a_goal_update_alone_mounts_the_dock_goal_row() {
    let steps = vec![HeadlessStep::WaitRender {
        needle: "shells  \u{b7}  Pursuing goal (12s)".to_string(),
        timeout_ms: 5_000,
    }];
    let pushes = vec![goal_event_push(12)];
    let outcome = run_plan_with_roster(steps, None, None, Vec::new(), pushes);
    let last = outcome.frames.last().cloned().unwrap_or_default();
    assert!(
        last.contains("shells  \u{b7}  Pursuing goal (12s)"),
        "the goal update mounted the dock's goal row:\n{}",
        outcome.frames.join("\n")
    );
}

#[test]
fn c_a_child_settle_alone_drops_the_dock_running_count() {
    let steps = vec![HeadlessStep::WaitRender {
        needle: "\u{25c6} 0 subagents".to_string(),
        timeout_ms: 5_000,
    }];
    let roster = vec![roster_snapshot(&[
        parent_row(),
        child_row("c1", "running", 0.42),
    ])];
    let pushes = vec![roster_push(&[child_row("c1", "idle", 0.42)])];
    let outcome = run_plan_with_roster(steps, None, None, roster, pushes);
    let last = outcome.frames.last().cloned().unwrap_or_default();
    assert!(
        last.contains("\u{25c6} 0 subagents"),
        "the settle push dropped the dock's running count:\n{}",
        outcome.frames.join("\n")
    );
}

#[test]
fn d_the_attach_mounts_the_snapshot_counts_in_its_first_frame_and_a_switch_follows() {
    let steps = vec![
        HeadlessStep::WaitRender {
            needle: "\u{25c6} 2 subagents".to_string(),
            timeout_ms: 5_000,
        },
        HeadlessStep::Submit("/new".to_string()),
        HeadlessStep::WaitRender {
            needle: "\u{25c6} 1 subagent".to_string(),
            timeout_ms: 5_000,
        },
    ];
    let roster = vec![
        roster_snapshot(&[
            parent_row(),
            child_row("c1", "running", 0.42),
            child_row("c2", "running", 0.1),
        ]),
        roster_snapshot(&[parent_row(), child_row("c1", "running", 0.42)]),
    ];
    let outcome = run_plan_with_roster(steps, None, None, roster, Vec::new());
    let first_count = outcome
        .frames
        .iter()
        .position(|frame| frame.contains("\u{25c6} 1 subagent"));
    let first_note = outcome
        .frames
        .iter()
        .position(|frame| frame.contains("started session s1"));
    assert!(
        matches!((first_count, first_note), (Some(count), Some(note)) if count <= note),
        "the switch's first rebuilt frame carries the new snapshot's counts:\n{}",
        outcome.frames.join("\n")
    );
}
