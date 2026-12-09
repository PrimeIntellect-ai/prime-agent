//! Headless e2e for the factory page: a daemon that advertises the
//! `factory_activity` lane opens the page on a bare `/factory`; the
//! open fetch lists every machine (name, source, description) over the
//! lane's `library` action, with every session's active runs (the
//! `overview` action) and the attached session's finished runs
//! (retained from the `graph` cache the dock polls) nested under their
//! machine. Enter on a machine drills into
//! its ANSI diagram (the machine's one rendering); Enter on a run
//! opens the run
//! page, whose Esc returns to the factory page; Esc backs out of the
//! drill-in before it closes the page. A daemon that advertises no lane
//! mounts no factory group and opens no page.
#![cfg(unix)]
mod support;

use std::os::unix::net::UnixListener;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use pa_tui::interactive::{HeadlessPlan, HeadlessStep};
use serde_json::{json, Value};
use support::{
    attach_response, create_response, detach_response, respond, respond_failure, serve_connection,
    session_stats_response, write_json,
};

/// The mock daemon's whole configurable surface for one headless run:
/// the hello's advertised capabilities, the scoped `graph`'s first and
/// later replies, the `overview`'s first and later replies, the first
/// and later overview replies' holds, and the steps to run against it.
/// The `library` replies are the shared fixed helpers.
#[derive(Default)]
struct MockPlan {
    server_capabilities: Vec<String>,
    /// The scoped `graph` reply the first poll answers.
    graph_first: Value,
    /// The scoped `graph` reply every later poll answers.
    graph_later: Value,
    /// The `overview` reply the first fetch answers.
    overview_first: Value,
    /// The `overview` reply every later fetch answers.
    overview_later: Value,
    /// When set, hold the FIRST `overview` reply this many milliseconds
    /// before answering (the page's mount-seed pin: the supervisor's
    /// catalog scan can hold the reply for seconds — the reply never
    /// waits on a kernel read).
    overview_delay_first_ms: u64,
    /// When set, hold every LATER `overview` reply this many
    /// milliseconds before answering (the warm-reopen pin's saved-era
    /// window).
    overview_delay_later_ms: u64,
    /// When set, every `overview` request answers this refusal instead —
    /// the older-daemon skew (`unknown factory activity action`).
    overview_error: Option<String>,
    /// When set, the attach's `sessionName` answers this instead of the
    /// default display name (the scrub pin's control-carrying name).
    session_name: Option<String>,
    steps: Vec<HeadlessStep>,
}

/// Serve one connection: attach an empty session, then answer the
/// page's `factory_activity` reads from `plan`, logging every
/// `factory_activity` and child-control request.
fn serve(listener: &UnixListener, plan: &MockPlan, requests: &Mutex<Vec<String>>) {
    let (stream, _) = listener.accept().expect("accept");
    let capabilities: Vec<&str> = plan
        .server_capabilities
        .iter()
        .map(String::as_str)
        .collect();
    let mut graph_served = false;
    let mut overview_served = false;
    let mut overview_requests_served = 0;
    serve_connection(stream, &capabilities, |writer, request| {
        let id = request.id;
        match request.kind {
            "create" => write_json(writer, &create_response(id)),
            "attach" => write_json(
                writer,
                &attach_response(
                    id,
                    plan.session_name.as_deref().unwrap_or("library session"),
                ),
            ),
            "get_session_stats" => write_json(writer, &session_stats_response(id)),
            "detach" => write_json(writer, &detach_response(id)),
            "factory_activity" => {
                // The lane's mock: the `library` action answers the
                // machine list (no target) or the drilled machine's
                // graph payload (`pr-manager`); the `overview` action
                // answers the page's all-session rows (the first call
                // and every refresh); every other action answers empty
                // data.
                let command = &request.command;
                let action = command.get("action").and_then(Value::as_str);
                if let Some(action) = action {
                    requests.lock().expect("request log").push(format!(
                        "factory_activity:{action}:runId={:?}:specId={:?}",
                        command.get("runId").and_then(Value::as_str),
                        command.get("specId").and_then(Value::as_str),
                    ));
                }
                let data = match action {
                    Some("graph") => {
                        // The refreshed graph reaches the page only
                        // once the cadence asked the overview twice:
                        // the refusal test's refreshed-counter needle
                        // then paints only through a LATER fallback
                        // fold (a re-asked refusal), never a first
                        // fold that raced the dock's refresh.
                        if graph_served && overview_requests_served >= 2 {
                            plan.graph_later.clone()
                        } else {
                            graph_served = true;
                            plan.graph_first.clone()
                        }
                    }
                    Some("overview") => {
                        overview_requests_served += 1;
                        if let Some(message) = &plan.overview_error {
                            respond_failure(writer, id, "factory_activity", message);
                            return true;
                        }
                        if overview_served {
                            if plan.overview_delay_later_ms > 0 {
                                std::thread::sleep(Duration::from_millis(
                                    plan.overview_delay_later_ms,
                                ));
                            }
                            plan.overview_later.clone()
                        } else {
                            overview_served = true;
                            if plan.overview_delay_first_ms > 0 {
                                // The held first reply: the supervisor's
                                // catalog scan can hold the overview past
                                // the page's open (the reply serves the
                                // cache and never waits on a kernel
                                // read) — the mount seed's window.
                                std::thread::sleep(Duration::from_millis(
                                    plan.overview_delay_first_ms,
                                ));
                            }
                            plan.overview_first.clone()
                        }
                    }
                    Some("library") => match command.get("specId").and_then(Value::as_str) {
                        Some("pr-manager") => library_graph_reply(),
                        Some(_) => json!({}),
                        None => library_machines_reply(),
                    },
                    _ => json!({}),
                };
                respond(writer, id, "factory_activity", &data);
            }
            "cancel_rlm_child" | "delete_rlm_subagent" => {
                requests
                    .lock()
                    .expect("request log")
                    .push(request.kind.to_string());
                return false;
            }
            _ => return false,
        }
        true
    });
}

fn run_plan(server_capabilities: Vec<String>, steps: Vec<HeadlessStep>) -> Vec<String> {
    run_plan_overview(
        server_capabilities,
        owned_overview_reply(),
        owned_overview_reply(),
        steps,
    )
    .0
}

fn run_plan_overview(
    server_capabilities: Vec<String>,
    overview_first: Value,
    overview_later: Value,
    steps: Vec<HeadlessStep>,
) -> (Vec<String>, Vec<String>) {
    run_plan_overview_mode(
        server_capabilities,
        overview_first,
        overview_later,
        None,
        steps,
    )
}

fn run_plan_overview_mode(
    server_capabilities: Vec<String>,
    overview_first: Value,
    overview_later: Value,
    overview_error: Option<String>,
    steps: Vec<HeadlessStep>,
) -> (Vec<String>, Vec<String>) {
    run_plan_overview_full(MockPlan {
        server_capabilities,
        overview_first,
        overview_later,
        overview_error,
        graph_first: scoped_graph_reply(),
        graph_later: scoped_graph_reply(),
        steps,
        ..MockPlan::default()
    })
}

/// [`run_plan_overview_mode`] with the full [`MockPlan`] surface: the
/// scoped graph's first and later replies and the first and later
/// overview replies' holds each configurable.
fn run_plan_overview_full(mut plan: MockPlan) -> (Vec<String>, Vec<String>) {
    let steps = std::mem::take(&mut plan.steps);
    let requests = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&requests);
    let outcome = support::run_headless(
        HeadlessPlan {
            steps,
            width: 100,
            height: 30,
        },
        support::options,
        move |socket| {
            let mock = support::MockSupervisor::bind(socket);
            move || serve(&mock.listener, &plan, &log)
        },
    );
    let requests = requests.lock().expect("request log").clone();
    (outcome.frames, requests)
}

fn scoped_graph_reply() -> Value {
    json!({"runs": [{
        "runId": "run-1", "specId": "pr-manager", "name": "nightly-pr",
        "state": "running", "elapsedMs": 100,
        "machine": {"states": [ { "id": "entry", "entry": true } ], "transitions": []},
        "nodes": [], "usage": {"running": 0},
    }]})
}

fn scoped_graph_reply_later() -> Value {
    json!({"runs": [{
        "runId": "run-1", "specId": "pr-manager", "name": "nightly-pr",
        "state": "running", "elapsedMs": 100,
        "machine": {"states": [], "transitions": []},
        "nodes": [], "usage": {"spawns": 2, "running": 2, "transitionsFired": 1},
    }]})
}

fn scoped_graph_with_specs_and_a_paused_run() -> Value {
    let mut reply = scoped_graph_reply();
    reply["factorySpecs"] = json!(2);
    reply["runs"]
        .as_array_mut()
        .expect("runs")
        .push(paused_scoped_run());
    reply
}

fn scoped_graph_with_specs_and_two_running() -> Value {
    let mut reply = scoped_graph_with_specs_and_a_paused_run();
    reply["runs"].as_array_mut().expect("runs").push(json!({
        "runId": "run-3", "specId": "builder", "name": "lint",
        "state": "running", "elapsedMs": 100,
        "machine": {"states": [], "transitions": []},
        "nodes": [], "usage": {"running": 0},
    }));
    reply
}

fn paused_scoped_run() -> Value {
    json!({
        "runId": "run-2", "specId": "builder", "name": "doc-sweep",
        "state": "paused", "elapsedMs": 90_000,
        "machine": {"states": [], "transitions": []},
        "nodes": [], "usage": {"running": 0},
    })
}

fn two_run_overview_reply() -> Value {
    json!({
        "runs": [
            {
                "runId": "run-1", "specId": "pr-manager", "name": "nightly-pr",
                "state": "running", "elapsedMs": 100,
                "machine": {"states": [], "transitions": []},
                "nodes": [], "usage": {"running": 0},
                "ownerId": "sess-1", "ownerName": "library session", "saved": false,
                "armed": null,
            },
            {
                "runId": "run-2", "specId": "builder", "name": "doc-sweep",
                "state": "paused", "elapsedMs": 90_000,
                "machine": {"states": [], "transitions": []},
                "nodes": [], "usage": {"running": 0},
                "ownerId": "sess-1", "ownerName": "library session", "saved": false,
                "armed": null,
            },
        ],
        "warnings": [],
    })
}

fn owned_overview_reply() -> Value {
    json!({
        "runs": [{
            "runId": "run-1", "specId": "pr-manager", "name": "nightly-pr",
            "state": "running", "elapsedMs": 100,
            "machine": {"states": [ { "id": "entry", "entry": true } ], "transitions": []},
            "nodes": [], "usage": {"running": 0},
            "ownerId": "sess-1", "ownerName": "library session", "saved": false,
            "armed": null,
        }],
        "warnings": [],
    })
}

fn flat_text(frames: &[String]) -> String {
    frames
        .join("\n")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn library_machines_reply() -> Value {
    json!({
        "machines": [
            {
                "name": "builder",
                "description": "Build a documented status report from parallel section writers and merge their drafts.",
                "source": "repo",
            },
            {
                "name": "pr-manager",
                "description": "Drive a pull request through review and fix cycles, then keep a resident watcher on it.",
                "source": "repo",
            },
            {
                "name": "review-sweep",
                "description": "Sweep the changed files of a branch for review findings and merge them into one issue list.",
                "source": "repo",
            },
        ]
    })
}

fn library_graph_reply() -> Value {
    let mermaid = "stateDiagram-v2\n    state \"entry\" as entry\n    state \"reviewing\" as reviewing\n    state \"fixing\" as fixing\n    state \"monitoring\" as monitoring\n    [*] --> entry\n    entry --> reviewing\n    reviewing --> fixing: verdict.approved eq false\n    reviewing --> monitoring: verdict.approved eq true\n    fixing --> reviewing\n";
    json!({
        "runId": null,
        "specId": "pr-manager",
        "name": null,
        "state": null,
        "pauseReason": null,
        "elapsedMs": 0,
        "machine": {
            "run": {
                "maxParallel": 8,
                "maxTransitions": 24,
                "failurePolicy": "escalate",
                "maxChildren": 10_000,
                "budgetMs": 1_800_000,
            },
            "states": [
                { "id": "entry", "entry": true, "lifecycle": "task", "maxEntries": 1, "retries": 0, "subagent": "pr-entry" },
                { "id": "reviewing", "entry": false, "lifecycle": "task", "maxEntries": 4, "retries": 0, "subagent": "pr-reviewing" },
                { "id": "fixing", "entry": false, "lifecycle": "task", "maxEntries": 3, "retries": 0, "subagent": "pr-fixing" },
                { "id": "monitoring", "entry": false, "lifecycle": "resident", "maxEntries": 1, "retries": 0, "subagent": "pr-monitoring" },
            ],
            "transitions": [
                { "from": "entry", "to": "reviewing", "on": "settle" },
                { "from": "reviewing", "to": "fixing", "on": "settle",
                  "when": { "output": "verdict", "path": "approved", "op": "eq", "value": false } },
                { "from": "reviewing", "to": "monitoring", "on": "settle",
                  "when": { "output": "verdict", "path": "approved", "op": "eq", "value": true } },
                { "from": "fixing", "to": "reviewing", "on": "settle" },
            ],
            "order": ["entry", "reviewing", "fixing", "monitoring"],
        },
        "nodes": [],
        "activeNodes": [],
        "lastFired": [],
        "events": [],
        "usage": null,
        "budget": { "limitMs": 1_800_000, "consumedMs": 0 },
        "description": "Drive a pull request through review and fix cycles, then keep a resident watcher on it.",
        "version": "1",
        "author": "Prime Agent",
        "files": [
            {"path": "MACHINE.md \u{b7} entry", "text": "Identify the pull request for the current branch."},
            {"path": "MACHINE.md \u{b7} reviewing", "text": "Review the pull request at {pr_url} for merge-blocking defects."},
        ],
        "stateFiles": [
            {"state": "entry", "paths": ["MACHINE.md \u{b7} entry"]},
            {"state": "reviewing", "paths": ["MACHINE.md \u{b7} reviewing"]},
        ],
        "mermaid": mermaid,
    })
}

/// One alt+a key event (the dock's focus hand-off).
fn alt_a() -> KeyEvent {
    KeyEvent::new(KeyCode::Char('a'), KeyModifiers::ALT)
}

/// One down-arrow key event (the page's `tui.select.down`, and the focused dock's next-group step).
fn down() -> KeyEvent {
    KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)
}

/// One plain Enter key event (the dock's focused-group open, and the
/// list's drill-in).
fn enter() -> KeyEvent {
    KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)
}

/// One Esc key event (`tui.select.cancel`: the drill-in's back, and
/// the open page's close).
fn escape() -> KeyEvent {
    KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)
}

/// The lane-advertised battery: the dock mounts the `☰ machines` group,
/// the dock's arrows reach it, Enter opens the page, and the open
/// fetch lists every machine; the arrows walk the list, Enter drills
/// into `pr-manager` for its ANSI diagram (the reply's mermaid is not
/// drawn a second time, and never as source text), and Esc backs out of the drill-in before the second Esc closes the
/// page (the activity pages' picker grammar, end to end).
#[test]
fn factory_page_lists_machines_with_runs_drills_in_and_escs_back() {
    let steps = vec![
        // A bare `/factory` opens the page; hold for a fetched machine row
        // and the nested run before the arrows walk the list.
        HeadlessStep::Submit("/factory".to_string()),
        HeadlessStep::WaitRender {
            needle: "\u{21b3} nightly-pr".to_string(),
            timeout_ms: 15_000,
        },
        HeadlessStep::WaitRender {
            needle: "builder [repo]".to_string(),
            timeout_ms: 15_000,
        },
        HeadlessStep::WaitRender {
            needle: "\u{25b8} \u{25c8} pr-manager".to_string(),
            timeout_ms: 15_000,
        },
        HeadlessStep::Key(enter()),
        HeadlessStep::WaitRender {
            needle: "machine: pr-manager".to_string(),
            timeout_ms: 15_000,
        },
        // ↓ walks to the reviewing node; Enter opens its files; Esc
        // returns to the diagram.
        HeadlessStep::Key(down()),
        HeadlessStep::Key(enter()),
        HeadlessStep::WaitRender {
            needle: "node: reviewing".to_string(),
            timeout_ms: 15_000,
        },
        HeadlessStep::Key(escape()),
        HeadlessStep::Key(escape()),
        HeadlessStep::WaitRender {
            needle: "machines \u{b7} 3 \u{b7} 1 live run".to_string(),
            timeout_ms: 15_000,
        },
        HeadlessStep::Key(down()),
        HeadlessStep::Key(enter()),
        HeadlessStep::WaitRender {
            needle: "run: nightly-pr".to_string(),
            timeout_ms: 15_000,
        },
        HeadlessStep::Key(escape()),
        HeadlessStep::WaitGone {
            needle: "run: nightly-pr".to_string(),
            timeout_ms: 15_000,
        },
        HeadlessStep::WaitRender {
            needle: "machines \u{b7} 3".to_string(),
            timeout_ms: 15_000,
        },
        HeadlessStep::Key(escape()),
        HeadlessStep::WaitGone {
            needle: "machines \u{b7} 3".to_string(),
            timeout_ms: 15_000,
        },
    ];
    let frames = run_plan(vec!["factory_activity".to_string()], steps);
    assert!(!frames.is_empty(), "frames were captured");
    let all = flat_text(&frames);
    for needle in [
        "builder [repo]",
        "pr-manager [repo] \u{25cf} 1 live",
        "review-sweep [repo]",
        "\u{25b8} \u{25c8} pr-manager",
        "machine: pr-manager",
        "agent \u{b7} pr-entry",
        "\u{25bc} false",
        "\u{25bc} true",
        "node: reviewing",
        "MACHINE.md \u{b7} reviewing",
        "Review the pull request",
        "\u{25b8} \u{21b3} nightly-pr",
        "run: nightly-pr",
    ] {
        assert!(all.contains(needle), "the frames carry {needle:?}:\n{all}");
    }
    assert!(
        !all.contains("stateDiagram") && !all.contains("-->"),
        "mermaid renders as a diagram, never as source text:\n{all}"
    );
}

#[test]
fn a_foreign_run_renders_reads_and_reports_its_owner() {
    let owner_row = |spawns: u64, running: u64, transitions: u64| {
        json!({
            "runs": [{
                "runId": "run-a", "specId": "pr-manager", "name": "a-run",
                "state": "running", "elapsedMs": 100,
                "machine": {"states": [{"id": "entry", "entry": true}], "transitions": []},
                "nodes": [{
                    "id": "entry", "status": "running",
                    "entries": [{"status": "running"}], "instances": []
                }],
                "usage": {"spawns": spawns, "running": running, "transitionsFired": transitions},
                "ownerId": "owner-a", "ownerName": "nightly builder", "saved": false,
                "armed": null,
            }],
            "warnings": [],
        })
    };
    let steps = vec![
        HeadlessStep::Submit("/factory".to_string()),
        HeadlessStep::WaitRender {
            needle: "▸ ◈ pr-manager".to_string(),
            timeout_ms: 15_000,
        },
        HeadlessStep::WaitRender {
            needle: "↳ a-run · nightly builder · running · 0s · entry".to_string(),
            timeout_ms: 15_000,
        },
        HeadlessStep::WaitRender {
            needle: "1 spawns · 1 running · 0 transitions".to_string(),
            timeout_ms: 15_000,
        },
        HeadlessStep::Key(down()),
        HeadlessStep::Key(enter()),
        HeadlessStep::WaitRender {
            needle: "run belongs to session nightly builder".to_string(),
            timeout_ms: 15_000,
        },
        HeadlessStep::WaitRender {
            needle: "▸ ↳ a-run · nightly builder · running · 0s · entry · 2 spawns · 2 running · 1 transitions".to_string(),
            timeout_ms: 15_000,
        },
        HeadlessStep::Key(escape()),
        HeadlessStep::WaitGone {
            needle: "machines · 3".to_string(),
            timeout_ms: 15_000,
        },
    ];
    let (frames, requests) = run_plan_overview(
        vec!["factory_activity".to_string()],
        owner_row(1, 1, 0),
        owner_row(2, 2, 1),
        steps,
    );
    assert!(!frames.is_empty(), "frames were captured");
    let all = flat_text(&frames);
    for needle in [
        "pr-manager [repo] ● 2 live",
        "↳ a-run · nightly builder · running · 0s · entry",
        "2 spawns · 2 running · 1 transitions",
        "run belongs to session nightly builder",
    ] {
        assert!(all.contains(needle), "the frames carry {needle:?}:\n{all}");
    }
    assert!(
        !all.contains("run: a-run"),
        "a foreign row must not open the local run page:\n{all}"
    );
    let control_requests: Vec<&String> = requests
        .iter()
        .filter(|request| {
            request.contains("watch")
                || request.contains("stop")
                || request.contains("resume")
                || request.contains("cancel_rlm_child")
                || request.contains("delete_rlm_subagent")
        })
        .collect();
    assert!(
        control_requests.is_empty(),
        "a foreign row must not issue control requests: {control_requests:?}"
    );
    assert!(
        requests
            .iter()
            .any(|request| request.starts_with("factory_activity:overview")),
        "the page really fetched the overview lane: {requests:?}"
    );
}

#[test]
fn an_older_daemons_overview_refusal_falls_back_to_the_scoped_graph() {
    let finished_run = || {
        json!({
            "runId": "run-done", "specId": "pr-manager", "name": "nightly-done",
            "state": "done", "elapsedMs": 100,
            "machine": {"states": [], "transitions": []},
            "nodes": [], "usage": {"running": 0},
        })
    };
    let scoped_with_finished_run = || {
        let mut reply = scoped_graph_reply();
        reply["runs"]
            .as_array_mut()
            .expect("runs")
            .push(finished_run());
        reply
    };
    let refreshed_with_finished_run = || {
        let mut reply = scoped_graph_reply_later();
        reply["runs"]
            .as_array_mut()
            .expect("runs")
            .push(finished_run());
        reply
    };
    let steps = vec![
        HeadlessStep::Submit("/factory".to_string()),
        HeadlessStep::WaitRender {
            needle: "builder [repo]".to_string(),
            timeout_ms: 15_000,
        },
        HeadlessStep::WaitRender {
            needle: "\u{21b3} nightly-pr".to_string(),
            timeout_ms: 15_000,
        },
        HeadlessStep::WaitRender {
            needle: "\u{21b3} nightly-done".to_string(),
            timeout_ms: 15_000,
        },
        HeadlessStep::WaitRender {
            needle: "2 spawns \u{b7} 2 running \u{b7} 1 transitions".to_string(),
            timeout_ms: 15_000,
        },
    ];
    let (frames, requests) = run_plan_overview_full(MockPlan {
        server_capabilities: vec!["factory_activity".to_string()],
        overview_first: owned_overview_reply(),
        overview_later: owned_overview_reply(),
        overview_error: Some("unknown factory activity action".to_string()),
        graph_first: scoped_with_finished_run(),
        graph_later: refreshed_with_finished_run(),
        steps,
        ..MockPlan::default()
    });
    assert!(!frames.is_empty(), "frames were captured");
    let all = flat_text(&frames);
    assert!(
        all.contains("\u{21b3} nightly-pr"),
        "the fallback row renders:\n{all}"
    );
    assert!(
        frames.iter().any(|frame| {
            let flat = flat_text(std::slice::from_ref(frame));
            flat.contains("2 spawns \u{b7} 2 running \u{b7} 1 transitions")
                && flat.contains("\u{21b3} nightly-done \u{b7} library session \u{b7} done")
        }),
        "one factory-page frame carries the refreshed counter and the finished row:\n{all}"
    );
    assert!(
        !all.contains("unknown factory activity action"),
        "the refusal never paints as the page's state:\n{all}"
    );
    assert!(
        requests
            .iter()
            .filter(|request| request.starts_with("factory_activity:overview"))
            .count()
            >= 2,
        "the cadence re-asked the overview lane after the first refusal: {requests:?}"
    );
}

const FOLD_WARNING: &str = "the held reply's fold marker";

#[test]
fn a_first_open_paints_the_scoped_graph_rows_while_the_overview_is_held() {
    let steps = vec![
        HeadlessStep::WaitRender {
            needle: "\u{2699} 1 machine".to_string(),
            timeout_ms: 15_000,
        },
        HeadlessStep::Submit("/factory".to_string()),
        HeadlessStep::WaitRender {
            needle: "\u{21b3} nightly-pr".to_string(),
            timeout_ms: 15_000,
        },
    ];
    let (frames, _requests) = run_plan_overview_full(MockPlan {
        server_capabilities: vec!["factory_activity".to_string()],
        overview_first: json!({"runs": [], "warnings": [FOLD_WARNING]}),
        overview_later: json!({"runs": [], "warnings": [FOLD_WARNING]}),
        overview_delay_first_ms: 3_000,
        graph_first: scoped_graph_reply(),
        graph_later: scoped_graph_reply(),
        steps,
        ..MockPlan::default()
    });
    assert!(!frames.is_empty(), "frames were captured");
    let seeded_era: Vec<String> = frames
        .iter()
        .map(|frame| flat_text(std::slice::from_ref(frame)))
        .filter(|flat| flat.contains("\u{21b3} nightly-pr"))
        .collect();
    assert!(
        !seeded_era.is_empty(),
        "the seeded row paints while the overview is held:\n{}",
        seeded_era.join("\n")
    );
    assert!(
        seeded_era.iter().any(|flat| !flat.contains(FOLD_WARNING)),
        "one frame carries the seeded row before any overview fold stamped its warning:\n{}",
        seeded_era.join("\n")
    );
}

#[test]
fn the_docks_machines_item_shows_one_number_the_running_count() {
    let steps = vec![
        HeadlessStep::WaitRender {
            needle: "\u{2699} 1 machine".to_string(),
            timeout_ms: 15_000,
        },
        HeadlessStep::WaitGone {
            needle: "\u{25d0} 1 paused".to_string(),
            timeout_ms: 5_000,
        },
        HeadlessStep::Key(alt_a()),
        HeadlessStep::WaitRender {
            needle: "1 machine  \u{b7}  doc-sweep paused  \u{b7}  nightly-pr running".to_string(),
            timeout_ms: 10_000,
        },
        HeadlessStep::WaitGone {
            needle: "machines \u{b7}".to_string(),
            timeout_ms: 5_000,
        },
        HeadlessStep::Key(escape()),
        // The expanded breakdown's run item leaves with the collapse, so the
        // submit goes to the editor.
        HeadlessStep::WaitGone {
            needle: "doc-sweep paused".to_string(),
            timeout_ms: 5_000,
        },
        HeadlessStep::Submit("/factory".to_string()),
        HeadlessStep::WaitRender {
            needle: "doc-sweep \u{b7} library session \u{b7} paused".to_string(),
            timeout_ms: 15_000,
        },
        HeadlessStep::WaitRender {
            needle: "lint \u{b7} library session \u{b7} running".to_string(),
            timeout_ms: 15_000,
        },
        HeadlessStep::Key(escape()),
        HeadlessStep::WaitRender {
            needle: "\u{2699} 2 machines".to_string(),
            timeout_ms: 15_000,
        },
    ];
    let (frames, _requests) = run_plan_overview_full(MockPlan {
        server_capabilities: vec!["factory_activity".to_string()],
        overview_first: two_run_overview_reply(),
        overview_later: two_run_overview_reply(),
        graph_first: scoped_graph_with_specs_and_a_paused_run(),
        graph_later: scoped_graph_with_specs_and_two_running(),
        steps,
        ..MockPlan::default()
    });
    assert!(!frames.is_empty(), "frames were captured");
    let all = flat_text(&frames);
    assert!(
        all.contains("doc-sweep \u{b7} library session \u{b7} paused"),
        "the paused run's state paints on the page:\n{all}"
    );
    assert!(
        all.contains("\u{2699} 1 machine") && all.contains("\u{2699} 2 machines"),
        "the bar's one number pluralizes across its frames:\n{all}"
    );
    assert!(
        !all.contains("2 machines \u{b7}"),
        "the stored specs never number the bar:\n{all}"
    );
    assert!(
        !all.contains("\u{2699} 1 machines"),
        "the singular run never reads the plural:\n{all}"
    );
    assert!(
        all.contains("1 machine \u{b7} doc-sweep paused \u{b7} nightly-pr running"),
        "the expanded breakdown item is the same one number, then the state-labeled run items:\n{all}"
    );
    assert!(
        !all.contains("\u{25d0} 1 paused"),
        "the paused run never clusters on the bar:\n{all}"
    );
}

#[test]
fn a_reopen_mounts_the_cached_overview_rows_saved() {
    let steps = vec![
        HeadlessStep::Submit("/factory".to_string()),
        HeadlessStep::WaitRender {
            needle: "builder [repo]".to_string(),
            timeout_ms: 15_000,
        },
        HeadlessStep::WaitRender {
            needle: "\u{21b3} nightly-pr".to_string(),
            timeout_ms: 15_000,
        },
        HeadlessStep::Key(escape()),
        HeadlessStep::Submit("/factory".to_string()),
        HeadlessStep::WaitRender {
            needle: "running \u{b7} saved".to_string(),
            timeout_ms: 15_000,
        },
    ];
    let (frames, _requests) = run_plan_overview_full(MockPlan {
        server_capabilities: vec!["factory_activity".to_string()],
        overview_first: owned_overview_reply(),
        overview_later: json!({"no runs list": true}),
        graph_first: scoped_graph_reply(),
        graph_later: scoped_graph_reply(),
        steps,
        ..MockPlan::default()
    });
    assert!(!frames.is_empty(), "frames were captured");
    let all = flat_text(&frames);
    assert!(
        all.contains("running \u{b7} saved"),
        "the reopened page paints its mounted rows saved:\n{all}"
    );
}

#[test]
fn the_mount_seed_keeps_the_scoped_graphs_finished_runs() {
    let scoped_with_done_run = || {
        let mut reply = scoped_graph_reply();
        reply["runs"].as_array_mut().expect("runs").push(json!({
            "runId": "run-done", "specId": "pr-manager", "name": "nightly-done",
            "state": "done", "elapsedMs": 100,
            "machine": {"states": [ { "id": "entry", "entry": true } ], "transitions": []},
            "nodes": [], "usage": {"running": 0},
        }));
        reply
    };
    let steps = vec![
        HeadlessStep::WaitRender {
            needle: "\u{2699} 1 machine".to_string(),
            timeout_ms: 15_000,
        },
        HeadlessStep::Submit("/factory".to_string()),
        HeadlessStep::WaitRender {
            needle: "\u{21b3} nightly-pr".to_string(),
            timeout_ms: 15_000,
        },
        HeadlessStep::WaitRender {
            needle: "\u{21b3} nightly-done \u{b7} library session".to_string(),
            timeout_ms: 15_000,
        },
        HeadlessStep::WaitRender {
            needle: "machines \u{b7} 3".to_string(),
            timeout_ms: 15_000,
        },
        HeadlessStep::Key(down()),
        HeadlessStep::WaitRender {
            needle: "\u{25b8} \u{21b3} nightly-done".to_string(),
            timeout_ms: 15_000,
        },
        HeadlessStep::Key(enter()),
        HeadlessStep::WaitRender {
            needle: "\u{25b8} run: nightly-done".to_string(),
            timeout_ms: 15_000,
        },
    ];
    let (frames, _requests) = run_plan_overview_full(MockPlan {
        server_capabilities: vec!["factory_activity".to_string()],
        overview_first: json!({"runs": [], "warnings": []}),
        overview_later: json!({"runs": [], "warnings": []}),
        overview_delay_first_ms: 3_000,
        graph_first: scoped_with_done_run(),
        graph_later: scoped_with_done_run(),
        steps,
        ..MockPlan::default()
    });
    assert!(!frames.is_empty(), "frames were captured");
    let all = flat_text(&frames);
    assert!(
        all.contains("\u{21b3} nightly-pr"),
        "the seeded live row paints while the overview is held:\n{all}"
    );
    assert!(
        all.contains("\u{21b3} nightly-done"),
        "the scoped graph's finished run seeds the page:\n{all}"
    );
    // The retained row carries the session's own name — the label the
    // overview gives this session's live rows, never the raw durable id
    // the unnamed fallback paints. The final assert pins it: a timed
    // WaitRender needle alone skips softly and pins nothing.
    assert!(
        all.contains("\u{21b3} nightly-done \u{b7} library session"),
        "the retained finished row carries the session's own name:\n{all}"
    );
    // The run page's SELECTED header names the finished run itself —
    // the page lists every run in the scoped cache, so the marker alone
    // proves the retained row's Enter opened ITS page, not any run
    // page.
    assert!(
        all.contains("\u{25b8} run: nightly-done"),
        "Enter on the retained finished row opens its run page, selected:\n{all}"
    );
    // The counts never gain the terminal row: the dock's factory count
    // stays one, and the mount-era title — painted with BOTH rows
    // seeded — counts one live run, never two.
    assert!(
        all.contains("\u{2699} 1 machine"),
        "the dock count stays live-only:\n{all}"
    );
    // The title reads `machines · 1 live run` before the machine list lands
    // and `machines · 3 · 1 live run` after; either frame may be the first.
    assert!(
        all.contains(" 1 live run"),
        "the mounted title counts the seeded rows live-only:\n{all}"
    );
    assert!(
        !all.contains("2 live"),
        "the finished row never inflates a live count:\n{all}"
    );
}

#[test]
fn a_warm_reopen_keeps_the_saved_rows_and_gains_the_scoped_graphs_finished_run() {
    let scoped_with_done_run = || {
        let mut reply = scoped_graph_reply();
        reply["runs"].as_array_mut().expect("runs").push(json!({
            "runId": "run-done", "specId": "pr-manager", "name": "nightly-done",
            "state": "done", "elapsedMs": 100,
            "machine": {"states": [], "transitions": []},
            "nodes": [], "usage": {"running": 0},
        }));
        reply
    };
    let steps = vec![
        HeadlessStep::WaitRender {
            needle: "\u{2699} 1 machine".to_string(),
            timeout_ms: 15_000,
        },
        HeadlessStep::Submit("/factory".to_string()),
        HeadlessStep::WaitRender {
            needle: "7 transitions".to_string(),
            timeout_ms: 15_000,
        },
        HeadlessStep::WaitRender {
            needle: "machines \u{b7} 3".to_string(),
            timeout_ms: 15_000,
        },
        HeadlessStep::Key(escape()),
        HeadlessStep::WaitGone {
            needle: "machines \u{b7} 3".to_string(),
            timeout_ms: 15_000,
        },
        HeadlessStep::Submit("/factory".to_string()),
        HeadlessStep::WaitRender {
            needle: "running \u{b7} saved".to_string(),
            timeout_ms: 15_000,
        },
    ];
    let (frames, _requests) = run_plan_overview_full(MockPlan {
        server_capabilities: vec!["factory_activity".to_string()],
        overview_first: {
            let mut reply = owned_overview_reply();
            reply["runs"][0]["usage"]["transitionsFired"] = json!(7);
            reply
        },
        overview_later: owned_overview_reply(),
        overview_delay_first_ms: 500,
        overview_delay_later_ms: 2_500,
        graph_first: scoped_with_done_run(),
        graph_later: scoped_with_done_run(),
        steps,
        ..MockPlan::default()
    });
    assert!(!frames.is_empty(), "frames were captured");
    let saved_era: Vec<String> = frames
        .iter()
        .map(|frame| flat_text(std::slice::from_ref(frame)))
        .filter(|flat| flat.contains("running \u{b7} saved"))
        .collect();
    assert!(
        !saved_era.is_empty(),
        "the reopen mounts its cached rows saved:\n{}",
        saved_era.join("\n")
    );
    assert!(
        saved_era
            .iter()
            .any(|flat| flat.contains("\u{21b3} nightly-done")),
        "one saved-era frame carries the scoped graph's finished row beside the saved warm row:\n{}",
        saved_era.join("\n")
    );
}

#[test]
fn the_retained_row_scrubs_the_session_names_control_bytes() {
    let scoped_with_done_run = || {
        let mut reply = scoped_graph_reply();
        reply["runs"].as_array_mut().expect("runs").push(json!({
            "runId": "run-done", "specId": "pr-manager", "name": "nightly-done",
            "state": "done", "elapsedMs": 100,
            "machine": {"states": [], "transitions": []},
            "nodes": [], "usage": {"running": 0},
        }));
        reply
    };
    let hostile = concat!(
        "before",
        "\u{1b}]8;;https://example.test/retained\u{1b}\\",
        "owner",
        "\u{1b}]8;;\u{1b}\\",
        "after"
    );
    let (frames, _requests) = run_plan_overview_full(MockPlan {
        server_capabilities: vec!["factory_activity".to_string()],
        overview_first: json!({"runs": [], "warnings": []}),
        overview_later: json!({"runs": [], "warnings": []}),
        graph_first: scoped_with_done_run(),
        graph_later: scoped_with_done_run(),
        session_name: Some(hostile.to_string()),
        steps: vec![
            HeadlessStep::WaitRender {
                needle: "\u{2699} 1 machine".to_string(),
                timeout_ms: 15_000,
            },
            HeadlessStep::Submit("/factory".to_string()),
            HeadlessStep::WaitRender {
                needle: "\u{21b3} nightly-done".to_string(),
                timeout_ms: 15_000,
            },
            HeadlessStep::WaitRender {
                needle: "machines \u{b7} 3".to_string(),
                timeout_ms: 15_000,
            },
        ],
        ..MockPlan::default()
    });
    let all = flat_text(&frames);
    let row = frames
        .iter()
        .flat_map(|frame| frame.lines())
        .find(|line| line.contains("\u{21b3} nightly-done"))
        .expect("the retained row paints");
    assert!(
        row.contains("]8;;https://example.test/retained"),
        "the scrubbed session name's printable residue rides the retained row:\n{all}"
    );
    assert!(
        !row.contains("beforeownerafter"),
        "a raw OSC 8 pair in the session name must never reach the retained row:\n{all}"
    );
}

#[test]
fn an_unnamed_owner_row_scrubs_the_ids_control_bytes() {
    let hostile_id = concat!(
        "before",
        "\u{1b}[31m",
        "\u{1b}]8;;example.test\u{7}",
        "linked",
        "\u{1b}]8;;\u{7}",
        "after"
    );
    let unnamed_owner_row = || {
        json!({
            "runs": [{
                "runId": "run-id", "specId": "pr-manager", "name": "unnamed-owner-run",
                "state": "running", "elapsedMs": 100,
                "machine": {"states": [], "transitions": []},
                "nodes": [], "usage": {"running": 0},
                "ownerId": hostile_id, "saved": false, "armed": null,
            }],
            "warnings": [],
        })
    };
    let (frames, _requests) = run_plan_overview_full(MockPlan {
        server_capabilities: vec!["factory_activity".to_string()],
        overview_first: unnamed_owner_row(),
        overview_later: unnamed_owner_row(),
        steps: vec![
            HeadlessStep::Submit("/factory".to_string()),
            HeadlessStep::WaitRender {
                needle: "\u{21b3} unnamed-owner-run".to_string(),
                timeout_ms: 15_000,
            },
            HeadlessStep::WaitRender {
                needle: "machines \u{b7} 3".to_string(),
                timeout_ms: 15_000,
            },
        ],
        ..MockPlan::default()
    });
    assert!(!frames.is_empty(), "frames were captured");
    let all = flat_text(&frames);
    let row = frames
        .iter()
        .flat_map(|frame| frame.lines())
        .find(|line| line.contains("\u{21b3} unnamed-owner-run"))
        .expect("the unnamed owner's row paints");
    assert!(
        !row.contains('\u{1b}') && !row.contains('\u{7}'),
        "the unnamed owner's id must scrub its control bytes before the row paints:\n{all}"
    );
    assert!(
        row.contains("]8;;example.test"),
        "the scrubbed fallback's OSC residue rides the row's owner label:\n{all}"
    );
    assert!(
        row.contains("[31m"),
        "the scrubbed fallback's SGR residue rides the row's owner label:\n{all}"
    );
}

#[test]
fn an_active_only_overview_fold_retains_the_scoped_graphs_finished_run() {
    let scoped_run = |state: &str, transitions: u64| {
        json!({"runs": [{
            "runId": "run-1", "specId": "pr-manager", "name": "nightly-pr",
            "state": state, "elapsedMs": 100,
            "machine": {"states": [], "transitions": []},
            "nodes": [], "usage": {"transitionsFired": transitions},
        }]})
    };
    let steps = vec![
        HeadlessStep::WaitRender {
            needle: "\u{2699} 1 machine".to_string(),
            timeout_ms: 15_000,
        },
        HeadlessStep::Submit("/factory".to_string()),
        HeadlessStep::WaitRender {
            needle: "\u{21b3} nightly-pr".to_string(),
            timeout_ms: 15_000,
        },
        HeadlessStep::WaitRender {
            needle: "builder [repo]".to_string(),
            timeout_ms: 15_000,
        },
        HeadlessStep::Key(down()),
        HeadlessStep::WaitRender {
            needle: "\u{25b8} \u{21b3} nightly-pr".to_string(),
            timeout_ms: 15_000,
        },
        HeadlessStep::WaitRender {
            needle: "\u{25b8} \u{21b3} nightly-pr \u{b7} library session \u{b7} done".to_string(),
            timeout_ms: 15_000,
        },
    ];
    let (frames, requests) = run_plan_overview_full(MockPlan {
        server_capabilities: vec!["factory_activity".to_string()],
        overview_first: owned_overview_reply(),
        overview_later: json!({"runs": [], "warnings": []}),
        graph_first: scoped_run("running", 0),
        graph_later: scoped_run("done", 2),
        steps,
        ..MockPlan::default()
    });
    assert!(!frames.is_empty(), "frames were captured");
    let all = flat_text(&frames);
    let row = frames
        .iter()
        .flat_map(|frame| frame.lines())
        .find(|line| {
            line.contains("\u{25b8} \u{21b3} nightly-pr")
                && line.contains("\u{b7} done \u{b7}")
                && line.contains("2 transitions")
        })
        .unwrap_or_else(|| {
            panic!("the finishing run stays on the factory row, done and refreshed, under the cursor:\n{all}")
        });
    assert!(
        row.contains("\u{b7} library session \u{b7}"),
        "the retained row carries the session's own owner label:\n{all}"
    );
    assert!(
        requests
            .iter()
            .filter(|request| request.starts_with("factory_activity:overview"))
            .count()
            >= 2,
        "the cadence really asked the overview lane twice: {requests:?}"
    );
}

#[test]
fn enter_on_an_owned_saved_row_reports_the_state_not_a_dead_end() {
    let owned_saved_row = || {
        json!({"runs": [{
            "runId": "run-9", "specId": "pr-manager", "name": "nightly-hold",
            "state": "paused", "elapsedMs": 90_000,
            "machine": {"states": [], "transitions": [], "order": []},
            "nodes": [],
            "usage": {"running": 0},
            "ownerId": "sess-1", "ownerName": "library session", "saved": true,
        }], "warnings": []})
    };
    let steps = vec![
        HeadlessStep::Submit("/factory".to_string()),
        HeadlessStep::WaitRender {
            needle: "builder [repo]".to_string(),
            timeout_ms: 15_000,
        },
        HeadlessStep::WaitRender {
            needle: "\u{21b3} nightly-hold".to_string(),
            timeout_ms: 15_000,
        },
        HeadlessStep::WaitRender {
            needle: "▸ ◈ pr-manager".to_string(),
            timeout_ms: 15_000,
        },
        HeadlessStep::Key(down()),
        HeadlessStep::Key(enter()),
        HeadlessStep::WaitRender {
            needle: "resumes only through an explicit resume".to_string(),
            timeout_ms: 15_000,
        },
    ];
    let (frames, _requests) = run_plan_overview(
        vec!["factory_activity".to_string()],
        owned_saved_row(),
        owned_saved_row(),
        steps,
    );
    assert!(!frames.is_empty(), "frames were captured");
    let all = flat_text(&frames);
    assert!(
        all.contains("no live read backs it"),
        "the saved-row report paints:\n{all}"
    );
    assert!(
        all.contains("explicit resume"),
        "the saved-row report names the resume action:\n{all}"
    );
    assert!(
        !all.contains("run: nightly-hold"),
        "an owned saved row never opens the local run page:\n{all}"
    );
}

#[test]
fn enter_on_an_owned_unarmed_row_reports_the_re_arm() {
    let unarmed_row = || {
        json!({"runs": [{
            "runId": "run-10", "specId": "pr-manager", "name": "nightly-hold",
            "state": "paused", "elapsedMs": 90_000,
            "machine": {"states": [], "transitions": [], "order": []},
            "nodes": [],
            "usage": {"running": 0},
            "ownerId": "sess-1", "ownerName": "library session", "saved": true,
            "armed": false,
        }], "warnings": []})
    };
    let steps = vec![
        HeadlessStep::Submit("/factory".to_string()),
        HeadlessStep::WaitRender {
            needle: "builder [repo]".to_string(),
            timeout_ms: 15_000,
        },
        HeadlessStep::WaitRender {
            needle: "\u{21b3} nightly-hold".to_string(),
            timeout_ms: 15_000,
        },
        HeadlessStep::WaitRender {
            needle: "▸ ◈ pr-manager".to_string(),
            timeout_ms: 15_000,
        },
        HeadlessStep::Key(down()),
        HeadlessStep::Key(enter()),
        HeadlessStep::WaitRender {
            needle: "waiting for its kernel to re-arm it".to_string(),
            timeout_ms: 15_000,
        },
    ];
    let (frames, _requests) = run_plan_overview(
        vec!["factory_activity".to_string()],
        unarmed_row(),
        unarmed_row(),
        steps,
    );
    assert!(!frames.is_empty(), "frames were captured");
    let all = flat_text(&frames);
    assert!(
        all.contains("waiting for its kernel to re-arm it"),
        "the unarmed row's report names the pending re-arm:\n{all}"
    );
    assert!(
        !all.contains("no live read backs it"),
        "a listed run is not misreported as unread:\n{all}"
    );
    assert!(
        !all.contains("run: nightly-hold"),
        "an unarmed row never opens the local run page:\n{all}"
    );
}

/// The opt-in contract's off surface: a daemon whose hello advertises no
/// `factory_activity` lane mounts no factory group (the focused dock's walk
/// visits every group), and a bare `/factory` answers the gate status
/// instead of opening a page.
#[test]
fn an_unadvertised_lane_mounts_no_factory_group_or_page() {
    let steps = vec![
        HeadlessStep::Key(alt_a()),
        HeadlessStep::Key(down()),
        HeadlessStep::Key(down()),
        HeadlessStep::Key(down()),
        HeadlessStep::Key(escape()),
        HeadlessStep::Submit("/factory".to_string()),
        HeadlessStep::WaitRender {
            needle: "/factory is not available in this client yet".to_string(),
            timeout_ms: 15_000,
        },
    ];
    let frames = run_plan(Vec::new(), steps);
    let last = flat_text(&frames[frames.len() - 1..]);
    assert!(
        last.contains("/factory is not available in this client yet"),
        "a bare /factory without the lane answers the gate status:\n{last}"
    );
    let joined = frames.join("\n");
    assert!(
        !joined.contains('\u{2699}'),
        "no factory group renders while the lane is unadvertised:\n{joined}"
    );
    assert!(
        !joined.contains("machines \u{b7}") && !joined.contains("factory \u{b7}"),
        "no factory page opens:\n{joined}"
    );
}
