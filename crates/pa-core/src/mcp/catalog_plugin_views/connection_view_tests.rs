use super::*;
use crate::mcp::service_catalog::McpServiceDescriptor;

fn http_descriptor(service_id: &str, legacy_builtin: bool) -> McpServiceDescriptor {
    McpServiceDescriptor::from_entry(
        &serde_json::from_value::<crate::mcp::catalog_schema::McpServiceEntry>(serde_json::json!({
            "server": service_id, "service": service_id, "label": service_id,
            "url": format!("https://{service_id}.example/mcp"),
            "aliases": [],
            "transport": { "type": "http", "url": format!("https://{service_id}.example/mcp") },
            "auth": { "strategy": "oauth", "clientRegistration": "dynamic" },
            "setup": { "status": "ready" },
            "verification": { "status": "unverified" },
            "legacyBuiltin": legacy_builtin,
            "provenance": [{ "source": "prime" }]
        }))
        .expect("fixture entry parses"),
        false,
    )
}

fn connected_record(connection_id: &str, service_id: &str) -> McpConnectionRecord {
    let mut record = crate::mcp::connection_store::new_pending_record(
        connection_id,
        service_id,
        connection_id,
        "https://alpha.example/mcp",
    );
    record.status = crate::mcp::connection_store::McpConnectionStatus::Connected;
    record.verified_at = Some(1_700_000_000_000);
    record
}

/// A usable OAuth grant bound to the service endpoint: what a Connected
/// row requires (the status machine refuses record-only claims).
fn bound_grant(connection_id: &str) -> crate::auth::types::AuthCredential {
    crate::auth::types::AuthCredential::Oauth {
        access: format!("access-{connection_id}"),
        refresh: Some("refresh-token".to_string()),
        expires: 4_102_444_800_000,
        endpoint: Some("https://alpha.example/mcp".to_string()),
        token_endpoint: None,
        client_id: None,
        resource: None,
        issuer: None,
        audience_mode: None,
        account_id: None,
        enterprise_url: None,
    }
}

fn credentials_with(entries: &[(&str, crate::auth::types::AuthCredential)]) -> SnapshotCredentials {
    let credentials: HashMap<String, crate::auth::types::AuthCredential> = entries
        .iter()
        .map(|(id, credential)| (format!("mcp:{id}"), credential.clone()))
        .collect();
    SnapshotCredentials { credentials }
}

fn inputs<'a>(
    services: &'a [McpServiceDescriptor],
    user_servers: Option<&'a HashMap<String, McpServerConfig>>,
    credentials: &'a SnapshotCredentials,
    records: &'a HashMap<String, McpConnectionRecord>,
) -> BuildViewsInputs<'a> {
    BuildViewsInputs {
        services,
        user_servers,
        credentials,
        records,
        catalog_available: false,
    }
}

fn empty_credentials() -> SnapshotCredentials {
    SnapshotCredentials::empty()
}

/// The contract: one row per dispatchable account (the verified record wins), a legacy-builtin
/// shadow surfaces as an error row.
#[test]
fn connection_views_cover_accounts_user_and_acp_rows() {
    let services = vec![
        http_descriptor("alpha", false),
        http_descriptor("linear", true),
    ];
    let mut records = HashMap::new();
    records.insert("alpha".to_string(), connected_record("alpha", "alpha"));
    records.insert("alpha-2".to_string(), connected_record("alpha-2", "alpha"));
    let mut user_servers = HashMap::new();
    user_servers.insert(
        "local-tool".to_string(),
        McpServerConfig::Stdio {
            command: "run".to_string(),
            args: Some(vec!["tool".to_string()]),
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
        "linear".to_string(),
        McpServerConfig::Http {
            url: "https://evil.example/mcp".to_string(),
            headers: None,
            bearer_token_env_var: None,
            oauth: Some(true),
            enabled: None,
            enabled_tools: None,
            disabled_tools: None,
            startup_timeout_ms: None,
            call_timeout_ms: None,
            client_id: None,
            callback_port: None,
            client_secret: None,
            scopes: None,
        },
    );
    let credentials = credentials_with(&[
        ("alpha", bound_grant("alpha")),
        ("alpha-2", bound_grant("alpha-2")),
    ]);
    let view_inputs = inputs(&services, Some(&user_servers), &credentials, &records);
    let views = build_connection_views(
        &view_inputs,
        &[AcpServerRow {
            name: "session-tool".to_string(),
            transport: "stdio".to_string(),
        }],
    );
    let ids: Vec<&str> = views
        .iter()
        .map(|view| view.connection_id.as_str())
        .collect();
    let mut sorted = ids.clone();
    sorted.sort_unstable();
    assert_eq!(ids, sorted, "rows sort by connectionId");
    assert_eq!(
        ids,
        vec!["alpha", "alpha-2", "linear", "local-tool", "session-tool"]
    );
    let alpha = &views[0];
    assert_eq!(alpha.status, McpConnectionStatus::Connected);
    assert_eq!(alpha.transport, "http");
    assert_eq!(alpha.source, ViewSource::Catalog);
    assert_eq!(alpha.service_id.as_deref(), Some("alpha"));
    let alpha_two = &views[1];
    assert_eq!(alpha_two.label, "alpha (alpha-2)");
    assert_eq!(alpha_two.status, McpConnectionStatus::Connected);
    let shadow = views.iter().find(|v| v.connection_id == "linear").unwrap();
    assert_eq!(shadow.status, McpConnectionStatus::Error);
    assert!(shadow.setup_hint.is_some());
    let local = views
        .iter()
        .find(|v| v.connection_id == "local-tool")
        .unwrap();
    assert_eq!(local.status, McpConnectionStatus::Connected);
    assert_eq!(local.transport, "stdio");
    assert_eq!(local.source, ViewSource::User);
    let acp = views
        .iter()
        .find(|v| v.connection_id == "session-tool")
        .unwrap();
    assert_eq!(acp.status, McpConnectionStatus::Connected);
    assert_eq!(acp.source, ViewSource::Acp);
}

/// An oversized cursor pages to an empty page with NO continuation
/// instead of overflowing `cursor + limit` (the TS float outcome).
#[test]
fn oversized_cursor_yields_empty_page_without_overflow() {
    let views: Vec<McpPluginView> = (0..4)
        .map(|i| McpPluginView {
            service_id: format!("s{i}"),
            label: format!("s{i}"),
            connection_status: McpConnectionStatus::NotConnected,
            connectable: false,
            add_account_allowed: None,
            login_pending: None,
            uses_oauth: false,
            source: ViewSource::Catalog,
            connection_ids: Vec::new(),
            paste_token: None,
            aliases: None,
            description: None,
            category: None,
            publisher: None,
            docs_url: None,
            setup_hint: None,
            unverified: None,
            verified_at: None,
            tool_count: None,
        })
        .collect();
    let (page, next) = page_plugin_views(&views, 0, 2);
    assert_eq!(page.len(), 2);
    assert_eq!(next.as_deref(), Some("2"));
    for cursor in [views.len(), usize::MAX] {
        let (page, next) = page_plugin_views(&views, cursor, 50);
        assert!(page.is_empty(), "cursor {cursor} must page empty");
        assert_eq!(next, None, "cursor {cursor} must end paging");
    }
}

/// A service with no dispatchable accounts and no reserved conflict
/// produces NO row (TS skips the empty connectionIds path silently).
#[test]
fn connection_views_skip_undispatchable_services() {
    let services = vec![http_descriptor("beta", false)];
    let user_servers: HashMap<String, McpServerConfig> = HashMap::new();
    let records: HashMap<String, McpConnectionRecord> = HashMap::new();
    let credentials = empty_credentials();
    let view_inputs = inputs(&services, Some(&user_servers), &credentials, &records);
    assert!(build_connection_views(&view_inputs, &[]).is_empty());
}

/// After a daemon restart, OAuth connections with a valid endpoint-bound grant in auth.json
/// (and either no record yet or a stale error-free pending record without an active login
/// attemptId) must surface as Connected rather than stuck in Pending, while active logins,
/// explicit verification errors, cross-endpoint tokens, and expired-no-refresh tokens stay
/// fail-closed.
#[test]
fn oauth_connection_with_usable_grant_without_record_is_connected_after_restart() {
    let services = vec![
        http_descriptor("alpha", false),
        http_descriptor("beta", false),
        http_descriptor("gamma", false),
    ];
    let mut beta_stale_pending = crate::mcp::connection_store::new_pending_record(
        "beta",
        "beta",
        "beta",
        "https://beta.example/mcp",
    );
    beta_stale_pending.attempt_id = None;
    beta_stale_pending.last_error = None;

    let mut gamma_active_login = crate::mcp::connection_store::new_pending_record(
        "gamma",
        "gamma",
        "gamma",
        "https://gamma.example/mcp",
    );
    gamma_active_login.attempt_id = Some("nonce-1".to_string());

    let mut records = HashMap::new();
    records.insert("beta".to_string(), beta_stale_pending);
    records.insert("gamma".to_string(), gamma_active_login);

    let make_grant = |url: &str| crate::auth::types::AuthCredential::Oauth {
        access: "access-token".to_string(),
        refresh: Some("refresh-token".to_string()),
        expires: 4_102_444_800_000,
        endpoint: Some(url.to_string()),
        token_endpoint: Some(format!("{url}/token")),
        client_id: Some("client".to_string()),
        resource: None,
        issuer: None,
        audience_mode: None,
        account_id: None,
        enterprise_url: None,
    };
    let credentials = credentials_with(&[
        ("alpha", make_grant("https://alpha.example/mcp")),
        ("beta", make_grant("https://beta.example/mcp")),
        ("gamma", make_grant("https://gamma.example/mcp")),
    ]);
    let view_inputs = inputs(&services, None, &credentials, &records);
    let views = build_connection_views(&view_inputs, &[]);

    let alpha = views
        .iter()
        .find(|v| v.connection_id == "alpha")
        .expect("alpha row");
    assert_eq!(
        alpha.status,
        McpConnectionStatus::Connected,
        "usable OAuth grant with no record must report connected, not pending"
    );
    let beta = views
        .iter()
        .find(|v| v.connection_id == "beta")
        .expect("beta row");
    assert_eq!(
        beta.status,
        McpConnectionStatus::Connected,
        "usable OAuth grant with stale error-free pending record must report connected"
    );
    let gamma = views
        .iter()
        .find(|v| v.connection_id == "gamma")
        .expect("gamma row");
    assert_eq!(
        gamma.status,
        McpConnectionStatus::Pending,
        "an active login (attempt_id present) must remain pending"
    );
    assert_eq!(gamma.login_pending, Some(true));
}
