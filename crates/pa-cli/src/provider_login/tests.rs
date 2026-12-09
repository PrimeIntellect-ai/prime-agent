use super::*;

#[test]
fn the_status_indicator_maps_the_ts_labels() {
    let stored_api_key = AuthCredential::ApiKey {
        key: "k".to_string(),
        prime_team: None,
    };
    assert_eq!(
        status_indicator(
            Some(&stored_api_key),
            &AuthStatus {
                source: Some(AuthSource::Stored),
                ..Default::default()
            },
            AuthType::ApiKey
        ),
        Some(AuthStatusIndicator {
            style: AuthStatusStyle::Success,
            label: "configured".to_string()
        })
    );
    assert_eq!(
        status_indicator(
            Some(&AuthCredential::Oauth {
                access: "a".to_string(),
                refresh: None,
                expires: 1,
                account_id: None,
                endpoint: None,
                token_endpoint: None,
                client_id: None,
                resource: None,
                issuer: None,
                audience_mode: None,
                enterprise_url: None,
            }),
            &AuthStatus::default(),
            AuthType::ApiKey
        ),
        Some(AuthStatusIndicator {
            style: AuthStatusStyle::Warning,
            label: "subscription configured".to_string()
        })
    );
    assert_eq!(
        status_indicator(
            None,
            &AuthStatus {
                source: Some(AuthSource::Environment),
                label: Some("OPENAI_API_KEY".to_string()),
                ..Default::default()
            },
            AuthType::ApiKey
        ),
        Some(AuthStatusIndicator {
            style: AuthStatusStyle::Success,
            label: "env: OPENAI_API_KEY".to_string()
        })
    );
    assert_eq!(
        status_indicator(None, &AuthStatus::default(), AuthType::Oauth),
        Some(AuthStatusIndicator {
            style: AuthStatusStyle::Muted,
            label: "unconfigured".to_string()
        })
    );
    assert_eq!(
        status_indicator(None, &AuthStatus::default(), AuthType::ApiKey),
        None
    );
    assert_eq!(
        status_indicator(
            None,
            &AuthStatus {
                source: Some(AuthSource::Stale),
                label: Some("expired".to_string()),
                ..Default::default()
            },
            AuthType::Oauth
        ),
        Some(AuthStatusIndicator {
            style: AuthStatusStyle::Warning,
            label: "expired".to_string()
        })
    );
}

#[test]
fn the_display_names_match_the_ts_map() {
    assert_eq!(display_name("openai"), "OpenAI");
    assert_eq!(display_name("google"), "Google Gemini");
    assert_eq!(display_name("prime-inference"), "Prime Inference");
    assert_eq!(display_name("a-custom-provider"), "a-custom-provider");
}

#[test]
fn the_api_key_login_rule_matches_ts() {
    let mut built_in = std::collections::HashSet::new();
    built_in.insert("anthropic".to_string());
    assert!(is_api_key_login_provider("openai", &built_in));
    assert!(is_api_key_login_provider("my-endpoint", &built_in));
    assert!(!is_api_key_login_provider("faux", &{
        let mut set = std::collections::HashSet::new();
        set.insert("faux".to_string());
        set
    }));
}

#[tokio::test]
async fn login_options_list_providers_only() {
    let dir = tempfile::tempdir().expect("temp dir");
    let agent = dir.path().join("agent");
    std::fs::create_dir_all(&agent).expect("agent dir");
    std::env::remove_var("PRIME_AGENT_TRACES_API_KEY");
    std::env::remove_var("PRIME_API_KEY");
    let auth = ProviderAuth::new(dir.path(), agent.clone());
    let rows = auth.login_options().await;
    for (id, name) in SUBSCRIPTION_PROVIDERS {
        let row = rows
            .iter()
            .find(|row| row.id == id && row.name == name)
            .unwrap_or_else(|| panic!("the {id} subscription row renders"));
        assert!(
            row.available,
            "the {id} row's flow is ported and selectable"
        );
    }
    assert!(!rows.iter().any(|row| row.id == "serper"));
    assert!(!rows.iter().any(|row| row.id.starts_with("mcp:")));
    assert!(
        rows.iter()
            .position(|row| row.id == PRIME_INFERENCE_PROVIDER_ID)
            < rows.iter().position(|row| row.id == "anthropic"),
        "prime-inference sorts before the other api-key rows"
    );
}

#[tokio::test]
async fn the_anthropic_subscription_warning_matches_the_active_credential() {
    let dir = tempfile::tempdir().expect("temp dir");
    let agent = dir.path().join("agent");
    std::fs::create_dir_all(&agent).expect("agent dir");
    std::env::remove_var("ANTHROPIC_API_KEY");
    let auth = ProviderAuth::new(dir.path(), agent.clone());

    assert_eq!(auth.anthropic_subscription_warning().await, None);

    let mut storage = pa_core::auth::AuthStorage::create(&agent);
    storage.set(
        "anthropic",
        AuthCredential::ApiKey {
            key: "sk-ant-api03-plain".to_string(),
            prime_team: None,
        },
    );
    assert_eq!(auth.anthropic_subscription_warning().await, None);

    storage.set(
        "anthropic",
        AuthCredential::ApiKey {
            key: "sk-ant-oat-subscription".to_string(),
            prime_team: None,
        },
    );
    let warning = auth
        .anthropic_subscription_warning()
        .await
        .expect("a sk-ant-oat key is the subscription");
    assert!(warning.contains("identifies as Claude Code"));
    assert!(warning.contains("restricted or banned"));
    assert!(warning.contains("An Anthropic API key avoids the risk"));

    storage.set(
        "anthropic",
        AuthCredential::Oauth {
            access: "a".to_string(),
            refresh: None,
            expires: i64::MAX,
            endpoint: None,
            token_endpoint: None,
            client_id: None,
            resource: None,
            issuer: None,
            audience_mode: None,
            account_id: None,
            enterprise_url: None,
        },
    );
    assert!(auth.anthropic_subscription_warning().await.is_some());

    storage.remove("anthropic");
    std::env::set_var("ANTHROPIC_API_KEY", "sk-ant-oat-env");
    assert!(auth.anthropic_subscription_warning().await.is_some());
    std::env::remove_var("ANTHROPIC_API_KEY");
}

#[tokio::test]
async fn login_stores_an_api_key_and_logout_removes_it() {
    let dir = tempfile::tempdir().expect("temp dir");
    let agent = dir.path().join("agent");
    std::fs::create_dir_all(&agent).expect("agent dir");
    let auth = ProviderAuth::new(dir.path(), agent);
    let row = ProviderRow {
        id: "openai".to_string(),
        name: "OpenAI".to_string(),
        auth_type: AuthType::ApiKey,
        status: None,
        flow: AuthFlow::ApiKeyPrompt,
        configured: false,
        available: true,
    };
    match auth.login(&row, Some("sk-test")).await {
        ProviderAuthOutcome::Status(message) => {
            assert!(
                message.starts_with("Saved API key for OpenAI. Credentials saved to "),
                "the store status names the credential path: {message}"
            );
        }
        other => panic!("expected the store status, got {other:?}"),
    }
    assert_eq!(
        auth.login(&row, Some("")).await,
        ProviderAuthOutcome::Error(
            "Failed to save API key for OpenAI: API key cannot be empty.".to_string()
        )
    );
    let stored = auth.logout_options().await;
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].id, "openai");
    assert_eq!(
            auth.logout(&stored[0]).await,
            ProviderAuthOutcome::Status(
                "Removed stored API key for OpenAI. Environment variables and models.json config are unchanged."
                    .to_string()
            )
        );
    assert!(auth.logout_options().await.is_empty());
}

#[tokio::test]
async fn a_stored_web_search_key_pairs_with_the_logout_row() {
    let dir = tempfile::tempdir().expect("temp dir");
    let agent = dir.path().join("agent");
    std::fs::create_dir_all(&agent).expect("agent dir");
    let auth = ProviderAuth::new(dir.path(), agent);
    let row = ProviderRow {
        id: "serper".to_string(),
        name: "Serper (web search)".to_string(),
        auth_type: AuthType::ApiKey,
        status: None,
        flow: AuthFlow::ApiKeyPrompt,
        configured: false,
        available: true,
    };
    match auth.login(&row, Some("the-key")).await {
        ProviderAuthOutcome::Status(message) => {
            assert!(
                message.starts_with("Saved API key for Serper (web search)."),
                "the store status: {message}"
            );
        }
        other => panic!("expected the store status, got {other:?}"),
    }
    let stored = auth.logout_options().await;
    let row = stored
        .iter()
        .find(|row| row.id == "serper")
        .expect("the web-search credential's logout row");
    assert_eq!(row.name, "Serper (web search)");
    assert_eq!(
            auth.logout(row).await,
            ProviderAuthOutcome::Status(
                "Removed stored API key for Serper (web search). Environment variables and models.json config are unchanged."
                    .to_string()
            )
        );
    assert!(auth.logout_options().await.is_empty());
}

#[tokio::test]
async fn mcp_logout_removes_both_auth_credential_and_connection_record() {
    let dir = tempfile::tempdir().expect("temp dir");
    let agent = dir.path().join("agent");
    std::fs::create_dir_all(&agent).expect("agent dir");
    let mut storage = pa_core::auth::AuthStorage::create(&agent);
    storage.set(
        "mcp:linear",
        pa_core::auth::AuthCredential::Oauth {
            access: "linear-access".to_string(),
            refresh: None,
            expires: i64::MAX,
            account_id: None,
            endpoint: Some("https://mcp.linear.app/mcp".to_string()),
            token_endpoint: None,
            client_id: None,
            resource: None,
            issuer: None,
            audience_mode: None,
            enterprise_url: None,
        },
    );
    std::fs::write(
        agent.join("mcp-connections.json"),
        serde_json::json!({
            "version": 1,
            "connections": {
                "linear": {
                    "connectionId": "linear",
                    "serviceId": "linear",
                    "endpoint": "https://mcp.linear.app/mcp",
                    "label": "Linear",
                    "status": "connected",
                    "createdAt": 1u64,
                    "updatedAt": 1u64,
                    "verifiedAt": 1u64
                }
            }
        })
        .to_string(),
    )
    .expect("write mcp-connections.json");

    let auth = ProviderAuth::new(dir.path(), agent.clone());
    let stored = auth.logout_options().await;
    let row = stored
        .iter()
        .find(|row| row.id == "mcp:linear")
        .expect("mcp:linear logout row");
    assert_eq!(
        auth.logout(row).await,
        ProviderAuthOutcome::Status("Logged out of linear".to_string())
    );
    let stored_auth: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(agent.join("auth.json")).expect("auth.json"))
            .expect("parse auth.json");
    assert!(
        stored_auth.get("mcp:linear").is_none(),
        "the credential was removed"
    );
    let connections: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(agent.join("mcp-connections.json")).expect("mcp-connections.json"),
    )
    .expect("parse mcp-connections.json");
    assert!(
        connections["connections"].get("linear").is_none(),
        "the connection record was removed alongside the credential"
    );
}

#[tokio::test]
async fn mcp_logout_reports_error_when_connection_record_removal_fails() {
    let dir = tempfile::tempdir().expect("temp dir");
    let agent = dir.path().join("agent");
    std::fs::create_dir_all(&agent).expect("agent dir");
    let mut storage = pa_core::auth::AuthStorage::create(&agent);
    storage.set(
        "mcp:linear",
        pa_core::auth::AuthCredential::Oauth {
            access: "linear-access".to_string(),
            refresh: None,
            expires: i64::MAX,
            account_id: None,
            endpoint: Some("https://mcp.linear.app/mcp".to_string()),
            token_endpoint: None,
            client_id: None,
            resource: None,
            issuer: None,
            audience_mode: None,
            enterprise_url: None,
        },
    );
    std::fs::create_dir_all(agent.join("mcp-connections.json"))
        .expect("create blocking directory at mcp-connections.json");

    let auth = ProviderAuth::new(dir.path(), agent.clone());
    let stored = auth.logout_options().await;
    let row = stored
        .iter()
        .find(|row| row.id == "mcp:linear")
        .expect("mcp:linear logout row");
    match auth.logout(row).await {
        ProviderAuthOutcome::Error(message) => {
            assert!(
                message.starts_with(
                    "Credentials were removed, but removing the MCP connection record failed:"
                ),
                "unexpected logout error message: {message}"
            );
        }
        other => panic!("expected ProviderAuthOutcome::Error, got {other:?}"),
    }
    let stored_auth: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(agent.join("auth.json")).expect("auth.json"))
            .expect("parse auth.json");
    assert!(
        stored_auth.get("mcp:linear").is_none(),
        "credentials were still removed before connection record cleanup failed"
    );
}
