//! `/reload`'s session half: the MCP manager's live inputs re-read from
//! the store. Request auth needs no rebind pins — the live session's
//! stream re-resolves it from the credential store on every provider
//! call (the `live_auth` battery owns those).
use super::*;

/// A reload over a malformed auth store reports the failure: the store
/// cannot be parsed, so the MCP manager keeps its previous credentials
/// and the reload answers with the storage error instead of a success
/// the session did not apply.
#[test]
fn reload_reports_the_auth_store_failure() {
    let dir = tempfile::TempDir::new().unwrap();
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::write(agent_dir.join("auth.json"), "not json").unwrap();
    let engine = AgentSessionEngine::new(AgentEngineConfig {
        cwd: dir.path().to_path_buf(),
        agent_dir,
        provider: None,
        model: None,
        api_key: None,
        thinking: None,
        session_dir: None,
        session_file: None,
        faux_script: None,
        supervisor_link: None,
        telemetry_disabled: Some(true),
        cron_store: None,
        queued_steering_probe: None,
    })
    .expect("engine");
    let error = engine
        .reload_live_inputs()
        .expect_err("the malformed store fails the reload");
    assert!(!error.is_empty(), "the reload surfaces the storage error");
    // A repaired store reloads cleanly again.
    std::fs::write(dir.path().join("agent").join("auth.json"), "{}").unwrap();
    engine
        .reload_live_inputs()
        .expect("the repaired store reloads");
}

#[test]
fn reload_live_inputs_refreshes_skills_prompt_templates_and_system_prompt() {
    use crate::engine::SessionEngine as DaemonSessionEngine;

    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(cwd.join(".agents/skills/zz-before")).unwrap();
    std::fs::create_dir_all(agent_dir.join("prompts")).unwrap();
    std::fs::write(
        agent_dir.join("models.json"),
        serde_json::json!({
            "providers": {
                "battery": {
                    "api": "openai-completions",
                    "baseUrl": "http://127.0.0.1:9",
                    "apiKey": "sk-config-fallback",
                    "models": [{
                        "id": "mock-1",
                        "name": "Mock 1",
                        "api": "openai-completions",
                        "contextWindow": 128_000,
                        "maxTokens": 4096,
                    }]
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        cwd.join(".agents/skills/zz-before/SKILL.md"),
        "---\nname: zz-before\ndescription: Initial project skill\n---\n\nBefore body.\n",
    )
    .unwrap();
    std::fs::write(
        agent_dir.join("prompts/before-cmd.md"),
        "---\ndescription: Initial prompt\n---\n\nBefore prompt body.\n",
    )
    .unwrap();

    let engine = AgentSessionEngine::new(AgentEngineConfig {
        cwd: cwd.clone(),
        agent_dir: agent_dir.clone(),
        provider: Some("battery".to_string()),
        model: Some("mock-1".to_string()),
        api_key: None,
        thinking: None,
        session_dir: None,
        session_file: None,
        faux_script: None,
        supervisor_link: None,
        telemetry_disabled: Some(true),
        cron_store: None,
        queued_steering_probe: None,
    })
    .expect("engine");

    let before_cmds = engine
        .runtime
        .block_on(DaemonSessionEngine::connection_commands(&engine));
    assert!(before_cmds.iter().any(|c| c["name"] == "skill:zz-before"));
    assert!(!before_cmds.iter().any(|c| c["name"] == "skill:zz-after"));
    assert!(before_cmds.iter().any(|c| c["name"] == "before-cmd"));
    assert!(!before_cmds.iter().any(|c| c["name"] == "after-cmd"));

    std::fs::create_dir_all(cwd.join(".agents/skills/zz-after")).unwrap();
    std::fs::write(
        cwd.join(".agents/skills/zz-after/SKILL.md"),
        "---\nname: zz-after\ndescription: Live added skill\n---\n\nAfter body.\n",
    )
    .unwrap();
    std::fs::write(
        agent_dir.join("prompts/after-cmd.md"),
        "---\ndescription: Live added prompt\n---\n\nAfter prompt body.\n",
    )
    .unwrap();

    engine.reload_live_inputs().expect("daemon reload succeeds");

    let after_cmds = engine
        .runtime
        .block_on(DaemonSessionEngine::connection_commands(&engine));
    assert!(after_cmds.iter().any(|c| c["name"] == "skill:zz-after"));
    assert!(after_cmds.iter().any(|c| c["name"] == "after-cmd"));
    let snap = engine
        .runtime
        .block_on(DaemonSessionEngine::resource_snapshot(&engine));
    assert!(snap["skills"]
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s["name"] == "zz-after"));
    assert!(snap["prompts"]
        .as_array()
        .unwrap()
        .iter()
        .any(|p| p["name"] == "after-cmd"));
    let core = engine.session.blocking_lock().clone().unwrap();
    let prompt_after = engine.runtime.block_on(core.system_prompt());
    assert!(prompt_after.contains("<name>zz-after</name>"));

    std::fs::remove_dir_all(cwd.join(".agents/skills/zz-after")).unwrap();
    std::fs::remove_file(agent_dir.join("prompts/after-cmd.md")).unwrap();

    engine
        .reload_live_inputs()
        .expect("second daemon reload succeeds");

    let final_cmds = engine
        .runtime
        .block_on(DaemonSessionEngine::connection_commands(&engine));
    assert!(!final_cmds.iter().any(|c| c["name"] == "skill:zz-after"));
    assert!(!final_cmds.iter().any(|c| c["name"] == "after-cmd"));
    let prompt_final = engine.runtime.block_on(core.system_prompt());
    assert!(!prompt_final.contains("<name>zz-after</name>"));
}
