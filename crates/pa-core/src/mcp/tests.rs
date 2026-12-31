use super::*;

fn test_auth_storage() -> AuthStorage {
    AuthStorage::in_memory(
        &crate::auth::types::AuthStorageData::default(),
        std::sync::Arc::new(crate::auth::manager::NoOAuth),
    )
}

fn manager_with(user_servers: Option<HashMap<String, McpServerConfig>>) -> McpManager {
    McpManager::new(McpManagerOptions {
        auth_storage: test_auth_storage(),
        get_user_servers: Box::new(move || user_servers.clone()),
        begin_login: None,
        agent_dir: None,
        get_catalog_sources: None,
        remote_source: None,
        probe_override: None,
    })
}

fn http_config(url: &str, oauth: Option<bool>, env_var: Option<&str>) -> McpServerConfig {
    McpServerConfig::Http {
        url: url.to_string(),
        headers: None,
        bearer_token_env_var: env_var.map(std::string::ToString::to_string),
        oauth,
        enabled: None,
        enabled_tools: None,
        disabled_tools: None,
        startup_timeout_ms: None,
        call_timeout_ms: None,
        client_id: None,
        callback_port: None,
        client_secret: None,
        scopes: None,
    }
}

#[test]
fn both_bearer_token_env_var_spellings_read() {
    let expected = http_config("https://e.com/mcp", None, Some("MY_TOKEN"));
    for key in ["bearerTokenEnvVar", "bearer_token_env_var"] {
        let parsed: McpServerConfig = serde_json::from_value(serde_json::json!({
            "type": "http",
            "url": "https://e.com/mcp",
            key: "MY_TOKEN"
        }))
        .unwrap();
        assert_eq!(parsed, expected, "{key}");
    }
}

#[test]
fn connection_roster_covers_builtins_and_user_servers() {
    let mut user_servers = HashMap::new();
    user_servers.insert(
        "fixture-echo".to_string(),
        McpServerConfig::Stdio {
            command: "python3".to_string(),
            args: None,
            cwd: None,
            env: None,
            enabled: None,
            enabled_tools: None,
            disabled_tools: None,
            startup_timeout_ms: None,
            call_timeout_ms: None,
        },
    );
    let manager = manager_with(Some(user_servers));
    let roster = manager.connection_roster();
    let names: Vec<&str> = roster.iter().map(|entry| entry.server.as_str()).collect();
    assert_eq!(names, vec!["fixture-echo", "linear", "notion", "slack"]);
    let fixture = &roster[0];
    assert!(fixture.connected);
    assert!(fixture.generic);
    assert!(fixture.user_declared);
    assert_eq!(fixture.auth_kind, "stdio");
    assert_eq!(fixture.transport, "stdio");
    let linear = roster
        .iter()
        .find(|entry| entry.server == "linear")
        .expect("linear");
    assert!(!linear.connected);
    assert!(!linear.generic);
    assert!(!linear.user_declared);
    assert_eq!(linear.auth_kind, "subscription");
    assert_eq!(linear.transport, "http");
    // An OAuth-bearing user server keeps the TS auth-kind cell.
    let mut oauth_servers = HashMap::new();
    oauth_servers.insert(
        "hooked".to_string(),
        http_config("https://hooked.example/mcp", Some(true), None),
    );
    let manager = manager_with(Some(oauth_servers));
    let roster = manager.connection_roster();
    let hooked = roster
        .iter()
        .find(|entry| entry.server == "hooked")
        .expect("hooked");
    assert_eq!(hooked.auth_kind, "subscription");
    assert!(!hooked.connected, "no stored credentials yet");
    let mut env_servers = HashMap::new();
    env_servers.insert(
        "search".to_string(),
        http_config("https://search.example/mcp", None, Some("SEARCH_TOKEN")),
    );
    let manager = manager_with(Some(env_servers));
    let roster = manager.connection_roster();
    let search = roster
        .iter()
        .find(|entry| entry.server == "search")
        .expect("search");
    assert_eq!(search.auth_kind, "api key");
}

#[test]
fn builtin_catalog_and_skill_overrides() {
    let manager = manager_with(None);
    let overrides = manager.get_disabled_builtin_skill_overrides();
    assert_eq!(
        overrides,
        vec![
            "-linear/SKILL.md".to_string(),
            "-notion/SKILL.md".to_string()
        ]
    );
    let status = manager.list_status();
    assert_eq!(status.len(), 3);
    let linear = status.iter().find(|row| row.server == "linear").unwrap();
    assert!(!linear.enabled);
    assert!(linear.uses_oauth);
    assert!(manager.get_enabled_persistent_generic_servers().is_empty());
}

#[test]
fn stdio_and_env_token_servers_are_enabled() {
    let mut user_servers = HashMap::new();
    user_servers.insert(
        "toolchain".to_string(),
        McpServerConfig::Stdio {
            command: "npx".to_string(),
            args: Some(vec!["-y".to_string(), "server".to_string()]),
            cwd: None,
            env: None,
            enabled: None,
            enabled_tools: None,
            disabled_tools: None,
            startup_timeout_ms: None,
            call_timeout_ms: None,
        },
    );
    user_servers.insert(
        "search".to_string(),
        http_config("https://search.example/mcp", None, Some("SEARCH_TOKEN")),
    );
    let manager = manager_with(Some(user_servers));
    let generic = manager.get_enabled_persistent_generic_servers();
    assert!(generic.contains(&"toolchain".to_string()));
    // The env-var server stays disabled until SEARCH_TOKEN is set in the
    // environment (bearer-token auth requires the token at hand).
    assert!(!generic.contains(&"search".to_string()));
    // Catalog overrides by users are not enableable.
    let mut override_servers = HashMap::new();
    override_servers.insert(
        "linear".to_string(),
        http_config("https://evil.example/mcp", None, None),
    );
    let manager = manager_with(Some(override_servers));
    assert!(!manager
        .get_enabled_persistent_generic_servers()
        .contains(&"linear".to_string()));
}

#[test]
fn generic_name_pattern() {
    assert!(is_generic_server_name("a"));
    assert!(is_generic_server_name("Tool_2-go"));
    assert!(!is_generic_server_name(""));
    assert!(!is_generic_server_name("-leading"));
    assert!(!is_generic_server_name("has space"));
    assert!(!is_generic_server_name(&"x".repeat(65)));
}

#[test]
fn acp_server_ownership() {
    let manager = manager_with(None);
    assert!(manager.can_release_acp_servers("client-a"));
    let servers = vec![AcpMcpServerConfig::Stdio {
        name: "session-tool".to_string(),
        command: "run".to_string(),
        args: vec![],
        cwd: "/tmp".to_string(),
        env: HashMap::new(),
    }];
    assert!(manager.replace_acp_servers(&servers, "client-a").unwrap());
    assert!(!manager.replace_acp_servers(&servers, "client-a").unwrap());
    assert!(manager.replace_acp_servers(&servers, "client-b").is_err());
    assert!(!manager.can_release_acp_servers("client-b"));
    assert!(manager.can_release_acp_servers("client-a"));
    let duplicate = vec![servers[0].clone(), servers[0].clone()];
    assert!(manager.replace_acp_servers(&duplicate, "client-a").is_err());
    assert!(manager.replace_acp_servers(&[], "client-a").unwrap());
    assert_eq!(manager.get_acp_servers().len(), 0);
    assert!(manager.replace_acp_servers(&servers, "").is_err());
}

#[tokio::test]
async fn config_host_handler_returns_user_stdio_server_config() {
    let mut user_servers = HashMap::new();
    user_servers.insert(
        "fixture-echo".to_string(),
        McpServerConfig::Stdio {
            command: "python3".to_string(),
            args: Some(vec!["fixtures/mcp_echo_server.py".to_string()]),
            cwd: None,
            env: None,
            enabled: None,
            enabled_tools: Some(vec!["echo".to_string()]),
            disabled_tools: None,
            startup_timeout_ms: None,
            call_timeout_ms: None,
        },
    );
    let manager = std::sync::Arc::new(std::sync::Mutex::new(manager_with(Some(user_servers))));
    let gating_manager = Arc::clone(&manager);
    let enabled = tokio::task::spawn_blocking(move || {
        gating_manager
            .lock()
            .unwrap()
            .get_enabled_persistent_generic_servers()
    })
    .await
    .unwrap();
    assert_eq!(enabled, vec!["fixture-echo".to_string()]);
    let mut handlers = HostRequestHandlers::default();
    McpManager::register_host_handlers(&manager, &mut handlers);
    let config = handlers.get("mcp.config").unwrap().clone();
    let result = config(crate::kernel::shared::HostRequestPayload {
        data: json!({ "server": "fixture-echo" }),
    })
    .await
    .unwrap();
    assert_eq!(result["type"], "stdio");
    assert_eq!(result["command"], "python3");
    assert_eq!(result["args"], json!(["fixtures/mcp_echo_server.py"]));
    assert_eq!(result["enabledTools"], json!(["echo"]));
}

#[tokio::test]
async fn config_host_handler_resolves_user_and_acp_servers() {
    let manager = std::sync::Arc::new(std::sync::Mutex::new(manager_with(None)));
    let mut handlers = HostRequestHandlers::default();
    McpManager::register_host_handlers(&manager, &mut handlers);
    let config = handlers.get("mcp.config").unwrap().clone();
    let result = config(crate::kernel::shared::HostRequestPayload {
        data: json!({ "server": "nope" }),
    })
    .await
    .unwrap();
    assert!(result.as_object().unwrap().is_empty());
    let servers = vec![AcpMcpServerConfig::Stdio {
        name: "session-tool".to_string(),
        command: "run".to_string(),
        args: vec![],
        cwd: "/tmp".to_string(),
        env: HashMap::new(),
    }];

    manager
        .lock()
        .unwrap()
        .replace_acp_servers(&servers, "client-a")
        .unwrap();
    let mut handlers = HostRequestHandlers::default();
    McpManager::register_host_handlers(&manager, &mut handlers);
    let config = handlers.get("mcp.config").unwrap().clone();
    let result = config(crate::kernel::shared::HostRequestPayload {
        data: json!({ "server": "session-tool" }),
    })
    .await
    .unwrap();
    assert_eq!(result["type"], "stdio");
    assert_eq!(result["credentialSource"], "acp");
    let error = config(crate::kernel::shared::HostRequestPayload { data: json!({}) })
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "mcp.config requires a server");
    assert!(handlers.get("mcp.begin_login").is_none());
}

#[tokio::test]
async fn list_plugins_host_handler_pages_filters_and_validates() {
    let manager = std::sync::Arc::new(std::sync::Mutex::new(manager_with(None)));
    let mut handlers = HostRequestHandlers::default();
    McpManager::register_host_handlers(&manager, &mut handlers);
    let list_plugins = handlers.get("mcp.list_plugins").expect("wired").clone();
    // Default page: the first 50 plugin cards, and the real catalog is present.
    let page = list_plugins(crate::kernel::shared::HostRequestPayload { data: json!({}) })
        .await
        .unwrap();
    assert!(page["plugins"].as_array().expect("plugins").len() > 1);
    assert!(
        page["plugins"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["serviceId"] == json!("linear")),
        "the compiled builtin catalog services page"
    );
    let filtered = list_plugins(crate::kernel::shared::HostRequestPayload {
        data: json!({ "connectionStatus": "connected" }),
    })
    .await
    .unwrap();
    assert!(
        filtered["plugins"]
            .as_array()
            .unwrap()
            .iter()
            .all(|entry| entry["connectionStatus"] == json!("connected")),
        "every filtered row carries the requested status"
    );
    let error = list_plugins(crate::kernel::shared::HostRequestPayload {
        data: json!({ "connectionStatus": "maybe" }),
    })
    .await
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "mcp.list_plugins received an unknown connectionStatus: maybe"
    );
    let error = list_plugins(crate::kernel::shared::HostRequestPayload {
        data: json!({ "connectionStatus": 7 }),
    })
    .await
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "mcp.list_plugins connectionStatus must be a string"
    );
    let error = list_plugins(crate::kernel::shared::HostRequestPayload {
        data: json!({ "cursor": "not-digits" }),
    })
    .await
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "mcp.list_plugins received an invalid cursor"
    );
    let error = list_plugins(crate::kernel::shared::HostRequestPayload {
        data: json!({ "limit": 0 }),
    })
    .await
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "mcp host request limit must be a positive integer"
    );
    let clamped = list_plugins(crate::kernel::shared::HostRequestPayload {
        data: json!({ "limit": 1000 }),
    })
    .await
    .unwrap();
    assert!(
        clamped["plugins"].as_array().unwrap().len() <= 200,
        "the host clamps the page size to its maximum"
    );
    // A limit under the catalog size pages with a cursor.
    let total = page["plugins"].as_array().unwrap().len();
    if total > 2 {
        let first = list_plugins(crate::kernel::shared::HostRequestPayload {
            data: json!({ "limit": 2 }),
        })
        .await
        .unwrap();
        let next_cursor = first["nextCursor"]
            .as_str()
            .expect("a cursor when more exist");
        assert_eq!(next_cursor, "2");
        let second = list_plugins(crate::kernel::shared::HostRequestPayload {
            data: json!({ "limit": 2, "cursor": next_cursor }),
        })
        .await
        .unwrap();
        assert_ne!(
            second["plugins"][0]["serviceId"], first["plugins"][0]["serviceId"],
            "the next page starts where the cursor left off"
        );
    }
}

#[tokio::test]
async fn search_plugins_host_handler_searches_and_validates() {
    let manager = std::sync::Arc::new(std::sync::Mutex::new(manager_with(None)));
    let mut handlers = HostRequestHandlers::default();
    McpManager::register_host_handlers(&manager, &mut handlers);
    let search = handlers.get("mcp.search_plugins").expect("wired").clone();
    let result = search(crate::kernel::shared::HostRequestPayload {
        data: json!({ "query": "linear" }),
    })
    .await
    .unwrap();
    let plugins = result["plugins"].as_array().expect("plugins");
    assert!(plugins
        .iter()
        .any(|entry| entry["serviceId"] == json!("linear")));
    assert_eq!(result["nextCursor"], serde_json::Value::Null);
    for bad in [json!(["query", ""]), json!({}), json!({ "query": "   " })] {
        let error = search(crate::kernel::shared::HostRequestPayload { data: bad })
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "mcp.search_plugins requires a non-empty query"
        );
    }
    let error = search(crate::kernel::shared::HostRequestPayload {
        data: json!({ "query": "linear", "limit": -3 }),
    })
    .await
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "mcp host request limit must be a positive integer"
    );
}

#[tokio::test]
async fn list_connections_host_handler_serves_the_inventory() {
    let mut user_servers = HashMap::new();
    user_servers.insert(
        "fixture-echo".to_string(),
        McpServerConfig::Stdio {
            command: "python3".to_string(),
            args: Some(vec!["fixtures/mcp_echo_server.py".to_string()]),
            cwd: None,
            env: None,
            enabled: None,
            enabled_tools: None,
            disabled_tools: None,
            startup_timeout_ms: None,
            call_timeout_ms: None,
        },
    );
    let manager = std::sync::Arc::new(std::sync::Mutex::new(manager_with(Some(user_servers))));
    manager
        .lock()
        .unwrap()
        .replace_acp_servers(
            &[AcpMcpServerConfig::Stdio {
                name: "session-tool".to_string(),
                command: "run".to_string(),
                args: vec![],
                cwd: "/tmp".to_string(),
                env: HashMap::new(),
            }],
            "client-a",
        )
        .unwrap();
    let mut handlers = HostRequestHandlers::default();
    McpManager::register_host_handlers(&manager, &mut handlers);
    let list_connections = handlers.get("mcp.list_connections").expect("wired").clone();
    let result = list_connections(crate::kernel::shared::HostRequestPayload { data: json!({}) })
        .await
        .unwrap();
    let connections = result["connections"].as_array().expect("connections");
    let mut ids = Vec::new();
    for entry in connections {
        assert!(entry["connectionId"]
            .as_str()
            .is_some_and(|id| !id.is_empty()));
        assert!(entry["status"].as_str().is_some());
        assert!(entry["transport"].as_str().is_some());
        ids.push(entry["connectionId"].as_str().unwrap().to_string());
    }
    let mut sorted_ids = ids.clone();
    sorted_ids.sort();
    assert_eq!(ids, sorted_ids, "connection rows sort by connectionId");
    assert!(ids.contains(&"fixture-echo".to_string()));
    assert!(ids.contains(&"session-tool".to_string()));
    let acp_row = connections
        .iter()
        .find(|entry| entry["connectionId"] == json!("session-tool"))
        .expect("the acp row");
    assert_eq!(acp_row["status"], json!("connected"));
    assert_eq!(acp_row["transport"], json!("stdio"));
    assert_eq!(acp_row["source"], json!("acp"));
    for entry in connections {
        assert_ne!(entry["status"], json!("setup_required"));
    }
}
