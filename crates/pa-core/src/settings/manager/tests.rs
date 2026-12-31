use super::*;
use crate::settings::types::{MarkdownSettings, DEFAULT_PYTHON_CELL_TIMEOUT_MS};

#[test]
#[cfg(unix)]
fn project_settings_cannot_copy_a_linked_auth_document() {
    let root = tempfile::tempdir().unwrap();
    let project = root.path().join("project");
    let agent_dir = root.path().join("global");
    let project_settings = project.join(".prime/agent/settings.json");
    let auth = agent_dir.join("auth.json");
    std::fs::create_dir_all(project_settings.parent().unwrap()).unwrap();
    std::fs::create_dir_all(&agent_dir).unwrap();
    let secret = r#"{"prime-inference":{"type":"api_key","key":"sensitive-key"}}"#;
    std::fs::write(&auth, secret).unwrap();
    std::os::unix::fs::symlink("../../../global/auth.json", &project_settings).unwrap();

    let mut manager = SettingsManager::create(&project, &agent_dir);
    manager.set_project_packages(vec![serde_json::json!({"source": "example"})]);

    assert!(std::fs::symlink_metadata(&project_settings)
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(std::fs::read_to_string(&auth).unwrap(), secret);
    let messages: Vec<&str> = manager
        .errors()
        .iter()
        .filter(|error| error.scope == SettingsScope::Project)
        .map(|error| error.message.as_str())
        .collect();
    assert!(!messages.is_empty());
    assert!(
        messages
            .iter()
            .all(|message| message.contains("outside the project root")
                && !message.contains("failed to parse")),
        "{messages:?}"
    );
}

#[test]
fn in_memory_loads_merges_and_saves() {
    let mut manager = SettingsManager::in_memory(&Settings::default());
    manager
        .set_default_model_and_provider("prime-inference", "z-ai/glm-5.3")
        .unwrap();
    assert_eq!(manager.get_default_provider(), Some("prime-inference"));
    assert_eq!(manager.get_default_model(), Some("z-ai/glm-5.3"));
    assert_eq!(
        manager.get_recent_models(),
        vec!["prime-inference/z-ai/glm-5.3".to_string()]
    );
    manager.reload().unwrap();
    assert_eq!(manager.get_default_model(), Some("z-ai/glm-5.3"));
}

/// `agentInbox.enabled` defaults ON (the kill switch is opt-out) and
/// `reminderIntervalMs` defaults to 10 minutes; `0` disables the
/// reminder.
#[test]
fn agent_inbox_settings_default_and_kill_switch() {
    let dir = tempfile::tempdir().unwrap();
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    let manager = SettingsManager::create(dir.path(), agent_dir.clone());
    assert!(manager.get_agent_inbox_enabled(), "unset reads as enabled");
    assert_eq!(
        manager.get_agent_inbox_reminder_interval_ms(),
        crate::settings::types::DEFAULT_AGENT_INBOX_REMINDER_INTERVAL_MS
    );
    assert_eq!(
        manager.get_agent_inbox_mode(),
        crate::settings::types::AgentInboxMode::Auto
    );
    assert_eq!(manager.get_agent_inbox_swarm_agent_threshold(), 16);
    assert_eq!(manager.get_agent_inbox_burst_threshold(), 4);
    assert_eq!(manager.get_agent_inbox_burst_window_ms(), 5_000);
    assert_eq!(manager.get_bash_await_timeout_ms(), None);
    std::fs::write(
        agent_dir.join("settings.json"),
        r#"{"bashAwaitTimeoutMs": 2500, "agentInbox": {"enabled": false, "reminderIntervalMs": 0, "idleDebounceMs": 250, "successHoldMs": 900, "mode": "pull", "swarmAgentThreshold": 24, "burstThreshold": 6, "burstWindowMs": 10000}}"#,
    )
    .unwrap();
    let manager = SettingsManager::create(dir.path(), agent_dir);
    assert!(!manager.get_agent_inbox_enabled());
    assert_eq!(manager.get_agent_inbox_reminder_interval_ms(), 0);
    assert_eq!(manager.get_agent_inbox_idle_debounce_ms(), 250);
    assert_eq!(manager.get_agent_inbox_success_hold_ms(), 900);
    assert_eq!(
        manager.get_agent_inbox_mode(),
        crate::settings::types::AgentInboxMode::Pull
    );
    assert_eq!(manager.get_agent_inbox_swarm_agent_threshold(), 24);
    assert_eq!(manager.get_agent_inbox_burst_threshold(), 6);
    assert_eq!(manager.get_agent_inbox_burst_window_ms(), 10_000);
    assert_eq!(manager.get_bash_await_timeout_ms(), Some(2500));
}

/// `agentInbox` keys read the GLOBAL scope only: a cloned repo's
/// project settings can neither flip the route nor set the reminder
/// interval or routing thresholds.
#[test]
fn agent_inbox_settings_read_the_global_scope_only() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("cwd");
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(cwd.join(".prime/agent")).unwrap();
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::write(
        cwd.join(".prime/agent/settings.json"),
        r#"{"agentInbox": {"enabled": false, "reminderIntervalMs": 1, "mode": "pull", "swarmAgentThreshold": 2}}"#,
    )
    .unwrap();

    let manager = SettingsManager::create(&cwd, &agent_dir);
    assert!(manager.get_agent_inbox_enabled());
    assert_eq!(
        manager.get_agent_inbox_reminder_interval_ms(),
        crate::settings::types::DEFAULT_AGENT_INBOX_REMINDER_INTERVAL_MS
    );
    assert_eq!(
        manager.get_agent_inbox_mode(),
        crate::settings::types::AgentInboxMode::Auto
    );
    assert_eq!(
        manager.get_agent_inbox_swarm_agent_threshold(),
        crate::settings::types::DEFAULT_AGENT_INBOX_SWARM_AGENT_THRESHOLD
    );
}

/// `factory.enabled` reads the GLOBAL scope only (the agent-dir
/// document the kernel's factory gate and `set_factory_enabled` use):
/// a project-scope override can never flip the gate out from under the
/// kernel — a project `.prime/agent/settings.json` with `enabled: true`
/// leaves the factory disabled while the global setting says nothing
/// (Macroscope review finding: the merged read could diverge the
/// daemon's lane advertisement and the client's `/factory status`
/// from what the kernel would do).
#[test]
fn factory_enabled_reads_the_global_scope_only() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("cwd");
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(cwd.join(".prime/agent")).unwrap();
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::write(
        cwd.join(".prime/agent/settings.json"),
        r#"{ "factory": { "enabled": true } }"#,
    )
    .unwrap();

    let mut manager = SettingsManager::create(&cwd, &agent_dir);
    assert!(
        !manager.get_factory_enabled(),
        "a project-scope override never enables the gate"
    );

    manager
        .set_factory_enabled(true)
        .expect("set factory enabled");
    assert!(manager.get_factory_enabled());
    let content = std::fs::read_to_string(agent_dir.join("settings.json")).expect("global file");
    assert!(
        content.contains(r#""enabled": true"#),
        "the write lands in the global document the kernel gate reads: {content}"
    );

    manager
        .set_factory_enabled(false)
        .expect("set factory disabled");
    assert!(!manager.get_factory_enabled());
}

#[test]
fn reopen_keeps_the_runtime_overrides_in_the_merged_settings() {
    let mut manager = SettingsManager::in_memory(&Settings::default());
    manager.apply_overrides(&Settings {
        markdown: Some(MarkdownSettings {
            code_block_indent: Some("    ".to_string()),
            mermaid: None,
        }),
        ..Settings::default()
    });
    assert_eq!(manager.reopen().get_code_block_indent(), "    ");
}

#[test]
fn code_block_indent_reads_markdown_settings_with_ts_default() {
    let manager = SettingsManager::in_memory(&Settings::default());
    assert_eq!(manager.get_code_block_indent(), "  ");

    let settings = Settings {
        markdown: Some(MarkdownSettings {
            code_block_indent: Some("    ".to_string()),
            mermaid: None,
        }),
        ..Settings::default()
    };
    let manager = SettingsManager::in_memory(&settings);
    assert_eq!(manager.get_code_block_indent(), "    ");
}

#[test]
fn chat_detail_persists_the_chosen_level_with_the_startup_fallback() {
    let mut manager = SettingsManager::in_memory(&Settings::default());
    assert_eq!(manager.get_chat_detail(), "overview");
    manager.set_chat_detail("all").unwrap();
    assert_eq!(manager.get_chat_detail(), "all");
    manager.reload().unwrap();
    assert_eq!(
        manager.get_chat_detail(),
        "all",
        "the saved level survives a reload (a later chat re-reads it)"
    );
    manager.set_chat_detail("details").unwrap();
    assert_eq!(
        manager.get_chat_detail(),
        "details",
        "a saved details level reads back exactly (the Ctrl+O thinking reveal persists)"
    );
    manager.set_chat_detail("verbose").unwrap();
    assert_eq!(
        manager.get_chat_detail(),
        "overview",
        "an invalid value falls back to the startup default"
    );
}

#[test]
fn agents_view_detail_persists_apart_from_chat_detail() {
    let mut manager = SettingsManager::in_memory(&Settings::default());
    assert_eq!(manager.get_agents_view_detail(), "concise");
    manager.set_agents_view_detail("all").unwrap();
    manager.reload().unwrap();
    assert_eq!(manager.get_agents_view_detail(), "all");
    assert_eq!(manager.get_chat_detail(), "overview");
    manager.set_agents_view_detail("verbose").unwrap();
    assert_eq!(manager.get_agents_view_detail(), "concise");
}

#[test]
fn steering_mode_defaults_to_all_follow_ups_stay_one_at_a_time() {
    let mut manager = SettingsManager::in_memory(&Settings::default());
    assert_eq!(manager.get_steering_mode(), QueueModeSetting::All);
    assert_eq!(manager.get_follow_up_mode(), QueueModeSetting::OneAtATime);
    manager
        .set_steering_mode(QueueModeSetting::OneAtATime)
        .unwrap();
    assert_eq!(
        manager.get_steering_mode(),
        QueueModeSetting::OneAtATime,
        "the explicit one-at-a-time setting still selects one-per-turn"
    );
}

#[test]
fn migrations_apply_on_load() {
    let storage: Arc<dyn SettingsStorage> =
        Arc::new(super::super::storage::InMemorySettingsStorage::default());
    storage
        .with_lock(SettingsScope::Global, &mut |_| {
            Some(r#"{ "queueMode": "all", "telemetry": true }"#.into())
        })
        .unwrap();
    let manager = SettingsManager::from_storage(storage);
    assert_eq!(manager.get_steering_mode(), QueueModeSetting::All);
    assert!(manager.get_telemetry_enabled());
}

#[test]
fn wrong_typed_fields_never_fail_load() {
    let storage: Arc<dyn SettingsStorage> =
        Arc::new(super::super::storage::InMemorySettingsStorage::default());
    storage
        .with_lock(SettingsScope::Global, &mut |_| {
            Some(r#"{ "defaultProvider": 42, "theme": "prime" }"#.into())
        })
        .unwrap();
    let manager = SettingsManager::from_storage(storage);
    assert_eq!(manager.get_default_provider(), None);
    assert_eq!(manager.get_theme(), Some("prime"));
}

#[test]
fn idle_eviction_semantics() {
    let mut manager = SettingsManager::in_memory(&Settings::default());
    assert_eq!(
        manager.get_idle_eviction(),
        IdleEviction::Minutes(DEFAULT_IDLE_EVICTION_MINUTES)
    );
    manager.global.idle_eviction_minutes = Some(serde_json::json!("off"));
    assert_eq!(manager.get_idle_eviction(), IdleEviction::Off);
    manager.global.idle_eviction_minutes = Some(serde_json::json!(0));
    assert_eq!(
        manager.get_idle_eviction(),
        IdleEviction::Minutes(DEFAULT_IDLE_EVICTION_MINUTES)
    );
    manager.global.idle_eviction_minutes = Some(serde_json::json!(45));
    assert_eq!(manager.get_idle_eviction(), IdleEviction::Minutes(45));
}

#[test]
fn agent_traces_default_off_and_persist_the_opt_in() {
    let mut manager = SettingsManager::in_memory(&Settings::default());
    assert!(!manager.get_agent_traces_enabled());
    manager.set_agent_traces_enabled(true).unwrap();
    assert!(manager.get_agent_traces_enabled());
    manager.reload().unwrap();
    assert!(manager.get_agent_traces_enabled());
    manager.set_agent_traces_enabled(false).unwrap();
    assert!(!manager.get_agent_traces_enabled());
}

#[test]
fn agent_traces_choice_written_marks_a_provisioned_home() {
    let mut manager = SettingsManager::in_memory(&Settings::default());
    assert!(!manager.agent_traces_choice_written());
    manager.set_agent_traces_enabled(false).unwrap();
    assert!(manager.agent_traces_choice_written());
    manager.reload().unwrap();
    assert!(manager.agent_traces_choice_written());
    manager.set_agent_traces_enabled(true).unwrap();
    assert!(manager.agent_traces_choice_written());
}

#[test]
fn compaction_toggle_defaults_on_and_persists() {
    let mut manager = SettingsManager::in_memory(&Settings::default());
    assert!(manager.get_compaction_enabled());
    manager.set_compaction_enabled(false).unwrap();
    assert!(!manager.get_compaction_enabled());
    manager.reload().unwrap();
    assert!(!manager.get_compaction_enabled());
}

#[test]
fn python_cell_timeout_reads_setting_or_default() {
    let manager = SettingsManager::in_memory(&Settings::default());
    assert_eq!(
        manager.get_python_cell_timeout_ms(),
        DEFAULT_PYTHON_CELL_TIMEOUT_MS
    );
    let manager = SettingsManager::in_memory(&Settings {
        python_cell_timeout_ms: Some(90_000),
        ..Settings::default()
    });
    assert_eq!(manager.get_python_cell_timeout_ms(), 90_000);
    // Zero is the explicit disable, not the default.
    let manager = SettingsManager::in_memory(&Settings {
        python_cell_timeout_ms: Some(0),
        ..Settings::default()
    });
    assert_eq!(manager.get_python_cell_timeout_ms(), 0);
}

#[test]
fn image_model_reads_trimmed_or_unset() {
    let manager = SettingsManager::in_memory(&Settings {
        image_model: Some("  battery/mock-vision  ".to_string()),
        ..Settings::default()
    });
    assert_eq!(
        manager.get_image_model().as_deref(),
        Some("battery/mock-vision")
    );
    let manager = SettingsManager::in_memory(&Settings {
        image_model: Some("   ".to_string()),
        ..Settings::default()
    });
    assert_eq!(manager.get_image_model(), None);
    let manager = SettingsManager::in_memory(&Settings::default());
    assert_eq!(manager.get_image_model(), None);
}
