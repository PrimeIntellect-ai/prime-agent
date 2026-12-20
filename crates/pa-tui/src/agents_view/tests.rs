//! The `agents_view` test harness and family index: the shared fixtures every scenario family
//! drives live here; the tests themselves sit in the family children under `tests/`. Add a new
//! family by declaring the module below and moving its fixtures here only when another family
//! drives them too.

use super::*;

mod activity_lines;
mod child_states;
mod click_surface;
mod cost_aggregates;
mod delete_stop;
mod detail_mode;
mod drill_down;
mod edge_jumps;
mod empty_sessions;
mod entry_anchor;
mod factory_markers;
mod heartbeat_badge;
mod hints_render;
mod hover_band;
mod key_bindings;
mod notices;
mod origin_return;
mod progress_note;
mod render_pulse;
mod reply;
mod running_lines;
mod saved_catalog;
mod saved_pages;
mod search_selection;
mod selection_churn;
mod shell_enter;

/// One idle row under test plus a holder row that keeps the selection, with the given title
/// and one model id. The cost/age stay fixed so the expected rows are exact.
fn mode_with_row(title: &str, model: &str) -> (AgentsViewMode, usize) {
    let mut mode = AgentsViewMode::new(AgentsViewOptions {
        socket_path: PathBuf::from("/tmp/agents-view-test.sock"),
        cwd: PathBuf::from("/tmp"),
        session_dir: None,
        theme: "prime".to_string(),
        theme_context: crate::theme::ThemeLoadContext::default(),
        theme_resolution: None,
        version: "0.0.0".to_string(),
        anchor_session_id: None,
        origin_active_session_id: None,
        scope: None,
        query: None,
        expanded_ancestors: Vec::new(),
        selected_row_identity: None,
        selected_key: None,
        status_message: None,
        keybindings: crate::keybindings::KeybindingsManager::new(),
        show_hardware_cursor: false,
        incident_notice_state: None,
        client_settings: None,
        create_config: serde_json::json!({}),
    });
    let row = |title: &str| AgentsViewRow {
        section: Section::Idle,
        identity: title.to_string(),
        summary: serde_json::json!({ "sessionName": title }),
        title: title.to_string(),
        model: model.to_string(),
        cost: 0.0,
        age: "1s".to_string(),
        depth: 0,
        descendant_count: 0,
        running_subagent_count: 0,
        expanded: false,
        parent_identity: None,
        kind: RowKind::Agent,
        has_spawn_code: false,
        tokens: None,
        context_tokens: None,
        context_window: None,
    };
    mode.rows = vec![row("holder"), row(title)];
    (mode, 1)
}

fn flat(line: &Line) -> String {
    line.iter().map(|s| s.content.as_str()).collect()
}

/// One SGR left report: a press, a press with the motion bit (a drag), or a release.
fn mouse_report(row: usize, press: bool, motion: bool) -> crate::mouse::MouseEvent {
    crate::mouse::MouseEvent {
        button: crate::mouse::BUTTON_LEFT,
        x: 3,
        y: (row + 1) as u16,
        press,
        motion,
        shift: false,
        alt: false,
        ctrl: false,
    }
}

fn roster_entry(agent: &str, status: &str, summary: &serde_json::Value) -> serde_json::Value {
    serde_json::json!({ "agentId": agent, "status": status, "summary": summary })
}

fn parent_summary(id: &str) -> serde_json::Value {
    serde_json::json!({
        "sessionId": id,
        "lifecycle": "live",
        "activeSessionId": format!("{id}-live"),
        "sessionFile": format!("/x/{id}.jsonl"),
        "runtimeKind": "top-level",
        "sessionName": format!("{id} name"),
        "messageCount": 2,
        "rlmDepth": 0,
    })
}

/// One saved-catalog row: the path identity, the durable id, and the display fields the
/// filters read.
fn saved_catalog_row(path: &str, id: &str, name: &str) -> serde_json::Value {
    serde_json::json!({
        "path": path,
        "id": id,
        "cwd": "/tmp",
        "rlmDepth": 0,
        "created": "2024-01-01T00:00:00.000Z",
        "modified": "2024-01-01T00:00:00.000Z",
        "messageCount": 3,
        "name": name,
    })
}

fn child_summary(id: &str, parent: &str, name: &str) -> serde_json::Value {
    serde_json::json!({
        "sessionId": id,
        "lifecycle": "live",
        "activeSessionId": format!("{id}-live"),
        "sessionFile": format!("/x/{id}.jsonl"),
        "runtimeKind": "subagent",
        "rlmChildId": format!("child-{id}"),
        "parentActiveSessionId": format!("{parent}-live"),
        "parentSessionId": parent,
        "parentSessionPath": format!("/x/{parent}.jsonl"),
        "sessionName": name,
        "messageCount": 1,
        "rlmDepth": 1,
    })
}

/// A mode over a live parent/child roster, no scope, fresh selection.
fn mode_with_parent_and_child() -> AgentsViewMode {
    let mut mode = AgentsViewMode::new(AgentsViewOptions {
        socket_path: PathBuf::from("/tmp/agents-view-test.sock"),
        cwd: PathBuf::from("/tmp"),
        session_dir: None,
        theme: "prime".to_string(),
        theme_context: crate::theme::ThemeLoadContext::default(),
        theme_resolution: None,
        version: "0.0.0".to_string(),
        anchor_session_id: None,
        origin_active_session_id: None,
        scope: None,
        query: None,
        expanded_ancestors: Vec::new(),
        selected_row_identity: None,
        selected_key: None,
        status_message: None,
        keybindings: crate::keybindings::KeybindingsManager::new(),
        show_hardware_cursor: false,
        incident_notice_state: None,
        client_settings: None,
        create_config: serde_json::json!({}),
    });
    mode.roster = vec![
        roster_entry("p", "idle", &parent_summary("p")),
        roster_entry("c", "running", &child_summary("c", "p", "worker one")),
    ];
    mode.rebuild_rows();
    mode
}

/// A fresh-open view anchored on the given session (the agents-back handoff state: no carried
/// selection, the session just left).
fn mode_with_anchor(anchor: Option<&str>, roster: Vec<serde_json::Value>) -> AgentsViewMode {
    let mut mode = AgentsViewMode::new(AgentsViewOptions {
        socket_path: PathBuf::from("/tmp/agents-view-test.sock"),
        cwd: PathBuf::from("/tmp"),
        session_dir: None,
        theme: "prime".to_string(),
        theme_context: crate::theme::ThemeLoadContext::default(),
        theme_resolution: None,
        version: "0.0.0".to_string(),
        anchor_session_id: anchor.map(str::to_string),
        origin_active_session_id: None,
        scope: None,
        query: None,
        expanded_ancestors: Vec::new(),
        selected_row_identity: None,
        selected_key: None,
        status_message: None,
        keybindings: crate::keybindings::KeybindingsManager::new(),
        show_hardware_cursor: false,
        incident_notice_state: None,
        client_settings: None,
        create_config: serde_json::json!({}),
    });
    mode.roster = roster;
    mode.rebuild_rows();
    mode
}

fn mode_with_origin(origin: Option<&str>, roster: Vec<serde_json::Value>) -> AgentsViewMode {
    let mut mode = AgentsViewMode::new(AgentsViewOptions {
        socket_path: PathBuf::from("/tmp/agents-view-test.sock"),
        cwd: PathBuf::from("/tmp"),
        session_dir: None,
        theme: "prime".to_string(),
        theme_context: crate::theme::ThemeLoadContext::default(),
        theme_resolution: None,
        version: "0.0.0".to_string(),
        anchor_session_id: None,
        origin_active_session_id: origin.map(str::to_string),
        scope: None,
        query: None,
        expanded_ancestors: Vec::new(),
        selected_row_identity: None,
        selected_key: None,
        status_message: None,
        keybindings: crate::keybindings::KeybindingsManager::new(),
        show_hardware_cursor: false,
        incident_notice_state: None,
        client_settings: None,
        create_config: serde_json::json!({}),
    });
    mode.roster = roster;
    mode.rebuild_rows();
    mode
}

/// A scoped view over the given roster (the family's shared fixture: the
/// scope shape the subagents summary line's open action carries; the
/// anchor names the session the agents-back handoff waits on).
fn scoped_mode(anchor: Option<&str>, roster: Vec<serde_json::Value>) -> AgentsViewMode {
    let mut mode = AgentsViewMode::new(AgentsViewOptions {
        socket_path: PathBuf::from("/tmp/agents-view-test.sock"),
        cwd: PathBuf::from("/tmp"),
        session_dir: None,
        theme: "prime".to_string(),
        theme_context: crate::theme::ThemeLoadContext::default(),
        theme_resolution: None,
        version: "0.0.0".to_string(),
        anchor_session_id: anchor.map(str::to_string),
        origin_active_session_id: None,
        scope: Some(AgentsViewScope {
            session_id: Some("p".to_string()),
            active_session_id: Some("p-live".to_string()),
            session_name: Some("p name".to_string()),
        }),
        query: None,
        expanded_ancestors: Vec::new(),
        selected_row_identity: None,
        selected_key: None,
        status_message: None,
        keybindings: crate::keybindings::KeybindingsManager::new(),
        show_hardware_cursor: false,
        incident_notice_state: None,
        client_settings: None,
        create_config: serde_json::json!({}),
    });
    mode.roster = roster;
    mode.rebuild_rows();
    mode
}

/// A mode over the same live parent/child roster whose user bindings
/// replace keys (TS `keybindings.json` parity, the #184 binding-test
/// pattern: an override fires, the default goes inert).
fn mode_with_user_bindings(bindings: &[(&str, &str)]) -> AgentsViewMode {
    let mut cfg = crate::keybindings::KeybindingsConfig::new();
    for (id, key) in bindings {
        cfg.insert(id.to_string(), vec![key.to_string()]);
    }
    let mut mode = AgentsViewMode::new(AgentsViewOptions {
        socket_path: PathBuf::from("/tmp/agents-view-test.sock"),
        cwd: PathBuf::from("/tmp"),
        session_dir: None,
        theme: "prime".to_string(),
        theme_context: crate::theme::ThemeLoadContext::default(),
        theme_resolution: None,
        version: "0.0.0".to_string(),
        anchor_session_id: None,
        origin_active_session_id: None,
        scope: None,
        query: None,
        expanded_ancestors: Vec::new(),
        selected_row_identity: None,
        selected_key: None,
        status_message: None,
        keybindings: crate::keybindings::KeybindingsManager::with_user_bindings(cfg),
        show_hardware_cursor: false,
        incident_notice_state: None,
        client_settings: None,
        create_config: serde_json::json!({}),
    });
    mode.roster = vec![
        roster_entry("p", "idle", &parent_summary("p")),
        roster_entry("c", "running", &child_summary("c", "p", "worker one")),
    ];
    mode.rebuild_rows();
    mode
}

fn fresh_mode(roster: Vec<serde_json::Value>) -> AgentsViewMode {
    let mut mode = AgentsViewMode::new(AgentsViewOptions {
        socket_path: PathBuf::from("/tmp/agents-view-test.sock"),
        cwd: PathBuf::from("/tmp"),
        session_dir: None,
        theme: "prime".to_string(),
        theme_context: crate::theme::ThemeLoadContext::default(),
        theme_resolution: None,
        version: "0.0.0".to_string(),
        anchor_session_id: None,
        origin_active_session_id: None,
        scope: None,
        query: None,
        expanded_ancestors: Vec::new(),
        selected_row_identity: None,
        selected_key: None,
        status_message: None,
        keybindings: crate::keybindings::KeybindingsManager::new(),
        show_hardware_cursor: false,
        incident_notice_state: None,
        client_settings: None,
        create_config: serde_json::json!({}),
    });
    mode.roster = roster;
    mode.rebuild_rows();
    mode
}

#[test]
fn agents_view_loads_custom_theme_from_theme_context() {
    let dir = tempfile::tempdir().expect("tempdir");
    let theme_file = dir.path().join("custom-agents.json");
    let mut doc: serde_json::Value =
        serde_json::from_str(pa_types::themes::builtin_theme_json("light").unwrap()).unwrap();
    doc["name"] = serde_json::json!("custom-agents");
    doc["colors"]["accent"] = serde_json::json!("#224466");
    std::fs::write(&theme_file, doc.to_string()).expect("write theme");

    let expected =
        crate::theme::load_theme_from_path(&theme_file, crate::theme::detect_color_mode())
            .expect("load expected custom theme");
    let prime = crate::app::load_theme("prime");
    assert_ne!(
        expected.fg_style(crate::theme::ThemeColor::Accent).fg,
        prime.fg_style(crate::theme::ThemeColor::Accent).fg
    );
    let mode = AgentsViewMode::new(AgentsViewOptions {
        socket_path: PathBuf::from("/tmp/agents-view-test.sock"),
        cwd: PathBuf::from("/tmp"),
        session_dir: None,
        theme: "custom-agents".to_string(),
        theme_context: crate::theme::ThemeLoadContext::from_paths(vec![theme_file]),
        theme_resolution: None,
        version: "0.0.0".to_string(),
        anchor_session_id: None,
        origin_active_session_id: None,
        scope: None,
        query: None,
        expanded_ancestors: Vec::new(),
        selected_row_identity: None,
        selected_key: None,
        status_message: None,
        keybindings: crate::keybindings::KeybindingsManager::new(),
        show_hardware_cursor: false,
        incident_notice_state: None,
        client_settings: None,
        create_config: serde_json::json!({}),
    });
    assert_eq!(
        mode.theme.fg_style(crate::theme::ThemeColor::Accent).fg,
        expected.fg_style(crate::theme::ThemeColor::Accent).fg
    );
}

#[test]
fn agents_view_surfaces_warning_for_unknown_theme_without_clobbering_status() {
    let base_options = || AgentsViewOptions {
        socket_path: PathBuf::from("/tmp/agents-view-test.sock"),
        cwd: PathBuf::from("/tmp"),
        session_dir: None,
        theme: "no-such-theme".to_string(),
        theme_context: crate::theme::ThemeLoadContext::default(),
        theme_resolution: None,
        version: "0.0.0".to_string(),
        anchor_session_id: None,
        origin_active_session_id: None,
        scope: None,
        query: None,
        expanded_ancestors: Vec::new(),
        selected_row_identity: None,
        selected_key: None,
        status_message: None,
        keybindings: crate::keybindings::KeybindingsManager::new(),
        show_hardware_cursor: false,
        incident_notice_state: None,
        client_settings: None,
        create_config: serde_json::json!({}),
    };

    let mode = AgentsViewMode::new(base_options());
    let status = mode
        .status
        .as_ref()
        .expect("unknown theme surfaces a warning status");
    assert!(
        status.text().contains("no-such-theme"),
        "unexpected warning text: {}",
        status.text()
    );
    assert_eq!(status.tone(), StatusTone::Warning);

    let mut with_explicit = base_options();
    with_explicit.status_message = Some("explicit status".to_string());
    let mode = AgentsViewMode::new(with_explicit);
    assert_eq!(mode.status_text(), Some("explicit status"));
}
